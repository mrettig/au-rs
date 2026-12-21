//! Incremental AU decoding with bounded input buffering.
//!
//! Feed bytes, then call [`StreamDecoder::next_record`] until it returns
//! [`DecodeStatus::NeedMore`]. Only complete records reach the real handler;
//! callbacks are never replayed after a partial refill. Complete but malformed
//! values can emit callbacks before failing, as with `parse_record`; an error
//! latches the decoder to prevent retrying those callbacks.
//!
//! Input storage is reused and bounded by the configured maximum pending record size,
//! independently of dictionary-clear intervals. Dictionary strings are owned and
//! can grow independently. A whole record must fit; this is not fragment-level
//! value parsing.
//!
//! Framing resumes at record-relative offsets across refills, compaction and
//! cancelled reads. The framer retries split length prefixes but scans each
//! complete dictionary entry header only once.

use std::io::{self, Read};

use crate::byte_source::BufferByteSource;
use crate::decoder::{FrameState, parse_record};
use crate::dictionary::Dictionary;
#[cfg(feature = "serde")]
use crate::error::DecodeError;
use crate::error::ParseError;
use crate::handler::ValueHandler;
use crate::record_handler::AuRecordHandler;

#[cfg(feature = "tokio")]
pub mod tokio;

#[cfg(test)]
mod payload_tests;

fn parse_with_scratch(
    source: &mut BufferByteSource,
    dictionary: &mut Dictionary,
    scratch: &mut Vec<u8>,
    handler: &mut impl ValueHandler,
) -> Result<bool, ParseError> {
    let mut records = AuRecordHandler::with_scratch(dictionary, handler, std::mem::take(scratch));
    let result = parse_record(source, &mut records);
    *scratch = records.into_scratch();
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    Header,
    DictionaryClear,
    DictionaryAdd,
    Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum DecodeStatus {
    Record(RecordKind),
    NeedMore,
}

/// One complete AU record, or a request for more input without advancing.
#[cfg(feature = "serde")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum Step<T> {
    Header,
    DictionaryClear,
    DictionaryAdd,
    Value(T),
    NeedMore,
}

/// A bounded AU payload lent by [`StreamDecoder::next_scoped`].
#[cfg(feature = "serde")]
pub struct Value<'de> {
    enum_tag: Option<&'static str>,
    source: BufferByteSource<'de>,
    dict: &'de crate::dictionary::Dict,
    validation: Validation,
}

#[cfg(feature = "serde")]
enum Validation {
    Unread,
    Valid,
    Failed(DecodeError),
}

#[cfg(feature = "serde")]
impl<'de> Value<'de> {
    /// Decode from the beginning. Inline and dictionary borrows remain valid
    /// across subsequent passes. After an error all calls return that error.
    pub fn deserialize<T: serde::Deserialize<'de>>(&mut self) -> Result<T, DecodeError> {
        if let Validation::Failed(error) = &self.validation {
            return Err(error.clone());
        }
        let start = self.source.pos();
        let source = BufferByteSource::with_offset(self.source.remaining(), start);
        let result = crate::decoder::deserialize(source, self.dict, self.enum_tag)
            .map_err(|error| DecodeError::from_parse(error, start));
        self.validation = match &result {
            Ok(_) => Validation::Valid,
            Err(error) => Validation::Failed(error.clone()),
        };
        result
    }
}

/// Incrementally decodes AU records while retaining dictionary state across refills.
///
/// # Internally tagged enums (`serde` feature)
///
/// For records like `{"kind":"Note","text":"hello"}`, chain
/// `.with_enum_tag("kind")` after `StreamDecoder::new(max_pending)?` and
/// derive `Deserialize` **without `#[serde(tag = "kind")]`**. AU reads the
/// variant fields directly, avoiding Serde's temporary payload buffer and
/// preserving native `au::Timestamp` markers.
#[cfg_attr(feature = "serde", doc = "See [`Self::with_enum_tag`] for an example.")]
pub struct StreamDecoder {
    #[cfg(feature = "serde")]
    enum_tag: Option<&'static str>,
    // Length tracks initialized storage; only input[cursor..end] is pending.
    input: Vec<u8>,
    cursor: usize,
    end: usize,
    offset: usize,
    max_pending: usize,
    peak_capacity: usize,
    frame: FrameState,
    #[cfg(test)]
    entry_headers: usize,
    dictionary: Dictionary,
    scratch: Vec<u8>,
    failure: Option<ParseError>,
}

