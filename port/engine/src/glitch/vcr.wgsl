// The VCR's signal path: a port of the Mac's VcrStage Metal kernels (keep
// them in step). tape_at must agree with tape.rs.

struct VcrU {
    rows: u32, n: u32, segs: u32, width: u32,
    seed: u32, field: u32, doc: u32, fmReach: u32,
    levels: u32, reach: u32, linesPerField: u32, sharpStep: u32,
    usPerPixel: f32, dt: f32, lineUS: f32, lineLength: f32,
    pitch: f32, cosA: f32, sinA: f32, trackStart: f32,
    noise: f32, chromaLevel: f32, cuStep: f32, maxSpacing: f32,
    emB0: f32, emB1: f32, emA1: f32, whiteClip: f32,
    deB0: f32, deB1: f32, deA1: f32, darkClip: f32,
    lb0: f32, lb1: f32, lb2: f32, la1: f32,
    la2: f32, cb0: f32, cb1: f32, cb2: f32,
    ca1: f32, ca2: f32, docOn: f32, docOff: f32,
    wear: f32, dropouts: f32, scratches: f32, creases: f32,
    edge: f32, mold: f32, vaseline: f32, remanence: f32,
    roughness: f32, pinhole: f32, flake: f32, burstAmp: f32,
    pitchUM: f32, headUM: f32, trackUM: f32, rowsPerTrack: f32,
    azF: f32, azC: f32, headW: f32, ncClip: f32,
    link: u32, lumaDelay: u32, nb0: f32, nb1: f32,
    nb2: f32, na1: f32, na2: f32, kb0: f32,
    kb1: f32, kb2: f32, ka1: f32, ka2: f32,
    // The luma low-pass's second section (the first is lb…), the dropout
    // detector's and the noise canceller's steps per sample (ncClip: its
    // clip level, IRE), and the Sharpness control's gain.
    l2b0: f32, l2b1: f32, l2b2: f32, l2a1: f32,
    l2a2: f32, docStep: f32, ncStep: f32, sharp: f32,
    // Rainbow noise (rainbow.rs): Intensity, and seconds since it began.
    // Then the format's (tape::TapeSystem): the tape's width, the track
    // width a carrier of 1 is read off, the FM carrier and its limits, and
    // the record side's low-pass (recLP 0: none).
    oldAmount: f32, oldTime: f32, tapeW: f32, refUM: f32,
    fmTip: f32, irePerMHz: f32, fmLo: f32, fmHi: f32,
    recLP: f32, r1b0: f32, r1b1: f32, r1b2: f32,
    r1a1: f32, r1a2: f32, r2b0: f32, r2b1: f32,
    r2b2: f32, r2a1: f32, r2a2: f32, modNoise: f32,
    detail: f32, detailStep: f32, pad0: f32, pad1: f32,
    recTaps: array<vec4<f32>, 8>,
};
struct VcrLine {
    originBase: i32, originOffset: f32, along0: f32, spacing: f32,
    grease: f32, gain: f32, head: u32, delta0: f32, deltaSlope: f32, colorBoost: f32,
    colorNoise: f32, oldShift: f32, oldLevel: f32, colorPhase: f32, colorSlope: f32,
};

// Track mix and four head strips at each segment center.
struct TapeSegment {
    center: i32, fm: array<f32, 3>, under: array<f32, 3>,
    spacing: vec4<f32>, coating: vec4<f32>,
};
@group(0) @binding(0) var<uniform> U: VcrU;
@group(0) @binding(1) var<storage, read> lines: array<VcrLine>;
@group(0) @binding(2) var<storage, read_write> rf: array<f32>;
@group(0) @binding(3) var<storage, read_write> seg: array<TapeSegment>;
@group(0) @binding(4) var<storage, read_write> mag: array<f32>;
@group(0) @binding(5) var<storage, read_write> pb: array<f32>;
@group(0) @binding(6) var<storage, read_write> zb: array<vec2<f32>>;
@group(0) @binding(7) var<storage, read_write> luma: array<f32>;
@group(0) @binding(8) var<storage, read_write> chroma: array<vec2<f32>>;
@group(0) @binding(9) var<storage, read_write> burst: array<vec2<f32>>;
@group(0) @binding(10) var<storage, read_write> color: array<vec4<f32>>;
@group(0) @binding(11) var<storage, read> bank: array<f32>;
@group(0) @binding(12) var<storage, read> taps: array<vec2<f32>>;
@group(0) @binding(13) var src: texture_2d<f32>;
@group(0) @binding(14) var dst: texture_storage_2d<rgba16float, write>;
@group(0) @binding(15) var<storage, read_write> iq: array<vec2<f32>>;
@group(0) @binding(16) var<storage, read_write> combed: array<vec2<f32>>;

const KNEE: f32 = 6.0;
const DOC_HOLD: u32 = 14u;
const SYNC_END: f32 = 4.7;
const BURST_S: f32 = 5.3;
const BURST_E: f32 = 7.8;
const ACT_S: f32 = 9.4;
const ACT_L: f32 = 52.656;
const TAU: f32 = 6.2831853;
const BURST_DIR: vec2<f32> = vec2<f32>(0.5446390350, -0.8386705679);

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

fn thash(a: u32, b: u32, c: u32, d: u32) -> u32 {
    var h = (a * 0x8DA6B343u) ^ (b * 0xD8163841u) ^ (c * 0xCB1AB31Fu) ^ (d * 0x165667B1u);
    h ^= h >> 15u; h *= 0x2C1B3C6Du; h ^= h >> 12u; h *= 0x297A2D39u; h ^= h >> 15u;
    return h;
}
fn tuni(a: u32, b: u32, c: i32, d: i32) -> f32 {
    return (f32(thash(a, b, bitcast<u32>(c), bitcast<u32>(d)) >> 8u) + 0.5) * (1.0 / 16777216.0);
}
fn gaussn(a: u32, b: u32, c: i32, d: i32) -> f32 {
    let u1 = tuni(a, b, c, d);
    let u2 = tuni(a ^ 0x5bd1e995u, b, c, d + 7);
    return sqrt(-2.0 * log(u1)) * cos(TAU * u2);
}
// (cos, sin) of an angle a turned on by q quarter turns.
fn quarter(c: f32, s: f32, q: i32) -> vec2<f32> {
    let r = q & 3;
    if (r == 0) { return vec2<f32>(c, s); }
    if (r == 1) { return vec2<f32>(-s, c); }
    if (r == 2) { return vec2<f32>(-c, -s); }
    return vec2<f32>(s, -c);
}
// The color-under's phase on line `row` of a track recorded by a head
// turning it `sense` (±1) quarter turns a line.
fn turns(sense: i32, row: i32) -> i32 { return sense * row; }
fn sincf(x: f32) -> f32 { return select(sin(x) / x, 1.0, abs(x) < 1e-4); }
fn sm(t: f32) -> f32 { return t * t * (3.0 - 2.0 * t); }
fn sstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

