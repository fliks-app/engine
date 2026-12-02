//! The events a node emits for the sessions placed on it, relayed on the front's own stream.
//! The front emits `SessionOpened` and `SessionEnded` itself; every other kind, and the events
//! of sessions not currently placed on that node, are dropped. Spec: `docs/spec/nodes.md` P14.
use super::{NodeClient, Shared};
use crate::runtime::Runtime;
use fliks_engine_core::api::{EngineEvent, NodeState};
use http_body_util::BodyExt;
use std::sync::{Arc, Weak};
use std::time::Duration;

/// The longest event block kept while waiting for its end.
const MAX_BLOCK: usize = 1 << 20;

/// Keeps one `GET /v1/events` open on the node while it is up, reconnecting when it drops.
pub(super) async fn run(rt: Weak<Runtime>, shared: Arc<Shared>, client: Arc<NodeClient>) {
    loop {
        let pause = {
            let Some(rt) = rt.upgrade() else { return };
            rt.nodes.pace().poll
        };
        if shared.state() == NodeState::Up
            && let Ok(body) = client.events().await
        {
            shared.set_subscribed(true);
            stream(&rt, &shared, body).await;
            shared.set_subscribed(false);
        }
        // Down or dropped: back as soon as the node is up again, else at the next poll.
        tokio::select! {
            () = shared.up.notified() => {}
            () = tokio::time::sleep(pause.max(Duration::from_millis(50))) => {}
        }
    }
}

async fn stream(rt: &Weak<Runtime>, sh: &Shared, mut body: hyper::body::Incoming) {
    let mut buf: Vec<u8> = vec![];
    loop {
        let idle = match rt.upgrade() {
            Some(rt) => rt.nodes.pace().idle,
            None => return,
        };
        // A node that stays silent (the keep-alive stopped, the machine is gone) or that is no
        // longer up closes the stream: the next `up` opens it again.
        let frame = tokio::select! {
            f = tokio::time::timeout(idle, body.frame()) => match f {
                Ok(Some(Ok(frame))) => frame,
                _ => return,
            },
            () = sh.left.notified() => return,
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        sh.touch();
        buf.extend_from_slice(&data);
        // Blocks end at a blank line; each is decoded whole, so a character split across two
        // frames stays one.
        while let Some(end) = buf.windows(2).position(|w| w == b"\n\n") {
            let block: Vec<u8> = buf.drain(..end + 2).collect();
            if let Some(event) = parse(&String::from_utf8_lossy(&block)) {
                let Some(rt) = rt.upgrade() else { return };
                rt.relay_node_event(&sh.id(), event);
            }
        }
        if buf.len() > MAX_BLOCK {
            buf.clear();
        }
    }
}

/// The `data:` of one SSE block as an event; keep-alive comments and unknown kinds are `None`.
fn parse(block: &str) -> Option<EngineEvent> {
    let data: Vec<&str> = block
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim_start)
        .collect();
    serde_json::from_str(&data.join("\n")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_is_its_data_lines_and_a_keep_alive_is_nothing() {
        let block = "event: SegmentAbandoned\ndata: {\"type\":\"SegmentAbandoned\",\"sessionId\":\"s\",\
                     \"track\":\"video\",\"rung\":\"720p\",\"index\":4,\"waitedMs\":1500.0}\n\n";
        assert!(matches!(
            parse(block),
            Some(EngineEvent::SegmentAbandoned { index: 4, .. })
        ));
        assert!(parse(":\n\n").is_none());
        assert!(parse("data: {\"type\":\"Unknown\"}\n\n").is_none());
    }
}
