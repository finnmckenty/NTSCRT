//! Exports, on a thread of their own with their own engine (the preview keeps
//! running): PNG, MP4 (H.264/HEVC through Media Foundation, with the clip's
//! sound) and GIF. Frame by frame as the Mac's exporters do: a clip's frame
//! n is seeded n + 1; a still becomes a video `seconds` long.
//!
//! An MP4 of a clip is pipelined: a producer thread decodes, crops, animates
//! and runs the CPU stages (Digital video, ntsc-rs at the source's own
//! resolution) a frame or two ahead while this thread feeds the GPU and the
//! writer, so the two kinds of work overlap instead of taking turns. A
//! Screen Loop (`Job::howl`) keeps the old single-threaded loop: its camera
//! belongs to the engine on this thread.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use ntscrt_engine::crop::Crop;
use std::collections::HashMap;

use ntscrt_engine::timeline::{Evaluator, Keyframe, ShaderMeta};
use ntscrt_engine::{cpu_stages, glitch::GlitchSettings, ntsc_values_json, DownscaleSpec, Engine, HowlRender, Image, NtscSetting, NtscSettings, Settings};
use ntscrt_media::{Codec, VideoReader, VideoWriter};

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
    /// Fast draft: the CRT renders straight at the file's size (no
    /// supersampling) and video runs at half the frame rate — several times
    /// faster on a weak or integrated GPU, with scanlines that can land a
    /// little differently than the preview's. The Export window's checkbox.
    pub draft: bool,
    /// Where `Format::Frames` puts its frames.
    pub sink: Option<Arc<Mutex<Vec<Image>>>>,
}

/// One frame off the producer thread (see `run`): the settings it was built
/// under, and its pixels — after the CPU stages when there are any
/// (`Staged`: the engine's `set_prepared` takes them straight), the plain
/// picture otherwise (`Raw`).
enum Prepared {
    Raw(Settings, Image),
    Staged { settings: Settings, clean: Image, processed: Image },
}

/// The animation's values at `t` (0…1) over the look's, applied to `s` — and
/// the receiver run to `seconds` (exports run their own receiver from zero,
/// frame by frame).
fn animate_frame(s: &mut Settings, t: f64, seconds: f64, evaluator: &Option<Evaluator>, glitch_base: &Option<GlitchSettings>) {
    if let (Some(g), Some(base)) = (s.glitch.as_mut(), glitch_base) {
        g.time = seconds;
        g.history = None;
        g.settings = base.clone();
        if let Some(ev) = evaluator {
            for (k, v) in ev.glitch(t) {
                if let Some(f) = v.as_f64() {
                    g.settings.values.insert(k, f);
                }
            }
        }
    }
    let Some(ev) = evaluator else { return };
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
}

/// The picture for a frame (cropped), and the settings with its seed and
/// the Digital stage's frame (n at `fps`; None keeps the look's, for PNG).
fn frame_picture(
    media: &Media,
    reader: &mut Option<VideoReader>,
    crop: Option<Crop>,
    base: &Settings,
    clip_frame: usize,
    seed: usize,
    digital: Option<(i64, f64)>,
) -> Result<(Settings, Image)> {
    let pic = match (media, reader.as_mut()) {
        (Media::Video(_), Some(r)) => {
            let f = r.frame(clip_frame)?;
            Image::new(f.width, f.height, f.rgba)
        }
        (Media::Still(img), _) => img.clone(),
        _ => bail!("nothing to export"),
    };
    let pic = crop.map_or(pic.clone(), |c| c.apply(&pic));
    let mut s = base.clone();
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
}

/// The frame's picture into the engine: the camera's, with a Screen Loop
/// (built up on the first frame, before anything is written).
fn source_into(
    engine: &mut Engine,
    howl: Option<&HowlRender>,
    ran_up: &mut bool,
    progress: &Progress,
    s: &Settings,
    pic: Image,
    seconds: f64,
    fps: f64,
) -> Result<()> {
    if howl.is_none() {
        engine.set_source(pic);
        return Ok(());
    }
    if !*ran_up {
        *ran_up = true;
        let mut first = s.clone();
        if let Some(g) = first.glitch.as_mut() {
            g.time = 0.0;
        }
        engine.howl_run_up(&pic, &first, fps, &|| progress.cancel.load(Ordering::Relaxed))?;
    }
    let camera = engine.howl_camera(&pic, seconds)?;
    engine.set_source(camera);
    Ok(())
}

