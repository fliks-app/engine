//! Per-owner stream limits: devices and transcodes. Pure; the runtime feeds it the live sessions.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use utoipa::ToSchema;

/// One live session of an owner, as the limits see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerStream {
    pub sid: String,
    pub device_key: Option<String>,
    pub pinned: bool,
    pub opened_at_ms: i64,
    pub transcoding: bool,
}

/// A session counted against `ownerLimit`, as the refusal lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OwnerSession {
    pub sid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    pub opened_at: i64,
}

/// The stream a session is: its device, else itself.
fn stream_of<'a>(device_key: Option<&'a str>, sid: &'a str) -> (bool, &'a str) {
    match device_key {
        Some(k) => (true, k),
        None => (false, sid),
    }
}

fn distinct(streams: &[&OwnerStream]) -> usize {
    streams
        .iter()
        .map(|s| stream_of(s.device_key.as_deref(), &s.sid))
        .collect::<HashSet<_>>()
        .len()
}

/// A new streaming session on `device_key` (`None`: a device of its own) against `limit` devices.
/// Pinned sessions are not counted. `Err` lists the counted sessions, oldest first.
pub fn check_devices(
    live: &[OwnerStream],
    device_key: Option<&str>,
    limit: u32,
) -> Result<(), Vec<OwnerSession>> {
    let counted: Vec<&OwnerStream> = live.iter().filter(|s| !s.pinned).collect();
    let joins =
        device_key.is_some_and(|k| counted.iter().any(|s| s.device_key.as_deref() == Some(k)));
    if joins || distinct(&counted) < limit as usize {
        return Ok(());
    }
    let mut sessions: Vec<OwnerSession> = counted
        .iter()
        .map(|s| OwnerSession {
            sid: s.sid.clone(),
            device_key: s.device_key.clone(),
            opened_at: s.opened_at_ms,
        })
        .collect();
    sessions.sort_by_key(|s| s.opened_at);
    Err(sessions)
}

/// Whether a session that transcodes fits `limit`: pinned sessions count one each, the others once
/// per device, and the new session's own device adds nothing.
pub fn transcode_fits(
    live: &[OwnerStream],
    device_key: Option<&str>,
    pinned: bool,
    limit: u32,
) -> bool {
    let running: Vec<&OwnerStream> = live.iter().filter(|s| s.transcoding).collect();
    let joins = !pinned
        && device_key.is_some_and(|k| {
            running
                .iter()
                .any(|s| !s.pinned && s.device_key.as_deref() == Some(k))
        });
    joins || distinct_transcodes(&running) < limit as usize
}

fn distinct_transcodes(running: &[&OwnerStream]) -> usize {
    running
        .iter()
        .map(|s| {
            if s.pinned {
                (false, s.sid.as_str())
            } else {
                stream_of(s.device_key.as_deref(), &s.sid)
            }
        })
        .collect::<HashSet<_>>()
        .len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(sid: &str, key: Option<&str>) -> OwnerStream {
        OwnerStream {
            sid: sid.into(),
            device_key: key.map(Into::into),
            pinned: false,
            opened_at_ms: 0,
            transcoding: false,
        }
    }

    #[test]
    fn a_device_counts_once_and_a_keyless_session_is_its_own() {
        let live = [s("a", Some("tv")), s("b", Some("tv")), s("c", None)];
        assert!(check_devices(&live, Some("tv"), 2).is_ok());
        assert!(check_devices(&live, Some("phone"), 2).is_err());
        assert!(check_devices(&live, Some("phone"), 3).is_ok());
        assert!(check_devices(&live, None, 2).is_err());
        assert!(check_devices(&[], None, 0).is_err());
    }

    #[test]
    fn pinned_sessions_are_not_devices_and_the_refusal_lists_the_rest() {
        let mut pinned = s("p", Some("dl"));
        pinned.pinned = true;
        let mut old = s("a", Some("tv"));
        old.opened_at_ms = 5;
        let live = [pinned, s("b", Some("pc")), old];
        assert!(check_devices(&live, Some("x"), 3).is_ok());
        let err = check_devices(&live, Some("x"), 2).unwrap_err();
        assert_eq!(
            err.iter().map(|o| o.sid.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
    }

    #[test]
    fn transcodes_count_pinned_one_each_and_devices_once() {
        let t = |sid: &str, key, pinned| OwnerStream {
            pinned,
            transcoding: true,
            ..s(sid, key)
        };
        let live = [
            t("a", Some("tv"), false),
            t("b", Some("tv"), false),
            t("p", Some("tv"), true),
        ];
        assert!(!transcode_fits(&live, Some("pc"), false, 2));
        assert!(transcode_fits(&live, Some("tv"), false, 2));
        assert!(!transcode_fits(&live, Some("tv"), true, 2));
        assert!(transcode_fits(&live, Some("pc"), false, 3));
        assert!(transcode_fits(&[s("x", None)], None, false, 1));
    }
}
