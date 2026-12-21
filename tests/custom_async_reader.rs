//! An external adapter: only the public runtime-independent API is available.
use au::{
    handler::ValueHandler,
    streaming::{DecodeStatus, RecordKind, StreamDecoder},
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

struct Source {
    step: usize,
}

impl Source {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        buf.fill(0xff); // Only the reported prefix may become input.
        self.step += 1;
        match self.step {
            1 => {
                buf[..2].copy_from_slice(b"C\x61");
                Poll::Ready(Ok(2))
            }
            2 => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            3 => Poll::Ready(Err(io::Error::other("retryable source failure"))),
            4 => Poll::Ready(Ok(0)), // Temporary EOF in the middle of a record.
            5 => {
                buf[..2].copy_from_slice(b"\x0f\n");
                Poll::Ready(Ok(2))
            }
            _ => Poll::Ready(Ok(0)),
        }
    }
}

fn poll_next_record(
    decoder: &mut StreamDecoder,
    source: &mut Source,
    cx: &mut Context<'_>,
    handler: &mut impl ValueHandler,
) -> Poll<io::Result<DecodeStatus>> {
    loop {
        match decoder.next_record(handler).map_err(io::Error::other)? {
            record @ DecodeStatus::Record(_) => return Poll::Ready(Ok(record)),
            DecodeStatus::NeedMore => {}
        }
        let mut refill = decoder.prepare_read(8)?;
        let n = match source.poll_read(cx, refill.buffer()) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(result) => result?,
        };
        refill.commit(n)?;
        if n == 0 {
            return Poll::Ready(Ok(DecodeStatus::NeedMore));
        }
    }
}

struct WakeCount(AtomicUsize);
impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
struct Handler;
impl ValueHandler for Handler {}

#[test]
fn pending_error_and_temporary_eof_preserve_short_read() {
    let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waker = Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    let mut decoder = StreamDecoder::new(8).unwrap();
    let mut source = Source { step: 0 };
    let mut handler = Handler;

    assert!(poll_next_record(&mut decoder, &mut source, &mut cx, &mut handler).is_pending());
    assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
    assert_eq!(decoder.pending(), 2);
    assert_eq!(decoder.position(), 0);

    assert!(matches!(
        poll_next_record(&mut decoder, &mut source, &mut cx, &mut handler),
        Poll::Ready(Err(_))
    ));
    assert_eq!(decoder.pending(), 2);

    assert!(matches!(
        poll_next_record(&mut decoder, &mut source, &mut cx, &mut handler),
        Poll::Ready(Ok(DecodeStatus::NeedMore))
    ));
    assert!(decoder.finish().unwrap_err().is_incomplete());
    assert_eq!(decoder.pending(), 2);

    assert!(matches!(
        poll_next_record(&mut decoder, &mut source, &mut cx, &mut handler),
        Poll::Ready(Ok(DecodeStatus::Record(RecordKind::DictionaryClear)))
    ));
    assert_eq!(decoder.position(), 4);
    assert_eq!(decoder.pending(), 0);
    decoder.finish().unwrap();

    assert!(matches!(
        poll_next_record(&mut decoder, &mut source, &mut cx, &mut handler),
        Poll::Ready(Ok(DecodeStatus::NeedMore))
    ));
    assert_eq!(decoder.position(), 4); // Compaction preserves absolute positions.
    decoder.finish().unwrap();
}

