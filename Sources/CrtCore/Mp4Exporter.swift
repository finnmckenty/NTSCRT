import Foundation
import AVFoundation
import Metal
import CoreVideo
import CrtAppBridge

/// Encodes a source video through the CRT pipeline into an .mp4 (H.264/HEVC)
/// or .mov (ProRes). Audio (if any) is re-encoded to AAC.
public final class Mp4Exporter {

    /// Output codec. Scanline/mask detail is high-frequency content that
    /// low-bitrate H.264 smears — HEVC keeps it at the same bitrate, and
    /// ProRes preserves it outright (the right choice for edit workflows).
    public enum Codec: String, CaseIterable, Sendable {
        case h264 = "H.264"
        case hevc = "HEVC"
        case prores422 = "ProRes 422"
        case prores422HQ = "ProRes 422 HQ"

        public var isProRes: Bool { self == .prores422 || self == .prores422HQ }
        /// ProRes must live in a QuickTime container.
        public var fileExtension: String { isProRes ? "mov" : "mp4" }

        var avCodec: AVVideoCodecType {
            switch self {
            case .h264: return .h264
            case .hevc: return .hevc
            case .prores422: return .proRes422
            case .prores422HQ: return .proRes422HQ
            }
        }
        var avFileType: AVFileType { isProRes ? .mov : .mp4 }
    }

    public struct Settings {
        public var outputURL: URL
        public var outputWidth: Int
        public var outputHeight: Int
        public var downscale: DownscaleSpec?
        public var presetPath: String           // .slangp file
        /// The CRT toggle. false renders the chain input scaled up with hard
        /// pixels instead of running the shader (see ShaderBypass). No
        /// default on purpose: every caller has to decide, because every
        /// export route once ignored the toggle.
        public var shaderEnabled: Bool
        /// The glitch stage (simulated TV receiver), nil when it's off.
        /// Required for the same reason as `shaderEnabled`.
        public var glitch: GlitchSettings?
        /// The Digital video stage, nil when it's off. Required, like
        /// `glitch`. (Not applied under a howlaround yet.)
        public var digital: DigitalExport?
        public var codec: Codec
        /// Target average bitrate in bits/s (H.264/HEVC only; ProRes ignores it).
        public var averageBitrate: Int?
        /// How many times the content plays through. 1 = once (normal).
        /// Written as repeated passes so the file itself is longer — for
        /// places that don't loop a video on playback.
        public var loopCount: Int
        /// Video feedback (a camera filming the TV), nil for a normal export.
        public var howlaround: HowlaroundRender?
        /// A clip's frames are cropped to this as they're decoded. (A still
        /// arrives cropped already.)
        public var crop: SourceCrop?
        /// Fast draft: the CRT renders straight at the file's size (no
        /// supersampled render to scale down) and video writes every other
        /// source frame at half the rate — several times faster on a weak
        /// or integrated GPU, with scanlines that can land a little
        /// differently than the preview's. Ignored under a howlaround (its
        /// drafts are small and short already). The Export popover's
        /// "Fast draft" checkbox.
        public var fastDraft: Bool
        public init(outputURL: URL, outputWidth: Int, outputHeight: Int,
                    downscale: DownscaleSpec?, presetPath: String,
                    shaderEnabled: Bool,
                    glitch: GlitchSettings?,
                    digital: DigitalExport?,
                    codec: Codec = .h264, averageBitrate: Int? = nil,
                    loopCount: Int = 1,
                    howlaround: HowlaroundRender? = nil,
                    crop: SourceCrop? = nil,
                    fastDraft: Bool = false) {
            self.loopCount = max(1, loopCount)
            self.howlaround = howlaround
            self.crop = crop
            self.fastDraft = fastDraft
            self.shaderEnabled = shaderEnabled
            self.glitch = glitch
            self.digital = digital
            self.outputURL = outputURL
            self.outputWidth = outputWidth
            self.outputHeight = outputHeight
            self.downscale = downscale
            self.presetPath = presetPath
            self.codec = codec
            self.averageBitrate = averageBitrate
        }
    }

