//! NTSCRT for Windows — first skeleton: open a picture, NTSC on/off, the
//! Downscale, a CRT shader, and a live preview. Rendering runs on a worker
//! thread that owns the engine; the window shows the latest frame.
//!
//! Hooks (for checking it headlessly):
//! - `NTSCRT_SOURCE=<image>` (or a path argument): open it at launch.
//! - `NTSCRT_UI_SNAPSHOT=<png>`: once the first frame is on screen, save a
//!   screenshot of the window there and quit.
//! - `NTSCRT_ZOOM=2.5[,0.2,-0.1]`: the preview zoomed (and panned).
//! - `NTSCRT_OPEN=vcr,glitch`: open only these sidebar sections (source,
//!   crop, downscale, digital, ntsc, vcr, glitch, crt).
//! - `NTSCRT_GLITCH=vcr=1,tape_mold=0.7`: set glitch knobs (ids as in the
//!   look files).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod claude;
mod cli;
mod clip_frames;
mod connect_ui;
mod crash;
mod digital_panel;
mod export;
mod frame_cache;
mod glitch_panel;
mod graphics_ui;
mod vcr_panel;
mod ntsc_panel;
mod prefetch;
mod producer;
mod recover;
mod screen_loop;
mod startup;
mod shader_panel;
mod timeline_ui;
mod update;
mod worker;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};

use ntscrt_media::{Codec, VideoInfo};
use std::sync::Arc;
use worker::{Event, Request};
use std::time::{Duration, Instant};

use eframe::egui;
use ntscrt_engine::serde_json::{Map, Value};
use ntscrt_engine::{
    app_shader_defaults, find_presets, find_shaders, write_look, Look, LookState, ntsc_default_values, ntsc_settings, ntsc_values_json, preset_parameters, DownscaleMethod,
    DownscaleSpec, Image, NtscSetting, NtscSettings, Settings, ShaderParam, ShaderSpec, CRT_SHADERS,
};
use ntscrt_engine::crop::{Crop, Ratio};
use ntscrt_engine::preview::{self, PreviewPlan, PreviewTarget};

const SIDEBAR_WIDTH: f32 = 330.0;

/// How far from the compare line (points) a press still takes hold of it.
const COMPARE_GRAB: f32 = 12.0;
/// The compare line's grip, a pill at mid-height.
const COMPARE_GRIP: egui::Vec2 = egui::vec2(18.0, 30.0);

/// The sidebar sections' open/closed state, starting as the Mac's do: Crop
/// closed, Digital video closed until it's turned on, the rest open.
struct Sections {
    source: bool,
    crop: bool,
    downscale: bool,
    digital: bool,
    ntsc: bool,
    vcr: bool,
    glitch: bool,
    crt: bool,
}

impl Default for Sections {
    fn default() -> Self {
        Self { source: true, crop: false, downscale: true, digital: false, ntsc: true, vcr: true, glitch: true, crt: true }
    }
}

