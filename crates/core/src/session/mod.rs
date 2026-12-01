//! Pure session logic: keys, cache profile hash, seek/quality-switch matrix, throttle, segment
//! responses, lifetimes and cache eviction. Time is an argument (`i64` ms), files are a
//! `SegmentSet`. Spec: `docs/spec/session.md`.
mod cache;
mod key;
mod lifetime;
mod limits;
mod place;
mod plan;
mod profile;
mod reconcile;
mod relocate;
mod report;
mod resume;
mod saturation;
mod segments;
mod throttle;

pub use cache::*;
pub use key::*;
pub use lifetime::*;
pub use limits::*;
pub use place::*;
pub use plan::*;
pub use profile::*;
pub use reconcile::*;
pub use relocate::*;
pub use report::*;
pub use resume::*;
pub use saturation::*;
pub use segments::*;
pub use throttle::*;
