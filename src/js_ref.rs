//! Shared `napi_ref` ownership with JS-thread cleanup routing.
//!
//! A `napi_ref` may only be touched on its env's JS thread. Dropping a
//! [`JsRef`] there unrefs inline; dropping it on any other thread posts
//! the reference to a per-env cleanup queue (a threadsafe function whose
//! call-js callback unrefs on the JS thread), so normal operation does
//! not leak. The queue is unref'd so it never keeps the event loop alive.
//!
//! Teardown/error caveat: an env cleanup hook marks the queue dead and
//! releases the threadsafe function. References dropped after that (or still
//! queued when the env dies) are leaked rather than touched. If an explicit
//! N-API unref/delete operation fails, its Rust wrapper is also intentionally
//! leaked because retrying could double-release an ambiguously changed handle.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

use napi::bindgen_prelude::*;

struct CleanupQueue {
    tsfn: usize,
    /// Held across both off-thread `napi_call_threadsafe_function` (nonblocking)
    /// and `env_cleanup`'s `napi_release_threadsafe_function` so a worker thread
    /// can never call into a released TSFN.
    alive: Mutex<bool>,
}

unsafe impl Send for CleanupQueue {}
unsafe impl Sync for CleanupQueue {}

fn registry() -> &'static Mutex<HashMap<usize, Arc<CleanupQueue>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Arc<CleanupQueue>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs on the JS thread: `data` is the `napi_ref` to release.
unsafe extern "C" fn cleanup_call_js(
    env: sys::napi_env,
    _func: sys::napi_value,
    _context: *mut c_void,
    data: *mut c_void,
) {
    if data.is_null() || env.is_null() {
        return;
    }
    let reference = data as sys::napi_ref;
    let mut count = 0;
    unsafe {
        sys::napi_reference_unref(env, reference, &mut count);
        if count == 0 {
            sys::napi_delete_reference(env, reference);
        }
    }
}

/// Env teardown: mark dead, drop from registry, release the TSFN.
/// Queued references are abandoned with the env (see module docs).
unsafe extern "C" fn env_cleanup(arg: *mut c_void) {
    if arg.is_null() {
        return;
    }
    let queue = unsafe { Arc::from_raw(arg as *const CleanupQueue) };
    let mut alive = lock(&queue.alive);
    *alive = false;
    lock(registry()).retain(|_, entry| !Arc::ptr_eq(entry, &queue));
    unsafe {
        sys::napi_release_threadsafe_function(
            queue.tsfn as sys::napi_threadsafe_function,
            sys::ThreadsafeFunctionReleaseMode::abort,
        );
    }
}

