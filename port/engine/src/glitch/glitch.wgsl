// The Glitch stage's GPU passes: a WGSL port of the Mac's GlitchStage Metal
// kernels, same arithmetic.
//  1. glitch_gate (a thread per row): sample burst and black level.
//  2. glitch_chroma (one thread): track color reference and DC clamp.
//  3. glitch_compose (a thread per pixel): the signal each screen pixel was
//     scanned from, plus ghost, hum, snow, decoded against the row's color
//     reference. With the VCR playing, the picture is its output (vcr.wgsl).
// A healthy set in lock reproduces its input exactly.

struct GlitchU {
    width: u32, activeLines: u32, vbiLines: u32, totalLines: u32,
    preEqEnd: u32, vsyncEnd: u32, postEqEnd: u32, ccEnabled: u32,
    ccBits: u32, fieldIndex: u32, seed: u32, tvInput: u32,
    fieldNumber: u32, pad0: u32, pad1: u32, colorOnInit: u32,
    usPerPixel: f32, lineUS: f32, ghostLevel: f32, ghostDelay: f32,
    ghostCos: f32, ghostSin: f32, brightness: f32, pictureGain: f32,
    burstAmp: f32, chromaAlpha: f32, accGamma: f32, killerKappa: f32,
    phaseInit: f32, gainInit: f32, killerInit: f32, gateNoise: f32,
    sampleUS: f32, sigNoise: f32, sigColor: f32, sigBurst: f32,
    sigBefore: f32, envelopeInit: f32, clampAlpha: f32, colorAlpha: f32,
};
struct Row {
    u0: f32, fieldLine: i32, lenPrev: f32, lenCur: f32, lenNext: f32,
    noiseIRE: f32, humIRE: f32, burstScale: f32,
    porchNoiseIRE: f32, gateShift: f32, pad1: f32, pad2: f32,
};

const SYNC_END: f32 = 4.7;
const SYNC_HALF: f32 = 0.140 / (2 * 0.6084);
const BLANK_EDGE: f32 = 0.140 / 0.6084;
const BURST_S: f32 = 5.3;
const BURST_E: f32 = 7.8;
const BURST_HALF: f32 = 0.300 / (2 * 0.6084);
const GATE_S: f32 = 4.55;
const GATE_E: f32 = 8.55;
const ACT_S: f32 = 9.4;
const ACT_L: f32 = 52.656;
const EQ_PULSE: f32 = 2.3;
const BROAD: f32 = 27.1;
const BURST_DIR: vec2<f32> = vec2<f32>(0.5446390350, -0.8386705679);

@group(0) @binding(0) var<uniform> U: GlitchU;
@group(0) @binding(1) var<storage, read> rows: array<Row>;
@group(0) @binding(2) var<storage, read_write> gate: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> color: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read> sigTaps: array<f32>;
@group(0) @binding(5) var src: texture_2d<f32>;
@group(0) @binding(6) var dst: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(8) var<storage, read> snowTaps: array<vec2<f32>>;

// ---- color space (NTSC Y'IQ on the gamma-encoded picture) ----
fn rgb2yiq(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(0.299 * c.r + 0.587 * c.g + 0.114 * c.b,
                     0.596 * c.r - 0.274 * c.g - 0.322 * c.b,
                     0.211 * c.r - 0.523 * c.g + 0.312 * c.b);
}
fn yiq2rgb(y: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(y.x + 0.9561706854 * y.y + 0.6214325663 * y.z,
                     y.x - 0.2726886023 * y.y - 0.6468132370 * y.z,
                     y.x - 1.1037440822 * y.y + 1.7006230947 * y.z);
}
fn ire2y(ire: f32) -> f32 { return (ire - 7.5) / 92.5; }

// ---- deterministic noise ----
fn hash4(a: u32, b: u32, c: u32, d: u32) -> u32 {
    var h = a * 0x8DA6B343u ^ b * 0xD8163841u ^ c * 0xCB1AB31Fu ^ d * 0x165667B1u;
    h ^= h >> 15u; h *= 0x2C1B3C6Du; h ^= h >> 12u; h *= 0x297A2D39u; h ^= h >> 15u;
    return h;
}
fn uni(a: u32, b: u32, c: u32, d: u32) -> f32 {
    return (f32(hash4(a, b, c, d) >> 8u) + 0.5) * (1.0 / 16777216.0);
}
fn gauss(a: u32, b: u32, c: u32, d: u32) -> f32 {
    let u1 = uni(a, b, c, d);
    let u2 = uni(a ^ 0x5bd1e995u, b, c, d + 7u);
    return sqrt(-2.0 * log(u1)) * cos(6.2831853 * u2);
}

