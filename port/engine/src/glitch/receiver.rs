//! The TV receiver simulation: a line-by-line port of the Mac's
//! `Receiver.swift` (NTSCTiming, ReceiverRaster, GlitchRandom,
//! ReceiverSimulator, Knobs, ChromaReference). Same arithmetic, same order.
//!
//! It simulates the TV's synchronization circuits scan line by scan line
//! against a signal whose timing and level the tape and reception model can
//! disturb — after Trevor Blackwell's analogtv (xscreensaver): glitches are
//! never drawn, they are how these circuits respond. State depends only on
//! (settings over time, seed), never on the picture, so any moment can be
//! reproduced by simulating from zero.

use std::f64::consts::PI;

use super::deck::{DeckParams, DeckSimulator, DeckSnapshot};
use super::params::GlitchSettings;
use super::rainbow::RainbowNoise;
use super::tape::{as_before, folds, smoothstep, tape_at_with, Fold, TapeFormat, TapeGeometry, TapeParams, TapePosition};
use super::transport::{TransportParams, TransportSimulator, TransportSnapshot};
use super::vcr::{carrier_to_noise_db, VcrFieldPlan, VcrLine};

/// NTSC line timing (SMPTE 170M), in µs.
pub mod timing {
    pub const LINE: f64 = 63.556;
    pub const SYNC: f64 = 4.7;
    pub const BURST_START: f64 = 5.3;
    pub const BURST_END: f64 = 7.8;
    /// The set's 4 µs burst gate, keyed from its own horizontal flyback.
    pub const GATE_START: f64 = 4.55;
    pub const GATE_END: f64 = 8.55;
    pub const ACTIVE_START: f64 = 9.4;
    pub const ACTIVE_LENGTH: f64 = 52.656;
    pub const EQUALIZING_PULSE: f64 = 2.3;
    pub const BROAD_PULSE: f64 = 27.1;
    pub const FIELD_RATE: f64 = 60000.0 / 1001.0;
    pub const LINES_PER_FIELD: f64 = 262.5;
    pub const SUBCARRIER_MHZ: f64 = 315.0 / 88.0;
    /// Color burst direction in the decoder's I/Q plane.
    pub const BURST_I: f64 = 0.5446390350150271;
    pub const BURST_Q: f64 = -0.8386705679454240;
    /// Burst amplitude (20 IRE) on the decoder's luma scale.
    pub const BURST_AMPLITUDE: f64 = 20.0 / 92.5;
    // Smoothstep traverses 10–90% in 0.6084 of its full width. Keep the
    // burst ramps and sample positions in sync with glitch_gate.
    const BURST_HALF_EDGE: f64 = 0.300 / (2.0 * 0.6084);
    const GATE_SAMPLES: usize = 16;
    pub const PORCH_CENTER: f64 = 8.6;

    pub(super) fn burst_in_gate(offset: f64) -> f64 {
        let step = (GATE_END - GATE_START) / GATE_SAMPLES as f64;
        let mut sum = 0.0;
        for i in 0..GATE_SAMPLES {
            let u = offset + GATE_START + (i as f64 + 0.5) * step;
            let d = (u - BURST_START).min(BURST_END - u);
            let t = (0.5 + d / (2.0 * BURST_HALF_EDGE)).clamp(0.0, 1.0);
            sum += t * t * (3.0 - 2.0 * t);
        }
        sum * step / (BURST_END - BURST_START)
    }
}
use timing as T;

/// The simulated raster: the chain input's rows are its active lines, with
/// a vertical blanking interval in NTSC proportion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Raster {
    pub width: usize,
    pub active_lines: usize,
    pub vbi_lines: usize,
    pub pre_eq_end: usize,
    pub vsync_end: usize,
    pub post_eq_end: usize,
}

enum LineKind {
    Equalizing,
    Vsync,
    Normal,
}

impl Raster {
    pub fn new(width: usize, active_lines: usize) -> Self {
        let width = width.max(1);
        let active_lines = active_lines.max(1);
        let v = ((active_lines as f64 * 20.0 / 242.5).round() as usize).max(12);
        let s = (active_lines + v) as f64 / T::LINES_PER_FIELD;
        let eq = ((3.0 * s).round() as usize).max(1);
        Self { width, active_lines, vbi_lines: v, pre_eq_end: eq, vsync_end: 2 * eq, post_eq_end: 3 * eq }
    }
    pub fn total_lines(&self) -> usize {
        self.active_lines + self.vbi_lines
    }
    /// Raster lines per NTSC line.
    pub fn scale(&self) -> f64 {
        self.total_lines() as f64 / T::LINES_PER_FIELD
    }
    fn kind(&self, jf: usize) -> LineKind {
        if jf < self.pre_eq_end {
            LineKind::Equalizing
        } else if jf < self.vsync_end {
            LineKind::Vsync
        } else if jf < self.post_eq_end {
            LineKind::Equalizing
        } else {
            LineKind::Normal
        }
    }
    fn sync_duty(&self, jf: usize) -> f64 {
        match self.kind(jf) {
            LineKind::Equalizing => 2.0 * T::EQUALIZING_PULSE / T::LINE,
            LineKind::Vsync => 2.0 * T::BROAD_PULSE / T::LINE,
            LineKind::Normal => T::SYNC / T::LINE,
        }
    }
    fn has_burst(&self, jf: usize) -> bool {
        jf >= self.post_eq_end
    }
}

/// One screen row of the displayed field (mirrors the GPU struct, 48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Row {
    /// µs from the sync edge of signal line `field_line` to the TV line's start.
    pub u0: f32,
    pub field_line: i32,
    pub len_prev: f32,
    pub len_cur: f32,
    pub len_next: f32,
    pub noise_ire: f32,
    pub hum_ire: f32,
    /// Share of the burst reaching the TV (the VCR's color killer can stop it).
    pub burst_scale: f32,
    /// Noise at the black-level key, including FM loss at that point.
    pub porch_noise_ire: f32,
    pub gate_shift: f32,
    pub pad1: f32,
    pub pad2: f32,
}

/// Everything the GPU stage needs for one displayed field.
#[derive(Clone, Debug)]
pub struct FieldPlan {
    pub raster: Raster,
    pub rows: Vec<Row>,
    /// The VCR's view of the field's active lines, when it is playing.
    pub vcr: Option<VcrFieldPlan>,
    pub chroma_phase: f32,
    pub chroma_gain: f32,
    pub killer: f32,
    pub color_on: bool,
    pub color_envelope: f32,
    pub picture_gain: f32,
    pub cc_bits: u32,
    pub field_index: u32,
    pub settings: GlitchSettings,
    /// Which of the signal's fields this is: even ones are the first video
    /// head's, and sit on a frame's even rows.
    pub signal_field: i64,
    /// Use both fields: the field before this one, from the other head, for
    /// the rows between this one's (Mac: GlitchRenderer.render's `before`).
    pub before: Option<Box<FieldPlan>>,
}

// MARK: deterministic noise — keyed by position, never by call order.

#[inline(always)]
pub(crate) fn mix(z0: u64) -> u64 {
    let mut z = z0.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline(always)]
