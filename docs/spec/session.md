# Spec: `core::session`

Pure session logic of the engine (M3), ported from the host's streaming runtime: keys, variants, the seek and quality-switch matrix, the throttle predicates, segment responses, lifetimes and cache eviction. No tokio, fs, clock or rand: every time is an argument (`i64` milliseconds), every file listing is a [`SegmentSet`]. The `engine` crate (later) owns the processes, the disk and the clock and feeds these functions. Paths below are relative to `fliks/backend/src/modules/streaming`; the vectors are `fixtures/session/` (`docs/tests.md`).

Plan sections: 3 "Exécution", 4 "Cache", 5 "Seek et changement de qualité" and "Segments", 9 `core::session`, 12 item 5.

## 1. Session keys and variants

- `session_key(mediaFileId, ownerId?, cacheKey)` = `<media>-u<owner>-<cacheKey>`, `anon` without an owner. [ts:transcoding/session-key.ts:13-20]
- `SessionVariant` = `Main | Early | Remux { audioIndex?, keyframeGrid }`. [ts:transcoding/variant.ts:11-27]
- `remux_variant`: a multi-audio source drops the audio index (every rendition is published), a single-audio one defaults it to 0. [ts:transcoding/variant.ts:32-42]
- `variant_suffix`: `""`, `-early`, `-remux[-a<N>][-u]` (`-u` when the grid is uniform, not keyframe). `variant_hash` appends it to a base hash. [ts:transcoding/variant.ts:48-69]
- `base_profile_hash` strips one trailing variant suffix (leftmost `-early` or `-remux[-a<digits>][-u]` that reaches the end). [ts:transcoding/variant.ts:73-77]
- Concurrent playbacks of one `(file, owner, profile)` fork onto their own job by appending the live session's instance suffix (`~i<8 alnum>`) to the base hash: `with_instance_suffix`. [ts:transcoding/transcoding.service.ts:~405]

## 2. Profile hash (`cache/v2`)