struct TPos { base: i32, off: f32, y: f32, };
struct Cell { c: i32, f: f32, };
fn tcell(p: TPos, q: i32) -> Cell {
    let whole = floor(p.off);
    let t = p.base + i32(whole);
    var c = t / q;
    if (t % q != 0 && t < 0) { c -= 1; }
    return Cell(c, (f32(t - c * q) + (p.off - whole)) / f32(q));
}
fn tdx(p: TPos, c: i32, q: i32, frac: f32) -> f32 {
    return f32(c * q - p.base) + frac * f32(q) - p.off;
}
fn noise1(s: u32, k: u32, i: i32, f: f32) -> f32 {
    let a = tuni(s, k, i, 0);
    let b = tuni(s, k, i + 1, 0);
    return a + (b - a) * sm(f);
}
fn noise2(s: u32, k: u32, i: i32, fi: f32, j: i32, fj: f32) -> f32 {
    let a = tuni(s, k, i, j);
    let b = tuni(s, k, i + 1, j);
    let c = tuni(s, k, i, j + 1);
    let d = tuni(s, k, i + 1, j + 1);
    let u = sm(fi);
    let v = sm(fj);
    let lo = a + (b - a) * u;
    let hi = c + (d - c) * u;
    return lo + (hi - lo) * v;
}

struct TPt { lift: f32, film: f32, outp: f32, };
fn tape_at(p: TPos) -> TPt {
    let s = U.seed;
    let y = p.y;
    var lift = U.roughness;
    var outp = U.remanence;
    var film = 0.0;
    {
        let c = tcell(p, 5);
        let yy = y * 10.0;
        let cy = i32(floor(yy));
        outp *= 1.0 + (0.04 + 0.1 * U.wear) * (2.0 * noise2(s, 1u, c.c, c.f, cy, yy - f32(cy)) - 1.0);
    }
    if (U.pinhole > 0.0) {
        let c = tcell(p, 1);
        let cy = i32(floor(y * 10.0));
        for (var j = -1; j <= 1; j++) {
            for (var i = -1; i <= 1; i++) {
                let ci = c.c + i;
                let cj = cy + j;
                if (tuni(s, 11u, ci, cj) >= U.pinhole) { continue; }
                let ddx = tdx(p, ci, 1, tuni(s, 12u, ci, cj)) * 0.1;
                let ddy = (f32(cj) + tuni(s, 13u, ci, cj)) * 0.1 - y;
                let u = tuni(s, 14u, ci, cj);
                let r = 0.003 * pow(15.0, u * u);
                let d = sqrt(ddx * ddx + ddy * ddy);
                if (d < r) { outp *= sstep(r * 0.6, r, d); }
            }
        }
    }
    if (U.flake > 0.0) {
        let c = tcell(p, 3);
        let cy = i32(floor(y * 3.0));
        let most = i32(ceil(U.flake));
        for (var j = -1; j <= 1; j++) {
            for (var i = -1; i <= 1; i++) {
                let ci = c.c + i;
                let cj = cy + j;
                for (var k = 0; k < most; k++) {
                    let sk = s + u32(k) * 0x9E3779B9u;
                    if (tuni(sk, 21u, ci, cj) >= U.flake - f32(k)) { continue; }
                    let ddx = tdx(p, ci, 3, tuni(sk, 22u, ci, cj)) * 0.1;
                    let ddy = (f32(cj) + tuni(sk, 23u, ci, cj)) * 0.33333334 - y;
                    let u = tuni(sk, 24u, ci, cj);
                    let r = 0.018 * pow(9.0, u * u);
                    let e = 0.5 + 0.6 * tuni(sk, 25u, ci, cj);
                    let d = sqrt((ddx / e) * (ddx / e) + (ddy * e) * (ddy * e));
                    if (d < r * 1.5) {
                        let depth = min(1.0, 0.55 + 0.9 * tuni(sk, 26u, ci, cj));
                        outp *= 1.0 - depth * (1.0 - sstep(r * 0.8, r, d));
                    }
                }
            }
        }
    }
    if (U.scratches > 0.0) {
        let strong = min(1.0, U.scratches);
        let lane = i32(floor(y * 4.0));
        let sx = tcell(p, 3000);
        let c80 = tcell(p, 80);
        let c15 = tcell(p, 15);
        let c200 = tcell(p, 200);
        let c120 = tcell(p, 120);
        for (var l = -1; l <= 1; l++) {
            let li = lane + l;
            if (tuni(s, 31u, li, sx.c) >= U.scratches * 0.3) { continue; }
            let a = tuni(s, 32u, li, sx.c);
            let b = tuni(s, 33u, li, sx.c);
            if (sx.f < min(a, b) * 0.6 || sx.f > 0.4 + max(a, b) * 0.6) { continue; }
            let ss = s ^ (bitcast<u32>(li) * 0x9E3779B9u) ^ (bitcast<u32>(sx.c) * 0x85EBCA6Bu);
            let weave = 0.03 * (2.0 * noise1(ss, 37u, c80.c, c80.f) - 1.0) + 0.012 * (2.0 * noise1(ss, 38u, c15.c, c15.f) - 1.0);
            let yc = (f32(li) + 0.15 + 0.7 * tuni(s, 34u, li, sx.c)) * 0.25 + weave;
            let su = tuni(s, 35u, li, sx.c);
            let w = (0.006 + 0.074 * pow(su, 3.0 - 0.6667 * (U.scratches - strong))) * (0.6 + 0.4 * strong + 0.15 * (U.scratches - strong)) * (0.5 + noise1(ss, 39u, c200.c, c200.f));
            let depth = sstep(0.3, 0.55, noise1(ss, 40u, c120.c, c120.f));
            if (depth <= 0.0) { continue; }
            let dy = abs(y - yc);
            if (dy < w * 0.5) {
                outp *= 1.0 - 0.95 * depth;
                lift += 0.15 * depth * strong;
            } else if (dy < w * 1.5) {
                lift += 0.35 * depth * strong * (1.0 - (dy - w * 0.5) / w);
            }
        }
    }
    if (U.creases > 0.0) {
        let sx = tcell(p, 400);
        for (var k = -1; k <= 1; k++) {
            let ci = sx.c + k;
            if (tuni(s, 41u, ci, 0) >= U.creases * 0.9) { continue; }
            let off = tdx(p, ci, 400, tuni(s, 42u, ci, 0)) * 0.1;
            let slant = tan((tuni(s, 43u, ci, 0) - 0.5) * 0.7);
            let fromBottom = tuni(s, 44u, ci, 0) < 0.5;
            let extent = U.tapeW * (0.25 + 0.75 * tuni(s, 45u, ci, 0));
            let yy = select(U.tapeW - y, y, fromBottom);
            if (yy >= extent) { continue; }
            let reach = sstep(extent, extent * 0.8, yy);
            let w = 0.3 + 2.7 * pow(tuni(s, 46u, ci, 0), 1.5);
            let peak = (0.5 + 3.5 * pow(tuni(s, 47u, ci, 0), 1.5)) * (0.4 + 0.6 * U.creases);
            let dd = (off + yy * slant) / w;
            if (abs(dd) >= 4.0) { continue; }
            let profile = exp(-dd * dd) * (0.75 + 0.25 * cos(dd * 9.0));
            lift += peak * profile * reach;
            outp *= 1.0 - 0.3 * profile * reach;
        }
    }
    if (U.edge > 0.0) {
        for (var side = 0; side < 2; side++) {
            let k = u32(51 + side * 4);
            let yy = select(U.tapeW - y, y, side == 0);
            let c60 = tcell(p, 600);
            let stretch = noise1(s, k, c60.c, c60.f);
            let damaged = sstep(U.edge * 0.85, U.edge * 0.85 - 0.1, stretch);
            if (damaged <= 0.0) { continue; }
            let c20 = tcell(p, 200);
            let reach = 0.3 + 1.9 * U.edge * (0.5 + 0.5 * noise1(s, k + 1u, c20.c, c20.f));
            if (yy >= reach) { continue; }
            let c1 = tcell(p, 12);
            let crinkle = noise1(s, k + 2u, c1.c, c1.f);
            lift += damaged * U.edge * (1.0 + 2.5 * crinkle * crinkle) * pow(1.0 - yy / reach, 0.7);
        }
    }
    if (U.mold > 0.0) {
        let c = tcell(p, 40);
        let cy = i32(floor(y / 4.0));
        for (var j = -1; j <= 1; j++) {
            for (var i = -1; i <= 1; i++) {
                let ci = c.c + i;
                let cj = cy + j;
                let ycen = (f32(cj) + tuni(s, 63u, ci, cj)) * 4.0;
                if (ycen <= -1.0 || ycen >= U.tapeW + 1.0) { continue; }
                let edgeNear = 1.0 - min(1.0, min(abs(ycen), abs(U.tapeW - ycen)) / 6.3);
                if (tuni(s, 61u, ci, cj) >= min(0.95, U.mold * (0.3 + 1.3 * edgeNear))) { continue; }
                let ddx = tdx(p, ci, 40, tuni(s, 62u, ci, cj)) * 0.1;
                let ddy = ycen - y;
                let d = sqrt(ddx * ddx + ddy * ddy);
                let big = (0.35 + 2.0 * pow(tuni(s, 64u, ci, cj), 1.3)) * (0.6 + 0.4 * U.mold);
                if (d >= big * 1.4) { continue; }
                let turn = (atan2(ddy, ddx) / TAU + 0.5) * 6.0;
                let ti = i32(floor(turn));
                let a0 = tuni(s, 65u, ci * 7 + (ti % 6), cj);
                let a1 = tuni(s, 65u, ci * 7 + ((ti + 1) % 6), cj);
                let rr = big * (0.7 + 0.6 * (a0 + (a1 - a0) * sm(turn - f32(ti))));
                var dens = 1.0 - sstep(rr * 0.35, rr, d);
                if (dens <= 0.0) { continue; }
                let f3 = tcell(p, 3);
                let fy3 = y * 0.33 * 10.0;
                let gy = i32(floor(fy3));
                dens *= 0.55 + 0.45 * noise2(s, 66u, f3.c, f3.f, gy, fy3 - f32(gy));
                lift += dens * (0.5 + 2.5 * U.mold);
                outp *= 1.0 - 0.55 * dens;
            }
        }
    }
    if (U.vaseline > 0.0) {
        let sx = tcell(p, 600);
        if (tuni(s, 71u, sx.c, 0) < 0.2 + 0.8 * U.vaseline) {
            let a = 0.4 * tuni(s, 72u, sx.c, 0);
            let b = 0.6 + 0.4 * tuni(s, 73u, sx.c, 0);
            let taper = sstep(a, a + 0.05, sx.f) * sstep(b, b - 0.05, sx.f);
            if (taper > 0.0) {
                let c8 = tcell(p, 80);
                let yy = y * 5.0;
                let cy = i32(floor(yy));
                let streak = pow(noise2(s, 74u, c8.c, c8.f, cy, yy - f32(cy)), 1.5);
                film = U.vaseline * 1.8 * (0.25 + 0.75 * streak) * taper;
            }
        }
    }
    return TPt(lift, film, max(0.0, outp));
}

