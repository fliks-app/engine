//! Download limits: a token bucket per owner and one for all downloads, and the owner's count of
//! distinct downloads (pinned sessions and raw files). Spec: `docs/spec/runtime.md` section 6.
use crate::lock::Locked;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A pinned session stays a download this long after its last byte: the segments of one copy are
/// separate requests.
pub const SESSION_LINGER: Duration = Duration::from_secs(15);

/// Tokens refill at `rate` bytes per second and hold one second's worth; a reservation past the
/// tokens goes into debt and returns how long to wait for it.
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(rate: u64, now: Instant) -> Self {
        Self {
            tokens: rate as f64,
            at: now,
        }
    }

    fn reserve(&mut self, bytes: u64, rate: u64, now: Instant) -> Duration {
        let rate = rate as f64;
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(rate) - bytes as f64;
        self.at = now;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / rate)
        }
    }
}

struct Active {
    inflight: u32,
    last: Instant,
    linger: Duration,
}

impl Active {
    fn counts(&self, now: Instant) -> bool {
        self.inflight > 0 || now.saturating_duration_since(self.last) < self.linger
    }
}

struct Owner {
    bucket: Bucket,
    active: HashMap<String, Active>,
}

#[derive(Default)]
struct Inner {
    owners: HashMap<String, Owner>,
    global: Option<Bucket>,
}

#[derive(Default)]
pub struct Downloads {
    m: Mutex<Inner>,
}

/// An owner's download limits: 0 is no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub rate_bps: u64,
    pub max_concurrent: u32,
}

/// One admitted transfer; it counts as in flight until dropped.
pub struct Slot {
    downloads: Arc<Downloads>,
    owner: String,
    key: String,
    rate_bps: u64,
}

impl Downloads {
    /// Admits a transfer of download `key` (a pinned sid or a file) of `owner`; `Err(max)` when
    /// the owner already runs `max` other distinct downloads. `linger` keeps `key` counted after
    /// its last transfer ends.
    pub fn admit(
        self: &Arc<Self>,
        owner: &str,
        key: &str,
        limits: Limits,
        linger: Duration,
    ) -> Result<Slot, u32> {
        let now = Instant::now();
        let mut inner = self.m.locked();
        let o = inner
            .owners
            .entry(owner.to_string())
            .or_insert_with(|| Owner {
                bucket: Bucket::new(limits.rate_bps, now),
                active: HashMap::new(),
            });
        o.active.retain(|_, a| a.counts(now));
        if limits.max_concurrent > 0
            && !o.active.contains_key(key)
            && o.active.len() >= limits.max_concurrent as usize
        {
            return Err(limits.max_concurrent);
        }
        let a = o.active.entry(key.to_string()).or_insert(Active {
            inflight: 0,
            last: now,
            linger,
        });
        a.inflight += 1;
        Ok(Slot {
            downloads: self.clone(),
            owner: owner.to_string(),
            key: key.to_string(),
            rate_bps: limits.rate_bps,
        })
    }

    /// How long to hold `bytes` back so the owner's rate and the global one (0: none) hold.
    pub fn delay(&self, slot: &Slot, bytes: u64, global_rate_bps: u64) -> Duration {
        let now = Instant::now();
        let mut inner = self.m.locked();
        let mut wait = Duration::ZERO;
        if slot.rate_bps > 0
            && let Some(o) = inner.owners.get_mut(&slot.owner)
        {
            wait = o.bucket.reserve(bytes, slot.rate_bps, now);
        }
        if global_rate_bps > 0 {
            let g = inner
                .global
                .get_or_insert_with(|| Bucket::new(global_rate_bps, now));
            wait = wait.max(g.reserve(bytes, global_rate_bps, now));
        }
        wait
    }
}

impl Slot {
    pub fn delay(&self, bytes: u64, global_rate_bps: u64) -> Duration {
        self.downloads.delay(self, bytes, global_rate_bps)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let now = Instant::now();
        let mut inner = self.downloads.m.locked();
        let Some(o) = inner.owners.get_mut(&self.owner) else {
            return;
        };
        if let Some(a) = o.active.get_mut(&self.key) {
            a.inflight = a.inflight.saturating_sub(1);
            a.last = now;
        }
        o.active.retain(|_, a| a.counts(now));
        if o.active.is_empty() {
            inner.owners.remove(&self.owner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: Limits = Limits {
        rate_bps: 1000,
        max_concurrent: 2,
    };

    #[test]
    fn the_bucket_bursts_one_second_then_waits_for_the_debt() {
        let t0 = Instant::now();
        let mut b = Bucket::new(1000, t0);
        assert_eq!(b.reserve(1000, 1000, t0), Duration::ZERO);
        assert_eq!(b.reserve(500, 1000, t0), Duration::from_millis(500));
        let later = t0 + Duration::from_secs(10);
        assert_eq!(b.reserve(1000, 1000, later), Duration::ZERO);
    }

    #[test]
    fn distinct_downloads_are_counted_not_requests() {
        let d = Arc::new(Downloads::default());
        let a1 = d.admit("u", "a", L, Duration::ZERO).unwrap();
        let _a2 = d.admit("u", "a", L, Duration::ZERO).unwrap();
        let _b = d.admit("u", "b", L, Duration::ZERO).unwrap();
        assert_eq!(d.admit("u", "c", L, Duration::ZERO).err(), Some(2));
        assert!(d.admit("v", "c", L, Duration::ZERO).is_ok());
        drop(a1);
        assert!(d.admit("u", "c", L, Duration::ZERO).is_err());
    }

    #[test]
    fn a_finished_download_frees_its_place_and_a_lingering_one_does_not() {
        let d = Arc::new(Downloads::default());
        let s = d.admit("u", "a", L, Duration::ZERO).unwrap();
        let p = d.admit("u", "p", L, Duration::from_secs(60)).unwrap();
        drop((s, p));
        let one = Limits {
            max_concurrent: 1,
            ..L
        };
        assert_eq!(d.admit("u", "b", one, Duration::ZERO).err(), Some(1));
        assert!(d.admit("u", "p", one, Duration::from_secs(60)).is_ok());
    }
}
