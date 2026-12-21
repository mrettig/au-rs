#![cfg(feature = "serde")]

use au::Timestamp;
use au::error::DecodeErrorKind::{self, Data, Format, Limit};
use au::handler::ValueHandler;
use au::streaming::{DecodeStatus, RecordKind, Step, StreamDecoder};
use serde::{Deserialize, de::DeserializeOwned};

const HEADER: &[u8] = b"HAU\x61\x20\x0f\n";
const CLEAR: &[u8] = b"C\x61\x0f\n";
const ADD: &[u8] = b"A\x04\0\0\0\x21x\x0f\n";
const PAIR: &[u8] = b"V\x09\0\0\0\x07\x0b\x80\x21y\x0c\x0f\n";

struct Ignore;
impl ValueHandler for Ignore {}

#[test]
fn scoped_borrows_survive_second_pass_and_advance_once() {
    let mut decoder = StreamDecoder::new(64).unwrap();
    let prefix = [CLEAR, ADD, &PAIR[..12]].concat();
    decoder.feed(&prefix).unwrap();
    let mut metadata = || decoder.next_scoped::<()>(|_| unreachable!()).unwrap();

    let clear = metadata();
    let add = metadata();
    let partial = metadata();
    let start = decoder.position();
    decoder.feed(&PAIR[12..]).unwrap();
    let step = decoder
        .next_scoped(|value| {
            let (dict, inline) = value.deserialize::<(&str, &str)>()?;
            let (x, y) = value.deserialize::<(&[u8], &[u8])>()?;

            assert!(std::ptr::eq(dict.as_bytes(), x));
            assert!(std::ptr::eq(inline.as_bytes(), y));
            Ok((dict == "x", inline == "y"))
        })
        .unwrap();

    assert_eq!(clear, Step::DictionaryClear);
    assert_eq!(add, Step::DictionaryAdd);
    assert_eq!(partial, Step::NeedMore);
    assert_eq!(start, CLEAR.len() + ADD.len());
    assert_eq!(step, Step::Value((true, true)));
    assert_eq!(decoder.position() - start, PAIR.len());
    decoder.finish().unwrap();
}

fn frame_bytes(payload: &[u8]) -> Vec<u8> {
    let mut input = [CLEAR, b"V\x04\0\0\0"].concat();
    let len = payload.len() + 2;
    assert!(len < 16384);
    if len >= 128 {
        input.extend([len as u8 | 128, (len >> 7) as u8]);
    } else {
        input.push(len as u8);
    }
    input.extend(payload);
    input.extend(b"\x0f\n");
    input
}

fn framed(payload: &[u8]) -> StreamDecoder {
    let input = frame_bytes(payload);
    let mut decoder = StreamDecoder::new(input.len()).unwrap();
    decoder.feed(&input).unwrap();
    assert_eq!(
        decoder.next_deserialized::<()>().unwrap(),
        Step::DictionaryClear
    );
    decoder
}

const TIME: &[u8] = b"\x04\x2a\0\0\0\0\0\0\0";

#[derive(Debug, Deserialize, PartialEq)]
struct Timed {
    t: Timestamp,
}

#[test]
fn native_timestamps_in_fields_options_and_sequences() {
    let max = [b"\x0d!t\x04".as_slice(), &[255; 8], b"\x0e"].concat();
    let array = [b"\x0b\0".as_slice(), TIME, b"\x0c"].concat();

    let event = framed(&max).next_deserialized::<Timed>().unwrap();
    let times = framed(&array)
        .next_scoped(|v| v.deserialize::<Vec<Option<Timestamp>>>())
        .unwrap();

    assert_eq!(
        event,
        Step::Value(Timed {
            t: Timestamp::from_nanos(u64::MAX)
        })
    );
    assert_eq!(
        times,
        Step::Value(vec![None, Some(Timestamp::from_nanos(42))])
    );
}

