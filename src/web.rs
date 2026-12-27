//! Web facades (`Request`, `Response`, `File`, `Blob`, `Headers`, `fetch`)
//! defined in Rust, replacing the former `request.ts` / `response.ts` /
//! `fs/file.ts` TypeScript subclasses.
//!
//! Subclassing a JS built-in from N-API is composition, not a macro class:
//! `env.get_global()` yields the real `Request` / `Response` / `File`
//! constructors, the subclass constructor is a Rust closure
//! (`create_function_from_closure`), inheritance is wired by calling
//! `Object.setPrototypeOf(subCtor, superCtor)` and
//! `Object.setPrototypeOf(subCtor.prototype, superCtor.prototype)`, and the
//! constructor body returns `Reflect.construct(superCtor, args, subCtor)`
//! (constructor return-override) so the built-in's internal slots initialize
//! with the subclass prototype in the chain. `instanceof` therefore holds
//! for both the subclass and the global class, and built-in methods
//! (`text()`, `headers`, …) work on Rust-constructed instances.
//!
//! The constructors are built once per environment by [`web`] (cached in
//! instance data) and re-exported at the package top level by `main.ts`;
//! the native buffered classes under `net.Request` etc. are unchanged.

use std::collections::HashMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use napi::bindgen_prelude::*;
use napi_derive::napi;

use crate::js_ref::JsRef;
use crate::net::LockRecover;
use crate::request::{RequestInit, execute_http_request_with_redirect};

type Js = Unknown<'static>;

/// Variadic JS argument list for `Function::call` / `apply`.
struct Args(Vec<Js>);

impl JsValuesTupleIntoVec for Args {
    fn into_vec(self, env: sys::napi_env) -> Result<Vec<sys::napi_value>> {
        self.0
            .into_iter()
            .map(|value| unsafe { Js::to_napi_value(env, value) })
            .collect()
    }
}

type FnRef = FunctionRef<Args, Js>;

fn own<'env>(value: Unknown<'env>) -> Js {
    // Same env, same handle scope as the caller; the 'static is a lie the
    // rest of this module contains by never storing these across calls
    // without a napi_ref (see JsRef / FnRef).
    unsafe { std::mem::transmute(value) }
}

fn undefined(env: &Env) -> Result<Js> {
    let raw = unsafe { <() as ToNapiValue>::to_napi_value(env.raw(), ())? };
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), raw)? }))
}

fn null(env: &Env) -> Result<Js> {
    let raw = unsafe { Option::<Js>::to_napi_value(env.raw(), None)? };
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), raw)? }))
}

fn js_string(env: &Env, text: &str) -> Result<Js> {
    let raw = unsafe { ToNapiValue::to_napi_value(env.raw(), text.to_owned())? };
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), raw)? }))
}

fn js_bool(env: &Env, value: bool) -> Result<Js> {
    let raw = unsafe { ToNapiValue::to_napi_value(env.raw(), value)? };
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), raw)? }))
}

fn is_nullish(value: &Js) -> bool {
    matches!(
        value.get_type().ok(),
        Some(ValueType::Undefined | ValueType::Null) | None
    )
}

fn as_object<'env>(env: &'env Env, value: Js) -> Result<Object<'env>> {
    Ok(unsafe { Object::from_napi_value(env.raw(), value.raw())? })
}

fn global(env: &Env, name: &str) -> Result<Js> {
    Ok(own(env
        .get_global()?
        .get_named_property::<Unknown>(name)?))
}

fn get(env: &Env, object: Js, name: &str) -> Result<Js> {
    let name = CString::new(name).map_err(|error| Error::from_reason(error.to_string()))?;
    let mut value = std::ptr::null_mut();
    check_status!(unsafe {
        sys::napi_get_named_property(env.raw(), object.raw(), name.as_ptr(), &mut value)
    })?;
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), value)? }))
}

fn get_string(env: &Env, object: Js, name: &str) -> Result<String> {
    let value = get(env, object, name)?;
    unsafe { String::from_napi_value(env.raw(), value.raw()) }
}

fn get_bool(env: &Env, object: Js, name: &str) -> bool {
    get(env, object, name)
        .and_then(|value| unsafe { bool::from_napi_value(env.raw(), value.raw()) })
        .unwrap_or(false)
}

fn call(env: &Env, function: Js, this: Js, args: Vec<Js>) -> Result<Js> {
    // Use the raw N-API call boundary here. Function::apply ties the
    // Function handle's Rust lifetime to the environment borrow; our Js
    // handles are deliberately scope-local erased handles and must not make
    // a callback's FunctionCallContext appear to escape its invocation.
    let argv: Vec<sys::napi_value> = args.iter().map(|value| value.raw()).collect();
    let mut result = std::ptr::null_mut();
    check_status!(unsafe {
        sys::napi_call_function(
            env.raw(),
            this.raw(),
            function.raw(),
            argv.len(),
            argv.as_ptr(),
            &mut result,
        )
    })?;
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), result)? }))
}

fn call_method(env: &Env, object: Js, name: &str, args: Vec<Js>) -> Result<Js> {
    let function = get(env, object, name)?;
    call(env, function, object, args)
}

fn args_array(env: &Env, args: Vec<Js>) -> Result<Js> {
    let mut array = env.create_array(args.len() as u32)?;
    for (index, value) in args.into_iter().enumerate() {
        array.set_element(index as u32, value)?;
    }
    Ok(own(array.to_unknown()))
}

