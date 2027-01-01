import XCTest
import Metal
import AVFoundation
import CrtAppBridge
@testable import CrtCore

/// One frame index means one picture on every path: counting decoded frames
/// from the start (playback, exports), scrubbing to the index, and starting
/// a reader there. The clips carry their frame number in the picture (twelve
/// black or white columns, one per bit), so each path's frame can be read
/// back. At 29.97 and 23.976 fps the paths that ask the decoder for a time
/// used to ask for index / round(fps): the frame before from index 1, two
/// before from index 1001.
final class VideoFrameTimeTests: XCTestCase {

    private var context: MetalContext!
    private var tmp: URL!

    override func setUpWithError() throws {
        context = try MetalContext()
        tmp = FileManager.default.temporaryDirectory.appendingPathComponent("frametime-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: tmp)
    }

    // MARK: the clip

    private static let width = 288, height = 160, bits = 12

    /// `frames` frames, each `frameDuration` long, numbered in the picture.
    /// The file keeps time in `frameDuration`'s units unless `timescale`
    /// says otherwise (600: frame times rounded to 1/600 s).
    private func makeClip(_ name: String, frames: Int, frameDuration: CMTime,
                          timescale: CMTimeScale? = nil) async throws -> VideoSource {
        let url = tmp.appendingPathComponent(name)
        let writer = try AVAssetWriter(outputURL: url, fileType: .mp4)
        let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
            AVVideoCodecKey: AVVideoCodecType.h264,
            AVVideoWidthKey: Self.width, AVVideoHeightKey: Self.height,
            AVVideoCompressionPropertiesKey: [AVVideoAverageBitRateKey: 400_000,
                                              AVVideoMaxKeyFrameIntervalKey: 60],
        ])
        let adaptor = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: input, sourcePixelBufferAttributes: [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
            kCVPixelBufferWidthKey as String: Self.width, kCVPixelBufferHeightKey as String: Self.height,
        ])
        input.mediaTimeScale = timescale ?? frameDuration.timescale
        writer.add(input)
        XCTAssertTrue(writer.startWriting(), "\(String(describing: writer.error))")
        writer.startSession(atSourceTime: .zero)
        let column = Self.width / Self.bits
        for i in 0..<frames {
            while !input.isReadyForMoreMediaData { try await Task.sleep(for: .milliseconds(1)) }
            var made: CVPixelBuffer?
            CVPixelBufferPoolCreatePixelBuffer(nil, try XCTUnwrap(adaptor.pixelBufferPool), &made)
            let pb = try XCTUnwrap(made)
            CVPixelBufferLockBaseAddress(pb, [])
            let base = try XCTUnwrap(CVPixelBufferGetBaseAddress(pb)).assumingMemoryBound(to: UInt8.self)
            let rowBytes = CVPixelBufferGetBytesPerRow(pb)
            for x in 0..<Self.width {
                let v: UInt8 = (i >> (x / column)) & 1 == 1 ? 235 : 16
                for c in 0..<3 { base[x * 4 + c] = v }
                base[x * 4 + 3] = 255
            }
            for y in 1..<Self.height { memcpy(base + y * rowBytes, base, Self.width * 4) }
            CVPixelBufferUnlockBaseAddress(pb, [])
            XCTAssertTrue(adaptor.append(pb, withPresentationTime: CMTimeMultiply(frameDuration, multiplier: Int32(i))))
        }
        input.markAsFinished()
        writer.endSession(atSourceTime: CMTimeMultiply(frameDuration, multiplier: Int32(frames)))
        await writer.finishWriting()
        XCTAssertEqual(writer.status, .completed, "\(String(describing: writer.error))")
        return try await VideoSource(url: url, device: context.device)
    }

    func testVcrFieldAndEditRememberTheRightPicturesAcrossSeeks() async throws {
        let source = try await makeClip("fields.mp4", frames: 20, frameDuration: CMTime(value: 1001, timescale: 60000))
        let pictures = VcrPictures()
        for i in [0, 1, 2, 11, 11, 7, 14] {
            let clip = VcrClipFrame(source: source, index: i, crop: nil, downscale: nil, digital: nil) { _ in nil }
            let tex = try await source.frame(atIndex: i)
            let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
            let result = try pictures.inputs(clip, current: tex, time: Double(i) / 59.94, both: true,
                                             start: i >= 5 ? 5 / 59.94 : nil, context: context, cb: cb)
            func staging(_ frame: MTLTexture?) throws -> MTLTexture? {
                guard let frame else { return nil }
                let dst = try XCTUnwrap(makeStagingTexture(device: context.device, width: Self.width, height: Self.height))
                let blit = try XCTUnwrap(cb.makeBlitCommandEncoder())
                blit.copy(from: frame, to: dst)
                blit.endEncoding()
                return dst
            }
            let last = try staging(result.field), cut = try staging(result.old)
            cb.commit()
            await cb.completed()
            XCTAssertEqual(last.map { number($0) }, i == 0 ? nil : i - 1)
            XCTAssertEqual(cut.map { number($0) }, i < 5 ? nil : 4)
        }
    }

    // MARK: reading a frame's number

    private func number(bgra px: UnsafePointer<UInt8>, rowBytes: Int) -> Int {
        let column = Self.width / Self.bits
        var n = 0
        for b in 0..<Self.bits where px[(Self.height / 2) * rowBytes + (b * column + column / 2) * 4 + 1] > 128 {
            n |= 1 << b
        }
        return n
    }

    private func number(_ texture: MTLTexture) -> Int {
        XCTAssertEqual(texture.width, Self.width)
        var bytes = [UInt8](repeating: 0, count: texture.width * texture.height * 4)
        bytes.withUnsafeMutableBytes {
            texture.getBytes($0.baseAddress!, bytesPerRow: texture.width * 4,
                             from: MTLRegionMake2D(0, 0, texture.width, texture.height), mipmapLevel: 0)
        }
        return number(bgra: bytes, rowBytes: texture.width * 4)
    }

    private func number(_ image: CGImage) throws -> Int {
        var bytes = [UInt8](repeating: 0, count: image.width * image.height * 4)
        let ctx = try XCTUnwrap(CGContext(
            data: &bytes, width: image.width, height: image.height, bitsPerComponent: 8,
            bytesPerRow: image.width * 4, space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue))
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
        return number(bgra: bytes, rowBytes: image.width * 4)
    }

    // MARK: every path, the same frame

    private func checkEveryPath(_ clip: VideoSource, frames: Int, frameDuration: CMTime,
                                indices: [Int], timeAccuracy: Double = 1e-6, _ label: String) async throws {
        XCTAssertEqual(clip.totalFrames, frames, label)
        XCTAssertEqual(clip.frameSeconds, frameDuration.seconds, accuracy: timeAccuracy / Double(frames), label)

        // Counting from the start, as playback and the exporters do.
        let reader = try clip.makeSequentialReader()
        var count = 0, times: [Double] = []
        while let frame = reader.nextFrame() {
            if number(frame.texture) != count { XCTFail("\(label): decoded frame \(count) shows \(number(frame.texture))") }
            times.append(frame.presentationTime.seconds)
            count += 1
        }
        XCTAssertEqual(count, frames, label)

        for i in indices {
            // The index's time is the time the decoder gives that frame.
            XCTAssertEqual(clip.seconds(ofFrame: i), times[i], accuracy: timeAccuracy, "\(label): frame \(i)'s time")
            XCTAssertEqual(clip.time(ofFrame: i).seconds, times[i], accuracy: timeAccuracy, "\(label): frame \(i)'s time")
            // Scrubbing.
            let scrubbed = try await clip.frame(atIndex: i)
            XCTAssertEqual(number(scrubbed), i, "\(label): scrubbed to \(i)")
            let whole = try await clip.cgImage(atIndex: i)
            XCTAssertEqual(try number(whole), i, "\(label): the whole frame at \(i)")
            // A reader starting there, and the frame after it.
            let from = try clip.makeSequentialReader(startingAtFrame: i)
            let first = try XCTUnwrap(from.nextFrame(), "\(label): a reader from \(i)")
            XCTAssertEqual(number(first.texture), i, "\(label): a reader from \(i)")
            XCTAssertEqual(first.presentationTime.seconds, times[i], accuracy: timeAccuracy, "\(label): a reader from \(i)")
            if i + 1 < frames {
                // An uncropped texture borrows the decoder's surface. Keep
                // its frame alive through the CPU read, just as export does.
                let next = try XCTUnwrap(from.nextFrame())
                let observed = withExtendedLifetime(next) { number(next.texture) }
                XCTAssertEqual(observed, i + 1, "\(label): after \(i)")
            }
        }
    }

    func testAt2997FpsEveryPathShowsTheSameFrame() async throws {
        let d = CMTime(value: 1001, timescale: 30000)
        let clip = try await makeClip("2997.mp4", frames: 1300, frameDuration: d)
        XCTAssertEqual(clip.frameRate, 29.97, accuracy: 0.001)
        // 1 and 1001 are where index / 30 falls one and two frames short;
        // 1299 is the last frame, past the end by that rule's reckoning.
        try await checkEveryPath(clip, frames: 1300, frameDuration: d,
                                 indices: [0, 1, 2, 29, 30, 500, 1000, 1001, 1002, 1298, 1299], "29.97")
    }

    func testAt23976FpsEveryPathShowsTheSameFrame() async throws {
        let d = CMTime(value: 1001, timescale: 24000)
        let clip = try await makeClip("23976.mp4", frames: 1100, frameDuration: d)
        try await checkEveryPath(clip, frames: 1100, frameDuration: d,
                                 indices: [0, 1, 23, 24, 999, 1000, 1001, 1099], "23.976")
    }

    /// A file that keeps time in 1/600 s can't hold 1001/30000: its frames
    /// sit up to 0.8 ms off the grid, and its shortest frame (1/30 s) isn't
    /// the spacing. Still the same frame on every path.
    func testAt2997FpsInAFileWithCoarseTimeEveryPathShowsTheSameFrame() async throws {
        let d = CMTime(value: 1001, timescale: 30000)
        let clip = try await makeClip("2997-600.mp4", frames: 1300, frameDuration: d, timescale: 600)
        try await checkEveryPath(clip, frames: 1300, frameDuration: d,
                                 indices: [0, 1, 2, 500, 1000, 1001, 1002, 1299], timeAccuracy: 1e-3, "29.97 in 1/600 s")
    }

    func testWholeFrameRatesAreUnchanged() async throws {
        let d = CMTime(value: 1, timescale: 25)
        let clip = try await makeClip("25.mp4", frames: 80, frameDuration: d)
        try await checkEveryPath(clip, frames: 80, frameDuration: d, indices: [0, 1, 24, 25, 26, 79], "25")
    }

    /// Playback started mid-clip (the reader's start time, then counting):
    /// the frame it calls N is frame N, at frame N's time.
    func testPlaybackStartedMidClipNumbersItsFramesAsScrubbingDoes() async throws {
        let d = CMTime(value: 1001, timescale: 30000)
        let clip = try await makeClip("play.mp4", frames: 1100, frameDuration: d)
        let config = PlaybackPipeline.Config(enabled: false, baseJSON: nil, perFrameJSON: nil, generation: 0, digital: nil)
        let pipe = PlaybackPipeline(source: clip, device: context.device, startFrame: 1050, config: config)
        pipe.start()
        defer { pipe.stop() }
        for expected in 1050..<1056 {
            var out: PlaybackPipeline.Output?
            for _ in 0..<300 where out == nil {
                out = pipe.takeOldest(generation: 0)
                if out == nil { try await Task.sleep(for: .milliseconds(10)) }
            }
            let frame = try XCTUnwrap(out)
            XCTAssertEqual(frame.frameIndex, expected)
            XCTAssertEqual(number(frame.clean), expected, "playback's frame \(expected)")
            XCTAssertEqual(frame.mediaTime, clip.seconds(ofFrame: expected), accuracy: 1e-6)
        }
    }

    private func next(_ pipe: PlaybackPipeline, generation: Int = 0) async throws -> PlaybackPipeline.Output {
        for _ in 0..<500 {
            if let out = pipe.takeOldest(generation: generation) { return out }
            try await Task.sleep(for: .milliseconds(5))
        }
        return try XCTUnwrap(pipe.takeOldest(generation: generation), "Timed out waiting for video decode")
    }

    func testOnlyACompleteCacheBypassesDigitalAndAnEditResumesProcessing() async throws {
        let clip = try await makeClip("cached.mp4", frames: 6, frameDuration: CMTime(value: 1, timescale: 24))
        let cache = ChainInputCache(), stamp = ChainInputCache.Stamp(generation: 0, downscale: nil)
        let called = ManagedAtomic(false)
        let settings = DigitalSettings(values: [:])
        let digital = PlaybackPipeline.Digital(settings: settings, history: DigitalHistory(id: 1) { _ in
            called.store(true)
            return settings
        }, downscale: nil, sourceFPS: 24)
        let config = PlaybackPipeline.Config(enabled: false, baseJSON: nil, perFrameJSON: nil,
                                             generation: 0, digital: digital)
        config.setCacheProbe { cache.isCached(frame: $0, generation: $1) }
        let reader = try clip.makeSequentialReader()
        for i in 0..<clip.totalFrames {
            let frame = try XCTUnwrap(reader.nextFrame())
            cache.insert(frame: i, texture: frame.texture, stamp: stamp)
            if i == clip.totalFrames - 2 {
                config.setCompleteCache(cache, stamp: stamp, frames: clip.totalFrames)
                XCTAssertNil(config.snapshot().completeFrames)
            }
        }
        config.setCompleteCache(cache, stamp: stamp, frames: clip.totalFrames)
        let pipe = PlaybackPipeline(source: clip, device: context.device, startFrame: 3, config: config)
        pipe.start()
        defer { pipe.stop() }
        for i in 3..<11 {
            let out = try await next(pipe)
            XCTAssertNil(out.processed)
            XCTAssertEqual(number(out.clean), i % clip.totalFrames)
            XCTAssertEqual(out.mediaTime, clip.seconds(ofFrame: i % clip.totalFrames), accuracy: 1e-6)
        }
        XCTAssertFalse(called.load())
        cache.invalidateAll()
        config.update(enabled: false, baseJSON: nil, perFrameJSON: nil, generation: 1, digital: digital)
        XCTAssertNil(config.snapshot().completeFrames)
        let resumed = try await next(pipe, generation: 1)
        XCTAssertNotNil(resumed.processed)
        XCTAssertTrue(called.load())
    }

    /// Capture the exact bytes before compression, excluding row padding.
    private final class MovieCapture: @unchecked Sendable {
        var pixels = Data()
        var times: [CMTime] = []
        func receive(_ buffer: CVPixelBuffer, _ time: CMTime) {
            guard CVPixelBufferLockBaseAddress(buffer, .readOnly) == kCVReturnSuccess else { return XCTFail() }
            defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
            let base = CVPixelBufferGetBaseAddress(buffer)!.assumingMemoryBound(to: UInt8.self)
            for y in 0..<CVPixelBufferGetHeight(buffer) {
                pixels.append(base + y * CVPixelBufferGetBytesPerRow(buffer), count: CVPixelBufferGetWidth(buffer) * 4)
            }
            times.append(time)
        }
    }

    func testWarmMovieMatchesFreshThroughSeekWrapAndPartialCache() async throws {
        let lib = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Vendor/ntscrs-capi/ntscrs_capi.dylib")
        guard FileManager.default.fileExists(atPath: lib.path) else { throw XCTSkip("Build ntsc-rs first") }
        if !NTSCFilter.isLibraryLoaded() { try NTSCFilter.loadLibrary(lib.path) }
        let json = try XCTUnwrap(NtscStage()?.settingsJSON())
        let clip = try await makeClip("warm.mp4", frames: 6, frameDuration: CMTime(value: 1001, timescale: 30000))
        let crop = SourceCrop(ratio: .square)
        let scale = DownscaleSpec(width: 96, height: 96, method: .area)
        let stamp = ChainInputCache.Stamp(generation: 0, downscale: scale)
        let cache = ChainInputCache()
        let config = PlaybackPipeline.Config(enabled: true, baseJSON: json, perFrameJSON: nil,
                                             generation: 0, digital: nil)
        let pipe = PlaybackPipeline(source: clip, device: context.device, startFrame: 4, config: config, crop: crop)
        pipe.start()
        defer { pipe.stop() }
        let pipeline = Pipeline(context: context)
        // A seek can report an artificial PTS. After the wrap we have
        // genuine sequential frames again. Leave one gap in the snapshot.
        for i in 4..<12 {
            let out = try await next(pipe)
            XCTAssertEqual(out.frameIndex, i % 6)
            XCTAssertEqual(out.movie != nil, i >= 6)
            if i < 6 || i == 8 { continue }
            let cb = try XCTUnwrap(context.queue.makeCommandBuffer())
            let copy = try XCTUnwrap(pipeline.makeChainInputCopy(source: XCTUnwrap(out.processed),
                                                                  downscale: scale, commandBuffer: cb))
            XCTAssertTrue(cache.insert(output: out, texture: copy, stamp: stamp, commandBuffer: cb))
            if i == 6 { XCTAssertNil(cache.snapshot(stamp: stamp)) }
            cb.commit()
            await cb.completed()
            XCTAssertEqual(cb.status, .completed)
        }
        pipe.stop()
        let snapshot = try XCTUnwrap(cache.snapshot(stamp: stamp))
        cache.invalidateAll()
        let reader = try clip.makeSequentialReader(crop: crop)
        let first = try XCTUnwrap(reader.nextFrame())
        let second = try XCTUnwrap(reader.nextFrame())
        func lookup(_ frame: VideoSource.SequentialReader.Frame, _ index: Int,
                    _ settings: String, _ region: SourceCrop?, _ downscale: DownscaleSpec?) -> MTLTexture? {
            snapshot.lookup(source: clip, crop: region, downscale: downscale, json: settings,
                            frame: frame, index: index)
        }
        XCTAssertNotNil(lookup(first, 0, json, crop, scale))
        // Even an identical timestamp, source URL and raster size must
        // miss if the input changed by one byte.
        let firstByte = try XCTUnwrap(first.cropped?.buffer.contents()).assumingMemoryBound(to: UInt8.self)
        firstByte.pointee ^= 1
        XCTAssertNil(lookup(first, 0, json, crop, scale))
        firstByte.pointee ^= 1
        XCTAssertNotNil(lookup(first, 0, json, crop, scale))
        XCTAssertNil(lookup(second, 0, json, crop, scale))
        XCTAssertNil(lookup(first, 0, "{}", crop, scale))
        XCTAssertNil(lookup(first, 0, json, nil, scale))
        XCTAssertNil(lookup(first, 0, json, crop, nil))
        func movie(_ cached: ChainInputCache.Snapshot?) async throws -> MovieCapture {
            let capture = MovieCapture()
            var settings = Mp4Exporter.Settings(outputURL: tmp.appendingPathComponent(UUID().uuidString + ".mp4"),
                outputWidth: 192, outputHeight: 192, downscale: scale, presetPath: "", shaderEnabled: false,
                glitch: GlitchSettings(values: ["vcr": 1, "both_fields": 1]), digital: nil, loopCount: 2, crop: crop)
            settings.preview = { capture.receive($0, $1) }
            settings.playbackCache = cached
            try await Mp4Exporter(context: context).export(source: clip, paramValues: [:], settings: settings,
                                                            ntscSettingsJSON: json, progress: { _ in })
            return capture
        }
        let fresh = try await movie(nil)
        let warm = try await movie(snapshot)
        XCTAssertEqual(fresh.times.count, 12)
        XCTAssertEqual(warm.times, fresh.times)
        XCTAssertEqual(warm.pixels, fresh.pixels)
        try FileManager.default.moveItem(at: clip.url, to: tmp.appendingPathComponent("renamed.mp4"))
        XCTAssertNil(lookup(first, 0, json, crop, scale))
    }

    // MARK: which frame length

    func testTheTracksFrameLengthIsUsedOnlyWhenItFitsTheClip() {
        func length(_ value: CMTimeValue, _ scale: CMTimeScale, rate: Double, seconds: Double,
                    span: (steps: Int, seconds: Double)?) -> (seconds: Double, exact: CMTime?) {
            VideoSource.frameLength(minFrameDuration: CMTime(value: value, timescale: scale),
                                    nominalRate: rate, durationSeconds: seconds, sampleSpan: span)
        }
        let ntsc = CMTime(value: 1001, timescale: 30000)
        // Constant rate: the track's own fraction (an hour of 29.97).
        XCTAssertEqual(length(1001, 30000, rate: 29.97003, seconds: 3600.0,
                              span: (107891, 107891 * 1001.0 / 30000)).exact, ntsc)
        // A long last frame lowers a short clip's average rate; the frames
        // before it are where the track says.
        XCTAssertEqual(length(1, 30, rate: 100 / (101.0 / 30), seconds: 101.0 / 30, span: (99, 99.0 / 30)).exact,
                       CMTime(value: 1, timescale: 30))
        // 29.97 kept in 1/600 s: the shortest frame is 1/30 s, the spacing
        // isn't. Whatever the length of the clip, the middle of frame i by
        // the chosen length is inside frame i.
        for frames in [100, 200, 300, 500, 1000, 2098] {
            let times = (0..<frames).map { (Double($0) * 1001 / 30000 * 600).rounded() / 600 }
            let l = length(20, 600, rate: 29.97, seconds: times[frames - 1] + 1.0 / 30, span: (frames - 1, times[frames - 1]))
            for i in 0..<(frames - 1) {
                let middle = (Double(i) + 0.5) * l.seconds
                if middle < times[i] || middle >= times[i + 1] { XCTFail("\(frames) frames: frame \(i)'s middle is outside it") }
            }
            if frames > 300 { XCTAssertNil(l.exact, "\(frames) frames") }
        }
        // Frames of varying length (a phone, a screen recording): the
        // average spacing, not the shortest frame.
        let varying = length(1, 60, rate: 29.83, seconds: 60, span: (1789, 59.97))
        XCTAssertNil(varying.exact)
        XCTAssertEqual(varying.seconds, 59.97 / 1789, accuracy: 1e-12)
        // No sample table: the track's fraction only when it fits the
        // clip's length; else the nominal rate.
        XCTAssertEqual(length(1001, 30000, rate: 29.97003, seconds: 660.66, span: nil).exact, ntsc)
        XCTAssertNil(length(20, 600, rate: 29.97, seconds: 70, span: nil).exact)
        XCTAssertEqual(length(20, 600, rate: 29.97, seconds: 70, span: nil).seconds, 1 / 29.97, accuracy: 1e-12)
        XCTAssertNil(length(1, 60, rate: 29.83, seconds: 60, span: nil).exact)
        // No usable track value either.
        let none = VideoSource.frameLength(minFrameDuration: .invalid, nominalRate: 25, durationSeconds: 10, sampleSpan: nil)
        XCTAssertNil(none.exact)
        XCTAssertEqual(none.seconds, 0.04, accuracy: 1e-12)
    }

    /// 29.97 in 1/600 s again, but short: a clip this length is within a
    /// frame of 30 fps by its length alone.
    func testAShortClipWithCoarseTimeShowsTheSameFrameOnEveryPath() async throws {
        let d = CMTime(value: 1001, timescale: 30000)
        let clip = try await makeClip("short-600.mp4", frames: 700, frameDuration: d, timescale: 600)
        try await checkEveryPath(clip, frames: 700, frameDuration: d,
                                 indices: [0, 1, 350, 520, 600, 698, 699], timeAccuracy: 1e-3, "29.97 in 1/600 s, short")
    }
}
