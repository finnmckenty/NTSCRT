//! NTSCRT's still-image pipeline for Windows, in the Mac app's order:
//! source → NTSC (ntsc-rs, CPU, full resolution) → downscale (WGSL ports of
//! the Mac's Metal kernels) → CRT shader (librashader on wgpu) → pixels.
//!
//! The engine and the window use the same wgpu version, with independent
//! devices and recovery. Frames come back as RGBA8.

pub mod crop;
pub mod export;
pub mod glitch;
pub mod howl;
mod look;
mod ntsc_ui;
pub mod preview;
pub mod timeline;
pub use look::{write_look, Look, LookState, TimelineState};
pub use ntsc_ui::{legacy_option, ntsc_default_values, ntsc_settings, ntsc_values_json, NtscKind, NtscSetting, HIDDEN_FROM_PANEL};
pub use ntscrt_codec as codec;
pub use howl::feedback::HowlRender;
pub use howl::HowlSettings;
pub use serde_json;
pub use wgpu::{AdapterInfo, Backend};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use librashader::presets::{get_parameter_meta, ShaderFeatures, ShaderPreset};
use librashader::runtime::wgpu::{FilterChain, FilterChainOptions, WgpuOutputView};
use librashader::runtime::{FilterChainParameters, Size, Viewport};
use ntsc_rs::settings::standard::NtscEffectFullSettings;
use ntsc_rs::settings::SettingsList;
use ntsc_rs::yiq_fielding::{BlitInfo, DeinterlaceMode, Rgbx, YiqView};
use ntsc_rs::NtscEffect;
use preview::PreviewTarget;

