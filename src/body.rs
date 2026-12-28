//! Request and response bodies: buffered bytes, or a byte stream.
//!
//! Platform-free by construction: no Tokio, no NAPI, no Axum, no
//! workers-rs. An adapter supplies the *source* of a stream (where the
//! chunks come from) and the *sink* (where they go); the core only
//! moves bytes.
//!
//! Two shapes:
//!
//! * [`Body::Buffered`] — the whole body is in memory. Cloning is
//!   cheap: [`bytes::Bytes`] is reference counted, so a cloned
//!   request still sees the same bytes.
//! * [`Body::Stream`] — the body is produced on demand. The stream is
//!   one-shot and *shared*: cloning a body that holds a stream shares
//!   the same source, so the first reader consumes it and later
//!   readers see an empty body. That mirrors a web `ReadableStream`,
//!   which is disturbed by its first consumer.
//!
//! The `Send`/local split follows [`HandlerFuture`](crate::net::HandlerFuture):
//! a stream that carries JS values cannot be sent between threads, so
//! [`BoxByteStream`] is `Send` on native targets and local on
//! wasm32.
//!
//! [`bytes::Bytes`]: https://docs.rs/bytes

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt;

use crate::net::LockRecover;

/// A boxed byte stream: the source of a streamed body.
///
/// `Send` on native targets (Tokio and Axum move bodies between
/// threads); local on wasm32, where a stream may carry JS values.
#[cfg(not(target_arch = "wasm32"))]
pub type BoxByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, StreamError>> + Send>>;
#[cfg(target_arch = "wasm32")]
pub type BoxByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, StreamError>>>>;

/// Why a stream stopped producing bytes.
///
/// Adapters own the reasons: a socket that closed, a file that could
/// not be read, a peer that went away mid-response.
#[derive(Clone, Debug)]
pub struct StreamError {
    message: String,
}

impl StreamError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StreamError {}

/// A one-shot byte stream.
///
/// Cloning shares the source: the first reader takes it, later readers
/// find it gone. A buffered body clones as a copy instead, so the
/// common path keeps its current semantics.
#[derive(Clone)]
pub struct ByteStream {
    source: Arc<Mutex<Option<BoxByteStream>>>,
}

impl ByteStream {
    pub fn new(stream: BoxByteStream) -> Self {
        Self {
            source: Arc::new(Mutex::new(Some(stream))),
        }
    }

    /// Take the source, if it has not been taken yet.
    pub fn take(&self) -> Option<BoxByteStream> {
        self.source.lock_recover().take()
    }

    /// Whether the source has already been consumed.
    pub fn is_consumed(&self) -> bool {
        self.source.lock_recover().is_none()
    }
}

impl fmt::Debug for ByteStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ByteStream")
            .field("consumed", &self.is_consumed())
            .finish()
    }
}

/// A request or response body.
#[derive(Clone)]
pub enum Body {
    /// The whole body is in memory.
    Buffered(Bytes),
    /// The body is produced on demand.
    Stream(ByteStream),
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Body::Buffered(bytes) => f
                .debug_struct("Buffered")
                .field("len", &bytes.len())
                .finish(),
            Body::Stream(stream) => f.debug_struct("Stream").field("stream", stream).finish(),
        }
    }
}

impl Default for Body {
    fn default() -> Self {
        Body::empty()
    }
}

impl From<Vec<u8>> for Body {
    fn from(value: Vec<u8>) -> Self {
        Body::Buffered(Bytes::from(value))
    }
}

impl From<Bytes> for Body {
    fn from(value: Bytes) -> Self {
        Body::Buffered(value)
    }
}

impl From<&[u8]> for Body {
    fn from(value: &[u8]) -> Self {
        Body::Buffered(Bytes::copy_from_slice(value))
    }
}

impl From<String> for Body {
    fn from(value: String) -> Self {
        Body::Buffered(Bytes::from(value.into_bytes()))
    }
}

