import XCTest
@testable import CrtCodec
import CrtCore

/// The Digital video stage: a real block codec, so the tests check codec
/// behavior — transforms, timing, the encoder/decoder split behind smearing
/// and datamoshing — and above all that a frame looks the same however it's
/// reached (played through, jumped to, re-run from a checkpoint).
final class DigitalVideoTests: XCTestCase {

    // A synthetic clip: a textured background with a bright square moving
    // right; `cut` switches to a different scene from that frame on.
    let size = (width: 256, height: 192)
    let capture = (width: 128, height: 96)

    func frame(_ n: Int, cut: Int? = nil) -> [UInt8] {
        let (w, h) = size
        let scene = (cut.map { n >= $0 } ?? false) ? 1 : 0
        var px = [UInt8](repeating: 255, count: w * h * 4)
        for y in 0..<h {
            for x in 0..<w {
                let i = (y * w + x) * 4
                var r: Int, g: Int, b: Int
                if scene == 0 {
                    r = (x * 255) / w
                    g = ((x / 8 + y / 8) % 2) * 120 + 40
                    b = (y * 255) / h
                } else {
                    r = 200 - (y * 150) / h
                    g = ((x / 16) % 2) * 60 + 90
                    b = 60 + (x * 120) / w
                }
                let sx = 20 + 4 * n, sy = 60 + 2 * n
                if x >= sx, x < sx + 40, y >= sy, y < sy + 40 { r = 250; g = 240; b = 30 }
                px[i] = UInt8(b); px[i + 1] = UInt8(g); px[i + 2] = UInt8(r)
            }
        }
        return px
    }

    func visitor(cut: Int? = nil) -> DigitalFrameVisitor {
        { [self] i, body in
            let f = frame(i, cut: cut)
            f.withUnsafeBytes { body($0.baseAddress!, size.width, size.height, size.width * 4) }
            return true
        }
    }

    func settings(_ format: String, _ overrides: [String: Double] = [:]) -> DigitalSettings {
        DigitalSettings(values: DigitalFormat.byID[format]!.values.merging(overrides) { _, n in n })
    }

    func render(_ r: DigitalVideoRenderer, _ n: Int, _ s: DigitalSettings, fps: Double = 30,
                cut: Int? = nil, history: DigitalHistory? = nil) -> [UInt8] {
        var px = frame(n, cut: cut)
        px.withUnsafeMutableBytes {
            r.process(frame: n, pixels: $0.baseAddress!, width: size.width, height: size.height,
                      rowBytes: size.width * 4, captureSize: capture, sourceFPS: fps,
                      settings: s, history: history, earlier: visitor(cut: cut))
        }
        return px
    }

    func played(_ s: DigitalSettings, frames: Int, cut: Int? = nil,
                history: DigitalHistory? = nil) -> [[UInt8]] {
        let r = DigitalVideoRenderer()
        return (0..<frames).map { render(r, $0, s, cut: cut, history: history) }
    }

    func meanDifference(_ a: [UInt8], _ b: [UInt8]) -> Double {
        var s = 0
        for i in stride(from: 0, to: a.count, by: 4) {
            s += abs(Int(a[i]) - Int(b[i])) + abs(Int(a[i + 1]) - Int(b[i + 1])) + abs(Int(a[i + 2]) - Int(b[i + 2]))
        }
        return Double(s) / Double(a.count / 4 * 3)
    }

    // MARK: - transforms

    func testDCTRoundTripIsIdentity() {
        var block = [Float](repeating: 0, count: 64)
        for i in 0..<64 { block[i] = Float((i * 37) % 255) - 128 }
        var coef = [Float](repeating: 0, count: 64), back = coef, tmp = coef
        DigitalCodec.basis.withUnsafeBufferPointer { c in
            DigitalCodec.forwardDCT(block, stride: 8, &coef, &tmp, c.baseAddress!)
            DigitalCodec.inverseDCT(coef, &back, stride: 8, &tmp, c.baseAddress!)
        }
        for i in 0..<64 { XCTAssertEqual(back[i], block[i], accuracy: 1e-3) }
        // Orthonormal: a flat block of 1s has DC 8 and nothing else.
        let flat = [Float](repeating: 1, count: 64)
        DigitalCodec.basis.withUnsafeBufferPointer { c in
            DigitalCodec.forwardDCT(flat, stride: 8, &coef, &tmp, c.baseAddress!)
        }
        XCTAssertEqual(coef[0], 8, accuracy: 1e-4)
        XCTAssertEqual(coef[1...].map(abs).max()!, 0, accuracy: 1e-4)
    }

    func testLowerQualityLosesMoreOfThePicture() {
        let clean = DigitalSettings(values: ["frame_rate": 30, "sensor_noise": 0, "noise_reduction": 0,
                                             "chroma": 0, "keyframe_interval": 0, "fields": 0])
        var errors: [Double] = []
        for q in [0.95, 0.6, 0.3, 0.05] {
            var s = clean; s.values["quality"] = q
            let out = render(DigitalVideoRenderer(), 0, s)
            // Against the stage at its finest, with nothing else in play.
            errors.append(meanDifference(out, frame(0)))
        }
        XCTAssertEqual(errors, errors.sorted(), "quality \(errors)")
        XCTAssertLessThan(errors[0], 6, "near-lossless at 95: \(errors)")
        XCTAssertGreaterThan(errors[3], 3 * errors[0], "\(errors)")
    }

    func testQualityDamageIsEvenlySpacedAlongTheSlider() {
        // No cliff at the bottom, no dead zone at the top. (On a real photo
        // the steps are within 2× of each other — 16.2, 14.1 … 2.6, 1.0 per
        // tenth; this synthetic frame's hard edges and checkers drop extra
        // in the near-lossless last stretch, so the bound here is looser.)
        let clean = DigitalSettings(values: ["frame_rate": 30, "sensor_noise": 0, "noise_reduction": 0,
                                             "chroma": 0, "keyframe_interval": 0])
        let errors: [Double] = [0, 0.1, 0.25, 0.5, 0.75, 1].map { q in
            var s = clean; s.values["quality"] = q
            return meanDifference(render(DigitalVideoRenderer(), 0, s), frame(0))
        }
        let range = errors.first! - errors.last!
        XCTAssertTrue(zip(errors, errors.dropFirst()).allSatisfy { $0 > $1 }, "damage falls as quality rises: \(errors)")
        XCTAssertLessThan(errors[0] - errors[1], 0.2 * range, "the bottom tenth isn't a cliff: \(errors)")
        XCTAssertGreaterThan(errors[3] - errors[5], 0.25 * range, "the top half still does something: \(errors)")
    }