/// `Reflect.construct(ctor, args[, newTarget])`.
fn reflect_construct(env: &Env, ctor: Js, args: Vec<Js>, new_target: Option<Js>) -> Result<Js> {
    let reflect = global(env, "Reflect")?;
    let construct = get(env, reflect, "construct")?;
    let mut call_args = vec![ctor, args_array(env, args)?];
    if let Some(target) = new_target {
        call_args.push(target);
    }
    call(env, construct, reflect, call_args)
}

fn set_prototype_of(env: &Env, object: Js, prototype: Js) -> Result<()> {
    let object_ctor = global(env, "Object")?;
    let set = get(env, object_ctor, "setPrototypeOf")?;
    call(env, set, object_ctor, vec![object, prototype])?;
    Ok(())
}

fn define_property(env: &Env, object: Js, key: Js, descriptor: Js) -> Result<()> {
    let object_ctor = global(env, "Object")?;
    let define = get(env, object_ctor, "defineProperty")?;
    call(env, define, object_ctor, vec![object, key, descriptor])?;
    Ok(())
}

fn define_value(env: &Env, object: Js, name: &str, value: Js) -> Result<()> {
    let mut descriptor = Object::new(env)?;
    descriptor.set_named_property("value", value)?;
    descriptor.set_named_property("writable", true)?;
    descriptor.set_named_property("configurable", true)?;
    descriptor.set_named_property("enumerable", false)?;
    define_property(env, object, js_string(env, name)?, own(descriptor.to_unknown()))
}

fn define_getter<F>(env: &Env, object: Js, name: &str, getter: F) -> Result<()>
where
    F: 'static + for<'env> Fn(FunctionCallContext<'env>) -> Result<Js>,
{
    let function: Function<Args, Js> = env.create_function_from_closure(name, getter)?;
    let mut descriptor = Object::new(env)?;
    descriptor.set_named_property("get", function)?;
    descriptor.set_named_property("configurable", true)?;
    descriptor.set_named_property("enumerable", false)?;
    define_property(env, object, js_string(env, name)?, own(descriptor.to_unknown()))
}

fn define_method<F>(env: &Env, object: Js, name: &str, method: F) -> Result<()>
where
    F: 'static + for<'env> Fn(FunctionCallContext<'env>) -> Result<Js>,
{
    let function: Function<Args, Js> = env.create_function_from_closure(name, method)?;
    define_value(env, object, name, own(function.to_unknown()))
}

fn instanceof(env: &Env, value: Js, ctor: Js) -> bool {
    let mut result = false;
    let status = unsafe { sys::napi_instanceof(env.raw(), value.raw(), ctor.raw(), &mut result) };
    if status != sys::Status::napi_ok {
        clear_exception(env);
        return false;
    }
    result
}

fn clear_exception(env: &Env) {
    let mut exception = std::ptr::null_mut();
    unsafe {
        sys::napi_get_and_clear_last_exception(env.raw(), &mut exception);
    }
}

/// Take the pending JS exception, if any, as a value.
fn take_exception(env: &Env) -> Option<Js> {
    let mut exception = std::ptr::null_mut();
    let status = unsafe { sys::napi_get_and_clear_last_exception(env.raw(), &mut exception) };
    if status != sys::Status::napi_ok || exception.is_null() {
        return None;
    }
    unsafe { Unknown::from_napi_value(env.raw(), exception) }
        .ok()
        .map(own)
}

fn copy_bytes(env: &Env, value: Js) -> Result<Vec<u8>> {
    let raw = value.raw();
    if let Ok(buffer) = unsafe { ArrayBuffer::from_napi_value(env.raw(), raw) } {
        let bytes: &[u8] = buffer.as_ref();
        return Ok(bytes.to_vec());
    }
    clear_exception(env);
    if let Ok(buffer) = unsafe { Buffer::from_napi_value(env.raw(), raw) } {
        let bytes: &[u8] = buffer.as_ref();
        return Ok(bytes.to_vec());
    }
    clear_exception(env);
    let object = as_object(env, value)?;
    let buffer_value: Unknown = object.get_named_property("buffer")?;
    let buffer: ArrayBuffer =
        unsafe { ArrayBuffer::from_napi_value(env.raw(), buffer_value.raw()) }?;
    let offset = object.get_named_property::<u32>("byteOffset").unwrap_or(0) as usize;
    let length = object.get_named_property::<u32>("byteLength").unwrap_or(0) as usize;
    let bytes: &[u8] = buffer.as_ref();
    let end = offset.saturating_add(length).min(bytes.len());
    let start = offset.min(end);
    Ok(bytes[start..end].to_vec())
}

/// Constructors shared between the subclass closures (filled in as each is
/// built; a constructor needs its own reference as `newTarget`).
struct Shared {
    request: StdMutex<Option<Arc<FnRef>>>,
    response: StdMutex<Option<Arc<FnRef>>>,
    file: StdMutex<Option<Arc<FnRef>>>,
    fetch: StdMutex<Option<Arc<FnRef>>>,
    /// Brand/state key for web `File` instances: `{ path, type }`.
    file_state: JsRef,
}

impl Shared {
    fn ctor(slot: &StdMutex<Option<Arc<FnRef>>>, env: &Env) -> Result<Js> {
        let reference = slot
            .lock_recover()
            .clone()
            .ok_or_else(|| Error::from_reason("web constructor not initialized"))?;
        Ok(own(reference.borrow_back(env)?.to_unknown()))
    }

    fn request_ctor(&self, env: &Env) -> Result<Js> {
        Self::ctor(&self.request, env)
    }

    fn response_ctor(&self, env: &Env) -> Result<Js> {
        Self::ctor(&self.response, env)
    }

    fn file_ctor(&self, env: &Env) -> Result<Js> {
        Self::ctor(&self.file, env)
    }
}

/// Build a subclass constructor over the global `super_name` constructor:
/// Rust closure constructor + `Object.setPrototypeOf` on both the
/// constructor (statics) and its prototype (instance methods).
fn make_subclass<F>(
    env: &Env,
    name: &str,
    super_name: &str,
    length: u32,
    slot: &StdMutex<Option<Arc<FnRef>>>,
    constructor: F,
) -> Result<Js>
where
    F: 'static + for<'env> Fn(FunctionCallContext<'env>) -> Result<Js>,
{
    let super_ctor = global(env, super_name)?;
    let ctor: Function<Args, Js> = env.create_function_from_closure(name, constructor)?;
    let ctor_js = own(ctor.to_unknown());
    *slot.lock_recover() = Some(Arc::new(ctor.create_ref()?));
    set_prototype_of(env, ctor_js, super_ctor)?;
    let prototype = get(env, ctor_js, "prototype")?;
    let super_prototype = get(env, super_ctor, "prototype")?;
    set_prototype_of(env, prototype, super_prototype)?;
    // Class constructors report their declared arity; closure arity is 0.
    let mut descriptor = Object::new(env)?;
    descriptor.set_named_property("value", length)?;
    descriptor.set_named_property("configurable", true)?;
    define_property(env, ctor_js, js_string(env, "length")?, own(descriptor.to_unknown()))?;
    Ok(ctor_js)
}

fn prototype_of(env: &Env, ctor: Js) -> Result<Js> {
    get(env, ctor, "prototype")
}

fn build_request(env: &Env, shared: &Arc<Shared>) -> Result<Js> {
    let ctor_shared = shared.clone();
    let ctor = make_subclass(env, "Request", "Request", 1, &shared.request, move |ctx: FunctionCallContext<'_>| {
        let args = ctx.arguments::<Js>()?;
        let super_ctor = global(ctx.env, "Request")?;
        let new_target = ctor_shared.request_ctor(ctx.env)?;
        reflect_construct(ctx.env, super_ctor, args, Some(new_target))
    })?;
    let prototype = prototype_of(env, ctor)?;

    let start_shared = shared.clone();
    define_method(env, prototype, "start", move |ctx: FunctionCallContext<'_>| {
        let this: Js = ctx.this()?;
        web_fetch(ctx.env, &start_shared, vec![this])
    })?;

    let clone_shared = shared.clone();
    define_method(env, prototype, "clone", move |ctx: FunctionCallContext<'_>| {
        let this: Js = ctx.this()?;
        // super.clone(): the global prototype method, so bodyUsed and
        // one-shot semantics are the runtime's.
        let super_ctor = global(ctx.env, "Request")?;
        let super_prototype = prototype_of(ctx.env, super_ctor)?;
        let clone = get(ctx.env, super_prototype, "clone")?;
        let cloned = call(ctx.env, clone, this, Vec::new())?;
        let ctor = clone_shared.request_ctor(ctx.env)?;
        reflect_construct(ctx.env, ctor, vec![cloned], None)
    })?;
    Ok(ctor)
}