/// The chevron beside a section heading: click to show or hide the section.
fn twirl(ui: &mut egui::Ui, open: &mut bool) {
    let size = egui::vec2(ui.spacing().icon_width, ui.spacing().interact_size.y);
    let (_, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = response.on_hover_text(if *open { "Hide this section" } else { "Show this section" });
    if response.clicked() {
        *open = !*open;
    }
    egui::collapsing_header::paint_default_icon(ui, if *open { 1.0 } else { 0.0 }, &response);
}

/// Playing with the Digital video stage on, the clock is held when the
/// picture showing is more than this many frames behind it (a frame or two
/// is the render's own delay).
const PLAYBACK_LAG: usize = 3;

struct Rendered {
    target: PreviewTarget,
    seq: u64,
    result: Result<Image, String>,
    millis: u128,
}

struct App {
    requests: Sender<Request>,
    events: Receiver<Event>,
    adapter: String,
    shaders: Option<PathBuf>,

    source: Option<(String, u32, u32)>,
    downscale: bool,
    downscale_width: u32,
    method: DownscaleMethod,
    ntsc: bool,
    ntsc_settings: Vec<NtscSetting>,
    ntsc_values: Map<String, Value>,
    /// The Glitch stage (on by default, healthy: no effect until a knob turns).
    glitch_enabled: bool,
    glitch_values: ntscrt_engine::glitch::GlitchSettings,
    /// The Digital video stage (off by default; its controls start from
    /// the Cheap camcorder look, as on the Mac).
    digital_enabled: bool,
    digital_values: std::collections::BTreeMap<String, f64>,
    /// Which sidebar sections are open (the chevrons beside the headings).
    open: Sections,
    /// The Digital video stage as of the last frame drawn: its section
    /// opens when the stage comes on, from the checkbox, a preset or a look.
    digital_was_enabled: bool,
    /// The receiver's clock on a still without a timeline: wall-clock time
    /// while Live noise runs (the Mac's animateClock).
    animate_clock: f64,
    animate_last: Option<Instant>,
    crt: bool,
    shader: usize,
    /// Each shader's parameters (as its preset declares them), loaded on first use.
    shader_params: HashMap<usize, Result<Vec<ShaderParam>, String>>,
    /// Each shader's current values; kept when switching between shaders.
    shader_values: HashMap<usize, HashMap<String, f32>>,

    presets: Option<PathBuf>,
    /// The look last loaded: its name, the file's other sections (written
    /// back on save), and what it uses that isn't here yet.
    look_name: Option<String>,
    look_raw: Option<Map<String, Value>>,
    look_notes: Vec<&'static str>,
    downscale_preset: String,

    // Preview (the Mac's palette: Compare, Integer scale, Animate, Zoom).
    integer_scale: bool,
    zoom: f32,
    /// Pan in normalized picture space.
    pan: egui::Vec2,
    /// Where the frame actually received from the worker came from.
    /// A different zoom or pan can already be in flight.
    texture_target: PreviewTarget,
    compare: bool,
    compare_x: f32,
    dragging_compare: bool,
    animate: bool,
    /// Seeds the NTSC noise and is the shader's frame count; advances while
    /// Animate is on (the Mac's frameCounter).
    frame: usize,
    last_tick: Instant,
    source_texture: Option<egui::TextureHandle>,
    /// The picture as the chain sees it (cropped), for Compare.
    source_pixels: Option<Image>,
    /// The picture's or clip's size as opened (before the crop).
    original_size: Option<(u32, u32)>,
    /// The open clip, if it's a video.
    video: Option<VideoInfo>,
    /// The clip's frame on screen, and playback (started at, from frame).
    video_frame: usize,
    playing: Option<(Instant, usize)>,
    crop_enabled: bool,
    crop: Crop,
    /// Dragging the picture: the crop and pointer where the drag began.
    crop_drag: Option<(Crop, egui::Pos2)>,

    seq: u64,
    sent: Option<(Settings, PreviewPlan, PreviewTarget, usize, Option<Crop>, bool)>,
    texture: Option<egui::TextureHandle>,
    shown_seq: u64,
    /// NTSCRT_PROFILE=1: frames shown, and where their time went, each second.
    profile: Option<Profile>,
    sent_at: Instant,
    status: String,
    error: Option<String>,

    // Export (the Mac's popover, as a window).
    export_open: bool,
    export_format: export::Format,
    export_long_edge: u32,
    export_quality: usize,
    export_loops: usize,
    export_snap: bool,
    gif_width: u32,
    gif_fps: u32,
    // The timeline (the Mac's Animate): keys, a still's length and rate,
    // the playhead (0…1), still playback, and the key being edited.
    timeline_open: bool,
    keys: Vec<ntscrt_engine::timeline::Keyframe>,
    timeline_seconds: f64,
    timeline_fps: u32,
    playhead: f64,
    timeline_playing: Option<(Instant, f64)>,
    /// The VCR and Glitch knobs as the user set them between keyframes,
    /// while they still are: the preview runs on them rather than on the
    /// keyframes, as every other panel's edits show until the next scrub.
    glitch_off_key_edit: Option<ntscrt_engine::glitch::GlitchSettings>,
    selected_key: Option<usize>,
    key_drag: Option<usize>,
    export_job: Option<(Arc<export::Progress>, Receiver<Result<String, String>>)>,
    export_status: String,
    /// The still as opened (exports render it on their own engine), or the clip's path.
    still: Option<Arc<Image>>,
    source_path: Option<PathBuf>,
    /// Counts the sources opened, so the Digital stage can tell one clip's
    /// frames from the last one's.
    opened: u64,

    snapshot: Option<PathBuf>,
    snapshot_requested: bool,
    /// NTSCRT_SNAPSHOT_AFTER=seconds: wait this long first.
    snapshot_after: Option<(Instant, f64)>,
    /// NTSCRT_PLAY=1: play the clip as soon as it's open.
    /// NTSCRT_PLAY=1 (or a number of seconds to wait first): play the clip
    /// once it's open.
    autoplay: Option<f64>,
    /// NTSCRT_EXPORT=<file>: export there once the preview is up, then quit.
    auto_export: Option<PathBuf>,
    screen_loop: screen_loop::ScreenLoop,
    /// Frames of the clip baked under the current settings (the frame cache).
    cached_frames: usize,
    preview_frames: Option<Arc<frame_cache::ExportFrames>>,
    autoplay_at: Option<Instant>,
    /// NTSCRT_SCREEN_LOOP=1 (or a render hook): open it once a picture is up.
    auto_screen_loop: bool,
    /// Checking GitHub for a newer release (update.rs).
    updates: update::Updates,
    /// Help > Connect to Claude… (connect_ui.rs).
    connect: connect_ui::ConnectWindow,
    /// Help > About NTSCRT (about.rs).
    about: about::AboutWindow,
    graphics: graphics_ui::GraphicsWindow,
    /// The open clip's sound (None: it isn't a clip, or this build has no
    /// sound). It plays whenever the clip plays, following the frames as
    /// they are shown; no controls.
    audio: Option<ntscrt_media::VideoAudio>,
    /// `playing` as the sound last saw it, to tell when playback starts,
    /// stops or starts again somewhere else.
    audio_playing: Option<(Instant, usize)>,
    /// NTSCRT_PROFILE: when the sound's place was last printed.
    audio_logged: Instant,
    /// When each of the last few frames was asked for while playing (by
    /// request number): a frame is picked by the clock when it is asked
    /// for, so that is the steady measure of where the picture is.
    audio_asked: std::collections::VecDeque<(u64, Instant)>,
    /// How long a frame takes from asked-for to on screen (seconds):
    /// smoothed, and the value the sound is held back by (moved only when
    /// the smoothed one has left it by 50 ms, so it doesn't creep).
    audio_latency: Option<(f64, f64)>,
    /// Said in the status bar for the rest of the run (a restart after a
    /// graphics failure: recover.rs).
    notice: Option<String>,
    test_lost: bool,
    graphics_tested: bool,
    /// What a restart would be given, and when it was last brought up to date.
    remembered: Option<recover::Snapshot>,
    remembered_at: Instant,
    /// No graphics adapter can run the effects: what each one did.
    no_device: Option<Vec<String>>,
    launched: Instant,
    video_memory: recover::VideoMemory,
    memory_noted_at: Option<Instant>,
    /// The clip's frame to come back to when the render thread opens it
    /// again after starting over (it was the playhead; it isn't a new clip).
    resume_frame: Option<usize>,
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        let (req_tx, req_rx) = channel();
        let (ev_tx, ev_rx) = channel();
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || worker::run(req_rx, ev_tx, ctx));
        let scripted = ["NTSCRT_UI_SNAPSHOT", "NTSCRT_EXPORT", "NTSCRT_SCREEN_LOOP_RENDER", "NTSCRT_CONNECT_SELFTEST"].iter().any(|k| std::env::var_os(k).is_some());
        let mut app = Self::base(req_tx, ev_rx, &cc.egui_ctx, scripted);
        if let Some(state) = &cc.wgpu_render_state {
            recover::watch_window(state);
            // (What this PC has is known only when all were looked at.)
            let looked_at_all = startup::mode().is_none() && std::env::var_os("WGPU_BACKEND").is_none();
            app.graphics = graphics_ui::GraphicsWindow::new(looked_at_all.then(|| recover::hardware_backends(state)));
        }
        if let Some(memory) = app.video_memory.query() {
            crash::note("video memory", memory);
        }
        app.apply_launch_hooks();
        // Started again after the window's graphics device was lost: the
        // picture and the look the last run had, and a word about it.
        if let Some((snapshot, notice)) = recover::take_over() {
            if let Some(p) = snapshot.source.filter(|p| p.exists()) {
                app.open(&p);
            }
            if let Ok(look) = Look::parse(&snapshot.look) {
                app.apply_look(look, snapshot.look_name);
            }
            // Older snapshots could contain an unedited preset's view.
            app.integer_scale = snapshot.integer_scale;
            app.notice = notice;
        }
        // What a restart would open, from the first moment.
        app.remember_now();
        app
    }

    /// The app without a window or preview worker: what the command line
    /// (`ntscrt render`, cli/) drives, as the Mac's CLI drives a real AppState.
    /// Its preview requests go nowhere; exports run as the Export window's do.
    pub(crate) fn headless() -> Self {
        let (req_tx, _) = channel();
        let (_, ev_rx) = channel();
        Self::base(req_tx, ev_rx, &egui::Context::default(), true)
    }

    fn base(requests: Sender<Request>, events: Receiver<Event>, ctx: &egui::Context, scripted: bool) -> Self {
        Self {
            requests,
            events,
            adapter: "starting…".into(),
            notice: None,
            test_lost: false,
            graphics_tested: false,
            remembered: None,
            remembered_at: Instant::now(),
            no_device: None,
            launched: Instant::now(),
            video_memory: recover::VideoMemory::default(),
            memory_noted_at: None,
            resume_frame: None,
            shaders: find_shaders(),
            source: None,
            downscale: true,
            downscale_width: 640,
            method: DownscaleMethod::Area,
            ntsc: true,
            ntsc_settings: ntsc_settings(),
            ntsc_values: ntsc_default_values(),
            glitch_enabled: true,
            glitch_values: starting_vcr(),
            digital_enabled: false,
            digital_values: ntscrt_engine::codec::DigitalParam::starting_values(),
            open: Sections::default(),
            digital_was_enabled: false,
            animate_clock: 0.0,
            animate_last: None,
            crt: false,
            shader_params: HashMap::new(),
            shader_values: HashMap::new(),
            presets: find_presets(),
            look_name: None,
            look_raw: None,
            look_notes: Vec::new(),
            downscale_preset: "VGA² (640px)".into(),
            shader: CRT_SHADERS.iter().position(|s| s.0 == "glow_gauss").unwrap_or(0),
            integer_scale: true,
            zoom: 1.0,
            pan: egui::Vec2::ZERO,
            texture_target: PreviewTarget::Fit,
            compare: false,
            compare_x: 0.5,
            dragging_compare: false,
            animate: true,
            frame: 0,
            last_tick: Instant::now(),
            source_texture: None,
            source_pixels: None,
            original_size: None,
            video: None,
            video_frame: 0,
            playing: None,
            crop_enabled: false,
            crop: Crop::new(Ratio::SQUARE),
            crop_drag: None,
            seq: 0,
            sent: None,
            texture: None,
            shown_seq: 0,
            profile: std::env::var_os("NTSCRT_PROFILE").map(|_| Profile::new()),
            sent_at: Instant::now(),
            status: String::new(),
            error: None,
            export_open: false,
            export_format: export::Format::Mp4(Codec::H264),
            export_long_edge: 1920,
            export_quality: 1,
            export_loops: 1,
            export_snap: false,
            gif_width: 480,
            gif_fps: 12,
            timeline_open: false,
            keys: Vec::new(),
            timeline_seconds: 5.0,
            timeline_fps: 30,
            playhead: 0.0,
            timeline_playing: None,
            glitch_off_key_edit: None,
            selected_key: None,
            key_drag: None,
            export_job: None,
            export_status: String::new(),
            still: None,
            source_path: None,
            opened: 0,
            snapshot: std::env::var_os("NTSCRT_UI_SNAPSHOT").map(PathBuf::from),
            snapshot_requested: false,
            snapshot_after: std::env::var("NTSCRT_SNAPSHOT_AFTER").ok().and_then(|v| v.parse().ok()).map(|s| (Instant::now(), s)),
            autoplay: std::env::var("NTSCRT_PLAY").ok().and_then(|v| if v == "1" { Some(0.0) } else { v.parse().ok() }),
            auto_export: std::env::var_os("NTSCRT_EXPORT").map(PathBuf::from),
            screen_loop: screen_loop::ScreenLoop::new(std::env::var_os("NTSCRT_SCREEN_LOOP_RENDER").map(PathBuf::from)),
            cached_frames: 0,
            preview_frames: None,
            autoplay_at: None,
            auto_screen_loop: std::env::var("NTSCRT_SCREEN_LOOP").as_deref() == Ok("1") || std::env::var_os("NTSCRT_SCREEN_LOOP_RENDER").is_some(),
            updates: update::Updates::new(ctx, scripted),
            connect: connect_ui::ConnectWindow::from_env(),
            about: about::AboutWindow::from_env(),
            graphics: graphics_ui::GraphicsWindow::new(None),
            audio: None,
            audio_playing: None,
            audio_logged: Instant::now(),
            audio_asked: Default::default(),
            audio_latency: None,
        }
    }

    /// The test hooks a window launch reads (see the file's top and port/README.md).
    fn apply_launch_hooks(&mut self) {
        let app = self;
        let start = std::env::args_os().nth(1).map(PathBuf::from).or_else(|| std::env::var_os("NTSCRT_SOURCE").map(PathBuf::from));
        if let Some(p) = start {
            app.open(&p);
        }
        if let Some(p) = std::env::var_os("NTSCRT_LOOK") {
            app.load_look(Path::new(&p));
        }
        // NTSCRT_CROP=ratio[,x,y,zoom] and NTSCRT_COMPARE=1, for headless checks.
        if let Ok(spec) = std::env::var("NTSCRT_CROP") {
            let mut parts = spec.split(',');
            if let Some(r) = parts.next().and_then(Ratio::from_label) {
                let mut c = Crop::new(r);
                let mut next = || parts.next().and_then(|v| v.trim().parse::<f64>().ok());
                if let Some(x) = next() { c.x = x }
                if let Some(y) = next() { c.y = y }
                if let Some(z) = next() { c.scale = z }
                app.crop = c;
                app.crop_enabled = true;
            }
        }
        if std::env::var("NTSCRT_ANIMATE").as_deref() == Ok("0") {
            app.animate = false;
        }
        if std::env::var("NTSCRT_INTEGER_SCALE").as_deref() == Ok("0") {
            app.integer_scale = false;
        }
        if let Some(p) = &app.auto_export {
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            app.export_format = match ext.as_str() {
                "png" => export::Format::Png,
                "gif" => export::Format::Gif,
                _ if std::env::var("NTSCRT_EXPORT_HEVC").as_deref() == Ok("1") => export::Format::Mp4(Codec::Hevc),
                _ => export::Format::Mp4(Codec::H264),
            };
            if let Some(n) = std::env::var("NTSCRT_EXPORT_LOOPS").ok().and_then(|v| v.parse().ok()) {
                app.export_loops = n;
            }
            // 0–3: Standard … Maximum.
            if let Some(q) = std::env::var("NTSCRT_EXPORT_QUALITY").ok().and_then(|v| v.parse::<usize>().ok()) {
                app.export_quality = q.min(3);
            }
        }
        // NTSCRT_ZOOM=factor[,pan x,pan y]: the preview zoomed (and panned,
        // in shares of the picture), for headless checks.
        if let Ok(z) = std::env::var("NTSCRT_ZOOM") {
            let v: Vec<f32> = z.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            if let Some(&zoom) = v.first() {
                app.zoom = zoom.clamp(1.0, preview::MAX_ZOOM);
                app.pan = egui::vec2(v.get(1).copied().unwrap_or(0.0), v.get(2).copied().unwrap_or(0.0));
            }
        }
        if let Ok(list) = std::env::var("NTSCRT_OPEN") {
            let has = |n: &str| list.split(',').any(|x| x.trim() == n);
            app.open = Sections {
                source: has("source"),
                crop: has("crop"),
                downscale: has("downscale"),
                digital: has("digital"),
                ntsc: has("ntsc"),
                vcr: has("vcr"),
                glitch: has("glitch"),
                crt: has("crt"),
            };
        }
        if let Ok(pairs) = std::env::var("NTSCRT_GLITCH") {
            for kv in pairs.split(',') {
                if let Some((k, v)) = kv.split_once('=') {
                    if let Ok(f) = v.trim().parse::<f64>() {
                        app.glitch_values.values.insert(k.trim().to_string(), f);
                    }
                }
            }
        }
        if std::env::var("NTSCRT_COMPARE").as_deref() == Ok("1") {
            app.compare = true;
            app.compare_x = 0.6;
        }
    }

    fn open(&mut self, path: &Path) {
        crash::note("preview work", "opening");
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        self.sent = None;
        self.error = None;
        self.source_texture = None;
        self.source_pixels = None;
        self.source_path = Some(path.to_path_buf());
        self.opened += 1;
        self.preview_frames = None;
        self.still = None;
        self.audio = None;
        self.resume_frame = None;
        if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
            // The worker opens it and reports its size (see Event::Opened).
            // Until then the size is (0, 0), and nothing is laid out or
            // asked for (see `preview`).
            self.source = Some((name, 0, 0));
            self.texture = None;
            // (What is open, for any later entry in the crash log: its kind
            // and size, never its name.)
            crash::note("picture", format!("a .{ext} video, opening"));
            self.remember_now();
            self.original_size = None;
            self.video = None;
            self.playing = None;
            let _ = self.requests.send(Request::Video(path.to_path_buf()));
            return;
        }
        // The image crate first; Windows' own codecs (HEIC, and whatever
        // else is installed) for the rest.
        let decoded = image::open(path).map(|img| {
            let img = img.to_rgba8();
            let (w, h) = img.dimensions();
            (w, h, img.into_raw())
        });
        let decoded = decoded.or_else(|e| ntscrt_media::read_image(path).map_err(|wic| if matches!(ext.as_str(), "heic" | "heif") { format!("{wic:#}") } else { e.to_string() }));
        match decoded {
            Ok((w, h, rgba)) => {
                self.source = Some((name, w, h));
                self.original_size = Some((w, h));
                self.video = None;
                self.playing = None;
                crash::note("picture", format!("a .{ext} still, {w} × {h}"));
                let image = Image::new(w, h, rgba);
                self.still = Some(Arc::new(image.clone()));
                let _ = self.requests.send(Request::Still(image));
                self.remember_now();
            }
            Err(e) => self.error = Some(format!("Couldn't open {}: {e}", path.display())),
        }
    }

    /// Back to nothing open.
    fn clear_source(&mut self) {
        self.source = None;
        self.source_path = None;
        self.original_size = None;
        self.still = None;
        self.video = None;
        self.playing = None;
        self.audio = None;
        self.texture = None;
        self.source_texture = None;
        self.source_pixels = None;
        self.sent = None;
        self.error = None;
        self.cached_frames = 0;
        self.preview_frames = None;
        self.close_screen_loop();
        // The render thread lets go of it too (the clip, its decoded
        // frames, its cache).
        let _ = self.requests.send(Request::Clear);
        crash::note("picture", "none");
        crash::note("preview work", "none");
        self.remember_now();
    }

    /// The picture the chain sees: the opened size, cropped.
    fn picture_size(&self) -> Option<(u32, u32)> {
        let (w, h) = self.original_size?;
        Some(if self.crop_enabled {
            let (_, _, cw, ch) = self.crop.rect(w, h);
            (cw, ch)
        } else {
            (w, h)
        })
    }

    fn crop_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.crop);
            ui.checkbox(&mut self.crop_enabled, egui::RichText::new("Crop").heading())
                .on_hover_text("Cut the picture to an aspect ratio before anything else sees it. Drag the picture in the preview to move the crop.");
        });
        if !self.open.crop {
            return;
        }
        // The ratios show while Crop is off too (as on the Mac): picking one
        // turns it on.
        let mut ratio_button = |ui: &mut egui::Ui, r: Ratio| {
            if ui.selectable_label(self.crop_enabled && self.crop.ratio == r, r.label()).clicked() {
                if !(self.crop_enabled && self.crop.ratio == r) {
                    self.crop = Crop::new(r);
                }
                self.crop_enabled = true;
            }
        };
        ui.horizontal(|ui| ratio_button(ui, Ratio::SQUARE));
        ui.horizontal(|ui| Ratio::PORTRAIT.into_iter().for_each(|r| ratio_button(ui, r)));
        ui.horizontal(|ui| Ratio::LANDSCAPE.into_iter().for_each(|r| ratio_button(ui, r)));
        if !self.crop_enabled {
            return;
        }
        let Some((w, h)) = self.original_size else { return };
        let (_, _, cw, ch) = self.crop.rect(w, h);
        if cw < w {
            ui.label("Left / right");
            ui.add(egui::Slider::new(&mut self.crop.x, 0.0..=1.0).show_value(false));
        }
        if ch < h {
            ui.label("Up / down");
            ui.add(egui::Slider::new(&mut self.crop.y, 0.0..=1.0).show_value(false));
        }
        ui.label("Zoom in");
        let mut pct = self.crop.scale * 100.0;
        if ui.add(egui::Slider::new(&mut pct, 100.0..=Crop::MAX_SCALE * 100.0).suffix("%").max_decimals(0)).changed() {
            self.crop.scale = pct / 100.0;
        }
        ui.horizontal(|ui| {
            ui.weak(format!("{cw} × {ch} of {w} × {h}"));
            if ui.small_button("Center").clicked() {
                (self.crop.x, self.crop.y) = (0.5, 0.5);
            }
        });
    }

    /// Load a look (the Mac app's preset JSON), as the Mac's `loadLook` does.
    fn load_look(&mut self, path: &Path) {
        match std::fs::read_to_string(path).map_err(anyhow::Error::from).and_then(|j| Look::parse(&j)) {
            Ok(look) => self.apply_look(look, path.file_stem().map(|n| n.to_string_lossy().into_owned())),
            Err(e) => self.error = Some(format!("Couldn't load {}: {e:#}", path.display())),
        }
    }

    fn apply_look(&mut self, look: Look, name: Option<String>) {
        // Restore the same preview switches as the Mac. Presets without
        // a view leave the current controls alone.
        if let Some(view) = look.raw.get("view") {
            if let Some(on) = view["integerScale"].as_bool() { self.integer_scale = on }
            if let Some(on) = view["compare"].as_bool() { self.compare = on }
            if let Some(on) = view["animate"].as_bool() { self.animate = on }
        }
        if let Some(c) = look.crop {
            self.crop = c;
            self.crop_enabled = true;
        }
        if let Some(v) = look.downscale_enabled { self.downscale = v }
        if let Some(v) = look.downscale_width { self.downscale_width = v }
        if let Some(v) = &look.downscale_preset { self.downscale_preset = v.clone() }
        if let Some(m) = look.downscale_method { self.method = m }
        if let Some(settings) = &look.ntsc_settings { self.ntsc_values = settings.clone() }
        if let Some(v) = look.ntsc_enabled { self.ntsc = v }
        if let Some(id) = &look.shader_preset {
            if let Some(i) = CRT_SHADERS.iter().position(|s| s.0 == id) {
                self.shader = i;
                // The shader's starting values with the look's on top.
                self.shader_params.remove(&i);
                self.shader_values.remove(&i);
                self.ensure_shader();
                if let Some(values) = self.shader_values.get_mut(&i) {
                    values.extend(look.shader_params.iter().map(|(k, v)| (k.clone(), *v)));
                }
            }
        }
        if let Some(v) = look.shader_enabled { self.crt = v }
        self.glitch_enabled = look.glitch_enabled;
        self.glitch_values = look.glitch_values.clone();
        // Looks from before the Digital video stage leave it off.
        match &look.digital {
            Some((enabled, values)) => {
                let mut v = ntscrt_engine::codec::DigitalParam::default_values();
                v.extend(values.iter().map(|(k, x)| (k.clone(), *x)));
                self.digital_values = v;
                self.digital_enabled = *enabled;
            }
            None => {
                // Not the last look's values behind a switched-off stage.
                self.digital_values = ntscrt_engine::codec::DigitalParam::starting_values();
                self.digital_enabled = false;
            }
        }
        // The receiver starts over under the new look rather than carrying
        // the last one's state (a rolling picture, lost tracking) into it.
        let _ = self.requests.send(Request::NewLook);
        if let Some(d) = look.timeline_duration { self.timeline_seconds = d }
        if let Some(f) = look.timeline_fps { self.timeline_fps = f }
        if look.raw.contains_key("timeline") {
            self.keys = look.keys.clone();
            self.selected_key = None;
            self.timeline_playing = None;
            self.timeline_open = look.timeline_enabled.unwrap_or(false);
        }
        // A look with keyframes opens the timeline at its start (as the Mac
        // does: otherwise the animation is loaded but invisible).
        if !self.keys.is_empty() && look.raw.contains_key("timeline") {
            self.timeline_open = true;
            self.scrub(0.0);
        }
        self.look_notes = look.unported();
        self.look_name = name;
        self.look_raw = Some(look.raw);
        self.error = None;
        self.remember_now();
    }

    fn save_look(&mut self, path: &Path) {
        let json = self.look_json();
        match std::fs::write(path, json) {
            Ok(()) => self.look_name = path.file_stem().map(|n| n.to_string_lossy().into_owned()),
            Err(e) => self.error = Some(format!("Couldn't save {}: {e}", path.display())),
        }
    }

    /// The look as Save writes it.
    fn look_json(&mut self) -> String {
        self.ensure_shader();
        let base = self.look_raw.get_or_insert_with(Map::new);
        let view = base.entry("view").or_insert_with(|| Value::Object(Map::new()));
        if let Some(view) = view.as_object_mut() {
            view.insert("integerScale".into(), self.integer_scale.into());
            view.insert("compare".into(), self.compare.into());
            view.insert("animate".into(), self.animate.into());
        }
        let empty = HashMap::new();
        write_look(
            Some(base),
            &LookState {
                downscale_enabled: self.downscale,
                downscale_width: self.downscale_width,
                downscale_preset: &self.downscale_preset,
                downscale_method: self.method,
                ntsc_enabled: self.ntsc,
                ntsc_settings: &self.ntsc_values,
                shader_enabled: self.crt,
                shader_preset: CRT_SHADERS[self.shader].0,
                shader_params: self.shader_values.get(&self.shader).unwrap_or(&empty),
                crop: self.crop_enabled.then_some(self.crop),
                glitch: Some((self.glitch_enabled, &self.glitch_values)),
                digital: Some((self.digital_enabled, &self.digital_values)),
                timeline: Some(ntscrt_engine::TimelineState {
                    enabled: self.timeline_open,
                    duration: self.timeline_seconds,
                    fps: self.timeline_fps,
                    keys: &self.keys,
                }),
            },
        )
    }

    /// Keep what a restart after a graphics failure would need (recover.rs):
    /// the picture and the look as they are now. Every couple of seconds is
    /// plenty.
    fn remember(&mut self) {
        // (For any later entry in the crash log: the graphics memory in
        // use, now and then. Not with the snapshot: asking Windows is not
        // free, and the adapters are looked up once by recover::VideoMemory.)
        if self.memory_noted_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(15)) {
            self.memory_noted_at = Some(Instant::now());
            if let Some(memory) = self.video_memory.query() {
                crash::note("video memory", memory);
            }
        }
        if self.remembered_at.elapsed() >= Duration::from_secs(2) {
            self.remember_now();
        }
    }

    /// The snapshot, at once: when a picture is opened or closed or a look
    /// loaded. A device lost by what was just opened is lost within the
    /// second, and the restart must open that, not what was there two
    /// seconds before (through 0.30.2 it could come back with nothing).
    fn remember_now(&mut self) {
        self.remembered_at = Instant::now();
        let snapshot = recover::Snapshot {
            source: self.source_path.clone().filter(|_| self.source.is_some()),
            look: self.look_json(), look_name: self.look_name.clone(), integer_scale: self.integer_scale,
        };
        if self.remembered.as_ref() != Some(&snapshot) {
            recover::remember(snapshot.clone());
            self.remembered = Some(snapshot);
            crash::note("integer scale", if self.integer_scale { "on" } else { "off" });
            // The stages in use, for any later entry in the crash log.
            let mut on: Vec<String> = Vec::new();
            if self.crop_enabled { on.push("crop".into()) }
            if self.downscale { on.push(format!("downscale {} {}", self.downscale_width, self.method.raw())) }
            if self.digital_enabled { on.push("digital".into()) }
            if self.ntsc { on.push("ntsc".into()) }
            if self.glitch_values.vcr() { on.push("vcr".into()) }
            if self.glitch_enabled { on.push("glitch".into()) }
            if self.crt { on.push(format!("crt {}", CRT_SHADERS[self.shader].0)) }
            if crash::note_changed("stages", &on.join(", ")) && self.adapter != "starting…" {
                crash::graphics_checkpoint("stages changed");
            }
        }
    }

    fn preset_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("Preset", |ui| {
            if ui.button("Load…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("Look", &["json"]).pick_file() {
                    self.load_look(&p);
                }
                ui.close();
            }
            if ui.button("Save…").clicked() {
                let name = format!("{}.json", self.look_name.as_deref().unwrap_or("Look"));
                if let Some(p) = rfd::FileDialog::new().add_filter("Look", &["json"]).set_file_name(name).save_file() {
                    self.save_look(&p);
                }
                ui.close();
            }
            if let Some(dir) = self.presets.clone() {
                ui.separator();
                let mut names: Vec<PathBuf> = std::fs::read_dir(&dir)
                    .map(|r| r.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect())
                    .unwrap_or_default();
                names.sort_by_key(|p| p.file_stem().map(|s| s.to_string_lossy().to_lowercase()));
                egui::ScrollArea::vertical().max_height(500.0).show(ui, |ui| {
                    for p in names {
                        let label = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                        if ui.button(label).clicked() {
                            self.load_look(&p);
                            ui.close();
                        }
                    }
                });
            }
            // Starting points for the Digital video stage alone: they switch
            // it on and set its controls and the Downscale width, leaving the
            // rest of the look as it is.
            ui.separator();
            ui.weak("Digital video");
            for f in ntscrt_engine::codec::DigitalFormat::all() {
                if ui.button(f.name).on_hover_text(f.blurb).clicked() {
                    self.apply_digital_format(f);
                    ui.close();
                }
            }
        });
    }

    /// A format's settings, and its resolution as the Downscale's (the
    /// Mac's applyDigitalFormat), with the stage switched on.
    fn apply_digital_format(&mut self, f: &ntscrt_engine::codec::DigitalFormat) {
        let mut v = ntscrt_engine::codec::DigitalParam::default_values();
        v.extend(f.values_map());
        self.digital_values = v;
        self.digital_enabled = true;
        self.downscale = true;
        self.downscale_width = f.width as u32;
        self.downscale_preset = format!("{} ({}px)", f.name, f.width);
        self.auto_key();
    }

    fn digital_settings(&self) -> ntscrt_engine::codec::DigitalSettings {
        ntscrt_engine::codec::DigitalSettings::new(self.digital_values.iter().map(|(k, v)| (k.clone(), *v)))
    }

    /// The Downscale for a picture: half the lines with the Digital video
    /// stage's One field on (the Mac's downscaleSpec).
    fn downscale_spec(&self, picture: (u32, u32)) -> Option<DownscaleSpec> {
        if !self.downscale {
            return None;
        }
        let d = DownscaleSpec::for_width(self.downscale_width, picture, self.method);
        Some(if self.digital_enabled && self.digital_settings().fields() == ntscrt_engine::codec::FieldMode::OneField { d.one_field() } else { d })
    }

    /// The frame number the Digital stage gets: a clip's own, the
    /// timeline's on a still, else the Live noise counter.
    fn digital_frame_index(&self) -> i64 {
        if self.video.is_some() {
            return self.video_frame as i64;
        }
        if self.timeline_open {
            return (self.playhead * self.timeline_frames().saturating_sub(1).max(1) as f64).round() as i64;
        }
        self.frame as i64
    }

    /// How the Digital knobs vary over the timeline, by frame (a still's
    /// export wraps around it pass after pass). None without keyframes.
    fn digital_history(&self) -> Option<ntscrt_engine::DigitalHistoryRef> {
        if !self.timeline_open || self.keys.is_empty() {
            return None;
        }
        let ev = ntscrt_engine::timeline::Evaluator::new(&self.keys, HashMap::new(), &self.ntsc_settings)?;
        let total = self.timeline_frames() as i64;
        let base = self.digital_values.clone();
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for k in &self.keys {
            k.t.to_bits().hash(&mut hasher);
            for (n, v) in &k.digital {
                n.hash(&mut hasher);
                v.to_string().hash(&mut hasher);
            }
        }
        total.hash(&mut hasher);
        // The base only matters for keys saved without the stage's values;
        // hashing it otherwise would restart the stream every time the
        // playhead applies keyed values.
        if self.keys.iter().any(|k| k.digital.is_empty()) {
            for (n, v) in &base {
                n.hash(&mut hasher);
                v.to_bits().hash(&mut hasher);
            }
        }
        let history = ntscrt_engine::codec::DigitalHistory::new(hasher.finish() as i64, move |n| {
            let i = n.rem_euclid(total.max(1));
            let t = if total > 1 { i as f64 / (total - 1) as f64 } else { 0.0 };
            let mut v = base.clone();
            for (k, x) in ev.digital(t) {
                if let Some(f) = x.as_f64() {
                    v.insert(k, f);
                }
            }
            ntscrt_engine::codec::DigitalSettings::new(v)
        });
        Some(ntscrt_engine::DigitalHistoryRef(Arc::new(history)))
    }

    /// The Digital stage's input for a picture, None when it's off.
    fn digital_frame(&self, picture: (u32, u32)) -> Option<ntscrt_engine::DigitalFrame> {
        if !self.digital_enabled {
            return None;
        }
        let spec = self.downscale_spec(picture);
        Some(ntscrt_engine::DigitalFrame {
            settings: self.digital_settings(),
            frame: self.digital_frame_index(),
            source_fps: self.video.map_or(self.timeline_fps.max(1) as f64, |v| (v.fps as f32).max(1.0) as f64),
            capture: ntscrt_engine::DigitalFrame::capture_size(picture, spec.map(|d| (d.width, d.picture_height()))),
            history: self.digital_history(),
            source: self.video.map(|_| self.clip_id()),
        })
    }

    /// The clip and crop on screen, as a number: frames of another are
    /// another scene to the Digital stage's camera (its light and white
    /// balance start over).
    fn clip_id(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.opened.hash(&mut hasher);
        if self.crop_enabled {
            self.crop.ratio.hash(&mut hasher);
            for v in [self.crop.x, self.crop.y, self.crop.scale] {
                v.to_bits().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// The shader's parameters and values, loading them on first use: the
    /// preset's own values with the Mac's tweaks on top.
    fn ensure_shader(&mut self) {
        let Some(root) = &self.shaders else { return };
        let i = self.shader;
        if self.shader_params.contains_key(&i) {
            return;
        }
        let (id, _, rel) = CRT_SHADERS[i];
        let params = preset_parameters(&root.join(rel)).map_err(|e| format!("{e:#}"));
        if let Ok(ps) = &params {
            let mut values: HashMap<String, f32> = ps.iter().map(|p| (p.name.clone(), p.initial)).collect();
            values.extend(app_shader_defaults(id));
            self.shader_values.insert(i, values);
        }
        self.shader_params.insert(i, params);
    }

    fn reset_shader(&mut self) {
        self.shader_params.remove(&self.shader);
        self.shader_values.remove(&self.shader);
        self.ensure_shader();
    }

    fn input_height(&self) -> Option<u32> {
        let (_, w, h) = self.source.as_ref()?;
        Some(self.downscale_spec((*w, *h)).map_or(*h, |d| d.height))
    }

    /// The receiver's clock for the frame on screen: a clip's own time, the
    /// timeline's frame on a still, else wall-clock time while Live noise
    /// runs (the Mac's glitchTime).
    fn glitch_time(&self) -> f64 {
        if let Some(v) = self.video {
            return self.video_frame as f64 / v.fps.max(1.0);
        }
        if self.timeline_open {
            let frame = (self.playhead * self.timeline_frames().saturating_sub(1).max(1) as f64).round();
            return frame / self.timeline_fps.max(1) as f64;
        }
        self.animate_clock
    }

    /// How the knobs vary over the timeline, so a jump re-simulates the
    /// history an export would run through (None without keyframes).
    fn glitch_history(&self) -> Option<ntscrt_engine::glitch::GlitchHistory> {
        if !self.timeline_open || self.keys.is_empty() || self.glitch_off_key_edit.as_ref() == Some(&self.glitch_values) {
            return None;
        }
        let ev = Arc::new(ntscrt_engine::timeline::Evaluator::new(&self.keys, HashMap::new(), &self.ntsc_settings)?);
        let fps = self.video.map_or(self.timeline_fps as f64, |v| v.fps).max(1.0);
        let total = self.timeline_frames();
        let base = self.glitch_values.clone();
        let reception_on = self.glitch_enabled;
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for k in &self.keys {
            k.t.to_bits().hash(&mut hasher);
            for (n, v) in &k.glitch {
                n.hash(&mut hasher);
                v.to_string().hash(&mut hasher);
            }
        }
        total.hash(&mut hasher);
        reception_on.hash(&mut hasher);
        // As digital_history: the base only matters for keys saved without
        // glitch values. Hashing it otherwise gave every playhead position a
        // new id (the playhead writes keyed values into the base), so each
        // scrub step re-ran the receiver from time zero.
        if self.keys.iter().any(|k| k.glitch.is_empty()) {
            for (n, v) in &base.values {
                n.hash(&mut hasher);
                v.to_bits().hash(&mut hasher);
            }
        }
        Some(ntscrt_engine::glitch::GlitchHistory {
            frame_duration: 1.0 / fps,
            id: hasher.finish(),
            settings_at: Arc::new(move |t| {
                let frame = (t * fps).round();
                let nt = if total > 1 { (frame / (total - 1) as f64).clamp(0.0, 1.0) } else { 0.0 };
                let mut s = base.clone();
                for (k, v) in ev.glitch(nt) {
                    if let Some(f) = v.as_f64() {
                        s.values.insert(k, f);
                    }
                }
                if reception_on {
                    s
                } else {
                    s.reception_healthy()
                }
            }),
        })
    }

    /// The glitch stage runs when either of its sections is on: Glitch (the
    /// TV) or the VCR — keyframed on anywhere counts.
    fn glitch_stage_active(&self) -> bool {
        self.glitch_enabled
            || self.glitch_values.vcr()
            || (self.timeline_open && self.keys.iter().any(|k| k.glitch.get(ntscrt_engine::glitch::VCR_ID).and_then(|v| v.as_f64()).unwrap_or(0.0) >= 0.5))
    }

    fn settings(&self, source: (u32, u32)) -> Settings {
        let shader = match (&self.shaders, self.crt) {
            (Some(root), true) => {
                let (_, _, rel) = CRT_SHADERS[self.shader];
                let mut params: Vec<(String, f32)> =
                    self.shader_values.get(&self.shader).map(|v| v.iter().map(|(k, v)| (k.clone(), *v)).collect()).unwrap_or_default();
                params.sort_by(|a, b| a.0.cmp(&b.0));
                Some(ShaderSpec { preset: root.join(rel), params })
            }
            _ => None,
        };
        Settings {
            ntsc: self.ntsc.then(|| NtscSettings::Json(ntsc_values_json(&self.ntsc_values))),
            downscale: self.downscale_spec(source),
            shader,
            // A clip's noise is seeded by its frame number + 1, as the Mac's
            // video export and PNG do; a still's by the Animate counter.
            frame: if self.video.is_some() { self.video_frame + 1 } else { self.frame },
            glitch: self.glitch_stage_active().then(|| ntscrt_engine::glitch::GlitchFrame {
                settings: if self.glitch_enabled { self.glitch_values.clone() } else { self.glitch_values.reception_healthy() },
                time: self.glitch_time(),
                history: self.glitch_history(),
            }),
            digital: self.digital_frame(source),
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(4.0);
            ui.weak(&self.status);
            ui.weak(format!("GPU: {}", self.adapter));
            ui.separator();
            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    ui.set_max_width(SIDEBAR_WIDTH - 16.0);
                    self.sidebar_contents(ui);
                });
            });
        });
    }

    fn sidebar_contents(&mut self, ui: &mut egui::Ui) {
        // A fixed slider width: sizing sliders from the space available makes
        // the panel grow to fit them, which leaves more space, every frame
        // (the sidebar swallowed the window on Windows).
        ui.spacing_mut().slider_width = SIDEBAR_WIDTH - 120.0;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.source);
            ui.heading("Source");
        });
        if self.open.source {
            self.source_section(ui);
        }
        ui.separator();
        self.crop_panel(ui);
        ui.separator();

        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.downscale);
            ui.checkbox(&mut self.downscale, egui::RichText::new("Downscale").heading());
        });
        if self.open.downscale {
            self.downscale_section(ui);
        }
        ui.separator();

        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.digital);
            ui.checkbox(&mut self.digital_enabled, egui::RichText::new("Digital video").heading())
                .on_hover_text("Record the picture with a digital camera and codec before it goes out as an analog signal. Ready-made formats — webcam, video call, MiniDV and more — are in the Preset menu, and also set the Downscale resolution.");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Reset").on_hover_text("Back to the starting values (MiniDV tape)").clicked() {
                    self.digital_values = ntscrt_engine::codec::DigitalParam::starting_values();
                }
            });
        });
        // Turning the stage on (here, from a preset or a look) opens it.
        if self.digital_enabled != self.digital_was_enabled {
            self.digital_was_enabled = self.digital_enabled;
            if self.digital_enabled {
                self.open.digital = true;
            }
            // Record the toggle before the first preview, even if the
            // device fails before the next two-second snapshot (#41).
            self.remember_now();
        }
        if self.open.digital {
            // The Bitrate limit in real terms, for the picture on screen.
            let bitrate = self.picture_size().and_then(|p| self.digital_frame(p)).and_then(|d| d.settings.bitrate_label(d.capture.0, d.capture.1, d.source_fps));
            ui.add_enabled_ui(self.digital_enabled, |ui| digital_panel::controls(ui, &mut self.digital_values, &mut self.keys, bitrate.as_deref(), self.video.is_some()));
        }
        ui.separator();

        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.ntsc);
            ui.checkbox(&mut self.ntsc, egui::RichText::new("NTSC (TV)").heading());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Reset").on_hover_text("Back to the house look").clicked() {
                    self.ntsc_values = ntsc_default_values();
                }
            });
        });
        if self.open.ntsc {
            ui.add_enabled_ui(self.ntsc, |ui| ntsc_panel::controls(ui, &self.ntsc_settings, &mut self.ntsc_values));
        }
        ui.separator();

        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.vcr);
            let mut on = self.glitch_values.vcr();
            if ui
                .checkbox(&mut on, egui::RichText::new("VCR").heading())
                .on_hover_text("Play the picture from a simulated VHS tape: recorded as FM on slanted tracks, read back by two spinning heads through everything the tape and heads are doing to it.")
                .changed()
            {
                self.glitch_values.values.insert(ntscrt_engine::glitch::VCR_ID.into(), if on { 1.0 } else { 0.0 });
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Reset").on_hover_text("A brand-new tape in a deck with clean heads").clicked() {
                    vcr_panel::reset(&mut self.glitch_values);
                }
            });
        });
        if self.open.vcr {
            let on = self.glitch_values.vcr();
            ui.weak(format!("A {} tape in a real deck", ntscrt_engine::glitch::TapeFormat::new(&self.glitch_values).system.name()));
            ui.add_enabled_ui(on, |ui| vcr_panel::controls(ui, &mut self.glitch_values));
        }
        ui.separator();

        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.glitch);
            ui.checkbox(&mut self.glitch_enabled, egui::RichText::new("Glitch").heading())
                .on_hover_text("A simulated TV, for dramatic failures: rolling, tearing, bending, snow. With every knob healthy the picture is untouched.");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Reset").on_hover_text("Every knob back to healthy").clicked() {
                    for p in ntscrt_engine::glitch::controls(ntscrt_engine::glitch::Group::Reception) {
                        self.glitch_values.values.insert(p.id.into(), p.default);
                    }
                }
            });
        });
        if self.open.glitch {
            ui.add_enabled_ui(self.glitch_enabled, |ui| glitch_panel::controls(ui, &mut self.glitch_values));
        }
        ui.separator();

        ui.horizontal(|ui| {
            twirl(ui, &mut self.open.crt);
            ui.checkbox(&mut self.crt, egui::RichText::new("CRT").heading());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Reset").on_hover_text("This shader's parameters back to their starting values").clicked() {
                    self.reset_shader();
                }
            });
        });
        if self.open.crt {
            self.crt_section(ui);
        }
    }

    fn source_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Open…").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("Pictures and videos", &["png", "jpg", "jpeg", "heic", "heif", "mp4", "mov", "m4v", "avi", "wmv", "mkv", "webm"])
                    .add_filter("Pictures", &["png", "jpg", "jpeg", "heic", "heif", "bmp", "tif", "tiff", "webp"])
                    .add_filter("Videos", VIDEO_EXTENSIONS)
                    .pick_file()
                {
                    self.open(&p);
                }
            }
            if self.source.is_some() && ui.button("Clear").clicked() {
                self.clear_source();
            }
        });
        match &self.source {
            Some((name, _, _)) => {
                ui.label(name);
                if let Some((w, h)) = self.original_size {
                    match self.video {
                        Some(v) => ui.weak(format!("{w} × {h} px · {} frames · {:.2} fps", v.total_frames, v.fps)),
                        None => ui.weak(format!("{w} × {h} px")),
                    };
                } else if self.error.is_none() && self.no_device.is_none() {
                    ui.weak("Opening…");
                }
            }
            None => {
                ui.weak("Open a picture (PNG, JPEG, HEIC) or a video (MP4, MOV), or drop one on the window.");
            }
        }
    }

    fn downscale_section(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(self.downscale, |ui| {
            ui.horizontal(|ui| {
                ui.label("Width");
                ui.add(egui::DragValue::new(&mut self.downscale_width).range(64..=1920).suffix(" px"));
            });
            if let Some(spec) = self.picture_size().and_then(|p| self.downscale_spec(p)) {
                if spec.line_height > 1 {
                    ui.weak(format!("Resolution: {} × {} (one field: {} lines)", spec.width, spec.picture_height(), spec.height));
                } else {
                    ui.weak(format!("Resolution: {} × {}", spec.width, spec.height));
                }
            }
            ui.horizontal(|ui| {
                ui.label("Sampling");
                ui.selectable_value(&mut self.method, DownscaleMethod::Nearest, "Chunky")
                    .on_hover_text("One source pixel per block: hard pixel edges.");
                ui.selectable_value(&mut self.method, DownscaleMethod::Area, "Smooth")
                    .on_hover_text("The average of the whole block: softer, steady.");
            });
            if !matches!(self.method, DownscaleMethod::Nearest | DownscaleMethod::Area) {
                ui.weak(format!("Using {}, from the loaded preset.", self.method.display_name()));
            }
        });
    }

    fn crt_section(&mut self, ui: &mut egui::Ui) {
        if self.shaders.is_none() {
            ui.colored_label(egui::Color32::LIGHT_RED, "Shaders not found (set NTSCRT_SHADERS).");
            return;
        }
        self.ensure_shader();
        let input_height = self.input_height();
        ui.add_enabled_ui(self.crt, |ui| {
            egui::ComboBox::from_id_salt("shader")
                .selected_text(CRT_SHADERS[self.shader].1)
                .show_ui(ui, |ui| {
                    for (i, s) in CRT_SHADERS.iter().enumerate() {
                        ui.selectable_value(&mut self.shader, i, s.1);
                    }
                });
            self.ensure_shader();
            let id = CRT_SHADERS[self.shader].0;
            match self.shader_params.get(&self.shader) {
                Some(Ok(params)) => {
                    let values = self.shader_values.entry(self.shader).or_default();
                    let (pre, sections) = shader_panel::sections(params);
                    ui.weak(format!("Parameters ({})", params.len()));
                    for p in pre {
                        shader_panel::control(ui, id, p, values, input_height);
                    }
                    for section in sections {
                        egui::CollapsingHeader::new(egui::RichText::new(&section.title).strong())
                            .id_salt(("shader-section", id, &section.title))
                            .default_open(true)
                            .show(ui, |ui| {
                                for p in section.params {
                                    shader_panel::control(ui, id, p, values, input_height);
                                }
                            });
                    }
                }
                Some(Err(e)) => {
                    ui.colored_label(egui::Color32::LIGHT_RED, e);
                }
                None => {}
            }
        });
    }

    fn palette(&mut self, ui: &mut egui::Ui, input: (u32, u32), drawable: (u32, u32)) {
        // Its own backing: the preview behind it is near-black in either theme.
        let frame = egui::Frame::new().fill(ui.visuals().panel_fill).corner_radius(6.0).inner_margin(egui::Margin::symmetric(8, 3));
        if let Some(v) = self.video {
            frame.show(ui, |ui| ui.horizontal(|ui| {
                if ui.button(if self.playing.is_some() { "Pause" } else { "Play" }).on_hover_text("Space").clicked() {
                    self.toggle_play();
                }
                let mut f = self.video_frame;
                let last = v.total_frames.saturating_sub(1);
                ui.spacing_mut().slider_width = (ui.available_width() - 190.0).max(120.0);
                if ui.add(egui::Slider::new(&mut f, 0..=last).show_value(false)).changed() {
                    self.playing = None;
                    self.video_frame = f;
                    self.sync_playhead_to_frame();
                }
                ui.monospace(format!("{}/{} · {:.2}s", self.video_frame + 1, v.total_frames, v.seconds(self.video_frame)));
                if self.cached_frames > 0 {
                    ui.weak(format!("{} cached", if self.cached_frames >= v.total_frames { "all".to_string() } else { format!("{}", self.cached_frames) }))
                        .on_hover_text("Frames with Digital video and NTSC already done under these settings: they play back without decoding.");
                }
            }));
            ui.add_space(4.0);
        }
        frame.show(ui, |ui| ui.horizontal(|ui| {
            ui.toggle_value(&mut self.compare, "Compare")
                .on_hover_text("Split the view: the full pipeline on the left, the original on the right. Drag the line to move the split.");
            if ui.toggle_value(&mut self.integer_scale, "Integer scale")
                .on_hover_text("Keep each scanline a whole number of screen pixels tall, even when zooming. Turn off for smooth zoom.").changed() {
                self.remember_now();
                crash::graphics_checkpoint("integer scale changed");
            }
            ui.toggle_value(&mut self.animate, "Live noise")
                .on_hover_text("Keep tape noise and jitter moving.");
            ui.separator();
            ui.label("Zoom");
            // Keep a continuous request for small wheel and keyboard steps,
            // but report the magnification actually drawn on this display.
            let mut pct = self.zoom * 100.0;
            let integer = self.integer_scale;
            let plan = preview::plan(input, drawable, integer);
            let slider = egui::Slider::new(&mut pct, 100.0..=100.0 * preview::MAX_ZOOM)
                .suffix("%").max_decimals(0)
                .custom_formatter(move |value, _| {
                    let (_, zoom) = plan.zoomed(integer, value as f32 / 100.0);
                    format!("{:.0}", zoom * 100.0)
                });
            if ui.add(slider).changed() {
                self.set_zoom(pct / 100.0);
            }
            if ui.button("Fit").on_hover_text("Back to 100% (or double-click the picture)").clicked() {
                self.set_zoom(1.0);
            }
            ui.weak("Alt/Ctrl-scroll to zoom; drag to pan.");
        }));
    }

    /// The chain input's size (for snapping exports onto the scanline grid).
    /// (width, lines) and the line height.
    fn chain_input(&self) -> Option<((u32, u32), u32)> {
        let (w, h) = self.picture_size()?;
        Some(match self.downscale_spec((w, h)) {
            Some(d) => ((d.width, d.height), d.line_height),
            None => ((w, h), 1),
        })
    }

    fn export_size(&self) -> Option<(u32, u32)> {
        let (w, h) = self.picture_size()?;
        let aspect = w as f64 / h.max(1) as f64;
        let snap = if self.export_snap { self.chain_input() } else { None };
        Some(match self.export_format {
            export::Format::Gif => ntscrt_engine::export::gif_size(self.gif_width, aspect, snap),
            _ => ntscrt_engine::export::video_size(self.export_long_edge, aspect, snap),
        })
    }

    fn export_window(&mut self, ctx: &egui::Context) {
        let mut open = self.export_open;
        egui::Window::new("Export").open(&mut open).resizable(false).collapsible(false).show(ctx, |ui| {
            use export::Format;
            ui.horizontal(|ui| {
                ui.label("Format");
                for (f, name) in [(Format::Png, "PNG"), (Format::Mp4(Codec::H264), "MP4 (H.264)"), (Format::Mp4(Codec::Hevc), "MP4 (HEVC)"), (Format::Gif, "GIF")] {
                    ui.selectable_value(&mut self.export_format, f, name);
                }
            });
            let video = self.video;
            match self.export_format {
                Format::Gif => {
                    ui.horizontal(|ui| {
                        ui.label("Width");
                        ui.add(egui::DragValue::new(&mut self.gif_width).range(64..=1920).suffix(" px"));
                        ui.label("Frame rate");
                        ui.add(egui::DragValue::new(&mut self.gif_fps).range(1..=50).suffix(" fps"));
                    });
                }
                _ => {
                    ui.horizontal(|ui| {
                        ui.label("Long edge");
                        ui.add(egui::DragValue::new(&mut self.export_long_edge).range(64..=4096).suffix(" px"));
                    });
                }
            }
            if let Format::Mp4(_) = self.export_format {
                ui.horizontal(|ui| {
                    ui.label("Quality");
                    for (i, (name, _)) in ntscrt_engine::export::QUALITIES.iter().enumerate() {
                        ui.selectable_value(&mut self.export_quality, i, *name);
                    }
                });
                if video.is_some() {
                    ui.horizontal(|ui| {
                        ui.label("Loop");
                        ui.add(egui::DragValue::new(&mut self.export_loops).range(1..=50).suffix("×"))
                            .on_hover_text("Repeat the clip inside the file, for places that don't loop video.");
                    });
                }
            }
            if video.is_none() && self.export_format != Format::Png {
                ui.horizontal(|ui| {
                    ui.label("Length");
                    ui.add(egui::DragValue::new(&mut self.timeline_seconds).range(0.5..=120.0).speed(0.1).suffix(" s"));
                    if let Format::Mp4(_) = self.export_format {
                        ui.add(egui::DragValue::new(&mut self.timeline_fps).range(1..=60).suffix(" fps"));
                    }
                });
            }
            ui.checkbox(&mut self.export_snap, "Snap size to scanline grid")
                .on_hover_text("Pick a nearby size where every scanline lands evenly. Either way the export is the picture in the preview, scaled to the file's size.");
            if let Some((w, h)) = self.export_size() {
                let mut line = format!("{w} × {h}");
                if self.export_format == Format::Gif {
                    let seconds = video.map_or(self.timeline_seconds, |v| v.duration);
                    let mb = 0.8 * (w * h) as f64 * (seconds * self.gif_fps as f64) / 1e6;
                    line += &format!(", about {mb:.1} MB");
                    if mb > 10.0 {
                        line += " (over 10 MB: many places won't take it)";
                    }
                }
                ui.weak(line);
            }
            ui.separator();
            match &self.export_job {
                Some((progress, _)) => {
                    let done = progress.done.load(std::sync::atomic::Ordering::Relaxed) as f32 / 1000.0;
                    ui.add(egui::ProgressBar::new(done).show_percentage());
                    if progress.again.load(std::sync::atomic::Ordering::Relaxed) {
                        ui.weak(export::AGAIN);
                    }
                    if ui.button("Cancel").clicked() {
                        progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                None => {
                    if ui.add_enabled(self.source.is_some() && self.original_size.is_some(), egui::Button::new("Export…")).clicked() {
                        self.start_export(None);
                    }
                }
            }
            if !self.export_status.is_empty() {
                ui.label(&self.export_status);
            }
        });
        self.export_open = open;
    }

    /// Start an export into `path`, or ask where.
    fn start_export(&mut self, path: Option<PathBuf>) {
        use export::Format;
        let Some(size) = self.export_size() else { return };
        let ext = match self.export_format {
            Format::Png => "png",
            Format::Mp4(_) | Format::Frames => "mp4",
            Format::Gif => "gif",
        };
        let path = path.or_else(|| {
            let stem = self.source_path.as_ref().and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().into_owned()).unwrap_or("NTSCRT".into());
            rfd::FileDialog::new().add_filter(ext.to_uppercase(), &[ext]).set_file_name(format!("{stem} NTSCRT.{ext}")).save_file()
        });
        let Some(path) = path else { return };
        let Some(job) = self.export_job(self.export_format, path, size) else { return };
        let progress = Arc::new(export::Progress::default());
        let (tx, rx) = channel();
        let p = progress.clone();
        std::thread::spawn(move || {
            let _ = tx.send(export::run(job, p).map_err(|e| format!("{e:#}")));
        });
        self.export_status = "Exporting…".into();
        self.export_job = Some((progress, rx));
    }

    /// An export of the current look (the Export window's, and Screen Loop's
    /// renders and drafts, which adjust it).
    pub(crate) fn export_job(&mut self, format: export::Format, path: PathBuf, size: (u32, u32)) -> Option<export::Job> {
        let picture = self.picture_size()?;
        let media = match (&self.still, &self.source_path, self.video) {
            (Some(img), _, None) => export::Media::Still(img.clone()),
            (_, Some(p), Some(_)) => export::Media::Video(p.clone()),
            _ => return None,
        };
        let fps = self.video.map_or(self.timeline_fps as f64, |v| v.fps);
        let timeline = (self.timeline_open && !self.keys.is_empty()).then(|| {
            self.ensure_shader();
            let meta = match self.shader_params.get(&self.shader) {
                Some(Ok(ps)) => ps
                    .iter()
                    .map(|p| (p.name.clone(), ntscrt_engine::timeline::ShaderMeta { minimum: p.minimum, maximum: p.maximum, step: p.step }))
                    .collect(),
                _ => HashMap::new(),
            };
            (self.keys.clone(), meta, self.ntsc_settings.clone())
        });
        Some(export::Job {
            format,
            path,
            size,
            media,
            crop: self.crop_enabled.then_some(self.crop),
            settings: self.settings(picture),
            png_frame: if self.video.is_some() { self.video_frame } else { self.frame },
            png_t: self.playhead,
            bitrate: ntscrt_engine::export::bitrate(size, fps, ntscrt_engine::export::QUALITIES[self.export_quality].1),
            loops: self.export_loops,
            still_seconds: self.timeline_seconds,
            still_fps: self.timeline_fps,
            timeline,
            gif_fps: self.gif_fps,
            howl: None,
            frame_limit: None,
            sink: None,
            replay: None,
            preview: self.preview_frames.clone(),
        })
    }

    /// A UI snapshot is due: Live noise holds still, so the frame it waits
    /// for arrives.
    fn snapshot_due(&self) -> bool {
        self.snapshot.is_some() && self.snapshot_after.is_none_or(|(t, s)| t.elapsed().as_secs_f64() >= s)
    }

    /// The clip's frame at `media_time` (seconds), asked for as request
    /// `seq`, has just gone on screen: tell its sound. With NTSCRT_PROFILE=1,
    /// once a second, where the sound is against it.
    ///
    /// The sound is told when the frame was due, not when it arrived: the
    /// moment it was asked for (it was picked by the clock then) plus the
    /// usual time from there to the screen. Arrival times jitter by a
    /// render or more on a slow GPU, which read as a picture running slow
    /// and silenced the sound; and holding the sound back by the usual
    /// delay keeps it with the picture on screen.
    fn follow_with_sound(&mut self, media_time: f64, seq: u64) {
        let now = Instant::now();
        let asked = self.audio_asked.iter().find(|(s, _)| *s == seq).map(|(_, t)| *t);
        let when = match asked {
            Some(asked) => {
                let took = now.duration_since(asked).as_secs_f64().min(1.0);
                let (smooth, used) = match self.audio_latency {
                    None => (took, took),
                    Some((smooth, used)) => {
                        let smooth = smooth + 0.2 * (took - smooth);
                        (smooth, if (smooth - used).abs() > 0.05 { smooth } else { used })
                    }
                };
                self.audio_latency = Some((smooth, used));
                asked + Duration::from_secs_f64(used)
            }
            None => now,
        };
        let log = self.profile.is_some() && self.audio_logged.elapsed() >= Duration::from_secs(1);
        if log {
            self.audio_logged = Instant::now();
        }
        let Some(a) = &mut self.audio else {
            if log {
                eprintln!("[audio] none");
            }
            return;
        };
        a.frame_shown_at(media_time, when);
        if log {
            use ntscrt_media::audio::Status;
            match a.status(media_time) {
                Status::Playing(off) => eprintln!("[audio] at {media_time:.2} s, {:+.0} ms from the picture", off * 1000.0),
                Status::Silenced => eprintln!("[audio] at {media_time:.2} s, silent (picture slower than real time)"),
                Status::NotPlaying => eprintln!("[audio] at {media_time:.2} s, not playing"),
                Status::Opening => eprintln!("[audio] at {media_time:.2} s, still opening"),
                Status::NoSound => eprintln!("[audio] the clip has no sound"),
            }
        }
    }

    fn toggle_play(&mut self) {
        self.playing = match self.playing {
            Some(_) => None,
            None => Some((Instant::now(), self.video_frame)),
        };
    }

    fn set_zoom(&mut self, z: f32) {
        self.zoom = z.clamp(1.0, preview::MAX_ZOOM);
        if self.zoom <= 1.0 {
            self.pan = egui::Vec2::ZERO;
        }
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        // No graphics adapter here can run the effects: say so, here, in
        // words. (It was one long line beside "GPU:" at the foot of the
        // sidebar, and a clip opened after it sat at "Opening…" for good:
        // issue #21, "the video gets stuck during the opening sequence".)
        if let Some(found) = &self.no_device {
            let log = crash::log_path().display().to_string();
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space((ui.available_height() * 0.22).max(16.0));
                ui.vertical_centered(|ui| {
                    ui.set_max_width(620.0);
                    // (Light on the preview's dark ground: the window's
                    // own text colors are for its light panels.)
                    let (bright, plain, dim) = (egui::Color32::from_gray(240), egui::Color32::from_gray(205), egui::Color32::from_gray(150));
                    ui.label(egui::RichText::new("NTSCRT can't run its effects on this PC's graphics hardware.").heading().color(bright));
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new("It needs a graphics card and driver with DirectX 12 or Vulkan (most PCs made since about 2015), or OpenGL 4.3 that draws correctly.").color(plain));
                    if !found.is_empty() {
                        ui.add_space(10.0);
                        ui.label(egui::RichText::new("What it found here:").color(plain));
                        for f in found {
                            ui.label(egui::RichText::new(format!("• {f}")).color(dim));
                        }
                    }
                    ui.add_space(10.0);
                    ui.label(egui::RichText::new("Updating the graphics driver is the first thing to try. On a card too old to have a newer driver, NTSCRT may not be able to run.").color(plain));
                    ui.label(egui::RichText::new(format!("The details are in {log}")).color(dim));
                });
            });
            return;
        }
        let Some((_, w, h)) = self.source else {
            // Nothing open — or it couldn't be opened: say why here, where
            // the picture would have been (a clip Windows can't decode used
            // to leave this as if nothing had been tried).
            let error = self.error.clone();
            ui.centered_and_justified(|ui| match error {
                Some(e) => ui.label(egui::RichText::new(e).color(egui::Color32::LIGHT_RED)),
                None => ui.label("Open an image (or drop one here) to start."),
            });
            return;
        };
        if w == 0 || h == 0 {
            // A clip the render thread is still opening: its size isn't
            // known yet, so there is nothing to lay out or to ask for.
            // (Through 0.30.1 a request went out here all the same, for a
            // picture 0 × 0: the Downscale made that 640 × 12,800, and the
            // render thread's first job on a clip was that, at full cost.)
            ui.centered_and_justified(|ui| ui.weak("Opening…"));
            return;
        }
        let ctx = ui.ctx().clone();
        let full = ui.available_rect_before_wrap();
        let palette_h = if self.video.is_some() { 80.0 } else { 40.0 };
        let avail = egui::Rect::from_min_max(full.min, egui::pos2(full.max.x, full.max.y - palette_h));
        let mut palette_ui = ui.new_child(
            egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(egui::pos2(full.min.x + 8.0, avail.max.y + 4.0), full.max)),
        );

        // The chain input's size: the Downscale's, else the picture's. Sized
        // as the picture, so one field (lines twice as tall as wide) shows at
        // its true shape.
        let input = match self.downscale_spec((w, h)) {
            Some(d) => (d.width, d.picture_height()),
            None => (w, h),
        };
        let ppp = ctx.pixels_per_point();
        // Compute both edges on the actual pixel grid. At 125% or 150%
        // DPI the available rectangle often begins between pixels.
        let pixels = |p: egui::Pos2| (p.to_vec2() * ppp).round();
        let view = pixels(avail.max) - pixels(avail.min);
        if view.x < 1.0 || view.y < 1.0 {
            return;
        }
        let fit = (view.x / input.0 as f32).min(view.y / input.1 as f32);
        let fit_pixels = |n| ((n as f32 * fit).round() as u32).clamp(1, 8192);
        let drawable = (fit_pixels(input.0), fit_pixels(input.1));
        self.palette(&mut palette_ui, input, drawable);
        let plan = preview::plan(input, drawable, self.integer_scale);
        let base = (plan.display_width, plan.display_height);
        let (picture, _) = plan.zoomed(self.integer_scale, self.zoom);
        let viewport = preview_target(base, picture, view, &mut self.pan);
        let zoomed = viewport != PreviewTarget::Fit;

        // Every preview texel occupies exactly one screen pixel. Use the
        // completed frame's dimensions even during a slow resize or seek.
        let dimensions = |(w, h): (u32, u32)| egui::vec2(w as f32, h as f32);
        let centered = |size| {
            let origin = pixels(avail.min) + ((view - dimensions(size)) / 2.0).floor();
            egui::Rect::from_min_size((origin / ppp).to_pos2(), dimensions(size) / ppp)
        };
        let target = centered(base);

        // Animate: the frame advances at 30 frames a second with NTSC on and
        // 60 without (the Mac's draw rates), as fast as rendering keeps up.
        if self.animate && self.video.is_none() {
            let interval = Duration::from_secs_f64(if self.ntsc { 1.0 / 30.0 } else { 1.0 / 60.0 });
            // One frame may wait behind the one rendering, so the render
            // thread never sits idle waiting for the window.
            if self.seq <= self.shown_seq + 1 && self.last_tick.elapsed() >= interval && !self.snapshot_due() {
                self.frame = self.frame.wrapping_add(1);
                self.last_tick = Instant::now();
                // A new receiver time changes the render settings. Advance
                // it only with the frame, never on every UI repaint.
                if !self.timeline_open {
                    if let Some(last) = self.animate_last.replace(self.last_tick) {
                        self.animate_clock += self.last_tick.duration_since(last).as_secs_f64().min(0.1);
                    }
                }
            }
            ctx.request_repaint_after(interval);
        }

        // Hold the test snapshot's frame once due. On a slow GPU, asking
        // for another on every reply can keep two requests outstanding forever.
        if let (Some((since, from)), Some(v), false) = (self.playing, self.video, self.snapshot_due()) {
            let f = from + (since.elapsed().as_secs_f64() * v.fps) as usize;
            self.video_frame = f % v.total_frames.max(1);
            self.sync_playhead_to_frame();
            ctx.request_repaint();
        }

        let settings = self.settings((w, h));
        let crop = self.crop_enabled.then_some(self.crop);
        let want = (settings, plan, viewport, self.video_frame, crop, self.compare);
        // While playing, ask for the next frame while the last is still on
        // its way (one waiting behind the one being rendered), so the
        // render thread never sits idle waiting for the window.
        let ready = self.playing.is_none() || self.seq <= self.shown_seq + 1;
        if self.sent.as_ref() != Some(&want) && ready {
            // #41 showed two different CRTs a second apart. Keep the
            // selected pass in the snapshot before the worker can fail.
            if self.sent.as_ref().is_some_and(|prev| {
                prev.0.shader.as_ref().map(|s| &s.preset) != want.0.shader.as_ref().map(|s| &s.preset)
            }) {
                self.remember_now();
            }
            self.seq += 1;
            let _ = self.requests.send(Request::Render {
                seq: self.seq,
                settings: want.0.clone(),
                plan,
                target: viewport,
                frame: self.video_frame,
                crop,
                want_source: self.compare,
                playing: self.playing.is_some(),
            });
            self.sent = Some(want);
            self.sent_at = Instant::now();
            if self.playing.is_some() && self.audio.is_some() {
                self.audio_asked.push_back((self.seq, self.sent_at));
                while self.audio_asked.len() > 8 {
                    self.audio_asked.pop_front();
                }
            }
        }

        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        let painter = ui.painter_at(avail);
        let mut shown = target;
        if let Some(tex) = &self.texture {
            let [w, h] = tex.size();
            let frame = centered((w as u32, h as u32));
            painter.image(tex.id(), frame, uv, egui::Color32::WHITE);
            // Compare still has the complete original. Align it with the
            // exact crop delivered by the worker, including pan and DPI.
            shown = match self.texture_target {
                PreviewTarget::Viewport { picture, origin, .. } =>
                    egui::Rect::from_min_size(frame.min - dimensions(origin) / ppp, dimensions(picture) / ppp),
                _ => frame,
            };
        }
        let visible = shown.intersect(avail);
        if self.compare {
            if self.source_texture.is_none() {
                if let Some(img) = &self.source_pixels {
                    let color = egui::ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.rgba);
                    self.source_texture = Some(ctx.load_texture("original", color, egui::TextureOptions::LINEAR));
                }
            }
            // The line stays on the visible picture.
            let x = (target.left() + self.compare_x * target.width()).clamp(visible.left(), visible.right());
            if let Some(tex) = &self.source_texture {
                let right = egui::Rect::from_min_max(egui::pos2(x, visible.top()), visible.max);
                painter.with_clip_rect(right).image(tex.id(), shown, uv, egui::Color32::WHITE);
            }
        }

        // Interaction: drag the compare line, drag to pan when zoomed,
        // Alt/Ctrl-scroll or pinch to zoom, double-click to fit.
        let response = ui.interact(avail, ui.scope_id().with("preview"), egui::Sense::click_and_drag());
        // The line takes a press anywhere within COMPARE_GRAB of it, or on
        // its grip; judged where the press began (a drag only starts once
        // the pointer has moved, by which time it may have left the line).
        let line_x = (target.left() + self.compare_x * target.width()).clamp(visible.left(), visible.right());
        let grip = egui::Rect::from_center_size(egui::pos2(line_x, visible.center().y), egui::vec2(COMPARE_GRIP.x + 8.0, COMPARE_GRIP.y + 8.0));
        let on_line = |p: egui::Pos2| (p.x - line_x).abs() <= COMPARE_GRAB && p.y >= visible.top() - COMPARE_GRAB && p.y <= visible.bottom() + COMPARE_GRAB || grip.contains(p);
        let hovering_line = self.compare && response.hover_pos().is_some_and(on_line);
        if self.compare {
            let x = line_x;
            let lit = hovering_line || self.dragging_compare;
            let shadow = egui::Color32::from_black_alpha(110);
            painter.line_segment([egui::pos2(x, visible.top()), egui::pos2(x, visible.bottom())], egui::Stroke::new(3.0, shadow));
            painter.line_segment([egui::pos2(x, visible.top()), egui::pos2(x, visible.bottom())], egui::Stroke::new(if lit { 2.0 } else { 1.0 }, egui::Color32::WHITE));
            // The grip: a pill with arrows, on the line at mid-height.
            let pill = egui::Rect::from_center_size(egui::pos2(x, visible.center().y), COMPARE_GRIP);
            let fill = if lit { egui::Color32::WHITE } else { egui::Color32::from_gray(235) };
            painter.rect_filled(pill.expand(1.0), COMPARE_GRIP.x / 2.0 + 1.0, shadow);
            painter.rect_filled(pill, COMPARE_GRIP.x / 2.0, fill);
            let ink = egui::Color32::from_gray(40);
            let c = pill.center();
            for dir in [-1.0f32, 1.0] {
                let tip = egui::pos2(c.x + dir * 6.0, c.y);
                let back = c.x + dir * 2.0;
                painter.add(egui::Shape::convex_polygon(vec![tip, egui::pos2(back, c.y - 4.0), egui::pos2(back, c.y + 4.0)], ink, egui::Stroke::NONE));
            }
        }
        if self.compare && (hovering_line || self.dragging_compare) {
            ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }

        if response.drag_started() {
            let origin = ctx.input(|i| i.pointer.press_origin()).or(response.interact_pointer_pos());
            if let Some(p) = origin {
                self.dragging_compare = self.compare && on_line(p);
                self.crop_drag = Some((self.crop, p));
            }
        }
        if response.dragged() {
            if self.dragging_compare {
                if let Some(p) = response.interact_pointer_pos() {
                    // A few points inside the visible picture's edges, so
                    // it can always be grabbed again.
                    let w = target.width().max(1.0);
                    let lo = (visible.left() - target.left() + 3.0) / w;
                    let hi = (visible.right() - target.left() - 3.0) / w;
                    self.compare_x = ((p.x - target.left()) / w).clamp(lo.min(hi), hi.max(lo));
                }
            } else if self.crop_enabled && !zoomed {
                // Drag the picture to move the crop: the picture follows the hand.
                if let (Some((ow, oh)), Some((start, from)), Some(p)) = (self.original_size, self.crop_drag, response.interact_pointer_pos()) {
                    let (x, y, cw, _) = start.rect(ow, oh);
                    // Source pixels per point on screen.
                    let k = cw as f32 / target.width();
                    let d = p - from;
                    self.crop = start.placed(x as f64 - (d.x * k) as f64, y as f64 - (d.y * k) as f64, cw as f64, ow, oh);
                }
            } else if zoomed {
                let d = response.drag_delta();
                self.pan += (d * ppp) / dimensions(picture);
            }
        }
        if response.drag_stopped() {
            self.dragging_compare = false;
            self.crop_drag = None;
        }
        if response.double_clicked() {
            self.set_zoom(1.0);
        }
        if response.hovered() {
            let (scroll, pinch, modifier) = ctx.input(|i| (i.smooth_scroll_delta().y, i.zoom_delta(), i.modifiers.alt || i.modifiers.command));
            if pinch != 1.0 {
                self.set_zoom(self.zoom * pinch);
            } else if modifier && scroll != 0.0 {
                self.set_zoom(self.zoom * (1.0 + scroll * 0.005));
            }
        }
        if let Some(e) = &self.error {
            painter.text(avail.left_top() + egui::vec2(8.0, 8.0), egui::Align2::LEFT_TOP, e, egui::FontId::proportional(14.0), egui::Color32::LIGHT_RED);
        }
    }
}