/// RGBA8 pixels, rows packed.
#[derive(Clone, PartialEq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        assert_eq!(rgba.len(), (width * height * 4) as usize, "RGBA8 size");
        Self { width, height, rgba }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum NtscSettings {
    /// ntsc-rs's own defaults.
    Default,
    /// An ntsc-rs settings JSON (the same format the Mac app and ntsc-rs use).
    Json(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownscaleMethod {
    /// "Chunky": one source pixel per block.
    Nearest,
    /// "Stabilized nearest": a narrow Gaussian (sigma 0.35 output pixels).
    NearestAA,
    Bilinear,
    /// Mitchell-Netravali.
    Bicubic,
    /// Lanczos-3.
    Lanczos,
    /// "Smooth": the average of the whole block.
    Area,
}

impl DownscaleMethod {
    pub const ALL: [DownscaleMethod; 6] = [Self::Nearest, Self::NearestAA, Self::Bilinear, Self::Bicubic, Self::Lanczos, Self::Area];

    /// The name looks store (the Mac's `DownscaleMethod.rawValue`).
    pub fn raw(self) -> &'static str {
        match self {
            Self::Nearest => "nearest",
            Self::NearestAA => "nearest+",
            Self::Bilinear => "bilinear",
            Self::Bicubic => "bicubic",
            Self::Lanczos => "lanczos",
            Self::Area => "area",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.raw() == raw)
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Nearest => "Nearest",
            Self::NearestAA => "Nearest+",
            Self::Bilinear => "Bilinear",
            Self::Bicubic => "Bicubic",
            Self::Lanczos => "Lanczos",
            Self::Area => "Area",
        }
    }

    /// The separable filter's index in downscale.wgsl, if it is one.
    fn separable(self) -> Option<u32> {
        match self {
            Self::NearestAA => Some(0),
            Self::Bilinear => Some(1),
            Self::Bicubic => Some(2),
            Self::Lanczos => Some(3),
            Self::Nearest | Self::Area => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownscaleSpec {
    pub width: u32,
    /// Lines: the picture's height, or half of it with One field on.
    pub height: u32,
    pub method: DownscaleMethod,
    /// Picture rows each line stands for (2 for One field, else 1).
    pub line_height: u32,
}

impl DownscaleSpec {
    /// The Mac app's rule: the height follows the picture's shape, even, at
    /// least 16 (`AppState.downscaleHeight`).
    pub fn for_width(width: u32, source: (u32, u32), method: DownscaleMethod) -> Self {
        let width = Self::clamped_width(width);
        // A picture with no size (a clip not opened yet) is taken as 4:3,
        // not as infinitely tall: 0 × 0 used to come out 640 × 12,800.
        let aspect = if source.0 == 0 || source.1 == 0 { 4.0 / 3.0 } else { (source.0 as f64 / source.1 as f64).max(0.05) };
        let height = (2.0 * (width as f64 / aspect / 2.0).round()).max(16.0) as u32;
        Self { width, height, method, line_height: 1 }
    }

    /// Widths the Downscale accepts: its panel's range (the Mac's
    /// `DownscaleSpec.widthRange`). Look files can be edited by hand, and a
    /// width of 0 or a million can't make a texture.
    pub const WIDTHS: std::ops::RangeInclusive<u32> = 16..=4096;

    pub fn clamped_width(width: u32) -> u32 {
        width.clamp(*Self::WIDTHS.start(), *Self::WIDTHS.end())
    }

    /// One field (the Digital video stage's "fields" control): half the
    /// lines, each two picture rows tall (the Mac's `downscaleSpec`).
    pub fn one_field(self) -> Self {
        Self { height: (self.height / 2).max(8), line_height: 2, ..self }
    }

    /// The picture's height (what previews and exports are sized by).
    pub fn picture_height(&self) -> u32 {
        self.height * self.line_height.max(1)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShaderSpec {
    pub preset: PathBuf,
    /// Parameter values to set; the rest keep the preset's.
    pub params: Vec<(String, f32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub ntsc: Option<NtscSettings>,
    pub downscale: Option<DownscaleSpec>,
    pub shader: Option<ShaderSpec>,
    /// Seeds the NTSC noise and is the shader's frame count.
    pub frame: usize,
    /// The Glitch stage (between the downscale and the CRT), when on.
    pub glitch: Option<glitch::GlitchFrame>,
    /// The Digital video stage (a camera and codec ahead of NTSC), when on.
    pub digital: Option<DigitalFrame>,
}

/// The Digital video stage for one frame (the Mac's DigitalFrameInput).
#[derive(Clone, Debug, PartialEq)]
pub struct DigitalFrame {
    pub settings: codec::DigitalSettings,
    /// The clip's frame, the timeline's on a still, or the Live noise counter.
    pub frame: i64,
    /// The clip's frame rate, or the timeline's for a still.
    pub source_fps: f64,
    /// The camera's resolution: the Downscale's (picture height, so One
    /// field captures the whole frame), else the picture's capped at 1280 wide.
    pub capture: (usize, usize),
    pub history: Option<DigitalHistoryRef>,
    /// Which clip and crop the frames are of (the preview's one renderer
    /// sees them all); None for a still, or where one clip is all there is.
    pub source: Option<u64>,
}

impl DigitalFrame {
    /// The capture size for a picture, as the Mac's DigitalFrameInput.captureSize.
    pub fn capture_size(picture: (u32, u32), downscale: Option<(u32, u32)>) -> (usize, usize) {
        match downscale {
            Some((w, h)) => (w as usize, h as usize),
            None => codec::DigitalVideoRenderer::capture_size(picture.0 as usize, picture.1 as usize, (picture.0 as usize).min(1280)),
        }
    }
}

/// Keyframed Digital settings, compared by id.
#[derive(Clone)]
pub struct DigitalHistoryRef(pub Arc<codec::DigitalHistory>);

impl std::fmt::Debug for DigitalHistoryRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DigitalHistory({})", self.0.id)
    }
}

impl PartialEq for DigitalHistoryRef {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

/// Earlier frames of the clip (cropped), for re-running the codec from a keyframe.
pub type FrameVisitor<'a> = codec::FrameVisitor<'a>;

/// A shader parameter as the preset declares it.
#[derive(Clone, Debug)]
pub struct ShaderParam {
    pub name: String,
    pub description: String,
    pub initial: f32,
    pub minimum: f32,
    pub maximum: f32,
    pub step: f32,
}

/// The preset's parameters, in pass order (what the Mac's bridge lists).
pub fn preset_parameters(preset: &Path) -> Result<Vec<ShaderParam>> {
    let preset = ShaderPreset::try_parse(preset, ShaderFeatures::NONE).map_err(|e| anyhow!("preset: {e}"))?;
    Ok(get_parameter_meta(&preset)
        .map_err(|e| anyhow!("parameters: {e}"))?
        .map(|p| ShaderParam {
            name: p.id.to_string(),
            description: p.description.to_string(),
            initial: p.initial,
            minimum: p.minimum,
            maximum: p.maximum,
            step: p.step,
        })
        .collect())
}

/// ntsc-rs on RGBA8 in place: the same calls as Vendor/ntscrs-capi's
/// `ntsc_process_frame` (the Mac runs it on BGRA; the channel order doesn't
/// matter as long as the reader and writer agree).
pub fn apply_ntsc(image: &mut Image, settings: &NtscSettings, frame: usize) -> Result<()> {
    apply_ntsc_into(image, settings, frame, &mut Vec::new())
}

fn apply_ntsc_into(image: &mut Image, settings: &NtscSettings, frame: usize, yiq: &mut Vec<f32>) -> Result<()> {
    let full = match settings {
        NtscSettings::Default => NtscEffectFullSettings::default(),
        NtscSettings::Json(json) => SettingsList::<NtscEffectFullSettings>::new()
            .from_json(json)
            .map_err(|e| anyhow!("ntsc settings: {e}"))?,
    };
    let effect: NtscEffect = (&full).into();
    let (w, h) = (image.width as usize, image.height as usize);
    let field = effect.use_field.to_yiq_field(frame);
    // Keep the allocation between camera passes, but start the library's
    // scratch plane and any unfilled field rows at exactly zero as before.
    yiq.clear();
    yiq.resize(YiqView::buf_length_for((w, h), field), 0.0);
    let mut view = YiqView::from_parts(yiq, (w, h), field);
    let blit = BlitInfo::from_full_frame(w, h, w * 4);
    view.set_from_strided_buffer::<Rgbx, u8, _>(&mut image.rgba, blit, ());
    effect.apply_effect_to_yiq(&mut view, frame, [1.0, 1.0]);
    view.write_to_strided_buffer::<Rgbx, u8, _>(&mut image.rgba, blit, DeinterlaceMode::Bob, ());
    Ok(())
}

struct Chain {
    preset: PathBuf,
    chain: FilterChain,
    // One CRT output per chain. Preview and movie frames wait for readback
    // before the next frame. Drop this along with the preset on bypass/Clear.
    output: Option<wgpu::Texture>,
    /// The preset's own values, to put back when an override is dropped.
    initial: Vec<(String, f32)>,
}

type PreparedKey = (u64, Option<NtscSettings>, usize, Option<DigitalFrame>);

struct Prepared {
    key: PreparedKey,
    frame: PreparedFrame,
    // One exact still preview, before Glitch. The source, Digital and
    // NTSC inputs share the lifetime of this entry (including the seed).
    downscaled: Option<(DownscaleSpec, wgpu::Texture)>,
}

enum PreparedFrame {
    // A producer can get ahead of validation. Keep its pixels on the CPU
    // until the render actually needs them (see prepare).
    Pixels(Image),
    Uploaded(wgpu::Texture),
}

/// What a source's CPU stages depend on. Without NTSC the frame doesn't
/// change the picture (only the shader's frame count), so it isn't part of it.
fn prepared_key(source: u64, settings: &Settings) -> PreparedKey {
    (source, settings.ntsc.clone(), if settings.ntsc.is_some() { settings.frame } else { 0 }, settings.digital.clone())
}

/// The Digital video stage's codec takes this frame, for a frame that won't
/// be shown (playback catching up): later frames come out as they would
/// have, and `pixels` is left as it was.
pub fn digital_unseen(digital: &mut codec::DigitalVideoRenderer, settings: &Settings, pixels: &Image, earlier: Option<&mut FrameVisitor<'_>>) {
    if let Some(d) = &settings.digital {
        let (w, h) = (pixels.width as usize, pixels.height as usize);
        digital.process_unseen(d.frame, &pixels.rgba, w, h, w * 4, d.capture, d.source_fps, &d.settings, d.history.as_ref().map(|h| h.0.as_ref()), earlier, d.source);
    }
}

/// The stages that run on the CPU, in place: Digital video (a camera and
/// codec ahead of the analog signal), then NTSC. `digital` carries the
/// codec's state from frame to frame, so a clip's frames go through one
/// renderer in order.
pub fn cpu_stages(digital: &mut codec::DigitalVideoRenderer, settings: &Settings, pixels: &mut Image, earlier: Option<&mut FrameVisitor<'_>>) -> Result<()> {
    if let Some(d) = &settings.digital {
        let (w, h) = (pixels.width as usize, pixels.height as usize);
        digital.process(d.frame, &mut pixels.rgba, w, h, w * 4, d.capture, d.source_fps, &d.settings, d.history.as_ref().map(|h| h.0.as_ref()), earlier, d.source);
    }
    if let Some(ntsc) = &settings.ntsc {
        apply_ntsc(pixels, ntsc, settings.frame)?;
    }
    Ok(())
}

/// Opens another reader of the clip's earlier frames, for the Digital
/// stage's re-runs on another thread. It's called on that thread, so the
/// reader needn't be sendable (Windows' Media Foundation one isn't).
pub type ClipOpener = Arc<dyn Fn() -> Option<Box<dyn FnMut(i64, &mut dyn FnMut(&[u8], usize, usize, usize)) -> bool>> + Send + Sync>;

/// A Digital re-run on a thread of its own (see `Engine::digital_in_background`).
struct DigitalRerun {
    frame: DigitalFrame,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    result: Arc<std::sync::Mutex<Option<codec::DigitalVideoRenderer>>>,
}

impl DigitalRerun {
    fn landed(&self) -> bool {
        self.result.lock().map(|g| g.is_some()).unwrap_or(false)
    }
}

/// A frame the stream can carry on to from where `earlier` left it: the
/// same stream and settings, at that frame or a later one.
fn continues(later: &DigitalFrame, earlier: &DigitalFrame) -> bool {
    later.frame >= earlier.frame
        && later.settings == earlier.settings
        && later.capture == earlier.capture
        && later.source_fps == earlier.source_fps
        && later.history == earlier.history
        && later.source == earlier.source
}

/// What the graphics device has said went wrong since it was last asked.
///
/// wgpu's own answer to an error nobody is listening for is a panic — on
/// whatever thread made the call, a shader chain's builders included. The
/// engine listens instead: the errors are kept here, and the render they
/// belong to comes back as an `Err` saying what failed (`Engine::settle`).
/// A device the driver or Windows has taken away (a driver crash or update,
/// a GPU that stopped answering) is remembered too: every render after it
/// fails, and whoever owns the engine makes a new one (`Engine::lost`).
#[derive(Default)]
struct DeviceWatch {
    errors: std::sync::Mutex<Vec<String>>,
    lost: std::sync::Mutex<Option<String>>,
}

impl DeviceWatch {
    fn listen(self: &Arc<Self>, device: &wgpu::Device) {
        let watch = self.clone();
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
            if let Ok(mut errors) = watch.errors.lock() {
                // (The first few say it all; a broken pipeline repeats itself.)
                if errors.len() < 8 {
                    errors.push(e.to_string());
                }
            }
        }));
        let watch = self.clone();
        device.set_device_lost_callback(move |reason, message| {
            // (Also said when the engine itself lets the device go, at its
            // end: nobody is asking by then.)
            if let Ok(mut lost) = watch.lost.lock() {
                let message = message.trim();
                lost.get_or_insert(if message.is_empty() { format!("{reason:?}") } else { format!("{reason:?}: {message}") });
            }
        });
    }

    fn clear(&self) {
        if let Ok(mut errors) = self.errors.lock() {
            errors.clear();
        }
    }

    /// The first error since `clear`, in a line, and forget them all.
    fn take_error(&self) -> Option<String> {
        let mut errors = self.errors.lock().ok()?;
        let first = errors.first().map(|e| brief_error(e));
        errors.clear();
        first
    }

    fn lost(&self) -> Option<String> {
        self.lost.lock().ok().and_then(|l| l.clone())
    }
}

/// A wgpu error in a line: its kind, and for a validation error what failed
/// (the lines after "Caused by:").
fn brief_error(message: &str) -> String {
    let first = message.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("unknown error");
    let cause: Vec<&str> = message.lines().map(str::trim).skip_while(|l| *l != "Caused by:").skip(1).filter(|l| !l.is_empty()).take(3).collect();
    if cause.is_empty() {
        first.to_string()
    } else {
        format!("{first}: {}", cause.join(" "))
    }
}

/// Adapters not to use while another will do: ones whose device has been
/// lost in this run (see `avoid_adapter`).
static AVOIDED: std::sync::Mutex<Vec<(String, wgpu::Backend)>> = std::sync::Mutex::new(Vec::new());
/// The one graphics system to use (see `only_backend`).
static ONLY: std::sync::Mutex<Option<wgpu::Backend>> = std::sync::Mutex::new(None);
static SOFTWARE_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Restrict effects engines (preview, export and recovery) to CPU WARP.
/// A failed software device must not switch back to hardware.
pub fn only_software(on: bool) {
    SOFTWARE_ONLY.store(on, std::sync::atomic::Ordering::Relaxed);
}
fn software_only() -> bool {
    SOFTWARE_ONLY.load(std::sync::atomic::Ordering::Relaxed)
}
fn software_adapter(backend: Backend, device_type: wgpu::DeviceType) -> bool {
    backend == Backend::Dx12 && device_type == wgpu::DeviceType::Cpu
}

/// From now on, engines are made on another adapter where there is one that
/// works: this one lost its device. (The same graphics card through
/// another of Windows' graphics interfaces counts as another.)
pub fn avoid_adapter(info: &wgpu::AdapterInfo) {
    if let Ok(mut avoided) = AVOIDED.lock() {
        let key = (info.name.clone(), info.backend);
        if !avoided.contains(&key) {
            avoided.push(key);
        }
    }
}

/// Hold engines to this graphics system (None: any). The others are not
/// loaded at all — on some PCs loading one is what ends the process (the
/// app's startup.rs) — except that Windows' software renderer, which is a
/// DirectX 12 adapter, stays as the last resort whichever is chosen.
pub fn only_backend(backend: Option<wgpu::Backend>) {
    if let Ok(mut only) = ONLY.lock() {
        *only = backend;
    }
}

/// "dx12", "vulkan", "gl", "metal": the names `NTSCRT_BACKEND` and the app's
/// graphics.txt use.
pub fn backend_named(name: &str) -> Option<wgpu::Backend> {
    match name.trim().to_ascii_lowercase().as_str() {
        "dx12" | "directx" | "directx12" | "d3d12" => Some(wgpu::Backend::Dx12),
        "vulkan" | "vk" => Some(wgpu::Backend::Vulkan),
        "gl" | "opengl" => Some(wgpu::Backend::Gl),
        "metal" => Some(wgpu::Backend::Metal),
        _ => None,
    }
}

pub fn backend_name(backend: wgpu::Backend) -> &'static str {
    match backend {
        wgpu::Backend::Dx12 => "dx12",
        wgpu::Backend::Vulkan => "vulkan",
        wgpu::Backend::Gl => "gl",
        wgpu::Backend::Metal => "metal",
        _ => "other",
    }
}

/// The most graphics memory the VCR may hold for one frame
/// (`glitch::vcr::stage_bytes`: its working buffers and half-float
/// pictures): 1 GiB. A choice, not a measurement. At the default 640 wide
/// that is about 9,600 lines; a 4K picture with the Downscale off is 0.4
/// GB, a 4096 × 4096 one 0.8 GB, and an 8192 × 8192 one (2.3 GB) is refused.
const VCR_LIMIT: u64 = 1 << 30;

/// How long the graphics device gets to finish one frame before the engine
/// stops waiting (it used to wait for ever: a driver that never answered was
/// a preview that never changed, or an export at "Exporting…" for good).
const DEVICE_ANSWERS_WITHIN: std::time::Duration = std::time::Duration::from_secs(60);
/// (Software rendering is slow in earnest: minutes for a large frame.)
const SOFTWARE_ANSWERS_WITHIN: std::time::Duration = std::time::Duration::from_secs(600);

pub struct Engine {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    info: wgpu::AdapterInfo,
    watch: Arc<DeviceWatch>,
    /// The device stopped answering (see `finish_reads`): it must not be
    /// waited on again, at the end least of all.
    hung: bool,
    /// The largest texture side the device takes.
    max_side: u32,
    /// Adapters tried before this one, and why each was passed over.
    passed_over: Vec<String>,
    /// The driver hands pictures back sRGB-encoded (found by `self_test`):
    /// every picture read back is decoded again.
    readback_is_srgb: bool,
    /// (For tests: read back as that driver does.)
    stage_srgb_readback: bool,
    nearest: wgpu::ComputePipeline,
    area: wgpu::ComputePipeline,
    preview_area: wgpu::ComputePipeline,
    separable: wgpu::ComputePipeline,
    glitch_gpu: glitch::stage::Gpu,
    glitch: glitch::stage::Renderer,
    digital: codec::DigitalVideoRenderer,
    source: Option<(u64, Image)>,
    next_source: u64,
    prepared: Option<Prepared>,
    // One frame in flight. Refill the source and readbacks after the last
    // submission has completed, including while baking a paused clip.
    upload_texture: Option<wgpu::Texture>,
    readbacks: Vec<wgpu::Buffer>,
    /// Encoding started but may have returned an error before submission.
    pending_frame: bool,
    movie_buffer: Option<wgpu::Buffer>,
    /// Milliseconds the last render spent ahead of the GPU (Digital video,
    /// NTSC, upload), for profiling.
    pub last_prepare_ms: f64,
    chain: Option<Chain>,
    /// A Screen Loop in progress (exports only).
    howl: Option<howl::feedback::HowlState>,
    /// The preview's: long re-runs of the receiver (a VCR knob turned on a
    /// paused clip, a far scrub) go to a thread of their own, the preview
    /// showing the knobs on the state it has meanwhile. `background_landed`
    /// says when to render again. Exports leave it off.
    pub glitch_in_background: bool,
    /// Likewise for the Digital stage's re-runs from a keyframe: the frame
    /// shows coded on its own meanwhile, and `last_interim` is set so it
    /// isn't kept (baked) as the frame. Needs `clip_opener` on a clip.
    pub digital_in_background: bool,
    clip_opener: Option<ClipOpener>,
    digital_rerun: Option<DigitalRerun>,
    /// A finished Digital re-run, for the next frame to take over.
    digital_ready: Option<(DigitalFrame, codec::DigitalVideoRenderer)>,
    last_interim: bool,
}

/// `NTSCRT_BACKEND` (or the spike's `SPIKE_BACKEND`) = gl | dx12 | vulkan | metal.
fn backends() -> wgpu::Backends {
    if software_only() { return wgpu::Backends::DX12; }
    let pick = std::env::var("NTSCRT_BACKEND").or_else(|_| std::env::var("SPIKE_BACKEND"));
    match pick.as_deref() {
        Ok("gl") => wgpu::Backends::GL,
        Ok("dx12") => wgpu::Backends::DX12,
        Ok("vulkan") => wgpu::Backends::VULKAN,
        Ok("metal") => wgpu::Backends::METAL,
        _ => match ONLY.lock().ok().and_then(|o| *o) {
            // (DirectX 12 too, for the software adapter: see `only_backend`.)
            Some(only) => wgpu::Backends::from(only) | wgpu::Backends::DX12,
            None => wgpu::Backends::all(),
        },
    }
}

fn texture(device: &wgpu::Device, (w, h): (u32, u32), usage: wgpu::TextureUsages, label: &str) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
    })
}

/// Only compare two paths to the same integrated GPU. The window and the
/// effects use different versions of wgpu, so share just these fields.
pub struct IntegratedGpuInfo<'a> {
    pub name: &'a str,
    pub vendor: u32,
    pub device: u32,
    pub backend: Backend,
}

/// Issue #41: Intel UHD lost both Vulkan devices repeatedly during preview.
/// Try hardware DirectX 12 first on that chip. Keep the normal fallback
/// order, including Vulkan if DirectX fails the engine's self-test. Callers
/// exclude unsuitable adapters and ones already set aside after a failure.
pub fn prefer_uhd_dx12<'a>(order: &mut [usize], gpu: impl Fn(usize) -> Option<IntegratedGpuInfo<'a>>) {
    for pos in 0..order.len() {
        let Some(vk) = gpu(order[pos]) else { continue };
        if vk.backend != Backend::Vulkan || vk.vendor != 0x8086 || !vk.name.to_ascii_uppercase().contains("UHD") {
            continue;
        }
        let same_chip = |&i: &usize| gpu(i).is_some_and(|dx| dx.backend == Backend::Dx12 && dx.vendor == vk.vendor && dx.device == vk.device);
        if let Some(offset) = order[pos + 1..].iter().position(same_chip) {
            order.swap(pos, pos + 1 + offset);
        }
    }
}