fn file_state(env: &Env, shared: &Shared, value: Js) -> Option<(String, String)> {
    if is_nullish(&value) || value.get_type().ok() != Some(ValueType::Object) {
        return None;
    }
    let object = as_object(env, value).ok()?;
    let symbol = shared.file_state.get(env).ok()?;
    let state: Unknown = object.get_property(symbol).ok()?;
    if is_nullish(&own(state)) {
        return None;
    }
    let state = own(state);
    Some((
        get_string(env, state, "path").ok()?,
        get_string(env, state, "type").ok()?,
    ))
}

fn build_response(env: &Env, shared: &Arc<Shared>) -> Result<Js> {
    let ctor_shared = shared.clone();
    let ctor = make_subclass(
        env,
        "Response",
        "Response",
        0,
        &shared.response,
        move |ctx: FunctionCallContext<'_>| {
            let mut args = ctx.arguments::<Js>()?;
            // A File body streams from disk instead of buffering. The web
            // File is not a #[napi] class, so it is recognized by its
            // Symbol brand; a native `net.File` is recognized with napi-rs
            // `instance_of` (JavaScriptClassExt).
            if let Some(body) = args.first().copied()
                && (file_state(ctx.env, &ctor_shared, body).is_some()
                    || crate::fs::File::instance_of(ctx.env, &body).unwrap_or(false))
            {
                args[0] = call_method(ctx.env, body, "stream", Vec::new())?;
            }
            let super_ctor = global(ctx.env, "Response")?;
            let new_target = ctor_shared.response_ctor(ctx.env)?;
            reflect_construct(ctx.env, super_ctor, args, Some(new_target))
        },
    )?;

    // Static redirect with the facade's validation; `json` / `error` are
    // inherited from the global constructor via the prototype chain.
    define_method(env, ctor, "redirect", move |ctx: FunctionCallContext<'_>| {
        let url: Js = ctx.get(0)?;
        let status: f64 = if ctx.length() > 1 {
            ctx.get::<f64>(1).unwrap_or(302.0)
        } else {
            302.0
        };
        if ![301.0, 302.0, 303.0, 307.0, 308.0].contains(&status) {
            ctx.env.throw_range_error("invalid redirect status", None)?;
            return Err(Error::new(
                Status::PendingException,
                "invalid redirect status",
            ));
        }
        // Validate as a URL (relative allowed), as the TS facade did.
        let url_ctor = global(ctx.env, "URL")?;
        reflect_construct(
            ctx.env,
            url_ctor,
            vec![url, js_string(ctx.env, "http://localhost")?],
            None,
        )?;
        let super_ctor = global(ctx.env, "Response")?;
        let mut init = Object::new(ctx.env)?;
        init.set_named_property("status", status as u16)?;
        let mut headers = Object::new(ctx.env)?;
        headers.set_named_property("location", url)?;
        init.set_named_property("headers", headers)?;
        reflect_construct(
            ctx.env,
            super_ctor,
            vec![null(ctx.env)?, own(init.to_unknown())],
            None,
        )
    })?;
    Ok(ctor)
}

