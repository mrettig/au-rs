use super::*;
use serde::Deserialize;
use std::collections::BTreeMap;

const OFFSET: usize = 321;

fn read<'de, T: Deserialize<'de>>(input: &'de [u8], dict: &'de Dict) -> Result<T, Error> {
    decode(BufferByteSource::with_offset(input, OFFSET), dict, None)
}

#[derive(Debug, PartialEq)]
enum Any<'a> {
    Unit,
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    DoubleBits(u64),
    Text(&'a str),
}

struct Probe;

impl<'de> Visitor<'de> for Probe {
    type Value = Any<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a scalar")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Any::Unit)
    }
    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Any::Bool(value))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Any::Unsigned(value))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Any::Signed(value))
    }
    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(Any::DoubleBits(value.to_bits()))
    }
    fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(Any::Text(value))
    }
}

impl<'de> Deserialize<'de> for Any<'de> {
    fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        assert!(de.is_human_readable());
        de.deserialize_any(Probe)
    }
}

fn fixed(marker: Marker, bits: u64) -> Vec<u8> {
    let mut input = vec![marker as u8];
    input.extend(bits.to_le_bytes());
    input
}

#[test]
fn scalars() {
    #[derive(Debug, Deserialize, PartialEq)]
    struct Timestamp(u64);

    let dict = Dict::new(0);
    let timestamp = fixed(Marker::Timestamp, 42);

    macro_rules! case {
        ($input:expr, $ty:ty, $value:expr, $any:expr) => {{
            let input: &[u8] = $input;

            let typed = read::<$ty>(input, &dict).unwrap();
            let any = read::<Any>(input, &dict).unwrap();

            assert_eq!(typed, $value);
            assert_eq!(any, $any);
        }};
    }

    case!(&[0], (), (), Any::Unit);
    case!(&[0], Option<bool>, None, Any::Unit);
    case!(&[1], Option<bool>, Some(true), Any::Bool(true));
    case!(&[2], bool, false, Any::Bool(false));
    case!(&[0x60], u8, 0, Any::Unsigned(0));
    case!(&[0x7f], u8, 31, Any::Unsigned(31));
    case!(&[0x5f], i8, -31, Any::Signed(-31));
    case!(&[6, 32], u16, 32, Any::Unsigned(32));
    case!(&[7, 32], i16, -32, Any::Signed(-32));
    case!(&[7, 128, 1], i8, -128, Any::Signed(-128));
    case!(&timestamp, Timestamp, Timestamp(42), Any::Unsigned(42));
    case!(&[6, 42], Timestamp, Timestamp(42), Any::Unsigned(42));

    for input in [
        fixed(Marker::PosInt64, u64::MAX),
        vec![6, 255, 255, 255, 255, 255, 255, 255, 255, 255, 1],
    ] {
        case!(&input, u64, u64::MAX, Any::Unsigned(u64::MAX));
        case!(&input, u128, u128::from(u64::MAX), Any::Unsigned(u64::MAX));
        case!(&input, i128, i128::from(u64::MAX), Any::Unsigned(u64::MAX));
    }
    for input in [
        fixed(Marker::NegInt64, 1 << 63),
        vec![7, 128, 128, 128, 128, 128, 128, 128, 128, 128, 1],
    ] {
        case!(&input, i64, i64::MIN, Any::Signed(i64::MIN));
        case!(&input, i128, i128::from(i64::MIN), Any::Signed(i64::MIN));
    }
}