#[test]
fn timestamp_rejects_other_types_at_the_marker() {
    for value in [
        b"\x61".as_slice(),
        b"\x41",
        b"\x06\x2a",
        b"\x07\0",
        b"\x08\x2a\0\0\0\0\0\0\0",
        b"\x09\0\0\0\0\0\0\0\0",
        b"\x03\0\0\0\0\0\0\0\0",
        b"\0",
        b"\x01",
        b"!x",
        b"\x0b\x0c",
        b"\x0d\x0e",
    ] {
        let payload = [b"\x0d!t".as_slice(), value, b"\x0e"].concat();

        let error = framed(&payload).next_deserialized::<Timed>().unwrap_err();

        assert_eq!(
            (error.kind(), error.position()),
            (Data, CLEAR.len() + 6 + 3)
        );
        assert!(error.message().contains("native AU timestamp"));
    }
}

#[test]
fn timestamp_preserves_format_errors() {
    for (payload, offset) in [
        (b"\x10".as_slice(), 0),
        (b"\x0e", 0),
        (&TIME[..8], 8),
        (b"\x08", 1),
    ] {
        let mut decoder = framed(payload);

        let error = decoder.next_deserialized::<Timestamp>().unwrap_err();

        assert_eq!(
            (error.kind(), error.position()),
            (Format, CLEAR.len() + 6 + offset)
        );
    }
}

#[test]
fn timestamp_failure_survives_a_custom_target_suppressing_it() {
    #[derive(Debug)]
    struct Suppress;
    impl<'de> Deserialize<'de> for Suppress {
        fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            let _ = Timestamp::deserialize(de);
            Ok(Self)
        }
    }
    let mut decoder = framed(b"\x61");

    let error = decoder.next_deserialized::<Suppress>().unwrap_err();
    let repeated = decoder.next_deserialized::<u64>().unwrap_err();

    assert_eq!(error.kind(), Data);
    assert_eq!(repeated, error);
}

#[test]
fn inline_dispatch_preserves_native_marker_before_and_after_tag() {
    #[derive(Debug, Deserialize, PartialEq)]
    enum Event {
        A { t: Timestamp },
    }
    let tag = b"$kind!A".as_slice();
    for value in [TIME, b"\x06\x2a"] {
        let field = [b"!t".as_slice(), value].concat();
        for (first, second) in [(tag, field.as_slice()), (field.as_slice(), tag)] {
            let payload = [b"\x0d".as_slice(), first, second, b"\x0e"].concat();
            let mut decoder = framed(&payload).with_enum_tag("kind");

            let result = decoder.next_deserialized::<Event>();

            if value == TIME {
                let t = Timestamp::from_nanos(42);
                assert_eq!(result.unwrap(), Step::Value(Event::A { t }));
            } else {
                assert_eq!(result.unwrap_err().kind(), Data);
            }
        }
    }
}

#[test]
fn replay_without_the_native_marker_fails_closed() {
    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(tag = "kind")]
    enum Internal {
        A { t: Timestamp },
    }
    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(untagged)]
    enum Untagged {
        A(Timed),
    }
    #[derive(Debug, Deserialize, PartialEq)]
    struct Flat {
        #[serde(flatten)]
        inner: Timed,
    }

    for value in [TIME, b"\x06\x2a"] {
        let payload = [b"\x0d$kind!A!t".as_slice(), value, b"\x0e"].concat();

        let internal = framed(&payload).next_deserialized::<Internal>();
        let untagged = framed(&payload).next_deserialized::<Untagged>();
        let flat = framed(&payload).next_deserialized::<Flat>();

        assert_eq!(internal.unwrap_err().kind(), Data);
        assert_eq!(untagged.unwrap_err().kind(), Data);
        assert_eq!(flat.unwrap_err().kind(), Data);
    }
    assert!(serde_json::from_str::<Timestamp>("42").is_err());
}

