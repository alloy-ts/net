//! Fail-closed placeholder for platforms without a handle-relative implementation.
use napi::bindgen_prelude::*;
use napi_derive::napi;

fn unsupported() -> napi::Error {
    napi::Error::from_reason("RootedFs is not supported on this platform; filesystem access is disabled")
}

#[napi(namespace = "net")]
pub struct RootedFs;

#[napi(namespace = "net")]
impl RootedFs {
    #[napi(constructor)]
    pub fn new(_root: String) -> napi::Result<Self> {
        Err(unsupported())
    }

    #[napi]
    pub async fn read(&self, _path: String) -> napi::Result<Buffer> {
        Err(unsupported())
    }

    #[napi]
    pub async fn write(&self, _path: String, _data: Either<String, Buffer>) -> napi::Result<u32> {
        Err(unsupported())
    }

    #[napi]
    pub async fn exists(&self, _path: String) -> napi::Result<bool> {
        Err(unsupported())
    }

    #[napi]
    pub async fn size(&self, _path: String) -> napi::Result<f64> {
        Err(unsupported())
    }

    #[napi]
    pub async fn delete(&self, _path: String) -> napi::Result<()> {
        Err(unsupported())
    }

    #[napi]
    pub fn stream<'env>(&self, _path: String, _env: &'env Env) -> napi::Result<ReadableStream<'env, Buffer>> {
        Err(unsupported())
    }
}
