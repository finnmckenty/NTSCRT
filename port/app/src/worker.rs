//! The render thread: it owns the engine and the open picture or clip,
//! decodes the frame asked for, crops it, and renders. Only the latest
//! render request is worked on; the window shows whatever arrives last.
//! While a clip plays, the producer (producer.rs) does the decoding,
//! cropping and CPU stages ahead on its own thread.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use ntscrt_engine::crop::Crop;
use ntscrt_engine::preview::{PreviewPlan, PreviewTarget};
use ntscrt_engine::{Engine, Image, Settings};
use ntscrt_media::VideoInfo;

use crate::prefetch::Prefetch;
use crate::producer::{settings_for_frame, Producer};

/// How long the requests must stop before a paused clip bakes ahead.
const FILL_AFTER: Duration = Duration::from_millis(250);

pub enum Request {
    Still(Image),
    Video(PathBuf),
    /// Nothing is open any more: let go of the picture or clip, and of
    /// everything kept for it. (Clear told only the window: the render
    /// thread kept the clip, its decoded frames and up to the whole cache,
    /// and went on baking it.)
    Clear,
    /// A look was loaded: the receiver starts over under it.
    NewLook,
    Render {
        seq: u64,
        settings: Settings,
        plan: PreviewPlan,
        target: PreviewTarget,
        /// The clip's frame (ignored for a still).
        frame: usize,
        crop: Option<Crop>,
        /// Send the cropped picture back too (for Compare) when it changed.
        want_source: bool,
        /// Playing: the newest decoded frame up to `frame` will do.
        playing: bool,
    },
}

pub enum Event {
    Adapter(String),
    /// No graphics adapter here can run the effects: what each one found
    /// did instead. The render thread has ended; nothing will be drawn.
    NoDevice(Vec<String>),
    /// The render thread failed (a panic, in the graphics driver's hands as
    /// a rule). Not `fatal`: it has started again with a new engine, and
    /// wants the picture and the last request sent again. `fatal`: it has
    /// stopped for good.
    Failed { message: String, fatal: bool },
    Opened(Result<(VideoInfo, Option<Arc<crate::frame_cache::ExportFrames>>), String>),
    /// `frame`: while a clip plays, the clip frame this picture is.
    Rendered { seq: u64, target: PreviewTarget, result: Result<Image, String>, millis: u128, source: Option<Image>, frame: Option<usize> },
    /// Frames of the clip baked under the current settings.
    Cached(usize),
}

/// Baking a paused clip's frames ahead of the playhead while idle: the
/// settings and crop last rendered, the next frame to look at, and how
/// many have been looked at (once round the clip, it stops).
struct Fill {
    settings: Settings,
    crop: Option<Crop>,
    next: usize,
    looked: usize,
}

enum Media {
    Still(Image),
    Video(Arc<Prefetch>),
}

/// The render thread's failures are counted over this long: three in a row
/// are a fault that won't go away, three spread over an afternoon's work
/// are not (0.30.1 counted over the whole session).
const FAILURE_WINDOW: Duration = Duration::from_secs(120);
/// An adapter that fails this many times in the window is set aside for
/// another, where there is one (`ntscrt_engine::avoid_adapter`).
const ADAPTER_FAILURES: usize = 2;
/// However many adapters there are to fall back on, this many failures in
/// the window is the end.
const MOST_FAILURES: usize = 5;

/// How `serve` ended.
enum Outcome {
    /// The window closed, or there is no graphics device to use.
    Done,
    /// The graphics device is gone: start again with a new engine.
    Restart(String),
}

/// The window's device takes textures up to this on a side (egui's own
/// limit when it makes the device).
const WINDOW_MAX_SIDE: u32 = 8192;