// Each decoded band draws from a random waveform in signal time, so the
// bandwidth stays fixed as the picture width changes. The windowed-sinc
// table combines both outputs of each Box-Muller draw (see stage.rs).
fn snowBand(seed: u32, field: u32, row: u32, us: f32, cutoffMHz: f32) -> f32 {
    const pairs = 6u;
    const phases = 256u;
    let pos = us * (cutoffMHz * 2.5 * 0.5);
    let base = u32(pos);
    let offset = u32(fract(pos) * f32(phases)) * pairs;
    var sum = 0.0;
    for (var k = 0u; k < pairs; k++) {
        let u1 = uni(seed, field, base + k, row);
        let u2 = uni(seed ^ 0x5bd1e995u, field, base + k, row + 7u);
        let a = 6.2831853 * u2;
        sum += sqrt(-2.0 * log(u1)) * dot(snowTaps[offset + k], vec2<f32>(cos(a), sin(a)));
    }
    return sum;
}

// ---- where in the signal a moment of a TV line falls ----
struct Loc { line: i32, u: f32, };
fn locate(rw: Row, u_in: f32, L: u32) -> Loc {
    var line = rw.fieldLine;
    var u = u_in;
    // Keep the entire leading edge with its sync pulse, even when tape
    // motion changes the length of the previous line.
    if (u < -SYNC_HALF) { u += rw.lenPrev; line -= 1; }
    else if (u >= rw.lenCur - SYNC_HALF) {
        u -= rw.lenCur; line += 1;
        if (u >= rw.lenNext - SYNC_HALF) { u -= rw.lenNext; line += 1; }
    }
    let iL = i32(L);
    line = ((line % iL) + iL) % iL;
    return Loc(line, u);
}

// Line 21: 7 cycles of clock run-in at 503.5 kHz, then 19 bits.
fn captionIRE(u: f32, bits: u32) -> f32 {
    let t = u - 10.5;
    let period = 1.986;
    if (t < 0.0) { return 0.0; }
    if (t < 7.0 * period) { return 25.0 - 25.0 * cos(6.2831853 * t / period); }
    let b = (t - 7.0 * period) / period;
    let k = i32(floor(b));
    if (k < 0 || k >= 19) { return 0.0; }
    let on = f32((bits >> u32(k)) & 1u);
    var prev = 0.0;
    if (k > 0) { prev = f32((bits >> u32(k - 1)) & 1u); }
    let edge = smoothstep(0.0, 0.25, b - f32(k));
    return 50.0 * mix(prev, on, edge);
}

fn syncIRE(u: f32, duration: f32) -> f32 {
    return -40.0 * smoothstep(-SYNC_HALF, SYNC_HALF, min(u, duration - u));
}

