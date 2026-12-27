//! Allocation, latency, and throughput harness for `zapwire`.
//!
//! Measures exact ns/op, B/op, allocs/op, and throughput across every
//! ZAP layer: codec Builder/Reader, RPC envelopes, Pipeliner, schema
//! Writer/Reader, and real TCP/Unix-socket Transport round trips.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use zapwire::codec::{Builder, Message};
use zapwire::rpc::{self, Call, Dispatch, Pipeliner, STATUS_OK};
use zapwire::schema::{keys_snapshot, keys_subscribe};
use zapwire::transport::{Conn, Server};
use zapwire::WireError;

struct CountingAlloc;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn reset_alloc() {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
}

fn read_alloc() -> (u64, u64) {
    (
        ALLOC_COUNT.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
    )
}

struct Row {
    name: &'static str,
    iters: u64,
    elapsed: Duration,
    allocs: u64,
    bytes: u64,
    payload_bytes: usize,
}

impl Row {
    fn print(&self) {
        let ns_op = self.elapsed.as_nanos() as f64 / self.iters as f64;
        let allocs_op = self.allocs as f64 / self.iters as f64;
        let bytes_op = self.bytes as f64 / self.iters as f64;
        let ops_sec = self.iters as f64 / self.elapsed.as_secs_f64();
        if self.payload_bytes > 0 {
            let mb_sec = (self.iters as f64 * self.payload_bytes as f64)
                / (1024.0 * 1024.0)
                / self.elapsed.as_secs_f64();
            println!(
                "{:<36} {:>10.1} ns/op  {:>8.1} B/op  {:>6.2} allocs/op  {:>10.0} ops/s  {:>8.1} MiB/s",
                self.name, ns_op, bytes_op, allocs_op, ops_sec, mb_sec
            );
        } else {
            println!(
                "{:<36} {:>10.1} ns/op  {:>8.1} B/op  {:>6.2} allocs/op  {:>10.0} ops/s",
                self.name, ns_op, bytes_op, allocs_op, ops_sec
            );
        }
    }
}

fn bench_sync<F: FnMut()>(name: &'static str, iters: u64, payload_bytes: usize, mut f: F) {
    // Warmup
    let warmup = (iters / 10).clamp(100, 10_000);
    for _ in 0..warmup {
        f();
    }
    reset_alloc();
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = t0.elapsed();
    let (allocs, bytes) = read_alloc();
    Row {
        name,
        iters,
        elapsed,
        allocs,
        bytes,
        payload_bytes,
    }
    .print();
}

fn echo_fast(env: &[u8]) -> Result<Vec<u8>, WireError> {
    let c = rpc::parse_request(env)?;
    Ok(rpc::build_response(STATUS_OK, c.promise_id, &c.payload))
}

