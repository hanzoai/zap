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
use tokio::net::{tcp, unix, TcpListener, TcpStream, UnixListener, UnixStream};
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
    Unix(UnixStream),
}

enum TransportRead {
    Tcp(tcp::OwnedReadHalf),
    Unix(unix::OwnedReadHalf),
}

enum TransportWrite {
    Tcp(tcp::OwnedWriteHalf),
    Unix(unix::OwnedWriteHalf),
}

impl TransportStream {
    fn into_split(self) -> (TransportRead, TransportWrite) {
        match self {
            TransportStream::Tcp(s) => {
                let _ = s.set_nodelay(true);
                let (r, w) = s.into_split();
                (TransportRead::Tcp(r), TransportWrite::Tcp(w))
            }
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
            TransportRead::Unix(r) => Pin::new(r).poll_read(cx, buf),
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
            TransportWrite::Unix(w) => Pin::new(w).poll_write(cx, buf),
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
            TransportWrite::Unix(w) => Pin::new(w).poll_write_vectored(cx, bufs),
        }
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        match self {
            TransportWrite::Tcp(w) => w.is_write_vectored(),
            TransportWrite::Unix(w) => w.is_write_vectored(),
        }
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportWrite::Tcp(w) => Pin::new(w).poll_flush(cx),
            TransportWrite::Unix(w) => Pin::new(w).poll_flush(cx),
        }
    }

    #[inline]
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TransportWrite::Tcp(w) => Pin::new(w).poll_shutdown(cx),
            TransportWrite::Unix(w) => Pin::new(w).poll_shutdown(cx),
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
    /// A path (`/run/hanzo/app.sock`) is a Unix socket; anything else
    /// is `host:port`.
    pub async fn connect(addr: &str) -> Result<Arc<Conn>, Error> {
        Self::connect_serve(addr, None::<NoDispatch>).await
    }

    /// [`Conn::connect`] plus an inbound [`Dispatch`], for a peer that
    /// both calls and serves over one socket.
    ///
    /// This is the client half of SERVER PUSH: the server calls back
    /// over the same connection and this dispatcher answers, so a
    /// subscription notice needs no second wire and no second protocol.
    pub async fn connect_serve<D: Dispatch>(
        addr: &str,
        dispatch: Option<D>,
    ) -> Result<Arc<Conn>, Error> {
        if let Some(rest) = addr.strip_prefix("ws+unix://") {
            let s = UnixStream::connect(rest).await?;
            let (rh, mut wh) = s.into_split();
            let mut reader = BufReader::with_capacity(READ_BUF_CAP, TransportRead::Unix(rh));
            tokio_ws::connect_handshake(
                &mut reader,
                &mut wh,
                "localhost",
                "/v1/ws",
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
        if let Some(rest) = addr.strip_prefix("ws://") {
            let (host_port, path) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, "/v1/ws"),
            };
            let s = TcpStream::connect(host_port).await?;
            let _ = s.set_nodelay(true);
            let (rh, mut wh) = s.into_split();
            let mut reader = BufReader::with_capacity(READ_BUF_CAP, TransportRead::Tcp(rh));
            tokio_ws::connect_handshake(
                &mut reader,
                &mut wh,
                host_port,
                path,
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

        let stream = if is_path(addr) {
            TransportStream::Unix(UnixStream::connect(addr).await?)
        } else {
            TransportStream::Tcp(TcpStream::connect(addr).await?)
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

/// A filesystem path is a Unix socket; anything else is `host:port`.
/// The same rule the Go plane and `zip` use, so an address means the
/// same thing everywhere.
fn is_path(addr: &str) -> bool {
    addr.starts_with('/') || addr.starts_with("./") || addr.starts_with("../")
}

/// Remove `path` only if it exists AND is a socket, so a crashed
/// predecessor's inode cannot block the bind — and a misconfigured
/// address can never delete a real file.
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
