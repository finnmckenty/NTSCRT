import Foundation
import CoreMedia
import CryptoKit
import Metal

/// Chain inputs (NTSC stage baked in, downscaled) kept per video frame, so a
/// clip that has played once — or been pre-rendered while paused — plays
/// back with no decode-to-NTSC work at all: the After Effects RAM-preview
/// model. Entries are small because the chain input is the *downscale*
/// resolution (~600 KB at 320 px), so a typical 10 s clip is ~150 MB.
///
/// Main-thread owned, except `isCached`, which the playback producer calls
/// from its own thread to skip the NTSC step for frames already here.
public final class ChainInputCache: @unchecked Sendable {

    /// What an entry was rendered with; a lookup under a different stamp is
    /// a miss. The generation covers NTSC settings, the NTSC toggle, the
    /// timeline and the downscale settings (all bump it); the downscale
    /// spec rides along explicitly as a belt-and-braces check.
    public struct Stamp: Equatable, Sendable {
        public var generation: Int
        public var downscale: DownscaleSpec?
        public init(generation: Int, downscale: DownscaleSpec?) {
            self.generation = generation
            self.downscale = downscale
        }
    }

    /// Only a successful NTSC-only pass from a reader started at zero
    /// carries this provenance. Never retain its decoder or pool buffers.
    struct MovieInput {
        let source: VideoSource
        let crop: SourceCrop?
        let time: CMTime
        let seed: Int
        let width: Int
        let height: Int
        let json: String
        let pixels: PixelDigest
    }

    /// Compare the actual input to NTSC, including alpha. Separately
    /// hashing row bands keeps large frames off a single CPU core. The
    /// decoder and the playback pool can have different row padding.
    struct PixelDigest: Equatable {
        private let bands: [SHA256.Digest]

        init(_ base: UnsafeRawPointer, _ width: Int, _ height: Int, _ stride: Int) {
            let bytes = width * 4
            let count = min(8, max(1, bytes * height / (1 << 20)))
            bands = Array(unsafeUninitializedCapacity: count) { buffer, initialized in
                let output = buffer.baseAddress!
                DispatchQueue.concurrentPerform(iterations: count) { i in
                    let start = i * height / count
                    let end = (i + 1) * height / count
                    var hash = SHA256()
                    if bytes == stride {
                        hash.update(bufferPointer: .init(start: base + start * stride, count: (end - start) * bytes))
                    } else {
                        for y in start..<end {
                            hash.update(bufferPointer: .init(start: base + y * stride, count: bytes))
                        }
                    }
                    // Each worker initializes its own element before returning.
                    output.advanced(by: i).initialize(to: hash.finalize())
                }
                initialized = count
            }
        }
    }

    fileprivate struct Entry {
        let texture: MTLTexture
        let stamp: Stamp
        let bytes: Int
        let movie: MovieInput?
        let ready: ManagedAtomic?
        var completed: Bool { ready?.load() ?? true }
    }

    /// Immutable references to completed, private textures. No pixel data
    /// is copied and a miss simply uses the normal per-frame export path.
    public struct Snapshot: @unchecked Sendable {
        fileprivate let entries: [Int: Entry]

        func lookup(source: VideoSource, crop: SourceCrop?, downscale: DownscaleSpec?,
                    json: String, frame: VideoSource.SequentialReader.Frame,
                    index: Int) -> MTLTexture? {
            guard let entry = entries[index], let input = entry.movie,
                  input.source === source, input.crop == crop, input.seed == index + 1,
                  input.time.isNumeric, frame.presentationTime.isNumeric,
                  input.time == frame.presentationTime, input.json == json,
                  input.width == frame.texture.width, input.height == frame.texture.height,
                  frame.texture.pixelFormat == .bgra8Unorm, entry.stamp.downscale == downscale,
                  entry.texture.width == (downscale?.width ?? input.width),
                  entry.texture.height == (downscale?.height ?? input.height),
                  entry.texture.pixelFormat == .bgra8Unorm,
                  entry.texture.device.registryID == frame.texture.device.registryID,
                  let original = source.originalFile, original == VideoSource.FileIdentity(source.url),
                  frame.withPixels(PixelDigest.init) == input.pixels
            else { return nil }
            return entry.texture
        }
    }

    public func snapshot(stamp: Stamp) -> Snapshot? {
        let completed = entries.filter { _, e in
            e.stamp == stamp && e.movie != nil && e.completed
        }
        return completed.isEmpty ? nil : Snapshot(entries: completed)
    }

    /// Count alone isn't enough: every index must be present under this
    /// exact stamp, including the frames before a mid-clip start.
    func isComplete(stamp: Stamp, frames: Int) -> Bool {
        guard frames > 0, entries.count >= frames else { return false }
        return (0..<frames).allSatisfy { index in
            guard let entry = entries[index] else { return false }
            return entry.stamp == stamp && entry.completed
        }
    }

