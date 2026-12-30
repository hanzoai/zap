//! The network plumbing for ZAP RPC: it carries [`crate::rpc`]
//! Call/Response envelopes over a real connection and correlates each
//! answer to its call by PromiseID.
//!
//! This is the Rust half of `github.com/zap-proto/go/transport` — the
//! same frames, in the same order, with the same rules — so a Rust
//! client talks to a Go server and vice versa. `tests/interop.rs`
//! proves it against a live Go peer.
//!
//! Framing is length-prefixed and direction-tagged, so one connection
//! is fully SYMMETRIC — either end may call and serve:
//!
//! ```text
//! [ u32 LE len ][ 1 byte dir ][ rpc envelope bytes ]   len = 1 + envelope
//! ```
//!
//! Correlation lives in the envelope itself (`Call.promise_id` /
//! `Response.promise_id`), so the transport adds no correlation header
//! of its own — it reads the PromiseID out of the bytes it is already
//! shipping.
//!
//! ## The address IS the plumbing
//!
//! There is ONE verb in each direction — [`Conn::connect`] and
//! [`Server::listen`] — and the address shape selects the socket, the
//! way `net.Listen(network, addr)` does with the network as a value:
//!
//! ```text
//! "127.0.0.1:9999"          -> TCP
//! "/run/hanzo/app.sock"     -> Unix domain socket
//! ```
//!
//! ## Confidentiality
//!
//! These frames are PLAINTEXT. A Unix socket is confined to the host
//! and its permissions, which is why LOCAL ZAP is correct today. A TCP
//! peer is NOT protected: do not point this at a remote host until the
//! session-crypto work lands. The Go plane already has its half
//! (`transport.DialTLS` pins the X25519MLKEM768 hybrid and refuses a
//! classical-only peer); Rust has no TLS sibling yet. See `README.md`
//! § Session crypto.

use crate::codec::Message;
use crate::frame::Error;
use crate::rpc::{self, Dispatch, Response, Session, NO_TARGET, REQ_PREFIX_LEN};
use crate::ws::{self, tokio_ws, WsEvent};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
#[cfg(unix)]
use tokio::net::{unix, UnixListener, UnixStream};
use tokio::net::{tcp, TcpListener, TcpStream};
use tokio::sync::oneshot;

/// A request carries a Call envelope and expects a correlated answer.
const DIR_REQUEST: u8 = 1;
/// A response answers a prior request's PromiseID.
const DIR_RESPONSE: u8 = 2;

/// Bounds one frame so a hostile or corrupt length prefix cannot drive
/// an unbounded allocation. Matches the Go transport.
pub const MAX_FRAME: usize = 64 << 20;

/// Bounds the inbound requests dispatched concurrently on one
/// connection. At the cap the read loop stops reading — socket
/// backpressure — instead of spawning unbounded tasks.
pub const MAX_IN_FLIGHT: usize = 256;

/// The canonical ZAP port. Like 80 means HTTP, 9999 means ZAP.
pub const DEFAULT_PORT: u16 = 9999;

/// Maximum frame payload size coalesced into the reusable write buffer
/// before falling back to zero-copy vectored `writev`.
const COALESCE_LIMIT: usize = 8 * 1024;

/// Internal read buffer size per connection for draining pipelined frames.
const READ_BUF_CAP: usize = 64 * 1024;

/// Fast non-cryptographic hasher for locally-allocated monotonic `u32`
/// PromiseIDs in [`Conn::pending`].
#[derive(Default)]
struct U32Hasher(u64);

impl Hasher for U32Hasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self
                .0
                .wrapping_mul(0x517cc1b727220a95)
                .wrapping_add(b as u64);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (i as u64).wrapping_mul(0x517cc1b727220a95);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type PendingMap = HashMap<u32, oneshot::Sender<Response>, BuildHasherDefault<U32Hasher>>;

/// Concrete lock-free stream enum: avoids `tokio::io::split`'s shared
/// `BiLock` contention between concurrent reads and writes and avoids
/// virtual dispatch on every syscall.
enum TransportStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

enum TransportRead {
    Tcp(tcp::OwnedReadHalf),
    #[cfg(unix)]
    Unix(unix::OwnedReadHalf),
    #[cfg(feature = "tls")]
    Tls(tokio::io::ReadHalf<tokio_rustls::client::TlsStream<TcpStream>>),
}

enum TransportWrite {
    Tcp(tcp::OwnedWriteHalf),
    #[cfg(unix)]
    Unix(unix::OwnedWriteHalf),
    #[cfg(feature = "tls")]
    Tls(tokio::io::WriteHalf<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl TransportStream {
    fn into_split(self) -> (TransportRead, TransportWrite) {
        match self {
            TransportStream::Tcp(s) => {
                let _ = s.set_nodelay(true);
                let (r, w) = s.into_split();
                (TransportRead::Tcp(r), TransportWrite::Tcp(w))
            }
            #[cfg(unix)]
            TransportStream::Unix(s) => {
                let (r, w) = s.into_split();
                (TransportRead::Unix(r), TransportWrite::Unix(w))
            }
        }
    }
}

impl AsyncRead for TransportRead {
    #[inline]
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportRead::Tcp(r) => Pin::new(r).poll_read(cx, buf),
            #[cfg(unix)]
            TransportRead::Unix(r) => Pin::new(r).poll_read(cx, buf),
            #[cfg(feature = "tls")]
            TransportRead::Tls(r) => Pin::new(r).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportWrite {
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TransportWrite::Tcp(w) => Pin::new(w).poll_write(cx, buf),
            #[cfg(unix)]
            TransportWrite::Unix(w) => Pin::new(w).poll_write(cx, buf),
            #[cfg(feature = "tls")]
            TransportWrite::Tls(w) => Pin::new(w).poll_write(cx, buf),
        }
    }

    #[inline]
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TransportWrite::Tcp(w) => Pin::new(w).poll_write_vectored(cx, bufs),
            #[cfg(unix)]
            TransportWrite::Unix(w) => Pin::new(w).poll_write_vectored(cx, bufs),
            #[cfg(feature = "tls")]
            TransportWrite::Tls(w) => Pin::new(w).poll_write_vectored(cx, bufs),
        }
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        match self {
            TransportWrite::Tcp(w) => w.is_write_vectored(),
            #[cfg(unix)]
            TransportWrite::Unix(w) => w.is_write_vectored(),
            #[cfg(feature = "tls")]
            TransportWrite::Tls(w) => w.is_write_vectored(),
        }
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportWrite::Tcp(w) => Pin::new(w).poll_flush(cx),
            #[cfg(unix)]
            TransportWrite::Unix(w) => Pin::new(w).poll_flush(cx),
            #[cfg(feature = "tls")]
            TransportWrite::Tls(w) => Pin::new(w).poll_flush(cx),
        }
    }

    #[inline]
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportWrite::Tcp(w) => Pin::new(w).poll_shutdown(cx),
            #[cfg(unix)]
            TransportWrite::Unix(w) => Pin::new(w).poll_shutdown(cx),
            #[cfg(feature = "tls")]
            TransportWrite::Tls(w) => Pin::new(w).poll_shutdown(cx),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// `[u32 LE len][1B dir][envelope]` (`github.com/zap-proto/go/transport`).
    Raw,
    /// RFC 6455 Binary WebSocket (`OP_BIN = 0x2`): 1 binary WS frame == 1 `ZAP\0` v2 envelope.
    WebSocket { client_side: bool },
}

struct WriteState {
    half: TransportWrite,
    buf: Vec<u8>,
    framing: Framing,
}