[new] The cache moves to a new namespace, `cache/v2`, purged once from the old layout (plan section 4): the hash does **not** reproduce `computeProfileHash` (sha1 of a `|` list), it only has to be stable. No TS parity, no fixtures: snapshot and stability tests. `v2` replaced `v1`, whose entries could hold a segment closed short under its final name (an item run's budget cut, a polite stop); the boot purge removes the old directory.

- Inputs: the host's `PlaybackProfile` fields [ts:transcoding/profile-hash.ts:30-77]: video codec, bit depth, hdr, audio codec / channels / mode / encoder id, per-rendition mask (`c`, or `t<channels><encoder>`), mux flavour, audio layout, segment duration (ms), tv platform, timeline origin and format start, source version, `dolbyVision`, `dvTonemap`, `dvTonemapHdr10`, `hdr10PlusStrip`, `doviElStrip`, tone-map curve. [new] `dv81` (`Decision.dv81`: the copy converts a P7 MEL source) is appended as `dv81=1` only when set, so no existing hash moves.
- `canonical()`: `cache/v2|` then `key=value` pairs joined by `|`, fixed order, every field always present (no optional segments, so a new field can never alias an old one), floats as the 16 hex digits of their IEEE bits (`-0` folded to `0`), unknown text `null`/empty as in the TS. The TS rules kept: a `var-stream-map` layout hashes the rendition mask instead of the picked track's channels/mode/encoder; `dvTonemapHdr10` only counts with `dvTonemap`; the curve only counts for an SDR-output tone-map. [ts:transcoding/profile-hash.ts:87-123]
- Hash: FNV-1a 64 over the canonical bytes, 16 lowercase hex digits (core has no hash dependency; the key is a cache directory name, not a security boundary). `SEGMENT_TIMELINE_VERSION` (2) is part of the input: raise it when the segment layout changes.
- `profile_from_layout`: the session fields the hash derives from, frozen at playback-info [ts:transcoding/session-profile.ts:12-113], `buildPlaybackProfileFromContext` [ts:transcoding/profile-hash.ts:140-186]. Encoder ids are inputs (they belong to `core::args`): `LayoutAudio { codec, channels, mode, encoderId }`.
- Layout on disk: `cache/v2/<u<id>|anon>/<mediaFileId>/<cacheKey>[/<quality>]`, `cache_path()`. [ts:transcoding/transcode-cache.service.ts:~380]

## 3. Lifetimes

`LifetimeConfig` (`api::LifetimeConfig`, in `EngineConfig.lifetime`, every field defaults, additive in v1; zero means unset) holds the durations of `lifetime-constants.ts` [ts:lifetime-constants.ts:19-27]; env vars are not read by the engine, the host sends them:

| Field | Default | TS |
|---|---|---|
| `liveSessionTtlMs` | 30 000 | `STREAM_LIVE_SESSION_TTL_MS` |
| `liveSessionGcIntervalMs` | 5 000 | `STREAM_LIVE_SESSION_GC_INTERVAL_MS` |
| `sessionReviveTtlMs` | 900 000 | `STREAM_SESSION_REVIVE_TTL_MS` |
| `maxSessionsPerOwner` | 10 | `STREAM_MAX_SESSIONS_PER_USER` |
| `jobGraceMs` | 60 000 | `STREAM_JOB_GRACE_MS` |
| `jobFallbackTimeoutMs` | 1 800 000 | `STREAM_JOB_FALLBACK_TIMEOUT_MS` |
| `pinnedSessionTtlMs` | 3 600 000 | `pinnedTtlMs` [ts:live-session.service.ts:389] |
| `cacheGcIntervalMs` | 300 000 | `TRANSCODE_CACHE_GC_INTERVAL_MS` |
| `jobStallTimeoutMs` | 30 000 | [new] stall watchdog, `0` disables (the one field where zero is not "unset") |

The cache TTL (4 h) and budget (20 GiB) are `streaming.cacheTtlMs` / `cacheMaxBytes`; absent or non-positive keeps the default (`CachePolicy::from_config`). [ts:transcoding/transcode-cache.service.ts:66-69]

Decisions (all `<` / `<=` as in the TS):
- `check_devices(live, deviceKey, limit)`: `Ok` when `deviceKey` is one of the non-pinned live sessions' or fewer than `limit` distinct streams (a device key, else the session itself) exist; else the counted sessions, oldest first. `transcode_fits(live, deviceKey, pinned, limit)`: over the sessions served as a transcode, a pinned one each and the others per device key; a non-pinned session joining its own device's transcode always fits. `OwnerSession { sid, deviceKey?, openedAt }`. [new]
- `live_session_expired(lastBeat, pinned, now)`: `lastBeat < now - (pinned ? pinnedTtl : ttl)`. [ts:live-session.service.ts:642-647]
- `tombstone_revivable(lastBeat, now, pinned)`: `!(lastBeat < now - reviveTtl)`, for a pinned session `reviveTtl` is `pinnedTtl + pinnedReviveTtl` (a download paused for hours resumes on its own sid); a presented sid revives it, after the resolver granted the request. [ts:live-session.service.ts:578-585]
- `session_to_evict(lastBeats, cap)`: at `len >= cap` the oldest beat (first on ties) goes. [ts:live-session.service.ts:439-452]

## 4. Seek and quality switch (`resolve_existing`)

[ts:transcoding/transcoding.service.ts:451-537] The segment index of the request drives it. Constants: `SEEK_WAIT_THRESHOLD = 15` [ts:transcoding/constants.ts:28], `REMUX_MAX_WAIT_SEGMENTS = 3`, `REMUX_WAIT_BUFFER_SECONDS = 3`. A run is *producing* when its process is alive or its output is pending. [ts:transcoding/transcoding.service.ts:254] A run of a source with a short tail on any track starts no later than the segment holding the second before that track ends, else `apad` has nothing to pad, and a running run that started at that segment is not restarted for a later one. [new]

Inputs: the run (`exitCode?`, `signal`, `outputPending`, `startSegment`, `remux` + its assembler progress), `requestedSegment`, `qualityMatch`, the run's `SegmentSet`. Output `ResumeAction`: `Serve` (the segment is produced), `Wait` (attach, the segment is expected), or `Respawn { kill, startSegment?, purgeCache }` (the caller spawns again; the map entry stays until then).

1. Exited 0 and quality matches: remux serves iff the assembler `can_serve(.., exited)`; otherwise `segment_nearby` (the segment or the one before). Reachable: reuse. Not: `Respawn { startSegment: requested }`, no kill.
2. Not producing (quality matches): a crash (`signal` or non-zero exit, not `killed`) purges the cache dir unless remux, a kill by the engine (`killed`) or a clean exit does not. `Respawn { startSegment }` is the requested segment, or the first gap at or after it when the cache is kept; no kill. For another quality: `startSegment: none`.
3. Producing, quality differs: `Respawn` as is (the caller kills the old rung).
4. Producing remux: reuse iff `can_serve(.., live)`, else `Respawn { kill, startSegment: requested }`.
5. Producing transcode, segment not nearby: `runStarting` (requested in `[start, start + 15]` and nothing at or below `start` yet) or `within_reach(requested, 15)` (a segment in `[requested - 15, requested]`) waits; otherwise `Respawn { kill, startSegment: requested }`.
6. Producing transcode, segment nearby: `first_missing(requested)` (2000 look-ahead) below `startSegment` is an unreachable gap: `Respawn { kill, startSegment: gap }`. Else reuse (`Serve` iff the segment itself is on disk).

`can_serve` (remux assembler): exited: `frontier set && start <= seg < frontier`. Live: `seg < start` is false; window = `3` without a measured rate, else `min(3, max(1, round(rate * 3)))`; `frontier unset ? seg - start <= window : seg <= frontier + window`. [ts:transcoding/remux-assembler.ts:351-362]

## 5. Segment responses

[ts:streaming.controller.ts:2506-2545, 2081-2120, 238-246] after the wait for the file (60 s; 10 s on the early companion; init files then get 5 s to become non-empty):
- file landed, size 0 or vanished: `503` + `Retry-After: 2`.
- file never landed: `503` while the run produces or was killed on purpose (a seek or rung switch is not a missing segment), `404` once it is over. The audio route tests `exitCode === null` only, `producing` carries that.
- stale `?sid=` (registry no longer knows it, tombstone expired): `410` with the `session_expired` body; no sid passes. [ts:services/session-router.service.ts:104-109]
- every segment: `Cache-Control: no-store` (a CDN must not pin a 0-byte answer).
- [new] segment names accept `\d+` (`seg-<n>.m4s|ts`, `init[_<n>].mp4`), the TS allowed 3-4 digits. [ts:streaming.controller.ts:161]
- [new] the production frontier is the in-memory `SegmentSet` (insert when a segment lands, `purge_from` on a restart [ts:transcoding/segment-utils.ts:127-170]), never `existsSync`. `latest`, `first_missing`, `nearby`, `within_reach` mirror the TS disk helpers [ts:transcoding/segment-utils.ts:48-125, 172-187]; the flat and `0/` layouts are one set.

## 6. Throttle and pause

[ts:transcoding/ffmpeg-throttle.service.ts:25-225]
- `decide_throttle(ahead, paused, threshold)`: running and `ahead > threshold` pauses; paused and `ahead <= threshold / 2` resumes; else nothing. [:25-31]
- `run_lead_seconds(span, playhead)`: `0` when the playhead is before the run's start, else `frontier - playhead`. [:46-49]
- `job_playhead_seconds(viewers, grid)`: max over viewers of `position` and the start of the last requested segment (uniform grid via `segment_index_to_seconds`, or the remux assembler's boundaries); `None` without a viewer. [:54-72]
- `is_throttle_eligible(kind, viewers)`: not `early`, no pinned viewer. [:79-84]
- Transcode run span (inside `throttle_step`): from `startSegment` to the first missing one counted from the remembered frontier (never from another run's islands); `None` before the first segment lands or when nothing is past the start. The remux span comes from the assembler. [:166-190]
- `run_span(input)`: the run's own span and frontier hint, whatever the throttle does with it; `run_lead(input, measure)`: its lead over the furthest viewer (0 before it wrote anything, `None` with nobody watching). The tick measures every run, records the lead of the playing ones (`saturation`, `docs/spec/nodes.md` P6), then calls `throttle_step(input, measure)`.
- `throttle_step`: one tick for one run: pause capability `none` skips; throttle off or an ineligible run resumes a paused one; no viewer or no span skips; else `decide_throttle`. A dead process skips. [:128-150, 108-126]
- Pause by capability [ts:transcoding/ffmpeg-pause.ts:15-40] (capability itself is `hw::pause_capability`): `stdin` writes `p`/`u`, `signal` sends `SIGSTOP`/`SIGCONT`, `none` does nothing: `pause_command`. The segment-rate clock freezes while paused (engine side).

## 7. Cache eviction

[ts:transcoding/transcode-cache.service.ts:268-306] `plan_gc(entries, now, policy)` over an index of `{ key, totalBytes, lastAccess, live }`: (1) every non-live entry with `now - lastAccess > ttl` goes, in index order; (2) if the remaining total exceeds `maxBytes`, non-live entries go oldest `lastAccess` first (stable on ties) until the total fits. A live entry (its dir is, or holds, a session's dir) is never evicted. The index is rebuilt from disk before each pass (engine side); an entry's `lastAccess` is its newest file mtime.

## 8. Deviations and divergences

- Profile hash differs from the TS by design (section 2).
- Segment names: `\d+` (section 5).
- `MAX_TOMBSTONES` (500) trimming of the live-session registry is not ported (registry state stays in the engine's session map).
- The 503/404 segment rule has no TS function to call: it is inline in the controller, so it has hand-written tests, no golden vectors.

- `place(request, local, nodes) -> Result<Vec<Placement>, NoPlaybackNode>` (`docs/spec/nodes.md` P5-P9): the ordered places to try for a playback session. Nodes not `up`, at `maxSessions`, or unable to read the source (`none` without `sourceUrl`, or a burn-in that needs paths) are dropped. `local`: local devices, node devices, front CPU. `spill`: devices by saturation then local before node, then CPUs (front first unless saturated, nodes by load). `prefer`: node devices, node CPUs, then the front. `only`: nodes only, empty is `NoPlaybackNode`. Node slots rank by `load + pending` (sessions placed since the last poll). The transcode cap is the caller's check on the candidate's own decision (`NodeInput::has_transcode_room`).

- `reconcile(listing, front) -> ReconcilePlan {lost, reattach, delete}` (`docs/spec/nodes.md` P14), on (sid, node): a `Placed` front session absent from the node's list is `lost`; a `Relocating` one held under the same `instanceId` is `reattach`ed (a copy under another instance is a stale one); a listed sid that is not a front session of that node (a reservation counts as one) is `delete`; other nodes' sessions are never judged. `tombstones_to_drop(tombstones, now, lifetime, max)`: the tombstones past `tombstone_revivable`, then the oldest beyond `max`; the front DELETEs a dropped placed session on its node, nothing earlier.

- Relocation of a pinned session (`docs/spec/nodes.md` P17): `relocation_order(lost, candidates)` puts the lost node first, then the candidates with the lost run's accelerator and device name, then the policy's order; `relocation_step(lastAttempt, lastBeat, now, lifetime)` is `Attempt` every 10 s (`RELOCATION_ROUND_MS`) and `GiveUp` once the pinned TTL ended; `relocation_start_seconds(lastServed, segmentDuration, fps)` is the start of the first segment past the last one served. `InitGuard` keeps the sha256 of each init served per rendition: `record` on every init served or relayed, `arm` after a relocation or a local `HwFallback` (never on a re-attach), `segment(rendition, currentDigest)` answers `Restart` (409 `download_restart`) on a different digest until `record` sees the client fetch that init again.
