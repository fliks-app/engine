# Changelog

## [1.59.0](https://github.com/fliks-app/engine/compare/v1.58.6...v1.59.0) (2027-01-02)


### Features

* **worker:** lease sprites, fingerprints and subtitle ocr ([#499](https://github.com/fliks-app/engine/issues/499)) ([d1c348b](https://github.com/fliks-app/engine/commit/d1c348beeebd170362e1727389bb98fd4fe0ce4b))

## [1.58.6](https://github.com/fliks-app/engine/compare/v1.58.5...v1.58.6) (2027-01-02)


### Bug Fixes

* **gateway:** tell a host that keeps failing from a slow one ([#497](https://github.com/fliks-app/engine/issues/497)) ([d8b40b0](https://github.com/fliks-app/engine/commit/d8b40b0aea3d0d82dba11d16f4129758c87cfdf8))

## [1.58.5](https://github.com/fliks-app/engine/compare/v1.58.4...v1.58.5) (2027-01-02)


### Bug Fixes

* keep playback and jobs working on slow disks ([#495](https://github.com/fliks-app/engine/issues/495)) ([7e80379](https://github.com/fliks-app/engine/commit/7e80379c2247e4310db76b52df964e200a50aa41))

## [1.58.4](https://github.com/fliks-app/engine/compare/v1.58.3...v1.58.4) (2027-01-01)


### Bug Fixes

* **serve:** keep playlist children under /cred for a path credential ([#492](https://github.com/fliks-app/engine/issues/492)) ([5ac4e93](https://github.com/fliks-app/engine/commit/5ac4e937d99bb97bb09d4a6dde8a224950df2bd5))

## [1.58.3](https://github.com/fliks-app/engine/compare/v1.58.2...v1.58.3) (2026-12-30)


### Bug Fixes

* **subtitles:** start playback without waiting for the whole-file extraction ([#490](https://github.com/fliks-app/engine/issues/490)) ([492283a](https://github.com/fliks-app/engine/commit/492283a7caf2bed275ffef9d67653988057d25cf))

## [1.58.2](https://github.com/fliks-app/engine/compare/v1.58.1...v1.58.2) (2026-12-30)


### Bug Fixes

* **runtime:** memory limit with nodes, node refusals, short tail restarts ([#488](https://github.com/fliks-app/engine/issues/488)) ([6101d4a](https://github.com/fliks-app/engine/commit/6101d4a885a9fbf8a1de1cdc22c817eb9e26ff1f))

## [1.58.1](https://github.com/fliks-app/engine/compare/v1.58.0...v1.58.1) (2026-12-28)


### Bug Fixes

* burn in image subtitles on a canvas smaller than a cropped video ([#486](https://github.com/fliks-app/engine/issues/486)) ([4fc49b1](https://github.com/fliks-app/engine/commit/4fc49b16d27990f17bdc2aca0f99ca561632d0ae))

## [1.58.0](https://github.com/fliks-app/engine/compare/v1.57.4...v1.58.0) (2026-12-28)


### Features

* Windows ARM64 engine with GPU transcoding through Media Foundation ([#484](https://github.com/fliks-app/engine/issues/484)) ([488625a](https://github.com/fliks-app/engine/commit/488625a9be0d73725b57fc7e02020673cfa32fe2))

## [1.57.4](https://github.com/fliks-app/engine/compare/v1.57.3...v1.57.4) (2026-12-26)


### Bug Fixes

* failed flushes, long subtitle reads, stuck muxes and two open races ([#477](https://github.com/fliks-app/engine/issues/477)) ([77ef057](https://github.com/fliks-app/engine/commit/77ef0573fc49b30e46011e3e77411a722dafc039))

## [1.57.3](https://github.com/fliks-app/engine/compare/v1.57.2...v1.57.3) (2026-12-24)


### Bug Fixes

* **runtime:** refuse a 4K conversion the memory cannot hold ([#475](https://github.com/fliks-app/engine/issues/475)) ([53c4126](https://github.com/fliks-app/engine/commit/53c41268eee74ea4825b9e39e777c85abdd30d21))

## [1.57.2](https://github.com/fliks-app/engine/compare/v1.57.1...v1.57.2) (2026-12-24)


### Bug Fixes

* **runtime:** do not restart a copied run for a second tail request ([#472](https://github.com/fliks-app/engine/issues/472)) ([1c542c1](https://github.com/fliks-app/engine/commit/1c542c117c84caa90bbbbc5450c829bd6f4013b8))
* **slots:** bound the parallel ffmpeg runs by the memory too ([#474](https://github.com/fliks-app/engine/issues/474)) ([3d8ff8f](https://github.com/fliks-app/engine/commit/3d8ff8f7fba3b2190eb72d55c66b1de14d199383))

## [1.57.1](https://github.com/fliks-app/engine/compare/v1.57.0...v1.57.1) (2026-12-24)


### Bug Fixes

* **engine:** keep sound in every segment when a track ends a little early ([#464](https://github.com/fliks-app/engine/issues/464)) ([86e986a](https://github.com/fliks-app/engine/commit/86e986ab408611660bae28bad8fa6e51e9614e49))

## [1.57.0](https://github.com/fliks-app/engine/compare/v1.56.1...v1.57.0) (2026-12-24)


### Features

* **hw:** turn a video turned by its metadata on the card ([#468](https://github.com/fliks-app/engine/issues/468)) ([312ecab](https://github.com/fliks-app/engine/commit/312ecab1a5fc9b20841c74a976b67af017f00d83))
* **live:** record a channel to files and remux them into one mkv ([9c98690](https://github.com/fliks-app/engine/commit/9c98690980793f366dfa50c720388065c4839bed))

## [1.56.1](https://github.com/fliks-app/engine/compare/v1.56.0...v1.56.1) (2026-12-24)


### Bug Fixes

* **engine:** keep converted segments on time and follow audio seeks ([#459](https://github.com/fliks-app/engine/issues/459)) ([3fc3d80](https://github.com/fliks-app/engine/commit/3fc3d809f418ce4762601fefa0d8d74db61f40c7))
* **engine:** pick the decoder from the source's real depth and chroma ([#462](https://github.com/fliks-app/engine/issues/462)) ([423f44c](https://github.com/fliks-app/engine/commit/423f44cb0f50f76ed262dc3b2b4d2f5cb835ab94))
* **engine:** short audio tracks and videos turned by metadata ([#463](https://github.com/fliks-app/engine/issues/463)) ([94b30aa](https://github.com/fliks-app/engine/commit/94b30aac0cc58f5aac9bba0b50b43d98bfa68a3c))
* **runtime:** keep a far reader from waiting on a run moved away from it ([#465](https://github.com/fliks-app/engine/issues/465)) ([e3db7a8](https://github.com/fliks-app/engine/commit/e3db7a8b61716f749ddcf0da7a24ed811452e3c1))
* **runtime:** make an audio segment a cut or later run left out ([#460](https://github.com/fliks-app/engine/issues/460)) ([2c839d1](https://github.com/fliks-app/engine/commit/2c839d1c4309f7f6499b83e5e0b7da194407ca8d))

## [1.56.0](https://github.com/fliks-app/engine/compare/v1.55.1...v1.56.0) (2026-12-24)


### Features

* **session:** add a limit on video conversion ([#457](https://github.com/fliks-app/engine/issues/457)) ([33e367e](https://github.com/fliks-app/engine/commit/33e367e5cde81d348b709240a731676ff0780bab))

## [1.55.1](https://github.com/fliks-app/engine/compare/v1.55.0...v1.55.1) (2026-12-23)


### Bug Fixes

* **runtime:** move the run back for an audio segment before its start ([#455](https://github.com/fliks-app/engine/issues/455)) ([fa7f8a5](https://github.com/fliks-app/engine/commit/fa7f8a55530041ab995cd3ec48f4b759a4ad687a))

## [1.55.0](https://github.com/fliks-app/engine/compare/v1.54.0...v1.55.0) (2026-12-23)


### Features

* **live:** share one provider connection per upstream ([#452](https://github.com/fliks-app/engine/issues/452)) ([989844d](https://github.com/fliks-app/engine/commit/989844dc3b68bb8ae1969a5d6d5a5bd0e3104deb))


### Bug Fixes

* **live:** start a new run after a provider cut and package radios ([#454](https://github.com/fliks-app/engine/issues/454)) ([b012619](https://github.com/fliks-app/engine/commit/b01261989e207094e5ea493f81474b90503a33f5))

## [1.54.0](https://github.com/fliks-app/engine/compare/v1.53.1...v1.54.0) (2026-12-23)


### Features

* **optimize:** keep HDR10+ and Dolby Vision through a re-encode ([#449](https://github.com/fliks-app/engine/issues/449)) ([a36df52](https://github.com/fliks-app/engine/commit/a36df522e1d7f171afefb0c5c8e40054c34267ba))


### Bug Fixes

* **optimize:** pair the ssim check's frames by nearest time ([#451](https://github.com/fliks-app/engine/issues/451)) ([b563420](https://github.com/fliks-app/engine/commit/b563420d7c43904ced46fae4f83eb6bcfb69a3cc))

## [1.53.1](https://github.com/fliks-app/engine/compare/v1.53.0...v1.53.1) (2026-12-17)


### Bug Fixes

* **karaoke:** build the pack's rubberband with recent Xcode ([#440](https://github.com/fliks-app/engine/issues/440)) ([8ffd4ee](https://github.com/fliks-app/engine/commit/8ffd4ee6147d79bc0d51de4a0adea45af5b8a43f))

## [1.53.0](https://github.com/fliks-app/engine/compare/v1.52.1...v1.53.0) (2026-12-17)


### Features

* **subtitles:** download an embedded bitmap track as its own matroska file ([#436](https://github.com/fliks-app/engine/issues/436)) ([aae57c7](https://github.com/fliks-app/engine/commit/aae57c73ade4d53898254f0e5c4338152d7cd130))

## [1.52.1](https://github.com/fliks-app/engine/compare/v1.52.0...v1.52.1) (2026-12-15)


### Bug Fixes

* **optimize:** do not call the source corrupt when an extra input fails ([#434](https://github.com/fliks-app/engine/issues/434)) ([f359bd3](https://github.com/fliks-app/engine/commit/f359bd37a9bb62e4f381ff77f4d42727ffa32098))

## [1.52.0](https://github.com/fliks-app/engine/compare/v1.51.2...v1.52.0) (2026-12-15)


### Features

* **probe:** flag durations estimated from the bitrate ([#431](https://github.com/fliks-app/engine/issues/431)) ([b129cb1](https://github.com/fliks-app/engine/commit/b129cb1a548a1d4a795f71c19e5ffa46710b5e58))
* **scan:** scan audio files for truncation ([#429](https://github.com/fliks-app/engine/issues/429)) ([bee6b45](https://github.com/fliks-app/engine/commit/bee6b455f0e9c723a51d0e8ab1ad17a27b2536d7))

## [1.51.2](https://github.com/fliks-app/engine/compare/v1.51.1...v1.51.2) (2026-12-11)


### Bug Fixes

* **audio:** encode surround to e-ac3 rather than an opus stereo downmix ([#423](https://github.com/fliks-app/engine/issues/423)) ([dd125a5](https://github.com/fliks-app/engine/commit/dd125a56ff774295c8d4128a31be52f01b3077df))

## [1.51.1](https://github.com/fliks-app/engine/compare/v1.51.0...v1.51.1) (2026-12-10)


### Bug Fixes

* **ci:** keep rustup on the self-hosted mac across release builds ([#421](https://github.com/fliks-app/engine/issues/421)) ([78bd995](https://github.com/fliks-app/engine/commit/78bd99507c780b275d874d301fcae71f17094a04))

## [1.51.0](https://github.com/fliks-app/engine/compare/v1.50.0...v1.51.0) (2026-12-10)


### Features

* **burn-in:** restore text burn-in ([#419](https://github.com/fliks-app/engine/issues/419)) ([363ad85](https://github.com/fliks-app/engine/commit/363ad8563f13c4b46cb86a09050003bf1cecba6a))

## [1.50.0](https://github.com/fliks-app/engine/compare/v1.49.2...v1.50.0) (2026-12-09)


### Features

* **burn-in:** remove text burn-in, keep the bitmap overlay ([#417](https://github.com/fliks-app/engine/issues/417)) ([9acde70](https://github.com/fliks-app/engine/commit/9acde70dd33e57d058edbcff7aa620ff34998373))

## [1.49.2](https://github.com/fliks-app/engine/compare/v1.49.1...v1.49.2) (2026-12-09)


### Bug Fixes

* **subtitles:** convert every text subtitle through one ass parser ([#414](https://github.com/fliks-app/engine/issues/414)) ([5ce741f](https://github.com/fliks-app/engine/commit/5ce741f548ab7615961c5120ad8700430d5a6c34))

## [1.49.1](https://github.com/fliks-app/engine/compare/v1.49.0...v1.49.1) (2026-12-09)


### Bug Fixes

* **subtitles:** keep webvtt cues free of empty lines and ass drawings ([#412](https://github.com/fliks-app/engine/issues/412)) ([410100f](https://github.com/fliks-app/engine/commit/410100f4ea68ad59a2fc52a20ea3cb27ad2de792))

## [1.49.0](https://github.com/fliks-app/engine/compare/v1.48.2...v1.49.0) (2026-12-07)


### Features

* **optimize:** pause reasons, hardware hand-back, no local lease expiry ([#410](https://github.com/fliks-app/engine/issues/410)) ([8cc1cd1](https://github.com/fliks-app/engine/commit/8cc1cd1644a71de79829e03f2d3df41f4579c9af))

## [1.48.2](https://github.com/fliks-app/engine/compare/v1.48.1...v1.48.2) (2026-12-07)


### Bug Fixes

* **burn-in:** give the extract the fonts, wrapping and wait of the old filter ([#409](https://github.com/fliks-app/engine/issues/409)) ([fdfcb62](https://github.com/fliks-app/engine/commit/fdfcb62e22e66b7ce3dc1c4fbbdb8e2b9bdb73c9))
* libx265 thread pool and text burn-in from the cached extract ([#407](https://github.com/fliks-app/engine/issues/407)) ([301f9fa](https://github.com/fliks-app/engine/commit/301f9fac33214a628c633f0dd2d9747282100e34))

## [1.48.1](https://github.com/fliks-app/engine/compare/v1.48.0...v1.48.1) (2026-12-07)


### Bug Fixes

* **optimize:** judge track ends from packets and keep layout failures off the cpu ([#405](https://github.com/fliks-app/engine/issues/405)) ([7dfcc68](https://github.com/fliks-app/engine/commit/7dfcc68679ce7c9ab7caf83ff47a0d1995c1e87a))

## [1.48.0](https://github.com/fliks-app/engine/compare/v1.47.0...v1.48.0) (2026-12-07)


### Features

* **jobs:** raise a job by id with POST /v1/jobs/{id}/priority ([#401](https://github.com/fliks-app/engine/issues/401)) ([3d91245](https://github.com/fliks-app/engine/commit/3d912454a4e3f8f4bd893d3f1795bdb296972f8a))

## [1.47.0](https://github.com/fliks-app/engine/compare/v1.46.0...v1.47.0) (2026-12-06)


### Features

* **still:** store each job's frame under its job id ([#399](https://github.com/fliks-app/engine/issues/399)) ([c505f53](https://github.com/fliks-app/engine/commit/c505f53f57811f7c76d28f77d6fed2d6f44aad5f))

## [1.46.0](https://github.com/fliks-app/engine/compare/v1.45.1...v1.46.0) (2026-12-06)


### Features

* **slots:** hold the background work while a video session plays ([#397](https://github.com/fliks-app/engine/issues/397)) ([664540f](https://github.com/fliks-app/engine/commit/664540fe9477b08b5310d06c5635721bf64fb936))


### Bug Fixes

* **engine:** read every source with genpts so AVI B-frames keep a pts ([#396](https://github.com/fliks-app/engine/issues/396)) ([5a5dabf](https://github.com/fliks-app/engine/commit/5a5dabf676d31fd513a96d1f7a4c2525d5753e47))

## [1.45.1](https://github.com/fliks-app/engine/compare/v1.45.0...v1.45.1) (2026-12-06)


### Bug Fixes

* **optimize:** write source default flags, settle runs before cache removal ([#394](https://github.com/fliks-app/engine/issues/394)) ([acf3e3f](https://github.com/fliks-app/engine/commit/acf3e3f763db0d427791837083fe66e0ec2d5c16))

## [1.45.0](https://github.com/fliks-app/engine/compare/v1.44.1...v1.45.0) (2026-12-04)


### Features

* **hw:** label GPUs by model and report kind and node as fields ([#391](https://github.com/fliks-app/engine/issues/391)) ([c8b013a](https://github.com/fliks-app/engine/commit/c8b013a70d0e0e4b452820e5770477038ea95c8b))
* **worker:** read a path inputUrl from the worker URL ([#392](https://github.com/fliks-app/engine/issues/392)) ([66cc103](https://github.com/fliks-app/engine/commit/66cc103a5275465dabd4b5ca19d530eda9628066))

## [1.44.1](https://github.com/fliks-app/engine/compare/v1.44.0...v1.44.1) (2026-12-03)


### Bug Fixes

* **karaoke:** budget network memory from what the engine may use ([#389](https://github.com/fliks-app/engine/issues/389)) ([d001856](https://github.com/fliks-app/engine/commit/d00185647a4f9a3750f92d32c9912841304a5cd0))

## [1.44.0](https://github.com/fliks-app/engine/compare/v1.43.0...v1.44.0) (2026-12-03)


### Features

* **node:** report the slots in use and the optimizations per device ([#386](https://github.com/fliks-app/engine/issues/386)) ([6b3639e](https://github.com/fliks-app/engine/commit/6b3639ecf009cef8175e77c728565b328443131f))

## [1.43.0](https://github.com/fliks-app/engine/compare/v1.42.1...v1.43.0) (2026-12-03)


### Features

* **worker:** follow the host's settings changes without a new hello ([#385](https://github.com/fliks-app/engine/issues/385)) ([0631634](https://github.com/fliks-app/engine/commit/063163447de443c52ad22ec65b51eba59d3014f2))

## [1.42.1](https://github.com/fliks-app/engine/compare/v1.42.0...v1.42.1) (2026-12-02)


### Bug Fixes

* **jobs:** normalise track language tags and windows scan timeouts ([#378](https://github.com/fliks-app/engine/issues/378)) ([20a6afa](https://github.com/fliks-app/engine/commit/20a6afabfdffc35f437c31933ac9069408f70922))
* **live:** keep an upstream's cookies within their domain ([#384](https://github.com/fliks-app/engine/issues/384)) ([843ccc8](https://github.com/fliks-app/engine/commit/843ccc8867e4709ae407943a25a0cafc357a3ee6))
* **optimize:** report the cpu fallback of the kept encode only ([#376](https://github.com/fliks-app/engine/issues/376)) ([4e925f7](https://github.com/fliks-app/engine/commit/4e925f7aa7300047e9c62447da7e937a30b3c891))
* **remux:** preserve muxed tracks during Dolby Vision conversion ([#374](https://github.com/fliks-app/engine/issues/374)) ([3123267](https://github.com/fliks-app/engine/commit/3123267d440e57c5734fd6db6324d73c69afd003))

## [1.42.0](https://github.com/fliks-app/engine/compare/v1.41.0...v1.42.0) (2026-12-02)


### Features

* **worker:** let the host set each device's optimization limit ([#380](https://github.com/fliks-app/engine/issues/380)) ([6aaf78c](https://github.com/fliks-app/engine/commit/6aaf78c3e330ce207f43c2b07fc782c810c78525))


### Bug Fixes

* **optimize:** report oom kills and keep dolby vision in mp4 remuxes ([#379](https://github.com/fliks-app/engine/issues/379)) ([e87b321](https://github.com/fliks-app/engine/commit/e87b3218fa5185bd0b6903ad5db55761f218d9f9))

## [1.41.0](https://github.com/fliks-app/engine/compare/v1.40.0...v1.41.0) (2026-12-02)


### Features

* **serve:** count media egress per session and per node ([#362](https://github.com/fliks-app/engine/issues/362)) ([66dce18](https://github.com/fliks-app/engine/commit/66dce18d9ab1136e0155387af747eff9c9158a89))

## [1.40.0](https://github.com/fliks-app/engine/compare/v1.39.0...v1.40.0) (2026-12-02)


### Features

* **nodes:** build the burn-in filter from its source after path mapping ([#349](https://github.com/fliks-app/engine/issues/349)) ([4b91a6f](https://github.com/fliks-app/engine/commit/4b91a6fe6cb99e870b3bd60b56160b0ca309705f))
* **nodes:** front registry that adopts, configures and polls playback nodes ([#350](https://github.com/fliks-app/engine/issues/350)) ([150409e](https://github.com/fliks-app/engine/commit/150409ec7011e7eeba1982a2b2eb5623afa88c05))
* **nodes:** place pinned sessions of a lost node again under their sid ([#364](https://github.com/fliks-app/engine/issues/364)) ([f6c1f69](https://github.com/fliks-app/engine/commit/f6c1f694399e2804fa7507e3d4ec5a4bd069c00e))
* **nodes:** place playback sessions on nodes and serve them through the front ([#359](https://github.com/fliks-app/engine/issues/359)) ([c074485](https://github.com/fliks-app/engine/commit/c0744857d848a5d884f1e87740f4caef2a2b8448))
* **nodes:** pure placement order for playback sessions ([#356](https://github.com/fliks-app/engine/issues/356)) ([48cdd06](https://github.com/fliks-app/engine/commit/48cdd066cb31087bdb621974c09dc7e1dc9cddae))
* **nodes:** pure reconcile plan and tombstone drops for placed sessions ([#358](https://github.com/fliks-app/engine/issues/358)) ([4012502](https://github.com/fliks-app/engine/commit/4012502a62acc771f08ba6e2b407580187890e48))
* **nodes:** pure relocation order, rounds and init guard for pinned sessions ([#360](https://github.com/fliks-app/engine/issues/360)) ([00ced2f](https://github.com/fliks-app/engine/commit/00ced2fbe665dcdd7390a4c8723729f09f431a08))
* **nodes:** relay the control plane of placed sessions to their nodes ([#363](https://github.com/fliks-app/engine/issues/363)) ([4d36cb7](https://github.com/fliks-app/engine/commit/4d36cb7458c3f8884e21cc958aff12d6b4d0ec78))
* **nodes:** run playback sessions on remote engine nodes ([#348](https://github.com/fliks-app/engine/issues/348)) ([77939d3](https://github.com/fliks-app/engine/commit/77939d343ebfb03adc4b47b5112ae0c6f40bbd31))
* **nodes:** saturation signal from the engine's own load ([#353](https://github.com/fliks-app/engine/issues/353)) ([24042d8](https://github.com/fliks-app/engine/commit/24042d846c2bab8e9c42941a425c4b4f80676ba5))
* **nodes:** self-update nodes to the front's engine version ([#354](https://github.com/fliks-app/engine/issues/354)) ([6564348](https://github.com/fliks-app/engine/commit/65643487041dd79d8719103bbaede68b44255a87))


### Bug Fixes

* **nodes:** expect the escaped drive path in the burn-in open test on windows ([#368](https://github.com/fliks-app/engine/issues/368)) ([f3fdf72](https://github.com/fliks-app/engine/commit/f3fdf727f1ce4c875079bce315dc5b8c009ad135))
* **nodes:** keep a leased separation's token off its payload and redact the optimize one ([#366](https://github.com/fliks-app/engine/issues/366)) ([456937a](https://github.com/fliks-app/engine/commit/456937a84bf36651ea0981df2659cc985a14fbe4))
* **nodes:** keep the node cache size off the poll path and mask the source bearer ([#351](https://github.com/fliks-app/engine/issues/351)) ([5269fb3](https://github.com/fliks-app/engine/commit/5269fb3a2fefa5196d949499b83e814d934a4873))
* **nodes:** list a node device's encoders from the codec registry ([#352](https://github.com/fliks-app/engine/issues/352)) ([360a3c2](https://github.com/fliks-app/engine/commit/360a3c2f93306769bd68c10c2ec7f13ad9850be8))
* **nodes:** relocation review fixes, init guard waits for the new init and takeover is atomic ([#365](https://github.com/fliks-app/engine/issues/365)) ([5b227e2](https://github.com/fliks-app/engine/commit/5b227e22885f3af9f83e8559cb900aafcaa4b7b8))
* **nodes:** self-update review fixes, failed state without reason and tar failures retried ([#355](https://github.com/fliks-app/engine/issues/355)) ([e4a3dbe](https://github.com/fliks-app/engine/commit/e4a3dbe17f064c2b1e32eb46eb1958fc57d63cd4))
* **nodes:** sync the staged executable through a write handle on Windows ([#357](https://github.com/fliks-app/engine/issues/357)) ([6837076](https://github.com/fliks-app/engine/commit/683707688ea9bd9d4972b40043edaec22000abf3))

## [1.39.0](https://github.com/fliks-app/engine/compare/v1.38.0...v1.39.0) (2026-12-01)


### Features

* **nodes:** wire types and spec for playback nodes, shared http client ([#346](https://github.com/fliks-app/engine/issues/346)) ([7834a06](https://github.com/fliks-app/engine/commit/7834a06deb27dcc5255b4d3ca86a3d88750358f4))

## [1.38.0](https://github.com/fliks-app/engine/compare/v1.37.0...v1.38.0) (2026-12-01)


### Features

* **capabilities:** report the automatic ffmpeg budget ([#345](https://github.com/fliks-app/engine/issues/345)) ([041c09e](https://github.com/fliks-app/engine/commit/041c09e5a03cbdbaf24b057a1800970339b2d10b))


### Bug Fixes

* **scan:** size the packet read timeout from the bytes on disk ([#341](https://github.com/fliks-app/engine/issues/341)) ([b80fc37](https://github.com/fliks-app/engine/commit/b80fc372ef9ce2f4b753c875a57f5f236561b8eb))
* **slots:** read the cpu weight of an optimization live ([#343](https://github.com/fliks-app/engine/issues/343)) ([a89439e](https://github.com/fliks-app/engine/commit/a89439e01df3dd5dd7b27c14618a5a36e02a5213))

## [1.37.0](https://github.com/fliks-app/engine/compare/v1.36.1...v1.37.0) (2026-12-01)


### Features

* **jobs:** report the device and state of a background job ([#339](https://github.com/fliks-app/engine/issues/339)) ([d5eca01](https://github.com/fliks-app/engine/commit/d5eca01cc259cc2f6698abc96776223059dcd777))

## [1.36.1](https://github.com/fliks-app/engine/compare/v1.36.0...v1.36.1) (2026-11-30)


### Bug Fixes

* **engine:** close the 7.4.0 audit findings on session limits, optimize and cpu time ([#337](https://github.com/fliks-app/engine/issues/337)) ([c4dca83](https://github.com/fliks-app/engine/commit/c4dca8358a187ecd51bc96fa6e8f4fc17a86a626))

## [1.36.0](https://github.com/fliks-app/engine/compare/v1.35.3...v1.36.0) (2026-11-30)


### Features

* **optimize:** report why an encode fell back to the cpu ([#335](https://github.com/fliks-app/engine/issues/335)) ([a5b43e6](https://github.com/fliks-app/engine/commit/a5b43e6a7449974a5630ed17db4f30c63a2b25a2))

## [1.35.3](https://github.com/fliks-app/engine/compare/v1.35.2...v1.35.3) (2026-11-30)


### Bug Fixes

* **build:** keep the ocr pip lock reproducible by dependabot ([#332](https://github.com/fliks-app/engine/issues/332)) ([e93540a](https://github.com/fliks-app/engine/commit/e93540a82bd995c80a8a871a0aee21ac8965d4ab))
* **ffmpeg:** bump jellyfin-ffmpeg to 8.1.3-2 and ffmpeg-pitch to 8.1.3 ([#331](https://github.com/fliks-app/engine/issues/331)) ([ffb09c5](https://github.com/fliks-app/engine/commit/ffb09c5d5c21a8a4c54c8324782aca40c7e97440))
* **hw:** probe 10-bit hardware decode instead of assuming it per codec ([#328](https://github.com/fliks-app/engine/issues/328)) ([5e88304](https://github.com/fliks-app/engine/commit/5e88304a8d7f79b7cb1049e2c90ba789133c6554))

## [1.35.2](https://github.com/fliks-app/engine/compare/v1.35.1...v1.35.2) (2026-11-29)


### Bug Fixes

* **probe:** classify MEL/FEL from frames spread through the file ([#321](https://github.com/fliks-app/engine/issues/321)) ([ed1a931](https://github.com/fliks-app/engine/commit/ed1a93103a08aca8d6bd2f46a94a8ffc0e47773c))

## [1.35.1](https://github.com/fliks-app/engine/compare/v1.35.0...v1.35.1) (2026-11-29)


### Bug Fixes

* **dolby-vision:** review fixes for the P7 to 8.1 copy ([#319](https://github.com/fliks-app/engine/issues/319)) ([4d06c60](https://github.com/fliks-app/engine/commit/4d06c6035f543e6dd2fb1929b2ed895716f36035))

## [1.35.0](https://github.com/fliks-app/engine/compare/v1.34.1...v1.35.0) (2026-11-29)


### Features

* **dolby-vision:** copy P7 MEL sources as profile 8.1 ([#317](https://github.com/fliks-app/engine/issues/317)) ([8bb28ce](https://github.com/fliks-app/engine/commit/8bb28cea83cfc9a53d87a0a3735a63a9138f7aae))

## [1.34.1](https://github.com/fliks-app/engine/compare/v1.34.0...v1.34.1) (2026-11-29)


### Bug Fixes

* **karaoke:** announce subtitle-transcribe from the whisper runtime alone ([#315](https://github.com/fliks-app/engine/issues/315)) ([c7ce64b](https://github.com/fliks-app/engine/commit/c7ce64b293f22cd9262485eaa4e318eb001544f4))

## [1.34.0](https://github.com/fliks-app/engine/compare/v1.33.1...v1.34.0) (2026-11-29)


### Features

* **runtime:** per-owner stream, transcode and download limits, speed test ([#313](https://github.com/fliks-app/engine/issues/313)) ([b374abc](https://github.com/fliks-app/engine/commit/b374abc2038e71cdb51b7d282072f1e886f626f9))

## [1.33.1](https://github.com/fliks-app/engine/compare/v1.33.0...v1.33.1) (2026-11-29)


### Bug Fixes

* **transcribe:** lift the run timeout, default to the track language, cap cues ([#311](https://github.com/fliks-app/engine/issues/311)) ([6c7cc73](https://github.com/fliks-app/engine/commit/6c7cc73dcd3bd28dc49c1dfc15e827eb0cebdedf))

## [1.33.0](https://github.com/fliks-app/engine/compare/v1.32.0...v1.33.0) (2026-11-29)


### Features

* **jobs:** add the Transcribe job, speech to SRT with whisper-cli ([#309](https://github.com/fliks-app/engine/issues/309)) ([b833737](https://github.com/fliks-app/engine/commit/b833737f7f54c044da6d5a4305d6ba70c09e716c))

## [1.32.0](https://github.com/fliks-app/engine/compare/v1.31.4...v1.32.0) (2026-11-28)


### Features

* **jobs:** add a still job and open cover to video files ([#308](https://github.com/fliks-app/engine/issues/308)) ([348a356](https://github.com/fliks-app/engine/commit/348a35601339247dd5eda375b181dfd0a446b27a))


### Bug Fixes

* **live:** read hls upstreams through one variant and drop playlist dates ([#305](https://github.com/fliks-app/engine/issues/305)) ([6993506](https://github.com/fliks-app/engine/commit/69935067a21d743e9458226fb58af2fff6ea0439))

## [1.31.4](https://github.com/fliks-app/engine/compare/v1.31.3...v1.31.4) (2026-11-28)


### Bug Fixes

* **karaoke:** engine side of the karaoke audit ([#306](https://github.com/fliks-app/engine/issues/306)) ([3c13308](https://github.com/fliks-app/engine/commit/3c13308509a03376f060ae6589eea99484d1fbae))
* **live:** harden a run's start, stall and stop, and name an init per run ([#302](https://github.com/fliks-app/engine/issues/302)) ([e8fc2d6](https://github.com/fliks-app/engine/commit/e8fc2d66ca9b843c86e9c39e8d92ebbf918973df))
* **live:** keep one valid playlist and timeline across a session's runs ([#303](https://github.com/fliks-app/engine/issues/303)) ([e3ea9e2](https://github.com/fliks-app/engine/commit/e3ea9e2fa6b3e9d626af08b7695c840ac6e6a6ac))

## [1.31.3](https://github.com/fliks-app/engine/compare/v1.31.2...v1.31.3) (2026-11-27)


### Bug Fixes

* **live:** judge a stall on the playlist, not the highest segment number ([#299](https://github.com/fliks-app/engine/issues/299)) ([34357ab](https://github.com/fliks-app/engine/commit/34357ab1a68df65d779332ba6bbce694db524fad))
* **worker:** send the optimize savings and SSIM in the job result ([#301](https://github.com/fliks-app/engine/issues/301)) ([7c27e3b](https://github.com/fliks-app/engine/commit/7c27e3b4da9570f46005fe4febf9fe99a2c67433))

## [1.31.2](https://github.com/fliks-app/engine/compare/v1.31.1...v1.31.2) (2026-11-27)


### Bug Fixes

* **jobs:** count the CPU of a run's live workers in the watchdog ([#297](https://github.com/fliks-app/engine/issues/297)) ([2a3a048](https://github.com/fliks-app/engine/commit/2a3a0485b8de60511cb60521c338287896e8038a))

## [1.31.1](https://github.com/fliks-app/engine/compare/v1.31.0...v1.31.1) (2026-11-27)


### Bug Fixes

* **live:** narrow the refused gpu decode check and its kill ([#295](https://github.com/fliks-app/engine/issues/295)) ([964c7cb](https://github.com/fliks-app/engine/commit/964c7cb5d5bee25c66bb46079d4bf76a0b532190))

## [1.31.0](https://github.com/fliks-app/engine/compare/v1.30.7...v1.31.0) (2026-11-27)


### Features

* **optimize:** report sampled and real savings and the output SSIM ([#294](https://github.com/fliks-app/engine/issues/294)) ([eda457b](https://github.com/fliks-app/engine/commit/eda457b1de337532eda6af71c7c4709faaa6d83d))


### Bug Fixes

* **live:** count a run as started on a segment it wrote itself ([#289](https://github.com/fliks-app/engine/issues/289)) ([0e68481](https://github.com/fliks-app/engine/commit/0e684819e5af891d6c2684d4bfd598e2fdd0ae67))
* **live:** redo on the cpu a run whose gpu decoder refuses the stream ([#293](https://github.com/fliks-app/engine/issues/293)) ([01fb724](https://github.com/fliks-app/engine/commit/01fb724e94e16edeb1177696adf46a936a3a9b52))
* **optimize:** measure savings on packets, before the output checks ([#292](https://github.com/fliks-app/engine/issues/292)) ([523bbe2](https://github.com/fliks-app/engine/commit/523bbe2cfa0730c0378bfee08927cb3260b6b5c2))

## [1.30.7](https://github.com/fliks-app/engine/compare/v1.30.6...v1.30.7) (2026-11-26)


### Bug Fixes

* **hw:** decode in software when the gpu cannot, for sprites, crop detection and live tv ([#282](https://github.com/fliks-app/engine/issues/282)) ([9070e6a](https://github.com/fliks-app/engine/commit/9070e6a587ff678e5504472a3687c2016034f25b))
* **live:** cut qsv, amf and nvenc segments on forced IDR keyframes ([#288](https://github.com/fliks-app/engine/issues/288)) ([2a9d4cb](https://github.com/fliks-app/engine/commit/2a9d4cbdc25c2bfd4685bb9a23c2cb6b9600894f)), closes [#286](https://github.com/fliks-app/engine/issues/286)

## [1.30.6](https://github.com/fliks-app/engine/compare/v1.30.5...v1.30.6) (2026-11-26)


### Bug Fixes

* **ocr:** read PGS subtitles that replace the one on screen with no gap ([#283](https://github.com/fliks-app/engine/issues/283)) ([470c243](https://github.com/fliks-app/engine/commit/470c24356d7cb60ec10b9077aba6584018e55be0))

## [1.30.5](https://github.com/fliks-app/engine/compare/v1.30.4...v1.30.5) (2026-11-26)


### Bug Fixes

* **jobs:** give mkvtoolnix a UTF-8 locale and keep its stdout errors ([#278](https://github.com/fliks-app/engine/issues/278)) ([62cedb6](https://github.com/fliks-app/engine/commit/62cedb6acf54357fc3f84620b4c88d81ce9c3351))
* **optimize:** refuse unreadable streams and keep the cause in errors ([#280](https://github.com/fliks-app/engine/issues/280)) ([b1fd59b](https://github.com/fliks-app/engine/commit/b1fd59ba070ffec4b1a97258692d3bb5bdb6509e))

## [1.30.4](https://github.com/fliks-app/engine/compare/v1.30.3...v1.30.4) (2026-11-24)


### Bug Fixes

* **paths:** map host paths before the absolute check and map sidecar paths ([#276](https://github.com/fliks-app/engine/issues/276)) ([00aa73b](https://github.com/fliks-app/engine/commit/00aa73bf6526299b9577945712cc14f8768ffe11))

## [1.30.3](https://github.com/fliks-app/engine/compare/v1.30.2...v1.30.3) (2026-11-24)


### Bug Fixes

* **session:** fork the cache key on the applied crop ([#274](https://github.com/fliks-app/engine/issues/274)) ([b4bbb90](https://github.com/fliks-app/engine/commit/b4bbb90f543ef60eb5c27e3097bcd095b9359bcf))

## [1.30.2](https://github.com/fliks-app/engine/compare/v1.30.1...v1.30.2) (2026-11-23)


### Bug Fixes

* **docker:** move the engine image to Ubuntu 26.04 ([#272](https://github.com/fliks-app/engine/issues/272)) ([832c343](https://github.com/fliks-app/engine/commit/832c34334faa851a3a24e190f863a45046d9b7fe))

## [1.30.1](https://github.com/fliks-app/engine/compare/v1.30.0...v1.30.1) (2026-11-23)


### Bug Fixes

* **engine:** bound control-plane bodies and apply the secret file rules to the token ([#270](https://github.com/fliks-app/engine/issues/270)) ([ca060c7](https://github.com/fliks-app/engine/commit/ca060c79f04ac233ecf21765676089cf750af7b5))

## [1.30.0](https://github.com/fliks-app/engine/compare/v1.29.1...v1.30.0) (2026-11-22)


### Features

* **gateway:** export the public port to the supervised host ([#267](https://github.com/fliks-app/engine/issues/267)) ([1ae733d](https://github.com/fliks-app/engine/commit/1ae733da81c1dcd3cdc426ee0973c53aea247b07))


### Bug Fixes

* **runtime:** close the review findings of the run supervision ([#266](https://github.com/fliks-app/engine/issues/266)) ([a9ae560](https://github.com/fliks-app/engine/commit/a9ae5605ede2e1eaea10dff38bacaf1700976e88))
* **runtime:** finish the hardware fallback and give the host time to drain ([#268](https://github.com/fliks-app/engine/issues/268)) ([f4c1691](https://github.com/fliks-app/engine/commit/f4c169186e1c2fdd314528f0d49ef15b84f34862))
* **runtime:** supervise runs, admit jobs and narrow the gateway ([#259](https://github.com/fliks-app/engine/issues/259)) ([1b2e98f](https://github.com/fliks-app/engine/commit/1b2e98fa66ae0b3864056d8facf204ae177301f3))

## [1.29.1](https://github.com/fliks-app/engine/compare/v1.29.0...v1.29.1) (2026-11-22)


### Bug Fixes

* **gateway:** forward the keyframes route to the host ([#257](https://github.com/fliks-app/engine/issues/257)) ([33521aa](https://github.com/fliks-app/engine/commit/33521aac1891b36875b27551442e536989b83e8d))

## [1.29.0](https://github.com/fliks-app/engine/compare/v1.28.0...v1.29.0) (2026-11-20)


### Features

* **hw:** log why each hardware backend was rejected ([#254](https://github.com/fliks-app/engine/issues/254)) ([0c65f05](https://github.com/fliks-app/engine/commit/0c65f0564aac9a1c70ed9bef00af73441a48d7a0))


### Bug Fixes

* **build:** download ONNX Runtime from NuGet ([#255](https://github.com/fliks-app/engine/issues/255)) ([f1bb05d](https://github.com/fliks-app/engine/commit/f1bb05d2860536fbe53d2ac3c470f8eedec91b01))

## [1.28.0](https://github.com/fliks-app/engine/compare/v1.27.0...v1.28.0) (2026-11-17)


### Features

* **jobs:** add a generic pcm job ([#252](https://github.com/fliks-app/engine/issues/252)) ([1e55bf9](https://github.com/fliks-app/engine/commit/1e55bf97bb84371a8a43ca6256d8c66133e48436))

## [1.27.0](https://github.com/fliks-app/engine/compare/v1.26.0...v1.27.0) (2026-11-17)


### Features

* **karaoke:** run model threads at low priority and separate on remote workers ([#250](https://github.com/fliks-app/engine/issues/250)) ([c81bd02](https://github.com/fliks-app/engine/commit/c81bd022225b11fc6d52427ef3928afd04d01397))

## [1.26.0](https://github.com/fliks-app/engine/compare/v1.25.0...v1.26.0) (2026-11-16)


### Features

* **karaoke:** add the w2v-bert music lyrics CTC model as an opt-in aligner ([#248](https://github.com/fliks-app/engine/issues/248)) ([4753dbf](https://github.com/fliks-app/engine/commit/4753dbf8c50b4e6bd2a94808084df03658d9f0b1))

## [1.25.0](https://github.com/fliks-app/engine/compare/v1.24.2...v1.25.0) (2026-11-16)


### Features

* **karaoke:** mark the words the alignment did not find ([#246](https://github.com/fliks-app/engine/issues/246)) ([c2679db](https://github.com/fliks-app/engine/commit/c2679db9f02b659965bba01857fd5ae1fa0e3136))

## [1.24.2](https://github.com/fliks-app/engine/compare/v1.24.1...v1.24.2) (2026-11-15)


### Bug Fixes

* **align:** time a line with a start and no end from its start ([#244](https://github.com/fliks-app/engine/issues/244)) ([2bbce92](https://github.com/fliks-app/engine/commit/2bbce926aade26e9279a6c3d578690bfcc944fbd))
* **align:** time a timed line the network finds nothing of inside its own times ([#242](https://github.com/fliks-app/engine/issues/242)) ([ef67578](https://github.com/fliks-app/engine/commit/ef67578bc3f20e20f58053d4f11e294508dd1171))


### Performance Improvements

* **sprite:** extract the frames in one decoding pass ([#236](https://github.com/fliks-app/engine/issues/236)) ([cd363c1](https://github.com/fliks-app/engine/commit/cd363c183119488303249d92215be9be9ad29b82))

## [1.24.1](https://github.com/fliks-app/engine/compare/v1.24.0...v1.24.1) (2026-11-15)


### Bug Fixes

* **serve:** follow the replacement of a killed job before answering a wait ([#240](https://github.com/fliks-app/engine/issues/240)) ([61fa861](https://github.com/fliks-app/engine/commit/61fa861d7b9823ed69614b4c2c7a9de25e9c4d26))

## [1.24.0](https://github.com/fliks-app/engine/compare/v1.23.0...v1.24.0) (2026-11-15)


### Features

* **karaoke:** align lyrics without trusting wrong line times ([#237](https://github.com/fliks-app/engine/issues/237)) ([597f533](https://github.com/fliks-app/engine/commit/597f53389ea34fca719cee5124fe6e97d3492431))

## [1.23.0](https://github.com/fliks-app/engine/compare/v1.22.0...v1.23.0) (2026-11-14)


### Features

* **karaoke:** CTC lyrics alignment and model manager v2 ([#234](https://github.com/fliks-app/engine/issues/234)) ([4831437](https://github.com/fliks-app/engine/commit/48314378585fbe9318c0d96ec2624c66e7816f59))


### Bug Fixes

* **runtime:** reap the run of a rendition the session no longer plays ([#232](https://github.com/fliks-app/engine/issues/232)) ([b84c447](https://github.com/fliks-app/engine/commit/b84c4476f70068d47fe9ffb0620c6910d0b108e4))

## [1.22.0](https://github.com/fliks-app/engine/compare/v1.21.3...v1.22.0) (2026-11-11)


### Features

* **serve:** report a segment request the client dropped while it waited ([#230](https://github.com/fliks-app/engine/issues/230)) ([08abebd](https://github.com/fliks-app/engine/commit/08abebd73972f6380413aa0226ae0fc40fcc91fd))

## [1.21.3](https://github.com/fliks-app/engine/compare/v1.21.2...v1.21.3) (2026-11-09)


### Bug Fixes

* **decide:** read video audio codecs only from video profile entries ([#226](https://github.com/fliks-app/engine/issues/226)) ([4a58a12](https://github.com/fliks-app/engine/commit/4a58a129e45fe9b34d4920b9a7aa913b4c3bc69b))

## [1.21.2](https://github.com/fliks-app/engine/compare/v1.21.1...v1.21.2) (2026-11-09)


### Bug Fixes

* **item:** run each part's encode to its end, throttled like a video run ([#225](https://github.com/fliks-app/engine/issues/225)) ([5239e25](https://github.com/fliks-app/engine/commit/5239e251d7a83cd0b6d4577218f379d83ab07735))
* **runtime:** kill playback runs instead of stopping them, move the cache to v2 ([#223](https://github.com/fliks-app/engine/issues/223)) ([fdd1c28](https://github.com/fliks-app/engine/commit/fdd1c280e1a07c85b290f03b14fdf2b479107b75))

## [1.21.1](https://github.com/fliks-app/engine/compare/v1.21.0...v1.21.1) (2026-11-09)


### Bug Fixes

* **item:** drop the segment a run's budget cuts off ([#221](https://github.com/fliks-app/engine/issues/221)) ([871ab7d](https://github.com/fliks-app/engine/commit/871ab7d9afe9d4c3954b941f0db5000206569fe1))

## [1.21.0](https://github.com/fliks-app/engine/compare/v1.20.0...v1.21.0) (2026-11-09)


### Features

* **karaoke:** run the Windows ML runtime of the machine, ship none of it ([#219](https://github.com/fliks-app/engine/issues/219)) ([fb01cc1](https://github.com/fliks-app/engine/commit/fb01cc12f1891c411991c3c1d9c623c108e236c4))

## [1.20.0](https://github.com/fliks-app/engine/compare/v1.19.1...v1.20.0) (2026-11-08)


### Features

* **karaoke:** run the recogniser on Vulkan, drop whisper base ([#217](https://github.com/fliks-app/engine/issues/217)) ([1e525d5](https://github.com/fliks-app/engine/commit/1e525d5464d8d2b7a84f2bc3dcbf705764645bd3))

## [1.19.1](https://github.com/fliks-app/engine/compare/v1.19.0...v1.19.1) (2026-11-08)


### Bug Fixes

* **karaoke:** catch gpu failures that only show in a run, cache migraphx programs ([#214](https://github.com/fliks-app/engine/issues/214)) ([8b32241](https://github.com/fliks-app/engine/commit/8b32241939425d00ceebaaf52447046f02db0e1b))
* **runtime:** report the served rung, not the client's pick ([#215](https://github.com/fliks-app/engine/issues/215)) ([74d6020](https://github.com/fliks-app/engine/commit/74d602031bdd8599cd2c03962680ed6c95780a01))

## [1.19.0](https://github.com/fliks-app/engine/compare/v1.18.0...v1.19.0) (2026-11-08)


### Features

* **karaoke:** run the model jobs on Windows ML, DirectML or the CPU ([#210](https://github.com/fliks-app/engine/issues/210)) ([e9d4191](https://github.com/fliks-app/engine/commit/e9d419157a6e246edcca79509fd7304eb2866f56))

## [1.18.0](https://github.com/fliks-app/engine/compare/v1.17.1...v1.18.0) (2026-11-08)


### Features

* **karaoke:** ship the karaoke tools in the macOS and Windows bundles ([#207](https://github.com/fliks-app/engine/issues/207)) ([c6c93e2](https://github.com/fliks-app/engine/commit/c6c93e21397bcef6c6414bad6c55bbe3831bc610))

## [1.17.1](https://github.com/fliks-app/engine/compare/v1.17.0...v1.17.1) (2026-11-08)


### Bug Fixes

* **karaoke:** openvino on the gpu, one download per model, licence notices ([#204](https://github.com/fliks-app/engine/issues/204)) ([f1913a6](https://github.com/fliks-app/engine/commit/f1913a638b055e9560c50acc8c4d38fda8817691))

## [1.17.0](https://github.com/fliks-app/engine/compare/v1.16.0...v1.17.0) (2026-11-08)


### Features

* **karaoke:** add models, Separate, Align and Melody jobs, key change ([#202](https://github.com/fliks-app/engine/issues/202)) ([2be44cc](https://github.com/fliks-app/engine/commit/2be44cccf26ce1ff29f6f24fd30c3ffa3272562e))

## [1.16.0](https://github.com/fliks-app/engine/compare/v1.15.4...v1.16.0) (2026-11-08)


### Features

* **probe:** read audio tags with lofty for music files ([#200](https://github.com/fliks-app/engine/issues/200)) ([6d8c070](https://github.com/fliks-app/engine/commit/6d8c0701a7332ffbed755fb7645ead6c2cef0ef6))

## [1.15.4](https://github.com/fliks-app/engine/compare/v1.15.3...v1.15.4) (2026-11-08)


### Bug Fixes

* **optimize:** cpu lane for cpu-only work, cover and stream checks, one encoder list ([#198](https://github.com/fliks-app/engine/issues/198)) ([d1cb3dc](https://github.com/fliks-app/engine/commit/d1cb3dc49a06d8bd8ffe4baa25051755e2503240))

## [1.15.3](https://github.com/fliks-app/engine/compare/v1.15.2...v1.15.3) (2026-11-08)


### Bug Fixes

* **engine:** fix the audit's bugs and drop two dead wire fields ([#196](https://github.com/fliks-app/engine/issues/196)) ([8e92d65](https://github.com/fliks-app/engine/commit/8e92d65e281f9f98c74e72b89146617d5c8b123f))

## [1.15.2](https://github.com/fliks-app/engine/compare/v1.15.1...v1.15.2) (2026-11-08)


### Bug Fixes

* **hw:** place on the capable GPU, id devices by PCI, hand failing-GPU jobs to another device ([#192](https://github.com/fliks-app/engine/issues/192)) ([764af2d](https://github.com/fliks-app/engine/commit/764af2d688780ba358dc779400beab8bd8fcdcba))

## [1.15.1](https://github.com/fliks-app/engine/compare/v1.15.0...v1.15.1) (2026-11-08)


### Bug Fixes

* **hw:** capable-device placement, per-session device, NVENC cards and MKV covers ([#190](https://github.com/fliks-app/engine/issues/190)) ([b62d53c](https://github.com/fliks-app/engine/commit/b62d53c4a5867e6039f6d6e57851862f77aeedd0))

## [1.15.0](https://github.com/fliks-app/engine/compare/v1.14.1...v1.15.0) (2026-11-08)


### Features

* **hw:** detect several GPUs and place playback and jobs per device ([#186](https://github.com/fliks-app/engine/issues/186)) ([123121a](https://github.com/fliks-app/engine/commit/123121ae0ceac04102ab1b5798cd90ff507a57d6))
* **worker:** announce one device per GPU with a per-device playback reserve ([#189](https://github.com/fliks-app/engine/issues/189)) ([8ce514a](https://github.com/fliks-app/engine/commit/8ce514a68c9771e57a3c2aae4a49e5641fa6380a))

## [1.14.1](https://github.com/fliks-app/engine/compare/v1.14.0...v1.14.1) (2026-11-08)


### Bug Fixes

* **worker:** reach an https host and fail a staged-read error as engine ([#185](https://github.com/fliks-app/engine/issues/185)) ([a8c0c0e](https://github.com/fliks-app/engine/commit/a8c0c0e7f5ee7ff2cfa010065f1cde94ee6912d8))

## [1.14.0](https://github.com/fliks-app/engine/compare/v1.13.0...v1.14.0) (2026-11-08)


### Features

* **worker:** add remote worker mode with resumable output upload ([#183](https://github.com/fliks-app/engine/issues/183)) ([e151c80](https://github.com/fliks-app/engine/commit/e151c808fbde6a130ff098d9995d5c60ce7e592d))

## [1.13.0](https://github.com/fliks-app/engine/compare/v1.12.1...v1.13.0) (2026-11-07)


### Features

* **decide:** carry the client device id on the device profile ([#182](https://github.com/fliks-app/engine/issues/182)) ([d7bd334](https://github.com/fliks-app/engine/commit/d7bd334ad8bacaa0ee7cad1786d1d8f656e7fb16))


### Bug Fixes

* **optimize:** report video copies and keep order, flags and attachments of the output ([#180](https://github.com/fliks-app/engine/issues/180)) ([c29351c](https://github.com/fliks-app/engine/commit/c29351c17917b58f72620cc27160ae0bc0e8fee9))

## [1.12.1](https://github.com/fliks-app/engine/compare/v1.12.0...v1.12.1) (2026-11-07)


### Bug Fixes

* **optimize:** fix the review findings of the worker, archive output and direct serve ([#178](https://github.com/fliks-app/engine/issues/178)) ([7e1165a](https://github.com/fliks-app/engine/commit/7e1165a051b72bc3dfd5bec08bd51b3f54f49e0b))

## [1.12.0](https://github.com/fliks-app/engine/compare/v1.11.1...v1.12.0) (2026-11-07)


### Features

* **optimizer:** wire queueing to engine plans and add the queue control api ([#175](https://github.com/fliks-app/engine/issues/175)) ([275cfc9](https://github.com/fliks-app/engine/commit/275cfc9078cb5ed4944449a891a381dcde5c256f))

## [1.11.1](https://github.com/fliks-app/engine/compare/v1.11.0...v1.11.1) (2026-11-07)


### Bug Fixes

* **optimize:** honour tooSlow skip and keep the cover art of video files ([#173](https://github.com/fliks-app/engine/issues/173)) ([69d1339](https://github.com/fliks-app/engine/commit/69d1339fb1f8679c57ce00cd39e746708824cc74))

## [1.11.0](https://github.com/fliks-app/engine/compare/v1.10.0...v1.11.0) (2026-11-07)


### Features

* **args:** archive profile for optimizing library files ([#169](https://github.com/fliks-app/engine/issues/169)) ([0cd5add](https://github.com/fliks-app/engine/commit/0cd5add904c9ae1ef6d7512c63f63017ef63a2c0))
* **jobs:** optimize and verify executors ([#171](https://github.com/fliks-app/engine/issues/171)) ([bd098a0](https://github.com/fliks-app/engine/commit/bd098a01f50cb0f90d9eea87f75596c23d43bf3d))
* **worker:** pull optimize and verify jobs from the host ([#172](https://github.com/fliks-app/engine/issues/172)) ([1b7a261](https://github.com/fliks-app/engine/commit/1b7a261c224d186836943697c071ab025bc80bda))

## [1.10.0](https://github.com/fliks-app/engine/compare/v1.9.2...v1.10.0) (2026-11-07)


### Features

* **protocol:** publish the worker contract and three probe facts ([#167](https://github.com/fliks-app/engine/issues/167)) ([a5132ad](https://github.com/fliks-app/engine/commit/a5132ad33a2f953574c82af84c60083b1af89948))

## [1.9.2](https://github.com/fliks-app/engine/compare/v1.9.1...v1.9.2) (2026-11-04)


### Bug Fixes

* **jobs:** check merge temporaries and publish without replacing on every platform ([#165](https://github.com/fliks-app/engine/issues/165)) ([d2e46bc](https://github.com/fliks-app/engine/commit/d2e46bcbf77be4bcd7ab539b712f2622969d4465)), closes [#162](https://github.com/fliks-app/engine/issues/162)

## [1.9.1](https://github.com/fliks-app/engine/compare/v1.9.0...v1.9.1) (2026-11-03)


### Bug Fixes

* **jobs:** delete the temporary file of a crashed merge at boot, from a journal ([#160](https://github.com/fliks-app/engine/issues/160)) ([f875eb5](https://github.com/fliks-app/engine/commit/f875eb5345f188d5b5a9be314132c2be9a493eb0))
* **jobs:** publish a merge without links through renameat2 no-replace ([#161](https://github.com/fliks-app/engine/issues/161)) ([cd4610c](https://github.com/fliks-app/engine/commit/cd4610c865bcb221c90c72cefaad82fd7ec390e2))
* **serve:** answer 404 for a segment of a discarded no-media run ([#158](https://github.com/fliks-app/engine/issues/158)) ([44aad73](https://github.com/fliks-app/engine/commit/44aad73cc9009737d92c259a63763dbb526c4e3a))
* **serve:** let a /cred/&lt;token&gt;/ path credential win over cookie and bearer ([#163](https://github.com/fliks-app/engine/issues/163)) ([8d8ec83](https://github.com/fliks-app/engine/commit/8d8ec83ab84403c2228ff517c3fce4481e81a8a9))

## [1.9.0](https://github.com/fliks-app/engine/compare/v1.8.0...v1.9.0) (2026-11-01)


### Features

* **auth:** pass device credentials through to the host resolver ([#156](https://github.com/fliks-app/engine/issues/156)) ([27c3308](https://github.com/fliks-app/engine/commit/27c330840a1daa25785218354a4b367b9a788f0a))
* **item:** play audio items as one HLS timeline, with AAC fallback ([#154](https://github.com/fliks-app/engine/issues/154)) ([a6c1e97](https://github.com/fliks-app/engine/commit/a6c1e974d3e50f9716141e1ca16f173bd41983b9))

## [1.8.0](https://github.com/fliks-app/engine/compare/v1.7.6...v1.8.0) (2026-11-01)


### Features

* **jobs:** merge audiobook parts into one m4b ([#153](https://github.com/fliks-app/engine/issues/153)) ([3a8a754](https://github.com/fliks-app/engine/commit/3a8a754293d6790ec6db6b7f14e98e4d5f17d07d))
* **probe:** read audio tags and cover, add a cover job and job families ([#151](https://github.com/fliks-app/engine/issues/151)) ([b1b9de5](https://github.com/fliks-app/engine/commit/b1b9de545874e04beac07db76e094ad573d538ca))

## [1.7.6](https://github.com/fliks-app/engine/compare/v1.7.5...v1.7.6) (2026-10-29)


### Bug Fixes

* **jobs:** raise a promoted background job to playback priority ([#149](https://github.com/fliks-app/engine/issues/149)) ([e66af74](https://github.com/fliks-app/engine/commit/e66af74015d46e5db0e0cdcde83bed47cf89db06))

## [1.7.5](https://github.com/fliks-app/engine/compare/v1.7.4...v1.7.5) (2026-10-29)


### Bug Fixes

* **runtime:** fail a run that produces no media instead of caching it ([#147](https://github.com/fliks-app/engine/issues/147)) ([6c53c96](https://github.com/fliks-app/engine/commit/6c53c965b77de3ea3d26891f9a6bbf15035aad2a))

## [1.7.4](https://github.com/fliks-app/engine/compare/v1.7.3...v1.7.4) (2026-10-29)


### Bug Fixes

* **args:** keep the Vulkan tone-map to sources a VAAPI decoder takes ([e15096f](https://github.com/fliks-app/engine/commit/e15096fddc801b58255d04c17199fc19f06aeea2))
* **live:** vet every hop of a vetted ffmpeg or ffprobe input ([d8b6097](https://github.com/fliks-app/engine/commit/d8b6097786975070a7589ff45abb8af4953c88cd))
* **remux:** check each MPEG-TS GOP against the grid before serving it ([5e14420](https://github.com/fliks-app/engine/commit/5e14420d434dd161732311196aef1790a3abe187))
* **session:** bump the segment timeline version ([68106ba](https://github.com/fliks-app/engine/commit/68106ba07ca3c54f7b4189781ff9e9298a33dc59))
* **subtitles:** serve a text track when another track of the file cannot convert ([85a8ae7](https://github.com/fliks-app/engine/commit/85a8ae79d3d0a3dc1aa6b804ab2cab5c2fa11dba))
* **token:** never adopt a token file or dir another user could control ([5e83e2c](https://github.com/fliks-app/engine/commit/5e83e2c0b62d3941ec43c513890c7d8b7d06ea94))

## [1.7.3](https://github.com/fliks-app/engine/compare/v1.7.2...v1.7.3) (2026-10-28)


### Bug Fixes

* **decide:** direct play a sample entry only for a client listing it ([#144](https://github.com/fliks-app/engine/issues/144)) ([91632db](https://github.com/fliks-app/engine/commit/91632db5566eaf0de43922ab70dd4698c77dd301))
* **runtime:** ask the host to retry an open that arrives before its config ([#142](https://github.com/fliks-app/engine/issues/142)) ([d3a08fa](https://github.com/fliks-app/engine/commit/d3a08faf8755614ef7e5098686f101ffcb864831))

## [1.7.2](https://github.com/fliks-app/engine/compare/v1.7.1...v1.7.2) (2026-10-28)


### Bug Fixes

* **remux:** scan an unscanned source before freezing its keyframe grid ([#140](https://github.com/fliks-app/engine/issues/140)) ([bcd9c91](https://github.com/fliks-app/engine/commit/bcd9c91efa6beba67e89c2215ee148353f024dd1))

## [1.7.1](https://github.com/fliks-app/engine/compare/v1.7.0...v1.7.1) (2026-10-26)


### Bug Fixes

* **decide:** serve the source when a requested eco rung saves nothing ([#138](https://github.com/fliks-app/engine/issues/138)) ([499701d](https://github.com/fliks-app/engine/commit/499701d384db04c4aedafa37bf4773a276da0f71))

## [1.7.0](https://github.com/fliks-app/engine/compare/v1.6.1...v1.7.0) (2026-10-26)


### Features

* **decide:** transcode interlaced sources ([#134](https://github.com/fliks-app/engine/issues/134)) ([d111af5](https://github.com/fliks-app/engine/commit/d111af50f783507e5d51b2017e0cda58a8419b5d))

## [1.6.1](https://github.com/fliks-app/engine/compare/v1.6.0...v1.6.1) (2026-10-25)


### Bug Fixes

* **session:** hash the burn-in subtitle into the profile hash ([#128](https://github.com/fliks-app/engine/issues/128)) ([a758a29](https://github.com/fliks-app/engine/commit/a758a29ed2d9e83c0fb13eec2aba62ed5918b72e))

## [1.6.0](https://github.com/fliks-app/engine/compare/v1.5.0...v1.6.0) (2026-10-25)


### Features

* **args:** burn in an external image subtitle file ([#126](https://github.com/fliks-app/engine/issues/126)) ([ee3a858](https://github.com/fliks-app/engine/commit/ee3a85876ede8c432b13ae35b9b6795af5701f2b))

## [1.5.0](https://github.com/fliks-app/engine/compare/v1.4.0...v1.5.0) (2026-10-25)


### Features

* **args:** deinterlace on the GPU when the backend has a deinterlacer ([#125](https://github.com/fliks-app/engine/issues/125)) ([b6f4869](https://github.com/fliks-app/engine/commit/b6f486932b689ed09b0732a0a971ac98514848d4))
* **hw:** decode VC-1 on the GPU ([#124](https://github.com/fliks-app/engine/issues/124)) ([79655f2](https://github.com/fliks-app/engine/commit/79655f2fafca89fc3877361b889306cd9299825d))
* **hw:** decode VP9 and MPEG-2 on the GPU ([#121](https://github.com/fliks-app/engine/issues/121)) ([8e29264](https://github.com/fliks-app/engine/commit/8e29264609155e9bb46c30207d7f184eb81e6aef))

## [1.4.0](https://github.com/fliks-app/engine/compare/v1.3.0...v1.4.0) (2026-10-25)


### Features

* **sessions:** let an open retire the session it replaces ([#118](https://github.com/fliks-app/engine/issues/118)) ([4f06d9a](https://github.com/fliks-app/engine/commit/4f06d9a3e778b48f9a2f4fd8ecd2a4eaf423538a))

## [1.3.0](https://github.com/fliks-app/engine/compare/v1.2.0...v1.3.0) (2026-10-25)


### Features

* **remux:** copy the video into MPEG-TS for TS clients ([#119](https://github.com/fliks-app/engine/issues/119)) ([085c443](https://github.com/fliks-app/engine/commit/085c443002e371bf2753c004f1c2bcb9eb033f09))


### Bug Fixes

* **audio:** limit the unnormalised stereo downmix at full scale ([#115](https://github.com/fliks-app/engine/issues/115)) ([45284eb](https://github.com/fliks-app/engine/commit/45284eb0234469d79bb90a020b267aaf134181a5))

## [1.2.0](https://github.com/fliks-app/engine/compare/v1.1.1...v1.2.0) (2026-10-25)


### Features

* **auth:** resolve the control token from env, then a conf file ([#114](https://github.com/fliks-app/engine/issues/114)) ([af7a872](https://github.com/fliks-app/engine/commit/af7a872d969e8ed1a5c3a562340b3541fedebf3b))


### Bug Fixes

* **runtime:** retry the gpu on every run instead of remembering a failure ([#110](https://github.com/fliks-app/engine/issues/110)) ([3b93210](https://github.com/fliks-app/engine/commit/3b93210c8e14d69344e72c9edbf27f1eba9bf3c4))
* **serve:** mark thumbnail sprites private in the cache header ([#113](https://github.com/fliks-app/engine/issues/113)) ([b043acb](https://github.com/fliks-app/engine/commit/b043acb06771b407c7eaca2ea88980e7235ecad7))

## [1.1.1](https://github.com/fliks-app/engine/compare/v1.1.0...v1.1.1) (2026-10-25)


### Bug Fixes

* **live:** refuse internal addresses for vetted upstreams ([#108](https://github.com/fliks-app/engine/issues/108)) ([dd579e0](https://github.com/fliks-app/engine/commit/dd579e06a5f6600f5066d2fa7b501767c7c940a9))

## [1.1.0](https://github.com/fliks-app/engine/compare/v1.0.2...v1.1.0) (2026-10-25)


### Features

* **args:** deinterlace interlaced sources when transcoding ([c5dc6c3](https://github.com/fliks-app/engine/commit/c5dc6c3edec52a18a8ed579a092beb8bccd785f8))


### Bug Fixes

* **args:** keep dialogue level when downmixing to stereo ([9dfa941](https://github.com/fliks-app/engine/commit/9dfa941a8afd17852382cccd8447404b7b50c461))
* **events:** close the stream of a subscriber that lagged ([e8657b3](https://github.com/fliks-app/engine/commit/e8657b3e44a64312fcb6851640bfd20eff1fe9e3))
* **runtime:** refuse a playback run below the free-space floor ([b775f6b](https://github.com/fliks-app/engine/commit/b775f6b09d82e3f814a7a7606a68c3c2488160e1))
* **runtime:** remember a hardware encoder failure for the whole process ([#105](https://github.com/fliks-app/engine/issues/105)) ([be274da](https://github.com/fliks-app/engine/commit/be274dab7a307309ee67f4e3de8b123909d2e586))


### Performance Improvements

* **runtime:** kill ffmpeg at once on seek and switch, wake a throttled run for a waiter ([#93](https://github.com/fliks-app/engine/issues/93)) ([78c5853](https://github.com/fliks-app/engine/commit/78c5853c5319f159582d7614eac826535fd8a9c5))
* **runtime:** no early companion for a session that starts at the beginning ([#107](https://github.com/fliks-app/engine/issues/107)) ([1f1e123](https://github.com/fliks-app/engine/commit/1f1e1231a9b39587e68b4985760c3e05d59f9e80))
* **runtime:** split the cores between concurrent software encodes ([#95](https://github.com/fliks-app/engine/issues/95)) ([3fbc327](https://github.com/fliks-app/engine/commit/3fbc327617ae5afe0895982d17541f49e7e1d6d5))
* **subtitles:** extract every text track of a file in one pass on the first embedded-track request ([a384c86](https://github.com/fliks-app/engine/commit/a384c869bd2b468b0830a79b9efd0a095e7b6706))
* **subtitles:** extract every text track of a file in one pass ([a384c86](https://github.com/fliks-app/engine/commit/a384c869bd2b468b0830a79b9efd0a095e7b6706))

## [1.0.2](https://github.com/fliks-app/engine/compare/v1.0.1...v1.0.2) (2026-10-22)


### Bug Fixes

* **hls:** never list a segment the transcode can't produce ([#90](https://github.com/fliks-app/engine/issues/90)) ([c97ac9e](https://github.com/fliks-app/engine/commit/c97ac9e19ffd171a824955fb98593477fa4ec7c3))
* **session:** bound the plan duration to the video end ([#92](https://github.com/fliks-app/engine/issues/92)) ([93a2961](https://github.com/fliks-app/engine/commit/93a2961743384bb83737cd4f3a991ec1af56dda6))

## [1.0.1](https://github.com/fliks-app/engine/compare/v1.0.0...v1.0.1) (2026-10-22)


### Bug Fixes

* **deps:** bump rustls-webpki to 0.103.16 ([#88](https://github.com/fliks-app/engine/issues/88)) ([bb29959](https://github.com/fliks-app/engine/commit/bb299595e82628329e12a481cd16c3bc85834cd7))

## [1.0.0](https://github.com/fliks-app/engine/compare/v0.5.4...v1.0.0) (2026-10-22)


### Miscellaneous Chores

* release 1.0.0 ([#86](https://github.com/fliks-app/engine/issues/86)) ([5678045](https://github.com/fliks-app/engine/commit/5678045bdb6e759d35c86b9f8723387349663cea))

## [0.5.4](https://github.com/fliks-app/engine/compare/v0.5.3...v0.5.4) (2026-10-22)


### Bug Fixes

* **decide:** resolve the requested rung among those that fit the source ([#78](https://github.com/fliks-app/engine/issues/78)) ([1e938c9](https://github.com/fliks-app/engine/commit/1e938c97ed47a734475dbd9a3340b1998248e095))

## [0.5.3](https://github.com/fliks-app/engine/compare/v0.5.2...v0.5.3) (2026-10-20)


### Performance Improvements

* **engine:** use mimalloc on linux ([#77](https://github.com/fliks-app/engine/issues/77)) ([0ecceb5](https://github.com/fliks-app/engine/commit/0ecceb55491ef8f6856a8488df6bf67f98b25e96))
* **serve:** stream files through one helper that reuses its buffer ([#75](https://github.com/fliks-app/engine/issues/75)) ([59a1b09](https://github.com/fliks-app/engine/commit/59a1b094c17fc710ea5b786d2392d4829e8732c7))

## [0.5.2](https://github.com/fliks-app/engine/compare/v0.5.1...v0.5.2) (2026-10-20)


### Miscellaneous Chores

* release 0.5.2 ([#73](https://github.com/fliks-app/engine/issues/73)) ([62f92d0](https://github.com/fliks-app/engine/commit/62f92d0b5311e7cea166d12be736c388d7a80707))

## [0.5.1](https://github.com/fliks-app/engine/compare/v0.5.0...v0.5.1) (2026-10-20)


### Bug Fixes

* **cache:** rank eviction by when an entry was served, not written ([#62](https://github.com/fliks-app/engine/issues/62)) ([af984ce](https://github.com/fliks-app/engine/commit/af984ce8d59004b69c0cdeaaabb0ea2ac5f2d017))
* **engine:** bound ffmpeg stderr reads, map the host path once, trim axum features ([#65](https://github.com/fliks-app/engine/issues/65)) ([4f84626](https://github.com/fliks-app/engine/commit/4f846262a3e90f4c2722bc17e3bc4a9419527ee8))
* **engine:** bound the resolver, init-track and lock caches ([#58](https://github.com/fliks-app/engine/issues/58)) ([ad9a90a](https://github.com/fliks-app/engine/commit/ad9a90ac4194523f986ea8242aac50de7a1038f5))
* **engine:** keep serving after a panic under a lock ([#66](https://github.com/fliks-app/engine/issues/66)) ([a1f1181](https://github.com/fliks-app/engine/commit/a1f1181720743aa0597ffb0f541bf3fca34a3fae))
* **serve:** bound on-demand ffmpeg runs and extract an embedded subtitle once ([#57](https://github.com/fliks-app/engine/issues/57)) ([36ec337](https://github.com/fliks-app/engine/commit/36ec337be2c22a3753980b075040424d1b598c1c))


### Performance Improvements

* **jobs:** index the job queue instead of scanning it ([#59](https://github.com/fliks-app/engine/issues/59)) ([b4e0723](https://github.com/fliks-app/engine/commit/b4e07233d96fff793161fde8410858c24fe14fde))
* **runtime:** list a run's directories in one blocking hop ([#60](https://github.com/fliks-app/engine/issues/60)) ([1073d12](https://github.com/fliks-app/engine/commit/1073d1298aac52e6041e233686ad9b266005afe0))
* **runtime:** read remux progress and the config without blocking ([#61](https://github.com/fliks-app/engine/issues/61)) ([1878656](https://github.com/fliks-app/engine/commit/18786568ef8e489afd8cc84857d1e7e606cc5314))
* **serve:** stop copying segments up to three times per request ([#55](https://github.com/fliks-app/engine/issues/55)) ([5cd9639](https://github.com/fliks-app/engine/commit/5cd9639521dd044545d88e16d12f5e0c23d04fe5))

## [0.5.0](https://github.com/fliks-app/engine/compare/v0.4.1...v0.5.0) (2026-10-18)


### Features

* **probe:** report every track disposition the player can mark ([#49](https://github.com/fliks-app/engine/issues/49)) ([03cb443](https://github.com/fliks-app/engine/commit/03cb443f03084f3e04b1e490aaa1bcc3ddef7810))

## [0.4.1](https://github.com/fliks-app/engine/compare/v0.4.0...v0.4.1) (2026-10-17)


### Bug Fixes

* **live:** a cancelled open no longer blocks its channel ([#47](https://github.com/fliks-app/engine/issues/47)) ([a1ece5c](https://github.com/fliks-app/engine/commit/a1ece5c6fc3a256223686c36ce4c492b81c683a9))

## [0.4.0](https://github.com/fliks-app/engine/compare/v0.3.2...v0.4.0) (2026-10-17)


### Features

* **live:** capacity veto per upstream, owner-only viewer denial ([#44](https://github.com/fliks-app/engine/issues/44)) ([805f908](https://github.com/fliks-app/engine/commit/805f908520dcc90aef4a271dafe4fa8d7fa87b1b))

## [0.3.2](https://github.com/fliks-app/engine/compare/v0.3.1...v0.3.2) (2026-10-15)


### Bug Fixes

* **supervise:** kill the host when its supervisor dies ([#40](https://github.com/fliks-app/engine/issues/40)) ([30e6be5](https://github.com/fliks-app/engine/commit/30e6be52e6e5b4587bafa50a905788e2c664ff5a))

## [0.3.1](https://github.com/fliks-app/engine/compare/v0.3.0...v0.3.1) (2026-10-15)


### Bug Fixes

* **release:** bump Cargo.lock with the workspace version ([#38](https://github.com/fliks-app/engine/issues/38)) ([88776ce](https://github.com/fliks-app/engine/commit/88776ce8fa7cd2935bec14f1c26fca361bdab8f3))

## [0.3.0](https://github.com/fliks-app/engine/compare/v0.2.0...v0.3.0) (2026-10-15)


### Features

* **core:** port hls playlists and mp4 segment packaging ([#16](https://github.com/fliks-app/engine/issues/16)) ([1e9dbb3](https://github.com/fliks-app/engine/commit/1e9dbb33c547aa6262b703377d48ed0f3c44fcb9))
* **core:** port session logic (seek matrix, throttle, cache, lifetimes) ([#12](https://github.com/fliks-app/engine/issues/12)) ([9367f33](https://github.com/fliks-app/engine/commit/9367f33e0c7f63760b410c97d46d67110ce4731e))
* **core:** port the ffmpeg argv builders as core::args ([#14](https://github.com/fliks-app/engine/issues/14)) ([739731e](https://github.com/fliks-app/engine/commit/739731edc04a72585b75814c00caa54ec5cb9d94))
* **core:** pure scan, fingerprint and subtitle extraction for background jobs ([#27](https://github.com/fliks-app/engine/issues/27)) ([31cbfad](https://github.com/fliks-app/engine/commit/31cbfad1d31c5d600678a79e70103ced2efa3937))
* **engine:** add the front-door gateway role (--upstream) ([#18](https://github.com/fliks-app/engine/issues/18)) ([e7736f0](https://github.com/fliks-app/engine/commit/e7736f0f3b5f34097a2401ab20febe472e773299))
* **engine:** background jobs on one ffmpeg budget, sprite job ([#28](https://github.com/fliks-app/engine/issues/28)) ([97bc8b5](https://github.com/fliks-app/engine/commit/97bc8b55899d856e05bf81deca5b1e74714e2229))
* **engine:** land intro matching and the subtitle jobs ([d968a11](https://github.com/fliks-app/engine/commit/d968a11858af6b98c694196b59d4e64c3d0f5992))
* **engine:** run a remote engine behind the nas gateway ([#37](https://github.com/fliks-app/engine/issues/37)) ([7398859](https://github.com/fliks-app/engine/commit/73988596a436bda9b9a892d8380093a357e4f69b))
* **engine:** session runtime, data plane, resolver client and events ([#19](https://github.com/fliks-app/engine/issues/19)) ([54054de](https://github.com/fliks-app/engine/commit/54054deb78d05aac1723112f79415c067b4f895c))
* **jobs:** demux MPEG-TS in rust for the scan's AAC walk ([#30](https://github.com/fliks-app/engine/issues/30)) ([50fd477](https://github.com/fliks-app/engine/commit/50fd4777fe3f7ec238221366aab2ad14bf43b38d))
* **jobs:** scan, fingerprint and subtitle extraction jobs ([#29](https://github.com/fliks-app/engine/issues/29)) ([dec9f49](https://github.com/fliks-app/engine/commit/dec9f492417a3f2721bedbc8d71bc543fa7413c6))
* **live:** expose the feeding upstream to hosts ([#33](https://github.com/fliks-app/engine/issues/33)) ([20148ff](https://github.com/fliks-app/engine/commit/20148ff2c2cd1d96eb8b2126187782674f200e4a))
* **live:** run live tv sessions in the engine ([#32](https://github.com/fliks-app/engine/issues/32)) ([7b17218](https://github.com/fliks-app/engine/commit/7b17218de512298e3e12c5ca413e75555f3d071b))
* **runtime:** remux runs, early companion and dolby vision codecs ([#20](https://github.com/fliks-app/engine/issues/20)) ([c6ba76c](https://github.com/fliks-app/engine/commit/c6ba76c285a2ff973ffe12ea6bb0e9b0e0a14520))


### Bug Fixes

* **api:** keep the lifetime config optional on the wire ([#15](https://github.com/fliks-app/engine/issues/15)) ([f543e0c](https://github.com/fliks-app/engine/commit/f543e0c63e04eafe9a594f3f9fccc90da1e50924))
* **api:** unique operationIds, deflake watchdog tests ([#31](https://github.com/fliks-app/engine/issues/31)) ([b8c823b](https://github.com/fliks-app/engine/commit/b8c823b0fbfdb046f2029c2c1bfe76129334e542))
* **runtime:** stop a session's jobs when it ends and kill hung ffmpeg runs ([#23](https://github.com/fliks-app/engine/issues/23)) ([1f61e62](https://github.com/fliks-app/engine/commit/1f61e621b8017783fcdae3e915021936c1ecb603))
* **serve:** answer 410 for an ended sid before any resolver call ([#26](https://github.com/fliks-app/engine/issues/26)) ([35cd8fc](https://github.com/fliks-app/engine/commit/35cd8fc729a94949790c8b7654efaa5682f5c831))

## [0.2.0](https://github.com/fliks-app/engine/compare/v0.1.0...v0.2.0) (2026-10-14)


### Features

* **api:** expose the detected hostCaps on /v1/capabilities ([#11](https://github.com/fliks-app/engine/issues/11)) ([0348692](https://github.com/fliks-app/engine/commit/03486927c223f90768444d2a4c9e6970352a1c67))
* **core:** port the playback decision and size estimates ([#4](https://github.com/fliks-app/engine/issues/4)) ([9f94201](https://github.com/fliks-app/engine/commit/9f94201fd81aed4a8cc7deb6ea18f5eda462d50c))
* **hw:** detect host capabilities in the engine ([#6](https://github.com/fliks-app/engine/issues/6)) ([7a64407](https://github.com/fliks-app/engine/commit/7a644073ae30d28f55b369fa957924336502c460))
* **probe:** decode crop samples on the gpu with a software fallback ([#8](https://github.com/fliks-app/engine/issues/8)) ([6e3bdca](https://github.com/fliks-app/engine/commit/6e3bdca1e0e0781e37ff52877958beffbf77e748))
* **probe:** port media probing to the engine ([#7](https://github.com/fliks-app/engine/issues/7)) ([2b02adc](https://github.com/fliks-app/engine/commit/2b02adca51bb815cbdd1d62cfac4213d69200504))

## 0.1.0 (2026-10-14)


### Features

* **api:** add wire types with media info round-trip ([32a8fd4](https://github.com/fliks-app/engine/commit/32a8fd486cf5f519d55fb959c3fdd8b8c89580f3))
* **engine:** add control plane, supervisor and openapi generator ([5bb60f1](https://github.com/fliks-app/engine/commit/5bb60f1d4c81cf94b740cc8e9babc82b4cd7297b))
* **supervise:** kill the child tree with the engine on windows ([#2](https://github.com/fliks-app/engine/issues/2)) ([69678fd](https://github.com/fliks-app/engine/commit/69678fdc751e65dd460c3813034cb0611961b388))
