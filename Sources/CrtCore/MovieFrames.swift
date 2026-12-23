import AVFoundation
import Metal
import CrtAppBridge

/// Two CPU-visible inputs, as in playback. While the GPU reads one, the
/// export thread prepares the other. Only one GPU frame is ever outstanding.
final class MovieInputs {
    private typealias Slot = PlaybackPipeline.PoolSlot
    private var slots: [Slot?] = [nil, nil]
    private var next = 0
    private var still: MTLBuffer?

    /// nil means the caller should use the ordinary texture path. A failed
    /// filter must throw: running the codec twice would alter its history.
    func prepare(scene: MTLTexture, frame: VideoSource.SequentialReader.Frame?,
                 ntsc: NtscStage?, digital: (DigitalStage, DigitalFrameInput)?,
                 seed: Int, context: MetalContext) throws -> MTLTexture? {
        guard ntsc != nil || digital != nil else { return scene }
        guard scene.pixelFormat == .bgra8Unorm,
              NtscStage.cpuStorageMode(for: context.device) == .shared else { return nil }
        let w = scene.width, h = scene.height
        if slots[next]?.width != w || slots[next]?.height != h {
            slots[next] = Slot(device: context.device, width: w, height: h)
        }
        guard let slot = slots[next] else { return nil }
        if let frame {
            guard frame.withPixels({ base, width, height, stride in
                guard width == w, height == h else { return false }
                slot.copy(from: base, rowBytes: stride)
                return true
            }) == true else { return nil }
        } else {
            // A still is fixed throughout this movie. Read its private
            // texture just once, keeping a clean copy for each filter pass.
            if still == nil {
                guard let clean = context.device.makeBuffer(length: slot.buffer.length, options: .storageModeShared),
                      let cb = context.queue.makeCommandBuffer(), let blit = cb.makeBlitCommandEncoder() else { return nil }
                blit.copy(from: scene, sourceSlice: 0, sourceLevel: 0,
                          sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
                          sourceSize: MTLSize(width: w, height: h, depth: 1),
                          to: clean, destinationOffset: 0, destinationBytesPerRow: slot.rowBytes,
                          destinationBytesPerImage: slot.buffer.length)
                blit.endEncoding()
                cb.commit()
                cb.waitUntilCompleted()
                guard cb.status == .completed else { throw NtscStage.Error.commandBuffer }
                still = clean
            }
            guard let still else { return nil }
            slot.copy(from: still.contents(), rowBytes: slot.rowBytes)
        }
        if let (stage, input) = digital {
            stage.prefilter(input)(slot.bytes, w, h, slot.rowBytes)
        }
        try ntsc?.processPixels(slot.bytes, width: w, height: h, rowBytes: slot.rowBytes, frameIndex: seed)
        next ^= 1
        return slot.texture
    }
}

/// Shared by clip and still movies. Keep AVFoundation's buffers and their
/// texture wrappers alive until Metal is finished, including on error.
final class MovieFrames {
    private typealias Error = Mp4Exporter.Error
    private let pipeline: Pipeline
    private let inputs = MovieInputs()
    private let cache: CVMetalTextureCache
    private let writer: AVAssetWriter
    private let adaptor: AVAssetWriterInputPixelBufferAdaptor
    private let append: (CVPixelBuffer, CMTime) -> Bool
    private let progress: @Sendable (Double) -> Void
    private var scratch: MTLTexture?
    private struct Pending {
        let command: MTLCommandBuffer
        let source: VideoSource.SequentialReader.Frame?
        let pixelBuffer: CVPixelBuffer
        let texture: CVMetalTexture
        let time: CMTime
        let fraction: Double
    }
    private var pending: Pending?

    init(pipeline: Pipeline, writer: AVAssetWriter, adaptor: AVAssetWriterInputPixelBufferAdaptor,
         append: ((CVPixelBuffer, CMTime) -> Bool)? = nil,
         progress: @escaping @Sendable (Double) -> Void) throws {
        self.pipeline = pipeline
        self.writer = writer
        self.adaptor = adaptor
        self.append = append ?? adaptor.append(_:withPresentationTime:)
        self.progress = progress
        var cache: CVMetalTextureCache?
        CVMetalTextureCacheCreate(nil, nil, pipeline.context.device, nil, &cache)
        guard let cache else { throw Error.encodeFailed("CVMetalTextureCacheCreate") }
        self.cache = cache
    }

    deinit { pending?.command.waitUntilCompleted() }

