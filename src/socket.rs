//! NAPI bindings providing a Node.js `node:net` compatible API.
//!
//! Exposes `Socket`, `NetServer`, `connectSocket`. No `create*`
//! factories in the own API (constructor + verb); the Node-shaped
//! `createNetServer` lives only under the marked `compat` export
//! in main.ts.
//! Native TCP primitives. The public Node-compatible stream/event API is in main.ts.

use napi::bindgen_prelude::*;
use napi_derive::napi;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::block_list::BlockList;

/// A TCP socket wrapping independent read and write halves.
#[napi(namespace = "net")]
pub struct Socket {
    read_half: Arc<Mutex<Option<OwnedReadHalf>>>,
    write_half: Arc<Mutex<Option<OwnedWriteHalf>>>,
    local_address: Arc<std::sync::RwLock<Option<String>>>,
    local_port: Arc<AtomicU16>,
    remote_address: Arc<std::sync::RwLock<Option<String>>>,
    remote_port: Arc<AtomicU16>,
    destroyed: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    cancelled: tokio::sync::watch::Sender<bool>,
    block_list: Option<BlockList>,
}

#[napi(namespace = "net")]
impl Socket {
    #[napi(constructor)]
    pub fn with_options(options: Option<Object<'_>>) -> napi::Result<Self> {
        let mut socket = Self::new();
        // `new Socket({ blockList })`: read manually because a
        // `#[napi(object)]` field cannot hold a class.
        if let Some(options) = options
            && options.has_named_property("blockList")?
        {
            let value = options.get_named_property::<Unknown>("blockList")?;
            if value.get_type()? != ValueType::Undefined {
                // SAFETY: cast validates instance type; mismatch is Err.
                let block_list =
                    unsafe { value.cast::<ClassInstance<BlockList>>() }.map_err(|_| {
                        napi::Error::from_reason(
                            "ERR_INVALID_ARG_TYPE: options.blockList must be a BlockList",
                        )
                    })?;
                socket.block_list = Some((*block_list).clone());
            }
        }
        Ok(socket)
    }

    pub fn new() -> Self {
        Socket {
            read_half: Arc::new(Mutex::new(None)),
            write_half: Arc::new(Mutex::new(None)),
            local_address: Arc::new(std::sync::RwLock::new(None)),
            local_port: Arc::new(AtomicU16::new(0)),
            remote_address: Arc::new(std::sync::RwLock::new(None)),
            remote_port: Arc::new(AtomicU16::new(0)),
            destroyed: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            cancelled: tokio::sync::watch::channel(false).0,
            block_list: None,
        }
    }

    pub(crate) fn from_tcp_stream(stream: TcpStream) -> Self {
        let local = stream.local_addr().ok();
        let peer = stream.peer_addr().ok();
        let (rh, wh) = stream.into_split();
        Socket {
            read_half: Arc::new(Mutex::new(Some(rh))),
            write_half: Arc::new(Mutex::new(Some(wh))),
            local_address: Arc::new(std::sync::RwLock::new(local.map(|a| a.ip().to_string()))),
            local_port: Arc::new(AtomicU16::new(local.map(|a| a.port()).unwrap_or(0))),
            remote_address: Arc::new(std::sync::RwLock::new(peer.map(|a| a.ip().to_string()))),
            remote_port: Arc::new(AtomicU16::new(peer.map(|a| a.port()).unwrap_or(0))),
            destroyed: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            cancelled: tokio::sync::watch::channel(false).0,
            block_list: None,
        }
    }

    #[napi(getter)]
    pub fn destroyed(&self) -> bool {
        self.destroyed.load(Ordering::SeqCst)
    }

    #[napi(getter)]
    pub fn remote_address(&self) -> Option<String> {
        self.remote_address.read().ok()?.clone()
    }

    #[napi(getter)]
    pub fn remote_port(&self) -> Option<u16> {
        let p = self.remote_port.load(Ordering::SeqCst);
        if p == 0 { None } else { Some(p) }
    }

