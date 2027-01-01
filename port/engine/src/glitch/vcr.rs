//! The VCR's signal path on the GPU (vcr.wgsl): a port of the Mac's
//! `VcrStage.swift`. Each active line is recorded as VHS records it —
//! luminance as FM after pre-emphasis and clipping, chroma heterodyned to
//! 629 kHz under it — and played back through the tape and the heads
//! (spacing and gap losses, noise) and the deck's electronics (FM
//! demodulation, de-emphasis, dropout detection and compensation,
//! color-under recovery with ACC, APC and a color killer). Numbers are NTSC
//! VHS SP (IEC 774-1, vhs-decode).

use super::deck::DeckParams;
use super::receiver::{timing as T, Raster};
use super::tape::{TapeFormat, TapeParams, TapeSystem};
use super::GlitchSettings;
use std::f64::consts::PI;

/// Samples per µs: 8 × the color subcarrier, 1820 a line.
pub fn sample_rate() -> f64 {
    8.0 * T::SUBCARRIER_MHZ
}
pub const SAMPLES_PER_LINE: u32 = 1820;
pub const SEGMENT: u32 = 16;
pub const SEGMENTS: u32 = SAMPLES_PER_LINE.div_ceil(SEGMENT);

/// The graphics memory one frame's working buffers take for a picture of
/// `rows` lines (`VcrGpu::encode`'s `Work`: the tape's signal at 1820
/// samples a line, in eight forms): 95 KB a line, 34 MB at 360 lines,
/// 102 MB at 1080, 1.21 GB at 12,800.
/// The largest single buffer among them (the device has a limit on one
/// buffer and on one binding, apart from memory).
pub fn largest_buffer(rows: u64) -> u64 {
    rows * SAMPLES_PER_LINE as u64 * 8
}

/// All the graphics memory the stage holds for a `width` × `rows` picture
/// played from a tape `generations` copies down: the working buffers, and
/// its half-float pictures (the one it hands on, and up to two it copies
/// between: 8 bytes a pixel each).
pub fn stage_bytes(width: u64, rows: u64, generations: u64) -> u64 {
    work_bytes(rows) + (1 + generations.min(2)) * width * rows * 8
}

pub fn work_bytes(rows: u64) -> u64 {
    let samples = rows * SAMPLES_PER_LINE as u64;
    samples * (4 + 8 + 8 + 4 + 4 + 8 + 4 + 8) + rows * SEGMENTS as u64 * 64 + rows * (8 + 16)
}
pub const CHROMA_LEVEL: f32 = 0.55;
/// Head and preamp noise per sample (carrier = 1): about 34 dB across the
/// FM band, demodulating to a new SP tape's 44 dB luma S/N.
pub const NOISE: f32 = 0.022;
const EMPHASIS_ZERO_MHZ: f64 = 1.0 / (2.0 * PI * 1.3);
const EMPHASIS_POLE_MHZ: f64 = 5.0 / (2.0 * PI * 1.3);
/// The demodulated luma low-pass (its corner is the format's,
/// `TapeSystem::luma_mhz`): fourth-order Butterworth run both ways — a deck's
/// carrier filter is steep, so what an FM demodulator's noise has most of (it
/// rises with frequency) goes with the carrier, and none of it lands on the
/// TV's color.
const LUMA_Q: (f64, f64) = (0.5411961, 1.3065630);
/// The playback noise canceller every VHS deck has after de-emphasis:
/// whatever of the picture lies above CANCELLER_MHZ (3 dB down there: a
/// one-pole low-pass run both ways, 0.6436 of each pass's corner) and within
/// ±CANCELLER_IRE is taken for noise and subtracted. Its level is a choice
/// in the range decks used (a few percent of the picture).
const CANCELLER_MHZ: f64 = 0.9;
const CANCELLER_IRE: f32 = 1.5;
const CHROMA_MHZ: f64 = 0.55;
/// The Sharpness control's delay either side, samples: half a cycle at four
/// fifths of the luma band's edge, where its boost (or cut) peaks (2.0 MHz on
/// VHS).
fn sharpness_step(luma_mhz: f64) -> u32 {
    (sample_rate() / (2.0 * 0.8 * luma_mhz)).round() as u32
}
/// Time constant of the dropout detector's envelope follower, µs.
/// The FM path lags the detector by 14 samples to catch short losses.
const DROPOUT_DETECTOR_US: f64 = 0.9;
pub const LEVELS: u32 = 64;
pub const REACH: u32 = 40;
pub const MAX_SPACING: f32 = 4.0;
pub const FM_REACH: u32 = 47;