impl From<&str> for Body {
    fn from(value: &str) -> Self {
        Body::Buffered(Bytes::copy_from_slice(value.as_bytes()))
    }
}

impl Body {
    /// An empty buffered body.
    pub fn empty() -> Self {
        Body::Buffered(Bytes::new())
    }

    /// A buffered body.
    pub fn buffered(bytes: impl Into<Bytes>) -> Self {
        Body::Buffered(bytes.into())
    }

    /// A buffered text body.
    pub fn text(text: impl Into<String>) -> Self {
        Body::from(text.into())
    }

    /// A buffered JSON body.
    pub fn json(value: &serde_json::Value) -> Self {
        Body::from(value.to_string())
    }

    /// A streamed body.
    pub fn stream(stream: BoxByteStream) -> Self {
        Body::Stream(ByteStream::new(stream))
    }

    /// Whether the body is produced on demand.
    pub fn is_stream(&self) -> bool {
        matches!(self, Body::Stream(_))
    }

    /// Whether the body carries no bytes at all.
    pub fn is_empty(&self) -> bool {
        match self {
            Body::Buffered(bytes) => bytes.is_empty(),
            Body::Stream(_) => false,
        }
    }

    /// The buffered length, or `None` for a stream: a stream's length
    /// is unknown until it has been read.
    pub fn len(&self) -> Option<usize> {
        match self {
            Body::Buffered(bytes) => Some(bytes.len()),
            Body::Stream(_) => None,
        }
    }

    /// The buffered bytes, or `None` for a stream.
    pub fn as_bytes(&self) -> Option<&Bytes> {
        match self {
            Body::Buffered(bytes) => Some(bytes),
            Body::Stream(_) => None,
        }
    }

    /// Collect the whole body.
    ///
    /// A buffered body is returned as it is. A stream is drained chunk
    /// by chunk, which buffers it in memory: only call this when the
    /// whole body is wanted.
    pub async fn collect(self) -> Result<Bytes, StreamError> {
        match self {
            Body::Buffered(bytes) => Ok(bytes),
            Body::Stream(stream) => {
                let mut source = stream
                    .take()
                    .ok_or_else(|| StreamError::new("body stream already consumed"))?;
                let mut collected = Vec::new();
                while let Some(chunk) = source.next().await {
                    collected.extend_from_slice(&chunk?);
                }
                Ok(Bytes::from(collected))
            }
        }
    }

    /// Collect the whole body as text.
    pub async fn collect_text(self) -> Result<String, StreamError> {
        let bytes = self.collect().await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The body as a stream. A buffered body becomes a one-chunk stream.
    pub fn into_stream(self) -> BoxByteStream {
        match self {
            Body::Buffered(bytes) => Box::pin(futures_util::stream::once(async move { Ok(bytes) })),
            Body::Stream(stream) => stream.take().unwrap_or_else(empty_stream),
        }
    }
}

/// A stream that yields nothing, for an already-consumed body.
pub fn empty_stream() -> BoxByteStream {
    Box::pin(futures_util::stream::empty())
}

/// An empty stream whose length stays unknown to HTTP framing layers.
/// Axum otherwise infers an exact zero length and adds Content-Length: 0.
pub fn empty_stream_unknown_size() -> BoxByteStream {
    Box::pin(UnknownSizeEmpty)
}

struct UnknownSizeEmpty;

impl Stream for UnknownSizeEmpty {
    type Item = Result<Bytes, StreamError>;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, None)
    }
}

/// A byte stream that fails once more than `limit` bytes have passed.
///
/// The cap on a streamed body is enforced while the body is read: the
/// stream ends with an error instead of the bytes growing without
/// bound.
#[cfg(not(target_arch = "wasm32"))]
pub fn limited<S>(stream: S, limit: usize) -> BoxByteStream
where
    S: Stream<Item = Result<Bytes, StreamError>> + Send + 'static,
{
    let stream = Box::pin(stream);
    Box::pin(futures_util::stream::unfold(
        Some((stream, 0usize)),
        move |state| async move {
            let (mut stream, seen) = state?;
            let next = stream.next().await;
            match next {
                Some(Ok(chunk)) => {
                    let seen = seen + chunk.len();
                    if seen > limit {
                        return Some((Err(StreamError::new("body exceeds the size limit")), None));
                    }
                    Some((Ok(chunk), Some((stream, seen))))
                }
                Some(Err(error)) => Some((Err(error), None)),
                None => None,
            }
        },
    ))
}

