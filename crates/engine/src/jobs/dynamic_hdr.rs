//! A re-encode that keeps HDR10+ and Dolby Vision: the encoder's video crosses the engine, which
//! puts each source frame's metadata back before the muxer. Spec: `docs/spec/jobs.md` section 11.
use super::run::{Ran, pipeline_err, report, source_of, verdict};
use super::{Cmd, Ctx};
use crate::proc::{Ffmpeg, Pipes};
use fliks_engine_core::api::JobErrorClass as Class;
use fliks_engine_core::args::PIPE_OFFSET_SECONDS;
use fliks_engine_core::mp4::{
    DynamicHdr, FrameHdr, Mp4Error, PIPE_TIMESCALE, PipeTrack, inject_fragment, read_samples,
};
use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The three runs: the encoder and a copy of the source's video, both to stdout, and the muxer.
pub(super) struct Runs {
    pub encode: Vec<String>,
    pub source: Vec<String>,
    pub mux: Vec<String>,
}

/// Why there is no output.
pub(super) enum Fault {
    /// The source lacks the metadata on some frame: the video cannot be encoded without a loss.
    Missing(String),
    Failed(String),
}

/// Which side ended the injection.
#[derive(Debug)]
enum Stop {
    Missing(String),
    Malformed(String),
    Encoder(Error),
    Source(Error),
    Mux(Error),
}

impl From<Mp4Error> for Stop {
    fn from(e: Mp4Error) -> Self {
        Self::Malformed(e.to_string())
    }
}

/// One supervised group, its progress the muxer's; `fps` bounds how far two frames may be matched.
pub(super) async fn run(
    ctx: &Ctx,
    runs: Runs,
    hdr: DynamicHdr,
    fps: Option<f64>,
    total: f64,
    (from, to): (f64, f64),
) -> Result<Ran, Fault> {
    let source = source_of(&runs.encode).to_string();
    let cmd = |argv: &[String], decode_errors| {
        let pipes = Pipes {
            decode_errors,
            ..Pipes::stdout()
        };
        Cmd::new("ffmpeg", &ctx.rt.ffmpeg, argv, pipes)
    };
    let cmds = vec![
        cmd(&runs.encode, true),
        cmd(&runs.source, false),
        cmd(&runs.mux, false),
    ];
    let half_frame = f64::from(PIPE_TIMESCALE) / fps.filter(|f| *f > 0.0).unwrap_or(60.0) / 2.0;
    let c = ctx.clone();
    ctx.pipeline(ctx.run_timeout_ms(), cmds, |p| async move {
        let [encode, reader, mux] = [&p[0], &p[1], &p[2]];
        let (Some(video), Some(frames), Some(sink)) = (
            encode.take_stdout(),
            reader.take_stdout(),
            mux.take_stdin().await,
        ) else {
            return Err(Fault::Failed(Class::Engine.message("a pipe is missing")));
        };
        // The mux also copies the source's other tracks: waited for only after a good encode.
        let injected = async {
            let done = inject(video, Source::new(frames, hdr), sink, half_frame as i64).await;
            let wait = match &done {
                Ok(()) => encode.wait().await.code == Some(0),
                Err(stop) => matches!(stop, Stop::Mux(_)),
            };
            if wait { Ok(done) } else { Err(done) }
        };
        let progress = async {
            report(&c, mux, total, from, to).await;
            Ok(())
        };
        let done = match tokio::try_join!(injected, progress) {
            Ok((done, ())) | Err(done) => done,
        };
        settle(done, [encode, reader, mux], &source).await
    })
    .await
    .map_err(|e| Fault::Failed(pipeline_err(e)))?
}

/// The verdict: the run at fault speaks first, a broken pipe is only its echo.
async fn settle(
    done: Result<(), Stop>,
    [encode, reader, mux]: [&Ffmpeg; 3],
    source: &str,
) -> Result<Ran, Fault> {
    let failed = |e: String| Fault::Failed(e);
    let at_fault = match &done {
        Err(Stop::Missing(why)) => return Err(Fault::Missing(why.clone())),
        Err(Stop::Malformed(why)) => return Err(failed(Class::Engine.message(why))),
        Err(Stop::Mux(_)) => mux,
        Err(Stop::Source(_)) => reader,
        Err(Stop::Encoder(_)) | Ok(()) => encode,
    };
    let ran = verdict(at_fault, source).await.map_err(failed)?;
    match done {
        Ok(()) => {
            verdict(mux, source).await.map_err(failed)?;
            Ok(ran)
        }
        // The reader ended well: the frame, or its metadata, is not in the source.
        Err(Stop::Source(e)) => Err(Fault::Missing(e.to_string())),
        Err(Stop::Encoder(e) | Stop::Mux(e)) => {
            Err(failed(Class::Engine.message(format!("video pipe: {e}"))))
        }
        Err(Stop::Missing(why) | Stop::Malformed(why)) => Err(failed(why)),
    }
}