/// The byte pipe a [`Conn`] muxes frames over. Blanket-implemented for
/// `TcpStream` and `UnixStream`.
pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Duplex for T {}

/// One ZAP-RPC connection. Symmetric: either end may call and serve.
/// Safe for concurrent use — clone the `Arc` and call from anywhere.
pub struct Conn {
    w: tokio::sync::Mutex<WriteState>,
    pending: Mutex<PendingMap>,
    session: Session,
    framing: Framing,
    closed: AtomicBool,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl Conn {
    /// Dial `addr` and return a call-only connection.
    ///
    /// Supported addresses:
    /// - `zap+pq://host[:port][/path]` or `wss://host[:port][/path]` -> TLS 1.3 Binary WebSocket
    /// - `ws://host[:port][/path]` -> TCP Binary WebSocket
    /// - `ws+unix:///run/hanzo/app.sock` -> Unix Binary WebSocket
    /// - `/run/hanzo/app.sock` -> Unix ZAP stream
    /// - `host:port` -> TCP ZAP stream
    /// Plaintext `zap://` is refused fail-closed.
    pub async fn connect(addr: &str) -> Result<Arc<Conn>, Error> {
        Self::connect_serve_with_headers(addr, &[], None::<NoDispatch>).await
    }

    /// Dial `addr` with custom WebSocket upgrade headers (e.g. `Authorization`, `X-Org-Id`).
    pub async fn connect_with_headers(
        addr: &str,
        headers: &[(&str, &str)],
    ) -> Result<Arc<Conn>, Error> {
        Self::connect_serve_with_headers(addr, headers, None::<NoDispatch>).await
    }

    /// [`Conn::connect`] plus an inbound [`Dispatch`], for a peer that
    /// both calls and serves over one socket.
    pub async fn connect_serve<D: Dispatch>(
        addr: &str,
        dispatch: Option<D>,
    ) -> Result<Arc<Conn>, Error> {
        Self::connect_serve_with_headers(addr, &[], dispatch).await
    }

    /// [`Conn::connect_serve`] with optional WebSocket upgrade headers.
    pub async fn connect_serve_with_headers<D: Dispatch>(
        addr: &str,
        headers: &[(&str, &str)],
        dispatch: Option<D>,
    ) -> Result<Arc<Conn>, Error> {
        let trimmed = addr.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("zap://") {
            return Err(Error::InvalidAddress(format!(
                "fail-closed: plain zap:// is forbidden ({trimmed}); use zap+pq:// or wss://"
            )));
        }

        if let Some(rest) = trimmed.strip_prefix("ws+unix://") {
            #[cfg(unix)]
            {
                let s = UnixStream::connect(rest).await?;
                let (rh, mut wh) = s.into_split();
                let mut reader = BufReader::with_capacity(READ_BUF_CAP, TransportRead::Unix(rh));
                tokio_ws::connect_handshake_with_headers(
                    &mut reader,
                    &mut wh,
                    "localhost",
                    "/v1/ws",
                    headers,
                    *b"hanzo-zap-unix!!",
                )
                .await?;
                let framing = Framing::WebSocket { client_side: true };
                let (conn, rx) = Conn::from_parts(TransportWrite::Unix(wh), framing, Session::new());
                tokio::spawn(read_loop_ws(
                    conn.clone(),
                    reader,
                    dispatch.map(Arc::new),
                    rx,
                ));
                return Ok(conn);
            }
            #[cfg(not(unix))]
            {
                let _ = rest;
                return Err(Error::InvalidAddress(
                    "ws+unix:// is only supported on Unix platforms".into(),
                ));
            }
        }

        if lower.starts_with("zap+pq://") || lower.starts_with("wss://") {
            let strict_pq = lower.starts_with("zap+pq://");
            let rest = if strict_pq {
                &trimmed["zap+pq://".len()..]
            } else {
                &trimmed["wss://".len()..]
            };
            return connect_wss(rest, headers, strict_pq, dispatch).await;
        }

        if lower.starts_with("ws://") {
            let rest = &trimmed["ws://".len()..];
            let (authority, path) = split_ws_authority_and_path(rest)?;
            let (host, port, host_hdr) = parse_ws_host_port(authority, 80)?;
            let s = TcpStream::connect((host, port)).await?;
            let _ = s.set_nodelay(true);
            let (rh, mut wh) = s.into_split();
            let mut reader = BufReader::with_capacity(READ_BUF_CAP, TransportRead::Tcp(rh));
            tokio_ws::connect_handshake_with_headers(
                &mut reader,
                &mut wh,
                &host_hdr,
                path,
                headers,
                *b"hanzo-zap-tcp!!!",
            )
            .await?;
            let framing = Framing::WebSocket { client_side: true };
            let (conn, rx) = Conn::from_parts(TransportWrite::Tcp(wh), framing, Session::new());
            tokio::spawn(read_loop_ws(
                conn.clone(),
                reader,
                dispatch.map(Arc::new),
                rx,
            ));
            return Ok(conn);
        }

        let stream = if is_path(trimmed) {
            #[cfg(unix)]
            {
                TransportStream::Unix(UnixStream::connect(trimmed).await?)
            }
            #[cfg(not(unix))]
            {
                return Err(Error::InvalidAddress(
                    "Unix domain sockets are only supported on Unix platforms".into(),
                ));
            }
        } else {
            TransportStream::Tcp(TcpStream::connect(trimmed).await?)
        };
        let (conn, rd, rx) = Conn::split(stream, Framing::Raw, Session::new());
        tokio::spawn(read_loop(conn.clone(), rd, dispatch.map(Arc::new), rx));
        Ok(conn)
    }

    /// Build a connection over an established byte pipe WITHOUT
    /// starting its read loop, and hand back the pieces the loop needs.
    fn split(
        stream: TransportStream,
        framing: Framing,
        session: Session,
    ) -> (Arc<Conn>, TransportRead, tokio::sync::watch::Receiver<bool>) {
        let (rd, w) = stream.into_split();
        let (conn, rx) = Self::from_parts(w, framing, session);
        (conn, rd, rx)
    }

    fn from_parts(
        w: TransportWrite,
        framing: Framing,
        session: Session,
    ) -> (Arc<Conn>, tokio::sync::watch::Receiver<bool>) {
        let (shutdown, rx) = tokio::sync::watch::channel(false);
        let conn = Arc::new(Conn {
            w: tokio::sync::Mutex::new(WriteState {
                half: w,
                buf: Vec::with_capacity(4096),
                framing,
            }),
            pending: Mutex::new(HashMap::with_capacity_and_hasher(
                32,
                BuildHasherDefault::default(),
            )),
            session,
            framing,
            closed: AtomicBool::new(false),
            shutdown,
        });
        (conn, rx)
    }

    /// The PromiseID allocator for this connection. A generated client
    /// carries its own; a hand-written caller pipelines with it:
    ///
    /// ```ignore
    /// let a = conn.session().next();
    /// let b = conn.session().next();
    /// let fa = conn.call(&build_request(&conn.session().origin(a, LOAD, &[], key)));
    /// let fb = conn.call(&build_request(&conn.session().pipeline(b, a, RENDER, &[], &[])));
    /// let (ra, rb) = tokio::join!(fa, fb);   // both ship before either answers
    /// ```
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Ship a pre-built request envelope and wait for its answer. This
    /// is the channel contract a generated typed client consumes, and
    /// it is byte-identical to Go's `Conn.Call`.
    pub async fn call(&self, envelope: &[u8]) -> Result<Response, Error> {
        let call = rpc::parse_request_ref(envelope)?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(call.promise_id, tx);
        if let Err(e) = self.write_frame(DIR_REQUEST, envelope).await {
            self.pending.lock().unwrap().remove(&call.promise_id);
            return Err(e);
        }
        // A closed connection drops every pending sender, so a waiter is
        // released with `Closed` rather than hanging.
        rx.await.map_err(|_| Error::Closed)
    }

    /// Call `method` with `payload`, allocating this call's PromiseID
    /// from the connection's [`Session`]. This is the hand-written
    /// path; generated clients build their own envelope and use
    /// [`Conn::call`].
    pub async fn invoke(&self, method: u32, cap: &[u8], payload: &[u8]) -> Result<Response, Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let env_len = REQ_PREFIX_LEN + cap.len() + payload.len();
        let frame_len = 1 + env_len;
        if frame_len > MAX_FRAME {
            return Err(Error::SizeExceeded {
                got: frame_len,
                max: MAX_FRAME,
            });
        }

        let p = self.session.next();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(p.id, tx);

        if let Err(e) = self
            .write_request_parts(method, p.id, NO_TARGET, cap, payload, frame_len)
            .await
        {
            self.pending.lock().unwrap().remove(&p.id);
            return Err(e);
        }
        rx.await.map_err(|_| Error::Closed)
    }

