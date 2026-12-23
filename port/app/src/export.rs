//! Exports, on a thread of their own with their own engine (the preview keeps
//! running): PNG, MP4 (H.264/HEVC through Media Foundation, with the clip's
//! sound) and GIF. Frame by frame as the Mac's exporters do: a clip's frame
//! n is seeded n + 1; a still becomes a video `seconds` long.
//!
//! An MP4 whose encoder fails is made again with Windows' own (`retrying`),
//! and every export that fails is written to the crash log with what it was
//! doing and the memory there was (issue #34: "out of memory" after two or
//! three exports, and nothing to say whose memory).

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use ntscrt_engine::crop::Crop;
use std::collections::HashMap;

use ntscrt_engine::timeline::{Evaluator, Keyframe, ShaderMeta};
use ntscrt_engine::{ntsc_values_json, DownscaleSpec, Engine, HowlRender, Image, NtscSetting, NtscSettings, Settings};
use ntscrt_media::{Codec, Encoder, VideoReader, VideoWriter};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Mp4(Codec),
    Gif,
    /// A Screen Loop draft: the video's frames, kept in memory (`Job::sink`).
    Frames,
}

#[derive(Clone)]
pub enum Media {
    Still(Image),
    Video(PathBuf),
}

#[derive(Clone)]
pub struct Job {
    pub format: Format,
    pub path: PathBuf,
    pub size: (u32, u32),
    pub media: Media,
    pub crop: Option<Crop>,
    /// The look; `frame` is set per frame, and the Downscale's height follows
    /// the cropped picture (width and method from here).
    pub settings: Settings,
    /// PNG: the frame (a clip's) or the noise seed (a still's).
    pub png_frame: usize,
    /// PNG: the playhead (0…1), for the animation's values.
    pub png_t: f64,
    /// Video: bitrate and loop count; a still's length and frame rate.
    pub bitrate: u32,
    pub loops: usize,
    pub still_seconds: f64,
    pub still_fps: u32,
    pub gif_fps: u32,
    /// Keyframes (with the shader's step grid and the NTSC schema): each
    /// frame takes the animation's values at its place in the timeline.
    pub timeline: Option<(Vec<Keyframe>, HashMap<String, ShaderMeta>, Vec<NtscSetting>)>,
    /// Screen Loop: the camera's settings and the render's length. (Its
    /// exports run without Digital video, and so without One field.)
    pub howl: Option<HowlRender>,
    /// Stop after this many frames (drafts).
    pub frame_limit: Option<usize>,
    /// Where `Format::Frames` puts its frames.
    pub sink: Option<Arc<Mutex<Vec<Image>>>>,
}

#[derive(Default)]
pub struct Progress {
    /// Thousandths done.
    pub done: AtomicU32,
    pub cancel: AtomicBool,
    /// The encoder failed, and the export has started over with Windows' own.
    pub again: AtomicBool,
}

/// What the window says while an export is on its second try.
pub const AGAIN: &str = "The video encoder failed. Starting over with Windows' own encoder, which is slower.";

/// What an export is doing, for the log when it fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Device,
    Open,
    Encoder,
    /// Frame n of so many (from 1).
    Render(usize, usize),
    Write(usize, usize),
    Finish,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Step::Device => f.write_str("starting the graphics device"),
            Step::Open => f.write_str("opening the picture or clip"),
            Step::Encoder => f.write_str("starting the video encoder"),
            Step::Render(n, of) => write!(f, "rendering frame {n} of {of}"),
            Step::Write(n, of) => write!(f, "writing frame {n} of {of}"),
            Step::Finish => f.write_str("finishing the file"),
        }
    }
}

/// An export that failed: why, at what, and the memory there was while it
/// still held what it was using.
struct Failure {
    error: anyhow::Error,
    step: Step,
    /// The graphics adapter it rendered on, once there was one.
    device: Option<String>,
    memory: String,
}

/// Exports started since the app was.
static STARTED: AtomicU32 = AtomicU32::new(0);