/// Only ask the GPU for pixels that will be displayed. The sampling
/// origin is relative to the whole picture, including any clipped rows.
fn preview_target(base: (u32, u32), picture: (u32, u32), view: egui::Vec2, pan: &mut egui::Vec2) -> PreviewTarget {
    if picture == base {
        *pan = egui::Vec2::ZERO;
        return PreviewTarget::Fit;
    }
    fn axis(n: u32, extent: f32, pan: &mut f32) -> (u32, u32) {
        let visible = n.min(extent as u32).min(8192);
        let limit = preview::pan_limit(1.0, visible as f32, n as f32);
        *pan = pan.clamp(-limit, limit);
        let center = (n - visible) as f32 * 0.5;
        let start = (center - *pan * n as f32).round() as u32;
        (start.min(n - visible), visible)
    }
    let (x, w) = axis(picture.0, view.x, &mut pan.x);
    let (y, h) = axis(picture.1, view.y, &mut pan.y);
    PreviewTarget::Viewport { picture, origin: (x, y), size: (w, h) }
}

#[test]
fn ultimate_crt_restores_the_saved_preview_and_signal_path() {
    let mut app = App::headless();
    app.integer_scale = false;
    let look = Look::parse(include_str!("../../../presets/Ultimate CRT.json")).unwrap();
    app.apply_look(look, None);
    assert!(app.integer_scale && app.compare && !app.animate);
    assert!(app.crt && app.ntsc && app.glitch_enabled);
    assert_eq!(CRT_SHADERS[app.shader].0, "royale");
    assert_eq!(app.glitch_values.get("rf"), 1.0);
    assert!(!app.glitch_values.vcr());
    app.compare = false;
    let saved = Look::parse(&app.look_json()).unwrap();
    assert_eq!(saved.raw["view"]["compare"], false);
    assert_eq!(saved.raw["view"]["integerScale"], true);
}