    public enum Error: Swift.Error, LocalizedError {
        case writerInit(String)
        case noVideoTrack
        case encodeFailed(String)
        public var errorDescription: String? {
            switch self {
            case .writerInit(let s): return "writer init: \(s)"
            case .noVideoTrack: return "no video track"
            case .encodeFailed(let s): return "encode failed: \(s)"
            }
        }
    }

    private let context: MetalContext
    private let pipeline: Pipeline
    public init(context: MetalContext) {
        self.context = context
        self.pipeline = Pipeline(context: context)
    }

    /// The export's own shader chain — or nil with the CRT switched off, which
    /// ExportFrame reads as "bypass the shader".
    static func makeChain(settings: Settings, paramValues: [String: Float],
                          queue: MTLCommandQueue) throws -> LRShaderChain? {
        guard settings.shaderEnabled else { return nil }
        let chain = try LRShaderChain(presetPath: settings.presetPath, commandQueue: queue)
        for (n, v) in paramValues { try? chain.setParameter(n, value: v) }
        return chain
    }

    /// Copy an audio sample buffer with its timestamps shifted — needed when
    /// the same audio is written more than once for a looped export.
    static func offsetSampleBuffer(_ sb: CMSampleBuffer, by offset: CMTime) -> CMSampleBuffer? {
        var count: CMItemCount = 0
        guard CMSampleBufferGetSampleTimingInfoArray(sb, entryCount: 0, arrayToFill: nil,
                                                     entriesNeededOut: &count) == noErr else { return nil }
        var timings = [CMSampleTimingInfo](repeating: CMSampleTimingInfo(), count: count)
        guard CMSampleBufferGetSampleTimingInfoArray(sb, entryCount: count, arrayToFill: &timings,
                                                     entriesNeededOut: nil) == noErr else { return nil }
        for i in 0..<count {
            timings[i].presentationTimeStamp = CMTimeAdd(timings[i].presentationTimeStamp, offset)
            if timings[i].decodeTimeStamp.isValid {
                timings[i].decodeTimeStamp = CMTimeAdd(timings[i].decodeTimeStamp, offset)
            }
        }
        var out: CMSampleBuffer?
        guard CMSampleBufferCreateCopyWithNewTiming(allocator: kCFAllocatorDefault,
                                                    sampleBuffer: sb,
                                                    sampleTimingEntryCount: count,
                                                    sampleTimingArray: &timings,
                                                    sampleBufferOut: &out) == noErr else { return nil }
        return out
    }