#[test]
fn float_hint_preserves_wire_visits_and_latches_operand_errors() {
    #[derive(Debug)]
    struct FloatHint<'a>(Any<'a>);

    impl<'de> Deserialize<'de> for FloatHint<'de> {
        fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            Ok(Self(de.deserialize_f32(Probe).unwrap_or(Any::Unit)))
        }
    }

    let dict = Dict::new(0);
    let timestamp = fixed(Marker::Timestamp, u64::MAX);
    let truncated = [Marker::Double as u8, 0];

    let unsigned = read::<FloatHint>(&timestamp, &dict).unwrap();
    let negative = read::<FloatHint>(&[0x41], &dict).unwrap();
    let text = read::<FloatHint>(&[0x21, b'x'], &dict).unwrap();
    let error = read::<FloatHint>(&truncated, &dict).unwrap_err();
    let single = read::<f32>(&[7, 32], &dict).unwrap();
    let double = read::<f64>(&[0x7f], &dict).unwrap();

    assert_eq!(unsigned.0, Any::Unsigned(u64::MAX));
    assert_eq!(negative.0, Any::Signed(-1));
    assert_eq!(text.0, Any::Text("x"));
    assert!(matches!(error.cause, Cause::Format(e) if e.is_incomplete()));
    assert_eq!(error.pos, Some(OFFSET + truncated.len()));
    assert_eq!(single, -32.0);
    assert_eq!(double, 31.0);
}

#[test]
fn doubles() {
    let dict = Dict::new(0);
    for value in [-0.0, 1.25, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let input = fixed(Marker::Double, value.to_bits());

        let typed = read::<f64>(&input, &dict).unwrap();
        let any = read::<Any>(&input, &dict).unwrap();

        assert_eq!(typed.to_bits(), value.to_bits());
        assert_eq!(any, Any::DoubleBits(value.to_bits()));
    }
}

#[test]
fn borrowed_strings() {
    let mut dict = Dict::new(0);
    dict.add(1, b"x".to_vec());
    dict.add(2, vec![255]);
    let inline = [0x21, b'x'];
    let long = [5, 1, b'x'];
    let entry = dict.at(0).unwrap();

    for (input, expected) in [
        (&inline[..], &inline[1..]),
        (&long, &long[2..]),
        (&[0x80], entry),
        (&[10, 0], entry),
    ] {
        let text = read::<&str>(input, &dict).unwrap();
        let bytes = read::<&[u8]>(input, &dict).unwrap();
        let any = read::<Any>(input, &dict).unwrap();

        assert!(std::ptr::eq(text.as_bytes(), expected));
        assert!(std::ptr::eq(bytes, expected));
        assert_eq!(any, Any::Text("x"));
        assert_eq!(read::<String>(input, &dict).unwrap(), "x");
        assert_eq!(read::<char>(input, &dict).unwrap(), 'x');
    }

    let invalid = [0x21, 255];
    for (input, expected) in [
        (&invalid[..], &invalid[1..]),
        (&[0x81], dict.at(1).unwrap()),
    ] {
        let bytes = read::<&[u8]>(input, &dict).unwrap();
        let text = read::<&str>(input, &dict).unwrap_err();
        let any = read::<Any>(input, &dict).unwrap_err();

        assert!(std::ptr::eq(bytes, expected));
        for error in [text, any] {
            assert!(matches!(error.cause, Cause::Data(_)));
            assert_eq!(error.pos, Some(OFFSET + input.len()));
        }
    }
}

#[test]
fn identifier_hint_preserves_non_string_visits_and_caught_errors() {
    #[derive(Debug)]
    struct Identifier<'a>(Any<'a>);

    impl<'de> Deserialize<'de> for Identifier<'de> {
        fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            Ok(Self(de.deserialize_identifier(Probe).unwrap_or(Any::Unit)))
        }
    }

    let dict = Dict::new(0);
    assert_eq!(
        read::<Identifier>(&[0x61], &dict).unwrap().0,
        Any::Unsigned(1)
    );
    let error = read::<Identifier>(&[0x21, 255], &dict).unwrap_err();
    assert!(matches!(error.cause, Cause::Data(_)));
    assert_eq!(error.pos, Some(OFFSET + 2));
}

