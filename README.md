# ZAP — Zero-copy Application Protocol (Rust)

[![Open in Hanzo](https://hanzo.app/badges/open-in-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/zap&ref=main&action=open) [![Edit with Hanzo](https://hanzo.app/badges/edit-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/zap&ref=main&action=edit) [![Deploy with Hanzo](https://hanzo.app/badges/deploy-with-hanzo.svg)](https://hanzo.app/dev/open?repo=github.com/hanzoai/zap&ref=main&action=deploy)

**[Website](https://hanzo.ai/zap)** · **[Documentation](https://docs.hanzo.ai/docs/zap)** · **[Hanzo Platform](https://platform.hanzo.ai)**

Canonical Rust runtime for ZAP, the zero-copy binary RPC protocol across the Hanzo and Lux stacks. Byte-identical with `github.com/zap-proto/go` and `@zap-proto/zap`.

```toml
[dependencies]
zap = { git = "https://factory.hanzo.ai/hanzoai/zap.git" }
```

Zero runtime dependencies when `default-features = false` (`frame`, `codec`, `rpc`, `ws` sync); `default = ["async", "tls"]` adds `tokio` Binary WebSocket, Unix, TCP, and pure-Rust FIPS 203 `MLKEM1024` TLS 1.3 `transport`.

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
| `transport` | symmetric `Conn::connect` and `Server::listen` (`zap+pq://`, `wss://`, `ws+unix://`, `zap+unix://`, `/path.sock`, `host:port`) |

## Message Header (16 bytes)

```text
Magic       4   "ZAP\0"
Version     2   u16 LE   1 or 2 (RPC envelopes use 2)
Flags       2   u16 LE   compressed / encrypted / signed; high byte = msgType
RootOffset  4   u32 LE   offset to root within the data segment
Size        4   u32 LE   total message size, header included
```

## Pure-PQ ZAP & `.zt` Fabric

- **Strict Pure-PQ TLS 1.3 (`zap+pq://host[:port][/path]`)**: Enforces pure-Rust FIPS 203 `MLKEM1024` (`NamedGroup::MLKEM1024`, `0x0202`) key exchange and FIPS 204 `ML-DSA-65` mTLS anchored to the native Hanzo Root CA (`/etc/hanzo/pki/ca.crt`). Classical TLS 1.3 handshakes and plaintext `zap://` remote dials are rejected fail-closed.
- **Binary WebSocket (`wss://host:port/v1/zap`, `ws+unix:///run/hanzo/app.sock`)**: One RFC 6455 `OP_BIN = 0x2` frame carries one `ZAP\0` v2 envelope (`wss://` negotiates `MLKEM1024`; `OP_TEXT` frames are rejected fail-closed).
- **Local & MicroVM Streams (`zap+unix://`, `zap+vsock://`)**: Direct host-private Unix domain sockets (`zap+unix:///run/hanzo/app.sock`) and microVM guest `zap+vsock://` channels use `[u32 LE len][1B dir][envelope]` framing byte-identical with `github.com/zap-proto/go/transport`.
- **`.zt` Internal Service Identity (`*.zt`)**: Canonical zero-copy Pure-PQ ZAP (`:9999`, zero port numbers in config; local UDS on same host) across the Hanzo ZT overlay (`zap://api.hanzo.zt`, `zap://kv.zt`, `zap://s3.zt`, `zap://pubsub.zt`, `zap://base.zt`, `zap://vm.zt`). Legacy per-service ports (`:9182`, `:2380`, `:9631`, `:19653`) are retired per HIP-1528.

## Verification

```sh
make test
```

## Documentation & Platform

- **Product**: [hanzo.ai/zap](https://hanzo.ai/zap)
- **Docs**: [docs.hanzo.ai/docs/zap](https://docs.hanzo.ai/docs/zap)
- **Console**: [platform.hanzo.ai](https://platform.hanzo.ai)

## License

MIT. See [LICENSE](LICENSE).

---

Hanzo AI, Inc. · San Francisco, CA · https://hanzo.ai