    func testOldQualityValuesKeepTheirQuantizer() {
        for old in stride(from: 0.0, through: 1.0, by: 0.05) {
            let q = 2 + 93 * old
            let oldScale = Float(q < 50 ? 5000 / q : 200 - 2 * q) / 100
            let new = DigitalCodec.qualityFromJPEGScale(old)
            XCTAssertEqual(DigitalCodec.tableScale(quality: new), oldScale, accuracy: oldScale * 1e-4, "\(old)")
        }
        let v1 = DigitalSettings.migrated(["quality": 0.22], lookVersion: 1)["quality"]!
        XCTAssertEqual(v1, 0.749, accuracy: 0.001)
        XCTAssertEqual(DigitalSettings.migrated(["quality": 0.22], lookVersion: 2)["quality"], 0.22,
                       "today's looks are left alone")
    }

    // MARK: - timing

    func testCaptureTimingHoldsFramesAndPlacesKeyframes() {
        let t = DigitalTiming(sourceFPS: 30, settings: DigitalSettings(values: ["frame_rate": 15, "keyframe_interval": 2]))
        XCTAssertEqual((0..<6).map(t.capture(ofFrame:)), [0, 0, 1, 1, 2, 2])
        for c in 0..<50 { XCTAssertEqual(t.capture(ofFrame: t.frame(ofCapture: c)), c) }
        XCTAssertEqual(t.keyframeEvery, 30)
        XCTAssertEqual(t.kind(ofCapture: 0, datamosh: 1), .key, "the first keyframe always arrives")
        XCTAssertEqual(t.kind(ofCapture: 30, datamosh: 1), .droppedKey)
        XCTAssertEqual(t.kind(ofCapture: 31, datamosh: 1), .predicted)
        // Never faster than the source; 0 s means every frame on its own.
        let fast = DigitalTiming(sourceFPS: 24, settings: DigitalSettings(values: ["frame_rate": 60, "keyframe_interval": 0]))
        XCTAssertEqual(fast.captureFPS, 24)
        XCTAssertTrue(fast.intraOnly)
        XCTAssertEqual((0..<4).map(fast.capture(ofFrame:)), [0, 1, 2, 3])
    }

    func testLowerFrameRateRepeatsFrames() {
        let out = played(settings("webcam", ["sensor_noise": 0]), frames: 4)   // 15 fps of 30
        XCTAssertTrue(out[0] == out[1])
        XCTAssertTrue(out[1] != out[2])
        XCTAssertTrue(out[2] == out[3])
    }

    func testBoundedHistoryKeepsTheCaptureClock() {
        // An OFX host can supply just a handful of frames late in a
        // clip. Even with every key lost, stay inside that range.
        let n = 1_000_001
        let s = settings("datamosh", ["frame_rate": 15, "fields": 2, "exposure_lag": 1])
        let renderer = DigitalVideoRenderer(earliestFrame: n - 8)
        var px = frame(n)
        var reads = [Int]()
        px.withUnsafeMutableBytes {
            renderer.process(frame: n, pixels: $0.baseAddress!, width: size.width, height: size.height,
                             rowBytes: size.width * 4, captureSize: capture, sourceFPS: 30,
                             settings: s, earlier: { [self] index, visit in
                reads.append(index)
                return visitor()(index, visit)
            })
        }
        XCTAssertEqual(renderer.lastRunLength, 4) // captures at n-7, n-5, n-3 and n-1
        XCTAssertEqual(reads.min(), n - 8)
        XCTAssertTrue(reads.allSatisfy { $0 < n })
        XCTAssertTrue(px == render(DigitalVideoRenderer(earliestFrame: n - 8), n - 1, s))

        // The normal intra-only path with no lost data needs no history.
        let single = DigitalVideoRenderer(earliestFrame: 26)
        let webcam = settings("webcam")
        XCTAssertTrue(render(single, 26, webcam) == render(DigitalVideoRenderer(), 26, webcam))
        XCTAssertEqual(single.lastRunLength, 1)
    }

    // MARK: - the same frame however it's reached

    func checkJumpsMatchPlaying(_ s: DigitalSettings, frames: Int = 40, cut: Int? = nil,
                                history: DigitalHistory? = nil, _ label: String) {
        let straight = played(s, frames: frames, cut: cut, history: history)
        let jumper = DigitalVideoRenderer()
        for n in [frames - 1, 3, 27, 12, frames - 2, 0, 33] where n < frames {
            XCTAssertTrue(render(jumper, n, s, cut: cut, history: history) == straight[n],
                          "\(label): frame \(n) jumped to")
        }
        // A fresh renderer per frame too (nothing cached at all).
        for n in [5, 19, 36] where n < frames {
            XCTAssertTrue(render(DigitalVideoRenderer(), n, s, cut: cut, history: history) == straight[n],
                          "\(label): frame \(n) fresh")
        }
    }

    func testEveryFormatLooksTheSameJumpedToAsPlayed() {
        for f in DigitalFormat.all {
            checkJumpsMatchPlaying(settings(f.id, ["keyframe_interval": min(1, DigitalFormat.byID[f.id]!.values["keyframe_interval"]!)]),
                                   cut: 20, f.id)
        }
    }

    func testDataLossAndDatamoshLookTheSameJumpedTo() {
        let s = DigitalSettings(values: ["frame_rate": 30, "keyframe_interval": 0.5, "quality": 0.4,
                                         "data_loss": 0.6, "datamosh": 0.6, "sensor_noise": 0.2,
                                         "noise_reduction": 0.3, "deblocking": 0.5, "fixed_bitrate": 0.5])
        checkJumpsMatchPlaying(s, cut: 16, "loss + mosh")
    }

    func testKeyframedSettingsLookTheSameJumpedTo() {
        let base = settings("video_call", ["keyframe_interval": 0.5, "frame_rate": 30])
        let history = DigitalHistory(id: 7) { n in
            var s = base
            s.values["quality"] = 0.1 + 0.02 * Double(n)
            s.values["data_loss"] = n > 15 ? 0.5 : 0
            return s
        }
        checkJumpsMatchPlaying(base, history: history, "keyframes")
    }