#[test]
fn type_range_and_custom_errors() {
    #[derive(Debug)]
    struct Reject;
    impl<'de> Deserialize<'de> for Reject {
        fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            bool::deserialize(de)?;
            Err(de::Error::custom("rejected"))
        }
    }

    let dict = Dict::new(0);
    let large = fixed(Marker::PosInt64, u64::MAX);

    let errors = [
        (read::<bool>(&[0x61], &dict).unwrap_err(), 1),
        (read::<u8>(&[0x41], &dict).unwrap_err(), 1),
        (read::<u128>(&[0x41], &dict).unwrap_err(), 1),
        (read::<u8>(&[6, 128, 2], &dict).unwrap_err(), 3),
        (read::<i8>(&[7, 129, 1], &dict).unwrap_err(), 3),
        (read::<i64>(&large, &dict).unwrap_err(), 9),
        (read::<Reject>(&[1, 0], &dict).unwrap_err(), 1),
    ];

    for (error, consumed) in errors {
        assert!(matches!(error.cause, Cause::Data(_)));
        assert_eq!(error.pos, Some(OFFSET + consumed));
    }
}

#[test]
fn format_errors() {
    let dict = Dict::new(0);
    let overflow = fixed(Marker::NegInt64, (1 << 63) + 1);
    let cases: &[(&[u8], usize)] = &[
        (&[], 0),
        (&[0, 1], 1),
        (&[15], 0),
        (&[0x80], 0),
        (&[10, 1], 0),
        (&[6, 128], 2),
        (&[6, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], 10),
        (&[3, 0], 2),
        (&[0x23, 1], 2),
        (&overflow, 0),
    ];

    for &(input, relative) in cases {
        let error = read::<Any>(input, &dict).unwrap_err();

        assert!(matches!(error.cause, Cause::Format(_)));
        assert_eq!(error.pos, Some(OFFSET + relative));
    }
}

#[test]
fn caught_errors_still_fail_decode() {
    #[derive(Debug)]
    struct Catch;

    impl<'de> Deserialize<'de> for Catch {
        fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            let _ = u64::deserialize(de);
            Ok(Self)
        }
    }

    #[derive(Debug, Deserialize)]
    struct Wrapped(Catch);

    let dict = Dict::new(0);

    let marker = read::<Catch>(&[15], &dict).unwrap_err();
    let truncated = read::<Option<Wrapped>>(&[6, 128], &dict).unwrap_err();
    let mismatch = read::<Option<Wrapped>>(&[1], &dict).unwrap_err();
    let trailing = read::<Catch>(&[1, 0], &dict).unwrap_err();

    assert!(matches!(marker.cause, Cause::Format(e) if !e.is_incomplete()));
    assert_eq!(marker.pos, Some(OFFSET));
    assert!(matches!(truncated.cause, Cause::Format(e) if e.is_incomplete()));
    assert_eq!(truncated.pos, Some(OFFSET + 2));
    for error in [mismatch, trailing] {
        assert!(matches!(error.cause, Cause::Data(_)));
        assert_eq!(error.pos, Some(OFFSET + 1));
    }
}

fn check_depth<T: de::DeserializeOwned + fmt::Debug>(prefix: &[u8], end: u8) {
    let dict = Dict::new(0);
    let nested = |n| [prefix.repeat(n), vec![0], vec![end; n]].concat();

    let valid = read::<T>(&nested(256), &dict);
    let error = read::<T>(&nested(257), &dict).unwrap_err();

    assert!(valid.is_ok());
    assert!(matches!(error.cause, Cause::Limit));
    assert_eq!(error.pos, Some(OFFSET + 256 * prefix.len()));
}

#[test]
fn array_depth_limit() {
    check_depth::<serde_json::Value>(&[11], 12);
    check_depth::<IgnoredAny>(&[11], 12);
    check_depth::<Vec<IgnoredAny>>(&[11], 12);
}

#[test]
fn object_depth_limit() {
    let prefix = &[13, 0x21, b'x'];

    check_depth::<serde_json::Value>(prefix, 14);
    check_depth::<IgnoredAny>(prefix, 14);
    check_depth::<BTreeMap<String, IgnoredAny>>(prefix, 14);
}

