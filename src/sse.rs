//! Server-Sent Events: framing, and a sink/stream pair.
//!
//! Hono `streamSSE` parity: events are framed as
//! `id`/`event`/`retry`/`data` fields followed by a blank line, and
//! the response is `text/event-stream`. A heartbeat is a comment frame
//! (`:heartbeat`), which the SSE spec says a client ignores.
//!
//! Platform-free: the framing is plain text and the transport is a
//! channel, so the same helper runs under NAPI, Axum and Workers. The
//! producer is driven by the consumer (the body stream polls it), so
//! no executor is needed in the core.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_channel::mpsc;
use futures_core::Stream;

use crate::body::{BoxByteStream, StreamError};

/// One Server-Sent Event.
///
/// Field order on the wire is `id`, `event`, `retry`, `data`,
/// then a blank line. Multi-line data is split into one `data:` line
/// per source line, as the SSE spec requires.
#[derive(Clone, Debug, Default)]
pub struct SseEvent {
    data: Option<String>,
    event: Option<String>,
    id: Option<String>,
    retry: Option<u64>,
    comment: Option<String>,
}

impl SseEvent {
    /// An event carrying only data.
    pub fn data(data: impl Into<String>) -> Self {
        Self {
            data: Some(data.into()),
            ..Self::default()
        }
    }

    /// A comment frame — the SSE heartbeat. Clients ignore it.
    pub fn comment(text: impl Into<String>) -> Self {
        Self {
            comment: Some(text.into()),
            ..Self::default()
        }
    }

    /// An event with no fields yet. The builder methods fill it in.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Set the data (`data:` field).
    pub fn with_data(mut self, data: impl Into<String>) -> Self {
        self.data = Some(data.into());
        self
    }

    /// Set the event name (`event:` field).
    pub fn event(mut self, name: impl Into<String>) -> Self {
        self.event = Some(name.into());
        self
    }

    /// Set the event id (`id:` field).
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Set the client reconnection delay in milliseconds
    /// (`retry:` field).
    pub fn retry(mut self, milliseconds: u64) -> Self {
        self.retry = Some(milliseconds);
        self
    }

    /// The framed bytes of this event.
    pub fn encode(&self) -> Vec<u8> {
        let mut text = String::new();
        if let Some(comment) = &self.comment {
            for line in comment.split('\n') {
                text.push_str(": ");
                text.push_str(line);
                text.push('\n');
            }
            text.push('\n');
            return text.into_bytes();
        }
        if let Some(id) = &self.id {
            text.push_str("id: ");
            text.push_str(id);
            text.push('\n');
        }
        if let Some(event) = &self.event {
            text.push_str("event: ");
            text.push_str(event);
            text.push('\n');
        }
        if let Some(retry) = self.retry {
            text.push_str("retry: ");
            text.push_str(&retry.to_string());
            text.push('\n');
        }
        if let Some(data) = &self.data {
            for line in data.split('\n') {
                text.push_str("data: ");
                text.push_str(line);
                text.push('\n');
            }
        }
        text.push('\n');
        text.into_bytes()
    }
}

/// The producer side of an SSE stream.
///
/// Cloning shares the queue, so a producer can hand the sink to
/// another task.
#[derive(Clone)]
pub struct SseSink {
    events: Arc<Mutex<mpsc::Sender<SseEvent>>>,
}

impl SseSink {
    /// Queue an event for delivery.
    pub fn write(&self, event: SseEvent) -> Result<(), StreamError> {
        let mut events = self
            .events
            .lock()
            .map_err(|_| StreamError::new("SSE stream closed"))?;
        events.try_send(event).map_err(|error| {
            if error.is_full() {
                StreamError::new("SSE stream buffer is full")
            } else {
                StreamError::new("SSE stream closed")
            }
        })
    }

    /// Queue a heartbeat (a comment frame).
    pub fn heartbeat(&self) -> Result<(), StreamError> {
        self.write(SseEvent::comment("heartbeat"))
    }

    /// Whether the consumer has gone away.
    pub fn is_closed(&self) -> bool {
        self.events
            .lock()
            .map(|events| events.is_closed())
            .unwrap_or(true)
    }
}

/// The producer of an SSE stream, driven by the consumer.
///
/// The core has no executor, so the producer future is polled by the
/// body stream: each pull advances it. A producer that awaits a timer
/// therefore only advances while the body is being read, which is the
/// backpressure an SSE stream wants.
#[cfg(not(target_arch = "wasm32"))]
type BoxProducer = Pin<Box<dyn Future<Output = ()> + Send>>;
#[cfg(target_arch = "wasm32")]
type BoxProducer = Pin<Box<dyn Future<Output = ()>>>;