    /// Whether the connection has been torn down — locally by
    /// [`Conn::close`], or by the peer / a read error. A pool uses it
    /// to evict and redial dead entries.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Shut the connection down and fail every in-flight call with
    /// [`Error::Closed`]. Idempotent.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.shutdown.send(true);
        // Dropping the senders releases every waiter with `Closed`.
        self.pending.lock().unwrap().clear();
    }

    async fn write_frame(&self, dir: u8, envelope: &[u8]) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let n = 1 + envelope.len();
        if n > MAX_FRAME {
            return Err(Error::SizeExceeded {
                got: n,
                max: MAX_FRAME,
            });
        }
        let mut w = self.w.lock().await;
        match w.framing {
            Framing::WebSocket { client_side } => {
                let WriteState { half, buf, .. } = &mut *w;
                if client_side {
                    tokio_ws::write_client_bin(half, envelope, [0x5A, 0x41, 0x50, dir], buf)
                        .await?;
                } else {
                    tokio_ws::write_server_bin(half, envelope).await?;
                }
                return Ok(());
            }
            Framing::Raw => {}
        }

        let mut hdr = [0u8; 5];
        hdr[0..4].copy_from_slice(&(n as u32).to_le_bytes());
        hdr[4] = dir;

        // One writer at a time, so concurrent calls and inbound
        // answers never interleave on the wire.
        if envelope.len() <= COALESCE_LIMIT {
            w.buf.clear();
            w.buf.extend_from_slice(&hdr);
            w.buf.extend_from_slice(envelope);
            let WriteState { half, buf, .. } = &mut *w;
            half.write_all(buf).await?;
        } else {
            write_all_vectored2(&mut w.half, &hdr, envelope).await?;
        }
        Ok(())
    }

    async fn write_request_parts(
        &self,
        method: u32,
        promise_id: u32,
        target: u32,
        cap: &[u8],
        payload: &[u8],
        frame_len: usize,
    ) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        if let Framing::WebSocket { client_side } = self.framing {
            let prefix =
                rpc::encode_request_prefix(method, promise_id, target, cap.len(), payload.len());
            let total = prefix.len() + cap.len() + payload.len();
            let mut w = self.w.lock().await;
            let WriteState { half, buf, .. } = &mut *w;
            if client_side {
                let mask = [
                    0x5A,
                    0x41,
                    (promise_id & 0xFF) as u8,
                    ((promise_id >> 8) & 0xFF) as u8,
                ];
                let mut ws_hdr = [0u8; 10];
                let hlen = ws::encode_header(0x80 | ws::OP_BIN, true, total, &mut ws_hdr);
                buf.clear();
                buf.reserve(hlen + 4 + total);
                buf.extend_from_slice(&ws_hdr[..hlen]);
                buf.extend_from_slice(&mask);
                let start = buf.len();
                buf.extend_from_slice(&prefix);
                buf.extend_from_slice(cap);
                buf.extend_from_slice(payload);
                ws::apply_mask_in_place(&mut buf[start..], mask);
                half.write_all(buf).await?;
                half.flush().await?;
            } else {
                let mut ws_hdr = [0u8; 10];
                let hlen = ws::encode_header(0x80 | ws::OP_BIN, false, total, &mut ws_hdr);
                buf.clear();
                buf.reserve(hlen + total);
                buf.extend_from_slice(&ws_hdr[..hlen]);
                buf.extend_from_slice(&prefix);
                buf.extend_from_slice(cap);
                buf.extend_from_slice(payload);
                half.write_all(buf).await?;
                half.flush().await?;
            }
            return Ok(());
        }

        let mut hdr = [0u8; 5 + REQ_PREFIX_LEN];
        hdr[0..4].copy_from_slice(&(frame_len as u32).to_le_bytes());
        hdr[4] = DIR_REQUEST;
        hdr[5..].copy_from_slice(&rpc::encode_request_prefix(
            method,
            promise_id,
            target,
            cap.len(),
            payload.len(),
        ));

        let mut w = self.w.lock().await;
        if cap.len() + payload.len() <= COALESCE_LIMIT {
            w.buf.clear();
            w.buf.extend_from_slice(&hdr);
            w.buf.extend_from_slice(cap);
            w.buf.extend_from_slice(payload);
            let WriteState { half, buf, .. } = &mut *w;
            half.write_all(buf).await?;
        } else {
            write_all_vectored3(&mut w.half, &hdr, cap, payload).await?;
        }
        Ok(())
    }
}

async fn write_all_vectored2(w: &mut TransportWrite, a: &[u8], b: &[u8]) -> Result<(), io::Error> {
    let parts = [a, b];
    write_all_vectored(w, &parts).await
}

async fn write_all_vectored3(
    w: &mut TransportWrite,
    a: &[u8],
    b: &[u8],
    c: &[u8],
) -> Result<(), io::Error> {
    let parts = [a, b, c];
    write_all_vectored(w, &parts).await
}

async fn write_all_vectored(w: &mut TransportWrite, parts: &[&[u8]]) -> Result<(), io::Error> {
    let mut idx = 0usize;
    let mut off = 0usize;
    while idx < parts.len() {
        while idx < parts.len() && off >= parts[idx].len() {
            idx += 1;
            off = 0;
        }
        if idx >= parts.len() {
            break;
        }
        let mut iov = [IoSlice::new(&[]); 3];
        let mut count = 0usize;
        for (k, part) in parts[idx..].iter().enumerate() {
            let slice = if k == 0 { &part[off..] } else { part };
            if !slice.is_empty() {
                iov[count] = IoSlice::new(slice);
                count += 1;
            }
        }
        let n = w.write_vectored(&iov[..count]).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole ZAP frame",
            ));
        }
        let mut rem = n;
        while idx < parts.len() && rem > 0 {
            let avail = parts[idx].len() - off;
            if rem >= avail {
                rem -= avail;
                idx += 1;
                off = 0;
            } else {
                off += rem;
                rem = 0;
            }
        }
    }
    Ok(())
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

/// A [`Dispatch`] that can never be constructed — the type argument
/// for a call-only [`Conn::connect_serve`].
pub enum NoDispatch {}

#[async_trait::async_trait]
impl Dispatch for NoDispatch {
    async fn dispatch(&self, _envelope: &[u8]) -> Result<Vec<u8>, Error> {
        match *self {}
    }
}