// ---- 1: sample the input in parallel, borrowing the playback buffers ----
@compute @workgroup_size(64)
fn vcr_input(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    let y = gid.y;
    if (i >= U.n || y >= U.rows) { return; }
    let w = i32(U.width);
    let j = y * U.n + i;
    let u = (f32(i) + 0.5) * U.dt;
    var ire = 0.0;
    var c = vec2<f32>(0.0);
    if (u < SYNC_END) {
        ire = -40.0;
    } else if (u < ACT_S) {
        if (u >= BURST_S && u < BURST_E) { c = BURST_DIR * U.burstAmp; }
    } else if (u < ACT_S + ACT_L) {
        let xs = (u - ACT_S) / U.usPerPixel - 0.5;
        let x0 = floor(xs);
        let f = xs - x0;
        let ix = i32(x0);
        let a = textureLoad(src, vec2<i32>(clamp(ix, 0, w - 1), i32(y)), 0).rgb;
        let b = textureLoad(src, vec2<i32>(clamp(ix + 1, 0, w - 1), i32(y)), 0).rgb;
        let q = rgb2yiq(mix(a, b, f));
        ire = 7.5 + 92.5 * q.x;
        c = q.yz;
    }
    if (U.link != 0u) {
        // Composite input, color on the 3.58 MHz subcarrier.
        let th = 0.78539816 * f32(i & 7u) + 3.14159265 * f32(y & 1u);
        let cs = cos(th);
        let sn = sin(th);
        let comp = ire + 92.5 * (c.x * cs + c.y * sn);
        luma[j] = comp;
        chroma[j] = (2.0 / 92.5) * comp * vec2<f32>(cs, sn);
    } else {
        if (U.recLP == 0.0) { luma[j] = ire; } else { rf[j] = ire; }
        iq[j] = c;
    }
}

// The first VHS recording limits Y to 2.9 MHz without delaying it.
// Dubs have already passed through a deck and a composite trap.
@compute @workgroup_size(64)
fn vcr_limit(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= U.n || gid.y >= U.rows) { return; }
    let row = gid.y * U.n;
    let i = gid.x;
    var y = luma[row + i] * U.recTaps[0].x;
    for (var k = 1u; k <= 30u; k++) {
        let left = i - min(i, k);
        let right = min(U.n - 1u, i + k);
        y += (luma[row + left] + luma[row + right]) * U.recTaps[k / 4u][k % 4u];
    }
    rf[row + i] = y;
}