    /// Run the export. Calls `progress(0...1)` as it goes. Async, throws.
    /// `ntscSettingsJSON` non-nil enables the ntsc-rs stage per frame (the
    /// exporter builds its own NtscStage so the preview's instance is never
    /// touched off the main thread).
    /// - Parameter frameParams: optional per-frame values (the keyframe
    ///   timeline). Called with (frameIndex, totalFrames) on the export
    ///   thread; must be self-contained.
    public func export(source: VideoSource,
                       paramValues: [String: Float],
                       settings: Settings,
                       ntscSettingsJSON: String? = nil,
                       frameParams: FrameParams? = nil,
                       progress: @escaping @Sendable (Double) -> Void) async throws {

        var ntscStage: NtscStage? = nil
        if let json = ntscSettingsJSON {
            guard let stage = NtscStage() else {
                throw Error.encodeFailed("ntsc-rs stage unavailable (dylib not loaded)")
            }
            try stage.setSettingsJSON(json)
            ntscStage = stage
        }

        // Fresh chain just for this export, on the same queue (nil = CRT off).
        let chain = try Self.makeChain(settings: settings, paramValues: paramValues,
                                       queue: context.queue)
        let bypass = ShaderBypass(context: context)
        let glitchRenderer = try settings.glitch.map { _ in try GlitchRenderer(context: context) }
        let digital = settings.howlaround == nil ? settings.digital : nil
        let digitalStage = digital.map { _ in DigitalStage() }
        let clipFrames = digital.map { _ in DigitalClipFrames(source: source, crop: settings.crop) }

        // Remove any existing file at the output path.
        try? FileManager.default.removeItem(at: settings.outputURL)
        let writer: AVAssetWriter
        do {
            writer = try AVAssetWriter(outputURL: settings.outputURL,
                                       fileType: settings.codec.avFileType)
        } catch {
            throw Error.writerInit("\(error)")
        }

        var videoSettings: [String: Any] = [
            AVVideoCodecKey: settings.codec.avCodec,
            AVVideoWidthKey: settings.outputWidth,
            AVVideoHeightKey: settings.outputHeight,
        ]
        if !settings.codec.isProRes {
            let bitrate = settings.averageBitrate
                ?? max(2_000_000, settings.outputWidth * settings.outputHeight * 4)
            videoSettings[AVVideoCompressionPropertiesKey] = [
                AVVideoAverageBitRateKey: bitrate,
            ]
        }
        let videoInput = AVAssetWriterInput(mediaType: .video, outputSettings: videoSettings)
        videoInput.expectsMediaDataInRealTime = false
        let pbAttrs: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
            kCVPixelBufferWidthKey as String: settings.outputWidth,
            kCVPixelBufferHeightKey as String: settings.outputHeight,
            kCVPixelBufferMetalCompatibilityKey as String: true,
        ]
        let adaptor = AVAssetWriterInputPixelBufferAdaptor(
            assetWriterInput: videoInput,
            sourcePixelBufferAttributes: pbAttrs
        )
        guard writer.canAdd(videoInput) else { throw Error.writerInit("cannot add video input") }
        writer.add(videoInput)

        // Audio: read decoded LPCM from source and re-encode to AAC into the
        // output. (True compressed-passthrough is fragile across sample rates
        // and channel layouts; an AAC re-encode is robust and ~free.)
        let audioTracks = try await source.asset.loadTracks(withMediaType: .audio)
        var audioInput: AVAssetWriterInput?
        var audioOutput: AVAssetReaderTrackOutput?
        var audioReader: AVAssetReader?
        // Each loop pass needs its own reader — an AVAssetReader can't rewind.
        let asset = source.asset
        let makeAudioReader: @Sendable () -> (reader: AVAssetReader, output: AVAssetReaderTrackOutput)? = {
            guard let track = audioTracks.first,
                  let r = try? AVAssetReader(asset: asset) else { return nil }
            let out = AVAssetReaderTrackOutput(track: track, outputSettings: [
                AVFormatIDKey: kAudioFormatLinearPCM,
                AVLinearPCMBitDepthKey: 16,
                AVLinearPCMIsFloatKey: false,
                AVLinearPCMIsBigEndianKey: false,
                AVLinearPCMIsNonInterleaved: false,
            ])
            guard r.canAdd(out) else { return nil }
            r.add(out)
            r.startReading()
            return (r, out)
        }
        // A howlaround draft stops early, so it goes without the clip's sound.
        if let audioTrack = audioTracks.first, settings.howlaround?.frameLimit == nil {
            let aReader = try AVAssetReader(asset: source.asset)
            let lpcmSettings: [String: Any] = [
                AVFormatIDKey: kAudioFormatLinearPCM,
                AVLinearPCMBitDepthKey: 16,
                AVLinearPCMIsFloatKey: false,
                AVLinearPCMIsBigEndianKey: false,
                AVLinearPCMIsNonInterleaved: false,
            ]
            let aOut = AVAssetReaderTrackOutput(track: audioTrack, outputSettings: lpcmSettings)
            if aReader.canAdd(aOut) { aReader.add(aOut) }

            let audioOutSettings: [String: Any] = [
                AVFormatIDKey: kAudioFormatMPEG4AAC,
                AVSampleRateKey: 44100,
                AVNumberOfChannelsKey: 2,
                AVEncoderBitRateKey: 128_000,
            ]
            let aIn = AVAssetWriterInput(mediaType: .audio, outputSettings: audioOutSettings)
            aIn.expectsMediaDataInRealTime = false
            if writer.canAdd(aIn) {
                writer.add(aIn)
                audioInput = aIn
                audioOutput = aOut
                audioReader = aReader
                aReader.startReading()
            }
        }