    /// Byte budget. Beyond it, insertion is refused and the clip streams
    /// live from there — no eviction, because a loop that doesn't fit would
    /// otherwise evict exactly the frames it needs next.
    public let capacity: Int
    public private(set) var bytes = 0
    private var entries: [Int: Entry] = [:]

    private let probeLock = NSLock()
    private var probe: [Int: (generation: Int, ready: ManagedAtomic?)] = [:]

    /// A quarter of physical memory, at most 1 GiB.
    public static var defaultCapacity: Int {
        min(1 << 30, Int(ProcessInfo.processInfo.physicalMemory / 4))
    }

    public init(capacity: Int = ChainInputCache.defaultCapacity) {
        self.capacity = capacity
    }

    public static func byteCount(width: Int, height: Int) -> Int { width * height * 4 }

    /// Includes reservations so playback can attach a completion handler
    /// when it submits the last frame. Lookups only use successful copies.
    public var count: Int { entries.count }

    public func count(matching stamp: Stamp) -> Int {
        entries.values.reduce(0) { $0 + ($1.stamp == stamp && $1.completed ? 1 : 0) }
    }

    public func hasRoom(for byteCount: Int) -> Bool { bytes + byteCount <= capacity }

    public func lookup(frame: Int, stamp: Stamp) -> MTLTexture? {
        guard let e = entries[frame], e.stamp == stamp, e.completed else { return nil }
        return e.texture
    }

    /// False when the budget is exhausted (nothing stored). Replacing a
    /// frame's existing entry is always allowed when the new one is no larger.
    @discardableResult
    public func insert(frame: Int, texture: MTLTexture, stamp: Stamp) -> Bool {
        insert(frame: frame, texture: texture, stamp: stamp, movie: nil, ready: nil)
    }

    /// `texture` is an independent copy of the processed output, downscaled
    /// per `stamp`. Supply the command if it hasn't completed yet (playback).
    @discardableResult
    public func insert(output: PlaybackPipeline.Output, texture: MTLTexture, stamp: Stamp,
                       commandBuffer: MTLCommandBuffer? = nil) -> Bool {
        guard output.generation == stamp.generation, output.processed != nil else { return false }
        let frame = output.frameIndex
        guard let commandBuffer else {
            return insert(frame: frame, texture: texture, stamp: stamp, movie: output.movie, ready: nil)
        }
        guard let ready = reserveCopy(frame: frame, texture: texture, stamp: stamp, movie: output.movie)
        else { return false }
        commandBuffer.addCompletedHandler { [weak self] command in
            if command.status == .completed {
                ready.store(true)
            } else {
                DispatchQueue.main.async { [weak self] in
                    self?.discardFailedCopy(frame: frame, ready: ready)
                }
            }
        }
        return true
    }

    /// Reserve space before submission. The flag belongs to this specific
    /// copy, so a late completion cannot publish a replacement or revive an
    /// entry after a seek, an edit or a change of source.
    func reserveCopy(frame: Int, texture: MTLTexture, stamp: Stamp, movie: MovieInput?) -> ManagedAtomic? {
        let ready = ManagedAtomic(false)
        guard insert(frame: frame, texture: texture, stamp: stamp, movie: movie, ready: ready)
        else { return nil }
        return ready
    }

    func discardFailedCopy(frame: Int, ready: ManagedAtomic) {
        guard let entry = entries[frame], entry.ready === ready else { return }
        entries.removeValue(forKey: frame)
        bytes -= entry.bytes
        probeLock.lock(); probe.removeValue(forKey: frame); probeLock.unlock()
    }

    private func insert(frame: Int, texture: MTLTexture, stamp: Stamp,
                        movie: MovieInput?, ready: ManagedAtomic?) -> Bool {
        let n = Self.byteCount(width: texture.width, height: texture.height)
        let old = entries[frame]?.bytes ?? 0
        guard bytes - old + n <= capacity else { return false }
        entries[frame] = Entry(texture: texture, stamp: stamp, bytes: n, movie: movie, ready: ready)
        bytes += n - old
        probeLock.lock(); probe[frame] = (stamp.generation, ready); probeLock.unlock()
        return true
    }

    public func invalidateAll() {
        entries.removeAll()
        bytes = 0
        probeLock.lock(); probe.removeAll(); probeLock.unlock()
    }

    /// Any thread: is `frame` held for `generation`? Cheap enough for the
    /// producer to ask per frame.
    public func isCached(frame: Int, generation: Int) -> Bool {
        probeLock.lock(); defer { probeLock.unlock() }
        guard let entry = probe[frame], entry.generation == generation else { return false }
        return entry.ready?.load() ?? true
    }

    /// Contiguous runs of cached frames under `stamp`, for a render bar.
    public func cachedRanges(stamp: Stamp) -> [Range<Int>] {
        let frames = entries.filter { $0.value.stamp == stamp && $0.value.completed }.keys.sorted()
        var out: [Range<Int>] = []
        for f in frames {
            if let last = out.last, last.upperBound == f {
                out[out.count - 1] = last.lowerBound..<(f + 1)
            } else {
                out.append(f..<(f + 1))
            }
        }
        return out
    }
}
