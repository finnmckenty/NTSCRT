import Foundation
import Metal

/// The VHS signal path the VCR simulation runs, at 8× the color subcarrier
/// (28.6 MHz, 1820 samples a line). Numbers are NTSC VHS SP: IEC 774-1 and
/// the parameters vhs-decode decodes real tapes with.
public enum VcrChannel {
    /// Samples per µs.
    public static let sampleRate = 8 * NTSCTiming.subcarrierMHz
    public static let samplesPerLine = 1820
    /// The tape is looked up once per segment of this many samples (0.56 µs,
    /// 3.2 µm of track) and interpolated between.
    public static let segment = 16
    public static var segments: Int { (samplesPerLine + segment - 1) / segment }

    /// Luminance FM: sync tip 3.4 MHz, peak white 4.4 MHz (140 IRE per MHz).
    public static let syncTipMHz = 3.4
    public static let mhzPerIRE = 1.0 / 140
    /// Color-under: 40 × the line rate, 629.37 kHz.
    public static let colorUnderMHz = 40 / NTSCTiming.line
    /// Color-under amplitude per unit of chroma (decoder scale), the FM
    /// carrier being 1: it is recorded well below the FM, which biases it.
    public static let chromaLevel: Float = 0.55
    /// Head and preamp noise per sample, against a carrier of 1: about 34 dB
    /// carrier-to-noise across the FM band, which demodulates to the 44 dB
    /// luma signal-to-noise of a good new tape in SP (measured: crt-vcr-probe
    /// with CRT_VCR_MEASURE on flat gray).
    public static let noise: Float = 0.022
    /// Main emphasis (IEC 774-1): a shelf with a 1.3 µs time constant and a
    /// gain of 5 (14 dB) — zero at 122 kHz, pole at 612 kHz.
    static let emphasisZeroMHz = 1 / (2 * Double.pi * 1.3)
    static let emphasisPoleMHz = 5 / (2 * Double.pi * 1.3)
    /// Half of a 61-tap Hamming-windowed sinc, center first. Keeps Y
    /// aligned with color. Otherwise fine detail generates FM sidebands
    /// that land on the tape's color-under carrier.
    static let recordTaps: [Float] = {
        let f = TapeSystem.vhs.recordMHz / sampleRate
        let a = (0...30).map { i -> Double in
            let x = Double.pi * Double(i)
            return (i == 0 ? 2 * f : sin(2 * f * x) / x) * (0.54 + 0.46 * cos(x / 30))
        }
        let gain = 2 * a.reduce(0, +) - a[0]
        return a.map { Float($0 / gain) }
    }()
    /// Recorded FM is clipped at these levels after emphasis (IRE).
    static let whiteClipIRE: Float = 226, darkClipIRE: Float = -82
    /// The FM band's analytic band-pass, and the demodulated luma low-pass:
    /// fourth-order Butterworth run both ways, 3 dB down at 2.4 MHz and
    /// 20 dB down at the color subcarrier — a deck's carrier filter is
    /// steep, so what an FM demodulator's noise has most of (it rises with
    /// frequency) goes with the carrier, and none of it lands on the TV's
    /// color.
    static let fmBandMHz = (1.3, 6.6)
    static let lumaMHz = 2.7
    static let lumaQ = (0.5411961, 1.3065630)
    /// The playback noise canceller every VHS deck has after de-emphasis:
    /// whatever of the picture lies above `cancellerMHz` (3 dB down there:
    /// a one-pole low-pass run both ways, 0.6436 of each pass's corner) and
    /// within ±`cancellerIRE` is taken for noise and subtracted. Fine grain
    /// goes from flat areas, and so does the faintest fine detail; anything
    /// larger keeps all but that sliver. Its level is a choice in the range
    /// decks used (a few percent of the picture).
    static let cancellerMHz = 0.9
    static let cancellerIRE: Float = 1.5
    static let chromaMHz = 0.55
    /// The Sharpness control's delay either side, samples: half a cycle at
    /// four fifths of the luma band's edge, where its boost (or cut) peaks
    /// (2.0 MHz).
    static func sharpnessStep(lumaMHz: Double = lumaMHz) -> Int { Int((sampleRate / (2 * 0.8 * lumaMHz)).rounded()) }
    /// Time constant of the dropout detector's envelope follower, in µs.
    /// A deep loss can last over a microsecond before detection. The FM
    /// path's relative delay recovers part of that time at the switch.
    static let dropoutDetectorUS = 0.9

    /// Spacing-loss filters: a bank over spacing 0–4 µm (square-root steps),
    /// each the spacing loss's Cauchy kernel (exp(−2π d/λ) in frequency)
    /// convolved with the head gap's aperture.
    static let levels = 64
    static let reach = 40
    static let maxSpacing: Float = 4

    /// Carrier-to-noise across the format's FM band (VHS: 1.3–6.6 MHz) with
    /// a carrier of 1.
    public static func carrierToNoiseDB(_ system: TapeSystem = .vhs) -> Double {
        let band = (system.fmBandMHz.1 - system.fmBandMHz.0) / (sampleRate / 2)
        return 10 * log10(0.5 / (Double(system.noise * system.noise) * band))
    }

    /// The playback amplitude of a carrier at `mhz` after spacing `d` µm and
    /// a gap of `gap` µm (relative to an ideal head on new tape), the head
    /// crossing the tape at `speed` m/s. (2π·d·f/v nepers of spacing loss
    /// for d in µm and f in MHz.)
    public static func channelGain(mhz: Double, spacing d: Double, gap: Double,
                                   speed: Double = TapeGeometry.writingSpeed) -> Double {
        let loss = exp(-2 * Double.pi / speed * d * mhz)
        let x = Double.pi * gap * mhz / speed
        return loss * (x < 1e-6 ? 1 : abs(sin(x) / x))
    }

    /// Filter bank for one head: `levels` kernels of 2·reach+1 taps.
    static func bank(gap: Float, speed: Double = TapeGeometry.writingSpeed, fineness: Double = 1) -> [Float] {
        let taps = 2 * reach + 1
        var out = [Float](repeating: 0, count: levels * taps)
        // Kernel widths in samples: the Cauchy half-width for spacing d is
        // d·(2π/v)/(2π) µs; the gap is g/v µs wide.
        let perUS = sampleRate
        let half = max(0.5, Double(gap) / speed * perUS / 2)
        for i in 0..<levels {
            let t = Double(i) / Double(levels - 1)
            let d = Double(maxSpacing) * t * t
            let c = max(1e-4, d * fineness / speed * perUS)
            for k in -reach...reach {
                let kd = Double(k)
                let w = (atan((kd + half) / c) - atan((kd - half) / c)) / (2 * Double.pi * half)
                out[i * taps + k + reach] = Float(w)
            }
        }
        return out
    }

    /// The FM band's complex (analytic) band-pass, 2·fmReach+1 taps, scaled
    /// so a carrier of amplitude A comes out as a phasor of magnitude A.
    static let fmReach = 47
    static func fmBandTaps(_ band: (Double, Double) = fmBandMHz) -> [SIMD2<Float>] {
        let (f1, f2) = band
        let n = 2 * fmReach + 1
        let beta = 6.0
        func bessel0(_ x: Double) -> Double {
            var sum = 1.0, term = 1.0
            for k in 1..<30 { term *= (x / (2 * Double(k))) * (x / (2 * Double(k))); sum += term }
            return sum
        }
        var out: [SIMD2<Float>] = []
        for k in -fmReach...fmReach {
            let kd = Double(k)
            let w1 = 2 * Double.pi * f1 / sampleRate, w2 = 2 * Double.pi * f2 / sampleRate
            var re: Double, im: Double
            if k == 0 { re = (w2 - w1) / (2 * .pi); im = 0 } else {
                re = (sin(w2 * kd) - sin(w1 * kd)) / (2 * .pi * kd)
                im = (cos(w1 * kd) - cos(w2 * kd)) / (2 * .pi * kd)
            }
            let r = kd / Double(fmReach)
            let win = bessel0(beta * (1 - r * r).squareRoot()) / bessel0(beta)
            out.append(SIMD2(Float(2 * re * win), Float(2 * im * win)))
        }
        _ = n
        return out
    }

    /// Low-pass biquad (b0, b1, b2, a1, a2) at `mhz`: Butterworth, or with
    /// `q` one section of a higher-order one.
    static func lowPass(_ mhz: Double, q: Double = 0.5.squareRoot()) -> [Float] {
        let k = tan(Double.pi * mhz / sampleRate)
        let norm = 1 / (1 + k / q + k * k)
        let b0 = k * k * norm
        return [Float(b0), Float(2 * b0), Float(b0),
                Float(2 * (k * k - 1) * norm), Float((1 - k / q + k * k) * norm)]
    }

    /// First-order shelf (b0, b1, a1) with a zero and a pole, bilinear.
    static func shelf(zeroMHz: Double, poleMHz: Double) -> [Float] {
        let a = 2 * sampleRate / (2 * .pi * zeroMHz)
        let b = 2 * sampleRate / (2 * .pi * poleMHz)
        return [Float((1 + a) / (1 + b)), Float((1 - a) / (1 + b)), Float((1 - b) / (1 + b))]
    }
}

/// The playing deck's picture controls, as the playback chain uses them.
public struct DeckPicture: Equatable {
    /// The aperture corrector's gain: 0 flat; at its peak frequency the
    /// picture comes up by 1 + 2 × this (negative: down).
    public var peaking: Float
    /// The noise canceller's clip level, IRE.
    public var cancellerIRE: Float

    /// A deck with its controls at their detents (what records a copy).
    public static let neutral = DeckPicture(peaking: 0, cancellerIRE: VcrChannel.cancellerIRE)

    public init(peaking: Float, cancellerIRE: Float) {
        self.peaking = peaking; self.cancellerIRE = cancellerIRE
    }

    /// The aperture corrector's gain with Sharpness at +100%.
    static let sharpTop: Float = ProcessInfo.processInfo.environment["CRT_VCR_SHARPTOP"].flatMap(Float.init) ?? 5

    /// Sharpness: its soft end is a raised-cosine roll-off (nothing left at
    /// the peak frequency). Its sharp end reaches what a deck's control did
    /// (+11 dB at the peak) a little under half, and goes on well past it
    /// (Finn, 2026-12-21: at 100% it "doesn't really leave much of a halo.
    /// It's okay to be a little bit hyperreal at the upper end"): at full,
    /// edges carry a hard bright and dark outline. Noise reduction: the canceller's clip level — off
    /// at 0, rising as the square of the knob to a deck's fixed 1.5 IRE at
    /// half, then doubling every sixth of the travel to 12 IRE at full
    /// (eight times as much of the picture's fine detail taken for noise).
    /// Both spans are choices.
    public init(_ s: GlitchSettings) {
        let k = Float(min(1, max(-1, s["deck_sharpness"])))
        peaking = k < 0 ? 0.5 * k : Self.sharpTop * powf(k, 1.5)
        let n = Float(min(1, max(0, s["deck_noise_reduction"])))
        cancellerIRE = VcrChannel.cancellerIRE * (n <= 0.5 ? 4 * n * n : powf(8, 2 * n - 1))
    }
}

/// One active line as the VCR reads it: where on the tape, by which head,
/// in what state. Mirrors the GPU struct (15 × 4 bytes).
public struct VcrLine: Equatable {
    /// The track's start on the tape (see `TapePosition`).
    public var originBase: Int32
    public var originOffset: Float
    /// mm along that track where this line starts.
    public var along0: Float
    /// Head-to-tape spacing the head brings: worn tip and debris, µm.
    public var spacing: Float
    /// Its greasy film, µm (the head rides on whichever film is thicker).
    public var grease: Float
    /// The head's read efficiency.
    public var gain: Float
    public var head: UInt32
    /// How far the head is off its own track's center at the line's start
    /// (track pitches), and how that changes per mm along the track.
    public var delta0: Float
    public var deltaSlope: Float
    /// What the color-under is raised by on playback (`DeckParams.colorBoost`).
    public var colorBoost: Float
    /// And what the head's noise is raised by with it (`DeckParams.colorNoise`).
    public var colorNoise: Float
    /// Rainbow noise (`RainbowNoise`): the old recording's line timing
    /// against this line's, µs, and the share of its color that survives
    /// here (0: the tape was erased).
    public var oldShift: Float = 0
    public var oldLevel: Float = 0
    /// How far the deck's color circuit is from having followed the tape's
    /// timing at this line (`ReceiverSimulator.colorLock`): the phase its
    /// color comes back turned by at the line's start (radians), and how
    /// that grows along the line (radians per µs).
    public var colorPhase: Float = 0
    public var colorSlope: Float = 0

