//! Pinned sessions of a lost node: what a relocating session remembers and the init digests the
//! guard compares. Spec: `docs/spec/nodes.md` P17.
use super::NodeRef;
use fliks_engine_core::api::HwAccel;

/// A pinned session waiting to be placed again under its own sid.
#[derive(Debug, Clone)]
pub struct Relocation {
    /// The node it ran on (counted against it meanwhile); `None`: the front ran it, `only` moved it.
    pub last: Option<NodeRef>,
    /// The lost node's instance when the session was last attached to it: the same instance
    /// still holding the session re-attaches it.
    pub instance: Option<String>,
    pub lost_hw: HwAccel,
    pub last_attempt_ms: Option<i64>,
    /// A placement try is running: the next round waits for it.
    pub in_flight: bool,
    /// The source bearer of the `none` node being tried, so its reads are granted from the open.
    pub input_token: Option<String>,
}

/// The guard's key of an init: its rendition (`720p`, `remux`, `audio-1`) and file name.
pub(crate) fn init_key(rendition: &str, init: &str) -> String {
    format!("{rendition}|{init}")
}

pub(crate) fn split_key(key: &str) -> (&str, &str) {
    key.split_once('|').unwrap_or((key, "init.mp4"))
}

/// The data-plane path of an init (`key`) of file `id`.
pub(crate) fn init_path(id: u32, key: &str) -> String {
    let (rendition, init) = split_key(key);
    match rendition.strip_prefix("audio-") {
        Some(idx) => format!("/api/stream/{id}/audio/{idx}/{init}"),
        None => format!("/api/stream/{id}/{rendition}/{init}"),
    }
}

/// The sha256 of the init as served.
pub(crate) fn digest(bytes: &[u8]) -> String {
    crate::http_client::hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_names_the_rendition_and_the_init_and_gives_its_path() {
        let k = init_key("720p", "init.mp4");
        assert_eq!(split_key(&k), ("720p", "init.mp4"));
        assert_eq!(init_path(7, &k), "/api/stream/7/720p/init.mp4");
        let a = init_key("audio-2", "init_1.mp4");
        assert_eq!(init_path(7, &a), "/api/stream/7/audio/2/init_1.mp4");
        assert_eq!(
            init_path(7, &init_key("remux", "init.mp4")),
            "/api/stream/7/remux/init.mp4"
        );
    }

    #[test]
    fn a_digest_is_the_hex_sha256() {
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