/// Carrier-to-noise across the format's FM band (VHS: 1.3–6.6 MHz) with a
/// carrier of 1.
pub fn carrier_to_noise_db(system: TapeSystem) -> f64 {
    let (lo, hi) = system.fm_band_mhz();
    let band = (hi - lo) / (sample_rate() / 2.0);
    let noise = system.noise();
    10.0 * (0.5 / ((noise * noise) as f64 * band)).log10()
}

/// Playback amplitude of a carrier at `mhz` after spacing `d` µm and a gap
/// of `gap` µm, the head crossing the tape at `speed` m/s.
pub fn channel_gain(mhz: f64, d: f64, gap: f64, speed: f64) -> f64 {
    let loss = (-2.0 * PI / speed * d * mhz).exp();
    let x = PI * gap * mhz / speed;
    loss * if x < 1e-6 { 1.0 } else { (x.sin() / x).abs() }
}

/// Spacing-loss filters for one head: the Cauchy kernel of exp(−2πd/λ),
/// convolved with the gap's aperture, over spacing 0–4 µm (on VHS's scale:
/// `fineness` shrinks it to the format's).
pub fn bank(gap: f32, speed: f64, fineness: f64) -> Vec<f32> {
    let taps = (2 * REACH + 1) as usize;
    let mut out = vec![0.0f32; LEVELS as usize * taps];
    let per_us = sample_rate();
    let half = (gap as f64 / speed * per_us / 2.0).max(0.5);
    for i in 0..LEVELS as usize {
        let t = i as f64 / (LEVELS - 1) as f64;
        let d = MAX_SPACING as f64 * t * t;
        let c = (d * fineness / speed * per_us).max(1e-4);
        for k in -(REACH as i64)..=REACH as i64 {
            let kd = k as f64;
            let w = (((kd + half) / c).atan() - ((kd - half) / c).atan()) / (2.0 * PI * half);
            out[i * taps + (k + REACH as i64) as usize] = w as f32;
        }
    }
    out
}

/// Symmetric 61-tap Hamming-windowed VHS record low-pass. The last
/// slot pads the 31 center-to-edge values to eight WGSL vectors.
fn record_taps() -> &'static [f32; 32] {
    static TAPS: std::sync::OnceLock<[f32; 32]> = std::sync::OnceLock::new();
    TAPS.get_or_init(|| {
        let f = TapeSystem::Vhs.record_mhz() / sample_rate();
        let mut taps = [0.0; 32];
        taps[0] = 2.0 * f;
        for (i, t) in taps.iter_mut().enumerate().take(31).skip(1) {
            let x = PI * i as f64;
            *t = (2.0 * f * x).sin() / x * (0.54 + 0.46 * (x / 30.0).cos());
        }
        let gain = 2.0 * taps.iter().sum::<f64>() - taps[0];
        taps.map(|t| (t / gain) as f32)
    })
}

/// The FM band's analytic band-pass (Kaiser-windowed).
pub fn fm_band_taps(band: (f64, f64)) -> Vec<[f32; 2]> {
    let (f1, f2) = band;
    let beta = 6.0;
    let bessel0 = |x: f64| {
        let (mut sum, mut term) = (1.0, 1.0);
        for k in 1..30 {
            term *= (x / (2.0 * k as f64)) * (x / (2.0 * k as f64));
            sum += term;
        }
        sum
    };
    (-(FM_REACH as i64)..=FM_REACH as i64)
        .map(|k| {
            let kd = k as f64;
            let (w1, w2) = (2.0 * PI * f1 / sample_rate(), 2.0 * PI * f2 / sample_rate());
            let (re, im) = if k == 0 {
                ((w2 - w1) / (2.0 * PI), 0.0)
            } else {
                (((w2 * kd).sin() - (w1 * kd).sin()) / (2.0 * PI * kd), ((w1 * kd).cos() - (w2 * kd).cos()) / (2.0 * PI * kd))
            };
            let r = kd / FM_REACH as f64;
            let win = bessel0(beta * (1.0 - r * r).sqrt()) / bessel0(beta);
            [(2.0 * re * win) as f32, (2.0 * im * win) as f32]
        })
        .collect()
}

