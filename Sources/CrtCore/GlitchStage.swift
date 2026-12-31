import Foundation
import Metal

/// GPU half of the glitch stage: draws the field the receiver simulation
/// says the TV displays. Three passes:
///
/// 1. `glitch_gate` (one thread per row): what the TV sees through the
///    burst and black-level gates, including when they slip onto picture.
/// 2. `glitch_chroma` (one thread): the color reference loop down the
///    rows — 3.58 MHz oscillator phase, ACC gain, color killer — the same
///    recurrence `ChromaReference` runs on the CPU — and the keyed DC clamp.
/// 3. `glitch_compose` (one thread per pixel): reads the signal each screen
///    pixel was scanned from — picture, blanking, sync pulses, line-21
///    caption data — then adds the ghost, hum and snow, and decodes color
///    against the row's reference.
///
/// With the VCR playing, `VcrStage` first plays the picture back from tape;
/// that is the picture the TV then receives.
///
/// Linear signal effects (ghost, hum, snow) are added after ntsc-rs has
/// decoded the picture. For a linear decoder that is exact, not an
/// approximation: decode(signal + ghost) = decode(signal) + decode(ghost),
/// and a decoded delayed copy is the picture shifted with its chroma rotated
/// by the subcarrier phase of the delay. Snow is added with the spectrum the
/// decoder would have given it.
///
/// A healthy set in lock reproduces its input exactly: every pixel samples
/// its own texel, and no color math runs.
public final class GlitchStage {

    private let device: MTLDevice
    private let gatePipeline: MTLComputePipelineState
    private let chromaPipeline: MTLComputePipelineState
    private let composePipeline: MTLComputePipelineState
    private let weavePipeline: MTLComputePipelineState
    private let snowTaps: MTLBuffer
    private let vcr: VcrStage
    private var vcrOutput: MTLTexture?