// Only recursive filtering and FM phase need scan order.
@compute @workgroup_size(64)
fn vcr_record(@builtin(global_invocation_id) gid: vec3<u32>) {
    let y = gid.x;
    if (y >= U.rows) { return; }
    let row = y * U.n;
    let lag = 13u; // input_chroma_delay()
    if (gid.y == 1u) {
        var sI1 = vec4<f32>(0.0);
        var sI2 = vec4<f32>(0.0);
        var sQ1 = vec4<f32>(0.0);
        var sQ2 = vec4<f32>(0.0);
        for (var i = 0u; i < U.n + lag; i++) {
            var d = vec2<f32>(0.0);
            if (i < U.n) { d = chroma[row + i]; }
            d.x = biquad(&sI2, biquad(&sI1, d.x, U.kb0, U.kb1, U.kb2, U.ka1, U.ka2), U.kb0, U.kb1, U.kb2, U.ka1, U.ka2);
            d.y = biquad(&sQ2, biquad(&sQ1, d.y, U.kb0, U.kb1, U.kb2, U.ka1, U.ka2), U.kb0, U.kb1, U.kb2, U.ka1, U.ka2);
            if (i >= lag) { iq[row + i - lag] = d; }
        }
        return;
    }
    // Offset trap writes to compensate for the chroma filter delay.
    if (U.link != 0u) {
        let shift = i32(U.lumaDelay) - i32(lag);
        for (var i = 0; i < shift; i++) { rf[row + u32(i)] = -40.0; }
        var sTrap = vec4<f32>(-40.0);
        for (var i = 0; i < i32(U.n) - shift; i++) {
            var comp = 0.0;
            if (i < i32(U.n)) { comp = luma[row + u32(i)]; }
            let l = biquad(&sTrap, comp, U.nb0, U.nb1, U.nb2, U.na1, U.na2);
            if (i + shift >= 0) { rf[row + u32(i + shift)] = l; }
        }
    }
    if (U.recLP != 0.0) {
        var s1 = vec4<f32>(rf[row]);
        var s2 = s1;
        for (var i = 0u; i < U.n; i++) {
            rf[row + i] = biquad(&s2, biquad(&s1, rf[row + i], U.r1b0, U.r1b1, U.r1b2, U.r1a1, U.r1a2),
                                 U.r2b0, U.r2b1, U.r2b2, U.r2a1, U.r2a2);
        }
    }
    var phase = TAU * tuni(U.seed ^ 0xA5A5u, U.field, i32(y), 1);
    var xPrev = rf[row];
    var ePrev = xPrev;
    var trend = xPrev;
    for (var i = 0u; i < U.n; i++) {
        var ire = rf[row + i];
        // EP boosts fine detail above a 1 MHz low-pass. Limit the
        // extra emphasis on large excursions near hard edges.
        if (U.detail > 0.0) {
            let h = ire - trend;
            trend += U.detailStep * h;
            ire += U.detail * h * KNEE / (KNEE + abs(h));
        }
        let e = U.emB0 * ire + U.emB1 * xPrev - U.emA1 * ePrev;
        xPrev = ire;
        ePrev = e;
        let ec = clamp(e, U.darkClip, U.whiteClip);
        let mhz = U.fmTip + (ec + 40.0) / U.irePerMHz;
        phase += TAU * mhz * U.dt;
        phase -= TAU * floor(phase / TAU);
        // The FM; the chroma goes under it as each track's head writes it
        // (vcr_magnet).
        rf[row + i] = cos(phase);
    }
}

// ---- 2: the tape under each segment, across the head's width ----
// And which tracks the head is over: its center track and the two beside
// it, each one's share of a full SP track's output — at the other azimuth,
// after azimuth loss — for the FM and for the color-under.
@compute @workgroup_size(64)
fn vcr_tape(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= U.segs || gid.y >= U.rows) { return; }
    let L = lines[gid.y];
    let u = (f32(gid.x) + 0.5) * 16.0 * U.dt;
    let along = L.along0 + u / U.lineUS * U.lineLength;
    let delta = L.delta0 + L.deltaSlope * (along - L.along0);
    var s: TapeSegment;
    var outp = 0.0;
    for (var k = 0; k < 4; k++) {
        let across = -delta * U.pitch + (f32(k) - 1.5) * 0.25 * U.headW;
        let p = TPos(L.originBase, L.originOffset + (along * U.cosA - across * U.sinA) * 10.0,
                     U.trackStart + along * U.sinA + across * U.cosA);
        let t = tape_at(p);
        // Append one strip at a time. After four shifts, x..w hold strips 0..3.
        // Indexed writes here make FXC expand tape_at and can crash the
        // Windows ARM software renderer during the startup test.
        s.spacing = vec4<f32>(s.spacing.yzw, t.lift + L.spacing + max(t.film, L.grease));
        s.coating = vec4<f32>(s.coating.yzw, t.outp);
        outp += t.outp;
    }
    var g = 0.25 * outp * L.gain;
    if (U.modNoise > 0.0) {
        g *= max(0.0, 1.0 + U.modNoise * gaussn(U.seed ^ 0x6d6f64u, U.field, i32(gid.x), i32(gid.y)));
    }
    let kc = i32(floor(delta + 0.5));
    let lo = delta * U.pitchUM - 0.5 * U.headUM;
    let hi = delta * U.pitchUM + 0.5 * U.headUM;
    s.center = kc;
    for (var t = 0; t < 3; t++) {
        let k = kc - 1 + t;
        let c = f32(k) * U.pitchUM;
        let o = max(0.0, min(hi, c + 0.5 * U.trackUM) - max(lo, c - 0.5 * U.trackUM));
        let share = o / U.refUM * g;
        let same = (k & 1) == 0;
        s.fm[t] = select(share * sincf(U.azF * o), share, same);
        s.under[t] = select(share * sincf(U.azC * o), share, same);
    }
    seg[gid.y * U.segs + gid.x] = s;
}

struct Pair { a: u32, b: u32, fraction: f32, };
fn segment_pair(gid: vec3<u32>) -> Pair {
    let sf = (f32(gid.x) + 0.5) / 16.0 - 0.5;
    let i = u32(clamp(i32(floor(sf)), 0, i32(U.segs) - 1));
    let row = gid.y * U.segs;
    return Pair(row + i, row + min(i + 1u, U.segs - 1u), saturate(sf - f32(i)));
}

