use super::{
    BufferByteSource, Marker, ParseError, SMALL_INT_NEGATIVE, SMALL_INT_POSITIVE,
    inline_string_len, read_double, read_le_u64, read_string_operand, read_varint, small_dict_ref,
};
use crate::dictionary::Dict;
use serde::de::{self, Deserialize, DeserializeSeed, Error as _, IgnoredAny, Visitor};
use std::fmt;

// Recursive Serde visitors use more stack per container than callbacks.
const MAX_DEPTH: usize = 256;

#[cfg(test)]
mod tests;

mod inline;

#[derive(Clone, Debug)]
enum Cause {
    Format(ParseError),
    Data(String),
    Limit,
}

#[derive(Clone, Debug)]
struct Error {
    cause: Cause,
    pos: Option<usize>,
}

impl Error {
    #[cold]
    const fn format(pos: usize, error: ParseError) -> Self {
        Self {
            cause: Cause::Format(error),
            pos: Some(pos),
        }
    }

    #[cold]
    fn invalid(pos: usize, message: &'static str) -> Self {
        Self::format(pos, ParseError::new(message))
    }

    #[cold]
    fn expected_value(pos: usize) -> Self {
        Self::format(pos, ParseError::incomplete("Expected value"))
    }

    #[cold]
    fn unexpected_marker(pos: usize, tag: u8) -> Self {
        Self::format(
            pos,
            ParseError::new(format!("Unexpected value marker 0x{tag:02x}")),
        )
    }

    #[cold]
    const fn limit(pos: usize) -> Self {
        Self {
            cause: Cause::Limit,
            pos: Some(pos),
        }
    }

    #[cold]
    fn into_parse_error(self, start: usize) -> ParseError {
        use crate::error::DecodeErrorKind;

        let pos = self.pos.unwrap_or(start);
        match self.cause {
            Cause::Format(error) => error.at(pos),
            Cause::Data(message) => ParseError::new(message).located(pos, DecodeErrorKind::Data),
            Cause::Limit => ParseError::limit("nesting limit exceeded", pos),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(pos) = self.pos {
            write!(f, "at byte {pos}: ")?;
        }
        match &self.cause {
            Cause::Format(error) => error.fmt(f),
            Cause::Data(message) => f.write_str(message),
            Cause::Limit => f.write_str("nesting limit exceeded"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.cause {
            Cause::Format(error) => Some(error),
            _ => None,
        }
    }
}

impl de::Error for Error {
    #[cold]
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self {
            cause: Cause::Data(msg.to_string()),
            pos: None,
        }
    }
}

struct Deserializer<'de> {
    enum_tag: Option<&'static str>,
    source: BufferByteSource<'de>,
    dict: &'de Dict,
    first_error: Option<Error>,
    depth: usize,
    key: bool,
}

pub(crate) fn deserialize<'de, T: Deserialize<'de>>(
    source: BufferByteSource<'de>,
    dict: &'de Dict,
    enum_tag: Option<&'static str>,
) -> Result<T, ParseError> {
    let start = source.pos();
    decode(source, dict, enum_tag).map_err(|error| error.into_parse_error(start))
}

fn decode<'de, T: Deserialize<'de>>(
    source: BufferByteSource<'de>,
    dict: &'de Dict,
    enum_tag: Option<&'static str>,
) -> Result<T, Error> {
    let start = source.pos();
    let mut de = Deserializer {
        enum_tag,
        source,
        dict,
        first_error: None,
        depth: 0,
        key: false,
    };
    let result = T::deserialize(&mut de);
    if let Some(error) = de.first_error {
        return Err(error);
    }
    let value = result.map_err(|mut error| {
        error.pos.get_or_insert(de.source.pos());
        error
    })?;
    if de.source.pos() == start {
        return Err(Error::invalid(start, "Missing root value"));
    }
    if de.source.peek().is_some() {
        return Err(Error::invalid(de.source.pos(), "Trailing payload"));
    }
    Ok(value)
}

impl<'de> Deserializer<'de> {
    // A custom target can catch or replace an error returned by a nested call.
    #[cold]
    fn remember(&mut self, mut error: Error) -> Error {
        error.pos.get_or_insert(self.source.pos());
        self.first_error.get_or_insert_with(|| error.clone());
        error
    }

