//! The Digital video stage's codec (`DigitalCodec.swift`): a small, real
//! block-transform video codec in the MPEG/H.263/DV family, run on the CPU at
//! the capture resolution.
//!
//! - Pictures are Y′CbCr (BT.601) with subsampled color, coded in 8×8 DCT
//!   blocks against the JPEG reference quantization tables.
//! - Keyframes are coded alone; between them each 16×16 macroblock is
//!   predicted from the previous picture by a motion vector (to half a
//!   pixel), and only the quantized difference is sent — or, where the
//!   previous picture has nothing like it, the block is sent whole.
//! - A cut gets a keyframe of its own, wherever it falls.
//! - The Block size control scales that whole structure: 4×4 or 16×16
//!   transforms, with macroblocks always twice the transform's size.
//! - The encoder and decoder each keep their own reference picture. They
//!   agree until data is lost or a keyframe is thrown away; after that the
//!   decoder applies the encoder's motion and differences to the wrong
//!   picture — which is exactly what packet-loss smearing and datamoshing
//!   are. Neither is drawn.
//!
//! Everything is deterministic: the same captures and settings give the same
//! pictures, bit for bit, however the work is split across cores. (Rows run
//! in parallel, but every sum is taken in the Mac's order.)

use std::sync::Arc;

use rayon::prelude::*;

use crate::params::{swift_max, swift_min, ChromaSubsampling};
use crate::tables::{BLOCK_GAIN_16_BITS, BLOCK_GAIN_4_BITS, DCT_BASIS_16_BITS, DCT_BASIS_4_BITS, DCT_BASIS_BITS};

/// One plane of samples on the 0…255 scale, padded to whole blocks.
#[derive(Clone, Debug, PartialEq)]
pub struct CodecPlane {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

impl CodecPlane {
    pub fn new(width: usize, height: usize, fill: f32) -> Self {
        CodecPlane { width, height, data: vec![fill; width * height] }
    }

    #[inline(always)]
    pub fn clamped(&self, x: isize, y: isize) -> f32 {
        let yy = swift_min(self.height as isize - 1, swift_max(0, y)) as usize;
        let xx = swift_min(self.width as isize - 1, swift_max(0, x)) as usize;
        self.data[yy * self.width + xx]
    }
}

/// A picture: brightness and two color-difference planes.
#[derive(Clone, Debug, PartialEq)]
pub struct CodecPicture {
    pub y: CodecPlane,
    pub cb: CodecPlane,
    pub cr: CodecPlane,
}

impl CodecPicture {
    pub fn new(g: &CodecGeometry) -> Self {
        CodecPicture {
            y: CodecPlane::new(g.luma_w(), g.luma_h(), 0.0),
            cb: CodecPlane::new(g.chroma_w(), g.chroma_h(), 128.0),
            cr: CodecPlane::new(g.chroma_w(), g.chroma_h(), 128.0),
        }
    }

    pub fn planes(&self) -> [&CodecPlane; 3] {
        [&self.y, &self.cb, &self.cr]
    }

    pub fn planes_mut(&mut self) -> [&mut CodecPlane; 3] {
        [&mut self.y, &mut self.cb, &mut self.cr]
    }

    /// The Mac's measure of a picture's size (Float samples), for the
    /// checkpoint budget.
    pub fn byte_count(&self) -> usize {
        (self.y.width * self.y.height + 2 * self.cb.width * self.cb.height) * std::mem::size_of::<f32>()
    }
}

/// Sizes of the coded picture: the visible capture, padded to whole
/// macroblocks (luma) and whole transform blocks (color).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CodecGeometry {
    pub width: usize,
    pub height: usize,
    pub chroma: ChromaSubsampling,
    /// The transform's size: 8 (the family's own), 4 or 16.
    pub block: usize,
}

impl CodecGeometry {
    pub fn new(width: usize, height: usize, chroma: ChromaSubsampling) -> Self {
        Self::with_block(width, height, chroma, 8)
    }
    pub fn with_block(width: usize, height: usize, chroma: ChromaSubsampling, block: usize) -> Self {
        CodecGeometry { width, height, chroma, block }
    }
    /// A macroblock (the unit of motion and of lost data): two blocks each
    /// way.
    pub fn mb(&self) -> usize { self.block * 2 }
    pub fn luma_w(&self) -> usize { (self.width + self.mb() - 1) / self.mb() * self.mb() }
    pub fn luma_h(&self) -> usize { (self.height + self.mb() - 1) / self.mb() * self.mb() }
    pub fn sx(&self) -> usize { self.chroma.factors().0 }
    pub fn sy(&self) -> usize { self.chroma.factors().1 }
    pub fn chroma_w(&self) -> usize { (self.luma_w() / self.sx() + self.block - 1) / self.block * self.block }
    pub fn chroma_h(&self) -> usize { (self.luma_h() / self.sy() + self.block - 1) / self.block * self.block }
    pub fn mb_cols(&self) -> usize { self.luma_w() / self.mb() }
    pub fn mb_rows(&self) -> usize { self.luma_h() / self.mb() }
    pub fn mb_count(&self) -> usize { self.mb_cols() * self.mb_rows() }
}

/// What a capture is coded as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecFrameKind {
    /// Every frame on its own (Motion JPEG, DV): no prediction at all.
    IntraOnly,
    /// A keyframe in a predicted stream.
    Key,
    /// A keyframe the decoder never receives (datamosh).
    DroppedKey,
    /// A frame predicted from the previous one.
    Predicted,
}

/// Motion vector of one macroblock, in half luma pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct MotionVector {
    pub dx: i32,
    pub dy: i32,
}

/// What a decoder gets of a predicted frame. Never changed once made, so
/// copies of the state share it.
#[derive(Debug)]
pub struct CodedFrame {
    pub vectors: Vec<MotionVector>,
    pub whole: Vec<bool>,
    pub residual: CodecPicture,
    /// The quantizer step (for the deblocking filter).
    pub step: f32,
    /// Enough of the picture moves for it to be worth repeating.
    pub moves: bool,
}

/// The codec's state between frames.
///
/// Pictures are shared (`Arc`) and never changed once made, so cloning a
/// state is the Mac's `copy()`: the decoder is the encoder's picture exactly
/// when it was in the original.
#[derive(Clone, Debug)]
pub struct CodecState {
    pub geometry: CodecGeometry,
    /// The encoder's reference: what a perfect decoder would hold.
    pub encoder: Option<Arc<CodecPicture>>,
    /// The decoder's reference: what this decoder actually holds.
    pub decoder: Option<Arc<CodecPicture>>,
    /// The previous frame's vectors (the motion search's first guess).
    pub vectors: Vec<MotionVector>,
    /// The decoder's picture differs from the encoder's.
    pub diverged: bool,
    /// Bits waiting in the encoder's buffer (the Bitrate limit): what the
    /// frames since the last keyframe spent beyond their share.
    pub buffer_fill: f64,
    /// The quantizer step of the picture the decoder shows (it stays the
    /// same picture through frames the encoder skips).
    pub shown_step: f32,
    /// Repeat motion: the frame the decoder is stuck on, and how many times
    /// it has been given it again.
    pub repeated: Option<(Arc<CodedFrame>, i64)>,
    /// The last keyframe or cut (repeats start over there), and how many
    /// predicted frames have come since.
    pub restarted_at: i64,
    pub since_restart: i64,
}

impl CodecState {
    pub fn new(geometry: CodecGeometry) -> Self {
        CodecState {
            geometry,
            encoder: None,
            decoder: None,
            vectors: vec![MotionVector::default(); geometry.mb_count()],
            diverged: false,
            buffer_fill: 0.0,
            shown_step: 0.0,
            repeated: None,
            restarted_at: 0,
            since_restart: 0,
        }
    }
}

/// Swift's `Float.clamped(lo, hi)`: `min(hi, max(lo, self))`.
#[inline(always)]
pub(crate) fn clampf(v: f32, lo: f32, hi: f32) -> f32 {
    swift_min(hi, swift_max(lo, v))
}

/// Where Data loss falls (the Loss pattern control).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LossPattern {
    /// Runs of blocks in reading order: a stream's lost packets.
    Packets = 0,
    /// DV tape dropouts: each track's blocks lie scattered over five
    /// rectangles of the picture.
    DvTape = 1,
    /// One of a DV deck's two heads clogged: every other track.
    CloggedHead = 2,
}

impl LossPattern {
    pub fn from_raw(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(LossPattern::Packets),
            1 => Some(LossPattern::DvTape),
            2 => Some(LossPattern::CloggedHead),
            _ => None,
        }
    }
}

/// What the decoder puts where data was lost (Lost blocks show).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Concealment {
    /// The same place in the last picture (or, between keyframes, the last
    /// picture moved by a guessed vector).
    LastPicture = 0,
    /// Nothing: flat gray.
    Gray = 1,
    /// Nothing: an all-zero picture, which is green.
    Green = 2,
    /// The row of pixels above the gap, repeated down through it.
    Stretched = 3,
}

impl Concealment {
    pub fn from_raw(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Concealment::LastPicture),
            1 => Some(Concealment::Gray),
            2 => Some(Concealment::Green),
            3 => Some(Concealment::Stretched),
            _ => None,
        }
    }
}

/// One piece of damage, in the terms of the coded stream. Each is what one
/// wrong bit does to a block codec's data: applied to the decoded picture,
/// which by the transform's linearity is the same as decoding the damaged
/// coefficients.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BitError {
    /// A block's coefficient (u across, v down) off by `amount`: the block
    /// shows that cosine pattern. `tile` is the tile within the plane.
    Coefficient { plane: usize, tile_x: usize, tile_y: usize, u: usize, v: usize, amount: f32 },
    /// A block's average off by `amount`. Averages are sent as the
    /// difference from the block before, so every block after it in the row
    /// is off too — or, where nothing resets the chain, the rest of the
    /// picture (`to_end`).
    Average { plane: usize, mb_x: usize, mb_y: usize, amount: f32, to_end: bool },
    /// The decoder losing its place: the rest of the row's blocks land `by`
    /// macroblocks along.
    Displaced { mb_x: usize, mb_y: usize, by: usize },
}

/// Settings that act on one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameSettings {
    pub quality: f64,
    pub fixed_bitrate: f64,
    pub data_loss: f64,
    pub loss_pattern: LossPattern,
    pub concealment: Concealment,
    pub bit_errors: f64,
    /// Added motion: which (0 none) and how fast (−1…1).
    pub motion: i64,
    pub motion_speed: f64,
    /// The Bitrate limit: bits a frame may spend for each pixel of the
    /// picture (0: no limit), and the buffer's size in frames' worth.
    pub bits_per_pixel: f64,
    pub buffer_frames: f64,
    /// Datamosh: the chance that a keyframe at a cut is thrown away (the
    /// renderer decides the timed ones).
    pub datamosh: f64,
    /// Repeat motion: how many more times the decoder is given a frame it
    /// gets stuck on (0: it never does).
    pub repeats: i64,
    /// How much of the frame's differences each repeat adds again (the Burn
    /// control, 0…1).
    pub burn: f64,
    /// Which draw of everything random (the Pattern control).
    pub pattern: i64,
}

