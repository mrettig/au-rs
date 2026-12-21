use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Event {
    Note(Note),
    Collection(Collection),
}

#[derive(Deserialize)]
pub(super) struct Note {
    pub timestamp: u64,
    pub text: String,
}

#[derive(Deserialize)]
pub(super) struct Collection {
    pub timestamp: u64,
    pub items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Item {
    Text(Text),
    Point(Point),
}

#[derive(Deserialize)]
pub(super) struct Text {
    pub text: String,
}

#[derive(Deserialize)]
pub(super) struct Point {
    pub x: i32,
    pub y: i32,
    pub label: Option<String>,
}

pub(super) fn decode(data: &[u8]) -> Option<Output<Event>> {
    let decoder = StreamDecoder::new(4 << 20).ok()?.with_enum_tag("kind");
    try_drain_with(data, decoder, |d| d.next_deserialized::<Event>().ok())
}