pub fn run(job: Job, progress: Arc<Progress>) -> Result<String> {
    let nth = STARTED.fetch_add(1, Ordering::Relaxed) + 1;
    retrying(&progress, |encoder| attempt(&job, &progress, encoder), |failure, encoder| crate::crash::log(&entry(&job, nth, failure, encoder))).map_err(|e| {
        if progress.cancel.load(Ordering::Relaxed) {
            return e;
        }
        anyhow!("{e:#} (details in {})", crate::crash::log_path().display())
    })
}

/// Try with the graphics card's encoder; if the encoder is what failed, the
/// whole export again with Windows' own. (From the first frame: the
/// encoder's trouble can come back many frames after the one that caused
/// it, or only as the file is closed, and what was written by then is no
/// use.) Each failure is logged; a canceled export is none.
fn retrying(
    progress: &Progress,
    mut attempt: impl FnMut(Encoder) -> std::result::Result<String, Failure>,
    mut log: impl FnMut(&Failure, Encoder),
) -> Result<String> {
    let first = match attempt(Encoder::Hardware) {
        Ok(said) => return Ok(said),
        Err(failure) => failure,
    };
    if progress.cancel.load(Ordering::Relaxed) {
        return Err(first.error);
    }
    log(&first, Encoder::Hardware);
    if !ntscrt_media::encoder_failed(&first.error) {
        return Err(first.error);
    }
    progress.done.store(0, Ordering::Relaxed);
    progress.again.store(true, Ordering::Relaxed);
    let second = match attempt(Encoder::Software) {
        Ok(said) => return Ok(format!("{said}. The video encoder failed on the first try, so Windows' own encoder made this file.")),
        Err(failure) => failure,
    };
    if progress.cancel.load(Ordering::Relaxed) {
        return Err(second.error);
    }
    log(&second, Encoder::Software);
    // (No encoder for this codec at all: said once.)
    let (one, two) = (format!("{:#}", first.error), format!("{:#}", second.error));
    Err(if one == two { first.error } else { anyhow!("{one}; and with Windows' own encoder: {two}") })
}

/// A failed export's entry in the crash log. People post that file, so it
/// says what kind of file was being made and not where or of what.
fn entry(job: &Job, nth: u32, failure: &Failure, encoder: Encoder) -> String {
    let mut error = format!("{:#}", failure.error);
    let source = match &job.media {
        Media::Video(p) => Some(p),
        Media::Still(_) => None,
    };
    for path in std::iter::once(&job.path).chain(source) {
        let path = path.display().to_string();
        if !path.is_empty() {
            error = error.replace(&path, "<file>");
        }
    }
    let kind = match job.format {
        Format::Png => "PNG",
        Format::Mp4(Codec::H264) => "MP4 (H.264)",
        Format::Mp4(Codec::Hevc) => "MP4 (HEVC)",
        Format::Gif => "GIF",
        Format::Frames => "Screen Loop draft",
    };
    let mut lines = vec![
        format!("export {nth} of this run failed while {}: {error}", failure.step),
        format!("  {kind}, {} × {}, from a {}", job.size.0, job.size.1, if source.is_some() { "video" } else { "still" }),
    ];
    if let Format::Mp4(codec) = job.format {
        let with = match encoder {
            Encoder::Hardware => "the graphics card's, if it has one",
            Encoder::Software => "Windows' own",
        };
        let has = match ntscrt_media::hardware_encoders(codec) {
            Some(names) if names.is_empty() => "none".to_string(),
            Some(names) => names.join(", "),
            None => "not known".to_string(),
        };
        lines.push(format!("  encoder: {with}; graphics card encoders on this PC: {has}"));
    }
    lines.push(format!("  rendering on: {}", failure.device.as_deref().unwrap_or("no device yet")));
    lines.push(format!("  memory then: {}", failure.memory));
    if encoder == Encoder::Hardware && ntscrt_media::encoder_failed(&failure.error) {
        lines.push("  starting over with Windows' own encoder (another entry follows if that fails too)".into());
    }
    lines.join("\n")
}

