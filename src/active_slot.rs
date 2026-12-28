//! ActiveSlot: the generation swap between listener and stack.
//!
//! One immutable generation serves each request from dispatch through
//! response-body completion. Reload and imperative registration are
//! transactions serialized by one gate; request dispatch never takes
//! that gate, only a brief read lock to clone the generation `Arc`.
//!
//! Lock order, never held across `.await`:
//! transition_gate -> lifecycle (for the short state snapshot/update),
//! then reload_gate -> current for generation publication. The lifecycle
//! lock is released before compilation; the transition gate keeps bind/stop
//! from crossing validation and publication. Dispatch only briefly reads
//! the current generation. The retired generation is dropped outside locks.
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
                write!(f, "reload during bind/stop transition")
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
    /// An address-setting reload is between validation and publish.
    /// Bind must not start meanwhile: it would bind the old address
    /// while reload publishes the new metadata.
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
pub struct CoreServer<E, C = ()> {
    pub slot: Arc<ActiveSlot<E, C>>,
    pub lifecycle: Mutex<ListenerConfig>,
    transition_gate: Mutex<()>,
    lifecycle_changed: Condvar,
    next_reload_ticket: AtomicU64,
    serving_reload_ticket: Mutex<u64>,
    reload_queue_changed: Condvar,
    reload_owner: Mutex<Option<std::thread::ThreadId>>,
}

impl<E, C> CoreServer<E, C> {
    pub fn new(stack: Stack<E>, config: Option<Arc<C>>, host: impl Into<String>, port: u16) -> Self {
        Self {
            slot: Arc::new(ActiveSlot::new(stack, config)),
            lifecycle: Mutex::new(ListenerConfig::new(host, port)),
            transition_gate: Mutex::new(()),
            lifecycle_changed: Condvar::new(),
            next_reload_ticket: AtomicU64::new(0),
            serving_reload_ticket: Mutex::new(0),
            reload_queue_changed: Condvar::new(),
            reload_owner: Mutex::new(None),
        }
    }

    pub fn listener_snapshot(&self) -> ListenerConfig {
        self.lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Begin the listener bind transition. Reload publication and
    /// lifecycle transitions share a short gate so neither can cross
    /// the other's commit boundary.
    pub fn begin_binding(&self) -> Result<ListenerConfig, LifecycleState> {
        let _transition = self.transition_gate.lock().unwrap_or_else(PoisonError::into_inner);
        let mut guard = self.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.state != LifecycleState::Idle {
            return Err(guard.state);
        }
        guard.state = LifecycleState::Binding;
        Ok(guard.clone())
    }

    /// Complete a successful bind and wake reloads queued during Binding.
    pub fn binding_succeeded(&self, bound_port: Option<u16>) {
        let _transition = self.transition_gate.lock().unwrap_or_else(PoisonError::into_inner);
        let mut guard = self.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
        guard.bound_port = bound_port;
        guard.state = LifecycleState::Listening;
        drop(guard);
        self.lifecycle_changed.notify_all();
    }

    /// Complete a failed bind and wake queued reloads.
    pub fn binding_failed(&self) {
        let _transition = self.transition_gate.lock().unwrap_or_else(PoisonError::into_inner);
        let mut guard = self.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
        guard.state = LifecycleState::Idle;
        guard.bound_port = None;
        drop(guard);
        self.lifecycle_changed.notify_all();
    }

    /// Enter graceful shutdown after any in-progress reload commits.
    pub fn begin_stopping(&self) {
        let _transition = self.transition_gate.lock().unwrap_or_else(PoisonError::into_inner);
        let mut guard = self.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.state == LifecycleState::Listening {
            guard.state = LifecycleState::Stopping;
        }
        drop(guard);
        self.lifecycle_changed.notify_all();
    }

    /// Complete graceful shutdown and wake reloads queued during Stopping.
    pub fn finish_stopping(&self) {
        let _transition = self.transition_gate.lock().unwrap_or_else(PoisonError::into_inner);
        let mut guard = self.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
        guard.state = LifecycleState::Idle;
        guard.bound_port = None;
        drop(guard);
        self.lifecycle_changed.notify_all();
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

    /// Reload transaction with address validation. Calls are assigned
    /// FIFO tickets and wait through Binding/Stopping. A shared transition
    /// gate keeps the listener state stable from validation through publish.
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
        let current_thread = std::thread::current().id();
        if self.reload_owner.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
            == Some(&current_thread)
        {
            return Err(Err::from(ReloadError::TransitionInProgress));
        }

        let ticket = self.next_reload_ticket.fetch_add(1, Ordering::SeqCst);
        let mut serving = self.serving_reload_ticket.lock().unwrap_or_else(PoisonError::into_inner);
        while *serving != ticket {
            serving = self.reload_queue_changed.wait(serving).unwrap_or_else(PoisonError::into_inner);
        }
        drop(serving);

        // A ticket guard advances the FIFO even when validation fails or
        // the build panics, so one failed reload cannot strand the queue.
        struct TicketGuard<'a> {
            serving: &'a Mutex<u64>,
            changed: &'a Condvar,
        }
        impl Drop for TicketGuard<'_> {
            fn drop(&mut self) {
                let mut serving = self.serving.lock().unwrap_or_else(PoisonError::into_inner);
                *serving += 1;
                drop(serving);
                self.changed.notify_all();
            }
        }
        let _ticket_guard = TicketGuard {
            serving: &self.serving_reload_ticket,
            changed: &self.reload_queue_changed,
        };