/// Butterworth low-pass biquad (b0, b1, b2, a1, a2) at `mhz`.
pub(crate) fn low_pass(mhz: f64) -> [f32; 5] {
    low_pass_q(mhz, 0.5f64.sqrt())
}

/// A low-pass biquad with `q`: one section of a higher-order Butterworth.
pub(crate) fn low_pass_q(mhz: f64, q: f64) -> [f32; 5] {
    let k = (PI * mhz / sample_rate()).tan();
    let norm = 1.0 / (1.0 + k / q + k * k);
    let b0 = k * k * norm;
    [b0 as f32, (2.0 * b0) as f32, b0 as f32, (2.0 * (k * k - 1.0) * norm) as f32, ((1.0 - k / q + k * k) * norm) as f32]
}

fn shelf(zero: f64, pole: f64) -> [f32; 3] {
    let a = 2.0 * sample_rate() / (2.0 * PI * zero);
    let b = 2.0 * sample_rate() / (2.0 * PI * pole);
    [((1.0 + a) / (1.0 + b)) as f32, ((1.0 - a) / (1.0 + b)) as f32, ((1.0 - b) / (1.0 + b)) as f32]
}

/// The playing deck's picture controls, as the playback chain uses them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeckPicture {
    /// The aperture corrector's gain: 0 flat; at its peak frequency the
    /// picture comes up by 1 + 2 × this (negative: down).
    pub peaking: f32,
    /// The noise canceller's clip level, IRE.
    pub canceller_ire: f32,
}

impl DeckPicture {
    /// A deck with its controls at their detents (what records a copy).
    pub const NEUTRAL: DeckPicture = DeckPicture { peaking: 0.0, canceller_ire: CANCELLER_IRE };
    /// The aperture corrector's gain with Sharpness at +100%.
    const SHARP_TOP: f32 = 5.0;

    /// Sharpness: its soft end is a raised-cosine roll-off (nothing left at
    /// the peak frequency); its sharp end reaches what a deck's control did
    /// (+11 dB at the peak) a little under half, and goes on well past it: at
    /// full, edges carry a hard bright and dark outline. Noise reduction: the
    /// canceller's clip level — off at 0, rising as the square of the knob to
    /// a deck's fixed 1.5 IRE at half, then doubling every sixth of the
    /// travel to 12 IRE at full. Mac: DeckPicture.
    pub fn new(s: &GlitchSettings) -> Self {
        let k = s.get("deck_sharpness").clamp(-1.0, 1.0) as f32;
        let n = s.get("deck_noise_reduction").clamp(0.0, 1.0) as f32;
        Self {
            peaking: if k < 0.0 { 0.5 * k } else { Self::SHARP_TOP * k.powf(1.5) },
            canceller_ire: CANCELLER_IRE * if n <= 0.5 { 4.0 * n * n } else { 8f32.powf(2.0 * n - 1.0) },
        }
    }
}

/// One active line as the VCR reads it (mirrors the GPU struct, 60 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct VcrLine {
    pub origin_base: i32,
    pub origin_offset: f32,
    pub along0: f32,
    /// Spacing the head brings (worn tip, dirt, debris, slack tape), µm.
    pub spacing: f32,
    pub grease: f32,
    /// The head's read efficiency.
    pub gain: f32,
    pub head: u32,
    /// How far the head is off its own track's center at the line's start
    /// (track pitches), and how that changes per mm along the track.
    pub delta0: f32,
    pub delta_slope: f32,
    /// What the color-under is raised by on playback (DeckParams::color_boost).
    pub color_boost: f32,
    /// And what the head's noise is raised by with it (DeckParams::color_noise).
    pub color_noise: f32,
    /// Rainbow noise (rainbow.rs): the old recording's line timing against
    /// this one's, µs, and how much of its color survives here.
    pub old_shift: f32,
    pub old_level: f32,
    /// How far the deck's color circuit is from having followed the tape's
    /// timing at this line (Simulator::color_lock): the phase its color comes
    /// back turned by at the line's start (radians), and how that grows along
    /// the line (radians per µs).
    pub color_phase: f32,
    pub color_slope: f32,
}

