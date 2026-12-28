//! ActiveSlot: the generation swap between listener and stack.
//!
//! One immutable generation serves each request from dispatch through
//! response-body completion. Reload and imperative registration are
//! transactions serialized by one gate; request dispatch never takes
//! that gate, only a brief read lock to clone the generation `Arc`.
//!
//! Lock order: reload_queue -> lifecycle -> current. The queue mutex is
//! held only to assign/advance tickets and while waiting; it is released
//! during compilation so lifecycle notifications are never blocked by a
//! slow build. Dispatch only takes a brief read lock to clone the current
//! generation. The retired generation is dropped outside every lock.
//!
//! Zero new dependencies: `std::sync` only, wasm32-clean.

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::task::{Context as TaskContext, Poll};

use bytes::Bytes;
use futures_core::Stream;

use crate::body::{Body, BoxByteStream, StreamError};
use crate::net::{Request, Response, Stack};

/// Tri-state patch field: absent keeps, explicit clear resets,
/// a value sets. Clear meaning is per-field (see overlay merge).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PatchField<T> {
    #[default]
    Keep,
    Clear,
    Set(T),
}

impl<T> PatchField<T> {
    pub fn resolve_opt(self, current: Option<T>) -> Option<T> {
        match self {
            PatchField::Keep => current,
            PatchField::Clear => None,
            PatchField::Set(value) => Some(value),
        }
    }