/// What the engine needs to know of a graphics adapter to choose one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdapterTraits {
    pub device_type: wgpu::DeviceType,
    /// Compute shaders (every stage here runs as one).
    pub compute: bool,
    pub storage_buffers_per_stage: u32,
    pub storage_textures_per_stage: u32,
}

impl AdapterTraits {
    fn of(adapter: &wgpu::Adapter) -> Self {
        let limits = adapter.limits();
        Self {
            device_type: adapter.get_info().device_type,
            compute: adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS),
            storage_buffers_per_stage: limits.max_storage_buffers_per_shader_stage,
            storage_textures_per_stage: limits.max_storage_textures_per_shader_stage,
        }
    }

    /// The most storage buffers one of the engine's pipelines binds (the
    /// VCR's kernels, vcr.rs KERNELS), and its one storage texture.
    const STORAGE_BUFFERS: u32 = 5;

    /// Why the engine can't run on this adapter, if it can't.
    pub fn unusable(&self) -> Option<&'static str> {
        if !self.compute {
            Some("no compute shaders (OpenGL older than 4.3)")
        } else if self.storage_buffers_per_stage < Self::STORAGE_BUFFERS || self.storage_textures_per_stage < 1 {
            Some("too few storage buffers")
        } else {
            None
        }
    }

    /// wgpu's own order for a high-performance adapter: a discrete GPU,
    /// an integrated one, an unknown one, a virtual one, the CPU.
    fn rank(&self) -> u8 {
        match self.device_type {
            wgpu::DeviceType::DiscreteGpu => 1,
            wgpu::DeviceType::IntegratedGpu => 2,
            wgpu::DeviceType::Other => 3,
            wgpu::DeviceType::VirtualGpu => 4,
            wgpu::DeviceType::Cpu => 5,
        }
    }
}

/// Which of `adapters` (in the order wgpu lists them) the engine runs on:
/// the one wgpu's `request_adapter` would pick for high performance, unless
/// the engine can't run on it — then the next that it can.
///
/// wgpu doesn't look at what an adapter can do. On a PC whose only hardware
/// path is an OpenGL driver without compute shaders it picked that driver
/// ahead of Windows' software DirectX 12; the first compute pipeline then
/// failed validation, wgpu panicked, and the preview's thread died before it
/// had said anything: a black preview under "GPU: starting…" (issue #10).
pub fn choose_adapter(adapters: &[AdapterTraits]) -> Option<usize> {
    adapter_order(adapters, &[], None, &[]).into_iter().next()
}

/// Every adapter the engine can run on, in the order to try them:
/// `choose_adapter`'s order — except that a `preferred` backend's adapters
/// come first within each kind of device (so a preference for DirectX 12
/// never puts the CPU ahead of a graphics card), and `avoided` ones (their
/// device keeps being lost) go last, after even the CPU.
///
/// The engine takes the first that also passes its self-test
/// (`Engine::self_test`): being *able* to run the effects on paper is not
/// the same as running them, on a driver that is old or broken.
pub fn adapter_order(adapters: &[AdapterTraits], backends: &[wgpu::Backend], preferred: Option<wgpu::Backend>, avoided: &[usize]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..adapters.len()).filter(|&i| adapters[i].unusable().is_none()).collect();
    order.sort_by_key(|&i| (avoided.contains(&i), adapters[i].rank(), preferred.is_some() && backends.get(i).copied() != preferred));
    order
}

impl Engine {
    /// An engine on the first graphics adapter that can run the effects and
    /// shows it by doing so (`adapter_order`, `self_test`).
    pub fn new() -> Result<Self> {
        // NTSCRT_TEST_SRGB_READBACK=1: every adapter reads pictures back as
        // the old AMD OpenGL driver does (see `self_test`), for a look at
        // what the app does about it.
        Self::new_with(std::env::var_os("NTSCRT_TEST_SRGB_READBACK").is_some())
    }

    /// `Engine::new` on adapters staged to read pictures back sRGB-encoded,
    /// as issue #21's driver does: for the tests.
    #[doc(hidden)]
    pub fn new_with_srgb_readback_quirk() -> Result<Self> {
        Self::new_with(true)
    }

