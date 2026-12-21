#![no_main]
use au::{handler::ValueHandler, streaming::{DecodeStatus, StreamDecoder}};
use libfuzzer_sys::fuzz_target;

struct Sink;
impl ValueHandler for Sink {}

fuzz_target!(|data: &[u8]| {
    let mut decoder = StreamDecoder::new(4096).unwrap();
    let mut sink = Sink;
    for chunk in data.chunks(31) {
        let Ok(n) = decoder.feed(chunk) else { return; };
        loop {
            match decoder.next_record(&mut sink) {
                Ok(DecodeStatus::Record(_)) => {},
                Ok(DecodeStatus::NeedMore) => break,
                Err(_) => return,
            }
        }
        if n != chunk.len() { return; }
    }
    let _ = decoder.finish();
});