/// The next top-level box, whole; `None` at the end of the stream.
async fn next_box(r: &mut (impl AsyncRead + Unpin)) -> Result<Option<Vec<u8>>, Error> {
    let mut b = Vec::with_capacity(8);
    if r.take(8).read_to_end(&mut b).await? == 0 {
        return Ok(None);
    }
    let size = match b.first_chunk::<4>() {
        Some(n) if b.len() == 8 => u32::from_be_bytes(*n),
        _ => return Err(ErrorKind::UnexpectedEof.into()),
    };
    // Fragments last a second: neither a 64-bit size nor an open-ended box can appear.
    if size < 8 {
        return Err(Error::new(ErrorKind::InvalidData, "unexpected box size"));
    }
    let body = u64::from(size) - 8;
    if r.take(body).read_to_end(&mut b).await? as u64 != body {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(b))
}

/// The source's metadata by display time, read as far as the encoder has come.
struct Source<R> {
    pipe: R,
    hdr: DynamicHdr,
    track: Option<PipeTrack>,
    moof: Vec<u8>,
    frames: BTreeMap<i64, FrameHdr>,
    /// Every frame displayed before this has been read.
    read_to: i64,
    ended: bool,
}

impl<R: AsyncRead + Unpin> Source<R> {
    fn new(pipe: R, hdr: DynamicHdr) -> Self {
        Self {
            pipe,
            hdr,
            track: None,
            moof: vec![],
            frames: BTreeMap::new(),
            read_to: i64::MIN,
            ended: false,
        }
    }

    async fn read_past(&mut self, pts: i64) -> Result<(), Stop> {
        while self.read_to <= pts && !self.ended {
            let Some(b) = next_box(&mut self.pipe).await.map_err(Stop::Source)? else {
                self.ended = true;
                break;
            };
            match (&b[4..8], &self.track) {
                (b"moov", _) => self.track = Some(PipeTrack::parse(&b)?),
                (b"moof", _) => self.moof = b,
                (b"mdat", Some(t)) => {
                    let (frames, end) = read_samples(t, &self.moof, &b[8..], &self.hdr)?;
                    self.frames.extend(frames);
                    self.read_to = end;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The metadata of the frame nearest to `pts`, within `tolerance`.
    fn take(&mut self, pts: i64, tolerance: i64) -> Result<FrameHdr, String> {
        let at = f64::from(PIPE_TIMESCALE);
        let second = pts as f64 / at - f64::from(PIPE_OFFSET_SECONDS);
        let near = self
            .frames
            .range(pts - tolerance..=pts + tolerance)
            .map(|(k, _)| *k)
            .min_by_key(|k| (k - pts).abs());
        let frame = near
            .and_then(|k| self.frames.remove(&k))
            .ok_or_else(|| format!("no source frame at {second:.3}s"))?;
        match self.hdr.missing(&frame) {
            Some(what) => Err(format!("no {what} metadata at {second:.3}s")),
            None => Ok(frame),
        }
    }
}

/// The encoder's fragments into the muxer, each frame with its source's metadata.
async fn inject<R: AsyncRead + Unpin>(
    mut video: impl AsyncRead + Unpin,
    mut source: Source<R>,
    mut mux: impl AsyncWrite + Unpin,
    tolerance: i64,
) -> Result<(), Stop> {
    let (mut track, mut moof) = (None, vec![]);
    while let Some(b) = next_box(&mut video).await.map_err(Stop::Encoder)? {
        match (&b[4..8], &track) {
            (b"ftyp", _) => mux.write_all(&b).await.map_err(Stop::Mux)?,
            (b"moov", _) => {
                track = Some(PipeTrack::parse(&b)?);
                let init = source.hdr.init(&b)?;
                mux.write_all(&init).await.map_err(Stop::Mux)?;
            }
            (b"moof", _) => moof = b,
            (b"mdat", Some(t)) => {
                if let Some(last) = t.last_pts(&moof)? {
                    source.read_past(last + tolerance).await?;
                }
                let mut missing = None;
                let out = inject_fragment(t, &moof, &b[8..], |pts| {
                    source.take(pts, tolerance).map_err(|why| {
                        missing = Some(why.clone());
                        Mp4Error::Msg(why)
                    })
                });
                let out = match (out, missing) {
                    // A reader that died left the frames out: the fault is its own.
                    (Err(_), Some(why)) if source.ended => {
                        return Err(Stop::Source(Error::new(ErrorKind::UnexpectedEof, why)));
                    }
                    (Err(_), Some(why)) => return Err(Stop::Missing(why)),
                    (out, _) => out?,
                };
                let bytes = [&out.moof, &out.mdat_header]
                    .into_iter()
                    .chain(&out.samples);
                for part in bytes {
                    mux.write_all(part).await.map_err(Stop::Mux)?;
                }
            }
            // The random access index holds offsets that moved.
            _ => {}
        }
    }
    mux.shutdown().await.map_err(Stop::Mux)
}