    /// The preview's long re-runs (a jump far into a clip, a knob turned on
    /// a paused frame) happen off the main thread; once one lands the frame
    /// is exactly what a straight re-run gives.
    func testBackgroundReRunsLandOnTheExactFrame() {
        var s = DigitalSettings(values: ["frame_rate": 30, "keyframe_interval": 2, "quality": 0.4,
                                         "data_loss": 0.4, "datamosh": 0.3, "sensor_noise": 0.2])
        let stage = DigitalStage()
        stage.rerunsInBackground = true
        var settled = false
        stage.onSettled = { settled = true }
        let n = 50
        func shown() -> [UInt8] {
            let input = DigitalFrameInput(frameIndex: n, captureSize: capture, sourceFPS: 30, settings: s,
                                          earlier: visitor(), makeEarlier: { [self] in visitor() })
            let codec = stage.prefilter(input)
            var px = frame(n)
            px.withUnsafeMutableBytes { codec($0.baseAddress!, size.width, size.height, size.width * 4) }
            return px
        }
        func settle() {
            let deadline = Date().addingTimeInterval(30)
            while !settled && Date() < deadline { RunLoop.main.run(until: Date().addingTimeInterval(0.01)) }
            XCTAssertTrue(settled, "background re-run never landed")
            settled = false
        }
        for change in [nil, ("quality", 0.15), ("data_loss", 0.7)] {
            if let (k, v) = change { s.values[k] = v }      // turned while paused
            _ = shown()                                     // meanwhile: coded on its own
            XCTAssertLessThanOrEqual(stage.renderer.lastRunLength, 1)
            settle()
            XCTAssertEqual(shown(), render(DigitalVideoRenderer(), n, s), "\(String(describing: change))")
        }
    }

    func testDatamoshCheckpointsSpareTheReRun() {
        let s = settings("datamosh", ["keyframe_interval": 0.2])   // keyframes every 6 frames, all lost
        let r = DigitalVideoRenderer()
        for n in 0..<40 { _ = render(r, n, s) }
        _ = render(r, 3, s)                       // jump back...
        _ = render(r, 38, s)                      // ...and forward again
        XCTAssertLessThanOrEqual(r.lastRunLength, 6, "resumed from the checkpoint at 36, not from frame 0")
    }

    // MARK: - errors behave like a codec's

    func testLostDataSmearsUntilTheNextKeyframe() {
        let clean = settings("early_web", ["keyframe_interval": 0.5, "frame_rate": 30, "fixed_bitrate": 0])
        var lossy = clean
        lossy.values["data_loss"] = 0.8
        let a = played(clean, frames: 31), b = played(lossy, frames: 31)
        // Keyframes at 0, 15, 30 arrive whole: the damage is gone there.
        XCTAssertTrue(a[0] == b[0], "frame 0")
        XCTAssertTrue(a[15] == b[15], "frame 15")
        XCTAssertTrue(a[30] == b[30], "frame 30")
        // Between them it lingers — and builds.
        XCTAssertGreaterThan(meanDifference(a[14], b[14]), 0.5)
        XCTAssertGreaterThan(meanDifference(a[14], b[14]), meanDifference(a[2], b[2]))
    }

    func testDVDropoutsLastOneFrame() {
        let clean = settings("minidv", ["sensor_noise": 0])
        var lossy = clean
        lossy.values["data_loss"] = 0.8
        let a = played(clean, frames: 10), b = played(lossy, frames: 10)
        let damaged = (1..<10).filter { a[$0] != b[$0] }
        XCTAssertFalse(damaged.isEmpty)
        // Each frame is coded alone: damage never exceeds a patch from the
        // previous frame (the moving square moves 4 px a frame).
        for n in damaged { XCTAssertLessThan(meanDifference(a[n], b[n]), 8, "frame \(n)") }
    }

    func testDatamoshDragsTheOldSceneAcrossACut() {
        let normal = settings("datamosh", ["datamosh": 0, "keyframe_interval": 0.5])   // keys at 0, 15, 30
        let moshed = settings("datamosh", ["datamosh": 1, "keyframe_interval": 0.5])
        let cut = 15
        let a = played(normal, frames: 25, cut: cut), b = played(moshed, frames: 25, cut: cut)
        XCTAssertTrue(a[14] == b[14], "identical until the lost keyframe")
        // After the cut a normal decoder shows the new scene; the moshed one
        // is still mostly the old one.
        let newScene = frame(20, cut: cut), oldScene = frame(20)
        XCTAssertLessThan(meanDifference(a[20], newScene), meanDifference(a[20], oldScene))
        XCTAssertLessThan(meanDifference(b[20], oldScene), meanDifference(b[20], newScene))
    }

    /// A cut gets a keyframe wherever it falls, so Datamosh works on cuts
    /// between the timed ones too — and a frame jumped to past one is the
    /// frame played to.
    func testDatamoshCatchesACutBetweenTimedKeyframes() {
        let cut = 20                                                                  // timed keys at 0, 15, 30
        let normal = settings("datamosh", ["datamosh": 0, "keyframe_interval": 0.5])
        let moshed = settings("datamosh", ["datamosh": 1, "keyframe_interval": 0.5])
        let a = played(normal, frames: 40, cut: cut), b = played(moshed, frames: 40, cut: cut)
        let newScene = frame(24, cut: cut), oldScene = frame(24)
        XCTAssertLessThan(meanDifference(a[24], newScene), meanDifference(a[24], oldScene))
        XCTAssertLessThan(meanDifference(b[24], oldScene), meanDifference(b[24], newScene))
        for n in [20, 21, 27, 33, 39] {
            XCTAssertTrue(render(DigitalVideoRenderer(), n, moshed, cut: cut) == b[n], "moshed, frame \(n)")
            XCTAssertTrue(render(DigitalVideoRenderer(), n, normal, cut: cut) == a[n], "normal, frame \(n)")
        }
    }

    /// Real encoders send a block's average finely however starved they
    /// are, so a coarse stream loses detail, not color. Frames coded alone
    /// (JPEG) do quantize it.
    func testAStarvedStreamKeepsItsColors() {
        for quality in [0.65, 0.8] {
            let steps = DigitalCodec.Steps(quality: quality, squeeze: 1, fineAverages: true)
            XCTAssertEqual(steps.luma[0], 8, "quality \(quality)"); XCTAssertEqual(steps.chroma[0], 8)
        }
        let coarse = DigitalCodec.Steps(quality: 0.5, squeeze: 1, fineAverages: true)
        XCTAssertLessThan(coarse.luma[0], DigitalCodec.Steps(quality: 0.5, squeeze: 1).luma[0] / 2)
        // Below where real encoders stop it goes on getting coarser, so the
        // bottom of the slider does something.
        let steps = [0.6, 0.45, 0.3, 0.15, 0].map {
            DigitalCodec.Steps(quality: $0, squeeze: 1, fineAverages: true).luma[0]
        }
        for (a, b) in zip(steps, steps.dropFirst()) { XCTAssertGreaterThan(b, a * 1.2, "\(steps)") }
    }

