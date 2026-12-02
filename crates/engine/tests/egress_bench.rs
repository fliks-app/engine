//! Throughput of the data plane, to compare the engine with and without the media egress layer
//! (`tools/egress-bench.sh`). Ignored: it measures, it asserts nothing.
//! `cargo test --release --test egress_bench -- --ignored --nocapture`
#![cfg(unix)]
mod runtime_common;
use axum::body::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use runtime_common::*;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type Http = Client<hyper_util::client::legacy::connect::HttpConnector, Empty<Bytes>>;

fn cpu_seconds() -> f64 {
    let mut u = unsafe { std::mem::zeroed::<libc::rusage>() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    s(u.ru_utime) + s(u.ru_stime)
}

/// One GET drained into nothing; its body length.
async fn drain(c: &Http, url: &str, range: Option<&str>) -> u64 {
    let mut req = axum::http::Request::get(url);
    if let Some(r) = range {
        req = req.header("range", r);
    }
    let mut body = c
        .request(req.body(Empty::new()).unwrap())
        .await
        .unwrap()
        .into_body();
    let mut n = 0;
    while let Some(f) = body.frame().await {
        n += f.unwrap().into_data().map_or(0, |d| d.len() as u64);
    }
    n
}

/// `streams` loops of `url` for `secs`: (requests, bytes, process cpu seconds) of the window.
async fn run(url: &str, streams: usize, secs: f64) -> (u64, u64, f64) {
    let c: Http = Client::builder(TokioExecutor::new()).build_http();
    let (reqs, bytes) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let end = Instant::now() + Duration::from_secs_f64(secs);
    let cpu = cpu_seconds();
    let tasks: Vec<_> = (0..streams)
        .map(|_| {
            let (c, url, reqs, bytes) = (c.clone(), url.to_string(), reqs.clone(), bytes.clone());
            tokio::spawn(async move {
                while Instant::now() < end {
                    let n = drain(&c, &url, None).await;
                    reqs.fetch_add(1, Ordering::Relaxed);
                    bytes.fetch_add(n, Ordering::Relaxed);
                }
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    (
        reqs.load(Ordering::Relaxed),
        bytes.load(Ordering::Relaxed),
        cpu_seconds() - cpu,
    )
}

fn report(variant: &str, workload: &str, streams: usize, secs: f64, r: (u64, u64, f64)) {
    let (reqs, bytes, cpu) = r;
    let gb = bytes as f64 / 1e9;
    println!(
        "BENCH {}",
        json!({
            "variant": variant, "workload": workload, "streams": streams,
            "mbPerS": (bytes as f64 / 1e6 / secs).round(),
            "reqPerS": (reqs as f64 / secs).round(),
            "cpuSPerGb": (cpu / gb * 1000.0).round() / 1000.0,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark"]
async fn egress_layer_throughput() {
    let variant = std::env::var("BENCH_VARIANT").unwrap_or_else(|_| "layer".into());
    let secs: f64 = std::env::var("BENCH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5.0);
    let e = engine().await;
    e.stub.grant("alice-jwt", "alice");

    // Direct play: a 64 MiB file read whole, the page cache serving it.
    let big = e.root.join("big.mkv");
    std::fs::write(&big, vec![7u8; 64 << 20]).unwrap();
    e.stub.file(1, &big);
    let direct = format!("{}/api/stream/1?token=alice-jwt", e.base);

    // fMP4: one transcoded segment of a real clip, served from the cache once it is there.
    let clip = h264_clip(10);
    e.stub.file(2, &clip);
    let info = e.probe(2, &clip).await;
    let open = e.open(2, &clip, &info, "alice", json!({})).await;
    let sid = open["sessionId"].as_str().unwrap();
    let seg = format!(
        "{}/api/stream/2/720p/seg-0000.m4s?sid={sid}&token=alice-jwt",
        e.base
    );
    let c: Http = Client::builder(TokioExecutor::new()).build_http();
    let mut size = 0;
    for _ in 0..30 {
        size = drain(&c, &seg, None).await;
        if size > 1000 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(size > 1000, "no segment");
    println!("BENCH-INFO segment bytes {size}");

    for (workload, url) in [("direct", &direct), ("fmp4", &seg)] {
        for streams in [1, 8] {
            run(url, streams, 1.0).await;
            let r = run(url, streams, secs).await;
            report(&variant, workload, streams, secs, r);
        }
    }
    e.rt.shutdown().await;
}
