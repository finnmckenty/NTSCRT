import XCTest
@testable import CrtCodec
import CrtCore

/// Repeat motion with its Burn, the Pattern of the random faults, the
/// camera's exposure and white balance lag, and the retired Fixed bitrate.
extension DigitalVideoTests {

    private var stream: [String: Double] {
        ["frame_rate": 30, "fields": 0, "sensor_noise": 0, "noise_reduction": 0, "quality": 0.8,
         "chroma": 2, "keyframe_interval": 3]
    }

    private func with(_ base: [String: Double], _ more: [String: Double]) -> DigitalSettings {
        DigitalSettings(values: base.merging(more) { _, n in n })
    }

    // MARK: - off by default

    func testTheNewControlsStartNeutral() {
        let s = DigitalSettings()
        for id in ["repeat_motion", "exposure_lag", "white_balance_lag", "fixed_bitrate"] { XCTAssertEqual(s[id], 0, id) }
        XCTAssertEqual(s.pattern, 1)
        for f in DigitalFormat.all {
            for id in ["repeat_motion", "exposure_lag", "white_balance_lag", "fixed_bitrate"] {
                XCTAssertEqual(DigitalSettings(values: f.values)[id], 0, "\(f.id) \(id)")
            }
        }
        // Burn works on Repeat motion, and Pattern on the faults: alone,
        // neither touches the picture.
        let plain = played(with(stream, [:]), frames: 12, cut: 6)
        XCTAssertEqual(played(with(stream, ["repeat_burn": 1, "pattern": 5]), frames: 12, cut: 6), plain)
    }

    // MARK: - repeat motion

    /// While a frame repeats, what the source does no longer matters: the
    /// decoder is only handed that one frame.
    func testARepeatIgnoresTheFramesThatFollow() {
        let s = with(stream, ["repeat_motion": 0.5, "repeat_burn": 1])
        func run(frozenFrom: Int?) -> [[UInt8]] {
            let r = DigitalVideoRenderer()
            return (0..<24).map { n in
                let from = min(n, frozenFrom ?? n)
                var px = frame(from)
                px.withUnsafeMutableBytes {
                    r.process(frame: n, pixels: $0.baseAddress!, width: size.width, height: size.height,
                              rowBytes: size.width * 4, captureSize: capture, sourceFPS: 30, settings: s,
                              earlier: visitor())
                }
                return px
            }
        }
        let moving = run(frozenFrom: nil), stopped = run(frozenFrom: 4)
        // The first frame to move is 1; it lasts half a second (to 15).
        for n in 0...15 { XCTAssertEqual(moving[n], stopped[n], "frame \(n)") }
        XCTAssertNotEqual(moving[16], stopped[16])
        // And the picture keeps moving on its own meanwhile.
        for n in 5...15 { XCTAssertNotEqual(stopped[n], stopped[n - 1], "frame \(n)") }
        // Straight after the frame it caught, it isn't the real clip.
        let real = played(with(stream, [:]), frames: 16)
        XCTAssertEqual(moving[1], real[1])
        XCTAssertGreaterThan(meanDifference(moving[15], real[15]), 2)
    }

    func testAKeyframeEndsARepeat() {
        let normal = played(with(stream, ["keyframe_interval": 0.5]), frames: 32)
        let repeated = played(with(stream, ["keyframe_interval": 0.5, "repeat_motion": 4]), frames: 32)
        XCTAssertEqual(repeated[15], normal[15], "the keyframe puts it right")
        XCTAssertEqual(repeated[30], normal[30])
        XCTAssertNotEqual(repeated[14], normal[14])
        // Datamoshed, the keyframes are gone and it runs on through them.
        let moshed = played(with(stream, ["keyframe_interval": 0.5, "repeat_motion": 4, "datamosh": 1]), frames: 32)
        XCTAssertGreaterThan(meanDifference(moshed[30], normal[30]), meanDifference(repeated[29], normal[29]))
    }