impl Default for VcrLine {
    fn default() -> Self {
        Self { origin_base: 0, origin_offset: 0.0, along0: 0.0, spacing: 0.0, grease: 0.0, gain: 0.0, head: 0,
               delta0: 0.0, delta_slope: 0.0, color_boost: 1.0, color_noise: 1.0, old_shift: 0.0, old_level: 0.0, color_phase: 0.0, color_slope: 0.0 }
    }
}

/// What the VCR needs for one displayed field.
#[derive(Clone, Debug, PartialEq)]
pub struct VcrFieldPlan {
    pub lines: Vec<VcrLine>,
    pub tape: TapeParams,
    pub deck: DeckParams,
    pub format: TapeFormat,
    /// Recorded from another deck's playback over a composite cable (a
    /// copy), rather than from the picture itself: the recording deck has
    /// to separate the picture from the color again.
    pub linked: bool,
    /// How far that deck's picture delay misses its color delay, samples.
    pub yc_mismatch: i32,
    /// On a copy, the generations it was dubbed through, oldest first: the
    /// picture is recorded and played back through each in turn, then
    /// recorded onto this tape.
    pub earlier: Vec<VcrFieldPlan>,
    /// Rainbow noise: how much of the old recordings is there (Intensity),
    /// and the seconds since this recording started (they move).
    pub old_amount: f32,
    pub old_time: f32,
}

impl VcrFieldPlan {
    pub fn new(lines: Vec<VcrLine>, tape: TapeParams, deck: DeckParams, format: TapeFormat) -> Self {
        Self { lines, tape, deck, format, linked: false, yc_mismatch: 0, earlier: Vec::new(), old_amount: 0.0, old_time: 0.0 }
    }
}

/// A copying deck's composite input: a trap at the color subcarrier (Q 1)
/// for the picture, and the color demodulated and low-passed at 1 MHz (two
/// biquads), the picture delayed to match.
fn input_trap() -> [f32; 5] {
    let (w0, q) = (PI / 4.0, 1.0);
    let alpha = w0.sin() / (2.0 * q);
    let a0 = 1.0 + alpha;
    [(1.0 / a0) as f32, (-2.0 * w0.cos() / a0) as f32, (1.0 / a0) as f32, (-2.0 * w0.cos() / a0) as f32, ((1.0 - alpha) / a0) as f32]
}
const INPUT_CHROMA_MHZ: f64 = 1.0;
/// Two Butterworth biquads' delay at low frequencies, in samples.
fn input_chroma_delay() -> i32 {
    (2.0 * 2f64.sqrt() / (2.0 * PI * INPUT_CHROMA_MHZ) * sample_rate()).round() as i32
}

