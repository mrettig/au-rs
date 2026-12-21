use crate::error::ParseError;

pub struct Dict {
    dictionary: Vec<Vec<u8>>,
    start_pos: usize,
    last_dict_pos: usize,
}

impl Dict {
    #[must_use]
    pub fn new(start_pos: usize) -> Self {
        Self {
            dictionary: Vec::with_capacity(1 << 16),
            start_pos,
            last_dict_pos: start_pos,
        }
    }

    pub fn reset(&mut self, sor: usize) {
        self.dictionary.clear();
        self.start_pos = sor;
        self.last_dict_pos = sor;
    }

    pub fn add(&mut self, sor: usize, value: Vec<u8>) {
        self.dictionary.push(value);
        self.last_dict_pos = sor;
    }

    #[must_use]
    pub const fn includes(&self, sor: usize) -> bool {
        self.start_pos <= sor && sor <= self.last_dict_pos
    }

    #[inline]
    pub fn at(&self, idx: usize) -> Result<&[u8], ParseError> {
        if idx >= self.dictionary.len() {
            return Err(self.bad_index(idx));
        }
        Ok(&self.dictionary[idx])
    }

    #[cold]
    fn bad_index(&self, idx: usize) -> ParseError {
        ParseError::new(format!(
            "Dictionary reference index {} out of range. Dictionary started at position {}, \
             last add occurred at position {}, and currently has {} entries.",
            idx,
            self.start_pos,
            self.last_dict_pos,
            self.dictionary.len()
        ))
    }

    #[must_use]
    pub const fn size(&self) -> usize {
        self.dictionary.len()
    }
}

pub struct Dictionary {
    dictionaries: Vec<Dict>,
    max_dicts: usize,
}

impl Dictionary {
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_dicts(1)
    }

    #[must_use]
    pub fn with_max_dicts(max_dicts: usize) -> Self {
        Self {
            dictionaries: Vec::with_capacity(max_dicts),
            max_dicts,
        }
    }

    pub fn clear(&mut self, sor: usize) -> &mut Dict {
        if let Some(idx) = self.dictionaries.iter().position(|d| d.start_pos == sor) {
            return &mut self.dictionaries[idx];
        }

        if self.dictionaries.len() == self.max_dicts {
            let mut recycled = self.dictionaries.remove(0);
            recycled.reset(sor);
            self.dictionaries.push(recycled);
        } else {
            self.dictionaries.push(Dict::new(sor));
        }
        self.dictionaries.last_mut().unwrap()
    }

    /// Resolve a relative backref to an absolute position, erroring rather than
    /// underflowing when the backref points before the start of the stream.
    fn abs_pos(sor: usize, rel_dict_pos: usize) -> Result<usize, ParseError> {
        sor.checked_sub(rel_dict_pos).ok_or_else(|| {
            ParseError::new(format!(
                "wrong backref: relDictPos {rel_dict_pos} exceeds start-of-record {sor}"
            ))
        })
    }

    pub fn find_dictionary_ref(
        &self,
        sor: usize,
        rel_dict_pos: usize,
    ) -> Result<&Dict, ParseError> {
        Ok(&self.dictionaries[self.find_slot(sor, rel_dict_pos)?])
    }

    pub fn find_dictionary(
        &mut self,
        sor: usize,
        rel_dict_pos: usize,
    ) -> Result<&mut Dict, ParseError> {
        let slot = self.find_slot(sor, rel_dict_pos)?;
        Ok(self.slot_mut(slot))
    }

    pub(crate) fn slot_mut(&mut self, slot: usize) -> &mut Dict {
        &mut self.dictionaries[slot]
    }

    pub(crate) fn find_slot(&self, sor: usize, rel_dict_pos: usize) -> Result<usize, ParseError> {
        let pos = Self::abs_pos(sor, rel_dict_pos)?;
        if let Some(idx) = self.dictionaries.iter().rposition(|d| d.includes(pos)) {
            return Ok(idx);
        }
        Err(ParseError::new(format!(
            "wrong backref: no dictionary includes absolute position = {pos}: \
             start-of-record = {sor} relDictPos = {rel_dict_pos}"
        )))
    }

    pub fn latest(&mut self) -> Option<&mut Dict> {
        self.dictionaries.last_mut()
    }
}

impl Default for Dictionary {
    fn default() -> Self {
        Self::new()
    }
}