pub(crate) fn uniform(seed: u64, purpose: u64, a: i64, b: i64) -> f64 {
    let h = mix(seed ^ mix(purpose ^ mix(a as u64 ^ mix(b as u64))));
    (h >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
}

#[inline(always)]
fn uni(seed: u64, purpose: u64, a: i64) -> f64 {
    uniform(seed, purpose, a, 0)
}

#[inline(always)]
pub(crate) fn gauss(seed: u64, purpose: u64, a: i64, b: i64) -> f64 {
    let u1 = uniform(seed, purpose, a, b).max(1e-12);
    let u2 = uniform(seed, purpose.wrapping_add(0x51), a, b);
    (-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()
}

/// Smooth 1-D value noise in [−1, 1] with unit lattice spacing.
pub(crate) fn value(seed: u64, purpose: u64, x: f64) -> f64 {
    let i = x.floor();
    let f = x - i;
    let a = uni(seed, purpose, i as i64) * 2.0 - 1.0;
    let b = uni(seed, purpose, i as i64 + 1) * 2.0 - 1.0;
    let s = f * f * (3.0 - 2.0 * f);
    a + (b - a) * s
}

/// Standard normal CDF.
fn phi(x: f64) -> f64 {
    0.5 * libm::erfc(-x / 2f64.sqrt())
}

#[inline(always)]
pub fn posmod(a: i64, m: i64) -> i64 {
    let r = a % m;
    if r < 0 { r + m } else { r }
}

#[inline(always)]
pub fn floordiv(a: i64, m: i64) -> i64 {
    if a >= 0 { a / m } else { -((-a + m - 1) / m) }
}

// MARK: knobs → circuit constants

#[derive(Clone, Debug)]
struct Knobs {
    settings: GlitchSettings,
    sigma: f64,
    /// What the tuner leaves of the color burst (CompositeSignal::burst_gain).
    burst_gain: f64,
    agc: f64,
    v_total: f64,
    v_lock: f64,
    v_center: f64,
    v_beta: f64,
    h_r: f64,
    kp: f64,
    ki: f64,
    u_max: f64,
    hum_ire: f64,
    /// The VCR is playing; the tape and deck knobs only matter then.
    vcr: bool,
    tape: TapeParams,
    deck: DeckParams,
    transport: TransportParams,
    /// Copies the tape was dubbed through before this one (0: the original).
    generations: i64,
    /// Rainbow noise, when it is on (rainbow.rs).
    rainbow: Option<RainbowNoise>,
    head_switch: f64,
    /// The deck's dropout compensator is on.
    dropout_compensation: bool,
    captions: bool,
    gate_alpha: f64,
    clamp_alpha: f64,
    chroma_alpha: f64,
    acc_gamma: f64,
    killer_kappa: f64,
    color_alpha: f64,
}

impl Knobs {
    fn new(settings: &GlitchSettings, raster: &Raster) -> Self {
        let s = raster.scale();
        let strength = settings.get("signal_strength").clamp(0.0, 1.0);
        // Carrier-to-noise falls linearly from 38 dB to 0 across the knob.
        let antenna = (100.0 * 10f64.powf(-1.9 * strength) - 1.26 * strength.powi(4)).max(0.0);
        // Through the antenna socket the tuner's own noise is in the signal
        // too, and off its channel it passes less of the burst (composite.rs).
        let rf = super::composite::CompositeSignal::new(settings);
        let sigma = if rf.on { (antenna * antenna + super::composite::TUNER_NOISE_IRE * super::composite::TUNER_NOISE_IRE).sqrt() } else { antenna };
        let burst_gain = rf.burst_gain();
        let agc = (strength / 0.45).min(1.0);
        let v_lock = 0.015;
        let v_knob = settings.get("vertical_hold");
        let built_in = 0.002;
        let v_total = built_in + if v_knob < 0.0 { -1.0 } else { 1.0 } * 0.10 * v_knob.abs().powf(1.37);
        let v_center = (built_in / v_lock).asin() / (2.0 * PI);
        let v_beta = 1.0 - (-1.0 / (1.5 * s)).exp();
        let h_knob = settings.get("horizontal_hold").abs();
        let kp_n = 0.04 * 10f64.powf(settings.get("afc_speed").clamp(0.0, 1.0));
        let edge = 0.04 * 10f64.powf(0.5) / (2.0 * PI);
        let h_free = if h_knob <= 0.35 { edge * (h_knob / 0.35).powi(2) } else { edge + 0.0265 * (h_knob - 0.35) / 0.65 };
        let h_r = if settings.get("horizontal_hold") < 0.0 { -1.0 } else { 1.0 } * h_free / s;
        Self {
            settings: settings.clone(),
            sigma,
            burst_gain,
            agc,
            v_total,
            v_lock,
            v_center,
            v_beta,
            h_r,
            kp: kp_n / s,
            ki: (kp_n / 1.4).powi(2) / (s * s),
            u_max: 0.0,
            hum_ire: settings.get("hum") * 60.0,
            vcr: settings.vcr(),
            tape: TapeParams::new(settings),
            deck: DeckParams::new(settings),
            transport: TransportParams::new(settings),
            generations: (settings.get("tape_generation").round() as i64).clamp(0, 3),
            rainbow: RainbowNoise::new(settings),
            head_switch: settings.get("head_switch"),
            dropout_compensation: settings.flag("dropout_compensation"),
            captions: settings.flag("closed_captions"),
            gate_alpha: 1.0 - (-1.0 / (6.0 * s)).exp(),
            clamp_alpha: 1.0 - (-1.0 / (2.0 * s)).exp(),
            chroma_alpha: 1.0 - (-1.0 / (4.0 * s)).exp(),
            acc_gamma: 1.0 - (-1.0 / (8.0 * s)).exp(),
            killer_kappa: 1.0 - (-1.0 / (15.0 * s)).exp(),
            color_alpha: 1.0 - (-1.0 / (2.0 * s)).exp(),
        }
    }
}

/// Public view of the knob constants the GPU stage needs.
pub struct DrawConstants {
    pub agc: f64,
    pub clamp_alpha: f64,
    pub chroma_alpha: f64,
    pub acc_gamma: f64,
    pub killer_kappa: f64,
    pub color_alpha: f64,
}

pub fn draw_constants(settings: &GlitchSettings, raster: &Raster) -> DrawConstants {
    let k = Knobs::new(settings, raster);
    DrawConstants {
        agc: k.agc, clamp_alpha: k.clamp_alpha, chroma_alpha: k.chroma_alpha,
        acc_gamma: k.acc_gamma, killer_kappa: k.killer_kappa, color_alpha: k.color_alpha,
    }
}

/// The TV's color reference: oscillator phase, ACC gain, color killer.
#[derive(Clone, Copy, Debug)]
struct ChromaReference {
    phase: f64,
    gain: f64,
    killer: f64,
    color_on: bool,
    envelope: f64,
}

impl ChromaReference {
    fn new() -> Self {
        Self { phase: 0.0, gain: 1.0, killer: 1.0, color_on: true, envelope: 1.0 }
    }
    fn step(&mut self, gi: f64, gq: f64, k: &Knobs) {
        let b0 = T::BURST_AMPLITUDE;
        let mag = (gi * gi + gq * gq).sqrt();
        let (c, s) = ((-self.phase).cos(), (-self.phase).sin());
        let ri = gi * c - gq * s;
        let rq = gi * s + gq * c;
        let dot = ri * T::BURST_I + rq * T::BURST_Q;
        let cross = T::BURST_I * rq - T::BURST_Q * ri;
        if mag > 0.0 {
            self.phase += k.chroma_alpha * (mag / b0).min(1.0) * cross.atan2(dot);
        }
        let (c2, s2) = ((-self.phase).cos(), (-self.phase).sin());
        let in_phase = (gi * c2 - gq * s2) * T::BURST_I + (gi * s2 + gq * c2) * T::BURST_Q;
        // Hold through a missed key, then relax to unity while muted.
        // A coherent burst charges the detector faster than it discharges.
        let level = in_phase / b0;
        if level > 0.3 {
            let stored = 1.0 / self.gain;
            let alpha = if level > stored { k.color_alpha } else { k.acc_gamma };
            self.gain = (1.0 / (stored + alpha * (level - stored))).clamp(0.3, 3.0);
        } else if !self.color_on {
            self.gain += k.acc_gamma * (1.0 - self.gain);
        }
        self.killer += k.killer_kappa * (level.clamp(-1.0, 1.0) - self.killer);
        if self.color_on && self.killer < 0.3 {
            self.color_on = false;
        } else if !self.color_on && self.killer > 0.5 {
            self.color_on = true;
        }
        self.envelope += k.color_alpha * ((if self.color_on { 1.0 } else { 0.0 }) - self.envelope);
    }
}

/// Complete simulation state at a moment (one per second of a clip is kept,
/// so seeking restores the nearest instead of re-running from zero).
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub time: f64,
    r: i64,
    theta: f64,
    integ: f64,
    v_phase: f64,
    v_integ: f64,
    v_above: bool,
    gate_err: f64,
    gate_log: Vec<f64>,
    triggers: Vec<i64>,
    theta_log: Vec<f64>,
    deck: DeckSnapshot,
    transport: TransportSnapshot,
    rainbow_start: Option<f64>,
}

pub struct Simulator {
    pub raster: Raster,
    seed: u64,
    l: usize,
    h: f64,
    us_per_second: f64,
    r: i64,
    theta: f64,
    integ: f64,
    v_phase: f64,
    v_integ: f64,
    v_above: bool,
    triggers: Vec<i64>,
    gate_err: f64,
    gate_log: Vec<f64>,
    theta_log: Vec<f64>,
    log_cap: usize,
    knobs: Knobs,
    /// The deck's heads as the tape plays (only while the VCR is on).
    deck: DeckSimulator,
    /// The tape's motion past the drum (only while the VCR is on).
    transport: TransportSimulator,
    /// Creases each recent field's track crosses.
    fold_cache: std::cell::RefCell<Vec<(i64, Vec<Fold>)>>,
    /// Each deck's drum shape (drum_lumps), by its seed.
    lump_cache: std::cell::RefCell<Vec<(u64, [(f64, f64); 11])>>,
    /// When the recording with rainbow noise started (seconds): the moment
    /// Rainbow noise was switched on, so a keyframe can start it at a cut.
    rainbow_start: Option<f64>,
    rainbow_table: std::sync::Mutex<Option<(RainbowNoise, Vec<f64>)>>,
    /// Within-field line where a healthy, locked set's vertical oscillator fires.
    pub nominal_trigger: usize,
}

impl Simulator {
    /// The set runs this long before time zero, so time zero already shows
    /// a set that has been on.
    pub const WARMUP: f64 = 2.0;
    pub const DEFAULT_SEED: u64 = 0x4E54_5343_5254;

    pub fn new(raster: Raster) -> Self {
        Self::with_seed(raster, Self::DEFAULT_SEED)
    }

    pub fn with_seed(raster: Raster, seed: u64) -> Self {
        let mut s = Self::uncalibrated(raster, seed);
        s.nominal_trigger = Self::calibrate(raster, seed);
        s.reset();
        s
    }

    fn uncalibrated(raster: Raster, seed: u64) -> Self {
        let l = raster.total_lines();
        let log_cap = 4 * l + 64;
        Self {
            raster,
            seed,
            l,
            h: T::LINE,
            us_per_second: T::LINE * l as f64 * T::FIELD_RATE,
            r: 0,
            theta: 0.0,
            integ: 0.0,
            v_phase: 0.0,
            v_integ: 0.0,
            v_above: false,
            triggers: Vec::new(),
            gate_err: 0.0,
            gate_log: vec![0.0; log_cap],
            theta_log: vec![0.0; log_cap],
            log_cap,
            knobs: Knobs::new(&GlitchSettings::default(), &raster),
            deck: DeckSimulator::new(&GlitchSettings::default()),
            transport: TransportSimulator::new(l, seed, &GlitchSettings::default()),
            fold_cache: Default::default(),
            lump_cache: Default::default(),
            rainbow_start: None,
            rainbow_table: Default::default(),
            nominal_trigger: 0,
        }
    }

    fn calibrate(raster: Raster, seed: u64) -> usize {
        let mut sim = Self::uncalibrated(raster, seed);
        sim.advance(0.0, &GlitchSettings::default());
        match sim.triggers.last() {
            Some(t) => posmod(*t, raster.total_lines() as i64) as usize,
            None => raster.pre_eq_end + 2,
        }
    }

    /// Seconds since time zero (negative during warm-up).
    pub fn time(&self) -> f64 {
        (self.r as f64 * self.h + self.theta) / self.us_per_second - Self::WARMUP
    }

    pub fn reset(&mut self) {
        self.r = 0;
        self.theta = 0.0;
        self.integ = 0.0;
        self.v_phase = 0.0;
        self.v_integ = 0.0;
        self.v_above = false;
        self.gate_err = 0.0;
        self.triggers.clear();
        self.theta_log.iter_mut().for_each(|v| *v = 0.0);
        self.gate_log.iter_mut().for_each(|v| *v = 0.0);
        self.deck.reset(0);
        self.transport.reset();
        self.fold_cache.borrow_mut().clear();
        self.rainbow_start = None;
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_at(None)
    }

    /// `moment`: the time the set was advanced to, when the snapshot should
    /// answer for it (an advance stops up to a line past its target, so the
    /// set's own clock reads a little later).
    pub fn snapshot_at(&self, moment: Option<f64>) -> Snapshot {
        Snapshot {
            time: moment.unwrap_or_else(|| self.time()),
            r: self.r,
            theta: self.theta,
            integ: self.integ,
            v_phase: self.v_phase,
            v_integ: self.v_integ,
            v_above: self.v_above,
            gate_err: self.gate_err,
            gate_log: self.gate_log.clone(),
            triggers: self.triggers.clone(),
            theta_log: self.theta_log.clone(),
            deck: self.deck.snapshot(),
            transport: self.transport.snapshot(),
            rainbow_start: self.rainbow_start,
        }
    }

    pub fn restore(&mut self, s: &Snapshot) {
        self.r = s.r;
        self.theta = s.theta;
        self.integ = s.integ;
        self.v_phase = s.v_phase;
        self.v_integ = s.v_integ;
        self.v_above = s.v_above;
        self.gate_err = s.gate_err;
        self.gate_log = s.gate_log.clone();
        self.triggers = s.triggers.clone();
        self.theta_log = s.theta_log.clone();
        self.deck.restore(&s.deck);
        self.transport.restore(&s.transport);
        self.rainbow_start = s.rainbow_start;
        self.fold_cache.borrow_mut().clear();
    }

    /// Run the set forward to `time` with `settings` in force since the last call.
    pub fn advance(&mut self, time: f64, settings: &GlitchSettings) {
        let k = Knobs::new(settings, &self.raster);
        if k.tape != self.knobs.tape || k.transport.format != self.knobs.transport.format {
            self.fold_cache.borrow_mut().clear();
        }
        self.knobs = k;
        // The recording starts when Rainbow noise is switched on (at time
        // zero, if it was on from the start).
        if self.knobs.rainbow.is_none() {
            self.rainbow_start = None;
        } else if self.rainbow_start.is_none() {
            self.rainbow_start = Some(self.time().max(0.0));
        }
        self.deck.update(settings);
        self.transport.update(settings);
        let target = (time + Self::WARMUP) * self.us_per_second;
        while self.r as f64 * self.h + self.theta <= target {
            self.step();
        }
    }

    /// Simulate from a fresh start to `time` with settings sampled once per
    /// `frame_duration`, exactly as a frame-by-frame advance would.
    pub fn resimulate(
        &mut self,
        time: f64,
        frame_duration: f64,
        settings_at: &dyn Fn(f64) -> GlitchSettings,
        resume_from: Option<&Snapshot>,
        checkpoint: Option<&mut dyn FnMut(Snapshot)>,
    ) {
        self.resimulate_unless(time, frame_duration, settings_at, resume_from, checkpoint, &|| false);
    }

    /// `resimulate`, abandoned (leaving the set mid-run) once `cancelled`
    /// says so — checked every 30 frames.
    pub fn resimulate_unless(
        &mut self,
        time: f64,
        frame_duration: f64,
        settings_at: &dyn Fn(f64) -> GlitchSettings,
        resume_from: Option<&Snapshot>,
        mut checkpoint: Option<&mut dyn FnMut(Snapshot)>,
        cancelled: &dyn Fn() -> bool,
    ) {
        let mut k: i64 = 1;
        match resume_from {
            Some(snap) if frame_duration > 0.0 => {
                self.restore(snap);
                k = (snap.time / frame_duration).round() as i64 + 1;
            }
            _ => {
                self.reset();
                self.advance(0.0, &settings_at(0.0));
                // The warmed-up set at time zero: what a looping clip comes
                // back to on every pass.
                if let Some(cb) = checkpoint.as_mut() {
                    cb(self.snapshot_at(Some(0.0)));
                }
            }
        }
        if time <= 0.0 || frame_duration <= 0.0 {
            // (A snapshot doesn't hold the knobs: resumed where it stops,
            // the set takes that moment's. No line is stepped.)
            if resume_from.is_some() && frame_duration > 0.0 {
                self.advance(time, &settings_at(time));
            }
            return;
        }
        let mut next_checkpoint = (self.time() + 1.0).floor();
        loop {
            if k % 30 == 0 && cancelled() {
                return;
            }
            let t = time.min(k as f64 * frame_duration);
            self.advance(t, &settings_at(t));
            if t >= time {
                break;
            }
            if let Some(cb) = checkpoint.as_mut() {
                if t >= next_checkpoint && t == k as f64 * frame_duration {
                    cb(self.snapshot());
                    next_checkpoint = t.floor() + 1.0;
                }
            }
            k += 1;
        }
    }

    fn step(&mut self) {
        let h = self.h;
        let seed = self.seed;
        let r = self.r;
        let tau = r as f64 * h + self.theta;
        // The tape moves on (a few lines ahead of the scan, so everything
        // that asks where it was finds it already there).
        if self.knobs.vcr {
            self.transport.advance((tau / h).round() as i64 + 3);
        }

        // The signal line whose sync edge is nearest the TV's line start.
        let mut j = (tau / h).round() as i64;
        let mut e = self.timebase_error(j);
        let mut edge = j as f64 * h + e;
        if tau - edge > h / 2.0 {
            j += 1;
            e = self.timebase_error(j);
            edge = j as f64 * h + e;
        } else if edge - tau > h / 2.0 {
            j -= 1;
            e = self.timebase_error(j);
            edge = j as f64 * h + e;
        }
        let _ = e;
        let jf = posmod(j, self.l as i64) as usize;
        if self.knobs.vcr {
            self.deck.advance(floordiv(j, self.l as i64) + 1);
        }
        let loss = self.signal_loss(j);
        let sigma = self.noise_sigma(loss);
        let sigma_sep = sigma * 0.35;
        let hum_now = self.hum(tau);
        let hum_shift = 0.4 * hum_now;
        let sync_margin = 20.0 - hum_shift;
        let blank_margin = 20.0 + hum_shift;
        let p_detect = if sigma_sep > 0.0 { phi(sync_margin / sigma_sep) } else if sync_margin > 0.0 { 1.0 } else { 0.0 };
        let p_noise_peak = if sigma_sep > 0.0 { phi(-blank_margin / sigma_sep) } else if blank_margin > 0.0 { 0.0 } else { 1.0 };
        let sync_present = 1.0 - (loss * loss * 1.2).min(1.0);

        // Horizontal phase detector.
        let mut detected: Option<f64> = None;
        let roll = uni(seed, 11, r);
        let p_false = (10.0 * p_noise_peak).min(1.0);
        if roll < p_false {
            detected = Some((uni(seed, 12, r) - 0.5) * h * 0.6);
        } else if uni(seed, 13, r) < p_detect * sync_present {
            let mut d = edge - tau;
            d += gauss(seed, 14, r, 0) * sigma_sep * 0.0125;
            d += hum_now * 0.05;
            detected = Some(d);
        }

        // AFC: PI loop around a VCO of limited range, sinusoidal detector.
        let k = &self.knobs;
        let mut next = self.theta + h * k.h_r + self.integ;
        if let Some(d0) = detected {
            let linear = d0.abs() <= h / 4.0;
            let d = (h / (2.0 * PI)) * (2.0 * PI * d0 / h).sin();
            next += k.kp * d;
            if linear {
                self.integ = (self.integ + k.ki * d).clamp(-k.u_max, k.u_max);
            }
        }

        // Vertical sync integrator, fed by the separator's output.
        let duty = self.raster.sync_duty(jf) * sync_present;
        let mut measured = duty * p_detect + (1.0 - duty) * p_noise_peak;
        let variance = (duty * p_detect * (1.0 - p_detect) + (1.0 - duty) * p_noise_peak * (1.0 - p_noise_peak)) / 60.0;
        if variance > 0.0 {
            measured += gauss(seed, 15, r, 0) * variance.sqrt();
        }
        self.v_integ += (measured - self.v_integ) * k.v_beta;
        let mut vsync = false;
        if self.v_above {
            if self.v_integ < 0.25 {
                self.v_above = false;
            }
        } else if self.v_integ >= 0.45 {
            self.v_above = true;
            vsync = true;
        }

        // Vertical oscillator, phase-locked to those pulses.
        self.v_phase += 1.0 + (next - self.theta) / h;
        let period = self.l as f64 * (1.0 + k.v_total);
        if vsync {
            let mut e = self.v_phase / period - k.v_center;
            e -= e.round();
            self.v_phase -= k.v_lock * period * (2.0 * PI * e).sin();
        }
        if self.v_phase >= period {
            self.v_phase -= period;
            self.triggers.push(r);
            if self.triggers.len() > 16 {
                self.triggers.remove(0);
            }
        }

        // Burst-key loop.
        if detected.is_some() {
            let mut d = (edge - tau) - self.gate_err;
            d -= h * (d / h).round();
            self.gate_err += self.knobs.gate_alpha * d;
            self.gate_err -= h * (self.gate_err / h).round();
        }
        let slot = posmod(r, self.log_cap as i64) as usize;
        self.theta_log[slot] = self.theta;
        self.gate_log[slot] = self.gate_err;
        self.theta = next;
        self.r += 1;
    }

    // MARK: the field to show

    /// The format of the tape playing.
    fn tape_format(&self) -> TapeFormat {
        self.knobs.transport.format
    }

    /// The most recently completed field, as the TV drew it.
    pub fn plan(&self) -> FieldPlan {
        self.plan_back(0)
    }

    /// The field `back` fields before the most recently completed one (the
    /// logs reach two back).
    pub fn plan_back(&self, back: usize) -> FieldPlan {
        let k = &self.knobs;
        let h = self.h;
        let a = self.raster.active_lines as i64;
        let offset = self.raster.vbi_lines as i64 - self.nominal_trigger as i64;
        let last_drawn = self.r - 1;
        let drawn: Vec<i64> = self.triggers.iter().copied().filter(|t| t + offset + a - 1 <= last_drawn).collect();
        let scan_start = if drawn.len() > back {
            drawn[drawn.len() - 1 - back]
        } else {
            drawn.last().copied().unwrap_or(last_drawn - offset - a + 1) - (back * self.l) as i64
        };
        let first = scan_start + offset;

        let gate_center = (T::GATE_START + T::GATE_END) * 0.5;
        let rows: Vec<Row> = (0..a)
            .map(|y| {
                let tv_line = first + y;
                let tau = tv_line as f64 * h + self.logged_theta(tv_line);
                let (j, u0) = self.signal_line(tau);
                let gate = self.logged_gate(tv_line);
                let len = h + self.timebase_error(j + 1) - self.timebase_error(j);
                // Flyback can start on one tape line and key the burst on
                // the next. Match the center of the GPU's gate.
                let key = u0 + gate + gate_center;
                let burst_line = if key >= len { j + 1 } else if key < 0.0 { j - 1 } else { j };
                Row {
                    u0: u0 as f32,
                    field_line: posmod(j, self.l as i64) as i32,
                    len_prev: (h + self.timebase_error(j) - self.timebase_error(j - 1)) as f32,
                    len_cur: len as f32,
                    len_next: (h + self.timebase_error(j + 2) - self.timebase_error(j + 1)) as f32,
                    noise_ire: k.sigma as f32,
                    hum_ire: self.hum(tau) as f32,
                    burst_scale: (self.burst_surviving(burst_line) * k.burst_gain) as f32,
                    porch_noise_ire: self.porch_noise(j, u0 + gate, len) as f32,
                    gate_shift: gate as f32,
                    pad1: 0.0,
                    pad2: 0.0,
                }
            })
            .collect();

        // Settle the color reference over the blanking lines above the picture.
        let mut chroma = ChromaReference::new();
        let warm = ((12.0 * self.raster.scale()).round() as i64).max(4);
        for w in (1..=warm).rev() {
            let tv_line = first - w;
            if self.in_retrace(tv_line) {
                continue;
            }
            let tau = tv_line as f64 * h + self.logged_theta(tv_line);
            let (j, u) = self.signal_line(tau + self.logged_gate(tv_line) + gate_center);
            let jf = posmod(j, self.l as i64) as usize;
            let (mut gi, mut gq) = (0.0, 0.0);
            if self.raster.has_burst(jf) {
                let overlap = T::burst_in_gate(u - gate_center);
                let amp = T::BURST_AMPLITUDE * overlap * k.agc * self.burst_surviving(j) * k.burst_gain;
                gi = amp * T::BURST_I;
                gq = amp * T::BURST_Q;
            }
            let n = self.noise_sigma(self.signal_loss(j)) / 92.5 * 0.45;
            if n > 0.0 {
                gi += gauss(self.seed, 21, tv_line, 0) * n;
                gq += gauss(self.seed, 22, tv_line, 0) * n;
            }
            chroma.step(gi, gq, k);
        }

        let top_signal_line = self.signal_line(first as f64 * h + self.logged_theta(first)).0;
        let signal_field = floordiv(top_signal_line, self.l as i64);
        FieldPlan {
            raster: self.raster,
            rows,
            vcr: k.vcr.then(|| self.vcr_plan(signal_field)),
            chroma_phase: chroma.phase as f32,
            chroma_gain: chroma.gain as f32,
            killer: chroma.killer as f32,
            color_on: chroma.color_on,
            color_envelope: chroma.envelope as f32,
            picture_gain: k.agc as f32,
            cc_bits: self.caption_bits(signal_field),
            field_index: scan_start as u32,
            settings: k.settings.clone(),
            signal_field,
            before: None,
        }
    }

    fn in_retrace(&self, tv_line: i64) -> bool {
        let retrace = ((9.0 * self.raster.scale()).round() as i64).max(2);
        self.triggers.iter().any(|t| tv_line >= *t && tv_line < *t + retrace)
    }

    fn logged_gate(&self, tv_line: i64) -> f64 {
        if tv_line < 0 || tv_line >= self.r || self.r - tv_line > self.log_cap as i64 {
            return self.gate_err;
        }
        self.gate_log[posmod(tv_line, self.log_cap as i64) as usize]
    }

    fn logged_theta(&self, tv_line: i64) -> f64 {
        if tv_line < 0 || tv_line >= self.r || self.r - tv_line > self.log_cap as i64 {
            return self.theta;
        }
        self.theta_log[posmod(tv_line, self.log_cap as i64) as usize]
    }

    /// The signal line playing at signal time `tau`, and how far into it.
    fn signal_line(&self, tau: f64) -> (i64, f64) {
        let h = self.h;
        let mut j = (tau / h).floor() as i64;
        if tau < j as f64 * h + self.timebase_error(j) {
            j -= 1;
        } else if tau >= (j + 1) as f64 * h + self.timebase_error(j + 1) {
            j += 1;
        }
        (j, tau - (j as f64 * h + self.timebase_error(j)))
    }

    // MARK: tape and reception faults per signal line

    fn field_time(&self, j: i64) -> f64 {
        j as f64 / (self.l as f64 * T::FIELD_RATE)
    }

    fn switch_lead(&self) -> i64 {
        (3.5 * self.raster.scale()).round() as i64
    }

    /// Which video head plays line j (switching 6.5 lines before vsync).
    fn head(&self, j: i64) -> i64 {
        let l = self.l as i64;
        let switch_line = l - self.switch_lead();
        let f = floordiv(j, l);
        let jf = posmod(j, l);
        posmod(f + if jf >= switch_line { 1 } else { 0 }, 2)
    }

    /// Time-base error of signal line j (µs): when the deck delivers it
    /// against when it should. The heads' placement on the drum (a jump at
    /// each switch), the drum's speed wavering, the tape's motion (servo
    /// error, stick-slip), its stretch against the recording (skew), its
    /// creases — and, on a copy, the same from every deck it was dubbed
    /// through, recorded into it. Zero without the VCR.
    fn timebase_error(&self, j: i64) -> f64 {
        let k = &self.knobs;
        if !k.vcr {
            return 0.0;
        }
        let seed = self.seed;
        let l = self.l as i64;
        let h = self.h;
        let mut e = 0.0;
        if k.head_switch > 0.0 {
            let f = floordiv(j + self.switch_lead(), l);
            let wobble = 1.0 + 0.15 * gauss(seed, 31, f, 0);
            e += if self.head(j) == 0 { 0.5 } else { -0.5 } * k.head_switch * wobble;
        }
        e += self.drum_flutter(j, k.transport.flutter, seed);
        e += self.transport.line(j).tbe;
        let (field, along) = self.track_place(j, 0.0);
        // Stretched further than when recorded, the tape's lines arrive
        // later the further along the track; the next head starts on its
        // own track's start, and the picture jumps back: skew.
        e += self.strain(j) * along / self.tape_format().line_length() * h;
        if k.tape.creases > 0.0 {
            // A fold shortens the track: everything after it arrives early.
            for fold in self.folds(field).iter().filter(|f| f.shortening > 0.0) {
                let x = (along - fold.along) / fold.width.max(0.05);
                let passed = if x <= -1.0 { 0.0 } else if x >= 1.0 { 1.0 } else { 0.5 + 0.5 * (x * PI / 2.0).sin() };
                e -= fold.shortening / self.tape_format().writing_speed() * passed;
            }
        }
        for g in 1..=k.generations {
            e += self.dub_error(j, g, along);
        }
        e
    }

    /// Current mechanical stretch, shared with the contact model below.
    fn strain(&self, j: i64) -> f64 {
        let line = self.transport.line(j);
        line.strain + 8e-4 * line.tension
    }

    /// The drum's speed wavering, as time-base error (µs).
    ///
    /// A drum is a flywheel: its speed can't change from one line to the
    /// next, so the error is smooth — the picture's verticals bow and sway,
    /// they don't go ragged. (Until 0.28 a third of this was noise at 180 Hz
    /// and some of it noise from line to line; a TV follows everything
    /// slower, so that noise was all that showed: every line displaced at
    /// random, which read as a filter, and the same as a sticky tape's.)
    ///
    ///   - once a turn (29.97 Hz), the drum's eccentricity, and the servo
    ///     hunting at a few Hz: the largest parts, and a TV's AFC follows
    ///     nearly all of both;
    ///   - the rest of what repeats every turn — motor cogging, a bearing's
    ///     rough spot, the drum's own lumps — as the 2nd to 12th harmonics
    ///     of the turn, each with its own size and a phase that drifts over
    ///     seconds: this deck's own irregular shape, crawling and changing;
    ///   - a little rumble, smooth noise up to ~150 Hz: it shimmers.
    ///
    /// The mix and the sizes are choices.
    fn drum_flutter(&self, j: i64, amount: f64, seed: u64) -> f64 {
        if amount <= 0.0 {
            return 0.0;
        }
        let t = self.field_time(j);
        let turn_hz = T::FIELD_RATE / 2.0;
        let turn = (2.0 * PI * turn_hz * t + 6.2832 * uni(seed, 40, 0)).sin();
        let mut lumps = 0.0;
        for (i, (size, rest)) in self.drum_lumps(seed).iter().enumerate() {
            let k = i + 2;
            let phase = rest + 2.5 * value(seed, 50 + k as u64, t * (0.4 + 0.1 * k as f64));
            lumps += size * (2.0 * PI * k as f64 * turn_hz * t + phase).sin();
        }
        amount * (0.8 * turn + 1.3 * value(seed, 41, t * 4.0) + 0.45 * lumps + 0.15 * value(seed, 42, t * 300.0))
    }

    /// A drum's own shape: the size and resting phase of the 2nd to 12th
    /// harmonics of its turn. Fixed for a deck (this one's, and each earlier
    /// generation's), and asked for on every line, so worked out once.
    fn drum_lumps(&self, seed: u64) -> [(f64, f64); 11] {
        if let Some((_, known)) = self.lump_cache.borrow().iter().find(|(s, _)| *s == seed) {
            return *known;
        }
        let mut lumps = [(0.0, 0.0); 11];
        for (i, lump) in lumps.iter_mut().enumerate() {
            let k = i as i64 + 2;
            let size = (0.4 + 0.6 * uni(seed, 48, k)) / (k as f64 / 4.0).powf(0.8) * if k % 2 == 0 { 1.0 } else { 0.35 };
            *lump = (size, 6.2832 * uni(seed, 49, k));
        }
        self.lump_cache.borrow_mut().push((seed, lumps));
        lumps
    }

    /// An earlier generation's deck, recorded into this copy: its heads'
    /// switching jump, its drum's flutter and a little skew.
    fn dub_error(&self, j: i64, g: i64, along: f64) -> f64 {
        let s = mix(self.seed ^ (g as u64).wrapping_mul(0x9E37_79B9));
        let f = floordiv(j + self.switch_lead(), self.l as i64);
        let jump = (0.4 + 0.8 * uni(s, 1, 0)) * if posmod(f + g, 2) == 0 { 0.5 } else { -0.5 };
        let strain = 3e-4 * 0.2 * (2.0 * uni(s, 2, 0) - 1.0);
        jump + strain * along / self.tape_format().line_length() * self.h + self.drum_flutter(j, 0.12, s)
    }

    /// Where line j's start is read: which field's track, how far along it.
    /// Lines after the head switch are read by the other head from the start
    /// of the next track (tracks are recorded a little longer than a field).
    fn track_place(&self, j: i64, u: f64) -> (i64, f64) {
        let l = self.l as i64;
        let f = floordiv(j, l);
        let jf = posmod(j, l);
        let switched = jf >= l - self.switch_lead();
        let line_in_track = if switched { jf - l } else { jf } as f64;
        (f + switched as i64, self.tape_format().along_track(line_in_track, u, self.l))
    }

    fn folds(&self, f: i64) -> Vec<Fold> {
        if let Some((_, v)) = self.fold_cache.borrow().iter().find(|(g, _)| *g == f) {
            return v.clone();
        }
        let list = folds(f, &self.knobs.tape, self.knobs.transport.format);
        let mut c = self.fold_cache.borrow_mut();
        c.push((f, list.clone()));
        if c.len() > 8 {
            c.remove(0);
        }
        list
    }

    /// How far line j's head is off its own track's center, `along` mm up
    /// track `g` (track pitches): the tape out of place (servo, tracking
    /// control, stick-slip), the track bent against the heads' path,
    /// stretch turning it, and picture search sweeping across.
    fn head_delta(&self, j: i64, along: f64, g: i64) -> f64 {
        let k = &self.knobs;
        let mut d = self.transport.line(j).delta + self.track_shape(along);
        d += self.strain(j) * along * self.tape_format().angle().cos() / k.transport.format.advance_per_field();
        if k.transport.searching() {
            let (phase, rate) = self.transport.search(g);
            d += phase + rate * along / self.tape_format().track_length();
        }
        d
    }

    /// The recorded track against the heads' path (pitches): no two decks'
    /// tape guides are set alike, so a track bends and leans a few µm.
    fn track_shape(&self, along: f64) -> f64 {
        let ts = self.knobs.tape.seed as u64;
        let lean = 4.0 * (2.0 * uni(ts, 91, 0) - 1.0);
        let bow = 2.5 * (2.0 * uni(ts, 92, 0) - 1.0);
        let x = 2.0 * along / self.tape_format().track_length() - 1.0;
        (lean * x + bow * (1.0 - x * x)) / (self.knobs.transport.format.track_pitch() * 1000.0)
    }

    /// Spacing a slack tape adds where it doesn't hug the drum, at the two
    /// ends of the heads' sweep (µm).
    ///
    /// Up to tension −1 the lift grows (0.6 µm there: the start of the
    /// sweep, where vertical sync is read, sits just above the FM threshold
    /// on a good tape). Slacker than that it grows very little more — or
    /// every slack tape would lose vertical hold and roll, which is the
    /// Vertical hold knob's look, not this one's — and instead reaches
    /// further into the sweep: the top of the picture sinks into noise over
    /// a taller and taller band. Both are choices.
    fn slack_spacing(&self, j: i64, along: f64) -> f64 {
        let slack = (-self.transport.line(j).tension).clamp(0.0, 4.0);
        if slack <= 0.0 {
            return 0.0;
        }
        // The tape lifts most where it wraps onto the drum — the start of
        // the sweep, the top of the picture — and a little where it leaves.
        let l = self.tape_format().track_length();
        let more = (slack - 1.0).max(0.0);
        let reach = 22.0 * (1.0 + 0.5 * more);
        let end = smoothstep(reach as f32, 0.0, along as f32).max(0.6 * smoothstep((l - 10.0 - 5.0 * more) as f32, l as f32, along as f32)) as f64;
        (0.6 * slack.min(1.0) + 0.02 * more) * end
    }

    /// What the playing head sees at line j, u µs in, at `mhz`: the carrier
    /// it reads off tracks of its own azimuth, and the crosstalk off the
    /// others. `flakes: false` leaves the tape's flakes out (the burst the
    /// deck's ACC holds through, the sync the dropout compensator replays).
    pub(crate) fn carrier_with(&self, j: i64, u: f64, mhz: f64, flakes: bool) -> (f64, f64) {
        let (field, along) = self.track_place(j, u);
        let h = self.head(j) as usize;
        let heads = self.deck.heads(field);
        let dk = &self.knobs.deck;
        let fmt = self.knobs.transport.format;
        let delta = self.head_delta(j, along, field);
        let p = tape_at_with(TapeGeometry::point(field, along, -delta * fmt.track_pitch(), fmt), &self.knobs.tape, false, flakes);
        let seed = self.knobs.tape.seed;
        let d = (p.lift + dk.wear_spacing_at(h, field, along, seed) + dk.baseline_dirt_at(h, seed, field) + heads[h].debris + p.film.max(heads[h].grease)) as f64 + self.slack_spacing(j, along);
        let mut a = (p.output * dk.efficiency(h)) as f64 * fmt.channel_gain(mhz, d, dk.gap(h) as f64);
        if mhz < 1.0 {
            a *= dk.color_boost(h, &self.knobs.tape) as f64;
        }
        let (center, fm, color) = fmt.read(delta);
        let shares = if mhz < 1.0 { color } else { fm };
        let (mut own, mut cross) = (0.0, 0.0);
        for (t, share) in shares.iter().enumerate() {
            if (center - 1 + t as i64) % 2 == 0 {
                own += share;
            } else {
                cross += share.abs();
            }
        }
        (a * own, a * cross)
    }

    /// Fraction of line j's sync lost to the tape: the FM carrier at the
    /// sync tip against the deck's noise. Above the FM threshold (~11 dB)
    /// demodulated sync stays clean; below it, it drowns in clicks. The
    /// neighbors' crosstalk is another FM carrier, not noise: it brings the
    /// threshold closer only where it beats the envelope down to own −
    /// crosstalk (the capture effect).
    ///
    /// A flake over the sync pulse doesn't cost it while the deck's dropout
    /// compensation is on: what the compensator replays from its one-line
    /// delay is the line before, sync pulse and all. (Without that, every
    /// flaw kicked the TV's horizontal lock, and Oxide flaws read as bands
    /// of torn picture, not as dropouts.) Anything longer — mold, a crease,
    /// a clog — outlasts it.
    fn signal_loss(&self, j: i64) -> f64 {
        if !self.knobs.vcr {
            return 0.0;
        }
        self.fm_loss(j, 2.0, self.tape_format().system.sync_tip_mhz())
    }

    /// The clamp key may wrap onto the next line. A key that has drifted
    /// into the picture already includes the tape noise in that picture.
    fn porch_noise(&self, j: i64, gate: f64, line_length: f64) -> f64 {
        let center = gate + T::PORCH_CENTER;
        let next = center >= line_length;
        let u = if next { center - line_length } else { center };
        if !self.knobs.vcr || !(0.0..T::ACTIVE_START).contains(&u) {
            return self.knobs.sigma;
        }
        let system = self.tape_format().system;
        let mhz = system.sync_tip_mhz() + if u < T::SYNC { 0.0 } else { 40.0 / 140.0 * system.deviation_mhz() };
        self.noise_sigma(self.fm_loss(if next { j + 1 } else { j }, u, mhz))
    }

    fn fm_loss(&self, j: i64, u: f64, mhz: f64) -> f64 {
        let system = self.tape_format().system;
        let (own, cross) = self.carrier_with(j, u, mhz, !self.knobs.dropout_compensation);
        let noise = 10f64.powf(-carrier_to_noise_db(system) / 10.0) * self.knobs.transport.format.noise_scale().powi(2);
        let envelope = (own - cross).max(0.0);
        let cnr = 10.0 * ((envelope * envelope).max(1e-12) / noise).log10();
        let x = ((11.0 - cnr) / 9.0).clamp(0.0, 1.0);
        x * x
    }

    /// The share of line j's burst the deck passes on: its color killer cuts
    /// out once the color-under carrier is ~30 dB down. Crosstalk from the
    /// other azimuth's tracks the comb filter cancels.
    fn burst_surviving(&self, j: i64) -> f64 {
        if !self.knobs.vcr {
            return 1.0;
        }
        // A flake over the burst is a dropout, which the deck's ACC holds
        // through (vcr_acc): left in, every big flake turned a line's color
        // up or off.
        let a = self.carrier_with(j, 6.5, self.tape_format().system.color_under_mhz(), false).0;
        let t = ((20.0 * a.max(1e-6).log10() + 34.0) / 8.0).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    }

    /// The displayed field's active lines as the VCR reads them — and, on a
    /// copy, as each deck before read the tapes it was dubbed from.
    fn vcr_plan(&self, f: i64) -> VcrFieldPlan {
        let k = &self.knobs;
        let l = self.l as i64;
        let fmt = k.transport.format;
        // Rainbow noise: the old recording's timing table, long enough for
        // this field.
        let mut cache = self.rainbow_table.lock().expect("rainbow table");
        let old = match (k.rainbow, self.rainbow_start) {
            (Some(noise), Some(start)) => {
                if cache.as_ref().map(|c| c.0) != Some(noise) {
                    *cache = Some((noise, noise.timing_table(30.0)));
                }
                let table = &mut cache.as_mut().expect("just set").1;
                let need = self.field_time((f + 1) * l) - Self::WARMUP - start;
                if need * 1000.0 > table.len() as f64 - 3.0 {
                    noise.extend(table, need * 2.0);
                }
                Some((noise, &*table, start))
            }
            _ => None,
        };
        let locks = self.color_lock(f);
        let lines = (0..self.raster.active_lines as i64)
            .map(|y| {
                let j = f * l + self.raster.vbi_lines as i64 + y;
                let (field, along) = self.track_place(j, 0.0);
                let h = self.head(j) as usize;
                let heads = self.deck.heads(field);
                let origin = TapePosition::new(TapeGeometry::track_origin(field, fmt), 0.0);
                let d0 = self.head_delta(j, along, field);
                let d1 = self.head_delta(j, along + 1.0, field);
                let (shift, level) = match &old {
                    Some((noise, table, start)) => noise.line(self.field_time(j) - Self::WARMUP - start, along / self.tape_format().track_length(), field, table),
                    None => (0.0, 0.0),
                };
                VcrLine {
                    origin_base: origin.base,
                    origin_offset: origin.offset,
                    along0: along as f32,
                    spacing: k.deck.wear_spacing_at(h, field, along, k.tape.seed) + k.deck.baseline_dirt_at(h, k.tape.seed, field) + heads[h].debris + self.slack_spacing(j, along) as f32,
                    grease: heads[h].grease,
                    gain: k.deck.efficiency(h),
                    head: h as u32,
                    delta0: d0 as f32,
                    delta_slope: (d1 - d0) as f32,
                    color_boost: k.deck.color_boost(h, &k.tape),
                    color_noise: k.deck.color_noise(h),
                    old_shift: shift,
                    old_level: level,
                    color_phase: locks[y as usize].0,
                    color_slope: locks[y as usize].1,
                }
            })
            .collect();
        let mut plan = VcrFieldPlan::new(lines, k.tape, k.deck, fmt);
        if let Some((noise, _, start)) = old {
            plan.old_amount = noise.amount;
            plan.old_time = (self.field_time(f * l) - Self::WARMUP - start) as f32;
        }
        if k.generations > 0 {
            plan.earlier = (1..=k.generations).map(|g| self.dub_plan(f, g)).collect();
            plan.linked = true;
            plan.yc_mismatch = self.yc_mismatch(k.generations + 1);
        }
        plan
    }

    /// How fast the deck's color circuit follows the tape's timing: its
    /// loop's natural frequency, radians per NTSC line, critically damped
    /// near enough (0.7). It settles in about 25 lines — a deck's color is
    /// right again by the top of the picture after an ordinary head switch,
    /// 26 lines above it, and not after a large one. A choice.
    pub const COLOR_LOCK_RATE: f64 = 0.25;

    /// What the deck's color circuit makes of the tape's timing, for each
    /// active line of field f: how far its color comes back turned at the
    /// line's start (radians), and how that changes along the line (radians
    /// per µs).
    ///
    /// The color is recorded under the picture at 629 kHz, and comes off the
    /// tape early or late with everything else: 1 µs of time-base error is
    /// 226° of its phase. A deck takes that out by generating the carrier it
    /// converts the color back up with from the tape's own sync pulses (its
    /// AFC loop), so the carrier is early or late by the same amount and the
    /// error cancels — as long as the loop keeps up. It follows drift and
    /// flutter (far slower than it is) almost exactly; a jump it has to
    /// catch up with over the next lines, and until it has the color is
    /// turned by what it is still out by: after the head switch (where a
    /// stretched tape's skew is), a crease, a sticky tape letting go. What
    /// is left when the picture starts shows as wrong hues and thin color in
    /// the lines after, and the phase loop after it (vcr_acc) takes out what
    /// holds steady. Mac: ReceiverSimulator.colorLock.
    fn color_lock(&self, f: i64) -> Vec<(f32, f32)> {
        let a = self.raster.active_lines;
        let lead = (80.0 * self.raster.scale()).round() as i64;
        let j0 = f * self.l as i64 + self.raster.vbi_lines as i64 - lead;
        let wn = Self::COLOR_LOCK_RATE / self.raster.scale();
        let (kp, ki) = (2.0 * 0.7 * wn, wn * wn);
        let w = 2.0 * PI * self.tape_format().system.color_under_mhz();
        let mut e = self.timebase_error(j0);
        let mut held = e; // where the loop has the timing
        let mut rate = e - self.timebase_error(j0 - 1); // and how fast it has it moving
        let mut out = Vec::with_capacity(a);
        let mut any = false;
        for n in 0..lead + a as i64 {
            let j = j0 + n;
            let next = self.timebase_error(j + 1);
            let err = e - held;
            let step = rate + kp * err;
            if n >= lead {
                // (A head switch's jump comes all at once between two lines,
                // not along one.)
                let along = if self.head(j + 1) == self.head(j) { next - e } else { rate };
                let turned = w * err;
                out.push(((turned - 2.0 * PI * (turned / (2.0 * PI)).round()) as f32, (w * (along - step) / self.h) as f32));
                any = any || err.abs() > 1e-6;
            }
            rate += ki * err;
            held += step;
            e = next;
        }
        if any { out } else { vec![(0.0, 0.0); a] }
    }

    /// How far generation g's recording deck's picture delay misses its
    /// color delay (samples, ±100 ns).
    fn yc_mismatch(&self, g: i64) -> i32 {
        let s = mix(self.seed ^ (g as u64).wrapping_mul(0x9E37_79B9));
        (6.0 * uni(s, 3, 0) - 3.0).round() as i32
    }

    /// Generation g of the copies this tape was dubbed through (1 is the
    /// first recording; later ones were recorded from the one before's
    /// playback): a decent tape in a decent deck, at this tape's speed.
    fn dub_plan(&self, f: i64, g: i64) -> VcrFieldPlan {
        let mut settings = GlitchSettings::default();
        for (key, v) in [("tape_seed", self.knobs.settings.get("tape_seed").round() + (1000 * g) as f64), ("tape_wear", as_before("tape_wear", 0.1)), ("tape_dropouts", as_before("tape_dropouts", 0.05)), ("head_wear", 0.1)] {
            settings.values.insert(key.into(), v);
        }
        let fmt = self.knobs.transport.format;
        let (mut tape, mut deck) = (TapeParams::new(&settings), DeckParams::new(&settings));
        tape.width = fmt.width() as f32;
        deck.format = fmt;
        let l = self.l as i64;
        let lines = (0..self.raster.active_lines as i64)
            .map(|y| {
                let j = f * l + self.raster.vbi_lines as i64 + y;
                let (field, along) = self.track_place(j, 0.0);
                let h = posmod(self.head(j) + g, 2) as usize;
                let origin = TapePosition::new(TapeGeometry::track_origin(field, fmt), 0.0);
                VcrLine {
                    origin_base: origin.base,
                    origin_offset: origin.offset,
                    along0: along as f32,
                    spacing: deck.wear_spacing(h),
                    grease: 0.0,
                    gain: deck.efficiency(h),
                    head: h as u32,
                    ..Default::default()
                }
            })
            .collect();
        let mut plan = VcrFieldPlan::new(lines, tape, deck, fmt);
        plan.linked = g > 1;
        plan.yc_mismatch = self.yc_mismatch(g);
        plan
    }

    fn noise_sigma(&self, loss: f64) -> f64 {
        let tape = loss * 90.0;
        (self.knobs.sigma * self.knobs.sigma + tape * tape).sqrt()
    }

    fn hum(&self, tau: f64) -> f64 {
        if self.knobs.hum_ire <= 0.0 {
            return 0.0;
        }
        let t = tau / self.us_per_second;
        self.knobs.hum_ire * (0.8 * (2.0 * PI * 60.0 * t).sin() + 0.3 * (2.0 * PI * 120.0 * t + 0.7).sin())
    }

    /// Line 21: run-in start bits (0, 0, 1), then two 7-bit characters with
    /// odd parity, LSB first — 19 bits.
    fn caption_bits(&self, f: i64) -> u32 {
        if !self.knobs.captions {
            return 0;
        }
        let ch = |i: i64| -> u32 {
            let c = 0x20 + (uniform(self.seed, 71, f, i) * 90.0) as u32;
            let parity = if c.count_ones() % 2 == 0 { 0x80 } else { 0 };
            c | parity
        };
        0b100 | (ch(0) << 3) | (ch(1) << 11)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raster_follows_ntsc_proportions() {
        let r = Raster::new(320, 240);
        assert_eq!(r.vbi_lines, 20);
        assert_eq!(r.total_lines(), 260);
        assert_eq!((r.pre_eq_end, r.vsync_end, r.post_eq_end), (3, 6, 9));
        assert_eq!(Raster::new(320, 100).vbi_lines, 12, "at least 12 blanking lines");
    }

    #[test]
    fn a_healthy_set_holds_still() {
        let mut sim = Simulator::new(Raster::new(320, 240));
        sim.advance(1.0, &GlitchSettings::default());
        let plan = sim.plan();
        assert_eq!(plan.rows.len(), 240);
        // Locked: every row starts on its own line, the right one, untouched.
        for (y, row) in plan.rows.iter().enumerate() {
            assert!(row.u0.abs() < 1e-3, "row {y} slid by {} µs", row.u0);
            assert_eq!(row.field_line as usize, 20 + y, "row {y} shows signal line {}", row.field_line);
            assert_eq!((row.noise_ire, row.hum_ire, row.burst_scale), (0.0, 0.0, 1.0));
            assert_eq!(row.porch_noise_ire, 0.0);
        }
        assert!(plan.vcr.is_none());
        assert!(plan.color_on);
        assert_eq!(plan.color_envelope, 1.0);
    }

    #[test]
    fn clean_playback_keys_the_burst_on_the_next_line() {
        // A few ns of tape jitter can put flyback on the preceding line.
        // Missing the next burst used to triple gain at the top of the field.
        let mut s = GlitchSettings::default();
        s.values.insert("vcr".into(), 1.0);
        let mut sim = Simulator::new(Raster::new(720, 480));
        sim.advance(1.0, &s);
        let plan = sim.plan();
        assert!(plan.rows[0].u0 > 63.0);
        assert!((plan.chroma_gain - 1.0).abs() < 1e-5);
        assert!((plan.killer - 1.0).abs() < 1e-5);
    }

    #[test]
    fn color_drops_out_and_recovers_over_several_lines() {
        let k = Knobs::new(&GlitchSettings::default(), &Raster::new(320, 240));
        let mut reference = ChromaReference::new();
        let burst = |r: &mut ChromaReference, level: f64| {
            let amp = level * T::BURST_AMPLITUDE;
            r.step(amp * T::BURST_I, amp * T::BURST_Q, &k);
        };
        for _ in 0..48 { burst(&mut reference, 0.75); }
        assert!((0.75 * reference.gain - 1.0).abs() < 0.01);
        burst(&mut reference, 1.0);
        assert!((1.05..1.29).contains(&reference.gain));
        let held = reference.gain;
        burst(&mut reference, 0.0);
        assert_eq!(reference.gain, held);
        for _ in 0..48 { burst(&mut reference, 0.0); }
        assert!(!reference.color_on && reference.envelope < 0.001);
        for _ in 0..24 {
            burst(&mut reference, 1.0);
            if reference.color_on { break; }
        }
        assert!(reference.color_on && reference.envelope > 0.0 && reference.envelope < 0.5);
        for _ in 0..24 { burst(&mut reference, 1.0); }
        assert!((reference.gain * reference.envelope - 1.0).abs() < 0.01);
    }

    #[test]
    fn tension_retains_the_calibrated_head_switch_jump() {
        let raster = Raster::new(320, 240);
        let samples = |knob: f64| {
            let mut settings = GlitchSettings::default();
            settings.values.insert("vcr".into(), 1.0);
            settings.values.insert("back_tension".into(), knob);
            let mut sim = Simulator::new(raster);
            let mut out = Vec::new();
            let mut between = 0.0f64;
            let l = raster.total_lines() as i64;
            for n in 1..=45 {
                let t = 1.25 + n as f64 / T::FIELD_RATE;
                sim.advance(t, &settings);
                let f = ((t + Simulator::WARMUP) * T::FIELD_RATE) as i64 - 2;
                let sw = f * l + l - sim.switch_lead();
                out.push(sim.timebase_error(sw) - sim.timebase_error(sw - 1));
                between = between.max((sim.timebase_error(sw - 2) - sim.timebase_error(sw - 1)).abs());
            }
            (out, between)
        };
        let mean = |a: &[f64]| a.iter().sum::<f64>() / a.len() as f64;
        let spread = |a: &[f64]| (a.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            - a.iter().copied().fold(f64::INFINITY, f64::min)) / mean(a).abs();
        let one = samples(super::super::tape::knob_for_amount_gain(1.0, TransportParams::TENSION_TOP_END));
        assert!((mean(&one.0) + 13.3).abs() < 2.2, "{:?}", mean(&one.0));
        assert!(one.1 < 0.15);
        assert!((mean(&samples(0.5).0) + 6.7).abs() < 1.1);
        let tight = samples(1.0).0;
        let slack = samples(-1.0).0;
        assert!((mean(&tight) + 53.0).abs() < 9.0);
        assert!(mean(&slack) > 30.0);
        assert!(spread(&slack) > 0.3, "slack spread {}", spread(&slack));
        assert!(spread(&tight) < 0.25, "tight spread {}", spread(&tight));
    }

    #[test]
    fn slack_contact_and_skew_share_the_same_instantaneous_tension() {
        let raster = Raster::new(320, 240);
        let mut settings = GlitchSettings::default();
        settings.values.insert("vcr".into(), 1.0);
        settings.values.insert("back_tension".into(), -0.5);
        let mut sim = Simulator::new(raster);
        let mut samples = Vec::new();
        for n in 0..180 {
            sim.advance(n as f64 / 60.0, &settings);
            let j = sim.transport.line(sim.r as i64 - 1);
            // At the entrance to the drum and below the high-slack knee,
            // lift is proportional to the same tension that creates skew.
            let line = sim.r as i64 - 1;
            let lift = sim.slack_spacing(line, 0.0);
            assert!((lift + 0.6 * j.tension).abs() < 1e-7);
            assert!((sim.strain(line) - 8e-4 * j.tension).abs() < 1e-12);
            samples.push(lift);
        }
        let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
        let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(max - min > 0.04, "contact must breathe, not remain fixed");
        settings.values.insert("back_tension".into(), 0.5);
        sim.advance(3.25, &settings);
        assert_eq!(sim.slack_spacing(sim.r as i64 - 1, 0.0), 0.0);
    }

    #[test]
    fn jumping_matches_playing() {
        let raster = Raster::new(256, 192);
        let mut s = GlitchSettings::default();
        s.values.insert("vertical_hold".into(), 0.6);
        s.values.insert("head_switch".into(), 3.0);
        let fd = 1.0 / 30.0;
        let mut played = Simulator::new(raster);
        played.advance(0.0, &s);
        for k in 1..=45 {
            played.advance(k as f64 * fd, &s);
        }
        let mut jumped = Simulator::new(raster);
        jumped.resimulate(45.0 * fd, fd, &|_| s.clone(), None, None);
        assert_eq!(played.plan().rows, jumped.plan().rows);
        assert_eq!(played.time(), jumped.time());
    }
}