    fn new_with(stage_srgb_readback: bool) -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: backends(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapters = pollster::block_on(instance.enumerate_adapters(backends()));
        let traits: Vec<AdapterTraits> = adapters.iter().map(AdapterTraits::of).collect();
        let infos: Vec<wgpu::AdapterInfo> = adapters.iter().map(|a| a.get_info()).collect();
        let kinds: Vec<wgpu::Backend> = infos.iter().map(|i| i.backend).collect();
        let avoided: Vec<usize> = {
            let list = AVOIDED.lock().map(|a| a.clone()).unwrap_or_default();
            (0..infos.len()).filter(|&i| list.iter().any(|(name, backend)| *name == infos[i].name && *backend == infos[i].backend)).collect()
        };
        let only = ONLY.lock().ok().and_then(|o| *o);
        let mut passed_over: Vec<String> = infos
            .iter()
            .zip(&traits)
            .filter_map(|(info, t)| t.unusable().map(|why| format!("{} ({:?}): {why}", info.name, info.backend)))
            .collect();
        let mut adapters: Vec<Option<wgpu::Adapter>> = adapters.into_iter().map(Some).collect();
        let mut order = adapter_order(&traits, &kinds, only, &avoided);
        if only.is_none() {
            prefer_uhd_dx12(&mut order, |i| {
                let a = &infos[i];
                (a.device_type == wgpu::DeviceType::IntegratedGpu && !avoided.contains(&i))
                    .then_some(IntegratedGpuInfo { name: &a.name, vendor: a.vendor, device: a.device, backend: a.backend })
            });
        }
        for i in order {
            if software_only() && !software_adapter(kinds[i], traits[i].device_type) {
                continue;
            }
            // Held to one graphics system: its adapters, and the CPU's.
            if only.is_some_and(|b| kinds[i] != b && traits[i].device_type != wgpu::DeviceType::Cpu) {
                continue;
            }
            let adapter = adapters[i].take().expect("each adapter once");
            // (A driver that fails here may do it by panicking, in wgpu or
            // in its own code: that is this adapter's answer, not the end.)
            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut engine = Self::on_adapter(adapter)?;
                engine.stage_srgb_readback = stage_srgb_readback;
                engine.self_test()?;
                Ok::<Self, anyhow::Error>(engine)
            }))
            .unwrap_or_else(|_| Err(anyhow!("its driver failed (a panic) while starting")));
            match made {
                Ok(mut engine) => {
                    engine.passed_over = passed_over;
                    return Ok(engine);
                }
                Err(e) => passed_over.push(format!("{} ({:?}): {e:#}", infos[i].name, infos[i].backend)),
            }
        }
        if software_only() {
            return Err(anyhow!("software rendering (DirectX WARP) could not start: {}", passed_over.join("; ")));
        }
        Err(anyhow!(
            "no graphics adapter here can run the effects (they need compute shaders: DirectX 12, Vulkan or OpenGL 4.3). Found: {}",
            if passed_over.is_empty() { "none".to_string() } else { passed_over.join("; ") }
        ))
    }

    /// An engine on this adapter, not yet shown to work.
    fn on_adapter(adapter: wgpu::Adapter) -> Result<Self> {
        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("ntscrt-engine"),
            required_features: wgpu::Features::empty(),
            required_limits: adapter.limits(),
            ..Default::default()
        }))?;
        let watch = Arc::new(DeviceWatch::default());
        watch.listen(&device);
        let max_side = device.limits().max_texture_dimension_2d;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("downscale"),
            source: wgpu::ShaderSource::Wgsl(include_str!("downscale.wgsl").into()),
        });
        let pipeline = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: None,
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let (nearest, area, separable) =
            (pipeline("downscale_nearest"), pipeline("downscale_area"), pipeline("downscale_separable"));
        let preview_area = pipeline("preview_area");
        let glitch_gpu = glitch::stage::Gpu::new(&device);
        if let Some(e) = watch.take_error() {
            return Err(anyhow!("its driver wouldn't build the effects: {e}"));
        }
        Ok(Self {
            device: Arc::new(device),
            queue: Arc::new(queue),
            info,
            watch,
            hung: false,
            max_side,
            passed_over: Vec::new(),
            readback_is_srgb: false,
            stage_srgb_readback: false,
            nearest,
            area,
            preview_area,
            separable,
            glitch_gpu,
            glitch: glitch::stage::Renderer::default(),
            digital: codec::DigitalVideoRenderer::new(),
            source: None,
            next_source: 1,
            prepared: None,
            upload_texture: None,
            readbacks: Vec::new(),
            pending_frame: false,
            movie_buffer: None,
            last_prepare_ms: 0.0,
            chain: None,
            howl: None,
            glitch_in_background: false,
            digital_in_background: false,
            clip_opener: None,
            digital_rerun: None,
            digital_ready: None,
            last_interim: false,
        })
    }

    /// How to open the clip's earlier frames on another thread (None for a
    /// still), for background Digital re-runs.
    pub fn set_clip_opener(&mut self, opener: Option<ClipOpener>) {
        self.clip_opener = opener;
    }

    /// A background re-run (receiver or Digital) is on its way.
    pub fn background_pending(&self) -> bool {
        self.glitch.rerun_pending() || self.digital_rerun.is_some()
    }

    /// Whether a background re-run has finished since the last ask (it's
    /// then taken over): render the frame again to show it.
    pub fn take_landed(&mut self) -> bool {
        let glitch = self.glitch.take_landed();
        let digital = self.digital_rerun.as_ref().is_some_and(|r| r.landed());
        if digital {
            let r = self.digital_rerun.take().expect("checked");
            // The foreground codec holds only a provisional picture. If
            // the new request cannot continue from the exact re-run it
            // must start fresh, never from that provisional history.
            self.digital = Default::default();
            if let Some(done) = r.result.lock().ok().and_then(|mut g| g.take()) {
                self.digital_ready = Some((r.frame, done));
            }
            self.prepared = None;
        }
        glitch || digital
    }

    /// The last render's Digital stage showed the frame coded on its own
    /// while the exact re-run works: not the frame to keep.
    pub fn last_interim(&self) -> bool {
        self.last_interim
    }

    /// A new look: the receiver starts over under it rather than carrying
    /// the last one's state (a rolling picture, lost tracking) into it.
    pub fn restart_glitch(&mut self) {
        self.glitch.restart();
    }

    fn cancel_digital_rerun(&mut self) {
        self.digital_ready = None;
        if let Some(r) = self.digital_rerun.take() {
            r.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            // Playback can take the codec while a paused seek is still
            // resolving. Let it replay the history, not inherit a stand-in.
            self.digital = Default::default();
        }
    }

    /// The Digital stage for the preview, in place: a finished background
    /// re-run taken over first; a long re-run deferred to a thread of its
    /// own when that's on.
    fn preview_cpu_stages(&mut self, settings: &Settings, pixels: &mut Image, earlier: Option<&mut FrameVisitor<'_>>) -> Result<()> {
        self.last_interim = false;
        let Some(d) = settings.digital.clone() else {
            return cpu_stages(&mut self.digital, settings, pixels, earlier);
        };
        if let Some((frame, done)) = self.digital_ready.take() {
            if continues(&d, &frame) {
                self.digital = done;
            }
        }
        // Off this thread needs a reader of its own for a clip.
        let opener = if earlier.is_some() { self.clip_opener.clone() } else { None };
        let can_defer = self.digital_in_background && (earlier.is_none() || opener.is_some());
        if self.digital_rerun.as_ref().is_some_and(|r| !can_defer || !continues(&d, &r.frame)) {
            self.cancel_digital_rerun();
        }
        // On a second request for the same frame (e.g. a CRT edit) the
        // codec returns its existing picture without deferring again.
        // Neither that picture nor frames advanced from it are cacheable.
        self.last_interim = self.digital_rerun.is_some();
        self.digital.defer_rerun_above = if can_defer { Some(Self::DIGITAL_BACKGROUND_ABOVE) } else { None };
        let ran = cpu_stages(&mut self.digital, settings, pixels, earlier);
        self.digital.defer_rerun_above = None;
        let Some(source) = self.digital.take_deferred_pixels() else { return ran };
        self.last_interim = true;
        if let Some(old) = self.digital_rerun.take() {
            old.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let result = Arc::new(std::sync::Mutex::new(None));
        let (stop, out, frame) = (cancel.clone(), result.clone(), d.clone());
        let (w, h) = (pixels.width as usize, pixels.height as usize);
        std::thread::spawn(move || {
            let mut exact = codec::DigitalVideoRenderer::new();
            exact.cancel = Some(stop.clone());
            let mut reader = opener.and_then(|open| open());
            let mut px = source;
            match reader.as_mut() {
                Some(r) => {
                    let mut visit = |n: i64, body: &mut dyn FnMut(&[u8], usize, usize, usize)| r(n, body);
                    exact.process(frame.frame, &mut px, w, h, w * 4, frame.capture, frame.source_fps, &frame.settings, frame.history.as_ref().map(|h| h.0.as_ref()), Some(&mut visit), frame.source);
                }
                None => exact.process(frame.frame, &mut px, w, h, w * 4, frame.capture, frame.source_fps, &frame.settings, frame.history.as_ref().map(|h| h.0.as_ref()), None, frame.source),
            }
            exact.cancel = None;
            if !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(mut g) = out.lock() {
                    *g = Some(exact);
                }
            }
        });
        self.digital_rerun = Some(DigitalRerun { frame: d, cancel, result });
        ran
    }

    /// Re-runs longer than this many captures (~10 ms each, with the earlier
    /// frames to decode) go to a thread of their own when
    /// `digital_in_background` is on.
    pub const DIGITAL_BACKGROUND_ABOVE: i64 = 6;

    pub fn adapter_info(&self) -> &wgpu::AdapterInfo {
        &self.info
    }

    /// Adapters tried before this one, and why each was passed over (for the
    /// status line and the crash log).
    pub fn passed_over(&self) -> &[String] {
        &self.passed_over
    }

    /// The driver hands pictures back brighter than they are, and the engine
    /// puts that right (see `self_test`): worth a word where the adapter is
    /// named, since nothing here could try it on such a driver.
    pub fn corrects_readback(&self) -> bool {
        self.readback_is_srgb
    }

    /// Only a raw readback can replace a texture without a color round trip.
    pub fn raw_readback(&self) -> bool {
        !self.stage_srgb_readback && !self.readback_is_srgb
    }

    /// The graphics device is gone (the driver crashed or was updated, the
    /// GPU stopped answering, Windows took it away) — and why, as far as
    /// anyone said. Nothing more will render on this engine: make another.
    pub fn lost(&self) -> Option<String> {
        if self.hung {
            return Some("it stopped answering".into());
        }
        let why = self.watch.lost()?;
        Some(match self.removed_reason() {
            Some(reason) => format!("{why}; DirectX says {reason}"),
            None => why,
        })
    }

    /// Why DirectX 12 took the device away, in its own words: a GPU that
    /// stopped answering and was reset (HUNG), a driver that failed
    /// (DRIVER_INTERNAL_ERROR), no memory, or only "removed". wgpu says "the
    /// device is lost" for all of them, and they call for different things.
    /// None on the other backends, and when DirectX has nothing to say.
    fn removed_reason(&self) -> Option<String> {
        #[cfg(windows)]
        if self.info.backend == wgpu::Backend::Dx12 {
            // (Only a question put to the device; nothing of wgpu's is touched.)
            let device = unsafe { self.device.as_hal::<wgpu::hal::api::Dx12>() }?;
            let code = match unsafe { device.raw_device().GetDeviceRemovedReason() } {
                Ok(()) => return None,
                Err(e) => e.code().0 as u32,
            };
            return Some(dx12_reason(code));
        }
        None
    }

    /// NTSCRT_TEST_PANIC=engine-lost: lose the device on purpose, as a
    /// driver crash would (for checking what the app does next).
    pub fn lose_device_for_testing(&self) {
        self.device.destroy();
    }

    /// Before a render: forget the last one's errors, and say now what is
    /// known not to work — a lost device, a picture larger than the device
    /// can hold. (Without this each was a wgpu validation error further on.)
    /// `chain_input`: the size of the picture the stages get, when it isn't
    /// the Downscale's or the source's (a baked frame).
    fn begin(&mut self, settings: &Settings, chain_input: Option<(u32, u32)>) -> Result<()> {
        self.begin_with_size(settings, chain_input, self.source_size())?;
        self.prepare_shader(settings)
    }

    // Screen Loop creates its feedback chain before its first frame.
    // It needs the same device check as an ordinary render.
    fn prepare_device(&mut self) -> Result<()> {
        self.watch.clear();
        if let Some(why) = self.lost() {
            return Err(anyhow!("the graphics device was lost ({why})"));
        }
        // wgpu delivers an asynchronous device loss when it maintains the
        // queue. Check before creating resources, especially a new CRT's
        // mapped vertex buffer, which would otherwise panic first.
        self.poll_device(wgpu::PollType::Poll)?;
        if self.pending_frame {
            // A late error (e.g. in a shader pass or export sizing) can
            // abandon an encoder after writes. Drain the queue before
            // accepting more, even if every subsequent frame fails too.
            self.submit_and_wait(self.device.create_command_encoder(&Default::default()), &[], || ())?;
        }
        Ok(())
    }

    fn begin_with_size(&mut self, settings: &Settings, chain_input: Option<(u32, u32)>, source: Option<(u32, u32)>) -> Result<()> {
        self.prepare_device()?;
        // Bypassing the entire stage skips Gpu::encode, including its
        // normal VCR-off cleanup. Release before allocating the next frame.
        if settings.glitch.is_none() {
            self.glitch_gpu.release();
        }
        if settings.shader.is_none() {
            self.chain = None;
        }
        if settings.digital.is_none() && (self.digital_rerun.is_some() || self.digital_ready.is_some()) {
            self.cancel_digital_rerun();
        }
        let max = self.max_side;
        if let Some((width, height)) = source {
            if width == 0 || height == 0 {
                return Err(anyhow!("the picture is empty"));
            }
            if width > max || height > max {
                return Err(anyhow!(
                    "this picture is {} × {} px; this PC's graphics device takes at most {max} px on a side. Make it smaller, or crop it, first",
                    width,
                    height
                ));
            }
        }
        if let Some(d) = settings.downscale {
            if d.width == 0 || d.height == 0 || d.width > max || d.height > max {
                return Err(anyhow!("the Downscale can't make a {} × {} picture (this PC's graphics device takes 1 to {max} px on a side)", d.width, d.height));
            }
        }
        // The VCR works on the tape's signal: 98 KB of graphics memory for
        // each line of the picture, and three half-float pictures besides. A
        // picture of thousands of lines asks for gigabytes at once (the
        // 640 × 12,800 a clip-first open used to ask for: 1.26 GB of
        // buffers alone, on what may be a 4 GB card), and a card that can't
        // give them may answer by dropping the device rather than saying no.
        if let Some(tape) = settings.glitch.as_ref().filter(|g| g.settings.vcr()) {
            let (width, rows) = chain_input.or(settings.downscale.map(|d| (d.width, d.height))).or(source).unwrap_or((0, 0));
            let generations = tape.settings.get("tape_generation").round().clamp(0.0, 3.0) as u64;
            let needs = glitch::vcr::stage_bytes(width as u64, rows as u64, generations);
            let limits = self.device.limits();
            let one = glitch::vcr::largest_buffer(rows as u64);
            if needs > VCR_LIMIT || one > limits.max_buffer_size || one > limits.max_storage_buffer_binding_size as u64 {
                return Err(anyhow!(
                    "the VCR can't play a picture {rows} lines tall: it would need {} MB of graphics memory. Use a smaller Downscale width, crop the picture, or turn the VCR off",
                    needs >> 20
                ));
            }
        }
        self.pending_frame = true;
        Ok(())
    }

    /// A small picture through the stages every look relies on, and what
    /// comes back checked: compute shaders into a storage texture and the
    /// pixels read back (the Downscale), then the VCR and the TV's receiver
    /// (the Glitch stage's pipelines, on by default).
    ///
    /// An adapter can list everything the engine asks for and still not
    /// deliver: issue #14's Intel HD 6000 showed a black preview with the
    /// default look, and old drivers fail to compile a shader, or lose the
    /// device on its first use. Caught here, the engine moves on to the
    /// next adapter (in the end Windows' software one: slow, but a picture)
    /// instead of starting on one that can't draw.
    ///
    /// Loose on purpose — "is there a picture, of about the right color" —
    /// so that no working driver's rounding fails it.
    fn self_test(&mut self) -> Result<()> {
        const COLOR: [u8; 4] = [200, 120, 40, 255];
        const SIZE: (u32, u32) = (64, 48);
        let checked = (|| -> Result<()> {
            self.set_source(Image::new(SIZE.0, SIZE.1, COLOR.repeat((SIZE.0 * SIZE.1) as usize)));
            let plain = Settings {
                ntsc: None,
                downscale: Some(DownscaleSpec { width: 32, height: 24, method: DownscaleMethod::Area, line_height: 1 }),
                shader: None,
                frame: 0,
                glitch: None,
                digital: None,
            };
            // (Which of the two pictures an adapter fails on says what it
            // can't do: compute at all, or the VCR's nine kernels.)
            let first = |e: anyhow::Error| anyhow!("{e:#} (on its first picture: the Downscale alone)");
            let mut out = self.render(&plain, (32, 24)).map_err(first)?;
            let mut mean = mean_color(&out);
            let right = |mean: [f64; 3]| (0..3).all(|c| (mean[c] - COLOR[c] as f64).abs() <= 4.0);
            // Issue #21 (an AMD Radeon HD 7000 on its last OpenGL driver, of
            // 2015): [200, 120, 40] came back [229, 182, 110], which is that
            // color sRGB-encoded, to the digit. wgpu's OpenGL backend keeps
            // GL_FRAMEBUFFER_SRGB on, which by the book touches only sRGB
            // pictures; that driver, it seems, also applies it to what is
            // read back from a plain one. If what came back is exactly the
            // encoded color, decode what is read back from here on and try
            // again; the adapter is taken only if this and the VCR's picture
            // then come out right. (A guess at the driver, checked by the
            // results. Not tried on the hardware: the CRT shaders, which draw
            // rather than compute, may still be wrong there.)
            if !right(mean) && (0..3).all(|c| (mean[c] - srgb_tables().0[COLOR[c] as usize] as f64).abs() <= 4.0) {
                self.readback_is_srgb = true;
                out = self.render(&plain, (32, 24)).map_err(first)?;
                mean = mean_color(&out);
            }
            if (out.width, out.height) != (32, 24) || !right(mean) {
                return Err(anyhow!("its compute shaders gave the wrong picture (a flat color came back as {mean:.0?})"));
            }
            let mut tape = glitch::GlitchSettings::default();
            tape.values.insert(glitch::VCR_ID.to_string(), 1.0);
            let tv = Settings { glitch: Some(glitch::GlitchFrame { settings: tape, time: 0.0, history: None }), ..plain };
            let out = self.render(&tv, (32, 24)).map_err(|e| anyhow!("{e:#} (on its second picture: the VCR and the TV)"))?;
            let mean = mean_color(&out);
            // (A healthy tape and TV leave a flat color within 4 of itself
            // on average, measured on Metal and on the VM's OpenGL, and it
            // passes on software DirectX 12; a black or scrambled picture is
            // nowhere near.)
            if (0..3).any(|c| (mean[c] - COLOR[c] as f64).abs() > 30.0) {
                return Err(anyhow!("its compute shaders gave the wrong picture (the VCR and TV stages came back as {mean:.0?})"));
            }
            Ok(())
        })();
        self.forget_source();
        self.watch.clear();
        checked
    }

    /// The effects run on the CPU (Windows' software DirectX 12): the PC's
    /// own graphics driver can't run them. It works, slowly.
    pub fn software(&self) -> bool {
        self.info.device_type == wgpu::DeviceType::Cpu
    }

    pub fn set_source(&mut self, image: Image) {
        self.source = Some((self.next_source, image));
        self.next_source += 1;
        self.prepared = None;
    }

    /// Nothing is open any more: let go of the picture and what was made
    /// from it.
    pub fn forget_source(&mut self) {
        self.source = None;
        self.prepared = None;
        self.cancel_digital_rerun();
        self.clip_opener = None;
        self.last_interim = false;
        self.digital = Default::default();
        self.reset_howl();
        self.upload_texture = None;
        self.readbacks.clear();
        self.movie_buffer = None;
        self.glitch_gpu.release();
    }

    /// The Digital video stage's codec state, for playback's producer to
    /// carry on from (and to give back with `put_digital` when it stops).
    pub fn take_digital(&mut self) -> codec::DigitalVideoRenderer {
        self.prepared = None;
        self.cancel_digital_rerun();
        std::mem::take(&mut self.digital)
    }

    pub fn put_digital(&mut self, digital: codec::DigitalVideoRenderer) {
        self.cancel_digital_rerun();
        self.digital = digital;
        self.prepared = None;
    }

    pub fn source_size(&self) -> Option<(u32, u32)> {
        self.source.as_ref().map(|(_, i)| (i.width, i.height))
    }

    /// Cropped, before any effects. Compare and export verification need
    /// the very same pixels the engine processed.
    pub fn source_image(&self) -> Option<&Image> {
        self.source.as_ref().map(|(_, i)| i)
    }

    /// Render the source. With a shader, `output` is the picture's size on
    /// screen (the viewport the chain draws into); without one, the result
    /// is the shader's input (the downscaled picture) at its own size.
    pub fn render(&mut self, settings: &Settings, output: (u32, u32)) -> Result<Image> {
        self.begin(settings, None)?;
        let input = self.prepare(settings, None)?;
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let chain_input = match settings.downscale {
            Some(spec) => self.downscale(&mut enc, &input, spec),
            None => input,
        };
        let chain_input = self.apply_glitch(&mut enc, chain_input, settings);
        if settings.shader.is_none() {
            return self.read_back(enc, &chain_input);
        }
        let out = self.draw_crt(&mut enc, &chain_input, output, settings.frame)?;
        self.read_back(enc, &out)
    }

    /// Run the CRT at the plan's fixed render size. The fit and any
    /// zoomed viewport both use the export area filter on that render.
    pub fn render_preview(&mut self, settings: &Settings, plan: preview::PreviewPlan, target: impl Into<PreviewTarget>, earlier: Option<&mut FrameVisitor<'_>>) -> Result<Image> {
        let target = target.into();
        self.begin(settings, None)?;
        let t = std::time::Instant::now();
        let input = self.prepare(settings, earlier)?;
        self.last_prepare_ms = t.elapsed().as_secs_f64() * 1000.0;
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let cached = self.prepared.as_mut().and_then(|p| p.downscaled.take());
        let Some(spec) = settings.downscale else {
            return self.preview_from(enc, input, settings, plan, target);
        };
        let chain_input = match cached {
            Some((old, tex)) if old == spec => tex,
            _ => self.downscale(&mut enc, &input, spec),
        };
        let out = self.preview_from(enc, chain_input.clone(), settings, plan, target)?;
        // Only after successful submission. An interim Digital picture
        // has no prepared entry and must never stand in for the final one.
        if let Some(p) = self.prepared.as_mut() {
            p.downscaled = Some((spec, chain_input));
        }
        Ok(out)
    }

    /// The picture as the chain receives it before the Glitch stage (Digital
    /// video and NTSC baked in, downscaled): what a clip's frame cache keeps
    /// (the Mac's ChainInputCache).
    pub fn bake(&mut self, settings: &Settings, earlier: Option<&mut FrameVisitor<'_>>) -> Result<Image> {
        // Baking ends before the CRT. It doesn't need the shader.
        self.begin_with_size(settings, None, self.source_size())?;
        let t = std::time::Instant::now();
        // A fresh, unfiltered source is already retained for Compare.
        let keep_processed = self.prepared.is_some() || settings.digital.is_some() || settings.ntsc.is_some();
        let prepared = self.prepare_frame(settings, earlier)?;
        // A paused video fills its cache even with every effect off (#41).
        // Digital and NTSC also finish in RAM. Only Downscale or a driver
        // requiring a colour conversion needs a round trip for these pixels.
        if settings.downscale.is_none() && self.raw_readback() {
            if let PreparedFrame::Pixels(baked) = prepared.frame {
                if keep_processed && !self.last_interim {
                    self.prepared = Some(Prepared { frame: PreparedFrame::Pixels(baked.clone()), ..prepared });
                }
                self.pending_frame = false; // No queue writes to drain next time.
                self.last_prepare_ms = t.elapsed().as_secs_f64() * 1000.0;
                return Ok(baked);
            }
        }
        let input = self.upload_prepared(prepared).0;
        self.last_prepare_ms = t.elapsed().as_secs_f64() * 1000.0;
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let chain_input = match settings.downscale {
            Some(spec) => self.downscale(&mut enc, &input, spec),
            None => input,
        };
        self.read_back(enc, &chain_input)
    }

    /// Bake and preview together, with at most one trip to the GPU.
    pub fn bake_and_preview(&mut self, settings: &Settings, plan: preview::PreviewPlan, target: impl Into<PreviewTarget>, earlier: Option<&mut FrameVisitor<'_>>) -> Result<(Image, Image)> {
        let target = target.into();
        let raster = settings.downscale.map(|s| (s.width, s.height)).or_else(|| self.source_size());
        if raster.is_some_and(|size| self.show_as_is(settings, plan, target, size)) {
            let baked = self.bake(settings, earlier)?;
            return Ok((baked.clone(), baked));
        }
        self.begin(settings, None)?;
        let t = std::time::Instant::now();
        let prepared = self.prepare_frame(settings, earlier)?;
        let (input, pixels) = self.upload_prepared(prepared);
        self.last_prepare_ms = t.elapsed().as_secs_f64() * 1000.0;
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        // The preview may need the GPU even when the cache already has
        // its exact input on the CPU. Read back only the displayed image.
        if let Some(baked) = pixels.filter(|_| settings.downscale.is_none() && self.raw_readback()) {
            let shown = self.preview_from(enc, input, settings, plan, target)?;
            return Ok((baked, shown));
        }
        let chain_input = match settings.downscale {
            Some(spec) => self.downscale(&mut enc, &input, spec),
            None => input,
        };
        let baked = self.encode_read(&mut enc, &chain_input);
        let shown = self.encode_preview(&mut enc, chain_input, settings, plan, target)?;
        let shown = self.encode_read(&mut enc, &shown);
        let mut images = self.finish_reads(enc, vec![baked, shown])?.into_iter();
        let (baked, shown) = (images.next().expect("baked"), images.next().expect("shown"));
        Ok((baked, shown))
    }

    /// The source picture (before any stage) box-filtered to `size`: the
    /// original Compare shows, at the size it's shown.
    pub fn fit_source(&mut self, size: (u32, u32)) -> Result<Image> {
        let (_, source) = self.source.as_ref().context("no picture loaded")?;
        let tex = texture(&self.device, (source.width, source.height), wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST, "compare source");
        self.queue.write_texture(
            tex.as_image_copy(),
            &source.rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(source.width * 4), rows_per_image: Some(source.height) },
            tex.size(),
        );
        let size = (size.0.max(1), size.1.max(1));
        let out = texture(&self.device, size, wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC, "compare fit");
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        self.dispatch(&mut enc, &self.area, &tex, &out, &[source.width, source.height, size.0, size.1], size);
        self.read_back(enc, &out)
    }

    /// The preview from a baked chain input (see `bake`).
    pub fn render_preview_baked(&mut self, settings: &Settings, plan: preview::PreviewPlan, target: impl Into<PreviewTarget>, baked: &Image) -> Result<Image> {
        let target = target.into();
        self.begin(settings, Some((baked.width, baked.height)))?;
        self.last_interim = false;
        if self.show_as_is(settings, plan, target, (baked.width, baked.height)) {
            self.pending_frame = false;
            return Ok(baked.clone());
        }
        let tex = self.upload(baked);
        let enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        self.preview_from(enc, tex, settings, plan, target)
    }

    // At 1:1 the cached frame itself can go straight to the window.
    fn show_as_is(&self, settings: &Settings, plan: preview::PreviewPlan, target: PreviewTarget, (w, h): (u32, u32)) -> bool {
        self.raw_readback() && settings.shader.is_none() && settings.glitch.is_none() && target == PreviewTarget::Fit
            && (w, h) == (plan.display_width, plan.display_height) && plan.whole_pixel_grids(w, h)
    }

    fn preview_from(&mut self, mut enc: wgpu::CommandEncoder, chain_input: wgpu::Texture, settings: &Settings, plan: preview::PreviewPlan, target: PreviewTarget) -> Result<Image> {
        let shown = self.encode_preview(&mut enc, chain_input, settings, plan, target)?;
        self.read_back(enc, &shown)
    }

    fn draw_crt(&mut self, enc: &mut wgpu::CommandEncoder, input: &wgpu::Texture, size: (u32, u32), frame: usize) -> Result<wgpu::Texture> {
        let crt = self.chain.as_mut().expect("loaded");
        if crt.output.as_ref().is_some_and(|t| (t.width(), t.height()) != size) {
            crt.output = None;
        }
        let out = crt.output.get_or_insert_with(|| texture(
            &self.device, size,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
            "CRT render",
        ));
        let view = out.create_view(&Default::default());
        let size = Size::new(size.0, size.1);
        crt.chain.frame(
            input,
            &Viewport { x: 0.0, y: 0.0, mvp: None, output: WgpuOutputView::new_from_raw(&view, size, out.format()), size },
            enc, frame, None,
        ).map_err(|e| anyhow!("shader: {e}"))?;
        Ok(out.clone())
    }

    /// The preview's GPU work from the chain input: the texture to show.
    fn encode_preview(&mut self, enc: &mut wgpu::CommandEncoder, chain_input: wgpu::Texture, settings: &Settings, plan: preview::PreviewPlan, target: PreviewTarget) -> Result<wgpu::Texture> {
        let chain_input = self.apply_glitch(enc, chain_input, settings);
        let mut size = (plan.render_width.max(1), plan.render_height.max(1));
        let display = (plan.display_width.max(1), plan.display_height.max(1));
        let rendered = if settings.shader.is_some() {
            let input = self.shader_input(enc, &chain_input);
            self.draw_crt(enc, &input, size, settings.frame)?
        } else {
            // Without CRT, a whole-pixel enlargement followed by an area
            // filter onto another whole-pixel grid never mixes source pixels.
            // Skip the 6x intermediate. Check actual rows (including One
            // field) and both grids, since the planner may cap a large input.
            let (iw, ih) = (chain_input.width(), chain_input.height());
            if let PreviewTarget::Viewport { picture, origin, size: visible } = target {
                // A whole-pixel nearest expansion has the same covered
                // areas as the input itself, even after a fractional zoom.
                if size.0 % iw == 0 && size.1 % ih == 0 {
                    return self.preview_viewport(enc, &chain_input, picture, origin, visible);
                }
            }
            if target == PreviewTarget::Fit && plan.whole_pixel_grids(iw, ih) {
                size = display;
                if size == (iw, ih) {
                    return Ok(chain_input);
                }
            }
            let out = texture(&self.device, size, wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING, "preview render");
            self.dispatch(enc, &self.nearest, &chain_input, &out, &[iw, ih, size.0, size.1], size);
            out
        };
        if let PreviewTarget::Viewport { picture, origin, size: visible } = target {
            return self.preview_viewport(enc, &rendered, picture, origin, visible);
        }
        if target == PreviewTarget::Full || size == display {
            return Ok(rendered);
        }
        let shown = texture(
            &self.device,
            display,
            wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
            "preview display",
        );
        self.dispatch(enc, &self.area, &rendered, &shown, &[size.0, size.1, shown.width(), shown.height()], (shown.width(), shown.height()));
        Ok(shown)
    }

    /// Scale and crop in one pass. At 1200% the virtual picture can far
    /// exceed the device's texture limit. Only the visible part is real.
    fn preview_viewport(&self, enc: &mut wgpu::CommandEncoder, src: &wgpu::Texture,
                        picture: (u32, u32), origin: (u32, u32), size: (u32, u32)) -> Result<wgpu::Texture> {
        if size.0 == 0 || size.1 == 0 || size.0.max(size.1) > self.max_side
            || size.0 > picture.0.saturating_sub(origin.0) || size.1 > picture.1.saturating_sub(origin.1)
        {
            return Err(anyhow!("invalid preview viewport {size:?} at {origin:?} in {picture:?}"));
        }
        if size == picture && size == (src.width(), src.height()) {
            return Ok(src.clone());
        }
        let shown = texture(&self.device, size, wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC, "preview viewport");
        let dims = [src.width(), src.height(), picture.0, picture.1, origin.0, origin.1, size.0, size.1];
        self.dispatch(enc, &self.preview_area, src, &shown, &dims, size);
        Ok(shown)
    }

    /// An exported frame at exactly `out`: the chain at the size the preview
    /// renders it (`export::render_size`), box-filtered to `out` as the
    /// preview is to its window — so an export is the preview's picture (the
    /// Mac's SupersampledPass). Without the CRT, the chain input enlarged
    /// with hard edges to the next whole multiple and filtered down (the
    /// Mac's ShaderBypass).
    pub fn render_export(&mut self, settings: &Settings, out: (u32, u32), earlier: Option<&mut FrameVisitor<'_>>) -> Result<Image> {
        self.begin(settings, None)?;
        let t = std::time::Instant::now();
        let input = self.prepare(settings, earlier)?;
        self.last_prepare_ms = t.elapsed().as_secs_f64() * 1000.0;
        let (enc, tex) = self.encode_export(settings, out, input)?;
        self.read_back(enc, &tex)
    }

    /// Movie frames arrive with Digital and NTSC already applied, in order.
    /// While the GPU works, prepare the next frame on this same thread. No
    /// second engine, concurrent shader mutation or extra frame queue.
    pub fn movie_frame<T>(&mut self, pixels: impl std::borrow::Borrow<Image>, settings: &Settings, out: (u32, u32),
                          prepare_next: impl FnOnce() -> T, write: impl FnOnce(&[u8]) -> Result<()>) -> Result<T> {
        let image = pixels.borrow();
        self.begin_with_size(settings, None, Some((image.width, image.height)))?;
        self.prepare_shader(settings)?;
        let input = self.upload(image);
        drop(pixels);
        let (enc, tex) = self.encode_export(settings, out, input)?;
        self.write_movie(enc, &tex, prepare_next, write)
    }

    fn write_movie<T>(&mut self, mut enc: wgpu::CommandEncoder, tex: &wgpu::Texture,
                      prepare_next: impl FnOnce() -> T, write: impl FnOnce(&[u8]) -> Result<()>) -> Result<T> {
        let reuse = self.movie_buffer.take();
        let read = self.encode_read_into(&mut enc, tex, reuse);
        let next = self.submit_and_wait(enc, std::slice::from_ref(&read), prepare_next)?;
        // A tight, ordinary readback can go straight into Media Foundation.
        // Padded rows and old drivers use exactly the preview's conversion.
        let result = if read.stride == tex.width() * 4 && self.raw_readback() {
            let data = read.buffer.slice(..).get_mapped_range().context("read movie frame from the graphics device")?;
            write(&data)
        } else {
            write(&self.read_image(&read)?.rgba)
        };
        read.buffer.unmap();
        self.movie_buffer = Some(read.buffer);
        result?;
        Ok(next)
    }

    fn encode_export(&mut self, settings: &Settings, out: (u32, u32), input: wgpu::Texture) -> Result<(wgpu::CommandEncoder, wgpu::Texture)> {
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let chain_input = match settings.downscale {
            Some(spec) => self.downscale(&mut enc, &input, spec),
            None => input,
        };
        let chain_input = self.apply_glitch(&mut enc, chain_input, settings);
        // A Screen Loop also draws this frame's TV picture for the camera.
        self.howl_feed(&mut enc, &chain_input, settings)?;
        self.encode_output(enc, settings, out, &chain_input)
    }

    fn encode_output(&mut self, mut enc: wgpu::CommandEncoder, settings: &Settings, out: (u32, u32),
                     chain_input: &wgpu::Texture) -> Result<(wgpu::CommandEncoder, wgpu::Texture)> {
        let (iw, ih) = (chain_input.width(), chain_input.height());
        let max = self.max_side;
        let fits = |size: (u32, u32)| size.0 >= 1 && size.1 >= 1 && size.0 <= max && size.1 <= max;
        if !fits(out) {
            return Err(anyhow!("this PC's graphics device can't make a {} × {} picture (1 to {max} px on a side): export it smaller", out.0, out.1));
        }
        let render_size = match &settings.shader {
            Some(_) => export::render_size((iw, ih), out),
            None => {
                let k = out.1.div_ceil(ih).max(out.0.div_ceil(iw)).max(1);
                let whole = if out.1 % ih == 0 && out.0 % iw == 0 { out } else { (iw * k, ih * k) };
                // The one multiple is the taller side's: with One field, or
                // a picture nearly the export's size, the other side
                // overshoots (1920 × 540 to 4096 × 2304 is ×5: 9600 wide).
                // Past what the device can hold, straight to the size asked.
                if fits(whole) { whole } else { out }
            }
        };
        if !fits(render_size) {
            return Err(anyhow!(
                "this PC's graphics device can't render the CRT at {} × {} for this export (at most {max} px on a side): use a smaller Downscale, or export it smaller",
                render_size.0,
                render_size.1
            ));
        }
        let rendered = if settings.shader.is_some() {
            let input = self.shader_input(&mut enc, chain_input);
            self.draw_crt(&mut enc, &input, render_size, settings.frame)?
        } else {
            let usage = wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING;
            let tex = texture(&self.device, render_size, usage, "export render");
            self.dispatch(&mut enc, &self.nearest, chain_input, &tex, &[iw, ih, render_size.0, render_size.1], render_size);
            tex
        };
        if render_size == out {
            return Ok((enc, rendered));
        }
        let shown = texture(&self.device, out, wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING, "export");
        self.dispatch(&mut enc, &self.area, &rendered, &shown, &[render_size.0, render_size.1, out.0, out.1], out);
        Ok((enc, shown))
    }

    /// The source after the NTSC stage, on the GPU (cached until the source,
    /// NTSC settings or frame change).
    fn prepare(&mut self, settings: &Settings, earlier: Option<&mut FrameVisitor<'_>>) -> Result<wgpu::Texture> {
        let frame = self.prepare_frame(settings, earlier)?;
        Ok(self.upload_prepared(frame).0)
    }

    fn prepare_frame(&mut self, settings: &Settings, earlier: Option<&mut FrameVisitor<'_>>) -> Result<Prepared> {
        let (id, source) = self.source.as_ref().context("no picture loaded")?;
        let key = prepared_key(*id, settings);
        if let Some(p) = self.prepared.take().filter(|p| p.key == key) {
            self.last_interim = false;
            return Ok(p);
        }
        let mut pixels = source.clone();
        self.preview_cpu_stages(settings, &mut pixels, earlier)?;
        Ok(Prepared { key, frame: PreparedFrame::Pixels(pixels), downscaled: None })
    }

    /// A frame whose CPU stages (`cpu_stages` with these settings) already
    /// ran elsewhere — playback's producer thread: `clean` becomes the
    /// source, `processed` what the GPU stages start from.
    pub fn set_prepared(&mut self, clean: Image, processed: Image, settings: &Settings) {
        self.set_source(clean);
        let key = prepared_key(self.source.as_ref().expect("set").0, settings);
        self.prepared = Some(Prepared { key, frame: PreparedFrame::Pixels(processed), downscaled: None });
    }

    /// Return ownership of any CPU pixels to the caller for the clip cache.
    fn upload_prepared(&mut self, prepared: Prepared) -> (wgpu::Texture, Option<Image>) {
        let (tex, pixels) = match prepared.frame {
            PreparedFrame::Pixels(img) => (self.upload(&img), Some(img)),
            PreparedFrame::Uploaded(tex) => (tex, None),
        };
        if !self.last_interim {
            self.prepared = Some(Prepared { frame: PreparedFrame::Uploaded(tex.clone()), ..prepared });
        }
        (tex, pixels)
    }

    fn upload(&mut self, pixels: &Image) -> wgpu::Texture {
        // A baked frame or a movie can overwrite the previous source too.
        self.prepared = None;
        let size = (pixels.width, pixels.height);
        let tex = self.upload_texture.take().filter(|t| (t.width(), t.height()) == size).unwrap_or_else(|| {
            texture(&self.device, size, wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC, "source")
        });
        self.upload_texture = Some(tex.clone());
        self.queue.write_texture(
            tex.as_image_copy(),
            &pixels.rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pixels.width * 4), rows_per_image: Some(pixels.height) },
            tex.size(),
        );
        tex
    }

    fn downscale(&self, enc: &mut wgpu::CommandEncoder, src: &wgpu::Texture, spec: DownscaleSpec) -> wgpu::Texture {
        let storage = |size: (u32, u32), label: &str| {
            texture(
                &self.device,
                size,
                wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
                label,
            )
        };
        let dst = storage((spec.width, spec.height), "downscaled");
        let (sw, sh) = (src.width(), src.height());
        match spec.method.separable() {
            None => {
                let pipeline = if spec.method == DownscaleMethod::Nearest { &self.nearest } else { &self.area };
                self.dispatch(enc, pipeline, src, &dst, &[sw, sh, spec.width, spec.height], (spec.width, spec.height));
            }
            Some(kind) => {
                // Horizontal into (dw × sh), then vertical into (dw × dh).
                let mid = storage((spec.width, sh), "downscale scratch");
                self.dispatch(enc, &self.separable, src, &mid, &[sw, sh, spec.width, spec.height, kind, 0, 0, 0], (spec.width, sh));
                self.dispatch(enc, &self.separable, &mid, &dst, &[sw, sh, spec.width, spec.height, kind, 1, 0, 0], (spec.width, spec.height));
            }
        }
        dst
    }

    /// What the shader is given: the chain input, or — when that is too
    /// large to render at two rows a line (the Downscale off on a large
    /// picture) — the chain input integrated down to the largest size that
    /// can be (`preview::shader_input`). Mac: Pipeline.shaderInput.
    pub(crate) fn shader_input(&self, enc: &mut wgpu::CommandEncoder, chain_input: &wgpu::Texture) -> wgpu::Texture {
        let from = (chain_input.width(), chain_input.height());
        let size = preview::shader_input(from);
        if size == from {
            return chain_input.clone();
        }
        let out = texture(
            &self.device,
            size,
            wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
            "shader input",
        );
        self.dispatch(enc, &self.area, chain_input, &out, &[from.0, from.1, size.0, size.1], size);
        out
    }

    fn dispatch(&self, enc: &mut wgpu::CommandEncoder, pipeline: &wgpu::ComputePipeline, src: &wgpu::Texture, dst: &wgpu::Texture, uniform: &[u32], grid: (u32, u32)) {
        let bytes: Vec<u8> = uniform.iter().flat_map(|v| v.to_le_bytes()).collect();
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, &bytes);
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&src.create_view(&Default::default())) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&dst.create_view(&Default::default())) },
                wgpu::BindGroupEntry { binding: 2, resource: buffer.as_entire_binding() },
            ],
        });
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: None, timestamp_writes: None });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(grid.0.div_ceil(8), grid.1.div_ceil(8), 1);
    }

    /// The Glitch stage over the chain input, when on: what the simulated TV
    /// shows of it at this moment.
    fn apply_glitch(&mut self, enc: &mut wgpu::CommandEncoder, chain_input: wgpu::Texture, settings: &Settings) -> wgpu::Texture {
        let Some(frame) = &settings.glitch else { return chain_input };
        self.glitch.background = self.glitch_in_background;
        let (w, h) = (chain_input.width(), chain_input.height());
        let plan = self.glitch.plan(glitch::receiver::Raster::new(w as usize, h as usize), frame);
        let out = texture(
            &self.device,
            (w, h),
            wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
            "glitch",
        );
        self.glitch_gpu.encode(&self.device, &self.queue, enc, &chain_input, &out, &plan);
        out
    }

    // Queue writes keep their staging buffers AND destinations until the
    // next submit. A missing preset used to queue a source texture and VCR
    // writes on every playback tick without ever reaching submit.
    fn prepare_shader(&mut self, settings: &Settings) -> Result<()> {
        if let Some(shader) = &settings.shader {
            load_chain_into(&mut self.chain, &self.device, &self.queue, shader, &self.info)?;
        }
        Ok(())
    }

    fn read_back(&mut self, mut enc: wgpu::CommandEncoder, tex: &wgpu::Texture) -> Result<Image> {
        let read = self.encode_read(&mut enc, tex);
        Ok(self.finish_reads(enc, vec![read])?.pop().expect("one"))
    }

    /// Copy a texture into a buffer the CPU can read, once submitted.
    fn encode_read(&mut self, enc: &mut wgpu::CommandEncoder, tex: &wgpu::Texture) -> PendingRead {
        let reuse = self.readbacks.pop();
        self.encode_read_into(enc, tex, reuse)
    }

    fn encode_read_into(&self, enc: &mut wgpu::CommandEncoder, tex: &wgpu::Texture, reuse: Option<wgpu::Buffer>) -> PendingRead {
        let (w, h) = (tex.width(), tex.height());
        let stride = (w * 4).div_ceil(256) * 256;
        let size = u64::from(stride) * u64::from(h);
        let buffer = reuse.filter(|b| b.size() == size).unwrap_or_else(|| self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        }));
        enc.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: Some(h) },
            },
            tex.size(),
        );
        PendingRead { buffer, size: (w, h), stride }
    }

    /// Submit, wait once, and read every buffer back — or say what the
    /// device made of it: an error it reported, or that it is gone.
    fn finish_reads(&mut self, enc: wgpu::CommandEncoder, reads: Vec<PendingRead>) -> Result<Vec<Image>> {
        self.submit_and_wait(enc, &reads, || ())?;
        let images = reads.iter().map(|r| self.read_image(r)).collect::<Result<Vec<_>>>()?;
        // Next time the baked frame is requested first, then the display.
        self.readbacks.clear();
        for r in reads.into_iter().rev() {
            r.buffer.unmap();
            self.readbacks.push(r.buffer);
        }
        Ok(images)
    }

    fn submit_and_wait<T>(&mut self, enc: wgpu::CommandEncoder, reads: &[PendingRead], overlap: impl FnOnce() -> T) -> Result<T> {
        self.queue.submit([enc.finish()]);
        self.pending_frame = false;
        let mapped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for r in reads {
            let mapped = mapped.clone();
            r.buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
                if result.is_ok() {
                    mapped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
        let next = overlap();
        let within = if self.software() { SOFTWARE_ANSWERS_WITHIN } else { DEVICE_ANSWERS_WITHIN };
        self.poll_device(wgpu::PollType::Wait { submission_index: None, timeout: Some(within) })?;
        if mapped.load(std::sync::atomic::Ordering::SeqCst) != reads.len() {
            return Err(anyhow!("the picture couldn't be read back from the graphics device"));
        }
        Ok(next)
    }

    fn poll_device(&mut self, mode: wgpu::PollType) -> Result<()> {
        // (wgpu panics in `poll` when the device is lost under it — "Error
        // in Device::poll: Validation Error … Parent device is lost", the
        // render thread's entry in the RTX 2050 log of 2026-11-30. That is a
        // lost device, to be said as one.)
        let device = self.device.clone();
        let polled = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || device.poll(mode))) {
            Ok(polled) => polled,
            Err(_) => {
                if let Ok(mut lost) = self.watch.lost.lock() {
                    lost.get_or_insert("it was lost while it worked".to_string());
                }
                return Err(anyhow!("the graphics device was lost ({})", self.lost().unwrap_or_default()));
            }
        };
        if let Some(why) = self.lost() {
            return Err(anyhow!("the graphics device was lost ({why})"));
        }
        if let Err(e) = polled {
            // Not to be waited on again (dropping a device waits for it).
            self.hung = true;
            let within = if self.software() { SOFTWARE_ANSWERS_WITHIN } else { DEVICE_ANSWERS_WITHIN };
            return Err(anyhow!("the graphics device didn't finish the frame in {} s ({e})", within.as_secs()));
        }
        if let Some(e) = self.watch.take_error() {
            return Err(anyhow!("the graphics device reported an error: {e}"));
        }
        Ok(())
    }

    fn read_image(&self, r: &PendingRead) -> Result<Image> {
        self.read_image_into(r, Vec::new())
    }

    fn read_image_into(&self, r: &PendingRead, mut rgba: Vec<u8>) -> Result<Image> {
        let (w, h) = r.size;
        let data = r.buffer.slice(..).get_mapped_range().context("read picture from the graphics device")?;
        let row = (w * 4) as usize;
        rgba.clear();
        rgba.reserve(row * h as usize);
        if r.stride as usize == row {
            rgba.extend_from_slice(&data[..row * h as usize]);
        } else {
            for line in data.chunks(r.stride as usize) {
                rgba.extend_from_slice(&line[..row]);
            }
        }
        drop(data);
        // (Staged for tests: the old driver's encoding. Then, where
        // the self-test found it, real or staged: undone.)
        let (encode, decode) = srgb_tables();
        for table in [self.stage_srgb_readback.then_some(encode), self.readback_is_srgb.then_some(decode)].into_iter().flatten() {
            for px in rgba.chunks_exact_mut(4) {
                for c in &mut px[..3] {
                    *c = table[*c as usize];
                }
            }
        }
        Ok(Image::new(w, h, rgba))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // A device that stopped answering is left where it is: releasing it
        // waits for the work it never finished.
        if self.hung {
            std::mem::forget(self.device.clone());
            std::mem::forget(self.queue.clone());
        }
    }
}

