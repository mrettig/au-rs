use super::*;

// Untimed comparison only; timed inline decoding returns its own Vec directly.
pub(super) fn inline_values(data: &[u8]) -> Option<Output<Root>> {
    use inline::{Collection, Event, Item, Note, Point, Text};
    use std::alloc::Layout;
    assert_eq!(Layout::new::<Event>(), Layout::new::<Root>());
    assert_eq!(Layout::new::<Item>(), Layout::new::<Child>());
    let (values, end) = inline::decode(data)?;
    let roots = values
        .into_iter()
        .map(|event| match event {
            Event::Note(Note { timestamp, text }) => Root::Note { timestamp, text },
            Event::Collection(Collection { timestamp, items }) => Root::Collection {
                timestamp,
                items: items
                    .into_iter()
                    .map(|item| match item {
                        Item::Text(Text { text }) => Child::Text { text },
                        Item::Point(Point { x, y, label }) => Child::Point { x, y, label },
                    })
                    .collect(),
            },
        })
        .collect();
    Some((roots, end))
}

fn root(fields: impl Fn(&mut AuWriter)) -> Vec<u8> {
    encode(1, |w, _| {
        w.map(&fields);
    })
}

fn child(fields: impl Fn(&mut AuWriter)) -> Vec<u8> {
    root(|w| {
        w.kv_u64("timestamp", u64::MAX);
        kind(w, "collection");
        w.key("items");
        w.start_array().map(&fields).end_array();
    })
}

fn note(w: &mut AuWriter) {
    w.kv_u64("timestamp", 1);
    kind(w, "note");
    w.kv_str("text", "ok");
}

fn point(w: &mut AuWriter) {
    kind(w, "point");
    w.kv_i64("y", i32::MAX.into());
    w.kv_i64("x", i32::MIN.into());
}

pub(super) fn validate(decode: impl Fn(&[u8]) -> Option<Output<Root>>) {
    let valid = child(|w| {
        point(w);
        w.kv_bool("unknown", true);
        w.key("extra");
        w.start_array().map(note).end_array();
        w.kv_str("label", "");
    });
    let expected = Root::Collection {
        timestamp: u64::MAX,
        items: vec![Child::Point {
            x: i32::MIN,
            y: i32::MAX,
            label: Some(String::new()),
        }],
    };
    assert_eq!(decode(&valid), Some((vec![expected], valid.len())));

    let reject = |data: Vec<u8>| assert!(decode(&data).is_none(), "accepted {data:?}");
    reject(root(|w| {
        kind(w, "note");
        w.kv_str("text", "ok");
    }));
    reject(root(|w| {
        w.kv_i64("timestamp", -1);
        kind(w, "note");
        w.kv_str("text", "ok");
    }));
    reject(root(|w| {
        w.kv_u64("timestamp", 0);
        kind(w, "collection");
    }));
    reject(root(|w| {
        w.kv_u64("timestamp", 0);
        kind(w, "other");
    }));
    reject(child(|w| kind(w, "other")));
    reject(child(|w| kind(w, "text")));
    reject(child(|w| {
        kind(w, "text");
        w.key("text");
        w.null();
    }));
    reject(child(|w| {
        kind(w, "point");
        w.kv_i64("x", 0);
    }));
    for x in [i32::MIN as i64 - 1, i32::MAX as i64 + 1] {
        reject(child(|w| {
            kind(w, "point");
            w.kv_i64("x", x);
            w.kv_i64("y", 1);
        }));
    }
    for key in ["timestamp", "kind"] {
        reject(root(|w| {
            note(w);
            w.key(key);
            w.null();
        }));
        reject(root(|w| {
            w.kv_u64("timestamp", 1);
            kind(w, "collection");
            w.key("items");
            w.start_array().end_array();
            w.key(key);
            w.null();
        }));
    }
    reject(child(|w| {
        point(w);
        w.key("kind");
        w.null();
    }));
    reject(child(|w| {
        kind(w, "text");
        w.kv_str("text", "ok");
        w.key("kind");
        w.null();
    }));
    reject(root(|w| {
        note(w);
        w.kv_u64("timestamp", 2);
    }));
    for empty in [true, false] {
        reject(root(|w| {
            w.kv_u64("timestamp", 1);
            kind(w, "collection");
            for _ in 0..2 {
                w.key("items");
                w.start_array();
                if !empty {
                    w.map(point);
                }
                w.end_array();
            }
        }));
    }
    reject(root(|w| {
        note(w);
        w.kv_str("text", "again");
    }));
    reject(child(|w| {
        point(w);
        kind(w, "point");
    }));
    reject(child(|w| {
        point(w);
        w.kv_i64("x", 1);
    }));
    reject(child(|w| {
        point(w);
        w.key("label");
        w.null();
        w.kv_str("label", "again");
    }));

    let mut tail = encode(2, |w, _| {
        w.map(note);
    });
    let last = tail.windows(2).rposition(|s| s == b"ok").unwrap();
    tail[last] = 0xff;
    reject(tail);
    reject(valid[..valid.len() - 1].to_vec());
}

pub(super) fn late_tags() {
    let check = |data: Vec<u8>, expected: Root| {
        assert!(manual::decode(&data).is_none());
        let expected = Some((vec![expected], data.len()));
        assert_eq!(derived(&data), expected);
        assert_eq!(inline_values(&data), expected);
    };
    check(
        root(|w| {
            kind(w, "note");
            w.kv_u64("timestamp", 1);
            w.kv_str("text", "ok");
        }),
        Root::Note {
            timestamp: 1,
            text: "ok".into(),
        },
    );
    check(
        root(|w| {
            w.kv_u64("timestamp", 1);
            w.kv_str("text", "ok");
            kind(w, "note");
        }),
        Root::Note {
            timestamp: 1,
            text: "ok".into(),
        },
    );
    check(
        child(|w| {
            w.kv_str("text", "ok");
            kind(w, "text");
        }),
        Root::Collection {
            timestamp: u64::MAX,
            items: vec![Child::Text { text: "ok".into() }],
        },
    );
}
