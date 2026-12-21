# Decode AU v1 records with Serde

Enable `serde` on `au` to decode directly into Rust types. For a local checkout,
adjust the path in your `Cargo.toml`:

```toml
[dependencies]
au = { path = "../au-rs", features = ["serde"] }
serde = { version = "1", features = ["derive"] }
```

For async input, use `features = ["serde", "tokio"]` on `au` and supply your
own runtime. Both features are optional; `tokio` alone enables async callbacks.

## Read a stream

This program writes a `Note` with a native timestamp and reads it back.
`with_enum_tag("kind")` tells the decoder which field names
the variant. Use an ordinary derived enum **without `#[serde(tag)]`**.

```rust
use au::encoder::AuEncoder;
use au::streaming::{Step, StreamDecoder};
use au::Timestamp;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
enum Event {
    Note { timestamp: Timestamp, text: String },
    Group { items: Vec<Event> },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    let time = Timestamp::from_nanos(1_800_000_000_123_456_789);
    AuEncoder::new().encode(
        |w| {
            w.map(|w| {
                w.key("timestamp");
                w.nanos(time.as_nanos());
                w.kv_str("kind", "Note");
                w.kv_str("text", "hello");
            });
        },
        |dict, record| {
            bytes.extend_from_slice(dict);
            bytes.extend_from_slice(record);
            dict.len() + record.len()
        },
    );

    let mut input = bytes.as_slice(); // or std::fs::File::open("events.au")?
    let mut decoder = StreamDecoder::new(16 << 20)?.with_enum_tag("kind");
    loop {
        match decoder.next_deserialized::<Event>()? {
            Step::Value(Event::Note { timestamp, text }) => {
                assert_eq!(timestamp, time);
                println!("{}: {text}", timestamp.as_nanos());
            }
            Step::Value(Event::Group { items }) => println!("{items:?}"),
            Step::Header | Step::DictionaryClear | Step::DictionaryAdd => continue,
            Step::NeedMore => {
                if decoder.read_from(&mut input, 64 << 10)? == 0 {
                    decoder.finish()?; // check for truncation at final EOF
                    break;
                }
            }
        }
    }
    Ok(())
}
```

Each step consumes one record except `NeedMore`. The decoder handles the
header and dictionary for you. Here each record must fit in 16 MiB and each
refill reads up to 64 KiB. If you supply bytes with `feed` instead, keep any
bytes beyond the accepted count for the next refill.

## Choose the enum representation

For internally tagged records, configure the tag **on the decoder** and omit
`#[serde(tag)]` on the enum. This lets AU decode fields directly, avoiding
Serde's temporary payload allocations and preserving [native timestamps](#timestamps).
Pass the name of the field that identifies the variant to `with_enum_tag`.

**By default**, Serde expects an externally tagged payload such as
`{"Note":{"text":"hello"}}`. Serde's internal, adjacent and untagged derives
follow their own rules and may buffer payloads.

**Opt in with `with_enum_tag("kind")`** on `StreamDecoder` or `AsyncReader`
when the variant name is a field alongside the payload. The setting applies
to both owned and scoped reads, including nested enums. For example, the same
`Event` handles a `Group` containing nested `Note` objects.
Ordinary structs and maps still see all their fields.