fn native_file(path: &str, mime_type: &str) -> Result<crate::fs::File> {
    crate::fs::File::new(
        Either::A(path.to_owned()),
        Some(RequestInit {
            r#type: Some(mime_type.to_owned()),
            ..Default::default()
        }),
    )
}

fn this_file_state(ctx: &FunctionCallContext<'_>, shared: &Shared) -> Result<(Js, String, String)> {
    let this: Js = ctx.this()?;
    let Some((path, mime_type)) = file_state(ctx.env, shared, this) else {
        // Built-ins throw TypeError for incompatible receivers.
        ctx.env.throw_type_error(
            "File method called on an incompatible receiver",
            None::<&str>,
        )?;
        return Err(Error::new(Status::PendingException, "TypeError"));
    };
    Ok((this, path, mime_type))
}

fn build_file(env: &Env, shared: &Arc<Shared>) -> Result<Js> {
    let ctor_shared = shared.clone();
    let ctor = make_subclass(env, "File", "File", 2, &shared.file, move |ctx: FunctionCallContext<'_>| {
        let owned_env = Env::from_raw(ctx.env.raw());
            let env: &Env = &owned_env;
        let input: Js = ctx.get(0)?;
        let options: Js = if ctx.length() > 1 {
            ctx.get(1)?
        } else {
            undefined(env)?
        };

        // Path: URL object or `file:` string converts via the URL parser;
        // any other string is a literal path (the TS facade's behavior).
        let url_ctor = global(env, "URL")?;
        let path: PathBuf = if instanceof(env, input, url_ctor) {
            let href = get_string(env, input, "href")?;
            url::Url::parse(&href)
                .map_err(|error| Error::from_reason(error.to_string()))?
                .to_file_path()
                .map_err(|_| Error::new(Status::InvalidArg, "The URL must be of scheme file"))?
        } else {
            let text: String = ctx.get(0)?;
            if text.starts_with("file:") {
                url::Url::parse(&text)
                    .map_err(|error| Error::from_reason(error.to_string()))?
                    .to_file_path()
                    .map_err(|_| Error::from_reason("invalid file URL"))?
            } else {
                PathBuf::from(text)
            }
        };

        // MIME type: options.type, else Content-Type header, else default;
        // normalized through the runtime Blob constructor.
        let mut mime_type = "text/plain;charset=utf-8".to_owned();
        if !is_nullish(&options) {
            let headers = get(env, options, "headers")?;
            if !is_nullish(&headers) {
                let headers_ctor = global(env, "Headers")?;
                let headers = reflect_construct(env, headers_ctor, vec![headers], None)?;
                let content_type =
                    call_method(env, headers, "get", vec![js_string(env, "content-type")?])?;
                if !is_nullish(&content_type)
                    && let Ok(text) =
                        unsafe { String::from_napi_value(env.raw(), content_type.raw()) }
                {
                    mime_type = text;
                }
            }
            let type_option = get(env, options, "type")?;
            if !is_nullish(&type_option)
                && let Ok(text) = unsafe { String::from_napi_value(env.raw(), type_option.raw()) }
            {
                mime_type = text;
            }
        }
        let blob_ctor = global(env, "Blob")?;
        let mut bag = Object::new(env)?;
        bag.set_named_property("type", mime_type)?;
        let empty = args_array(env, Vec::new())?;
        let blob = reflect_construct(env, blob_ctor, vec![empty, own(bag.to_unknown())], None)?;
        let mime_type = get_string(env, blob, "type")?;

        let super_ctor = global(env, "File")?;
        let new_target = ctor_shared.file_ctor(env)?;
        let instance = reflect_construct(
            env,
            super_ctor,
            vec![args_array(env, Vec::new())?, js_string(env, "")?],
            Some(new_target),
        )?;
        let mut state = Object::new(env)?;
        state.set_named_property("path", path.to_string_lossy().into_owned())?;
        state.set_named_property("type", mime_type)?;
        let mut descriptor = Object::new(env)?;
        descriptor.set_named_property("value", state)?;
        descriptor.set_named_property("configurable", true)?;
        let symbol = own(ctor_shared.file_state.get(env)?);
        define_property(env, instance, symbol, own(descriptor.to_unknown()))?;
        Ok(instance)
    })?;
    let prototype = prototype_of(env, ctor)?;

    // Lazy disk getters shadowing the global File/Blob prototype getters.
    let getter_shared = shared.clone();
    define_getter(env, prototype, "name", move |ctx: FunctionCallContext<'_>| {
        let (_, path, _) = this_file_state(&ctx, &getter_shared)?;
        let name = Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        js_string(ctx.env, &name)
    })?;
    let getter_shared = shared.clone();
    define_getter(env, prototype, "size", move |ctx: FunctionCallContext<'_>| {
        let (_, path, _) = this_file_state(&ctx, &getter_shared)?;
        let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        let raw = unsafe { ToNapiValue::to_napi_value(ctx.env.raw(), size as f64)? };
        Ok(own(unsafe {
            Unknown::from_napi_value(ctx.env.raw(), raw)?
        }))
    })?;
    let getter_shared = shared.clone();
    define_getter(env, prototype, "type", move |ctx: FunctionCallContext<'_>| {
        let (_, _, mime_type) = this_file_state(&ctx, &getter_shared)?;
        js_string(ctx.env, &mime_type)
    })?;
    let getter_shared = shared.clone();
    define_getter(env, prototype, "lastModified", move |ctx: FunctionCallContext<'_>| {
        let (_, path, _) = this_file_state(&ctx, &getter_shared)?;
        let millis = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as f64)
            .unwrap_or(0.0);
        let raw = unsafe { ToNapiValue::to_napi_value(ctx.env.raw(), millis)? };
        Ok(own(unsafe {
            Unknown::from_napi_value(ctx.env.raw(), raw)?
        }))
    })?;
    define_getter(env, prototype, "webkitRelativePath", move |ctx: FunctionCallContext<'_>| {
        js_string(ctx.env, "")
    })?;

    for name in ["exists", "exist"] {
        let method_shared = shared.clone();
        define_method(env, prototype, name, move |ctx: FunctionCallContext<'_>| {
            let (_, path, mime_type) = this_file_state(&ctx, &method_shared)?;
            let file = native_file(&path, &mime_type)?;
            let promise = ctx.env.spawn_future(async move { file.exists().await })?;
            Ok(own(promise.to_unknown()))
        })?;
    }

    let method_shared = shared.clone();
    define_method(env, prototype, "write", move |ctx: FunctionCallContext<'_>| {
        let (_, path, mime_type) = this_file_state(&ctx, &method_shared)?;
        let data: Js = ctx.get(0)?;
        let bytes = if data.get_type().ok() == Some(ValueType::String) {
            ctx.get::<String>(0)?.into_bytes()
        } else {
            copy_bytes(ctx.env, data)?
        };
        let file = native_file(&path, &mime_type)?;
        let promise = ctx
            .env
            .spawn_future(async move { file.write(Either::B(Buffer::from(bytes))).await })?;
        Ok(own(promise.to_unknown()))
    })?;

    let method_shared = shared.clone();
    define_method(env, prototype, "delete", move |ctx: FunctionCallContext<'_>| {
        let (_, path, mime_type) = this_file_state(&ctx, &method_shared)?;
        let recursive = if ctx.length() > 0 {
            let options: Js = ctx.get(0)?;
            !is_nullish(&options) && get_bool(ctx.env, options, "recursive")
        } else {
            false
        };
        let file = native_file(&path, &mime_type)?;
        file.delete(Some(crate::fs::DeleteOptions {
            recursive: Some(recursive),
        }))?;
        undefined(ctx.env)
    })?;

    let method_shared = shared.clone();
    define_method(env, prototype, "bytes", move |ctx: FunctionCallContext<'_>| {
        let (_, path, mime_type) = this_file_state(&ctx, &method_shared)?;
        let file = native_file(&path, &mime_type)?;
        let promise = ctx.env.spawn_future_with_callback(
            async move { file.bytes().await },
            |env, buffer| {
                // `new Uint8Array(buffer)` copies, matching the TS facade.
                let ctor = global(env, "Uint8Array")?;
                let bytes = own(unsafe {
                    Unknown::from_napi_value(env.raw(), Buffer::to_napi_value(env.raw(), buffer)?)?
                });
                reflect_construct(env, ctor, vec![bytes], None)
            },
        )?;
        Ok(own(promise.to_unknown()))
    })?;

    let method_shared = shared.clone();
    define_method(env, prototype, "arrayBuffer", move |ctx: FunctionCallContext<'_>| {
        let (this, _, _) = this_file_state(&ctx, &method_shared)?;
        let bytes_promise = call_method(ctx.env, this, "bytes", Vec::new())?;
        let then: Function<Args, Js> =
            ctx.env
                .create_function_from_closure("arrayBuffer", move |ctx: FunctionCallContext<'_>| {
                    let bytes: Js = ctx.get(0)?;
                    get(ctx.env, bytes, "buffer")
                })?;
        call_method(ctx.env, bytes_promise, "then", vec![own(then.to_unknown())])
    })?;

    let method_shared = shared.clone();
    define_method(env, prototype, "text", move |ctx: FunctionCallContext<'_>| {
        let (_, path, mime_type) = this_file_state(&ctx, &method_shared)?;
        let file = native_file(&path, &mime_type)?;
        let promise = ctx.env.spawn_future(async move { file.text().await })?;
        Ok(own(promise.to_unknown()))
    })?;

    let method_shared = shared.clone();
    define_method(env, prototype, "json", move |ctx: FunctionCallContext<'_>| {
        let (_, path, mime_type) = this_file_state(&ctx, &method_shared)?;
        let file = native_file(&path, &mime_type)?;
        let promise = ctx
            .env
            .spawn_future(async move { file.parse_json().await })?;
        Ok(own(promise.to_unknown()))
    })?;

    let method_shared = shared.clone();
    define_method(env, prototype, "stream", move |ctx: FunctionCallContext<'_>| {
        let (_, path, mime_type) = this_file_state(&ctx, &method_shared)?;
        let file = native_file(&path, &mime_type)?;
        let stream = file.stream(ctx.env)?;
        Ok(own(stream.to_unknown()))
    })?;

    let method_shared = shared.clone();
    define_method(env, prototype, "slice", move |ctx: FunctionCallContext<'_>| {
        let (_, path, _) = this_file_state(&ctx, &method_shared)?;
        // A slice is a snapshot; opening the source File itself remains lazy.
        let bytes = std::fs::read(&path)
            .map_err(|error| Error::from_reason(format!("failed to read file: {error}")))?;
        let uint8_ctor = global(ctx.env, "Uint8Array")?;
        let buffer = own(unsafe {
            Unknown::from_napi_value(
                ctx.env.raw(),
                Buffer::to_napi_value(ctx.env.raw(), Buffer::from(bytes))?,
            )?
        });
        let view = reflect_construct(ctx.env, uint8_ctor, vec![buffer], None)?;
        let blob_ctor = global(ctx.env, "Blob")?;
        let blob = reflect_construct(
            ctx.env,
            blob_ctor,
            vec![args_array(ctx.env, vec![view])?],
            None,
        )?;
        let mut args = ctx.arguments::<Js>()?;
        while args.len() < 3 {
            args.push(undefined(ctx.env)?);
        }
        if is_nullish(&args[2]) {
            args[2] = js_string(ctx.env, "")?;
        }
        call_method(ctx.env, blob, "slice", args)
    })?;
    Ok(ctor)
}