#[derive(Default)]
pub struct Progress {
    /// Thousandths done.
    pub done: AtomicU32,
    pub cancel: AtomicBool,
}

pub fn run(job: Job, progress: Arc<Progress>) -> Result<String> {
    let mut engine = Engine::new()?;
    // Fast draft (the Export window's checkbox): the CRT renders straight at
    // the file's size. A Screen Loop keeps the preview's render — its own
    // drafts are small already.
    engine.fast_draft = job.draft && job.howl.is_none();
    let mut reader = match &job.media {
        Media::Video(p) => Some(VideoReader::open(p)?),
        Media::Still(_) => None,
    };
    if let Some(p) = std::env::var_os("NTSCRT_DUMP_SETTINGS") {
        let _ = std::fs::write(p, format!("{:#?}\nsize {:?} png_frame {}", job.settings, job.size, job.png_frame));
    }
    let info = reader.as_ref().map(|r| r.info());
    // A pipelined MP4 export opens its own clip reader and Digital stage
    // frames on the producer thread (Media Foundation readers stay on the
    // thread that opened them); every other route reads them here.
    let pipelined = matches!(job.format, Format::Mp4(_) | Format::Frames) && job.howl.is_none();
    let mut clip = if pipelined {
        None
    } else {
        match (&job.media, &job.settings.digital) {
            (Media::Video(p), Some(_)) => Some(crate::clip_frames::ClipFrames::open(p, job.crop)?),
            _ => None,
        }
    };
    let evaluator = job.timeline.as_ref().and_then(|(keys, meta, ntsc)| Evaluator::new(keys, meta.clone(), ntsc));
    // The glitch knobs as set (keys interpolate over them).
    let glitch_base = job.settings.glitch.as_ref().map(|g| g.settings.clone());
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
            let (mut s, pic) = frame_picture(&job.media, &mut reader, job.crop, &job.settings, job.png_frame, seed, None)?;
            let seconds = s.glitch.as_ref().map_or(0.0, |g| g.time);
            // A still keeps the timeline's history: the receiver re-runs the
            // keyframed values up to this moment, as the Mac's PNG export does
            // (videos run their own receiver frame by frame instead).
            let history = s.glitch.as_ref().and_then(|g| g.history.clone());
            animate_frame(&mut s, job.png_t, seconds, &evaluator, &glitch_base);
            if let Some(g) = s.glitch.as_mut() {
                g.history = history;
            }
            engine.set_source(pic);
            let img = crate::clip_frames::with_visitor(&mut clip, |v| engine.render_export(&s, job.size, v))?;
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
            // Fast draft: half the frame rate — each written frame is two
            // source frames on, so the file keeps its length (the sound is
            // untouched) — with the CRT at the file's size (the engine's
            // `fast_draft`). A Screen Loop runs at the preview's own pace.
            let fps = if pipelined && job.draft { (fps.0, fps.1 * 2) } else { fps };
            let step = if pipelined && job.draft { 2 } else { 1 };
            let per_pass = frames.div_ceil(step);
            let mut writer = match job.format {
                Format::Mp4(codec) => Some(VideoWriter::create(&job.path, job.size, fps, codec, job.bitrate, audio.as_deref(), loops)?),
                _ => None,
            };
            let total = (per_pass * loops).min(limit);
            if !pipelined {
                // A Screen Loop, frame by frame on this thread: its camera
                // belongs to the engine (and it renders the preview's own
                // size; `draft` never reaches here — see `howl_job`).
                let mut ran_up = false;
                for i in 0..total {
                    let clip_frame = i % per_pass;
                    // Each pass renders the same frames again (seeded alike).
                    // The Digital stage: a clip's frame at its rate (the Mac's
                    // passFrame), a still's at the still's rate.
                    let digital_fps = info.map_or(job.still_fps.max(1) as f64, |v| (v.fps as f32).max(1.0) as f64);
                    let (mut s, pic) = frame_picture(&job.media, &mut reader, job.crop, &job.settings, clip_frame, clip_frame + 1, Some((clip_frame as i64, digital_fps)))?;
                    let seconds = i as f64 * fps.1 as f64 / fps.0 as f64;
                    animate_frame(&mut s, clip_frame as f64 / frames.saturating_sub(1).max(1) as f64, seconds, &evaluator, &glitch_base);
                    // The camera's clock: a clip's frame at its own rate (the
                    // Mac's frameIndex / frameRate), a still's at the still's.
                    let camera_fps = info.map_or(job.still_fps.max(1) as f64, |v| (v.fps as f32).max(1.0) as f64);
                    source_into(&mut engine, job.howl.as_ref(), &mut ran_up, &progress, &s, pic, i as f64 / camera_fps, camera_fps)?;
                    let img = crate::clip_frames::with_visitor(&mut clip, |v| engine.render_export(&s, job.size, v))?;
                    engine.howl_advance();
                    match (&mut writer, &job.sink) {
                        (Some(w), _) => w.write(&img.rgba)?,
                        (None, Some(sink)) => sink.lock().expect("sink").push(img),
                        _ => {}
                    }
                    tick(i, total)?;
                }
            } else {
                // One thread decodes, crops, animates and runs the CPU
                // stages (Digital video, ntsc-rs at the source's own
                // resolution); this one feeds the GPU and the writer, so the
                // two kinds of work overlap instead of taking turns. The
                // channel holds a frame or two, so memory stays bounded.
                let media = job.media;
                let crop = job.crop;
                let settings = job.settings;
                let timeline = job.timeline;
                let still_fps = job.still_fps;
                let mut digital = engine.take_digital();
                let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Prepared, String>>(2);
                let producer = std::thread::spawn(move || -> std::result::Result<(), String> {
                    let mut reader = match &media {
                        Media::Video(p) => Some(VideoReader::open(p).map_err(|e| format!("{e:#}"))?),
                        Media::Still(_) => None,
                    };
                    let mut clip = match (&media, settings.digital.as_ref()) {
                        (Media::Video(p), Some(_)) => Some(crate::clip_frames::ClipFrames::open(p, crop).map_err(|e| format!("{e:#}"))?),
                        _ => None,
                    };
                    let evaluator = timeline.as_ref().and_then(|(keys, meta, ntsc)| Evaluator::new(keys, meta.clone(), ntsc));
                    let glitch_base = settings.glitch.as_ref().map(|g| g.settings.clone());
                    for i in 0..total {
                        let clip_frame = (i % per_pass) * step;
                        // The Digital stage: a clip's frame at its rate (the
                        // Mac's passFrame), a still's at the still's rate.
                        let digital_fps = info.map_or(still_fps.max(1) as f64, |v| (v.fps as f32).max(1.0) as f64);
                        let (mut s, pic) = frame_picture(&media, &mut reader, crop, &settings, clip_frame, clip_frame + 1, Some((clip_frame as i64, digital_fps)))
                            .map_err(|e| format!("{e:#}"))?;
                        let seconds = i as f64 * fps.1 as f64 / fps.0 as f64;
                        animate_frame(&mut s, clip_frame as f64 / frames.saturating_sub(1).max(1) as f64, seconds, &evaluator, &glitch_base);
                        let frame = if s.ntsc.is_some() || s.digital.is_some() {
                            // The stages run here, on the clean pixels; the
                            // engine takes both (its `prepare` then finds
                            // this frame ready and reads nothing back).
                            let clean = pic.clone();
                            let mut processed = pic;
                            crate::clip_frames::with_visitor(&mut clip, |v| cpu_stages(&mut digital, &s, &mut processed, v)).map_err(|e| format!("{e:#}"))?;
                            Prepared::Staged { settings: s, clean, processed }
                        } else {
                            Prepared::Raw(s, pic)
                        };
                        if tx.send(Ok(frame)).is_err() {
                            return Ok(()); // stopped: cancelled or failed below
                        }
                    }
                    Ok(())
                });
                let mut produced = 0usize;
                let mut outcome: Result<()> = Ok(());
                while produced < total {
                    let frame = match rx.recv() {
                        Ok(Ok(frame)) => frame,
                        Ok(Err(e)) => {
                            outcome = Err(anyhow!(e));
                            break;
                        }
                        // The producer is gone: `join` below says why (its
                        // own error, or a panic).
                        Err(_) => break,
                    };
                    let rendered = match frame {
                        Prepared::Raw(s, pic) => {
                            engine.set_source(pic);
                            engine.render_export(&s, job.size, None)
                        }
                        Prepared::Staged { settings: s, clean, processed } => {
                            engine.set_prepared(clean, &processed, &s);
                            engine.render_export(&s, job.size, None)
                        }
                    };
                    let img = match rendered {
                        Ok(img) => img,
                        Err(e) => {
                            outcome = Err(e);
                            break;
                        }
                    };
                    let wrote = match (&mut writer, &job.sink) {
                        (Some(w), _) => w.write(&img.rgba),
                        (None, Some(sink)) => {
                            sink.lock().expect("sink").push(img);
                            Ok(())
                        }
                        _ => Ok(()),
                    };
                    if let Err(e) = wrote {
                        outcome = Err(e);
                        break;
                    }
                    if let Err(e) = tick(produced, total) {
                        outcome = Err(e);
                        break;
                    }
                    produced += 1;
                }
                drop(rx); // unblock the producer if it's still sending
                let joined = producer.join();
                if outcome.is_ok() {
                    match joined {
                        Ok(Ok(())) if produced == total => {}
                        Ok(Ok(())) => outcome = Err(anyhow!("the export stopped after {produced} of {total} frames")),
                        Ok(Err(e)) => outcome = Err(anyhow!(e)),
                        Err(_) => outcome = Err(anyhow!("the export worker stopped unexpectedly")),
                    }
                }
                outcome?;
            }
            if let Some(w) = writer {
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
            let mut ran_up = false;
            for i in 0..frames {
                let f = clip_frame(i);
                let seed = if info.is_some() { f + 1 } else { i + 1 };
                // A clip's own frame number (GIFs skip frames) at its rate; a
                // still's GIF frame at the GIF's rate.
                let digital = match info {
                    Some(v) => (f as i64, (v.fps as f32).max(1.0) as f64),
                    None => (i as i64, gif_fps),
                };
                let (mut s, pic) = frame_picture(&job.media, &mut reader, job.crop, &job.settings, f, seed, Some(digital))?;
                let seconds = match info {
                    Some(v) => f as f64 / v.fps.max(1.0),
                    None => i as f64 / gif_fps,
                };
                animate_frame(&mut s, i as f64 / frames.saturating_sub(1).max(1) as f64, seconds, &evaluator, &glitch_base);
                let camera_fps = info.map_or(gif_fps, |v| (v.fps as f32).max(1.0) as f64);
                source_into(&mut engine, job.howl.as_ref(), &mut ran_up, &progress, &s, pic, seconds, camera_fps)?;
                let mut img = crate::clip_frames::with_visitor(&mut clip, |v| engine.render_export(&s, job.size, v))?;
                engine.howl_advance();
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
    /// The fast draft's frame arithmetic: half the frames written, each two
    /// source frames on, the file's length kept — and the last source frame
    /// never stepped past.
    #[test]
    fn draft_halves_the_frames_without_losing_the_ends() {
        for frames in 1..240usize {
            for step in [1usize, 2] {
                let per_pass = frames.div_ceil(step);
                // Every pass's last source frame is inside the clip.
                assert!((per_pass - 1) * step <= frames - 1, "frames {frames} step {step}");
                // The count times the step covers the clip (within one step).
                assert!(per_pass * step >= frames, "frames {frames} step {step}");
            }
        }
        // The written frame i shows source frame (i % per_pass) * step, so a
        // 10-frame clip at step 2 writes frames 0,2,4,6,8.
        let (frames, step) = (10usize, 2usize);
        let written: Vec<usize> = (0..frames.div_ceil(step)).map(|i| i * step).collect();
        assert_eq!(written, vec![0, 2, 4, 6, 8]);
        // Halving the rate doubles the frame length: same seconds either way.
        let (num, den) = (30_000u32, 1001u32);
        let full = 10.0 * den as f64 / num as f64;
        let draft = 5.0 * (den * 2) as f64 / num as f64;
        assert!((full - draft).abs() < 1e-12);
    }
}