/// The uniforms (mirrors `VcrU` in vcr.wgsl: 12 u32, 52 f32, 2 u32, 42 f32, 8 vec4).
fn uniforms(plan: &VcrFieldPlan, compensate: bool, picture: DeckPicture, raster: &Raster, width: u32, rows: u32, field: u32) -> Vec<u8> {
    let t = &plan.tape;
    let fmt = plan.format;
    let sys = fmt.system;
    let em = shelf(EMPHASIS_ZERO_MHZ, EMPHASIS_POLE_MHZ);
    let de = shelf(EMPHASIS_POLE_MHZ, EMPHASIS_ZERO_MHZ);
    let lp = low_pass_q(sys.luma_mhz(), LUMA_Q.0);
    // The luma low-pass's second section; and the dropout detector's and the
    // noise canceller's steps per sample (constants in the Mac's shader
    // source).
    let lp2 = low_pass_q(sys.luma_mhz(), LUMA_Q.1);
    let doc_step = (1.0 - (-1.0 / (DROPOUT_DETECTOR_US * sample_rate())).exp()) as f32;
    let nc_step = (1.0 - (-2.0 * PI * CANCELLER_MHZ / 0.6436 / sample_rate()).exp()) as f32;
    let cp = low_pass(CHROMA_MHZ);
    let ck = low_pass(INPUT_CHROMA_MHZ);
    let trap = input_trap();
    // The record side's low-pass (TapeSystem::record_mhz).
    let rec = sys.record_mhz();
    let r1 = low_pass_q(rec, LUMA_Q.0);
    let r2 = low_pass_q(rec, LUMA_Q.1);
    let limits = sys.fm_limits_mhz();
    let a = fmt.angle();
    let u32s: [u32; 12] = [
        rows,
        SAMPLES_PER_LINE,
        SEGMENTS,
        width,
        t.seed,
        field,
        compensate as u32,
        FM_REACH,
        LEVELS,
        REACH,
        raster.total_lines() as u32,
        sharpness_step(sys.luma_mhz()),
    ];
    let f32s: [f32; 52] = [
        (T::ACTIVE_LENGTH / width as f64) as f32,
        (1.0 / sample_rate()) as f32,
        T::LINE as f32,
        fmt.line_length() as f32,
        fmt.track_pitch() as f32,
        a.cos() as f32,
        a.sin() as f32,
        fmt.track_start() as f32,
        fmt.head_noise(),
        CHROMA_LEVEL,
        (2.0 * PI * sys.color_under_mhz() / sample_rate()) as f32,
        MAX_SPACING,
        em[0],
        em[1],
        em[2],
        226.0,
        de[0],
        de[1],
        de[2],
        -82.0,
        lp[0],
        lp[1],
        lp[2],
        lp[3],
        lp[4],
        cp[0],
        cp[1],
        cp[2],
        cp[3],
        cp[4],
        0.16,
        0.25,
        t.wear,
        t.dropouts,
        t.scratches,
        t.creases,
        t.edge,
        t.mold,
        t.vaseline,
        t.remanence(),
        t.roughness(),
        t.pinhole_chance(),
        t.flake_chance(),
        T::BURST_AMPLITUDE as f32,
        (fmt.track_pitch() * 1000.0) as f32,
        (fmt.head_width() * 1000.0) as f32,
        (fmt.track_width() * 1000.0) as f32,
        (fmt.track_offset_lines() * raster.scale()) as f32,
        (PI * fmt.azimuth_tan() * sys.fm_mid_mhz() / fmt.writing_speed()) as f32,
        (PI * fmt.azimuth_tan() * sys.color_under_mhz() / fmt.writing_speed()) as f32,
        fmt.head_width() as f32,
        picture.canceller_ire,
    ];
    let link: [u32; 2] = [plan.linked as u32, (input_chroma_delay() - plan.yc_mismatch).clamp(0, 31) as u32];
    let tail: [f32; 42] = [
        trap[0], trap[1], trap[2], trap[3], trap[4], ck[0], ck[1], ck[2], ck[3], ck[4],
        lp2[0], lp2[1], lp2[2], lp2[3], lp2[4], doc_step, nc_step, picture.peaking,
        plan.old_amount, plan.old_time, fmt.width() as f32, sys.reference_width_um() as f32,
        sys.sync_tip_mhz() as f32, (140.0 / sys.deviation_mhz()) as f32, limits.0 as f32, limits.1 as f32,
        if sys == TapeSystem::Vhs { 0.0 } else { 1.0 }, r1[0], r1[1], r1[2], r1[3], r1[4],
        r2[0], r2[1], r2[2], r2[3], r2[4], fmt.modulation_noise() as f32,
        if sys == TapeSystem::Vhs && fmt.speed == 2 { 0.4 } else { 0.0 },
        (1.0 - (-2.0 * PI / sample_rate()).exp()) as f32, 0.0, 0.0,
    ];
    let mut out = Vec::with_capacity(560);
    u32s.iter().for_each(|v| out.extend_from_slice(&v.to_le_bytes()));
    f32s.iter().for_each(|v| out.extend_from_slice(&v.to_le_bytes()));
    link.iter().for_each(|v| out.extend_from_slice(&v.to_le_bytes()));
    tail.iter().chain(record_taps()).for_each(|v| out.extend_from_slice(&v.to_le_bytes()));
    out
}