/// The consumer side of an SSE stream: framed bytes, ready to be a
/// response body.
pub struct SseStream {
    events: mpsc::Receiver<SseEvent>,
    producer: Option<BoxProducer>,
}

impl SseStream {
    /// The framed bytes of this stream, as a body stream.
    pub fn boxed(self) -> BoxByteStream {
        Box::pin(self)
    }

    /// Drive `producer` as the body is consumed.
    ///
    /// The producer usually owns a clone of the sink and queues
    /// events; dropping the sink ends the stream.
    pub fn with_producer(mut self, producer: impl Future<Output = ()> + Send + 'static) -> Self {
        self.producer = Some(Box::pin(producer));
        self
    }
}

impl Stream for SseStream {
    type Item = Result<Bytes, StreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        // Advance the producer first: it may queue an event.
        if let Some(producer) = this.producer.as_mut()
            && producer.as_mut().poll(cx).is_ready()
        {
            this.producer = None;
        }
        match Pin::new(&mut this.events).poll_next(cx) {
            Poll::Ready(Some(event)) => Poll::Ready(Some(Ok(Bytes::from(event.encode())))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A sink and the matching stream.
///
/// The sink is the producer side; the stream is the response body.
/// Dropping every sink closes the stream.
pub fn channel() -> (SseSink, SseStream) {
    // futures-channel adds one guaranteed slot for the single shared sender.
    let (tx, rx) = mpsc::channel(1);
    (
        SseSink {
            events: Arc::new(Mutex::new(tx)),
        },
        SseStream {
            events: rx,
            producer: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[test]
    fn data_event_framing() {
        assert_eq!(SseEvent::data("hello").encode(), b"data: hello\n\n");
    }

    #[test]
    fn event_id_and_retry_framing() {
        let event = SseEvent::data("hello").event("message").id("1").retry(1000);
        assert_eq!(
            event.encode(),
            b"id: 1\nevent: message\nretry: 1000\ndata: hello\n\n"
        );
    }

    #[test]
    fn multi_line_data_is_split() {
        assert_eq!(
            SseEvent::data("one\ntwo").encode(),
            b"data: one\ndata: two\n\n"
        );
    }

    #[test]
    fn a_comment_is_a_heartbeat() {
        assert_eq!(SseEvent::comment("heartbeat").encode(), b": heartbeat\n\n");
    }

    #[tokio::test]
    async fn the_sink_frames_the_events_it_receives() {
        let (sink, stream) = channel();
        sink.write(SseEvent::data("one")).unwrap();
        sink.write(SseEvent::data("two").event("tick")).unwrap();
        drop(sink);
        let mut stream = stream.boxed();
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first, Bytes::from("data: one\n\n"));
        let second = stream.next().await.unwrap().unwrap();
        assert_eq!(second, Bytes::from("event: tick\ndata: two\n\n"));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn the_producer_is_driven_by_the_consumer() {
        let (sink, stream) = channel();
        let producer = async move {
            for index in 0..3 {
                sink.write(SseEvent::data(format!("tick {index}"))).unwrap();
                tokio::task::yield_now().await;
            }
        };
        let mut stream = stream.with_producer(producer).boxed();
        let mut seen = Vec::new();
        while let Some(chunk) = stream.next().await {
            seen.push(String::from_utf8(chunk.unwrap().to_vec()).unwrap());
        }
        assert_eq!(
            seen,
            vec!["data: tick 0\n\n", "data: tick 1\n\n", "data: tick 2\n\n"]
        );
    }

    #[tokio::test]
    async fn bounded_channel_rejects_full_writes_and_closes_after_sinks_drop() {
        let (sink, mut stream) = channel();
        sink.write(SseEvent::data("one")).unwrap();
        sink.write(SseEvent::data("two")).unwrap();
        let error = sink.write(SseEvent::data("three")).unwrap_err();
        assert_eq!(error.message(), "SSE stream buffer is full");

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Bytes::from("data: one\n\n")
        );
        sink.write(SseEvent::data("four")).unwrap();
        drop(sink);

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Bytes::from("data: two\n\n")
        );
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Bytes::from("data: four\n\n")
        );
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn a_heartbeat_is_a_comment_frame() {
        let (sink, stream) = channel();
        sink.heartbeat().unwrap();
        drop(sink);
        let mut stream = stream.boxed();
        let frame = stream.next().await.unwrap().unwrap();
        assert_eq!(frame, Bytes::from(": heartbeat\n\n"));
    }
}