fn main() {
    println!("=== zapwire allocation & latency benchmark ===");

    let payload_64 = vec![0xABu8; 64];
    let payload_4k = vec![0xCDu8; 4096];
    let cap_32 = vec![0x11u8; 32];
    let jwks = include_bytes!("./fixtures_jwks.json");

    // 1. Codec Builder + Message parse/read
    bench_sync("codec/builder_64b", 500_000, 64, || {
        let mut b = Builder::new(128);
        {
            let mut ob = b.object(24);
            ob.set_u32(0, 7);
            ob.set_u64(8, 42);
            ob.set_bytes(16, black_box(&payload_64));
            ob.finish_as_root();
        }
        black_box(b.finish());
    });

    bench_sync("codec/builder_4k", 200_000, 4096, || {
        let mut b = Builder::new(4096 + 64);
        {
            let mut ob = b.object(24);
            ob.set_u32(0, 7);
            ob.set_u64(8, 42);
            ob.set_bytes(16, black_box(&payload_4k));
            ob.finish_as_root();
        }
        black_box(b.finish());
    });

    let built_4k = {
        let mut b = Builder::new(4096 + 64);
        {
            let mut ob = b.object(24);
            ob.set_u32(0, 7);
            ob.set_u64(8, 42);
            ob.set_bytes(16, &payload_4k);
            ob.finish_as_root();
        }
        b.finish()
    };
    bench_sync("codec/parse_and_read_4k", 2_000_000, 4096, || {
        let m = Message::parse(black_box(&built_4k)).unwrap();
        let r = m.root();
        black_box((r.u32(0), r.u64(8), r.bytes(16).len()));
    });

    // 2. RPC envelope build / parse
    let call_64 = Call {
        method: 7,
        promise_id: 1,
        target: 0,
        cap: cap_32.clone(),
        payload: payload_64.clone(),
    };
    let call_4k = Call {
        method: 7,
        promise_id: 1,
        target: 0,
        cap: cap_32.clone(),
        payload: payload_4k.clone(),
    };
    let req_64_bytes = rpc::build_request(&call_64);
    let req_4k_bytes = rpc::build_request(&call_4k);
    let resp_64_bytes = rpc::build_response(STATUS_OK, 1, &payload_64);
    let resp_4k_bytes = rpc::build_response(STATUS_OK, 1, &payload_4k);

    bench_sync("rpc/build_request_64b", 500_000, 64, || {
        black_box(rpc::build_request(black_box(&call_64)));
    });
    bench_sync("rpc/build_request_4k", 200_000, 4096, || {
        black_box(rpc::build_request(black_box(&call_4k)));
    });
    bench_sync("rpc/parse_request_64b", 500_000, 64, || {
        black_box(rpc::parse_request(black_box(&req_64_bytes)).unwrap());
    });
    bench_sync("rpc/parse_request_4k", 200_000, 4096, || {
        black_box(rpc::parse_request(black_box(&req_4k_bytes)).unwrap());
    });
    bench_sync("rpc/build_response_64b", 500_000, 64, || {
        black_box(rpc::build_response(STATUS_OK, 1, black_box(&payload_64)));
    });
    bench_sync("rpc/build_response_4k", 200_000, 4096, || {
        black_box(rpc::build_response(STATUS_OK, 1, black_box(&payload_4k)));
    });
    bench_sync("rpc/parse_response_64b", 500_000, 64, || {
        black_box(rpc::parse_response(black_box(&resp_64_bytes)).unwrap());
    });
    bench_sync("rpc/parse_response_4k", 200_000, 4096, || {
        black_box(rpc::parse_response(black_box(&resp_4k_bytes)).unwrap());
    });

    // 3. Schema Writer (pre-constructed, isolates to_bytes) & Reader
    let sub_writer = keys_subscribe::Writer {
        application: "hanzo".to_string(),
        cursor: 42,
    };
    let snap_writer = keys_snapshot::Writer {
        application: "hanzo".to_string(),
        seq: 1,
        jwks_json: jwks.to_vec(),
    };
    let sub_bytes = sub_writer.to_bytes();
    bench_sync("schema/keys_subscribe_to_bytes", 1_000_000, 0, || {
        black_box(sub_writer.to_bytes());
    });
    bench_sync("schema/keys_subscribe_decode", 2_000_000, 0, || {
        let r = keys_subscribe::Reader::from_slice(black_box(&sub_bytes)).unwrap();
        black_box((r.application(), r.cursor()));
    });
    bench_sync(
        "schema/keys_snapshot_2k_to_bytes",
        500_000,
        jwks.len(),
        || {
            black_box(snap_writer.to_bytes());
        },
    );

    // 4. Async benchmarks: Pipeliner + Transport (TCP & UDS, unary & concurrent)
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        // 4a. Pipeliner direct dispatch (64B)
        let pipeliner = Pipeliner::new(echo_fast);
        let origin_env = rpc::build_request(&Call {
            method: 1,
            promise_id: 1,
            target: 0,
            cap: Vec::new(),
            payload: payload_64.clone(),
        });
        for _ in 0..500 {
            let _ = pipeliner.dispatch(&origin_env).await.unwrap();
        }
        let iters = 50_000u64;
        reset_alloc();
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(pipeliner.dispatch(black_box(&origin_env)).await.unwrap());
        }
        let elapsed = t0.elapsed();
        let (allocs, bytes) = read_alloc();
        Row {
            name: "rpc/pipeliner_direct_64b",
            iters,
            elapsed,
            allocs,
            bytes,
            payload_bytes: 64,
        }
        .print();

        // 4b. Transport UDS unary RTT (64B)
        let dir = std::env::temp_dir().join(format!("zap-bench-uds-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bench.sock");
        let sock_str = sock.to_str().unwrap().to_string();

        let uds_srv = Server::listen(&sock_str, |_| echo_fast).await.unwrap();
        let uds_conn = Conn::connect(&sock_str).await.unwrap();

        for _ in 0..200 {
            let _ = uds_conn.invoke(1, &[], &payload_64).await.unwrap();
        }
        let iters = 5_000u64;
        reset_alloc();
        let t0 = Instant::now();
        for _ in 0..iters {
            let r = uds_conn
                .invoke(1, &[], black_box(&payload_64))
                .await
                .unwrap();
            black_box(r);
        }
        let elapsed = t0.elapsed();
        let (allocs, bytes) = read_alloc();
        Row {
            name: "transport/uds_rtt_64b",
            iters,
            elapsed,
            allocs,
            bytes,
            payload_bytes: 64,
        }
        .print();

        // 4c. Transport UDS concurrent 32 callers (64B)
        let per_task = 400u64;
        let conc = 32u64;
        let total_calls = per_task * conc;
        reset_alloc();
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(conc as usize);
        for _ in 0..conc {
            let conn = uds_conn.clone();
            let p = payload_64.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..per_task {
                    let r = conn.invoke(1, &[], &p).await.unwrap();
                    black_box(r);
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let elapsed = t0.elapsed();
        let (allocs, bytes) = read_alloc();
        Row {
            name: "transport/uds_conc32_64b",
            iters: total_calls,
            elapsed,
            allocs,
            bytes,
            payload_bytes: 64,
        }
        .print();

        // 4d. Transport UDS concurrent 32 callers (4 KiB)
        let per_task_4k = 200u64;
        let total_calls_4k = per_task_4k * conc;
        reset_alloc();
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(conc as usize);
        for _ in 0..conc {
            let conn = uds_conn.clone();
            let p = payload_4k.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..per_task_4k {
                    let r = conn.invoke(1, &[], &p).await.unwrap();
                    black_box(r);
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let elapsed = t0.elapsed();
        let (allocs, bytes) = read_alloc();
        Row {
            name: "transport/uds_conc32_4k",
            iters: total_calls_4k,
            elapsed,
            allocs,
            bytes,
            payload_bytes: 4096,
        }
        .print();

        uds_conn.close();
        uds_srv.close();
        let _ = std::fs::remove_dir_all(&dir);

        // 4e. Transport TCP unary RTT (64B)
        let tcp_srv = Server::listen("127.0.0.1:0", |_| echo_fast).await.unwrap();
        let tcp_conn = Conn::connect(tcp_srv.addr()).await.unwrap();

        for _ in 0..200 {
            let _ = tcp_conn.invoke(1, &[], &payload_64).await.unwrap();
        }
        let iters = 5_000u64;
        reset_alloc();
        let t0 = Instant::now();
        for _ in 0..iters {
            let r = tcp_conn
                .invoke(1, &[], black_box(&payload_64))
                .await
                .unwrap();
            black_box(r);
        }
        let elapsed = t0.elapsed();
        let (allocs, bytes) = read_alloc();
        Row {
            name: "transport/tcp_rtt_64b",
            iters,
            elapsed,
            allocs,
            bytes,
            payload_bytes: 64,
        }
        .print();

        // 4f. Transport TCP concurrent 32 callers (4 KiB)
        reset_alloc();
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(conc as usize);
        for _ in 0..conc {
            let conn = tcp_conn.clone();
            let p = payload_4k.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..per_task_4k {
                    let r = conn.invoke(1, &[], &p).await.unwrap();
                    black_box(r);
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let elapsed = t0.elapsed();
        let (allocs, bytes) = read_alloc();
        Row {
            name: "transport/tcp_conc32_4k",
            iters: total_calls_4k,
            elapsed,
            allocs,
            bytes,
            payload_bytes: 4096,
        }
        .print();

        tcp_conn.close();
        tcp_srv.close();
    });
}
