//! Optional native Tokio adapter; no runtime required by the library.

use super::{DecodeStatus, StreamDecoder};
#[cfg(feature = "serde")]
use super::{Step, Value};
#[cfg(feature = "serde")]
use crate::error::DecodeError;
use crate::{error::ParseError, handler::ValueHandler};
use ::tokio::io::{AsyncRead, ReadBuf};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

/// Failure of a typed [`AsyncReader`] step.
#[cfg(feature = "serde")]
#[derive(Debug)]
pub enum AsyncError {
    /// Refill failed; the decoder retains any previously buffered bytes.
    Io(io::Error),
    /// Terminal error latched by the decoder.
    Decode(DecodeError),
}

#[cfg(feature = "serde")]
impl From<io::Error> for AsyncError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(feature = "serde")]
impl std::fmt::Display for AsyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Decode(e) => e.fmt(f),
        }
    }
}

#[cfg(feature = "serde")]
impl std::error::Error for AsyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Io(e) => e,
            Self::Decode(e) => e,
        })
    }
}

pub struct AsyncReader<R> {
    reader: R,
    decoder: StreamDecoder,
    chunk_size: usize,
}

impl<R: AsyncRead + Unpin> AsyncReader<R> {
    pub fn new(reader: R, chunk_size: usize, max_pending: usize) -> Result<Self, ParseError> {
        if chunk_size == 0 {
            return Err(ParseError::new("refill chunk size must be positive"));
        }
        Ok(Self {
            reader,
            decoder: StreamDecoder::new(max_pending)?,
            chunk_size,
        })
    }

    /// Returns one record or `NeedMore` on temporary EOF. `Pending` comes only
    /// from the underlying reader. Follow-mode polling remains caller-owned.
    pub fn poll_next_record(
        &mut self,
        cx: &mut Context<'_>,
        handler: &mut impl ValueHandler,
    ) -> Poll<io::Result<DecodeStatus>> {
        self.poll_step(
            cx,
            |decoder| decoder.next_record(handler).map_err(io::Error::other),
            |status| matches!(status, DecodeStatus::NeedMore),
        )
    }

    fn poll_step<S, E: From<io::Error>>(
        &mut self,
        cx: &mut Context<'_>,
        mut decode: impl FnMut(&mut StreamDecoder) -> Result<S, E>,
        needs_input: impl Fn(&S) -> bool,
    ) -> Poll<Result<S, E>> {
        loop {
            let step = decode(&mut self.decoder)?;
            if !needs_input(&step) {
                return Poll::Ready(Ok(step));
            }
            let mut refill = self.decoder.prepare_read(self.chunk_size)?;
            let mut buf = ReadBuf::new(refill.buffer());
            std::task::ready!(Pin::new(&mut self.reader).poll_read(cx, &mut buf))?;
            let n = buf.filled().len();
            refill.commit(n)?;
            if n == 0 {
                return Poll::Ready(Ok(step));
            }
        }
    }

    /// Dropping this future while pending retains partial input in the reader.
    pub async fn next_record(
        &mut self,
        handler: &mut impl ValueHandler,
    ) -> io::Result<DecodeStatus> {
        std::future::poll_fn(|cx| self.poll_next_record(cx, handler)).await
    }

    pub fn finish(&self) -> Result<(), ParseError> {
        self.decoder.finish()
    }

    #[must_use]
    pub const fn decoder(&self) -> &StreamDecoder {
        &self.decoder
    }

    #[must_use]
    pub fn into_inner(self) -> R {
        self.reader
    }
}

#[cfg(feature = "serde")]
impl<R: AsyncRead + Unpin> AsyncReader<R> {
    /// Select variants by a field such as `"kind"` in each enum object, including
    /// nested ones. Use ordinary derived enums without `#[serde(tag)]`.
    /// See [`StreamDecoder::with_enum_tag`] for supported shapes and defaults.
    #[must_use]
    pub fn with_enum_tag(mut self, tag: &'static str) -> Self {
        self.decoder = self.decoder.with_enum_tag(tag);
        self
    }

    /// Like [`StreamDecoder::next_deserialized`], refilling until a record or temporary EOF.
    /// On [`Step::NeedMore`], wait for more input or call [`Self::finish`] at final EOF.
    /// As with [`Self::next_scoped`], dropping a pending future keeps partial input.
    ///
    /// With `serde` and `tokio`, both methods can share a reader. Here the first
    /// value is owned and the second is borrowed only during inspection. The
    /// example uses Tokio's `rt` feature to run the future.
    ///
    /// ```
    /// use au::streaming::{Step, tokio::AsyncReader};
    ///
    /// tokio::runtime::Builder::new_current_thread().build()?.block_on(async {
    ///     let input = b"C\x61\x0f\nV\x04\0\0\0\x03\x61\x0f\nV\x0d\0\0\0\x04\x21x\x0f\n";
    ///     let mut reader = AsyncReader::new(&input[..], 4, 1024)?;
    ///     assert_eq!(reader.next_deserialized::<u8>().await?, Step::DictionaryClear);
    ///     assert_eq!(reader.next_deserialized::<u8>().await?, Step::Value(1));
    ///     let step = reader.next_scoped(|v| Ok(v.deserialize::<&str>()? == "x")).await?;
    ///     assert_eq!(step, Step::Value(true));
    ///     assert_eq!(reader.next_deserialized::<u8>().await?, Step::NeedMore);
    ///     reader.finish()?; // known final EOF, not a pause in a live stream
    ///     Ok::<(), Box<dyn std::error::Error>>(())
    /// })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub async fn next_deserialized<T: serde::de::DeserializeOwned>(
        &mut self,
    ) -> Result<Step<T>, AsyncError> {
        self.next_typed(StreamDecoder::next_deserialized).await
    }

    /// Like [`StreamDecoder::next_scoped`], refilling until a record or temporary EOF.
    /// Borrows stay inside `inspect`; no borrow of the value crosses `.await`.
    /// Cancelling a pending call retains partial input and never invokes `inspect`.
    /// See [`Self::next_deserialized`] for an example using both methods.
    pub async fn next_scoped<T>(
        &mut self,
        inspect: impl for<'de> FnOnce(&mut Value<'de>) -> Result<T, DecodeError>,
    ) -> Result<Step<T>, AsyncError> {
        let mut inspect = Some(inspect);
        self.next_typed(|decoder| {
            decoder.next_scoped(|value| inspect.take().expect("one value per step")(value))
        })
        .await
    }

    async fn next_typed<T>(
        &mut self,
        mut decode: impl FnMut(&mut StreamDecoder) -> Result<Step<T>, DecodeError>,
    ) -> Result<Step<T>, AsyncError> {
        std::future::poll_fn(|cx| {
            self.poll_step(
                cx,
                |decoder| decode(decoder).map_err(AsyncError::Decode),
                |step| matches!(step, Step::NeedMore),
            )
        })
        .await
    }
}