/// Attach fetched-response metadata (`url`, `redirected`, `type`, and a
/// `clone` that preserves them), as the TS facade's `withMetadata` did.
fn with_metadata(
    env: &Env,
    shared: &Arc<Shared>,
    response: Js,
    url: String,
    redirected: bool,
) -> Result<Js> {
    let clone_shared = shared.clone();
    let clone_url = url.clone();
    let clone: Function<Args, Js> = env.create_function_from_closure("clone", move |ctx: FunctionCallContext<'_>| {
        let original: Js = ctx.this()?;
        let super_ctor = global(ctx.env, "Response")?;
        let super_prototype = prototype_of(ctx.env, super_ctor)?;
        let clone = get(ctx.env, super_prototype, "clone")?;
        let cloned = call(ctx.env, clone, original, Vec::new())?;
        with_metadata(
            ctx.env,
            &clone_shared,
            cloned,
            clone_url.clone(),
            redirected,
        )
    })?;
    let descriptors = [
        ("url", js_string(env, &url)?),
        ("redirected", js_bool(env, redirected)?),
        ("type", js_string(env, "basic")?),
        ("clone", own(clone.to_unknown())),
    ];
    for (name, value) in descriptors {
        let mut descriptor = Object::new(env)?;
        descriptor.set_named_property("value", value)?;
        define_property(env, response, js_string(env, name)?, own(descriptor.to_unknown()))?;
    }
    Ok(response)
}