You choose one discriminator name per decoder. The field can appear anywhere,
but AU won't infer a different name from its position. If one enum uses `type`
instead of `kind`, put `#[serde(tag = "type")]` on that enum. Serde buffers
its payload, so nested enums in that buffer may not see AU's `with_enum_tag`
setting and [strict timestamp fields](#timestamps) cannot recover their markers.

- Each object using AU's setting needs exactly one string discriminator. Serde
  matches the variant name, including renames and aliases. Missing, duplicate,
  non-string or unknown tags fail decoding.
- Use struct variants or newtypes wrapping structs. The decoder removes the
  discriminator and passes the remaining fields in wire order. Unit variants
  use plain strings in either mode. Inline objects cannot select tuple variants.
- A leading tag selects the variant
  immediately. A later tag requires scanning and then decoding the preceding
  fields, so nested late tags can cause repeated scans.
- Derived structs normally reject duplicate known fields and ignore unknown
  ones unless you use `deny_unknown_fields`. Maps may keep the last occurrence.
  If you inspect a subset first, match the target's alias and duplicate rules.

## Own or borrow a value

Use `next_deserialized::<T>()` for a `DeserializeOwned` result you can keep.
Use `next_scoped` to inspect borrowed fields. Its synchronous closure runs only
for a complete value frame. Each `value.deserialize::<T>()` starts at the root;
inline and dictionary borrows remain valid across passes but cannot leave the
closure. You can inspect a borrowed field and decode an owned result only for
matches, at the cost of a second pass on those records.

An untouched value is validated with `IgnoredAny`. Skips check AU structure and
references, not your schema. Wait for the step to succeed before publishing
results: visitors and closures can run before a trailing payload or terminator
error is detected.

## Tokio and live streams

With `au::streaming::tokio::AsyncReader`, await `next_deserialized` or
`next_scoped`. Both refill automatically and return `Step::NeedMore` on a
zero-byte read. Dropping a pending future retains partial input without running
the visitor or closure. Once framed, decoding runs synchronously in one poll;
large records can delay other tasks.

For either reader, a zero-byte read on a live stream can be temporary, even
mid-record. Keep the reader and wait for more input before retrying. Call
`finish()` only after draining at known final EOF. A truncation error from
`finish()` still allows later appends.

## Value mapping

`is_human_readable()` is true. No intermediate JSON tree is required.

| AU v1 | Serde |
| --- | --- |
| Null, boolean | Unit or `None`, and `bool`. Non-null options visit `Some`. |
| Integer | `deserialize_any` gives nonnegative `u64` or negative `i64`. Integer targets, including `i128`/`u128`, check sign and range without a float intermediate. |
| Double | Native `f64`, including NaN and infinities. |
| Inline or dictionary string | Strict UTF-8 for keys and text (including `deserialize_any`). Explicit byte visitors can borrow raw value bytes, even invalid UTF-8. |
| Timestamp | `au::Timestamp` for native timestamps only; `u64` nanoseconds for permissive decoding. |
| Array | Sequence or exact-length tuple. |
| Object | Map or struct with string keys. |

## Timestamps

Use `timestamp: au::Timestamp` in a derived struct or enum variant to require
the AU timestamp marker (`0x04`). `as_nanos()` returns the full `u64` count
without timezone conversion. An ordinary integer in this field is a `Data`
error. A `u64` field or a user-defined newtype wrapping `u64` still accepts
both native timestamps and nonnegative integers.

`deserialize_any` delivers both as `u64`. Once Serde buffers a field, the
distinction is lost: `au::Timestamp` rejects **both** values on replay. This
affects internally tagged and untagged enum payloads and fields collected by
`#[serde(flatten)]`. Use `with_enum_tag` for inline enums: it reads the original
bytes even for fields before the tag. A JSON number also lacks the native marker.

## Errors and limits

`au::error::DecodeError` provides `kind()`, `message()` and `position()`.
Positions are zero-based absolute offsets in the decompressed stream:

- `Format`: malformed AU or bad reference; offending or first missing byte.
- `Data`: type, range, UTF-8 or visitor rejection; current cursor if no finer
  location is available. Unknown inline variants point to the tag value.
- `Limit`: record start for pending bytes, opening marker for excessive nesting.
- `Unsupported` is reserved.

Decode errors are terminal, even a type mismatch or a scoped error caught by
the closure. The cursor stays at the failed record start. Later typed steps
repeat the error; callbacks and `finish()` surface it as a parse error. Tokio
distinguishes `AsyncError::Decode` from retryable refill errors (`AsyncError::Io`).

`max_pending` bounds pending input, not dictionary storage, target allocations
or Serde buffering. Repeated references can expand into many owned strings.
Typed decoding and skipping allow 256 open arrays/objects; recursive visitors
also need sufficient stack.

See the [stream tests](tests/serde_stream.rs) for more examples. Run the
[typed benchmarks](benches/strings/typed.rs), including [nested enum cases](benches/strings/typed/dispatch.rs),
with `cargo bench --locked --features serde,tokio --bench au_bench -- typed`.