    #[napi(getter)]
    pub fn local_address(&self) -> Option<String> {
        self.local_address.read().ok()?.clone()
    }

    #[napi(getter)]
    pub fn local_port(&self) -> Option<u16> {
        let p = self.local_port.load(Ordering::SeqCst);
        if p == 0 { None } else { Some(p) }
    }

    /// Connect to a remote TCP server. Addresses on the socket's
    /// blockList (constructor option) are skipped; if every resolved
    /// address is blocked the connect is rejected.
    #[napi]
    pub async fn connect(&self, port: u16, host: Option<String>) -> napi::Result<()> {
        if self.destroyed.load(Ordering::SeqCst) {
            return Err(napi::Error::from_reason("socket is destroyed"));
        }
        let generation = self.generation.load(Ordering::SeqCst);
        let host = host.unwrap_or_else(|| "127.0.0.1".to_string());
        let mut cancelled = self.cancelled.subscribe();
        let addrs: Vec<std::net::SocketAddr> = tokio::select! {
            _ = cancelled.changed() => return Err(napi::Error::from_reason("socket is destroyed")),
            result = tokio::net::lookup_host((host.as_str(), port)) => result,
        }
        .map_err(|e| {
            napi::Error::new(napi::Status::GenericFailure, format!("connect failed: {e}"))
        })?
        .collect();
        let mut last_error = None;
        let mut stream = None;
        let mut blocked = false;
        for addr in addrs {
            if self
                .block_list
                .as_ref()
                .is_some_and(|list| list.check_ip(addr.ip()))
            {
                blocked = true;
                continue;
            }
            let mut cancelled = self.cancelled.subscribe();
            let outcome = tokio::select! {
                _ = cancelled.changed() => return Err(napi::Error::from_reason("socket is destroyed")),
                result = TcpStream::connect(addr) => result,
            };
            match outcome {
                Ok(connected) => {
                    stream = Some(connected);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let stream = match stream {
            Some(stream) => stream,
            None if blocked && last_error.is_none() => {
                return Err(napi::Error::from_reason(format!(
                    "connect to {host}:{port} blocked by blockList"
                )));
            }
            None => {
                return Err(napi::Error::new(
                    napi::Status::GenericFailure,
                    format!(
                        "connect failed: {}",
                        last_error
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| "no address resolved".to_string())
                    ),
                ));
            }
        };

        self.install_connected_stream(stream, generation).await
    }

    /// Write data to the socket without blocking read().
    #[napi]
    pub async fn write(&self, data: Either<String, Buffer>) -> napi::Result<u32> {
        if self.destroyed.load(Ordering::SeqCst) {
            return Err(napi::Error::new(
                napi::Status::GenericFailure,
                "socket is destroyed",
            ));
        }
        let bytes = match data {
            Either::A(s) => s.into_bytes(),
            Either::B(b) => b.to_vec(),
        };
        let mut lock = self.write_half.lock().await;
        let stream = lock.as_mut().ok_or_else(|| {
            napi::Error::new(napi::Status::GenericFailure, "socket not connected")
        })?;
        let mut cancelled = self.cancelled.subscribe();
        if *cancelled.borrow() {
            return Err(napi::Error::from_reason("socket is destroyed"));
        }
        tokio::select! {
            _ = cancelled.changed() => return Err(napi::Error::from_reason("socket is destroyed")),
            result = stream.write_all(&bytes) => result,
        }
        .map_err(|e| {
            napi::Error::new(napi::Status::GenericFailure, format!("write failed: {e}"))
        })?;
        Ok(bytes.len() as u32)
    }

    /// Read available data from the socket without blocking write().
    #[napi]
    pub async fn read(&self, size: Option<u32>) -> napi::Result<Option<Buffer>> {
        if self.destroyed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let sz = size.unwrap_or(65536) as usize;
        let mut buf = vec![0u8; sz];
        let mut lock = self.read_half.lock().await;
        if self.destroyed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let stream = lock.as_mut().ok_or_else(|| {
            napi::Error::new(napi::Status::GenericFailure, "socket not connected")
        })?;
        let mut cancelled = self.cancelled.subscribe();
        if *cancelled.borrow() {
            return Ok(None);
        }
        let n = tokio::select! {
            _ = cancelled.changed() => return Ok(None),
            result = stream.read(&mut buf) => result,
        }
        .map_err(|e| napi::Error::new(napi::Status::GenericFailure, format!("read failed: {e}")))?;
        if n == 0 {
            Ok(None)
        } else {
            buf.truncate(n);
            Ok(Some(buf.into()))
        }
    }

    /// Half-close the socket (or fully close if both ends end).
    #[napi]
    pub async fn end(&self, data: Option<Either<String, Buffer>>) -> napi::Result<()> {
        if let Some(d) = data {
            self.write(d).await?;
        }
        let mut lock = self.write_half.lock().await;
        if let Some(mut stream) = lock.take() {
            let _ = stream.shutdown().await;
        }
        Ok(())
    }

    /// Destroy the socket immediately and close the TCP connection.
    #[napi]
    pub async fn destroy(&self) -> napi::Result<()> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.destroyed.store(true, Ordering::SeqCst);
        self.cancelled.send_replace(true);
        *self.read_half.lock().await = None;
        if let Some(mut stream) = self.write_half.lock().await.take() {
            let _ = stream.shutdown().await;
        }
        Ok(())
    }
}

impl Socket {
    async fn install_connected_stream(
        &self,
        stream: TcpStream,
        generation: u64,
    ) -> napi::Result<()> {
        if self.destroyed.load(Ordering::SeqCst)
            || self.generation.load(Ordering::SeqCst) != generation
        {
            return Err(napi::Error::from_reason("socket is destroyed"));
        }
        let local = stream.local_addr().ok();
        let peer = stream.peer_addr().ok();
        let (rh, wh) = stream.into_split();
        let mut r_lock = self.read_half.lock().await;
        let mut w_lock = self.write_half.lock().await;
        // destroy() takes the same locks in the same order. Recheck while
        // both are held so a completed destroy cannot be undone by connect.
        if self.destroyed.load(Ordering::SeqCst)
            || self.generation.load(Ordering::SeqCst) != generation
        {
            return Err(napi::Error::from_reason("socket is destroyed"));
        }
        *r_lock = Some(rh);
        *w_lock = Some(wh);
        if let Some(local) = local {
            *self.local_address.write().unwrap() = Some(local.ip().to_string());
            self.local_port.store(local.port(), Ordering::SeqCst);
        }
        if let Some(peer) = peer {
            *self.remote_address.write().unwrap() = Some(peer.ip().to_string());
            self.remote_port.store(peer.port(), Ordering::SeqCst);
        }
        Ok(())
    }
}

impl Default for Socket {
    fn default() -> Self {
        Self::new()
    }
}

/// A TCP server wrapping `tokio::net::TcpListener`.
#[napi(namespace = "net")]
pub struct NetServer {
    accepting: tokio::sync::RwLock<()>,
    listener: Arc<Mutex<Option<Arc<TcpListener>>>>,
    listening: Arc<AtomicBool>,
    port: Arc<AtomicU16>,
    cancelled: tokio::sync::watch::Sender<bool>,
}

#[napi(namespace = "net")]
impl NetServer {
    #[napi(constructor)]
    pub fn new() -> Self {
        NetServer {
            accepting: tokio::sync::RwLock::new(()),
            listener: Arc::new(Mutex::new(None)),
            listening: Arc::new(AtomicBool::new(false)),
            port: Arc::new(AtomicU16::new(0)),
            cancelled: tokio::sync::watch::channel(false).0,
        }
    }

