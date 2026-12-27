import XCTest
import AVFoundation
import Metal
import CrtAppBridge
@testable import CrtCore

/// The NTSC stage runs in two places: playback runs it on its own thread
/// (PlaybackPipeline) and the main thread downscales the result; an export or
/// a paused frame goes through Pipeline.prepareChainInput. They must agree.
final class NtscChainTests: XCTestCase {
    private var context: MetalContext!
    private var pipeline: Pipeline!
    private var stage: NtscStage!

    override func setUpWithError() throws {
        let dylib = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Vendor/ntscrs-capi/ntscrs_capi.dylib")
        guard FileManager.default.fileExists(atPath: dylib.path) else {
            throw XCTSkip("ntsc-rs isn't built (scripts/build-ntscrs.sh)")
        }
        if !NTSCFilter.isLibraryLoaded() { try NTSCFilter.loadLibrary(dylib.path) }
        context = try MetalContext()
        pipeline = Pipeline(context: context)
        stage = try XCTUnwrap(NtscStage())
        var settings = try XCTUnwrap(JSONSerialization.jsonObject(
            with: Data(XCTUnwrap(stage.settingsJSON()).utf8)) as? [String: Any])
        settings["composite_noise"] = true
        settings["composite_noise_intensity"] = 0.5
        settings["scale_with_video_size"] = true
        try stage.setSettingsJSON(String(data: try JSONSerialization.data(withJSONObject: settings), encoding: .utf8)!)
    }

    private func pixels(_ out: MTLTexture) -> [UInt8] {
        let w = out.width, h = out.height
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: out.pixelFormat, width: w, height: h, mipmapped: false)
        d.storageMode = context.device.hasUnifiedMemory ? .shared : .managed
        let staging = context.device.makeTexture(descriptor: d)!
        let cb = context.queue.makeCommandBuffer()!
        let blit = cb.makeBlitCommandEncoder()!
        blit.copy(from: out, to: staging)
        if staging.storageMode == .managed { blit.synchronize(resource: staging) }
        blit.endEncoding()
        cb.commit(); cb.waitUntilCompleted()
        var px = [UInt8](repeating: 0, count: w * h * 4)
        staging.getBytes(&px, bytesPerRow: w * 4, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
        return px
    }

