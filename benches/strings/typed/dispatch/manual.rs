use super::*;
use Kind::*;
use State::*;
use Token::*;
use au::streaming::RecordKind;

#[derive(Clone, Copy)]
enum Kind {
    Note,
    Collection,
    Text,
    Point,
}

#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Start,
    TimestampKey,
    Timestamp,
    RootKey,
    RootTag,
    Items,
    Element,
    ChildKey,
    ChildTag,
    Key(Kind),
    Body(Kind),
    X,
    Y,
    Label,
    Skip(Kind, usize),
    Done,
    Invalid,
}

enum Token<'a> {
    Map,
    EndMap,
    Array,
    EndArray,
    Str(&'a str),
    Null,
    Integer(i128),
    Other,
}

#[derive(Default)]
struct Handler {
    state: State,
    roots: Vec<Root>,
    timestamp: u64,
    items: Option<Vec<Child>>,
    text: Option<String>,
    x: Option<i32>,
    y: Option<i32>,
    // Distinguish absent from explicit null for duplicate detection.
    label: Option<Option<String>>,
}

impl Handler {
    fn accept(&mut self, token: Token<'_>) {
        self.state = self.advance(token).unwrap_or(Invalid);
    }

    fn advance(&mut self, token: Token<'_>) -> Option<State> {
        Some(match (self.state, token) {
            (Start, Map) => TimestampKey,
            (TimestampKey, Str("timestamp")) => Timestamp,
            (Timestamp, Integer(n)) => {
                self.timestamp = n.try_into().ok()?;
                RootKey
            }
            (RootKey, Str("kind")) => RootTag,
            (RootTag, Str("note")) => Key(Note),
            (RootTag, Str("collection")) => Key(Collection),
            (Key(Collection), Str("items")) => {
                if self.items.is_some() {
                    return None;
                }
                Items
            }
            (Items, Array) => {
                self.items = Some(Vec::new());
                Element
            }
            (Element, EndArray) => Key(Collection),
            (Element, Map) => ChildKey,
            (ChildKey, Str("kind")) => ChildTag,
            (ChildTag, Str("text")) => Key(Text),
            (ChildTag, Str("point")) => Key(Point),
            (Key(k @ (Note | Text)), Str("text")) => {
                if self.text.is_some() {
                    return None;
                }
                Body(k)
            }
            (Body(k), Str(s)) => {
                self.text = Some(s.to_owned());
                Key(k)
            }
            (Key(Point), Str("x")) => X,
            (Key(Point), Str("y")) => Y,
            (Key(Point), Str("label")) => Label,
            (X, Integer(n)) if self.x.is_none() => {
                self.x = Some(n.try_into().ok()?);
                Key(Point)
            }
            (Y, Integer(n)) if self.y.is_none() => {
                self.y = Some(n.try_into().ok()?);
                Key(Point)
            }
            (Label, Str(s)) if self.label.is_none() => {
                self.label = Some(Some(s.to_owned()));
                Key(Point)
            }
            (Label, Null) if self.label.is_none() => {
                self.label = Some(None);
                Key(Point)
            }
            (Key(Text), EndMap) => {
                self.items.as_mut()?.push(Child::Text {
                    text: self.text.take()?,
                });
                Element
            }
            (Key(Point), EndMap) => {
                self.items.as_mut()?.push(Child::Point {
                    x: self.x.take()?,
                    y: self.y.take()?,
                    label: self.label.take().flatten(),
                });
                Element
            }
            (Key(Note), EndMap) => {
                self.roots.push(Root::Note {
                    timestamp: self.timestamp,
                    text: self.text.take()?,
                });
                Done
            }
            (Key(Collection), EndMap) => {
                self.roots.push(Root::Collection {
                    timestamp: self.timestamp,
                    items: self.items.take()?,
                });
                Done
            }
            (Key(_), Str("kind")) | (Key(Note | Collection), Str("timestamp")) => return None,
            (Key(k), Str(_)) => Skip(k, 0),
            // The decoder checks container balance even inside unknown fields.
            (Skip(k, depth), Map | Array) => Skip(k, depth + 1),
            (Skip(k, 1), EndMap | EndArray) | (Skip(k, 0), _) => Key(k),
            (Skip(k, depth), EndMap | EndArray) => Skip(k, depth - 1),
            (Skip(..), _) => self.state,
            _ => return None,
        })
    }
}

impl ValueHandler for Handler {
    fn on_object_start(&mut self) {
        self.accept(Map);
    }
    fn on_object_end(&mut self) {
        self.accept(EndMap);
    }
    fn on_array_start(&mut self) {
        self.accept(Array);
    }
    fn on_array_end(&mut self) {
        self.accept(EndArray);
    }
    fn on_null(&mut self, _: usize) {
        self.accept(Null);
    }
    fn on_bool(&mut self, _: usize, _: bool) {
        self.accept(Other);
    }
    fn on_double(&mut self, _: usize, _: f64) {
        self.accept(Other);
    }
    fn on_int(&mut self, _: usize, n: i64) {
        self.accept(Integer(n.into()));
    }
    fn on_uint(&mut self, _: usize, n: u64) {
        self.accept(Integer(n.into()));
    }
    fn on_time(&mut self, _: usize, n: u64) {
        self.accept(Integer(n.into()));
    }
    fn on_string_fragment(&mut self, bytes: &[u8]) {
        // StreamDecoder supplies a single complete fragment for both encodings.
        match std::str::from_utf8(bytes) {
            Ok(s) => self.accept(Str(s)),
            Err(_) => self.state = Invalid,
        }
    }
}

pub(super) fn decode(mut data: &[u8]) -> Option<Output<Root>> {
    let mut decoder = StreamDecoder::new(4 << 20).ok()?;
    let mut handler = Handler::default();
    loop {
        match decoder.next_record(&mut handler).ok()? {
            DecodeStatus::Record(RecordKind::Value) => {
                if !matches!(handler.state, Done) {
                    return None;
                }
                handler.state = Start;
            }
            DecodeStatus::Record(_) => (),
            DecodeStatus::NeedMore => {
                if decoder.read_from(&mut data, 64 << 10).ok()? == 0 {
                    break;
                }
            }
        }
    }
    decoder.finish().ok()?;
    Some((handler.roots, decoder.position()))
}