    /// Nothing moves in a still, so there is nothing to repeat.
    func testAStillHasNoMotionToRepeat() {
        func still(_ s: DigitalSettings) -> [UInt8] {
            let r = DigitalVideoRenderer()
            var px = frame(0)
            for n in 0..<20 {
                px = frame(0)
                px.withUnsafeMutableBytes {
                    r.process(frame: n, pixels: $0.baseAddress!, width: size.width, height: size.height,
                              rowBytes: size.width * 4, captureSize: capture, sourceFPS: 30, settings: s)
                }
            }
            return px
        }
        XCTAssertEqual(still(with(stream, ["repeat_motion": 2])), still(with(stream, [:])))
    }

    func testBurnAddsTheCorrectionsAgainAndAgain() {
        XCTAssertEqual(DigitalCodec.burn(1, times: 50), 1, "in full every time")
        XCTAssertEqual(DigitalCodec.burn(0, times: 1), 0, "only the motion")
        XCTAssertEqual(DigitalCodec.burn(0, times: 0), 1, "the frame itself is never weakened")
        for t in 1..<20 {
            XCTAssertLessThan(DigitalCodec.burn(0.5, times: t + 1), DigitalCodec.burn(0.5, times: t))
            XCTAssertLessThan(DigitalCodec.burn(0.25, times: t), DigitalCodec.burn(0.5, times: t))
        }
        // The more of them, the further the colors leave the clip's own.
        let real = played(with(stream, [:]), frames: 1)[0]
        func far(_ burn: Double) -> Double {
            let out = played(with(stream, ["repeat_motion": 2, "repeat_burn": burn]), frames: 50)[49]
            func histogram(_ px: [UInt8]) -> [Double] {
                var h = [Double](repeating: 0, count: 48)
                for i in stride(from: 0, to: px.count, by: 4) {
                    for c in 0..<3 { h[c * 16 + Int(px[i + c]) / 16] += 1 }
                }
                return h
            }
            return zip(histogram(out), histogram(real)).reduce(0) { $0 + abs($1.0 - $1.1) }
        }
        XCTAssertGreaterThan(far(1), 1.1 * far(0))
    }

    func testRepeatsLookTheSameJumpedToAsPlayed() {
        checkJumpsMatchPlaying(with(stream, ["repeat_motion": 0.4]), cut: 16, "repeat")
        checkJumpsMatchPlaying(with(stream, ["repeat_motion": 0.7, "repeat_burn": 1, "datamosh": 0.7, "keyframe_interval": 0.3,
                                             "data_loss": 0.4, "deblocking": 0.5, "pattern": 3]),
                               cut: 16, "repeat + mosh")
        checkJumpsMatchPlaying(with(stream, ["repeat_motion": 0.5, "bitrate_limit": 0.9, "rate_buffer": 0.2,
                                             "datamosh": 1, "keyframe_interval": 0.4, "mosh_motion": 1]),
                               cut: 16, "repeat, starved")
        let history = DigitalHistory(id: 21) { [self] n in
            with(stream, ["repeat_motion": n > 10 && n < 28 ? 0.5 : 0, "repeat_burn": Double(n) / 40])
        }
        checkJumpsMatchPlaying(with(stream, [:]), cut: 16, history: history, "repeat keyframed")
    }

    // MARK: - the pattern

    func testEachPatternIsAnotherDrawOfTheSameFaults() {
        XCTAssertEqual(DigitalCodec.seed(1234, pattern: 1), 1234, "1 is the draw every earlier look has")
        let faults: [(String, [String: Double])] = [
            ("packets", ["data_loss": 0.6]),
            ("DV tape", ["data_loss": 0.6, "loss_pattern": 1, "keyframe_interval": 0]),
            ("clogged head", ["data_loss": 0.6, "loss_pattern": 2, "keyframe_interval": 0]),
            ("bit errors", ["bit_errors": 0.8]),
            ("Video 1", ["codec": 1, "data_loss": 0.6]),
        ]
        for (name, values) in faults {
            let one = played(with(stream, values), frames: 14)
            XCTAssertEqual(played(with(stream, values.merging(["pattern": 1]) { $1 }), frames: 14), one, name)
            let two = played(with(stream, values.merging(["pattern": 2]) { $1 }), frames: 14)
            let three = played(with(stream, values.merging(["pattern": 3]) { $1 }), frames: 14)
            XCTAssertNotEqual(two, one, name); XCTAssertNotEqual(three, one, name); XCTAssertNotEqual(two, three, name)
            XCTAssertEqual(played(with(stream, values.merging(["pattern": 2]) { $1 }), frames: 14), two, "\(name): repeatable")
        }
        // Datamosh at half: which keyframes go missing.
        func dropped(_ p: Int) -> [Bool] { (1..<40).map { DigitalCodec.dropsKey($0, amount: 0.5, draw: p) } }
        XCTAssertNotEqual(dropped(1), dropped(2)); XCTAssertNotEqual(dropped(2), dropped(3))
        // The amount stays what it was: about half of them, in any pattern.
        let share = (1...50).flatMap(dropped).filter { $0 }.count
        XCTAssertEqual(Double(share) / Double(50 * 39), 0.5, accuracy: 0.05)
        // Repeat motion: when it strikes.
        let r1 = played(with(stream, ["repeat_motion": 1]), frames: 40), r2 = played(with(stream, ["repeat_motion": 1, "pattern": 2]), frames: 40)
        XCTAssertNotEqual(r1, r2)
    }