        guard writer.startWriting() else {
            throw Error.writerInit("startWriting: \(writer.error?.localizedDescription ?? "?")")
        }
        writer.startSession(atSourceTime: .zero)

        let videoReader = try source.makeSequentialReader(crop: settings.crop)
        let totalFrames = source.totalFrames
        let loops = max(1, settings.loopCount)
        let clipDuration = CMTime(seconds: source.durationSeconds, preferredTimescale: 600)
        var frameIndex = 0
        // Fast draft: every other source frame (the file keeps its length —
        // the sound is untouched), rendered straight at the file's size.
        // A howlaround keeps the preview's own pace and render.
        let draft = settings.fastDraft && settings.howlaround == nil
        let writtenPerPass = draft ? (totalFrames + 1) / 2 : totalFrames

        // Guard against scanline banding at small output sizes (ScanlineGrid).
        let chainInput = ScanlineGrid.chainInputSize(width: Int(source.pixelSize.width),
                                                    height: Int(source.pixelSize.height),
                                                    downscale: settings.downscale)
        // (Only the shader draws scanlines, so only it needs supersampling.)
        let supersample = settings.shaderEnabled && !draft
            ? SupersampledPass.make(device: context.device,
                                    chainInput: chainInput,
                                    target: (settings.outputWidth, settings.outputHeight))
            : nil
        let howl = try settings.howlaround.map {
            try HowlaroundLoop(context: context, render: $0, presetPath: settings.presetPath,
                               shaderEnabled: settings.shaderEnabled, paramValues: paramValues,
                               chainInputSize: chainInput)
        }
        let aspect = Double(source.pixelSize.width) / Double(max(1, source.pixelSize.height))

        // Render target reused across frames (private).
        guard let target = makeRenderTarget(device: context.device,
                                            width: settings.outputWidth,
                                            height: settings.outputHeight) else {
            throw Error.encodeFailed("makeRenderTarget")
        }

        // Texture cache reused across frames (allocating per-frame is ~10× slower).
        var sharedCacheOpt: CVMetalTextureCache?
        CVMetalTextureCacheCreate(nil, nil, context.device, nil, &sharedCacheOpt)
        guard let sharedCache = sharedCacheOpt else {
            throw Error.encodeFailed("CVMetalTextureCacheCreate")
        }

