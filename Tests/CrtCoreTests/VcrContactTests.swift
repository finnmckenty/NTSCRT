import Metal
import XCTest
@testable import CrtCore

final class VcrContactTests: XCTestCase {
    /// On a single FM tone the strips must add in amplitude. A strip
    /// with no coating contributes nothing, regardless of its distance.
    func testPartialContact() throws {
        let context = try MetalContext()
        let device = context.device
        let reach = VcrChannel.reach
        let source = VcrStage.metalSource + """

        kernel void measureContact(device const float* tone [[buffer(0)]],
                                   device const float* bank [[buffer(1)]],
                                   device float* result [[buffer(2)]],
                                   uint i [[thread_position_in_grid]]) {
            float4 d(0.015, 0.015, 0.615, 0.615);
            float4 coating(1.0);
            if (i == 0) d = float4(d.x);
            if (i == 1) d = float4(d.w);
            if (i == 2) d = float4(0.315);
            if (i == 4) coating.zw = float2(0.0);
            if (i == 5) coating.xy = float2(0.0);
            if (i == 6) coating = float4(0.0);
            result[i] = headPickup(tone, \(reach), \(2 * reach), bank, d, coating,
                                   \(VcrChannel.maxSpacing), \(VcrChannel.levels));
        }
        """
        let library = try device.makeLibrary(source: source, options: nil)
        let fn = try XCTUnwrap(library.makeFunction(name: "measureContact"))
        let pipeline = try device.makeComputePipelineState(function: fn)
        let tone = (-reach...reach).map { Float(cos(2 * Double.pi * 4 * Double($0) / VcrChannel.sampleRate)) }
        let bank = VcrChannel.bank(gap: 0.3)
        let filter = try XCTUnwrap(device.makeBuffer(bytes: bank, length: bank.count * 4, options: .storageModeShared))
        let result = try XCTUnwrap(device.makeBuffer(length: 7 * 4, options: .storageModeShared))
        let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
        let enc = try XCTUnwrap(cb.makeComputeCommandEncoder())
        enc.setComputePipelineState(pipeline)
        enc.setBytes(tone, length: tone.count * 4, index: 0)
        enc.setBuffer(filter, offset: 0, index: 1)
        enc.setBuffer(result, offset: 0, index: 2)
        let size = MTLSize(width: 7, height: 1, depth: 1)
        enc.dispatchThreads(size, threadsPerThreadgroup: size)
        enc.endEncoding()
        cb.commit()
        cb.waitUntilCompleted()
        XCTAssertNil(cb.error)
        let r = result.contents().bindMemory(to: Float.self, capacity: 7)
        XCTAssertEqual(r[3], 0.5 * (r[0] + r[1]), accuracy: 1e-5)
        XCTAssertGreaterThan(r[3], 1.5 * r[2], "partial contact preserves more FM than the mean spacing")
        XCTAssertEqual(r[4], r[0], accuracy: 1e-5)
        XCTAssertEqual(r[5], r[1], accuracy: 1e-5)
        XCTAssertTrue(r[6].isFinite, "a complete loss of coating cannot divide by zero")
    }
}