    // MARK: - the camera catching up

    /// A flat-lit scene whose light is `level(n)` (red, green, blue), 0…1.
    private func litFrame(_ n: Int, _ level: (Int) -> SIMD3<Double>) -> [UInt8] {
        let (w, h) = size, l = level(n)
        var px = [UInt8](repeating: 255, count: w * h * 4)
        for y in 0..<h {
            for x in 0..<w {
                let t = 0.4 + 0.6 * Double((x / 24 + y / 24) % 3) / 2, i = (y * w + x) * 4
                px[i] = UInt8(255 * l.z * t); px[i + 1] = UInt8(255 * l.y * t); px[i + 2] = UInt8(255 * l.x * t)
            }
        }
        return px
    }

    private func lit(_ r: DigitalVideoRenderer, _ n: Int, _ s: DigitalSettings, source: Int? = nil,
                     _ level: @escaping (Int) -> SIMD3<Double>) -> [UInt8] {
        var px = litFrame(n, level)
        px.withUnsafeMutableBytes {
            r.process(frame: n, pixels: $0.baseAddress!, width: size.width, height: size.height,
                      rowBytes: size.width * 4, captureSize: capture, sourceFPS: 30, settings: s,
                      earlier: { [self] i, body in
                          let f = litFrame(i, level)
                          f.withUnsafeBytes { body($0.baseAddress!, size.width, size.height, size.width * 4) }
                          return true
                      }, source: source)
        }
        return px
    }

    private func mean(_ px: [UInt8]) -> SIMD3<Double> {
        var s = SIMD3<Double>(repeating: 0)
        for i in stride(from: 0, to: px.count, by: 4) { s += SIMD3(Double(px[i + 2]), Double(px[i + 1]), Double(px[i])) }
        return s / Double(px.count / 4)
    }

    private func alone(_ more: [String: Double]) -> DigitalSettings {
        with(stream, ["keyframe_interval": 0].merging(more) { $1 })
    }

    func testSteadyLightHasNothingToCatchUpWith() {
        let level: (Int) -> SIMD3<Double> = { _ in SIMD3(0.5, 0.4, 0.3) }
        let a = DigitalVideoRenderer(), b = DigitalVideoRenderer()
        for n in 0..<10 {
            XCTAssertEqual(lit(a, n, alone(["exposure_lag": 1, "white_balance_lag": 1]), level),
                           lit(b, n, alone([:]), level), "frame \(n)")
        }
        // And neither does a still.
        var px = frame(0), plain = frame(0)
        for (i, s) in [alone(["exposure_lag": 1, "white_balance_lag": 1]), alone([:])].enumerated() {
            var p = frame(0)
            p.withUnsafeMutableBytes {
                DigitalVideoRenderer().process(frame: 40, pixels: $0.baseAddress!, width: size.width, height: size.height,
                                               rowBytes: size.width * 4, captureSize: capture, sourceFPS: 30, settings: s)
            }
            if i == 0 { px = p } else { plain = p }
        }
        XCTAssertEqual(px, plain)
    }

