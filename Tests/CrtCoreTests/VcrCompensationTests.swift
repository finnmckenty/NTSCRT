import Metal
import XCTest
@testable import CrtCore

final class VcrCompensationTests: XCTestCase {
    /// Exercise the real switch and delay filters independently of the tape
    /// map. The phases on either side of a splice can be unrelated.
    func testCarrierPhaseAndRepeatedDelay() throws {
        let context = try MetalContext()
        let device = context.device
        let source = VcrStage.metalSource + """

        kernel void measureDelay(device float2* z [[buffer(0)]],
                                 device uchar* trips [[buffer(1)]],
                                 device float* result [[buffer(2)]]) {
            // Constant frequency with a 20 dB level change at the cut.
            // Sweep all phases, then measure the two opposite transients.
            float w = 2.0f * M_PI_F * 4.0f / \(Float(VcrChannel.sampleRate));
            float quarter = M_PI_2_F / w;
            z[0] = float2(cos(w), -sin(w));
            z[1] = float2(1,0);
            trips[0] = trips[1] = 0;
            trips[2] = 1;
            float sum = 0;
            for (int j = 0; j < 64; j++) {
                float phase = w + 2.0f * M_PI_F * j / 64.0f;
                z[2] = 0.1f * float2(cos(phase), sin(phase));
                float step = carrierStep(z, trips, 2, 2, true, quarter) / w;
                if (j == 0 || j == 8 || j == 56) result[j == 56 ? 2 : j / 8] = step;
                sum += step;
            }
            result[3] = sum / 64.0f;

            // A carrier and a pair of small sidebands. At the center,
            // imaginary / real measures modulation independently of gain.
            for (int j = 0; j < 64; j++) {
                float x = float(j - 32);
                float2 c = float2(cos(x * w), sin(x * w));
                z[j] = c + float2(-c.y, c.x) * 0.03f * cos(0.45f * x);
                trips[j] = 0;
            }
            for (int k = 1; k <= 12; k++) {
                float2 v = delayedFM(z, trips, 0, 32, 64, k, 2, w);
                result[3 + k] = v.y / (0.03f * v.x);
            }
            // A pulse of minimum duration should switch early without
            // shortening its trailing hold or reaching into another row.
            for (int j = 32; j < 46; j++) trips[j] = 1;
            int errors = 0;
            for (int j = 0; j < 64; j++)
                errors += replacing(trips, 0, j, 64) != (j >= 18 && j < 46);
            result[16] = float(errors);
            result[17] = float(delayRows(1, 260));
            result[18] = float(delayRows(1, 520));
            result[19] = float(delayRows(12, 1169));
        }
        """
        let lib = try device.makeLibrary(source: source, options: nil)
        let fn = try XCTUnwrap(lib.makeFunction(name: "measureDelay"))
        let pipe = try device.makeComputePipelineState(function: fn)
        let carrier = try XCTUnwrap(device.makeBuffer(length: 64 * 8, options: .storageModePrivate))
        let history = try XCTUnwrap(device.makeBuffer(length: 64, options: .storageModePrivate))
        let output = try XCTUnwrap(device.makeBuffer(length: 20 * 4, options: .storageModeShared))
        let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
        let enc = try XCTUnwrap(cb.makeComputeCommandEncoder())
        enc.setComputePipelineState(pipe)
        enc.setBuffer(carrier, offset: 0, index: 0)
        enc.setBuffer(history, offset: 0, index: 1)
        enc.setBuffer(output, offset: 0, index: 2)
        let size = MTLSize(width: 1, height: 1, depth: 1)
        enc.dispatchThreads(size, threadsPerThreadgroup: size)
        enc.endEncoding()
        cb.commit()
        cb.waitUntilCompleted()
        if let error = cb.error { throw error }
        let r = output.contents().bindMemory(to: Float.self, capacity: 20)
        XCTAssertEqual(r[0], 1, accuracy: 0.001, "level alone must not make a spark")
        XCTAssertEqual(r[1], 1.5, accuracy: 0.001, "positive phase step")
        XCTAssertEqual(r[2], 0.5, accuracy: 0.001, "negative phase step")
        XCTAssertEqual(r[3], 1, accuracy: 0.001, "no dark bias across a full cycle")
        for k in 1...12 {
            XCTAssertEqual(r[3 + k], Float(pow(cos(0.45), Double(2 * k))), accuracy: 0.001,
                           "sideband after \(k) trips")
        }
        XCTAssertEqual(r[16], 0, "switch window")
        XCTAssertEqual(r[17], 1, "1H at 240 rows")
        XCTAssertEqual(r[18], 2, "1H at 480 rows")
        XCTAssertEqual(r[19], 53, "12H at 1080 rows, rounded only once")
    }