#[test]
fn zoom_crops_on_device_pixels_and_stops_at_the_picture_edges() {
    let plan = preview::plan((384, 384), (1492, 1492), true);
    let fit = (plan.display_width, plan.display_height);
    let view = egui::vec2(1884.0, 1492.0);
    let (picture, _) = plan.zoomed(true, 2.4537266);
    let mut pan = egui::Vec2::ZERO;
    assert_eq!(preview_target(fit, picture, view, &mut pan), PreviewTarget::Viewport {
        picture: (1920, 1920), origin: (18, 214), size: (1884, 1492),
    });
    pan = egui::vec2(1.0, -1.0);
    assert_eq!(preview_target(fit, picture, view, &mut pan), PreviewTarget::Viewport {
        picture, origin: (0, 428), size: (1884, 1492),
    });
    assert_eq!(preview_target(fit, fit, view, &mut pan), PreviewTarget::Fit);
    assert_eq!(pan, egui::Vec2::ZERO);
}

/// egui-wgpu replaces the GPU texture on every full set(), even when the
/// dimensions didn't change. An update at the origin reuses that allocation.
fn update_picture(ctx: &egui::Context, slot: &mut Option<egui::TextureHandle>, name: &str, image: egui::ColorImage, options: egui::TextureOptions) {
    match slot {
        Some(t) if t.size() == image.size => t.set_partial([0, 0], image, options),
        Some(t) => t.set(image, options),
        None => *slot = Some(ctx.load_texture(name, image, options)),
    }
}