    #[napi(getter)]
    pub fn listening(&self) -> bool {
        self.listening.load(Ordering::SeqCst)
    }

    #[napi(getter)]
    pub fn port(&self) -> Option<u16> {
        let p = self.port.load(Ordering::SeqCst);
        if p == 0 { None } else { Some(p) }
    }

    /// Begin listening for connections.
    #[napi]
    pub async fn listen(&self, port: u16, host: Option<String>) -> napi::Result<u16> {
        if self.listening.load(Ordering::SeqCst) || self.listener.lock().await.is_some() {
            return Err(napi::Error::from_reason("server already listening"));
        }
        let host = host.unwrap_or_else(|| "127.0.0.1".to_string());
        let addr = format!("{}:{}", host, port);
        let listener = TcpListener::bind(&addr).await.map_err(|e| {
            napi::Error::new(napi::Status::GenericFailure, format!("listen failed: {e}"))
        })?;

        let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        let mut l = self.listener.lock().await;
        if l.is_some() {
            // Concurrent listen won; do not overwrite its port.
            return Err(napi::Error::from_reason("server already listening"));
        }
        *l = Some(Arc::new(listener));
        self.port.store(bound_port, Ordering::SeqCst);
        self.cancelled.send_replace(false);
        self.listening.store(true, Ordering::SeqCst);

        Ok(bound_port)
    }