    func testExposureComesInOffAndCatchesUp() {
        // Light goes up at 20 and down again at 200 (after it has settled).
        let level: (Int) -> SIMD3<Double> = { n in SIMD3(repeating: n >= 20 && n < 200 ? 0.6 : 0.3) }
        for amount in [0.3, 1.0] {
            let lag = alone(["exposure_lag": amount]), a = DigitalVideoRenderer(), b = DigitalVideoRenderer()
            func off(_ n: Int) -> Double { mean(lit(a, n, lag, level)).y - mean(lit(b, n, alone([:]), level)).y }
            XCTAssertEqual(off(19), 0, "before the change (\(amount))")
            XCTAssertGreaterThan(off(20), 8, "too bright at first (\(amount))")
            XCTAssertEqual(off(20 + 121), 0, "settled after four seconds (\(amount))")
            XCTAssertLessThan(off(200), -8, "too dark at first (\(amount))")
            XCTAssertEqual(off(200 + 121), 0)
        }
        // At the top it hunts: past the right exposure and back.
        let lag = alone(["exposure_lag": 1]), a = DigitalVideoRenderer(), b = DigitalVideoRenderer()
        let swing = (20..<100).map { mean(lit(a, $0, lag, level)).y - mean(lit(b, $0, alone([:]), level)).y }
        XCTAssertLessThan(swing.min()!, -8, "it overshoots")
        // At 30% it glides.
        let mild = alone(["exposure_lag": 0.3]), c = DigitalVideoRenderer()
        let glide = (20..<100).map { mean(lit(c, $0, mild, level)).y - mean(lit(b, $0, alone([:]), level)).y }
        XCTAssertGreaterThan(glide.min()!, -4)
        XCTAssertLessThan(glide.reduce(0) { $0 + max(0, $1) }, swing.reduce(0) { $0 + max(0, $1) })
    }

    func testWhiteBalanceComesInCastAndCatchesUp() {
        // Daylight to a warm lamp, equally bright.
        let level: (Int) -> SIMD3<Double> = { n in n >= 20 ? SIMD3(0.6, 0.4, 0.22) : SIMD3(0.45, 0.45, 0.45) }
        let a = DigitalVideoRenderer(), b = DigitalVideoRenderer(), lag = alone(["white_balance_lag": 0.7])
        func cast(_ n: Int) -> SIMD3<Double> { mean(lit(a, n, lag, level)) - mean(lit(b, n, alone([:]), level)) }
        XCTAssertEqual(cast(19), .zero)
        let first = cast(20)
        XCTAssertGreaterThan(first.x, 5, "the lamp comes in too orange")
        XCTAssertLessThan(first.z, -5)
        XCTAssertEqual(cast(20 + 181), .zero, "and is right after six seconds")
    }

    func testTheCameraReactsTheSameJumpedToAsPlayed() {
        let level: (Int) -> SIMD3<Double> = { n in
            let t = Double(n) / 30
            return SIMD3(0.35 + 0.25 * sin(t * 2.2), 0.4 + 0.2 * sin(t * 1.3 + 1), n > 50 ? 0.15 : 0.5)
        }
        for (label, values) in [("alone", ["exposure_lag": 0.8, "white_balance_lag": 0.6, "keyframe_interval": 0.0]),
                                ("stream", ["exposure_lag": 0.8, "white_balance_lag": 0.6, "keyframe_interval": 0.5,
                                            "ccd_response": 0.6, "fields": 2]),
                                ("15 fps", ["exposure_lag": 0.5, "frame_rate": 15, "datamosh": 1, "keyframe_interval": 0.5])] {
            let s = with(stream, values), r = DigitalVideoRenderer()
            let straight = (0..<80).map { lit(r, $0, s, level) }
            let jumper = DigitalVideoRenderer()
            for n in [79, 5, 60, 31, 78] { XCTAssertEqual(lit(jumper, n, s, level), straight[n], "\(label): frame \(n)") }
            XCTAssertEqual(lit(DigitalVideoRenderer(), 66, s, level), straight[66], "\(label): fresh")
        }
    }