enum FrameAction {
    Response,
    Request(Vec<u8>),
    Skip,
}

async fn read_loop<D: Dispatch>(
    conn: Arc<Conn>,
    rd: TransportRead,
    dispatch: Option<Arc<D>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut rd = BufReader::with_capacity(READ_BUF_CAP, rd);
    let mut scratch = Vec::with_capacity(4096);
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT));

    loop {
        if conn.is_closed() {
            break;
        }

        // Fast path: if a complete frame is already buffered in BufReader,
        // consume it directly from the read buffer without entering
        // `tokio::select!` or copying into scratch.
        let buffered = rd.buffer();
        let action = if buffered.len() >= 5 {
            let n =
                u32::from_le_bytes([buffered[0], buffered[1], buffered[2], buffered[3]]) as usize;
            if n < 1 || n > MAX_FRAME {
                break;
            }
            let total = 4 + n;
            if buffered.len() >= total {
                let dir = buffered[4];
                let body = &buffered[5..total];
                let act = match dir {
                    DIR_RESPONSE => {
                        if let Ok(resp) = rpc::parse_response(body) {
                            let waiter = conn.pending.lock().unwrap().remove(&resp.promise_id);
                            if let Some(tx) = waiter {
                                let _ = tx.send(resp);
                            }
                        }
                        FrameAction::Response
                    }
                    DIR_REQUEST => {
                        if dispatch.is_some() {
                            FrameAction::Request(body.to_vec())
                        } else {
                            FrameAction::Skip
                        }
                    }
                    _ => FrameAction::Skip,
                };
                rd.consume(total);
                Some(act)
            } else {
                None
            }
        } else {
            None
        };

        let act = match action {
            Some(a) => a,
            None => {
                let frame = tokio::select! {
                    f = read_frame_into(&mut rd, &mut scratch, dispatch.is_some()) => f,
                    _ = shutdown.changed() => break,
                };
                match frame {
                    Ok((DIR_RESPONSE, _)) => {
                        if let Ok(resp) = rpc::parse_response(&scratch) {
                            let waiter = conn.pending.lock().unwrap().remove(&resp.promise_id);
                            if let Some(tx) = waiter {
                                let _ = tx.send(resp);
                            }
                        }
                        if scratch.capacity() > READ_BUF_CAP {
                            scratch.clear();
                            scratch.shrink_to(4096);
                        }
                        FrameAction::Response
                    }
                    Ok((DIR_REQUEST, Some(req))) => FrameAction::Request(req),
                    Ok(_) => FrameAction::Skip,
                    Err(_) => break,
                }
            }
        };

        if let FrameAction::Request(body) = act {
            let Some(d) = dispatch.clone() else {
                continue;
            };
            // Take the in-flight slot BEFORE spawning: at the cap
            // this awaits, so the peer feels backpressure instead of
            // our task count growing without bound.
            let Ok(permit) = sem.clone().acquire_owned().await else {
                break;
            };
            let conn = conn.clone();
            tokio::spawn(async move {
                let _permit = permit;
                serve(conn, d, body).await;
            });
        }
    }
    conn.close();
}

async fn read_loop_ws<D: Dispatch>(
    conn: Arc<Conn>,
    mut rd: BufReader<TransportRead>,
    dispatch: Option<Arc<D>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut scratch = Vec::with_capacity(4096);
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT));
    let client_side = matches!(conn.framing, Framing::WebSocket { client_side: true });

    loop {
        if conn.is_closed() {
            break;
        }
        let ev = tokio::select! {
            e = tokio_ws::read_event_into(&mut rd, MAX_FRAME, &mut scratch) => e,
            _ = shutdown.changed() => break,
        };
        match ev {
            Ok(WsEvent::Binary) => {
                let Ok(m) = Message::parse(&scratch) else {
                    continue;
                };
                let pid = m.root().u32(4);
                let waiter = if pid != 0 {
                    conn.pending.lock().unwrap().remove(&pid)
                } else {
                    None
                };
                if let Some(tx) = waiter {
                    if let Ok(resp) = rpc::parse_response(&scratch) {
                        let _ = tx.send(resp);
                    }
                    continue;
                }
                let Some(d) = dispatch.clone() else {
                    continue;
                };
                let Ok(permit) = sem.clone().acquire_owned().await else {
                    break;
                };
                let body = scratch.clone();
                let conn = conn.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    serve(conn, d, body).await;
                });
            }
            Ok(WsEvent::Ping) => {
                let payload = scratch.clone();
                let mut w = conn.w.lock().await;
                let WriteState { half, buf, .. } = &mut *w;
                let res = if client_side {
                    tokio_ws::write_client_frame(
                        half,
                        0x80 | ws::OP_PONG,
                        &payload,
                        [0x5A, 0x41, 0x50, 0x32],
                        buf,
                    )
                    .await
                } else {
                    tokio_ws::write_server_frame(half, 0x80 | ws::OP_PONG, &payload).await
                };
                if res.is_err() {
                    break;
                }
            }
            Ok(WsEvent::Closed) | Err(_) => break,
        }
    }
    conn.close();
}

/// Dispatch one inbound request and write its answer. A dispatch error
/// still produces a `STATUS_INTERNAL` answer, so the caller unblocks
/// rather than waiting out its timeout.
async fn serve<D: Dispatch>(conn: Arc<Conn>, dispatch: Arc<D>, envelope: Vec<u8>) {
    let resp = match dispatch.dispatch(&envelope).await {
        Ok(bytes) => bytes,
        Err(_) => match rpc::parse_request_ref(&envelope) {
            Ok(call) => rpc::build_response(rpc::STATUS_INTERNAL, call.promise_id, &[]),
            Err(_) => return, // unparseable: nothing to answer to
        },
    };
    let _ = conn.write_frame(DIR_RESPONSE, &resp).await;
}

/// Read one direction-tagged, length-prefixed frame.
///
/// Responses are read into the caller's reusable `scratch` buffer to
/// avoid a per-frame allocation; inbound requests (when `want_requests`
/// is true) allocate an owned `Vec<u8>` to move into the handler task.
async fn read_frame_into<R: AsyncRead + Unpin>(
    r: &mut BufReader<R>,
    scratch: &mut Vec<u8>,
    want_requests: bool,
) -> Result<(u8, Option<Vec<u8>>), Error> {
    let mut hdr = [0u8; 5];
    r.read_exact(&mut hdr).await?;
    let n = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    if n < 1 || n > MAX_FRAME {
        return Err(Error::SizeExceeded {
            got: n,
            max: MAX_FRAME,
        });
    }
    let dir = hdr[4];
    let body_len = n - 1; // n counts the direction byte
    if dir == DIR_REQUEST && want_requests {
        let mut body = vec![0u8; body_len];
        r.read_exact(&mut body).await?;
        Ok((dir, Some(body)))
    } else {
        scratch.resize(body_len, 0);
        r.read_exact(scratch).await?;
        Ok((dir, None))
    }
}