#[test]
fn live_noise_repaints_do_not_rerender_the_same_still_frame() {
    let ctx = egui::Context::default();
    let (requests, rx) = channel();
    let mut app = App::base(requests, channel().1, &ctx, true);
    app.source = Some(("test".into(), 640, 480));
    app.original_size = Some((640, 480));
    app.digital_enabled = true;
    let mut frame = eframe::Frame::_new_kittest();
    let mut paint = |app: &mut App| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 780.0))),
            ..Default::default()
        };
        ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame)).textures_delta.clear();
        rx.try_iter().filter(|r| matches!(r, Request::Render { .. })).count()
    };
    for integer in [true, false] {
        app.integer_scale = integer;
        app.last_tick = Instant::now() - Duration::from_secs(1);
        assert!(paint(&mut app) > 0);
        app.shown_seq = app.seq;
        app.last_tick = Instant::now() + Duration::from_secs(10);
        for _ in 0..5 {
            assert_eq!(paint(&mut app), 0);
        }
        app.compare = !app.compare;
        assert_eq!(paint(&mut app), 1, "an actual change still renders immediately");
        app.shown_seq = app.seq;
    }
}

#[test]
fn playback_updates_in_place_and_resizes_only_when_needed() {
    let ctx = egui::Context::default();
    let mut slot = None;
    for (width, pos) in [(40, None), (40, Some([0, 0])), (64, None), (64, Some([0, 0]))] {
        let image = egui::ColorImage::filled([width, 32], egui::Color32::BLACK);
        update_picture(&ctx, &mut slot, "preview", image, egui::TextureOptions::NEAREST);
        let id = slot.as_ref().unwrap().id();
        let mut delta = ctx.tex_manager().write().take_delta();
        assert_eq!(delta.set[&id][0].pos, pos);
        delta.clear();
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // NTSCRT_TEST_PANIC=main: the window's own thread failing, once a
        // picture is up (for checking the message and the log).
        // The window is drawing and the engine is made (it has said which
        // adapter it is on): this start has worked. A watched one says so,
        // and a start that had to fall back says what it fell back to.
        if startup::starting() && self.adapter != "starting…" {
            if let Some(notice) = startup::up(self.no_device.is_none()) {
                self.notice = Some(notice);
            }
        }
        // NTSCRT_CLEAR_AFTER=<seconds>: Clear, that long after launch (for
        // measuring what closing a clip gives back).
        if self.source.is_some() && std::env::var("NTSCRT_CLEAR_AFTER").ok().and_then(|v| v.parse::<f64>().ok()).is_some_and(|s| self.launched.elapsed().as_secs_f64() >= s) {
            self.clear_source();
        }
        if self.shown_seq != 0 && std::env::var("NTSCRT_TEST_PANIC").is_ok_and(|v| v == "main") {
            panic!("NTSCRT_TEST_PANIC: the window's thread failing on purpose");
        }
        // NTSCRT_TEST_PANIC=window-lost: the window's graphics device lost
        // once a picture is up, as a driver crash loses it — egui's next
        // frame then fails as it did in the field (recover.rs).
        // "window-lost-once": not in a run that is itself a restart.
        if self.shown_seq != 0 && !self.test_lost {
            let hook = std::env::var("NTSCRT_TEST_PANIC").unwrap_or_default();
            if hook == "window-lost"
                || hook == "window-lost-once" && std::env::var_os("NTSCRT_RECOVERY").is_none()
                || hook == "window-lost-until-switch" && recover::failed_backends().is_empty()
            {
                self.test_lost = true;
                // (Nothing is done for the snapshot here: what a restart
                // opens must be what the app itself kept. This hook used to
                // bring it up to date first, which hid that a device lost
                // within two seconds of opening a file lost the file too.)
                if let Some(state) = _frame.wgpu_render_state() {
                    state.device.destroy();
                }
            }
        }
        // Deliver a loss before egui starts allocating staging buffers.
        if let Some(state) = _frame.wgpu_render_state() {
            let _ = state.device.poll(eframe::wgpu::PollType::Poll);
        }
        // Some drivers stop presenting after the device-lost callback
        // without ever triggering egui's staging-buffer panic.
        if recover::window_lost().is_some() {
            if !startup::starting() && !recover::relaunch() {
                crash::alert(&format!("The window's graphics device was lost. Try another setting in Help > Graphics…\n\nDetails in {}", crash::log_path().display()));
            }
            std::process::exit(1);
        }
        self.remember();
        if let Some(p) = &mut self.profile {
            p.painted();
        }
        // Playback stopped, started, or started again somewhere else (Play,
        // a scrub, Screen Loop opening) since the last pass: the sound is
        // quiet until the next frame of the clip goes on screen.
        if self.playing != self.audio_playing {
            self.audio_playing = self.playing;
            self.audio_asked.clear();
            if let Some(a) = &mut self.audio {
                a.restart();
            }
        }
        let events: Vec<Event> = self.events.try_iter().collect();
        for e in events {
            let (seq, target, result, millis) = match e {
                Event::Adapter(a) => {
                    self.adapter = a;
                    crash::graphics_checkpoint("preview device ready");
                    continue;
                }
                Event::NoDevice(found) => {
                    self.adapter = "none that can run the effects".into();
                    self.no_device = Some(found);
                    continue;
                }
                Event::Failed { message, fatal: true } => {
                    // It has failed over and over: no preview, and say why.
                    self.error = Some(format!("The preview has stopped: {message}\nPlease send {} with a bug report.", crash::log_path().display()));
                    self.status = "The preview has stopped".into();
                    continue;
                }
                Event::Failed { message, fatal: false } => {
                    // The render thread has started again with a new engine,
                    // which has no picture yet: send it, and ask again.
                    self.status = format!("The preview restarted after an error: {message}");
                    if let Some(img) = &self.still {
                        let _ = self.requests.send(Request::Still((**img).clone()));
                    } else if let (Some(_), Some(path)) = (&self.source, &self.source_path) {
                        // (Opened again, it would start at its first frame.)
                        self.resume_frame = self.video.is_some().then_some(self.video_frame);
                        let _ = self.requests.send(Request::Video(path.clone()));
                    }
                    self.sent = None;
                    // What was asked of the old engine won't be answered
                    // (playback waits for answers before asking again).
                    self.shown_seq = self.seq;
                    continue;
                }
                Event::Cached(n) => {
                    self.cached_frames = n;
                    continue;
                }
                Event::Opened(Ok((info, frames))) => {
                    self.preview_frames = frames;
                    crash::note("picture", format!("a video, {} × {}, {} frames at {:.2} fps", info.width, info.height, info.total_frames, info.fps));
                    crash::graphics_checkpoint("video opened");
                    self.video = Some(info);
                    self.original_size = Some((info.width, info.height));
                    if let Some(src) = &mut self.source {
                        (src.1, src.2) = (info.width, info.height);
                    }
                    // A new clip starts at its first frame; one opened again
                    // by the render thread starting over stays where it was.
                    let resumed = self.resume_frame.take().filter(|f| *f < info.total_frames.max(1));
                    // (NTSCRT_VIDEO_FRAME=n: a clip opens at that frame, for checks.)
                    let hook = std::env::var("NTSCRT_VIDEO_FRAME").ok().and_then(|v| v.parse::<usize>().ok()).filter(|f| *f < info.total_frames.max(1));
                    self.video_frame = resumed.or(hook).unwrap_or(0);
                    if resumed.or(hook).is_some() {
                        self.sync_playhead_to_frame();
                    }
                    // Its sound, if it has any (opened and decoded on a
                    // thread of its own; nothing waits for it here).
                    self.audio = self.source_path.as_deref().and_then(ntscrt_media::VideoAudio::open);
                    if let (Some(wait), None) = (self.autoplay, resumed) {
                        self.autoplay_at = Some(Instant::now() + Duration::from_secs_f64(wait));
                    }
                    continue;
                }
                Event::Opened(Err(e)) => {
                    // MP4 and MOV (H.264, HEVC) are what Windows decodes on
                    // its own; the other kinds depend on what is installed.
                    let ext = self.source_path.as_deref().and_then(Path::extension).map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                    let hint = if matches!(ext.as_str(), "mp4" | "mov" | "m4v") { "" } else { " Windows may not have a decoder for this kind of video: try converting it to MP4 (H.264)." };
                    self.error = Some(format!("Couldn't open the video: {e}.{hint}"));
                    self.source = None;
                    continue;
                }
                Event::Rendered { seq, target, result, millis, source, frame } => {
                    // The Digital video stage needs every frame in order,
                    // so a codec slower than real time can't catch up by
                    // skipping: the clock waits for it, and playback slows
                    // down with every frame shown (the Mac's
                    // consumePipelinedFrame). Left running, the clock got
                    // 90 frames ahead and the producer jumped, re-running
                    // the codec from a keyframe each time.
                    if let (Some(shown), Some(_), Some(v), true) = (frame, self.playing, self.video, self.digital_enabled) {
                        let total = v.total_frames.max(1);
                        let late = (self.video_frame + total - shown % total) % total;
                        if late > PLAYBACK_LAG && late <= total / 2 {
                            self.playing = Some((Instant::now(), (shown + 2) % total));
                            // The same playback, held back: the sound hears
                            // of it from the frames (a picture that keeps
                            // slipping goes silent), not as a new start.
                            self.audio_playing = self.playing;
                        }
                    }
                    // The frame going on screen now: the sound follows it.
                    if let (Some(shown), Some(_), Some(v)) = (frame, self.playing, self.video) {
                        self.follow_with_sound(v.seconds(shown % v.total_frames.max(1)), seq);
                    }
                    if let Some(src) = source {
                        // While a clip plays this is every frame: refill the
                        // texture rather than make a new one, and a clip's
                        // frames are opaque, so they need no premultiplying.
                        let size = [src.width as usize, src.height as usize];
                        let color = if self.video.is_some() {
                            egui::ColorImage::from_rgba_premultiplied(size, &src.rgba)
                        } else {
                            egui::ColorImage::from_rgba_unmultiplied(size, &src.rgba)
                        };
                        update_picture(&ctx, &mut self.source_texture, "original", color, egui::TextureOptions::LINEAR);
                        self.source_pixels = Some(src);
                    }
                    (seq, target, result, millis)
                }
            };
            let r = Rendered { seq, target, result, millis };
            match r.result {
                Ok(img) => {
                    let upload = Instant::now();
                    let color = egui::ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.rgba);
                    update_picture(&ctx, &mut self.texture, "preview", color, egui::TextureOptions::NEAREST);
                    if let Some(p) = &mut self.profile {
                        p.shown(r.millis as f64, upload.elapsed().as_secs_f64() * 1000.0, self.sent_at.elapsed().as_secs_f64() * 1000.0);
                    }
                    self.texture_target = r.target;
                    self.graphics.preview_worked();
                    self.shown_seq = r.seq;
                    self.status = format!("{} × {}, rendered in {} ms", img.width, img.height, r.millis);
                    self.error = None;
                }
                Err(e) => {
                    self.error = Some(e);
                    // Answered all the same: playback asks for the next.
                    self.shown_seq = r.seq;
                }
            }
        }
        // The picture's size follows the crop.
        if let Some((w, h)) = self.picture_size() {
            if let Some(src) = &mut self.source {
                (src.1, src.2) = (w, h);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Space)) && !ctx.egui_wants_keyboard_input() {
            if self.timeline_open {
                self.toggle_timeline_play();
            } else if self.video.is_some() {
                self.toggle_play();
            }
        }
        self.advance_timeline(&ctx);
        if let Some(at) = self.autoplay_at {
            if Instant::now() >= at {
                self.autoplay_at = None;
                self.playing = Some((Instant::now(), self.video_frame));
            } else {
                ctx.request_repaint_after(at - Instant::now());
            }
        }
        if !self.animate || self.video.is_some() || self.timeline_open || self.snapshot_due() {
            self.animate_last = None;
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).find(|p| !p.as_os_str().is_empty()));
        if let Some(p) = dropped {
            self.open(&p);
        }

        if let Some((_, rx)) = &self.export_job {
            // (Disconnected: the export's thread panicked — in the graphics
            // driver's hands, as a rule. It used to say "Exporting…" forever.)
            let done = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err(format!("{} (details in {})", crash::take_last().unwrap_or_else(|| "it stopped unexpectedly".into()), crash::log_path().display())))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            };
            if let Some(r) = done {
                self.export_status = match r {
                    Ok(m) => m,
                    Err(e) => format!("Export failed: {e}"),
                };
                self.export_job = None;
                if let Some(p) = self.auto_export.take() {
                    let _ = std::fs::write(p.with_extension("log"), &self.export_status);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if let Some(p) = self.auto_export.clone() {
            if self.export_job.is_none() && self.shown_seq != 0 && self.shown_seq == self.seq {
                self.start_export(Some(p));
            }
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.export_window(&ctx);
        self.updates.show(&ctx);
        self.connect.show(&ctx);
        self.about.show(&ctx);
        // Help > Graphics…: "Restart now" starts the app again as it is
        // (the picture, the look) and closes this one.
        // NTSCRT_GRAPHICS_TEST=<dx12|vulkan|gl|auto>: choose that and restart,
        // once a picture is up (not in the run that restart starts).
        let mut restart = self.graphics.show(&ctx, &self.adapter, self.export_job.is_some().then_some("once the export has finished"));
        if self.shown_seq != 0 && !self.graphics_tested && std::env::var_os("NTSCRT_RESTART").is_none() {
            self.graphics_tested = true;
            if let Ok(to) = std::env::var("NTSCRT_GRAPHICS_CHOOSE") {
                self.graphics.choose(recover::parse_preference(&to));
            }
            if let Ok(to) = std::env::var("NTSCRT_GRAPHICS_TEST") {
                self.graphics.choose(recover::parse_preference(&to));
                restart = true;
            }
        }
        if restart {
            self.remembered_at = Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or(self.remembered_at);
            self.remember();
            if recover::restart_now() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.error = Some("NTSCRT couldn't start itself again: close it and open it again to use the new graphics setting.".into());
            }
        }
        if self.auto_screen_loop && self.original_size.is_some() && self.shown_seq != 0 {
            self.auto_screen_loop = false;
            // For the UI snapshot: the window inside the main one, where the
            // screenshot sees it.
            if self.snapshot.is_some() {
                ctx.set_embed_viewports(true);
            }
            if let Some(p) = std::env::var_os("NTSCRT_SCREEN_LOOP_PRESET") {
                self.load_screen_loop_preset(Path::new(&p));
            }
            self.open_screen_loop();
        }
        self.screen_loop_window(&ctx);
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.horizontal(|ui| {
                self.preset_menu(ui);
                if ui.button("Export…").clicked() {
                    self.export_open = true;
                }
                let can = self.original_size.is_some() && !self.screen_loop.rendering();
                if ui
                    .add_enabled(can, egui::Button::new("Screen Loop"))
                    .on_hover_text("Screen Loop: point a camcorder at the TV that's showing its own picture — video feedback, a tunnel of copies with your look on every pass")
                    .clicked()
                {
                    self.open_screen_loop();
                }
                if ui.toggle_value(&mut self.timeline_open, "Animate").on_hover_text("Keyframe the whole look and export it as video.").changed() && self.timeline_open {
                    self.scrub(self.playhead);
                }
                if let Some(name) = &self.look_name {
                    ui.label(name);
                }
                if !self.look_notes.is_empty() {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 150, 40),
                        format!("Not in the Windows version yet: {}", self.look_notes.join(", ")),
                    );
                }
                if let Some(notice) = &self.notice {
                    ui.colored_label(egui::Color32::from_rgb(230, 150, 40), notice).on_hover_text(format!("The details are in {}", crash::log_path().display()));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.menu_button("Help", |ui| {
                        if ui.button("About NTSCRT").clicked() {
                            self.about.open();
                            ui.close();
                        }
                        if ui.button("Connect to Claude…").on_hover_text("Let Claude Desktop or Claude Code use NTSCRT (its MCP server).").clicked() {
                            self.connect.open();
                            ui.close();
                        }
                        if self.graphics.has_a_choice() && ui.button("Graphics…").on_hover_text("DirectX 12, Vulkan or OpenGL: for a black preview, or an app that closes or restarts by itself.").clicked() {
                            self.graphics.open();
                            ui.close();
                        }
                        ui.separator();
                        self.updates.menu(ui);
                    });
                });
            });
        });
        // Editing while parked on a keyframe updates it: compare the values
        // before and after the panels are drawn.
        let before = (self.shader_values.get(&self.shader).cloned(), self.ntsc_values.clone(), self.glitch_values.clone(), self.digital_values.clone());
        // (With no graphics adapter that can run the effects the controls
        // have nothing to act on: issue #21's reporter went on trying them.)
        let dead = self.no_device.is_some();
        egui::Panel::left("sidebar").resizable(false).exact_size(SIDEBAR_WIDTH).show(ui, |ui| ui.add_enabled_ui(!dead, |ui| self.sidebar(ui)));
        if (self.shader_values.get(&self.shader).cloned(), self.ntsc_values.clone(), self.glitch_values.clone(), self.digital_values.clone()) != before {
            let playing = self.timeline_playing.is_some() || self.playing.is_some();
            if self.glitch_values != before.2 && self.timeline_open && !self.keys.is_empty() && (self.parked_key().is_none() || playing) {
                self.glitch_off_key_edit = Some(self.glitch_values.clone());
            }
            self.auto_key();
        }
        if self.timeline_open {
            egui::Panel::bottom("timeline").show(ui, |ui| {
                ui.add_space(4.0);
                self.timeline_bar(ui);
                ui.add_space(4.0);
            });
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::from_rgb(13, 13, 15)))
            .show(ui, |ui| self.preview(ui));

        // NTSCRT_UI_SNAPSHOT: screenshot once the latest request is on screen
        // (while playing, there's always one more on its way).
        if let Some(path) = self.snapshot.clone() {
            let waited = self.snapshot_after.is_none_or(|(t, s)| t.elapsed().as_secs_f64() >= s);
            if !waited {
                ctx.request_repaint();
            }
            let caught_up = self.shown_seq == self.seq || self.playing.is_some() && self.seq <= self.shown_seq + 1;
            // (With no graphics device there is no picture to wait for:
            // the snapshot is of what the window says about it.)
            if waited && !self.snapshot_requested && (self.shown_seq != 0 && caught_up || self.no_device.is_some()) {
                self.snapshot_requested = true;
                let close = ctx.clone();
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |image| {
                    let [w, h] = image.size;
                    let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
                    if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, rgba) {
                        let _ = buf.save(&path);
                    }
                    close.send_viewport_cmd(egui::ViewportCommand::Close);
                    close.request_repaint();
                })));
            } else if self.error.is_some() && self.source.is_some() {
                eprintln!("error: {}", self.error.as_deref().unwrap_or_default());
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

fn main() -> eframe::Result {
    // `ntscrt render|describe|looks|mcp|help`: the command line, without a
    // window (cli/). Anything else opens the app.
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    // The one graphics system this run is held to, if it is: graphics.txt
    // beside the crash log (Help > Graphics…; or written by the app after a
    // start that failed or a device loss), or the word of the
    // watcher that started this process (startup.rs).
    let mode = startup::mode();
    ntscrt_engine::only_backend(mode.and_then(ntscrt_engine::backend_named));
    ntscrt_engine::only_software(mode == Some("software"));
    ntscrt_media::only_software(mode == Some("software"));
    // The pinned wgpu-hal normally creates probe devices during enumeration,
    // before an adapter selector runs. In safe mode it must enumerate WARP
    // directly; set this before starting any rendering threads.
    if mode == Some("software") {
        std::env::set_var("NTSCRT_WARP_ONLY", "1");
    } else {
        std::env::remove_var("NTSCRT_WARP_ONLY");
    }
    if let Some(command) = args.first().filter(|c| cli::COMMANDS.contains(&c.as_str())) {
        cli::start(command, &args[1..]);
    }
    // From here on a failure leaves a log, and says so (crash.rs): first
    // thing, so nothing the app does on its way to a window can fail
    // unseen (remember_location below ran before it in 0.30.1).
    crash::note("os", os_version());
    if let Some(m) = mode {
        crash::note("held to", m);
    }
    if let Some(bytes) = frame_cache::physical_memory() {
        crash::note("memory", format!("{} MB", bytes >> 20));
    }
    crash::install();
    // NTSCRT_CONNECT_SELFTEST=<png> NTSCRT_CLAUDE_HOME=<scratch folder>: the
    // Connect to Claude checks, then a snapshot of its window.
    let selftest_failures = std::env::var_os("NTSCRT_CONNECT_SELFTEST").map(|_| claude::self_test());
    if let (Some(failures), Some("-")) = (selftest_failures, std::env::var("NTSCRT_CONNECT_SELFTEST").ok().as_deref()) {
        std::process::exit(if failures == 0 { 0 } else { 1 });
    }
    // `ntscrt --check-update`: the update check without the window, its
    // answer on stdout (for CI; redirect it, as release builds have no console).
    if std::env::args().nth(1).as_deref() == Some("--check-update") {
        let current = update::current_version();
        println!("version {current}: {:?}", update::check(&current));
        return Ok(());
    }
    // From here this process is the app's window — unless it is the one
    // the user opened, which only starts the app and watches it get up
    // (startup.rs: a graphics driver that ends the process on the way).
    if let Some(code) = startup::watch() {
        std::process::exit(code);
    }
    startup::begin();
    if selftest_failures.is_none() {
        claude::remember_location();
    }
    let mut viewport = egui::ViewportBuilder::default().with_title(format!("NTSCRT {} (Windows preview)", update::current_version())).with_inner_size([1200.0, 780.0]);
    // The window's icon (title bar, taskbar); the .exe's own is ntscrt.ico.
    if let Ok(icon) = image::load_from_memory(include_bytes!("../icon-256.png")) {
        let icon = icon.to_rgba8();
        let (width, height) = icon.dimensions();
        viewport = viewport.with_icon(std::sync::Arc::new(egui::IconData { rgba: icon.into_raw(), width, height }));
    }
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    // A stall may never reach a panic handler. Keep a bounded record of
    // acquisition timeouts, leaving egui's surface recovery policy intact.
    let on_status = options.wgpu_options.on_surface_status.clone();
    let timeouts = std::sync::atomic::AtomicUsize::new(0);
    options.wgpu_options.on_surface_status = Arc::new(move |status| {
        if matches!(status, eframe::wgpu::CurrentSurfaceTexture::Timeout) {
            let count = timeouts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if count.is_power_of_two() {
                crash::graphics_checkpoint(&format!("window surface acquisition timed out ({count} this run)"));
            }
        }
        on_status(status)
    });
    // Explicit choices load only that backend. In Automatic the window
    // and engine both prefer DirectX 12 on Intel UHD (issue #41).
    if mode == Some("software") || std::env::var_os("WGPU_BACKEND").is_none() {
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
            if mode == Some("software") {
                setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
                setup.native_adapter_selector = Some(Arc::new(recover::software_window_adapter));
            } else if let Some(mode) = mode {
                setup.instance_descriptor.backends = match mode {
                    "dx12" => eframe::wgpu::Backends::DX12,
                    "vulkan" => eframe::wgpu::Backends::VULKAN,
                    _ => eframe::wgpu::Backends::GL,
                };
            } else if cfg!(windows) {
                let power = setup.power_preference;
                setup.native_adapter_selector = Some(Arc::new(move |adapters, surface| recover::window_adapter(adapters, surface, power)));
            }
        }
    }
    startup::test_abort("window");
    let result = eframe::run_native("NTSCRT", options, Box::new(|cc| Ok(Box::new(App::new(cc)))));
    if let Err(e) = &result {
        // Watched, and not up yet: the watcher starts it another way.
        if startup::starting() {
            crash::log(&format!("the window couldn't start: {e}"));
            std::process::exit(2);
        }
        crash::startup_failed(&e.to_string());
    }
    if let Some(failures) = selftest_failures {
        std::process::exit(if failures == 0 && result.is_ok() { 0 } else { 1 });
    }
    result
}