    /// Motion of half a pixel is followed, not rounded: the prediction is
    /// the mean of the pixels either side.
    func testMotionIsFollowedToHalfAPixel() {
        let g = CodecGeometry(width: 128, height: 96, chroma: .halfBoth)
        let before = CodecPicture(geometry: g), after = CodecPicture(geometry: g)
        for p in before.planes + after.planes { p.data.update(repeating: 128, count: p.width * p.height) }
        func wave(_ x: Double, _ y: Double) -> Float { Float(128 + 60 * sin(x / 5) + 40 * cos(y / 7 + x / 11)) }
        for y in 0..<g.lumaH {
            for x in 0..<g.lumaW {
                before.y.data[y * g.lumaW + x] = wave(Double(x), Double(y))
                after.y.data[y * g.lumaW + x] = wave(Double(x) + 2.5, Double(y) - 1.5)
            }
        }
        let still = [MotionVector](repeating: MotionVector(), count: g.mbCount)
        let found = DigitalCodec.searchMotion(after, reference: before, previous: still, geometry: g, step: 8)
        let middle = 2 * g.mbCols + 3
        XCTAssertEqual(found.vectors[middle].dx, 5); XCTAssertEqual(found.vectors[middle].dy, -3)
        XCTAssertFalse(found.whole[middle])
        XCTAssertLessThan(found.wholeShare, DigitalCodec.cutShare)
    }

    // MARK: - fitting into the chain

    func testNearestDownscaleGetsTheCapturePictureBack() {
        for (w, h, cw, ch) in [(256, 192, 128, 96), (1000, 750, 320, 240), (480, 360, 320, 240), (333, 250, 320, 240)] {
            var pic = [UInt8](repeating: 0, count: cw * ch * 4)
            for i in 0..<pic.count { pic[i] = UInt8((i * 7919) % 251) }
            var big = [UInt8](repeating: 0, count: w * h * 4)
            big.withUnsafeMutableBytes {
                DigitalVideoRenderer.upscale(pic, size: (cw, ch), into: $0.baseAddress!, width: w, height: h, rowBytes: w * 4)
            }
            // The Downscaler's nearest kernel samples each pixel's center.
            for y in 0..<ch {
                for x in 0..<cw {
                    let sx = Int((Double(x) + 0.5) * Double(w) / Double(cw))
                    let sy = Int((Double(y) + 0.5) * Double(h) / Double(ch))
                    let s = (sy * w + sx) * 4, d = (y * cw + x) * 4
                    XCTAssertEqual(Array(big[s..<s + 4]), Array(pic[d..<d + 4]), "\(w)x\(h)→\(cw)x\(ch) at \(x),\(y)")
                    if big[s..<s + 4] != pic[d..<d + 4] { return }
                }
            }
        }
    }

    func testCaptureSizeFollowsTheDownscaleRule() {
        XCTAssertEqual(DigitalVideoRenderer.captureSize(width: 1920, height: 1080, captureWidth: 320).height, 180)
        XCTAssertEqual(DigitalVideoRenderer.captureSize(width: 2048, height: 2048, captureWidth: 320).height, 320)
        XCTAssertEqual(DigitalVideoRenderer.captureSize(width: 200, height: 100, captureWidth: 720).width, 200,
                       "never larger than the picture")
    }

    func testQuarterWideColorSmearsSideways() {
        // 4:1:1 keeps a quarter of the color across, all of it down.
        let g = CodecGeometry(width: 64, height: 64, chroma: .quarterWide)
        var px = [UInt8](repeating: 128, count: 64 * 64 * 4)
        for y in 0..<64 { for x in 0..<64 where x % 4 < 2 { px[(y * 64 + x) * 4 + 2] = 255 } }   // red stripes
        let pic = DigitalVideoRenderer.capture(px, geometry: g, settings: DigitalSettings(values: ["sensor_noise": 0, "noise_reduction": 0]), index: 0)
        XCTAssertEqual(pic.cr.width, 16)
        let row = (0..<16).map { pic.cr.data[$0] }
        XCTAssertLessThan(row.max()! - row.min()!, 0.01, "stripes 2 px wide average out")
        let g2 = CodecGeometry(width: 64, height: 64, chroma: .full)
        let full = DigitalVideoRenderer.capture(px, geometry: g2, settings: DigitalSettings(values: ["sensor_noise": 0, "noise_reduction": 0]), index: 0)
        XCTAssertGreaterThan(full.cr.data[0] - full.cr.data[2], 50)
    }

    func testFormatsAreRecognizedByTheirValues() {
        for f in DigitalFormat.all {
            XCTAssertEqual(DigitalFormat.matching(values: f.values, width: f.width)?.id, f.id)
        }
        var v = DigitalFormat.byID["webcam"]!.values
        v["quality"] = 0.9
        XCTAssertNil(DigitalFormat.matching(values: v, width: 320))
    }

    // MARK: - the camera

    /// A capture-size picture through the camera alone.
    func camera(_ px: [UInt8], _ w: Int, _ h: Int, _ values: [String: Double]) -> CodecPicture {
        let s = DigitalSettings(values: ["sensor_noise": 0, "noise_reduction": 0, "chroma": 0].merging(values) { _, n in n })
        return DigitalVideoRenderer.capture(px, geometry: CodecGeometry(width: w, height: h, chroma: .full),
                                            settings: s, index: 0)
    }

    func testPictureControlsAreNeutralByDefault() {
        let px = frame(0)
        // (Fields default to One field — the stage's look, not neutral —
        // so they're set to Progressive here.)
        let viaVImage = scaled(px, ["fields": 0])
        let small = scaled(px, ["aliasing": 0, "fields": 0])
        XCTAssertTrue(small == viaVImage)
        let a = camera(small, capture.width, capture.height, [:])
        let b = camera(small, capture.width, capture.height, ["ccd_response": 0, "white_balance": 0, "tint": 0,
                                                              "saturation": 1, "sharpening": 0])
        XCTAssertEqual(a.y.data[500], b.y.data[500])
        XCTAssertEqual(a.cr.data[777], b.cr.data[777])
        // And neutral really is the picture as it came in.
        let i = 500, w = capture.width
        let b0 = Float(small[i * 4]), g0 = Float(small[i * 4 + 1]), r0 = Float(small[i * 4 + 2])
        _ = w
        XCTAssertEqual(a.y.data[(i / capture.width) * a.y.width + i % capture.width],
                       0.299 * r0 + 0.587 * g0 + 0.114 * b0, accuracy: 0.01)
    }

