import Metal

/// The clip frame feeding the deck. A still has no temporal history.
public struct VcrClipFrame {
    let source: VideoSource
    let index: Int
    let crop: SourceCrop?
    let downscale: DownscaleSpec?
    let generation: Int
    let digital: DigitalExport?
    let cached: ((Int) -> MTLTexture?)?
    let ntsc: (Int) -> String?

    public init(source: VideoSource, index: Int, crop: SourceCrop?, downscale: DownscaleSpec?,
                generation: Int = 0, digital: DigitalExport?, cached: ((Int) -> MTLTexture?)? = nil,
                ntsc: @escaping (Int) -> String?) {
        self.source = source
        self.index = index
        self.crop = crop
        self.downscale = downscale
        self.generation = generation
        self.digital = digital
        self.cached = cached
        self.ntsc = ntsc
    }

    /// Normally the previous frame is already on the GPU. On a seek or a
    /// skipped frame, rebuild that precise input independently of playback.
    func read(_ frame: Int, pipeline: Pipeline, cb: MTLCommandBuffer) throws -> MTLTexture? {
        let reader = try source.makeSequentialReader(startingAtFrame: frame, crop: crop)
        guard let f = reader.nextFrame() else { return nil }
        cb.addCompletedHandler { _ in withExtendedLifetime(f) {} }
        var stage: NtscStage?
        if let json = ntsc(frame) {
            stage = NtscStage()
            try stage?.setSettingsJSON(json)
        }
        let prefilter = digital.map {
            (DigitalStage(), $0.input(frame: frame, width: f.texture.width, height: f.texture.height,
                                      downscale: downscale, sourceFPS: Double(source.frameRate),
                                      earlier: DigitalClipFrames(source: source, crop: crop).visitor))
        }
        return try pipeline.prepareChainInput(source: f.texture, downscale: downscale,
                                               ntsc: stage, digital: prefilter, frameCount: frame + 1)
    }
}

/// Keep only the field pair and (during an edit) the last picture of
/// the preceding shot. Pool textures must be copied before reuse.
final class VcrPictures {
    private weak var source: VideoSource?
    private var generation = 0
    private var crop: SourceCrop?
    private var downscale: DownscaleSpec?
    private var pictures: [Int: MTLTexture] = [:]

    /// Reuse the texture that just aged out. All reads and blits are
    /// ordered on the renderer's Metal queue.
    private func copy(_ src: MTLTexture, into spare: MTLTexture?, pipeline: Pipeline,
                      cb: MTLCommandBuffer) -> MTLTexture? {
        guard let spare, spare.width == src.width, spare.height == src.height,
              spare.pixelFormat == src.pixelFormat, let blit = cb.makeBlitCommandEncoder() else {
            return pipeline.makeChainInputCopy(source: src, downscale: nil, commandBuffer: cb)
        }
        blit.copy(from: src, to: spare)
        blit.endEncoding()
        return spare
    }

    func inputs(_ clip: VcrClipFrame, current: MTLTexture, time: Double, both: Bool,
                start: Double?, context: MetalContext, cb: MTLCommandBuffer) throws
        -> (field: MTLTexture?, old: MTLTexture?) {
        if source !== clip.source || generation != clip.generation || crop != clip.crop
            || downscale != clip.downscale {
            pictures.removeAll()
            source = clip.source
            generation = clip.generation
            crop = clip.crop
            downscale = clip.downscale
        }
        let fps = Double(clip.source.frameRate)
        let prior = both ? clip.index - max(1, Int((fps / NTSCTiming.fieldRate).rounded())) : -1
        let cut = start.map { clip.index - Int(((time - $0) * fps).rounded()) - 1 } ?? -1
        let pipeline = Pipeline(context: context)
        var spare: MTLTexture?
        for key in pictures.keys where key != cut && (!both || key < prior || key >= clip.index) {
            spare = pictures.removeValue(forKey: key)
        }
        for i in [prior, cut] where i >= 0 && i < clip.index && pictures[i] == nil {
            if let restored = try clip.cached?(i) ?? clip.read(i, pipeline: pipeline, cb: cb),
               restored.width == current.width, restored.height == current.height {
                pictures[i] = pipeline.makeChainInputCopy(source: restored, downscale: nil, commandBuffer: cb)
            }
        }
        if both {
            pictures[clip.index] = copy(current, into: spare, pipeline: pipeline, cb: cb)
        }
        return (pictures[prior], pictures[cut])
    }
}
