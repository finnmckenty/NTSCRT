import CoreMedia
import Metal

/// One exact draft, owned by the export worker until the writer succeeds.
/// The panel only passes it back for the same source, look and timeline.
/// No entry depends on the movie's output size, bitrate or compression.
public final class HowlaroundMovieCache {
    struct Frame {
        let input: MTLTexture
        let shader: [String: Float]?
        let time: CMTime
    }

    private let capacity: Int
    private var bytes = 0
    private(set) var frames: [Frame] = []
    public private(set) var complete = false
    private(set) var recording = true

    public init(capacity: Int = 256 << 20) {
        self.capacity = capacity
    }

    /// Skip a known oversize draft before allocating any textures. Check
    /// actual Metal allocations as well during capture (row padding varies).
    func prepare(expected: Int, input: (width: Int, height: Int)) {
        guard recording else { return }
        if expected <= 0 || input.width * input.height * 4 > capacity / expected {
            recording = false
        }
    }

    /// Save the signal after the receiver and before the two CRT renders.
    /// A partial history cannot be replayed. Abandon it on the first miss.
    func capture(_ input: MTLTexture, downscale: DownscaleSpec?, shader: [String: Float]?,
                 time: CMTime, pipeline: Pipeline, into cb: MTLCommandBuffer) -> MTLTexture? {
        guard recording else { return nil }
        let w = downscale?.width ?? input.width, h = downscale?.height ?? input.height
        guard w * h * 4 <= capacity - bytes,
              let copy = pipeline.makeChainInputCopy(source: input, downscale: downscale, commandBuffer: cb),
              copy.allocatedSize <= capacity - bytes else {
            frames.removeAll()
            recording = false
            return nil
        }
        bytes += max(copy.allocatedSize, w * h * 4)
        frames.append(Frame(input: copy, shader: shader, time: time))
        return copy
    }

    func finish(expected: Int) {
        guard recording else { return }
        recording = false
        complete = expected > 0 && frames.count == expected
        if !complete { frames.removeAll() }
    }
}
