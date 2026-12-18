//! Endomorphisms: the shape shared by middleware and stream transforms.
//!
//! `Endo<T>` is a function `T -> T`. Endomorphisms form a monoid
//! under composition — [`Endo::identity`] is the unit, [`Endo::compose`]
//! is associative — so a middleware stack is a *value* that can be
//! built, named, tested and reused independently of any server, then
//! folded over the terminal handler at dispatch.
//!
//! The same shape covers streams: `Endo<Stream>` is a byte-stream
//! transform, applied chunk by chunk as the body is written. That is
//! the shape compression will use later; no compression dependency is
//! taken here, the transform is proved with a chunk-wise uppercase and
//! a chunk-count tap.
//!
//! Platform-free: no Tokio, no NAPI, no Axum.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use futures_util::StreamExt;

use crate::body::BoxByteStream;

/// An endomorphism: a function `T -> T`. The monoid unit is
/// [`Endo::identity`]; the operation is [`Endo::compose`].
pub struct Endo<T> {
    f: Arc<dyn Fn(T) -> T + Send + Sync>,
}

impl<T> Clone for Endo<T> {
    fn clone(&self) -> Self {
        Self { f: self.f.clone() }
    }
}

impl<T: 'static> Endo<T> {
    pub fn new(f: impl Fn(T) -> T + Send + Sync + 'static) -> Self {
        Self { f: Arc::new(f) }
    }

    /// The monoid unit: passes its argument through unchanged.
    pub fn identity() -> Self {
        Self::new(|value| value)
    }

    pub fn apply(&self, value: T) -> T {
        (self.f)(value)
    }

    /// `self ∘ other`: `other` applies first (innermost), `self` is
    /// outermost. Associative, with [`Endo::identity`] as unit.
    pub fn compose(self, other: Endo<T>) -> Endo<T> {
        Endo::new(move |value| self.apply(other.apply(value)))
    }

    /// Pipeline order: `self.then(other)` registers `self` outermost,
    /// then `other`. Equal to `self.compose(other)` read left-to-right
    /// as a stack listing.
    pub fn then(self, other: Endo<T>) -> Endo<T> {
        self.compose(other)
    }
}

/// A byte-stream transform: the `Endo<Stream>` shape.
///
/// The transform is applied to every chunk as the body is written, so
/// it never sees the whole body in memory.
pub type StreamTransform = Endo<BoxByteStream>;

impl Endo<BoxByteStream> {
    /// Uppercase every ASCII letter in every chunk.
    ///
    /// The proof transform: it shows that a chunk-wise endomorphism
    /// composes with the body pipeline without buffering.
    pub fn uppercase() -> Self {
        Endo::new(|stream: BoxByteStream| {
            Box::pin(stream.map(|chunk| {
                chunk.map(|bytes| {
                    let mut upper = bytes.to_vec();
                    upper.make_ascii_uppercase();
                    Bytes::from(upper)
                })
            }))
        })
    }

    /// Count the chunks that pass through, calling `sink` with the
    /// running total after each one.
    ///
    /// The proof transform for observation: it shows that a transform
    /// can watch the stream without consuming or buffering it.
    pub fn count_chunks(sink: impl Fn(usize) + Send + Sync + 'static) -> Self {
        let count = Arc::new(AtomicUsize::new(0));
        let sink = Arc::new(sink);
        Endo::new(move |stream: BoxByteStream| {
            let count = Arc::clone(&count);
            let sink = Arc::clone(&sink);
            Box::pin(stream.map(move |chunk| {
                let seen = count.fetch_add(1, Ordering::SeqCst) + 1;
                sink(seen);
                chunk
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::stream;

    fn chunks(items: Vec<&'static [u8]>) -> BoxByteStream {
        Box::pin(stream::iter(
            items
                .into_iter()
                .map(|item| Ok(Bytes::copy_from_slice(item))),
        ))
    }

    async fn collect(mut stream: BoxByteStream) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            out.push(String::from_utf8(chunk.unwrap().to_vec()).unwrap());
        }
        out
    }

    #[tokio::test]
    async fn uppercase_transforms_every_chunk() {
        let transform = Endo::uppercase();
        let stream = transform.apply(chunks(vec![b"ab", b"cd"]));
        assert_eq!(collect(stream).await, vec!["AB", "CD"]);
    }

    #[tokio::test]
    async fn the_chunk_counter_watches_without_consuming() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let transform = Endo::count_chunks(move |count| {
            sink.lock().unwrap().push(count);
        });
        let stream = transform.apply(chunks(vec![b"a", b"b", b"c"]));
        assert_eq!(collect(stream).await, vec!["a", "b", "c"]);
        assert_eq!(*seen.lock().unwrap(), vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn transforms_compose_like_any_endomorphism() {
        let stack = Endo::uppercase().then(Endo::uppercase());
        let stream = stack.apply(chunks(vec![b"ab"]));
        assert_eq!(collect(stream).await, vec!["AB"]);
        let identity: Endo<BoxByteStream> = Endo::identity();
        let stream = identity.apply(chunks(vec![b"ab"]));
        assert_eq!(collect(stream).await, vec!["ab"]);
    }
}