    /// RGB back from a picture's first pixel (full color resolution).
    func rgb(_ p: CodecPicture, _ k: Int = 0) -> (Float, Float, Float) {
        let y = p.y.data[k], cb = p.cb.data[k] - 128, cr = p.cr.data[k] - 128
        return (y + 1.402 * cr, y - 0.344136 * cb - 0.714136 * cr, y + 1.772 * cb)
    }

    func patch(_ c: (UInt8, UInt8, UInt8), _ n: Int = 32) -> [UInt8] {
        (0..<(n * n)).flatMap { _ in [c.2, c.1, c.0, 255] }
    }

    func testCCDResponseClipsWarmHighlightsRedFirst() {
        // A warm wall in sun, in the corner of a darker frame the camera
        // exposes for: red hits white while blue is still well under it.
        var px = patch((70, 70, 70))
        for y in 0..<6 { for x in 0..<6 { let i = (y * 32 + x) * 4; px[i] = 120; px[i + 1] = 170; px[i + 2] = 215 } }
        let out = rgb(camera(px, 32, 32, ["ccd_response": 1]))
        XCTAssertEqual(out.0, 255, accuracy: 1.5, "red clipped")
        XCTAssertLessThan(out.2, 225, "blue under the clip: \(out)")
        XCTAssertGreaterThan(out.1, 200)
    }

    func testCCDResponseLiftsBlacksAndExposesDimDaylightUp() {
        // A lit but dim scene with a black patch: black stays gray-lifted
        // (levels + flare), the scene is pushed up by auto exposure, and
        // the result never goes past white.
        var px = patch((110, 110, 110), 32)
        for i in stride(from: 26 * 32 * 4, to: px.count, by: 4) { px[i] = 0; px[i + 1] = 0; px[i + 2] = 0 }
        let lit = camera(px, 32, 32, ["ccd_response": 1])
        let blackY = lit.y.data[31 * lit.y.width + 5]
        XCTAssertGreaterThan(blackY, 15, "black lifted")
        XCTAssertLessThan(blackY, 50, "but not washed out")
        XCTAssertGreaterThan(lit.y.data[2 * lit.y.width + 5], 150, "110 gray exposed up: \(lit.y.data[2 * lit.y.width + 5])")
        let half = camera(px, 32, 32, ["ccd_response": 0.5])
        XCTAssertLessThan(half.y.data[31 * half.y.width + 5], blackY, "strength scales it")
        let white = rgb(camera(patch((250, 250, 250)), 32, 32, ["ccd_response": 1]))
        XCTAssertLessThanOrEqual(max(white.0, white.1, white.2), 255.6)
    }

    func testSharpeningOvershoots() {
        let w = 32, h = 16
        var px = [UInt8](repeating: 255, count: w * h * 4)
        for y in 0..<h { for x in 0..<w { for c in 0..<3 { px[(y * w + x) * 4 + c] = x < 16 ? 40 : 200 } } }
        let sharp = camera(px, w, h, ["sharpening": 1])
        let row = (0..<w).map { sharp.y.data[8 * sharp.y.width + $0] }
        XCTAssertLessThan(row[15], 35, "dark halo before the edge: \(row[13...18])")
        XCTAssertGreaterThan(row[16], 205, "bright halo after it")
        XCTAssertEqual(row[2], 40, accuracy: 0.6, "flat areas untouched")
    }

    func testFrameRateIsWholeFrames() {
        let t = DigitalTiming(sourceFPS: 30, settings: DigitalSettings(values: ["frame_rate": 29.1]))
        XCTAssertEqual(t.captureFPS, 29)
        XCTAssertEqual(DigitalTiming(sourceFPS: 30, settings: DigitalSettings(values: ["frame_rate": 29.6])).captureFPS, 30)
        XCTAssertEqual(DigitalParam.byID["frame_rate"]?.step, 1)
        XCTAssertEqual(DigitalParam.startingValues["frame_rate"], 24)
    }

    func testHaloWidth() {
        let w = 32, h = 16
        var px = [UInt8](repeating: 255, count: w * h * 4)
        for y in 0..<h { for x in 0..<w { for c in 0..<3 { px[(y * w + x) * 4 + c] = x < 16 ? 40 : 200 } } }
        let row = { (p: CodecPicture) in (0..<w).map { p.y.data[8 * p.y.width + $0] } }
        let tight = camera(px, w, h, ["sharpening": 1])
        XCTAssertEqual(row(camera(px, w, h, ["sharpening": 1, "sharpening_width": 1])), row(tight),
                       "1 px is the sharpening as it always was")
        XCTAssertEqual(row(tight)[13], 40, accuracy: 0.6, "a 1 px halo doesn't reach 3 px out")
        let wide = row(camera(px, w, h, ["sharpening": 1, "sharpening_width": 3]))
        XCTAssertLessThan(wide[13], 30, "a 3 px halo does: \(wide[10...21])")
        XCTAssertGreaterThan(wide[18], 210)
        XCTAssertEqual(wide[2], 40, accuracy: 0.6, "flat areas untouched")
        let between = row(camera(px, w, h, ["sharpening": 1, "sharpening_width": 2.5]))
        XCTAssertLessThan(between[13], 40 - 0.6)
        XCTAssertGreaterThan(between[13], wide[13], "fractional widths fall between")
    }

    // MARK: a toy camera

    /// A vertical edge from `left` to `right` in the middle of the picture.
    func edge(_ left: UInt8, _ right: UInt8, _ w: Int = 32, _ h: Int = 16) -> [UInt8] {
        var px = [UInt8](repeating: 255, count: w * h * 4)
        for y in 0..<h { for x in 0..<w { for c in 0..<3 { px[(y * w + x) * 4 + c] = x < w / 2 ? left : right } } }
        return px
    }

    func row(_ p: CodecPicture, _ y: Int = 8, _ w: Int = 32) -> [Float] {
        (0..<w).map { p.y.data[y * p.y.width + $0] }
    }

