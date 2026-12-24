import AVFoundation
import CrtCore

/// One entry for the panel. NSCache may evict it under memory pressure.
/// The output dimensions, bitrate and compression are intentionally absent.
final class HowlaroundDraftCache {
    struct Key: Equatable {
        let sourceVersion: Int
        let videoURL: URL?
        let modified: Date?
        let look: Data
        let camera: HowlaroundSettings
        let length: Double
    }

    private let entry = NSCache<NSString, HowlaroundMovieCache>()
    private var key: Key?

    func clear() {
        entry.removeAllObjects()
        key = nil
    }

    func publish(_ cache: HowlaroundMovieCache, for key: Key) {
        guard cache.complete else { return }
        self.key = key
        entry.setObject(cache, forKey: "draft")
    }

    func lookup(_ key: Key) -> HowlaroundMovieCache? {
        self.key == key ? entry.object(forKey: "draft") : nil
    }
}

/// A short, time-stamped stream while the movie is being written. Never
/// hold the writer's pixel buffers or let a slow display stall the GPU.
final class HowlaroundDraftStream: @unchecked Sendable {
    private let frames: AsyncStream<(Double, CGImage)>
    private let continuation: AsyncStream<(Double, CGImage)>.Continuation
    // Written only by the serial movie worker.
    private var first: Double?
    private var next = 0.0
    private let interval: Double

    init(size: (width: Int, height: Int), duration: Double) {
        let rowBytes = (size.width * 4 + 255) & ~255
        let capacity = max(1, (48 << 20) / (rowBytes * size.height))
        (frames, continuation) = AsyncStream.makeStream(bufferingPolicy: .bufferingOldest(capacity))
        interval = max(1 / 30.0, duration / Double(capacity))
    }

    func receive(_ pixels: CVPixelBuffer, at time: CMTime) {
        guard time.seconds.isFinite else { return }
        if first == nil { first = time.seconds }
        let elapsed = time.seconds - (first ?? time.seconds)
        guard elapsed + 0.001 >= next else { return }
        next = max(next + interval, elapsed)
        guard CVPixelBufferLockBaseAddress(pixels, .readOnly) == kCVReturnSuccess else { return }
        defer { CVPixelBufferUnlockBaseAddress(pixels, .readOnly) }
        let stride = CVPixelBufferGetBytesPerRow(pixels), height = CVPixelBufferGetHeight(pixels)
        let format = CGBitmapInfo.byteOrder32Little.union(CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue))
        guard let base = CVPixelBufferGetBaseAddress(pixels),
              let data = CGDataProvider(data: Data(bytes: base, count: stride * height) as CFData),
              let image = CGImage(width: CVPixelBufferGetWidth(pixels), height: height, bitsPerComponent: 8,
                                  bitsPerPixel: 32, bytesPerRow: stride, space: CGColorSpaceCreateDeviceRGB(),
                                  bitmapInfo: format, provider: data, decode: nil, shouldInterpolate: true,
                                  intent: .defaultIntent) else { return }
        continuation.yield((elapsed, image))
    }

    @MainActor
    func play(_ display: @escaping (CGImage, Double) -> Void) async {
        var start: ContinuousClock.Instant?
        for await (elapsed, image) in frames {
            if start == nil { start = .now }
            if let start { try? await Task.sleep(until: start + .seconds(elapsed), clock: .continuous) }
            guard !Task.isCancelled else { return }
            display(image, elapsed)
        }
    }
}
