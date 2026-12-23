//! Its own binary: `http_proxy` is read from the process environment.

mod runtime_common;

use fliks_engine_core::api::HwAccel;
use runtime_common::*;
use serde_json::json;

#[tokio::test]
async fn under_http_proxy_an_unvetted_upstream_is_ffmpegs_own() {
    // SAFETY: set before any thread of this binary reads the environment.
    unsafe { std::env::set_var("http_proxy", "http://127.0.0.1:9") };
    let fake = fake("live");
    let cpu = host(HwAccel::None, "/dev/dri/renderD128", "signal");
    let e = engine_with_tools(cpu, &fake, &fake, &fake, json!({})).await;
    let url = "http://tuner.test/live.ts";
    let req = json!({ "channelId": "1", "capacityToken": "t", "caps": {}, "upstreams": [
        { "url": url, "probedVideoCodec": "h264", "probedContainer": "mpegts" }] });
    let r = e.control("POST", "/v1/live", Some(req)).await;
    assert_eq!(r.status, 200, "{}", r.text());
    let argv = std::fs::read_dir(e.root.join("live"))
        .unwrap()
        .map(|d| std::fs::read_to_string(d.unwrap().path().join("argv.log")).unwrap())
        .collect::<String>();
    assert!(argv.contains(url), "{argv}");
}
