import Metal

/// One settled source raster for edits after Digital, NTSC and downscale.
/// Owned by a single preview. The TV, tape and CRT still run on every edit.
public final class PausedStillInput {
    private struct Key: Equatable {
        let source: ObjectIdentifier
        let sourceVersion, generation, frameCount: Int
        let downscale: DownscaleSpec?
        let ntsc, digital: ObjectIdentifier?
        let ntscRevision, digitalRevision: Int?
    }

    private var saved: (key: Key, texture: MTLTexture)?

    public init() {}
    public func clear() { saved = nil }

    /// Called only for a stationary image. As for NtscStage.process,
    /// sourceVersion must advance whenever the source pixels change.
    public func prepare(pipeline: Pipeline, source: MTLTexture, downscale: DownscaleSpec?,
                        ntsc: NtscStage?, digital: (stage: DigitalStage, input: DigitalFrameInput)? = nil,
                        frameCount: Int, sourceVersion: Int, generation: Int) throws -> MTLTexture {
        func key() -> Key? {
            let revision = digital.flatMap { $0.stage.settledRevision(for: $0.input) }
            if let digital, revision == nil || digital.input.earlier != nil { return nil }
            return Key(source: ObjectIdentifier(source), sourceVersion: sourceVersion,
                       generation: generation, frameCount: frameCount, downscale: downscale,
                       ntsc: ntsc.map(ObjectIdentifier.init), digital: digital.map { ObjectIdentifier($0.stage) },
                       ntscRevision: ntsc?.outputRevision, digitalRevision: revision)
        }

        if let saved, key() == saved.key { return saved.texture }
        saved = nil
        let processed = try pipeline.prepareChainInput(source: source, downscale: nil, ntsc: ntsc,
                                                        digital: digital, frameCount: frameCount,
                                                        sourceVersion: sourceVersion)
        // Without downscaling, the stage's texture remains valid until its
        // next render (checked above). Otherwise downscale directly into
        // our own texture instead of retaining the pipeline's shared scratch.
        let result: MTLTexture
        if let spec = downscale {
            guard let cb = pipeline.context.queue.makeCommandBuffer() else { throw NtscStage.Error.commandBuffer }
            guard let raster = pipeline.makeChainInputCopy(source: processed, downscale: spec, commandBuffer: cb)
            else { throw Pipeline.Error.downscaleTexture(width: spec.width, height: spec.height) }
            cb.commit()
            cb.waitUntilCompleted()
            guard cb.status == .completed else { throw NtscStage.Error.commandBuffer }
            result = raster
        } else {
            result = processed
        }
        if let key = key() { saved = (key, result) }
        return result
    }
}
