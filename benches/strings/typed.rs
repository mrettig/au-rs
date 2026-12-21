use super::*;
use au::streaming::Step;
use criterion::{BenchmarkGroup, measurement::WallTime};
use serde::{Deserialize, de::DeserializeOwned};

mod dispatch;

#[derive(Debug, Deserialize, PartialEq)]
struct Batch {
    sequence: u64,
    items: Vec<Item>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Item {
    status: String,
    label: String,
}

#[derive(Debug, Deserialize, PartialEq)]
struct Event {
    kind: String,
    items: Vec<Item>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Tagged {
    Update { items: Vec<Item> },
}

#[derive(Deserialize)]
struct Tag<'a> {
    kind: &'a str,
}

type Output<T> = (Vec<T>, usize);

fn via_json(data: &[u8]) -> Output<Batch> {
    let (tree, end) = decode_with_position(data, Owned::<true>::default());
    let batches = tree.roots.into_iter().map(serde_json::from_value);
    (batches.collect::<Result<_, _>>().unwrap(), end)
}

fn try_drain<T>(
    data: &[u8],
    next: impl Fn(&mut StreamDecoder) -> Option<Step<T>>,
) -> Option<Output<T>> {
    try_drain_with(data, StreamDecoder::new(4 << 20).ok()?, next)
}

fn try_drain_with<T>(
    mut data: &[u8],
    mut decoder: StreamDecoder,
    next: impl Fn(&mut StreamDecoder) -> Option<Step<T>>,
) -> Option<Output<T>> {
    let mut values = Vec::new();
    loop {
        match next(&mut decoder)? {
            Step::Value(value) => values.push(value),
            Step::NeedMore => {
                if decoder.read_from(&mut data, 64 << 10).ok()? == 0 {
                    break;
                }
            }
            Step::Header | Step::DictionaryClear | Step::DictionaryAdd => (),
        }
    }
    decoder.finish().ok()?;
    Some((values, decoder.position()))
}

fn drain<T>(data: &[u8], next: impl Fn(&mut StreamDecoder) -> Step<T>) -> Output<T> {
    try_drain(data, |d| Some(next(d))).unwrap()
}

fn direct<T: DeserializeOwned>(data: &[u8]) -> Output<T> {
    drain(data, |d| d.next_deserialized().unwrap())
}

fn project(data: &[u8]) -> Output<bool> {
    drain(data, |d| {
        d.next_scoped(|v| Ok(v.deserialize::<Tag>()?.kind == "update"))
            .unwrap()
    })
}

fn skip(data: &[u8]) -> Output<()> {
    drain(data, |d| d.next_scoped(|_| Ok(())).unwrap())
}

fn inspect(data: &[u8]) -> Output<Event> {
    drain(data, |d| {
        d.next_scoped(|v| match v.deserialize::<Tag>()?.kind {
            "update" => v.deserialize(),
            _ => unreachable!(),
        })
        .unwrap()
    })
}

fn nested(items: usize, tag_first: bool) -> Vec<u8> {
    let tag = |w: &mut AuWriter| {
        w.key("kind");
        w.value_str_intern("update", ForceIntern);
    };
    encode(1, |w, _| {
        w.map(|w| {
            if tag_first {
                tag(w);
            }
            w.key("items");
            w.array(|w| {
                for i in 0..items {
                    w.map(|w| {
                        w.key("status");
                        w.value_str_intern("active", ForceIntern);
                        w.key("label");
                        w.value_str_intern(&format!("東京-{i:04}"), ForceExplicit);
                    });
                }
            });
            if !tag_first {
                tag(w);
            }
        });
    })
}

fn case<T: PartialEq + std::fmt::Debug>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    name: &str,
    data: &[u8],
    expected: &[T],
    run: impl Fn(&[u8]) -> Output<T>,
) {
    let (values, end) = run(data);
    assert_eq!(end, data.len());
    assert_eq!(values.len(), expected.len());
    assert_eq!(values, expected);
    drop(values);
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_function(name, |b| b.iter(|| run(data)));
}

pub(super) fn bench(c: &mut Criterion, batch: &[u8], expected: Vec<Value>) {
    let mut group = c.benchmark_group("typed");
    group
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
        .sample_size(10);

    // Both produce the same owned batches; callbacks retain the JSON trees until conversion.
    let batches: Vec<Batch> = serde_json::from_value(Value::Array(expected)).unwrap();
    case(&mut group, "batch/callback_json", batch, &batches, via_json);
    case(&mut group, "batch/direct", batch, &batches, direct);

    for scale in [1, 2] {
        let count = 4096 * scale;
        let late = nested(count, false);
        let items = (0..count)
            .map(|i| Item {
                status: "active".into(),
                label: format!("東京-{i:04}"),
            })
            .collect::<Vec<_>>();
        // Vary only the internal tag position when decoding the owned enum.
        if scale == 1 {
            let tagged = [Tagged::Update {
                items: items.clone(),
            }];
            let early = nested(count, true);
            case(&mut group, "tagged/first", &early, &tagged, direct);
            case(&mut group, "tagged/last", &late, &tagged, direct);
        }
        // With a late tag, compare projection and skip with two-pass inspection and direct decode.
        let full = [Event {
            kind: "update".into(),
            items,
        }];
        let id = |name: &str| format!("late_{scale}x/{name}");
        case(&mut group, &id("projection_only"), &late, &[true], project);
        case(&mut group, &id("validated_skip"), &late, &[()], skip);
        case(&mut group, &id("inspect_then_full"), &late, &full, inspect);
        case(&mut group, &id("direct_full"), &late, &full, direct);
    }
    dispatch::bench(&mut group);
}