// ---- 3: mixed magnetization under the head ----
@compute @workgroup_size(64)
fn vcr_magnet(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= U.n || gid.y >= U.rows) { return; }
    let pair = segment_pair(gid);
    var t = pair.fraction;
    // Across a change of center track the shares belong to different
    // tracks. Use those of the nearer segment.
    let a = seg[pair.a].center;
    let b = seg[pair.b].center;
    if (a != b) { t = select(1.0, 0.0, t < 0.5); }
    let kc = select(b, a, t < 0.5);
    var gF: array<f32, 3>;
    var gC: array<f32, 3>;
    for (var k = 0; k < 3; k++) {
        gF[k] = mix(seg[pair.a].fm[k], seg[pair.b].fm[k], t);
        gC[k] = mix(seg[pair.a].under[k], seg[pair.b].under[k], t);
    }
    let own = select(-1, 1, lines[gid.y].head == 0u);
    let ang = U.cuStep * f32(gid.x);
    let ca = cos(ang);
    let sa = sin(ang);
    var acc = 0.0;
    for (var k3 = 0; k3 < 3; k3++) {
        if (gF[k3] == 0.0 && gC[k3] == 0.0) { continue; }
        let k = kc - 1 + k3;
        let m = i32(floor(f32(kc - k) * U.rowsPerTrack + 0.5));
        let row = clamp(i32(gid.y) + m, 0, i32(U.rows) - 1);
        let s = u32(row) * U.n + gid.x;
        let sense = select(-own, own, (k & 1) == 0);
        let cs = quarter(ca, sa, turns(sense, row));
        let c2 = iq[s];
        let under = U.chromaLevel * (c2.x * cs.x - c2.y * cs.y);
        acc += gF[k3] * rf[s] + gC[k3] * under;
    }
    // Rainbow noise: what is left of the recordings before this one. Their
    // color-under at their own timing: the same carrier (40 cycles a line),
    // so the old timing is also its phase. Of their tracks, those of this
    // head's azimuth come back turned the way this head's own are; the
    // others' color the comb filter cancels, so they are left out.
    let old = lines[gid.y].oldLevel;
    if (old > 0.0) {
        let tx = (f32(gid.x) + 0.5) * U.dt + lines[gid.y].oldShift;
        let v = f32(gid.y) / f32(U.rows);
        var sum = 0.0;
        for (var kb = 0u; kb < OLD_BANDS; kb++) {
            let b = oldBand(kb, tx, v);
            if (b.x != 0.0 || b.y != 0.0) {
                let ao = U.cuStep * b.z / U.dt;
                let cs = quarter(cos(ao), sin(ao), turns(own, i32(gid.y) + i32(b.w)));
                sum += b.x * cs.x - b.y * cs.y;
            }
        }
        acc += (gC[0] + gC[1] + gC[2]) * old * U.chromaLevel * sum;
    }
    mag[gid.y * U.n + gid.x] = acc;
}

// ---- rainbow noise: the recordings that were there before ----
// What is left of them comes as bands (the Mac's oldBand; rainbow.rs): band
// `k`'s color at the old timing `tx` (µs), `v` of the way down the picture.
// Returns the color (xy), where in its own line that is (z, µs: also its
// carrier's phase) and how many lines along (w). As Intensity rises more of
// them are there: 0 the last recording's burst (the stripe, 2.5 µs); 1-3 the
// bursts of recordings before it, fainter, each at its own timing, drifting
// and wandering on its own; 4-5 things in the old picture with strong color,
// 3.5-8 µs wide; 6-7 large ones, 9-20 µs. The picture's things have soft,
// uneven edges, don't fill the height, sway a little, and change place, size
// and hue when the old recording cuts to another shot.
const OLD_BANDS: u32 = 8u;
fn oldBand(k: u32, tx: f32, v: f32) -> vec4<f32> {
    let s = U.seed ^ 0x52414eu;
    let key = 300u + 16u * k;
    let amt = U.oldAmount;
    let t = U.oldTime;
    var start = BURST_S;
    var width = BURST_E - BURST_S;
    var off = 0.0;
    var soft = 0.0;
    var gate = 0.0;
    var c = BURST_DIR * U.burstAmp;
    if (k == 0u) {
        gate = saturate(amt / 0.08);
    } else if (k < 4u) {
        gate = saturate((amt - (0.2 + 0.25 * f32(k - 1u))) / 0.12);
        if (gate <= 0.0) { return vec4<f32>(0.0); }
        gate *= 0.35 + 0.45 * tuni(s, key, 0, 0);
        let tw = t * 0.35;
        let ti = i32(floor(tw));
        off = U.lineUS * tuni(s, key + 1u, 0, 0) + t * 90.0 * (tuni(s, key + 2u, 0, 0) - 0.5)
            + 8.0 * (2.0 * noise1(s, key + 3u, ti, tw - f32(ti)) - 1.0);
    } else {
        let wide = k >= 6u;
        var th = 0.35;
        if (k == 5u) { th = 0.6; }
        if (k == 6u) { th = 0.78; }
        if (k == 7u) { th = 0.9; }
        gate = saturate((amt - th) / 0.12);
        if (gate <= 0.0) { return vec4<f32>(0.0); }
        let te = t / (1.5 + 3.5 * tuni(s, key, 0, 0)) + tuni(s, key + 1u, 0, 0);
        let e = i32(floor(te));
        width = select(3.5 + 4.5 * tuni(s, key + 2u, e, 0), 9.0 + 11.0 * tuni(s, key + 2u, e, 0), wide);
        let tw = t * 0.5;
        let ti = i32(floor(tw));
        let y1 = v * 3.0;
        let y2 = v * 9.0;
        let y3 = v * 2.5;
        let i1 = i32(floor(y1));
        let i2 = i32(floor(y2));
        let i3 = i32(floor(y3));
        let wob = (2.0 * noise1(s, key + 5u, i1 + e * 37, y1 - f32(i1)) - 1.0)
            + 0.5 * (2.0 * noise1(s, key + 6u, i2 + e * 53, y2 - f32(i2)) - 1.0);
        start = ACT_S + (ACT_L - width) * tuni(s, key + 3u, e, 0)
            + select(1.5, 3.0, wide) * (2.0 * noise1(s, key + 4u, ti, tw - f32(ti)) - 1.0)
            + select(1.0, 2.5, wide) * wob;
        gate *= smoothstep(0.3, 0.5, noise1(s, key + 7u, i3 + e * 71, y3 - f32(i3)));
        let ph = 6.2831853 * tuni(s, key + 8u, e, 0);
        c = (1.1 + 0.7 * tuni(s, key + 9u, e, 0)) * U.burstAmp * vec2<f32>(cos(ph), sin(ph));
        soft = 0.6;
    }
    let w = (tx + off) / U.lineUS;
    let wl = floor(w);
    let uo = (w - wl) * U.lineUS;
    var inside = select(0.0, 1.0, uo >= start && uo < start + width);
    if (soft > 0.0) {
        inside = smoothstep(start - soft, start + soft, uo) * (1.0 - smoothstep(start + width - soft, start + width + soft, uo));
    }
    return vec4<f32>(c * (gate * inside), uo, wl);
}

// ---- 4: spacing and gap losses across the head ----
fn head_response(row: u32, i: i32, offset: u32, l0: u32, t: f32) -> f32 {
    let R = i32(U.reach);
    let count = 2u * U.reach + 1u;
    let k0 = offset + l0 * count;
    let k1 = k0 + count;
    var acc = 0.0;
    let last = i32(U.n) - 1;
    for (var k = -R; k <= R; k++) {
        let j = clamp(i - k, 0, last);
        let w = mix(bank[k0 + u32(k + R)], bank[k1 + u32(k + R)], t);
        acc += w * mag[row + u32(j)];
    }
    return acc;
}

