# ZAP — Zero-copy Application Protocol (Rust)

[![Open in Hanzo](https://hanzo.app/badges/open-in-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/zap&ref=main&action=open) [![Edit with Hanzo](https://hanzo.app/badges/edit-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/zap&ref=main&action=edit) [![Deploy with Hanzo](https://hanzo.app/badges/deploy-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/zap&ref=main&action=deploy)

Canonical Rust runtime for ZAP, the zero-copy binary RPC protocol across the Hanzo and Lux stacks. Byte-identical with `github.com/zap-proto/go` and `@zap-proto/zap`.

```toml
[dependencies]
zap = { git = "https://factory.hanzo.ai/hanzoai/zap.git" }
```

Zero runtime dependencies when `default-features = false` (`frame`, `codec`, `rpc`, `ws` sync); `default = ["async"]` adds `tokio` Binary WebSocket, Unix, and TCP `transport`.

```rust
use zap::rpc::{build_response, parse_request, STATUS_OK};
use zap::transport::{Conn, Server};

let srv = Server::listen("ws+unix:///run/hanzo/app.sock", |_| {
    |env: &[u8]| {
        let call = parse_request(env)?;
        Ok(build_response(STATUS_OK, call.promise_id, &call.payload))
    }
}).await?;

let conn = Conn::connect(srv.addr()).await?;
let answer = conn.invoke(1, &[], b"ping").await?; // -> b"ping"
```

## Modules

| module | responsibility |
|---|---|
| `frame` | 16-byte `ZAP\0` header (`v1`/`v2`), flags, and self-delimiting I/O |
| `codec` | 8-byte aligned zero-copy segment readers (`Message`, `Object`, `List`) and `Builder` |
| `rpc` | router envelope (`Call`, `Response`), `Session`, and `Pipeliner` promise pipelining |
| `ws` | zero-dep RFC 6455 Binary WebSocket (`OP_BIN = 0x2`, sync + `tokio_ws` async) |
| `transport` | symmetric `Conn::connect` and `Server::listen` (`ws://`, `ws+unix://`, `/path.sock`, `host:port`) |

## Message Header (16 bytes)

```text
Magic       4   "ZAP\0"
Version     2   u16 LE   1 or 2 (RPC envelopes use 2)
Flags       2   u16 LE   compressed / encrypted / signed; high byte = msgType
RootOffset  4   u32 LE   offset to root within the data segment
Size        4   u32 LE   total message size, header included
```

## Transports

- **Binary WebSocket (`ws://host:port/v1/zap`, `ws+unix:///run/hanzo/app.sock`)**: one RFC 6455 `OP_BIN = 0x2` frame carries one `ZAP\0` v2 envelope. Text frames (`OP_TEXT`) are rejected fail-closed.
- **Direct stream (`/run/hanzo/app.sock`, `127.0.0.1:9999`)**: `[u32 LE len][1B dir][envelope]`, matching `github.com/zap-proto/go/transport`.
- **Remote security**: remote hops ride Pure-PQ TLS 1.3 (`MLKEM1024` + `ML-DSA-65`) or Hanzo ZT overlay fabric.

## Verification

```sh
make test
```

## License

MIT.