#[derive(Debug, Deserialize, PartialEq)]
enum Message {
    #[serde(alias = "batch")]
    Group(Group),
    Leaf {
        text: String,
    },
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Group {
    time: u64,
    children: Vec<Message>,
}

const LEAF: &[u8] = b"\x0d$type$Leaf$text!x\x0e";

#[test]
fn inline_object_keeps_string_unit_fields() {
    #[derive(Debug, Deserialize, PartialEq)]
    enum Status {
        Ready,
    }
    #[derive(Debug, Deserialize, PartialEq)]
    enum Event {
        Update { status: Status },
    }
    let mut d = framed(b"\x0d&status%Ready$type&Update\x0e").with_enum_tag("type");
    assert_eq!(
        d.next_deserialized().unwrap(),
        Step::Value(Event::Update {
            status: Status::Ready
        })
    );
}

#[test]
fn inline_late_name_error_points_to_discriminator_value() {
    let data = b"\x0d$text!x$type!Z\x0e";
    let mut d = framed(data).with_enum_tag("type");
    let err = d.next_deserialized::<Message>().unwrap_err();
    assert_eq!(err.kind(), Data);
    let expected = frame_bytes(data)
        .windows(2)
        .position(|w| w == b"!Z")
        .unwrap();
    assert_eq!(err.position(), expected);
}

#[test]
fn inline_nested_prefix_and_default_external_tagging() {
    let data =
        b"\x0d$time\x04\x07\0\0\0\0\0\0\0(children\x0b\x0d$text!x$type$Leaf\x0e\x0c$type%batch\x0e";
    let leaf = Message::Leaf { text: "x".into() };
    assert_eq!(
        framed(b"\x0d$Leaf\x0d$text!x\x0e\x0e")
            .next_deserialized()
            .unwrap(),
        Step::Value(Message::Leaf { text: "x".into() })
    );
    assert!(framed(LEAF).next_deserialized::<Message>().is_err());
    let mut d = framed(data).with_enum_tag("type");
    assert_eq!(
        d.next_deserialized().unwrap(),
        Step::Value(Message::Group(Group {
            time: 7,
            children: vec![leaf]
        }))
    );
    d.finish().unwrap();
}

#[derive(Debug, Deserialize, PartialEq)]
enum Borrowed<'a> {
    Leaf { text: &'a str },
}

#[test]
fn inline_scoped_borrows_and_latches_errors() {
    let mut decoder = framed(b"\x0d$text!x!k$Leaf\x0e").with_enum_tag("k");
    let step = decoder
        .next_scoped(|v| {
            let Borrowed::Leaf { text } = v.deserialize()?;
            assert_eq!(text, "x");
            assert_eq!(
                v.deserialize::<Message>()?,
                Message::Leaf { text: text.into() }
            );
            Ok(())
        })
        .unwrap();

    assert_eq!(step, Step::Value(()));
    for (data, kind) in [
        (&b"\x0d$text!x\x0e"[..], Data),
        (b"\x0d$type\0$text!x\x0e", Data),
        (b"\x0d$type!Z$text!x\x0e", Data),
        (b"\x0d$text!x$type$Leaf$type\0\x0e", Data),
        (b"\x0d$type$Leaf$text!x$text!y\x0e", Data),
        (b"\x0d$type$Leaf$text!x!z\x80\x0e", Format),
        (b"\x0d$type$Leaf$text!x!z\x0b\x0e", Format),
        (b"\x0d!z\x80$type$Leaf$text!x\x0e", Format),
        (b"\x0d$type%Group$time\x61(children\x0b\x0c!z\0\x0e", Data),
        (
            b"\x0d$type%Group$time\x61(children\x0b\x0d$type$Leaf$text!x$type\0\x0e\x0c\x0e",
            Data,
        ),
    ] {
        let mut d = framed(data).with_enum_tag("type");
        let start = d.position();
        let error = d
            .next_scoped(|v| {
                let err = v.deserialize::<Message>().unwrap_err();
                assert_eq!(
                    v.deserialize::<serde::de::IgnoredAny>()
                        .unwrap_err()
                        .position(),
                    err.position()
                );
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), kind, "{data:?}");
        assert_eq!(d.position(), start);
    }
}

#[test]
fn inline_duplicate_dictionary_key_and_prefix_limit() {
    // Dictionary entry 0 is "x". Mix it with an explicit spelling of the same key.
    let mut input = [CLEAR, ADD, b"V\x09\0\0\0"].concat();
    let frame = frame_bytes(b"\x0d\x80$Leaf$text!y!x\0\x0e");
    input.extend_from_slice(&frame[CLEAR.len() + 5..]);
    let mut d = StreamDecoder::new(128).unwrap().with_enum_tag("x");
    d.feed(&input).unwrap();
    assert_eq!(
        d.next_deserialized::<Message>().unwrap(),
        Step::DictionaryClear
    );
    assert_eq!(
        d.next_deserialized::<Message>().unwrap(),
        Step::DictionaryAdd
    );
    assert!(
        d.next_deserialized::<Message>()
            .unwrap_err()
            .message()
            .contains("duplicate")
    );

    let mut data = b"\x0d!z".to_vec();
    data.extend([0x0b; 256]);
    data.extend([0x0c; 256]);
    data.extend(b"$type$Leaf$text!y\x0e");
    assert_eq!(
        framed(&data)
            .with_enum_tag("type")
            .next_deserialized::<Message>()
            .unwrap_err()
            .kind(),
        Limit
    );
}

#[cfg(feature = "tokio")]
#[test]
fn async_inline_owned_and_scoped() {
    use au::streaming::tokio::AsyncReader;
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let frame = frame_bytes(LEAF);
            let input = [frame.as_slice(), &frame].concat();
            let mut reader = AsyncReader::new(input.as_slice(), 3, 128)
                .unwrap()
                .with_enum_tag("type");
            assert_eq!(
                reader.next_deserialized::<Message>().await.unwrap(),
                Step::DictionaryClear
            );
            assert_eq!(
                reader.next_deserialized().await.unwrap(),
                Step::Value(Message::Leaf { text: "x".into() })
            );
            assert_eq!(
                reader.next_deserialized::<Message>().await.unwrap(),
                Step::DictionaryClear
            );
            assert_eq!(
                reader
                    .next_scoped(|v| Ok(
                        v.deserialize::<Borrowed>()? == Borrowed::Leaf { text: "x" }
                    ))
                    .await
                    .unwrap(),
                Step::Value(true)
            );
        });
}