// A scratch can leave part of the head in good contact. Sum each
// strip's response weighted by its remaining coating. Within one bank
// interval interpolation is linear, so a single convolution suffices.
fn head_pickup(row: u32, i: i32, offset: u32, spacing: vec4<f32>, coating: vec4<f32>) -> f32 {
    let lv = sqrt(saturate(spacing / U.maxSpacing)) * f32(U.levels - 1u);
    let l0 = min(vec4<u32>(lv), vec4<u32>(U.levels - 2u));
    let t = lv - vec4<f32>(l0);
    if (all(spacing == spacing.xxxx)) { return head_response(row, i, offset, l0.x, t.x); }
    let total = dot(coating, vec4<f32>(1.0));
    var w = vec4<f32>(0.25);
    if (total > 0.0) { w = coating / total; }
    if (all(l0 == l0.xxxx)) { return head_response(row, i, offset, l0.x, dot(w, t)); }
    var acc = 0.0;
    for (var k = 0; k < 4; k++) {
        acc += w[k] * head_response(row, i, offset, l0[k], t[k]);
    }
    return acc;
}

@compute @workgroup_size(64)
fn vcr_play(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= U.n || gid.y >= U.rows) { return; }
    let row = gid.y * U.n;
    let i = i32(gid.x);
    let pair = segment_pair(gid);
    let spacing = mix(seg[pair.a].spacing, seg[pair.b].spacing, pair.fraction);
    let coating = mix(seg[pair.a].coating, seg[pair.b].coating, pair.fraction);
    let offset = lines[gid.y].head * U.levels * (2u * U.reach + 1u);
    var acc = head_pickup(row, i, offset, spacing, coating);
    acc += U.noise * gaussn(U.seed ^ 0x51u, U.field, i, i32(gid.y));
    pb[row + u32(i)] = acc;
}

// ---- 5: the FM band as an analytic signal ----
@compute @workgroup_size(64)
fn vcr_fmband(@builtin(global_invocation_id) gid: vec3<u32>) {
    let start = 4u * gid.x;
    if (start >= U.n || gid.y >= U.rows) { return; }
    let row = gid.y * U.n;
    let i = i32(start);
    let R = i32(U.fmReach);
    let last = i32(U.n) - 1;
    // Slide one sample per tap. Adjacent sums keep the scalar tap order.
    var window = vec4<f32>(pb[row + u32(min(i + R + 1, last))],
                           pb[row + u32(min(i + R + 2, last))],
                           pb[row + u32(min(i + R + 3, last))], 0.0);
    var re = vec4<f32>(0.0);
    var im = vec4<f32>(0.0);
    for (var k = -R; k <= R; k++) {
        let j = clamp(i - k, 0, last);
        window = vec4<f32>(pb[row + u32(j)], window.xyz);
        let tap = taps[u32(k + R)];
        re += tap.x * window;
        im += tap.y * window;
    }
    for (var j = 0u; j < 4u && start + j < U.n; j++) {
        zb[row + start + j] = vec2<f32>(re[j], im[j]);
    }
    // Reuse record IQ. Store four adjacent amplitudes together across
    // lines, so adjacent detector threads read contiguous addresses.
    let amplitude = sqrt(re * re + im * im);
    let pair = 2u * (gid.x * U.rows + gid.y);
    iq[pair] = amplitude.xy;
    iq[pair + 1u] = amplitude.zw;
}

fn biquad(s: ptr<function, vec4<f32>>, x: f32, b0: f32, b1: f32, b2: f32, a1: f32, a2: f32) -> f32 {
    let v = *s;
    let y = b0 * x + b1 * v.x + b2 * v.y - a1 * v.z - a2 * v.w;
    *s = vec4<f32>(x, v.x, y, v.z);
    return y;
}

fn amplitudes(group: u32, y: u32) -> vec4<f32> {
    let pair = 2u * (group * U.rows + y);
    return vec4<f32>(iq[pair], iq[pair + 1u]);
}

// Watch the original FM even with compensation off. The color circuit
// still needs to know when it can trust the burst. The magnetization
// buffer is free after playback and now holds a flag for every sample.
@compute @workgroup_size(64)
fn vcr_detect(@builtin(global_invocation_id) gid: vec3<u32>) {
    let y = gid.x;
    if (y >= U.rows) { return; }
    let row = y * U.n;
    var env = amplitudes(0u, y).x;
    var top = vec4<f32>(env);
    for (var i = 0u; i < 30u; i++) { top = max(top, amplitudes(i, y)); }
    var peak = max(max(top.x, top.y), max(top.z, top.w));
    var hold = 0u;
    for (var i = 0u; i < U.n / 4u; i++) {
        let samples = amplitudes(i, y);
        for (var j = 0u; j < 4u; j++) {
            env += U.docStep * (samples[j] - env);
            peak = select(peak * 0.99885, peak + 0.05 * (env - peak), env > peak);
            let on = max(0.9 * U.noise, U.docOn * peak);
            let off = max(1.36 * U.noise, U.docOff * peak);
            if (hold > 0u) {
                hold = select(DOC_HOLD, hold - 1u, env > off);
            } else if (env < on) {
                hold = DOC_HOLD;
            }
            mag[row + i * 4u + j] = select(0.0, 1.0, hold > 0u);
        }
    }
}

// The FM path lags the detector by 14 samples. Cover an early
// closure as well as the detector's full release time.
fn replacing(row: u32, j: u32) -> bool {
    return mag[row + j] > 0.5 || mag[row + min(U.n - 1u, j + DOC_HOLD)] > 0.5;
}

// Recirculating 1H delay. Each trip applies [1,2,1]/4 in baseband.
// Rotate side taps onto the carrier before combining. The limiter
// cancels the overall gain, leaving only the sideband loss.
fn delayed_fm(row: u32, j: i32, trips: i32, stride: i32, angle: f32) -> vec2<f32> {
    let center = zb[row + u32(j)];
    var sum = center;
    var weight = 1.0;
    for (var d = 1; d <= trips; d++) {
        weight *= f32(trips - d + 1) / f32(trips + d);
        let left = j - d * stride;
        let right = j + d * stride;
        let a = angle * f32(d * stride);
        let r = vec2<f32>(cos(a), sin(a));
        var lo = center;
        var hi = center;
        if (left >= 0 && !replacing(row, u32(left))) {
            let v = zb[row + u32(left)];
            lo = v * r.x + vec2<f32>(-v.y, v.x) * r.y;
        }
        if (right < i32(U.n) && !replacing(row, u32(right))) {
            let v = zb[row + u32(right)];
            hi = v * r.x - vec2<f32>(-v.y, v.x) * r.y;
        }
        sum += weight * (lo + hi);
    }
    return sum;
}

// Follow the switch back through at most 12 trips. Round the full
// elapsed distance once, so fractional rows don't accumulate.
@compute @workgroup_size(64)
fn vcr_switch(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= U.n || gid.y >= U.rows) { return; }
    let pos = gid.y * U.n + gid.x;
    var carrier = zb[pos];
    var trips = 0u;
    if (replacing(gid.y * U.n, gid.x)) {
        var j = i32(gid.x);
        for (var k = 1u; k <= 12u; k++) {
            let back = u32(round(f32(k) * max(1.0, f32(U.linesPerField) / 262.5)));
            if (back > gid.y) { break; }
            let row = (gid.y - back) * U.n;
            let slip = tuni(U.seed, U.field, i32(gid.y - back), 103);
            j = clamp(j + i32(round((slip - 0.5) * 3.0)), 0, i32(U.n) - 1);
            if (replacing(row, u32(j))) { continue; }
            let mid = U.fmTip + 90.0 / U.irePerMHz;
            let stride = i32(round(0.25 / (mid * U.dt)));
            carrier = delayed_fm(row, j, i32(k), stride, TAU * mid * U.dt);
            trips = k;
            break;
        }
    }
    iq[pos] = carrier;
    rf[pos] = f32(trips);
}