/// A writable refill reservation from [`StreamDecoder::prepare_read`].
///
/// Only [`commit`](Self::commit) appends input. Dropping this reservation without
/// committing discards all writes, preserving previously buffered partial records.
/// Keep it local to a single read/poll; do not retain it across `Pending`.
#[must_use = "write and commit successful bytes, or drop to discard the refill"]
pub struct RefillBuffer<'a> {
    allowance: &'a mut [u8],
    end: &'a mut usize,
}

impl RefillBuffer<'_> {
    /// Initialized writable bytes with unspecified contents, possibly previous
    /// input or abandoned writes. Overwrite every byte you commit.
    pub fn buffer(&mut self) -> &mut [u8] {
        self.allowance
    }

    /// Append the first `n` bytes written by a successful read.
    ///
    /// Consumes the reservation and discards the unused suffix. A count larger
    /// than the allowance returns `InvalidInput` and discards the entire refill.
    /// Zero commits nothing; it does not mark final EOF or reset the dictionary.
    pub fn commit(self, n: usize) -> io::Result<()> {
        if n > self.allowance.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read count exceeds refill allowance",
            ));
        }
        *self.end += n;
        Ok(())
    }
}

impl StreamDecoder {
    /// `max_pending` limits input bytes, not dictionary or decoded-value memory.
    /// It must be positive. Refill chunk sizes are chosen separately by callers.
    ///
    /// Ordinary derived enums default to external tagging. For internally
    /// tagged records, specify the field that identifies the variant.
    #[cfg_attr(feature = "serde", doc = "See [`Self::with_enum_tag`].")]
    pub fn new(max_pending: usize) -> Result<Self, ParseError> {
        if max_pending == 0 {
            return Err(invalid_limit());
        }
        Ok(Self {
            #[cfg(feature = "serde")]
            enum_tag: None,
            input: Vec::new(),
            cursor: 0,
            end: 0,
            offset: 0,
            max_pending,
            peak_capacity: 0,
            frame: FrameState::Start,
            #[cfg(test)]
            entry_headers: 0,
            dictionary: Dictionary::new(),
            scratch: Vec::new(),
            failure: None,
        })
    }

    #[must_use]
    pub const fn position(&self) -> usize {
        self.offset + self.cursor
    }

    #[must_use]
    pub const fn pending(&self) -> usize {
        self.end - self.cursor
    }

    /// High-water input allocation; excludes dictionary and handler storage.
    #[must_use]
    pub const fn peak_capacity(&self) -> usize {
        self.peak_capacity
    }

    fn compact(&mut self) {
        if self.cursor != 0 {
            self.input.copy_within(self.cursor..self.end, 0);
            self.end -= self.cursor;
            self.offset += self.cursor;
            self.cursor = 0;
        }
    }

    fn reserve(&mut self, needed: usize) {
        if needed > self.input.capacity() {
            let target = needed
                .max(self.input.capacity().saturating_mul(2))
                .min(self.max_pending);
            self.input.reserve_exact(target - self.input.len());
            self.peak_capacity = self.peak_capacity.max(self.input.capacity());
        }
    }

