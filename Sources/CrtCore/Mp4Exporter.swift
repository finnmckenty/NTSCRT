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

    /// Called synchronously after Metal finishes and before the writer owns
    /// the buffer. Copy any pixels needed after the callback returns.
    public typealias Preview = @Sendable (CVPixelBuffer, CMTime) -> Void

    public struct Settings {
        public var preview: Preview?
        /// An empty cache records a draft. Pass a completed cache only
        /// after verifying the source, look, timing and camera still match.
        public var loopCache: HowlaroundMovieCache?
        /// Already rendered NTSC inputs, before the receiver or CRT. Only
        /// ordinary, unkeyed clips can use these, and only on exact hits.
        public var playbackCache: ChainInputCache.Snapshot?

        fileprivate func replay(for frames: Int) -> HowlaroundMovieCache? {
            guard let howlaround, howlaround.frameLimit == nil, loopCount == 1,
                  let loopCache, loopCache.complete, loopCache.frames.count == frames else { return nil }
            return loopCache
        }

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
        public init(outputURL: URL, outputWidth: Int, outputHeight: Int,
                    downscale: DownscaleSpec?, presetPath: String,
                    shaderEnabled: Bool,
                    glitch: GlitchSettings?,
                    digital: DigitalExport?,
                    codec: Codec = .h264, averageBitrate: Int? = nil,
                    loopCount: Int = 1,
                    howlaround: HowlaroundRender? = nil,
                    crop: SourceCrop? = nil) {
            self.loopCount = max(1, loopCount)
            self.howlaround = howlaround
            self.crop = crop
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

        let totalFrames = source.totalFrames
        let replay = settings.replay(for: totalFrames)
        var ntscStage: NtscStage? = nil
        if replay == nil, let json = ntscSettingsJSON {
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
        let glitchRenderer = try replay == nil && settings.glitch != nil ? GlitchRenderer(context: context) : nil
        let digital = settings.howlaround == nil ? settings.digital : nil
        let digitalStage = digital.map { _ in DigitalStage() }
        let clipFrames = digital.map { _ in DigitalClipFrames(source: source, crop: settings.crop) }
        let cachedInputs = settings.howlaround == nil && settings.digital == nil &&
            frameParams == nil && ntscStage != nil && !source.needsPreferredTransform &&
            NtscStage.cpuStorageMode(for: context.device) == .shared ? settings.playbackCache : nil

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

        let loops = max(1, settings.loopCount)
        let clipDuration = CMTime(seconds: source.durationSeconds, preferredTimescale: 600)

        // Guard against scanline banding at small output sizes (ScanlineGrid).
        let chainInput = ScanlineGrid.chainInputSize(width: Int(source.pixelSize.width),
                                                    height: Int(source.pixelSize.height),
                                                    downscale: settings.downscale)
        // (Only the shader draws scanlines, so only it needs supersampling.)
        let supersample = settings.shaderEnabled
            ? SupersampledPass.make(device: context.device,
                                    chainInput: chainInput,
                                    target: (settings.outputWidth, settings.outputHeight))
            : nil
        settings.loopCache?.prepare(expected: totalFrames, input: chainInput)
        let howl = try (replay == nil ? settings.howlaround : nil).map {
            try HowlaroundLoop(context: context, render: $0, presetPath: settings.presetPath,
                               shaderEnabled: settings.shaderEnabled, paramValues: paramValues,
                               chainInputSize: chainInput)
        }
        let aspect = Double(source.pixelSize.width) / Double(max(1, source.pixelSize.height))

        // Drive video AND audio drains concurrently. AVAssetWriter back-
        // pressures when only one stream is being fed, so we cannot drain
        // them serially.
        try await withThrowingTaskGroup(of: Void.self) { group in
            // -- video task --
            group.addTask {
                try await Task.detached { () throws -> Void in
                    defer { if writer.status == .writing { videoInput.markAsFinished() } }
                    let movie = try MovieFrames(pipeline: self.pipeline, writer: writer, adaptor: adaptor,
                                                recording: settings.loopCache, preview: settings.preview, progress: progress)
                    if let replay {
                        try movie.replay(replay, chain: chain, bypass: bypass, supersample: supersample,
                                         cancel: settings.howlaround?.cancel)
                        return
                    }
                    var frameIndex = 0
                    var reused = 0
                    var pass = 0
                    var reader = try source.makeSequentialReader(crop: settings.crop)
                    var passFrame = 0
                    var ranUp = false
                    let planned = min(totalFrames * loops, settings.howlaround?.frameLimit ?? Int.max)
                    while true {
                        if howl?.isCancelled == true { throw CancellationError() }
                        if let limit = settings.howlaround?.frameLimit, frameIndex >= limit {
                            break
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
                            break
                        }

                        var frameGlitch = settings.glitch
                        let perFrame = frameParams?(passFrame, totalFrames)
                        if let perFrame {
                            if settings.glitch != nil, let g = perFrame.glitch { frameGlitch = g }
                            if let shader = perFrame.shader {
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
                        let scene = try howl?.cameraImage(scene: frame.texture, time: seconds, ntsc: ntscStage,
                                                          frameIndex: passFrame + 1) ?? frame.texture
                        let digitalFrame = zip(digitalStage, digital).map { stage, d in
                            (stage, d.input(frame: passFrame, width: scene.width, height: scene.height,
                                            downscale: settings.downscale, sourceFPS: Double(source.frameRate),
                                            earlier: clipFrames?.visitor))
                        }
                        let glitchFrame = zip(glitchRenderer, frameGlitch).map {
                            GlitchFrame(renderer: $0.0, time: seconds, settings: $0.1,
                                clip: VcrClipFrame(source: source, index: passFrame, crop: settings.crop,
                                                   downscale: settings.downscale, digital: digital) { i in
                                    frameParams?(i, totalFrames).ntscJSON ?? ntscSettingsJSON
                                })
                        }
                        let pts = pass == 0 ? frame.presentationTime : CMTimeAdd(
                            frame.presentationTime, CMTimeMultiply(clipDuration, multiplier: Int32(pass)))
                        // The reader still determines timing and end of pass.
                        // The cache replaces only NTSC + downscale, so looped
                        // frames still advance the receiver and CRT as usual.
                        let cached = ntscSettingsJSON.flatMap { json in
                            cachedInputs?.lookup(source: source, crop: settings.crop, downscale: settings.downscale,
                                                 json: json, frame: frame, index: passFrame)
                        }
                        if cached != nil { reused += 1 }
                        try movie.render(scene: cached ?? scene, frame: frame,
                                         ntsc: howl == nil && cached == nil ? ntscStage : nil, digital: digitalFrame,
                                         seed: passFrame + 1, downscale: cached == nil ? settings.downscale : nil,
                                         chain: chain, shader: perFrame?.shader, bypass: bypass,
                                         supersample: supersample, glitch: glitchFrame, howl: howl,
                                         frameCount: frameIndex + 1, time: pts,
                                         fraction: min(1, Double(frameIndex + 1) / Double(max(1, planned))))
                        frameIndex += 1
                        passFrame += 1
                    }
                    try movie.drain()
                    if PlaybackPipeline.perfLog, cachedInputs != nil {
                        fputs("[export] reused \(reused)/\(frameIndex) playback inputs\n", stderr)
                    }
                    if let cache = settings.loopCache, cache.recording, frameIndex == totalFrames,
                       reader.reader.status == .completed || (reader.nextFrame() == nil && reader.reader.status == .completed) {
                        // A nominal frame count alone cannot prove we saw EOF.
                        cache.finish(expected: totalFrames)
                    }
                }.value
            }

            // -- audio task (only if there's an audio track) --
            if let audioInput, let audioOutput, let firstAudioReader = audioReader {
                let makeAudio = makeAudioReader
                group.addTask {
                    try await Task.detached { () throws -> Void in
                        defer { if writer.status == .writing { audioInput.markAsFinished() } }
                        var output = audioOutput
                        var keepAlive: AVAssetReader? = firstAudioReader
                        var pass = 0
                        while true {
                            if !audioInput.isReadyForMoreMediaData {
                                guard writer.status == .writing else { return }
                                try await Task.sleep(nanoseconds: 5_000_000)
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

        let replay = settings.replay(for: totalFrames)
        var ntscStage: NtscStage? = nil
        if replay == nil, let json = ntscSettingsJSON {
            guard let stage = NtscStage() else {
                throw Error.encodeFailed("ntsc-rs stage unavailable (dylib not loaded)")
            }
            try stage.setSettingsJSON(json)
            ntscStage = stage
        }

        let chain = try Self.makeChain(settings: settings, paramValues: paramValues,
                                       queue: context.queue)
        let bypass = ShaderBypass(context: context)
        let glitchRenderer = try replay == nil && settings.glitch != nil ? GlitchRenderer(context: context) : nil
        let digital = settings.howlaround == nil ? settings.digital : nil
        let digitalStage = digital.map { _ in DigitalStage() }
        // Small outputs would otherwise alias the shader's scanlines into
        // bands (see ScanlineGrid); nil when the size is already fine.
        let chainInput = ScanlineGrid.chainInputSize(width: source.width, height: source.height,
                                                    downscale: settings.downscale)
        settings.loopCache?.prepare(expected: totalFrames, input: chainInput)
        let howl = try (replay == nil ? settings.howlaround : nil).map {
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

        let supersample = settings.shaderEnabled
            ? SupersampledPass.make(device: context.device,
                                    chainInput: chainInput,
                                    target: (settings.outputWidth, settings.outputHeight))
            : nil

        try await Task.detached { () throws -> Void in
            let movie = try MovieFrames(pipeline: self.pipeline, writer: writer, adaptor: adaptor,
                                        recording: settings.loopCache, preview: settings.preview, progress: progress)
            if let replay {
                try movie.replay(replay, chain: chain, bypass: bypass, supersample: supersample,
                                 cancel: settings.howlaround?.cancel)
                videoInput.markAsFinished()
                return
            }
            var shader: [String: Float]?
            /// The keyframed values for one frame, applied to every copy of
            /// each stage; returns the frame's glitch settings.
            func applyFrameParams(_ frameIndex: Int) throws -> GlitchSettings? {
                var frameGlitch = settings.glitch
                if let perFrame = frameParams?(frameIndex, totalFrames) {
                    if settings.glitch != nil, let g = perFrame.glitch { frameGlitch = g }
                    shader = perFrame.shader
                    if let shader { howl?.setShaderParams(shader) }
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
            for frameIndex in 0..<totalFrames {
                if howl?.isCancelled == true { throw CancellationError() }

                let frameGlitch = try applyFrameParams(frameIndex)
                let seconds = Double(frameIndex) / Double(max(1, fps))
                // With a howlaround the camera's picture replaces the still,
                // and it's new every frame.
                let scene = try howl?.cameraImage(scene: source, time: seconds, ntsc: ntscStage,
                                                  frameIndex: frameIndex + 1) ?? source

                let digitalFrame = zip(digitalStage, digital).map { stage, d in
                    (stage, d.input(frame: frameIndex, width: scene.width, height: scene.height,
                                    downscale: settings.downscale, sourceFPS: Double(fps), earlier: nil))
                }
                let glitchFrame = zip(glitchRenderer, frameGlitch).map {
                    GlitchFrame(renderer: $0.0, time: seconds, settings: $0.1)
                }
                let time = CMTime(value: CMTimeValue(frameIndex), timescale: CMTimeScale(fps))
                try movie.render(scene: scene, frame: nil, ntsc: howl == nil ? ntscStage : nil, digital: digitalFrame,
                                 seed: frameIndex + 1, downscale: settings.downscale,
                                 chain: chain, shader: shader, bypass: bypass,
                                 supersample: supersample, glitch: glitchFrame, howl: howl,
                                 frameCount: frameIndex + 1, time: time,
                                 fraction: Double(frameIndex + 1) / Double(totalFrames))
            }
            try movie.drain()
            settings.loopCache?.finish(expected: totalFrames)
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