    /// The camera's picture as arrays: a plane's memory goes with its
    /// picture, so it can't be read from one that was never kept.
    func samples(_ px: [UInt8], _ w: Int, _ h: Int, _ values: [String: Double]) -> (y: [Float], cb: [Float], cr: [Float]) {
        let p = camera(px, w, h, values)
        return withExtendedLifetime(p) {
            let copy = { (c: CodecPlane) in (0..<h).flatMap { y in (0..<w).map { c.data[y * c.width + $0] } } }
            return (copy(p.y), copy(p.cb), copy(p.cr))
        }
    }

    func testToyCameraControlsAreOffByDefault() {
        // Looks saved before them carry no value for them, and must keep
        // their picture; no format or starting value turns one on.
        for id in ["dark_outlines", "black_crush", "blown_highlights", "violet_blues"] {
            XCTAssertEqual(DigitalParam.byID[id]?.defaultValue, 0, id)
            XCTAssertEqual(DigitalParam.startingValues[id] ?? 0, 0, id)
            for f in DigitalFormat.all { XCTAssertEqual(f.values[id] ?? 0, 0, "\(f.id) \(id)") }
            // Not a name an old look used for something else.
            XCTAssertEqual(DigitalSettings.migrated([id: 0.5], lookVersion: 1)[id], 0.5, id)
        }
        let px = frame(0), w = capture.width, h = capture.height
        let small = scaled(px, ["aliasing": 0, "fields": 0])
        let base: [String: Double] = ["sharpening": 0.7, "sharpening_width": 2.5, "ccd_response": 0.5, "saturation": 1.2]
        let a = samples(small, w, h, base)
        let b = samples(small, w, h, base.merging(["dark_outlines": 0, "black_crush": 0, "blown_highlights": 0, "violet_blues": 0]) { _, n in n })
        XCTAssertTrue(a == b)
        // And each does something once it's up.
        for id in ["dark_outlines", "black_crush", "blown_highlights", "violet_blues"] {
            XCTAssertFalse(a == samples(small, w, h, base.merging([id: 0.5]) { _, n in n }), id)
        }
    }

    func testDarkOutlinesDeepenOnlyTheDarkSide() {
        let px = edge(110, 150)
        let even = row(camera(px, 32, 16, ["sharpening": 0.6]))
        let inked = row(camera(px, 32, 16, ["sharpening": 0.6, "dark_outlines": 0.5]))
        XCTAssertEqual(110 - even[15], even[16] - 150, accuracy: 0.6, "level at 0")
        XCTAssertEqual(inked[16], even[16], accuracy: 0.01, "the bright rim stays")
        XCTAssertEqual(110 - inked[15], 2 * (110 - even[15]), accuracy: 0.6, "twice as dark at 50%")
        XCTAssertEqual(inked[2], 110, accuracy: 0.6, "flat areas untouched")
    }

    func testSharpeningPast100() {
        // A faint edge: a strong one is pure black and white by 260%.
        let px = edge(120, 140)
        // Each sensor's own picture of a hard edge, then sharpened.
        for sensor in 0..<3 {
            var last: Float = 0, halo100: Float = 0
            for s in stride(from: 0.5, through: 3, by: 0.125) {
                let v: [String: Double] = ["sharpening": s, "sensor": Double(sensor), "fields": 0]
                let shot = scaled(px, v, from: (32, 16), to: (32, 16))
                let y = samples(shot, 32, 16, v).y
                // Mean over the rows: a mosaic's differ from each other.
                var mean = [Float](repeating: 0, count: 32)
                for r in 4..<12 { for x in 0..<32 { mean[x] += y[r * 32 + x] / 8 } }
                let top: Float = mean.max()!, bottom: Float = mean.min()!
                let halo: Float = (top - 140) + (120 - bottom)
                XCTAssertGreaterThan(halo, last, "sensor \(sensor), \(s)")
                if s == 1 { halo100 = halo }
                last = halo
                XCTAssertEqual(mean[3], 120, accuracy: 0.6, "flat areas untouched")
            }
            XCTAssertGreaterThan(last, halo100 * 1.8, "sensor \(sensor): 300% is far past 100%")
            let v: [String: Double] = ["sensor": Double(sensor)]
            let one = samples(px, 32, 16, v.merging(["sharpening": 1]) { _, n in n }).y
            let over = samples(px, 32, 16, v.merging(["sharpening": 1.001]) { _, n in n }).y
            for i in one.indices { XCTAssertEqual(over[i], one[i], accuracy: 0.5, "no jump at 100%") }
        }
    }

    func testBlackCrush() {
        let v = { (y: UInt8, a: Double) in self.samples(self.patch((y, y, y)), 32, 32, ["black_crush": a]).y[0] }
        XCTAssertEqual(v(14, 0.4), 0, "shadows to solid black")
        XCTAssertEqual(v(38, 1), 0)
        XCTAssertGreaterThan(v(38, 0.4), 5, "but not what's above them")
        XCTAssertEqual(v(240, 0.4), 255, accuracy: 0.01)
        XCTAssertEqual(v(0, 0.1), 0)
        // Never lifts a shadow, never folds one tone over another.
        for a in stride(from: Float(0.1), through: 1, by: 0.1) {
            let crush = BlackCrush(amount: a)
            var last: Float = -1
            for y in 0...255 {
                let out = crush.luma(Float(y))
                XCTAssertGreaterThanOrEqual(out, last, "\(a) \(y)")
                if y < 100 { XCTAssertLessThanOrEqual(out, Float(y) + 0.01, "\(a) \(y)") }
                last = out
            }
        }
        // Dark colors keep their color, and get richer for being darker
        // (a crushed scene must not turn black and white)...
        for a in [0.4, 0.7, 1.0] {
            let before = samples(patch((110, 60, 50)), 32, 32, [:])
            let after = samples(patch((110, 60, 50)), 32, 32, ["black_crush": a])
            XCTAssertLessThan(after.y[0], before.y[0], "\(a)")
            XCTAssertGreaterThan((after.cr[0] - 128) / after.y[0], (before.cr[0] - 128) / before.y[0], "\(a)")
        }
        // ...but what falls to black is black, whatever color it was.
        let dark = samples(patch((40, 20, 20)), 32, 32, ["black_crush": 0.7])
        XCTAssertEqual(dark.y[0], 0)
        XCTAssertEqual(dark.cr[0], 128, accuracy: 0.01)
        let lit = samples(patch((200, 90, 90)), 32, 32, ["black_crush": 0.5])
        XCTAssertEqual(lit.cr[0], samples(patch((200, 90, 90)), 32, 32, [:]).cr[0], accuracy: 0.01)
        // After the sharpening: a dark outline goes all the way down.
        let outlined = row(camera(edge(60, 150), 32, 16, ["sharpening": 1, "black_crush": 0.4]))
        XCTAssertEqual(outlined[15], 0)
    }