// What the signal carries at (line, u): Y'IQ on the decoder's scale, and the
// raw texel + exactness flag when it's a picture pixel.
struct Sig { yiq: vec3<f32>, rgb: vec3<f32>, picture: bool, exact: bool, };
fn signalAt(line: i32, u: f32) -> Sig {
    var s = Sig(vec3<f32>(0.0), vec3<f32>(0.0), false, false);
    let vbi = i32(U.vbiLines);
    let halfLine = U.lineUS * 0.5;
    if (line < vbi) {
        var ire: f32;
        if (line < i32(U.postEqEnd)) {
            let broad = line >= i32(U.preEqEnd) && line < i32(U.vsyncEnd);
            let t = select(u, u - halfLine, u >= halfLine - SYNC_HALF);
            ire = syncIRE(t, select(EQ_PULSE, BROAD, broad));
        } else {
            ire = syncIRE(u, SYNC_END);
            if (line == vbi - 1 && U.ccEnabled != 0u && u >= ACT_S && u < ACT_S + ACT_L) {
                ire = captionIRE(u, U.ccBits);
            }
        }
        s.yiq = vec3<f32>(ire2y(ire), 0.0, 0.0);
        return s;
    }
    // The ramps to blanking lie outside the active raster.
    let margin = min(u - ACT_S, ACT_S + ACT_L - u);
    if (margin <= -BLANK_EDGE) {
        s.yiq = vec3<f32>(ire2y(syncIRE(u, SYNC_END)), 0.0, 0.0);
        return s;
    }
    let row = line - vbi;
    let xs = (u - ACT_S) / U.usPerPixel - 0.5;
    let x0 = floor(xs);
    let f = xs - x0;
    let w = i32(U.width);
    let ix = i32(x0);
    if (f < 1e-3 || f > 1.0 - 1e-3) {
        var xi = ix;
        if (f >= 0.5) { xi = ix + 1; }
        xi = clamp(xi, 0, w - 1);
        s.rgb = textureLoad(src, vec2<i32>(xi, row), 0).rgb;
        s.exact = true;
    } else {
        let a = textureLoad(src, vec2<i32>(clamp(ix, 0, w - 1), row), 0).rgb;
        let b = textureLoad(src, vec2<i32>(clamp(ix + 1, 0, w - 1), row), 0).rgb;
        s.rgb = mix(a, b, f);
    }
    s.picture = true;
    s.yiq = rgb2yiq(s.rgb);
    if (margin < 0.0) {
        let envelope = smoothstep(-BLANK_EDGE, 0.0, margin);
        s.yiq = mix(vec3<f32>(ire2y(0.0), 0.0, 0.0), s.yiq, envelope);
        s.exact = false;
    }
    return s;
}

// ---- the picture as a composite signal (composite.rs) ----
// (composite.rs's TAP_RADIUS, TAP_LEFT, TAP_SPAN and SAMPLES_PER_CYCLE: a
// test there holds these to them.)
const SIG_AFTER: i32 = 27;   // the filter table's reach after the pixel
const SIG_LEFT: i32 = 123;   // and before it, at its longest
const SIG_SPAN: i32 = 151;
const SIG_CYCLE: i32 = 6;    // samples in a subcarrier cycle

// The signal at time t (µs) on a line, in its two parts: the brightness
// there, and the color (at the Color knob's strength) on the subcarrier,
// whose phase there is cs (cos, sin). A pixel is a hard-edged bar of video —
// the whole of it is its center's value.
fn compositeAt(line: i32, t_in: f32, cs: vec2<f32>) -> vec2<f32> {
    var t = t_in;
    let xs = (t - ACT_S) / U.usPerPixel;
    if (xs >= 0.0 && xs < f32(U.width)) { t = ACT_S + (floor(xs) + 0.5) * U.usPerPixel; }
    let g = signalAt(line, t);
    return vec2<f32>(g.yiq.x, U.sigColor * (g.yiq.y * cs.x + g.yiq.z * cs.y));
}

