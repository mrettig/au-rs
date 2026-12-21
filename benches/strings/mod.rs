use super::streaming::{Checksum, encode};
use super::*;
use au::streaming::{DecodeStatus, StreamDecoder};
use au::string_intern::InternMode::{ForceExplicit, ForceIntern};
use serde_json::{Value, json};
use std::time::Duration;

#[cfg(feature = "serde")]
mod typed;

fn decode<H: ValueHandler>(data: &[u8], handler: H) -> H {
    decode_with_position(data, handler).0
}

fn decode_with_position<H: ValueHandler>(mut data: &[u8], mut handler: H) -> (H, usize) {
    let mut decoder = StreamDecoder::new(4 << 20).unwrap();
    loop {
        while let DecodeStatus::Record(_) = decoder.next_record(&mut handler).unwrap() {}
        if decoder.read_from(&mut data, 64 << 10).unwrap() == 0 {
            break;
        }
    }
    decoder.finish().unwrap();
    (handler, decoder.position())
}

struct Encoding<'a> {
    data: &'a [u8],
    references: Vec<bool>,
}

impl ValueHandler for Encoding<'_> {
    fn on_string_start(&mut self, pos: usize, _: usize) {
        self.references.push(match self.data[pos] {
            0x0a | 0x80..=0xff => true,
            0x05 | 0x20..=0x3f => false,
            tag => panic!("unexpected string tag {tag:#x} at {pos}"),
        });
    }
}

fn check_encoding(data: &[u8], pattern: &[bool], records: usize) {
    let tags = decode(
        data,
        Encoding {
            data,
            references: Vec::new(),
        },
    );
    assert_eq!(tags.references, pattern.repeat(records));
}

#[derive(Default)]
struct Owned<const TREE: bool> {
    scratch: Vec<u8>,
    strings: Vec<String>,
    stack: Vec<(Value, Option<String>)>,
    roots: Vec<Value>,
}

impl<const TREE: bool> Owned<TREE> {
    fn push(&mut self, value: Value) {
        match self.stack.last_mut() {
            Some((Value::Object(map), key)) => {
                if let Some(k) = key.take() {
                    map.insert(k, value);
                } else if let Value::String(k) = value {
                    *key = Some(k);
                }
            }
            Some((Value::Array(items), _)) => items.push(value),
            _ => self.roots.push(value),
        }
    }
}

impl<const TREE: bool> ValueHandler for Owned<TREE> {
    fn on_string_start(&mut self, _: usize, _: usize) {
        self.scratch.clear();
    }
    fn on_string_fragment(&mut self, bytes: &[u8]) {
        self.scratch.extend_from_slice(bytes);
    }
    fn on_string_end(&mut self) {
        let s = String::from_utf8_lossy(&self.scratch).into_owned();
        if TREE {
            self.push(Value::String(s));
        } else {
            self.strings.push(s);
        }
    }

    fn on_object_start(&mut self) {
        if TREE {
            self.stack.push((Value::Object(Default::default()), None));
        }
    }
    fn on_array_start(&mut self) {
        if TREE {
            self.stack.push((Value::Array(Vec::new()), None));
        }
    }
    fn on_object_end(&mut self) {
        if TREE {
            let (value, _) = self.stack.pop().unwrap();
            self.push(value);
        }
    }
    fn on_array_end(&mut self) {
        self.on_object_end();
    }
    fn on_uint(&mut self, _: usize, n: u64) {
        self.push(n.into());
    }
}

pub(super) fn bench_strings(c: &mut Criterion) {
    let mut group = c.benchmark_group("strings");
    group
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .sample_size(10);

    let mut pair = |name: &str, data: &[u8], expected: Vec<&str>| {
        let mut sum = Checksum::default();
        for s in &expected {
            sum.on_string_fragment(s.as_bytes());
        }
        assert_eq!(decode(data, Checksum::default()).0, sum.0);
        assert_eq!(decode(data, Owned::<false>::default()).strings, expected);

        group.bench_function(format!("{name}/checksum"), |b| {
            b.iter(|| decode(data, Checksum::default()).0);
        });
        group.bench_function(format!("{name}/owned"), |b| {
            b.iter(|| decode(data, Owned::<false>::default()).strings);
        });
    };

    // Isolate short dictionary-backed keys and values.
    let fields = [("event", "update"), ("status", "active")];
    let dictionary = encode(2048, |w, _| {
        w.map(|w| {
            for (key, value) in fields {
                w.key(key);
                w.value_str_intern(value, ForceIntern);
            }
        });
    });
    check_encoding(&dictionary, &[true; 4], 2048);
    pair(
        "dictionary",
        &dictionary,
        ["event", "update", "status", "active"].repeat(2048),
    );

    // Vary literal copy sizes through 16 KiB.
    let texts = ["", "東京", &"x".repeat(80), &"y".repeat(16384)];
    let literal = encode(32, |w, _| {
        w.array(|w| {
            for text in texts {
                w.value_str_intern(text, ForceExplicit);
            }
        });
    });
    check_encoding(&literal, &[false; 4], 32);
    pair("literal", &literal, texts.repeat(32));

    // Measure mixed strings alongside nested JSON construction.
    let batch = encode(512, |w, i| {
        w.map(|w| {
            w.kv_u64("sequence", i as u64);
            w.key("items");
            w.array(|w| {
                w.map(|w| {
                    w.key("status");
                    w.value_str_intern("active", ForceIntern);
                    w.key("label");
                    w.value_str_intern(&format!("東京-{i}"), ForceExplicit);
                });
            });
        });
    });
    check_encoding(&batch, &[true, true, true, true, true, false], 512);
    let expected: Vec<_> = (0..512)
        .map(|i| json!({"sequence":i,"items":[{"status":"active","label":format!("東京-{i}")}]}))
        .collect();
    assert_eq!(decode(&batch, Owned::<true>::default()).roots, expected);

    let mut invalid = encode(1, |w, _| {
        w.value_str("!");
    });
    let index = invalid.iter().rposition(|&b| b == b'!').unwrap();
    invalid[index] = 0xff;
    assert_eq!(decode(&invalid, Owned::<false>::default()).strings, ["�"]);
    assert_eq!(
        decode(&invalid, Owned::<true>::default()).roots,
        [json!("�")]
    );

    group.bench_function("batch/owned", |b| {
        b.iter(|| decode(&batch, Owned::<true>::default()).roots);
    });
    group.finish();

    #[cfg(feature = "serde")]
    typed::bench(c, &batch, expected);
}