/// Compare's original, small enough for the window to hold. (A picture
/// 10,000 px wide rendered, and its original for Compare closed the app:
/// the window's device takes 8192.)
fn fit_for_window(img: Image) -> Image {
    if img.width <= WINDOW_MAX_SIDE && img.height <= WINDOW_MAX_SIDE {
        return img;
    }
    let k = WINDOW_MAX_SIDE as f64 / img.width.max(img.height) as f64;
    let (w, h) = (((img.width as f64 * k) as u32).clamp(1, WINDOW_MAX_SIDE), ((img.height as f64 * k) as u32).clamp(1, WINDOW_MAX_SIDE));
    match image::RgbaImage::from_raw(img.width, img.height, img.rgba) {
        Some(buf) => Image::new(w, h, image::imageops::thumbnail(&buf, w, h).into_raw()),
        None => Image::new(1, 1, vec![0, 0, 0, 255]),
    }
}

/// The render thread. A failure in it — until 0.30.0 that was the end of
/// the preview, with the window none the wiser: black, and no word why — is
/// caught, whether a panic (in the graphics driver's hands, as a rule) or a
/// graphics device that has gone: it is logged (crash.rs), the window is
/// told, and the thread starts again with a new engine. An adapter that
/// keeps failing is set aside for the next one that works; a failure that
/// keeps coming back whatever the adapter is the end, and says so.
pub fn run(requests: Receiver<Request>, events: Sender<Event>, ctx: egui::Context) {
    let send = |e: Event| {
        let _ = events.send(e);
        ctx.request_repaint();
    };
    // When each failure was, and on which adapter (once it was known).
    let mut failures: Vec<(Instant, Option<(String, ntscrt_engine::Backend)>)> = Vec::new();
    let adapter: std::sync::Mutex<Option<ntscrt_engine::AdapterInfo>> = std::sync::Mutex::new(None);
    loop {
        if let Ok(mut a) = adapter.lock() {
            *a = None;
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(&requests, &send, &adapter)));
        let lost = matches!(outcome, Ok(Outcome::Restart(_)));
        let message = match outcome {
            Ok(Outcome::Done) => return,
            Ok(Outcome::Restart(why)) => {
                crate::crash::log(&format!("the render thread starts over: {why}"));
                why
            }
            Err(_) => crate::crash::take_last().unwrap_or_else(|| "an unknown error".into()),
        };
        let on = adapter.lock().ok().and_then(|a| a.clone());
        let key = on.as_ref().map(|a| (a.name.clone(), a.backend));
        let now = Instant::now();
        failures.retain(|(at, _)| now.duration_since(*at) < FAILURE_WINDOW);
        let already_avoided = key.is_some() && failures.iter().filter(|(_, k)| *k == key).count() >= ADAPTER_FAILURES;
        failures.push((now, key.clone()));
        if let Some(a) = &on {
            // A confirmed loss (including a hang) is sufficient evidence.
            // Keep the two-strike policy for an unrelated thread panic.
            if lost || failures.iter().filter(|(_, k)| *k == key).count() >= ADAPTER_FAILURES {
                crate::crash::log(&format!("{} ({:?}) failed: another graphics adapter is used from here on, if one works", a.name, a.backend));
                ntscrt_engine::avoid_adapter(a);
            }
        }
        // Set aside already and failing still: there was nothing better.
        let fatal = already_avoided || failures.len() >= MOST_FAILURES;
        send(Event::Failed { message, fatal });
        if fatal {
            return;
        }
    }
}

