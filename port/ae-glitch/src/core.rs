//! The host-independent half of the plugin: one GPU device for the process,
//! a pool of receiver simulations, and "run the Glitch stage on these RGBA8
//! pixels at this moment". The After Effects glue (lib.rs) only converts
//! pixels and reads knobs; the bench example drives this directly.
//!
//! Hosts ask for frames in any order and from several threads at once. The
//! engine's `Renderer` already copes with any order — a moment looks the
//! same however the clock got there (checkpoints every whole second, re-run
//! from the nearest) — so the pool only decides which simulation a request
//! reuses: one per picture size and knob history, the most recent few kept.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use ntscrt_engine::glitch::receiver::Raster;
use ntscrt_engine::glitch::stage::{Gpu, Renderer};
use ntscrt_engine::glitch::{GlitchFrame, GlitchHistory, GlitchSettings};

/// The timing knobs (the ones that change the simulation's history) at
/// every frame from the layer's start to the frame being drawn, when any of
/// them is keyframed. Index i is the frame at `i * frame_duration`.
pub struct TimingHistory {
    pub frame_duration: f64,
    /// The timing knobs' ids, in the order each frame's values are.
    pub ids: Vec<&'static str>,
    pub frames: Vec<Vec<f64>>,
}

impl TimingHistory {
    /// None when every frame has the same timing knobs (no history needed:
    /// the simulation is a function of time alone).
    fn into_history(self, now: &GlitchSettings) -> Option<GlitchHistory> {
        let first = self.frames.first()?;
        if self.frames.iter().all(|f| f == first) {
            return None;
        }
        let mut h = DefaultHasher::new();
        self.frame_duration.to_bits().hash(&mut h);
        for f in &self.frames {
            for v in f {
                v.to_bits().hash(&mut h);
            }
        }
        let id = h.finish();
        let base = now.clone();
        let (ids, frames, fd) = (self.ids, self.frames, self.frame_duration);
        Some(GlitchHistory {
            frame_duration: fd,
            id,
            settings_at: Arc::new(move |t| {
                let i = ((t / fd).round().max(0.0) as usize).min(frames.len() - 1);
                let mut s = base.clone();
                for (id, v) in ids.iter().zip(&frames[i]) {
                    s.values.insert(id.to_string(), *v);
                }
                s
            }),
        })
    }
}

struct GpuCtx {
    device: wgpu::Device,
    queue: wgpu::Queue,
    gpu: Gpu,
    /// One frame on the GPU at a time (the passes keep a scratch texture).
    lock: Mutex<()>,
    adapter: String,
}

fn gpu() -> Result<&'static GpuCtx, String> {
    static CTX: OnceLock<Result<GpuCtx, String>> = OnceLock::new();
    CTX.get_or_init(|| {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .map_err(|e| format!("no graphics adapter: {e}"))?;
        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("ntscrt-ae-glitch"),
            required_features: wgpu::Features::empty(),
            required_limits: adapter.limits(),
            ..Default::default()
        }))
        .map_err(|e| format!("graphics device: {e}"))?;
        let gpu = Gpu::new(&device);
        Ok(GpuCtx { device, queue, gpu, lock: Mutex::new(()), adapter: format!("{} ({:?})", info.name, info.backend) })
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Which graphics adapter frames run on (for the About box and the bench).
pub fn adapter_name() -> String {
    gpu().map(|g| g.adapter.clone()).unwrap_or_else(|e| e)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct PoolKey {
    width: usize,
    height: usize,
    /// The constant timing knobs, or the keyframed history's id.
    timing: u64,
}

const POOL_SIZE: usize = 8;

fn pool() -> &'static Mutex<Vec<(PoolKey, Arc<Mutex<Renderer>>)>> {
    static POOL: OnceLock<Mutex<Vec<(PoolKey, Arc<Mutex<Renderer>>)>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::new()))
}

/// The simulation for this key, most recently used first; a new one (and
/// the least recently used dropped) when there's none.
fn renderer_for(key: PoolKey) -> Arc<Mutex<Renderer>> {
    let mut pool = pool().lock().unwrap_or_else(|p| p.into_inner());
    let r = match pool.iter().position(|(k, _)| *k == key) {
        Some(i) => pool.remove(i).1,
        None => Arc::new(Mutex::new(Renderer::default())),
    };
    pool.insert(0, (key, r.clone()));
    pool.truncate(POOL_SIZE);
    r
}

/// Forget every simulation (the bench uses it to time cold starts).
pub fn clear_pool() {
    pool().lock().unwrap_or_else(|p| p.into_inner()).clear();
}

/// Whether these knobs leave the picture as it is (a healthy TV, no VCR):
/// the stage is then skipped, as the app does.
pub fn is_identity(settings: &GlitchSettings) -> bool {
    *settings == GlitchSettings::default()
}

/// Run the stage over `rgba` (RGBA8, rows packed, `width` × `height`) in
/// place: the field the simulated TV shows at `time` seconds into the layer.
pub fn process(rgba: &mut [u8], width: usize, height: usize, time: f64, settings: &GlitchSettings, history: Option<TimingHistory>) -> Result<(), String> {
    assert_eq!(rgba.len(), width * height * 4, "RGBA8 size");
    if width == 0 || height == 0 || is_identity(settings) {
        return Ok(());
    }
    let ctx = gpu()?;
    let history = history.and_then(|h| h.into_history(settings));
    let timing = match &history {
        Some(h) => h.id,
        None => {
            let mut hash = DefaultHasher::new();
            for (id, v) in settings.timing() {
                id.hash(&mut hash);
                v.to_bits().hash(&mut hash);
            }
            hash.finish()
        }
    };
    let frame = GlitchFrame { settings: settings.clone(), time, history };
    let renderer = renderer_for(PoolKey { width, height, timing });
    let plan = renderer.lock().unwrap_or_else(|p| p.into_inner()).plan(Raster::new(width, height), &frame);

    let _gpu = ctx.lock.lock().unwrap_or_else(|p| p.into_inner());
    let (device, queue) = (&ctx.device, &ctx.queue);
    let size = wgpu::Extent3d { width: width as u32, height: height as u32, depth_or_array_layers: 1 };
    let tex = |usage: wgpu::TextureUsages, label: &str| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage,
            view_formats: &[],
        })
    };
    let input = tex(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST, "glitch in");
    let output = tex(wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC, "glitch out");
    queue.write_texture(
        input.as_image_copy(),
        rgba,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width as u32 * 4), rows_per_image: Some(height as u32) },
        size,
    );
    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    ctx.gpu.encode(device, queue, &mut enc, &input, &output, &plan);
    let row = width * 4;
    let stride = row.div_ceil(256) * 256;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (stride * height) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    enc.copy_texture_to_buffer(
        output.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: Some(height as u32) },
        },
        size,
    );
    queue.submit([enc.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| format!("GPU: {e}"))?;
    let data = buffer.slice(..).get_mapped_range().map_err(|e| format!("GPU readback: {e}"))?;
    for (dst, src) in rgba.chunks_mut(row).zip(data.chunks(stride)) {
        dst.copy_from_slice(&src[..row]);
    }
    Ok(())
}