#[test]
fn refill_bounds_and_abandoned_reservations() {
    let mut decoder = StreamDecoder::new(4).unwrap();

    assert!(matches!(decoder.prepare_read(0), Err(e) if e.kind() == io::ErrorKind::InvalidInput));
    decoder.feed(b"C\x61").unwrap();

    {
        let mut refill = decoder.prepare_read(usize::MAX).unwrap();
        assert_eq!(refill.buffer().len(), 2);
        refill.buffer().fill(0xff);
        // Abandoning a read (including cancellation) commits nothing.
    }
    assert_eq!(decoder.pending(), 2);

    let mut refill = decoder.prepare_read(8).unwrap();
    refill.buffer().fill(0xfe);

    assert_eq!(
        refill.commit(usize::MAX).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(decoder.pending(), 2);

    let mut refill = decoder.prepare_read(8).unwrap();
    refill.buffer().copy_from_slice(b"\x0f\n");
    refill.commit(2).unwrap();

    assert!(matches!(decoder.prepare_read(1), Err(e) if e.kind() == io::ErrorKind::InvalidInput));
    assert_eq!(
        decoder.next_record(&mut Handler).unwrap(),
        DecodeStatus::Record(RecordKind::DictionaryClear)
    );
    assert_eq!(decoder.position(), 4);
    decoder.finish().unwrap();
}

#[test]
fn mixed_refills_fit_exact_value_and_retry_unaccepted_suffix() {
    #[derive(Default)]
    struct Payload(Vec<u8>);
    impl ValueHandler for Payload {
        fn on_string_start(&mut self, pos: usize, len: usize) {
            assert_eq!((pos, len), (10, 16));
        }

        fn on_string_fragment(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
    }

    let clear = b"Ca\x0f\n";
    let value = b"V\x04\0\0\0\x13\x30abcdefghijklmnop\x0f\n";
    let stream = [clear.as_slice(), value, clear].concat();
    let limit = value.len();
    let cleared = DecodeStatus::Record(RecordKind::DictionaryClear);

    for split in clear.len()..=limit {
        let mut decoder = StreamDecoder::new(limit).unwrap();
        let mut payload = Payload::default();
        let mut rest = stream.as_slice();

        assert_eq!(decoder.read_from(&mut rest, split).unwrap(), split);
        assert_eq!(decoder.next_record(&mut payload).unwrap(), cleared);
        assert_eq!(decoder.position(), clear.len());
        assert_eq!(decoder.pending(), split - clear.len());

        // Once more than four value bytes are pending, compaction overlaps.
        let accepted = decoder.feed(rest).unwrap();
        assert_eq!(accepted, limit + clear.len() - split);
        assert_eq!(decoder.position(), clear.len());
        assert_eq!(decoder.pending(), limit);

        assert_eq!(
            decoder.next_record(&mut payload).unwrap(),
            DecodeStatus::Record(RecordKind::Value)
        );
        assert_eq!(payload.0, b"abcdefghijklmnop");
        assert_eq!(decoder.position(), clear.len() + limit);
        assert_eq!(decoder.pending(), 0);

        assert_eq!(decoder.feed(&rest[accepted..]).unwrap(), clear.len());
        assert_eq!(decoder.next_record(&mut payload).unwrap(), cleared);
        assert_eq!(decoder.position(), stream.len());
        assert_eq!(decoder.pending(), 0);
        decoder.finish().unwrap();
    }
}

#[test]
fn feed_and_short_reads_compact_only_committed_bytes() {
    let mut decoder = StreamDecoder::new(8).unwrap();
    let clear = DecodeStatus::Record(RecordKind::DictionaryClear);

    decoder.prepare_read(5).unwrap().buffer().fill(0xff);
    decoder.finish().unwrap();

    assert_eq!(decoder.read_from(&mut &b"Ca"[..], 5).unwrap(), 2);
    assert_eq!(decoder.pending(), 2);
    assert_eq!(
        decoder.next_record(&mut Handler).unwrap(),
        DecodeStatus::NeedMore
    );

    // Overwrite the reusable suffix and append beyond it.
    assert_eq!(decoder.feed(b"\x0f\nCa").unwrap(), 4);
    assert_eq!(decoder.next_record(&mut Handler).unwrap(), clear);
    assert_eq!(decoder.pending(), 2);

    assert_eq!(decoder.read_from(&mut &b"\x0f\nC"[..], 8).unwrap(), 3);
    assert_eq!(decoder.position(), 4);
    assert_eq!(decoder.next_record(&mut Handler).unwrap(), clear);

    assert_eq!(decoder.feed(b"a\x0f\n").unwrap(), 3);
    assert_eq!(decoder.position(), 8);
    assert_eq!(decoder.next_record(&mut Handler).unwrap(), clear);
    assert_eq!(decoder.position(), 12);
    decoder.finish().unwrap();
}
