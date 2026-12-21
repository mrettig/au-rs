//! Malformed-input tests: crafted/hostile byte streams must surface a
//! `ParseError`, never panic (arithmetic under/overflow, out-of-range slicing).
//!
//! These guard the decode path against attacker-controlled lengths and
//! backrefs. In debug builds `overflow-checks` are on, so a regression here
//! turns straight into a panic and fails the test.

mod common;

use au::byte_source::BufferByteSource;
use au::decoder::{parse_stream, parse_value};
use au::dictionary::Dictionary;
use au::error::ParseError;
use au::handler::{RecordHandler, ValueHandler};
use au::record_handler::AuRecordHandler;
use au::streaming::{DecodeStatus, RecordKind, StreamDecoder};
use common::StringCollectingJsonHandler;

/// Run the decoder over raw bytes without requiring a header, so a single
/// crafted record can be fed in as the first record (its start-of-record is 0).
fn parse(bytes: &[u8]) -> Result<(), ParseError> {
    let mut source = BufferByteSource::new(bytes);
    let mut dictionary = Dictionary::new();
    let mut handler = StringCollectingJsonHandler::new();
    let mut record_handler = AuRecordHandler::new(&mut dictionary, &mut handler);
    parse_stream(&mut source, &mut record_handler, false)
}

// ---- byte_source: length additions must not overflow usize ----

#[test]
fn read_bytes_huge_len_errors_without_overflow() {
    let mut source = BufferByteSource::new(b"abc");
    // Advance so pos > 0: `pos + usize::MAX` would overflow the addition.
    assert_eq!(source.next_byte(), Some(b'a'));
    assert!(source.read_bytes(usize::MAX).is_err());
    // Position is unchanged by the failed read, so subsequent reads still work.
    assert_eq!(source.read_bytes(2).unwrap(), b"bc");
}

#[test]
fn skip_huge_len_errors_without_overflow() {
    let mut source = BufferByteSource::new(b"abc");
    assert_eq!(source.next_byte(), Some(b'a'));
    assert!(source.skip(usize::MAX).is_err());
    assert_eq!(source.pos(), 1);
}

// ---- dictionary: backref larger than the position must not underflow ----

#[test]
fn find_dictionary_ref_backref_before_start_errors() {
    let dict = Dictionary::new();
    // sor - rel_dict_pos would underflow (0 - 1); expect an error, not a panic.
    assert!(dict.find_dictionary_ref(0, 1).is_err());
    assert!(dict.find_dictionary_ref(10, u32::MAX as usize).is_err());
}

#[test]
fn find_dictionary_backref_before_start_errors() {
    let mut dict = Dictionary::new();
    assert!(dict.find_dictionary(0, 1).is_err());
    assert!(dict.find_dictionary(10, u32::MAX as usize).is_err());
}

// ---- decoder: 'V' record length shorter than its 2-byte terminator ----

#[test]
fn value_record_len_zero_errors() {
    // 'V', 4-byte backref = 0, varint len = 0. `len - 2` would underflow.
    let bytes = [b'V', 0, 0, 0, 0, 0x00];
    assert!(parse(&bytes).is_err());
}

#[test]
fn value_record_len_one_errors() {
    // 'V', 4-byte backref = 0, varint len = 1. `len - 2` would underflow.
    let bytes = [b'V', 0, 0, 0, 0, 0x01];
    assert!(parse(&bytes).is_err());
}

/// A string record declaring an absurd length must not over-allocate or panic:
/// the length is only a capacity hint, and the actual bytes arrive (bounds
/// checked) as fragments. Found by the `parse_stream` fuzz target.
#[test]
fn string_start_with_huge_len_does_not_over_allocate() {
    let mut dictionary = Dictionary::new();
    let mut inner = StringCollectingJsonHandler::new();
    let mut rh = AuRecordHandler::new(&mut dictionary, &mut inner);
    // usize::MAX as a declared length: a `reserve(len)` would panic with
    // "capacity overflow"; the capped `try_reserve` must not.
    rh.on_string_start(0, usize::MAX);
    rh.on_string_fragment(b"hello");
    rh.on_string_end();
}