    /// Append as many bytes as fit, returning the number accepted. Drain records
    /// before retrying any unaccepted suffix. Does not invoke callbacks.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<usize, ParseError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        self.compact();
        let n = bytes.len().min(self.max_pending - self.end);
        let end = self.end + n;
        self.offset.checked_add(end).ok_or_else(overflow)?;
        self.reserve(end);
        let reused = n.min(self.input.len() - self.end);
        self.input[self.end..self.end + reused].copy_from_slice(&bytes[..reused]);
        self.input.extend_from_slice(&bytes[reused..n]);
        self.end = end;
        Ok(n)
    }

    /// Read at most `chunk_size` bytes directly into reusable input storage.
    /// A zero read is temporary EOF; the caller decides when to call `finish`.
    /// Drain records before refilling. A full buffer must be processed first.
    pub fn read_from(&mut self, reader: &mut impl Read, chunk_size: usize) -> io::Result<usize> {
        let mut refill = self.prepare_read(chunk_size)?;
        let n = reader.read(refill.buffer())?;
        refill.commit(n)?;
        Ok(n)
    }

    /// Reserve up to `chunk_size` initialized bytes for a direct read.
    /// Contents are unspecified and may include previous input or abandoned
    /// writes. Overwrite every byte you commit.
    ///
    /// Drain [`next_record`](Self::next_record) to [`DecodeStatus::NeedMore`]
    /// before refilling. Consumed bytes are compacted without changing absolute
    /// stream/callback positions; partial bytes and the dictionary are retained.
    /// The allowance is capped by the remaining input limit. Zero chunk size or
    /// a full buffer returns `InvalidInput`; latched parse errors are returned too.
    ///
    /// Commit only the count from a successful read. Drop the reservation on
    /// error or `Pending`, even if the source wrote into the slice. A zero
    /// read is temporary EOF: the caller decides when to call [`finish`](Self::finish).
    /// The source/runtime must register a real wakeup before returning `Pending`;
    /// the decoder provides neither readiness notifications nor follow polling.
    ///
    /// A custom runtime adapter needs only this API and `next_record`:
    ///
    /// ```
    /// use au::{handler::ValueHandler, streaming::{DecodeStatus, StreamDecoder}};
    /// use std::{io, task::{Context, Poll}};
    ///
    /// // Replace with your runtime's reader trait; no framework is required.
    /// trait PollRead {
    ///     fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8])
    ///         -> Poll<io::Result<usize>>;
    /// }
    ///
    /// fn poll_next_record(
    ///     decoder: &mut StreamDecoder, source: &mut impl PollRead,
    ///     cx: &mut Context<'_>, handler: &mut impl ValueHandler,
    /// ) -> Poll<io::Result<DecodeStatus>> {
    ///     loop {
    ///         match decoder.next_record(handler).map_err(io::Error::other)? {
    ///             record @ DecodeStatus::Record(_) => return Poll::Ready(Ok(record)),
    ///             DecodeStatus::NeedMore => {}
    ///         }
    ///         let mut refill = decoder.prepare_read(8192)?;
    ///         let n = match source.poll_read(cx, refill.buffer()) {
    ///             Poll::Pending => return Poll::Pending, // reservation drops
    ///             Poll::Ready(result) => result?,        // drops on error too
    ///         };
    ///         refill.commit(n)?;
    ///         if n == 0 { return Poll::Ready(Ok(DecodeStatus::NeedMore)); }
    ///     }
    /// }
    /// ```
    pub fn prepare_read(&mut self, chunk_size: usize) -> io::Result<RefillBuffer<'_>> {
        if let Some(error) = &self.failure {
            return Err(io::Error::other(error.clone()));
        }
        self.compact();
        let n = chunk_size.min(self.max_pending - self.end);
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero refill allowance",
            ));
        }
        let limit = self.end + n;
        self.offset
            .checked_add(limit)
            .ok_or_else(|| io::Error::other("stream position overflow"))?;
        if limit > self.input.len() {
            self.reserve(limit);
            self.input.resize(limit, 0);
        }
        Ok(RefillBuffer {
            allowance: &mut self.input[self.end..limit],
            end: &mut self.end,
        })
    }

    /// Decode at most one framed record. Every callback position is absolute in
    /// the decompressed stream, including after compaction or concatenated H/C.
    pub fn next_record(
        &mut self,
        handler: &mut impl ValueHandler,
    ) -> Result<DecodeStatus, ParseError> {
        self.next_record_with(|source, dictionary, scratch| {
            parse_with_scratch(source, dictionary, scratch, handler)
        })
    }

    /// Decode one record, returning an owned value only after full validation.
    /// For borrowed fields use [`Self::next_scoped`]. For enum objects with a
    /// discriminator field see [`Self::with_enum_tag`].
    /// Drain to [`Step::NeedMore`] before refilling or checking [`Self::finish`].
    /// Errors latch across APIs and leave the cursor at the failed record.
    /// Side effects of custom visitors cannot be rolled back.
    ///
    /// ```
    /// use au::streaming::{Step, StreamDecoder};
    /// #[derive(serde::Deserialize)]
    /// struct Event { kind: String }
    ///
    /// let mut bytes = Vec::new();
    /// au::encoder::AuEncoder::new().encode(
    ///     |w| { w.map(|w| { w.kv_str("kind", "login"); }); },
    ///     |dict, record| {
    ///         bytes.extend_from_slice(dict);
    ///         bytes.extend_from_slice(record);
    ///         dict.len() + record.len()
    ///     },
    /// );
    /// let mut input = bytes.as_slice();
    /// let mut decoder = StreamDecoder::new(16 << 20)?;
    /// let mut kinds = Vec::new();
    /// loop {
    ///     match decoder.next_deserialized::<Event>()? {
    ///         Step::Value(event) => kinds.push(event.kind),
    ///         Step::Header | Step::DictionaryClear | Step::DictionaryAdd => continue,
    ///         Step::NeedMore => {
    ///             if decoder.read_from(&mut input, 64 << 10)? == 0 {
    ///                 decoder.finish()?; // finite input
    ///                 break;
    ///             }
    ///         }
    ///     }
    /// }
    /// assert_eq!(kinds, ["login"]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[cfg(feature = "serde")]
    pub fn next_deserialized<T: serde::de::DeserializeOwned>(
        &mut self,
    ) -> Result<Step<T>, DecodeError> {
        let tag = self.enum_tag;
        self.next_typed(|source, dict| crate::decoder::deserialize(source, dict, tag))
    }

    /// Select enum variants by a field inside each object. For example,
    /// `with_enum_tag("kind")` reads `{"kind":"Note","text":"hello"}` instead
    /// of the default `{"Note":{"text":"hello"}}`. Derive `Deserialize` without
    /// `#[serde(tag)]`. Use struct variants or newtypes wrapping structs.
    /// Strings still name unit variants.
    ///
    /// ```
    /// use au::streaming::StreamDecoder;
    /// #[derive(serde::Deserialize)]
    /// enum Event {
    ///     Note { text: String },
    /// }
    /// let mut decoder = StreamDecoder::new(1 << 20)?.with_enum_tag("kind");
    /// // In the read loop, after supplying input:
    /// let step = decoder.next_deserialized::<Event>()?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// This replaces external tagging for object-form enums, with no fallback.
    /// Unlike `#[serde(tag = "kind")]`, direct decoding avoids allocating a
    /// temporary Serde payload buffer and preserves native [`crate::Timestamp`] markers.
    ///
    /// Choose one field name per decoder for owned and scoped reads, including
    /// nested enums. AU looks for exactly one string field with that name in
    /// any position; it never infers another name. Putting the field first
    /// avoids rescanning. Serde sees the remaining fields in wire order.
    ///
    /// For an enum with a different field name, use e.g. `#[serde(tag = "type")]`.
    /// Serde buffers that payload, so nested enums in it may miss this setting.
    /// Buffered fields lose marker identity and cannot decode as [`crate::Timestamp`].
    #[cfg(feature = "serde")]
    #[must_use]
    pub const fn with_enum_tag(mut self, tag: &'static str) -> Self {
        self.enum_tag = Some(tag);
        self
    }

    /// Inspect one complete value, or return a metadata step or `NeedMore`
    /// without calling `inspect`. Each successful pass validates the entire
    /// payload. An untouched value is validated with [`serde::de::IgnoredAny`].
    /// The first decode error latches even if `inspect` suppresses it.
    /// Stage side effects until the step succeeds, including the terminator.
    ///
    /// ```
    /// use au::streaming::{Step, StreamDecoder};
    /// let mut decoder = StreamDecoder::new(1024)?;
    /// decoder.feed(b"C\x61\x0f\nV\x04\0\0\0\x04\x21x\x0f\n")?;
    /// assert_eq!(decoder.next_scoped(|_| Ok(()))?, Step::DictionaryClear);
    /// let step = decoder.next_scoped(|v| {
    ///     let name: &str = v.deserialize()?;
    ///     if name == "x" {
    ///         v.deserialize::<String>().map(Some) // second pass, owned result
    ///     } else {
    ///         Ok(None) // validated skip
    ///     }
    /// })?;
    /// assert_eq!(step, Step::Value(Some(String::from("x"))));
    /// assert_eq!(decoder.next_scoped(|_| Ok(()))?, Step::NeedMore);
    /// decoder.finish()?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// Borrowed data cannot escape the scope:
    /// ```compile_fail
    /// use au::streaming::StreamDecoder;
    /// let mut decoder = StreamDecoder::new(1024).unwrap();
    /// let escaped = decoder.next_scoped(|v| v.deserialize::<&str>());
    /// ```
    ///
    /// The decoder cannot be refilled during inspection:
    /// ```compile_fail
    /// use au::streaming::StreamDecoder;
    /// let mut decoder = StreamDecoder::new(1024).unwrap();
    /// let step = decoder.next_scoped(|v| {
    ///     let text = v.deserialize::<&str>()?;
    ///     decoder.feed(b"more").unwrap();
    ///     Ok(text.len())
    /// });
    /// ```
    #[cfg(feature = "serde")]
    pub fn next_scoped<R>(
        &mut self,
        inspect: impl for<'de> FnOnce(&mut Value<'de>) -> Result<R, DecodeError>,
    ) -> Result<Step<R>, DecodeError> {
        let enum_tag = self.enum_tag;
        self.next_typed(|source, dict| {
            let mut payload = Value {
                enum_tag,
                source,
                dict,
                validation: Validation::Unread,
            };
            let result = inspect(&mut payload);
            if let Validation::Failed(error) = payload.validation {
                return Err(error.into_parse());
            }
            let result = result.map_err(DecodeError::into_parse)?;
            if let Validation::Unread = payload.validation {
                crate::decoder::deserialize::<serde::de::IgnoredAny>(
                    payload.source,
                    dict,
                    enum_tag,
                )?;
            }
            Ok(result)
        })
    }

    #[cfg(feature = "serde")]
    fn next_typed<R>(
        &mut self,
        read: impl for<'de> FnOnce(
            BufferByteSource<'de>,
            &'de crate::dictionary::Dict,
        ) -> Result<R, ParseError>,
    ) -> Result<Step<R>, DecodeError> {
        let mut value = None;
        let status = self
            .dispatch_bounded(|source, dict| {
                value = Some(read(source, dict)?);
                Ok(())
            })
            .map_err(|error| DecodeError::from_parse(error, self.position()))?;
        Ok(match status {
            DecodeStatus::NeedMore => Step::NeedMore,
            DecodeStatus::Record(RecordKind::Header) => Step::Header,
            DecodeStatus::Record(RecordKind::DictionaryClear) => Step::DictionaryClear,
            DecodeStatus::Record(RecordKind::DictionaryAdd) => Step::DictionaryAdd,
            DecodeStatus::Record(RecordKind::Value) => {
                Step::Value(value.expect("value record dispatched"))
            }
        })
    }

    #[cfg(any(test, feature = "serde"))]
    fn dispatch_bounded(
        &mut self,
        read: impl for<'de> FnOnce(
            BufferByteSource<'de>,
            &'de crate::dictionary::Dict,
        ) -> Result<(), ParseError>,
    ) -> Result<DecodeStatus, ParseError> {
        struct Metadata;
        impl ValueHandler for Metadata {}

        self.next_record_with(|source, dictionary, scratch| {
            if source.peek() != Some(b'V') {
                return parse_with_scratch(source, dictionary, scratch, &mut Metadata);
            }
            let offset = source.pos();
            source.next_byte();
            crate::decoder::parse_value_record(source, |backref, len, source| {
                let dict = dictionary
                    .find_dictionary_ref(offset, backref)
                    .map_err(|e| e.at(offset + 1))?;
                let start = source.pos();
                read(
                    BufferByteSource::with_offset(source.read_bytes(len)?, start),
                    dict,
                )
            })
        })
    }

    fn next_record_with(
        &mut self,
        dispatch: impl FnOnce(
            &mut BufferByteSource,
            &mut Dictionary,
            &mut Vec<u8>,
        ) -> Result<bool, ParseError>,
    ) -> Result<DecodeStatus, ParseError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let result = self.decode_record(dispatch);
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }

    fn decode_record(
        &mut self,
        dispatch: impl FnOnce(
            &mut BufferByteSource,
            &mut Dictionary,
            &mut Vec<u8>,
        ) -> Result<bool, ParseError>,
    ) -> Result<DecodeStatus, ParseError> {
        let bytes = &self.input[self.cursor..self.end];
        let offset = self.position();
        let Some(frame_len) = self.frame.scan(
            bytes,
            self.max_pending,
            offset,
            #[cfg(test)]
            &mut self.entry_headers,
        )?
        else {
            return Ok(DecodeStatus::NeedMore);
        };
        let mut source = BufferByteSource::with_offset(&bytes[..frame_len], offset);
        let result = dispatch(&mut source, &mut self.dictionary, &mut self.scratch);
        // A short read inside a complete record cannot be repaired by appending.
        result.map_err(ParseError::terminal)?;
        if source.consumed() != frame_len {
            return Err(mismatch());
        }
        self.cursor += frame_len;
        self.frame = FrameState::Start;
        let kind = match bytes[0] {
            b'H' => RecordKind::Header,
            b'C' => RecordKind::DictionaryClear,
            b'A' => RecordKind::DictionaryAdd,
            _ => RecordKind::Value,
        };
        Ok(DecodeStatus::Record(kind))
    }

    /// Validate final EOF after draining records to `NeedMore`. Does not latch
    /// EOF: a live caller may append more data even after this check fails.
    pub fn finish(&self) -> Result<(), ParseError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if self.pending() != 0 {
            return Err(trailing(self));
        }
        Ok(())
    }
}