    public init(originBase: Int32, originOffset: Float, along0: Float, spacing: Float, grease: Float,
                gain: Float, head: UInt32, delta0: Float = 0, deltaSlope: Float = 0, colorBoost: Float = 1,
                colorNoise: Float = 1) {
        self.originBase = originBase; self.originOffset = originOffset; self.along0 = along0
        self.spacing = spacing; self.grease = grease; self.gain = gain; self.head = head
        self.delta0 = delta0; self.deltaSlope = deltaSlope; self.colorBoost = colorBoost
        self.colorNoise = colorNoise
    }
}

/// What the VCR needs for one displayed field.
public struct VcrFieldPlan {
    public var lines: [VcrLine]
    public var tape: TapeParams
    public var deck: DeckParams
    public var format: TapeFormat
    /// Recorded from another deck's playback over a composite cable (a
    /// copy), rather than from the picture itself: the recording deck has
    /// to separate the picture from the color again.
    public var linked = false
    /// How far that deck's picture delay misses its color delay, samples.
    public var ycMismatch = 0
    /// On a copy, the generations it was dubbed through, oldest first: the
    /// picture is recorded and played back through each in turn, then
    /// recorded onto this tape.
    public var earlier: [VcrFieldPlan] = []
    /// Rainbow noise: how much of the old recordings is there (Intensity),
    /// and the seconds since this recording started (they move).
    public var oldAmount: Float = 0
    public var oldTime: Float = 0
    public var recordingStart: Double?

    public init(lines: [VcrLine], tape: TapeParams, deck: DeckParams, format: TapeFormat = .sp,
                earlier: [VcrFieldPlan] = []) {
        self.lines = lines; self.tape = tape; self.deck = deck; self.format = format; self.earlier = earlier
    }
}

/// GPU half of the VCR: records each active line of the picture onto tape as
/// VHS does — luminance as FM after pre-emphasis and clipping, chroma
/// heterodyned down to 629 kHz under it, its phase turned 90° a line (one
/// way on one head's tracks, the other way on the other's) — and plays it
/// back: through the tape (its coating, flaws and film, sampled across the
/// head's width), the tracks the head is over (its own, and the neighbors'
/// at the other azimuth, mostly cancelled for the FM but not the color),
/// the head (spacing and gap losses, per head), noise, and the deck's
/// electronics (dropout detection and compensation, FM demodulation,
/// de-emphasis, color-under recovery, the comb filter that cancels the
/// neighbors' color, ACC, APC and a color killer). A copy is played back
/// through the same chain once per generation.
/// Every failure is how that chain responds to what the tape and heads do:
/// sparkles are the FM threshold, streaks after bright edges are the lost
/// upper sideband, smeared color over noise is spacing loss sparing the
/// long color-under wavelength.
public final class VcrStage {
    private let device: MTLDevice
    private let pipes: [String: MTLComputePipelineState]
    private var buffers: [String: MTLBuffer] = [:]
    private var bankCache: [[Float]: MTLBuffer] = [:]
    /// The FM band-pass's taps, by format (`TapeSystem.rawValue`).
    private var fmTaps: [Int: MTLBuffer] = [:]
    private var passTextures: [MTLTexture] = []