    func testCompensationRepairsFlawsAndLeavesSomeVisibleDamage() throws {
        let context = try MetalContext()
        let renderer = try GlitchRenderer(context: context)
        let w = 320, h = 240
        let src = try XCTUnwrap(makeStagingTexture(device: context.device, width: w, height: h))
        let dst = try XCTUnwrap(makeStagingTexture(device: context.device, width: w, height: h))
        let region = MTLRegionMake2D(0, 0, w, h)
        // Two bars with different brightness and opposite red-blue contrast.
        // The previous line has the right picture at every horizontal position.
        let bars = (0..<(w * h)).map { i -> SIMD4<UInt8> in
            i % w < w / 2 ? SIMD4(64, 160, 218, 255) : SIMD4(196, 78, 42, 255)
        }
        src.replace(region: region, mipmapLevel: 0, withBytes: bars, bytesPerRow: w * 4)

        func render(_ plan: GlitchFieldPlan) throws -> [SIMD4<UInt8>] {
            let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
            let output = try renderer.render(into: cb, chainInput: src, plan: plan)
            let blit = try XCTUnwrap(cb.makeBlitCommandEncoder())
            blit.copy(from: output, to: dst)
            if dst.storageMode == .managed { blit.synchronize(resource: dst) }
            blit.endEncoding()
            cb.commit()
            cb.waitUntilCompleted()
            if let error = cb.error { throw error }
            var pixels = Array(repeating: SIMD4<UInt8>.zero, count: w * h)
            dst.getBytes(&pixels, bytesPerRow: w * 4, from: region, mipmapLevel: 0)
            return pixels
        }
        func field(_ flaws: Double) -> GlitchFieldPlan {
            let sim = ReceiverSimulator(raster: ReceiverRaster(width: w, activeLines: h))
            sim.advance(to: 1, settings: GlitchSettings(values: ["vcr": 1, "tape_dropouts": flaws]))
            return sim.plan()
        }
        let clean = try render(field(0))
        func measure(_ pixels: [SIMD4<UInt8>]) -> (sparks: Int, color: Int) {
            var sparks = 0, color = 0
            for y in 20..<(h - 20) {
                for x in 20..<(w - 20) where abs(x - w / 2) > 20 {
                    let i = y * w + x
                    let p = pixels[i], ref = clean[i]
                    let delta = 0.299 * (Double(p.z) - Double(ref.z))
                        + 0.587 * (Double(p.y) - Double(ref.y))
                        + 0.114 * (Double(p.x) - Double(ref.x))
                    if abs(delta) > 50 { sparks += 1 }
                    color += (x < w / 2 ? 1 : -1) * (Int(p.z) - Int(p.x))
                }
            }
            return (sparks, color)
        }
        let reference = measure(clean)
        for flaws in [0.5, 1.0] {
            // Replay the same receiver timing so restored sync alone cannot pass.
            var plan = field(flaws)
            let on = measure(try render(plan))
            plan.settings.values["dropout_compensation"] = 0
            let off = measure(try render(plan))
            let detail = "oxide flaws \(flaws), compensated \(on), raw \(off)"
            XCTAssertLessThan(on.sparks, off.sparks * 9 / 10, detail)
            XCTAssertGreaterThan(on.sparks, 0, "the detector misses short interruptions, \(detail)")
            XCTAssertGreaterThan(on.color, reference.color / 2, detail)
        }
    }
}