        // Drive video AND audio drains concurrently. AVAssetWriter back-
        // pressures when only one stream is being fed, so we cannot drain
        // them serially.
        try await withThrowingTaskGroup(of: Void.self) { group in
            // -- video task --
            group.addTask {
                try await Task.detached { () throws -> Void in
            var pass = 0
            var reader = videoReader
            var passFrame = 0
            var ranUp = false
            while true {
                if !videoInput.isReadyForMoreMediaData {
                    Thread.sleep(forTimeInterval: 0.005)
                    continue
                }
                if howl?.isCancelled == true { throw CancellationError() }
                if let limit = settings.howlaround?.frameLimit, frameIndex >= limit {
                    videoInput.markAsFinished()
                    return
                }
                guard let frame = reader.nextFrame() else {
                    // End of this pass. Loop again from the top if asked,
                    // with a fresh reader; the clip's own timestamps restart
                    // at zero, so each pass is shifted by its duration.
                    pass += 1
                    if pass < loops, let next = try? source.makeSequentialReader(crop: settings.crop) {
                        reader = next
                        passFrame = 0
                        continue
                    }
                    videoInput.markAsFinished()
                    return
                }
                if draft, passFrame & 1 == 1 {
                    // Fast draft: an odd source frame — the even frame's
                    // presentation time keeps the file's length. `passFrame`
                    // still counts source frames (the timeline, the Digital
                    // stage and the noise seed follow the clip, not the
                    // written frames).
                    passFrame += 1
                    continue
                }

                var frameGlitch = settings.glitch
                if let perFrame = frameParams?(passFrame, totalFrames) {
                    if settings.glitch != nil, let g = perFrame.glitch { frameGlitch = g }
                    if let shader = perFrame.shader {
                        if let chain { for (n, v) in shader { try? chain.setParameter(n, value: v) } }
                        howl?.setShaderParams(shader)
                    }
                    if let json = perFrame.ntscJSON, let stage = ntscStage {
                        try stage.setSettingsJSON(json)
                    }
                }
                let seconds = Double(frameIndex) / Double(max(1, source.frameRate))
                if let howl, !ranUp {
                    // Build the tunnel on the first frame before writing it.
                    ranUp = true
                    try howl.runUp(aspect: aspect, chainHeight: chainInput.height,
                                   fps: Double(source.frameRate),
                                   scene: frame.texture, pipeline: self.pipeline, ntsc: ntscStage,
                                   glitch: zip(glitchRenderer, frameGlitch).map {
                                       GlitchFrame(renderer: $0.0, time: 0, settings: $0.1)
                                   },
                                   downscale: settings.downscale)
                }
                let scene = try howl?.cameraImage(scene: frame.texture, time: seconds) ?? frame.texture
                guard let cb = self.context.queue.makeCommandBuffer() else {
                    throw Error.encodeFailed("commandBuffer")
                }
                var frameInput = scene
                var frameDownscale = settings.downscale
                if ntscStage != nil || digitalStage != nil {
                    let digitalFrame = zip(digitalStage, digital).map { stage, d in
                        (stage, d.input(frame: passFrame, width: scene.width, height: scene.height,
                                        downscale: frameDownscale, sourceFPS: Double(source.frameRate),
                                        earlier: clipFrames?.visitor))
                    }
                    frameInput = try self.pipeline.prepareChainInput(
                        source: scene, downscale: frameDownscale,
                        ntsc: ntscStage, digital: digitalFrame, frameCount: passFrame + 1)
                    frameDownscale = nil
                }
                let glitchFrame = zip(glitchRenderer, frameGlitch).map { pair in
                    GlitchFrame(renderer: pair.0, time: seconds, settings: pair.1)
                }
                try ExportFrame.encode(into: cb, pipeline: self.pipeline,
                                       chain: chain, bypass: bypass, supersample: supersample,
                                       glitch: glitchFrame,
                                       inputTexture: frameInput, outputTexture: target,
                                       downscale: frameDownscale, frameCount: frameIndex + 1,
                                       feedback: howl?.feedback)

                var pb: CVPixelBuffer?
                if let pool = adaptor.pixelBufferPool {
                    CVPixelBufferPoolCreatePixelBuffer(nil, pool, &pb)
                }
                guard let pb else {
                    throw Error.encodeFailed("pixel buffer pool")
                }

                var cvtex: CVMetalTexture?
                let rc = CVMetalTextureCacheCreateTextureFromImage(
                    nil, sharedCache, pb, nil,
                    .bgra8Unorm,
                    CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb),
                    0, &cvtex
                )
                guard rc == kCVReturnSuccess, let cvtex,
                      let pbTex = CVMetalTextureGetTexture(cvtex),
                      let blit = cb.makeBlitCommandEncoder() else {
                    throw Error.encodeFailed("cv tex / blit")
                }
                blit.copy(from: target,
                          sourceSlice: 0, sourceLevel: 0,
                          sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
                          sourceSize: MTLSize(width: settings.outputWidth,
                                              height: settings.outputHeight, depth: 1),
                          to: pbTex,
                          destinationSlice: 0, destinationLevel: 0,
                          destinationOrigin: MTLOrigin(x: 0, y: 0, z: 0))
                blit.endEncoding()
                cb.commit()
                cb.waitUntilCompleted()
                howl?.advance()

                let pts = pass == 0
                    ? frame.presentationTime
                    : CMTimeAdd(frame.presentationTime,
                                CMTimeMultiply(clipDuration, multiplier: Int32(pass)))
                if !adaptor.append(pb, withPresentationTime: pts) {
                    throw Error.encodeFailed("adaptor.append: \(writer.error?.localizedDescription ?? "?")")
                }

                // Release Metal-cached textures so the cache doesn't bloat.
                CVMetalTextureCacheFlush(sharedCache, 0)

                    frameIndex += 1
                    passFrame += 1
                    let planned = min(writtenPerPass * loops, settings.howlaround?.frameLimit ?? Int.max)
                    let p = min(1.0, Double(frameIndex) / Double(max(1, planned)))
                    progress(p)
                }
                }.value
            }