fn promise_reject(env: &Env, reason: Js) -> Result<Js> {
    let promise_ctor = global(env, "Promise")?;
    call_method(env, promise_ctor, "reject", vec![reason])
}

fn promise_resolve(env: &Env, value: Js) -> Result<Js> {
    let promise_ctor = global(env, "Promise")?;
    call_method(env, promise_ctor, "resolve", vec![value])
}

/// Web `fetch(input, init)`: never throws synchronously — failures reject,
/// matching the async TS facade. The request body is buffered through the
/// runtime Request, the Web AbortSignal bridges to the native abort flag,
/// and transport is the same Rust HTTP executor as `net.fetch`.
fn web_fetch(env: &Env, shared: &Arc<Shared>, args: Vec<Js>) -> Result<Js> {
    match web_fetch_inner(env, shared, args) {
        Ok(promise) => Ok(promise),
        Err(error) => {
            let reason = match take_exception(env) {
                Some(exception) => exception,
                None => {
                    let ctor = global(env, "Error")?;
                    call(
                        env,
                        ctor,
                        undefined(env)?,
                        vec![js_string(env, &error.reason)?],
                    )?
                }
            };
            promise_reject(env, reason)
        }
    }
}

fn web_fetch_inner(env: &Env, shared: &Arc<Shared>, args: Vec<Js>) -> Result<Js> {
    let request_ctor = shared.request_ctor(env)?;
    // A native `net.Request` input (recognized with napi-rs `instance_of`)
    // is converted through its getters; its body is read below instead of
    // the web request's. An explicit init still overrides via the web
    // constructor.
    let mut native_body_promise: Option<Js> = None;
    let request = if let Some(input) = args.first().copied()
        && crate::request::Request::instance_of(env, &input).unwrap_or(false)
    {
        let mut init = Object::new(env)?;
        init.set_named_property("method", get_string(env, input, "method")?)?;
        init.set_named_property("headers", get(env, input, "headers")?)?;
        init.set_named_property("redirect", get_string(env, input, "redirect")?)?;
        let url = get_string(env, input, "url")?;
        let mut request = reflect_construct(
            env,
            request_ctor,
            vec![js_string(env, &url)?, own(init.to_unknown())],
            None,
        )?;
        let body = get(env, input, "body")?;
        if !is_nullish(&body) {
            native_body_promise = Some(call_method(env, input, "arrayBuffer", Vec::new())?);
        }
        if let Some(overrides) = args.get(1).copied()
            && !is_nullish(&overrides)
        {
            let init_body = get(env, overrides, "body")?;
            request = reflect_construct(env, request_ctor, vec![request, overrides], None)?;
            if !is_nullish(&init_body) {
                native_body_promise = None;
            }
        }
        request
    } else {
        reflect_construct(env, request_ctor, args, None)?
    };
    let signal = get(env, request, "signal")?;
    call_method(env, signal, "throwIfAborted", Vec::new())?;

    let flag = Arc::new(AtomicBool::new(get_bool(env, signal, "aborted")));
    let flag_listener_ref = if !flag.load(Ordering::SeqCst) {
        let abort_flag = flag.clone();
        let listener: Function<Args, Js> =
            env.create_function_from_closure("abort", move |ctx: FunctionCallContext<'_>| {
                abort_flag.store(true, Ordering::SeqCst);
                undefined(ctx.env)
            })?;
        let listener_js = own(listener.to_unknown());
        let mut options = Object::new(env)?;
        options.set_named_property("once", true)?;
        call_method(
            env,
            signal,
            "addEventListener",
            vec![
                js_string(env, "abort")?,
                listener_js,
                own(options.to_unknown()),
            ],
        )?;
        Some(JsRef::new(env, &listener_js.to_unknown())?)
    } else {
        None
    };

    let body = get(env, request, "body")?;
    let body_promise = if let Some(promise) = native_body_promise {
        promise
    } else if is_nullish(&body) {
        promise_resolve(env, undefined(env)?)?
    } else {
        call_method(env, request, "arrayBuffer", Vec::new())?
    };

    let request_ref = JsRef::new(env, &request.to_unknown())?;
    let signal_ref = JsRef::new(env, &signal.to_unknown())?;
    let then_shared = shared.clone();
    let on_body: Function<Args, Js> =
        env.create_function_from_closure("fetchBody", move |ctx: FunctionCallContext<'_>| {
            let owned_env = Env::from_raw(ctx.env.raw());
            let env: &Env = &owned_env;
            let signal = own(signal_ref.get(env)?);
            call_method(env, signal, "throwIfAborted", Vec::new())?;
            let request = own(request_ref.get(env)?);
            let method = get_string(env, request, "method")?;
            let url = get_string(env, request, "url")?;
            let redirect = get_string(env, request, "redirect")?;
            // Object.fromEntries(request.headers) in the TS facade: duplicate
            // names collapse, matching the native header map.
            let headers_object = get(env, request, "headers")?;
            let mut headers: HashMap<String, String> = HashMap::new();
            let collected = Arc::new(StdMutex::new(Vec::<(String, String)>::new()));
            let collect = collected.clone();
            let for_each: Function<Args, Js> =
                env.create_function_from_closure("forEach", move |ctx: FunctionCallContext<'_>| {
                    let value: String = ctx.get(0)?;
                    let key: String = ctx.get(1)?;
                    collect.lock_recover().push((key, value));
                    undefined(ctx.env)
                })?;
            call_method(
                env,
                headers_object,
                "forEach",
                vec![own(for_each.to_unknown())],
            )?;
            for (key, value) in collected.lock_recover().iter() {
                headers.insert(key.clone(), value.clone());
            }
            let body_arg: Js = ctx.get(0)?;
            let body = if is_nullish(&body_arg) {
                None
            } else {
                Some(copy_bytes(env, body_arg)?)
            };
            let header_list: Vec<(String, String)> = headers.into_iter().collect();
            let flag = flag.clone();
            let finish_shared = then_shared.clone();
            let finish_method = method.clone();
            let promise = env.spawn_future_with_callback(
                async move {
                    execute_http_request_with_redirect(
                        &method,
                        &url,
                        &header_list,
                        body.as_deref(),
                        &redirect,
                        Some(flag),
                    )
                    .await
                },
                move |env, native| {
                    let ctor = finish_shared.response_ctor(env)?;
                    let null_body =
                        finish_method == "HEAD" || matches!(native.status, 204 | 205 | 304);
                    let body = if null_body {
                        null(env)?
                    } else {
                        let bytes = native.body.clone().unwrap_or_default();
                        own(unsafe {
                            Unknown::from_napi_value(
                                env.raw(),
                                Buffer::to_napi_value(env.raw(), Buffer::from(bytes))?,
                            )?
                        })
                    };
                    let mut init = Object::new(env)?;
                    init.set_named_property("status", native.status)?;
                    init.set_named_property("statusText", native.status_text.clone())?;
                    let mut header_pairs = env.create_array(native.headers.len() as u32)?;
                    for (index, (key, value)) in native.headers.iter().enumerate() {
                        let mut pair = env.create_array(2)?;
                        pair.set_element(0, js_string(env, key)?)?;
                        pair.set_element(1, js_string(env, value)?)?;
                        header_pairs.set_element(index as u32, own(pair.to_unknown()))?;
                    }
                    init.set_named_property("headers", own(header_pairs.to_unknown()))?;
                    let response =
                        reflect_construct(env, ctor, vec![body, own(init.to_unknown())], None)?;
                    with_metadata(
                        env,
                        &finish_shared,
                        response,
                        native.url.clone(),
                        native.redirected,
                    )
                },
            )?;
            Ok(own(promise.to_unknown()))
        })?;
    let operation = call_method(env, body_promise, "then", vec![own(on_body.to_unknown())])?;

    // Outer promise rejects promptly on abort even while transport is in
    // flight, exactly as the TS facade raced the operation against the
    // signal.
    let operation_ref = JsRef::new(env, &operation.to_unknown())?;
    let outer_signal_ref = JsRef::new(env, &signal.to_unknown())?;
    let executor: Function<Args, Js> =
        env.create_function_from_closure("fetchExecutor", move |ctx: FunctionCallContext<'_>| {
            let owned_env = Env::from_raw(ctx.env.raw());
            let env: &Env = &owned_env;
            let resolve: Js = ctx.get(0)?;
            let reject: Js = ctx.get(1)?;
            let signal = own(outer_signal_ref.get(env)?);
            let operation = own(operation_ref.get(env)?);

            let abort_signal_ref = JsRef::new(env, &signal.to_unknown())?;
            let reject_ref = JsRef::new(env, &reject.to_unknown())?;
            let abort: Function<Args, Js> =
                env.create_function_from_closure("abort", move |ctx: FunctionCallContext<'_>| {
                    let owned_env = Env::from_raw(ctx.env.raw());
                    let env: &Env = &owned_env;
                    let signal = own(abort_signal_ref.get(env)?);
                    let reason = get(env, signal, "reason")?;
                    let reject = own(reject_ref.get(env)?);
                    call(env, reject, undefined(env)?, vec![reason])
                })?;
            let abort_js = own(abort.to_unknown());
            let mut options = Object::new(env)?;
            options.set_named_property("once", true)?;
            call_method(
                env,
                signal,
                "addEventListener",
                vec![
                    js_string(env, "abort")?,
                    abort_js,
                    own(options.to_unknown()),
                ],
            )?;

            let settled = call_method(env, operation, "then", vec![resolve, reject])?;
            let cleanup_signal_ref = JsRef::new(env, &signal.to_unknown())?;
            let abort_ref = JsRef::new(env, &abort_js.to_unknown())?;
            let flag_listener = flag_listener_ref.clone();
            let cleanup: Function<Args, Js> =
                env.create_function_from_closure("cleanup", move |ctx: FunctionCallContext<'_>| {
                    let owned_env = Env::from_raw(ctx.env.raw());
                    let env: &Env = &owned_env;
                    let signal = own(cleanup_signal_ref.get(env)?);
                    let abort = own(abort_ref.get(env)?);
                    call_method(
                        env,
                        signal,
                        "removeEventListener",
                        vec![js_string(env, "abort")?, abort],
                    )?;
                    if let Some(listener_ref) = &flag_listener {
                        let listener = own(listener_ref.get(env)?);
                        call_method(
                            env,
                            signal,
                            "removeEventListener",
                            vec![js_string(env, "abort")?, listener],
                        )?;
                    }
                    undefined(env)
                })?;
            call_method(env, settled, "finally", vec![own(cleanup.to_unknown())])?;

            if get_bool(env, signal, "aborted") {
                call(env, abort_js, undefined(env)?, Vec::new())?;
            }
            undefined(env)
        })?;
    let promise_ctor = global(env, "Promise")?;
    reflect_construct(env, promise_ctor, vec![own(executor.to_unknown())], None)
}

