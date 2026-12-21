use super::*;
use de::{
    MapAccess,
    value::{BorrowedStrDeserializer, MapAccessDeserializer},
};

impl<'de> Deserializer<'de> {
    fn field_name(&mut self) -> Result<&'de str, Error> {
        self.text()?
            .ok_or_else(|| Error::invalid(self.source.pos(), "Expected string key"))
    }

    pub(super) fn inline_enum<V: Visitor<'de>>(
        &mut self,
        tag: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.open()?;
        // The frame bounds the scan. Only rewind if there were payload fields
        // before the tag; replay those through their actual typed seeds.
        let start = self.source.pos();
        let bytes = self.source.remaining();
        let tag_pos = loop {
            if self.tag()? == Marker::ObjectEnd as u8 {
                return Err(missing_tag(tag));
            }
            let pos = self.source.pos();
            if self.field_name()? == tag {
                break pos;
            }
            self.skip()?;
        };
        self.value_tag()?;
        let name_pos = self.source.pos();
        let name = self
            .text()
            .map_err(|e| name_error(e, name_pos))?
            .ok_or_else(expected_name)?;
        let tag_len = self.source.pos() - tag_pos;
        if tag_pos != start {
            self.source = BufferByteSource::with_offset(bytes, start);
        }
        let mut variant = Inline {
            map: Object {
                de: self,
                pending: false,
            },
            tag,
            tag_pos,
            tag_len,
            name_pos,
            name,
            consumed: false,
        };
        let value = visitor.visit_enum(&mut variant)?;
        if !variant.consumed {
            return Err(Error::custom("missing variant payload"));
        }
        if variant.map.pending {
            variant.next_value::<IgnoredAny>()?;
        }
        while variant.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        self.close();
        Ok(value)
    }
}

struct Inline<'a, 'de> {
    map: Object<'a, 'de>,
    tag: &'static str,
    tag_pos: usize,
    tag_len: usize,
    name_pos: usize,
    name: &'de str,
    consumed: bool,
}

impl<'de> de::EnumAccess<'de> for &mut Inline<'_, 'de> {
    type Error = Error;
    type Variant = Self;
    fn variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<(S::Value, Self), Error> {
        let name = seed
            .deserialize(BorrowedStrDeserializer::new(self.name))
            .map_err(|e| self.map.de.remember(name_error(e, self.name_pos)))?;
        Ok((name, self))
    }
}

impl<'de> de::VariantAccess<'de> for &mut Inline<'_, 'de> {
    type Error = Error;
    fn unit_variant(self) -> Result<(), Error> {
        Err(self
            .map
            .de
            .remember(Error::custom("expected inline struct variant")))
    }
    fn tuple_variant<V: Visitor<'de>>(self, _: usize, _: V) -> Result<V::Value, Error> {
        Err(self
            .map
            .de
            .remember(Error::custom("expected inline struct variant")))
    }
    fn newtype_variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<S::Value, Error> {
        self.consumed = true;
        seed.deserialize(MapAccessDeserializer::new(&mut *self))
            .map_err(|e| self.map.de.remember(e))
    }
    fn struct_variant<V: Visitor<'de>>(
        self,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.consumed = true;
        visitor
            .visit_map(&mut *self)
            .map_err(|e| self.map.de.remember(e))
    }
}

impl<'de> MapAccess<'de> for Inline<'_, 'de> {
    type Error = Error;
    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Error> {
        let de = &mut self.map.de;
        if self.map.pending {
            return Err(de.remember(Error::custom("expected map value")));
        }
        if de.source.pos() == self.tag_pos {
            de.source
                .skip(self.tag_len)
                .map_err(|e| de.remember(Error::format(self.tag_pos, e)))?;
        }
        if de.source.peek() == Some(Marker::ObjectEnd as u8) {
            return Ok(None);
        }
        let key = de.field_name().map_err(|e| de.remember(e))?;
        if key == self.tag {
            return Err(de.remember(duplicate_tag(self.tag)));
        }
        self.map.pending = true;
        seed.deserialize(BorrowedStrDeserializer::new(key))
            .map(Some)
            .map_err(|e| de.remember(e))
    }
    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, Error> {
        self.map.next_value_seed(seed)
    }
}

#[cold]
fn name_error(mut error: Error, pos: usize) -> Error {
    error.pos.get_or_insert(pos);
    error
}

#[cold]
fn expected_name() -> Error {
    Error::custom("expected string discriminator")
}

#[cold]
fn missing_tag(tag: &'static str) -> Error {
    Error::missing_field(tag)
}

#[cold]
fn duplicate_tag(tag: &'static str) -> Error {
    Error::duplicate_field(tag)
}