/// Accepts ZAP-RPC connections and serves a [`Dispatch`] on each.
///
/// The argument is a CONNECTION HANDLER: given the live [`Conn`], it
/// returns the dispatcher that connection serves. A handler that
/// ignores the connection is the ordinary unary server —
/// `Server::listen(addr, |_| dispatch_echo)` — while one that keeps it
/// can call the peer back, which is what a server push IS. One verb,
/// both shapes.
pub struct Server {
    addr: String,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl Server {
    /// Bind `addr` and serve every accepted connection with the
    /// dispatcher `handler` builds for it. A path is a Unix socket (a
    /// stale socket file from a crashed predecessor is cleared first);
    /// anything else is `host:port`.
    pub async fn listen<D, F>(addr: &str, handler: F) -> Result<Server, Error>
    where
        D: Dispatch,
        F: Fn(Arc<Conn>) -> D + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        let (shutdown, mut rx) = tokio::sync::watch::channel(false);

        let bound = if let Some(sock_path) = addr.strip_prefix("ws+unix://") {
            #[cfg(unix)]
            {
                remove_stale_socket(sock_path)?;
                let ln = UnixListener::bind(sock_path)?;
                let bound = format!("ws+unix://{sock_path}");
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            a = ln.accept() => match a {
                                Ok((s, _)) => accept_ws(TransportStream::Unix(s), &handler),
                                Err(_) => break,
                            },
                            _ = rx.changed() => break,
                        }
                    }
                });
                bound
            }
            #[cfg(not(unix))]
            {
                let _ = (sock_path, &mut rx);
                return Err(Error::InvalidAddress(
                    "ws+unix:// is only supported on Unix platforms".into(),
                ));
            }
        } else if let Some(rest) = addr.strip_prefix("ws://") {
            let host_port = rest.split('/').next().unwrap_or(rest);
            let ln = TcpListener::bind(host_port).await?;
            let bound = format!("ws://{}", ln.local_addr()?);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        a = ln.accept() => match a {
                            Ok((s, _)) => accept_ws(TransportStream::Tcp(s), &handler),
                            Err(_) => break,
                        },
                        _ = rx.changed() => break,
                    }
                }
            });
            bound
        } else if is_path(addr) {
            #[cfg(unix)]
            {
                remove_stale_socket(addr)?;
                let ln = UnixListener::bind(addr)?;
                let bound = addr.to_string();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            a = ln.accept() => match a {
                                Ok((s, _)) => accept(TransportStream::Unix(s), &handler),
                                Err(_) => break,
                            },
                            _ = rx.changed() => break,
                        }
                    }
                });
                bound
            }
            #[cfg(not(unix))]
            {
                let _ = &mut rx;
                return Err(Error::InvalidAddress(
                    "Unix domain sockets are only supported on Unix platforms".into(),
                ));
            }
        } else {
            let ln = TcpListener::bind(addr).await?;
            let bound = ln.local_addr()?.to_string();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        a = ln.accept() => match a {
                            Ok((s, _)) => accept(TransportStream::Tcp(s), &handler),
                            Err(_) => break,
                        },
                        _ = rx.changed() => break,
                    }
                }
            });
            bound
        };

        Ok(Server {
            addr: bound,
            shutdown,
        })
    }

    /// The bound address — the resolved one, so `127.0.0.1:0` reports
    /// the port the OS picked.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Stop accepting. Live connections finish their in-flight work and
    /// end when the peer disconnects.
    pub fn close(&self) {
        let _ = self.shutdown.send(true);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.close();
    }
}

/// Wire one accepted pipe: build the Conn, let the handler see it
/// (so it can push), THEN start reading. The order matters — a
/// dispatcher built after the read loop started could miss the first
/// inbound frame.
fn accept<D, F>(stream: TransportStream, handler: &Arc<F>)
where
    D: Dispatch,
    F: Fn(Arc<Conn>) -> D + Send + Sync + 'static,
{
    let (conn, rd, rx) = Conn::split(stream, Framing::Raw, Session::new_server());
    let dispatch = Arc::new(handler(conn.clone()));
    tokio::spawn(read_loop(conn, rd, Some(dispatch), rx));
}

fn accept_ws<D, F>(stream: TransportStream, handler: &Arc<F>)
where
    D: Dispatch,
    F: Fn(Arc<Conn>) -> D + Send + Sync + 'static,
{
    let handler = Arc::clone(handler);
    tokio::spawn(async move {
        let (rd, mut wh) = stream.into_split();
        let mut reader = BufReader::with_capacity(READ_BUF_CAP, rd);
        if tokio_ws::accept(&mut reader, &mut wh).await.is_err() {
            return;
        }
        let framing = Framing::WebSocket { client_side: false };
        let (conn, rx) = Conn::from_parts(wh, framing, Session::new_server());
        let dispatch = Arc::new(handler(conn.clone()));
        read_loop_ws(conn, reader, Some(dispatch), rx).await;
    });
}

fn split_ws_authority_and_path(rest: &str) -> Result<(&str, &str), Error> {
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/v1/ws"),
    };
    if authority.is_empty() {
        return Err(Error::InvalidAddress("empty WebSocket host".into()));
    }
    Ok((authority, path))
}

fn parse_ws_host_port(authority: &str, default_port: u16) -> Result<(&str, u16, String), Error> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((v6, after)) = bracketed.split_once(']') else {
            return Err(Error::InvalidAddress("unclosed IPv6 host".into()));
        };
        let port = if let Some(pstr) = after.strip_prefix(':') {
            pstr.parse::<u16>()
                .map_err(|_| Error::InvalidAddress("invalid WebSocket port".into()))?
        } else {
            default_port
        };
        let host_hdr = if port == default_port {
            format!("[{v6}]")
        } else {
            format!("[{v6}]:{port}")
        };
        return Ok((v6, port, host_hdr));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| Error::InvalidAddress("invalid WebSocket port".into()))?,
        ),
        None => (authority, default_port),
    };
    if host.is_empty() {
        return Err(Error::InvalidAddress("empty WebSocket host".into()));
    }
    let host_hdr = if port == default_port {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    Ok((host, port, host_hdr))
}

#[cfg(feature = "tls")]
mod pq_kx {
    use ml_kem::kem::{Decapsulate, Encapsulate};
    use ml_kem::{Ciphertext, Encoded, EncodedSizeUser, KemCore, MlKem1024, MlKem1024Params};
    use rustls::crypto::{
        ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
    };
    use rustls::ffdhe_groups::FfdheGroup;
    use rustls::{NamedGroup, PeerMisbehaved, ProtocolVersion};

    type Ek1024 = <MlKem1024 as KemCore>::EncapsulationKey;
    type Dk1024 = <MlKem1024 as KemCore>::DecapsulationKey;

    /// Pure-Rust FIPS 203 ML-KEM-1024 (`NamedGroup::MLKEM1024`, `0x0202`) TLS 1.3 key exchange.
    #[derive(Debug)]
    pub struct MlKem1024Kx;

    pub static MLKEM1024: &dyn SupportedKxGroup = &MlKem1024Kx;

    struct MlKem1024Active {
        dk: Dk1024,
        pub_key: Vec<u8>,
    }

    impl SupportedKxGroup for MlKem1024Kx {
        fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
            let (dk, ek) = MlKem1024::generate(&mut rand_core::OsRng);
            let pub_key = ek.as_bytes().as_slice().to_vec();
            Ok(Box::new(MlKem1024Active { dk, pub_key }))
        }

        fn start_and_complete(
            &self,
            peer_pub_key: &[u8],
        ) -> Result<CompletedKeyExchange, rustls::Error> {
            let enc = Encoded::<Ek1024>::try_from(peer_pub_key)
                .map_err(|_| rustls::Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;
            let ek = <MlKem1024 as KemCore>::EncapsulationKey::from_bytes(&enc);
            // FIPS 203 Section 7.2 canonical modulus check: every 12-bit coefficient < q = 3329.
            if ek.as_bytes().as_slice() != peer_pub_key {
                return Err(rustls::Error::PeerMisbehaved(
                    PeerMisbehaved::InvalidKeyShare,
                ));
            }
            let (ct, ss) = ek
                .encapsulate(&mut rand_core::OsRng)
                .map_err(|_| rustls::Error::General("ML-KEM-1024 encapsulate failed".into()))?;
            let _ = core::marker::PhantomData::<MlKem1024Params>;
            Ok(CompletedKeyExchange {
                group: NamedGroup::MLKEM1024,
                pub_key: ct.as_slice().to_vec(),
                secret: SharedSecret::from(ss.as_slice()),
            })
        }

        fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
            None
        }