fn serve(requests: &Receiver<Request>, send: &dyn Fn(Event), running_on: &std::sync::Mutex<Option<ntscrt_engine::AdapterInfo>>) -> Outcome {
    crate::startup::test_abort("engine");
    let mut engine = match Engine::new() {
        Ok(e) => e,
        Err(e) => {
            crate::crash::log(&format!("no graphics device: {e:#}"));
            // (The engine's list, one adapter to an entry: "… Found: a; b".)
            let text = format!("{e}");
            let found: Vec<String> = text.split_once("Found: ").map(|(_, list)| list.split("; ").filter(|f| *f != "none").map(str::to_string).collect()).unwrap_or_default();
            send(Event::NoDevice(found));
            return Outcome::Done;
        }
    };
    if let Ok(mut a) = running_on.lock() {
        *a = Some(engine.adapter_info().clone());
    }
    // Adapters that were tried first and couldn't do it: worth knowing in
    // any report from this PC (said once a run).
    if !engine.passed_over().is_empty() {
        let list = engine.passed_over().join("; ");
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if crate::crash::note_changed("adapters passed over", &list) || !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            crate::crash::log(&format!("graphics adapters passed over: {list}"));
        }
    }
    let a = engine.adapter_info();
    let adapter = if crate::startup::mode() == Some("software") {
        format!("{} ({:?}) — software safe mode, slower", a.name, a.backend)
    } else if engine.software() {
        // (Windows' software DirectX 12: the PC's own driver can't run the
        // effects. Say so: it is slow, and the user should know why.)
        format!("{} ({:?}) — software rendering, slow: this PC's graphics driver can't run the effects", a.name, a.backend)
    } else {
        format!("{} ({:?})", a.name, a.backend)
    };
    // (A driver that reads pictures back too bright, put right by the
    // engine: said, because nothing here could try it on such a driver.)
    let adapter = if engine.corrects_readback() {
        crate::crash::log("this graphics driver reads pictures back sRGB-encoded; the engine decodes them (Engine::self_test)");
        format!("{adapter} — old driver: its colors are corrected")
    } else {
        adapter
    };
    crate::crash::note("gpu", format!("{} ({:?}, {:?}, {:04x}:{:04x}, driver {} {})", a.name, a.backend, a.device_type, a.vendor, a.device, a.driver, a.driver_info));
    send(Event::Adapter(adapter));
    // NTSCRT_TEST_PANIC=worker: fail on the first render, as a graphics
    // driver might (for checking that the window says so and carries on).
    // ("worker": once; "worker-always": every time, so it gives up.)
    static FIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // ("engine-lost" / "engine-lost-always": the graphics device lost on
    // the first render instead, as a driver crash or update loses it.)
    let hook = std::env::var("NTSCRT_TEST_PANIC").unwrap_or_default();
    let first = |name: &str| hook == name && !FIRED.swap(true, std::sync::atomic::Ordering::Relaxed);
    let test_panic = hook == "worker-always" || first("worker");
    let test_lost = hook == "engine-lost-always" || first("engine-lost");
    // The last render error written to the log (each is written once).
    let mut logged_error: Option<String> = None;
    // Long exact re-runs (a VCR or Digital knob turned on a paused clip, a
    // far scrub) go to threads of their own; the preview shows a quick
    // version meanwhile and is rendered again when they land.
    engine.glitch_in_background = true;

    // NTSCRT_PROFILE=1: where each preview frame's time goes, on stderr.
    let profile = std::env::var_os("NTSCRT_PROFILE").is_some();
    let mut media: Option<Media> = None;
    // The open clip's path, and its earlier frames for the Digital stage
    // (opened when the stage first needs them, per crop).
    let mut clip_path: Option<PathBuf> = None;
    let mut clip: Option<crate::clip_frames::ClipFrames> = None;
    let mut clip_crop: Option<Option<Crop>> = None;
    // What the engine's picture is: (frame, crop), and what was last sent back.
    let mut picture_key: Option<(usize, Option<Crop>)> = None;
    let mut picture: Option<Image> = None;
    // `picture` is Compare's original fitted to the display (playing), not
    // the whole frame; and what was last sent back, likewise.
    let mut picture_fit = false;
    let mut sent_key: Option<(usize, Option<Crop>, bool)> = None;
    // A clip's baked frames, and which clip they're of.
    let mut cache = crate::frame_cache::FrameCache::default();
    let mut clip_id = 0u64;

    let mut fill: Option<Fill> = None;
    let mut pending_first: Option<Request> = None;
    // While a clip plays: its frames' CPU stages, made ahead on a thread.
    let mut producer: Option<Producer> = None;
    // Complete Digital clip playing wholly from bakes. The codec cannot
    // continue from a point before that interval on the next miss.
    let mut cached_digital: Option<u64> = None;
    let mut last_request = Instant::now();
    // The last render asked for, to render again when a background re-run
    // lands: (seq, settings, plan, target, frame, crop, want_source, playing).
    #[allow(clippy::type_complexity)]
    let mut last_render: Option<(u64, Settings, PreviewPlan, PreviewTarget, usize, Option<Crop>, bool, bool)> = None;
    loop {
        // A background re-run on its way: look for it between requests, and
        // bake nothing ahead until it's in (its frame isn't the exact one).
        if engine.background_pending() {
            let first = match requests.recv_timeout(Duration::from_millis(10)) {
                Ok(r) => Some(r),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => None,
            };
            let replay = match first {
                Some(r) => r,
                None if engine.take_landed() => match last_render.clone() {
                    Some((seq, settings, plan, target, frame, crop, want_source, playing)) => {
                        Request::Render { seq, settings, plan, target, frame, crop, want_source, playing }
                    }
                    None => continue,
                },
                None => continue,
            };
            pending_first = Some(replay);
        }
        // Baking ahead waits until the requests settle: a frame of it holds
        // up the next request, so mid-drag it would halve the preview's rate.
        let settle = if crate::export::active() { FILL_AFTER } else { FILL_AFTER.saturating_sub(last_request.elapsed()) };
        let first = if let Some(r) = pending_first.take() {
            r
        } else if fill.is_some() && !settle.is_zero() {
            match requests.recv_timeout(settle) {
                Ok(r) => r,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => continue,
            }
        } else if fill.is_some() {
            match requests.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {
                    // Idle: bake the next frame not held yet.
                    let f = fill.as_mut().expect("fill");
                    let Some(Media::Video(reader)) = media.as_ref() else {
                        fill = None;
                        continue;
                    };
                    let total = reader.info().total_frames.max(1);
                    let stamp = crate::frame_cache::stamp(clip_id, f.crop, &f.settings);
                    while f.looked < total && cache.get(f.next % total, stamp).is_some() {
                        f.next += 1;
                        f.looked += 1;
                    }
                    if f.looked >= total {
                        fill = None;
                        continue;
                    }
                    let n = f.next % total;
                    crate::crash::note("preview work", format!("baking frame {n}"));
                    let mut s = f.settings.clone();
                    s.frame = n + 1;
                    if let Some(d) = s.digital.as_mut() {
                        d.frame = n as i64;
                    }
                    let crop = f.crop;
                    let baked = (|| -> anyhow::Result<Image> {
                        let pic = reader.frame(n)?.as_ref().clone();
                        engine.set_source(match crop {
                            Some(c) => c.apply(&pic),
                            None => pic,
                        });
                        if s.digital.is_some() && clip_crop != Some(crop) {
                            clip = clip_path.as_deref().and_then(|p| crate::clip_frames::ClipFrames::open(p, crop).ok());
                            clip_crop = Some(crop);
                        }
                        let mut none = None;
                        let visitor = if s.digital.is_some() { &mut clip } else { &mut none };
                        crate::clip_frames::with_visitor(visitor, |v| engine.bake(&s, v))
                    })();
                    picture_key = None;
                    let f = fill.as_mut().expect("fill");
                    f.next += 1;
                    f.looked += 1;
                    // Out of room, or the clip won't decode there: stop.
                    let stored = match baked {
                        Ok(img) => cache.insert_bake(n, stamp, img, crop, &s, &engine),
                        Err(e) => {
                            let e = format!("{e:#}");
                            if logged_error.as_ref() != Some(&e) {
                                crate::crash::log(&format!("a frame couldn't be baked ahead: {e}"));
                                logged_error = Some(e);
                            }
                            false
                        }
                    };
                    if stored {
                        let count = cache.count(stamp);
                        if count % 10 == 0 || f.looked >= total {
                            send(Event::Cached(count));
                        }
                    } else {
                        fill = None;
                    }
                    // The device lost while baking: start over now, not when
                    // the next request happens to come.
                    if let Some(why) = engine.lost() {
                        return restart(engine, requests, why);
                    }
                    continue;
                }
            }
        } else {
            match requests.recv() {
                Ok(r) => r,
                Err(_) => break,
            }
        };
        // Lost while baking ahead, say: nothing more will render on it.
        if let Some(why) = engine.lost() {
            return restart(engine, requests, why);
        }
        // New pictures and clips in order; only the latest render.
        let mut render = None;
        for r in std::iter::once(first).chain(requests.try_iter()) {
            match r {
                Request::Still(img) => {
                    producer = None;
                    engine.forget_source();
                    picture = None;
                    last_render = None;
                    render = None;
                    media = Some(Media::Still(img));
                    (clip_path, clip, clip_crop) = (None, None, None);
                    (picture_key, sent_key) = (None, None);
                    // (The clip before it has no more use for its cache.)
                    cache.clear();
                    fill = None;
                }
                Request::Clear => {
                    producer = None;
                    media = None;
                    fill = None;
                    (clip_path, clip, clip_crop) = (None, None, None);
                    (picture_key, sent_key) = (None, None);
                    picture = None;
                    cache.clear();
                    engine.forget_source();
                    last_render = None;
                    // (And what was asked for before it is void.)
                    render = None;
                }
                Request::Video(path) => match Prefetch::open(&path) {
                    Ok(reader) => {
                        send(Event::Opened(Ok((reader.info(), cache.open(path.clone(), &engine)))));
                        producer = None;
                        engine.forget_source();
                        picture = None;
                        last_render = None;
                        render = None;
                        fill = None;
                        media = Some(Media::Video(Arc::new(reader)));
                        (clip_path, clip, clip_crop) = (Some(path.clone()), None, None);
                        clip_id += 1;
                        (picture_key, sent_key) = (None, None);
                    }
                    Err(e) => send(Event::Opened(Err(format!("{e:#}")))),
                },
                Request::NewLook => engine.restart_glitch(),
                r @ Request::Render { .. } => render = Some(r),
            }
        }
        let Some(Request::Render { seq, mut settings, plan, target, frame, crop, want_source, playing }) = render else { continue };
        if test_panic {
            panic!("NTSCRT_TEST_PANIC: the render thread failing on purpose");
        }
        if test_lost {
            engine.lose_device_for_testing();
        }
        // A hard freeze can precede the next crash callback. Record the
        // actual raster (One field halves its rows) and display mode before
        // submitting. Don't write on every video frame or resize step.
        let changed = last_render.as_ref().is_none_or(|(_, old, prev, old_target, _, _, compare, play)| {
            prev.display_multiple != plan.display_multiple || (*old_target == PreviewTarget::Fit) != (target == PreviewTarget::Fit)
                || *compare != want_source || *play != playing
                || old.digital.is_some() != settings.digital.is_some()
                || old.downscale.map(|d| d.line_height) != settings.downscale.map(|d| d.line_height)
                || old.shader.as_ref().map(|s| &s.preset) != settings.shader.as_ref().map(|s| &s.preset)
        });
        last_render = Some((seq, settings.clone(), plan, target, frame, crop, want_source, playing));
        if !playing {
            if let Some(p) = producer.take() {
                engine.put_digital(p.finish());
            }
        }
        last_request = Instant::now();
        let t = Instant::now();
        let raster = settings.downscale.map_or_else(|| "source".to_string(), |d| format!("{} × {}", d.width, d.height));
        crate::crash::note("preview work", format!(
            "frame {frame}, raster {raster}, planned {} × {}, display {} × {}, multiple {}, target {target:?}, compare {want_source}, playing {playing}",
            plan.render_width, plan.render_height, plan.display_width, plan.display_height, plan.display_multiple,
        ));
        if changed {
            crate::crash::graphics_checkpoint("preview requested");
        }
        let mut shown_frame = frame;
        let result = (|| -> anyhow::Result<Image> {
            let decode_start = Instant::now();
            // While playing, the newest frame decoded so far stands in (its
            // own noise seed and Digital frame with it).
            let is_video = matches!(media, Some(Media::Video(_)));
            let frame = if is_video { frame } else { 0 };
            let stamp = crate::frame_cache::stamp(clip_id, crop, &settings);
            let complete = match &media {
                Some(Media::Video(reader)) if playing && settings.digital.is_some() => {
                    let total = reader.info().total_frames;
                    frame < total && cache.complete(stamp, total)
                }
                _ => false,
            };
            if cached_digital != complete.then_some(stamp) {
                // Discard any queued frames and the old codec. A future
                // miss starts fresh and replays the original clip history.
                producer = None;
                engine.take_digital();
                cached_digital = complete.then_some(stamp);
                if profile {
                    eprintln!("profile producer: complete Digital cache {complete}");
                }
            }
            // Baked already: no decoding, no CPU stages. (Compare needs the
            // picture itself, so it decodes.)
            if let (true, false, Some(baked)) = (is_video, want_source, cache.get(frame, stamp)) {
                if complete {
                    // Compare may just have turned off.
                    producer = None;
                }
                let out = engine.render_preview_baked(&settings, plan, target, &baked);
                if profile {
                    eprintln!("profile frame {frame}: cached, total {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
                }
                return out;
            }
            // Playing: the producer has the CPU stages done; the newest
            // frame it has up to `frame` stands in (its own noise seed and
            // Digital frame with it).
            if let (Some(Media::Video(reader)), true) = (media.as_ref(), playing) {
                if producer.as_ref().map(|p| (p.stamp, p.with_clean)) != Some((stamp, want_source)) {
                    if let Some(p) = producer.take() {
                        engine.put_digital(p.finish());
                    }
                    let digital = engine.take_digital();
                    let template = crate::producer::playback_settings(&settings, complete);
                    producer = Some(Producer::start(reader.clone(), clip_path.clone(), template, crop, stamp, frame, cache.frames(stamp), want_source, digital));
                }
                let made = producer.as_ref().expect("started").take(frame)?;
                let got = made.frame;
                settings = settings_for_frame(&settings, got);
                shown_frame = got;
                let decoded = decode_start.elapsed().as_secs_f64() * 1000.0;
                // Compare's original, at the size it's shown (a clip's
                // full-size frame to the window every frame is a lot).
                let fit_source = want_source && target == PreviewTarget::Fit;
                if want_source && target != PreviewTarget::Fit {
                    picture = Some(made.clean.clone());
                }
                picture_fit = fit_source;
                let out = match (made.processed, cache.get(got, stamp)) {
                    (Some(processed), _) => {
                        engine.set_prepared(made.clean, processed, &settings);
                        let gpu = Instant::now();
                        let (baked, out) = engine.bake_and_preview(&settings, plan, target, None)?;
                        if profile {
                            let up = engine.last_prepare_ms;
                            eprintln!("profile frame {got}: upload {up:.1} ms, GPU + read back {:.1} ms", gpu.elapsed().as_secs_f64() * 1000.0 - up);
                        }
                        cache.insert_bake(got, stamp, baked, crop, &settings, &engine);
                        out
                    }
                    (None, Some(baked)) => {
                        engine.set_source(made.clean);
                        engine.render_preview_baked(&settings, plan, target, &baked)?
                    }
                    // Not cached after all (it filled up): the CPU stages here.
                    (None, None) => {
                        engine.set_source(made.clean);
                        let mut none = None;
                        let visitor = if settings.digital.is_some() { &mut clip } else { &mut none };
                        let (baked, out) = crate::clip_frames::with_visitor(visitor, |v| engine.bake_and_preview(&settings, plan, target, v))?;
                        cache.insert_bake(got, stamp, baked, crop, &settings, &engine);
                        out
                    }
                };
                if fit_source {
                    picture = Some(engine.fit_source((plan.display_width, plan.display_height))?);
                }
                picture_key = Some((got, crop));
                if profile {
                    eprintln!("profile frame {got}: produced, wait {decoded:.1} ms, total {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
                }
                return Ok(out);
            }
            // A fitted original won't do once paused (it may be zoomed into).
            if picture_key != Some((frame, crop)) {
                let pic = match media.as_mut() {
                    Some(Media::Still(img)) => img.clone(),
                    Some(Media::Video(reader)) => reader.frame(frame)?.as_ref().clone(),
                    None => anyhow::bail!("nothing open"),
                };
                let pic = match crop {
                    Some(c) => c.apply(&pic),
                    None => pic,
                };
                // (A copy for Compare only while Compare wants one: a large
                // still was held here a second time for nothing.)
                picture = want_source.then(|| pic.clone());
                engine.set_source(pic);
                picture_key = Some((frame, crop));
                picture_fit = false;
            } else if want_source && (picture_fit || picture.is_none()) {
                // Turning Compare on doesn't change the image or its bake.
                picture = engine.source_image().cloned();
                picture_fit = false;
            }
            if settings.digital.is_some() && clip_path.is_some() && clip_crop != Some(crop) {
                clip = clip_path.as_deref().and_then(|p| crate::clip_frames::ClipFrames::open(p, crop).ok());
                clip_crop = Some(crop);
            }
            let decoded = decode_start.elapsed().as_secs_f64() * 1000.0;
            let mut none = None;
            let visitor = if settings.digital.is_some() { &mut clip } else { &mut none };
            // A long Digital re-run goes to a thread of its own, with a
            // reader of the clip of its own.
            engine.set_clip_opener(clip_path.clone().filter(|_| settings.digital.is_some()).map(|path| {
                let opener: ntscrt_engine::ClipOpener = Arc::new(move || {
                    let mut c = crate::clip_frames::ClipFrames::open(&path, crop).ok()?;
                    let visit: Box<dyn FnMut(i64, &mut dyn FnMut(&[u8], usize, usize, usize)) -> bool> =
                        Box::new(move |n, body| c.visit(n, body));
                    Some(visit)
                });
                opener
            }));
            engine.digital_in_background = true;
            let rendered = if is_video {
                // Bake it for next time (not a stand-in for it).
                crate::clip_frames::with_visitor(visitor, |v| engine.bake_and_preview(&settings, plan, target, v)).map(|(baked, out)| {
                    if !engine.last_interim() {
                        cache.insert_bake(frame, stamp, baked, crop, &settings, &engine);
                    }
                    out
                })
            } else {
                crate::clip_frames::with_visitor(visitor, |v| engine.render_preview(&settings, plan, target, v))
            };
            engine.digital_in_background = false;
            if profile {
                eprintln!(
                    "profile frame {frame}: decode+crop {decoded:.1} ms, CPU stages {:.1} ms, total {:.1} ms",
                    engine.last_prepare_ms,
                    t.elapsed().as_secs_f64() * 1000.0
                );
            }
            rendered
        })()
        .map_err(|e| format!("{e:#}"));
        // Paused on a clip: bake ahead of the playhead while there's nothing to do.
        fill = match (&media, playing) {
            // Baking ahead carries the stream on from the frame shown, which
            // must be the exact one first.
            (Some(Media::Video(_)), false) if result.is_err() || engine.last_interim() => None,
            (Some(Media::Video(_)), false) => Some(Fill { settings: settings.clone(), crop, next: shown_frame + 1, looked: 0 }),
            _ => None,
        };
        if matches!(media, Some(Media::Video(_))) {
            send(Event::Cached(cache.count(crate::frame_cache::stamp(clip_id, crop, &settings))));
        }
        // The device gone: this frame's failure is that, and the window
        // hears it as the restart (it asks again once there is an engine).
        if let Some(why) = engine.lost() {
            return restart(engine, requests, why);
        }
        if let Err(e) = &result {
            if logged_error.as_ref() != Some(e) {
                crate::crash::log(&format!("a frame couldn't be rendered: {e}"));
                logged_error = Some(e.clone());
            }
        }
        let key = picture_key.map(|(f, c)| (f, c, picture_fit));
        let source = (want_source && sent_key != key).then(|| picture.clone()).flatten().map(fit_for_window);
        if source.is_some() {
            sent_key = key;
        }
        send(Event::Rendered { seq, target, result, millis: t.elapsed().as_millis(), source, frame: playing.then_some(shown_frame) });
    }
    Outcome::Done
}

/// The graphics device is gone: a new engine is needed. (Requests already
/// waiting are for the old one's picture; the window sends its picture and
/// its request again when it hears.)
fn restart(engine: Engine, requests: &Receiver<Request>, why: String) -> Outcome {
    for _ in requests.try_iter() {}
    drop(engine);
    Outcome::Restart(format!("the graphics device was lost ({why})"))
}