    public init(device: MTLDevice) throws {
        self.device = device
        let library = try device.makeLibrary(source: Self.metalSource, options: nil)
        var p: [String: MTLComputePipelineState] = [:]
        for name in ["vcr_input", "vcr_limit", "vcr_record", "vcr_tape", "vcr_magnet", "vcr_play", "vcr_fmband",
                     "vcr_detect", "vcr_switch", "vcr_demod", "vcr_line", "vcr_comb", "vcr_burst", "vcr_acc", "vcr_out"] {
            guard let fn = library.makeFunction(name: name) else {
                throw NSError(domain: "VcrStage", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "missing kernel \(name)"])
            }
            p[name] = try device.makeComputePipelineState(function: fn)
        }
        pipes = p
        guard fmTapBuffer(.vhs) != nil else {
            throw NSError(domain: "VcrStage", code: 2,
                          userInfo: [NSLocalizedDescriptionKey: "buffer allocation"])
        }
    }

    private func fmTapBuffer(_ system: TapeSystem) -> MTLBuffer? {
        if let b = fmTaps[system.rawValue] { return b }
        let taps = VcrChannel.fmBandTaps(system.fmBandMHz)
        let b = taps.withUnsafeBytes { device.makeBuffer(bytes: $0.baseAddress!, length: $0.count,
                                                         options: .storageModeShared) }
        fmTaps[system.rawValue] = b
        return b
    }

    /// Mirrors `VcrU` in the shader: 4-byte scalars only.
    private struct Uniforms {
        var rows: UInt32, n: UInt32, segs: UInt32, width: UInt32
        var seed: UInt32, field: UInt32, doc: UInt32, fmReach: UInt32
        var levels: UInt32, reach: UInt32, linesPerField: UInt32, sharpStep: UInt32
        var usPerPixel: Float, dt: Float, lineUS: Float, lineLength: Float
        var pitch: Float, cosA: Float, sinA: Float, trackStart: Float
        var noise: Float, chromaLevel: Float, cuStep: Float, maxSpacing: Float
        var emB0: Float, emB1: Float, emA1: Float, whiteClip: Float
        var deB0: Float, deB1: Float, deA1: Float, darkClip: Float
        var lb0: Float, lb1: Float, lb2: Float, la1: Float
        var la2: Float, cb0: Float, cb1: Float, cb2: Float
        var ca1: Float, ca2: Float, docOn: Float, docOff: Float
        var wear: Float, dropouts: Float, scratches: Float, creases: Float
        var edge: Float, mold: Float, vaseline: Float, remanence: Float
        var roughness: Float, pinhole: Float, flake: Float, burstAmp: Float
        var pitchUM: Float, headUM: Float, trackUM: Float, rowsPerTrack: Float
        var azF: Float, azC: Float, headW: Float, ncClip: Float
        var link: UInt32, lumaDelay: UInt32, nb0: Float, nb1: Float
        var nb2: Float, na1: Float, na2: Float, kb0: Float
        var kb1: Float, kb2: Float, ka1: Float, ka2: Float
        var oldAmount: Float, oldTime: Float, sharp: Float, modNoise: Float
        var tapeW: Float, refUM: Float, fmTip: Float, irePerMHz: Float
        var fmLo: Float, fmHi: Float, l2b0: Float, l2b1: Float
        var l2b2: Float, l2a1: Float, l2a2: Float, recLP: Float
        var r1b0: Float, r1b1: Float, r1b2: Float, r1a1: Float
        var r1a2: Float, r2b0: Float, r2b1: Float, r2b2: Float
        var r2a1: Float, r2a2: Float, limitY: UInt32, detail: Float
    }

    /// A copying deck's composite input: a trap at the color subcarrier
    /// (Q 1) for the picture, and the color demodulated and low-passed at
    /// 1 MHz (two biquads), the picture delayed to match.
    static let inputTrap: [Float] = {
        let w0 = Double.pi / 4, q = 1.0              // 3.58 MHz at 8× its rate
        let alpha = sin(w0) / (2 * q), a0 = 1 + alpha
        return [Float(1 / a0), Float(-2 * cos(w0) / a0), Float(1 / a0),
                Float(-2 * cos(w0) / a0), Float((1 - alpha) / a0)]
    }()
    static let inputChromaMHz = 1.0
    /// Two Butterworth biquads' delay at low frequencies, in samples.
    static var inputChromaDelay: Int {
        Int((2 * 2.squareRoot() / (2 * Double.pi * inputChromaMHz) * VcrChannel.sampleRate).rounded())
    }

    private func buffer(_ name: String, bytes: Int) -> MTLBuffer? {
        if let b = buffers[name], b.length >= bytes { return b }
        let b = device.makeBuffer(length: max(16, bytes), options: .storageModePrivate)
        buffers[name] = b
        return b
    }

    private func bankBuffer(_ deck: DeckParams, format: TapeFormat) -> MTLBuffer? {
        let speed = format.writingSpeed, fine = format.system.finenessScale
        let key = [deck.gap(0), deck.gap(1), Float(speed), Float(fine)]
        if let b = bankCache[key] { return b }
        let data = VcrChannel.bank(gap: key[0], speed: speed, fineness: fine)
            + VcrChannel.bank(gap: key[1], speed: speed, fineness: fine)
        guard let b = data.withUnsafeBytes({ device.makeBuffer(bytes: $0.baseAddress!, length: $0.count,
                                                               options: .storageModeShared) })
        else { return nil }
        if bankCache.count > 8 { bankCache.removeAll() }
        bankCache[key] = b
        return b
    }

    /// Intermediate pictures between dubbing generations.
    private func passTexture(_ i: Int, like input: MTLTexture) -> MTLTexture? {
        if i < passTextures.count, passTextures[i].width == input.width, passTextures[i].height == input.height {
            return passTextures[i]
        }
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba16Float, width: input.width,
                                                         height: input.height, mipmapped: false)
        d.usage = [.shaderRead, .shaderWrite]
        d.storageMode = .private
        while passTextures.count <= i {
            guard let t = device.makeTexture(descriptor: d) else { return nil }
            passTextures.append(t)
        }
        if passTextures[i].width != input.width || passTextures[i].height != input.height {
            guard let t = device.makeTexture(descriptor: d) else { return nil }
            passTextures[i] = t
        }
        return passTextures[i]
    }

    /// Plays the picture `input` (one row per active line) from tape into
    /// `output` (same size) — through every generation it was dubbed
    /// through first, on a copy.
    public func encode(into cb: MTLCommandBuffer, input: MTLTexture, output: MTLTexture,
                       plan: VcrFieldPlan, settings: GlitchSettings, raster: ReceiverRaster,
                       fieldIndex: UInt32, old: MTLTexture? = nil, age: Float = 0) {
        var source = input
        for (i, gen) in plan.earlier.enumerated() {
            guard let tex = passTexture(i % 2, like: input) else { return }
            encodePass(into: cb, input: source, output: tex, plan: gen, compensate: true,
                       picture: .neutral, raster: raster, fieldIndex: fieldIndex)
            source = tex
        }
        encodePass(into: cb, input: source, output: output, plan: plan,
                   compensate: settings.flag("dropout_compensation"), picture: DeckPicture(settings),
                   raster: raster, fieldIndex: fieldIndex, old: old, age: age)
    }

    private func encodePass(into cb: MTLCommandBuffer, input: MTLTexture, output: MTLTexture,
                            plan: VcrFieldPlan, compensate: Bool, picture: DeckPicture,
                            raster: ReceiverRaster, fieldIndex: UInt32, old: MTLTexture? = nil, age: Float = 0) {
        let rows = min(plan.lines.count, input.height)
        guard rows > 0 else { return }
        let n = VcrChannel.samplesPerLine, segs = VcrChannel.segments
        let t = plan.tape
        let fmt = plan.format
        let em = VcrChannel.shelf(zeroMHz: VcrChannel.emphasisZeroMHz, poleMHz: VcrChannel.emphasisPoleMHz)
        let de = VcrChannel.shelf(zeroMHz: VcrChannel.emphasisPoleMHz, poleMHz: VcrChannel.emphasisZeroMHz)
        let sys = fmt.system
        let lp = VcrChannel.lowPass(sys.lumaMHz, q: VcrChannel.lumaQ.0)
        let lp2 = VcrChannel.lowPass(sys.lumaMHz, q: VcrChannel.lumaQ.1)
        // The record side's low-pass (`TapeSystem.recordMHz`).
        let rec = sys.recordMHz
        let r1 = VcrChannel.lowPass(rec, q: VcrChannel.lumaQ.0)
        let r2 = VcrChannel.lowPass(rec, q: VcrChannel.lumaQ.1)
        let cp = VcrChannel.lowPass(VcrChannel.chromaMHz)
        let ck = VcrChannel.lowPass(Self.inputChromaMHz)
        var u = Uniforms(
            rows: UInt32(rows), n: UInt32(n), segs: UInt32(segs), width: UInt32(input.width),
            seed: t.seed, field: fieldIndex, doc: compensate ? 1 : 0,
            fmReach: UInt32(VcrChannel.fmReach),
            levels: UInt32(VcrChannel.levels), reach: UInt32(VcrChannel.reach),
            linesPerField: UInt32(raster.totalLines), sharpStep: UInt32(VcrChannel.sharpnessStep(lumaMHz: sys.lumaMHz)),
            usPerPixel: Float(NTSCTiming.activeLength / Double(input.width)),
            dt: Float(1 / VcrChannel.sampleRate), lineUS: Float(NTSCTiming.line),
            lineLength: Float(fmt.lineLength), pitch: Float(fmt.trackPitch),
            cosA: Float(cos(fmt.angle)), sinA: Float(sin(fmt.angle)),
            trackStart: Float(fmt.trackStart),
            noise: fmt.headNoise, chromaLevel: VcrChannel.chromaLevel,
            cuStep: Float(2 * Double.pi * sys.colorUnderMHz / VcrChannel.sampleRate),
            maxSpacing: VcrChannel.maxSpacing,
            emB0: em[0], emB1: em[1], emA1: em[2], whiteClip: VcrChannel.whiteClipIRE,
            deB0: de[0], deB1: de[1], deA1: de[2], darkClip: VcrChannel.darkClipIRE,
            lb0: lp[0], lb1: lp[1], lb2: lp[2], la1: lp[3], la2: lp[4],
            cb0: cp[0], cb1: cp[1], cb2: cp[2], ca1: cp[3], ca2: cp[4],
            docOn: 0.16, docOff: 0.25,
            wear: t.wear, dropouts: t.dropouts, scratches: t.scratches, creases: t.creases,
            edge: t.edge, mold: t.mold, vaseline: t.vaseline, remanence: t.remanence,
            roughness: t.roughness, pinhole: t.pinholeChance, flake: t.flakeChance,
            burstAmp: Float(NTSCTiming.burstAmplitude),
            pitchUM: Float(fmt.trackPitch * 1000), headUM: Float(fmt.headWidth * 1000),
            trackUM: Float(fmt.trackWidth * 1000), rowsPerTrack: Float(fmt.trackOffsetLines * raster.scale),
            azF: Float(Double.pi * fmt.azimuthTan * sys.fmMidMHz / fmt.writingSpeed),
            azC: Float(Double.pi * fmt.azimuthTan * sys.colorUnderMHz / fmt.writingSpeed),
            headW: Float(fmt.headWidth), ncClip: picture.cancellerIRE,
            link: plan.linked ? 1 : 0,
            lumaDelay: UInt32(max(0, min(31, Self.inputChromaDelay - plan.ycMismatch))),
            nb0: Self.inputTrap[0], nb1: Self.inputTrap[1], nb2: Self.inputTrap[2],
            na1: Self.inputTrap[3], na2: Self.inputTrap[4],
            kb0: ck[0], kb1: ck[1], kb2: ck[2], ka1: ck[3], ka2: ck[4],
            oldAmount: plan.oldAmount, oldTime: plan.oldTime, sharp: picture.peaking,
            modNoise: Float(fmt.modulationNoise),
            tapeW: Float(fmt.width), refUM: Float(sys.referenceWidthUM),
            fmTip: Float(sys.syncTipMHz), irePerMHz: Float(140 / sys.deviationMHz),
            fmLo: Float(sys.fmLimitsMHz.0), fmHi: Float(sys.fmLimitsMHz.1),
            l2b0: lp2[0], l2b1: lp2[1], l2b2: lp2[2], l2a1: lp2[3], l2a2: lp2[4],
            recLP: sys == .vhs ? 0 : 1,
            r1b0: r1[0], r1b1: r1[1], r1b2: r1[2], r1a1: r1[3], r1a2: r1[4],
            r2b0: r2[0], r2b1: r2[1], r2b2: r2[2], r2a1: r2[3], r2a2: r2[4],
            limitY: sys == .vhs && !plan.linked ? 1 : 0, detail: sys == .vhs && fmt.speed == 2 ? 0.40 : 0)

        let samples = rows * n
        let lineBytes = rows * MemoryLayout<VcrLine>.stride
        guard let lineBuf = plan.lines.withUnsafeBytes({
                  device.makeBuffer(bytes: $0.baseAddress!, length: lineBytes, options: .storageModeShared) }),
              let bank = bankBuffer(plan.deck, format: fmt),
              let fmTaps = fmTapBuffer(sys),
              let rf = buffer("rf", bytes: samples * 4),
              let iq = buffer("iq", bytes: samples * 8),
              let combed = buffer("combed", bytes: samples * 8),
              let seg = buffer("seg", bytes: rows * segs * 64), // TapeSegment
              let mag = buffer("mag", bytes: samples * 4),
              let pb = buffer("pb", bytes: samples * 4),
              let z = buffer("z", bytes: samples * 8),
              let luma = buffer("luma", bytes: samples * 4),
              let chroma = buffer("chroma", bytes: samples * 8),
              let burst = buffer("burst", bytes: rows * 8),
              let color = buffer("color", bytes: rows * 16),
              let enc = cb.makeComputeCommandEncoder()
        else { return }

        func perRow(_ name: String, lanes: Int = 1) {
            let p = pipes[name]!
            enc.setComputePipelineState(p)
            enc.dispatchThreads(MTLSize(width: rows, height: lanes, depth: 1),
                                threadsPerThreadgroup: MTLSize(width: min(32, p.maxTotalThreadsPerThreadgroup), height: 1, depth: 1))
        }
        func grid(_ name: String, _ w: Int, _ h: Int) {
            let p = pipes[name]!
            enc.setComputePipelineState(p)
            let tw = p.threadExecutionWidth
            let th = max(1, p.maxTotalThreadsPerThreadgroup / tw)
            enc.dispatchThreads(MTLSize(width: w, height: h, depth: 1),
                                threadsPerThreadgroup: MTLSize(width: tw, height: min(th, 4), depth: 1))
        }

        enc.setBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 0)
        enc.setBuffer(lineBuf, offset: 0, index: 1)
        enc.setBuffer(rf, offset: 0, index: 2)
        enc.setBuffer(seg, offset: 0, index: 3)
        enc.setBuffer(mag, offset: 0, index: 4)
        enc.setBuffer(pb, offset: 0, index: 5)
        enc.setBuffer(z, offset: 0, index: 6)
        enc.setBuffer(luma, offset: 0, index: 7)
        enc.setBuffer(chroma, offset: 0, index: 8)
        enc.setBuffer(burst, offset: 0, index: 9)
        enc.setBuffer(color, offset: 0, index: 10)
        enc.setBuffer(bank, offset: 0, index: 11)
        enc.setBuffer(fmTaps, offset: 0, index: 12)
        enc.setBuffer(iq, offset: 0, index: 13)
        enc.setBuffer(combed, offset: 0, index: 14)
        enc.setTexture(input, index: 0)
        enc.setTexture(output, index: 1)

        var elapsed: Float = old == nil ? -1 : age
        enc.setBytes(&elapsed, length: 4, index: 15)
        enc.setTexture(old ?? input, index: 2)
        grid("vcr_input", n, rows)
        if u.limitY != 0 { grid("vcr_limit", n, rows) }
        perRow("vcr_record", lanes: plan.linked ? 2 : 1)
        grid("vcr_tape", segs, rows)
        grid("vcr_magnet", n, rows)
        grid("vcr_play", n, rows)
        grid("vcr_fmband", (n + 3) / 4, rows)
        // Reuse magnetization for detector flags, record IQ for the
        // envelope then the switched carrier, and RF for the delay in
        // lines until demodulation. Color still uses live playback.
        perRow("vcr_detect")
        if compensate {
            grid("vcr_switch", n, rows)
            enc.setBuffer(iq, offset: 0, index: 6)
        }
        grid("vcr_demod", n, rows)
        perRow("vcr_line", lanes: 2)
        grid("vcr_comb", n, rows)
        perRow("vcr_burst")
        let acc = pipes["vcr_acc"]!
        enc.setComputePipelineState(acc)
        enc.dispatchThreads(MTLSize(width: 1, height: 1, depth: 1),
                            threadsPerThreadgroup: MTLSize(width: 1, height: 1, depth: 1))
        grid("vcr_out", input.width, rows)
        enc.endEncoding()
    }

    /// The shader's tape map at `points` — for checking it against
    /// `TapeSurface.at`, which it must agree with.
    func probeTape(_ points: [TapePosition], _ t: TapeParams) throws -> [TapePoint] {
        let src = Self.metalSource + """

        struct ProbeIn { int base; float off; float y; float pad; };
        kernel void vcr_probe(constant VcrU& U [[buffer(0)]],
                              device const ProbeIn* pts [[buffer(1)]],
                              device float4* out [[buffer(2)]],
                              uint i [[thread_position_in_grid]])
        {
            TPos p; p.base = pts[i].base; p.off = pts[i].off; p.y = pts[i].y;
            TPt r = tapeAt(p, U);
            out[i] = float4(r.lift, r.film, r.out, 0.0);
        }
        """
        let lib = try device.makeLibrary(source: src, options: nil)
        let pipe = try device.makeComputePipelineState(function: lib.makeFunction(name: "vcr_probe")!)
        var u = Uniforms(rows: 0, n: 0, segs: 0, width: 0, seed: t.seed, field: 0, doc: 0, fmReach: 0,
                         levels: 0, reach: 0, linesPerField: 0, sharpStep: 0, usPerPixel: 0, dt: 0, lineUS: 0,
                         lineLength: 0, pitch: 0, cosA: 0, sinA: 0, trackStart: 0, noise: 0,
                         chromaLevel: 0, cuStep: 0, maxSpacing: 0, emB0: 0, emB1: 0, emA1: 0,
                         whiteClip: 0, deB0: 0, deB1: 0, deA1: 0, darkClip: 0, lb0: 0, lb1: 0, lb2: 0,
                         la1: 0, la2: 0, cb0: 0, cb1: 0, cb2: 0, ca1: 0, ca2: 0, docOn: 0, docOff: 0,
                         wear: t.wear, dropouts: t.dropouts, scratches: t.scratches, creases: t.creases,
                         edge: t.edge, mold: t.mold, vaseline: t.vaseline, remanence: t.remanence,
                         roughness: t.roughness, pinhole: t.pinholeChance, flake: t.flakeChance,
                         burstAmp: 0, pitchUM: 0, headUM: 0, trackUM: 0, rowsPerTrack: 0,
                         azF: 0, azC: 0, headW: 0, ncClip: 0, link: 0, lumaDelay: 0,
                         nb0: 0, nb1: 0, nb2: 0, na1: 0, na2: 0, kb0: 0, kb1: 0, kb2: 0, ka1: 0, ka2: 0,
                         oldAmount: 0, oldTime: 0, sharp: 0, modNoise: 0,
                         tapeW: t.width, refUM: 58, fmTip: 0, irePerMHz: 0, fmLo: 0, fmHi: 0,
                         l2b0: 0, l2b1: 0, l2b2: 0, l2a1: 0, l2a2: 0, recLP: 0,
                         r1b0: 0, r1b1: 0, r1b2: 0, r1a1: 0, r1a2: 0,
                         r2b0: 0, r2b1: 0, r2b2: 0, r2a1: 0, r2a2: 0, limitY: 0, detail: 0)
        var raw: [Float] = []
        for p in points { raw += [Float(bitPattern: UInt32(bitPattern: p.base)), p.offset, p.y, 0] }
        let inBuf = device.makeBuffer(bytes: raw, length: raw.count * 4, options: .storageModeShared)!
        let outBuf = device.makeBuffer(length: points.count * 16, options: .storageModeShared)!
        let queue = device.makeCommandQueue()!
        let cb = queue.makeCommandBuffer()!
        let enc = cb.makeComputeCommandEncoder()!
        enc.setComputePipelineState(pipe)
        enc.setBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 0)
        enc.setBuffer(inBuf, offset: 0, index: 1)
        enc.setBuffer(outBuf, offset: 0, index: 2)
        enc.dispatchThreads(MTLSize(width: points.count, height: 1, depth: 1),
                            threadsPerThreadgroup: MTLSize(width: 32, height: 1, depth: 1))
        enc.endEncoding()
        cb.commit(); cb.waitUntilCompleted()
        let o = outBuf.contents().bindMemory(to: SIMD4<Float>.self, capacity: points.count)
        return (0..<points.count).map { TapePoint(lift: o[$0].x, film: o[$0].y, output: o[$0].z, shed: 0) }
    }

    static let metalSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct VcrU {
        uint rows, n, segs, width;
        uint seed, field, doc, fmReach;
        uint levels, reach, linesPerField, sharpStep;
        float usPerPixel, dt, lineUS, lineLength;
        float pitch, cosA, sinA, trackStart;
        float noise, chromaLevel, cuStep, maxSpacing;
        float emB0, emB1, emA1, whiteClip;
        float deB0, deB1, deA1, darkClip;
        float lb0, lb1, lb2, la1;
        float la2, cb0, cb1, cb2;
        float ca1, ca2, docOn, docOff;
        float wear, dropouts, scratches, creases;
        float edge, mold, vaseline, remanence;
        float roughness, pinhole, flake, burstAmp;
        float pitchUM, headUM, trackUM, rowsPerTrack;
        float azF, azC, headW, ncClip;
        uint link, lumaDelay; float nb0, nb1;
        float nb2, na1, na2, kb0;
        float kb1, kb2, ka1, ka2;
        float oldAmount, oldTime, sharp, modNoise;
        float tapeW, refUM, fmTip, irePerMHz;
        float fmLo, fmHi, l2b0, l2b1;
        float l2b2, l2a1, l2a2, recLP;
        float r1b0, r1b1, r1b2, r1a1;
        float r1a2, r2b0, r2b1, r2b2;
        float r2a1, r2a2;
        uint limitY; float detail;
    };
    inline float bq(thread float4& s, float x, float b0, float b1, float b2, float a1, float a2) {
        float y = b0 * x + b1 * s.x + b2 * s.y - a1 * s.z - a2 * s.w;
        s = float4(x, s.x, y, s.z);
        return y;
    }
    struct VcrLine {
        int originBase; float originOffset; float along0; float spacing;
        float grease; float gain; uint head; float delta0; float deltaSlope; float colorBoost;
        float colorNoise;
        float oldShift; float oldLevel;
        float colorPhase; float colorSlope;
    };

    // (cos, sin) of an angle a turned on by q quarter turns.
    inline float2 quarter(float c, float s, int q) {
        int r = q & 3;
        return r == 0 ? float2(c, s) : r == 1 ? float2(-s, c) : r == 2 ? float2(-c, -s) : float2(s, -c);
    }
    // The color-under's phase on line `row` of a track recorded by a head
    // turning it `sense` (±1) quarter turns a line.
    inline int turns(int sense, int row) { return sense * row; }
    inline float sincf(float x) { return fabs(x) < 1e-4 ? 1.0 : sin(x) / x; }

    // The dropout detector's and the noise canceller's steps per sample.
    constant float DOC_STEP = \(Float(1 - exp(-1 / (VcrChannel.dropoutDetectorUS * VcrChannel.sampleRate))));
    constant int DOC_HOLD = 14; // ~0.49 µs at 8 fsc
    constant float NC_STEP = \(Float(1 - exp(-2 * Double.pi * VcrChannel.cancellerMHz / 0.6436 / VcrChannel.sampleRate)));
    constant float SYNC_END = 4.7;
    constant float BURST_S = 5.3;
    constant float BURST_E = 7.8;
    constant float ACT_S = 9.4;
    constant float ACT_L = 52.656;
    constant float2 BURST_DIR = float2(0.5446390350, -0.8386705679);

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

    // ---- hashing (identical to TapeSurface's) ----
    inline uint thash(uint a, uint b, uint c, uint d) {
        uint h = a * 0x8DA6B343u ^ b * 0xD8163841u ^ c * 0xCB1AB31Fu ^ d * 0x165667B1u;
        h ^= h >> 15; h *= 0x2C1B3C6Du; h ^= h >> 12; h *= 0x297A2D39u; h ^= h >> 15;
        return h;
    }
    inline float tuni(uint a, uint b, int c, int d) {
        return (float(thash(a, b, as_type<uint>(c), as_type<uint>(d)) >> 8) + 0.5) * (1.0 / 16777216.0);
    }
    inline float gauss(uint a, uint b, int c, int d) {
        float u1 = tuni(a, b, c, d);
        float u2 = tuni(a ^ 0x5bd1e995u, b, c, d + 7);
        return sqrt(-2.0 * log(u1)) * cos(6.2831853 * u2);
    }
    inline float sm(float t) { return t * t * (3.0 - 2.0 * t); }
    inline float sstep(float e0, float e1, float x) {
        float t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
        return t * t * (3.0 - 2.0 * t);
    }

    // ---- the tape (TapeSurface.at, kept in step) ----
    struct TPos { int base; float off; float y; };
    struct Cell { int c; float f; };
    inline Cell tcell(TPos p, int q) {
        float whole = floor(p.off);
        int t = p.base + int(whole);
        int c = t / q;
        if (t % q != 0 && t < 0) c -= 1;
        Cell r; r.c = c; r.f = (float(t - c * q) + (p.off - whole)) / float(q);
        return r;
    }
    inline float tdx(TPos p, int c, int q, float frac) {
        return float(c * q - p.base) + frac * float(q) - p.off;
    }
    inline float noise1(uint s, uint k, int i, float f) {
        float a = tuni(s, k, i, 0), b = tuni(s, k, i + 1, 0);
        return a + (b - a) * sm(f);
    }
    inline float noise2(uint s, uint k, int i, float fi, int j, float fj) {
        float a = tuni(s, k, i, j), b = tuni(s, k, i + 1, j);
        float c = tuni(s, k, i, j + 1), d = tuni(s, k, i + 1, j + 1);
        float u = sm(fi), v = sm(fj);
        float lo = a + (b - a) * u, hi = c + (d - c) * u;
        return lo + (hi - lo) * v;
    }

    struct TPt { float lift; float film; float out; };
    inline TPt tapeAt(TPos p, constant VcrU& U) {
        uint s = U.seed;
        float y = p.y;
        float lift = U.roughness;
        float out = U.remanence;
        float film = 0.0;
        {
            Cell c = tcell(p, 5);
            float yy = y * 10.0;
            int cy = int(floor(yy));
            out *= 1.0 + (0.04 + 0.1 * U.wear) * (2.0 * noise2(s, 1u, c.c, c.f, cy, yy - float(cy)) - 1.0);
        }
        if (U.pinhole > 0.0) {
            Cell c = tcell(p, 1);
            int cy = int(floor(y * 10.0));
            for (int j = -1; j <= 1; j++) for (int i = -1; i <= 1; i++) {
                int ci = c.c + i, cj = cy + j;
                if (tuni(s, 11u, ci, cj) >= U.pinhole) continue;
                float ddx = tdx(p, ci, 1, tuni(s, 12u, ci, cj)) * 0.1;
                float ddy = (float(cj) + tuni(s, 13u, ci, cj)) * 0.1 - y;
                float u = tuni(s, 14u, ci, cj);
                float r = 0.003 * pow(15.0, u * u);
                float d = sqrt(ddx * ddx + ddy * ddy);
                if (d < r) out *= sstep(r * 0.6, r, d);
            }
        }
        if (U.flake > 0.0) {
            Cell c = tcell(p, 3);
            int cy = int(floor(y * 3.0));
            int most = int(ceil(U.flake));
            for (int j = -1; j <= 1; j++) for (int i = -1; i <= 1; i++) {
                int ci = c.c + i, cj = cy + j;
                for (int k = 0; k < most; k++) {
                    uint sk = s + uint(k) * 0x9E3779B9u;
                    if (tuni(sk, 21u, ci, cj) >= U.flake - float(k)) continue;
                    float ddx = tdx(p, ci, 3, tuni(sk, 22u, ci, cj)) * 0.1;
                    float ddy = (float(cj) + tuni(sk, 23u, ci, cj)) * 0.33333334 - y;
                    float u = tuni(sk, 24u, ci, cj);
                    float r = 0.018 * pow(9.0, u * u);
                    float e = 0.5 + 0.6 * tuni(sk, 25u, ci, cj);
                    float d = sqrt((ddx / e) * (ddx / e) + (ddy * e) * (ddy * e));
                    if (d < r * 1.5) {
                        float depth = min(1.0, 0.55 + 0.9 * tuni(sk, 26u, ci, cj));
                        out *= 1.0 - depth * (1.0 - sstep(r * 0.8, r, d));
                    }
                }
            }
        }
        if (U.scratches > 0.0) {
            float strong = min(1.0, U.scratches);
            int lane = int(floor(y * 4.0));
            Cell sx = tcell(p, 3000);
            Cell c80 = tcell(p, 80), c15 = tcell(p, 15), c200 = tcell(p, 200), c120 = tcell(p, 120);
            for (int l = -1; l <= 1; l++) {
                int li = lane + l;
                if (tuni(s, 31u, li, sx.c) >= U.scratches * 0.3) continue;
                float a = tuni(s, 32u, li, sx.c), b = tuni(s, 33u, li, sx.c);
                if (sx.f < min(a, b) * 0.6 || sx.f > 0.4 + max(a, b) * 0.6) continue;
                uint ss = s ^ (as_type<uint>(li) * 0x9E3779B9u) ^ (as_type<uint>(sx.c) * 0x85EBCA6Bu);
                float weave = 0.03 * (2.0 * noise1(ss, 37u, c80.c, c80.f) - 1.0) + 0.012 * (2.0 * noise1(ss, 38u, c15.c, c15.f) - 1.0);
                float yc = (float(li) + 0.15 + 0.7 * tuni(s, 34u, li, sx.c)) * 0.25 + weave;
                float u = tuni(s, 35u, li, sx.c);
                float w = (0.006 + 0.074 * pow(u, 3.0 - 0.6667 * (U.scratches - strong))) * (0.6 + 0.4 * strong + 0.15 * (U.scratches - strong)) * (0.5 + noise1(ss, 39u, c200.c, c200.f));
                float depth = sstep(0.3, 0.55, noise1(ss, 40u, c120.c, c120.f));
                if (depth <= 0.0) continue;
                float dy = fabs(y - yc);
                if (dy < w * 0.5) {
                    out *= 1.0 - 0.95 * depth;
                    lift += 0.15 * depth * strong;
                } else if (dy < w * 1.5) {
                    lift += 0.35 * depth * strong * (1.0 - (dy - w * 0.5) / w);
                }
            }
        }
        if (U.creases > 0.0) {
            Cell sx = tcell(p, 400);
            for (int k = -1; k <= 1; k++) {
                int ci = sx.c + k;
                if (tuni(s, 41u, ci, 0) >= U.creases * 0.9) continue;
                float off = tdx(p, ci, 400, tuni(s, 42u, ci, 0)) * 0.1;
                float slant = tan((tuni(s, 43u, ci, 0) - 0.5) * 0.7);
                bool fromBottom = tuni(s, 44u, ci, 0) < 0.5;
                float extent = U.tapeW * (0.25 + 0.75 * tuni(s, 45u, ci, 0));
                float yy = fromBottom ? y : U.tapeW - y;
                if (yy >= extent) continue;
                float reach = sstep(extent, extent * 0.8, yy);
                float w = 0.3 + 2.7 * pow(tuni(s, 46u, ci, 0), 1.5);
                float peak = (0.5 + 3.5 * pow(tuni(s, 47u, ci, 0), 1.5)) * (0.4 + 0.6 * U.creases);
                float dd = (off + yy * slant) / w;
                if (fabs(dd) >= 4.0) continue;
                float profile = exp(-dd * dd) * (0.75 + 0.25 * cos(dd * 9.0));
                lift += peak * profile * reach;
                out *= 1.0 - 0.3 * profile * reach;
            }
        }
        if (U.edge > 0.0) {
            for (int side = 0; side < 2; side++) {
                uint k = uint(51 + side * 4);
                float yy = side == 0 ? y : U.tapeW - y;
                Cell c60 = tcell(p, 600);
                float stretch = noise1(s, k, c60.c, c60.f);
                float damaged = sstep(U.edge * 0.85, U.edge * 0.85 - 0.1, stretch);
                if (damaged <= 0.0) continue;
                Cell c20 = tcell(p, 200);
                float reach = 0.3 + 1.9 * U.edge * (0.5 + 0.5 * noise1(s, k + 1u, c20.c, c20.f));
                if (yy >= reach) continue;
                Cell c1 = tcell(p, 12);
                float crinkle = noise1(s, k + 2u, c1.c, c1.f);
                lift += damaged * U.edge * (1.0 + 2.5 * crinkle * crinkle) * pow(1.0 - yy / reach, 0.7);
            }
        }
        if (U.mold > 0.0) {
            Cell c = tcell(p, 40);
            int cy = int(floor(y / 4.0));
            for (int j = -1; j <= 1; j++) for (int i = -1; i <= 1; i++) {
                int ci = c.c + i, cj = cy + j;
                float ycen = (float(cj) + tuni(s, 63u, ci, cj)) * 4.0;
                if (ycen <= -1.0 || ycen >= U.tapeW + 1.0) continue;
                float edgeNear = 1.0 - min(1.0, min(fabs(ycen), fabs(U.tapeW - ycen)) / 6.3);
                if (tuni(s, 61u, ci, cj) >= min(0.95, U.mold * (0.3 + 1.3 * edgeNear))) continue;
                float ddx = tdx(p, ci, 40, tuni(s, 62u, ci, cj)) * 0.1;
                float ddy = ycen - y;
                float d = sqrt(ddx * ddx + ddy * ddy);
                float big = (0.35 + 2.0 * pow(tuni(s, 64u, ci, cj), 1.3)) * (0.6 + 0.4 * U.mold);
                if (d >= big * 1.4) continue;
                float turn = (atan2(ddy, ddx) / 6.2831853 + 0.5) * 6.0;
                int ti = int(floor(turn));
                float a0 = tuni(s, 65u, ci * 7 + (ti % 6), cj), a1 = tuni(s, 65u, ci * 7 + ((ti + 1) % 6), cj);
                float rr = big * (0.7 + 0.6 * (a0 + (a1 - a0) * sm(turn - float(ti))));
                float dens = 1.0 - sstep(rr * 0.35, rr, d);
                if (dens <= 0.0) continue;
                Cell f3 = tcell(p, 3);
                float fy3 = y * 0.33 * 10.0;
                int gy = int(floor(fy3));
                dens *= 0.55 + 0.45 * noise2(s, 66u, f3.c, f3.f, gy, fy3 - float(gy));
                lift += dens * (0.5 + 2.5 * U.mold);
                out *= 1.0 - 0.55 * dens;
            }
        }
        if (U.vaseline > 0.0) {
            Cell sx = tcell(p, 600);
            if (tuni(s, 71u, sx.c, 0) < 0.2 + 0.8 * U.vaseline) {
                float a = 0.4 * tuni(s, 72u, sx.c, 0);
                float b = 0.6 + 0.4 * tuni(s, 73u, sx.c, 0);
                float taper = sstep(a, a + 0.05, sx.f) * sstep(b, b - 0.05, sx.f);
                if (taper > 0.0) {
                    Cell c8 = tcell(p, 80);
                    float yy = y * 5.0;
                    int cy = int(floor(yy));
                    float streak = pow(noise2(s, 74u, c8.c, c8.f, cy, yy - float(cy)), 1.5);
                    film = U.vaseline * 1.8 * (0.25 + 0.75 * streak) * taper;
                }
            }
        }
        TPt r; r.lift = lift; r.film = film; r.out = max(0.0, out);
        return r;
    }

    // ---- 1: sample the incoming signal in parallel ----
    // Borrow playback's luma/chroma buffers until vcr_demod. A first
    // recording needs no composite separation. Write its Y and IQ directly.
    kernel void vcr_input(constant VcrU& U [[buffer(0)]],
                          constant float& elapsed [[buffer(15)]],
                          texture2d<float, access::read> prior [[texture(2)]],
                          device float* rf [[buffer(2)]],
                          device float* inputY [[buffer(7)]],
                          device float2* inputC [[buffer(8)]],
                          device float2* iq [[buffer(13)]],
                          texture2d<float, access::read> src [[texture(0)]],
                          uint2 gid [[thread_position_in_grid]])
    {
        uint i = gid.x, y = gid.y;
        if (i >= U.n || y >= U.rows) return;
        int w = int(U.width);
        uint j = y * U.n + i;
        float u = (float(i) + 0.5) * U.dt;
        float ire = 0.0;
        float2 c = float2(0.0);
        if (u < SYNC_END) ire = -40.0;
        else if (u < ACT_S) {
            if (u >= BURST_S && u < BURST_E) c = BURST_DIR * U.burstAmp;
        } else if (u < ACT_S + ACT_L) {
            float xs = (u - ACT_S) / U.usPerPixel - 0.5;
            float x0 = floor(xs);
            float f = xs - x0;
            int ix = int(x0);
            float3 a = src.read(uint2(uint(clamp(ix, 0, w - 1)), y)).rgb;
            float3 b = src.read(uint2(uint(clamp(ix + 1, 0, w - 1)), y)).rgb;
            float3 q = rgb2yiq(mix(a, b, f));
            ire = 7.5 + 92.5 * q.x;
            c = q.yz;
            if (elapsed >= 0.0f) {
                // Residual low-frequency color-under at the edit. The old
                // track beats against the new one until the tape settles.
                float2 prev = rgb2yiq(prior.read(uint2(clamp(ix, 0, w - 1), y)).rgb).yz;
                float angle = 24.0f * elapsed + 0.019f * float(y) + 0.045f * u;
                float2 rot = float2(cos(angle), sin(angle));
                float leakage = 0.85f * exp(-5.4f * elapsed);
                c = c * (1.0f - 0.45f * leakage)
                    + leakage * (prev.x * rot + prev.y * float2(-rot.y, rot.x));
            }
        }
        if (U.link != 0u) {
            // A copy arrives over composite: color on the 3.58 MHz
            // subcarrier, inverted on alternate lines. The recorder traps
            // it out of the picture and demodulates it for the color.
            float th = 0.78539816 * float(i & 7u) + 3.14159265 * float(y & 1u);
            float cs = cos(th), sn = sin(th);
            float comp = ire + 92.5 * (c.x * cs + c.y * sn);
            inputY[j] = comp;
            inputC[j] = (2.0 / 92.5) * comp * float2(cs, sn);
        } else {
            if (U.limitY != 0) inputY[j] = ire;
            else rf[j] = ire;
            iq[j] = c;
        }
    }

    // Dubs already passed through a deck and a composite input trap.
    // Only the first recording has the source's full bandwidth.
    constant float recTaps[31] = {\(VcrChannel.recordTaps.map { String($0) }.joined(separator: ","))};
    kernel void vcr_limit(constant VcrU& U [[buffer(0)]],
                          device const float* inputY [[buffer(7)]],
                          device float* rf [[buffer(2)]],
                          uint2 gid [[thread_position_in_grid]]) {
        int i = int(gid.x), n = int(U.n), row = int(gid.y)*n;
        float y = inputY[row+i] * recTaps[0];
        for (int k = 1; k <= 30; k++)
            y += (inputY[row+max(0,i-k)] + inputY[row+min(n-1,i+k)]) * recTaps[k];
        rf[row+i] = y;
    }

    // EP detail emphasis. Boost small excursions above a 1 MHz low-pass,
    // limiting the extra boost on hard edges. Playback solves the inverse
    // quadratic and updates the same low-pass with the recovered signal.
    // Knee and gain are tuning choices.
    constant float DETAIL_STEP = \(Float(1 - exp(-2 * Double.pi / VcrChannel.sampleRate)));
    constant float KNEE = 6.0;

    // Only the recursive filters and FM phase need scan order. On a
    // copy, run the two independent signal paths concurrently.
    kernel void vcr_record(constant VcrU& U [[buffer(0)]],
                           device float* rf [[buffer(2)]],
                           device const float* inputY [[buffer(7)]],
                           device const float2* inputC [[buffer(8)]],
                           device float2* iq [[buffer(13)]],
                           uint2 gid [[thread_position_in_grid]])
    {
        uint y = gid.x;
        if (y >= U.rows) return;
        uint row = y * U.n;
        const uint lag = \(VcrStage.inputChromaDelay)u;
        if (gid.y == 1u) {
            float4 sI1 = float4(0.0), sI2 = sI1, sQ1 = sI1, sQ2 = sI1;
            for (uint i = 0; i < U.n + lag; i++) {
                // The line ends in blanking. Flush with zero composite.
                float2 d = i < U.n ? inputC[row + i] : float2(0.0);
                d.x = bq(sI2, bq(sI1, d.x, U.kb0, U.kb1, U.kb2, U.ka1, U.ka2), U.kb0, U.kb1, U.kb2, U.ka1, U.ka2);
                d.y = bq(sQ2, bq(sQ1, d.y, U.kb0, U.kb1, U.kb2, U.ka1, U.ka2), U.kb0, U.kb1, U.kb2, U.ka1, U.ka2);
                if (i >= lag) iq[row + i - lag] = d;
            }
            return;
        }
        // Align the trap output to the delayed chroma by shifting the
        // write index. Samples before sync are at the sync tip (-40 IRE).
        if (U.link != 0u) {
            int shift = int(U.lumaDelay) - int(lag);
            for (int i = 0; i < shift; i++) rf[row + uint(i)] = -40.0;
            float4 trapState = float4(-40.0);
            for (int i = 0; i < int(U.n) - shift; i++) {
                float comp = i < int(U.n) ? inputY[row + uint(i)] : 0.0;
                float l = bq(trapState, comp, U.nb0, U.nb1, U.nb2, U.na1, U.na2);
                if (i + shift >= 0) rf[row + uint(i + shift)] = l;
            }
        }
        // The record low-pass precedes the modulator on formats that use it.
        if (U.recLP != 0.0) {
            float4 s1 = float4(rf[row]), s2 = s1;
            for (uint i = 0; i < U.n; i++) {
                rf[row + i] = bq(s2, bq(s1, rf[row + i], U.r1b0, U.r1b1, U.r1b2, U.r1a1, U.r1a2),
                                 U.r2b0, U.r2b1, U.r2b2, U.r2a1, U.r2a2);
            }
        }
        float phase = 6.2831853 * tuni(U.seed ^ 0xA5A5u, U.field, int(y), 1);
        float xPrev = rf[row], ePrev = xPrev, trend = xPrev;
        for (uint i = 0; i < U.n; i++) {
            float ire = rf[row + i];
            if (U.detail > 0) {
                float h = ire - trend;
                trend += DETAIL_STEP * h;
                ire += U.detail * h * KNEE / (KNEE + abs(h));
            }
            // Main emphasis, then the white and dark clips.
            float e = U.emB0 * ire + U.emB1 * xPrev - U.emA1 * ePrev;
            xPrev = ire; ePrev = e;
            float ec = clamp(e, U.darkClip, U.whiteClip);
            float mhz = U.fmTip + (ec + 40.0) / U.irePerMHz;
            phase += 6.2831853 * mhz * U.dt;
            phase -= 6.2831853 * floor(phase / 6.2831853);
            // The FM, and the chroma to go under it — mixed onto the tape as
            // each track's head writes it (vcr_magnet).
            rf[row + i] = cos(phase);
        }
    }

    // ---- 2: the tape under each segment, across the head's width ----
    // And which tracks the head is over: its center track (nearest the
    // head) and the two beside it, each one's share of a full SP track's
    // output — at the other azimuth, after azimuth loss — for the FM and
    // for the color-under.
    struct TapeSegment {
        int center;
        float fm[3], color[3];
        float4 spacing, coating;
    };
    // Adjacent segment centers and how far the sample is between them.
    inline float segmentPair(uint2 gid, constant VcrU& U, thread uint& a, thread uint& b) {
        float sf = (float(gid.x) + 0.5) / \(VcrChannel.segment).0 - 0.5;
        uint i = uint(clamp(int(floor(sf)), 0, int(U.segs) - 1));
        a = gid.y * U.segs + i;
        b = gid.y * U.segs + min(i + 1u, U.segs - 1u);
        return saturate(sf - float(i));
    }
    kernel void vcr_tape(constant VcrU& U [[buffer(0)]],
                         device const VcrLine* lines [[buffer(1)]],
                         device TapeSegment* seg [[buffer(3)]],
                         uint2 gid [[thread_position_in_grid]])
    {
        if (gid.x >= U.segs || gid.y >= U.rows) return;
        VcrLine L = lines[gid.y];
        float u = (float(gid.x) + 0.5) * \(VcrChannel.segment).0 * U.dt;
        float along = L.along0 + u / U.lineUS * U.lineLength;
        float delta = L.delta0 + L.deltaSlope * (along - L.along0);
        TapeSegment s;
        float out = 0.0;
        for (int k = 0; k < 4; k++) {
            float across = -delta * U.pitch + (float(k) - 1.5) * 0.25 * U.headW;
            TPos p;
            p.base = L.originBase;
            p.off = L.originOffset + (along * U.cosA - across * U.sinA) * 10.0;
            p.y = U.trackStart + along * U.sinA + across * U.cosA;
            TPt t = tapeAt(p, U);
            s.spacing[k] = t.lift + L.spacing + max(t.film, L.grease);
            s.coating[k] = t.out;
            out += t.out;
        }
        float g = 0.25 * out * L.gain;
        // Modulation noise: the coating's grain under the head — its output
        // wavers a little from one stretch of track to the next, whatever
        // is recorded there. The FM's limiter takes it off the picture; the
        // color-under has no limiter, so strong color wavers with it.
        if (U.modNoise > 0.0) g *= max(0.0, 1.0 + U.modNoise * gauss(U.seed ^ 0x6d6f64u, U.field, int(gid.x), int(gid.y)));
        int kc = int(floor(delta + 0.5));
        float lo = delta * U.pitchUM - 0.5 * U.headUM, hi = delta * U.pitchUM + 0.5 * U.headUM;
        s.center = kc;
        for (int t = 0; t < 3; t++) {
            int k = kc - 1 + t;
            float c = float(k) * U.pitchUM;
            float o = max(0.0, min(hi, c + 0.5 * U.trackUM) - max(lo, c - 0.5 * U.trackUM));
            float share = o / U.refUM * g;
            bool same = (k & 1) == 0;
            s.fm[t] = same ? share : share * sincf(U.azF * o);
            s.color[t] = same ? share : share * sincf(U.azC * o);
        }
        seg[gid.y * U.segs + gid.x] = s;
    }

    // ---- rainbow noise: the recordings that were there before ----
    // What is left of them comes as bands (RainbowNoise.swift): band `k`'s
    // color at the old timing `tx` (µs), `v` of the way down the picture.
    // Returns the color (xy), where in its own line that is (z, µs: also its
    // carrier's phase) and how many lines along (w). As Intensity rises
    // more of them are there:
    //   0     the last recording's burst: the stripe, 2.5 µs wide;
    //   1-3   the bursts of recordings before that one, fainter, each at
    //         its own timing, drifting and wandering on its own (smooth
    //         noise);
    //   4-5   things in the old picture with strong color, 3.5-8 µs wide;
    //   6-7   and large ones, 9-20 µs.
    // The picture's things have soft, uneven edges (two octaves of noise
    // down the picture), don't fill the height, sway a little, and change
    // place, size and hue when the old recording cuts to another shot
    // (held values, each for 1.5-5 s).
    constant uint OLD_BANDS = 8u;
    inline float4 oldBand(uint k, float tx, float v, constant VcrU& U) {
        uint s = U.seed ^ 0x52414eu;
        uint key = 300u + 16u * k;
        float amt = U.oldAmount, t = U.oldTime;
        float start = BURST_S, width = BURST_E - BURST_S, off = 0.0, soft = 0.0, gate;
        float2 c = BURST_DIR * U.burstAmp;
        if (k == 0u) {
            gate = saturate(amt / 0.08);
        } else if (k < 4u) {
            gate = saturate((amt - (0.2 + 0.25 * float(k - 1u))) / 0.12);
            if (gate <= 0.0) return float4(0.0);
            gate *= 0.35 + 0.45 * tuni(s, key, 0, 0);
            float tw = t * 0.35;
            int ti = int(floor(tw));
            off = U.lineUS * tuni(s, key + 1u, 0, 0) + t * 90.0 * (tuni(s, key + 2u, 0, 0) - 0.5)
                + 8.0 * (2.0 * noise1(s, key + 3u, ti, tw - float(ti)) - 1.0);
        } else {
            bool wide = k >= 6u;
            float th = wide ? (k == 6u ? 0.78 : 0.9) : (k == 4u ? 0.35 : 0.6);
            gate = saturate((amt - th) / 0.12);
            if (gate <= 0.0) return float4(0.0);
            float te = t / (1.5 + 3.5 * tuni(s, key, 0, 0)) + tuni(s, key + 1u, 0, 0);
            int e = int(floor(te));
            width = wide ? 9.0 + 11.0 * tuni(s, key + 2u, e, 0) : 3.5 + 4.5 * tuni(s, key + 2u, e, 0);
            float tw = t * 0.5;
            int ti = int(floor(tw));
            float y1 = v * 3.0, y2 = v * 9.0, y3 = v * 2.5;
            int i1 = int(floor(y1)), i2 = int(floor(y2)), i3 = int(floor(y3));
            float wob = (2.0 * noise1(s, key + 5u, i1 + e * 37, y1 - float(i1)) - 1.0)
                + 0.5 * (2.0 * noise1(s, key + 6u, i2 + e * 53, y2 - float(i2)) - 1.0);
            start = ACT_S + (ACT_L - width) * tuni(s, key + 3u, e, 0)
                + (wide ? 3.0 : 1.5) * (2.0 * noise1(s, key + 4u, ti, tw - float(ti)) - 1.0)
                + (wide ? 2.5 : 1.0) * wob;
            gate *= smoothstep(0.3, 0.5, noise1(s, key + 7u, i3 + e * 71, y3 - float(i3)));
            float ph = 6.2831853 * tuni(s, key + 8u, e, 0);
            c = (1.1 + 0.7 * tuni(s, key + 9u, e, 0)) * U.burstAmp * float2(cos(ph), sin(ph));
            soft = 0.6;
        }
        float w = (tx + off) / U.lineUS;
        float wl = floor(w);
        float uo = (w - wl) * U.lineUS;
        float in = soft > 0.0
            ? smoothstep(start - soft, start + soft, uo) * (1.0 - smoothstep(start + width - soft, start + width + soft, uo))
            : float(uo >= start && uo < start + width);
        return float4(c * (gate * in), uo, wl);
    }

    // ---- 3: what is magnetized under the head ----
    // Each track's FM, and its chroma turned the way its own head turned
    // it, mixed in the head's shares of them. A neighbor's lines sit 1.5
    // lines along (SP) from the head's own: that line's signal, aligned.
    kernel void vcr_magnet(constant VcrU& U [[buffer(0)]],
                           device const VcrLine* lines [[buffer(1)]],
                           device const float* rf [[buffer(2)]],
                           device const TapeSegment* seg [[buffer(3)]],
                           device float* mag [[buffer(4)]],
                           device const float2* iq [[buffer(13)]],
                           uint2 gid [[thread_position_in_grid]])
    {
        if (gid.x >= U.n || gid.y >= U.rows) return;
        uint b0, b1;
        float t = segmentPair(gid, U, b0, b1);
        // Across a change of center track the shares belong to different
        // tracks: take the nearer segment's.
        if (seg[b0].center != seg[b1].center) t = t < 0.5 ? 0.0 : 1.0;
        int kc = seg[t < 0.5 ? b0 : b1].center;
        float gF[3], gC[3];
        for (int k = 0; k < 3; k++) {
            gF[k] = mix(seg[b0].fm[k], seg[b1].fm[k], t);
            gC[k] = mix(seg[b0].color[k], seg[b1].color[k], t);
        }
        int own = lines[gid.y].head == 0u ? 1 : -1;
        float ang = U.cuStep * float(gid.x);
        float ca = cos(ang), sa = sin(ang);
        float acc = 0.0;
        for (int k3 = 0; k3 < 3; k3++) {
            if (gF[k3] == 0.0 && gC[k3] == 0.0) continue;
            int k = kc - 1 + k3;
            int m = int(floor(float(kc - k) * U.rowsPerTrack + 0.5));
            int row = clamp(int(gid.y) + m, 0, int(U.rows) - 1);
            uint s = uint(row) * U.n + gid.x;
            int sense = (k & 1) == 0 ? own : -own;
            float2 cs = quarter(ca, sa, turns(sense, row));
            float2 c2 = iq[s];
            float under = U.chromaLevel * (c2.x * cs.x - c2.y * cs.y);
            acc += gF[k3] * rf[s] + gC[k3] * under;
        }
        // Rainbow noise: what is left of the recording before this one,
        // where the tape wasn't erased. Its color-under at its own timing:
        // the same carrier (40 cycles a line), so the old timing is also
        // its phase. Of its tracks, those of this head's azimuth come back
        // turned the way this head's own are; the others' color the comb
        // filter cancels, so they are left out.
        float old = lines[gid.y].oldLevel;
        if (old > 0.0) {
            float tx = (float(gid.x) + 0.5) * U.dt + lines[gid.y].oldShift;
            float v = float(gid.y) / float(U.rows);
            float sum = 0.0;
            for (uint k = 0u; k < OLD_BANDS; k++) {
                float4 b = oldBand(k, tx, v, U);
                if (b.x != 0.0 || b.y != 0.0) {
                    float ao = U.cuStep * b.z / U.dt;
                    float2 cs = quarter(cos(ao), sin(ao), turns(own, int(gid.y) + int(b.w)));
                    sum += b.x * cs.x - b.y * cs.y;
                }
            }
            acc += (gC[0] + gC[1] + gC[2]) * old * U.chromaLevel * sum;
        }
        mag[gid.y * U.n + gid.x] = acc;
    }

    // ---- 4: the head reads it: spacing and gap losses, plus noise ----
    inline float headResponse(device const float* mag, int i, int last,
                              device const float* bank, int l0, float t) {
        const int R = \(VcrChannel.reach);
        const int taps = 2 * R + 1;
        device const float* k0 = bank + l0 * taps;
        device const float* k1 = k0 + taps;
        float acc = 0.0;
        #pragma clang loop unroll_count(8)
        for (int k = -R; k <= R; k++) {
            int j = clamp(i - k, 0, last);
            float w = mix(k0[k + R], k1[k + R], t);
            acc += w * mag[j];
        }
        return acc;
    }
    // Spacing loss is exponential. Where a scratch lifts part of the
    // head, the part still in contact can carry much of the FM. Sum the
    // four responses in proportion to the coating left under each strip.
    // The track mix already accounts for the total amount of coating.
    inline float headPickup(device const float* mag, int i, int last, device const float* bank,
                            float4 spacing, float4 coating, float maxSpacing, int levels) {
        float4 lv = sqrt(saturate(spacing / maxSpacing)) * float(levels - 1);
        int4 l0 = min(int4(lv), int4(levels - 2));
        float4 t = lv - float4(l0);
        if (all(spacing == spacing.x)) return headResponse(mag, i, last, bank, l0.x, t.x);
        float total = dot(coating, float4(1.0));
        float4 w = total > 0.0 ? coating / total : float4(0.25);
        // Interpolation within one bank interval is linear, so nearby
        // spacings still need only a single convolution.
        if (all(l0 == l0.x)) return headResponse(mag, i, last, bank, l0.x, dot(w, t));
        float acc = 0.0;
        for (int k = 0; k < 4; k++) acc += w[k] * headResponse(mag, i, last, bank, l0[k], t[k]);
        return acc;
    }
    kernel void vcr_play(constant VcrU& U [[buffer(0)]],
                         device const VcrLine* lines [[buffer(1)]],
                         device const TapeSegment* seg [[buffer(3)]],
                         device const float* mag [[buffer(4)]],
                         device float* pb [[buffer(5)]],
                         device const float* bank [[buffer(11)]],
                         uint2 gid [[thread_position_in_grid]])
    {
        if (gid.x >= U.n || gid.y >= U.rows) return;
        uint row = gid.y * U.n;
        int i = int(gid.x);
        uint b0, b1;
        float t = segmentPair(gid, U, b0, b1);
        float4 d = mix(seg[b0].spacing, seg[b1].spacing, t);
        float4 coating = mix(seg[b0].coating, seg[b1].coating, t);
        uint offset = lines[gid.y].head * U.levels * (2u * U.reach + 1u);
        float acc = headPickup(mag + row, i, int(U.n) - 1, bank + offset, d, coating, U.maxSpacing, int(U.levels));
        acc += U.noise * gauss(U.seed ^ 0x51u, U.field, i, int(gid.y));
        pb[row + uint(i)] = acc;
    }

    // ---- 5: the FM band as an analytic signal ----
    kernel void vcr_fmband(constant VcrU& U [[buffer(0)]],
                           device const float* pb [[buffer(5)]],
                           device float2* z [[buffer(6)]],
                           device const float2* taps [[buffer(12)]],
                           device float4* envelope [[buffer(13)]],
                           uint2 gid [[thread_position_in_grid]])
    {
        uint start = 4u * gid.x;
        if (start >= U.n || gid.y >= U.rows) return;
        uint row = gid.y * U.n;
        int i = int(start);
        const int R = \(VcrChannel.fmReach);
        int last = int(U.n) - 1;
        // Four adjacent outputs share 94 of 95 input samples. Slide the
        // window one sample per tap, keeping each sum in its original order.
        float4 window = float4(pb[row + uint(min(i + R + 1, last))],
                               pb[row + uint(min(i + R + 2, last))],
                               pb[row + uint(min(i + R + 3, last))], 0.0);
        float4 re = float4(0.0), im = float4(0.0);
        #pragma clang loop unroll_count(8)
        for (int k = -R; k <= R; k++) {
            int j = clamp(i - k, 0, last);
            window = float4(pb[row + uint(j)], window.xyz);
            float2 tap = taps[k + R];
            re += tap.x * window;
            im += tap.y * window;
        }
        for (uint j = 0; j < 4u && start + j < U.n; j++)
            z[row + start + j] = float2(re[j], im[j]);
        // The detector walks one whole line per thread. Store groups of
        // four amplitudes side by side across lines for coalesced reads.
        envelope[gid.x * U.rows + gid.y] = sqrt(re * re + im * im);
    }

    inline float biquad(thread float4& s, float x, float b0, float b1, float b2, float a1, float a2) {
        // s = (x1, x2, y1, y2)
        float y = b0 * x + b1 * s.x + b2 * s.y - a1 * s.z - a2 * s.w;
        s = float4(x, s.x, y, s.z);
        return y;
    }

    // The detector always watches the original FM. Even with compensation
    // off the color loop needs to know whether a burst was reliable.
    kernel void vcr_detect(constant VcrU& U [[buffer(0)]],
                           device const float4* envelope [[buffer(13)]],
                           device uchar4* flags [[buffer(4)]],
                           uint y [[thread_position_in_grid]])
    {
        if (y >= U.rows) return;
        // Follow sudden losses against a peak that decays over ~30 µs.
        // Initialize from the sync tip. Each line has 1820 samples.
        float env = envelope[y].x;
        float4 top = float4(env);
        for (uint i = 0; i < 30u; i++) top = max(top, envelope[i * U.rows + y]);
        float ref = max(max(top.x, top.y), max(top.z, top.w));
        int hold = 0;
        uint groups = U.n / 4u;
        for (uint i = 0; i < groups; i++) {
            float4 mag = envelope[i * U.rows + y];
            uchar4 mask;
            #pragma unroll
            for (uint j = 0; j < 4u; j++) {
                env += DOC_STEP * (mag[j] - env);
                ref = env > ref ? ref + 0.05 * (env - ref) : ref * 0.99885;
                // The LP and EP heads' noise floors follow their track widths.
                float on = max(0.9 * U.noise, U.docOn * ref);
                float off = max(1.36 * U.noise, U.docOff * ref);
                if (hold > 0) hold = env > off ? hold - 1 : DOC_HOLD;
                else if (env < on) hold = DOC_HOLD;
                mask[j] = hold > 0;
            }
            flags[y * groups + i] = mask;
        }
    }

    // Allow half a microsecond of signal-path delay relative to the
    // detector. The switch closes earlier, but still releases only after
    // the carrier has held up for the original hold time. A detector
    // pulse lasts at least DOC_HOLD samples, so these windows overlap.
    inline bool replacing(device const uchar* flags, uint row, int j, int n) {
        return flags[row + j] || flags[row + min(n - 1, j + DOC_HOLD)];
    }

    // Recirculating one-line delay. A trip has the baseband response of
    // [1,2,1]/4 around the FM carrier. k trips give the binomial weights
    // of order 2k. Rotate the side taps onto the carrier before summing
    // or the delay would notch out the very signal it should preserve.
    inline float2 delayedFM(device const float2* z, device const uchar* flags,
                            uint row, int j, int n, int trips, int stride, float angle) {
        float2 center = z[row + j], sum = center;
        float weight = 1.0f;
        for (int d = 1; d <= trips; d++) {
            weight *= float(trips - d + 1) / float(trips + d);
            int left = j - d * stride, right = j + d * stride;
            float a = angle * float(d * stride);
            float2 r = float2(cos(a), sin(a));
            float2 lo = center, hi = center;
            if (left >= 0 && !replacing(flags, row, left, n)) {
                float2 v = z[row + left];
                lo = v * r.x + float2(-v.y, v.x) * r.y;
            }
            if (right < n && !replacing(flags, row, right, n)) {
                float2 v = z[row + right];
                hi = v * r.x - float2(-v.y, v.x) * r.y;
            }
            sum += weight * (lo + hi);
        }
        // Overall gain cancels at the limiter. Only sideband loss remains.
        return sum;
    }

    // A 1H delay spans about two rows at 480p. Round the full elapsed
    // distance once so fractional rows don't accumulate over many trips.
    inline uint delayRows(uint trips, uint linesPerField) {
        return uint(round(float(trips) * max(1.0f, float(linesPerField) / 262.5f)));
    }

    kernel void vcr_switch(constant VcrU& U [[buffer(0)]],
                           device const float2* z [[buffer(6)]],
                           device const uchar* flags [[buffer(4)]],
                           device uchar* delay [[buffer(2)]],
                           device float2* selected [[buffer(13)]],
                           uint2 gid [[thread_position_in_grid]])
    {
        if (gid.x >= U.n || gid.y >= U.rows) return;
        uint pos = gid.y * U.n + gid.x;
        float2 carrier = z[pos];
        uchar trips = 0;
        if (replacing(flags, gid.y * U.n, int(gid.x), int(U.n))) {
            // Follow the switch history at this instant back to its source.
            // If the delay has run out or there is no earlier row, pass RF
            // from the head. The small timing error is common to a line.
            int j = int(gid.x);
            for (uint k = 1; k <= 12; k++) {
                uint back = delayRows(k, U.linesPerField);
                if (back > gid.y) break;
                uint row = (gid.y - back) * U.n;
                float slip = tuni(U.seed, U.field, int(gid.y - back), 103);
                j = clamp(j + int(round((slip - 0.5) * 3.0)), 0, int(U.n) - 1);
                if (replacing(flags, row, j, int(U.n))) continue;
                float mid = U.fmTip + 90.0f / U.irePerMHz;
                // Wider-band decks use shorter delay-filter taps.
                int stride = int(round(0.25f / (mid * U.dt)));
                carrier = delayedFM(z, flags, row, j, int(U.n), int(k), stride, 6.2831853f * mid * U.dt);
                trips = uchar(k);
                break;
            }
        }
        selected[pos] = carrier;
        delay[pos] = trips;
    }

    // An angle discriminator is already insensitive to carrier amplitude.
    // At a splice the phase can jump either way. A polarity switch fed by
    // the limiter and its quarter-cycle delay measures the fraction of the
    // interval with unlike signs: abs(wrapped phase difference) / pi.
    inline float fmAngle(float2 prev, float2 c) {
        return atan2(prev.x * c.y - prev.y * c.x, prev.x * c.x + prev.y * c.y);
    }

    inline float carrierStep(device const float2* z, device const uchar* delay,
                             uint pos, uint i, bool compensate, float quarter) {
        if (i == 0u) return 0.0f;
        uint lag = min(i, uint(round(quarter)));
        if (compensate && (delay[pos] != delay[pos - 1u] || delay[pos - 1u] != delay[pos - lag])) {
            // Interpolate the aperture in phase, on one side of the cut.
            // Rounding it to two samples alone centers a random splice on
            // 3.58 MHz (nearly black on VHS), biasing the spark polarity.
            float slope = M_PI_2_F / quarter;
            if (delay[pos] == delay[pos - 1u]) slope = fmAngle(z[pos - 1u], z[pos]);
            else if (i >= 2u && delay[pos - 1u] == delay[pos - 2u]) slope = fmAngle(z[pos - 2u], z[pos - 1u]);
            float angle = abs(fmAngle(z[pos - lag], z[pos]) + (quarter - float(lag)) * slope);
            return min(angle, 2.0f * M_PI_F - angle) / quarter;
        }
        return fmAngle(z[pos - 1u], z[pos]);
    }

    kernel void vcr_demod(constant VcrU& U [[buffer(0)]],
                          device const VcrLine* lines [[buffer(1)]],
                          device const uchar* delay [[buffer(2)]],
                          device const float* pb [[buffer(5)]],
                          device const float2* z [[buffer(6)]],
                          device float* luma [[buffer(7)]],
                          device float2* chroma [[buffer(8)]],
                          uint2 gid [[thread_position_in_grid]])
    {
        uint i = gid.x, y = gid.y;
        if (i >= U.n || y >= U.rows) return;
        uint row = y * U.n;
        uint pos = row + i;
        float dphi = carrierStep(z, delay, pos, i, U.doc != 0u,
                                 0.25f / ((U.fmTip + 90.0f / U.irePerMHz) * U.dt));
        float mhz = clamp(dphi / (6.2831853 * U.dt), U.fmLo, U.fmHi);
        luma[row + i] = (mhz - U.fmTip) * U.irePerMHz - 40.0;
        // Color-under: mix down, turning this line's phase back the way the
        // head's own track turned it, then zero-phase low-pass twice (8th
        // order).
        // Tape and head wear don't fade the color (DeckParams.colorBoost):
        // the color path hears this line's playback raised to what a new
        // tape and head would give. The head's noise (recomputed, the same
        // samples vcr_play added) comes up only by the head's own share
        // (colorNoise), as under a deck's ACC: a worn head's color gets
        // noisy, a worn tape's doesn't. The picture keeps its worn signal.
        // The carrier it is mixed down with follows the tape's timing (the
        // deck locks it to the sync pulses coming off the tape). Where the
        // timing has just jumped it hasn't caught up yet, and the color
        // comes back turned by what it is still out by: colorPhase,
        // changing along the line as it closes the gap.
        int q = turns(lines[y].head == 0u ? 1 : -1, int(y));
        float boost = lines[y].colorBoost, rise = lines[y].colorNoise;
        float ph0 = lines[y].colorPhase, phs = lines[y].colorSlope * U.dt;
        float a = U.cuStep * float(i) + ph0 + phs * (float(i) + 0.5);
        float2 cs = quarter(cos(a), sin(a), q);
        float x = pb[row + i];
        if (boost != 1.0) x = boost * x - (boost - rise) * U.noise * gauss(U.seed ^ 0x51u, U.field, int(i), int(y));
        chroma[row + i] = x * float2(cs.x, -cs.y);
    }

    // Two independent lanes per line. Reuse the RF buffer for the canceller.
    kernel void vcr_line(constant VcrU& U [[buffer(0)]],
                         device float* luma [[buffer(7)]],
                         device float2* chroma [[buffer(8)]],
                         device float* lowPass [[buffer(2)]],
                         uint2 gid [[thread_position_in_grid]])
    {
        uint y = gid.x;
        if (y >= U.rows) return;
        uint row = y * U.n, N = U.n;
        if (gid.y == 1u) {
            for (int pass = 0; pass < 2; pass++) {
                float4 sr = float4(0.0), si = float4(0.0);
                for (uint i = 0; i < N; i++) {
                    float2 c = chroma[row + i];
                    chroma[row + i] = float2(biquad(sr, c.x, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2),
                                             biquad(si, c.y, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2));
                }
                sr = float4(0.0); si = float4(0.0);
                for (int i = int(N) - 1; i >= 0; i--) {
                    float2 c = chroma[row + uint(i)];
                    chroma[row + uint(i)] = float2(biquad(sr, c.x, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2),
                                                   biquad(si, c.y, U.cb0, U.cb1, U.cb2, U.ca1, U.ca2));
                }
            }
            // Mixing halves the amplitude; recover chroma units.
            float k = 2.0 / U.chromaLevel;
            for (uint i = 0; i < N; i++) chroma[row + i] *= k;
            return;
        }
        // Luma: zero-phase low-pass (two sections forward, then backward),
        // de-emphasis, and the noise canceller.
        float4 s = float4(luma[row]), s2 = float4(luma[row]);
        for (uint i = 0; i < N; i++)
            luma[row + i] = biquad(s2, biquad(s, luma[row + i], U.lb0, U.lb1, U.lb2, U.la1, U.la2),
                                   U.l2b0, U.l2b1, U.l2b2, U.l2a1, U.l2a2);
        s = float4(luma[row + N - 1]); s2 = s;
        for (int i = int(N) - 1; i >= 0; i--)
            luma[row + uint(i)] = biquad(s2, biquad(s, luma[row + uint(i)], U.lb0, U.lb1, U.lb2, U.la1, U.la2),
                                         U.l2b0, U.l2b1, U.l2b2, U.l2a1, U.l2a2);
        float xp = luma[row], yp = luma[row], low = luma[row], trend = xp;
        for (uint i = 0; i < N; i++) {
            float x = luma[row + i];
            float v = U.deB0 * x + U.deB1 * xp - U.deA1 * yp;
            xp = x; yp = v;
            if (U.detail > 0) {
                float z = v - trend;
                float b = KNEE * (1.0 + U.detail) - abs(z);
                float h = sign(z) * 0.5 * (sqrt(b*b + 4.0 * KNEE * abs(z)) - b);
                v = trend + h;
                trend += DETAIL_STEP * h;
            }
            luma[row + i] = v;
            // The canceller's low-pass, forward.
            low += NC_STEP * (v - low);
            lowPass[row + i] = low;
        }
        // The canceller: what lies above its corner, clipped, comes off.
        // (Its low-pass runs both ways, as the luma filter does, so what it
        // takes from an edge it takes evenly from both sides.)
        low = lowPass[row + N - 1];
        for (int i = int(N) - 1; i >= 0; i--) {
            low += NC_STEP * (lowPass[row + uint(i)] - low);
            float v = luma[row + uint(i)];
            // EP has already attenuated fine grain in de-emphasis.
            // Back off the canceller by the small-signal gain so the two
            // stages together don't erase low-contrast texture.
            v -= clamp(v - low, -U.ncClip, U.ncClip) / (1.0 + U.detail);
            lowPass[row + uint(i)] = v;
        }
    }

    // ---- 6b: the comb filter ----
    // Each line's color averaged with the line before through a one-line
    // delay. The head's own color comes back the same on both; color picked
    // up off a neighboring track (turned the other way when it was
    // recorded) comes back reversed on alternate lines, and cancels. It
    // costs half the color's vertical detail, as on every VHS deck.
    kernel void vcr_comb(constant VcrU& U [[buffer(0)]],
                         device const float* picture [[buffer(2)]],
                         device float* luma [[buffer(7)]],
                         device const float2* chroma [[buffer(8)]],
                         device float2* combed [[buffer(14)]],
                         uint2 gid [[thread_position_in_grid]])
    {
        uint i = gid.x, y = gid.y;
        if (i >= U.n || y >= U.rows) return;
        // Aperture correction follows the shared playback filters.
        uint row = y * U.n;
        float v = picture[row + i];
        if (U.sharp != 0.0) {
            uint left = i - min(i, U.sharpStep), right = min(i + U.sharpStep, U.n - 1u);
            float side = 0.5 * (picture[row + left] + picture[row + right]);
            v += U.sharp * (v - side);
        }
        luma[row + i] = v;
        uint prev = y > 0u ? y - 1u : y;
        combed[y * U.n + i] = 0.5 * (chroma[y * U.n + i] + chroma[prev * U.n + i]);
    }

    // Measure the burst on each line in the original summation order.
    // The detector checks the enclosing whole samples, the average only
    // the centers inside the gate. Only the control loop depends on y-1.
    kernel void vcr_burst(constant VcrU& U [[buffer(0)]],
                          device const uchar* flags [[buffer(4)]],
                          device float2* burst [[buffer(9)]],
                          device float4* color [[buffer(10)]],
                          device const float2* combed [[buffer(14)]],
                          uint y [[thread_position_in_grid]])
    {
        if (y >= U.rows) return;
        uint b0 = uint((BURST_S + 0.3) / U.dt), b1 = min(U.n, uint((BURST_E - 0.3) / U.dt) + 1u);
        uint row = y * U.n, prev = (y > 0u ? y - 1u : y) * U.n;
        float2 b = float2(0.0);
        int cnt = 0;
        bool lost = false;
        for (uint i = b0; i < b1; i++) {
            float u = (float(i) + 0.5) * U.dt;
            if (u >= BURST_S + 0.3 && u < BURST_E - 0.3) { b += combed[row + i]; cnt++; }
            lost = lost || flags[row + i] || flags[prev + i];
        }
        burst[y] = b / float(max(cnt, 1));
        color[y] = float4(0.0, 0.0, 0.0, lost ? 1.0 : 0.0);
    }

    // ---- 7: ACC, APC and color killer, down the field ----
    // Both angles lie in [-π, π]. Wrap the difference before filtering
    // so a burst going from +179° to -179° moves the loop by 0.7°.
    inline float followBurst(float phase, float measured, float strength = 1.0f) {
        float delta = measured - phase;
        if (delta > M_PI_F) delta -= 2.0f * M_PI_F;
        if (delta < -M_PI_F) delta += 2.0f * M_PI_F;
        float next = phase + (0.35f * strength) * delta;
        if (next > M_PI_F) next -= 2.0f * M_PI_F;
        if (next < -M_PI_F) next += 2.0f * M_PI_F;
        return next;
    }

    inline void trackBursts(uint rows, float nominal, float linesPerField,
                            device const float2* burst, device float4* color) {
        // Measure time in NTSC lines, including when one line spans several
        // output rows. The detector's old 0.2 per 480-row sample is ~2.25 H.
        float h = 262.5f / linesPerField;
        const float detectorTime = 2.25f, switchTime = 2.0f;
        float detect = 1.0f - exp(-h / detectorTime);
        float fade = 1.0f - exp(-h / switchTime);
        float2 ref = BURST_DIR * nominal;
        float gain = 1.0, phase = 0.0, killer = 1.0, level = -1.0;
        float held = 0.0, envelope = 1.0;
        bool on = true;
        for (uint y = 0; y < rows; y++) {
            float2 b = burst[y];
            float mag = length(b);
            float ratio = mag / nominal;
            // The FM dropout flag covers both rows of the comb. A shallow
            // scratch can also spoil the burst without tripping that flag.
            bool lost = color[y].w > 0.5;
            if (!lost) {
                if (level < 0.0) level = mag;
                lost = mag < 0.6 * level;
                level += (lost ? 0.12 : 0.5) * (mag - level);
            }
            if (!lost && ratio > 0.05) {
                // Weak bursts exert less pull on the oscillator. Reach
                // normal loop gain 6 dB above the 0.08 turn-on threshold.
                float strength = min(1.0f, (ratio - 0.05f) / (0.16f - 0.05f));
                float err = atan2(ref.x * b.y - ref.y * b.x, ref.x * b.x + ref.y * b.y);
                phase = followBurst(phase, err, strength);

                // Allow ordinary ACC some overshoot. Beyond 20% headroom
                // an overload charges the peak detector (1/gain) quickly,
                // limiting even a very strong return to about 4/3 level.
                float normal = gain + 0.3f * (nominal / mag - gain);
                float stored = 1.0f / gain;
                float peak = stored + 0.75f * (ratio - 1.2f * stored);
                gain = clamp(min(normal, 1.0f / peak), 0.3f, 20.0f);
            }

            // One missed burst holds everything. After two lines the
            // detector can still see the low-frequency color carrier even
            // if the FM detector says the luma is gone. A bad key can
            // discharge the detector but cannot establish a fresh lock.
            held = lost ? held + h : 0.0f;
            float target = on ? 1.0f : 0.0f;
            envelope += fade * (target - envelope);
            if (!lost || held > 2.0f) {
                float sample = lost ? min(killer, ratio) : min(1.0f, ratio);
                float alpha = detect;
                if (lost && held - h < 2.0f) alpha = 1.0f - exp(-(held - 2.0f) / detectorTime);
                killer += alpha * (sample - killer);
                float threshold = on ? 0.05f : 0.08f;
                if (on ? killer < threshold : killer > threshold) {
                    // The switch moved partway through this row. The ratio
                    // of detector errors gives exp(-time since crossing / τ).
                    // Apply the new bias for just that part of the row.
                    float remaining = saturate((killer - sample) / (threshold - sample));
                    float step = 1.0f - pow(remaining, detectorTime / switchTime);
                    envelope += (on ? -step : step);
                    on = !on;
                }
            }
            float outputGain = gain * envelope;
            color[y] = float4(cos(-phase), sin(-phase), outputGain < 1e-4 ? 0.0 : outputGain, 0.0);
        }
    }

    kernel void vcr_acc(constant VcrU& U [[buffer(0)]],
                        device const float2* burst [[buffer(9)]],
                        device float4* color [[buffer(10)]],
                        uint tid [[thread_position_in_grid]])
    {
        if (tid == 0u) trackBursts(U.rows, U.burstAmp, float(U.linesPerField), burst, color);
    }

    // ---- 8: back to pixels ----
    kernel void vcr_out(constant VcrU& U [[buffer(0)]],
                        device const float* luma [[buffer(7)]],
                        device const float2* chroma [[buffer(14)]],
                        device const float4* color [[buffer(10)]],
                        texture2d<float, access::write> dst [[texture(1)]],
                        uint2 gid [[thread_position_in_grid]])
    {
        if (gid.x >= U.width || gid.y >= U.rows) return;
        float u0 = ACT_S + float(gid.x) * U.usPerPixel;
        int n0 = int(floor(u0 / U.dt));
        int n1 = max(n0 + 1, int(floor((u0 + U.usPerPixel) / U.dt)));
        n1 = min(n1, int(U.n));
        float ire = 0.0;
        float2 c = float2(0.0);
        for (int i = n0; i < n1; i++) {
            ire += luma[gid.y * U.n + uint(i)];
            c += chroma[gid.y * U.n + uint(i)];
        }
        float cnt = float(n1 - n0);
        ire /= cnt; c /= cnt;
        float4 rc = color[gid.y];
        float2 iq = float2(c.x * rc.x - c.y * rc.y, c.x * rc.y + c.y * rc.x) * rc.z;
        float3 yiq = float3((ire - 7.5) / 92.5, iq.x, iq.y);
        dst.write(float4(clamp(yiq2rgb(yiq), 0.0, 1.0), 1.0), gid);
    }
    """
}