    /// Accept the next incoming connection.
    #[napi]
    pub async fn accept(&self) -> napi::Result<Socket> {
        let _accepting = self.accepting.read().await;
        if !self.listening.load(Ordering::SeqCst) {
            return Err(napi::Error::new(
                napi::Status::GenericFailure,
                "server not listening",
            ));
        }
        let listener = self.listener.lock().await.clone().ok_or_else(|| {
            napi::Error::new(napi::Status::GenericFailure, "server not listening")
        })?;

        let mut cancelled = self.cancelled.subscribe();
        if *cancelled.borrow() {
            return Err(napi::Error::from_reason("server closed"));
        }
        let (stream, _peer) = tokio::select! {
            _ = cancelled.changed() => return Err(napi::Error::from_reason("server closed")),
            result = listener.accept() => result,
        }
        .map_err(|e| {
            napi::Error::new(napi::Status::GenericFailure, format!("accept failed: {e}"))
        })?;

        Ok(Socket::from_tcp_stream(stream))
    }

    /// Close the server and drop the listener socket immediately so port is released.
    #[napi]
    pub async fn close(&self) -> napi::Result<()> {
        self.listening.store(false, Ordering::SeqCst);
        self.port.store(0, Ordering::SeqCst);
        self.cancelled.send_replace(true);
        let _accepting = self.accepting.write().await;
        *self.listener.lock().await = None;
        Ok(())
    }
}

impl Default for NetServer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn destroy_after_successful_connect_prevents_half_installation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let stream = TcpStream::connect(address).await.unwrap();
        let _peer = accept_task.await.unwrap();

        let socket = Arc::new(Socket::new());
        let generation = socket.generation.load(Ordering::SeqCst);
        // Hold the second lock after install has acquired the first. This
        // pauses a successful connect between its state check and install.
        let write_guard = socket.write_half.lock().await;
        let install_socket = Arc::clone(&socket);
        let installer = tokio::spawn(async move {
            install_socket
                .install_connected_stream(stream, generation)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if socket.read_half.try_lock().is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("connect did not reach the held write lock");

        let destroy_socket = Arc::clone(&socket);
        let destroyer = tokio::spawn(async move { destroy_socket.destroy().await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !socket.destroyed.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("destroy did not mark the socket before waiting for its lock");

        drop(write_guard);
        let install_result = tokio::time::timeout(Duration::from_secs(2), installer)
            .await
            .expect("connect installation did not finish")
            .expect("connect installation task panicked");
        assert!(install_result.is_err());
        tokio::time::timeout(Duration::from_secs(2), destroyer)
            .await
            .expect("destroy did not finish")
            .expect("destroy task panicked")
            .expect("destroy failed");
        assert!(socket.destroyed());
        assert!(socket.read_half.lock().await.is_none());
        assert!(socket.write_half.lock().await.is_none());
    }
}

/// Helper function to connect to a TCP server.
#[napi(namespace = "net")]
pub async fn connect_socket(port: u16, host: Option<String>) -> napi::Result<Socket> {
    let sock = Socket::new();
    sock.connect(port, host).await?;
    Ok(sock)
}
