import AVFoundation
import Metal
import XCTest
import CrtAppBridge
@testable import CrtCore

final class HowlaroundMovieTests: XCTestCase {
    private var context: MetalContext!
    private var scene: MTLTexture!
    private var json: String!
    private let size = (width: 318, height: 178) // padded camera rows
    private let down = DownscaleSpec(width: 160, height: 90, method: .area)
    private let camera = HowlaroundSettings(values: ["delay": 3, "zoom": 0.62, "auto_exposure": 0.4,
                                                       "roll": 3, "key": 0.3, "focus": 0, "loop": 1])

    override func setUpWithError() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
        let lib = root.appendingPathComponent("Vendor/ntscrs-capi/ntscrs_capi.dylib")
        guard FileManager.default.fileExists(atPath: lib.path) else { throw XCTSkip("Build ntsc-rs first") }
        if !NTSCFilter.isLibraryLoaded() { try NTSCFilter.loadLibrary(lib.path) }
        json = try XCTUnwrap(NtscStage()?.settingsJSON())
        context = try MetalContext()
        let pattern = try loadTexture(url: root.appendingPathComponent("TestAssets/testpattern.png"),
                                      device: context.device)
        let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
        scene = try XCTUnwrap(Pipeline(context: context).makeChainInputCopy(source: pattern,
                                downscale: .init(width: size.width, height: size.height, method: .area),
                                commandBuffer: cb))
        cb.commit()
        cb.waitUntilCompleted()
        XCTAssertEqual(cb.status, .completed)
    }

    /// Compare the new writable camera against the old private camera +
    /// synchronized NTSC readback over many trips, before any compression.
    func testSharedCameraMatchesPrivateWithExposureAndDelay() throws {
        func simulate(shared: Bool) throws -> [Data] {
            let pipeline = Pipeline(context: context)
            let loop = try HowlaroundLoop(context: context, render: .init(settings: camera, length: 2),
                                           presetPath: "", shaderEnabled: false, paramValues: [:],
                                           chainInputSize: (down.width, down.height))
            let stage = try XCTUnwrap(NtscStage())
            let staging = try XCTUnwrap(makeStagingTexture(device: context.device, width: down.width, height: down.height))
            return try (0..<18).map { i in
                let shot = try loop.cameraImage(scene: scene, time: Double(i) / 24,
                                                ntsc: shared ? stage : nil, frameIndex: i + 1)
                let input = try pipeline.prepareChainInput(source: shot, downscale: down,
                                                           ntsc: shared ? nil : stage, frameCount: i + 1)
                let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
                try loop.feedback.render(into: cb, pipeline: pipeline, input: input, downscale: nil, frameCount: i+1)
                let blit = try XCTUnwrap(cb.makeBlitCommandEncoder())
                blit.copy(from: input, to: staging)
                if staging.storageMode == .managed { blit.synchronize(resource: staging) }
                blit.endEncoding()
                cb.commit()
                cb.waitUntilCompleted()
                XCTAssertEqual(cb.status, .completed)
                loop.advance()
                var data = Data(count: down.width * down.height * 4)
                data.withUnsafeMutableBytes { raw in
                    staging.getBytes(raw.baseAddress!, bytesPerRow: down.width * 4,
                                     from: MTLRegionMake2D(0, 0, down.width, down.height), mipmapLevel: 0)
                }
                return data
            }
        }
        let expected = try simulate(shared: false)
        XCTAssertNotEqual(expected.first, expected.last)
        XCTAssertEqual(try simulate(shared: true), expected)
    }

    /// One producer per export. Read after the export has finished.
    private final class Capture: @unchecked Sendable {
        var frames: [Data] = []
        var times: [CMTime] = []
        var warmed = false

        func receive(_ pixels: CVPixelBuffer, _ time: CMTime) {
            guard CVPixelBufferLockBaseAddress(pixels, .readOnly) == kCVReturnSuccess else { return XCTFail() }
            defer { CVPixelBufferUnlockBaseAddress(pixels, .readOnly) }
            let base = CVPixelBufferGetBaseAddress(pixels)!
            var frame = Data()
            for y in 0..<CVPixelBufferGetHeight(pixels) {
                let row = base.advanced(by: y * CVPixelBufferGetBytesPerRow(pixels))
                frame.append(row.assumingMemoryBound(to: UInt8.self), count: 4 * CVPixelBufferGetWidth(pixels))
            }
            frames.append(frame)
            times.append(time)
        }
    }

    func testReplayMatchesFreshMovieBeforeCompression() async throws {
        for receiver in [nil, GlitchSettings(values: ["vcr": 1, "both_fields": 1])] {
            func movie(_ cache: HowlaroundMovieCache?, draft: Bool) async throws -> Capture {
                let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString + ".mp4")
                defer { try? FileManager.default.removeItem(at: url) }
                let output = Capture()
                var render = HowlaroundRender(settings: camera, length: 0.5)
                render.warmupProgress = { _, _ in output.warmed = true }
                var settings = Mp4Exporter.Settings(outputURL: url, outputWidth: draft ? 160 : 480,
                                                     outputHeight: draft ? 90 : 270, downscale: down,
                                                     presetPath: "", shaderEnabled: false, glitch: receiver,
                                                     digital: nil, howlaround: render)
                settings.preview = { output.receive($0, $1) }
                settings.loopCache = cache
                try await Mp4Exporter(context: context).exportStill(source: scene, totalFrames: 6, fps: 12,
                    paramValues: [:], settings: settings, ntscSettingsJSON: json, progress: { _ in })
                return output
            }
            let cache = HowlaroundMovieCache()
            let draft = try await movie(cache, draft: true)
            XCTAssertTrue(draft.warmed)
            XCTAssertTrue(cache.complete)
            let replay = try await movie(cache, draft: false)
            XCTAssertFalse(replay.warmed)
            let fresh = try await movie(nil, draft: false)
            XCTAssertTrue(fresh.warmed)
            XCTAssertEqual(fresh.frames.count, 6)
            XCTAssertEqual(replay.frames, fresh.frames)
            XCTAssertEqual(replay.times, fresh.times)
            let tiny = HowlaroundMovieCache(capacity: 1)
            let uncached = try await movie(tiny, draft: true)
            XCTAssertFalse(tiny.complete)
            XCTAssertTrue(tiny.frames.isEmpty)
            XCTAssertEqual(uncached.frames, draft.frames)
        }
    }
}