    #[cold]
    fn operand_error(source: &BufferByteSource, error: ParseError) -> Error {
        let pos = if error.is_incomplete() {
            source.end_pos()
        } else {
            source.pos() - 1
        };
        Error::format(pos, error)
    }

    #[inline]
    fn raw_string(&mut self) -> Result<Option<&'de [u8]>, Error> {
        let tag = self.tag()?;
        let source = &mut self.source;
        let start = source.pos();
        let raw = if let Some(index) = small_dict_ref(tag) {
            source.next_byte();
            self.dict.at(index)
        } else if let Some(len) = inline_string_len(tag) {
            source.next_byte();
            source.read_bytes(len)
        } else if matches!(Marker::try_from(tag), Ok(Marker::String | Marker::DictRef)) {
            source.next_byte();
            let operand =
                read_string_operand(source).map_err(|e| Self::operand_error(source, e))?;
            if tag == Marker::DictRef as u8 {
                self.dict.at(operand)
            } else {
                source.read_bytes(operand)
            }
        } else {
            return Ok(None);
        }
        .map_err(|e| {
            Error::format(
                if e.is_incomplete() {
                    source.end_pos()
                } else {
                    start
                },
                e,
            )
        })?;
        Ok(Some(raw))
    }

    #[inline]
    fn text(&mut self) -> Result<Option<&'de str>, Error> {
        let tag = self.tag()?;
        let source = &mut self.source;
        let start = source.pos();
        let raw = if let Some(index) = small_dict_ref(tag) {
            source.next_byte();
            self.dict.at(index)
        } else if let Some(len) = inline_string_len(tag) {
            source.next_byte();
            source.read_bytes(len)
        } else if matches!(Marker::try_from(tag), Ok(Marker::String | Marker::DictRef)) {
            source.next_byte();
            let operand =
                read_string_operand(source).map_err(|e| Self::operand_error(source, e))?;
            if tag == Marker::DictRef as u8 {
                self.dict.at(operand)
            } else {
                source.read_bytes(operand)
            }
        } else {
            return Ok(None);
        }
        .map_err(|e| {
            Error::format(
                if e.is_incomplete() {
                    source.end_pos()
                } else {
                    start
                },
                e,
            )
        })?;
        std::str::from_utf8(raw).map(Some).map_err(Error::custom)
    }

    fn scalar<V: Visitor<'de>>(&mut self, visitor: V, bytes: bool) -> Result<V::Value, Error> {
        if let Some(raw) = self.raw_string()? {
            if bytes {
                if self.key {
                    std::str::from_utf8(raw).map_err(Error::custom)?;
                }
                return visitor.visit_borrowed_bytes(raw);
            }
            return visitor.visit_borrowed_str(std::str::from_utf8(raw).map_err(Error::custom)?);
        }
        let tag = self.tag()?;
        match Marker::try_from(tag) {
            Ok(Marker::Null) => {
                self.source.next_byte();
                visitor.visit_unit()
            }
            Ok(Marker::True | Marker::False) => {
                self.source.next_byte();
                visitor.visit_bool(tag == Marker::True as u8)
            }
            Ok(Marker::ArrayStart | Marker::ObjectStart) => {
                self.source.next_byte();
                Err(Error::custom("expected scalar"))
            }
            _ => self.number(visitor, tag),
        }
    }

    #[cold]
    fn wrong_timestamp(&mut self) -> Error {
        let pos = self.source.pos();
        // Preserve format errors for malformed values, including truncated operands.
        if let Err(error) = self.skip() {
            return error;
        }
        let mut error = Error::custom("expected a native AU timestamp");
        error.pos = Some(pos);
        error
    }

    fn number<V: Visitor<'de>>(&mut self, visitor: V, tag: u8) -> Result<V::Value, Error> {
        let source = &mut self.source;
        let start = source.pos();
        source.next_byte();
        if tag & SMALL_INT_NEGATIVE != 0 {
            let n = tag & 0x1f;
            return if tag >= SMALL_INT_POSITIVE || n == 0 {
                visitor.visit_u64(n.into())
            } else {
                visitor.visit_i64(-i64::from(n))
            };
        }
        let magnitude = match Marker::try_from(tag) {
            Ok(Marker::Double) => {
                let value = read_double(source).map_err(|e| Self::operand_error(source, e))?;
                return visitor.visit_f64(value);
            }
            Ok(Marker::Timestamp | Marker::PosInt64 | Marker::NegInt64) => read_le_u64(source),
            Ok(Marker::Varint | Marker::NegVarint) => read_varint(source),
            _ => return Err(Error::unexpected_marker(start, tag)),
        }
        .map_err(|e| Self::operand_error(source, e))?;
        if magnitude != 0 && (tag == Marker::NegVarint as u8 || tag == Marker::NegInt64 as u8) {
            let n = i64::try_from(-i128::from(magnitude))
                .map_err(|_| Error::invalid(start, "Signed int overflows i64"))?;
            visitor.visit_i64(n)
        } else {
            visitor.visit_u64(magnitude)
        }
    }

    #[inline]
    fn tag(&self) -> Result<u8, Error> {
        self.source
            .peek()
            .ok_or_else(|| Error::expected_value(self.source.pos()))
    }

    #[inline]
    fn string_tag(&self) -> Result<bool, Error> {
        let tag = self.tag()?;
        Ok(inline_string_len(tag).is_some()
            || small_dict_ref(tag).is_some()
            || matches!(Marker::try_from(tag), Ok(Marker::String | Marker::DictRef)))
    }

    #[inline]
    fn check_key(&self) -> Result<(), Error> {
        if !self.string_tag()? {
            return Err(Error::invalid(self.source.pos(), "Expected string key"));
        }
        Ok(())
    }

    fn value_tag(&self) -> Result<u8, Error> {
        let tag = self.tag()?;
        if matches!(
            Marker::try_from(tag),
            Ok(Marker::ArrayEnd | Marker::ObjectEnd | Marker::RecordEnd)
        ) {
            return Err(Error::invalid(self.source.pos(), "Unexpected delimiter"));
        }
        Ok(tag)
    }

    #[inline]
    fn seed<S: DeserializeSeed<'de>>(&mut self, seed: S, key: bool) -> Result<S::Value, Error> {
        if let Some(error) = &self.first_error {
            return Err(error.clone());
        }
        if key {
            self.check_key().map_err(|e| self.remember(e))?;
        }
        let start = self.source.pos();
        self.key = key;
        let result = seed.deserialize(&mut *self);
        self.key = false;
        let value = result.map_err(|e| self.remember(e))?;
        if self.source.pos() == start {
            return Err(self.remember(Error::custom("seed consumed no value")));
        }
        Ok(value)
    }

    fn open(&mut self) -> Result<(), Error> {
        if self.depth == MAX_DEPTH {
            return Err(Error::limit(self.source.pos()));
        }
        self.source.next_byte();
        self.depth += 1;
        Ok(())
    }

    fn close(&mut self) {
        self.source.next_byte();
        self.depth -= 1;
    }

    // Track outstanding delimiters without adding recursive visitor frames.
    fn skip(&mut self) -> Result<(), Error> {
        let mut ends = Vec::new();
        loop {
            match Marker::try_from(self.tag()?) {
                Ok(Marker::ArrayStart) => {
                    self.open()?;
                    ends.push(Marker::ArrayEnd);
                }
                Ok(Marker::ObjectStart) => {
                    self.open()?;
                    ends.push(Marker::ObjectEnd);
                }
                _ => {
                    self.scalar(IgnoredAny, true)?;
                }
            }
            loop {
                let Some(&end) = ends.last() else {
                    return Ok(());
                };
                if self.tag()? != end as u8 {
                    if end == Marker::ObjectEnd {
                        self.check_key()?;
                        self.scalar(IgnoredAny, false)?;
                    }
                    break;
                }
                self.close();
                ends.pop();
            }
        }
    }

    fn array<V: Visitor<'de>>(
        &mut self,
        visitor: V,
        len: Option<usize>,
    ) -> Result<V::Value, Error> {
        self.open()?;
        let mut seq = Array { de: self, count: 0 };
        let value = visitor.visit_seq(&mut seq)?;
        while de::SeqAccess::next_element::<IgnoredAny>(&mut seq)?.is_some() {}
        if len.is_some_and(|n| n != seq.count) {
            return Err(Error::custom("wrong tuple length"));
        }
        self.close();
        Ok(value)
    }

    fn object<V: Visitor<'de>>(&mut self, visitor: V) -> Result<V::Value, Error> {
        self.open()?;
        let mut map = Object {
            de: self,
            pending: false,
        };
        let value = visitor.visit_map(&mut map)?;
        if map.pending {
            de::MapAccess::next_value::<IgnoredAny>(&mut map)?;
        }
        while de::MapAccess::next_entry::<IgnoredAny, IgnoredAny>(&mut map)?.is_some() {}
        self.close();
        Ok(value)
    }

    fn enumeration<V: Visitor<'de>>(&mut self, visitor: V) -> Result<V::Value, Error> {
        let unit = self.string_tag()?;
        if !unit {
            if self.value_tag()? != Marker::ObjectStart as u8 {
                return Err(Error::custom("expected variant name or object"));
            }
            self.open()?;
        }
        let mut variant = Variant {
            de: self,
            unit,
            consumed: false,
        };
        let value = visitor.visit_enum(&mut variant)?;
        if !variant.consumed {
            return Err(Error::custom("missing variant"));
        }
        if !unit {
            if self.tag()? != Marker::ObjectEnd as u8 {
                self.check_key()?;
                return Err(Error::custom("expected single variant entry"));
            }
            self.close();
        }
        Ok(value)
    }
}