/// The memory there is: each graphics card's, and the PC's.
fn memory_now() -> String {
    let said: Vec<String> = [crate::recover::video_memory(), crate::frame_cache::memory_left()].into_iter().flatten().collect();
    if said.is_empty() { "not known".into() } else { said.join("; ") }
}

/// One try at the export. On a failure the memory is read before anything
/// it used is let go.
fn attempt(job: &Job, progress: &Progress, encoder: Encoder) -> std::result::Result<String, Failure> {
    let step = Cell::new(Step::Device);
    let failed = |error, engine: Option<&Engine>| Failure {
        error,
        step: step.get(),
        device: engine.map(|e| format!("{} ({:?})", e.adapter_info().name, e.adapter_info().backend)),
        memory: memory_now(),
    };
    let mut engine = Engine::new().map_err(|e| failed(e, None))?;
    let mut writer = None;
    make(job, progress, encoder, &step, &mut engine, &mut writer).map_err(|e| failed(e, Some(&engine)))
}

fn make(job: &Job, progress: &Progress, encoder: Encoder, step: &Cell<Step>, engine: &mut Engine, writer: &mut Option<VideoWriter>) -> Result<String> {
    step.set(Step::Open);
    let mut reader = match &job.media {
        Media::Video(p) => Some(VideoReader::open(p)?),
        Media::Still(_) => None,
    };
    if let Some(p) = std::env::var_os("NTSCRT_DUMP_SETTINGS") {
        let _ = std::fs::write(p, format!("{:#?}\nsize {:?} png_frame {}", job.settings, job.size, job.png_frame));
    }
    let info = reader.as_ref().map(|r| r.info());
    // A clip's earlier frames, for the Digital stage's re-runs.
    let mut clip = match (&job.media, &job.settings.digital) {
        (Media::Video(p), Some(_)) => Some(crate::clip_frames::ClipFrames::open(p, job.crop)?),
        _ => None,
    };
    let evaluator = job.timeline.as_ref().and_then(|(keys, meta, ntsc)| Evaluator::new(keys, meta.clone(), ntsc));
    // The glitch knobs as set (keys interpolate over them).
    let glitch_base = job.settings.glitch.as_ref().map(|g| g.settings.clone());
    // The animation's values at `t` (0…1) over the look's, and the receiver
    // at `seconds` (exports run their own receiver from zero, frame by frame).
    let animate = |s: &mut Settings, t: f64, seconds: f64| {
        if let (Some(g), Some(base)) = (s.glitch.as_mut(), &glitch_base) {
            g.time = seconds;
            g.history = None;
            g.settings = base.clone();
            if let Some(ev) = &evaluator {
                for (k, v) in ev.glitch(t) {
                    if let Some(f) = v.as_f64() {
                        g.settings.values.insert(k, f);
                    }
                }
            }
        }
        let Some(ev) = &evaluator else { return };
        if let Some(shader) = s.shader.as_mut() {
            let mut values: HashMap<String, f32> = shader.params.iter().cloned().collect();
            values.extend(ev.shader(t));
            shader.params = values.into_iter().collect();
            shader.params.sort_by(|a, b| a.0.cmp(&b.0));
        }
        if s.ntsc.is_some() {
            let n = ev.ntsc(t);
            if !n.is_empty() {
                s.ntsc = Some(NtscSettings::Json(ntsc_values_json(&n)));
            }
        }
    };
    // The picture for a frame (cropped), and the settings with its seed and
    // the Digital stage's frame (n at `fps`; None keeps the look's, for PNG).
    let mut picture = |clip_frame: usize, seed: usize, digital: Option<(i64, f64)>| -> Result<(Settings, Image)> {
        let pic = match (&job.media, reader.as_mut()) {
            (Media::Video(_), Some(r)) => {
                let f = r.frame(clip_frame)?;
                Image::new(f.width, f.height, f.rgba)
            }
            (Media::Still(img), _) => img.clone(),
            _ => bail!("nothing to export"),
        };
        let pic = match job.crop { Some(c) => c.apply(&pic), None => pic };
        let mut s = job.settings.clone();
        if let Some(d) = s.downscale {
            let spec = DownscaleSpec::for_width(d.width, (pic.width, pic.height), d.method);
            s.downscale = Some(if d.line_height > 1 { spec.one_field() } else { spec });
        }
        let downscale = s.downscale;
        if let Some(df) = s.digital.as_mut() {
            df.capture = ntscrt_engine::DigitalFrame::capture_size((pic.width, pic.height), downscale.map(|d| (d.width, d.picture_height())));
            if let Some((n, fps)) = digital {
                df.frame = n;
                df.source_fps = fps;
            }
        }
        s.frame = seed;
        Ok((s, pic))
    };
    // The frame's picture into the engine: the camera's, with a Screen Loop
    // (built up on the first frame, before anything is written).
    let mut ran_up = false;
    let mut source = |engine: &mut Engine, s: &Settings, pic: Image, seconds: f64, fps: f64| -> Result<()> {
        if job.howl.is_none() {
            engine.set_source(pic);
            return Ok(());
        }
        if !ran_up {
            ran_up = true;
            let mut first = s.clone();
            if let Some(g) = first.glitch.as_mut() {
                g.time = 0.0;
            }
            engine.howl_run_up(&pic, &first, fps, &|| progress.cancel.load(Ordering::Relaxed))?;
        }
        let camera = engine.howl_camera(&pic, seconds)?;
        engine.set_source(camera);
        Ok(())
    };
    if let Some(render) = &job.howl {
        // The chain input: the Downscale's size for the (cropped) picture, else the picture's.
        let size = match (&job.media, info) {
            (Media::Still(img), _) => (img.width, img.height),
            (_, Some(v)) => (v.width, v.height),
            _ => (0, 0),
        };
        let size = job.crop.map_or(size, |c| {
            let (_, _, w, h) = c.rect(size.0, size.1);
            (w, h)
        });
        let chain_input = job.settings.downscale.map_or(size, |d| {
            let spec = DownscaleSpec::for_width(d.width, size, d.method);
            (spec.width, spec.height)
        });
        engine.howl_begin(render.clone(), job.settings.shader.as_ref(), chain_input)?;
    }
    let limit = job.frame_limit.unwrap_or(usize::MAX);
    let tick = |i: usize, n: usize| -> Result<()> {
        progress.done.store(((i + 1) * 1000 / n.max(1)) as u32, Ordering::Relaxed);
        if progress.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        Ok(())
    };

    match job.format {
        Format::Png => {
            let seed = if info.is_some() { job.png_frame + 1 } else { job.png_frame };
            let (mut s, pic) = picture(job.png_frame, seed, None)?;
            let seconds = s.glitch.as_ref().map_or(0.0, |g| g.time);
            // A still keeps the timeline's history: the receiver re-runs the
            // keyframed values up to this moment, as the Mac's PNG export does
            // (videos run their own receiver frame by frame instead).
            let history = s.glitch.as_ref().and_then(|g| g.history.clone());
            animate(&mut s, job.png_t, seconds);
            if let Some(g) = s.glitch.as_mut() {
                g.history = history;
            }
            step.set(Step::Render(1, 1));
            engine.set_source(pic);
            let img = crate::clip_frames::with_visitor(&mut clip, |v| engine.render_export(&s, job.size, v))?;
            step.set(Step::Finish);
            image::RgbaImage::from_raw(img.width, img.height, img.rgba).context("image")?.save(&job.path)?;
            progress.done.store(1000, Ordering::Relaxed);
            Ok(format!("Saved {} ({} × {})", job.path.display(), job.size.0, job.size.1))
        }
        Format::Mp4(_) | Format::Frames => {
            let (fps, frames, loops, audio) = match info {
                Some(v) => (v.fps_rational, v.total_frames, job.loops.max(1), match &job.media {
                    Media::Video(p) => Some(p.clone()),
                    _ => None,
                }),
                None => ((job.still_fps, 1), (job.still_seconds * job.still_fps as f64).round().max(1.0) as usize, 1, None),
            };
            // A draft stops early, so it goes without the clip's sound.
            let audio = if job.frame_limit.is_some() { None } else { audio };
            if let Format::Mp4(codec) = job.format {
                step.set(Step::Encoder);
                *writer = Some(VideoWriter::create(&job.path, job.size, fps, codec, encoder, job.bitrate, audio.as_deref(), loops)?);
            }
            let total = (frames * loops).min(limit);
            let pipeline = job.howl.is_none() && writer.is_some();
            let mut digital = ntscrt_engine::codec::DigitalVideoRenderer::new();
            let mut prepare = |i: usize, clip: &mut Option<crate::clip_frames::ClipFrames>| -> Result<(Settings, Image)> {
                let clip_frame = i % frames;
                // Each pass renders the same frames again (seeded alike).
                // The Digital stage: a clip's frame at its rate (the Mac's
                // passFrame), a still's at the still's rate.
                let digital_fps = info.map_or(job.still_fps.max(1) as f64, |v| (v.fps as f32).max(1.0) as f64);
                let (mut s, mut pic) = picture(clip_frame, clip_frame + 1, Some((clip_frame as i64, digital_fps)))?;
                let seconds = i as f64 * fps.1 as f64 / fps.0 as f64;
                animate(&mut s, clip_frame as f64 / frames.saturating_sub(1).max(1) as f64, seconds);
                if pipeline {
                    // This frame belongs only to the export. Process it in
                    // place and keep a single codec across loop boundaries.
                    crate::clip_frames::with_visitor(clip, |v| ntscrt_engine::cpu_stages(&mut digital, &s, &mut pic, v))?;
                }
                Ok((s, pic))
            };
            // Screen Loop feeds the previous TV picture back into the camera.
            // Drafts also keep their whole Image rather than writing a file.
            if pipeline {
                let w = writer.as_mut().expect("movie writer");
                step.set(Step::Render(1, total));
                let mut next = (total > 0).then(|| prepare(0, &mut clip));
                for i in 0..total {
                    step.set(Step::Render(i + 1, total));
                    let (s, pic) = next.take().expect("prepared frame")?;
                    next = engine.movie_frame(pic, &s, job.size, || {
                        (i + 1 < total && !progress.cancel.load(Ordering::Relaxed)).then(|| prepare(i + 1, &mut clip))
                    }, |rgba| {
                        step.set(Step::Write(i + 1, total));
                        w.write(rgba)
                    })?;
                    tick(i, total)?;
                }
            } else {
                for i in 0..total {
                    step.set(Step::Render(i + 1, total));
                    let (s, pic) = prepare(i, &mut clip)?;
                    // The camera's clock: a clip's frame at its own rate (the
                    // Mac's frameIndex / frameRate), a still's at the still's.
                    let camera_fps = info.map_or(job.still_fps.max(1) as f64, |v| (v.fps as f32).max(1.0) as f64);
                    source(engine, &s, pic, i as f64 / camera_fps, camera_fps)?;
                    let img = crate::clip_frames::with_visitor(&mut clip, |v| engine.render_export(&s, job.size, v))?;
                    engine.howl_advance();
                    step.set(Step::Write(i + 1, total));
                    match (writer.as_mut(), &job.sink) {
                        (Some(w), _) => w.write(&img.rgba)?,
                        (None, Some(sink)) => sink.lock().expect("sink").push(img),
                        _ => {}
                    }
                    tick(i, total)?;
                }
            }
            step.set(Step::Finish);
            if let Some(w) = writer.take() {
                w.finish()?;
            }
            Ok(format!("Saved {} ({} × {}, {total} frames)", job.path.display(), job.size.0, job.size.1))
        }
        Format::Gif => {
            let gif_fps = job.gif_fps.max(1) as f64;
            let (frames, clip_frame): (usize, Box<dyn Fn(usize) -> usize>) = match info {
                Some(v) => {
                    // The clip's frame showing at each GIF frame's time (a
                    // frame's time is its index × the frame length).
                    let n = (v.seconds(v.total_frames) * gif_fps).round().max(1.0) as usize;
                    let last = v.total_frames.saturating_sub(1);
                    (n, Box::new(move |i| v.frame_at(i as f64 / gif_fps).min(last)))
                }
                None => ((job.still_seconds * gif_fps).round().max(1.0) as usize, Box::new(|i| i)),
            };
            let frames = frames.min(limit);
            let file = std::fs::File::create(&job.path)?;
            let (w, h) = (job.size.0 as u16, job.size.1 as u16);
            let mut enc = gif::Encoder::new(std::io::BufWriter::new(file), w, h, &[])?;
            enc.set_repeat(gif::Repeat::Infinite)?;
            // GIF delays are whole hundredths of a second.
            let delay = (100.0 / gif_fps).round() as u16;
            for i in 0..frames {
                step.set(Step::Render(i + 1, frames));
                let f = clip_frame(i);
                let seed = if info.is_some() { f + 1 } else { i + 1 };
                // A clip's own frame number (GIFs skip frames) at its rate; a
                // still's GIF frame at the GIF's rate.
                let digital = match info {
                    Some(v) => (f as i64, (v.fps as f32).max(1.0) as f64),
                    None => (i as i64, gif_fps),
                };
                let (mut s, pic) = picture(f, seed, Some(digital))?;
                let seconds = match info {
                    Some(v) => f as f64 / v.fps.max(1.0),
                    None => i as f64 / gif_fps,
                };
                animate(&mut s, i as f64 / frames.saturating_sub(1).max(1) as f64, seconds);
                let camera_fps = info.map_or(gif_fps, |v| (v.fps as f32).max(1.0) as f64);
                source(engine, &s, pic, seconds, camera_fps)?;
                let mut img = crate::clip_frames::with_visitor(&mut clip, |v| engine.render_export(&s, job.size, v))?;
                engine.howl_advance();
                step.set(Step::Write(i + 1, frames));
                let mut frame = gif::Frame::from_rgba_speed(w, h, &mut img.rgba, 10);
                frame.delay = delay;
                enc.write_frame(&frame)?;
                tick(i, frames)?;
            }
            drop(enc);
            let bytes = std::fs::metadata(&job.path).map(|m| m.len()).unwrap_or(0);
            Ok(format!("Saved {} ({} × {}, {frames} frames, {:.1} MB)", job.path.display(), w, h, bytes as f64 / 1e6))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntscrt_media::EncoderFailure;

    fn failure(error: anyhow::Error) -> Failure {
        Failure { error, step: Step::Write(3, 12), device: Some("Test card (Dx12)".into()), memory: "Test card: 8000 MB".into() }
    }

    fn refused(what: &str) -> Failure {
        failure(Err::<(), _>(std::io::Error::other(what.to_string())).context(EncoderFailure("encode")).unwrap_err())
    }

    /// Run `retrying` over these answers; what it said, which encoders were
    /// asked for, and how many failures were logged.
    fn tried(progress: &Progress, answers: Vec<std::result::Result<String, Failure>>) -> (Result<String>, Vec<Encoder>, usize) {
        let (mut asked, mut logged) = (Vec::new(), 0);
        let mut answers = answers.into_iter();
        let said = retrying(
            progress,
            |encoder| {
                asked.push(encoder);
                answers.next().expect("no more tries than answers")
            },
            |_, _| logged += 1,
        );
        (said, asked, logged)
    }

    #[test]
    fn an_encoder_that_fails_is_replaced_by_windows_own() {
        let progress = Progress::default();
        progress.done.store(1000, Ordering::Relaxed);
        let (said, asked, logged) = tried(&progress, vec![Err(refused("not enough memory")), Ok("Saved a.mp4".into())]);
        assert_eq!(asked, [Encoder::Hardware, Encoder::Software]);
        assert_eq!(logged, 1, "the first failure is still written down");
        assert!(said.unwrap().starts_with("Saved a.mp4. The video encoder failed on the first try"));
        assert!(progress.again.load(Ordering::Relaxed));
        assert_eq!(progress.done.load(Ordering::Relaxed), 0, "it starts over");
    }

    #[test]
    fn nothing_else_is_tried_again() {
        let progress = Progress::default();
        let (said, asked, logged) = tried(&progress, vec![Ok("Saved".into())]);
        assert_eq!((said.unwrap().as_str(), asked.len(), logged), ("Saved", 1, 0));
        let (said, asked, logged) = tried(&progress, vec![Err(failure(anyhow!("the graphics device was lost")))]);
        assert_eq!((said.unwrap_err().to_string().as_str(), asked.len(), logged), ("the graphics device was lost", 1, 1));
        assert!(!progress.again.load(Ordering::Relaxed));
    }

    /// Canceled is not failed: no second try and nothing in the log, even
    /// when the encoder is what noticed.
    #[test]
    fn a_canceled_export_is_not_a_failed_one() {
        let progress = Progress::default();
        progress.cancel.store(true, Ordering::Relaxed);
        let (said, asked, logged) = tried(&progress, vec![Err(refused("stopped"))]);
        assert!(said.is_err());
        assert_eq!((asked.len(), logged), (1, 0));
    }

    #[test]
    fn both_encoders_failing_says_both_reasons() {
        let (said, _, logged) = tried(&Progress::default(), vec![Err(refused("not enough memory")), Err(refused("too large"))]);
        assert_eq!(said.unwrap_err().to_string(), "encode: not enough memory; and with Windows' own encoder: encode: too large");
        assert_eq!(logged, 2);
        // (No encoder at all fails the same way twice.)
        let (said, _, _) = tried(&Progress::default(), vec![Err(refused("none")), Err(refused("none"))]);
        assert_eq!(format!("{:#}", said.unwrap_err()), "encode: none");
    }

    fn job(path: &str, media: Media) -> Job {
        Job {
            format: Format::Mp4(Codec::H264),
            path: path.into(),
            size: (640, 480),
            media,
            crop: None,
            settings: Settings { ntsc: None, downscale: None, shader: None, frame: 1, glitch: None, digital: None },
            png_frame: 1,
            png_t: 0.0,
            bitrate: 1_000_000,
            loops: 1,
            still_seconds: 1.0,
            still_fps: 30,
            gif_fps: 15,
            timeline: None,
            howl: None,
            frame_limit: None,
            sink: None,
        }
    }

    /// The entry says what failed, at what and with what memory, and not
    /// whose files they were.
    #[test]
    fn the_entry_says_the_step_and_no_file_names() {
        let job = job("/Users/someone/Private/out.mp4", Media::Video("/Users/someone/Private/holiday.mov".into()));
        let e = failure(anyhow!("couldn't write /Users/someone/Private/out.mp4 from /Users/someone/Private/holiday.mov"));
        let said = entry(&job, 3, &e, Encoder::Hardware);
        assert!(said.starts_with("export 3 of this run failed while writing frame 3 of 12: couldn't write <file> from <file>\n"), "{said}");
        assert!(said.contains("MP4 (H.264), 640 × 480, from a video") && said.contains("rendering on: Test card (Dx12)") && said.contains("memory then: Test card: 8000 MB"), "{said}");
        assert!(!said.contains("someone") && !said.contains("starting over"), "{said}");
        // An encoder's failure says what happens next, once.
        assert!(entry(&job, 1, &refused("no"), Encoder::Hardware).ends_with("(another entry follows if that fails too)"));
        assert!(!entry(&job, 1, &refused("no"), Encoder::Software).contains("starting over"));
    }
}
