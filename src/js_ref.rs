//! Shared `napi_ref` ownership with JS-thread cleanup routing.
//!
//! A `napi_ref` may only be touched on its env's JS thread. Dropping a
//! [`JsRef`] there unrefs inline; dropping it on any other thread posts
//! the reference to a per-env cleanup queue (a threadsafe function whose
//! call-js callback unrefs on the JS thread), so normal operation does
//! not leak. The queue is unref'd so it never keeps the event loop alive.
//!
//! Teardown caveat: an env cleanup hook marks the queue dead and releases
//! the threadsafe function. References dropped after that (or still queued
//! when the env dies) are leaked rather than touched — the env and its
//! references are being destroyed anyway, so touching them would be
//! use-after-free. That is the only leak path.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use napi::bindgen_prelude::*;

struct CleanupQueue {
    tsfn: usize,
    alive: AtomicBool,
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
    queue.alive.store(false, Ordering::SeqCst);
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
        alive: AtomicBool::new(true),
    });
    let hook_arg = Arc::into_raw(queue.clone()) as *mut c_void;
    let status = unsafe { sys::napi_add_env_cleanup_hook(env.raw(), Some(env_cleanup), hook_arg) };
    if status != sys::Status::napi_ok {
        // No hook: reclaim the leaked Arc; queue still works while env lives.
        drop(unsafe { Arc::from_raw(hook_arg as *const CleanupQueue) });
    }
    lock(registry()).insert(key, queue.clone());
    Ok(queue)
}

pub(crate) struct JsRef {
    inner: sys::napi_ref,
    env: sys::napi_env,
    owner: std::thread::ThreadId,
    queue: Arc<CleanupQueue>,
}

unsafe impl Send for JsRef {}
unsafe impl Sync for JsRef {}

impl JsRef {
    pub(crate) fn new(env: &Env, value: &Unknown) -> Result<Self> {
        let queue = queue_for(env)?;
        let mut reference = std::ptr::null_mut();
        check_status!(unsafe {
            sys::napi_create_reference(env.raw(), value.raw(), 1, &mut reference)
        })?;
        Ok(Self {
            inner: reference,
            env: env.raw(),
            owner: std::thread::current().id(),
            queue,
        })
    }

    pub(crate) fn get(&self, env: &Env) -> Result<Unknown<'static>> {
        let mut result = std::ptr::null_mut();
        check_status!(unsafe {
            sys::napi_get_reference_value(env.raw(), self.inner, &mut result)
        })?;
        // Handle-scope value; callers contain the 'static within the
        // current JS call, as before this module existed.
        Ok(unsafe { std::mem::transmute(Unknown::from_napi_value(env.raw(), result)?) })
    }

    /// Explicit release on the JS thread.
    pub(crate) fn unref(self, env: &Env) -> Result<()> {
        let mut count = 0;
        check_status!(unsafe { sys::napi_reference_unref(env.raw(), self.inner, &mut count) })?;
        if count == 0 {
            check_status!(unsafe { sys::napi_delete_reference(env.raw(), self.inner) })?;
        }
        std::mem::forget(self);
        Ok(())
    }
}

impl Clone for JsRef {
    fn clone(&self) -> Self {
        // napi_reference_ref is a JS-thread call; clones are made there
        // (constructor closures). Off-thread clone would be unsound, so
        // route the increment through the cleanup queue is not possible
        // synchronously — assert the invariant in debug builds.
        debug_assert_eq!(
            std::thread::current().id(),
            self.owner,
            "JsRef cloned off the JS thread"
        );
        let mut count = 0;
        unsafe {
            sys::napi_reference_ref(self.env, self.inner, &mut count);
        }
        Self {
            inner: self.inner,
            env: self.env,
            owner: self.owner,
            queue: self.queue.clone(),
        }
    }
}

impl Drop for JsRef {
    fn drop(&mut self) {
        if std::thread::current().id() == self.owner {
            let mut count = 0;
            unsafe {
                sys::napi_reference_unref(self.env, self.inner, &mut count);
                if count == 0 {
                    sys::napi_delete_reference(self.env, self.inner);
                }
            }
            return;
        }
        // Off-thread: post to the JS thread. If the env is already
        // tearing down, leak rather than touch a dying env.
        if self.queue.alive.load(Ordering::SeqCst) {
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
