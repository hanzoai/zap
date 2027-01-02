# LLM.md — hanzoai/zap

Canonical Rust runtime and schema compiler for ZAP (`ZAP\0` v1/v2):

- `rust/` — crate `zap` (`1.1.0`):
  - `frame`: 16-byte `ZAP\0` header (`VERSION=1`, `VERSION2=2`), `Flags`, `Error`, `read_frame`, `write_frame`.
  - `codec`: zero-copy 8-byte aligned data-segment readers (`Message`, `Object`, `List`) and `Builder`.
  - `rpc`: router call/response envelopes (`MSG_TYPE_ROUTER_BASE = 200`), zero-copy `CallRef`/`ResponseRef`, `Session` (`new` client `1..`, `new_server` server-push `0x8000_0001..`), and `Pipeliner`.
  - `ws`: `#![forbid(unsafe_code)]` zero-dependency RFC 6455 Binary WebSocket (`OP_BIN = 0x2`) framing + `tokio_ws` async helpers.
  - `transport` (`feature = "async"`, default): symmetric `Conn` and `Server` supporting `ws://`, `ws+unix://`, Unix domain sockets, and TCP (`:9999`), with promise pipelining and server push.
- `zapc-rs/` — crate `zapc` (`1.0.0`): zero-capnp `.zap` schema compiler invoked by `rust/build.rs`.

## Features

- `default = ["async"]`: enables `tokio` + `async-trait` (`transport`, `rpc::Dispatch`, `rpc::Pipeliner`, `ws::tokio_ws`).
- `default-features = false`: zero runtime dependencies (`std` only) for synchronous consumers (`hanzo-vm` `vm-proto`).

## Conformance & Tests

- `rust/tests/conformance.rs`: verbatim golden hex from `github.com/zap-proto/go@v1.8.2` (`rpc.BuildRequest` / `rpc.BuildResponse`).
- `rust/tests/interop.rs`: live cross-language test against `interop/main.go` when Go workspace is present.
- Run all checks: `cargo fmt --all -- --check && cargo check -p zap --no-default-features && cargo test --lib --tests && cargo test --doc`.

## Canonical Standards (HIP-1528)

- **Naming:** Plain CS/systems nouns only (`db`, `lease`, `id`, `idempotency`, `redact`, `geo`, `meter`, `drain`, `rpc`, `cluster`, `testutil`). Never invent poetic or thesaurus-Latin identifiers (`locus`, `tenure`, `mint`, `once`, `scrub`, `locate`, `supply`, `plane`, `coord`, `kit`, `seam`, `wire`, `forge`).
- **Endpoints & Transport:** First-party HTTP routes use `/v1/` only (including `/v1/machines`; never `/api/`). Native binary traffic runs over unified Pure-PQ mTLS 1.3 ZAP (`:9999`, `zap://<host>.zt` with no port numbers in config) and ZAP over UDS locally — zero legacy ports (`:9182`, `:2380`, `:9631`, `:19653`).
- **Stack & Coordination:** TypeScript (`.ts`/`.tsx`) with `bun`, Python with `uv`. Coordinate multi-agent work through `hanzo-mcp` (`memory`, `tracker`, `agent`, `think`, `research`).
- **Git Hosting:** Hanzo Factory (`git@git.zt` / `https://factory.hanzo.ai`) is canonical for pushes, PRs, issues, releases, and CI — never push to GitHub. Keep private org references and internal hostnames out of OSS repos.
- **Project Memory:** `LLM.md` is the only tracked memory file; `CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, and `QWEN.md` are gitignored local symlinks to `LLM.md`.