fn queue_for(env: &Env) -> Result<Arc<CleanupQueue>> {
    let key = env.raw() as usize;
    if let Some(queue) = lock(registry()).get(&key) {
        return Ok(queue.clone());
    }
    // Create on the JS thread (callers construct JsRefs there).
    let mut name = std::ptr::null_mut();
    check_status!(unsafe {
        sys::napi_create_string_utf8(
            env.raw(),
            c"alloy-net-jsref-cleanup".as_ptr(),
            -1,
            &mut name,
        )
    })?;
    let mut tsfn = std::ptr::null_mut();
    check_status!(unsafe {
        sys::napi_create_threadsafe_function(
            env.raw(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name,
            0,
            1,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
            Some(cleanup_call_js),
            &mut tsfn,
        )
    })?;
    // Never keep the event loop alive for cleanup alone.
    unsafe { sys::napi_unref_threadsafe_function(env.raw(), tsfn) };
    let queue = Arc::new(CleanupQueue {
        tsfn: tsfn as usize,
        alive: Mutex::new(true),
    });
    let hook_arg = Arc::into_raw(queue.clone()) as *mut c_void;
    let status = unsafe { sys::napi_add_env_cleanup_hook(env.raw(), Some(env_cleanup), hook_arg) };
    if status != sys::Status::napi_ok {
        // Without a cleanup hook the registry could retain a stale env key
        // and a TSFN past environment teardown. Fail construction instead.
        drop(unsafe { Arc::from_raw(hook_arg as *const CleanupQueue) });
        unsafe {
            sys::napi_release_threadsafe_function(
                queue.tsfn as sys::napi_threadsafe_function,
                sys::ThreadsafeFunctionReleaseMode::abort,
            );
        }
        return Err(Error::from_reason(
            "failed to register JavaScript environment cleanup hook",
        ));
    }
    lock(registry()).insert(key, queue.clone());
    Ok(queue)
}

struct JsRefInner {
    inner: sys::napi_ref,
    env: sys::napi_env,
    owner: std::thread::ThreadId,
    queue: Arc<CleanupQueue>,
    /// Explicit `unref` already released the N-API reference.
    released: bool,
}

unsafe impl Send for JsRefInner {}
unsafe impl Sync for JsRefInner {}

/// Clone is thread-safe: it clones the `Arc` rather than calling
/// `napi_reference_ref`, so the underlying `napi_ref` stays at refcount 1
/// and is released once when the last `JsRef` drops.
#[derive(Clone)]
pub(crate) struct JsRef(Arc<JsRefInner>);

impl JsRef {
    pub(crate) fn new(env: &Env, value: &Unknown) -> Result<Self> {
        let queue = queue_for(env)?;
        let mut reference = std::ptr::null_mut();
        check_status!(unsafe {
            sys::napi_create_reference(env.raw(), value.raw(), 1, &mut reference)
        })?;
        Ok(Self(Arc::new(JsRefInner {
            inner: reference,
            env: env.raw(),
            owner: std::thread::current().id(),
            queue,
            released: false,
        })))
    }

    pub(crate) fn get<'env>(&self, env: &'env Env) -> Result<Unknown<'env>> {
        if env.raw() != self.0.env || std::thread::current().id() != self.0.owner {
            return Err(Error::from_reason(
                "JavaScript reference accessed from a different N-API environment or thread",
            ));
        }
        if !*lock(&self.0.queue.alive) {
            return Err(Error::from_reason(
                "JavaScript reference environment is shutting down",
            ));
        }
        let mut result = std::ptr::null_mut();
        check_status!(unsafe {
            sys::napi_get_reference_value(env.raw(), self.0.inner, &mut result)
        })?;
        // Keep the handle-scope lifetime visible; never widen a local
        // napi_value into a process-lifetime Rust value.
        unsafe { Unknown::from_napi_value(env.raw(), result) }
    }

    /// Explicit release on the JS thread when this is the sole owner.
    pub(crate) fn unref(self, env: &Env) -> Result<()> {
        if env.raw() != self.0.env || std::thread::current().id() != self.0.owner {
            return Err(Error::from_reason(
                "JavaScript reference released from a different N-API environment or thread",
            ));
        }
        let Ok(inner) = Arc::try_unwrap(self.0) else {
            return Ok(());
        };
        if !*lock(&inner.queue.alive) {
            std::mem::forget(inner);
            return Ok(());
        }
        // Suppress JsRefInner::drop before the first N-API release attempt.
        // If either N-API operation fails, running Drop here would retry the
        // same release and could unref/delete an already-released napi_ref.
        let inner = std::mem::ManuallyDrop::new(inner);
        let mut count = 0;
        check_status!(unsafe { sys::napi_reference_unref(env.raw(), inner.inner, &mut count) })?;
        if count == 0 {
            check_status!(unsafe { sys::napi_delete_reference(env.raw(), inner.inner) })?;
        }
        // Release the Rust-side queue Arc without running the N-API Drop
        // path a second time. On either N-API error above, ManuallyDrop
        // intentionally leaks the wrapper rather than risking double-unref.
        let mut inner = std::mem::ManuallyDrop::into_inner(inner);
        inner.released = true;
        drop(inner);
        Ok(())
    }
}

impl Drop for JsRefInner {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        if std::thread::current().id() == self.owner {
            // `env_cleanup` also runs on the JS thread, so checking `alive`
            // and releasing the lock before calling into N-API is race-free
            // and avoids holding the mutex across N-API calls.
            if !*lock(&self.queue.alive) {
                return;
            }
            let mut count = 0;
            unsafe {
                sys::napi_reference_unref(self.env, self.inner, &mut count);
                if count == 0 {
                    sys::napi_delete_reference(self.env, self.inner);
                }
            }
            return;
        }
        // Off-thread: hold `alive` across the nonblocking TSFN call so
        // `env_cleanup` cannot release the TSFN concurrently.
        let alive = lock(&self.queue.alive);
        if *alive {
            let status = unsafe {
                sys::napi_call_threadsafe_function(
                    self.queue.tsfn as sys::napi_threadsafe_function,
                    self.inner as *mut c_void,
                    sys::ThreadsafeFunctionCallMode::nonblocking,
                )
            };
            if status == sys::Status::napi_ok {
                return;
            }
        }
        // Teardown path only: see module docs.
    }
}
