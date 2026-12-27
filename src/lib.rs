//! alloy-ts/net: platform-free [`net::Stack`] core with adapters.
//!
//! Native/Node builds get the NAPI surface, Axum adapter and Web
//! subclasses; wasm32 builds get the Cloudflare Worker adapter
//! ([`worker`]) over the same core. Target-gated modules keep the
//! core honest: `cargo check --target wasm32-unknown-unknown` proves
//! `net` + `router` carry no platform dependencies.

pub mod active_slot;
pub mod block_list;
pub mod body;
pub mod client;
pub mod context;
pub mod endo;
pub mod middleware;
pub mod net;
pub mod overlay;
pub mod router;
pub mod sse;

#[cfg(target_arch = "wasm32")]
pub mod worker;

#[cfg(not(target_arch = "wasm32"))]
pub mod fetch;
#[cfg(not(target_arch = "wasm32"))]
pub mod fs;
#[cfg(not(target_arch = "wasm32"))]
pub mod http;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod js_ref;
#[cfg(not(target_arch = "wasm32"))]
pub mod native;
#[cfg(not(target_arch = "wasm32"))]
pub mod request;
#[cfg(not(target_arch = "wasm32"))]
pub mod response;
#[cfg(not(target_arch = "wasm32"))]
pub mod serve_static;
#[cfg(not(target_arch = "wasm32"))]
pub mod server;
#[cfg(all(not(target_arch = "wasm32"), feature = "mcp"))]
pub mod server_mcp;
#[cfg(not(target_arch = "wasm32"))]
pub mod socket;
#[cfg(not(target_arch = "wasm32"))]
pub mod web;

pub use body::{Body, ByteStream, StreamError};
pub use context::Context;
pub use endo::Endo;

#[cfg(not(target_arch = "wasm32"))]
pub use fetch::*;
#[cfg(not(target_arch = "wasm32"))]
pub use fs::*;
#[cfg(not(target_arch = "wasm32"))]
pub use request::*;
#[cfg(not(target_arch = "wasm32"))]
pub use response::*;
#[cfg(not(target_arch = "wasm32"))]
pub use server::*;
#[cfg(not(target_arch = "wasm32"))]
pub use socket::*;