// What the set makes of the signal around time u on a line: brightness is
// the signal low-passed under the subcarrier, color the signal against the
// subcarrier's two phases, low-passed. The table gives each sample's four
// weights (CompositeSignal::signal_taps): the signal's color part has the
// tuner's smear in its two. `noise` is the tuner's and the antenna's, per
// sample; the ghost is the same signal again, later. Off its channel the
// tuner passes less of everything at the subcarrier (U.sigBurst), but not of
// the noise that comes after it.
fn decodeComposite(noise: f32, line: i32, u: f32) -> vec3<f32> {
    let n0 = i32(floor(u / U.sampleUS));
    // The subcarrier steps a third of a cycle a line and a field.
    let base = 6.2831853 * f32((line + i32(U.fieldNumber % 3u)) % 3) / 3.0;
    var phase: array<vec2<f32>, 6>;
    for (var k = 0; k < SIG_CYCLE; k++) {
        let a = base + 6.2831853 * f32(k) / f32(SIG_CYCLE);
        phase[k] = vec2<f32>(cos(a), sin(a));
    }
    let L = i32(U.totalLines);
    var sum = vec3<f32>(0.0);
    for (var m = -i32(U.sigBefore); m <= SIG_AFTER; m++) {
        let n = n0 + m;
        let t = (f32(n) + 0.5) * U.sampleUS;
        let cs = phase[((n % SIG_CYCLE) + SIG_CYCLE) % SIG_CYCLE];
        var c = compositeAt(line, t, cs);
        if (U.ghostLevel != 0.0) {
            var tg = t - U.ghostDelay;
            var ghostLine = line;
            if (tg < -SYNC_HALF) { tg += U.lineUS; ghostLine = (ghostLine - 1 + L) % L; }
            let gcs = vec2<f32>(cs.x * U.ghostCos - cs.y * U.ghostSin,
                                cs.y * U.ghostCos + cs.x * U.ghostSin);
            // The ghost adds the signal's variation about blanking.
            let g = compositeAt(ghostLine, tg, gcs);
            c += U.ghostLevel * vec2<f32>(g.x - ire2y(0.0), g.y);
        }
        var nz = 0.0;
        if (noise > 0.0) { nz = noise * gauss(U.seed ^ 0x51ab3u, U.fieldIndex, u32(n), u32(line)); }
        let i = m + SIG_LEFT;
        let lumaY = sigTaps[i];
        let chromaY = sigTaps[i + SIG_SPAN];
        let lumaC = sigTaps[i + 2 * SIG_SPAN];
        let chromaC = sigTaps[i + 3 * SIG_SPAN];
        sum.x += (c.x + nz) * lumaY + U.sigBurst * c.y * lumaC;
        let col = 2.0 * cs * (U.sigBurst * (c.x * chromaY + c.y * chromaC) + nz * chromaY);
        sum = vec3<f32>(sum.x, sum.yz + col);
    }
    return sum;
}

// ---- pass 1: the burst and black-level gates ----
// The clamp keys off horizontal sync, sampling luma just after burst.
// Hold its charge through the vertical sync train (no back porch) and
// release toward nominal bias when a timing jump loses sync completely.
fn backPorch(rw: Row, y: u32) -> vec2<f32> {
    const width: f32 = 3.0 / (315.0 / 88.0);
    const key: f32 = 8.6;
    let t = rw.u0 + rw.gateShift + key;
    let center = locate(rw, t, U.totalLines);
    if (center.line < i32(U.postEqEnd)) { return vec2<f32>(0.0); }
    let overlap = clamp(1.0 - abs(center.u - key) / SYNC_END, 0.0, 1.0);
    if (overlap == 0.0) { return vec2<f32>(0.0, U.clampAlpha); }
    var ire = 0.0;
    if (U.ghostLevel != 0.0 || center.u < SYNC_END + SYNC_HALF + 0.5 * width ||
        center.u > ACT_S - BLANK_EDGE - 0.5 * width) {
        let N = 12;
        var sum = 0.0;
        for (var i = 0; i < N; i++) {
            let u = t + ((f32(i) + 0.5) / f32(N) - 0.5) * width;
            let l = locate(rw, u, U.totalLines);
            sum += signalAt(l.line, l.u).yiq.x - ire2y(0.0);
            if (U.ghostLevel != 0.0) {
                let g = locate(rw, u - U.ghostDelay, U.totalLines);
                sum += U.ghostLevel * (signalAt(g.line, g.u).yiq.x - ire2y(0.0));
            }
        }
        ire = sum * (92.5 / f32(N)) * U.pictureGain;
    }
    // Average roughly 2BT independent samples. Limit the correction to
    // half the sync excursion so a lost reference can't black out a line.
    if (rw.porchNoiseIRE > 0.0) {
        ire += rw.porchNoiseIRE * inverseSqrt(2.0 * 4.2 * width) * gauss(U.seed, U.fieldIndex, y, 103u);
    }
    return vec2<f32>(overlap * clamp(ire, -20.0, 20.0), U.clampAlpha);
}