/// The kernels, compiled once, and their working buffers.
pub struct VcrGpu {
    pipes: Vec<(&'static str, wgpu::ComputePipeline, &'static [u32])>,
    /// The FM band-pass's taps, by format.
    fm_taps: std::sync::Mutex<Vec<(TapeSystem, wgpu::Buffer)>>,
    bank: std::sync::Mutex<Vec<([f32; 4], wgpu::Buffer)>>,
    /// Intermediate pictures between dubbing generations.
    pass_textures: std::sync::Mutex<Vec<wgpu::Texture>>,
    /// The working buffers, kept from frame to frame while the picture has
    /// the same number of lines (as the Mac's VcrStage keeps its own).
    work: std::sync::Mutex<Option<(u64, Work)>>,
}

/// Each kernel uses up to five storage buffers, the adapter minimum
/// for the Windows build. 13 and 14 are the input and output
/// pictures.
pub(crate) const KERNELS: [(&str, &[u32]); 16] = [
    ("vcr_input", &[0, 2, 7, 8, 13, 15]),
    ("vcr_limit", &[0, 2, 7]),
    ("vcr_record", &[0, 2, 7, 8, 15]),
    ("vcr_tape", &[0, 1, 3]),
    ("vcr_magnet", &[0, 1, 2, 3, 4, 15]),
    ("vcr_play", &[0, 1, 3, 4, 5, 11]),
    ("vcr_fmband", &[0, 5, 6, 12, 15]),
    ("vcr_detect", &[0, 4, 15]),
    ("vcr_switch", &[0, 2, 4, 6, 15]),
    ("vcr_demod", &[0, 2, 6, 7]),
    ("vcr_color", &[0, 1, 5, 8]),
    ("vcr_line", &[0, 2, 7, 8]),
    ("vcr_comb", &[0, 2, 7, 8, 16]),
    ("vcr_burst", &[0, 4, 9, 10, 16]),
    ("vcr_acc", &[0, 9, 10]),
    ("vcr_out", &[0, 7, 10, 14, 16]),
];

/// The working buffers one pass uses, shared by the passes of a copy (the
/// GPU runs them in order).
#[derive(Clone)]
struct Work {
    rf: wgpu::Buffer,
    iq: wgpu::Buffer,
    combed: wgpu::Buffer,
    seg: wgpu::Buffer,
    mag: wgpu::Buffer,
    pb: wgpu::Buffer,
    z: wgpu::Buffer,
    luma: wgpu::Buffer,
    chroma: wgpu::Buffer,
    burst: wgpu::Buffer,
    color: wgpu::Buffer,
}