/// The wasm32 twin of [`limited`]: a Worker stream carries JS values,
/// so it is not `Send`.
#[cfg(target_arch = "wasm32")]
pub fn limited<S>(stream: S, limit: usize) -> BoxByteStream
where
    S: Stream<Item = Result<Bytes, StreamError>> + 'static,
{
    let stream = Box::pin(stream);
    Box::pin(futures_util::stream::unfold(
        Some((stream, 0usize)),
        move |state| async move {
            let (mut stream, seen) = state?;
            let next = stream.next().await;
            match next {
                Some(Ok(chunk)) => {
                    let seen = seen + chunk.len();
                    if seen > limit {
                        return Some((Err(StreamError::new("body exceeds the size limit")), None));
                    }
                    Some((Ok(chunk), Some((stream, seen))))
                }
                Some(Err(error)) => Some((Err(error), None)),
                None => None,
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    fn chunks(items: Vec<&'static [u8]>) -> BoxByteStream {
        Box::pin(stream::iter(
            items
                .into_iter()
                .map(|item| Ok(Bytes::copy_from_slice(item))),
        ))
    }

    #[tokio::test]
    async fn buffered_body_collects_and_clones() {
        let body = Body::from("hello");
        assert!(!body.is_stream());
        assert_eq!(body.len(), Some(5));
        assert_eq!(body.collect().await.unwrap(), Bytes::from("hello"));
        // A buffered body clones as a copy: both see the same bytes.
        let body = Body::from("hello");
        let copy = body.clone();
        assert_eq!(body.collect().await.unwrap(), Bytes::from("hello"));
        assert_eq!(copy.collect().await.unwrap(), Bytes::from("hello"));
    }

    #[tokio::test]
    async fn streamed_body_collects_chunk_by_chunk() {
        let body = Body::stream(chunks(vec![b"ab", b"cd"]));
        assert!(body.is_stream());
        assert_eq!(body.len(), None);
        assert_eq!(body.collect().await.unwrap(), Bytes::from("abcd"));
    }

    #[tokio::test]
    async fn empty_stream_can_keep_its_size_unknown() {
        let mut stream = empty_stream_unknown_size();
        assert_eq!(stream.size_hint(), (0, None));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn a_stream_is_one_shot_and_shared() {
        let body = Body::stream(chunks(vec![b"ab", b"cd"]));
        let copy = body.clone();
        assert_eq!(body.collect().await.unwrap(), Bytes::from("abcd"));
        // The clone shares the source: the second reader finds the body
        // already read, like a web Request whose body was consumed.
        let error = copy.collect().await.unwrap_err();
        assert_eq!(error.message(), "body stream already consumed");
    }

    #[tokio::test]
    async fn a_stream_error_is_reported() {
        let failing = Box::pin(stream::iter(vec![Err(StreamError::new("boom"))])) as BoxByteStream;
        let error = Body::stream(failing).collect().await.unwrap_err();
        assert_eq!(error.message(), "boom");
    }

    #[tokio::test]
    async fn limited_stream_fails_past_the_cap() {
        let body = Body::stream(crate::body::limited(chunks(vec![b"12345", b"67890"]), 4));
        let error = body.collect().await.unwrap_err();
        assert!(error.message().contains("size limit"));
    }

    #[tokio::test]
    async fn limited_stream_passes_under_the_cap() {
        let body = Body::stream(crate::body::limited(chunks(vec![b"12", b"34"]), 4));
        assert_eq!(body.collect().await.unwrap(), Bytes::from("1234"));
    }
}