/// The same removal codes apply to the window's and the effects' devices.
#[cfg(windows)]
pub fn dx12_reason(code: u32) -> String {
    let name = match code {
        0x887A_0005 => "DXGI_ERROR_DEVICE_REMOVED",
        0x887A_0006 => "DXGI_ERROR_DEVICE_HUNG (it stopped answering and Windows reset it)",
        0x887A_0007 => "DXGI_ERROR_DEVICE_RESET",
        0x887A_0020 => "DXGI_ERROR_DRIVER_INTERNAL_ERROR",
        0x8007_000E => "E_OUTOFMEMORY",
        _ => "an error",
    };
    format!("{name} ({code:#010X})")
}

/// sRGB's two curves over a byte: linear to sRGB, and back.
fn srgb_tables() -> &'static ([u8; 256], [u8; 256]) {
    static TABLES: std::sync::OnceLock<([u8; 256], [u8; 256])> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let (mut encode, mut decode) = ([0u8; 256], [0u8; 256]);
        for i in 0..256 {
            let v = i as f64 / 255.0;
            let e = if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
            let d = if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
            encode[i] = (e * 255.0).round().clamp(0.0, 255.0) as u8;
            decode[i] = (d * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        (encode, decode)
    })
}

/// The average color of a picture (R, G, B; 0–255).
fn mean_color(image: &Image) -> [f64; 3] {
    let mut sum = [0f64; 3];
    for px in image.rgba.chunks_exact(4) {
        for c in 0..3 {
            sum[c] += px[c] as f64;
        }
    }
    let n = (image.rgba.len() / 4).max(1) as f64;
    [sum[0] / n, sum[1] / n, sum[2] / n]
}