    func testBlownHighlightsLeaveTheMidtones() {
        let v = { (c: (UInt8, UInt8, UInt8), a: Double) in self.samples(self.patch(c), 32, 32, ["blown_highlights": a]) }
        for y in [0, 60, 127] as [UInt8] { XCTAssertEqual(v((y, y, y), 1).y[0], Float(y), accuracy: 0.01) }
        XCTAssertLessThan(v((150, 150, 150), 0.5).y[0], 162, "mid-tones hardly move")
        XCTAssertEqual(v((190, 190, 190), 0.5).y[0], 255, accuracy: 0.01, "bright parts burn out")
        XCTAssertLessThan(v((170, 170, 170), 0.5).y[0], 250, "but not all of them at 50%")
        XCTAssertEqual(v((175, 175, 175), 1).y[0], 255, accuracy: 0.01)
        // A warm white goes white; skin keeps its hue on the way up.
        let lamp = v((240, 215, 180), 1)
        XCTAssertEqual(lamp.cb[0], 128, accuracy: 0.5); XCTAssertEqual(lamp.cr[0], 128, accuracy: 0.5)
        let skin = v((190, 135, 110), 0), lit = v((190, 135, 110), 0.5)
        XCTAssertEqual((lit.cr[0] - 128) / (lit.cb[0] - 128), (skin.cr[0] - 128) / (skin.cb[0] - 128), accuracy: 0.05)
        // Never folds one tone over another.
        var last: Float = -1
        for y in 0...255 { let out = v((UInt8(y), UInt8(y), UInt8(y)), 1).y[0]; XCTAssertGreaterThanOrEqual(out, last); last = out }
    }

    func testNoiseReductionPast100WipesGrainNotEdges() {
        // Grain of about ±8 on both sides of a hard edge.
        var px = edge(90, 170)
        var rng = SplitMix(seed: 7)
        for i in 0..<(32 * 16) {
            let n = Int(rng.unit() * 24) - 12
            for c in 0..<3 { px[i * 4 + c] = UInt8(min(255, max(0, Int(px[i * 4 + c]) + n))) }
        }
        func grain(_ nr: Double) -> (Float, Float) {
            let y = samples(px, 32, 16, ["noise_reduction": nr]).y
            var flat: [Float] = []
            for r in 3..<13 { flat += y[(r * 32 + 2)..<(r * 32 + 13)] }
            let mean = flat.reduce(0, +) / Float(flat.count)
            var spread: Float = 0, step: Float = 0
            for v in flat { spread += (v - mean) * (v - mean) }
            for r in 3..<13 { step += (y[r * 32 + 16] - y[r * 32 + 15]) / 10 }
            return ((spread / Float(flat.count)).squareRoot(), step)
        }
        let at100 = grain(1), at150 = grain(1.5), at200 = grain(2)
        XCTAssertLessThan(at150.0, at100.0 * 0.75); XCTAssertLessThan(at200.0, at100.0 * 0.5)
        XCTAssertGreaterThan(at200.1, 70, "the edge stays hard: \(at200.1)")
        XCTAssertEqual(grain(1.001).0, at100.0, accuracy: 0.05, "no jump at 100%")
        // A lone speck goes too, or the sharpening would blow it up.
        var dot = patch((100, 100, 100)); for c in 0..<3 { dot[(16 * 32 + 16) * 4 + c] = 200 }
        XCTAssertEqual(samples(dot, 32, 32, ["noise_reduction": 2]).y[16 * 32 + 16], 100, accuracy: 1)
    }

    func testVioletBluesLeaveEverythingElse() {
        func shift(_ c: (UInt8, UInt8, UInt8)) -> (Float, Float, Float) {
            let a = samples(patch(c), 32, 32, [:]), b = samples(patch(c), 32, 32, ["violet_blues": 1])
            return (b.y[0] - a.y[0], b.cb[0] - a.cb[0], b.cr[0] - a.cr[0])
        }
        let sky = shift((110, 160, 230))
        XCTAssertGreaterThan(sky.2, 20, "a blue sky turns violet: \(sky)")
        XCTAssertEqual(sky.0, 0); XCTAssertEqual(sky.1, 0)
        for (name, c) in [("gray", (128, 128, 128)), ("white", (250, 250, 250)), ("skin", (220, 170, 140)),
                          ("grass", (80, 140, 60)), ("red", (200, 40, 40))] as [(String, (UInt8, UInt8, UInt8))] {
            XCTAssertEqual(shift(c).2, 0, accuracy: 0.05, name)
        }
        XCTAssertLessThan(shift((200, 60, 200)).2, 4, "a purple isn't pushed on into red")
    }

    func testLowLightNoiseGrowsInTheDark() {
        let w = 64, h = 32
        func flat(_ v: UInt8) -> [UInt8] {
            var px = [UInt8](repeating: 255, count: w * h * 4)
            for i in 0..<(w * h) { for c in 0..<3 { px[i * 4 + c] = v } }
            return px
        }
        func spread(_ p: CodecPicture) -> Float {
            let ys = (0..<h).flatMap { y in (0..<w).map { p.y.data[y * p.y.width + $0] } }
            let mean = ys.reduce(0, +) / Float(ys.count)
            return (ys.map { ($0 - mean) * ($0 - mean) }.reduce(0, +) / Float(ys.count)).squareRoot()
        }
        let night = flat(25), day = flat(180)
        let plain = spread(camera(night, w, h, ["sensor_noise": 0.1]))
        let gained = spread(camera(night, w, h, ["sensor_noise": 0.1, "low_light_noise": 1]))
        XCTAssertGreaterThan(gained, plain * 3, "a dark scene gets the gain's noise: \(plain) → \(gained)")
        // Grain, not streaks: nearby rows' noise is unrelated at any shift.
        let p = camera(night, w, h, ["sensor_noise": 0.1, "low_light_noise": 1])
        let ys = (0..<h).map { y in (0..<w).map { p.y.data[y * p.y.width + $0] } }
        let mean = ys.joined().reduce(0, +) / Float(w * h)
        var worst: Float = 0
        for k in 1...8 { for d in -3...3 {
            var sab: Float = 0, saa: Float = 0, sbb: Float = 0
            for y in 0..<(h - k) { for x in 3..<(w - 3) {
                let a = ys[y][x] - mean, b = ys[y + k][x + d] - mean
                sab += a * b; saa += a * a; sbb += b * b
            } }
            worst = max(worst, abs(sab / (saa * sbb).squareRoot()))
        } }
        XCTAssertLessThan(worst, 0.2, "rows repeat nearby rows, shifted")
        // A flash-lit night shot: a bright subject filling the middle of a
        // black frame still reads as night (the exposure meter wouldn't).
        var lit = flat(20)
        for y in 0..<h { for x in 0..<w where abs(x - w / 2) < 14 { for c in 0..<3 { lit[(y * w + x) * 4 + c] = 235 } } }
        XCTAssertGreaterThan(DigitalVideoRenderer.meteredMean(lit, width: w, height: h, gains: (1, 1, 1)),
                             DigitalVideoRenderer.gainKnee, "the scenario: meters as bright")
        XCTAssertGreaterThan(DigitalVideoRenderer.sensorGain(medianLuma: DigitalVideoRenderer.medianLuma(lit, width: w, height: h)), 4)
        let half = spread(camera(night, w, h, ["sensor_noise": 0.1, "low_light_noise": 0.5]))
        XCTAssertTrue(half > plain && half < gained)
        XCTAssertTrue(camera(day, w, h, ["sensor_noise": 0.1]).y.data
                      == camera(day, w, h, ["sensor_noise": 0.1, "low_light_noise": 1]).y.data,
                      "daylight needs no gain")
        XCTAssertTrue(camera(night, w, h, ["low_light_noise": 1]).y.data == camera(night, w, h, [:]).y.data,
                      "nothing without sensor noise")
    }

