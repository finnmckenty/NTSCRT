import XCTest
import Metal
@testable import CrtCore

/// Rainbow noise (RainbowNoise.swift): a recording started over an un-erased
/// tape, whose old color shows through for the first seconds.
final class RainbowNoiseTests: XCTestCase {

    private var context: MetalContext!
    private let W = 320, A = 240

    override func setUpWithError() throws {
        context = try MetalContext()
    }

    private var readable: MTLStorageMode { context.device.hasUnifiedMemory ? .shared : .managed }

    private func gray() -> MTLTexture {
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: W,
                                                         height: A, mipmapped: false)
        d.usage = [.shaderRead]
        d.storageMode = readable
        let t = context.device.makeTexture(descriptor: d)!
        let bytes = [UInt8](repeating: 96, count: W * A * 4)
        t.replace(region: MTLRegionMake2D(0, 0, W, A), mipmapLevel: 0, withBytes: bytes, bytesPerRow: W * 4)
        return t
    }

    private func render(time: Double, _ values: [String: Double]) throws -> [UInt8] {
        let renderer = try GlitchRenderer(context: context)
        let cb = context.queue.makeCommandBuffer()!
        let tex = try renderer.encode(into: cb, chainInput: gray(), time: time,
                                      settings: GlitchSettings(values: values))
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: W,
                                                         height: A, mipmapped: false)
        d.storageMode = readable
        let staging = context.device.makeTexture(descriptor: d)!
        let blit = cb.makeBlitCommandEncoder()!
        blit.copy(from: tex, to: staging)
        if staging.storageMode == .managed { blit.synchronize(resource: staging) }
        blit.endEncoding()
        cb.commit(); cb.waitUntilCompleted()
        var out = [UInt8](repeating: 0, count: W * A * 4)
        staging.getBytes(&out, bytesPerRow: W * 4, from: MTLRegionMake2D(0, 0, W, A), mipmapLevel: 0)
        return out
    }

    /// (I, Q) of an output pixel.
    private func iq(_ px: [UInt8], _ x: Int, _ y: Int) -> (Double, Double) {
        let i = (y * W + x) * 4
        let b = Double(px[i]) / 255, g = Double(px[i + 1]) / 255, r = Double(px[i + 2]) / 255
        return (0.596 * r - 0.274 * g - 0.322 * b, 0.211 * r - 0.523 * g + 0.312 * b)
    }
    private func color(_ px: [UInt8], _ x: Int, _ y: Int) -> Double {
        let c = iq(px, x, y)
        return (c.0 * c.0 + c.1 * c.1).squareRoot()
    }
    /// The share of the picture with visible color.
    private func colored(_ px: [UInt8]) -> Double {
        var n = 0
        for y in 0..<A { for x in 0..<W where color(px, x, y) > 0.03 { n += 1 } }
        return Double(n) / Double(W * A)
    }

    /// Intensity low: the one stripe.
    private let on: [String: Double] = ["vcr": 1, "rainbow_noise": 1, "rainbow_intensity": 0.1]

    private func lines(at time: Double, _ values: [String: Double]) -> [VcrLine] {
        let sim = ReceiverSimulator(raster: ReceiverRaster(width: W, activeLines: A))
        sim.resimulate(to: time, frameDuration: 1 / 30.0, settingsAt: { _ in GlitchSettings(values: values) })
        return sim.plan().vcr?.lines ?? []
    }

    /// Where the old recording's burst lands in the picture on a line with
    /// this timing (pixels), if it lands in the picture at all.
    private func stripe(_ shift: Float) -> Double? {
        var u = 6.55 - Double(shift)
        if u < 0 { u += NTSCTiming.line }
        let x = (u - NTSCTiming.activeStart) / NTSCTiming.activeLength * Double(W)
        return x > 20 && x < Double(W) - 20 ? x : nil
    }

    func testItNeedsTheSwitchAndStaysForAsLongAsItIsOn() throws {
        XCTAssertTrue(lines(at: 1.0, ["vcr": 1]).allSatisfy { $0.oldLevel == 0 })
        XCTAssertTrue(lines(at: 1.0, ["vcr": 1, "rainbow_noise": 1, "rainbow_intensity": 0]).allSatisfy { $0.oldLevel == 0 })
        // On every line, a second in and a minute in (past the first table).
        for t in [1.0, 3.0, 8.0, 61.0] {
            XCTAssertTrue(lines(at: t, on).allSatisfy { $0.oldLevel > 0.4 }, "\(t) s")
        }
        // And still drifting then: the stripe is somewhere else a second on.
        let a = lines(at: 61.0, on)[A / 2].oldShift, b = lines(at: 62.0, on)[A / 2].oldShift
        XCTAssertGreaterThan(abs(a - b), 2)
    }

    func testABlankOldRecordingLeavesAStripeWhereItsBurstLands() throws {
        // A moment when the stripe stands in the picture.
        let times = stride(from: 1.2, to: 2.0, by: 0.1)
        guard let (time, x) = times.lazy.compactMap({ t -> (Double, Double)? in
            let l = self.lines(at: t, self.on)
            guard l[self.A / 2].oldLevel > 0, let x = self.stripe(l[self.A / 2].oldShift) else { return nil }
            return (t, x)
        }).first else { return XCTFail("the stripe never stands in the picture") }

        let px = try render(time: time, on)
        let y = A / 2
        let profile = (0..<W).map { color(px, $0, y) }
        let peak = profile.indices.max { profile[$0] < profile[$1] }!
        XCTAssertEqual(Double(peak), x, accuracy: 8, "the stripe is where the old burst falls")
        XCTAssertGreaterThan(profile[peak], 0.06, "and plainly colored")
        // About 5% of the picture wide (2.5 µs of 52.7), and nothing else.
        let wide = profile.filter { $0 > profile[peak] / 2 }.count
        XCTAssertGreaterThan(wide, W * 3 / 100)
        XCTAssertLessThan(wide, W * 9 / 100)
        XCTAssertLessThan(colored(px), 0.12)
        XCTAssertLessThan(colored(try render(time: time, ["vcr": 1])), 0.02)
        // Color is how much of it survived.
        let faint = try render(time: time, on.merging(["rainbow_color": 0.15]) { $1 })
        XCTAssertLessThan(color(faint, peak, y), 0.5 * profile[peak])
        XCTAssertGreaterThan(color(faint, peak, y), 0.1 * profile[peak])
    }

    func testTheStripesHueIsTheOldTimingFortyTurnsALine() throws {
        // The old color carrier runs at 40 cycles a line, so two lines whose
        // old timing differs by d µs differ in hue by 40·d/line turns.
        var checked = 0
        for time in stride(from: 1.2, to: 2.2, by: 0.1) {
            let l = lines(at: time, on)
            let (ya, yb) = (A * 3 / 10, A * 7 / 10)
            guard l[ya].oldLevel > 0, l[yb].oldLevel > 0,
                  let xa = stripe(l[ya].oldShift), let xb = stripe(l[yb].oldShift) else { continue }
            // (Not beside the splice, where the hue steps and the comb
            // filter averages the lines either side of it.)
            func steady(_ y: Int) -> Bool {
                abs(l[y - 6].oldShift - l[y].oldShift) < 0.1 && abs(l[y + 6].oldShift - l[y].oldShift) < 0.1
            }
            guard steady(ya), steady(yb) else { continue }
            let px = try render(time: time, on)
            func hue(_ x: Double, _ y: Int) -> Double {
                var i = 0.0, q = 0.0
                for dy in -2...2 { for dx in -2...2 {
                    let c = iq(px, Int(x.rounded()) + dx, y + dy)
                    i += c.0; q += c.1
                } }
                return atan2(q, i)
            }
            let expected = 40 * 2 * Double.pi * Double(l[yb].oldShift - l[ya].oldShift) / NTSCTiming.line
            var miss = hue(xb, yb) - hue(xa, ya) - expected
            miss -= 2 * .pi * (miss / (2 * .pi)).rounded()
            XCTAssertEqual(miss, 0, accuracy: 0.5, "at \(time) s")
            checked += 1
        }
        XCTAssertGreaterThan(checked, 2)
    }

    func testIntensityBringsMoreOfTheOldRecordingsThrough() throws {
        // Over several moments (bands come and go with the old picture).
        func area(_ intensity: Double) throws -> Double {
            try [1.5, 3.0, 4.5, 6.0].map {
                colored(try render(time: $0, on.merging(["rainbow_intensity": intensity]) { $1 }))
            }.reduce(0, +) / 4
        }
        let one = try area(0.1), some = try area(0.5), all = try area(1)
        XCTAssertLessThan(one, 0.12)
        XCTAssertGreaterThan(some, one + 0.03)
        XCTAssertGreaterThan(all, some + 0.1)
    }

    func testItStartsWhereItIsSwitchedOn() throws {
        // Keyframed on at 3 s: nothing before, and the recording starts there.
        let frame = 1 / 30.0
        func settings(_ t: Double) -> GlitchSettings {
            GlitchSettings(values: t >= 3 ? on : ["vcr": 1])
        }
        func lines(at time: Double, from snap: ReceiverSimulator.Snapshot? = nil,
                   keep: ((ReceiverSimulator.Snapshot) -> Void)? = nil) -> [VcrLine] {
            let sim = ReceiverSimulator(raster: ReceiverRaster(width: W, activeLines: A))
            sim.resimulate(to: time, frameDuration: frame, settingsAt: settings, resumeFrom: snap, checkpoint: keep)
            return sim.plan().vcr?.lines ?? []
        }
        XCTAssertTrue(lines(at: 2.9).allSatisfy { $0.oldLevel == 0 })
        XCTAssertTrue(lines(at: 4.0).contains { $0.oldLevel > 0.4 })
        XCTAssertTrue(lines(at: 9.0).contains { $0.oldLevel > 0.4 })
        // One second in at 4 s, as a recording on from the start is at 1 s
        // (to within the frame the switch was seen on).
        let late = lines(at: 4.0)[A / 2], early = self.lines(at: 1.0, on)[A / 2]
        XCTAssertEqual(late.oldLevel, early.oldLevel)
        // And a seek that resumes from a checkpoint finds it the same.
        var snaps: [ReceiverSimulator.Snapshot] = []
        let straight = lines(at: 4.4, keep: { snaps.append($0) })
        let resumed = lines(at: 4.4, from: snaps.last { $0.time > 3.5 })
        XCTAssertNotNil(snaps.last { $0.time > 3.5 })
        XCTAssertEqual(straight, resumed)
    }
}