#[derive(Deserialize)]
struct Tag<'a> {
    kind: &'a str,
    version: u8,
}

fn select(value: &mut au::streaming::Value<'_>) -> Result<Option<u8>, au::error::DecodeError> {
    #[derive(Deserialize)]
    struct Event {
        id: u8,
    }

    let tag: Tag<'_> = value.deserialize()?;
    if tag.kind == "update" && tag.version == 1 {
        Ok(Some(value.deserialize::<Event>()?.id))
    } else {
        Ok(None)
    }
}

#[test]
fn late_tags_select_only_known_shapes() {
    for (tail, expected) in [
        (
            b"$kind&update'version\x61\x22id\x67\x0e".as_slice(),
            Some(7),
        ),
        (b"$kind&update'version\x62\x0e", None),
        (b"$kind&future'version\x61\x0e", None),
    ] {
        let mut payload = b"\x0d$junk\x0b".to_vec();
        payload.extend([0x61; 8192]);
        payload.push(0x0c);
        payload.extend(tail);
        let mut decoder = framed(&payload);

        let step = decoder.next_scoped(select).unwrap();

        assert_eq!(step, Step::Value(expected));
        decoder.finish().unwrap();
    }
}

#[test]
fn duplicate_discriminators_and_versions_reject_projection() {
    for duplicate in [b"$kind&future".as_slice(), b"'version\x62"] {
        let mut decoder = framed(
            &[
                b"\x0d$kind&update'version\x61".as_slice(),
                duplicate,
                b"\x0e",
            ]
            .concat(),
        );

        let error = decoder.next_scoped(select).unwrap_err();

        assert_eq!(error.kind(), Data);
        assert!(error.message().contains("duplicate field"));
        assert_eq!(decoder.position(), CLEAR.len());
    }
}

#[test]
fn skipped_suffix_is_validated_even_without_inspection() {
    let payload = b"\x0d$kind&future'version\x61$junk\x0b\x80\x0c\x0e";
    let mut untouched = framed(payload);
    let mut projected = framed(payload);

    let error = untouched.next_scoped(|_| Ok(())).unwrap_err();
    let skipped = projected.next_scoped(select).unwrap_err();

    assert_eq!(error.kind(), Format);
    assert_eq!(error.position(), CLEAR.len() + 6 + payload.len() - 3);
    assert_eq!(skipped, error);
    assert_eq!(untouched.position(), CLEAR.len());
    assert_eq!(projected.position(), CLEAR.len());
}

