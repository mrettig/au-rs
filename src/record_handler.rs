use crate::byte_source::BufferByteSource;
use crate::decoder::parse_value;
use crate::dictionary::Dictionary;
use crate::error::ParseError;
use crate::handler::{RecordHandler, ValueHandler};

pub struct AuRecordHandler<'a, V: ValueHandler> {
    dictionary: &'a mut Dictionary,
    value_handler: &'a mut V,
    str_buf: Vec<u8>,
    sor: usize,
    // Slots cannot be recycled between entries of a single add record.
    add_slot: Option<usize>,
}

impl<'a, V: ValueHandler> AuRecordHandler<'a, V> {
    pub fn new(dictionary: &'a mut Dictionary, value_handler: &'a mut V) -> Self {
        Self::with_scratch(dictionary, value_handler, Vec::with_capacity(1 << 16))
    }

    pub(crate) const fn with_scratch(
        dictionary: &'a mut Dictionary,
        value_handler: &'a mut V,
        str_buf: Vec<u8>,
    ) -> Self {
        Self {
            dictionary,
            value_handler,
            str_buf,
            sor: 0,
            add_slot: None,
        }
    }

    pub(crate) fn into_scratch(self) -> Vec<u8> {
        self.str_buf
    }
}

impl<V: ValueHandler> RecordHandler for AuRecordHandler<'_, V> {
    fn on_record_start(&mut self, pos: usize) {
        self.sor = pos;
        self.add_slot = None;
    }

    fn on_header(&mut self, _version: u64, _metadata: &str) {}

    fn on_dict_clear(&mut self) {
        self.dictionary.clear(self.sor);
    }

    fn on_dict_add_start(&mut self, rel_dict_pos: usize) -> Result<(), ParseError> {
        let slot = self.dictionary.find_slot(self.sor, rel_dict_pos)?;
        self.add_slot = (!self.dictionary.slot_mut(slot).includes(self.sor)).then_some(slot);
        Ok(())
    }

    fn on_value(
        &mut self,
        rel_dict_pos: usize,
        _len: usize,
        source: &mut BufferByteSource,
    ) -> Result<(), ParseError> {
        let dict = self
            .dictionary
            .find_dictionary_ref(self.sor, rel_dict_pos)?;
        let mut wrapper = DictValueHandler {
            inner: self.value_handler,
            dict,
        };
        parse_value(source, &mut wrapper, 0)
    }

    fn on_string_start(&mut self, _sov: usize, len: usize) {
        // `len` is an attacker-controlled capacity hint; the bytes themselves are
        // bounds-checked as fragments arrive. Cap the hint so a bogus length
        // can't request an absurd allocation (larger strings still grow as their
        // fragments are appended).
        const MAX_RESERVE_HINT: usize = 1 << 20;
        self.str_buf.clear();
        let _ = self.str_buf.try_reserve(len.min(MAX_RESERVE_HINT));
    }

    fn on_string_end(&mut self) {
        if let Some(slot) = self.add_slot {
            self.dictionary
                .slot_mut(slot)
                .add(self.sor, self.str_buf.clone());
        }
    }

    fn on_string_fragment(&mut self, fragment: &[u8]) {
        self.str_buf.extend_from_slice(fragment);
    }
}

/// Wrapper that resolves dict refs for the inner handler
struct DictValueHandler<'a, V: ValueHandler> {
    inner: &'a mut V,
    dict: &'a crate::dictionary::Dict,
}

impl<V: ValueHandler> ValueHandler for DictValueHandler<'_, V> {
    fn on_object_start(&mut self) {
        self.inner.on_object_start();
    }
    fn on_object_end(&mut self) {
        self.inner.on_object_end();
    }
    fn on_array_start(&mut self) {
        self.inner.on_array_start();
    }
    fn on_array_end(&mut self) {
        self.inner.on_array_end();
    }
    fn on_null(&mut self, pos: usize) {
        self.inner.on_null(pos);
    }
    fn on_bool(&mut self, pos: usize, val: bool) {
        self.inner.on_bool(pos, val);
    }
    fn on_int(&mut self, pos: usize, val: i64) {
        self.inner.on_int(pos, val);
    }
    fn on_uint(&mut self, pos: usize, val: u64) {
        self.inner.on_uint(pos, val);
    }
    fn on_double(&mut self, pos: usize, val: f64) {
        self.inner.on_double(pos, val);
    }
    fn on_time(&mut self, pos: usize, nanos: u64) {
        self.inner.on_time(pos, nanos);
    }

    // Inlining this and Dict::at with cold errors cut small-record decode time by 13–19%.
    #[inline]
    fn on_dict_ref(&mut self, pos: usize, dict_idx: usize) -> Result<(), ParseError> {
        #[cold]
        fn bad_reference(pos: usize, err: ParseError) -> ParseError {
            ParseError::new(format!("At offset {pos}: {err}"))
        }

        let s = self
            .dict
            .at(dict_idx)
            .map_err(|err| bad_reference(pos, err))?;
        self.inner.on_string_start(pos, s.len());
        self.inner.on_string_fragment(s);
        self.inner.on_string_end();
        Ok(())
    }

    fn on_string_start(&mut self, sov: usize, length: usize) {
        self.inner.on_string_start(sov, length);
    }
    fn on_string_end(&mut self) {
        self.inner.on_string_end();
    }
    fn on_string_fragment(&mut self, fragment: &[u8]) {
        self.inner.on_string_fragment(fragment);
    }
}