impl FrameSettings {
    /// The three settings every frame has, the rest off.
    pub fn new(quality: f64, fixed_bitrate: f64, data_loss: f64) -> Self {
        FrameSettings {
            quality,
            fixed_bitrate,
            data_loss,
            loss_pattern: LossPattern::Packets,
            concealment: Concealment::LastPicture,
            bit_errors: 0.0,
            motion: 0,
            motion_speed: 0.0,
            bits_per_pixel: 0.0,
            buffer_frames: 0.0,
            datamosh: 0.0,
            repeats: 0,
            burn: 1.0,
            pattern: 1,
        }
    }
}

/// Step sizes for one frame. Keyframes use the perceptual tables;
/// differences use a flat step, as MPEG's non-intra matrix does.
#[derive(Clone, Debug, PartialEq)]
pub struct Steps {
    pub luma: Vec<f32>,
    pub chroma: Vec<f32>,
    pub inter: f32,
    /// The transform's size the tables are for.
    pub block: usize,
    /// The multiple of the reference tables.
    pub scale: f32,
    /// Block averages kept fine whatever the scale (a stream with
    /// keyframes), or quantized along with the rest (JPEG).
    pub fine_averages: bool,
}

impl Steps {
    pub fn new(quality: f64, squeeze: f32) -> Self {
        Self::with_block(quality, squeeze, 8, false)
    }

    pub fn with_block(quality: f64, squeeze: f32, block: usize, fine_averages: bool) -> Self {
        Self::from_scale(DigitalCodec::table_scale(quality) * squeeze, block, fine_averages)
    }

    pub fn from_scale(s: f32, block: usize, fine_averages: bool) -> Self {
        let mut luma: Vec<f32> = DigitalCodec::table(&DigitalCodec::LUMA_TABLE, block).iter().map(|t| swift_max(1.0, (t * s).round())).collect();
        let mut chroma: Vec<f32> = DigitalCodec::table(&DigitalCodec::CHROMA_TABLE, block).iter().map(|t| swift_max(1.0, (t * s).round())).collect();
        if fine_averages {
            let average = DigitalCodec::average_step(s) * DigitalCodec::block_gain(block);
            luma[0] = swift_max(1.0, average.round());
            chroma[0] = luma[0];
        }
        Steps { luma, chroma, inter: swift_max(1.0, 16.0 * s * DigitalCodec::block_gain(block)), block, scale: s, fine_averages }
    }

    /// The same kind of steps at another scale.
    pub fn at(&self, scale: f32) -> Self {
        Self::from_scale(scale, self.block, self.fine_averages)
    }
}

/// How a predicted frame codes each macroblock.
#[derive(Clone, Debug, PartialEq)]
pub struct Motion {
    pub vectors: Vec<MotionVector>,
    /// Sent whole, with no prediction: the last picture has nothing close
    /// enough to start from.
    pub whole: Vec<bool>,
    /// The mean absolute error of the best prediction, per pixel.
    pub error: f32,
    /// How much of the picture has to be sent whole.
    pub whole_share: f32,
}

/// The DCT codec's functions (the Mac's `enum DigitalCodec` namespace).
pub struct DigitalCodec;

impl DigitalCodec {
    // MARK: - quantization

    /// JPEG reference tables (ITU T.81 Annex K), natural order.
    pub const LUMA_TABLE: [f32; 64] = [
        16.0, 11.0, 10.0, 16.0, 24.0, 40.0, 51.0, 61.0,
        12.0, 12.0, 14.0, 19.0, 26.0, 58.0, 60.0, 55.0,
        14.0, 13.0, 16.0, 24.0, 40.0, 57.0, 69.0, 56.0,
        14.0, 17.0, 22.0, 29.0, 51.0, 87.0, 80.0, 62.0,
        18.0, 22.0, 37.0, 56.0, 68.0, 109.0, 103.0, 77.0,
        24.0, 35.0, 55.0, 64.0, 81.0, 104.0, 113.0, 92.0,
        49.0, 64.0, 78.0, 87.0, 103.0, 121.0, 120.0, 101.0,
        72.0, 92.0, 95.0, 98.0, 112.0, 100.0, 103.0, 99.0,
    ];
    pub const CHROMA_TABLE: [f32; 64] = [
        17.0, 18.0, 24.0, 47.0, 99.0, 99.0, 99.0, 99.0,
        18.0, 21.0, 26.0, 66.0, 99.0, 99.0, 99.0, 99.0,
        24.0, 26.0, 56.0, 99.0, 99.0, 99.0, 99.0, 99.0,
        47.0, 66.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0,
        99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0,
        99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0,
        99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0,
        99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0, 99.0,
    ];

    /// The quantizer scale (a multiple of the reference tables) for the
    /// Quality control: 25× at 0 (JPEG quality 2) to 0.1× at 1 (JPEG 95).
    /// Measured damage grows with the square root of the step (mean error ∝
    /// scale^0.51 across the whole range), so the square root is what runs
    /// linearly: every step of the slider changes the damage by the same
    /// amount. JPEG's own quality number (used before 0.19) spent two thirds
    /// of the damage in its bottom tenth.
    pub fn scale_roots() -> (f64, f64) {
        (5.0, 0.1f64.sqrt())
    }

    pub fn table_scale(quality: f64) -> f32 {
        let (worst, best) = Self::scale_roots();
        let q = swift_min(1.0, swift_max(0.0, quality));
        let r = worst + (best - worst) * q;
        (r * r) as f32
    }

    /// A Quality value from before 0.19 (JPEG quality 2 + 93u), as today's
    /// slider value giving the same quantizer.
    pub fn quality_from_jpeg_scale(old: f64) -> f64 {
        let (worst, best) = Self::scale_roots();
        let q = 2.0 + 93.0 * swift_min(1.0, swift_max(0.0, old));
        let scale = (if q < 50.0 { 5000.0 / q } else { 200.0 - 2.0 * q }) / 100.0;
        swift_min(1.0, swift_max(0.0, (worst - scale.sqrt()) / (worst - best)))
    }

    /// The scale of a real encoder's coarsest quantizer (MPEG and H.263's
    /// 31: a difference step of 62) — Quality 65%.
    pub const COARSEST_REAL_SCALE: f32 = 62.0 / 16.0;

    /// The step of a block's average in a stream with keyframes. MPEG-1,
    /// H.263 and MPEG-4 all send it in steps of 8 (one brightness level)
    /// however coarse everything else gets, which is why starved video goes
    /// soft and blocky but keeps its colors. Below Quality 65%, past where
    /// real encoders stop, it coarsens too, slowly at first and by the
    /// bottom as far as JPEG's would: flat slabs of the wrong color. (With
    /// it held fine, everything under 45% looked the same.)
    pub fn average_step(scale: f32) -> f32 {
        8.0 * swift_max(1.0, scale / Self::COARSEST_REAL_SCALE).powf(2.1)
    }

    /// A difference coefficient's level, as H.263 quantizes: nothing until
    /// it passes 1.25 steps, so small changes and noise send nothing and
    /// blocks go stale instead of filling with stray patterns.
    #[inline(always)]
    pub fn difference_level(c: f32, step: f32) -> f32 {
        let q = c.abs() / step - 0.25;
        if q < 1.0 {
            0.0
        } else if c < 0.0 {
            -q.floor()
        } else {
            q.floor()
        }
    }

    /// The value it decodes to: the middle of what rounds to that level.
    #[inline(always)]
    pub fn difference_value(level: f32, step: f32) -> f32 {
        if level == 0.0 {
            0.0
        } else {
            (if level < 0.0 { level - 0.5 } else { level + 0.5 }) * step
        }
    }

    /// A reference table for an n×n transform: each coefficient takes the
    /// step of the 8×8 one at the same spatial frequency (between two, for
    /// 16×16), times `block_gain`.
    pub fn table(base: &[f32; 64], n: usize) -> Vec<f32> {
        if n == 8 {
            return base.to_vec();
        }
        let gain = Self::block_gain(n);
        let mut out = vec![0f32; n * n];
        for v in 0..n {
            for u in 0..n {
                let fu = u as f32 * 8.0 / n as f32;
                let fv = v as f32 * 8.0 / n as f32;
                let u0 = swift_min(7, fu as usize);
                let v0 = swift_min(7, fv as usize);
                let u1 = swift_min(7, u0 + 1);
                let v1 = swift_min(7, v0 + 1);
                let tu = fu - u0 as f32;
                let tv = fv - v0 as f32;
                let top = base[v0 * 8 + u0] + (base[v0 * 8 + u1] - base[v0 * 8 + u0]) * tu;
                let bottom = base[v1 * 8 + u0] + (base[v1 * 8 + u1] - base[v1 * 8 + u0]) * tu;
                out[v * n + u] = (top + (bottom - top) * tv) * gain;
            }
        }
        out
    }

    /// How the steps grow with the transform's size: (n / 8)^0.5. An
    /// orthonormal transform's coefficients grow with its size (a flat
    /// block's average is n times its level), so the same step is finer in a
    /// big block and coarser in a small one; this keeps the damage at one
    /// Quality about the same whatever the block. (The Mac's `pow`, as its
    /// exact floats.)
    pub fn block_gain(n: usize) -> f32 {
        match n {
            4 => f32::from_bits(BLOCK_GAIN_4_BITS),
            16 => f32::from_bits(BLOCK_GAIN_16_BITS),
            _ => 1.0,
        }
    }

    // MARK: - DCT

    /// Orthonormal 8-point DCT-II basis, C[u * 8 + x]: `a(u) cos((2x+1)uπ/16)`
    /// in double precision, stored as the exact floats the Mac computes (so
    /// a different platform's `cos` can't move a bit).
    pub fn basis() -> [f32; 64] {
        let mut c = [0f32; 64];
        for (k, b) in DCT_BASIS_BITS.iter().enumerate() {
            c[k] = f32::from_bits(*b);
        }
        c
    }

    /// The n-point basis, C[u * n + x], for n = 4, 8 or 16.
    pub fn basis_n(n: usize) -> Vec<f32> {
        let bits: &[u32] = match n {
            4 => &DCT_BASIS_4_BITS,
            16 => &DCT_BASIS_16_BITS,
            _ => &DCT_BASIS_BITS,
        };
        bits.iter().map(|b| f32::from_bits(*b)).collect()
    }

    /// out[u,v] = Σ C[u,x] C[v,y] in[x,y] — `input` row-major with `stride`,
    /// for an n×n block (4, 8 or 16; each compiled for its own size).
    #[inline(always)]
    pub fn forward_dct(input: &[f32], stride: usize, out: &mut [f32], tmp: &mut [f32], c: &[f32], n: usize) {
        match n {
            4 => Self::forward::<4>(input, stride, out, tmp, c),
            16 => Self::forward::<16>(input, stride, out, tmp, c),
            _ => Self::forward::<8>(input, stride, out, tmp, c),
        }
    }

    #[inline(always)]
    fn forward<const N: usize>(input: &[f32], stride: usize, out: &mut [f32], tmp: &mut [f32], c: &[f32]) {
        // Rows: tmp[y, u] = Σx C[u,x] in[y,x]
        for y in 0..N {
            let row = &input[y * stride..y * stride + N];
            for u in 0..N {
                let cu = &c[u * N..u * N + N];
                let mut s = 0f32;
                for x in 0..N {
                    s += cu[x] * row[x];
                }
                tmp[y * N + u] = s;
            }
        }
        // Columns: out[v, u] = Σy C[v,y] tmp[y,u]
        for v in 0..N {
            let cv = &c[v * N..v * N + N];
            for u in 0..N {
                let mut s = 0f32;
                for y in 0..N {
                    s += cv[y] * tmp[y * N + u];
                }
                out[v * N + u] = s;
            }
        }
    }