#[test]
fn container_hints_preserve_scalar_visits_and_latch_visitor_errors() {
    #[derive(Debug)]
    struct Hint<'a, const MAP: bool>(Any<'a>);

    impl<'de, const MAP: bool> Deserialize<'de> for Hint<'de, MAP> {
        fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            let result = if MAP {
                de.deserialize_map(Probe)
            } else {
                de.deserialize_seq(Probe)
            };
            Ok(Self(result.unwrap_or(Any::Unit)))
        }
    }

    let dict = Dict::new(0);
    let array = [Marker::ArrayStart as u8, Marker::ArrayEnd as u8];
    let object = [Marker::ObjectStart as u8, Marker::ObjectEnd as u8];

    let seq = read::<Hint<false>>(&[0x61], &dict).unwrap();
    let map = read::<Hint<true>>(&[1], &dict).unwrap();
    let seq_error = read::<Hint<false>>(&array, &dict).unwrap_err();
    let map_error = read::<Hint<true>>(&object, &dict).unwrap_err();

    assert_eq!(seq.0, Any::Unsigned(1));
    assert_eq!(map.0, Any::Bool(true));
    for error in [seq_error, map_error] {
        assert!(matches!(error.cause, Cause::Data(_)));
        assert_eq!(error.pos, Some(OFFSET + 1));
    }
}

#[test]
fn nested_containers_and_exact_tuples() {
    #[derive(Debug, Deserialize, PartialEq)]
    struct Decimal(i64, i8);

    let mut dict = Dict::new(0);
    dict.add(1, b"x".to_vec());
    let input = [
        11, 13, 14, 13, 0x80, 11, 12, 0x21, b'y', 11, 11, 7, 42, 0x42, 12, 12, 14, 12,
    ];

    let maps = read::<Vec<BTreeMap<&str, Vec<Decimal>>>>(&input, &dict).unwrap();
    let pair = read::<(i64, i8)>(&input[10..15], &dict).unwrap();

    assert!(maps[0].is_empty());
    assert!(maps[1]["x"].is_empty());
    assert_eq!(maps[1]["y"], [Decimal(-42, -2)]);
    assert_eq!(pair, (-42, -2));
    assert!(read::<Decimal>(&[11, 0x61, 12], &dict).is_err());
    assert!(read::<(i64, i8)>(&[11, 0x61, 0x62, 0, 12], &dict).is_err());
}

#[test]
fn fields_and_duplicates() {
    #[derive(Debug, Deserialize, PartialEq)]
    struct Record {
        #[serde(rename = "x", alias = "y")]
        required: bool,
        #[serde(default)]
        flag: bool,
        z: Option<bool>,
    }

    let mut dict = Dict::new(0);
    dict.add(1, b"x".to_vec());
    let nested = [
        13, 0x20, 11, 13, 10, 0, 11, 1, 12, 14, 12, 0x21, b'y', 1, 14,
    ];
    let duplicate = [13, 0x80, 1, 0x21, b'x', 2, 14];

    let record = read::<Record>(&nested, &dict).unwrap();
    let null = read::<Record>(&[13, 10, 0, 1, 0x21, b'z', 0, 14], &dict).unwrap();
    let map = read::<BTreeMap<&str, bool>>(&duplicate, &dict).unwrap();

    assert_eq!(
        record,
        Record {
            required: true,
            flag: false,
            z: None
        }
    );
    assert_eq!(record, null);
    assert!(!map["x"]);
    assert!(read::<Record>(&duplicate, &dict).is_err());
    assert!(read::<Record>(&[13, 14], &dict).is_err());
    assert!(read::<Record>(&[13, 0x80, 0, 14], &dict).is_err());
}

#[test]
fn external_variants() {
    #[derive(Debug, Deserialize, PartialEq)]
    enum Event {
        A,
        B(bool),
        C(bool, bool),
        D { x: bool },
    }

    let mut dict = Dict::new(0);
    dict.add(1, b"A".to_vec());

    let a = read::<Event>(&[0x80], &dict).unwrap();
    let b = read::<Event>(&[13, 0x21, b'B', 1, 14], &dict).unwrap();
    let c = read::<Event>(&[13, 0x21, b'C', 11, 1, 2, 12, 14], &dict).unwrap();
    let d = read::<Event>(&[13, 0x21, b'D', 13, 0x21, b'x', 1, 14, 14], &dict).unwrap();

    assert_eq!(a, Event::A);
    assert_eq!(b, Event::B(true));
    assert_eq!(c, Event::C(true, false));
    assert_eq!(d, Event::D { x: true });
    for input in [
        &[0x21, b'X'][..],
        &[0x21, b'B'],
        &[13, 14],
        &[13, 0x21, b'B', 14],
        &[13, 0x21, b'B', 1, 12],
        &[13, 0x21, b'B', 1, 0x80, 0, 14],
    ] {
        assert!(read::<Event>(input, &dict).is_err());
    }
}

