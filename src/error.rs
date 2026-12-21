use std::fmt;

#[derive(Debug, Clone)]
pub struct ParseError {
    message: String,
    incomplete: bool,
    #[cfg(feature = "serde")]
    location: Option<(usize, DecodeErrorKind)>,
}

impl ParseError {
    #[must_use]
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            incomplete: false,
            #[cfg(feature = "serde")]
            location: None,
        }
    }

    pub(crate) fn incomplete(msg: impl Into<String>) -> Self {
        Self {
            incomplete: true,
            ..Self::new(msg)
        }
    }

    pub(crate) const fn terminal(mut self) -> Self {
        self.incomplete = false;
        self
    }

    pub(crate) fn at(self, _pos: usize) -> Self {
        #[cfg(feature = "serde")]
        if self.location.is_none() {
            return self.located(_pos, DecodeErrorKind::Format);
        }
        self
    }

    pub(crate) fn limit(msg: impl Into<String>, _pos: usize) -> Self {
        let error = Self::new(msg);
        #[cfg(feature = "serde")]
        let error = error.located(_pos, DecodeErrorKind::Limit);
        error
    }

    #[cfg(feature = "serde")]
    pub(crate) const fn located(mut self, pos: usize, kind: DecodeErrorKind) -> Self {
        self.location = Some((pos, kind));
        self
    }

    /// Whether additional input could complete this parse.
    #[must_use]
    pub const fn is_incomplete(&self) -> bool {
        self.incomplete
    }

    /// The human-readable error message.
    #[inline]
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ParseError {}

/// Category of a terminal typed decoding failure.
#[cfg(feature = "serde")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeErrorKind {
    Format,
    Data,
    Limit,
    Unsupported,
}

/// A typed decoding failure at an absolute byte offset in the AU stream.
#[cfg(feature = "serde")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    position: usize,
    kind: DecodeErrorKind,
    message: String,
}

#[cfg(feature = "serde")]
impl DecodeError {
    pub(crate) fn into_parse(self) -> ParseError {
        ParseError::new(self.message).located(self.position, self.kind)
    }

    pub(crate) fn from_parse(error: ParseError, start: usize) -> Self {
        let (position, kind) = error.location.unwrap_or((start, DecodeErrorKind::Format));
        Self {
            position,
            kind,
            message: error.message,
        }
    }

    #[must_use]
    pub const fn position(&self) -> usize {
        self.position
    }

    #[must_use]
    pub const fn kind(&self) -> DecodeErrorKind {
        self.kind
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

#[cfg(feature = "serde")]
impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at byte {}: {}", self.position, self.message)
    }
}

#[cfg(feature = "serde")]
impl std::error::Error for DecodeError {}
