/// A native AU timestamp: marker `0x04` followed by eight little-endian bytes.
/// Preserves the full unsigned nanosecond count without timezone conversion.
///
/// With `serde`, use this type in derived fields to require a native timestamp.
/// Use `u64` to also accept plain integers. Serde buffering (e.g. internal tags,
/// untagged enums or flattened fields) loses the marker, so replaying a buffered
/// value as `Timestamp` fails. AU's `with_enum_tag` decodes fields directly.
///
/// ```
/// # #[cfg(feature = "serde")]
/// #[derive(serde::Deserialize)]
/// struct Event {
///     timestamp: au::Timestamp,
/// }
///
/// let time = au::Timestamp::from_nanos(u64::MAX);
/// assert_eq!(time.as_nanos(), u64::MAX);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Timestamp(u64);

impl Timestamp {
    /// Wraps the count received by [`crate::handler::ValueHandler::on_time`].
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Returns the count for [`crate::writer::AuWriter::nanos`].
    pub const fn as_nanos(self) -> u64 {
        self.0
    }
}

#[cfg(feature = "serde")]
pub(crate) const NAME: &str = "$au::private::Timestamp";

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for Timestamp {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct TimestampVisitor;

        impl serde::de::Visitor<'_> for TimestampVisitor {
            type Value = Timestamp;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a native AU timestamp")
            }

            // AU calls this directly after checking the marker. Accepting
            // visit_newtype_struct would also admit buffered plain integers.
            fn visit_u64<E>(self, nanos: u64) -> Result<Timestamp, E> {
                Ok(Timestamp::from_nanos(nanos))
            }
        }

        de.deserialize_newtype_struct(NAME, TimestampVisitor)
    }
}