fn fm_angle(prev: vec2<f32>, c: vec2<f32>) -> f32 {
    return atan2(prev.x * c.y - prev.y * c.x, prev.x * c.x + prev.y * c.y);
}

// At a switch the phase can jump in either direction. Interpolate the
// quarter-cycle discriminator aperture on one side of the cut to avoid
// biasing random splice noise toward the sync tip.
fn carrier_step(pos: u32, i: u32, aperture: f32) -> f32 {
    if (i == 0u) { return 0.0; }
    let lag = min(i, u32(round(aperture)));
    if (U.doc != 0u && (rf[pos] != rf[pos - 1u] || rf[pos - 1u] != rf[pos - lag])) {
        var slope = 1.57079632679 / aperture;
        if (rf[pos] == rf[pos - 1u]) {
            slope = fm_angle(zb[pos - 1u], zb[pos]);
        } else if (i >= 2u && rf[pos - 1u] == rf[pos - 2u]) {
            slope = fm_angle(zb[pos - 2u], zb[pos - 1u]);
        }
        let a = abs(fm_angle(zb[pos - lag], zb[pos]) + (aperture - f32(lag)) * slope);
        return min(a, TAU - a) / aperture;
    }
    return fm_angle(zb[pos - 1u], zb[pos]);
}

@compute @workgroup_size(64)
fn vcr_demod(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    let y = gid.y;
    if (i >= U.n || y >= U.rows) { return; }
    let row = y * U.n;
    let dphi = carrier_step(row + i, i, 0.25 / ((U.fmTip + 90.0 / U.irePerMHz) * U.dt));
    let mhz = clamp(dphi / (TAU * U.dt), U.fmLo, U.fmHi);
    luma[row + i] = (mhz - U.fmTip) * U.irePerMHz - 40.0;
}

// Color comes from the live head even while the delayed FM is selected.
// Its own dispatch keeps both kernels within the five-buffer limit.
@compute @workgroup_size(64)
fn vcr_color(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    let y = gid.y;
    if (i >= U.n || y >= U.rows) { return; }
    let row = y * U.n;
    // Color-under: mix down, turning this line's phase back the way the
    // head's own track turned it, then zero-phase low-pass twice.
    // Tape and head wear don't fade the color (DeckParams::color_boost):
    // the color path hears this line's playback raised to what a new tape
    // and head would give. The head's noise (recomputed: the same samples
    // vcr_play added) comes up only by the head's own share (colorNoise), as
    // under a deck's ACC: a worn head's color gets noisy, a worn tape's
    // doesn't. The picture keeps its worn signal.
    // The carrier it is mixed down with follows the tape's timing (the deck
    // locks it to the sync pulses coming off the tape). Where the timing has
    // just jumped it hasn't caught up yet, and the color comes back turned by
    // what it is still out by: colorPhase, changing along the line as it
    // closes the gap.
    let q = turns(select(-1, 1, lines[y].head == 0u), i32(y));
    let boost = lines[y].colorBoost;
    let rise = lines[y].colorNoise;
    let ph0 = lines[y].colorPhase;
    let phs = lines[y].colorSlope * U.dt;
    let a = U.cuStep * f32(i) + ph0 + phs * (f32(i) + 0.5);
    let cs = quarter(cos(a), sin(a), q);
    var x = pb[row + i];
    if (boost != 1.0) { x = boost * x - (boost - rise) * U.noise * gaussn(U.seed ^ 0x51u, U.field, i32(i), i32(y)); }
    chroma[row + i] = x * vec2<f32>(cs.x, -cs.y);
}

// Two independent lanes per line. Reuse rf for the canceller and picture.
@compute @workgroup_size(64)
fn vcr_line(@builtin(global_invocation_id) gid: vec3<u32>) {
    let y = gid.x;
    if (y >= U.rows) { return; }
    let row = y * U.n;
    let N = U.n;
    if (gid.y == 1u) {
        for (var round = 0; round < 2; round++) {
            var sr = vec4<f32>(0.0);
            var si = vec4<f32>(0.0);
            for (var i = 0u; i < N; i++) {
                let c = chroma[row + i];
                chroma[row + i] = vec2<f32>(biquad(&sr, c.x, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2),
                                            biquad(&si, c.y, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2));
            }
            sr = vec4<f32>(0.0);
            si = vec4<f32>(0.0);
            for (var i = i32(N) - 1; i >= 0; i--) {
                let c = chroma[row + u32(i)];
                chroma[row + u32(i)] = vec2<f32>(biquad(&sr, c.x, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2),
                                                 biquad(&si, c.y, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2));
            }
        }
        // Mixing halves the amplitude; recover chroma units.
        let k = 2.0 / U.chromaLevel;
        for (var i = 0u; i < N; i++) { chroma[row + i] *= k; }
        return;
    }
    // Luma: zero-phase low-pass (two sections forward, then backward),
    // de-emphasis, and the noise canceller.
    var s = vec4<f32>(luma[row]);
    var s2 = vec4<f32>(luma[row]);
    for (var i = 0u; i < N; i++) {
        luma[row + i] = biquad(&s2, biquad(&s, luma[row + i], U.lb0, U.lb1, U.lb2, U.la1, U.la2),
                               U.l2b0, U.l2b1, U.l2b2, U.l2a1, U.l2a2);
    }
    s = vec4<f32>(luma[row + N - 1u]);
    s2 = s;
    for (var i = i32(N) - 1; i >= 0; i--) {
        luma[row + u32(i)] = biquad(&s2, biquad(&s, luma[row + u32(i)], U.lb0, U.lb1, U.lb2, U.la1, U.la2),
                                    U.l2b0, U.l2b1, U.l2b2, U.l2a1, U.l2a2);
    }
    var xp = luma[row];
    var yp = luma[row];
    var low = luma[row];
    var trend = xp;
    for (var i = 0u; i < N; i++) {
        let x = luma[row + i];
        var v = U.deB0 * x + U.deB1 * xp - U.deA1 * yp;
        xp = x;
        yp = v;
        if (U.detail > 0.0) {
            let z = v - trend;
            let b = KNEE * (1.0 + U.detail) - abs(z);
            let h = sign(z) * 0.5 * (sqrt(b * b + 4.0 * KNEE * abs(z)) - b);
            v = trend + h;
            trend += U.detailStep * h;
        }
        luma[row + i] = v;
        // The canceller's low-pass, forward.
        low += U.ncStep * (v - low);
        rf[row + i] = low;
    }
    // The canceller: what lies above its corner, clipped, comes off. (Its
    // low-pass runs both ways, as the luma filter does, so what it takes
    // from an edge it takes evenly from both sides.)
    low = rf[row + N - 1u];
    for (var i = i32(N) - 1; i >= 0; i--) {
        low += U.ncStep * (rf[row + u32(i)] - low);
        var v = luma[row + u32(i)];
        v -= clamp(v - low, -U.ncClip, U.ncClip) / (1.0 + U.detail);
        rf[row + u32(i)] = v;
    }
}

