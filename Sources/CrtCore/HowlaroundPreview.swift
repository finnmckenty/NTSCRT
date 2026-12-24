import CoreGraphics
import Metal

/// Used by one serial draft worker. Only the proxy and the receiver at
/// time zero survive a drag. Every change gets a new camera and TV ring.
public final class HowlaroundPreview {
    private let pipeline: Pipeline
    private var receiver: GlitchRenderer?
    private var source: (version: Int, crop: SourceCrop?, texture: MTLTexture)?

    public init(context: MetalContext) {
        pipeline = Pipeline(context: context)
    }

    /// Film the first frame even when playback is parked somewhere else.
    private func proxy(still: MTLTexture?, video: VideoSource?, crop: SourceCrop?, version: Int) throws -> MTLTexture {
        if let source, source.version == version, source.crop == crop { return source.texture }
        let frame = try video?.makeSequentialReader(crop: crop).nextFrame()
        defer { withExtendedLifetime(frame) {} }
        guard let scene = frame?.texture ?? still else { throw NtscStage.Error.textureAlloc }
        let factor = min(1, 640.0 / Double(max(scene.width, scene.height)))
        let w = max(1, Int((Double(scene.width) * factor).rounded()))
        let h = max(1, Int((Double(scene.height) * factor).rounded()))
        let down = factor < 1 ? DownscaleSpec(width: w, height: h, method: .area) : nil
        guard let cb = pipeline.context.queue.makeCommandBuffer(),
              let small = pipeline.makeChainInputCopy(source: scene, downscale: down, commandBuffer: cb)
        else { throw NtscStage.Error.textureAlloc }
        cb.commit()
        cb.waitUntilCompleted()
        guard cb.status == .completed else { throw NtscStage.Error.commandBuffer }
        source = (version, crop, small)
        return small
    }

    /// One provisional picture. This loop has no movie writer or cache and
    /// never shares history with an exact render.
    public func image(still: MTLTexture?, video: VideoSource?, crop: SourceCrop?, version: Int,
                      fps: Double, render: HowlaroundRender, downscale: DownscaleSpec?,
                      presetPath: String, shaderEnabled: Bool, params: [String: Float],
                      ntscJSON: String?, glitch: GlitchSettings?,
                      size: (width: Int, height: Int)) throws -> CGImage {
        let context = pipeline.context
        let proxy = try proxy(still: still, video: video, crop: crop, version: version)
        if render.cancel?.isCancelled == true { throw CancellationError() }
        let w = proxy.width, h = proxy.height
        let aspect = Double(w) / Double(h)
        let scale = downscale.flatMap { $0.width <= w && $0.height <= h ? $0 : nil }
        let input = ScanlineGrid.chainInputSize(width: w, height: h, downscale: scale)
        let loop = try HowlaroundLoop(context: context, render: render, presetPath: presetPath,
                                       shaderEnabled: shaderEnabled, paramValues: params,
                                       chainInputSize: input, quickPreview: true)
        let ntsc = try ntscJSON.map { json in
            guard let stage = NtscStage() else { throw NtscStage.Error.processFailed }
            try stage.setSettingsJSON(json)
            return stage
        }
        if glitch != nil && receiver == nil { receiver = try GlitchRenderer(context: context) }
        let first = zip(receiver, glitch).map { GlitchFrame(renderer: $0.0, time: 0, settings: $0.1) }
        try loop.runUp(aspect: aspect, chainHeight: input.height, fps: fps, scene: proxy,
                       pipeline: pipeline, ntsc: ntsc, glitch: first, downscale: scale)
        if loop.isCancelled { throw CancellationError() }
        let camera = try loop.cameraImage(scene: proxy, time: 0, ntsc: ntsc, frameIndex: 1)
        guard let cb = context.queue.makeCommandBuffer() else { throw NtscStage.Error.commandBuffer }
        let (signal, spec) = try ExportFrame.chainInput(into: cb, glitch: first, inputTexture: camera,
                                                       downscale: scale)
        let tv = loop.feedback
        try tv.render(into: cb, pipeline: pipeline, input: signal, downscale: spec, frameCount: 1)
        guard let target = pipeline.makeChainInputCopy(source: tv.texture,
                                                       downscale: .init(width: size.width, height: size.height,
                                                                        method: .area), commandBuffer: cb),
              let staging = makeStagingTexture(device: context.device, width: size.width, height: size.height),
              let blit = cb.makeBlitCommandEncoder() else { throw NtscStage.Error.textureAlloc }
        blit.copy(from: target, to: staging)
        if staging.storageMode == .managed { blit.synchronize(resource: staging) }
        blit.endEncoding()
        cb.commit()
        cb.waitUntilCompleted()
        guard cb.status == .completed else { throw NtscStage.Error.commandBuffer }
        return try makeCGImage(from: staging)
    }
}