    public init(device: MTLDevice) throws {
        self.device = device
        let library = try device.makeLibrary(source: Self.metalSource, options: nil)
        func pipe(_ name: String) throws -> MTLComputePipelineState {
            guard let fn = library.makeFunction(name: name) else {
                throw NSError(domain: "GlitchStage", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "missing kernel \(name)"])
            }
            return try device.makeComputePipelineState(function: fn)
        }
        gatePipeline = try pipe("glitch_gate")
        chromaPipeline = try pipe("glitch_chroma")
        composePipeline = try pipe("glitch_compose")
        weavePipeline = try pipe("glitch_weave")
        guard let taps = Self.snowWeights.withUnsafeBytes({
            device.makeBuffer(bytes: $0.baseAddress!, length: $0.count, options: .storageModeShared)
        }) else {
            throw NSError(domain: "GlitchStage", code: 2,
                          userInfo: [NSLocalizedDescriptionKey: "Couldn't allocate receiver noise filters"])
        }
        snowTaps = taps
        vcr = try VcrStage(device: device)
    }

    // The decoded noise bands share one windowed sinc. Each band's source
    // runs at 2.5 samples per period of its cutoff frequency, independent
    // of the picture's resolution. The shader draws samples in Gaussian
    // pairs, so the table covers two sample intervals. Normalize by power
    // at every fractional position to preserve the receiver's RMS noise.
    private static let snowRate = 2.5
    private static let snowPhases = 256
    private static let snowPairs = 6
    private static let snowWeights: [Float] = {
        let radius = Double(snowPairs - 1)
        var table = [Float]()
        for p in 0..<snowPhases {
            let center = radius - 1 + (2 * Double(p) + 1) / Double(snowPhases)
            let taps = (0..<(2 * snowPairs)).map { k -> Double in
                let x = Double(k) - center
                guard abs(x) < radius else { return 0 }
                let a = 2 * Double.pi * x / snowRate
                let sinc = a == 0 ? 1 : sin(a) / a
                return sinc * (0.54 + 0.46 * cos(.pi * x / radius))
            }
            let rms = taps.reduce(0.0) { $0 + $1 * $1 }.squareRoot()
            table.append(contentsOf: taps.map { Float($0 / rms) })
        }
        return table
    }()

    /// Mirrors `GlitchU` in the shader: 4-byte scalars only, so the Swift
    /// and MSL layouts agree.
    private struct Uniforms {
        var width: UInt32, activeLines: UInt32, vbiLines: UInt32, totalLines: UInt32
        var preEqEnd: UInt32, vsyncEnd: UInt32, postEqEnd: UInt32, ccEnabled: UInt32
        // tvInput: 1 when the picture arrives as a signal through the
        // antenna socket (CompositeSignal); fieldNumber: fields since the
        // start, for the subcarrier's phase.
        var ccBits: UInt32, fieldIndex: UInt32, seed: UInt32, tvInput: UInt32
        var fieldNumber: UInt32, colorOnInit: UInt32
        var usPerPixel: Float, lineUS: Float, ghostLevel: Float, ghostDelay: Float
        var ghostCos: Float, ghostSin: Float, brightness: Float, pictureGain: Float
        var burstAmp: Float, chromaAlpha: Float, accGamma: Float, killerKappa: Float
        var phaseInit: Float, gainInit: Float, killerInit: Float, gateNoise: Float
        // The composite signal: a sample's length (µs), a sample's noise
        // for each IRE of noise in the video band, the color's strength
        // going into it, what the tuner leaves of everything at the
        // subcarrier, and how many samples before the pixel the filter
        // table is in use.
        var sampleUS: Float, sigNoise: Float, sigColor: Float, sigBurst: Float
        var sigBefore: Float, envelopeInit: Float, clampAlpha: Float, colorAlpha: Float
    }

    public func encode(into cb: MTLCommandBuffer,
                       input: MTLTexture,
                       output: MTLTexture,
                       plan: GlitchFieldPlan, old: MTLTexture? = nil, age: Float = 0) {
        let raster = plan.raster
        let rows = plan.rows
        guard rows.count == input.height, output.width == input.width,
              output.height == input.height, !rows.isEmpty else { return }
        let s = plan.settings
        let knobs = Knobs(s, raster: raster)
        let usPerPixel = NTSCTiming.activeLength / Double(input.width)
        let ghostDelay = s["ghost_delay"]
        // A delayed copy's chroma arrives 2π·fsc·τ late in phase.
        let ghostAngle = -2 * Double.pi * NTSCTiming.subcarrierMHz * ghostDelay
        func snap(_ v: Float, to target: Float) -> Float { abs(v - target) < 1e-6 ? target : v }

        // The picture as a composite signal: the set's two decode filters
        // (brightness, then color), the fine tuning folded in.
        let signal = CompositeSignal(s)
        let sigTaps = signal.signalTaps

        var u = Uniforms(
            width: UInt32(input.width), activeLines: UInt32(raster.activeLines),
            vbiLines: UInt32(raster.vbiLines), totalLines: UInt32(raster.totalLines),
            preEqEnd: UInt32(raster.preEqEnd), vsyncEnd: UInt32(raster.vsyncEnd),
            postEqEnd: UInt32(raster.postEqEnd), ccEnabled: s.flag("closed_captions") ? 1 : 0,
            ccBits: plan.ccBits, fieldIndex: plan.fieldIndex, seed: 0x9E3779B9,
            tvInput: signal.on ? 1 : 0,
            // (The plan's field index is the TV line its scan started on.)
            fieldNumber: UInt32((Double(plan.fieldIndex) / Double(max(1, raster.totalLines))).rounded()),
            colorOnInit: plan.colorOn ? 1 : 0,
            usPerPixel: Float(usPerPixel), lineUS: Float(NTSCTiming.line),
            ghostLevel: Float(s["ghost_level"]), ghostDelay: Float(ghostDelay),
            ghostCos: Float(cos(ghostAngle)), ghostSin: Float(sin(ghostAngle)),
            brightness: Float(min(1, max(0, s["brightness"]))),
            pictureGain: snap(plan.pictureGain, to: 1),
            burstAmp: Float(NTSCTiming.burstAmplitude * knobs.agc),
            chromaAlpha: Float(knobs.chromaAlpha), accGamma: Float(knobs.accGamma),
            killerKappa: Float(knobs.killerKappa),
            phaseInit: snap(plan.chromaPhase, to: 0), gainInit: snap(plan.chromaGain, to: 1),
            killerInit: snap(plan.killer, to: 1), gateNoise: 0.45,
            sampleUS: Float(CompositeSignal.sampleUS), sigNoise: Float(CompositeSignal.noisePerSample),
            sigColor: Float(signal.colorInSignal), sigBurst: Float(signal.burstGain),
            sigBefore: Float(signal.tapsBefore), envelopeInit: snap(plan.colorEnvelope, to: 1),
            clampAlpha: Float(knobs.clampAlpha), colorAlpha: Float(knobs.colorAlpha))

        let rowBytes = rows.count * MemoryLayout<GlitchRow>.stride
        guard let rowBuf = rows.withUnsafeBytes({ device.makeBuffer(bytes: $0.baseAddress!, length: rowBytes,
                                                                    options: .storageModeShared) }),
              let gateBuf = device.makeBuffer(length: (rows.count + 1) * 16, options: .storageModePrivate),
              let colorBuf = device.makeBuffer(length: rows.count * 16, options: .storageModePrivate),
              let tapBuf = sigTaps.withUnsafeBytes({ device.makeBuffer(bytes: $0.baseAddress!, length: $0.count,
                                                                       options: .storageModeShared) })
        else { return }
        // The VCR plays the picture from tape first; the TV receives that.
        var picture = input
        if let vcrPlan = plan.vcr, let tex = vcrTexture(like: input) {
            vcr.encode(into: cb, input: input, output: tex, plan: vcrPlan, settings: s,
                       raster: raster, fieldIndex: plan.fieldIndex, old: old, age: age)
            picture = tex
        }

        guard let enc = cb.makeComputeCommandEncoder() else { return }

        enc.setComputePipelineState(gatePipeline)
        enc.setBuffer(rowBuf, offset: 0, index: 0)
        enc.setBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 1)
        enc.setBuffer(gateBuf, offset: 0, index: 2)
        enc.setTexture(picture, index: 0)
        let rowThreads = MTLSize(width: rows.count, height: 1, depth: 1)
        let rowGroup = MTLSize(width: min(64, gatePipeline.maxTotalThreadsPerThreadgroup), height: 1, depth: 1)
        enc.dispatchThreads(rowThreads, threadsPerThreadgroup: rowGroup)

        enc.setComputePipelineState(chromaPipeline)
        enc.setBuffer(gateBuf, offset: 0, index: 0)
        enc.setBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 1)
        enc.setBuffer(colorBuf, offset: 0, index: 2)
        enc.dispatchThreads(MTLSize(width: 1, height: 1, depth: 1),
                            threadsPerThreadgroup: MTLSize(width: 1, height: 1, depth: 1))

        enc.setComputePipelineState(composePipeline)
        enc.setBuffer(rowBuf, offset: 0, index: 0)
        enc.setBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 1)
        enc.setBuffer(colorBuf, offset: 0, index: 2)
        enc.setBuffer(tapBuf, offset: 0, index: 3)
        enc.setBuffer(snowTaps, offset: 0, index: 5)
        enc.setTexture(picture, index: 0)
        enc.setTexture(output, index: 1)
        let w = composePipeline.threadExecutionWidth
        let h = max(1, composePipeline.maxTotalThreadsPerThreadgroup / w)
        enc.dispatchThreads(MTLSize(width: input.width, height: input.height, depth: 1),
                            threadsPerThreadgroup: MTLSize(width: w, height: h, depth: 1))
        enc.endEncoding()
    }

    /// Weave two fields into one frame, as an interlaced picture holds
    /// them: `field`'s rows of parity `rows` (0: even, 1: odd) replace
    /// `output`'s.
    public func weave(into cb: MTLCommandBuffer, field: MTLTexture, output: MTLTexture, rows parity: UInt32) {
        guard field.width == output.width, field.height == output.height,
              let enc = cb.makeComputeCommandEncoder() else { return }
        var p = parity & 1
        enc.setComputePipelineState(weavePipeline)
        enc.setBytes(&p, length: 4, index: 0)
        enc.setTexture(field, index: 0)
        enc.setTexture(output, index: 1)
        let w = weavePipeline.threadExecutionWidth
        let h = max(1, weavePipeline.maxTotalThreadsPerThreadgroup / w)
        enc.dispatchThreads(MTLSize(width: output.width, height: output.height, depth: 1),
                            threadsPerThreadgroup: MTLSize(width: w, height: h, depth: 1))
        enc.endEncoding()
    }

    private func vcrTexture(like input: MTLTexture) -> MTLTexture? {
        if let t = vcrOutput, t.width == input.width, t.height == input.height { return t }
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba16Float, width: input.width,
                                                         height: input.height, mipmapped: false)
        d.usage = [.shaderRead, .shaderWrite]
        d.storageMode = .private
        vcrOutput = device.makeTexture(descriptor: d)
        return vcrOutput
    }

    static let metalSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct GlitchU {
        uint width, activeLines, vbiLines, totalLines;
        uint preEqEnd, vsyncEnd, postEqEnd, ccEnabled;
        uint ccBits, fieldIndex, seed, tvInput;
        uint fieldNumber, colorOnInit;
        float usPerPixel, lineUS, ghostLevel, ghostDelay;
        float ghostCos, ghostSin, brightness, pictureGain;
        float burstAmp, chromaAlpha, accGamma, killerKappa;
        float phaseInit, gainInit, killerInit, gateNoise;
        float sampleUS, sigNoise, sigColor, sigBurst;
        float sigBefore, envelopeInit, clampAlpha, colorAlpha;
    };
    struct Row {
        float u0; int fieldLine; float lenPrev; float lenCur; float lenNext;
        float noiseIRE; float humIRE; float burstScale;
        float porchNoiseIRE; float gateShift; float pad1; float pad2;
    };

    constant float SYNC_END = \(NTSCTiming.sync);
    constant float SYNC_HALF = \(NTSCTiming.syncHalfEdge);
    constant float BLANK_EDGE = \(NTSCTiming.blankingEdge);
    constant float BURST_S = \(NTSCTiming.burstStart);
    constant float BURST_E = \(NTSCTiming.burstEnd);
    constant float BURST_HALF = \(NTSCTiming.burstHalfEdge);
    constant float GATE_S = \(NTSCTiming.gateStart);
    constant float GATE_E = \(NTSCTiming.gateEnd);
    constant float ACT_S = \(NTSCTiming.activeStart);
    constant float ACT_L = \(NTSCTiming.activeLength);
    constant float EQ_PULSE = \(NTSCTiming.equalizingPulse);
    constant float BROAD = \(NTSCTiming.broadPulse);
    constant float2 BURST_DIR = float2(0.5446390350, -0.8386705679);

    // ---- color space (NTSC Y'IQ on the gamma-encoded picture) ----
    inline float3 rgb2yiq(float3 c) {
        return float3(0.299 * c.r + 0.587 * c.g + 0.114 * c.b,
                      0.596 * c.r - 0.274 * c.g - 0.322 * c.b,
                      0.211 * c.r - 0.523 * c.g + 0.312 * c.b);
    }
    inline float3 yiq2rgb(float3 y) {
        return float3(y.x + 0.9561706854 * y.y + 0.6214325663 * y.z,
                      y.x - 0.2726886023 * y.y - 0.6468132370 * y.z,
                      y.x - 1.1037440822 * y.y + 1.7006230947 * y.z);
    }
    inline float ire2y(float ire) { return (ire - 7.5) / 92.5; }

    // ---- deterministic noise ----
    inline uint hash4(uint a, uint b, uint c, uint d) {
        uint h = a * 0x8DA6B343u ^ b * 0xD8163841u ^ c * 0xCB1AB31Fu ^ d * 0x165667B1u;
        h ^= h >> 15; h *= 0x2C1B3C6Du; h ^= h >> 12; h *= 0x297A2D39u; h ^= h >> 15;
        return h;
    }
    inline float uni(uint a, uint b, uint c, uint d) {
        return (float(hash4(a, b, c, d) >> 8) + 0.5) * (1.0 / 16777216.0);
    }
    inline float gauss(uint a, uint b, uint c, uint d) {
        float u1 = uni(a, b, c, d);
        float u2 = uni(a ^ 0x5bd1e995u, b, c, d + 7u);
        return sqrt(-2.0 * log(u1)) * cos(6.2831853 * u2);
    }

    // Sample the same band-limited random waveform at any output width.
    // Both outputs of each Box-Muller draw contribute to the filter.
    inline float snowBand(device const float2* taps, uint seed, uint field, uint row,
                          float us, float cutoffMHz) {
        const uint pairs = \(snowPairs)u;
        const uint phases = \(snowPhases)u;
        float pos = us * (cutoffMHz * \(snowRate) * 0.5);
        uint base = uint(pos);
        uint offset = uint(fract(pos) * float(phases)) * pairs;
        float sum = 0.0;
        for (uint k = 0; k < pairs; k++) {
            float u1 = uni(seed, field, base + k, row);
            float u2 = uni(seed ^ 0x5bd1e995u, field, base + k, row + 7u);
            float c;
            float s = sincos(6.2831853 * u2, c);
            sum += sqrt(-2.0 * log(u1)) * dot(taps[offset + k], float2(c, s));
        }
        return sum;
    }

    // ---- where in the signal a moment of a TV line falls ----
    struct Loc { int line; float u; };
    inline Loc locate(Row rw, float u, uint L) {
        int line = rw.fieldLine;
        // Put both halves of the leading edge on the same line even
        // when the tape shortens or lengthens the preceding line.
        if (u < -SYNC_HALF) { u += rw.lenPrev; line -= 1; }
        else if (u >= rw.lenCur - SYNC_HALF) {
            u -= rw.lenCur; line += 1;
            if (u >= rw.lenNext - SYNC_HALF) { u -= rw.lenNext; line += 1; }
        }
        int iL = int(L);
        line = ((line % iL) + iL) % iL;
        return { line, u };
    }

    // Line 21: 7 cycles of clock run-in at 503.5 kHz, then 19 bits.
    inline float captionIRE(float u, uint bits) {
        float t = u - 10.5;
        const float period = 1.986;
        if (t < 0.0) return 0.0;
        if (t < 7.0 * period) return 25.0 - 25.0 * cos(6.2831853 * t / period);
        float b = (t - 7.0 * period) / period;
        int k = int(floor(b));
        if (k < 0 || k >= 19) return 0.0;
        float on = float((bits >> uint(k)) & 1u);
        float prev = k > 0 ? float((bits >> uint(k - 1)) & 1u) : 0.0;
        float edge = smoothstep(0.0, 0.25, b - float(k));
        return 50.0 * mix(prev, on, edge);
    }

    inline float syncIRE(float u, float duration) {
        return -40.0 * smoothstep(-SYNC_HALF, SYNC_HALF, min(u, duration - u));
    }

    // What the signal carries at (line, u): returns Y'IQ on the decoder's
    // scale, and the raw texel + exactness flag when it is a picture pixel.
    struct Sig { float3 yiq; float3 rgb; bool picture; bool exact; };
    inline Sig signalAt(texture2d<float, access::read> src, constant GlitchU& U, int line, float u) {
        Sig s; s.picture = false; s.exact = false; s.rgb = float3(0.0);
        int vbi = int(U.vbiLines);
        float halfLine = U.lineUS * 0.5;
        if (line < vbi) {
            float ire;
            if (line < int(U.postEqEnd)) {
                bool broad = line >= int(U.preEqEnd) && line < int(U.vsyncEnd);
                float t = u >= halfLine - SYNC_HALF ? u - halfLine : u;
                ire = syncIRE(t, broad ? BROAD : EQ_PULSE);
            } else {
                ire = syncIRE(u, SYNC_END);
                if (line == vbi - 1 && U.ccEnabled != 0u && u >= ACT_S && u < ACT_S + ACT_L)
                    ire = captionIRE(u, U.ccBits);
            }
            s.yiq = float3(ire2y(ire), 0.0, 0.0);
            return s;
        }
        // The supplied raster spans the full-level picture. Let the
        // transition to blanking occupy the guard time outside it.
        float margin = min(u - ACT_S, ACT_S + ACT_L - u);
        if (margin <= -BLANK_EDGE) {
            s.yiq = float3(ire2y(syncIRE(u, SYNC_END)), 0.0, 0.0);
            return s;
        }
        int row = line - vbi;
        float xs = (u - ACT_S) / U.usPerPixel - 0.5;
        float x0 = floor(xs);
        float f = xs - x0;
        int w = int(U.width);
        int ix = int(x0);
        if (f < 1e-3 || f > 1.0 - 1e-3) {
            int xi = clamp(f < 0.5 ? ix : ix + 1, 0, w - 1);
            s.rgb = src.read(uint2(uint(xi), uint(row))).rgb;
            s.exact = true;
        } else {
            float3 a = src.read(uint2(uint(clamp(ix, 0, w - 1)), uint(row))).rgb;
            float3 b = src.read(uint2(uint(clamp(ix + 1, 0, w - 1)), uint(row))).rgb;
            s.rgb = mix(a, b, f);
        }
        s.picture = true;
        s.yiq = rgb2yiq(s.rgb);
        if (margin < 0.0) {
            float envelope = smoothstep(-BLANK_EDGE, 0.0f, margin);
            s.yiq = mix(float3(ire2y(0.0), 0.0, 0.0), s.yiq, envelope);
            s.exact = false;
        }
        return s;
    }

    // ---- the picture as a composite signal (CompositeSignal.swift) ----
    constant int SIG_AFTER = \(CompositeSignal.tapRadius);      // the filter table's reach after the pixel
    constant int SIG_LEFT = \(CompositeSignal.tapLeft);         // and before it, at its longest
    constant int SIG_SPAN = \(CompositeSignal.tapSpan);
    constant int SIG_CYCLE = \(CompositeSignal.samplesPerCycle); // samples in a subcarrier cycle

    // The signal at time t (µs) on a line, in its two parts: the
    // brightness there, and the color (at the Color knob's strength) on
    // the subcarrier, whose phase there is cs (cos, sin). A pixel is a
    // hard-edged bar of video — the whole of it is its center's value.
    inline float2 compositeAt(texture2d<float, access::read> src, constant GlitchU& U,
                              int line, float t, float2 cs) {
        float xs = (t - ACT_S) / U.usPerPixel;
        if (xs >= 0.0 && xs < float(U.width)) t = ACT_S + (floor(xs) + 0.5) * U.usPerPixel;
        Sig g = signalAt(src, U, line, t);
        return float2(g.yiq.x, U.sigColor * (g.yiq.y * cs.x + g.yiq.z * cs.y));
    }

    // What the set makes of the signal around time u on a line: brightness
    // is the signal low-passed under the subcarrier, color the signal
    // against the subcarrier's two phases, low-passed. The table gives each
    // sample's four weights (CompositeSignal.signalTaps): the signal's
    // color part has the tuner's smear in its two. `noise` is the tuner's
    // and the antenna's, per sample; the ghost is the same signal again,
    // later (its subcarrier that much behind). Off its channel the tuner
    // passes less of everything at the subcarrier (U.sigBurst) — the color,
    // and the part of the brightness the set takes for color — but not of
    // the noise that comes after it.
    inline float3 decodeComposite(texture2d<float, access::read> src, constant GlitchU& U,
                                  device const float* taps, float noise, int line, float u) {
        int n0 = int(floor(u / U.sampleUS));
        // The subcarrier steps a third of a cycle a line and a field.
        float base = 6.2831853 * float((line + int(U.fieldNumber % 3u)) % 3) / 3.0;
        float2 phase[6];
        for (int k = 0; k < SIG_CYCLE; k++) {
            float a = base + 6.2831853 * float(k) / float(SIG_CYCLE);
            phase[k] = float2(cos(a), sin(a));
        }
        int L = int(U.totalLines);
        float3 sum = float3(0.0);
        for (int m = -int(U.sigBefore); m <= SIG_AFTER; m++) {
            int n = n0 + m;
            float t = (float(n) + 0.5) * U.sampleUS;
            float2 cs = phase[((n % SIG_CYCLE) + SIG_CYCLE) % SIG_CYCLE];
            float2 c = compositeAt(src, U, line, t, cs);
            if (U.ghostLevel != 0.0) {
                float tg = t - U.ghostDelay;
                int gl = line;
                if (tg < -SYNC_HALF) { tg += U.lineUS; gl = (gl - 1 + L) % L; }
                float2 gcs = float2(cs.x * U.ghostCos - cs.y * U.ghostSin,
                                    cs.y * U.ghostCos + cs.x * U.ghostSin);
                // The ghost adds the signal's variation about blanking.
                float2 g = compositeAt(src, U, gl, tg, gcs);
                c += U.ghostLevel * float2(g.x - ire2y(0.0), g.y);
            }
            float nz = noise > 0.0 ? noise * gauss(U.seed ^ 0x51ab3u, U.fieldIndex, uint(n), uint(line)) : 0.0;
            int i = m + SIG_LEFT;
            float lumaY = taps[i], chromaY = taps[i + SIG_SPAN];
            float lumaC = taps[i + 2 * SIG_SPAN], chromaC = taps[i + 3 * SIG_SPAN];
            sum.x += (c.x + nz) * lumaY + U.sigBurst * c.y * lumaC;
            sum.yz += 2.0 * cs * (U.sigBurst * (c.x * chromaY + c.y * chromaC) + nz * chromaY);
        }
        return sum;
    }

    // ---- pass 1: the burst and black-level gates ----
    // The clamp samples luma just after burst. Its key follows the same
    // sync loop as the burst gate. A timing jump or a reflection can bring
    // sync or picture into this normally quiet interval. Hold the previous
    // charge through the vertical sync train, which has no back porch.
    inline float2 backPorch(texture2d<float, access::read> src, constant GlitchU& U, Row rw, uint y) {
        const float width = \(Float(ReceiverSimulator.porchWidth));
        const float key = \(Float(ReceiverSimulator.porchCenter));
        float t = rw.u0 + rw.gateShift + key;
        Loc center = locate(rw, t, U.totalLines);
        if (center.line < int(U.postEqEnd)) return float2(0.0);
        // Coincidence detector: the fraction of the expected horizontal
        // sync pulse present under its gate. Without overlap, release to
        // nominal bias instead of clamping on active video for a whole tear.
        float overlap = saturate(1.0 - abs(center.u - key) / SYNC_END);
        if (overlap == 0.0) return float2(0.0, U.clampAlpha);
        float ire = 0.0;
        if (U.ghostLevel != 0.0 || center.u < SYNC_END + SYNC_HALF + 0.5 * width ||
            center.u > ACT_S - BLANK_EDGE - 0.5 * width) {
            const int N = 12;
            float sum = 0.0;
            for (int i = 0; i < N; i++) {
                float u = t + ((float(i) + 0.5) / float(N) - 0.5) * width;
                Loc l = locate(rw, u, U.totalLines);
                sum += signalAt(src, U, l.line, l.u).yiq.x - ire2y(0.0);
                if (U.ghostLevel != 0.0) {
                    Loc g = locate(rw, u - U.ghostDelay, U.totalLines);
                    sum += U.ghostLevel * (signalAt(src, U, g.line, g.u).yiq.x - ire2y(0.0));
                }
            }
            ire = sum * (92.5 / float(N)) * U.pictureGain;
        }
        // A boxcar aperture of duration T averages roughly 2BT independent
        // noise samples in the 4.2 MHz band. No extra noise on a clean line.
        if (rw.porchNoiseIRE > 0.0)
            ire += rw.porchNoiseIRE * rsqrt(2.0 * 4.2 * width) * gauss(U.seed, U.fieldIndex, y, 103u);
        // Limit the clamp's correction range to half the sync excursion so
        // a missing reference cannot drive the entire picture to cutoff.
        return float2(overlap * clamp(ire, -20.0, 20.0), U.clampAlpha);
    }

    kernel void glitch_gate(device const Row* rows [[buffer(0)]],
                            constant GlitchU& U [[buffer(1)]],
                            device float4* gate [[buffer(2)]],
                            texture2d<float, access::read> src [[texture(0)]],
                            uint y [[thread_position_in_grid]])
    {
        if (y >= U.activeLines) return;
        Row rw = rows[y];
        float2 g = float2(0.0);
        const int N = \(NTSCTiming.gateSamples);
        for (int i = 0; i < N; i++) {
            float u = rw.u0 + rw.gateShift + GATE_S + (float(i) + 0.5) / float(N) * (GATE_E - GATE_S);
            Loc l = locate(rw, u, U.totalLines);
            float d = min(l.u - BURST_S, BURST_E - l.u);
            if (l.line >= int(U.postEqEnd) && d > -BURST_HALF) {
                g += BURST_DIR * U.burstAmp * rw.burstScale * smoothstep(-BURST_HALF, BURST_HALF, d);
            } else if (l.line >= int(U.vbiLines) && l.u > ACT_S - BLANK_EDGE && l.u < ACT_S + ACT_L + BLANK_EDGE) {
                Sig s = signalAt(src, U, l.line, l.u);
                g += s.yiq.yz * U.pictureGain;
            }
        }
        // A centered gate integrates the full burst, including both ramps.
        g *= (GATE_E - GATE_S) / ((BURST_E - BURST_S) * float(N));
        float n = rw.noiseIRE / 92.5 * U.gateNoise;
        if (n > 0.0) {
            g += float2(gauss(U.seed, U.fieldIndex, y, 101u), gauss(U.seed, U.fieldIndex, y, 102u)) * n;
        }
        gate[y] = float4(g, backPorch(src, U, rw, y));
        if (y == 0 && U.ghostLevel != 0.0) {
            // A steady echo of sync is already present on the blank
            // lines above the picture. Sample that bias once so it
            // doesn't have to build up again on the first visible rows.
            Row blank = {};
            blank.fieldLine = int(U.vbiLines) - 1;
            blank.lenPrev = blank.lenCur = blank.lenNext = U.lineUS;
            gate[U.activeLines] = float4(0.0, 0.0, backPorch(src, U, blank, y));
        }
    }

    // ---- pass 2: the color reference loop, top to bottom ----
    kernel void glitch_chroma(device const float4* gate [[buffer(0)]],
                              constant GlitchU& U [[buffer(1)]],
                              device float4* color [[buffer(2)]],
                              uint tid [[thread_position_in_grid]])
    {
        if (tid != 0u) return;
        float phase = U.phaseInit, gain = U.gainInit, killer = U.killerInit;
        float envelope = U.envelopeInit;
        bool on = U.colorOnInit != 0u;
        float b0 = 0.2162162162;                           // 20 IRE burst
        // Charge during the key, hold through active video. A positive
        // error makes this line darker, then fades over subsequent keys.
        float referenceIRE = U.ghostLevel != 0.0 ? gate[U.activeLines].z : 0.0;
        for (uint y = 0; y < U.activeLines; y++) {
            referenceIRE += gate[y].w * (gate[y].z - referenceIRE);
            float2 g = gate[y].xy;
            float mag = length(g);
            float c = cos(-phase), s = sin(-phase);
            float2 r = float2(g.x * c - g.y * s, g.x * s + g.y * c);
            float d = dot(r, BURST_DIR);
            float x = BURST_DIR.x * r.y - BURST_DIR.y * r.x;
            if (mag > 0.0) phase += U.chromaAlpha * min(1.0, mag / b0) * atan2(x, d);
            float c2 = cos(-phase), s2 = sin(-phase);
            float inPhase = dot(float2(g.x * c2 - g.y * s2, g.x * s2 + g.y * c2), BURST_DIR);
            // As in ChromaReference.step during blanking, track coherent
            // amplitude independently of the slower color-killer decision.
            float level = inPhase / b0;
            if (level > 0.3) {
                float stored = 1.0 / gain;
                float alpha = level > stored ? U.colorAlpha : U.accGamma;
                gain = clamp(1.0 / (stored + alpha * (level - stored)), 0.3, 3.0);
            } else if (!on) {
                gain += U.accGamma * (1.0 - gain);
            }
            killer += U.killerKappa * (clamp(level, -1.0, 1.0) - killer);
            if (on && killer < 0.3) on = false;
            else if (!on && killer > 0.5) on = true;
            envelope += U.colorAlpha * ((on ? 1.0 : 0.0) - envelope);
            float ph = fabs(phase) < 1e-4 ? 0.0 : phase;
            float gn = gain * envelope;
            if (fabs(gn - 1.0) < 1e-4) gn = 1.0;
            color[y] = float4(cos(-ph), sin(-ph), gn < 1e-4 ? 0.0 : gn, referenceIRE);
        }
    }

    // ---- pass 3: compose the screen ----
    kernel void glitch_compose(device const Row* rows [[buffer(0)]],
                               constant GlitchU& U [[buffer(1)]],
                               device const float4* color [[buffer(2)]],
                               device const float* sigTaps [[buffer(3)]],
                               device const float2* snowTaps [[buffer(5)]],
                               texture2d<float, access::read> src [[texture(0)]],
                               texture2d<float, access::write> dst [[texture(1)]],
                               uint2 gid [[thread_position_in_grid]])
    {
        if (gid.x >= U.width || gid.y >= U.activeLines) return;
        Row rw = rows[gid.y];
        float4 rc = color[gid.y];
        float u = rw.u0 + ACT_S + (float(gid.x) + 0.5) * U.usPerPixel;
        Loc l = locate(rw, u, U.totalLines);

        Sig s = signalAt(src, U, l.line, l.u);
        bool plain = s.picture && s.exact && U.tvInput == 0u
            && U.ghostLevel == 0.0 && rw.noiseIRE == 0.0 && rw.humIRE == 0.0
            && U.pictureGain == 1.0 && U.brightness == 0.0
            && rc.x == 1.0 && rc.y == 0.0 && rc.z == 1.0 && rc.w == 0.0;
        if (plain) { dst.write(float4(s.rgb, 1.0), gid); return; }

        float3 yiq = s.yiq;

        // The picture as a composite signal, decoded as the set would:
        // the ghost and the snow are in the signal, so they are not added
        // again below. (Sync and blanking carry no color: they stay as
        // they are.)
        bool composite = U.tvInput != 0u && s.picture;
        if (composite)
            yiq = decodeComposite(src, U, sigTaps, rw.noiseIRE / 92.5 * U.sigNoise, l.line, l.u);

        // Multipath: the same signal again, later, possibly inverted.
        if (U.ghostLevel != 0.0 && !composite) {
            Loc echo = locate(rw, u - U.ghostDelay, U.totalLines);
            Sig g = signalAt(src, U, echo.line, echo.u);
            float2 iq = float2(g.yiq.y * U.ghostCos - g.yiq.z * U.ghostSin,
                               g.yiq.y * U.ghostSin + g.yiq.z * U.ghostCos);
            // The ghost adds the signal's variation about blanking.
            yiq.x += U.ghostLevel * (g.yiq.x - ire2y(0.0));
            yiq.yz += U.ghostLevel * iq;
        }

        // AGC running out of gain: everything shrinks toward blanking.
        if (U.pictureGain != 1.0) {
            float ire = 7.5 + 92.5 * yiq.x;
            yiq.x = ire2y(ire * U.pictureGain);
            yiq.yz *= U.pictureGain;
        }

        yiq.x += (rw.humIRE - rc.w) / 92.5;

        // The tuner already filtered the noise in a composite picture.
        // On a direct input give each decoded band its own bandwidth
        // (MHz) and share of the noise power, leaving picture detail alone.
        if (rw.noiseIRE > 0.0 && !composite) {
            float n = rw.noiseIRE / 92.5;
            float us = (float(gid.x) + 0.5) * U.usPerPixel;
            yiq.x += snowBand(snowTaps, U.seed, U.fieldIndex, gid.y, us, 4.2) * n;
            yiq.y += snowBand(snowTaps, U.seed ^ 0x1234u, U.fieldIndex, gid.y, us, 1.3) * n * 0.35;
            yiq.z += snowBand(snowTaps, U.seed ^ 0x4321u, U.fieldIndex, gid.y, us, 0.6) * n * 0.25;
        }

        // Decode chroma against the row's reference: a phase error rotates
        // it, ACC scales it, the killer removes it.
        float2 iq = float2(yiq.y * rc.x - yiq.z * rc.y, yiq.y * rc.y + yiq.z * rc.x) * rc.z;
        yiq.y = iq.x; yiq.z = iq.y;

        // Brightness lowers the tube's cutoff: blanking (0 IRE) and sync
        // (−40) become visible as the black level drops below them.
        if (U.brightness > 0.0) {
            float cutoff = 7.5 - 47.5 * U.brightness;
            float ire = 7.5 + 92.5 * yiq.x;
            yiq.x = (ire - cutoff) / (100.0 - cutoff);
            yiq.yz *= 92.5 / (100.0 - cutoff);
        }

        float3 rgb = clamp(yiq2rgb(yiq), 0.0, 1.0);
        dst.write(float4(rgb, 1.0), gid);
    }

    // ---- two fields in one frame: the other field's rows ----
    kernel void glitch_weave(constant uint& parity [[buffer(0)]],
                             texture2d<float, access::read> src [[texture(0)]],
                             texture2d<float, access::write> dst [[texture(1)]],
                             uint2 gid [[thread_position_in_grid]])
    {
        if (gid.x >= dst.get_width() || gid.y >= dst.get_height() || (gid.y & 1u) != parity) return;
        dst.write(src.read(gid), gid);
    }
    """
}