#[test]
fn suppressed_second_pass_error_latches_across_apis() {
    let mut decoder = framed(b"\x61");
    let mut first = None;

    let error = decoder
        .next_scoped(|value| {
            let number = value.deserialize::<u8>()?;
            first = value.deserialize::<&str>().err();
            assert_eq!(value.deserialize::<u8>().err(), first);
            Ok(number)
        })
        .unwrap_err();
    let owned = decoder.next_deserialized::<u8>().unwrap_err();
    let callback = decoder.next_record(&mut Ignore).unwrap_err();

    assert_eq!(error.kind(), Data);
    assert_eq!(error, first.unwrap());
    assert_eq!(owned, error);
    assert_eq!(callback.message(), error.message());
    assert_eq!(decoder.position(), CLEAR.len());
}

#[test]
fn every_split_matches_callback_steps_and_offsets() {
    let input = [HEADER, CLEAR, ADD, PAIR].concat();
    for split in 0..=input.len() {
        let mut typed = StreamDecoder::new(input.len()).unwrap();
        let mut callback = StreamDecoder::new(input.len()).unwrap();
        let mut steps = Vec::new();

        for bytes in [&input[..split], &input[split..]] {
            typed.feed(bytes).unwrap();
            callback.feed(bytes).unwrap();
            loop {
                let start = typed.position();
                let step = typed.next_deserialized::<(String, String)>().unwrap();
                let status = callback.next_record(&mut Ignore).unwrap();

                assert_eq!(typed.position(), callback.position());
                let kind = match step {
                    Step::Header => RecordKind::Header,
                    Step::DictionaryClear => RecordKind::DictionaryClear,
                    Step::DictionaryAdd => RecordKind::DictionaryAdd,
                    Step::Value(_) => RecordKind::Value,
                    Step::NeedMore => {
                        assert_eq!(status, DecodeStatus::NeedMore);
                        assert_eq!(typed.position(), start);
                        break;
                    }
                };
                assert_eq!(status, DecodeStatus::Record(kind));
                steps.push((step, typed.position()));
            }
            if typed.pending() != 0 {
                assert!(typed.finish().unwrap_err().is_incomplete());
            }
        }

        typed.finish().unwrap();
        assert_eq!(
            steps,
            [
                (Step::Header, 7),
                (Step::DictionaryClear, 11),
                (Step::DictionaryAdd, 20),
                (Step::Value(("x".into(), "y".into())), 33),
            ]
        );
    }
}

#[test]
fn owned_strings_survive_refill_and_dictionary_replacement() {
    let mut decoder = StreamDecoder::new(13).unwrap();
    let input = [CLEAR, ADD, PAIR, CLEAR, b"A\x04\0\0\0\x21z\x0f\n", PAIR].concat();
    let mut reader = input.as_slice();
    let mut values = Vec::new();

    loop {
        match decoder.next_deserialized::<(String, String)>().unwrap() {
            Step::NeedMore => {
                if decoder.read_from(&mut reader, 8).unwrap() == 0 {
                    break;
                }
            }
            Step::Value(pair) => values.push(pair),
            _ => {}
        }
    }

    decoder.finish().unwrap();
    assert_eq!(values, [("x".into(), "y".into()), ("z".into(), "y".into())]);
}

fn rejects<T: DeserializeOwned + std::fmt::Debug>(
    bad: &[u8],
    kind: DecodeErrorKind,
    relative: usize,
) {
    let mut decoder = StreamDecoder::new(1024).unwrap();
    decoder.feed(CLEAR).unwrap();
    assert_eq!(
        decoder.next_record(&mut Ignore).unwrap(),
        DecodeStatus::Record(RecordKind::DictionaryClear)
    );
    decoder.feed(bad).unwrap();
    let mut good = *b"V\0\0\0\0\x03\x61\x0f\n";
    good[1..5].copy_from_slice(&((CLEAR.len() + bad.len()) as u32).to_le_bytes());
    decoder.feed(&good).unwrap();

    let error = decoder.next_deserialized::<T>().unwrap_err();
    let retry = decoder.next_deserialized::<u8>().unwrap_err();
    let callback = decoder.next_record(&mut Ignore).unwrap_err();

    assert_eq!(
        (error.kind(), error.position()),
        (kind, CLEAR.len() + relative)
    );
    assert_eq!(retry, error);
    assert!(!callback.is_incomplete());
    assert_eq!(callback.message(), error.message());
    assert_eq!(decoder.finish().unwrap_err().message(), error.message());
    assert_eq!(decoder.feed(CLEAR).unwrap_err().message(), error.message());
    assert_eq!(decoder.position(), CLEAR.len());
    assert_eq!(decoder.pending(), bad.len() + good.len());
}

