use super::*;

mod checks;
mod inline;
mod manual;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Root {
    Note { timestamp: u64, text: String },
    Collection { timestamp: u64, items: Vec<Child> },
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Child {
    Text {
        text: String,
    },
    Point {
        x: i32,
        y: i32,
        label: Option<String>,
    },
}

const BASE: u64 = 1_700_000_000_000_000_000;

fn kind(w: &mut AuWriter, tag: &str) {
    w.key("kind");
    w.value_str_intern(tag, ForceIntern);
}

fn fixture(roots: usize, width: usize) -> (Vec<u8>, Vec<Root>) {
    let data = encode(roots, |w, i| {
        w.map(|w| {
            w.key("timestamp");
            w.nanos(BASE + i as u64);
            if i % 2 == 1 {
                kind(w, "note");
                w.key("text");
                w.value_str_intern(&format!("note-{i}"), ForceExplicit);
                return;
            }
            kind(w, "collection");
            w.key("items");
            w.array(|w| {
                for j in 0..width {
                    let n = i * width + j;
                    w.map(|w| {
                        if j % 2 == 0 {
                            kind(w, "text");
                            w.key("text");
                            w.value_str_intern(&format!("東京-{n:04}"), ForceExplicit);
                        } else {
                            kind(w, "point");
                            w.kv_i64("x", -(n as i64));
                            w.kv_i64("y", n as i64);
                            match n % 3 {
                                0 => {
                                    w.key("label");
                                    w.value_str_intern("origin", ForceIntern);
                                }
                                1 => {
                                    w.key("label");
                                    w.null();
                                }
                                _ => (),
                            }
                        }
                    });
                }
            });
        });
    });

    let expected = (0..roots)
        .map(|i| {
            let timestamp = BASE + i as u64;
            if i % 2 == 1 {
                return Root::Note {
                    timestamp,
                    text: format!("note-{i}"),
                };
            }
            let items = (i * width..(i + 1) * width)
                .map(|n| {
                    if n % 2 == 0 {
                        Child::Text {
                            text: format!("東京-{n:04}"),
                        }
                    } else {
                        Child::Point {
                            x: -(n as i32),
                            y: n as i32,
                            label: n.is_multiple_of(3).then(|| "origin".into()),
                        }
                    }
                })
                .collect();
            Root::Collection { timestamp, items }
        })
        .collect();
    (data, expected)
}

fn derived(data: &[u8]) -> Option<Output<Root>> {
    try_drain(data, |d| d.next_deserialized::<Root>().ok())
}

pub(super) fn bench(group: &mut BenchmarkGroup<'_, WallTime>) {
    checks::validate(manual::decode);
    checks::validate(derived);
    checks::validate(checks::inline_values);
    checks::late_tags();
    // Contrast frequent root dispatch with child dispatch in one large collection.
    for (shape, roots, width) in [("small", 1024, 8), ("large", 1, 8192)] {
        let (data, expected) = fixture(roots, width);
        let (actual, end) = checks::inline_values(&data).unwrap();
        assert_eq!(end, data.len());
        assert_eq!(actual, expected);
        drop(actual);
        group.throughput(Throughput::Bytes(data.len() as u64));
        group.bench_function(format!("dispatch/{shape}/inline"), |b| {
            b.iter(|| inline::decode(&data).unwrap())
        });
        case(
            group,
            &format!("dispatch/{shape}/manual"),
            &data,
            &expected,
            |input| manual::decode(input).unwrap(),
        );
        case(
            group,
            &format!("dispatch/{shape}/derive"),
            &data,
            &expected,
            |input| derived(input).unwrap(),
        );
    }
}