/// Which Windows this is, for the crash log: its build number from the
/// registry (22000 and up is Windows 11; `GetVersionEx` answers 8 to a
/// program without a manifest).
fn os_version() -> String {
    #[cfg(windows)]
    {
        use windows::core::w;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
        let read = |name: windows::core::PCWSTR| -> Option<String> {
            let mut buffer = [0u16; 128];
            let mut bytes = (buffer.len() * 2) as u32;
            let ok = unsafe {
                RegGetValueW(HKEY_LOCAL_MACHINE, w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"), name, RRF_RT_REG_SZ, None, Some(buffer.as_mut_ptr() as _), Some(&mut bytes))
            };
            ok.is_ok().then(|| String::from_utf16_lossy(&buffer[..(bytes as usize / 2).min(buffer.len())]).trim_end_matches('\0').to_string())
        };
        if let Some(build) = read(w!("CurrentBuildNumber")) {
            let name = if build.parse::<u32>().is_ok_and(|b| b >= 22000) { "Windows 11" } else { "Windows 10 or older" };
            return format!("{name}, build {build} {}", read(w!("DisplayVersion")).unwrap_or_default()).trim().to_string();
        }
    }
    std::env::consts::OS.to_string()
}

/// Show a file in Explorer (Finder on the Mac).
fn reveal(path: &Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = path;
}

/// Preview frames per second and their average costs, on stderr.
struct Profile {
    since: Instant,
    shown: u32,
    render: f64,
    upload: f64,
    latency: f64,
    paints: u32,
}

impl Profile {
    fn new() -> Self {
        Self { since: Instant::now(), shown: 0, render: 0.0, upload: 0.0, latency: 0.0, paints: 0 }
    }
    fn shown(&mut self, render: f64, upload: f64, latency: f64) {
        self.shown += 1;
        self.render += render;
        self.upload += upload;
        self.latency += latency;
    }
    fn painted(&mut self) {
        self.paints += 1;
        let t = self.since.elapsed().as_secs_f64();
        if t >= 1.0 {
            let n = self.shown.max(1) as f64;
            eprintln!(
                "profile ui: {:.1} frames/s shown, {:.0} paints/s; per frame: render {:.1} ms, upload {:.1} ms, request→shown {:.1} ms",
                self.shown as f64 / t,
                self.paints as f64 / t,
                self.render / n,
                self.upload / n,
                self.latency / n
            );
            *self = Self::new();
        }
    }
}

/// What is opened as a video (by Windows' Media Foundation; anything else
/// goes to the picture decoders). MP4 and MOV are the ones every PC plays;
/// the rest open where Windows has a decoder for them, and say so where it
/// hasn't.
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "avi", "wmv", "mkv", "webm", "mpg", "mpeg", "ts", "mts", "m2ts", "3gp", "asf"];