    /// Fine gray stripes, finer than a 160-wide camera can hold.
    func stripes(_ w: Int = 640, _ h: Int = 64, period: Double = 7.0 / 3) -> [UInt8] {
        var px = [UInt8](repeating: 255, count: w * h * 4)
        for y in 0..<h { for x in 0..<w {
            let v = UInt8(128 + 100 * cos(2 * .pi * Double(x) / period))
            for c in 0..<3 { px[(y * w + x) * 4 + c] = v } } }
        return px
    }

    // Keep the array storage alive through the full scale call in optimized builds.
    private func scaled(_ px: [UInt8], _ values: [String: Double],
                        from: (width: Int, height: Int)? = nil, to: (Int, Int)? = nil) -> [UInt8] {
        let source = from ?? size
        return px.withUnsafeBytes { bytes in
            DigitalVideoRenderer.scale(UnsafeMutableRawPointer(mutating: bytes.baseAddress!),
                                       width: source.width, height: source.height, rowBytes: source.width * 4,
                                       to: to ?? capture, optics: DigitalSettings(values: values))
        }
    }

    func sampled(_ px: [UInt8], _ aliasing: Double, w: Int = 640, h: Int = 64) -> [UInt8] {
        scaled(px, ["aliasing": aliasing], from: (w, h), to: (160, 16))
    }

    func testAliasingTurnsFineStripesIntoFalseColor() {
        func chroma(_ aliasing: Double) -> Float {
            let pic = camera(sampled(stripes(), aliasing), 160, 16, [:])
            var s: Float = 0
            for i in 0..<(160 * 16) { s += abs(pic.cb.data[i] - 128) + abs(pic.cr.data[i] - 128) }
            return s / Float(160 * 16)
        }
        XCTAssertLessThan(chroma(0), 2, "filtered properly: gray stays gray")
        XCTAssertGreaterThan(chroma(0.5), 20, "aliased: false color")
        XCTAssertGreaterThan(chroma(1), chroma(0.5) * 1.2, "above 50% the boost makes it stronger")
    }

    func testAliasingRainbowsSurviveQuarterWidthColor() {
        // Stripes just off the sensor's own pitch (4 source px per capture
        // px here) beat slowly: the false color there has to turn through
        // every hue, and survive DV's 4:1:1 averaging.
        let px = stripes(period: 4.0 * 1.04)
        let small = sampled(px, 1)
        let pic = DigitalVideoRenderer.capture(small, geometry: CodecGeometry(width: 160, height: 16, chroma: .quarterWide),
                                               settings: DigitalSettings(values: ["sensor_noise": 0, "noise_reduction": 0]),
                                               index: 0)
        var quadrants = Set<Int>()
        var strength: Float = 0
        for x in 0..<pic.cb.width - 2 {
            let cb = pic.cb.data[4 * pic.cb.width + x] - 128, cr = pic.cr.data[4 * pic.cr.width + x] - 128
            strength += abs(cb) + abs(cr)
            if abs(cb) + abs(cr) > 8 { quadrants.insert((cb >= 0 ? 1 : 0) + (cr >= 0 ? 2 : 0)) }
        }
        XCTAssertEqual(quadrants.count, 4, "hue goes all the way round: \(quadrants)")
        XCTAssertGreaterThan(strength / Float(pic.cb.width - 2), 15)
    }

    func testOneFieldDoublesEveryOtherLine() {
        let small = scaled(frame(3), ["fields": 1])
        let rowBytes = capture.width * 4
        for y in stride(from: 0, to: capture.height - 1, by: 2) {
            XCTAssertTrue(small[(y * rowBytes)..<((y + 1) * rowBytes)] == small[((y + 1) * rowBytes)..<((y + 2) * rowBytes)])
        }
    }

    // MARK: - cost

    func testCodecIsFastEnoughForPlayback() {
        func perFrame(_ format: String, width: Int, height: Int) -> Double {
            let r = DigitalVideoRenderer()
            let s = settings(format, ["frame_rate": 30])
            var px = [UInt8](repeating: 0, count: 1280 * 720 * 4)
            for i in 0..<px.count { px[i] = UInt8((i * 31 + i / 5000) & 255) }
            let t0 = Date()
            for n in 0..<20 {
                px.withUnsafeMutableBytes {
                    r.process(frame: n, pixels: $0.baseAddress!, width: 1280, height: 720, rowBytes: 1280 * 4,
                              captureSize: (width, height), sourceFPS: 30, settings: s)
                }
            }
            return Date().timeIntervalSince(t0) / 20 * 1000
        }
        let call = perFrame("video_call", width: 320, height: 180)
        let dv = perFrame("minidv", width: 720, height: 404)
        print("DIGITAL-PERF video call 320: \(String(format: "%.1f", call)) ms/frame, MiniDV 720: \(String(format: "%.1f", dv)) ms/frame (from 1280×720)")
        #if !DEBUG
        // Only an optimized build says anything about real cost.
        XCTAssertLessThan(call, 30)
        XCTAssertLessThan(dv, 40)
        #endif
    }
}