            // -- audio task (only if there's an audio track) --
            if let audioInput, let audioOutput, let firstAudioReader = audioReader {
                let makeAudio = makeAudioReader
                group.addTask {
                    try await Task.detached { () throws -> Void in
                        var output = audioOutput
                        var keepAlive: AVAssetReader? = firstAudioReader
                        var pass = 0
                        while true {
                            if !audioInput.isReadyForMoreMediaData {
                                Thread.sleep(forTimeInterval: 0.005)
                                continue
                            }
                            if let sb = output.copyNextSampleBuffer() {
                                // Later passes have to be shifted, or the
                                // writer rejects timestamps that go backwards.
                                let shifted = pass == 0
                                    ? sb
                                    : (Mp4Exporter.offsetSampleBuffer(
                                        sb, by: CMTimeMultiply(clipDuration, multiplier: Int32(pass))) ?? sb)
                                if !audioInput.append(shifted) {
                                    throw Error.encodeFailed("audio append: \(writer.error?.localizedDescription ?? "?")")
                                }
                            } else {
                                pass += 1
                                if pass < loops, let next = makeAudio() {
                                    keepAlive = next.reader
                                    output = next.output
                                    _ = keepAlive
                                    continue
                                }
                                audioInput.markAsFinished()
                                return
                            }
                        }
                    }.value
                }
            }