        fn name(&self) -> NamedGroup {
            NamedGroup::MLKEM1024
        }

        fn usable_for_version(&self, version: ProtocolVersion) -> bool {
            version == ProtocolVersion::TLSv1_3
        }
    }

    impl ActiveKeyExchange for MlKem1024Active {
        fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, rustls::Error> {
            let ct = Ciphertext::<MlKem1024>::try_from(peer_pub_key)
                .map_err(|_| rustls::Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;
            let ss = self
                .dk
                .decapsulate(&ct)
                .map_err(|_| rustls::Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;
            Ok(SharedSecret::from(ss.as_slice()))
        }

        fn pub_key(&self) -> &[u8] {
            &self.pub_key
        }

        fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
            None
        }

        fn group(&self) -> NamedGroup {
            NamedGroup::MLKEM1024
        }
    }

    pub fn provider(strict_pq: bool) -> CryptoProvider {
        #[allow(deprecated)]
        let mut base = rustls::crypto::ring::default_provider();
        if strict_pq {
            base.kx_groups = vec![MLKEM1024];
        } else {
            let mut groups = Vec::with_capacity(1 + base.kx_groups.len());
            groups.push(MLKEM1024);
            groups.extend(base.kx_groups);
            base.kx_groups = groups;
        }
        base
    }
}

#[cfg(feature = "tls")]
fn build_tls_client_config(
    roots: rustls::RootCertStore,
    strict_pq: bool,
) -> Result<Arc<rustls::ClientConfig>, Error> {
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(pq_kx::provider(strict_pq)))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| Error::Io(io::Error::other(e)))?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

#[cfg(feature = "tls")]
fn tls_client_config(strict_pq: bool) -> Result<Arc<rustls::ClientConfig>, Error> {
    use std::sync::OnceLock;
    static TLS_CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    static PQ_CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let custom_bundle = std::env::var("HANZO_CA_BUNDLE").ok();
    if custom_bundle.is_none() {
        let cell = if strict_pq { &PQ_CFG } else { &TLS_CFG };
        if let Some(c) = cell.get() {
            return Ok(Arc::clone(c));
        }
    }
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let local_ca = std::path::PathBuf::from(home)
            .join(".hanzo")
            .join("up")
            .join("pki")
            .join("ca.crt");
        add_pem_certs(&mut roots, &local_ca);
    }
    if let Some(ref bundle) = custom_bundle {
        add_pem_certs(&mut roots, std::path::Path::new(bundle));
    }
    let cfg = build_tls_client_config(roots, strict_pq)?;
    if custom_bundle.is_none() {
        let cell = if strict_pq { &PQ_CFG } else { &TLS_CFG };
        let _ = cell.set(Arc::clone(&cfg));
    }
    Ok(cfg)
}

#[cfg(feature = "tls")]
fn add_pem_certs(roots: &mut rustls::RootCertStore, path: &std::path::Path) {
    let Ok(pem) = std::fs::read(path) else {
        return;
    };
    const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
    const END: &[u8] = b"-----END CERTIFICATE-----";
    let mut slice: &[u8] = &pem;
    while let Some(b) = slice.windows(BEGIN.len()).position(|w| w == BEGIN) {
        let after = &slice[b + BEGIN.len()..];
        let Some(e) = after.windows(END.len()).position(|w| w == END) else {
            break;
        };
        let b64: Vec<u8> = after[..e]
            .iter()
            .copied()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        slice = &after[e + END.len()..];
        if let Some(der) = decode_b64(&b64) {
            let _ = roots.add(rustls_pki_types::CertificateDer::from(der));
        }
    }
}

#[cfg(feature = "tls")]
fn decode_b64(src: &[u8]) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if src.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((src.len() / 4) * 3);
    for c in src.chunks_exact(4) {
        let a = val(c[0])?;
        let b = val(c[1])?;
        out.push((a << 2) | (b >> 4));
        if c[2] != b'=' {
            let d = val(c[2])?;
            out.push((b << 4) | (d >> 2));
            if c[3] != b'=' {
                let e = val(c[3])?;
                out.push((d << 6) | e);
            }
        }
    }
    Some(out)
}

#[cfg(feature = "tls")]
async fn connect_wss<D: Dispatch>(
    rest: &str,
    headers: &[(&str, &str)],
    strict_pq: bool,
    dispatch: Option<D>,
) -> Result<Arc<Conn>, Error> {
    let cfg = tls_client_config(strict_pq)?;
    connect_wss_with_config(rest, headers, strict_pq, cfg, dispatch).await
}

#[cfg(feature = "tls")]
async fn connect_wss_with_config<D: Dispatch>(
    rest: &str,
    headers: &[(&str, &str)],
    strict_pq: bool,
    cfg: Arc<rustls::ClientConfig>,
    dispatch: Option<D>,
) -> Result<Arc<Conn>, Error> {
    let (authority, path) = split_ws_authority_and_path(rest)?;
    let (host, port, host_hdr) = parse_ws_host_port(authority, 443)?;
    let tcp = TcpStream::connect((host, port)).await?;
    let _ = tcp.set_nodelay(true);
    let domain = rustls_pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| Error::InvalidAddress(format!("invalid TLS server name: {host}")))?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let tls_stream = connector.connect(domain, tcp).await?;
    if strict_pq {
        let negotiated = tls_stream
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .map(|g| g.name());
        if negotiated != Some(rustls::NamedGroup::MLKEM1024) {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "zap+pq:// requires Pure-PQ MLKEM1024 TLS 1.3; peer negotiated {negotiated:?}"
                ),
            )));
        }
    }
    let (rh, wh) = tokio::io::split(tls_stream);
    let mut wh = TransportWrite::Tls(wh);
    let mut reader = BufReader::with_capacity(READ_BUF_CAP, TransportRead::Tls(rh));
    tokio_ws::connect_handshake_with_headers(
        &mut reader,
        &mut wh,
        &host_hdr,
        path,
        headers,
        *b"hanzo-zap-wss!!!",
    )
    .await?;
    let framing = Framing::WebSocket { client_side: true };
    let (conn, rx) = Conn::from_parts(wh, framing, Session::new());
    tokio::spawn(read_loop_ws(
        conn.clone(),
        reader,
        dispatch.map(Arc::new),
        rx,
    ));
    Ok(conn)
}

#[cfg(not(feature = "tls"))]
async fn connect_wss<D: Dispatch>(
    _rest: &str,
    _headers: &[(&str, &str)],
    _strict_pq: bool,
    _dispatch: Option<D>,
) -> Result<Arc<Conn>, Error> {
    Err(Error::InvalidAddress(
        "wss:// and zap+pq:// require feature `tls` on crate `zap`".into(),
    ))
}

/// A filesystem path is a Unix socket; anything else is `host:port`.
fn is_path(addr: &str) -> bool {
    addr.starts_with('/') || addr.starts_with("./") || addr.starts_with("../")
}