// ---- 6b: the comb filter ----
// Each line's color averaged with the line before through a one-line delay.
// The head's own color comes back the same on both; color picked up off a
// neighboring track (turned the other way when recorded) comes back
// reversed on alternate lines, and cancels.
@compute @workgroup_size(64)
fn vcr_comb(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x;
    let y = gid.y;
    if (i >= U.n || y >= U.rows) { return; }
    // Aperture correction follows the playback filters.
    let row = y * U.n;
    var v = rf[row + i];
    if (U.sharp != 0.0) {
        let left = i - min(i, U.sharpStep);
        let right = min(i + U.sharpStep, U.n - 1u);
        let side = 0.5 * (rf[row + left] + rf[row + right]);
        v += U.sharp * (v - side);
    }
    luma[row + i] = v;
    let prev = select(y, y - 1u, y > 0u);
    combed[y * U.n + i] = 0.5 * (chroma[y * U.n + i] + chroma[prev * U.n + i]);
}

// The detector checks the enclosing whole samples, the average only the
// centers inside the gate, in the same summation order.
@compute @workgroup_size(64)
fn vcr_burst(@builtin(global_invocation_id) gid: vec3<u32>) {
    let y = gid.x;
    if (y >= U.rows) { return; }
    let b0 = u32((BURST_S + 0.3) / U.dt);
    let b1 = min(U.n, u32((BURST_E - 0.3) / U.dt) + 1u);
    let row = y * U.n;
    let prev = select(y, y - 1u, y > 0u) * U.n;
    var b = vec2<f32>(0.0);
    var cnt = 0;
    var lost = false;
    for (var i = b0; i < b1; i++) {
        let u = (f32(i) + 0.5) * U.dt;
        if (u >= BURST_S + 0.3 && u < BURST_E - 0.3) { b += combed[row + i]; cnt++; }
        lost = lost || mag[row + i] > 0.5 || mag[prev + i] > 0.5;
    }
    burst[y] = b / f32(max(cnt, 1));
    color[y] = vec4<f32>(0.0, 0.0, 0.0, select(0.0, 1.0, lost));
}

// ---- 7: ACC, APC and color killer, down the field ----
// Take the short path across the phase wrap, including on reacquisition.
fn follow_burst(phase: f32, measured: f32, strength: f32) -> f32 {
    var delta = measured - phase;
    if (delta > 3.14159265) { delta -= TAU; }
    if (delta < -3.14159265) { delta += TAU; }
    var next = phase + (0.35 * strength) * delta;
    if (next > 3.14159265) { next -= TAU; }
    if (next < -3.14159265) { next += TAU; }
    return next;
}

@compute @workgroup_size(1)
fn vcr_acc(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x != 0u) { return; }
    let refb = BURST_DIR * U.burstAmp;
    let nominal = U.burstAmp;
    // Both time constants are measured in NTSC lines.
    let h = 262.5 / f32(U.linesPerField);
    let detectorTime = 2.25;
    let switchTime = 2.0;
    let detect = 1.0 - exp(-h / detectorTime);
    let fade = 1.0 - exp(-h / switchTime);
    var gain = 1.0;
    var phase = 0.0;
    var killer = 1.0;
    var level = -1.0;
    var held = 0.0;
    var envelope = 1.0;
    var on = true;
    for (var y = 0u; y < U.rows; y++) {
        let b = burst[y];
        let m = length(b);
        let ratio = m / nominal;
        // A shallow scratch can spoil a burst without tripping the
        // FM detector. Hold through short dips in the measured level.
        var lost = color[y].w > 0.5;
        if (!lost) {
            if (level < 0.0) { level = m; }
            lost = m < 0.6 * level;
            level += select(0.5, 0.12, lost) * (m - level);
        }
        if (!lost && ratio > 0.05) {
            let strength = min(1.0, (ratio - 0.05) / (0.16 - 0.05));
            let err = atan2(refb.x * b.y - refb.y * b.x, refb.x * b.x + refb.y * b.y);
            phase = follow_burst(phase, err, strength);
            // A strong return briefly overshoots until the peak
            // detector charges above its normal 20% headroom.
            let normal = gain + 0.3 * (nominal / m - gain);
            let stored = 1.0 / gain;
            let peak = stored + 0.75 * (ratio - 1.2 * stored);
            gain = clamp(min(normal, 1.0 / peak), 0.3, 20.0);
        }
        // After two missing lines the detector may discharge. A bad
        // key can never reestablish lock.
        held = select(0.0, held + h, lost);
        envelope += fade * (select(0.0, 1.0, on) - envelope);
        if (!lost || held > 2.0) {
            let sample = select(min(1.0, ratio), min(killer, ratio), lost);
            var alpha = detect;
            if (lost && held - h < 2.0) { alpha = 1.0 - exp(-(held - 2.0) / detectorTime); }
            killer += alpha * (sample - killer);
            let threshold = select(0.08, 0.05, on);
            if (select(killer > threshold, killer < threshold, on)) {
                // The switch moved partway through this row. Apply
                // the new bias only for the remaining time.
                let remaining = saturate((killer - sample) / (threshold - sample));
                let moved = 1.0 - pow(remaining, detectorTime / switchTime);
                envelope += select(moved, -moved, on);
                on = !on;
            }
        }
        let strength = gain * envelope;
        color[y] = vec4<f32>(cos(-phase), sin(-phase), select(strength, 0.0, strength < 1e-4), 0.0);
    }
}

// ---- 8: back to pixels ----
@compute @workgroup_size(64)
fn vcr_out(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (gid.x >= U.width || gid.y >= U.rows) { return; }
    let u0 = ACT_S + f32(gid.x) * U.usPerPixel;
    let n0 = i32(floor(u0 / U.dt));
    var n1 = max(n0 + 1, i32(floor((u0 + U.usPerPixel) / U.dt)));
    n1 = min(n1, i32(U.n));
    var ire = 0.0;
    var c = vec2<f32>(0.0);
    for (var i = n0; i < n1; i++) {
        ire += luma[gid.y * U.n + u32(i)];
        c += combed[gid.y * U.n + u32(i)];
    }
    let cnt = f32(n1 - n0);
    ire /= cnt;
    c /= cnt;
    let rc = color[gid.y];
    let iq = vec2<f32>(c.x * rc.x - c.y * rc.y, c.x * rc.y + c.y * rc.x) * rc.z;
    let yiq = vec3<f32>((ire - 7.5) / 92.5, iq.x, iq.y);
    textureStore(dst, vec2<i32>(gid.xy), vec4<f32>(clamp(yiq2rgb(yiq), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0));
}