            try await group.waitForAll()
        }

        await writer.finishWriting()
        if writer.status == .failed {
            throw Error.encodeFailed(writer.error?.localizedDescription ?? "writer failed")
        }
        progress(1.0)
    }

    /// Render a still image into a video: `totalFrames` frames at `fps`,
    /// each run through the full pipeline with an advancing frame counter
    /// (so frame-seeded VHS noise, jitter, and interlacing animate).
    ///
    /// `frameParams`, if given, is called per frame with (frameIndex,
    /// totalFrames) and may return new shader params and/or ntsc settings
    /// JSON to apply for that frame — the keyframe-animation hook. It runs
    /// on the export thread and must be self-contained.
    public func exportStill(source: MTLTexture,
                            totalFrames: Int,
                            fps: Int,
                            paramValues: [String: Float],
                            settings: Settings,
                            ntscSettingsJSON: String? = nil,
                            frameParams: FrameParams? = nil,
                            progress: @escaping @Sendable (Double) -> Void) async throws {

        var ntscStage: NtscStage? = nil
        if let json = ntscSettingsJSON {
            guard let stage = NtscStage() else {
                throw Error.encodeFailed("ntsc-rs stage unavailable (dylib not loaded)")
            }
            try stage.setSettingsJSON(json)
            ntscStage = stage
        }

        let chain = try Self.makeChain(settings: settings, paramValues: paramValues,
                                       queue: context.queue)
        let bypass = ShaderBypass(context: context)
        let glitchRenderer = try settings.glitch.map { _ in try GlitchRenderer(context: context) }
        let digital = settings.howlaround == nil ? settings.digital : nil
        let digitalStage = digital.map { _ in DigitalStage() }
        // Small outputs would otherwise alias the shader's scanlines into
        // bands (see ScanlineGrid); nil when the size is already fine.
        let chainInput = ScanlineGrid.chainInputSize(width: source.width, height: source.height,
                                                    downscale: settings.downscale)
        let howl = try settings.howlaround.map {
            try HowlaroundLoop(context: context, render: $0, presetPath: settings.presetPath,
                               shaderEnabled: settings.shaderEnabled, paramValues: paramValues,
                               chainInputSize: chainInput)
        }

        try? FileManager.default.removeItem(at: settings.outputURL)
        let writer: AVAssetWriter
        do {
            writer = try AVAssetWriter(outputURL: settings.outputURL,
                                       fileType: settings.codec.avFileType)
        } catch {
            throw Error.writerInit("\(error)")
        }

        var videoSettings: [String: Any] = [
            AVVideoCodecKey: settings.codec.avCodec,
            AVVideoWidthKey: settings.outputWidth,
            AVVideoHeightKey: settings.outputHeight,
        ]
        if !settings.codec.isProRes {
            let bitrate = settings.averageBitrate
                ?? max(2_000_000, settings.outputWidth * settings.outputHeight * 4)
            videoSettings[AVVideoCompressionPropertiesKey] = [
                AVVideoAverageBitRateKey: bitrate,
            ]
        }
        let videoInput = AVAssetWriterInput(mediaType: .video, outputSettings: videoSettings)
        videoInput.expectsMediaDataInRealTime = false
        let pbAttrs: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
            kCVPixelBufferWidthKey as String: settings.outputWidth,
            kCVPixelBufferHeightKey as String: settings.outputHeight,
            kCVPixelBufferMetalCompatibilityKey as String: true,
        ]
        let adaptor = AVAssetWriterInputPixelBufferAdaptor(
            assetWriterInput: videoInput,
            sourcePixelBufferAttributes: pbAttrs
        )
        guard writer.canAdd(videoInput) else { throw Error.writerInit("cannot add video input") }
        writer.add(videoInput)

        guard writer.startWriting() else {
            throw Error.writerInit("startWriting: \(writer.error?.localizedDescription ?? "?")")
        }
        writer.startSession(atSourceTime: .zero)

        guard let target = makeRenderTarget(device: context.device,
                                            width: settings.outputWidth,
                                            height: settings.outputHeight) else {
            throw Error.encodeFailed("makeRenderTarget")
        }
        // Fast draft: every other frame (the file keeps its length), rendered
        // straight at the file's size. A howlaround keeps the preview's own
        // pace and render.
        let draft = settings.fastDraft && settings.howlaround == nil
        let supersample = settings.shaderEnabled && !draft
            ? SupersampledPass.make(device: context.device,
                                    chainInput: chainInput,
                                    target: (settings.outputWidth, settings.outputHeight))
            : nil

        var sharedCacheOpt: CVMetalTextureCache?
        CVMetalTextureCacheCreate(nil, nil, context.device, nil, &sharedCacheOpt)
        guard let sharedCache = sharedCacheOpt else {
            throw Error.encodeFailed("CVMetalTextureCacheCreate")
        }

        try await Task.detached { () throws -> Void in
            /// The keyframed values for one frame, applied to every copy of
            /// each stage; returns the frame's glitch settings.
            func applyFrameParams(_ frameIndex: Int) throws -> GlitchSettings? {
                var frameGlitch = settings.glitch
                if let perFrame = frameParams?(frameIndex, totalFrames) {
                    if settings.glitch != nil, let g = perFrame.glitch { frameGlitch = g }
                    if let shader = perFrame.shader {
                        if let chain { for (n, v) in shader { try? chain.setParameter(n, value: v) } }
                        howl?.setShaderParams(shader)
                    }
                    if let json = perFrame.ntscJSON, let stage = ntscStage {
                        try stage.setSettingsJSON(json)
                    }
                }
                return frameGlitch
            }
            if let howl {
                // Build the tunnel before the first written frame.
                let g = try applyFrameParams(0)
                try howl.runUp(aspect: Double(source.width) / Double(max(1, source.height)),
                               chainHeight: chainInput.height,
                               fps: Double(fps),
                               scene: source, pipeline: self.pipeline, ntsc: ntscStage,
                               glitch: zip(glitchRenderer, g).map { GlitchFrame(renderer: $0.0, time: 0, settings: $0.1) },
                               downscale: settings.downscale)
            }
            // Fast draft writes every other frame at its own time (0, 2, 4…
            // of the fps), so the move spans the same seconds.
            for frameIndex in stride(from: 0, to: totalFrames, by: draft ? 2 : 1) {
                while !videoInput.isReadyForMoreMediaData {
                    Thread.sleep(forTimeInterval: 0.005)
                }
                if howl?.isCancelled == true { throw CancellationError() }

                let frameGlitch = try applyFrameParams(frameIndex)
                let seconds = Double(frameIndex) / Double(max(1, fps))
                // With a howlaround the camera's picture replaces the still,
                // and it's new every frame.
                let scene = try howl?.cameraImage(scene: source, time: seconds) ?? source

                guard let cb = self.context.queue.makeCommandBuffer() else {
                    throw Error.encodeFailed("commandBuffer")
                }
                var frameInput = scene
                var frameDownscale = settings.downscale
                if ntscStage != nil || digitalStage != nil {
                    let digitalFrame = zip(digitalStage, digital).map { stage, d in
                        (stage, d.input(frame: frameIndex, width: scene.width, height: scene.height,
                                        downscale: frameDownscale, sourceFPS: Double(fps), earlier: nil))
                    }
                    frameInput = try self.pipeline.prepareChainInput(
                        source: scene, downscale: frameDownscale,
                        ntsc: ntscStage, digital: digitalFrame, frameCount: frameIndex + 1,
                        // Stills: one fixed image for every frame.
                        sourceVersion: howl == nil ? 0 : nil)
                    frameDownscale = nil
                }
                let glitchFrame = zip(glitchRenderer, frameGlitch).map { pair in
                    GlitchFrame(renderer: pair.0, time: seconds, settings: pair.1)
                }
                try ExportFrame.encode(into: cb, pipeline: self.pipeline,
                                       chain: chain, bypass: bypass, supersample: supersample,
                                       glitch: glitchFrame,
                                       inputTexture: frameInput, outputTexture: target,
                                       downscale: frameDownscale, frameCount: frameIndex + 1,
                                       feedback: howl?.feedback)

                var pb: CVPixelBuffer?
                if let pool = adaptor.pixelBufferPool {
                    CVPixelBufferPoolCreatePixelBuffer(nil, pool, &pb)
                }
                guard let pb else {
                    throw Error.encodeFailed("pixel buffer pool")
                }

                var cvtex: CVMetalTexture?
                let rc = CVMetalTextureCacheCreateTextureFromImage(
                    nil, sharedCache, pb, nil,
                    .bgra8Unorm,
                    CVPixelBufferGetWidth(pb), CVPixelBufferGetHeight(pb),
                    0, &cvtex
                )
                guard rc == kCVReturnSuccess, let cvtex,
                      let pbTex = CVMetalTextureGetTexture(cvtex),
                      let blit = cb.makeBlitCommandEncoder() else {
                    throw Error.encodeFailed("cv tex / blit")
                }
                blit.copy(from: target,
                          sourceSlice: 0, sourceLevel: 0,
                          sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
                          sourceSize: MTLSize(width: settings.outputWidth,
                                              height: settings.outputHeight, depth: 1),
                          to: pbTex,
                          destinationSlice: 0, destinationLevel: 0,
                          destinationOrigin: MTLOrigin(x: 0, y: 0, z: 0))
                blit.endEncoding()
                cb.commit()
                cb.waitUntilCompleted()

                howl?.advance()

                let time = CMTime(value: CMTimeValue(frameIndex), timescale: CMTimeScale(fps))
                if !adaptor.append(pb, withPresentationTime: time) {
                    throw Error.encodeFailed("adaptor.append: \(writer.error?.localizedDescription ?? "?")")
                }
                CVMetalTextureCacheFlush(sharedCache, 0)
                progress(min(1.0, Double(frameIndex + 1) / Double(totalFrames)))
            }
            videoInput.markAsFinished()
        }.value

        await writer.finishWriting()
        if writer.status == .failed {
            throw Error.encodeFailed(writer.error?.localizedDescription ?? "writer failed")
        }
        progress(1.0)
    }
}


/// Both values, or nil if either is missing.
func zip<A, B>(_ a: A?, _ b: B?) -> (A, B)? {
    guard let a, let b else { return nil }
    return (a, b)
}