    /// The inverse: out[y,x] = Σ C[v,y] C[u,x] coef[v,u].
    #[inline(always)]
    pub fn inverse_dct(coef: &[f32], out: &mut [f32], stride: usize, tmp: &mut [f32], c: &[f32], n: usize) {
        match n {
            4 => Self::inverse::<4>(coef, out, stride, tmp, c),
            16 => Self::inverse::<16>(coef, out, stride, tmp, c),
            _ => Self::inverse::<8>(coef, out, stride, tmp, c),
        }
    }

    #[inline(always)]
    fn inverse<const N: usize>(coef: &[f32], out: &mut [f32], stride: usize, tmp: &mut [f32], c: &[f32]) {
        // Columns: tmp[y, u] = Σv C[v,y] coef[v,u]
        for y in 0..N {
            for u in 0..N {
                let mut s = 0f32;
                for v in 0..N {
                    s += c[v * N + y] * coef[v * N + u];
                }
                tmp[y * N + u] = s;
            }
        }
        // Rows: out[y, x] = Σu C[u,x] tmp[y,u]
        for y in 0..N {
            let row = &mut out[y * stride..y * stride + N];
            for x in 0..N {
                let mut s = 0f32;
                for u in 0..N {
                    s += c[u * N + x] * tmp[y * N + u];
                }
                row[x] = s;
            }
        }
    }

    // MARK: - keyframes

    /// Code `source` with no prediction into `recon`.
    pub fn code_intra(source: &CodecPicture, recon: &mut CodecPicture, steps: &Steps) {
        let n = steps.block;
        let nn = n * n;
        let c = Self::basis_n(n);
        for (i, (src, dst)) in source.planes().into_iter().zip(recon.planes_mut()).enumerate() {
            let t = if i == 0 { &steps.luma } else { &steps.chroma };
            let w = src.width;
            dst.data.par_chunks_mut(n * w).enumerate().for_each(|(ty, out)| {
                let mut block = [0f32; 256];
                let mut coef = [0f32; 256];
                let mut tmp = [0f32; 256];
                for tx in 0..(w / n) {
                    let origin = ty * n * w + tx * n;
                    for y in 0..n {
                        for x in 0..n {
                            block[y * n + x] = src.data[origin + y * w + x] - 128.0;
                        }
                    }
                    Self::forward_dct(&block, n, &mut coef, &mut tmp, &c, n);
                    for k in 0..nn {
                        // JPEG rounding: to the nearest step.
                        coef[k] = (coef[k] / t[k]).round() * t[k];
                    }
                    Self::inverse_dct(&coef, &mut block, n, &mut tmp, &c, n);
                    for y in 0..n {
                        for x in 0..n {
                            out[y * w + tx * n + x] = clampf((block[y * n + x] + 128.0).round(), 0.0, 255.0);
                        }
                    }
                }
            });
        }
    }

    // MARK: - prediction