    pub fn resolve_or(self, current: T, default: impl FnOnce() -> T) -> T {
        match self {
            PatchField::Keep => current,
            PatchField::Clear => default(),
            PatchField::Set(value) => value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadError {
    /// Direct-stack server: no config snapshot to merge against.
    NoOverlayBase,
    PortChangeUnsupported { current: u16, requested: u16 },
    HostChangeUnsupported { current: String, requested: String },
    CannotClearAddress(&'static str),
    TransitionInProgress,
    Invalid(String),
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReloadError::NoOverlayBase => {
                write!(f, "reload needs an overlay config base; direct-stack server has none")
            }
            ReloadError::PortChangeUnsupported { current, requested } => {
                write!(f, "reload cannot change bound port {current} to {requested}")
            }
            ReloadError::HostChangeUnsupported { current, requested } => {
                write!(f, "reload cannot change bound host {current} to {requested}")
            }
            ReloadError::CannotClearAddress(field) => {
                write!(f, "reload cannot clear {field}")
            }
            ReloadError::TransitionInProgress => {
                write!(f, "reload or listener transition already in progress")
            }
            ReloadError::Invalid(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ReloadError {}

/// One immutable application generation: compiled stack plus the
/// normalized config snapshot it was compiled from (`None` for a
/// direct-stack server). Never reconstructed from the stack.
pub struct Generation<E, C = ()> {
    pub id: u64,
    pub stack: Stack<E>,
    pub config: Option<Arc<C>>,
}

/// Keeps a generation alive until the last clone drops — for a
/// streamed response, until the body completes, errors, is
/// cancelled, or is dropped.
pub struct GenerationLease<E, C = ()>(Arc<Generation<E, C>>);

impl<E, C> Clone for GenerationLease<E, C> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E, C> GenerationLease<E, C> {
    pub fn generation(&self) -> &Generation<E, C> {
        &self.0
    }

    pub fn id(&self) -> u64 {
        self.0.id
    }
}

/// Response body stream carrying its generation lease.
pub struct GuardedBody<E, C = ()> {
    inner: BoxByteStream,
    _lease: GenerationLease<E, C>,
}

impl<E, C> GuardedBody<E, C> {
    pub fn new(inner: BoxByteStream, lease: GenerationLease<E, C>) -> Self {
        Self {
            inner,
            _lease: lease,
        }
    }

    pub fn boxed(self) -> BoxByteStream
    where
        E: Send + Sync + 'static,
        C: Send + Sync + 'static,
    {
        Box::pin(self)
    }
}

impl<E, C> Stream for GuardedBody<E, C> {
    type Item = Result<Bytes, StreamError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// Wrap a response body so its generation outlives the headers.
pub fn guard_response<E, C>(mut response: Response, lease: GenerationLease<E, C>) -> Response
where
    E: Send + Sync + 'static,
    C: Send + Sync + 'static,
{
    if let Body::Stream(stream) = &response.body
        && let Some(source) = stream.take()
    {
        response.body = Body::stream(GuardedBody::new(source, lease).boxed());
    }
    response
}

pub struct ActiveSlot<E, C = ()> {
    current: RwLock<Arc<Generation<E, C>>>,
    reload_gate: Mutex<()>,
    next_id: AtomicU64,
}

impl<E, C> ActiveSlot<E, C> {
    pub fn new(stack: Stack<E>, config: Option<Arc<C>>) -> Self {
        Self {
            current: RwLock::new(Arc::new(Generation {
                id: 0,
                stack,
                config,
            })),
            reload_gate: Mutex::new(()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Load-clone-drop: read lock held for one `Arc` clone only.
    /// Poison recovery is safe: the guarded value is only ever
    /// replaced whole, never mutated in place.
    pub fn load(&self) -> GenerationLease<E, C> {
        GenerationLease(
            self.current
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }

    pub fn version(&self) -> u64 {
        self.load().id()
    }

    /// Current immutable stack snapshot. Identity changes on publish;
    /// this is a snapshot, not a stable delegating handle.
    pub fn current_stack(&self) -> Stack<E> {
        self.load().generation().stack.clone()
    }

    /// Reload/registration transaction: serialize on the gate, merge
    /// and compile against the latest committed generation, publish
    /// in one critical section, drop the retired generation outside
    /// every lock. Any error (or panic) before publish leaves the
    /// live generation untouched. Returns the new generation id;
    /// does not wait for the old generation to drain.
    pub fn transact<Err, F>(&self, build: F) -> Result<u64, Err>
    where
        F: FnOnce(&Generation<E, C>) -> Result<(Stack<E>, Option<Arc<C>>), Err>,
    {
        let gate = self
            .reload_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = self.load();
        let (stack, config) = build(current.generation())?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let next = Arc::new(Generation { id, stack, config });
        let retired = {
            let mut guard = self
                .current
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *guard, next)
        };
        drop(current);
        drop(gate);
        // Retired generation (and any rooted callbacks it owns) drops
        // here, outside locks; in-flight leases keep it alive longer.
        drop(retired);
        Ok(id)
    }

    /// Dispatch against one captured generation, lease held through
    /// response-body completion.
    pub async fn dispatch(&self, req: Request, env: Arc<E>) -> Response
    where
        E: Send + Sync + 'static,
        C: Send + Sync + 'static,
    {
        let lease = self.load();
        let response = lease.generation().stack.dispatch(req, env).await;
        guard_response(response, lease)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleState {
    Idle,
    Binding,
    Listening,
    Stopping,
}

/// Listener binding, owned by the server — never by the stack.
#[derive(Clone, Debug)]
pub struct ListenerConfig {
    pub host: String,
    pub configured_port: u16,
    pub bound_port: Option<u16>,
    pub state: LifecycleState,
    /// A reload is between validation and publish. Bind must not start
    /// meanwhile: it could capture listener metadata before publication.
    pub address_reload_pending: bool,
}

impl ListenerConfig {
    pub fn new(host: impl Into<String>, configured_port: u16) -> Self {
        Self {
            host: host.into(),
            configured_port,
            bound_port: None,
            state: LifecycleState::Idle,
            address_reload_pending: false,
        }
    }

    pub fn port(&self) -> u16 {
        self.bound_port.unwrap_or(self.configured_port)
    }
}

/// Server core: ActiveSlot plus listener lifecycle. Adapters own the
/// socket; this owns generation publication and binding rules.
struct ReloadQueue {
    next_ticket: u64,
    serving_ticket: u64,
    /// True while a ticket is compiling/publishing. New reload calls fail
    /// fast during this window: waiting from a worker joined by the build
    /// closure would otherwise deadlock the active ticket.
    build_in_progress: bool,
}

pub struct CoreServer<E, C = ()> {
    pub slot: Arc<ActiveSlot<E, C>>,
    pub lifecycle: Mutex<ListenerConfig>,
    reload_queue: Mutex<ReloadQueue>,
    reload_ready: Condvar,
}

impl<E, C> CoreServer<E, C> {
    pub fn new(stack: Stack<E>, config: Option<Arc<C>>, host: impl Into<String>, port: u16) -> Self {
        Self {
            slot: Arc::new(ActiveSlot::new(stack, config)),
            lifecycle: Mutex::new(ListenerConfig::new(host, port)),
            reload_queue: Mutex::new(ReloadQueue {
                next_ticket: 0,
                serving_ticket: 0,
                build_in_progress: false,
            }),
            reload_ready: Condvar::new(),
        }
    }

    pub fn listener_snapshot(&self) -> ListenerConfig {
        self.lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn notify_reload_waiters(&self) {
        let _queue = self.reload_queue.lock().unwrap_or_else(PoisonError::into_inner);
        self.reload_ready.notify_all();
    }

    /// Validate a host/port patch against the binding. Pre-bind, Set
    /// updates the configured bind; post-bind, Set must equal the
    /// bound value and port 0 keeps the bound ephemeral port. Clear
    /// always throws. On success returns the listener config to store
    /// after publish. Lifecycle lock is not held by the caller.
    pub fn validate_address_patch(
        snapshot: &ListenerConfig,
        host: &PatchField<String>,
        port: &PatchField<u16>,
    ) -> Result<ListenerConfig, ReloadError> {
        let mut next = snapshot.clone();
        match host {
            PatchField::Keep => {}
            PatchField::Clear => return Err(ReloadError::CannotClearAddress("host")),
            PatchField::Set(value) => {
                if snapshot.bound_port.is_some()
                    && !value.eq_ignore_ascii_case(&snapshot.host)
                {
                    return Err(ReloadError::HostChangeUnsupported {
                        current: snapshot.host.clone(),
                        requested: value.clone(),
                    });
                }
                next.host = value.clone();
            }
        }
        match port {
            PatchField::Keep => {}
            PatchField::Clear => return Err(ReloadError::CannotClearAddress("port")),
            PatchField::Set(0) if snapshot.bound_port.is_some() => {}
            PatchField::Set(value) => {
                if let Some(bound) = snapshot.bound_port
                    && *value != bound
                {
                    return Err(ReloadError::PortChangeUnsupported {
                        current: bound,
                        requested: *value,
                    });
                }
                next.configured_port = *value;
            }
        }
        Ok(next)
    }

    /// Reload transaction with address validation. Calls are ticketed
    /// in arrival order and wait through Binding/Stopping transitions.
    /// Once compilation starts, new calls fail fast with TransitionInProgress
    /// rather than queueing behind the active build (which could deadlock if
    /// that build synchronously waits for a worker attempting another reload).
    /// A reservation prevents a new bind from starting during publication.
    pub fn reload<Err, F>(
        &self,
        host: &PatchField<String>,
        port: &PatchField<u16>,
        build: F,
    ) -> Result<u64, Err>
    where
        Err: From<ReloadError>,
        F: FnOnce(&Generation<E, C>) -> Result<(Stack<E>, Option<Arc<C>>), Err>,
    {
        let mut queue = self
            .reload_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Do not enqueue while another ticket is compiling. In particular,
        // a build closure may synchronously join a worker that attempts a
        // nested reload; queuing that worker behind this ticket deadlocks.
        // Calls already queued during bind/stop transitions retain FIFO order.
        if queue.build_in_progress {
            return Err(Err::from(ReloadError::TransitionInProgress));
        }
        let ticket = queue.next_ticket;
        queue.next_ticket = queue.next_ticket.wrapping_add(1);

        // A ticket owns the reload turn, but the queue mutex is released
        // while the generation is compiled so lifecycle notifications and
        // later ticket assignment are not blocked by a slow build.
        let next_listener = loop {
            while queue.serving_ticket != ticket {
                queue = self
                    .reload_ready
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }

            let mut guard = self
                .lifecycle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if matches!(
                guard.state,
                LifecycleState::Binding | LifecycleState::Stopping
            ) || guard.address_reload_pending
            {
                drop(guard);
                queue = self
                    .reload_ready
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }

            match Self::validate_address_patch(&guard, host, port) {
                Ok(next) => {
                    guard.address_reload_pending = true;
                    queue.build_in_progress = true;
                    drop(guard);
                    drop(queue);
                    break next;
                }
                Err(error) => {
                    drop(guard);
                    queue.serving_ticket = queue.serving_ticket.wrapping_add(1);
                    self.reload_ready.notify_all();
                    return Err(Err::from(error));
                }
            }
        };

        // A panicking build must release the lifecycle reservation and
        // advance the ticket before the panic is resumed.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.slot.transact(build)
        }));
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(result, Ok(Ok(_))) && guard.bound_port.is_none() {
            guard.host = next_listener.host;
            guard.configured_port = next_listener.configured_port;
        }
        guard.address_reload_pending = false;
        drop(guard);

        let mut queue = self
            .reload_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        queue.build_in_progress = false;
        queue.serving_ticket = queue.serving_ticket.wrapping_add(1);
        self.reload_ready.notify_all();
        drop(queue);
        match result {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{Context, Next};
    use std::sync::atomic::AtomicBool;

    fn text_stack(body: &'static str) -> Stack<()> {
        let stack = Stack::new();
        stack.get("/ping", move |c: Context<()>, _n: Next<()>| async move {
            Ok(c.text(body, 200))
        });
        stack.snapshot()
    }

    #[tokio::test]
    async fn concurrent_reload_and_registration_no_lost_updates() {
        let slot = Arc::new(ActiveSlot::<(), Vec<String>>::new(
            text_stack("v0"),
            Some(Arc::new(Vec::new())),
        ));
        let mut threads = Vec::new();
        for i in 0..8 {
            let slot = slot.clone();
            threads.push(std::thread::spawn(move || {
                slot.transact(|generation| {
                    let mut config = generation.config.as_ref().unwrap().as_ref().clone();
                    config.push(format!("op{i}"));
                    Ok::<_, ReloadError>((text_stack("v"), Some(Arc::new(config))))
                })
                .unwrap()
            }));
        }
        let mut versions: Vec<u64> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        versions.sort_unstable();
        assert_eq!(versions, (1..=8).collect::<Vec<_>>());
        assert_eq!(slot.load().generation().config.as_ref().unwrap().len(), 8);
    }

    #[test]
    fn address_reload_reserves_against_bind() {
        let core = Arc::new(CoreServer::<(), ()>::new(
            text_stack("v0"),
            Some(Arc::new(())),
            "127.0.0.1",
            3000,
        ));
        let seen = core.clone();
        let version = core
            .reload::<ReloadError, _>(
                &PatchField::Set("127.0.0.2".to_string()),
                &PatchField::Set(3001),
                |_generation| {
                    // Mid-transaction the reservation is visible, so a
                    // bind cannot start while the new generation compiles.
                    assert!(seen.listener_snapshot().address_reload_pending);
                    Ok((text_stack("v1"), Some(Arc::new(()))))
                },
            )
            .unwrap();
        assert_eq!(version, 1);
        let snapshot = core.listener_snapshot();
        assert!(!snapshot.address_reload_pending);
        assert_eq!(snapshot.host, "127.0.0.2");
        assert_eq!(snapshot.configured_port, 3001);
        // A failed build releases the reservation and keeps metadata.
        let failed = core.reload::<ReloadError, _>(
            &PatchField::Set("127.0.0.4".to_string()),
            &PatchField::Keep,
            |_g| Err(ReloadError::Invalid("bad".into())),
        );
        assert!(failed.is_err());
        let snapshot = core.listener_snapshot();
        assert!(!snapshot.address_reload_pending);
        assert_eq!(snapshot.host, "127.0.0.2");
        // A panicking build releases the reservation too.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            core.reload::<ReloadError, _>(
                &PatchField::Set("127.0.0.5".to_string()),
                &PatchField::Keep,
                |_g| -> Result<(Stack<()>, Option<Arc<()>>), ReloadError> {
                    panic!("build boom")
                },
            )
        }));
        assert!(panicked.is_err());
        let snapshot = core.listener_snapshot();
        assert!(!snapshot.address_reload_pending);
        assert_eq!(snapshot.host, "127.0.0.2");
    }

    #[test]
    fn reload_releases_queue_mutex_while_compiling() {
        let core = Arc::new(CoreServer::<(), ()>::new(
            text_stack("old"),
            Some(Arc::new(())),
            "127.0.0.1",
            3000,
        ));
        let observed_core = core.clone();
        let observed = core.reload::<ReloadError, _>(
            &PatchField::Keep,
            &PatchField::Keep,
            move |_generation| {
                assert!(
                    observed_core.reload_queue.try_lock().is_ok(),
                    "reload queue mutex must not be held during compilation",
                );
                Ok((text_stack("new"), Some(Arc::new(()))))
            },
        );
        assert_eq!(observed, Ok(1));
    }

    #[test]
    fn reentrant_reload_on_build_thread_fails_without_deadlocking() {
        let core = CoreServer::<(), ()>::new(
            text_stack("old"),
            Some(Arc::new(())),
            "127.0.0.1",
            3000,
        );
        let nested_core = Arc::new(core);
        let outer_core = nested_core.clone();
        let result = outer_core.reload::<ReloadError, _>(
            &PatchField::Keep,
            &PatchField::Keep,
            move |_generation| {
                let nested = nested_core.reload::<ReloadError, _>(
                    &PatchField::Keep,
                    &PatchField::Keep,
                    |_generation| Ok((text_stack("nested"), Some(Arc::new(())))),
                );
                assert_eq!(nested, Err(ReloadError::TransitionInProgress));
                Ok((text_stack("outer"), Some(Arc::new(()))))
            },
        );
        assert_eq!(result, Ok(1));
        assert_eq!(outer_core.slot.version(), 1);
    }

    #[test]
    fn cross_thread_reentrant_reload_fails_without_deadlocking() {
        let core = Arc::new(CoreServer::<(), ()>::new(
            text_stack("old"),
            Some(Arc::new(())),
            "127.0.0.1",
            3000,
        ));
        let build_core = core.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut nested_result = None;
        let result = core.reload::<ReloadError, _>(
            &PatchField::Keep,
            &PatchField::Keep,
            |_generation| {
                let worker_core = build_core.clone();
                let worker_tx = tx.clone();
                std::thread::spawn(move || {
                    let nested = worker_core.reload::<ReloadError, _>(
                        &PatchField::Keep,
                        &PatchField::Keep,
                        |_generation| Ok((text_stack("nested"), Some(Arc::new(())))),
                    );
                    let _ = worker_tx.send(nested);
                });
                // A bounded wait makes this a regression test rather than a
                // test-suite hang if a future change reintroduces the deadlock.
                nested_result = rx.recv_timeout(std::time::Duration::from_millis(250)).ok();
                Ok((text_stack("outer"), Some(Arc::new(()))))
            },
        );
        if nested_result.is_none() {
            // If the nested call was incorrectly queued, the outer build has
            // now released its ticket and the worker can finish; observe its
            // wrong success result without leaving a blocked test thread.
            nested_result = Some(
                rx.recv_timeout(std::time::Duration::from_secs(2))
                    .expect("nested worker should finish after the outer ticket advances"),
            );
        }
        assert_eq!(nested_result, Some(Err(ReloadError::TransitionInProgress)));
        assert_eq!(result, Ok(1));
        assert_eq!(core.slot.version(), 1);
    }

    #[test]
    fn reload_waits_for_binding_and_stopping_and_runs_in_fifo_order() {
        for transition in [LifecycleState::Binding, LifecycleState::Stopping] {
            let core = Arc::new(CoreServer::<(), ()>::new(
                text_stack("old"),
                Some(Arc::new(())),
                "127.0.0.1",
                3000,
            ));
            core.lifecycle.lock().unwrap().state = transition;
            let order = Arc::new(Mutex::new(Vec::new()));

            let first_core = core.clone();
            let first_order = order.clone();
            let first = std::thread::spawn(move || {
                first_core.reload::<ReloadError, _>(
                    &PatchField::Keep,
                    &PatchField::Keep,
                    |_generation| {
                        first_order.lock().unwrap().push("first");
                        Ok((text_stack("first"), Some(Arc::new(()))))
                    },
                ).unwrap()
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while core.reload_queue.lock().unwrap().next_ticket != 1
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(core.reload_queue.lock().unwrap().next_ticket, 1);

            let second_core = core.clone();
            let second_order = order.clone();
            let second = std::thread::spawn(move || {
                second_core.reload::<ReloadError, _>(
                    &PatchField::Keep,
                    &PatchField::Keep,
                    |_generation| {
                        second_order.lock().unwrap().push("second");
                        Ok((text_stack("second"), Some(Arc::new(()))))
                    },
                ).unwrap()
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while core.reload_queue.lock().unwrap().next_ticket != 2
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(core.reload_queue.lock().unwrap().next_ticket, 2);
            assert!(order.lock().unwrap().is_empty());

            core.lifecycle.lock().unwrap().state = LifecycleState::Idle;
            core.notify_reload_waiters();
            assert_eq!(first.join().unwrap(), 1);
            assert_eq!(second.join().unwrap(), 2);
            assert_eq!(*order.lock().unwrap(), ["first", "second"]);
            assert_eq!(core.slot.version(), 2);
        }
    }

    #[tokio::test]
    async fn failed_reload_keeps_live_generation() {
        let slot = ActiveSlot::<(), ()>::new(text_stack("old"), Some(Arc::new(())));
        let result = slot.transact(|_gen| Err::<(Stack<()>, Option<Arc<()>>), _>(ReloadError::Invalid("bad".into())));
        assert!(result.is_err());
        assert_eq!(slot.version(), 0);
        let res = slot.dispatch(Request::new("GET", "/ping"), Arc::new(())).await;
        assert_eq!(res.text(), "old");
    }

    #[tokio::test]
    async fn in_flight_stream_drains_on_old_generation() {
        let dropped = Arc::new(AtomicBool::new(false));
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let stack = Stack::<()>::new();
        let flag = dropped.clone();
        stack.get("/stream", move |c: Context<()>, _n: Next<()>| {
            let flag = flag.clone();
            async move {
                let guard = Guard(flag);
                let stream = futures_util::stream::unfold(Some(guard), |state| async move {
                    state.map(|guard| (Ok(Bytes::from("chunk")), {
                        drop(guard);
                        None
                    }))
                });
                Ok(c.stream(Box::pin(stream), "text/plain"))
            }
        });
        let slot = ActiveSlot::<(), ()>::new(stack.snapshot(), Some(Arc::new(())));
        let res = slot.dispatch(Request::new("GET", "/stream"), Arc::new(())).await;
        // Publish a new generation while the body is unread.
        slot.transact(|_gen| Ok::<_, ReloadError>((text_stack("new"), Some(Arc::new(())))))
            .unwrap();
        assert_eq!(slot.version(), 1);
        assert!(!dropped.load(Ordering::SeqCst));
        assert_eq!(res.read_text().await.unwrap(), "chunk");
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn address_patch_rules() {
        let mut snap = ListenerConfig::new("127.0.0.1", 0);
        // Pre-bind Set updates configured.
        let next = CoreServer::<(), ()>::validate_address_patch(
            &snap,
            &PatchField::Set("localhost".into()),
            &PatchField::Set(8080),
        )
        .unwrap();
        assert_eq!(next.host, "localhost");
        assert_eq!(next.configured_port, 8080);
        snap.bound_port = Some(54321);
        snap.state = LifecycleState::Listening;
        // Port 0 keeps bound; equal port/host keep; changes throw.
        assert!(CoreServer::<(), ()>::validate_address_patch(
            &snap,
            &PatchField::Keep,
            &PatchField::Set(0)
        )
        .is_ok());
        assert!(CoreServer::<(), ()>::validate_address_patch(
            &snap,
            &PatchField::Set("127.0.0.1".into()),
            &PatchField::Set(54321)
        )
        .is_ok());
        assert!(CoreServer::<(), ()>::validate_address_patch(
            &snap,
            &PatchField::Keep,
            &PatchField::Set(3000)
        )
        .is_err());
        assert!(CoreServer::<(), ()>::validate_address_patch(
            &snap,
            &PatchField::Clear,
            &PatchField::Keep
        )
        .is_err());
    }
}