#[test]
fn dictionary_framing_scans_each_complete_header_once() {
    use DecodeStatus::{NeedMore, Record};
    use RecordKind::{DictionaryAdd, DictionaryClear, Value};

    struct Strings(Vec<u8>);
    impl ValueHandler for Strings {
        fn on_string_fragment(&mut self, fragment: &[u8]) {
            self.0.extend(fragment);
        }
    }

    let clear = b"C\x61\x0f\n";
    let mut add = b"A\x04\0\0\0\x22\x0f\n".to_vec();
    add.extend(b"\x21a".repeat(64));
    add.extend(b"\x05\x80\x01");
    add.extend([b'x'; 128]);
    add.extend(b"\x0f\n");

    // Reference entries 0 and 65 in the dictionary at offset zero.
    let mut value = vec![b'V'];
    value.extend(((clear.len() + add.len()) as u32).to_le_bytes());
    value.extend(b"\x08\x0b\x0a\0\x0a\x41\x0c\x0f\n");

    for size in 1..=add.len() {
        let mut decoder = StreamDecoder::new(512).unwrap();
        let mut strings = Strings(Vec::new());
        decoder.feed(clear).unwrap();

        for (i, chunk) in add.chunks(size).enumerate() {
            decoder.feed(chunk).unwrap();
            let mut next = || decoder.next_record(&mut strings).unwrap();
            if i == 0 {
                assert_eq!(next(), Record(DictionaryClear));
            }
            if (i + 1) * size >= add.len() {
                assert_eq!(next(), Record(DictionaryAdd));
                break;
            }

            assert_eq!(next(), NeedMore);
            // Compact the consumed clear and cancel a partially written refill.
            decoder.prepare_read(8).unwrap().buffer().fill(0xff);
            assert_eq!(decoder.next_record(&mut strings).unwrap(), NeedMore);
            assert_eq!(decoder.position(), clear.len());
        }

        assert_eq!(decoder.entry_headers, 66, "chunk size {size}");
        decoder.feed(&value).unwrap();
        assert_eq!(decoder.next_record(&mut strings).unwrap(), Record(Value));
        assert_eq!(strings.0, [b"\x0f\n".as_slice(), &[b'x'; 128]].concat());
        decoder.finish().unwrap();
    }
}

#[test]
fn reservations_reuse_initialized_storage_without_clearing() {
    let mut decoder = StreamDecoder::new(16).unwrap();
    decoder.prepare_read(8).unwrap().buffer().fill(0xab);

    for size in [4, 8, 12, 8] {
        decoder.prepare_read(size).unwrap().commit(0).unwrap();
        assert_eq!(&decoder.input[..8], &[0xab; 8]);
    }

    assert_eq!(decoder.input.len(), 12);
    decoder.finish().unwrap();
}

#[cold]
fn invalid_limit() -> ParseError {
    ParseError::new("maximum pending record size must be positive")
}

#[cold]
fn overflow() -> ParseError {
    ParseError::new("stream position overflow")
}

#[cold]
fn mismatch() -> ParseError {
    ParseError::new("record length does not match frame")
}

#[cold]
fn trailing(decoder: &StreamDecoder) -> ParseError {
    ParseError::incomplete(format!(
        "{} trailing bytes after the last complete record at offset {}",
        decoder.pending(),
        decoder.position()
    ))
}