#[derive(Default)]
struct Events(String);

impl ValueHandler for Events {
    fn on_array_start(&mut self) {
        self.0.push('[');
    }
    fn on_array_end(&mut self) {
        self.0.push(']');
    }
    fn on_object_start(&mut self) {
        self.0.push('{');
    }
    fn on_object_end(&mut self) {
        self.0.push('}');
    }
    fn on_null(&mut self, _: usize) {
        self.0.push('n');
    }
    fn on_string_start(&mut self, _: usize, _: usize) {
        self.0.push('s');
    }
}

fn check_failure(clears: usize, record: &[u8], reason: &str, prefix: &str) {
    let mut bytes = b"Ca\x0f\n".repeat(clears);
    bytes.extend_from_slice(record);
    let mut dict = Dictionary::new();
    let mut events = Events::default();
    let mut handler = AuRecordHandler::new(&mut dict, &mut events);
    let err = parse_stream(&mut BufferByteSource::new(&bytes), &mut handler, false).unwrap_err();
    assert!(err.message().contains(reason), "{err}");
    assert_eq!(events.0, prefix);

    let mut decoder = StreamDecoder::new(128).unwrap();
    decoder.feed(&bytes).unwrap();
    let mut events = Events::default();
    for _ in 0..clears {
        assert_eq!(
            decoder.next_record(&mut events).unwrap(),
            DecodeStatus::Record(RecordKind::DictionaryClear)
        );
    }
    for _ in 0..2 {
        let failure = decoder.next_record(&mut events).unwrap_err();
        assert_eq!(failure.message(), err.message());
        assert_eq!(events.0, prefix);
        assert_eq!(decoder.position(), clears * 4);
    }
}

#[test]
fn unresolved_backrefs_fail_in_both_decoders() {
    for (tag, tail) in [(b'V', b"\x03\0\x0f\n"), (b'A', b"!x\x0f\n")] {
        let mut record = vec![tag, 0, 0, 0, 0];
        record.extend_from_slice(tail);
        check_failure(0, &record, "no dictionary", "");
        record[1] = 8;
        check_failure(1, &record, "exceeds start-of-record 4", "");
        check_failure(2, &record, "start-of-record = 8", ""); // evicted
    }
}

#[test]
fn missing_indices_stop_callbacks_at_the_reference() {
    for reference in [&b"\x81"[..], b"\x0a\x01"] {
        for (before, after, events) in [
            (&b""[..], &b""[..], ""),
            (b"\x0d", b"\0\x0e", "{"),
            (b"\x0b\0", b"\0\x0c", "[n"),
        ] {
            let payload = [before, reference, after, b"\x0f\n"].concat();
            let mut record = vec![b'V', 4, 0, 0, 0, u8::try_from(payload.len()).unwrap()];
            record.extend(payload);
            let reason = format!("offset {}: Dictionary reference index 1", 10 + before.len());
            check_failure(1, &record, &reason, events);
        }
    }
}

#[test]
fn replayed_add_targets_only_the_referenced_generation_once() {
    let mut dict = Dictionary::with_max_dicts(2);
    dict.clear(0);
    dict.clear(100);
    let mut events = Events::default();
    let mut handler = AuRecordHandler::new(&mut dict, &mut events);
    for _ in 0..2 {
        let mut source = BufferByteSource::with_offset(b"A\x04\0\0\0!x!y\x0f\n", 4);
        parse_stream(&mut source, &mut handler, false).unwrap();
    }
    let old = dict.find_dictionary_ref(4, 4).unwrap();
    assert_eq!(old.size(), 2);
    assert_eq!(old.at(0).unwrap(), b"x");
    assert_eq!(old.at(1).unwrap(), b"y");
    assert_eq!(dict.find_dictionary_ref(100, 0).unwrap().size(), 0);
}

