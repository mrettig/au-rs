//! AU v1 scaling. Refill sizes are bytes; small-record throughput counts V records.
use super::*;
use au::streaming::{DecodeStatus, StreamDecoder};
use criterion::{BenchmarkGroup, measurement::WallTime};
use std::io::{self, Read};
use std::time::Duration;

const KIB: usize = 1024;
const LIMIT: usize = 4 * 1024 * KIB;

// A single add, followed by a tiny V referencing its first and last entries.
fn dictionary(entries: usize) -> Vec<u8> {
    let mut data = b"HAU\x61\x20\x0f\nC\x61\x0f\nA\x04\0\0\0".to_vec();
    for i in 0..entries {
        data.extend_from_slice(format!("\x27{i:07}").as_bytes());
    }
    data.extend_from_slice(b"\x0f\nV");
    data.extend_from_slice(&((8 * entries + 7) as u32).to_le_bytes());
    // Both benchmark sizes use a three-byte varint for the last index.
    let last = entries - 1;
    assert!((1 << 14..1 << 21).contains(&last));
    data.extend_from_slice(&[
        9,
        0x0b,
        0x80,
        0x0a,
        last as u8 | 128,
        (last >> 7) as u8 | 128,
        (last >> 14) as u8,
        0x0c,
        0x0f,
        10,
    ]);
    data
}

pub(super) fn encode(records: usize, write: impl Fn(&mut AuWriter, usize)) -> Vec<u8> {
    let mut enc = AuEncoder::new();
    let mut data = Vec::new();
    for i in 0..records {
        if i != 0 && i.is_multiple_of(256) {
            enc.clear_dictionary(true);
        }
        enc.encode(
            |w| write(w, i),
            |a, b| {
                data.extend_from_slice(a);
                data.extend_from_slice(b);
                a.len() + b.len()
            },
        );
    }
    data
}

#[derive(Default)]
pub(super) struct Checksum(pub(super) u64);

impl ValueHandler for Checksum {
    fn on_string_fragment(&mut self, bytes: &[u8]) {
        // Sample rather than hashing a multi-MiB payload in the timed loop.
        self.on_uint(
            0,
            (bytes.len() as u64) << 8 | u64::from(*bytes.last().unwrap_or(&0)),
        );
    }
    fn on_uint(&mut self, _: usize, n: u64) {
        self.0 = self.0.rotate_left(7).wrapping_add(n);
    }
    fn on_int(&mut self, pos: usize, n: i64) {
        self.on_uint(pos, n as u64);
    }
    fn on_double(&mut self, pos: usize, n: f64) {
        self.on_uint(pos, n.to_bits());
    }
    fn on_bool(&mut self, pos: usize, b: bool) {
        self.on_uint(pos, b.into());
    }
}

fn contiguous(data: &[u8]) -> u64 {
    let mut sum = Checksum::default();
    let mut dict = Dictionary::new();
    parse_stream(
        &mut BufferByteSource::new(data),
        &mut AuRecordHandler::new(&mut dict, &mut sum),
        true,
    )
    .unwrap();
    sum.0
}

fn drain(mut refill: impl FnMut(&mut StreamDecoder) -> usize) -> (u64, usize) {
    let mut decoder = StreamDecoder::new(LIMIT).unwrap();
    let mut sum = Checksum::default();
    loop {
        while let DecodeStatus::Record(_) = decoder.next_record(&mut sum).unwrap() {}
        if refill(&mut decoder) == 0 {
            break;
        }
    }
    decoder.finish().unwrap();
    (sum.0, decoder.peak_capacity())
}

struct ShortReads<'a> {
    data: &'a [u8],
    #[cfg(feature = "tokio")]
    pending: bool,
}

impl Read for ShortReads<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(KIB);
        self.data.read(&mut buf[..n])
    }
}