@compute @workgroup_size(64)
fn glitch_gate(@builtin(global_invocation_id) id: vec3<u32>) {
    let y = id.x;
    if (y >= U.activeLines) { return; }
    let rw = rows[y];
    var g = vec2<f32>(0.0);
    let N = 16;
    for (var i = 0; i < N; i++) {
        let u = rw.u0 + rw.gateShift + GATE_S + (f32(i) + 0.5) / f32(N) * (GATE_E - GATE_S);
        let l = locate(rw, u, U.totalLines);
        let d = min(l.u - BURST_S, BURST_E - l.u);
        if (l.line >= i32(U.postEqEnd) && d > -BURST_HALF) {
            g += BURST_DIR * U.burstAmp * rw.burstScale * smoothstep(-BURST_HALF, BURST_HALF, d);
        } else if (l.line >= i32(U.vbiLines) && l.u > ACT_S - BLANK_EDGE && l.u < ACT_S + ACT_L + BLANK_EDGE) {
            let s = signalAt(l.line, l.u);
            g += s.yiq.yz * U.pictureGain;
        }
    }
    // A centered gate integrates the full burst, including both ramps.
    g *= (GATE_E - GATE_S) / ((BURST_E - BURST_S) * f32(N));
    let n = rw.noiseIRE / 92.5 * U.gateNoise;
    if (n > 0.0) {
        g += vec2<f32>(gauss(U.seed, U.fieldIndex, y, 101u), gauss(U.seed, U.fieldIndex, y, 102u)) * n;
    }
    gate[y] = vec4<f32>(g, backPorch(rw, y));
    if (y == 0u && U.ghostLevel != 0.0) {
        // Any steady echo of sync already biased the clamp in blanking.
        var blank: Row;
        blank.fieldLine = i32(U.vbiLines) - 1;
        blank.lenPrev = U.lineUS;
        blank.lenCur = U.lineUS;
        blank.lenNext = U.lineUS;
        gate[U.activeLines] = vec4<f32>(0.0, 0.0, backPorch(blank, y));
    }
}

// ---- pass 2: the color reference loop, top to bottom ----
@compute @workgroup_size(1)
fn glitch_chroma(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x != 0u) { return; }
    var phase = U.phaseInit;
    var gain = U.gainInit;
    var killer = U.killerInit;
    var envelope = U.envelopeInit;
    var on = U.colorOnInit != 0u;
    let b0 = 0.2162162162;
    var referenceIRE = 0.0;
    if (U.ghostLevel != 0.0) { referenceIRE = gate[U.activeLines].z; }
    for (var y = 0u; y < U.activeLines; y++) {
        referenceIRE += gate[y].w * (gate[y].z - referenceIRE);
        let g = gate[y].xy;
        let mag = length(g);
        let c = cos(-phase);
        let s = sin(-phase);
        let r = vec2<f32>(g.x * c - g.y * s, g.x * s + g.y * c);
        let d = dot(r, BURST_DIR);
        let x = BURST_DIR.x * r.y - BURST_DIR.y * r.x;
        if (mag > 0.0) { phase += U.chromaAlpha * min(1.0, mag / b0) * atan2(x, d); }
        let c2 = cos(-phase);
        let s2 = sin(-phase);
        let inPhase = dot(vec2<f32>(g.x * c2 - g.y * s2, g.x * s2 + g.y * c2), BURST_DIR);
        // Track coherent amplitude separately from the slower killer.
        let level = inPhase / b0;
        if (level > 0.3) {
            let stored = 1.0 / gain;
            let alpha = select(U.accGamma, U.colorAlpha, level > stored);
            gain = clamp(1.0 / (stored + alpha * (level - stored)), 0.3, 3.0);
        } else if (!on) {
            gain += U.accGamma * (1.0 - gain);
        }
        killer += U.killerKappa * (clamp(level, -1.0, 1.0) - killer);
        if (on && killer < 0.3) { on = false; }
        else if (!on && killer > 0.5) { on = true; }
        envelope += U.colorAlpha * (select(0.0, 1.0, on) - envelope);
        var ph = phase;
        if (abs(phase) < 1e-4) { ph = 0.0; }
        var gn = gain * envelope;
        if (abs(gn - 1.0) < 1e-4) { gn = 1.0; }
        color[y] = vec4<f32>(cos(-ph), sin(-ph), select(gn, 0.0, gn < 1e-4), referenceIRE);
    }
}

