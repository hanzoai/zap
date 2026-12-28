//! ZAP — the Zero-copy Application Protocol, in Rust.
//!
//! A little-endian binary format used for service-to-service
//! communication across the Hanzo / Lux stacks. Byte-identical with
//! the Go reference (`github.com/zap-proto/go`) and the TypeScript
//! reference (`@zap-proto/zap`); `tests/conformance.rs` pins Go's
//! verbatim output as the assertion.
//!
//! ## Layers
//!
//! | module | responsibility |
//! |---|---|
//! | [`frame`] | the 16-byte message header and self-delimiting message I/O |
//! | [`codec`] | the data segment — zero-copy readers and builder |
//! | [`rpc`] | the call envelope (method / promise / capability) and promise pipelining |
//! | [`ws`] | zero-dep RFC 6455 Binary WebSocket (`OP_BIN = 0x2`) framing |
//! | [`transport`] | connections: [`transport::Conn::connect`], [`transport::Server::listen`] |
//!
//! ## Example
//!
//! ```no_run
//! use zap::rpc::{build_response, parse_request, STATUS_OK};
//! use zap::transport::{Conn, Server};
//!
//! # async fn demo() -> Result<(), zap::Error> {
//! let srv = Server::listen("ws+unix:///run/hanzo/app.sock", |_| {
//!     |env: &[u8]| {
//!         let call = parse_request(env)?;
//!         Ok(build_response(STATUS_OK, call.promise_id, &call.payload))
//!     }
//! })
//! .await?;
//!
//! let conn = Conn::connect(srv.addr()).await?;
//! let answer = conn.invoke(1, &[], b"ping").await?;
//! assert_eq!(answer.body, b"ping");
//! # Ok(()) }
//! ```

pub mod codec;
pub mod frame;
pub mod msg;
pub mod rpc;
pub mod schema;
#[cfg(feature = "async")]
pub mod transport;
pub mod ws;

pub use codec::{Builder, List, Message, Object};
pub use frame::{read_frame, write_frame};
pub use frame::{Error, Flags, Header, HEADER_SIZE, MAGIC, MAX_SIZE, VERSION, VERSION2};

/// Generated bindings produced by `zapc` (`../zapc-rs`) at build time
/// from `schema/zap.zap`.
pub mod proto {
    pub use super::schema::*;
}
