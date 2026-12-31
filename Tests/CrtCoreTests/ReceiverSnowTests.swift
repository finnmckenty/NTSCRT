import Metal
import XCTest
@testable import CrtCore

final class ReceiverSnowTests: XCTestCase {
    /// Inject a known RMS level into a locked receiver. Flat gray keeps the
    /// noise within range, so we can measure the filter without clipping.
    func testSnowHasSignalBandwidthAtDifferentOutputWidths() throws {
        let context = try MetalContext()
        let stage = try GlitchStage(device: context.device)
        let height = 64
        func render(width: Int, field: UInt32) throws -> [SIMD4<Float>] {
            let sim = ReceiverSimulator(raster: ReceiverRaster(width: width, activeLines: height))
            sim.advance(to: 0, settings: GlitchSettings())
            var plan = sim.plan()
            plan.fieldIndex = field
            for y in plan.rows.indices { plan.rows[y].noiseIRE = 5 }

            let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba32Float, width: width,
                                                             height: height, mipmapped: false)
            d.storageMode = context.device.hasUnifiedMemory ? .shared : .managed
            d.usage = [.shaderRead, .shaderWrite]
            let src = try XCTUnwrap(context.device.makeTexture(descriptor: d))
            let dst = try XCTUnwrap(context.device.makeTexture(descriptor: d))
            var pixels = Array(repeating: SIMD4<Float>(0.5, 0.5, 0.5, 1), count: width * height)
            let region = MTLRegionMake2D(0, 0, width, height)
            let stride = MemoryLayout<SIMD4<Float>>.stride * width
            src.replace(region: region, mipmapLevel: 0, withBytes: pixels, bytesPerRow: stride)
            let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
            stage.encode(into: cb, input: src, output: dst, plan: plan)
            if dst.storageMode == .managed {
                let blit = try XCTUnwrap(cb.makeBlitCommandEncoder())
                blit.synchronize(resource: dst)
                blit.endEncoding()
            }
            cb.commit()
            cb.waitUntilCompleted()
            if let error = cb.error { throw error }
            dst.getBytes(&pixels, bytesPerRow: stride, from: region, mipmapLevel: 0)
            return pixels
        }

        let width = 720
        let normal = try render(width: width, field: 17)
        let wide = try render(width: 3 * width, field: 17)
        let next = try render(width: width, field: 18)
        let noise = normal.map { p in
            (0.299 * Double(p.x) + 0.587 * Double(p.y) + 0.114 * Double(p.z) - 0.5) * 92.5
        }
        let power = noise.reduce(0) { $0 + $1 * $1 } / Double(noise.count)
        XCTAssertEqual(power.squareRoot(), 5, accuracy: 0.2)
        func correlation(_ lag: Int) -> Double {
            var sum = 0.0
            for i in lag..<noise.count { sum += noise[i] * noise[i - lag] }
            return sum / (Double(noise.count - lag) * power)
        }
        // 4.2 MHz on a 52.656 µs line: the next pixel shares some of
        // this pixel's noise, two away is past the first null.
        XCTAssertEqual(correlation(1), 0.55, accuracy: 0.07)
        XCTAssertEqual(correlation(2), -0.08, accuracy: 0.06)
        XCTAssertEqual(correlation(width), 0, accuracy: 0.05, "independent lines")

        // Every third sample of the wide image coincides with a pixel
        // center of the smaller one. Allow for fractional tap rounding.
        var sameTime: Float = 0, nextField: Float = 0
        for i in normal.indices {
            let a = wide[3 * i + 1] - normal[i], b = next[i] - normal[i]
            sameTime += (a * a).sum()
            nextField += (b * b).sum()
        }
        XCTAssertLessThan(sameTime / Float(normal.count), 1e-6)
        XCTAssertGreaterThan(nextField / Float(normal.count), 0.01)
    }
}