struct Variant<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    unit: bool,
    consumed: bool,
}

impl<'de> de::EnumAccess<'de> for &mut Variant<'_, 'de> {
    type Error = Error;
    type Variant = Self;
    fn variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<(S::Value, Self), Error> {
        let name = self.de.seed(seed, true)?;
        Ok((name, self))
    }
}

impl<'de> Variant<'_, 'de> {
    fn payload(&mut self) -> Result<&mut Deserializer<'de>, Error> {
        if self.unit {
            return Err(self.de.remember(Error::custom("expected variant payload")));
        }
        self.consumed = true;
        Ok(self.de)
    }
}

impl<'de> de::VariantAccess<'de> for &mut Variant<'_, 'de> {
    type Error = Error;
    fn unit_variant(self) -> Result<(), Error> {
        if !self.unit {
            return Err(self
                .de
                .remember(Error::custom("expected unit variant name")));
        }
        self.consumed = true;
        Ok(())
    }
    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<S::Value, Error> {
        self.payload()?.seed(seed, false)
    }
    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_tuple(self.payload()?, len, visitor)
    }
    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_struct(self.payload()?, "", fields, visitor)
    }
}

struct Array<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    count: usize,
}

impl<'de> de::SeqAccess<'de> for Array<'_, 'de> {
    type Error = Error;
    #[inline]
    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Error> {
        if self.de.source.peek() == Some(Marker::ArrayEnd as u8) {
            return Ok(None);
        }
        self.count += 1;
        self.de.seed(seed, false).map(Some)
    }
}