// ---- pass 3: compose the screen ----
@compute @workgroup_size(8, 8)
fn glitch_compose(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= U.width || gid.y >= U.activeLines) { return; }
    let rw = rows[gid.y];
    let rc = color[gid.y];
    let u = rw.u0 + ACT_S + (f32(gid.x) + 0.5) * U.usPerPixel;
    let l = locate(rw, u, U.totalLines);

    let s = signalAt(l.line, l.u);
    let plain = s.picture && s.exact && U.tvInput == 0u
        && U.ghostLevel == 0.0 && rw.noiseIRE == 0.0 && rw.humIRE == 0.0
        && U.pictureGain == 1.0 && U.brightness == 0.0
        && rc.x == 1.0 && rc.y == 0.0 && rc.z == 1.0 && rc.w == 0.0;
    if (plain) { textureStore(dst, vec2<i32>(gid.xy), vec4<f32>(s.rgb, 1.0)); return; }

    var yiq = s.yiq;

    // The picture as a composite signal, decoded as the set would: the
    // ghost and the snow are in the signal, so they are not added again
    // below. (Sync and blanking carry no color: they stay as they are.)
    let composite = U.tvInput != 0u && s.picture;
    if (composite) { yiq = decodeComposite(rw.noiseIRE / 92.5 * U.sigNoise, l.line, l.u); }

    // Multipath: the same signal again, later, possibly inverted.
    if (U.ghostLevel != 0.0 && !composite) {
        let echo = locate(rw, u - U.ghostDelay, U.totalLines);
        let g = signalAt(echo.line, echo.u);
        let iq = vec2<f32>(g.yiq.y * U.ghostCos - g.yiq.z * U.ghostSin,
                           g.yiq.y * U.ghostSin + g.yiq.z * U.ghostCos);
        yiq.x += U.ghostLevel * (g.yiq.x - ire2y(0.0));
        yiq = vec3<f32>(yiq.x, yiq.yz + U.ghostLevel * iq);
    }

    // AGC running out of gain: everything shrinks toward blanking.
    if (U.pictureGain != 1.0) {
        let ire = 7.5 + 92.5 * yiq.x;
        yiq.x = ire2y(ire * U.pictureGain);
        yiq = vec3<f32>(yiq.x, yiq.yz * U.pictureGain);
    }

    yiq.x += (rw.humIRE - rc.w) / 92.5;

    // The tuner already filtered composite noise. On a direct input
    // give each decoded band its own bandwidth and share of noise power.
    if (rw.noiseIRE > 0.0 && !composite) {
        let n = rw.noiseIRE / 92.5;
        let us = (f32(gid.x) + 0.5) * U.usPerPixel;
        yiq.x += snowBand(U.seed, U.fieldIndex, gid.y, us, 4.2) * n;
        yiq.y += snowBand(U.seed ^ 0x1234u, U.fieldIndex, gid.y, us, 1.3) * n * 0.35;
        yiq.z += snowBand(U.seed ^ 0x4321u, U.fieldIndex, gid.y, us, 0.6) * n * 0.25;
    }

    // Decode chroma against the row's reference.
    let iq = vec2<f32>(yiq.y * rc.x - yiq.z * rc.y, yiq.y * rc.y + yiq.z * rc.x) * rc.z;
    yiq.y = iq.x;
    yiq.z = iq.y;

    // Brightness lowers the tube's cutoff: blanking and sync become visible.
    if (U.brightness > 0.0) {
        let cutoff = 7.5 - 47.5 * U.brightness;
        let ire = 7.5 + 92.5 * yiq.x;
        yiq.x = (ire - cutoff) / (100.0 - cutoff);
        yiq = vec3<f32>(yiq.x, yiq.yz * (92.5 / (100.0 - cutoff)));
    }

    let rgb = clamp(yiq2rgb(yiq), vec3<f32>(0.0), vec3<f32>(1.0));
    textureStore(dst, vec2<i32>(gid.xy), vec4<f32>(rgb, 1.0));
}

// ---- two fields in one frame: the other field's rows ----
// `src`'s rows of parity `weaveRows` (0: even, 1: odd) replace `dst`'s.
@group(0) @binding(7) var<uniform> weaveRows: vec4<u32>;
@compute @workgroup_size(8, 8)
fn glitch_weave(@builtin(global_invocation_id) gid: vec3<u32>) {
    let size = textureDimensions(dst);
    if (gid.x >= size.x || gid.y >= size.y || (gid.y & 1u) != weaveRows.x) { return; }
    textureStore(dst, vec2<i32>(gid.xy), textureLoad(src, vec2<i32>(gid.xy), 0));
}