/// The original EP recording with the November look's tape and deck
/// (version 2 values, upgraded as on the Mac in AppState.startingVcr).
fn starting_vcr() -> ntscrt_engine::glitch::GlitchSettings {
    use ntscrt_engine::glitch::GlitchSettings;
    let saved: std::collections::BTreeMap<String, f64> = [
        (ntscrt_engine::glitch::VCR_ID, 1.0),
        ("tape_speed", 2.0),
        ("tape_generation", 0.0),
        ("tape_wear", 0.1523092064065363),
        ("tape_dropouts", 0.39689082029664796),
        ("tape_scratches", 0.5487225506756757),
        ("tape_creases", 0.2496018770036929),
        ("tape_edge_damage", 0.062112894144144136),
        ("tape_mold", 0.14560458896396397),
        ("head_wear", 0.07301008968609865),
        ("head_switch", 6.000563063063063),
        ("back_tension", 0.7709740990990992),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let mut g = GlitchSettings::default();
    g.values.extend(GlitchSettings::upgraded(&saved, 2));
    g
}

#[test]
fn startup_plays_the_original_ep_recording() {
    let tape = starting_vcr();
    assert!(tape.vcr());
    assert_eq!(tape.get("tape_speed"), 2.0);
    assert_eq!(tape.get("tape_generation"), 0.0);
}