#[test]
fn late_batch_failure_and_custom_rejection_latch() {
    #[derive(Debug)]
    struct Reject;
    impl<'de> Deserialize<'de> for Reject {
        fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            u8::deserialize(de)?;
            Err(serde::de::Error::custom("rejected"))
        }
    }

    rejects::<Vec<u8>>(b"V\x04\0\0\0\x08\x0b\x61\x62\x21x\x0c\x0f\n", Data, 11);
    rejects::<Reject>(b"V\x04\0\0\0\x03\x61\x0f\n", Data, 7);
}

#[test]
fn positioned_format_and_limit_errors_latch() {
    rejects::<u8>(b"V\x04\0\0\0\x04\x61\x62\x0f\n", Format, 7);
    rejects::<u8>(b"V\x04\0\0\0\x03\x61\x0f!", Format, 8);
    rejects::<String>(b"V\x04\0\0\0\x03\x21\x0f\n", Format, 7);
    rejects::<String>(b"V\x04\0\0\0\x03\x80\x0f\n", Format, 6);
    rejects::<u8>(b"V\x04\0\0\0\x80\x08", Limit, 0);
    rejects::<u8>(b"A\x04\0\0\0\x21x\x00", Format, 7);
    rejects::<u8>(b"HAU\x62", Format, 3);
}

#[test]
fn callback_framing_failure_is_terminal_for_typed_calls() {
    let mut decoder = StreamDecoder::new(32).unwrap();
    decoder.feed(b"C\x61\x0f!").unwrap();

    let callback = decoder.next_record(&mut Ignore).unwrap_err();
    let typed = decoder.next_deserialized::<u8>().unwrap_err();

    assert_eq!(typed.message(), callback.message());
    assert_eq!((typed.kind(), typed.position()), (Format, 3));
    assert_eq!(decoder.position(), 0);
}

#[cfg(feature = "tokio")]
mod asynchronous {
    use super::*;
    use au::streaming::tokio::{AsyncError, AsyncReader};
    use std::io;
    use std::pin::{Pin, pin};
    use std::task::{Context, Poll, Waker};
    use tokio::io::{AsyncRead, ReadBuf};

    struct Short {
        bytes: std::vec::IntoIter<u8>,
        pending: bool,
        eof_at: Option<usize>,
        fail_at: Option<usize>,
    }

    impl Short {
        fn new(input: Vec<u8>) -> Self {
            Self {
                bytes: input.into_iter(),
                pending: false,
                eof_at: None,
                fail_at: None,
            }
        }
    }