    func drain() throws {
        guard let p = pending else { return }
        p.command.waitUntilCompleted()
        pending = nil
        guard p.command.status == .completed else {
            throw Error.encodeFailed(p.command.error?.localizedDescription ?? "GPU frame failed")
        }
        while !adaptor.assetWriterInput.isReadyForMoreMediaData {
            guard writer.status == .writing else {
                throw Error.encodeFailed(writer.error?.localizedDescription ?? "writer stopped")
            }
            Thread.sleep(forTimeInterval: 0.001)
        }
        guard append(p.pixelBuffer, p.time) else {
            throw Error.encodeFailed(writer.error?.localizedDescription ?? "adaptor.append")
        }
        progress(p.fraction)
    }

    func render(scene: MTLTexture, frame: VideoSource.SequentialReader.Frame?,
                ntsc: NtscStage?, digital: (DigitalStage, DigitalFrameInput)?, seed: Int,
                downscale: DownscaleSpec?, chain: LRShaderChain?, shader: [String: Float]?,
                bypass: ShaderBypass, supersample: SupersampledPass?, glitch: GlitchFrame?,
                howl: HowlaroundLoop?, frameCount: Int, time: CMTime, fraction: Double) throws {
        let context = pipeline.context
        // No feedback crosses this boundary. A Screen Loop uses the last
        // frame as its camera input and must drain before the next camera shot.
        let prepared = howl == nil ? try inputs.prepare(scene: scene, frame: frame, ntsc: ntsc,
                                                        digital: digital, seed: seed, context: context) : nil
        try drain()
        if let chain, let shader {
            for (name, value) in shader { try? chain.setParameter(name, value: value) }
        }
        var input = prepared ?? scene
        var scale = downscale
        if prepared == nil && (ntsc != nil || digital != nil) {
            input = try pipeline.prepareChainInput(source: scene, downscale: scale, ntsc: ntsc,
                                                   digital: digital, frameCount: seed,
                                                   sourceVersion: frame == nil && howl == nil ? 0 : nil)
            scale = nil
        }

        guard let cb = context.queue.makeCommandBuffer(), let pool = adaptor.pixelBufferPool else {
            throw Error.encodeFailed("command buffer or pixel buffer pool")
        }
        var buffer: CVPixelBuffer?
        CVPixelBufferPoolCreatePixelBuffer(nil, pool, &buffer)
        guard let buffer else { throw Error.encodeFailed("pixel buffer allocation") }
        let w = CVPixelBufferGetWidth(buffer), h = CVPixelBufferGetHeight(buffer)
        // A final scale or bypass can write the writer's BGRA surface
        // directly. Keep librashader's own target private as before.
        let usage: MTLTextureUsage = [.renderTarget, .shaderWrite, .shaderRead]
        let attrs = [kCVMetalTextureUsage as String: usage.rawValue] as CFDictionary
        var cv: CVMetalTexture?
        var direct = (chain == nil || supersample != nil) && context.device.hasUnifiedMemory
        if direct {
            direct = CVMetalTextureCacheCreateTextureFromImage(nil, cache, buffer, attrs, .bgra8Unorm, w, h, 0, &cv) == kCVReturnSuccess
        }
        if !direct {
            CVMetalTextureCacheCreateTextureFromImage(nil, cache, buffer, nil, .bgra8Unorm, w, h, 0, &cv)
        }
        guard let cv, let surface = CVMetalTextureGetTexture(cv) else { throw Error.encodeFailed("writer texture") }
        direct = direct && surface.usage.contains(usage)
        if !direct && scratch == nil { scratch = makeRenderTarget(device: context.device, width: w, height: h) }
        guard let target = direct ? surface : scratch else { throw Error.encodeFailed("movie render target") }
        try ExportFrame.encode(into: cb, pipeline: pipeline, chain: chain, bypass: bypass,
                               supersample: supersample, glitch: glitch, inputTexture: input,
                               outputTexture: target, downscale: scale, frameCount: frameCount,
                               feedback: howl?.feedback)
        if !direct {
            guard let blit = cb.makeBlitCommandEncoder() else { throw Error.encodeFailed("writer blit") }
            blit.copy(from: target, to: surface)
            blit.endEncoding()
        }
        pending = Pending(command: cb, source: frame, pixelBuffer: buffer, texture: cv, time: time, fraction: fraction)
        cb.commit()
        if let howl {
            try drain()
            howl.advance()
        }
    }
}