        // Wait until Binding/Stopping completes. Drop transition_gate
        // while sleeping so the listener can finish its transition.
        let _transition = loop {
            let transition = self.transition_gate.lock().unwrap_or_else(PoisonError::into_inner);
            let mut guard = self.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(guard.state, LifecycleState::Binding | LifecycleState::Stopping) {
                drop(transition);
                guard = self.lifecycle_changed.wait(guard).unwrap_or_else(PoisonError::into_inner);
                drop(guard);
                continue;
            }

            let address_patch = matches!(host, PatchField::Set(_))
                || matches!(port, PatchField::Set(_));
            let next_listener = match Self::validate_address_patch(&guard, host, port) {
                Ok(next) => next,
                Err(error) => return Err(Err::from(error)),
            };
            if address_patch {
                guard.address_reload_pending = true;
            }
            drop(guard);
            break (transition, next_listener, address_patch);
        };

        let (_transition, next_listener, address_patch) = _transition;
        *self.reload_owner.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(current_thread);
        struct ReloadOwnerGuard<'a>(&'a Mutex<Option<std::thread::ThreadId>>);
        impl Drop for ReloadOwnerGuard<'_> {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
            }
        }
        let _owner_guard = ReloadOwnerGuard(&self.reload_owner);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.slot.transact(build)
        }));

        let mut guard = self.lifecycle.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(result, Ok(Ok(_))) && guard.bound_port.is_none() {
            guard.host = next_listener.host;
            guard.configured_port = next_listener.configured_port;
        }
        if address_patch {
            guard.address_reload_pending = false;
        }
        drop(guard);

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
    fn address_reload_reserves_against_bind_and_reload() {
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
                    // bind (native start checks it) and a second
                    // address reload both refuse instead of racing.
                    assert!(seen.listener_snapshot().address_reload_pending);
                    let second = seen.reload::<ReloadError, _>(
                        &PatchField::Set("127.0.0.3".to_string()),
                        &PatchField::Keep,
                        |_g| Ok((text_stack("bad"), Some(Arc::new(())))),
                    );
                    assert_eq!(second, Err(ReloadError::TransitionInProgress));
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
    fn shared_gate_b_reload_fixture() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            cases: Vec<Case>,
        }
        #[derive(serde::Deserialize)]
        struct Case {
            transition: String,
            reloads: Vec<Reload>,
            expected_order: Vec<String>,
        }
        #[derive(serde::Deserialize)]
        struct Reload {
            id: String,
        }

        let fixture: Fixture = serde_json::from_str(include_str!(
            "fixtures/conformance/gate-b-reload.json"
        )).unwrap();

        for case in fixture.cases {
            let core = Arc::new(CoreServer::<(), Vec<String>>::new(
                text_stack("v0"),
                Some(Arc::new(Vec::new())),
                "127.0.0.1",
                3000,
            ));
            match case.transition.as_str() {
                "binding" => {
                    core.lifecycle.lock().unwrap().state = LifecycleState::Binding;
                }
                "stopping" => {
                    core.lifecycle.lock().unwrap().state = LifecycleState::Listening;
                    core.begin_stopping();
                }
                other => panic!("unknown fixture transition: {other}"),
            }

            let mut threads = Vec::new();
            for (index, reload) in case.reloads.into_iter().enumerate() {
                let queued = core.clone();
                threads.push(std::thread::spawn(move || {
                    queued.reload::<ReloadError, _>(
                        &PatchField::Keep,
                        &PatchField::Keep,
                        move |generation| {
                            let mut config =
                                generation.config.as_ref().unwrap().as_ref().clone();
                            config.push(reload.id);
                            Ok((text_stack("fixture"), Some(Arc::new(config))))
                        },
                    )
                }));
                while core.next_reload_ticket.load(Ordering::SeqCst) != index as u64 + 1 {
                    std::thread::yield_now();
                }
            }

            match case.transition.as_str() {
                "binding" => core.binding_succeeded(Some(3000)),
                "stopping" => core.finish_stopping(),
                _ => unreachable!(),
            }

            let mut versions: Vec<u64> = threads
                .into_iter()
                .map(|thread| thread.join().unwrap().unwrap())
                .collect();
            versions.sort_unstable();
            assert_eq!(versions, (1..=case.expected_order.len() as u64).collect::<Vec<_>>());
            assert_eq!(
                core.slot.load().generation().config.as_ref().unwrap().as_ref(),
                &case.expected_order,
            );
        }
    }

    #[test]
    fn reload_waits_for_binding_and_stopping_to_finish() {
        let core = Arc::new(CoreServer::<(), ()>::new(
            text_stack("v0"),
            Some(Arc::new(())),
            "127.0.0.1",
            3000,
        ));

        {
            let mut state = core.lifecycle.lock().unwrap();
            state.state = LifecycleState::Binding;
        }
        let build_started = Arc::new(AtomicBool::new(false));
        let seen = build_started.clone();
        let queued = core.clone();
        let binding_reload = std::thread::spawn(move || {
            queued.reload::<ReloadError, _>(
                &PatchField::Keep,
                &PatchField::Keep,
                move |_generation| {
                    seen.store(true, Ordering::SeqCst);
                    Ok((text_stack("after-binding"), Some(Arc::new(()))))
                },
            )
        });
        while core.next_reload_ticket.load(Ordering::SeqCst) != 1 {
            std::thread::yield_now();
        }
        assert!(!build_started.load(Ordering::SeqCst));
        core.binding_succeeded(Some(3000));
        assert_eq!(binding_reload.join().unwrap(), Ok(1));
        assert!(build_started.load(Ordering::SeqCst));

        core.begin_stopping();
        let stopping_started = Arc::new(AtomicBool::new(false));
        let seen = stopping_started.clone();
        let queued = core.clone();
        let stopping_reload = std::thread::spawn(move || {
            queued.reload::<ReloadError, _>(
                &PatchField::Keep,
                &PatchField::Keep,
                move |_generation| {
                    seen.store(true, Ordering::SeqCst);
                    Ok((text_stack("after-stopping"), Some(Arc::new(()))))
                },
            )
        });
        while core.next_reload_ticket.load(Ordering::SeqCst) != 2 {
            std::thread::yield_now();
        }
        assert!(!stopping_started.load(Ordering::SeqCst));
        core.finish_stopping();
        assert_eq!(stopping_reload.join().unwrap(), Ok(2));
        assert!(stopping_started.load(Ordering::SeqCst));
    }

    #[test]
    fn queued_reloads_commit_in_ticket_order_without_lost_updates() {
        let core = Arc::new(CoreServer::<(), Vec<String>>::new(
            text_stack("v0"),
            Some(Arc::new(Vec::new())),
            "127.0.0.1",
            3000,
        ));
        {
            let mut state = core.lifecycle.lock().unwrap();
            state.state = LifecycleState::Binding;
        }

        let mut threads = Vec::new();
        for index in 0..3 {
            let queued = core.clone();
            threads.push(std::thread::spawn(move || {
                queued.reload::<ReloadError, _>(
                    &PatchField::Keep,
                    &PatchField::Keep,
                    move |generation| {
                        let mut config = generation.config.as_ref().unwrap().as_ref().clone();
                        config.push(index.to_string());
                        Ok((text_stack("queued"), Some(Arc::new(config))))
                    },
                )
            }));
            while core.next_reload_ticket.load(Ordering::SeqCst) != index + 1 {
                std::thread::yield_now();
            }
        }

        core.binding_succeeded(Some(3000));
        let mut versions: Vec<u64> = threads.into_iter().map(|thread| thread.join().unwrap().unwrap()).collect();
        versions.sort_unstable();
        assert_eq!(versions, vec![1, 2, 3]);
        assert_eq!(
            core.slot.load().generation().config.as_ref().unwrap().as_ref(),
            &vec!["0".to_owned(), "1".to_owned(), "2".to_owned()]
        );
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