/// Remove `path` only if it exists AND is a socket, so a crashed
/// predecessor's inode cannot block the bind — and a misconfigured
/// address can never delete a real file.
#[cfg(unix)]
fn remove_stale_socket(path: &str) -> Result<(), Error> {
    use std::os::unix::fs::FileTypeExt;
    if let Ok(md) = std::fs::metadata(path) {
        if md.file_type().is_socket() {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{build_request, build_response, parse_request, STATUS_OK};

    fn echo_upper(env: &[u8]) -> Result<Vec<u8>, Error> {
        let c = parse_request(env)?;
        let body = String::from_utf8_lossy(&c.payload).to_uppercase();
        Ok(build_response(STATUS_OK, c.promise_id, body.as_bytes()))
    }

    #[tokio::test]
    async fn round_trip_over_tcp() {
        let srv = Server::listen("127.0.0.1:0", |_| echo_upper).await.unwrap();
        let conn = Conn::connect(srv.addr()).await.unwrap();

        let r = conn.invoke(7, &[], b"hello").await.unwrap();
        assert_eq!(r.status, STATUS_OK);
        assert_eq!(r.body, b"HELLO");
        assert_eq!(r.promise_id, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn round_trip_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!("zap-uds-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("zap.sock");
        let sock = path.to_str().unwrap();

        let srv = Server::listen(sock, |_| echo_upper).await.unwrap();
        let conn = Conn::connect(sock).await.unwrap();

        let r = conn.invoke(1, &[], b"unix").await.unwrap();
        assert_eq!(r.body, b"UNIX");
        srv.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent calls on ONE connection must each get their OWN
    /// answer — correlation is by PromiseID, not by arrival order.
    #[tokio::test]
    async fn correlates_concurrent_calls_by_promise_id() {
        let srv = Server::listen("127.0.0.1:0", |_| echo_upper).await.unwrap();
        let conn = Conn::connect(srv.addr()).await.unwrap();

        let mut tasks = Vec::new();
        for i in 0..32u32 {
            let conn = conn.clone();
            tasks.push(tokio::spawn(async move {
                let body = format!("call-{i}");
                let r = conn.invoke(1, &[], body.as_bytes()).await.unwrap();
                assert_eq!(r.body, body.to_uppercase().as_bytes());
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
    }

    /// Two calls shipped back-to-back where the second pipelines on the
    /// first: the server substitutes the first answer as the second
    /// payload, so the caller never round-trips the intermediate value.
    #[tokio::test]
    async fn pipelines_two_calls_over_one_connection() {
        let srv = Server::listen("127.0.0.1:0", |_| rpc::Pipeliner::new(echo_upper))
            .await
            .unwrap();
        let conn = Conn::connect(srv.addr()).await.unwrap();

        let a = conn.session().next();
        let b = conn.session().next();
        let origin = build_request(&conn.session().origin(a, 1, &[], b"chain"));
        let dependent = build_request(&conn.session().pipeline(b, a, 1, &[], &[]));
        let (ra, rb) = tokio::join!(conn.call(&origin), conn.call(&dependent));

        assert_eq!(ra.unwrap().body, b"CHAIN");
        assert_eq!(rb.unwrap().body, b"CHAIN");
    }

    /// SERVER PUSH: the server calls the client on the connection the
    /// client dialed. A strict request/response handler could never do
    /// this — it can only answer a frame it just received.
    #[tokio::test]
    async fn server_pushes_a_call_to_the_client() {
        let (tx, rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
        let tx = Arc::new(Mutex::new(Some(tx)));

        // On accept, the server keeps the connection and calls the
        // client on it — unprompted.
        let srv = Server::listen("127.0.0.1:0", |conn: Arc<Conn>| {
            tokio::spawn(async move {
                let _ = conn.invoke(9, &[], b"jwks-rotated").await;
            });
            echo_upper
        })
        .await
        .unwrap();

        // The client serves, so it can receive that push.
        let sink = tx.clone();
        let _client = Conn::connect_serve(
            srv.addr(),
            Some(move |env: &[u8]| {
                let c = parse_request(env)?;
                if let Some(tx) = sink.lock().unwrap().take() {
                    let _ = tx.send(c.payload.clone());
                }
                Ok(build_response(STATUS_OK, c.promise_id, b"ack"))
            }),
        )
        .await
        .unwrap();

        let pushed = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .expect("server push must arrive")
            .expect("push channel must deliver");
        assert_eq!(pushed, b"jwks-rotated");
    }

    #[tokio::test]
    async fn a_closed_connection_fails_its_callers() {
        let srv = Server::listen("127.0.0.1:0", |_| echo_upper).await.unwrap();
        let conn = Conn::connect(srv.addr()).await.unwrap();
        conn.close();
        assert!(conn.is_closed());
        assert!(matches!(
            conn.invoke(1, &[], b"x").await,
            Err(Error::Closed)
        ));
    }

    #[tokio::test]
    async fn large_vectored_payload_roundtrip() {
        fn echo_raw(env: &[u8]) -> Result<Vec<u8>, Error> {
            let c = rpc::parse_request_ref(env)?;
            Ok(build_response(STATUS_OK, c.promise_id, c.payload))
        }
        let srv = Server::listen("127.0.0.1:0", |_| echo_raw).await.unwrap();
        let conn = Conn::connect(srv.addr()).await.unwrap();

        let cap = vec![0x42u8; 1024];
        let payload = vec![0x7Au8; 32 * 1024];
        let r = conn.invoke(3, &cap, &payload).await.unwrap();
        assert_eq!(r.status, STATUS_OK);
        assert_eq!(r.body, payload);

        let env = rpc::build_request_parts(3, conn.session().next().id, 0, &cap, &payload);
        let r2 = conn.call(&env).await.unwrap();
        assert_eq!(r2.status, STATUS_OK);
        assert_eq!(r2.body, payload);
    }

    #[tokio::test]
    async fn websocket_tcp_and_unix_support_pipelining_and_server_push() {
        let (push_tx, push_rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
        let push_tx = Arc::new(Mutex::new(Some(push_tx)));

        let srv = Server::listen("ws://127.0.0.1:0", |conn: Arc<Conn>| {
            tokio::spawn(async move {
                let _ = conn.invoke(99, &[], b"ws-server-push").await;
            });
            rpc::Pipeliner::new(echo_upper)
        })
        .await
        .unwrap();

        let sink = push_tx.clone();
        let client = Conn::connect_serve(
            srv.addr(),
            Some(move |env: &[u8]| {
                let c = parse_request(env)?;
                if let Some(tx) = sink.lock().unwrap().take() {
                    let _ = tx.send(c.payload.clone());
                }
                Ok(build_response(STATUS_OK, c.promise_id, b"ack"))
            }),
        )
        .await
        .unwrap();

        // Pipelined call over ws://
        let a = client.session().next();
        let b = client.session().next();
        let origin = build_request(&client.session().origin(a, 1, &[], b"ws-pipe"));
        let dep = build_request(&client.session().pipeline(b, a, 1, &[], &[]));
        let (ra, rb) = tokio::join!(client.call(&origin), client.call(&dep));
        assert_eq!(ra.unwrap().body, b"WS-PIPE");
        assert_eq!(rb.unwrap().body, b"WS-PIPE");

        let pushed = tokio::time::timeout(std::time::Duration::from_secs(5), push_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pushed, b"ws-server-push");
        srv.close();

        // ws+unix://
        #[cfg(unix)]
        {
            let dir = std::env::temp_dir().join(format!("zap-ws-uds-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("zap.ws.sock");
            let url = format!("ws+unix://{}", sock.display());
            let usrv = Server::listen(&url, |_| echo_upper).await.unwrap();
            let uconn = Conn::connect(usrv.addr()).await.unwrap();
            let ur = uconn.invoke(1, b"cap", b"ws-unix").await.unwrap();
            assert_eq!(ur.body, b"WS-UNIX");
            usrv.close();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn refuses_plaintext_zap_scheme_fail_closed() {
        assert!(matches!(
            Conn::connect("zap://api.hanzo.ai").await,
            Err(Error::InvalidAddress(_))
        ));
        assert!(matches!(
            Conn::connect("ZAP://127.0.0.1:9999").await,
            Err(Error::InvalidAddress(_))
        ));
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn pure_pq_mlkem1024_tls13_roundtrip_and_classical_downgrade_refusal() {
        const TEST_KEY_DER: &[u8] = &[
            48, 46, 2, 1, 0, 48, 5, 6, 3, 43, 101, 112, 4, 34, 4, 32, 244, 184, 8, 212, 33, 58,
            121, 109, 174, 202, 146, 64, 213, 254, 82, 3, 62, 175, 92, 69, 183, 131, 125, 141, 123,
            204, 84, 144, 71, 73, 162, 17,
        ];
        const TEST_CERT_DER: &[u8] = &[
            48, 130, 1, 125, 48, 130, 1, 47, 160, 3, 2, 1, 2, 2, 20, 120, 133, 67, 86, 244, 106,
            98, 187, 64, 179, 241, 174, 177, 237, 113, 88, 147, 65, 171, 201, 48, 5, 6, 3, 43, 101,
            112, 48, 20, 49, 18, 48, 16, 6, 3, 85, 4, 3, 12, 9, 108, 111, 99, 97, 108, 104, 111,
            115, 116, 48, 30, 23, 13, 50, 54, 49, 50, 51, 48, 48, 51, 49, 49, 49, 52, 90, 23, 13,
            51, 54, 49, 50, 50, 55, 48, 51, 49, 49, 49, 52, 90, 48, 20, 49, 18, 48, 16, 6, 3, 85,
            4, 3, 12, 9, 108, 111, 99, 97, 108, 104, 111, 115, 116, 48, 42, 48, 5, 6, 3, 43, 101,
            112, 3, 33, 0, 79, 135, 19, 75, 112, 5, 181, 94, 233, 36, 32, 181, 65, 0, 230, 227, 98,
            137, 118, 82, 19, 79, 196, 106, 164, 93, 149, 116, 98, 11, 220, 181, 163, 129, 146, 48,
            129, 143, 48, 29, 6, 3, 85, 29, 14, 4, 22, 4, 20, 239, 18, 165, 86, 99, 150, 234, 140,
            197, 215, 194, 163, 160, 139, 232, 204, 245, 212, 246, 130, 48, 31, 6, 3, 85, 29, 35,
            4, 24, 48, 22, 128, 20, 239, 18, 165, 86, 99, 150, 234, 140, 197, 215, 194, 163, 160,
            139, 232, 204, 245, 212, 246, 130, 48, 12, 6, 3, 85, 29, 19, 1, 1, 255, 4, 2, 48, 0,
            48, 14, 6, 3, 85, 29, 15, 1, 1, 255, 4, 4, 3, 2, 7, 128, 48, 19, 6, 3, 85, 29, 37, 4,
            12, 48, 10, 6, 8, 43, 6, 1, 5, 5, 7, 3, 1, 48, 26, 6, 3, 85, 29, 17, 4, 19, 48, 17,
            130, 9, 108, 111, 99, 97, 108, 104, 111, 115, 116, 135, 4, 127, 0, 0, 1, 48, 5, 6, 3,
            43, 101, 112, 3, 65, 0, 187, 244, 237, 74, 66, 7, 173, 130, 33, 108, 31, 199, 228, 11,
            227, 226, 65, 209, 5, 217, 199, 141, 16, 130, 252, 206, 122, 78, 173, 65, 47, 98, 5,
            76, 231, 34, 18, 218, 33, 32, 223, 77, 253, 237, 32, 111, 75, 20, 135, 83, 124, 226,
            248, 5, 211, 15, 49, 175, 28, 93, 227, 89, 10, 9,
        ];

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls_pki_types::CertificateDer::from(TEST_CERT_DER))
            .unwrap();
        let strict_client_cfg = build_tls_client_config(roots, true).unwrap();
        let groups: Vec<rustls::NamedGroup> = strict_client_cfg
            .crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(groups, vec![rustls::NamedGroup::MLKEM1024]);

        // 1. Pure-PQ MLKEM1024 server accepts strict `zap+pq://` client and exchanges binary ZAP RPC.
        let pq_srv_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(pq_kx::provider(true)))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![rustls_pki_types::CertificateDer::from(TEST_CERT_DER)],
                    rustls_pki_types::PrivatePkcs8KeyDer::from(TEST_KEY_DER).into(),
                )
                .unwrap(),
        );
        let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(pq_srv_cfg);
        let srv_task = tokio::spawn(async move {
            let (tcp, _) = ln.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            assert_eq!(
                tls.get_ref()
                    .1
                    .negotiated_key_exchange_group()
                    .map(|g| g.name()),
                Some(rustls::NamedGroup::MLKEM1024)
            );
            let (rh, wh) = tokio::io::split(tls);
            let mut reader = BufReader::new(rh);
            let mut wh = wh;
            tokio_ws::accept(&mut reader, &mut wh).await.unwrap();
            let mut frame = Vec::new();
            assert_eq!(
                tokio_ws::read_event_into(&mut reader, 1 << 20, &mut frame)
                    .await
                    .unwrap(),
                ws::WsEvent::Binary
            );
            let call = parse_request(&frame).unwrap();
            let reply = build_response(
                STATUS_OK,
                call.promise_id,
                &call.payload.to_ascii_uppercase(),
            );
            tokio_ws::write_server_bin(&mut wh, &reply).await.unwrap();
        });

        let rest = format!("localhost:{}/zap", addr.port());
        let conn = connect_wss_with_config::<fn(&[u8]) -> Result<Vec<u8>, Error>>(
            &rest,
            &[("Authorization", "Bearer hk-pq")],
            true,
            Arc::clone(&strict_client_cfg),
            None,
        )
        .await
        .unwrap();
        let rep = conn.invoke(7, &[], b"pure-pq-zap").await.unwrap();
        assert_eq!(rep.body, b"PURE-PQ-ZAP");
        srv_task.await.unwrap();

        // 2. Classical-only TLS 1.3 server MUST be rejected fail-closed by strict PQ config.
        #[allow(deprecated)]
        let classical_provider = Arc::new(rustls::crypto::ring::default_provider());
        let classical_srv_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(classical_provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![rustls_pki_types::CertificateDer::from(TEST_CERT_DER)],
                    rustls_pki_types::PrivatePkcs8KeyDer::from(TEST_KEY_DER).into(),
                )
                .unwrap(),
        );
        let ln2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = ln2.local_addr().unwrap();
        let acceptor2 = tokio_rustls::TlsAcceptor::from(classical_srv_cfg);
        let srv2 = tokio::spawn(async move {
            if let Ok((tcp, _)) = ln2.accept().await {
                let _ = acceptor2.accept(tcp).await;
            }
        });
        let rest2 = format!("localhost:{}/zap", addr2.port());
        let res = connect_wss_with_config::<fn(&[u8]) -> Result<Vec<u8>, Error>>(
            &rest2,
            &[],
            true,
            strict_client_cfg,
            None,
        )
        .await;
        assert!(
            res.is_err(),
            "strict zap+pq:// must refuse classical TLS 1.3"
        );
        let _ = srv2.await;
    }
}