    impl AsyncRead for Short {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if std::mem::take(&mut self.pending) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.pending = true;
            let remaining = Some(self.bytes.len());
            if self.fail_at == remaining {
                self.fail_at = None;
                return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()));
            }
            if self.eof_at == remaining {
                self.eof_at = None;
            } else if let Some(byte) = self.bytes.next() {
                buf.put_slice(&[byte]);
            }
            Poll::Ready(Ok(()))
        }
    }

    fn once<F: Future>(future: F) -> Poll<F::Output> {
        pin!(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    fn complete<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        for _ in 0..128 {
            if let Poll::Ready(result) = once(future.as_mut()) {
                return result;
            }
        }
        panic!("short input stalled")
    }

    #[test]
    fn cancelling_every_pending_poll_matches_sync_steps_and_positions() {
        type Pair = (String, String);
        let input = [HEADER, CLEAR, ADD, PAIR, CLEAR, ADD, PAIR].concat();
        let mut sync = StreamDecoder::new(input.len()).unwrap();
        sync.feed(&input).unwrap();
        let mut reader = AsyncReader::new(Short::new(input), 8, 13).unwrap();
        let mut inspected = 0;
        let mut retained = Vec::new();

        while sync.pending() > 0 {
            let scoped = !retained.is_empty();
            let start = sync.position();
            let expected = sync.next_deserialized::<Pair>().unwrap();
            let before = inspected;
            for buffered in usize::from(start == 0)..=sync.position() - start {
                let result = if scoped {
                    once(reader.next_scoped(|value| {
                        inspected += 1;
                        value.deserialize::<Pair>()
                    }))
                } else {
                    once(reader.next_deserialized::<Pair>())
                };

                if buffered < sync.position() - start {
                    assert!(result.is_pending());
                    assert_eq!(reader.decoder().position(), start);
                    assert_eq!(reader.decoder().pending(), buffered);
                    assert_eq!(inspected, before);
                } else {
                    let Poll::Ready(Ok(step)) = result else {
                        panic!("unexpected {result:?} at {start}");
                    };
                    assert_eq!(step, expected);
                    assert_eq!(reader.decoder().position(), sync.position());
                    assert_eq!(
                        inspected - before,
                        usize::from(scoped && matches!(step, Step::Value(_)))
                    );
                    if let Step::Value(pair) = step {
                        retained.push(pair);
                    }
                }
            }
        }

        assert_eq!(
            retained,
            [("x".into(), "y".into()), ("x".into(), "y".into())]
        );
        reader.finish().unwrap();
    }

    #[test]
    fn scoped_skip_and_latched_failure_match_sync() {
        for payload in [
            b"\x0d$kind&future'version\x61\x0e".as_slice(),
            b"\x61",
            b"\x80",
        ] {
            let mut sync = framed(payload);
            let mut reader = AsyncReader::new(Short::new(frame_bytes(payload)), 8, 64).unwrap();

            let clear = complete(reader.next_scoped(select)).unwrap();
            let expected = sync.next_scoped(select);
            let step = complete(reader.next_scoped(select));

            assert_eq!(clear, Step::DictionaryClear);
            assert_eq!(reader.decoder().position(), sync.position());
            match expected {
                Ok(skip) => assert_eq!(step.unwrap(), skip),
                Err(error) => {
                    let retry = complete(reader.next_deserialized::<u8>());

                    assert!(matches!(step, Err(AsyncError::Decode(e)) if e == error));
                    assert!(matches!(retry, Err(AsyncError::Decode(e)) if e == error));
                }
            }
        }
    }

    #[test]
    fn partial_value_survives_io_error_and_live_eof_before_final_truncation() {
        let mut source = Short::new([CLEAR, ADD, PAIR, &CLEAR[..2]].concat());
        source.fail_at = Some(8);
        source.eof_at = Some(3);
        let mut reader = AsyncReader::new(source, 8, 32).unwrap();

        let clear = complete(reader.next_deserialized::<()>()).unwrap();
        let add = complete(reader.next_deserialized::<()>()).unwrap();
        let failure = complete(reader.next_deserialized::<()>());
        let live = complete(reader.next_scoped::<()>(|_| unreachable!())).unwrap();

        assert_eq!(clear, Step::DictionaryClear);
        assert_eq!(add, Step::DictionaryAdd);
        assert!(
            matches!(failure, Err(AsyncError::Io(e)) if e.kind() == io::ErrorKind::ConnectionReset)
        );
        assert_eq!(live, Step::NeedMore);
        assert_eq!(reader.decoder().pending(), PAIR.len() - 1);
        assert!(reader.finish().unwrap_err().is_incomplete());

        let pair = complete(reader.next_scoped(|v| v.deserialize::<(String, String)>())).unwrap();
        let tail = complete(reader.next_deserialized::<()>()).unwrap();

        assert_eq!(pair, Step::Value(("x".into(), "y".into())));
        assert_eq!(tail, Step::NeedMore);
        assert_eq!(reader.decoder().pending(), 2);
        assert!(reader.finish().unwrap_err().is_incomplete());
    }
}