struct WebCache {
    reference: sys::napi_ref,
}

unsafe impl Send for WebCache {}

/// The Web facade constructors, built in Rust over the global built-ins.
/// Cached per environment so class identity is stable across calls.
#[napi(
    namespace = "net",
    ts_return_type = "{ Request: { new (input: string | URL | globalThis.Request, init?: globalThis.RequestInit): globalThis.Request & { start(): Promise<globalThis.Response>; clone(): globalThis.Request & { start(): Promise<globalThis.Response> } }; prototype: globalThis.Request }; Response: { new (body?: BodyInit | null, init?: globalThis.ResponseInit): globalThis.Response; error(): globalThis.Response; json(data: unknown, init?: globalThis.ResponseInit): globalThis.Response; redirect(url: string | URL, status?: number): globalThis.Response; prototype: globalThis.Response }; File: { new (urlOrPath: string | URL, options?: globalThis.RequestInit & { type?: string }): globalThis.File & { exists(): Promise<boolean>; exist(): Promise<boolean>; write(data: string | Uint8Array | ArrayBuffer): Promise<number>; delete(options?: { recursive?: boolean }): void; json(): Promise<unknown> }; prototype: globalThis.File }; Blob: typeof globalThis.Blob; Headers: typeof globalThis.Headers; fetch: (input: string | URL | globalThis.Request, init?: globalThis.RequestInit) => Promise<globalThis.Response> }"
)]
pub fn web<'env>(env: &'env Env) -> Result<Object<'env>> {
    if let Ok(Some(cache)) = env.get_instance_data::<WebCache>() {
        let mut result = std::ptr::null_mut();
        check_status!(unsafe {
            sys::napi_get_reference_value(env.raw(), cache.reference, &mut result)
        })?;
        return unsafe { Object::from_napi_value(env.raw(), result) };
    }

    let symbol = env.create_symbol(Some("alloy-net.file"))?;
    let shared = Arc::new(Shared {
        request: StdMutex::new(None),
        response: StdMutex::new(None),
        file: StdMutex::new(None),
        fetch: StdMutex::new(None),
        file_state: JsRef::new(env, &symbol.to_unknown())?,
    });

    let request = build_request(env, &shared)?;
    let response = build_response(env, &shared)?;
    let file = build_file(env, &shared)?;

    let fetch_shared = shared.clone();
    let fetch: Function<Args, Js> = env.create_function_from_closure("fetch", move |ctx: FunctionCallContext<'_>| {
        web_fetch(ctx.env, &fetch_shared, ctx.arguments::<Js>()?)
    })?;
    *shared.fetch.lock_recover() = Some(Arc::new(fetch.create_ref()?));

    let mut object = Object::new(env)?;
    object.set_named_property("Request", request)?;
    object.set_named_property("Response", response)?;
    object.set_named_property("File", file)?;
    object.set_named_property("Blob", global(env, "Blob")?)?;
    object.set_named_property("Headers", global(env, "Headers")?)?;
    object.set_named_property("fetch", fetch)?;

    let mut reference = std::ptr::null_mut();
    check_status!(unsafe {
        sys::napi_create_reference(env.raw(), object.raw(), 1, &mut reference)
    })?;
    env.set_instance_data(
        WebCache { reference },
        (),
        |ctx: FinalizeContext<WebCache, ()>| unsafe {
            sys::napi_delete_reference(ctx.env.raw(), ctx.value.reference);
        },
    )?;
    Ok(object)
}