#[cfg(feature = "tokio")]
impl tokio::io::AsyncRead for ShortReads<'_> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        self.pending = !self.pending;
        if self.pending {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let n = self.read(buf.initialize_unfilled())?;
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "tokio")]
fn asynchronous(input: impl tokio::io::AsyncRead + Unpin, chunk: usize) -> (u64, usize) {
    use std::task::{Context, Poll, Waker};
    let mut reader = au::streaming::tokio::AsyncReader::new(input, chunk, LIMIT).unwrap();
    let mut sum = Checksum::default();
    // In-memory sources are either ready or immediately self-waking.
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(result) = reader.poll_next_record(&mut cx, &mut sum)
            && result.unwrap() == DecodeStatus::NeedMore
        {
            break;
        }
    }
    reader.finish().unwrap();
    (sum.0, reader.decoder().peak_capacity())
}

fn feed(mut data: &[u8], chunk: usize) -> (u64, usize) {
    drain(|d| {
        let n = d.feed(&data[..chunk.min(data.len())]).unwrap();
        data = &data[n..];
        n
    })
}

fn read_from(mut input: impl Read, reservation: usize) -> (u64, usize) {
    drain(|d| d.read_from(&mut input, reservation).unwrap())
}

fn streaming_group<'a>(c: &'a mut Criterion, name: &str) -> BenchmarkGroup<'a, WallTime> {
    let mut group = c.benchmark_group(format!("streaming/{name}"));
    group
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .sample_size(10);
    group
}

fn checked(
    group: &mut BenchmarkGroup<'_, WallTime>,
    id: BenchmarkId,
    expected: u64,
    max_peak: usize,
    run: impl Fn() -> (u64, usize),
) {
    let (sum, peak) = run();
    assert_ne!(expected, 0);
    assert_eq!(sum, expected);
    assert!(peak <= max_peak, "peak: {peak}");
    group.bench_function(id, |b| b.iter(&run));
}

pub fn bench_streaming(c: &mut Criterion) {
    // Check for rescanning as dictionary size doubles.
    for entries in [65536, 131072] {
        let data = dictionary(entries);
        let expected = contiguous(&data);
        let mut group = streaming_group(c, &format!("add_{entries}"));
        group.measurement_time(Duration::from_secs(4));
        group.throughput(Throughput::Bytes(data.len() as u64));
        for (size, chunk) in [("512", 512), ("whole", data.len())] {
            checked(
                &mut group,
                BenchmarkId::new("feed", size),
                expected,
                LIMIT,
                || feed(&data, chunk),
            );
        }
    }

    // Measure reservation and Pending costs with fixed 1 KiB reads.
    let payload = "x".repeat(2 * 1024 * KIB);
    let large = encode(1, |w, _| {
        w.value_str_intern(&payload, InternMode::ForceExplicit);
    });
    let expected = contiguous(&large);
    let short = || ShortReads {
        data: &large,
        #[cfg(feature = "tokio")]
        pending: false,
    };
    let mut group = streaming_group(c, "value_2MiB");
    group.throughput(Throughput::Bytes(large.len() as u64));
    for (method, reservation) in [("read_from", KIB), ("read_from_1KiB", 64 * KIB)] {
        checked(
            &mut group,
            BenchmarkId::new(method, reservation),
            expected,
            LIMIT,
            || read_from(short(), reservation),
        );
    }
    #[cfg(feature = "tokio")]
    checked(
        &mut group,
        BenchmarkId::new("tokio_1KiB_pending", 64 * KIB),
        expected,
        LIMIT,
        || asynchronous(short(), 64 * KIB),
    );
    group.finish();

    // Compare streaming and contiguous parsing for small records.
    let small = encode_to_vec(8192);
    let mut group = streaming_group(c, "small");
    group.throughput(Throughput::Elements(8192));
    group.bench_function("parse_stream", |b| b.iter(|| contiguous(black_box(&small))));
    checked(
        &mut group,
        BenchmarkId::new("feed", 4096),
        contiguous(&small),
        8192,
        || feed(&small, 4096),
    );
    group.finish();

    // Check that input storage stays bounded across dictionary clears.
    let mixed = encode(65536, |w, i| write_sample_record(w, (i % 256) as u64));
    let mut group = streaming_group(c, "clears_65536");
    group.throughput(Throughput::Elements(65536));
    checked(
        &mut group,
        BenchmarkId::new("read_from", 4096),
        contiguous(&mixed),
        8192,
        || read_from(mixed.as_slice(), 4096),
    );
}