    private func still() throws -> MTLTexture {
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: 128, height: 96,
                                                         mipmapped: false)
        d.storageMode = context.device.hasUnifiedMemory ? .shared : .managed
        d.usage = .shaderRead
        let image = try XCTUnwrap(context.device.makeTexture(descriptor: d))
        let bytes = (0..<(128 * 96 * 4)).map { UInt8(truncatingIfNeeded: $0 * 17) }
        image.replace(region: MTLRegionMake2D(0, 0, 128, 96), mipmapLevel: 0,
                      withBytes: bytes, bytesPerRow: 128 * 4)
        return image
    }

    func testPausedStillMatchesFreshRenderAndInvalidates() throws {
        let cache = PausedStillInput(), image = try still()
        var spec: DownscaleSpec? = .init(width: 64, height: 48, method: .area)
        var seed = 1, version = 0, generation = 0
        func render() throws -> MTLTexture {
            try cache.prepare(pipeline: pipeline, source: image, downscale: spec, ntsc: stage,
                              frameCount: seed, sourceVersion: version, generation: generation)
        }
        let reference = try pipeline.prepareChainInput(source: image, downscale: spec, ntsc: stage, frameCount: seed)
        let expected = pixels(reference)
        var result = try render()
        XCTAssertEqual(pixels(result), expected)
        // A separate render can overwrite the pipeline scratch.
        _ = try pipeline.prepareChainInput(source: image, downscale: spec, ntsc: nil, frameCount: seed)
        XCTAssertTrue(try render() === result)
        XCTAssertEqual(pixels(result), expected)
        func expectMiss() throws {
            let next = try render()
            XCTAssertFalse(next === result)
            result = next
            XCTAssertTrue(try render() === result)
        }
        seed += 1
        try expectMiss()
        XCTAssertFalse(pixels(result) == expected)
        generation += 1
        try expectMiss()
        version += 1
        try expectMiss()
        spec?.method = .nearest
        try expectMiss()
        try stage.setSettingsJSON(XCTUnwrap(stage.settingsJSON()))
        try expectMiss()
        cache.clear()
        try expectMiss()
        spec = nil
        let full = try render()
        let fullBytes = pixels(full)
        _ = try pipeline.prepareChainInput(source: image, downscale: nil, ntsc: stage, frameCount: seed + 1)
        XCTAssertEqual(pixels(try render()), fullBytes)
    }

    func testPausedStillWaitsForDigitalAndTracksEffectiveSettings() throws {
        let cache = PausedStillInput(), image = try still()
        let digital = DigitalStage()
        digital.rerunsInBackground = true
        var input = DigitalFrameInput(frameIndex: 50, captureSize: (64, 48), sourceFPS: 30,
                                      settings: DigitalSettings(values: ["frame_rate": 30, "keyframe_interval": 2,
                                                                        "quality": 0.4, "sensor_noise": 0.2]))
        let spec = DownscaleSpec(width: 64, height: 48, method: .area)
        func render() throws -> MTLTexture {
            try cache.prepare(pipeline: pipeline, source: image, downscale: spec, ntsc: stage,
                              digital: (digital, input), frameCount: 1, sourceVersion: 0, generation: 0)
        }
        let ready = expectation(description: "exact codec state")
        digital.onSettled = { ready.fulfill() }
        let provisional = try render()
        XCTAssertNil(digital.settledRevision(for: input))
        wait(for: [ready], timeout: 30)
        let exact = try render()
        XCTAssertFalse(exact === provisional)
        XCTAssertTrue(try render() === exact)
        let reference = try pipeline.prepareChainInput(source: image, downscale: spec,
                                                       ntsc: stage, digital: (DigitalStage(), input), frameCount: 1)
        XCTAssertEqual(pixels(exact), pixels(reference))
        digital.rerunsInBackground = false
        let prior = try render()
        input.frameIndex += 1
        let next = try render()
        XCTAssertFalse(next === prior)
        input.settings.values["quality"] = 0.5
        XCTAssertFalse(try render() === next)
    }

    private func makeRamp(at url: URL) async throws {
        let picture: MTLTexture = {
            let w = 640, h = 360
            let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false)
            d.usage = [.shaderRead]; d.storageMode = .shared
            let t = context.device.makeTexture(descriptor: d)!
            var b = [UInt8](repeating: 255, count: w * h * 4)
            for y in 0..<h { for x in 0..<w {
                let i = (y * w + x) * 4
                b[i] = UInt8(x * 255 / w); b[i + 1] = UInt8(y * 255 / h); b[i + 2] = UInt8((x + y) % 256)
            } }
            t.replace(region: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0, withBytes: b, bytesPerRow: w * 4)
            return t
        }()
        let settings = Mp4Exporter.Settings(outputURL: url, outputWidth: 640, outputHeight: 360,
                                            downscale: nil, presetPath: "", shaderEnabled: false,
                                            glitch: nil, digital: nil, codec: .h264, averageBitrate: 8_000_000)
        try await Mp4Exporter(context: context).exportStill(source: picture, totalFrames: 6, fps: 12,
                                                            paramValues: [:], settings: settings, progress: { _ in })
    }

    /// Same frame, same settings: the same chain input, byte for byte.
    func testPlaybackFramesAreTheChainInputsAnExportGets() async throws {
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("ntsc-chain-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmp) }
        let url = tmp.appendingPathComponent("ramp.mp4")
        try await makeRamp(at: url)
        let clip = try await VideoSource(url: url, device: context.device)
        let json = try XCTUnwrap(stage.settingsJSON())
        let config = PlaybackPipeline.Config(enabled: true, baseJSON: json, perFrameJSON: nil,
                                             generation: 0, digital: nil)
        let pipe = PlaybackPipeline(source: clip, device: context.device, startFrame: 0, config: config)
        pipe.start()
        defer { pipe.stop() }
        var out: PlaybackPipeline.Output?
        for _ in 0..<400 {
            if let o = pipe.takeOldest(generation: 0), o.frameIndex == 2 { out = o; break }
            try await Task.sleep(for: .milliseconds(10))
        }
        let frame = try XCTUnwrap(out, "frame 2 from playback")
        for spec in [DownscaleSpec(width: 320, height: 180, method: .area),
                     DownscaleSpec(width: 256, height: 144, method: .nearest)] {
            let cb = context.queue.makeCommandBuffer()!
            let played = try XCTUnwrap(pipeline.makeChainInputCopy(source: try XCTUnwrap(frame.processed),
                                                                   downscale: spec, commandBuffer: cb))
            cb.commit()
            await cb.completed()
            let exported = try pipeline.prepareChainInput(source: frame.clean, downscale: spec, ntsc: stage,
                                                          frameCount: frame.frameIndex + 1)
            XCTAssertTrue(pixels(played) == pixels(exported), "\(spec.width)×\(spec.height): playback = export")
        }
    }

    /// Compare at the writer boundary, before lossy compression. Use the
    /// synchronous preview as a reference, with a separate receiver clock.
    func testMovieBuffersMatchPreviewAndKeepPresentationTimes() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let url = dir.appendingPathComponent("ramp.mp4")
        try await makeRamp(at: url)
        let clip = try await VideoSource(url: url, device: context.device)
        let spec = DownscaleSpec(width: 320, height: 180, method: .area)
        func tape(_ i: Int) -> GlitchSettings {
            GlitchSettings(values: [GlitchParam.vcrID: 1, "tape_speed": 2, "tape_generation": Double(i % 4),
                                    "both_fields": Double(i % 2), "tape_dropouts": 0.6,
                                    "deck_sharpness": Double(i % 3 - 1) * 0.7])
        }
        let preview = try GlitchRenderer(context: context)
        let reader = try clip.makeSequentialReader()
        var expected: [(CMTime, [UInt8])] = []
        while let frame = reader.nextFrame() {
            let i = expected.count
            let raster = try pipeline.prepareChainInput(source: frame.texture, downscale: spec,
                                                        ntsc: stage, frameCount: i + 1)
            let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
            let shown = try preview.encode(into: cb, chainInput: raster, time: Double(i) / 12, settings: tape(i))
            cb.commit()
            await cb.completed()
            XCTAssertEqual(cb.status, .completed)
            expected.append((frame.presentationTime, pixels(shown)))
        }
        XCTAssertEqual(expected.count, 6)
        let writer = try AVAssetWriter(outputURL: dir.appendingPathComponent("movie.mp4"), fileType: .mp4)
        let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
            AVVideoCodecKey: AVVideoCodecType.h264, AVVideoWidthKey: spec.width, AVVideoHeightKey: spec.height
        ])
        let adaptor = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: input, sourcePixelBufferAttributes: [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
            kCVPixelBufferMetalCompatibilityKey as String: true,
            kCVPixelBufferWidthKey as String: spec.width, kCVPixelBufferHeightKey as String: spec.height
        ])
        writer.add(input)
        guard writer.startWriting() else { return XCTFail("Movie writer failed to start") }
        writer.startSession(atSourceTime: .zero)
        var received = 0
        let movie = try MovieFrames(pipeline: pipeline, writer: writer, adaptor: adaptor, append: { pb, time in
            guard received < expected.count, CVPixelBufferLockBaseAddress(pb, .readOnly) == kCVReturnSuccess else { return false }
            let (pts, reference) = expected[received]
            XCTAssertEqual(time, pts)
            let base = CVPixelBufferGetBaseAddress(pb)!.assumingMemoryBound(to: UInt8.self)
            let row = spec.width * 4
            for y in 0..<spec.height {
                let line = UnsafeBufferPointer(start: base + y * CVPixelBufferGetBytesPerRow(pb), count: row)
                if !line.elementsEqual(reference[(y * row)..<((y + 1) * row)]) {
                    XCTFail("Movie frame \(received) differs from preview on row \(y)")
                    break
                }
            }
            CVPixelBufferUnlockBaseAddress(pb, .readOnly)
            received += 1
            return adaptor.append(pb, withPresentationTime: time)
        }, progress: { _ in })
        let export = try GlitchRenderer(context: context)
        let bypass = ShaderBypass(context: context)
        let frames = try clip.makeSequentialReader()
        for i in 0..<6 {
            let frame = try XCTUnwrap(frames.nextFrame())
            try movie.render(scene: frame.texture, frame: frame, ntsc: stage, digital: nil, seed: i + 1,
                             downscale: spec, chain: nil, shader: nil, bypass: bypass, supersample: nil,
                             glitch: GlitchFrame(renderer: export, time: Double(i) / 12, settings: tape(i)),
                             howl: nil, frameCount: i + 1, time: frame.presentationTime, fraction: Double(i + 1) / 6)
        }
        try movie.drain()
        XCTAssertEqual(received, 6)
        input.markAsFinished()
        await writer.finishWriting()
        XCTAssertEqual(writer.status, .completed)
    }
}