impl VcrGpu {
    pub fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vcr"),
            source: wgpu::ShaderSource::Wgsl(include_str!("vcr.wgsl").into()),
        });
        let pipes = KERNELS
            .iter()
            .map(|(name, binds)| {
                let p = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(name),
                    layout: None,
                    module: &module,
                    entry_point: Some(name),
                    compilation_options: Default::default(),
                    cache: None,
                });
                (*name, p, *binds)
            })
            .collect();
        Self { pipes, fm_taps: Default::default(), bank: Default::default(), pass_textures: Default::default(), work: Default::default() }
    }

    fn upload(device: &wgpu::Device, queue: &wgpu::Queue, data: &[u8], usage: wgpu::BufferUsages) -> wgpu::Buffer {
        let b = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: data.len().max(16) as u64, usage: usage | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        queue.write_buffer(&b, 0, data);
        b
    }

    fn fm_tap_buffer(&self, device: &wgpu::Device, queue: &wgpu::Queue, system: TapeSystem) -> wgpu::Buffer {
        let mut cache = self.fm_taps.lock().expect("fm taps");
        if let Some((_, b)) = cache.iter().find(|(s, _)| *s == system) {
            return b.clone();
        }
        let b = Self::upload(device, queue, bytemuck::cast_slice(&fm_band_taps(system.fm_band_mhz())), wgpu::BufferUsages::STORAGE);
        cache.push((system, b.clone()));
        b
    }

    fn bank_buffer(&self, device: &wgpu::Device, queue: &wgpu::Queue, deck: &DeckParams, format: TapeFormat) -> wgpu::Buffer {
        let (speed, fine) = (format.writing_speed(), format.system.fineness_scale());
        let key = [deck.gap(0), deck.gap(1), speed as f32, fine as f32];
        let mut cache = self.bank.lock().expect("bank");
        if let Some((_, b)) = cache.iter().find(|(k, _)| *k == key) {
            return b.clone();
        }
        let data: Vec<f32> = bank(key[0], speed, fine).into_iter().chain(bank(key[1], speed, fine)).collect();
        let b = Self::upload(device, queue, bytemuck::cast_slice(&data), wgpu::BufferUsages::STORAGE);
        if cache.len() > 8 {
            cache.clear();
        }
        cache.push((key, b.clone()));
        b
    }

    /// The working buffers for a picture of `rows` lines: last frame's when
    /// it had as many, else new ones. Through 0.30.2 they were made new for
    /// every frame — 35 MB of graphics memory asked for and given back
    /// thirty times a second at the default size, 106 MB at 1080 lines —
    /// which a graphics driver's allocator has no reason to enjoy. Every
    /// kernel writes what the next reads, so last frame's contents don't
    /// show (`engine/tests/failures.rs` holds it to that).
    fn work(&self, device: &wgpu::Device, rows: u64) -> Work {
        let mut kept = self.work.lock().expect("vcr work");
        if let Some((n, work)) = kept.as_ref() {
            if *n == rows {
                return work.clone();
            }
        }
        // A resize must not require two full sets of tape buffers.
        *kept = None;
        let samples = rows * SAMPLES_PER_LINE as u64;
        let make = |size: u64| device.create_buffer(&wgpu::BufferDescriptor { label: None, size: size.max(16), usage: wgpu::BufferUsages::STORAGE, mapped_at_creation: false });
        let work = Work {
            rf: make(samples * 4),
            iq: make(samples * 8),
            combed: make(samples * 8),
            seg: make(rows * SEGMENTS as u64 * 64),
            mag: make(samples * 4),
            pb: make(samples * 4),
            z: make(samples * 8),
            luma: make(samples * 4),
            chroma: make(samples * 8),
            burst: make(rows * 8),
            color: make(rows * 16),
        };
        *kept = Some((rows, work.clone()));
        work
    }

    /// The VCR is off: let go of what it kept for the next frame.
    pub fn release(&self) {
        if let Ok(mut work) = self.work.lock() {
            *work = None;
        }
        if let Ok(mut list) = self.pass_textures.lock() {
            list.clear();
        }
    }

    fn pass_texture(&self, device: &wgpu::Device, i: usize, like: &wgpu::Texture) -> wgpu::Texture {
        let mut list = self.pass_textures.lock().expect("pass textures");
        let make = || {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("vcr generation"),
                size: wgpu::Extent3d { width: like.width(), height: like.height(), depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        while list.len() <= i {
            list.push(make());
        }
        list[i].clone()
    }

    /// Play `input` (one row per active line) from tape into `output`
    /// (Rgba16Float, same size) — through every generation it was dubbed
    /// through first, on a copy.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(&self, device: &wgpu::Device, queue: &wgpu::Queue, enc: &mut wgpu::CommandEncoder, input: &wgpu::Texture, output: &wgpu::Texture, plan: &VcrFieldPlan, settings: &GlitchSettings, raster: &Raster, field: u32) {
        let rows = plan.lines.len().min(input.height() as usize) as u64;
        if rows == 0 {
            return;
        }
        {
            let mut list = self.pass_textures.lock().expect("pass textures");
            if list.first().is_some_and(|t| t.size() != input.size()) {
                list.clear();
            }
            list.truncate(plan.earlier.len().min(2));
        }
        let work = self.work(device, rows);
        let mut source = input.clone();
        for (i, generation) in plan.earlier.iter().enumerate() {
            let tex = self.pass_texture(device, i % 2, input);
            self.encode_pass(device, queue, enc, &work, &source, &tex, generation, true, DeckPicture::NEUTRAL, raster, field);
            source = tex;
        }
        self.encode_pass(device, queue, enc, &work, &source, output, plan, settings.flag("dropout_compensation"), DeckPicture::new(settings), raster, field);
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_pass(&self, device: &wgpu::Device, queue: &wgpu::Queue, enc: &mut wgpu::CommandEncoder, work: &Work, input: &wgpu::Texture, output: &wgpu::Texture, plan: &VcrFieldPlan, compensate: bool, picture: DeckPicture, raster: &Raster, field: u32) {
        let rows = plan.lines.len().min(input.height() as usize) as u32;
        if rows == 0 {
            return;
        }
        let width = input.width();
        let bank = self.bank_buffer(device, queue, &plan.deck, plan.format);
        let fm_taps = self.fm_tap_buffer(device, queue, plan.format.system);
        let ubuf = Self::upload(device, queue, &uniforms(plan, compensate, picture, raster, width, rows, field), wgpu::BufferUsages::UNIFORM);
        let lines = Self::upload(device, queue, bytemuck::cast_slice(&plan.lines[..rows as usize]), wgpu::BufferUsages::STORAGE);
        let in_view = input.create_view(&Default::default());
        let out_view = output.create_view(&Default::default());
        let resource = |name: &str, b: u32| -> wgpu::BindingResource<'_> {
            match b {
                0 => ubuf.as_entire_binding(),
                1 => lines.as_entire_binding(),
                2 => work.rf.as_entire_binding(),
                3 => work.seg.as_entire_binding(),
                4 => work.mag.as_entire_binding(),
                5 => work.pb.as_entire_binding(),
                // The record IQ buffer becomes the FM envelope, then
                // the switched carrier. With compensation off demodulate
                // the unmodified signal directly.
                6 if name == "vcr_demod" && compensate => work.iq.as_entire_binding(),
                6 => work.z.as_entire_binding(),
                7 => work.luma.as_entire_binding(),
                8 => work.chroma.as_entire_binding(),
                9 => work.burst.as_entire_binding(),
                10 => work.color.as_entire_binding(),
                11 => bank.as_entire_binding(),
                12 => fm_taps.as_entire_binding(),
                13 => wgpu::BindingResource::TextureView(&in_view),
                14 => wgpu::BindingResource::TextureView(&out_view),
                15 => work.iq.as_entire_binding(),
                _ => work.combed.as_entire_binding(),
            }
        };
        let groups: Vec<wgpu::BindGroup> = self
            .pipes
            .iter()
            .map(|(name, p, binds)| {
                let entries: Vec<wgpu::BindGroupEntry> = binds.iter().map(|b| wgpu::BindGroupEntry { binding: *b, resource: resource(name, *b) }).collect();
                device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some(name), layout: &p.get_bind_group_layout(0), entries: &entries })
            })
            .collect();
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("vcr"), timestamp_writes: None });
        let per_row = rows.div_ceil(64);
        let per_sample = SAMPLES_PER_LINE.div_ceil(64);
        for ((name, p, _), g) in self.pipes.iter().zip(&groups) {
            let (x, y) = match *name {
                "vcr_limit" if plan.format.system != TapeSystem::Vhs || plan.linked => continue,
                "vcr_switch" if !compensate => continue,
                "vcr_record" => (per_row, if plan.linked { 2 } else { 1 }),
                "vcr_detect" | "vcr_burst" => (per_row, 1),
                "vcr_tape" => (SEGMENTS.div_ceil(64), rows),
                "vcr_fmband" => (SAMPLES_PER_LINE.div_ceil(4 * 64), rows),
                "vcr_line" => (per_row, 2),
                "vcr_acc" => (1, 1),
                "vcr_out" => (width.div_ceil(64), rows),
                _ => (per_sample, rows),
            };
            pass.set_pipeline(p);
            pass.set_bind_group(0, g, &[]);
            pass.dispatch_workgroups(x, y, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::naga::{front::wgsl, valid::{Capabilities, ValidationFlags, Validator}};

    #[test]
    fn shader_bindings_match_each_dispatch_even_without_a_gpu() {
        let module = wgsl::parse_str(include_str!("vcr.wgsl")).unwrap();
        let info = Validator::new(ValidationFlags::all(), Capabilities::empty()).validate(&module).unwrap();
        assert_eq!(module.entry_points.len(), KERNELS.len());
        for (i, (name, bindings)) in KERNELS.iter().enumerate() {
            let entry = &module.entry_points[i];
            assert_eq!(entry.name, *name);
            assert_eq!(entry.workgroup_size, [if *name == "vcr_acc" { 1 } else { 64 }, 1, 1]);
            let used = info.get_entry_point(i);
            let actual: Vec<_> = module.global_variables.iter()
                .filter(|(handle, _)| !used[*handle].is_empty())
                .filter_map(|(_, var)| var.binding.as_ref().map(|b| b.binding)).collect();
            assert_eq!(&actual, bindings, "{name}");
        }
    }
}