#[test]
fn inline_and_interned_keys_and_values_preserve_bytes() {
    #[derive(Default)]
    struct Strings(Vec<(usize, Vec<u8>)>);
    impl ValueHandler for Strings {
        fn on_string_start(&mut self, _: usize, len: usize) {
            self.0.push((len, Vec::new()));
        }
        fn on_string_fragment(&mut self, fragment: &[u8]) {
            self.0.last_mut().unwrap().1.extend_from_slice(fragment);
        }
    }

    let key = b"\xff\0\xc3\xa9";
    let value = b"\xe2\x82\xac\0\xff";
    let pair = [&b"\x24"[..], key, b"\x25", value].concat();
    let expected = [(key.len(), key.to_vec()), (value.len(), value.to_vec())];
    for fields in [pair.as_slice(), b"\x80\x81"] {
        let mut bytes = b"Ca\x0f\nA\x04\0\0\0".to_vec();
        bytes.extend_from_slice(&pair);
        bytes.extend_from_slice(b"\x0f\n");
        let backref = u32::try_from(bytes.len() - 4).unwrap();
        bytes.push(b'V');
        bytes.extend_from_slice(&backref.to_le_bytes());
        bytes.extend([u8::try_from(fields.len() + 4).unwrap(), 0x0d]);
        bytes.extend_from_slice(fields);
        bytes.extend_from_slice(b"\x0e\x0f\n");

        let mut dict = Dictionary::new();
        let mut buffered = Strings::default();
        let mut handler = AuRecordHandler::new(&mut dict, &mut buffered);
        parse_stream(&mut BufferByteSource::new(&bytes), &mut handler, false).unwrap();
        assert_eq!(buffered.0, expected);

        let mut decoder = StreamDecoder::new(128).unwrap();
        let mut streamed = Strings::default();
        decoder.feed(&bytes).unwrap();
        while let DecodeStatus::Record(_) = decoder.next_record(&mut streamed).unwrap() {}
        decoder.finish().unwrap();
        assert_eq!(streamed.0, expected);
    }
}

#[test]
fn rejected_reference_stops_after_its_operand() {
    struct Reject(Vec<(&'static str, usize, usize)>);
    impl ValueHandler for Reject {
        fn on_string_start(&mut self, pos: usize, len: usize) {
            self.0.push(("string", pos, len));
        }
        fn on_dict_ref(&mut self, pos: usize, idx: usize) -> Result<(), ParseError> {
            self.0.push(("ref", pos, idx));
            Err(ParseError::new("rejected"))
        }
    }

    // Reject a long reference as a value, then a short reference as a key.
    for (bytes, expected, stop) in [
        (
            &b"\x0d\x05\x01k\x0a\x81\x01!x!y\x0e"[..],
            &[("string", 41, 1), ("ref", 44, 129)][..],
            47,
        ),
        (b"\x0d\x82!v\x0e", &[("ref", 41, 2)], 42),
    ] {
        let mut source = BufferByteSource::with_offset(bytes, 40);
        let mut handler = Reject(Vec::new());

        let err = parse_value(&mut source, &mut handler, 0).unwrap_err();

        assert_eq!(err.message(), "rejected");
        assert_eq!(handler.0, expected);
        assert_eq!(source.pos(), stop);
    }
}

#[test]
fn raw_handlers_receive_unresolved_references_and_can_skip_values() {
    struct Raw(Vec<usize>);
    impl RecordHandler for Raw {
        fn on_dict_add_start(&mut self, rel: usize) -> Result<(), ParseError> {
            self.0.push(rel);
            Ok(())
        }
    }
    impl ValueHandler for Raw {
        fn on_dict_ref(&mut self, _: usize, idx: usize) -> Result<(), ParseError> {
            self.0.push(idx);
            Ok(())
        }
    }
    let mut raw = Raw(Vec::new());
    let mut records = BufferByteSource::new(b"V\0\0\0\0\x03\x81\x0f\nA\x04\0\0\0!x\x0f\n");
    parse_stream(&mut records, &mut raw, false).unwrap();
    let mut object = BufferByteSource::new(b"\x0d\x82\x0a\x03\x0e");
    parse_value(&mut object, &mut raw, 0).unwrap();
    assert_eq!(raw.0, [4, 2, 3]);
}