struct PendingRead {
    buffer: wgpu::Buffer,
    size: (u32, u32),
    stride: u32,
}

/// The folder of RetroArch's slang shaders: `NTSCRT_SHADERS`, else a
/// `shaders` folder next to the program, else `Vendor/slang-shaders` in a
/// folder above it (running from a checkout of the repo).
pub fn find_shaders() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("NTSCRT_SHADERS") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent();
    if let Some(d) = dir {
        if d.join("shaders/crt").is_dir() {
            return Some(d.join("shaders"));
        }
    }
    while let Some(d) = dir {
        let candidate = d.join("Vendor/slang-shaders");
        if candidate.join("crt").is_dir() {
            return Some(candidate);
        }
        dir = d.parent();
    }
    None
}

/// The bundled presets folder: `NTSCRT_PRESETS`, else `presets` next to the
/// program, else `presets` in a folder above it (a checkout of the repo).
pub fn find_presets() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("NTSCRT_PRESETS") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent();
    while let Some(d) = dir {
        let candidate = d.join("presets");
        if candidate.is_dir() && std::fs::read_dir(&candidate).ok()?.flatten().any(|e| e.path().extension().is_some_and(|x| x == "json")) {
            return Some(candidate);
        }
        dir = d.parent();
    }
    None
}