struct Object<'a, 'de> {
    de: &'a mut Deserializer<'de>,
    pending: bool,
}

impl<'de> de::MapAccess<'de> for Object<'_, 'de> {
    type Error = Error;
    #[inline]
    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Error> {
        if self.pending {
            return Err(self.de.remember(Error::custom("expected map value")));
        }
        if self.de.source.peek() == Some(Marker::ObjectEnd as u8) {
            return Ok(None);
        }
        self.pending = true;
        self.de.seed(seed, true).map(Some)
    }
    #[inline]
    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, Error> {
        if !self.pending {
            return Err(self.de.remember(Error::custom("expected map key")));
        }
        self.pending = false;
        self.de.seed(seed, false)
    }
}

// Preserve the wire type: Serde visitors handle sign, width and integer-to-float conversions.
macro_rules! deserialize_numbers {
    ($($method:ident),+) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
            self.deserialize_u64(visitor)
        }
    )+};
}

impl<'de> de::Deserializer<'de> for &mut Deserializer<'de> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.source.peek().and_then(|b| Marker::try_from(b).ok()) {
            Some(Marker::ArrayStart) => self.array(visitor, None),
            Some(Marker::ObjectStart) => self.object(visitor),
            _ => self.scalar(visitor, false),
        }
        .map_err(|e| self.remember(e))
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.text() {
            Ok(Some(text)) => visitor.visit_borrowed_str(text),
            Ok(None) => return self.deserialize_any(visitor),
            Err(error) => Err(error),
        }
        .map_err(|e| self.remember(e))
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.scalar(visitor, true).map_err(|e| self.remember(e))
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.source.peek() == Some(Marker::Null as u8) {
            self.source.next_byte();
            visitor.visit_none()
        } else {
            visitor.visit_some(&mut *self)
        }
        .map_err(|e| self.remember(e))
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        if name == crate::timestamp::NAME {
            let tag = Marker::Timestamp as u8;
            if self.source.peek() == Some(tag) {
                self.number(visitor, tag)
            } else {
                Err(self.wrong_timestamp())
            }
        } else {
            visitor.visit_newtype_struct(&mut *self)
        }
        .map_err(|e| self.remember(e))
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let tag = self.tag().map_err(|e| self.remember(e))?;
        if !(SMALL_INT_NEGATIVE..0x80).contains(&tag)
            && !matches!(
                Marker::try_from(tag),
                Ok(Marker::Double
                    | Marker::Timestamp
                    | Marker::Varint
                    | Marker::NegVarint
                    | Marker::PosInt64
                    | Marker::NegInt64)
            )
        {
            return self.deserialize_any(visitor);
        }
        self.number(visitor, tag).map_err(|e| self.remember(e))
    }

    deserialize_numbers! {
        deserialize_i8, deserialize_i16, deserialize_i32, deserialize_i64, deserialize_i128,
        deserialize_u8, deserialize_u16, deserialize_u32, deserialize_u128,
        deserialize_f32, deserialize_f64
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let tag = self.tag().map_err(|e| self.remember(e))?;
        if !matches!(Marker::try_from(tag), Ok(Marker::True | Marker::False)) {
            return self.deserialize_any(visitor);
        }
        self.source.next_byte();
        visitor
            .visit_bool(tag == Marker::True as u8)
            .map_err(|e| self.remember(e))
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.source.peek() != Some(Marker::Null as u8) {
            return self.deserialize_any(visitor);
        }
        self.source.next_byte();
        visitor.visit_unit().map_err(|e| self.remember(e))
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.enum_tag {
            Some(tag) if self.source.peek() == Some(Marker::ObjectStart as u8) => {
                self.inline_enum(tag, visitor)
            }
            _ => self.enumeration(visitor),
        }
        .map_err(|e| self.remember(e))
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.skip()
            .and_then(|()| visitor.visit_unit())
            .map_err(|e| self.remember(e))
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.source.peek() != Some(Marker::ArrayStart as u8) {
            return self.deserialize_any(visitor);
        }
        self.array(visitor, None).map_err(|e| self.remember(e))
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.source.peek() != Some(Marker::ObjectStart as u8) {
            return self.deserialize_any(visitor);
        }
        self.object(visitor).map_err(|e| self.remember(e))
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        if self.value_tag().map_err(|e| self.remember(e))? != Marker::ArrayStart as u8 {
            return Err(self.remember(Error::custom("expected array")));
        }
        self.array(visitor, Some(len)).map_err(|e| self.remember(e))
    }
    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_tuple(len, visitor)
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        if self.value_tag().map_err(|e| self.remember(e))? != Marker::ObjectStart as u8 {
            return Err(self.remember(Error::custom("expected object")));
        }
        self.object(visitor).map_err(|e| self.remember(e))
    }
}