#[test]
fn buffered_timestamps() {
    #[derive(Debug, Deserialize, PartialEq)]
    struct Timestamp(u64);
    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(tag = "k")]
    enum Event {
        A { t: Timestamp },
    }

    let dict = Dict::new(0);
    let tag = &[0x21, b'k', 0x21, b'A'][..];
    let time = [&[0x21, b't'][..], &fixed(Marker::Timestamp, u64::MAX)].concat();

    for fields in [[tag, &time], [&time, tag]] {
        let input = [&[13][..], fields[0], fields[1], &[14]].concat();

        let event = read::<Event>(&input, &dict).unwrap();

        assert_eq!(
            event,
            Event::A {
                t: Timestamp(u64::MAX)
            }
        );
    }
}

#[derive(Debug)]
struct Early;

impl<'de> Deserialize<'de> for Early {
    fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for Early {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a container")
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, _: A) -> Result<Self, A::Error> {
        Ok(self)
    }
    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let _ = map.next_key::<IgnoredAny>();
        Ok(self)
    }
}

#[test]
fn early_and_ignored_values_are_validated() {
    let dict = Dict::new(0);
    let cases: &[(&[u8], usize)] = &[
        (&[11, 14], 1),
        (&[13, 12], 1),
        (&[11, 13, 12, 14], 2),
        (&[13, 0x20, 14], 2),
        (&[13, 0x20], 2),
        (&[11, 13, 0x20, 14, 12], 3),
        (&[13, 0x20, 11, 0x80, 12, 14], 3),
        (&[11, 13, 10, 1, 0, 14, 12], 2),
        (&[13, 1, 0, 14], 1),
        (&[11, 13, 1, 0, 14, 12], 2),
        (&[11, 0], 2),
        (&[13, 0x20, 0, 0x20, 14], 4),
    ];

    for &(input, pos) in cases {
        let ignored = read::<IgnoredAny>(input, &dict).unwrap_err();
        let early = read::<Early>(input, &dict).unwrap_err();
        let full = read::<serde_json::Value>(input, &dict).unwrap_err();

        for e in [ignored, early, full] {
            assert!(matches!(e.cause, Cause::Format(_)), "{input:?}: {e}");
            assert_eq!(e.pos, Some(OFFSET + pos));
        }
    }
    assert!(read::<Early>(&[13, 0x20, 11, 13, 14, 12, 14], &dict).is_ok());
}

#[test]
fn strict_keys() {
    let mut dict = Dict::new(0);
    dict.add(1, vec![255]);

    for input in [
        &[13, 0x80, 1, 14][..],
        &[13, 0x21, 255, 1, 14],
        &[13, 0x61, 1, 14],
    ] {
        let bytes = read::<BTreeMap<&[u8], bool>>(input, &dict);
        let ignored = read::<IgnoredAny>(input, &dict);
        let early = read::<Early>(input, &dict);

        assert!(bytes.is_err());
        assert!(ignored.is_err());
        assert!(early.is_err());
    }
}

#[derive(Debug)]
struct Empty;

impl<'de> Deserialize<'de> for Empty {
    fn deserialize<D: de::Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Ok(Self)
    }
}

#[test]
fn seeds_must_consume_a_value() {
    let dict = Dict::new(0);

    let element = read::<(Empty,)>(&[11, 1, 12], &dict).unwrap_err();
    let value = read::<BTreeMap<&str, Empty>>(&[13, 0x20, 1, 14], &dict).unwrap_err();

    assert_eq!(element.pos, Some(OFFSET + 1));
    assert_eq!(value.pos, Some(OFFSET + 2));
}