    /// Sum of absolute differences between the source macroblock at (bx, by)
    /// and the reference displaced by (dx, dy), giving up past `limit`.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn sad(src: &CodecPlane, reference: &CodecPlane, bx: usize, by: usize, dx: isize, dy: isize, limit: f32, m: usize) -> f32 {
        let w = src.width;
        let rx = bx as isize + dx;
        let ry = by as isize + dy;
        let mut total = 0f32;
        if rx >= 0 && ry >= 0 && rx + m as isize <= reference.width as isize && ry + m as isize <= reference.height as isize {
            let (rx, ry) = (rx as usize, ry as usize);
            for y in 0..m {
                let s = &src.data[(by + y) * w + bx..(by + y) * w + bx + m];
                let r = &reference.data[(ry + y) * w + rx..(ry + y) * w + rx + m];
                for x in 0..m {
                    total += (s[x] - r[x]).abs();
                }
                if total >= limit {
                    return total;
                }
            }
        } else {
            for y in 0..m {
                let s = &src.data[(by + y) * w + bx..(by + y) * w + bx + m];
                for x in 0..m {
                    total += (s[x] - reference.clamped(rx + x as isize, ry + y as isize)).abs();
                }
                if total >= limit {
                    return total;
                }
            }
        }
        total
    }

    pub const SEARCH_RANGE: isize = 24;

    /// As `sad`, against the reference displaced by half pixels: between
    /// pixels, the mean of the two (or four) around.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn half_sad(src: &CodecPlane, reference: &CodecPlane, bx: usize, by: usize, hx: isize, hy: isize, limit: f32, m: usize) -> f32 {
        let (fx, fy) = (hx & 1, hy & 1);
        if fx == 0 && fy == 0 {
            return Self::sad(src, reference, bx, by, hx >> 1, hy >> 1, limit, m);
        }
        let (rx, ry) = (bx as isize + (hx >> 1), by as isize + (hy >> 1));
        let w = src.width;
        let mut total = 0f32;
        let inside = rx >= 0 && ry >= 0 && rx + m as isize + 1 <= reference.width as isize && ry + m as isize + 1 <= reference.height as isize;
        for y in 0..m {
            let s = &src.data[(by + y) * w + bx..(by + y) * w + bx + m];
            if inside {
                let at = (ry as usize + y) * w + rx as usize;
                let a = &reference.data[at..at + m + 1];
                let b = &reference.data[at + fy as usize * w..at + fy as usize * w + m + 1];
                let fx = fx as usize;
                let (a1, b1) = (&a[fx..fx + m], &b[fx..fx + m]);
                let (a, b) = (&a[..m], &b[..m]);
                for x in 0..m {
                    total += (s[x] - (a[x] + a1[x] + b[x] + b1[x]) / 4.0).abs();
                }
            } else {
                for x in 0..m {
                    let (px, py) = (rx + x as isize, ry + y as isize);
                    let v = reference.clamped(px, py) + reference.clamped(px + fx, py) + reference.clamped(px, py + fy) + reference.clamped(px + fx, py + fy);
                    total += (s[x] - v / 4.0).abs();
                }
            }
            if total >= limit {
                return total;
            }
        }
        total
    }

    /// Bits one part of a vector costs, sent as its change from the one
    /// before (half pixels).
    #[inline(always)]
    pub fn vector_part_bits(d: i64) -> i64 {
        1 + 2 * (64 - d.abs().leading_zeros() as i64)
    }

    /// Motion search for every macroblock: the colocated vector from the last
    /// frame, the left neighbor's and zero as starting points, then a
    /// shrinking diamond of whole pixels, then the half pixels around the
    /// best. A vector unlike the one before it has to earn the bits it costs
    /// (more so the coarser the quantizer), which keeps plain areas moving
    /// together. Rows run in parallel (each only uses its own left neighbor),
    /// so the result doesn't depend on the core count.
    pub fn search_motion(source: &CodecPicture, reference: &CodecPicture, previous: &[MotionVector], g: &CodecGeometry, step: f32) -> Motion {
        let src = &source.y;
        let refp = &reference.y;
        let cols = g.mb_cols();
        let m = g.mb();
        let area = (m * m) as f32 / 256.0;
        // A small bias keeps still areas still (48 for a 16×16 block).
        let still_bias = -48.0 * area;
        let bit_cost = swift_min(12.0, swift_max(1.0, step / 5.0)) * area;
        // MPEG-2's reference encoder's rule (Test Model 5): a block is sent
        // whole when the prediction is bad (a mean square error over 64) and
        // worse than the block's own spread around its average.
        let bad_error = 64.0 * (m * m) as f32;
        // 4:1:1's color blocks are two macroblocks wide, so those pair up.
        let pair = swift_max(1, g.sx() * g.block / m);
        let rows: Vec<(Vec<MotionVector>, Vec<bool>, f32)> = (0..g.mb_rows())
            .into_par_iter()
            .map(|my| {
                let mut out = vec![MotionVector::default(); cols];
                let mut modes = vec![false; cols];
                let mut left = MotionVector::default();
                let mut sum = 0f32;
                let (mut pair_predicted, mut pair_own, mut pair_size) = (0f32, 0f32, 0usize);
                for mx in 0..cols {
                    let bx = mx * m;
                    let by = my * m;
                    let r = Self::SEARCH_RANGE;
                    let bias = |hx: isize, hy: isize| -> f32 {
                        (if hx == 0 && hy == 0 { still_bias } else { 0.0 })
                            + bit_cost * (Self::vector_part_bits(hx as i64 - left.dx as i64) + Self::vector_part_bits(hy as i64 - left.dy as i64)) as f32
                    };
                    let cost = |v: (isize, isize), limit: f32| -> f32 {
                        if !(v.0.abs() <= r && v.1.abs() <= r) {
                            return f32::INFINITY;
                        }
                        let b = bias(2 * v.0, 2 * v.1);
                        Self::sad(src, refp, bx, by, v.0, v.1, limit - b, m) + b
                    };
                    let mut best: (isize, isize) = (0, 0);
                    let mut best_cost = cost(best, f32::INFINITY);
                    for cand in [previous[my * cols + mx], left] {
                        let v = ((cand.dx >> 1) as isize, (cand.dy >> 1) as isize);
                        if v == best {
                            continue;
                        }
                        let cst = cost(v, best_cost);
                        if cst < best_cost {
                            best_cost = cst;
                            best = v;
                        }
                    }
                    let mut step: isize = 8;
                    while step >= 1 {
                        let mut moved = true;
                        let mut guard_count = 0;
                        while moved && guard_count < 8 {
                            moved = false;
                            guard_count += 1;
                            for d in [(step, 0), (-step, 0), (0, step), (0, -step)] {
                                let v = (best.0 + d.0, best.1 + d.1);
                                let cst = cost(v, best_cost);
                                if cst < best_cost {
                                    best_cost = cst;
                                    best = v;
                                    moved = true;
                                }
                            }
                        }
                        step /= 2;
                    }
                    let center = (2 * best.0, 2 * best.1);
                    let mut half = center;
                    for dy in -1..=1isize {
                        for dx in -1..=1isize {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let v = (center.0 + dx, center.1 + dy);
                            let b = bias(v.0, v.1);
                            let cst = Self::half_sad(src, refp, bx, by, v.0, v.1, best_cost - b, m) + b;
                            if cst < best_cost {
                                best_cost = cst;
                                half = v;
                            }
                        }
                    }
                    let mv = MotionVector { dx: half.0 as i32, dy: half.1 as i32 };
                    out[mx] = mv;
                    left = mv;
                    let (error, predicted, own) = Self::judge(src, refp, bx, by, half.0, half.1, m);
                    sum += error;
                    pair_predicted += predicted;
                    pair_own += own;
                    pair_size += 1;
                    if (mx + 1) % pair == 0 || mx == cols - 1 {
                        let is_whole = pair_predicted > bad_error * pair_size as f32 && pair_own < pair_predicted;
                        modes[mx + 1 - pair_size..=mx].fill(is_whole);
                        (pair_predicted, pair_own, pair_size) = (0.0, 0.0, 0);
                    }
                }
                (out, modes, sum)
            })
            .collect();
        let mut vectors = Vec::with_capacity(g.mb_count());
        let mut whole = Vec::with_capacity(g.mb_count());
        let mut total = 0f32;
        for (v, w, e) in rows {
            vectors.extend(v);
            whole.extend(w);
            total += e;
        }
        let whole_share = whole.iter().filter(|w| **w).count() as f32 / swift_max(1, g.mb_count()) as f32;
        Motion { vectors, whole, error: total / (g.luma_w() * g.luma_h()) as f32, whole_share }
    }

    /// A macroblock against its best prediction: the sum of absolute errors,
    /// the sum of their squares, and the squares of the block's own spread
    /// around its average.
    fn judge(src: &CodecPlane, reference: &CodecPlane, bx: usize, by: usize, hx: isize, hy: isize, m: usize) -> (f32, f32, f32) {
        let (fx, fy) = (hx & 1, hy & 1);
        let (rx, ry) = (bx as isize + (hx >> 1), by as isize + (hy >> 1));
        let w = src.width;
        let (mut error, mut predicted, mut total, mut squares) = (0f32, 0f32, 0f32, 0f32);
        let inside = rx >= 0 && ry >= 0 && rx + m as isize + 1 <= reference.width as isize && ry + m as isize + 1 <= reference.height as isize;
        for y in 0..m {
            let s = &src.data[(by + y) * w + bx..(by + y) * w + bx + m];
            for x in 0..m {
                let v = if inside {
                    let a = (ry as usize + y) * w + rx as usize + x;
                    let b = a + fy as usize * w;
                    let d = &reference.data;
                    (d[a] + d[a + fx as usize] + d[b] + d[b + fx as usize]) / 4.0
                } else {
                    let (px, py) = (rx + x as isize, ry + y as isize);
                    (reference.clamped(px, py) + reference.clamped(px + fx, py) + reference.clamped(px, py + fy) + reference.clamped(px + fx, py + fy)) / 4.0
                };
                let d = s[x] - v;
                error += d.abs();
                predicted += d * d;
                total += s[x];
                squares += s[x] * s[x];
            }
        }
        (error, predicted, swift_max(0.0, squares - total * total / (m * m) as f32))
    }

    /// A luma vector's part as half pixels of a plane `f` times smaller. In
    /// between, it goes to the half pixel, as H.263 does.
    #[inline(always)]
    pub fn scaled_vector(v: i32, f: usize) -> isize {
        let v = v as isize;
        if f <= 1 {
            return v;
        }
        let f = f as isize;
        let lo = v.div_euclid(f);
        let rest = v - lo * f;
        if rest * 2 == f {
            return if lo & 1 == 0 { lo + 1 } else { lo };
        }
        if rest * 2 > f { lo + 1 } else { lo }
    }

    /// Fill `prediction` with `reference` moved by each macroblock's vector;
    /// mid-gray (what a whole block's coefficients are taken from) for the
    /// ones sent whole. Between pixels the prediction is the mean of its
    /// neighbors, rounded up on even frames and down on odd ones, as MPEG-4
    /// alternates it: always up would brighten a picture that is passed along
    /// for hundreds of frames, which a datamosh's is.
    pub fn compensate(reference: &CodecPicture, vectors: &[MotionVector], whole: &[bool], index: i64, g: &CodecGeometry, prediction: &mut CodecPicture) {
        let down: f32 = if index & 1 == 0 { 0.0 } else { 1.0 };
        for (i, (refp, dst)) in reference.planes().into_iter().zip(prediction.planes_mut()).enumerate() {
            let fx = if i == 0 { 1 } else { g.sx() };
            let fy = if i == 0 { 1 } else { g.sy() };
            let bw = g.mb() / fx;
            let bh = g.mb() / fy;
            let w = dst.width;
            let height = dst.height;
            let cols = g.mb_cols();
            let mb_rows = g.mb_rows();
            dst.data.par_chunks_mut(bh * w).enumerate().for_each(|(my, rows)| {
                if my >= mb_rows {
                    return;
                }
                for mx in 0..cols {
                    let k = my * cols + mx;
                    let (x0, y0) = (mx * bw, my * bh);
                    let (y1, x1) = (swift_min(height, y0 + bh), swift_min(w, x0 + bw));
                    if x1 <= x0 || y1 <= y0 {
                        continue;
                    }
                    let n = x1 - x0;
                    if whole[k] {
                        for y in y0..y1 {
                            rows[(y - y0) * w + x0..(y - y0) * w + x1].fill(128.0);
                        }
                        continue;
                    }
                    let (hx, hy) = (Self::scaled_vector(vectors[k].dx, fx), Self::scaled_vector(vectors[k].dy, fy));
                    let (px, py, dx, dy) = (hx & 1, hy & 1, hx >> 1, hy >> 1);
                    let (rx, ry) = (x0 as isize + dx, y0 as isize + dy);
                    let inside = rx >= 0 && rx + n as isize + 1 <= w as isize && ry >= 0 && y1 as isize + dy + 1 <= refp.height as isize;
                    for y in y0..y1 {
                        let out = &mut rows[(y - y0) * w + x0..(y - y0) * w + x1];
                        if inside {
                            let at = (y as isize + dy) as usize * w + rx as usize;
                            let a = &refp.data[at..at + n + 1];
                            let below = at + py as usize * w;
                            let b = &refp.data[below..below + n + 1];
                            match (px, py) {
                                (0, 0) => out.copy_from_slice(&a[..n]),
                                (1, 0) => {
                                    for x in 0..n {
                                        out[x] = ((a[x] + a[x + 1] + 1.0 - down) / 2.0).floor();
                                    }
                                }
                                (0, _) => {
                                    for x in 0..n {
                                        out[x] = ((a[x] + b[x] + 1.0 - down) / 2.0).floor();
                                    }
                                }
                                _ => {
                                    for x in 0..n {
                                        out[x] = ((a[x] + a[x + 1] + b[x] + b[x + 1] + 2.0 - down) / 4.0).floor();
                                    }
                                }
                            }
                        } else {
                            for (x, o) in out.iter_mut().enumerate() {
                                let (sx, sy) = ((x0 + x) as isize + dx, y as isize + dy);
                                if px == 0 && py == 0 {
                                    *o = refp.clamped(sx, sy);
                                    continue;
                                }
                                let v = refp.clamped(sx, sy) + refp.clamped(sx + px, sy) + refp.clamped(sx, sy + py) + refp.clamped(sx + px, sy + py);
                                // (One way between, each pixel counts twice.)
                                *o = if px == 1 && py == 1 { ((v + 2.0 - down) / 4.0).floor() } else { ((v / 2.0 + 1.0 - down) / 2.0).floor() };
                            }
                        }
                    }
                }
            });
            // Color planes padded past the last macroblock follow the edge.
            if bw * cols < w || bh * mb_rows < height {
                for y in 0..height {
                    for x in 0..w {
                        if x >= bw * cols || y >= bh * mb_rows {
                            let v = dst.clamped(
                                swift_min(x, bw * cols - 1) as isize,
                                swift_min(y, bh * mb_rows - 1) as isize,
                            );
                            dst.data[y * w + x] = v;
                        }
                    }
                }
            }
        }
    }

    /// The macroblock a tile belongs to, in plane `plane`.
    #[inline(always)]
    pub fn macroblock_of_tile(tx: usize, ty: usize, plane: usize, g: &CodecGeometry) -> usize {
        let fx = if plane == 0 { 1 } else { g.sx() };
        let fy = if plane == 0 { 1 } else { g.sy() };
        swift_min(g.mb_rows() - 1, ty * g.block * fy / g.mb()) * g.mb_cols() + swift_min(g.mb_cols() - 1, tx * g.block * fx / g.mb())
    }

    /// Quantize the difference between `source` and `prediction`, writing the
    /// difference the decoder reconstructs into `residual`. Blocks sent whole
    /// go through a keyframe's tables.
    pub fn code_residual(source: &CodecPicture, prediction: &CodecPicture, steps: &Steps, whole: &[bool], g: &CodecGeometry, residual: &mut CodecPicture) {
        let n = steps.block;
        let nn = n * n;
        let step = steps.inter;
        let c = Self::basis_n(n);
        for (i, (src, (pred, dst))) in source.planes().into_iter().zip(prediction.planes().into_iter().zip(residual.planes_mut())).enumerate() {
            let w = src.width;
            let t = if i == 0 { &steps.luma } else { &steps.chroma };
            dst.data.par_chunks_mut(n * w).enumerate().for_each(|(ty, out)| {
                let mut block = [0f32; 256];
                let mut coef = [0f32; 256];
                let mut tmp = [0f32; 256];
                for tx in 0..(w / n) {
                    let origin = ty * n * w + tx * n;
                    for y in 0..n {
                        for x in 0..n {
                            let k = origin + y * w + x;
                            block[y * n + x] = src.data[k] - pred.data[k];
                        }
                    }
                    Self::forward_dct(&block, n, &mut coef, &mut tmp, &c, n);
                    let mut any = false;
                    if whole[Self::macroblock_of_tile(tx, ty, i, g)] {
                        for k in 0..nn {
                            let level = (coef[k] / t[k]).round();
                            coef[k] = level * t[k];
                            any |= level != 0.0;
                        }
                    } else {
                        for k in 0..nn {
                            let level = Self::difference_level(coef[k], step);
                            coef[k] = Self::difference_value(level, step);
                            any |= level != 0.0;
                        }
                    }
                    if any {
                        Self::inverse_dct(&coef, &mut out[tx * n..], w, &mut tmp, &c, n);
                    } else {
                        for y in 0..n {
                            out[y * w + tx * n..y * w + tx * n + n].fill(0.0);
                        }
                    }
                }
            });
        }
    }

    /// recon = clamp(round(prediction + residual)), skipping lost
    /// macroblocks' residual when `lost` is given. `fade` weakens the
    /// residual, except in the macroblocks sent whole (theirs is the picture
    /// itself).
    pub fn reconstruct(prediction: &CodecPicture, residual: &CodecPicture, lost: Option<&[bool]>, fade: Option<(f32, &[bool])>, g: &CodecGeometry, recon: &mut CodecPicture) {
        for (i, (pred, (res, dst))) in prediction
            .planes()
            .into_iter()
            .zip(residual.planes().into_iter().zip(recon.planes_mut()))
            .enumerate()
        {
            let fx = if i == 0 { 1 } else { g.sx() };
            let fy = if i == 0 { 1 } else { g.sy() };
            let w = dst.width;
            let cols = g.mb_cols();
            let rows = g.mb_rows();
            let m = g.mb();
            dst.data.par_chunks_mut(w).enumerate().for_each(|(y, out)| {
                let my = swift_min(rows - 1, y * fy / m);
                for x in 0..w {
                    let k = y * w + x;
                    let mut v = pred.data[k];
                    let mb = my * cols + swift_min(cols - 1, x * fx / m);
                    if lost.map(|l| l[mb]) != Some(true) {
                        match fade {
                            Some((amount, whole)) if !whole[mb] => v += res.data[k] * amount,
                            _ => v += res.data[k],
                        }
                    }
                    out[x] = clampf(v.round(), 0.0, 255.0);
                }
            });
        }
    }

    // MARK: - errors

    /// The seed of something random under the Pattern control: pattern 1 is
    /// the seed itself, every other number another draw altogether.
    pub fn seed(base: u64, pattern: i64) -> u64 {
        if pattern <= 1 {
            return base;
        }
        SplitMix::new(base ^ (pattern as u64).wrapping_mul(0xA076_1D64_78BD_642F)).next()
    }

    /// Which macroblocks frame `index` loses: runs of blocks (a lost packet
    /// or a damaged stretch of tape), mostly short, sometimes a row or more.
    /// `draw` is the Pattern control.
    pub fn lost_blocks(amount: f64, index: i64, g: &CodecGeometry, pattern: LossPattern, draw: i64) -> Option<Vec<bool>> {
        if !(amount > 0.0) {
            return None;
        }
        match pattern {
            LossPattern::Packets => {}
            LossPattern::DvTape => return Self::dv_tape_loss(amount, index, g, draw),
            LossPattern::CloggedHead => return Self::clogged_head_loss(amount, index, g, draw),
        }
        let count = g.mb_count();
        let mut lost = vec![false; count];
        let mut rng = SplitMix::new(Self::seed((index as u64).wrapping_mul(0x9E37_79B9) ^ 0x10C5, draw));
        let mean_run = 1.0 + g.mb_cols() as f64 * 2.0 / 3.0;
        let start = swift_min(1.0, amount * 0.3 / mean_run);
        let mut i = 0usize;
        let mut any = false;
        while i < count {
            if rng.unit() < start {
                let u = rng.unit();
                let run = 1 + (u * u * (2 * g.mb_cols()) as f64) as usize;
                for j in i..swift_min(count, i + run) {
                    lost[j] = true;
                }
                any = true;
                i += run;
            } else {
                i += 1;
            }
        }
        if any { Some(lost) } else { None }
    }

    // DV's layout (SMPTE 314M, 525/60): the picture is 50 superblocks, 5
    // across and 10 down, each 27 macroblocks. A frame is 10 tracks on the
    // tape. Track i holds, block by block in step, the superblocks at rows
    // i+2, i+6, i+8, i and i+4 of columns 2, 1, 3, 0 and 4: a stretch of one
    // track is the same stretch of five rectangles spread over the picture.
    // Row i's superblocks all lie on tracks of i's parity, so a deck's two
    // heads (alternate tracks) each own every other band.
    pub const DV_ROWS: usize = 10;
    pub const DV_COLUMNS: usize = 5;
    /// On tape, a patch holds the last picture the decoder showed, which
    /// could reach back without limit. Every this many captures the tape
    /// reads clean (a clogged head clears for a moment, as they do), so a
    /// frame's picture never depends on more than that much before it.
    pub const TAPE_REFRESH: i64 = 24;
    /// (row offset, column) of a track's five superblocks.
    pub const DV_TRACK_ORDER: [(usize, usize); 5] = [(2, 2), (6, 1), (8, 3), (0, 0), (4, 4)];

    /// The macroblocks of superblock (row, column), in the order DV writes
    /// them: down the first column of blocks, up the next, and so on.
    pub fn dv_superblock(row: usize, column: usize, g: &CodecGeometry) -> Vec<usize> {
        let rows = swift_min(Self::DV_ROWS, g.mb_rows());
        let cols = swift_min(Self::DV_COLUMNS, g.mb_cols());
        if !(row < rows && column < cols) {
            return Vec::new();
        }
        let y0 = row * g.mb_rows() / rows;
        let y1 = (row + 1) * g.mb_rows() / rows;
        let x0 = column * g.mb_cols() / cols;
        let x1 = (column + 1) * g.mb_cols() / cols;
        let mut out = Vec::with_capacity((y1 - y0) * (x1 - x0));
        for x in x0..x1 {
            if (x - x0) % 2 == 0 {
                for y in y0..y1 {
                    out.push(y * g.mb_cols() + x);
                }
            } else {
                for y in (y0..y1).rev() {
                    out.push(y * g.mb_cols() + x);
                }
            }
        }
        out
    }

    /// Mark the stretch [from, to) (fractions of a track) of track `track`.
    pub fn lose_dv_stretch(track: usize, from: f64, to: f64, g: &CodecGeometry, lost: &mut [bool]) {
        let rows = swift_min(Self::DV_ROWS, g.mb_rows());
        for (offset, column) in Self::DV_TRACK_ORDER {
            let blocks = Self::dv_superblock((track + offset * rows / Self::DV_ROWS) % rows, column, g);
            if blocks.is_empty() {
                continue;
            }
            let count = blocks.len() as i64;
            let a = (from * blocks.len() as f64).floor() as i64;
            let b = swift_max(a + 1, (to * blocks.len() as f64).ceil() as i64);
            for k in a..swift_min(count, b) {
                lost[blocks[k as usize]] = true;
            }
        }
    }

    /// DV tape dropouts: short stretches of single tracks, now and then a
    /// whole track, and scratches along the tape, which cross every track at
    /// the same place and stay for a while.
    pub fn dv_tape_loss(amount: f64, index: i64, g: &CodecGeometry, draw: i64) -> Option<Vec<bool>> {
        if index % Self::TAPE_REFRESH == 0 {
            return None;
        }
        let mut lost = vec![false; g.mb_count()];
        let mut any = false;
        let mut rng = SplitMix::new(Self::seed((index as u64).wrapping_mul(0x9E37_79B9) ^ 0xD7A9E, draw));
        for track in 0..Self::DV_ROWS {
            if !(rng.unit() < amount * 0.6) {
                continue;
            }
            let u = rng.unit();
            if u > 1.0 - 0.25 * amount {
                Self::lose_dv_stretch(track, 0.0, 1.0, g, &mut lost);
            } else {
                let start = rng.unit();
                let v = rng.unit();
                Self::lose_dv_stretch(track, start, swift_min(1.0, start + 0.04 + 0.5 * v * v * amount), g, &mut lost);
            }
            any = true;
        }
        // A scratch: the same few blocks of every track, for about half a
        // second of tape.
        let mut slow = SplitMix::new(Self::seed(((index / 14) as u64).wrapping_mul(0xC2B2_AE3D) ^ 0x5C4A7C, draw));
        if slow.unit() < amount * 0.7 {
            let start = slow.unit() * 0.94;
            let width = 0.04 + 0.1 * slow.unit() * amount;
            for track in 0..Self::DV_ROWS {
                Self::lose_dv_stretch(track, start, start + width, g, &mut lost);
            }
            any = true;
        }
        if any { Some(lost) } else { None }
    }

    /// A clogged head: the odd tracks read badly, more or less so as the
    /// dirt shifts. Their bands lose runs of blocks; badly clogged, all.
    pub fn clogged_head_loss(amount: f64, index: i64, g: &CodecGeometry, draw: i64) -> Option<Vec<bool>> {
        if index % Self::TAPE_REFRESH == 0 {
            return None;
        }
        let mut lost = vec![false; g.mb_count()];
        let mut any = false;
        // How bad it is right now: drifting over a second or so.
        let level = |step: i64| -> f64 {
            let mut r = SplitMix::new(Self::seed((step as u64).wrapping_mul(0xA24B_AED4) ^ 0xC106, draw));
            r.unit()
        };
        let t = index as f64 / 24.0;
        let i0 = t.floor() as i64;
        let f = t - i0 as f64;
        let drift = level(i0) + (level(i0 + 1) - level(i0)) * f * f * (3.0 - 2.0 * f);
        let clog = swift_min(1.0, amount * (0.7 + 0.6 * drift));
        let chance = swift_min(1.0, clog * clog * 1.6);
        let mut rng = SplitMix::new(Self::seed((index as u64).wrapping_mul(0x9E37_79B9) ^ 0xC106_6ED, draw));
        let rows = swift_min(Self::DV_ROWS, g.mb_rows());
        let cols = swift_min(Self::DV_COLUMNS, g.mb_cols());
        let mut row = 1;
        while row < rows {
            for column in 0..cols {
                let blocks = Self::dv_superblock(row, column, g);
                let mut k = 0usize;
                while k < blocks.len() {
                    let run = 1 + (rng.unit() * 6.0) as usize;
                    if rng.unit() < chance {
                        for j in k..swift_min(blocks.len(), k + run) {
                            lost[blocks[j]] = true;
                        }
                        any = true;
                    }
                    k += run;
                }
            }
            row += 2;
        }
        if any { Some(lost) } else { None }
    }

    // MARK: - concealment (what the decoder puts where data was lost)

    /// Fill the lost macroblocks of `target` (modes other than the last
    /// picture, which the caller has already put there). A stretch from a
    /// lost block above carries on down; at the top edge the patch stays.
    pub fn conceal(target: &mut CodecPicture, lost: &[bool], mode: Concealment, g: &CodecGeometry) {
        if mode == Concealment::LastPicture {
            return;
        }
        for (i, plane) in target.planes_mut().into_iter().enumerate() {
            let fx = if i == 0 { 1 } else { g.sx() };
            let fy = if i == 0 { 1 } else { g.sy() };
            let bw = g.mb() / fx;
            let bh = g.mb() / fy;
            let w = plane.width;
            let fill: f32 = if mode == Concealment::Gray { 128.0 } else { 0.0 };
            for my in 0..g.mb_rows() {
                for mx in 0..g.mb_cols() {
                    if !lost[my * g.mb_cols() + mx] {
                        continue;
                    }
                    let x0 = mx * bw;
                    let y0 = my * bh;
                    let x1 = swift_min(w, x0 + bw);
                    let y1 = swift_min(plane.height, y0 + bh);
                    if !(x0 < x1 && y0 < y1) {
                        continue;
                    }
                    if mode == Concealment::Stretched {
                        if !(y0 > 0) {
                            continue;
                        }
                        for y in y0..y1 {
                            plane.data.copy_within((y0 - 1) * w + x0..(y0 - 1) * w + x1, y * w + x0);
                        }
                    } else {
                        for y in y0..y1 {
                            plane.data[y * w + x0..y * w + x1].fill(fill);
                        }
                    }
                }
            }
        }
    }

    // MARK: - bit errors (data that arrives damaged)

    /// The damage frame `index` takes.
    pub fn bit_errors(amount: f64, index: i64, g: &CodecGeometry, draw: i64) -> Vec<BitError> {
        if !(amount > 0.0) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut rng = SplitMix::new(Self::seed((index as u64).wrapping_mul(0x8CB9_2BA7) ^ 0xB17E_44, draw));
        let chance = 0.035 * swift_min(1.0, amount).powf(1.3);
        for my in 0..g.mb_rows() {
            for mx in 0..g.mb_cols() {
                if !(rng.unit() < chance) {
                    continue;
                }
                let kind = rng.unit();
                if kind < 0.45 {
                    // A short burst of wrong coefficients.
                    let plane = [0usize, 0, 0, 0, 0, 0, 1, 2][(rng.unit() * 8.0) as usize];
                    // The macroblock's first tile in that plane (luma has two
                    // rows of them).
                    let fx = if plane == 0 { 1 } else { g.sx() };
                    let fy = if plane == 0 { 1 } else { g.sy() };
                    let tile_x = mx * g.mb() / fx / g.block;
                    let tile_y = my * g.mb() / fy / g.block + if plane == 0 { (rng.unit() * 2.0) as usize } else { 0 };
                    let first = rng.unit();
                    let second = rng.unit();
                    let count = 1 + (first * second * 5.0) as usize;
                    for n in 0..count {
                        let a = rng.unit();
                        let b = rng.unit();
                        let u = (a * a * g.block as f64) as usize;
                        let v = (b * b * g.block as f64) as usize;
                        let magnitude = (300.0 + 700.0 * rng.unit()) as f32;
                        let size = magnitude * if rng.unit() < 0.5 { -1.0 } else { 1.0 };
                        out.push(BitError::Coefficient {
                            plane,
                            tile_x: tile_x + n,
                            tile_y,
                            u,
                            v: if u == 0 && v == 0 { 1 } else { v },
                            amount: size,
                        });
                    }
                } else if kind < 0.8 {
                    let plane = [0usize, 0, 1, 2][(rng.unit() * 4.0) as usize];
                    let magnitude = (15.0 + 75.0 * rng.unit()) as f32;
                    let size = magnitude * if rng.unit() < 0.5 { -1.0 } else { 1.0 };
                    let to_end = rng.unit() < 0.05;
                    out.push(BitError::Average { plane, mb_x: mx, mb_y: my, amount: size, to_end });
                } else {
                    out.push(BitError::Displaced { mb_x: mx, mb_y: my, by: 1 + (rng.unit() * 3.0) as usize });
                }
            }
        }
        out
    }

    /// Apply `errors` to a decoded picture, in place.
    pub fn damage(p: &mut CodecPicture, errors: &[BitError], g: &CodecGeometry) {
        let n = g.block;
        let basis = Self::basis_n(n);
        // (A wrong coefficient is as visible whatever the block: a bigger
        // transform spreads the same value over more pixels.)
        let gain = n as f32 / 8.0;
        for error in errors {
            match *error {
                BitError::Coefficient { plane: pl, tile_x: tx, tile_y: ty, u, v, amount } => {
                    let plane = &mut *p.planes_mut()[pl];
                    if !(tx * n + n <= plane.width && ty * n + n <= plane.height) {
                        continue;
                    }
                    for y in 0..n {
                        let cv = basis[v * n + y] * amount * gain;
                        let start = (ty * n + y) * plane.width + tx * n;
                        let row = &mut plane.data[start..start + n];
                        for x in 0..n {
                            row[x] = clampf((row[x] + cv * basis[u * n + x]).round(), 0.0, 255.0);
                        }
                    }
                }
                BitError::Average { plane: pl, mb_x: mx, mb_y: my, amount, to_end } => {
                    let plane = &mut *p.planes_mut()[pl];
                    let fx = if pl == 0 { 1 } else { g.sx() };
                    let fy = if pl == 0 { 1 } else { g.sy() };
                    let bw = g.mb() / fx;
                    let bh = g.mb() / fy;
                    let last = if to_end { g.mb_rows() } else { my + 1 };
                    for r in my..last {
                        let x0 = if r == my { mx * bw } else { 0 };
                        for y in (r * bh)..swift_min(plane.height, (r + 1) * bh) {
                            let row = &mut plane.data[y * plane.width..(y + 1) * plane.width];
                            for x in x0..row.len() {
                                row[x] = clampf(row[x] + amount, 0.0, 255.0);
                            }
                        }
                    }
                }
                BitError::Displaced { mb_x: mx, mb_y: my, by } => {
                    for (pl, plane) in p.planes_mut().into_iter().enumerate() {
                        let fx = if pl == 0 { 1 } else { g.sx() };
                        let fy = if pl == 0 { 1 } else { g.sy() };
                        let bw = g.mb() / fx;
                        let bh = g.mb() / fy;
                        let from = mx * bw;
                        let shift = by * bw;
                        if !(from + shift < plane.width) {
                            continue;
                        }
                        let width = plane.width;
                        for y in (my * bh)..swift_min(plane.height, (my + 1) * bh) {
                            let row = &mut plane.data[y * width..(y + 1) * width];
                            // Right to left, so each pixel is read before
                            // it's written over.
                            let mut x = width - 1;
                            while x >= from + shift {
                                row[x] = row[x - shift];
                                x -= 1;
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - added motion (vectors that never happened)

    /// The Added motion control's field for capture `index`: one vector a
    /// macroblock, in half pixels. A speed below half a pixel a frame moves on
    /// some frames and not others, so that on average it's right. `speed` is
    /// the fraction of 1/40 of the picture's width its edge moves per frame.
    /// Vectors point where the prediction reads from, so the picture moves
    /// the other way.
    pub fn added_motion(kind: i64, speed: f64, index: i64, g: &CodecGeometry) -> Option<Vec<MotionVector>> {
        if !(kind != 0 && speed != 0.0 && index > 0) {
            return None;
        }
        let top = 2.0 * speed * g.width as f64 / 40.0;
        let cx = g.width as f64 / 2.0;
        let cy = g.height as f64 / 2.0;
        let reach = swift_max(cx, cy);
        let mut out = vec![MotionVector::default(); g.mb_count()];
        let mut any = false;
        // This frame's whole share of a speed of `v` half pixels a frame.
        let step = |v: f64| -> i32 { ((index as f64 * v).round() - ((index - 1) as f64 * v).round()) as i32 };
        for my in 0..g.mb_rows() {
            for mx in 0..g.mb_cols() {
                let x = ((mx * g.mb() + g.mb() / 2) as f64 - cx) / reach;
                let y = ((my * g.mb() + g.mb() / 2) as f64 - cy) / reach;
                let v: (f64, f64) = match kind {
                    1 => (top, 0.0),
                    2 => (0.0, top),
                    3 => (top * x, top * y),
                    _ => (-top * y, top * x),
                };
                let mv = MotionVector { dx: -step(v.0), dy: -step(v.1) };
                if mv.dx != 0 || mv.dy != 0 {
                    any = true;
                }
                out[my * g.mb_cols() + mx] = mv;
            }
        }
        if any { Some(out) } else { None }
    }

    /// Whether the keyframe numbered `key_index` is thrown away.
    pub fn drops_key(key_index: i64, amount: f64, draw: i64) -> bool {
        if !(amount > 0.0 && key_index > 0) {
            return false;
        }
        let mut rng = SplitMix::new(Self::seed((key_index as u64).wrapping_mul(0xD1B5_4A32_D192_ED03) ^ 0xDA7A, draw));
        rng.unit() < amount
    }

    // MARK: - complexity (the fixed-bitrate squeeze)

    /// How much a fixed bitrate coarsens this frame's quantizer: in
    /// proportion to how much there is to code, against a typical frame.
    pub fn squeeze(complexity: f32, typical: f32, strictness: f64) -> f32 {
        if !(strictness > 0.0) {
            return 1.0;
        }
        let ratio = swift_max(0.05, complexity / typical);
        swift_min(6.0, swift_max(0.5, ratio.powf(strictness as f32)))
    }

    /// Mean absolute gradient of the luma — how much detail a keyframe holds.
    pub fn detail(p: &CodecPicture, g: &CodecGeometry) -> f32 {
        let w = p.y.width;
        let data = &p.y.data;
        let rows: Vec<f32> = (0..g.height)
            .into_par_iter()
            .map(|y| {
                let mut s = 0f32;
                let row = &data[y * w..];
                let below = &data[swift_min(g.height - 1, y + 1) * w..];
                for x in 0..(g.width - 1) {
                    s += (row[x + 1] - row[x]).abs() + (below[x] - row[x]).abs();
                }
                s
            })
            .collect();
        let mut total = 0f32;
        for r in rows {
            total += r;
        }
        total / (g.width * g.height) as f32
    }

    // MARK: - a real bitrate (the Bitrate limit)

    /// The coarsest the Bitrate limit may push the quantizer (Quality 46%):
    /// about as far as real encoders' quantizers went. Blocks flatten to
    /// their averages, but the averages stay near the right color — past
    /// this, differences round to such large steps that the picture turns to
    /// posterized garbage no starved encoder ever sent. A frame that doesn't
    /// fit even so is skipped, or takes what it takes.
    pub const COARSEST_SCALE: f32 = 8.0;

    /// The transform of `source` (less 128, a keyframe) or of its difference
    /// from `prediction`: every tile's coefficients, in place of its pixels.
    /// Made once, so trying a quantizer costs only a count.
    pub fn coefficients(source: &CodecPicture, prediction: Option<&CodecPicture>, g: &CodecGeometry) -> CodecPicture {
        let mut out = CodecPicture::new(g);
        let n = g.block;
        let c = Self::basis_n(n);
        for (i, (src, dst)) in source.planes().into_iter().zip(out.planes_mut()).enumerate() {
            let pred = prediction.map(|p| p.planes()[i]);
            let w = src.width;
            dst.data.par_chunks_mut(n * w).enumerate().for_each(|(ty, row)| {
                let mut block = [0f32; 256];
                let mut coef = [0f32; 256];
                let mut tmp = [0f32; 256];
                for tx in 0..(w / n) {
                    let origin = ty * n * w + tx * n;
                    for y in 0..n {
                        for x in 0..n {
                            let k = origin + y * w + x;
                            block[y * n + x] = src.data[k] - pred.map_or(128.0, |p| p.data[k]);
                        }
                    }
                    Self::forward_dct(&block, n, &mut coef, &mut tmp, &c, n);
                    for y in 0..n {
                        row[y * w + tx * n..y * w + tx * n + n].copy_from_slice(&coef[y * n..y * n + n]);
                    }
                }
            });
        }
        out
    }

    /// Bits one quantized value costs in a run-length code: a few for where
    /// it is and its sign, and two more each time it doubles.
    #[inline(always)]
    pub fn level_bits(level: f32) -> i64 {
        let a = level.abs() as i64;
        if a == 0 { 0 } else { 2 + 2 * (64 - a.leading_zeros() as i64) }
    }

    /// An estimate of the bits a frame takes at `steps`, from its
    /// `coefficients`: each value that survives the quantizer by its size, a
    /// keyframe's block averages as their change from the block before, and
    /// a little for every block sent. The same rounding as `code_intra` and
    /// `code_residual`, so it counts exactly what they will keep. `whole`
    /// marks a predicted frame's macroblocks that are coded as a keyframe's
    /// are.
    pub fn bits(coefficients: &CodecPicture, steps: &Steps, intra: bool, whole: Option<(&[bool], &CodecGeometry)>) -> i64 {
        let n = steps.block;
        let nn = n * n;
        let mut total = 0i64;
        for (i, plane) in coefficients.planes().into_iter().enumerate() {
            let t = if i == 0 { &steps.luma } else { &steps.chroma };
            let w = plane.width;
            let rows = plane.height / n;
            let data = &plane.data;
            let row_bits: Vec<i64> = (0..rows)
                .into_par_iter()
                .map(|ty| {
                    let mut sum = 0i64;
                    let mut last_average = 0f32;
                    for tx in 0..(w / n) {
                        let origin = ty * n * w + tx * n;
                        let mut block = 0i64;
                        let alone = intra || whole.is_some_and(|(modes, g)| modes[Self::macroblock_of_tile(tx, ty, i, g)]);
                        // (The chain of averages starts over after a block
                        // that has none.)
                        if !alone {
                            last_average = 0.0;
                        }
                        for k in 0..nn {
                            let c = data[origin + (k / n) * w + k % n];
                            if alone {
                                let level = (c / t[k]).round();
                                if k == 0 {
                                    block += 2 + Self::level_bits(level - last_average);
                                    last_average = level;
                                } else {
                                    block += Self::level_bits(level);
                                }
                            } else {
                                block += Self::level_bits(Self::difference_level(c, steps.inter));
                            }
                        }
                        // The end-of-block mark; a difference block with
                        // nothing in it is one bit in its macroblock.
                        sum += if block > 0 { block + 2 } else { 0 };
                    }
                    sum
                })
                .collect();
            for r in row_bits {
                total += r;
            }
        }
        total
    }

    /// Bits for a predicted frame's vectors (each as its change from the one
    /// to its left) and its one-bit-a-macroblock map of what was sent.
    pub fn vector_bits(vectors: &[MotionVector], g: &CodecGeometry) -> i64 {
        let mut total = g.mb_count() as i64;
        for my in 0..g.mb_rows() {
            let mut left = MotionVector::default();
            for mx in 0..g.mb_cols() {
                let v = vectors[my * g.mb_cols() + mx];
                total += Self::vector_part_bits((v.dx - left.dx) as i64) + Self::vector_part_bits((v.dy - left.dy) as i64);
                left = v;
            }
        }
        total
    }

    /// The finest quantizer, from `start` down to `COARSEST_SCALE`, at which
    /// the frame fits `budget` bits, and what it then costs.
    pub fn fit(coefficients: &CodecPicture, start: Steps, intra: bool, whole: Option<(&[bool], &CodecGeometry)>, budget: f64) -> (Steps, i64) {
        let first = Self::bits(coefficients, &start, intra, whole);
        if !(first as f64 > budget && start.scale < Self::COARSEST_SCALE) {
            return (start, first);
        }
        let coarsest = start.at(Self::COARSEST_SCALE);
        let most = Self::bits(coefficients, &coarsest, intra, whole);
        if !(most as f64 <= budget) {
            return (coarsest, most);
        }
        let mut lo = start.scale.ln();
        let mut hi = Self::COARSEST_SCALE.ln();
        let mut best = (coarsest, most);
        for _ in 0..8 {
            let mid = (lo + hi) / 2.0;
            let steps = start.at(mid.exp());
            let cost = Self::bits(coefficients, &steps, intra, whole);
            if cost as f64 <= budget {
                hi = mid;
                best = (steps, cost);
            } else {
                lo = mid;
            }
        }
        best
    }

    // MARK: - repeated motion (the decoder stuck on one frame)

    /// What the decoder is given for a predicted frame: `fresh`, the one the
    /// encoder sent (None when it sent none), or with Repeat motion the frame
    /// it is stuck on, once more. A datamosher does this by copying one frame
    /// of the file many times over: each copy moves the picture by the same
    /// vectors and adds the same differences again, so what was moving
    /// streaks onward and its corrections burn in (`burn`). The encoder never
    /// knows, so when the repeats end the clip's motion carries on from the
    /// smeared picture.
    ///
    /// The first repeat starts with the first frame after a keyframe or a cut
    /// (Pattern 1; other patterns wait up to one repeat's length, for other
    /// moments), and only on a frame in which something moves: a still moment
    /// repeated would just be a freeze.
    fn arriving(state: &mut CodecState, fresh: Option<Arc<CodedFrame>>, s: &FrameSettings) -> Option<Arc<CodedFrame>> {
        state.since_restart += 1;
        if s.repeats <= 0 {
            state.repeated = None;
            return fresh;
        }
        if let Some((frame, times)) = &mut state.repeated {
            if *times < s.repeats {
                *times += 1;
                return Some(frame.clone());
            }
        }
        state.repeated = None;
        if let Some(fresh) = &fresh {
            if fresh.moves && state.since_restart > Self::repeat_delay(state.restarted_at, s) {
                state.repeated = Some((fresh.clone(), 0));
            }
        }
        fresh
    }

    pub fn repeat_delay(restart: i64, s: &FrameSettings) -> i64 {
        if s.pattern <= 1 {
            return 0;
        }
        let mut rng = SplitMix::new(Self::seed((restart as u64).wrapping_mul(0x9E37_79B9) ^ 0xB100, s.pattern));
        (rng.unit() * (s.repeats + 1) as f64) as i64
    }

    /// How strongly the `times`th repeat adds the frame's differences again.
    /// A real copied frame adds them in full every time (Burn 100%), and a
    /// correction of three levels made thirty times is ninety: colors run off
    /// to white, black or neon, and one small correction over a whole sky
    /// turns the sky navy. Below that each repeat adds less than the one
    /// before (a half comes to about ten times the correction in all, however
    /// long it goes on), down to none: only the motion.
    pub fn burn(amount: f64, times: i64) -> f32 {
        if !(times > 0 && amount < 1.0) {
            return 1.0;
        }
        swift_max(0.0, amount).powf(0.15 * times as f64) as f32
    }

    /// The share of the picture that has to move for a frame to be repeated.
    pub const MOVING_SHARE: f64 = 0.02;
    pub fn moves(motion: &Motion) -> bool {
        let n = motion.vectors.iter().zip(&motion.whole).filter(|(v, whole)| **whole || v.dx != 0 || v.dy != 0).count();
        n as f64 >= swift_max(1.0, Self::MOVING_SHARE * motion.vectors.len() as f64)
    }

    /// The decoder's side of a predicted frame, when it can't just take the
    /// encoder's picture: `frame` applied to whatever picture it holds.
    #[allow(clippy::too_many_arguments)]
    fn decode(state: &mut CodecState, frame: &CodedFrame, reference: &Arc<CodecPicture>, lost: Option<&[bool]>, errors: &[BitError],
              added: Option<&[MotionVector]>, index: i64, s: &FrameSettings) {
        let g = state.geometry;
        // The decoder moves its own picture: the encoder's vectors, except
        // where they were lost — there it guesses from the block above, and
        // gets no difference at all. Blocks sent whole don't need its
        // picture: they land as they are.
        let mut vectors = frame.vectors.clone();
        let mut whole = frame.whole.clone();
        if let Some(lost) = lost {
            let cols = g.mb_cols();
            for i in 0..g.mb_count() {
                if lost[i] {
                    vectors[i] = if i >= cols && !lost[i - cols] { vectors[i - cols] } else { MotionVector::default() };
                    whole[i] = false;
                }
            }
        }
        // Motion that never happened, on top of the real one: the differences
        // were made for the real one, so nothing puts the picture back.
        if let Some(added) = added {
            for (v, a) in vectors.iter_mut().zip(added) {
                v.dx += a.dx;
                v.dy += a.dy;
            }
        }
        let held = state.decoder.clone().unwrap_or_else(|| reference.clone());
        let mut prediction = CodecPicture::new(&g);
        Self::compensate(&held, &vectors, &whole, index, &g, &mut prediction);
        let mut recon = CodecPicture::new(&g);
        let fade = Self::burn(s.burn, state.repeated.as_ref().map_or(0, |r| r.1));
        Self::reconstruct(&prediction, &frame.residual, lost, if fade < 1.0 { Some((fade, &whole)) } else { None }, &g, &mut recon);
        Self::damage(&mut recon, errors, &g);
        if let Some(lost) = lost {
            Self::conceal(&mut recon, lost, s.concealment, &g);
        }
        state.decoder = Some(Arc::new(recon));
        state.diverged = true;
    }

    /// A frame the encoder sent nothing for: the decoder shows what it has,
    /// or carries on with the frame it is stuck on. Returns the quantizer
    /// step of what it shows.
    fn decode_nothing(state: &mut CodecState, held: Arc<CodecPicture>, index: i64, s: &FrameSettings) -> (Arc<CodecPicture>, f32) {
        let Some(frame) = Self::arriving(state, None, s) else { return (held, state.shown_step) };
        let added = Self::added_motion(s.motion, s.motion_speed, index, &state.geometry);
        Self::decode(state, &frame, &held, None, &[], added.as_deref(), index, s);
        state.shown_step = frame.step;
        (state.decoder.clone().unwrap(), frame.step)
    }

    /// A keyframe or a cut: Repeat motion starts over.
    fn restart_repeats(state: &mut CodecState, index: i64) {
        state.repeated = None;
        state.restarted_at = index;
        state.since_restart = 0;
    }

    /// How much of a frame has to be sent whole before the encoder calls it a
    /// cut and sends a keyframe.
    pub const CUT_SHARE: f32 = 0.6;

    /// Whether the keyframe the encoder puts at a cut, capture `index`, is
    /// thrown away.
    pub fn drops_cut(index: i64, amount: f64, draw: i64) -> bool {
        if !(amount > 0.0) {
            return false;
        }
        let mut rng = SplitMix::new(Self::seed((index as u64).wrapping_mul(0xD1B5_4A32_D192_ED03) ^ 0xC07, draw));
        rng.unit() < amount
    }

    // MARK: - one frame

    /// Code `source` as `kind`, advancing `state`. Returns the picture the
    /// decoder shows (its reference) and the quantizer step for the
    /// deblocking filter.
    pub fn step(state: &mut CodecState, source: &CodecPicture, kind: CodecFrameKind, index: i64, s: &FrameSettings) -> (Arc<CodecPicture>, f32) {
        let g = state.geometry;
        let lost = Self::lost_blocks(s.data_loss, index, &g, s.loss_pattern, s.pattern);

        match kind {
            CodecFrameKind::IntraOnly | CodecFrameKind::Key | CodecFrameKind::DroppedKey => {
                let squeeze = Self::squeeze(Self::detail(source, &g), 14.0, s.fixed_bitrate);
                let mut steps = Steps::with_block(s.quality, squeeze, g.block, kind != CodecFrameKind::IntraOnly);
                if s.bits_per_pixel > 0.0 {
                    // A frame coded alone gets its own share and no more
                    // (DV: the same bits for every frame). A keyframe opens
                    // a fresh buffer and may fill it — what it takes beyond
                    // its share the frames after it have to give back.
                    let share = s.bits_per_pixel * (g.width * g.height) as f64;
                    let buffer = if kind == CodecFrameKind::IntraOnly { 0.0 } else { s.buffer_frames * share };
                    let (fitted, bits) = Self::fit(&Self::coefficients(source, None, &g), steps, true, None, share + buffer);
                    steps = fitted;
                    state.buffer_fill = swift_min(buffer, swift_max(0.0, bits as f64 - share));
                } else {
                    state.buffer_fill = 0.0;
                }
                // What a lost block is patched from: the previous frame as
                // coded (a stream's packets: the damage lasts one frame), or
                // on tape the picture the decoder last showed, which holds
                // until new data arrives — a clogged head's bands freeze.
                let previous = if s.loss_pattern == LossPattern::Packets {
                    state.encoder.clone()
                } else {
                    state.decoder.clone().or_else(|| state.encoder.clone())
                };
                let mut recon = CodecPicture::new(&g);
                Self::code_intra(source, &mut recon, &steps);
                let recon = Arc::new(recon);
                state.encoder = Some(recon.clone());
                state.vectors = vec![MotionVector::default(); g.mb_count()];
                match kind {
                    CodecFrameKind::IntraOnly => {
                        // Each frame stands alone; a lost block is patched
                        // from the previous frame (DV's error concealment)
                        // and the damage is gone by the next one.
                        let errors = Self::bit_errors(s.bit_errors, index, &g, s.pattern);
                        let patched = lost.is_some() && (previous.is_some() || s.concealment != Concealment::LastPicture);
                        if patched || !errors.is_empty() {
                            let mut shown = (*recon).clone();
                            Self::damage(&mut shown, &errors, &g);
                            if let (true, Some(lost)) = (patched, &lost) {
                                if let (Concealment::LastPicture, Some(previous)) = (s.concealment, &previous) {
                                    Self::copy_blocks(previous, &mut shown, lost, &g);
                                } else {
                                    // (Stretched leaves the top row's gaps to
                                    // the patch.)
                                    if let (Concealment::Stretched, Some(previous)) = (s.concealment, &previous) {
                                        let mut top = vec![false; g.mb_count()];
                                        for mx in 0..g.mb_cols() {
                                            top[mx] = lost[mx];
                                        }
                                        Self::copy_blocks(previous, &mut shown, &top, &g);
                                    }
                                    Self::conceal(&mut shown, lost, s.concealment, &g);
                                }
                            }
                            state.decoder = Some(Arc::new(shown));
                            state.diverged = true;
                        } else {
                            state.decoder = Some(recon.clone());
                            state.diverged = false;
                        }
                    }
                    CodecFrameKind::Key => {
                        // Keyframes arrive whole (streams protect them).
                        state.decoder = Some(recon.clone());
                        state.diverged = false;
                        Self::restart_repeats(state, index);
                    }
                    _ => {
                        // Never arrives: the decoder holds its old picture (or
                        // goes on with the frame it is stuck on).
                        state.diverged = true;
                        if let Some(held) = state.decoder.clone() {
                            state.shown_step = steps.inter;
                            return Self::decode_nothing(state, held, index, s);
                        }
                        state.decoder = Some(Arc::new((*recon).clone()));
                    }
                }
                state.shown_step = steps.inter;
                (state.decoder.clone().unwrap(), steps.inter)
            }

            CodecFrameKind::Predicted => {
                let Some(enc_ref) = state.encoder.clone() else {
                    return Self::step(state, source, CodecFrameKind::Key, index, s);
                };
                let motion = Self::search_motion(source, &enc_ref, &state.vectors, &g, Steps::with_block(s.quality, 1.0, g.block, false).inter);
                if motion.whole_share > Self::CUT_SHARE {
                    return Self::step_cut(state, source, index, s, lost.as_deref());
                }
                let squeeze = Self::squeeze(motion.error, 3.0, s.fixed_bitrate);
                let mut steps = Steps::with_block(s.quality, squeeze, g.block, true);
                let mut prediction = CodecPicture::new(&g);
                Self::compensate(&enc_ref, &motion.vectors, &motion.whole, index, &g, &mut prediction);
                if s.bits_per_pixel > 0.0 {
                    // Its share, plus whatever room the buffer has left. With
                    // the buffer full, a busy frame has to fit one frame's
                    // share: it lands as coarse blocks, and the frames after
                    // it sharpen them.
                    let share = s.bits_per_pixel * (g.width * g.height) as f64;
                    let buffer = s.buffer_frames * share;
                    let sent = Self::vector_bits(&motion.vectors, &g) as f64;
                    let room = share + swift_max(0.0, buffer - state.buffer_fill);
                    let (fitted, bits) = Self::fit(&Self::coefficients(source, Some(&prediction), &g), steps, false, Some((&motion.whole, &g)), room - sent);
                    if bits as f64 + sent > room && state.buffer_fill > 0.0 {
                        if let Some(held) = state.decoder.clone() {
                            // Too much even at the coarsest: the encoder
                            // sends nothing and waits for the buffer to
                            // drain. The picture freezes — the stutter of a
                            // starved stream.
                            state.buffer_fill = swift_max(0.0, state.buffer_fill - share);
                            return Self::decode_nothing(state, held, index, s);
                        }
                    }
                    steps = fitted;
                    state.buffer_fill = swift_min(buffer, swift_max(0.0, state.buffer_fill + bits as f64 + sent - share));
                } else {
                    state.buffer_fill = 0.0;
                }
                let mut residual = CodecPicture::new(&g);
                Self::code_residual(source, &prediction, &steps, &motion.whole, &g, &mut residual);
                let mut enc_recon = CodecPicture::new(&g);
                Self::reconstruct(&prediction, &residual, None, None, &g, &mut enc_recon);
                let enc_recon = Arc::new(enc_recon);

                let errors = Self::bit_errors(s.bit_errors, index, &g, s.pattern);
                let added = Self::added_motion(s.motion, s.motion_speed, index, &g);
                let moves = s.repeats > 0 && Self::moves(&motion);
                state.vectors.clone_from(&motion.vectors);
                let sent = Arc::new(CodedFrame { vectors: motion.vectors, whole: motion.whole, residual, step: steps.inter, moves });
                let frame = Self::arriving(state, Some(sent.clone()), s).unwrap_or(sent);
                let stuck = state.repeated.as_ref().is_some_and(|r| r.1 > 0);
                if !state.diverged && lost.is_none() && errors.is_empty() && added.is_none() && !stuck {
                    state.decoder = Some(enc_recon.clone());
                } else {
                    Self::decode(state, &frame, &enc_ref, lost.as_deref(), &errors, added.as_deref(), index, s);
                }
                state.encoder = Some(enc_recon);
                state.shown_step = frame.step;
                (state.decoder.clone().unwrap(), frame.step)
            }
        }
    }

    /// A frame the last picture can't predict: a cut. The encoder sends a
    /// keyframe there and then, as real ones do. It is a frame of the stream
    /// like any other — unlike the timed keyframes it comes out of the same
    /// buffer, it can lose data on the way, and Datamosh can throw it away,
    /// which is a datamosh as people make them: the old scene stays up and
    /// the new one's motion drags it around.
    fn step_cut(state: &mut CodecState, source: &CodecPicture, index: i64, s: &FrameSettings, lost: Option<&[bool]>) -> (Arc<CodecPicture>, f32) {
        let g = state.geometry;
        let squeeze = Self::squeeze(Self::detail(source, &g), 14.0, s.fixed_bitrate);
        let mut steps = Steps::with_block(s.quality, squeeze, g.block, true);
        if s.bits_per_pixel > 0.0 {
            let share = s.bits_per_pixel * (g.width * g.height) as f64;
            let buffer = s.buffer_frames * share;
            let room = share + swift_max(0.0, buffer - state.buffer_fill);
            let (fitted, bits) = Self::fit(&Self::coefficients(source, None, &g), steps, true, None, room);
            if bits as f64 > room && state.buffer_fill > 0.0 {
                if let Some(held) = state.decoder.clone() {
                    // No room even at the coarsest: wait, as for any frame.
                    state.buffer_fill = swift_max(0.0, state.buffer_fill - share);
                    return Self::decode_nothing(state, held, index, s);
                }
            }
            steps = fitted;
            state.buffer_fill = swift_min(buffer, swift_max(0.0, state.buffer_fill + bits as f64 - share));
        } else {
            state.buffer_fill = 0.0;
        }
        let before = state.decoder.clone();
        let mut recon = CodecPicture::new(&g);
        Self::code_intra(source, &mut recon, &steps);
        let recon = Arc::new(recon);
        state.encoder = Some(recon.clone());
        state.vectors = vec![MotionVector::default(); g.mb_count()];
        state.shown_step = steps.inter;
        Self::restart_repeats(state, index);
        if let Some(before) = &before {
            if Self::drops_cut(index, s.datamosh, s.pattern) {
                state.diverged = true;
                return (before.clone(), steps.inter);
            }
        }
        let errors = Self::bit_errors(s.bit_errors, index, &g, s.pattern);
        if lost.is_none() && errors.is_empty() {
            state.decoder = Some(recon.clone());
            state.diverged = false;
            return (recon, steps.inter);
        }
        let mut shown = (*recon).clone();
        Self::damage(&mut shown, &errors, &g);
        if let Some(lost) = lost {
            if let Some(before) = &before {
                Self::copy_blocks(before, &mut shown, lost, &g);
            }
            Self::conceal(&mut shown, lost, s.concealment, &g);
        }
        let shown = Arc::new(shown);
        state.decoder = Some(shown.clone());
        state.diverged = true;
        (shown, steps.inter)
    }

    /// Copy whole macroblocks of `source` over `target` where `mask` is set.
    pub fn copy_blocks(source: &CodecPicture, target: &mut CodecPicture, mask: &[bool], g: &CodecGeometry) {
        for (i, (src, dst)) in source.planes().into_iter().zip(target.planes_mut()).enumerate() {
            let fx = if i == 0 { 1 } else { g.sx() };
            let fy = if i == 0 { 1 } else { g.sy() };
            let w = dst.width;
            let cols = g.mb_cols();
            for y in 0..dst.height {
                let my = swift_min(g.mb_rows() - 1, y * fy / g.mb());
                for x in 0..w {
                    if mask[my * cols + swift_min(cols - 1, x * fx / g.mb())] {
                        dst.data[y * w + x] = src.data[y * w + x];
                    }
                }
            }
        }
    }

    // MARK: - deblocking (the decoder's display filter)

    /// Smooth steps across block edges that are small enough to be
    /// quantization rather than picture edges, as H.264's loop filter does.
    pub fn deblock(p: &mut CodecPicture, strength: f64, step: f32, n: usize) {
        if !(strength > 0.0) {
            return;
        }
        let w8 = strength as f32;
        let threshold = strength as f32 * (4.0 + 0.9 * step);
        for plane in p.planes_mut() {
            let w = plane.width;
            let h = plane.height;
            let d = &mut plane.data;
            let filter = |d: &mut [f32], a: usize, b: usize, c: usize, e: usize| {
                // a, b | c, d across the edge.
                let p1 = d[a];
                let p0 = d[b];
                let q0 = d[c];
                let q1 = d[e];
                let delta = q0 - p0;
                if !(delta.abs() < threshold && (p1 - p0).abs() < threshold / 2.0 && (q1 - q0).abs() < threshold / 2.0) {
                    return;
                }
                d[b] = p0 + delta * 0.375 * w8;
                d[c] = q0 - delta * 0.375 * w8;
                d[a] = p1 + delta * 0.125 * w8;
                d[e] = q1 - delta * 0.125 * w8;
            };
            for y in 0..h {
                let mut x = n;
                while x < w {
                    let k = y * w + x;
                    filter(d, k - 2, k - 1, k, k + 1);
                    x += n;
                }
            }
            let mut y = n;
            while y < h {
                for x in 0..w {
                    let k = y * w + x;
                    filter(d, k - 2 * w, k - w, k, k + w);
                }
                y += n;
            }
        }
    }
}

/// SplitMix64: a small, fast, seedable generator for deterministic noise and
/// error patterns.
#[derive(Clone, Copy, Debug)]
pub struct SplitMix {
    state: u64,
}

impl SplitMix {
    pub fn new(seed: u64) -> Self {
        SplitMix { state: seed }
    }

    #[inline(always)]
    pub fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    #[inline(always)]
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}