    /// The preview keeps one renderer across clips: another clip's light
    /// isn't remembered.
    func testAnotherClipsLightIsForgotten() {
        let dark: (Int) -> SIMD3<Double> = { _ in SIMD3(repeating: 0.2) }
        let bright: (Int) -> SIMD3<Double> = { n in n < 60 ? SIMD3(repeating: 0.7) : SIMD3(repeating: 0.5) }
        let s = alone(["exposure_lag": 1])
        let shared = DigitalVideoRenderer()
        for n in 0..<50 { _ = lit(shared, n, s, source: 1, dark) }
        XCTAssertEqual(lit(shared, 70, s, source: 2, bright), lit(DigitalVideoRenderer(), 70, s, source: 2, bright))
    }

    // MARK: - one bitrate control

    /// Fixed bitrate has no slider any more, but looks saved with it keep it.
    func testFixedBitrateStillWorksInSavedLooks() {
        XCTAssertTrue(DigitalParam.retired.contains("fixed_bitrate"))
        XCTAssertNotNil(DigitalParam.byID["fixed_bitrate"])
        let old = played(with(stream, ["fixed_bitrate": 0.8]), frames: 10)
        XCTAssertGreaterThan(meanDifference(old[9], played(with(stream, [:]), frames: 10)[9]), 0.2)
    }

    func testVideo1KeepsToTheBitrateLimit() {
        let g = CodecGeometry(width: 128, height: 96, chroma: .full)
        func source(_ n: Int) -> CodecPicture {
            let p = CodecPicture(geometry: g)
            for y in 0..<g.lumaH {
                for x in 0..<g.lumaW {
                    let k = y * g.lumaW + x
                    p.y.data[k] = Float(128 + 60 * sin(Double(x + 3 * n) / 5) + 40 * sin(Double(y) / 3.7))
                    p.cb.data[k] = 128; p.cr.data[k] = Float(128 + 30 * sin(Double(x - n) / 11))
                }
            }
            return p
        }
        // The count is what the choices cost, and falls as they coarsen.
        let errors = Video1Codec.blockErrors(source(0), reference: nil, geometry: g)
        XCTAssertEqual(errors.count, 32 * 24)
        XCTAssertEqual(Video1Codec.bits(errors, limit: 1e9), errors.count * 16, "all one color")
        var last = Int.max
        for limit in [Float](arrayLiteral: 1, 10, 100, 1000, 10_000, 100_000) {
            let n = Video1Codec.bits(errors, limit: limit)
            XCTAssertLessThanOrEqual(n, last); last = n
        }
        // The same picture again is one run of skipped blocks.
        XCTAssertEqual(Video1Codec.bits(Video1Codec.blockErrors(source(0), reference: source(0), geometry: g), limit: 1),
                       Video1Codec.skipBits)
        // The fit is within its budget, and no coarser than it has to be.
        let most = Video1Codec.bits(errors, limit: 10)
        let fitted = Video1Codec.fit(errors, start: 10, budget: Double(most) * 0.5)
        XCTAssertLessThanOrEqual(fitted.bits, most / 2)
        XCTAssertGreaterThan(fitted.bits, most / 4)
        XCTAssertEqual(Video1Codec.fit(errors, start: 10, budget: Double(most)).limit, 10, "room enough: untouched")

        // On the clip: tighter is worse, then it skips frames.
        let v1: [String: Double] = ["codec": 1, "keyframe_interval": 1, "quality": 0.9, "rate_buffer": 0.2]
        let free = played(with(stream, v1), frames: 28)
        var damage: [Double] = []
        for limit in [0.8, 0.9, 1] {
            let out = played(with(stream, v1.merging(["bitrate_limit": limit]) { $1 }), frames: 28)
            damage.append((0..<28).map { meanDifference(out[$0], free[$0]) }.reduce(0, +) / 28)
        }
        XCTAssertLessThan(damage[0], damage[1]); XCTAssertLessThan(damage[1], damage[2])
        let starved = played(with(stream, v1.merging(["bitrate_limit": 1]) { $1 }), frames: 28)
        XCTAssertGreaterThan((1..<28).filter { starved[$0] == starved[$0 - 1] }.count, 5)
        checkJumpsMatchPlaying(with(stream, v1.merging(["bitrate_limit": 0.8, "keyframe_interval": 0.5, "data_loss": 0.3]) { $1 }),
                               cut: 16, "Video 1, limited")
    }
}
