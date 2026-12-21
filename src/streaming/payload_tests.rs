use super::*;
use crate::dictionary::Dict;
use DecodeStatus::{NeedMore, Record};
use RecordKind::{DictionaryAdd, DictionaryClear, Value};

const CLEAR: &[u8] = b"C\x61\x0f\n";
const ADD: &[u8] = b"A\x04\0\0\0\x21x\x0f\n";
const REFERENCE: &[u8] = b"V\x04\0\0\0\x04\x0a\0\x0f\n";

struct Ignore;
impl ValueHandler for Ignore {}

impl StreamDecoder {
    fn next_bounded(
        &mut self,
        read: impl for<'de> FnOnce(&mut BufferByteSource<'de>, &'de Dict) -> Result<(), ParseError>,
    ) -> Result<DecodeStatus, ParseError> {
        self.dispatch_bounded(|mut value, dict| {
            read(&mut value, dict)?;
            if !value.remaining().is_empty() {
                return Err(ParseError::new("trailing bytes in value payload"));
            }
            Ok(())
        })
    }
}

fn cleared(limit: usize) -> StreamDecoder {
    let mut stream = StreamDecoder::new(limit).unwrap();
    stream.feed(CLEAR).unwrap();
    assert_eq!(
        stream.next_record(&mut Ignore).unwrap(),
        Record(DictionaryClear)
    );
    stream
}

#[test]
fn truncated_string_cannot_take_terminator_or_next_frame() {
    for tag in [0x21, 0x23] {
        let mut stream = cleared(32);
        let mut first = *b"V\x04\0\0\0\x03\x21\x0f\n";
        first[6] = tag;
        stream.feed(&first).unwrap();
        stream.feed(b"V\x0d\0\0\0\x03\x61\x0f\n").unwrap();

        let error = stream
            .next_bounded(|source, _| crate::decoder::parse_value(source, &mut Ignore, 0))
            .unwrap_err();

        assert!(error.message().contains("not enough data"));
        assert!(!error.is_incomplete());
        assert_eq!(stream.position(), CLEAR.len());
        assert_eq!(stream.pending(), 18);
    }
}

#[test]
fn trailing_payload_is_rejected_without_advancing() {
    let mut stream = cleared(16);
    stream.feed(b"V\x04\0\0\0\x04\x61\x62\x0f\n").unwrap();

    let error = stream.next_bounded(|source, _| source.skip(1)).unwrap_err();

    assert_eq!(error.message(), "trailing bytes in value payload");
    assert_eq!(stream.position(), CLEAR.len());
    assert_eq!(stream.finish().unwrap_err().message(), error.message());
}

#[test]
fn callback_can_consume_terminator_then_fail_without_replay() {
    struct Bytes(Vec<u8>);
    impl ValueHandler for Bytes {
        fn on_string_fragment(&mut self, fragment: &[u8]) {
            self.0.extend(fragment);
        }
    }
    let mut bytes = Bytes(Vec::new());
    let mut stream = cleared(32);
    stream.feed(b"V\x04\0\0\0\x03\x22\x0f\n").unwrap();

    let error = stream.next_record(&mut bytes).unwrap_err();
    let retry = stream.next_record(&mut bytes).unwrap_err();

    assert_eq!(bytes.0, b"\x0f\n");
    assert_eq!(error.message(), "Unexpected EOF, expected 0x0f");
    assert_eq!(retry.message(), error.message());
    assert!(!error.is_incomplete());
    assert_eq!(stream.position(), CLEAR.len());
}

#[test]
fn split_terminator_at_exact_limit_preserves_absolute_payload_position() {
    let mut stream = cleared(REFERENCE.len());
    stream.feed(ADD).unwrap();
    stream.feed(&REFERENCE[..1]).unwrap();
    let mut seen = Vec::new();
    let mut read = |source: &mut BufferByteSource, dict: &Dict| {
        seen.push((source.pos(), dict.at(0)?.to_vec()));
        source.skip(2)
    };

    let add = stream.next_bounded(&mut read).unwrap();
    // Back-reference the preceding add, rather than a clear.
    stream.feed(b"\x09\0\0\0\x04\x0a\0\x0f").unwrap();
    let partial = stream.next_bounded(&mut read).unwrap();
    let accepted = stream.feed(b"\nV").unwrap();
    let value = stream.next_bounded(read).unwrap();

    assert_eq!(add, Record(DictionaryAdd));
    assert_eq!(partial, NeedMore);
    assert_eq!(accepted, 1);
    assert_eq!(value, Record(Value));
    assert_eq!(seen, [(CLEAR.len() + ADD.len() + 6, b"x".to_vec())]);
    assert_eq!(stream.pending(), 0);
}

#[test]
fn bad_backref_fails_before_payload_dispatch() {
    let mut stream = cleared(16);
    stream.feed(b"V\x05\0\0\0\x03\x61\x0f\n").unwrap();

    let error = stream.next_bounded(|_, _| unreachable!()).unwrap_err();

    assert!(error.message().contains("wrong backref"));
    assert_eq!(stream.position(), CLEAR.len());
}

#[test]
fn clear_invalidates_previous_index() {
    let mut stream = cleared(32);
    stream.feed(ADD).unwrap();
    stream.feed(CLEAR).unwrap();
    stream.feed(REFERENCE).unwrap();
    let read = |source: &mut BufferByteSource, dict: &Dict| {
        source.skip(1)?;
        dict.at(source.next_byte().unwrap() as usize)?;
        Ok(())
    };

    let add = stream.next_bounded(read).unwrap();
    let clear = stream.next_bounded(read).unwrap();
    let error = stream.next_bounded(read).unwrap_err();

    assert_eq!(add, Record(DictionaryAdd));
    assert_eq!(clear, Record(DictionaryClear));
    assert!(error.message().contains("index 0 out of range"));
}