/// The Mac app's seven CRT shaders (`Presets.all`), in its order.
pub const CRT_SHADERS: [(&str, &str, &str); 7] = [
    ("aperture", "CRT Aperture", "crt/crt-aperture.slangp"),
    ("easymode", "CRT Easymode", "crt/crt-easymode.slangp"),
    ("glow_gauss", "CRT Glow (Gaussian)", "crt/crtglow_gauss.slangp"),
    ("glow_lanczos", "CRT Glow (Lanczos)", "crt/crtglow_lanczos.slangp"),
    ("hyllian", "CRT Hyllian", "crt/crt-hyllian.slangp"),
    ("royale", "CRT Royale", "crt/crt-royale.slangp"),
    ("sim", "CRT Sim", "crt/crtsim.slangp"),
];

/// The Mac app's own starting values for some shaders (`AppState.appShaderDefaults`).
pub fn app_shader_defaults(id: &str) -> Vec<(String, f32)> {
    match id {
        "glow_gauss" | "glow_lanczos" => {
            vec![("BOOST".into(), 1.1), ("GLOW_ROLLOFF".into(), 2.4), ("BLOOM_STRENGTH".into(), 0.1)]
        }
        _ => Vec::new(),
    }
}

/// Load `shader`'s preset into `slot` (unless it's loaded already) and set
/// its parameters: the given values over the preset's own.
fn load_chain_into(slot: &mut Option<Chain>, device: &Arc<wgpu::Device>, queue: &Arc<wgpu::Queue>, shader: &ShaderSpec, adapter: &wgpu::AdapterInfo) -> Result<()> {
    if slot.as_ref().map(|c| &c.preset) != Some(&shader.preset) {
        *slot = None;
        let initial = preset_parameters(&shader.preset)?.into_iter().map(|p| (p.name, p.initial)).collect();
        let mut preset = ShaderPreset::try_parse(&shader.preset, ShaderFeatures::NONE).map_err(|e| anyhow!("preset: {e}"))?;
        // The pinned librashader 0.12.1 wgpu runtime creates single-level
        // pass textures. A request for mipmaps makes OwnedImage::scale
        // recreate its output every frame, still with one level. Its
        // force_no_mipmaps option skips generation only, not resizing.
        // Match the levels actually sampled. Leave LUTs and files alone.
        for pass in &mut preset.passes {
            pass.meta.mipmap_input = false;
        }
        // The adapter, so the chain builds its passes one at a time on
        // OpenGL; the pipeline cache stays off, as it was.
        let options = FilterChainOptions { force_no_mipmaps: false, enable_cache: false, adapter_info: Some(adapter.clone()) };
        let chain = FilterChain::load_from_preset(preset, device, queue, Some(&options)).map_err(|e| anyhow!("shader {}: {e}", shader.preset.display()))?;
        *slot = Some(Chain { preset: shader.preset.clone(), chain, output: None, initial });
    }
    let c = slot.as_mut().expect("loaded");
    let params = c.chain.parameters();
    for (name, value) in &c.initial {
        let v = shader.params.iter().find(|(n, _)| n == name).map_or(*value, |(_, v)| *v);
        params.set_parameter_value(name, v);
    }
    // Names this preset doesn't have are skipped, as the Mac skips them: a
    // keyframe made under another CRT shader carries that shader's values
    // (CRT Sim's BloomPower into Glow, issue #7), and looks saved with one
    // can too. The command line checks the names people type itself.
    Ok(())
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn still_preview_reuses_only_the_exact_upstream_picture() {
        let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut engine) = Engine::new() else { eprintln!("no GPU: skipped"); return };
        let mut s = Settings {
            ntsc: None, downscale: Some(DownscaleSpec::for_width(80, (160, 120), DownscaleMethod::Area)),
            shader: None, frame: 1, digital: None, glitch: None,
        };
        let texture = |e: &Engine| e.prepared.as_ref().unwrap().downscaled.as_ref().unwrap().1.clone();
        let plan = preview::plan((80, 60), (240, 180), false);
        let pic = |r| Image::new(160, 120, [r, 128, 160, 255].repeat(160 * 120));
        engine.set_source(pic(12));
        let first = engine.render_preview(&s, plan, false, None).unwrap();
        let original = texture(&engine);
        let mut settings = glitch::GlitchSettings::default();
        settings.values.insert("brightness".into(), 0.2);
        s.glitch = Some(glitch::GlitchFrame { settings, time: 0.0, history: None });
        s.frame += 1; // no NTSC noise to reseed
        let changed = engine.render_preview(&s, plan, false, None).unwrap();
        assert!(first != changed);
        assert_eq!(texture(&engine), original);
        s.glitch = None;
        assert!(engine.render_preview(&s, plan, false, None).unwrap() == first);
        s.downscale.as_mut().unwrap().method = DownscaleMethod::Lanczos;
        engine.render_preview(&s, plan, true, None).unwrap();
        assert_ne!(texture(&engine), original);
        let other = texture(&engine);
        engine.set_source(pic(235));
        assert!(engine.render_preview(&s, plan, false, None).unwrap() != first);
        assert_ne!(texture(&engine), other);
        s.ntsc = Some(NtscSettings::Default);
        engine.render_preview(&s, plan, false, None).unwrap();
        let seeded = texture(&engine);
        s.frame += 1;
        let refreshed = engine.render_preview(&s, plan, false, None).unwrap();
        assert_ne!(texture(&engine), seeded);
        engine.set_source(pic(235));
        assert!(engine.render_preview(&s, plan, false, None).unwrap() == refreshed);
        engine.forget_source();
        assert!(engine.prepared.is_none());
    }

    // Count live objects, not process memory. An allocator may keep free pages.
    fn resources(engine: &Engine) -> (isize, isize) {
        let c = engine.device.get_internal_counters().hal;
        (c.buffers.read(), c.textures.read())
    }

    #[test]
    fn refused_playback_frames_and_disabled_stages_do_not_accumulate_gpu_resources() {
        let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut engine) = Engine::new() else { eprintln!("no GPU: skipped"); return };
        let picture = || Image::new(160, 120, [90, 160, 220, 255].repeat(160 * 120));
        let mut tape = glitch::GlitchSettings::default();
        tape.values.insert(glitch::VCR_ID.to_string(), 1.0);
        tape.values.insert("tape_generation".into(), 3.0);
        let mut s = Settings {
            ntsc: None, downscale: None, shader: None, frame: 0, digital: None,
            glitch: Some(glitch::GlitchFrame { settings: tape, time: 0.0, history: None }),
        };
        let plan = preview::plan((160, 120), (320, 240), false);
        engine.set_source(picture());
        engine.render(&s, (160, 120)).unwrap();
        let tape = resources(&engine);
        let mut plain = s.clone();
        plain.glitch = None;
        engine.render(&plain, (160, 120)).unwrap();
        let bypass = resources(&engine);
        engine.forget_source();
        let cleared = resources(&engine);
        // The producer gives the engine a new frame on each playback tick,
        // even when the settings will make the GPU refuse every one.
        s.downscale = Some(DownscaleSpec { width: 640, height: 12800, method: DownscaleMethod::Area, line_height: 1 });
        for _ in 0..12 {
            engine.set_prepared(picture(), picture(), &s);
            assert!(engine.bake_and_preview(&s, plan, false, None).is_err());
        }
        let refused = resources(&engine);
        s.downscale = None;
        s.shader = Some(ShaderSpec { preset: "missing-for-test.slangp".into(), params: vec![] });
        for _ in 0..12 {
            engine.set_source(picture());
            assert!(engine.bake_and_preview(&s, plan, false, None).is_err());
        }
        let missing = resources(&engine);
        eprintln!("live (buffers, textures) on {:?}: tape {tape:?}, bypass {bypass:?}, clear {cleared:?}, rejected playback {refused:?}, missing shader {missing:?}", engine.info.backend);
        assert!(bypass.0 + 11 <= tape.0 && bypass.1 + 3 <= tape.1, "tape work and three half-float pictures should have been freed");
        assert!(cleared.1 < bypass.1, "the source upload should have been freed");
        assert_eq!(refused, cleared, "invalid playback frames queued uploads");
        assert_eq!(missing, cleared, "failed shader loads queued uploads");
        // An error after uploading must not keep an unbounded sequence
        // of staging writes awaiting the next successful submission.
        let mut first = None;
        for _ in 0..12 {
            engine.set_source(picture());
            assert!(engine.render_export(&plain, (0, 480), None).is_err());
            let now = resources(&engine);
            let base = *first.get_or_insert(now);
            assert_eq!(now.1, base.1);
            // wgpu-hal 30 GLES create_buffer skips the increment for
            // emulated MAP_WRITE, but destroy_buffer still decrements it.
            // On that driver only the upper bound is meaningful.
            if engine.info.backend == wgpu::Backend::Gl {
                assert!(now.0 <= base.0);
            } else {
                assert_eq!(now.0, base.0);
            }
        }
        engine.render(&plain, (160, 120)).unwrap();
        let upload = engine.upload_texture.clone().unwrap();
        let readback = engine.readbacks[0].clone();
        let other = Image::new(160, 120, [240, 0, 0, 255].repeat(160 * 120));
        let shown = engine.render_preview_baked(&plain, plan, false, &other).unwrap();
        assert_eq!(shown.rgba[0], 240);
        assert_eq!(engine.upload_texture.as_ref(), Some(&upload));
        assert_eq!(engine.render(&plain, (160, 120)).unwrap().rgba, picture().rgba);
        assert_ne!(engine.readbacks[0], readback, "display resized");
        let readback = engine.readbacks[0].clone();
        engine.set_source(other.clone());
        assert_eq!(engine.render(&plain, (160, 120)).unwrap().rgba, other.rgba);
        assert_eq!(engine.readbacks[0], readback, "same size");
    }
}

#[cfg(test)]
mod adapter_tests {
    #[test]
    fn software_selection_accepts_only_dx12_cpu() {
        use super::*;
        assert!(software_adapter(Backend::Dx12, wgpu::DeviceType::Cpu));
        assert!(!software_adapter(Backend::Dx12, wgpu::DeviceType::IntegratedGpu));
        assert!(!software_adapter(Backend::Vulkan, wgpu::DeviceType::Cpu));
        assert!(!software_adapter(Backend::Dx12, wgpu::DeviceType::DiscreteGpu));
    }
    use super::*;
    use wgpu::DeviceType::*;

    fn a(device_type: wgpu::DeviceType, compute: bool) -> AdapterTraits {
        AdapterTraits { device_type, compute, storage_buffers_per_stage: 8, storage_textures_per_stage: 8 }
    }

    /// Where every adapter can run the engine, the choice is wgpu's own:
    /// discrete before integrated before unknown before the CPU, and the
    /// first listed among equals (wgpu lists Vulkan, then DirectX 12, then
    /// OpenGL).
    #[test]
    fn picks_what_wgpu_would_when_all_can_run_it() {
        assert_eq!(choose_adapter(&[a(IntegratedGpu, true), a(DiscreteGpu, true), a(Cpu, true)]), Some(1));
        assert_eq!(choose_adapter(&[a(IntegratedGpu, true), a(IntegratedGpu, true), a(Cpu, true)]), Some(0));
        assert_eq!(choose_adapter(&[a(Cpu, true), a(Other, true)]), Some(1));
        assert_eq!(choose_adapter(&[a(Cpu, true)]), Some(0));
    }

    /// An OpenGL driver without compute shaders is passed over for Windows'
    /// software DirectX 12 (issue #10: wgpu picked the driver, and the
    /// engine's first compute pipeline panicked).
    #[test]
    fn passes_over_an_adapter_without_compute_shaders() {
        // (Software DirectX 12, then the integrated GPU's old OpenGL driver:
        // the order wgpu lists them in.)
        let old_intel = [a(Cpu, true), a(IntegratedGpu, false)];
        assert_eq!(choose_adapter(&old_intel), Some(0));
        assert_eq!(old_intel[1].unusable(), Some("no compute shaders (OpenGL older than 4.3)"));
        // A newer driver on the same PC is still preferred to the CPU.
        assert_eq!(choose_adapter(&[a(Cpu, true), a(IntegratedGpu, true)]), Some(1));
        // Nothing that can run it: none, not a panic later.
        assert_eq!(choose_adapter(&[a(IntegratedGpu, false)]), None);
        assert_eq!(choose_adapter(&[]), None);
    }

    /// The VCR's kernels bind five storage buffers and a storage texture.
    /// A preferred backend goes first among adapters of a kind, never ahead
    /// of a better kind; an adapter that keeps losing its device goes last.
    #[test]
    fn a_preference_orders_within_a_kind_and_the_avoided_go_last() {
        use wgpu::Backend::*;
        let adapters = [a(DiscreteGpu, true), a(DiscreteGpu, true), a(IntegratedGpu, true), a(Cpu, true), a(Other, false)];
        let backends = [Vulkan, Dx12, Dx12, Dx12, Gl];
        assert_eq!(adapter_order(&adapters, &backends, None, &[]), vec![0, 1, 2, 3]);
        assert_eq!(adapter_order(&adapters, &backends, Some(Dx12), &[]), vec![1, 0, 2, 3]);
        assert_eq!(adapter_order(&adapters, &backends, Some(Vulkan), &[]), vec![0, 1, 2, 3]);
        assert_eq!(adapter_order(&adapters, &backends, None, &[0]), vec![1, 2, 3, 0]);
        assert_eq!(adapter_order(&adapters, &backends, Some(Vulkan), &[0, 1]), vec![2, 3, 0, 1]);
    }

    #[test]
    fn only_the_same_uhd_chips_available_dx12_path_moves_ahead_of_vulkan() {
        use wgpu::Backend::*;
        let gpu = |i| {
            let (device, backend, name) = match i {
                0 => (1, Vulkan, "Intel(R) UHD Graphics"),
                1 => (1, Dx12, "Intel(R) UHD Graphics 620"),
                2 => (2, Dx12, "Intel(R) UHD Graphics"),
                3 => (1, Gl, "Intel(R) UHD Graphics"),
                4 => (1, Vulkan, "Intel(R) Iris(R) Xe Graphics"),
                _ => return None, // discrete, software, or previously failed
            };
            Some(IntegratedGpuInfo { name, vendor: 0x8086, device, backend })
        };
        let mut order = [5, 0, 1, 3, 6];
        prefer_uhd_dx12(&mut order, gpu);
        assert_eq!(order, [5, 1, 0, 3, 6]);
        for mut other in [[0, 2], [0, 3], [4, 1], [0, 6], [1, 0]] {
            let before = other;
            prefer_uhd_dx12(&mut other, gpu);
            assert_eq!(other, before);
        }
    }

    #[test]
    fn a_wgpu_error_is_told_in_a_line() {
        let e = "Validation Error\n\nCaused by:\n  In Device::create_texture, label = 'source'\n    Dimension X value 20000 exceeds the limit of 16384\n";
        assert_eq!(brief_error(e), "Validation Error: In Device::create_texture, label = 'source' Dimension X value 20000 exceeds the limit of 16384");
        assert_eq!(brief_error("Out of Memory"), "Out of Memory");
    }

    #[test]
    fn a_picture_without_a_size_downscales_as_4_to_3() {
        let d = DownscaleSpec::for_width(640, (0, 0), DownscaleMethod::Area);
        assert_eq!((d.width, d.height), (640, 480));
        assert_eq!(DownscaleSpec::for_width(640, (1920, 1080), DownscaleMethod::Area).height, 360);
        assert_eq!(DownscaleSpec::for_width(0, (1920, 1080), DownscaleMethod::Area).width, 16);
        assert_eq!(DownscaleSpec::for_width(1_000_000, (1920, 1080), DownscaleMethod::Area).width, 4096);
    }

    #[test]
    fn needs_room_for_the_vcrs_buffers() {
        let few = AdapterTraits { device_type: DiscreteGpu, compute: true, storage_buffers_per_stage: 4, storage_textures_per_stage: 4 };
        assert!(few.unusable().is_some());
        assert_eq!(choose_adapter(&[few, a(Cpu, true)]), Some(1));
        let most = crate::glitch::vcr::KERNELS.iter().map(|(_, binds)| binds.iter().filter(|b| ![0, 13, 14].contains(*b)).count()).max().unwrap();
        assert_eq!(most as u32, AdapterTraits::STORAGE_BUFFERS, "vcr.rs KERNELS: the most storage buffers one kernel binds");
    }
}

#[cfg(test)]
mod crt_profile;
