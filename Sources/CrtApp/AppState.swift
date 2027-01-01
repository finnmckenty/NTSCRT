import Foundation
import Metal
import AppKit
import Observation
import UniformTypeIdentifiers
import os
import CrtAppBridge
import CrtCore

enum SourceKind {
    case image
    case video(VideoSource)
}

/// Single source of truth for the running app.
///
/// Owns the Metal context, the render pipeline, the active source/preset, and
/// the parameter slider values. Mutations bump `chainTick` (shaded pixels
/// changed — the filter chain must re-run) or `viewTick` (presentation only —
/// re-composite the cached chain output) so PreviewView knows how much work
/// a redraw needs.
@Observable
final class AppState {

    let context: MetalContext
    let pipeline: Pipeline
    let presetsRoot: URL

    // MARK: - source

    var sourceURL: URL? {
        didSet {
            if sourceURL != oldValue {
                Task { await reloadSource() }
            }
        }
    }
    private(set) var sourceKind: SourceKind?
    /// The picture on screen. Not observed: playback replaces it every
    /// frame, and a view reading it (even through `sourceAspect`) would
    /// rebuild with it — the whole window, 24–30 times a second. Views
    /// observe `sourceShape` instead, which changes only with the size; the
    /// preview redraws on `chainTick`.
    @ObservationIgnored
    private(set) var sourceTexture: MTLTexture? {
        didSet {
            sourceVersion &+= 1
            let shape = sourceTexture.map { SourceShape(width: $0.width, height: $0.height) }
            if shape != sourceShape { sourceShape = shape }
        }
    }
    struct SourceShape: Equatable { let width: Int; let height: Int }
    /// The source picture's size; nil = no picture yet.
    private(set) var sourceShape: SourceShape?
    var hasSourcePicture: Bool { sourceShape != nil }
    /// Bumped whenever the source pixels change (load, scrub, playback), so
    /// the NTSC stage knows when its cached readback is still good.
    @ObservationIgnored
    private(set) var sourceVersion: Int = 0
    private(set) var sourceError: String?

    /// For video sources only: 0..<videoSource.totalFrames.
    var currentFrameIndex: Int = 0 {
        didSet {
            if currentFrameIndex != oldValue && !suppressFrameReload {
                if videoPlaying, playbackPipeline != nil {
                    // Seek while playing: the producer is decoding somewhere
                    // else now — restart it at the new position.
                    startPipeline(at: currentFrameIndex)
                } else {
                    Task { await reloadVideoFrame() }
                }
            }
        }
    }

    // MARK: - video playback

    private(set) var videoPlaying: Bool = false
    private var playbackTask: Task<Void, Never>?
    /// The loaded video's sound (nil = it has none). It plays whenever the
    /// video plays, following the frames as they are shown; no controls.
    private var videoAudio: VideoAudio?
    static let playLog = ProcessInfo.processInfo.environment["CRT_PERF_LOG"] != nil
    /// CRT_FORCE_SEEK_DECODE=1: decode playback frames by seeking to each one
    /// (the pre-0.9 path, and what a rotated track still needs).
    static let forceSeekDecode = ProcessInfo.processInfo.environment["CRT_FORCE_SEEK_DECODE"] == "1"
    /// Set while the playback loop advances the index itself (it fetches
    /// frames directly, so the didSet reload would double-fetch).
    private var suppressFrameReload = false
    // MARK: - pipelined playback

    /// Producer for pipelined playback: decodes and runs the NTSC stage on a
    /// background thread so the main thread only renders. See
    /// PlaybackPipeline for the measured rationale.
    private var playbackPipeline: PlaybackPipeline?
    /// Last frame consumed from the pipeline (retains its pixel buffer).
    @ObservationIgnored
    private var pipelineOutput: PlaybackPipeline.Output?
    /// Source texture with the NTSC stage already baked in, when playback is
    /// pipelined. The preview uses it as the chain input directly (still
    /// downscaled on the GPU); the compare split keeps using the clean
    /// `sourceTexture`. nil = process normally on the main thread.
    @ObservationIgnored
    private(set) var processedSourceTexture: MTLTexture?
    /// Bumped on any edit upstream of the shader chain — NTSC settings, the
    /// NTSC toggle, downscale settings, the timeline; queued pipeline frames
    /// and cached chain inputs from an older generation are discarded.
    private(set) var ntscGeneration: Int = 0

    // MARK: - frame cache (RAM preview)

    /// Chain inputs kept per video frame across loops; see ChainInputCache.
    /// CRT_FRAME_CACHE_OFF=1 disables it (A/B and byte-comparison runs).
    let chainInputCache = ChainInputCache()
    static let frameCacheOff = ProcessInfo.processInfo.environment["CRT_FRAME_CACHE_OFF"] == "1"
    /// Chain input for the current video frame when it came from the cache
    /// (NTSC + downscale already applied); nil = not cached this frame.
    @ObservationIgnored
    private(set) var cachedChainInput: MTLTexture?
    var currentCacheStamp: ChainInputCache.Stamp {
        .init(generation: ntscGeneration, downscale: downscaleSpec)
    }
    /// Cached runs of frames for the render bar under the scrubber; updated
    /// at most a few times a second so it doesn't invalidate views per frame.
    private(set) var cachedRanges: [Range<Int>] = []
    private var cachedRangesUpdatedAt = ContinuousClock.now
    @ObservationIgnored
    private(set) var playbackCacheHits = 0
    /// Loop wraps since play was pressed.
    @ObservationIgnored
    private(set) var playbackLoops = 0

    /// CRT_CACHE_CHECK: dump the composite when playback shows `frame` on or
    /// after loop `minLoop`; `servedFromCache` records how that frame's
    /// chain input was sourced. Set by the dev hook, cleared by the preview.
    struct CompositeDumpRequest { let frame: Int; let minLoop: Int; let path: String }
    var compositeDumpRequest: CompositeDumpRequest?
    var dumpServedFromCache: Bool?

    private var cacheProbe: (@Sendable (Int, Int) -> Bool)? {
        guard !Self.frameCacheOff else { return nil }
        let cache = chainInputCache
        return { frame, gen in cache.isCached(frame: frame, generation: gen) }
    }

    func frameCacheHasRoom(forChainInputOf source: MTLTexture, downscale: DownscaleSpec?) -> Bool {
        guard !Self.frameCacheOff, videoSource != nil else { return false }
        let bytes = ChainInputCache.byteCount(width: downscale?.width ?? source.width,
                                              height: downscale?.height ?? source.height)
        return chainInputCache.hasRoom(for: bytes)
    }

    /// Called by the preview once it has copied a playback frame's chain
    /// input into a texture of its own.
    func cacheChainInput(_ texture: MTLTexture, forFrame frame: Int, commandBuffer: MTLCommandBuffer) {
        guard !Self.frameCacheOff, let source = videoSource, let out = pipelineOutput,
              out.frameIndex == frame, out.processed === processedSourceTexture,
              chainInputCache.insert(output: out, texture: texture, stamp: currentCacheStamp,
                                     commandBuffer: commandBuffer) else { return }
        if digitalEnabled, chainInputCache.count == source.totalFrames, let pipe = playbackPipeline {
            // Don't bypass Digital until even the last GPU copy succeeded.
            commandBuffer.addCompletedHandler { [weak self, weak pipe] _ in
                Task { @MainActor in
                    guard let self, let pipe, self.playbackPipeline === pipe else { return }
                    pipe.config.setCompleteCache(self.chainInputCache, stamp: self.currentCacheStamp,
                                                 frames: source.totalFrames)
                }
            }
        }
        updateCachedRanges()
    }

    private func updateCachedRanges(force: Bool = false) {
        let now = ContinuousClock.now
        guard force || cachedRangesUpdatedAt.duration(to: now) > .milliseconds(250) else { return }
        cachedRangesUpdatedAt = now
        cachedRanges = chainInputCache.cachedRanges(stamp: currentCacheStamp)
    }
    /// Dropped-frame count for the current playback run (CRT_PERF_LOG).
    @ObservationIgnored
    private(set) var playbackDropped: Int = 0

    /// Something upstream of the shader chain changed (NTSC settings or
    /// toggle, downscale, timeline): invalidate pre-baked frames everywhere
    /// — queued pipeline output, the frame cache — and pre-render again.
    private func noteChainInputEdited() {
        ntscGeneration &+= 1
        processedSourceTexture = nil
        cachedChainInput = nil
        chainInputCache.invalidateAll()
        cachedRanges = []
        pushPipelineConfig()
        schedulePrerender()
    }

    /// Keyframed NTSC settings per frame index, nil when nothing is keyed.
    private func perFrameNtscJSON() -> (@Sendable (Int) -> String?)? {
        let ev = (timelineEnabled && !timelineKeys.isEmpty) ? makeTimelineEvaluator() : nil
        let total = timelineTotalFrames
        return ev.map { e in
            { idx in
                let t = total > 1 ? Double(idx) / Double(total - 1) : 0
                return e.ntscJSON(at: t)
            }
        }
    }

    private func pushPipelineConfig() {
        guard let playbackPipeline else { return }
        playbackPipeline.config.update(enabled: ntscEnabled,
                               baseJSON: ntscStage?.settingsJSON(),
                               perFrameJSON: perFrameNtscJSON(),
                               generation: ntscGeneration,
                               digital: digitalPlayback)
    }

    /// Held while a video plays. Without it App Nap coalesces every timing
    /// mechanism in the process — Task.sleep, CVDisplayLink and CADisplayLink
    /// were all measured firing at ~13-16 Hz on an idle main thread, which
    /// capped playback regardless of pipeline throughput. latencyCritical is
    /// exactly the assertion real media apps hold during playback.
    private var playbackActivity: NSObjectProtocol?

    func togglePlayback() {
        if videoPlaying { stopPlayback(); return }
        guard let source = videoSource, !exportInProgress else { return }
        videoPlaying = true
        playbackDropped = 0
        playbackDisplayed = 0
        playbackLoops = 0
        playbackCacheHits = 0
        playbackActivity = ProcessInfo.processInfo.beginActivity(
            options: [.userInitiated, .latencyCritical],
            reason: "video playback")

        // Rotated tracks still go through the image generator (only it
        // applies preferredTransform); CRT_FORCE_SEEK_DECODE keeps the old
        // path reachable for A/B measurement.
        if source.needsPreferredTransform || Self.forceSeekDecode {
            playbackTask = legacyPlaybackTask(source: source)
            return
        }

        playbackFPS = Double(max(1, source.frameRate))
        stopPrerender()     // one producer at a time; playback fills the cache itself
        startPipeline(at: (currentFrameIndex + 1) % max(1, source.totalFrames))
        // Consumption is pull-model from the display link (see
        // consumePipelinedFrame); a nudge starts the first draw.
        markChainDirty()
    }

    private func startPipeline(at frame: Int) {
        guard let source = videoSource else { return }
        playbackPipeline?.stop()
        let cfg = PlaybackPipeline.Config(enabled: ntscEnabled,
                                          baseJSON: ntscStage?.settingsJSON(),
                                          perFrameJSON: nil,
                                          generation: ntscGeneration,
                                          digital: digitalPlayback)
        cfg.setCacheProbe(cacheProbe)
        let pipe = PlaybackPipeline(source: source, device: context.device,
                                    startFrame: frame, config: cfg, crop: activeCrop)
        playbackPipeline = pipe
        pushPipelineConfig()   // fills in the keyframe evaluator if any
        if digitalEnabled && !Self.frameCacheOff {
            cfg.setCompleteCache(chainInputCache, stamp: currentCacheStamp, frames: source.totalFrames)
        }
        pipe.start()
        pipelineScheduleBase = frame
        playbackClockStart = nil    // re-prime on the next display tick
        videoAudio?.restart()       // the sound starts again with its first frame
    }

    /// Where the consumer's schedule (re)starts, in producer-absolute frames.
    private var pipelineScheduleBase = 0

    /// Pull-model consumer, called from the MTKView's display link each
    /// refresh while a video plays. The display link is the only timer on
    /// macOS with frame-accurate wake-ups — Task.sleep on the main actor was
    /// measured waking 30-55 ms late on an otherwise idle main thread, which
    /// alone capped playback at ~16 fps. The schedule is wall-clock: the
    /// frame due *now* is shown, later frames wait, missed frames drop.
    private var playbackClockStart: ContinuousClock.Instant?
    private var playbackScheduleBase = 0
    private var playbackFPS = 24.0
    @ObservationIgnored
    private(set) var playbackDisplayed = 0
    private var playbackLogStart = ContinuousClock.now

    var isPipelinedPlayback: Bool { videoPlaying && playbackPipeline != nil }

    func consumePipelinedFrame() {
        guard videoPlaying, let pipe = playbackPipeline else { return }
        guard !exportInProgress else { stopPlayback(); return }

        // Prime: the clock starts when the first frame exists, so the
        // schedule can't run ahead of a producer that hasn't begun.
        if playbackClockStart == nil {
            guard pipe.hasOutput() else { return }
            playbackClockStart = .now
            playbackScheduleBase = pipe.firstQueuedIndex() ?? pipelineScheduleBase
            playbackDisplayed = 0
            playbackLogStart = .now
        }
        guard let clockStart = playbackClockStart else { return }

        let elapsed = clockStart.duration(to: .now)
        let secs = Double(elapsed.components.seconds)
            + Double(elapsed.components.attoseconds) / 1e18
        var schedule = playbackScheduleBase + Int(secs * playbackFPS)
        // The Digital video stage needs every frame in order, so when its
        // codec is slower than real time the producer can't catch up by
        // skipping frames: the clock waits for it, and playback slows down
        // with every frame shown. Without this the schedule ran away from
        // the producer, every frame arrived "too late", and nothing was
        // shown at all (Block colors at 640 wide, 130 ms a frame: playback
        // stood still — Finn, 2026-11-22).
        if pipe.processesEveryFrame {
            let limit = pipe.workingAbsoluteIndex() - 1
            if schedule > limit {
                playbackScheduleBase -= schedule - limit
                schedule = limit
            }
        }

        pipe.setTargetAbsoluteIndex(schedule)
        let (out, dropped) = pipe.takeReady(schedule: schedule, generation: ntscGeneration)
        playbackDropped += dropped
        guard let out else { return }

        if let prev = pipelineOutput, out.frameIndex < prev.frameIndex { playbackLoops += 1 }
        pipelineOutput = out
        suppressFrameReload = true
        currentFrameIndex = out.frameIndex
        suppressFrameReload = false
        sourceTexture = out.clean
        processedSourceTexture = out.processed
        // The producer skips NTSC for frames the cache holds (processed is
        // nil then); serve those from the cache. A miss here — evicted, or
        // a stamp mismatch — falls through to main-thread processing.
        if out.processed == nil, bakesChainInput, !Self.frameCacheOff {
            cachedChainInput = chainInputCache.lookup(frame: out.frameIndex,
                                                      stamp: currentCacheStamp)
            if cachedChainInput != nil { playbackCacheHits += 1 }
        } else {
            cachedChainInput = nil
        }
        // Playhead + keyframed shader params for this frame (librashader is
        // main-thread; NTSC is already baked).
        applyTimeline(atFrame: out.frameIndex)
        tickFrame()
        markChainDirty()
        playbackDisplayed += 1
        videoAudio?.frameShown(mediaTime: out.mediaTime)

        if Self.playLog, playbackDisplayed % 48 == 0 {
            let span = playbackLogStart.duration(to: .now)
            let s = Double(span.components.seconds)
                + Double(span.components.attoseconds) / 1e18
            fputs(String(format: "[play] displayed %.1f fps, dropped %d total, cache hits %d (%d frames, %d MB) — %@\n",
                         48.0 / max(s, 0.001), playbackDropped, playbackCacheHits,
                         chainInputCache.count, chainInputCache.bytes >> 20,
                         pipe.takeStatsLine() as NSString), stderr)
            logAudio(mediaTime: out.mediaTime)
            playbackLogStart = .now
        }
    }

    /// CRT_PERF_LOG: where the sound is against the frame just shown.
    private func logAudio(mediaTime: Double) {
        guard let audio = videoAudio else { fputs("[audio] none\n", stderr); return }
        if let off = audio.offset(fromMediaTime: mediaTime) {
            fputs(String(format: "[audio] at %.2f s, %+.0f ms from the picture\n", mediaTime, off * 1000), stderr)
        } else {
            fputs(String(format: "[audio] at %.2f s, %@\n", mediaTime,
                         audio.isSilenced ? "silent (picture slower than real time)" : "not playing"), stderr)
        }
    }

    /// Pre-pipeline path: seek + decode each frame via the image generator.
    ///
    /// Seek-decoding is usually slower than the clip's frame rate (10–14
    /// fps measured on rotated 480p and 1080p clips), so this keeps to the
    /// clock the way pipelined playback does: frames whose time has passed
    /// are skipped, and the clip — and its sound — runs at its real speed.
    /// The Digital video stage needs every frame in order, so with it on
    /// every frame is shown and playback slows instead.
    private func legacyPlaybackTask(source vs: VideoSource) -> Task<Void, Never> {
        Task { @MainActor [weak self] in
            let frameSeconds = 1.0 / Double(max(1, vs.frameRate))
            let frameDuration = Duration.seconds(frameSeconds)
            func seconds(_ d: Duration) -> Double {
                Double(d.components.seconds) + Double(d.components.attoseconds) / 1e18
            }
            // When the frame after the one on screen is due.
            var deadline = ContinuousClock.now
            // How long a frame takes to arrive, so the one asked for is the
            // one due when it does.
            var decodeSeconds = 0.0
            while let self, self.videoPlaying, !Task.isCancelled {
                guard !self.exportInProgress else { self.stopPlayback(); return }
                let everyFrame = self.digitalEnabled
                let asked = ContinuousClock.now
                var skip = 0
                if !everyFrame {
                    skip = max(0, Int((seconds(deadline.duration(to: asked)) + decodeSeconds) / frameSeconds))
                    deadline = deadline.advanced(by: frameDuration * skip)
                    self.playbackDropped += skip
                }
                let next = (self.currentFrameIndex + 1 + skip) % max(1, vs.totalFrames)
                self.suppressFrameReload = true
                self.currentFrameIndex = next
                self.suppressFrameReload = false
                do {
                    self.sourceTexture = try await vs.frame(atIndex: next, crop: self.activeCrop)
                    self.applyTimeline(atFrame: next)
                    self.tickFrame()
                    self.markChainDirty()
                    let mediaTime = vs.seconds(ofFrame: next)
                    self.videoAudio?.frameShown(mediaTime: mediaTime)
                    self.playbackDisplayed += 1
                    if Self.playLog, self.playbackDisplayed % 48 == 0 { self.logAudio(mediaTime: mediaTime) }
                } catch {
                    self.stopPlayback(); return
                }
                let now = ContinuousClock.now
                let took = seconds(asked.duration(to: now))
                decodeSeconds = decodeSeconds == 0 ? took : decodeSeconds * 0.8 + took * 0.2
                deadline = deadline.advanced(by: frameDuration)
                if deadline > now {
                    try? await Task.sleep(until: deadline, clock: .continuous)
                } else if everyFrame, now - deadline > frameDuration {
                    deadline = now
                }
            }
        }
    }

    func stopPlayback() {
        videoPlaying = false
        playbackTask?.cancel()
        playbackTask = nil
        playbackPipeline?.stop()
        playbackPipeline = nil
        playbackClockStart = nil
        videoAudio?.stop()
        if let activity = playbackActivity {
            ProcessInfo.processInfo.endActivity(activity)
            playbackActivity = nil
        }
        schedulePrerender()     // fill in whatever playback didn't reach
    }

    // MARK: - pre-render while paused (the After Effects render bar)

    /// While a video sits paused, a background producer keeps decoding and
    /// running the NTSC stage through the clip, and the results go into the
    /// frame cache — so by the time play is pressed (or after one pass), the
    /// whole loop plays with no CPU work per frame. Uses the same pipeline
    /// as playback, consumed in order instead of by schedule.
    private var prerenderPipeline: PlaybackPipeline?
    private var prerenderTask: Task<Void, Never>?
    private var prerenderDebounce: Task<Void, Never>?
    private(set) var prerenderActive = false

    /// (Re)start filling the cache shortly. Debounced: settings edits arrive
    /// per slider tick, and every one of them invalidates the cache.
    private func schedulePrerender() {
        prerenderDebounce?.cancel()
        guard !Self.frameCacheOff, videoSource != nil else { return }
        prerenderDebounce = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(400))
            guard !Task.isCancelled else { return }
            self?.startPrerender()
        }
    }

    private func startPrerender() {
        stopPrerender()
        guard !Self.frameCacheOff, let vs = videoSource, bakesChainInput,
              !videoPlaying, !exportInProgress,
              !(vs.needsPreferredTransform || Self.forceSeekDecode) else { return }
        let total = max(1, vs.totalFrames)
        guard chainInputCache.count(matching: currentCacheStamp) < total else {
            updateCachedRanges(force: true)
            return
        }
        let cfg = PlaybackPipeline.Config(enabled: ntscEnabled,
                                          baseJSON: ntscStage?.settingsJSON(),
                                          perFrameJSON: perFrameNtscJSON(),
                                          generation: ntscGeneration,
                                          digital: digitalPlayback)
        cfg.setCacheProbe(cacheProbe)
        let pipe = PlaybackPipeline(source: vs, device: context.device,
                                    startFrame: currentFrameIndex, config: cfg, crop: activeCrop)
        prerenderPipeline = pipe
        prerenderActive = true
        pipe.start()
        let started = ContinuousClock.now
        prerenderTask = Task { @MainActor [weak self] in
            var produced = 0
            while !Task.isCancelled {
                guard let self, self.prerenderPipeline === pipe else { return }
                if self.exportInProgress || self.videoPlaying {
                    self.stopPrerender(); return
                }
                guard let out = pipe.takeOldest(generation: self.ntscGeneration) else {
                    try? await Task.sleep(for: .milliseconds(10))
                    continue
                }
                if out.processed != nil,
                   !self.chainInputCache.isCached(frame: out.frameIndex, generation: self.ntscGeneration) {
                    guard self.ingestPrerendered(out) else {
                        self.finishPrerender("cache full", produced: produced, since: started)
                        return
                    }
                    produced += 1
                }
                if self.chainInputCache.count(matching: self.currentCacheStamp) >= total {
                    self.finishPrerender("complete", produced: produced, since: started)
                    return
                }
                await Task.yield()
            }
        }
    }

    /// Copy a producer frame's chain input out of pool memory into the cache.
    private func ingestPrerendered(_ out: PlaybackPipeline.Output) -> Bool {
        let spec = downscaleSpec
        guard let processed = out.processed,
              frameCacheHasRoom(forChainInputOf: processed, downscale: spec),
              let cb = context.queue.makeCommandBuffer(),
              let copy = pipeline.makeChainInputCopy(source: processed, downscale: spec,
                                                     commandBuffer: cb) else { return false }
        cb.commit()
        cb.waitUntilCompleted()     // the source slot is about to be recycled
        guard cb.status == .completed,
              chainInputCache.insert(output: out, texture: copy, stamp: currentCacheStamp) else { return false }
        updateCachedRanges()
        return true
    }

    private func finishPrerender(_ reason: String, produced: Int, since: ContinuousClock.Instant) {
        stopPrerender()
        updateCachedRanges(force: true)
        if Self.playLog {
            let d = since.duration(to: .now)
            let s = Double(d.components.seconds) + Double(d.components.attoseconds) / 1e18
            fputs(String(format: "[prerender] %@: %d frames in %.1f s — cache %d frames, %d MB\n",
                         reason as NSString, produced, s,
                         chainInputCache.count, chainInputCache.bytes >> 20), stderr)
        }
    }

    private func stopPrerender() {
        prerenderTask?.cancel()
        prerenderTask = nil
        prerenderPipeline?.stop()
        prerenderPipeline = nil
        prerenderActive = false
    }

    var videoSource: VideoSource? {
        if case .video(let v) = sourceKind { return v }
        return nil
    }

    /// Aspect ratio (width / height) of the loaded source. Used by the
    /// exporter to derive height from a chosen long edge, and by sizes that
    /// follow the picture's shape (the preview fits it from the chain input).
    var sourceAspect: CGFloat {
        if let shape = sourceShape, shape.height > 0 {
            return CGFloat(shape.width) / CGFloat(shape.height)
        }
        if let size = sourcePixelSize, size.height > 0 {
            let r = activeCrop?.rect(width: size.width, height: size.height) ?? (0, 0, size.width, size.height)
            return CGFloat(r.2) / CGFloat(max(1, r.3))
        }
        return 16.0 / 9.0
    }

    // MARK: - crop (before anything else in the chain)

    /// Crop the source to an aspect ratio before anything else sees it: the
    /// preview, the compare split, the downscale, every export and the
    /// Screen Loop all get the cropped picture.
    var cropEnabled: Bool = false { didSet { if cropEnabled != oldValue { cropChanged() } } }
    var cropRatio: SourceCrop.Ratio = .square { didSet { if cropRatio != oldValue { cropChanged() } } }
    /// Where the crop sits wherever there's room: 0 the left (top), 1 the
    /// right (bottom).
    var cropX: Double = 0.5 { didSet { if cropX != oldValue { cropChanged() } } }
    var cropY: Double = 0.5 { didSet { if cropY != oldValue { cropChanged() } } }
    /// 1: the largest crop for the ratio; more zooms in (see SourceCrop).
    var cropScale: Double = 1 { didSet { if cropScale != oldValue { cropChanged() } } }

    /// The crop in force, nil when it's off.
    var activeCrop: SourceCrop? {
        cropEnabled ? SourceCrop(ratio: cropRatio, x: cropX, y: cropY, scale: cropScale) : nil
    }

    /// Set the crop's ratio, place and scale together: one re-crop, not one
    /// per field (each re-crop of a paused clip is a decode).
    func setCrop(_ crop: SourceCrop) {
        let before = SourceCrop(ratio: cropRatio, x: cropX, y: cropY, scale: cropScale)
        guard crop != before else { return }
        batchingCrop = true
        cropRatio = crop.ratio
        cropX = crop.x
        cropY = crop.y
        cropScale = crop.scale
        batchingCrop = false
        cropChanged()
    }

    @ObservationIgnored private var batchingCrop = false

    /// A still as loaded, before cropping.
    @ObservationIgnored private var uncroppedStill: MTLTexture?

    /// The source's own size, before any crop (a video's as displayed).
    var sourcePixelSize: (width: Int, height: Int)? {
        if let tex = uncroppedStill { return (tex.width, tex.height) }
        if let vs = videoSource { return (Int(vs.displaySize.width), Int(vs.displaySize.height)) }
        return nil
    }

    /// What the crop leaves of the source, nil without a source.
    var croppedSize: (width: Int, height: Int)? {
        guard let size = sourcePixelSize else { return nil }
        guard let crop = activeCrop else { return size }
        let r = crop.rect(width: size.width, height: size.height)
        return (r.width, r.height)
    }

    private func croppedStill(_ texture: MTLTexture) -> MTLTexture {
        guard let crop = activeCrop else { return texture }
        return (try? crop.apply(to: texture, queue: context.queue)) ?? texture
    }

    /// Re-crop what's on screen, and drop everything baked from the old crop
    /// (queued playback frames, the frame cache) — they re-render.
    private func cropChanged() {
        guard !batchingCrop else { return }
        noteChainInputEdited()          // first, so a restarted pipeline starts fresh
        if let still = uncroppedStill {
            sourceTexture = croppedStill(still)
        } else if videoSource != nil {
            if videoPlaying, playbackPipeline != nil {
                startPipeline(at: currentFrameIndex)
                lastCropRestart = .now
            } else {
                reloadForCrop()
            }
        }
        markChainDirty()
    }

    /// A paused clip re-decodes its frame for a new crop one decode at a
    /// time: while one runs, further changes just ask for one more after it
    /// — and its result shows even if the crop has moved on meanwhile (a
    /// drag would otherwise discard every decode until it stopped).
    @ObservationIgnored private(set) var cropReloadRunning = false
    @ObservationIgnored private var cropReloadAgain = false

    private func reloadForCrop() {
        if cropReloadRunning { cropReloadAgain = true; return }
        cropReloadRunning = true
        Task { @MainActor in
            repeat {
                cropReloadAgain = false
                await reloadVideoFrame(keepIfCropMoved: true)
            } while cropReloadAgain
            cropReloadRunning = false
        }
    }

    // MARK: dragging the crop on the preview

    /// A drag on the preview: moving the crop (applied as it goes) or
    /// resizing it from a corner (shown as it goes, applied on release).
    enum CropDrag { case move, resize }
    private(set) var cropDrag: CropDrag?
    var cropDragging: Bool { cropDrag != nil }
    /// Where a resize would put the crop, while its corner is dragged.
    private(set) var cropResizePreview: SourceCrop?
    /// The whole source while dragging, to show what the crop leaves out
    /// (dimmed, around the picture). nil until it's decoded.
    private(set) var cropDragContext: CGImage?
    @ObservationIgnored private var cropDragContextKey: String?
    @ObservationIgnored private var lastCropRestart = ContinuousClock.now
    @ObservationIgnored private var pendingCropMove: SourceCrop?
    /// The size the preview shows the picture at, in points (set by the
    /// preview as it lays out; drags map pointer motion through it).
    @ObservationIgnored var previewDisplaySize: CGSize = .zero
    /// The preview view's own size in points: the whole preview area, with
    /// the picture centered in it at `previewDisplaySize` when not zoomed.
    @ObservationIgnored var previewViewSize: CGSize = .zero

    /// Whether the crop can be adjusted on the preview: it's on, there's a
    /// picture, and the preview isn't zoomed in.
    var cropEditable: Bool { activeCrop != nil && sourcePixelSize != nil && previewZoom <= 1.001 }

    /// Which ways the crop can move: wherever it's smaller than the picture.
    var cropRoom: (x: Bool, y: Bool) {
        guard cropEditable, let crop = activeCrop, let size = sourcePixelSize else { return (false, false) }
        let r = crop.rect(width: size.width, height: size.height)
        return (r.width < size.width, r.height < size.height)
    }

    func beginCropDrag(_ kind: CropDrag) {
        cropDrag = kind
        pendingCropMove = nil
        cropResizePreview = nil
        Task { await loadCropDragContext() }
    }

    /// Move the crop mid-drag. A still re-crops at once, a paused clip one
    /// decode at a time; a playing clip restarts its decoder for each change,
    /// so it takes one every 0.2 s and the last at the end.
    func dragCrop(to crop: SourceCrop) {
        if videoPlaying, lastCropRestart.duration(to: .now) < .milliseconds(200) {
            pendingCropMove = crop
            return
        }
        pendingCropMove = nil
        setCrop(crop)
    }

    /// Where a corner drag would resize the crop to.
    func previewCropResize(_ crop: SourceCrop) {
        cropResizePreview = crop
    }

    func endCropDrag() {
        if let crop = cropResizePreview ?? pendingCropMove { setCrop(crop) }
        pendingCropMove = nil
        cropResizePreview = nil
        cropDrag = nil
    }

    /// The uncropped picture: a still's own, or a clip's current frame
    /// (decoded once per frame).
    private func loadCropDragContext() async {
        if let still = uncroppedStill {
            let key = "still-\(ObjectIdentifier(still).hashValue)"
            guard key != cropDragContextKey else { return }
            guard let staging = makeStagingTexture(device: context.device, width: still.width, height: still.height),
                  let cb = context.queue.makeCommandBuffer(), let blit = cb.makeBlitCommandEncoder() else { return }
            blit.copy(from: still, to: staging)
            if staging.storageMode == .managed { blit.synchronize(resource: staging) }
            blit.endEncoding()
            cb.commit()
            cb.waitUntilCompleted()
            cropDragContext = try? makeCGImage(from: staging)
            cropDragContextKey = key
        } else if let vs = videoSource {
            let key = "\(ObjectIdentifier(vs).hashValue)-\(currentFrameIndex)"
            guard key != cropDragContextKey else { return }
            cropDragContextKey = key
            cropDragContext = try? await vs.cgImage(atIndex: currentFrameIndex)
        }
    }

    // MARK: - downscale

    var downscaleEnabled: Bool = true { didSet { markChainDirty(); noteChainInputEdited() } }
    /// Downscale is width-only: the horizontal resolution is chosen (or
    /// picked from a console preset), and the height follows the source's
    /// aspect ratio so any input shape works.
    var downscaleWidth: Int = 640     { didSet { markChainDirty(); noteChainInputEdited() } }
    /// Selected preset label, purely cosmetic ("Custom" when hand-edited).
    var downscalePreset: String = "VGA² (640px)"
    var downscaleMethod: DownscaleMethod = .area { didSet { markChainDirty(); noteChainInputEdited() } }

    /// Derived from the source aspect (rounded to even lines).
    var downscaleHeight: Int {
        let aspect = max(0.05, Double(sourceAspect))
        return max(16, 2 * Int((Double(downscaleWidth) / aspect / 2).rounded()))
    }

    // MARK: - view (preview-only display state)

    /// Master shader on/off toggle. When false, the preview shows the source
    /// (or downscaled source) without any CRT shader applied. Off at launch
    /// (Finn's defaults, 2026-11-17).
    var shaderEnabled: Bool = false { didSet { markChainDirty() } }

    // MARK: - glitch (simulated TV receiver — CrtCore/Receiver.swift)

    /// On by default, so the knobs are ready to turn. With every knob at its
    /// default (a healthy set, clean signal) the output is byte-identical to
    /// having the stage off — off, it isn't run at all.
    var glitchEnabled: Bool = true { didSet { markChainDirty() } }
    // Values live in an unobserved store; views observe `glitchRevision`, which an
    // edit bumps at once and timeline playback/scrubbing at most ten times a
    // second (see refreshPanels) — otherwise every row of the panel rebuilds
    // on every played frame.
    @ObservationIgnored private var glitchValuesStore: [String: Double] =
        GlitchParam.defaultValues.merging(AppState.startingVcr) { _, ours in ours }
    private var glitchRevision: Int = 0
    private(set) var glitchValues: [String: Double] {
        get { _ = glitchRevision; return glitchValuesStore }
        set { glitchValuesStore = newValue; glitchRevision &+= 1 }
    }
    var glitchSettings: GlitchSettings { GlitchSettings(values: glitchValues) }

    /// The VCR panel's switch (kept with the glitch knobs, so it is saved
    /// and keyframed with them).
    var vcrEnabled: Bool {
        get { glitchSettings.vcr }
        set { setGlitchValue(GlitchParam.vcrID, newValue ? 1 : 0) }
    }

    /// The glitch stage runs when either of its panels is on: the Glitch
    /// panel (the TV) or the VCR — keyframed on anywhere counts.
    var glitchStageActive: Bool {
        glitchEnabled || glitchSettings.vcr
            || (timelineEnabled && timelineKeys.contains { ($0.glitchValues[GlitchParam.vcrID] ?? 0) >= 0.5 })
    }

    /// What the stage runs with: the Glitch panel's knobs only while it is
    /// on (off, the TV is healthy and only the VCR acts).
    var stageGlitchSettings: GlitchSettings {
        glitchEnabled ? glitchSettings : glitchSettings.receptionHealthy
    }

    // MARK: - Digital video (a camera and codec ahead of NTSC — CrtCodec)

    /// Off by default: unlike Glitch, a codec changes the picture as soon as
    /// it runs. Switched on, it runs with the settings it has: the MiniDV
    /// tape look in a new window, at whatever the Downscale is.
    var digitalEnabled: Bool = false { didSet { markChainDirty(); noteChainInputEdited() } }
    // Values live in an unobserved store; views observe `digitalRevision`, which an
    // edit bumps at once and timeline playback/scrubbing at most ten times a
    // second (see refreshPanels) — otherwise every row of the panel rebuilds
    // on every played frame.
    @ObservationIgnored private var digitalValuesStore: [String: Double] = DigitalParam.startingValues
    private var digitalRevision: Int = 0
    private(set) var digitalValues: [String: Double] {
        get { _ = digitalRevision; return digitalValuesStore }
        set { digitalValuesStore = newValue; digitalRevision &+= 1 }
    }
    var digitalSettings: DigitalSettings { DigitalSettings(values: digitalValues) }
    /// Whether a format (or a look's settings) has been applied, so
    /// switching the stage on doesn't reset what's been chosen.
    @ObservationIgnored private var digitalFormatApplied = false
    /// The preview's codec (main thread). Playback and exports run their own.
    @ObservationIgnored private(set) lazy var digitalStage: DigitalStage = {
        let stage = DigitalStage()
        // Long re-runs from a keyframe (a knob turned on a paused clip, a
        // jump) happen off the main thread; redraw when done.
        stage.rerunsInBackground = true
        stage.onSettled = { [weak self] in self?.markChainDirty() }
        return stage
    }()
    /// A clip's earlier frames for the preview's re-runs.
    @ObservationIgnored private var digitalClipFrames: (key: String, frames: DigitalClipFrames)?

    // MARK: - Screen Loop (video feedback render — CrtCore/Howlaround.swift)

    /// The howlaround camera's knobs (the Howlaround panel).
    var howlaroundValues: [String: Double] = HowlaroundParam.defaultValues
    /// Length of a howlaround made from a still, in seconds.
    var howlaroundSeconds: Double = 5
    /// The latest draft (a short, small render of the current settings).
    var howlDraftURL: URL?
    var howlDraftImage: CGImage?
    @ObservationIgnored var howlDraftPosition = 0.0
    var howlQuickPreview = false
    @ObservationIgnored let howlCache = HowlaroundDraftCache()
    @ObservationIgnored var howlPreview: HowlaroundPreview?
    let howlDraftID = UUID().uuidString
    @ObservationIgnored var howlQuickCancel: HowlaroundCancel?
    @ObservationIgnored var howlDraftDue = ContinuousClock.now
    @ObservationIgnored var howlDebounce: Task<Void, Never>?
    @ObservationIgnored var howlDraftRequested = false
    var howlDraftWorking = false
    var howlDraftProgress: Double = 0
    var howlDraftStatus = ""
    var howlRenderWorking = false
    var howlRenderProgress: Double = 0
    var howlRenderStatus = ""
    /// The last finished render, for the panel's Open button.
    var howlLastOutput: URL?
    @ObservationIgnored var howlDraftCancel: HowlaroundCancel?
    @ObservationIgnored var howlDraftTask: Task<Void, Never>?
    @ObservationIgnored var howlDraftGeneration = 0
    /// Renders in flight — must never exceed one (shared Metal queue,
    /// librashader not thread-safe); checked by CRT_HOWL_DRAFT_CHECK.
    @ObservationIgnored var howlRenderCancel: HowlaroundCancel?
    /// The panel is showing (the preview stays paused while it is).
    @ObservationIgnored var howlPanelOpen = false
    @ObservationIgnored var howlActiveRenders = 0
    @ObservationIgnored var howlOverlapSeen = false

    // MARK: - neutral values (double-click a slider knob — NeutralValues.swift)

    /// The value a shader parameter's Reset restores: the house default for
    /// this preset, else the shader's own.
    func shaderDefault(_ p: LRShaderParam) -> Float {
        Self.appShaderDefaults[selectedPreset.id]?[p.name] ?? p.initial
    }

    func shaderNeutral(_ p: LRShaderParam) -> Double {
        (Neutral.shader[p.name] ?? .defaultValue)
            .resolve(min: Double(p.minimum), max: Double(p.maximum), default: Double(shaderDefault(p)))
    }

    func ntscNeutral(_ name: String, min lo: Double, max hi: Double) -> Double {
        let def = (ntscDefaults[name] as? NSNumber)?.doubleValue ?? lo
        return (Neutral.ntsc[name] ?? .defaultValue).resolve(min: lo, max: hi, default: def)
    }

    func setGlitchValue(_ id: String, _ value: Double) {
        glitchValues[id] = value
        glitchEdited()
    }

    /// The glitch knobs as the user last set them between keyframes, while
    /// they still are: the preview runs on them rather than on the
    /// keyframes, as every other panel's edits show until the next scrub.
    @ObservationIgnored private var glitchOffKeyEdit: [String: Double]?

    private func glitchEdited() {
        let parked = timelineKeys.contains { abs($0.t - playheadT) < parkedTolerance }
        if timelineEnabled, !suppressAutoKey, !timelineKeys.isEmpty, !parked || timelinePlaying {
            glitchOffKeyEdit = glitchValues
        }
        autoKeyIfParked()
        markChainDirty()
    }

    /// The Glitch panel's Reset: the TV's knobs back to healthy (the VCR's
    /// are left alone).
    func resetGlitch() {
        for p in GlitchParam.controls(in: .reception) { glitchValues[p.id] = p.defaultValue }
        glitchEdited()
    }

    /// The VCR panel's Reset: a new tape in a clean deck (switch left as is).
    func resetVcr() {
        for g in [GlitchParam.Group.tape, .deck] {
            for p in GlitchParam.everything(in: g) where p.kind != .seed { glitchValues[p.id] = p.defaultValue }
        }
        glitchEdited()
    }

    /// A Tape or Deck picker choice: its condition's values for `keys`.
    func applyVcrCondition(_ c: VcrCondition, keys: [String]) {
        glitchValues = c.applied(to: glitchValues, keys: keys)
        glitchEdited()
    }

    func setDigitalValue(_ id: String, _ value: Double) {
        digitalValues[id] = value
        chainInputValueEdited()
    }

    /// Fixed bitrate has no slider any more (Bitrate limit does its job):
    /// off, at every keyframe too.
    func clearFixedBitrate() {
        var keys = timelineKeys
        for i in keys.indices where keys[i].digitalValues["fixed_bitrate"] != nil {
            keys[i].digitalValues["fixed_bitrate"] = 0
        }
        timelineKeys = keys
        setDigitalValue("fixed_bitrate", 0)
    }

    func setDigitalEnabled(_ on: Bool) {
        // Switched on for the first time, the stage runs with the settings
        // it started with (`DigitalParam.startingValues`, the MiniDV tape
        // look) and leaves the Downscale alone. It used to apply the first
        // format here whenever the values matched none — which the
        // starting values never do — so the starting look was thrown away
        // for Webcam at 320 wide.
        if on { digitalFormatApplied = true }
        digitalEnabled = on
    }

    /// A format's settings, and its resolution as the Downscale's.
    func applyDigitalFormat(_ f: DigitalFormat) {
        digitalValues = DigitalParam.defaultValues.merging(f.values) { _, new in new }
        digitalFormatApplied = true
        downscaleEnabled = true
        downscaleWidth = f.width
        downscalePreset = "\(f.name) (\(f.width)px)"
        autoKeyIfParked()
        markChainDirty()
        noteChainInputEdited()
    }

    /// The format the current settings and resolution are, if any.
    var digitalFormat: DigitalFormat? {
        guard downscaleEnabled else { return nil }
        return DigitalFormat.matching(values: digitalValues, width: downscaleWidth)
    }

    /// The frame number the Digital stage gets for what's on screen: a
    /// clip's own, the timeline's on a still, else the Animate counter.
    var digitalFrameIndex: Int {
        if videoSource != nil { return currentFrameIndex }
        if timelineEnabled { return Int((playheadT * Double(max(1, timelineTotalFrames - 1))).rounded()) }
        return frameCounter
    }

    /// The clip's frame rate, or the timeline's for a still.
    var digitalSourceFPS: Double {
        if let vs = videoSource { return Double(max(1, vs.frameRate)) }
        return Double(max(1, timelineFPS))
    }

    /// The Bitrate limit in real terms for the picture on screen ("≈ 163
    /// kbps at 320 × 240, 15 fps"); nil when it's off or nothing is open.
    var digitalBitrateLabel: String? {
        guard let size = croppedSize else { return nil }
        let capture = DigitalFrameInput.captureSize(width: size.width, height: size.height, downscale: downscaleSpec)
        return digitalSettings.bitrateLabel(width: capture.width, height: capture.height, sourceFPS: digitalSourceFPS)
    }

    /// How the Digital knobs vary over the timeline, by frame (a still's
    /// export wraps around it pass after pass). nil without keyframes.
    var digitalHistory: DigitalHistory? {
        guard timelineEnabled, !timelineKeys.isEmpty, let ev = makeTimelineEvaluator() else { return nil }
        let total = timelineTotalFrames
        let base = digitalValues
        var hasher = Hasher()
        hasher.combine(ntscGeneration)
        hasher.combine(total)
        // The base only matters for keyframes saved without the stage's
        // values; hashing it otherwise would restart the stream every time
        // the playhead applies keyed values.
        if timelineKeys.contains(where: { $0.digitalValues.isEmpty }) {
            for k in base.keys.sorted() { hasher.combine(k); hasher.combine(base[k]) }
        }
        return DigitalHistory(id: hasher.finalize()) { n in
            let i = ((n % total) + total) % total
            let t = total > 1 ? Double(i) / Double(total - 1) : 0
            return ev.digitalSettings(at: t, base: base)
        }
    }

    /// The stage's input for the frame on screen, nil when it's off.
    func previewDigitalFrame(width: Int, height: Int) -> (stage: DigitalStage, input: DigitalFrameInput)? {
        guard digitalEnabled else { return nil }
        var earlier: DigitalFrameVisitor?
        var makeEarlier: (() -> DigitalFrameVisitor?)?
        var clip: Int?
        if let vs = videoSource {
            let key = "\(ObjectIdentifier(vs).hashValue)-\(String(describing: activeCrop))"
            if digitalClipFrames?.key != key {
                digitalClipFrames = (key, DigitalClipFrames(source: vs, crop: activeCrop))
            }
            earlier = digitalClipFrames?.frames.visitor
            let crop = activeCrop
            makeEarlier = { DigitalClipFrames(source: vs, crop: crop).visitor }
            clip = key.hashValue
        }
        let input = DigitalFrameInput(
            frameIndex: digitalFrameIndex,
            captureSize: DigitalFrameInput.captureSize(width: width, height: height, downscale: downscaleSpec),
            sourceFPS: digitalSourceFPS, settings: digitalSettings, history: digitalHistory,
            earlier: earlier, makeEarlier: makeEarlier, source: clip)
        return (digitalStage, input)
    }

    /// For exports: the settings and their keyframes, nil when off.
    var digitalExport: DigitalExport? {
        digitalEnabled ? DigitalExport(settings: digitalSettings, history: digitalHistory) : nil
    }

    /// For playback's producer, nil when off.
    private var digitalPlayback: PlaybackPipeline.Digital? {
        guard digitalEnabled else { return nil }
        return .init(settings: digitalSettings, history: digitalHistory,
                     downscale: downscaleSpec, sourceFPS: digitalSourceFPS)
    }

    /// Whether anything runs ahead of the downscale (and so whether there's
    /// a baked chain input to cache).
    var bakesChainInput: Bool { (ntscEnabled && ntscStage != nil) || digitalEnabled }

    /// The preview's receiver. Exports run their own from time zero; PNG
    /// export reuses this one so a still is exactly what's on screen.
    @ObservationIgnored private(set) lazy var glitchRenderer: GlitchRenderer? = {
        let r = try? GlitchRenderer(context: context)
        // Long exact re-runs (a VCR knob turned on a paused clip a minute
        // in, a far scrub) happen off the main thread; redraw when done.
        r?.rerunsInBackground = true
        r?.onSettled = { [weak self] in self?.markChainDirty() }
        return r
    }()

    var vcrClip: VcrClipFrame? {
        guard let source = videoSource, glitchSettings.vcr,
              glitchSettings.flag("both_fields") || glitchSettings.flag("recording_start") else { return nil }
        return VcrClipFrame(source: source, index: currentFrameIndex, crop: activeCrop,
                            downscale: downscaleSpec, generation: ntscGeneration,
                            digital: digitalExport, cached: { [weak self] index in
            guard let self, !Self.frameCacheOff, self.bakesChainInput else { return nil }
            return self.chainInputCache.lookup(frame: index, stamp: self.currentCacheStamp)
        }) { [weak self] index in
            guard let self, self.ntscEnabled else { return nil }
            return self.perFrameNtscJSON()?(index) ?? self.ntscStage?.settingsJSON()
        }
    }

    /// The receiver's clock for the frame on screen: a video's own time, the
    /// timeline's playhead on a still, or wall-clock time while Animate runs
    /// on a still without a timeline. Exports use the same mapping.
    var glitchTime: Double {
        if let vs = videoSource { return Double(currentFrameIndex) / Double(max(1, vs.frameRate)) }
        if timelineEnabled {
            let frame = (playheadT * Double(max(1, timelineTotalFrames - 1))).rounded()
            return frame / Double(max(1, timelineFPS))
        }
        return animateClock
    }

    // Per-frame bookkeeping: kept out of observation so it never
    // invalidates views.
    @ObservationIgnored private(set) var animateClock: Double = 0
    @ObservationIgnored private var animateClockLast: ContinuousClock.Instant?

    /// Called each preview draw. Steps are capped so a stall doesn't read as
    /// a jump (which would re-simulate instead of continuing).
    func advanceAnimateClock(running: Bool) {
        let now = ContinuousClock.now
        defer { animateClockLast = running ? now : nil }
        guard running, let last = animateClockLast else { return }
        let d = last.duration(to: now)
        let secs = Double(d.components.seconds) + Double(d.components.attoseconds) / 1e18
        animateClock += min(0.1, max(0, secs))
    }

    /// Frame duration of the glitch clock's frame grid.
    private var glitchFrameRate: Double {
        if let vs = videoSource { return Double(max(1, vs.frameRate)) }
        return Double(max(1, timelineFPS))
    }

    /// How the glitch knobs vary over the timeline, so a seek re-simulates
    /// the history an export would have run through. nil without keyframes.
    var glitchHistory: GlitchHistory? {
        guard timelineEnabled, !timelineKeys.isEmpty, glitchOffKeyEdit != glitchValues,
              let ev = makeTimelineEvaluator() else { return nil }
        let fps = glitchFrameRate
        let total = timelineTotalFrames
        let base = glitchValues
        let receptionOn = glitchEnabled
        // Receiver-only key edits keep the Digital/NTSC input cache, but
        // must still invalidate this receiver's simulation checkpoints.
        var hasher = Hasher()
        hasher.combine(ntscGeneration)
        hasher.combine(glitchTimelineGeneration)
        hasher.combine(total)
        // As digitalHistory: the base only matters for keyframes saved
        // without glitch values. Hashing it otherwise gave every playhead
        // position a new id (the playhead writes keyed values into the
        // base), so each scrub step re-ran the receiver from time zero.
        if timelineKeys.contains(where: { $0.glitchValues.isEmpty }) {
            for k in base.keys.sorted() { hasher.combine(k); hasher.combine(base[k]) }
        }
        hasher.combine(receptionOn)
        return GlitchHistory(frameDuration: 1 / fps, id: hasher.finalize()) { t in
            let frame = (t * fps).rounded()
            let nt = total > 1 ? min(1, max(0, frame / Double(total - 1))) : 0
            return ev.glitchSettings(at: nt, base: base, receptionOn: receptionOn)
        }
    }

    /// Compare mode: split the preview with a draggable vertical line —
    /// shader-on on one side, shader-off on the other.
    /// Chain-dirty: toggling on must populate the secondary target.
    var compareEnabled: Bool = false { didSet { markChainDirty() } }
    /// Normalized x-position of the compare line, 0..1.
    var compareLineX: Float = 0.5 { didSet { markViewDirty() } }

    /// The CRT render is fixed. Integer scale changes only its presentation.
    var integerScale: Bool = true { didSet { markViewDirty() } }

    /// Shared with the palette so its percentage also follows a resize.
    var previewScaling: PreviewScaling?
    var previewZoom: Float {
        guard let plan = previewScaling else { return zoom }
        return PreviewGeometry.picture(plan: plan, integerScale: integerScale, zoom: zoom).zoom
    }

    /// Keep the continuous request so small wheel deltas can accumulate
    /// between integer stops. Interactions use the zoom actually shown.
    var zoom: Float = 1.0 {
        didSet {
            if previewZoom <= 1.0 { panX = 0; panY = 0 } else { clampPan() }
            markViewDirty()
        }
    }
    /// Pan offset in normalized image space (clamped so panning can't show
    /// letterbox while there's picture to show at the current zoom).
    var panX: Float = 0.0 { didSet { markViewDirty() } }
    var panY: Float = 0.0 { didSet { markViewDirty() } }

    func resetView() {
        zoom = 1.0
        panX = 0
        panY = 0
    }

    /// Keep the pan where no letterbox shows while there's picture to show
    /// (zooming out, or a bigger window, shrinks how far it may go).
    func clampPan() {
        let picture = previewDisplaySize, view = previewViewSize
        guard picture.width > 0, picture.height > 0 else { return }
        let limitX = PreviewGeometry.panLimit(zoom: previewZoom, viewExtent: Double(view.width),
                                              pictureExtent: Double(picture.width))
        let limitY = PreviewGeometry.panLimit(zoom: previewZoom, viewExtent: Double(view.height),
                                              pictureExtent: Double(picture.height))
        let x = max(-limitX, min(limitX, panX)), y = max(-limitY, min(limitY, panY))
        if x != panX { panX = x }
        if y != panY { panY = y }
    }

    // MARK: - timeline (keyframe animation, image sources → video)

    /// Timeline mode: animate parameters over time and render the result as
    /// video. On a still the length is ours to choose; on a video the clip
    /// supplies it, and the playhead IS the video position — one time axis,
    /// not two disagreeing scrubbers.
    var timelineEnabled: Bool = false {
        didSet {
            if !timelineEnabled { stopTimelinePreview() }
            noteChainInputEdited()
        }
    }
    @ObservationIgnored private var glitchTimelineGeneration = 0
    var timelineKeys: [Keyframe] = [] {
        didSet {
            if !timelineKeys.elementsEqual(oldValue, by: { $0.hasSameChainInput(as: $1) }) {
                noteChainInputEdited()
            } else {
                if !timelineKeys.elementsEqual(oldValue, by: { $0.glitchValues == $1.glitchValues }) {
                    glitchTimelineGeneration &+= 1
                }
                // Editing a key redraws the current video picture from its
                // clean source with frameCounter. Playback uses frameIndex + 1,
                // which can differ after a seek, drop or wrap. Keep the RAM
                // cache for subsequent frames, but preserve that edit redraw.
                if videoSource != nil {
                    processedSourceTexture = nil
                    cachedChainInput = nil
                }
            }
        }
    }
    /// Output length in seconds. Keyframe times are normalized (0…1), so
    /// changing the duration stretches the whole animation proportionally.
    var timelineDuration: Double = 5.0 { didSet { noteChainInputEdited() } }
    var timelineFPS: Int = 30 { didSet { noteChainInputEdited() } }
    /// Playhead position, normalized 0…1.
    private(set) var playheadT: Double = 0
    private(set) var timelinePlaying = false
    private var timelinePreviewTask: Task<Void, Never>?

    var isImageSource: Bool {
        if case .image = sourceKind { return true }
        return false
    }

    /// Resolution the shader actually renders from.
    var chainInputSize: (width: Int, height: Int) {
        ScanlineGrid.chainInputSize(width: sourceShape?.width ?? 0,
                                    height: sourceShape?.height ?? 0,
                                    downscale: downscaleSpec)
    }

    /// Frames the timeline spans. A video's own frames, or the chosen
    /// duration × frame rate for a still.
    /// A still's timeline limits, shared by Open Look and the CLI/MCP
    /// settings. Look files are hand-editable; a huge duration overflows
    /// `timelineTotalFrames`.
    static let timelineDurationRange = 0.1...600.0
    static let timelineFPSRange = 1...120
    static func clampedTimelineDuration(_ d: Double) -> Double {
        min(timelineDurationRange.upperBound, max(timelineDurationRange.lowerBound, d))
    }
    static func clampedTimelineFPS(_ f: Int) -> Int {
        min(timelineFPSRange.upperBound, max(timelineFPSRange.lowerBound, f))
    }

    var timelineTotalFrames: Int {
        if let vs = videoSource { return max(1, vs.totalFrames) }
        return max(1, Int((timelineDuration * Double(timelineFPS)).rounded()))
    }

    /// Length in seconds — the clip's for a video, the chosen one otherwise.
    var effectiveTimelineDuration: Double {
        if let vs = videoSource {
            return Double(vs.totalFrames) / Double(max(1, vs.frameRate))
        }
        return timelineDuration
    }

    /// Frame rate the timeline runs at (a video's own; ours for a still).
    var effectiveTimelineFPS: Int {
        if let vs = videoSource { return max(1, Int(Double(vs.frameRate).rounded())) }
        return timelineFPS
    }

    /// Timelines are available for stills and video alike.
    var timelineAvailable: Bool { sourceKind != nil }

    /// Normalized position of a video frame.
    private func normalizedTime(forFrame index: Int) -> Double {
        let last = max(1, timelineTotalFrames - 1)
        return min(1, max(0, Double(index) / Double(last)))
    }

    /// How close the playhead must be to a keyframe to count as parked on it.
    /// A still can land exactly; video time is quantized to frames, so half a
    /// frame is as close as it gets.
    private var parkedTolerance: Double {
        guard videoSource != nil else { return 1e-6 }
        return 0.5 / Double(max(1, timelineTotalFrames - 1))
    }

    /// Value-captured evaluator for scrubbing and export. nil when there are
    /// no keyframes.
    func makeTimelineEvaluator() -> TimelineEvaluator? {
        var meta: [String: TimelineEvaluator.ShaderMeta] = [:]
        for p in paramDescriptors {
            meta[p.name] = .init(minimum: p.minimum, maximum: p.maximum, step: p.step)
        }
        var interp: [String: TimelineEvaluator.NtscInterp] = [:]
        func walk(_ settings: [NtscSetting]) {
            for s in settings {
                switch s.kind {
                case .boolean, .enumeration: interp[s.name] = .hold
                case .int:                   interp[s.name] = .lerpInt
                case .percentage, .float:    interp[s.name] = .lerp
                case .group(let children):   walk(children)
                // Presentation-only grouping: recurse, or its children drop
                // out of keyframe interpolation entirely.
                case .section(let children): walk(children)
                }
            }
        }
        walk(ntscDescriptors)
        return TimelineEvaluator(keys: timelineKeys, shaderMeta: meta, ntscInterp: interp)
    }

    /// Snapshot the current whole state into a keyframe at the playhead.
    /// Replaces an existing key sitting (nearly) on the playhead — that's
    /// the only way values are ever keyed; scrubbing and slider edits never
    /// auto-key.
    /// Move the playhead to a video frame and apply the animation there,
    /// without seeking (the caller already has the frame).
    private func applyTimeline(atFrame index: Int) {
        playheadT = normalizedTime(forFrame: index)
        guard timelineEnabled, let ev = makeTimelineEvaluator() else { return }
        applyTimelineValues(ev, at: playheadT)
    }

    /// The keyed values at `t`, into the render state at once and into the
    /// panels at most ten times a second: playback and scrubbing apply them
    /// every frame, and a panel rebuilding all its rows that often is what
    /// stalled the window. Only changed shader parameters go to the chain.
    private func applyTimelineValues(_ ev: TimelineEvaluator, at t: Double) {
        let previousSuppress = suppressAutoKey
        suppressAutoKey = true
        defer { suppressAutoKey = previousSuppress }
        let shader = paramValuesStore.merging(ev.shaderParams(at: t)) { _, new in new }
        for (name, value) in shader where paramValuesStore[name] != value { applyOne(name, value) }
        paramValuesStore = shader
        ntscValuesStore = ev.ntscValues(at: t)
        pushNtscSettings()
        if glitchOffKeyEdit != nil { glitchOffKeyEdit = nil }
        let glitch = ev.glitchValues(at: t)
        if !glitch.isEmpty { glitchValuesStore.merge(glitch) { _, new in new } }
        let digital = ev.digitalValues(at: t)
        if !digital.isEmpty { digitalValuesStore.merge(digital) { _, new in new } }
        markChainDirty()
        schedulePanelRefresh()
    }

    static let panelRefreshInterval = Duration.milliseconds(100)
    @ObservationIgnored private var panelRefreshPending = false
    @ObservationIgnored private var lastPanelRefresh = ContinuousClock.now

    private func schedulePanelRefresh() {
        guard !panelRefreshPending else { return }
        let since = lastPanelRefresh.duration(to: .now)
        if since >= Self.panelRefreshInterval { refreshPanels(); return }
        panelRefreshPending = true
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: Self.panelRefreshInterval - since)
            self?.refreshPanels()
        }
    }

    private func refreshPanels() {
        panelRefreshPending = false
        lastPanelRefresh = .now
        paramRevision &+= 1
        ntscRevision &+= 1
        glitchRevision &+= 1
        digitalRevision &+= 1
    }

    /// Keep the playhead in step when the transport moves the frame by other
    /// means (scrubber, arrow keys, load).
    func syncPlayheadToCurrentFrame() {
        guard videoSource != nil else { return }
        applyTimeline(atFrame: currentFrameIndex)
    }

    func setKeyframeAtPlayhead() {
        glitchOffKeyEdit = nil
        let snapshot = Keyframe(t: playheadT,
                                shaderParams: paramValues,
                                ntscValues: ntscValues,
                                glitchValues: glitchValues,
                                digitalValues: digitalValues)
        if let i = timelineKeys.firstIndex(where: { abs($0.t - playheadT) < max(0.005, parkedTolerance) }) {
            var k = timelineKeys[i]
            k.shaderParams = snapshot.shaderParams
            k.ntscValues = snapshot.ntscValues
            k.glitchValues = snapshot.glitchValues
            k.digitalValues = snapshot.digitalValues
            timelineKeys[i] = k
        } else {
            timelineKeys = (timelineKeys + [snapshot]).sorted { $0.t < $1.t }
        }
    }

    func deleteKeyframe(id: UUID) {
        timelineKeys.removeAll { $0.id == id }
    }

    func setKeyframeEasing(id: UUID, _ easing: KeyEasing) {
        guard let i = timelineKeys.firstIndex(where: { $0.id == id }) else { return }
        timelineKeys[i].easing = easing
    }

    func moveKeyframe(id: UUID, to t: Double) {
        guard let i = timelineKeys.firstIndex(where: { $0.id == id }) else { return }
        var keys = timelineKeys
        keys[i].t = min(1, max(0, t))
        timelineKeys = keys.sorted { $0.t < $1.t }
    }

    /// Move the playhead and apply the interpolated state to the live
    /// controls (sliders follow, like scrubbing in an NLE).
    func scrubTimeline(to t: Double) {
        var target = min(1, max(0, t))
        // Magnetic playhead: land exactly on a nearby keyframe (~5px) so the
        // applied values are that keyframe's own — which is also what makes
        // it editable in place (see autoKeyIfParked).
        if let near = timelineKeys.min(by: { abs($0.t - target) < abs($1.t - target) }),
           abs(near.t - target) < 0.004 {
            target = near.t
        }
        // On a video the playhead and the transport are the same thing:
        // moving it seeks the clip, and time quantizes to whole frames.
        if let vs = videoSource {
            let frame = Int((target * Double(max(1, vs.totalFrames - 1))).rounded())
            target = normalizedTime(forFrame: frame)
            if frame != currentFrameIndex { currentFrameIndex = frame }
        }
        playheadT = target
        guard timelineEnabled, let ev = makeTimelineEvaluator() else { return }
        // Applying interpolated values must never look like a user edit.
        applyTimelineValues(ev, at: playheadT)
    }

    // MARK: - auto-keying

    /// True while parameter writes come from the app (scrubbing, preset
    /// load, chain reload) rather than from the user turning a knob.
    private var suppressAutoKey = false

    private func withAutoKeySuppressed(_ body: () -> Void) {
        let previous = suppressAutoKey
        suppressAutoKey = true
        body()
        suppressAutoKey = previous
    }

    /// When the playhead sits exactly on a keyframe, editing any parameter
    /// rewrites that keyframe — the After Effects / Premiere behavior, so
    /// tweaking a look you've jumped to doesn't silently get discarded on
    /// the next scrub. Only ever fires for user edits, and only for an
    /// exact hit: at any other time the live values are interpolated, and
    /// baking those into a keyframe would drag it toward its neighbor.
    private func autoKeyIfParked() {
        guard timelineEnabled, !suppressAutoKey, !timelinePlaying, !exportInProgress else { return }
        guard let i = timelineKeys.firstIndex(where: { abs($0.t - playheadT) < parkedTolerance })
        else { return }
        var key = timelineKeys[i]
        key.shaderParams = paramValues
        key.ntscValues = ntscValues
        key.glitchValues = glitchValues
        key.digitalValues = digitalValues
        timelineKeys[i] = key
    }

    /// An auto-key write can already have discarded the previous inputs.
    /// Only schedule the pre-render once per change, including off-key edits.
    private func chainInputValueEdited() {
        let generation = ntscGeneration
        autoKeyIfParked()
        if generation == ntscGeneration { noteChainInputEdited() }
        markChainDirty()
    }

    // MARK: - Space: play/pause on the timeline

    @ObservationIgnored private var keyMonitor: Any?
    /// Set by the preview when a held Space was used to pan, so releasing it
    /// doesn't also toggle playback.
    @ObservationIgnored var spacePanned = false
    @ObservationIgnored private var spaceDecidesOnRelease = false

    /// Space toggles play/pause while the timeline is showing, as in an NLE.
    /// It also pans the zoomed preview while held, so: zoomed out, a press
    /// toggles at once; zoomed in, a tap toggles on release and a hold that
    /// dragged doesn't. Typing in a text field is left alone.
    func installKeyMonitor() {
        guard keyMonitor == nil else { return }
        keyMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp]) { [weak self] event in
            guard let self, event.keyCode == 49,
                  event.modifierFlags.intersection([.command, .option, .control, .shift]).isEmpty,
                  self.timelineEnabled, self.timelineAvailable, !self.exportInProgress
            else { return event }
            if let editor = NSApp.keyWindow?.firstResponder as? NSTextView, editor.isEditable {
                return event
            }
            if event.type == .keyDown {
                if event.isARepeat { return self.spaceDecidesOnRelease ? event : nil }
                self.spacePanned = false
                if self.previewZoom > 1.001 {
                    self.spaceDecidesOnRelease = true
                    return event                  // the preview may pan with it
                }
                self.spaceDecidesOnRelease = false
                self.toggleTimelinePreview()
                return nil
            }
            // keyUp
            if self.spaceDecidesOnRelease {
                self.spaceDecidesOnRelease = false
                if !self.spacePanned { self.toggleTimelinePreview() }
                return event                      // the preview ends its pan
            }
            return nil
        }
    }

    func toggleTimelinePreview() {
        // A video plays through its own transport; the timeline just follows.
        if videoSource != nil { togglePlayback(); return }
        if timelinePlaying { stopTimelinePreview(); return }
        guard timelineEnabled, isImageSource, !exportInProgress else { return }
        timelinePlaying = true
        timelinePreviewTask = Task { @MainActor [weak self] in
            while let self, self.timelinePlaying, !Task.isCancelled {
                guard !self.exportInProgress else { self.stopTimelinePreview(); return }
                let start = ContinuousClock.now
                let dt = 1.0 / Double(self.timelineTotalFrames)
                var next = self.playheadT + dt
                if next > 1 { next = 0 }        // loop, like video playback
                self.scrubTimeline(to: next)
                self.tickFrame()                // VHS noise advances too
                self.markChainDirty()
                let frameDuration = Duration.seconds(1.0 / Double(max(1, self.timelineFPS)))
                let elapsed = start.duration(to: .now)
                if elapsed < frameDuration {
                    try? await Task.sleep(for: frameDuration - elapsed)
                }
            }
        }
    }

    func stopTimelinePreview() {
        timelinePlaying = false
        timelinePreviewTask?.cancel()
        timelinePreviewTask = nil
    }

    // MARK: - VHS / ntsc-rs stage

    /// nil when the ntscrs-capi dylib wasn't found/loaded.
    private(set) var ntscStage: NtscStage?
    private(set) var ntscDescriptors: [NtscSetting] = []
    private(set) var ntscDefaults: [String: Any] = [:]
    /// Flat values in ntsc-rs preset-JSON form (includes "version").
    // Values live in an unobserved store; views observe `ntscRevision`, which an
    // edit bumps at once and timeline playback/scrubbing at most ten times a
    // second (see refreshPanels) — otherwise every row of the panel rebuilds
    // on every played frame.
    @ObservationIgnored private var ntscValuesStore: [String: Any] = [:]
    private var ntscRevision: Int = 0
    private(set) var ntscValues: [String: Any] {
        get { _ = ntscRevision; return ntscValuesStore }
        set { ntscValuesStore = newValue; ntscRevision &+= 1 }
    }
    var ntscEnabled: Bool = true {
        didSet { noteChainInputEdited(); markChainDirty() }
    }
    private(set) var ntscError: String?

    var ntscAvailable: Bool { ntscStage != nil }

    func setNtscValue(_ name: String, _ value: Any) {
        ntscValues[name] = value
        pushNtscSettings()
        chainInputValueEdited()
    }

    func ntscBool(_ name: String) -> Bool {
        (ntscValues[name] as? Bool) ?? ((ntscValues[name] as? NSNumber)?.boolValue ?? false)
    }

    func ntscNumber(_ name: String) -> Double {
        (ntscValues[name] as? NSNumber)?.doubleValue ?? 0
    }

    func resetNtsc() {
        ntscValues = ntscDefaults
        pushNtscSettings()
        chainInputValueEdited()
    }

    /// Replace the whole VHS settings dict at once (timeline scrub/load).
    func applyNtscValues(_ values: [String: Any]) {
        ntscValues = values
        pushNtscSettings()
        markChainDirty()
    }

    private func pushNtscSettings() {
        guard let stage = ntscStage,
              let data = try? JSONSerialization.data(withJSONObject: ntscValues),
              let json = String(data: data, encoding: .utf8) else { return }
        do {
            try stage.setSettingsJSON(json)
            ntscError = nil
        } catch {
            ntscError = error.localizedDescription
        }
    }

    /// The VCR the app starts with (the VCR panel's Reset is still a new
    /// tape in a clean deck). Keep the EP tape and flaws of the November
    /// look, starting on the original recording (one VCR pass).
    static let startingVcr: [String: Double] = GlitchSettings.upgraded([
        GlitchParam.vcrID: 1,
        "tape_speed": 2, "tape_generation": 0,
        "tape_wear": 0.1523092064065363, "tape_dropouts": 0.39689082029664796,
        "tape_scratches": 0.5487225506756757, "tape_creases": 0.2496018770036929,
        "tape_edge_damage": 0.062112894144144136, "tape_mold": 0.14560458896396397,
        "head_wear": 0.07301008968609865, "head_switch": 6.000563063063063,
        "back_tension": 0.7709740990990992,
    ], lookVersion: 2)   // (his file is a version 2 look: its knobs as 0.27.0 read them)

    /// The app's house VHS look, overlaid on ntsc-rs library defaults —
    /// Finn's dialed-in settings (2026-07-18; revised 2026-10-02 to match the
    /// look he saved as defaults.json, and 2026-11-17 to his "new defaults",
    /// which leave ntsc-rs's own VHS, head switching and tracking noise to
    /// the VCR stage; values exact). Reset returns here.
    private static let appNtscDefaults: [String: Any] = [
        "filter_type": 1,                       // Butterworth (sharper)
        "composite_preemphasis": 0,
        "composite_noise_intensity": 0.1591702707237563,
        "composite_noise_frequency": 0.28247526709401705,
        "composite_noise_detail": 1,
        "vhs_settings": false,
        "head_switching": false,
        "tracking_noise": false,
        "snow_intensity": 0,
        "video_scanline_phase_shift_offset": 3,
        "luma_smear": 0.6692,
        // Offset must stay below height or the switch band leaves the frame
        // and the whole effect goes dead (measured: literally zero output
        // change with 6/18).
        "head_switching_height": 8,
        "head_switching_offset": 3,
        "head_switching_horizontal_shift": 41.57,
        "head_switching_mid_line_jitter": 0.181,
        "tracking_noise_height": 63,
        "ringing_power": 5.674,
        "ringing_scale": 4.935,
        "luma_noise_intensity": 0.153,
        "chroma_noise_intensity": 0.13054193376068376,
        "chroma_noise_frequency": 0.0777,
        "chroma_phase_error": 0.016,
        "chroma_phase_noise_intensity": 0.06609468482905982,
        "chroma_delay_horizontal": 1.7279639582876793,
        "chroma_delay_vertical": 2,
        "vhs_chroma_loss": 0.003639155982905983,
        "vhs_edge_wave": 0.34226190476190477,
        "vhs_tape_speed": 3,                    // EP (extended play)
        // Scale artifacts with the input resolution: these effects are sized
        // in signal lines/pixels, and at 1080p+ inputs they're proportionally
        // tiny (and then further diluted by the downscale) without this.
        "scale_with_video_size": true,
        // Below 1.0 the whole signal stage lands lighter — the house look
        // was too aggressive out of the box.
        "bandwidth_scale": 0.3,                 // Horizontal scale
        "vertical_scale": 0.3,
    ]

    /// House shader tweaks per preset (vs the shaders' declared defaults).
    static let appShaderDefaults: [String: [String: Float]] = [
        "glow_gauss": ["BOOST": 1.1, "GLOW_ROLLOFF": 2.4, "BLOOM_STRENGTH": 0.1],
        "glow_lanczos": ["BOOST": 1.1, "GLOW_ROLLOFF": 2.4, "BLOOM_STRENGTH": 0.1],
    ]

    private func setUpNtsc() {
        guard let stage = NtscStage() else { return }
        ntscStage = stage
        if let descJSON = NtscStage.descriptorsJSON() {
            ntscDescriptors = NtscSetting.parse(descriptorsJSON: descJSON)
        }
        if let json = stage.settingsJSON(),
           let data = json.data(using: .utf8),
           var dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
            dict.merge(Self.appNtscDefaults) { _, ours in ours }
            ntscDefaults = dict
            ntscValues = dict
            pushNtscSettings()
        }
    }

    // MARK: - shader

    var selectedPreset: PresetEntry =
        Presets.all.first { $0.id == "glow_gauss" } ?? Presets.all[0] {
        didSet {
            if selectedPreset != oldValue {
                // Stash the outgoing preset's slider values so we can restore
                // them if the user comes back to it.
                savedParamValues[oldValue.id] = paramValues
                reloadChain()
            }
        }
    }
    private(set) var chain: LRShaderChain?
    private(set) var chainError: String?
    private(set) var paramDescriptors: [LRShaderParam] = []
    // Values live in an unobserved store; views observe `paramRevision`, which an
    // edit bumps at once and timeline playback/scrubbing at most ten times a
    // second (see refreshPanels) — otherwise every row of the panel rebuilds
    // on every played frame.
    @ObservationIgnored private var paramValuesStore: [String: Float] = [:]
    private var paramRevision: Int = 0
    private(set) var paramValues: [String: Float] {
        get { _ = paramRevision; return paramValuesStore }
        set { paramValuesStore = newValue; paramRevision &+= 1 }
    }

    /// Compiled chains kept around so flipping back to a preset is instant.
    /// librashader's Metal runtime does not use the on-disk shader cache, so
    /// each `mtl_filter_chain_create` recompiles every pass — for crt-royale
    /// that's >1 second. Holding the chains in memory turns preset switching
    /// into a no-op after the first visit.
    private var chainCache: [String: LRShaderChain] = [:]
    /// Per-preset parameter values, so each preset remembers its own slider state.
    private var savedParamValues: [String: [String: Float]] = [:]

    // MARK: - render triggers

    /// Bumped when shaded pixels change (source, preset, params, downscale,
    /// shader/compare toggles) — the filter chain must re-run.
    private(set) var chainTick: Int = 0
    /// Bumped on presentation-only changes (zoom, pan, compare line) — the
    /// preview only needs to re-composite its cached chain output.
    private(set) var viewTick: Int = 0

    func markChainDirty() { chainTick &+= 1 }
    func markViewDirty() { viewTick &+= 1 }

    // MARK: - frame counter (some shaders animate by frame number)

    /// Run the preview continuously, advancing the frame counter each draw,
    /// so frame-count-dependent parameters (interlacing, animated NTSC
    /// artifacts) are visible. Off = on-demand rendering, zero idle GPU cost.
    var animatePreview: Bool = true { didSet { markChainDirty() } }

    // MARK: - export settings/state (toolbar popover)

    var exportLongEdge: Int = 1920
    var exportFormat: ExportFormat = .h264
    /// GIF gets its own size and frame rate: it's a 256-color, poorly
    /// compressing format, so the sizes that work for MP4 produce files
    /// nothing will accept (a 1080px 5s 30fps GIF of VHS noise is ~30 MB).
    var gifWidth: Int = 480
    var gifFPS: Int = 12
    /// Round the export size to a whole multiple of the chain input, so
    /// every source line gets the same number of output rows (no scanline
    /// banding). Off = keep the exact size asked for; the exporters then
    /// supersample instead.
    var snapExportToScanlineGrid: Bool = false
    var exportQuality: ExportQuality = .high
    /// How many times an exported video plays through. 1 = once. Written as
    /// repeated passes so the file is genuinely longer — for places that
    /// don't loop video on playback.
    var exportLoopCount: Int = 1
    var exportStatus: String = ""
    var exportProgress: Double = 0
    var exportWorking: Bool = false

    // MARK: export settings — one builder per exporter
    //
    // The Export buttons AND the headless checks build their settings here,
    // so an option the app shows can't silently fail to reach the exporter.
    // Two did: the Loop count (the video button never passed it) and the CRT
    // toggle (no export route looked at it). Both went unnoticed because the
    // checks built their own settings and so never exercised the buttons'.

    /// Videos loop inside the exporter (`loopCount`); a still loops by
    /// rendering more frames, so its settings always say 1.
    enum Mp4Route { case video, still }

    func mp4ExportSettings(route: Mp4Route,
                           outputURL: URL,
                           size: (width: Int, height: Int),
                           bitrate: Int,
                           codec: Mp4Exporter.Codec) -> Mp4Exporter.Settings {
        Mp4Exporter.Settings(
            outputURL: outputURL,
            outputWidth: size.width,
            outputHeight: size.height,
            downscale: downscaleSpec,
            presetPath: presetsRoot.appendingPathComponent(selectedPreset.relativePath).path,
            shaderEnabled: shaderEnabled,
            glitch: glitchStageActive ? stageGlitchSettings : nil,
            digital: digitalExport,
            codec: codec,
            averageBitrate: bitrate,
            loopCount: route == .video ? max(1, exportLoopCount) : 1,
            crop: activeCrop)
    }

    func gifExportSettings(outputURL: URL,
                           size: (width: Int, height: Int)) -> GifExporter.Settings {
        GifExporter.Settings(
            outputURL: outputURL,
            width: size.width,
            height: size.height,
            fps: gifFPS,
            downscale: downscaleSpec,
            presetPath: presetsRoot.appendingPathComponent(selectedPreset.relativePath).path,
            shaderEnabled: shaderEnabled,
            glitch: glitchStageActive ? stageGlitchSettings : nil,
            digital: digitalExport,
            crop: activeCrop)
    }

    // MARK: - Export viewport (what the preview shows, at display pixels)

    /// A pending Export viewport. The preview's next draw copies the picture
    /// it presents — zoom, pan, compare split and all, letterbox trimmed — at
    /// the drawable's resolution (2× points on a Retina screen), then hands
    /// it to finishViewportCapture.
    @ObservationIgnored var viewportCaptureRequest: (url: URL, completion: ((Bool) -> Void)?)?
    /// The picture's visible size in display pixels, kept by the preview
    /// for the Export popover's readout.
    @ObservationIgnored var viewportPixelSize: (width: Int, height: Int)?
    /// Display pixels per point, from the preview's window.
    @ObservationIgnored var viewportScale: CGFloat = 2

    func exportViewport(to url: URL, completion: ((Bool) -> Void)? = nil) {
        guard sourceTexture != nil else { completion?(false); return }
        viewportCaptureRequest = (url, completion)
        exportStatus = "Capturing the viewport…"
        markViewDirty()
    }

    /// Called by the preview once the GPU has copied the picture into
    /// `staging`. Tagged at the screen's density, as a macOS screenshot is,
    /// so it opens at the size it was on screen.
    func finishViewportCapture(staging: MTLTexture, scale: CGFloat,
                               url: URL, completion: ((Bool) -> Void)?) {
        var ok = false
        do {
            let cg = try makeCGImage(from: staging)
            try writePNG(cg, to: url, dpi: 72 * Double(scale))
            exportStatus = "Wrote \(url.lastPathComponent) (\(staging.width) × \(staging.height))"
            ok = true
        } catch {
            exportStatus = "Write failed: \(error.localizedDescription)"
        }
        completion?(ok)
    }

    /// Render the loaded image through the pipeline and write it as a PNG.
    /// Here rather than in the popover so the headless export check drives
    /// exactly what the Export button does.
    func exportPNG(to url: URL, size: (width: Int, height: Int),
                   completion: ((Bool) -> Void)? = nil) {
        guard let source = sourceTexture else { completion?(false); return }
        // The CRT toggle: a nil chain means "shader off" to ExportFrame.
        let exportChain: LRShaderChain? = shaderEnabled ? chain : nil
        if shaderEnabled && exportChain == nil { completion?(false); return }

        exportWorking = true
        exportStatus = "Rendering…"
        let device = context.device
        guard let target = makeRenderTarget(device: device, width: size.width, height: size.height),
              let staging = makeStagingTexture(device: device, width: size.width, height: size.height),
              let cb = context.queue.makeCommandBuffer() else {
            exportStatus = "Failed to allocate textures"
            exportWorking = false
            completion?(false)
            return
        }

        // A video frame's noise is seeded by its frame number, as a video
        // export seeds it, so the PNG is that frame of the exported clip —
        // the same every time. A still's follows the preview.
        let seed = videoSource != nil ? currentFrameIndex + 1 : frameCounter
        do {
            // A still export is exact: no background re-runs for it.
            glitchRenderer?.rerunsInBackground = false
            digitalStage.rerunsInBackground = false
            defer {
                glitchRenderer?.rerunsInBackground = true
                digitalStage.rerunsInBackground = true
            }
            var input = source
            var spec = downscaleSpec
            let digital = previewDigitalFrame(width: source.width, height: source.height)
            if (ntscEnabled && ntscStage != nil) || digital != nil {
                input = try pipeline.prepareChainInput(
                    source: source, downscale: spec,
                    ntsc: ntscEnabled ? ntscStage : nil, digital: digital, frameCount: seed)
                spec = nil
            }
            // Same scanline-banding guard the video/GIF paths use (only the
            // shader draws scanlines, so only it needs it).
            let supersample = exportChain == nil ? nil
                : SupersampledPass.make(device: device, chainInput: chainInputSize,
                                        target: (size.width, size.height))
            let glitchFrame = (glitchStageActive ? glitchRenderer : nil).map {
                GlitchFrame(renderer: $0, time: glitchTime, settings: stageGlitchSettings,
                            history: glitchHistory, clip: vcrClip)
            }
            try ExportFrame.encode(into: cb, pipeline: pipeline,
                                   chain: exportChain, bypass: ShaderBypass(context: context),
                                   supersample: supersample, glitch: glitchFrame,
                                   inputTexture: input, outputTexture: target,
                                   downscale: spec, frameCount: seed)
        } catch {
            exportStatus = "Render failed: \(error.localizedDescription)"
            exportWorking = false
            completion?(false)
            return
        }

        guard let blit = cb.makeBlitCommandEncoder() else {
            exportStatus = "Blit encoder failed"
            exportWorking = false
            completion?(false)
            return
        }
        blit.copy(from: target,
                  sourceSlice: 0, sourceLevel: 0,
                  sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
                  sourceSize: MTLSize(width: size.width, height: size.height, depth: 1),
                  to: staging,
                  destinationSlice: 0, destinationLevel: 0,
                  destinationOrigin: MTLOrigin(x: 0, y: 0, z: 0))
        // Discrete-GPU Macs: managed staging needs an explicit synchronize
        // for the CPU to see the GPU's blit (illegal on .shared, so skipped
        // on unified memory).
        if staging.storageMode == .managed {
            blit.synchronize(resource: staging)
        }
        blit.endEncoding()

        cb.addCompletedHandler { _ in
            DispatchQueue.main.async {
                var ok = false
                do {
                    let cg = try makeCGImage(from: staging)
                    try writePNG(cg, to: url)
                    self.exportStatus = "Wrote \(url.lastPathComponent) (\(size.width) × \(size.height))"
                    ok = true
                } catch {
                    self.exportStatus = "Write failed: \(error.localizedDescription)"
                }
                self.exportWorking = false
                completion?(ok)
            }
        }
        cb.commit()
    }

    /// True while an MP4 export is running. The exporter drives its own frame
    /// loop against the shared Metal queue, and librashader's Metal runtime is
    /// not thread-safe — the preview suspends animation for the duration.
    var exportInProgress: Bool = false { didSet { markChainDirty() } }

    @ObservationIgnored
    private(set) var frameCounter: Int = 0
    func tickFrame() { frameCounter &+= 1 }
    /// The command line's PNG of a still at a time: the noise seed an
    /// export gives that frame.
    func setFrameCounter(_ n: Int) { frameCounter = n }

    // MARK: - init

    init(context: MetalContext, presetsRoot: URL) throws {
        self.context = context
        self.pipeline = Pipeline(context: context)
        self.presetsRoot = presetsRoot
        setUpNtsc()
        reloadChain()
    }

    // MARK: - derived

    /// The Downscale as the chain gets it. With Digital video's One field,
    /// that's the field: half the lines, each standing for two rows, so the
    /// CRT draws a scanline per field line (240p-style) — and without the
    /// CRT, each line simply shows twice.
    var downscaleSpec: DownscaleSpec? {
        guard downscaleEnabled else { return nil }
        if digitalEnabled && digitalSettings.fields == .oneField {
            return DownscaleSpec(width: downscaleWidth, height: max(8, downscaleHeight / 2),
                                 method: downscaleMethod, lineHeight: 2)
        }
        return squareDownscaleSpec
    }

    /// The Downscale with every row its own line — for Screen Loop, which
    /// doesn't run the Digital video stage.
    var squareDownscaleSpec: DownscaleSpec? {
        downscaleEnabled
            ? DownscaleSpec(width: downscaleWidth, height: downscaleHeight, method: downscaleMethod)
            : nil
    }

    /// Lines the chain receives with One field on, for the panels' readouts.
    var downscaleFieldLines: Int? {
        guard let d = downscaleSpec, d.lineHeight > 1 else { return nil }
        return d.height
    }

    /// Height (in lines) of what the shader chain actually receives — the
    /// downscale target if enabled, else the raw source. Some params
    /// (interlacing) only activate above a threshold height.
    var chainInputHeight: Int? {
        if let d = downscaleSpec { return d.height }
        return sourceShape?.height
    }

    // MARK: - mutations

    @MainActor
    private func reloadSource() async {
        stopPlayback()
        stopPrerender()
        sourceTexture = nil
        uncroppedStill = nil
        // Nothing baked for the previous source may survive into the new
        // one — draw() prefers baked/cached input over re-processing.
        processedSourceTexture = nil
        cachedChainInput = nil
        chainInputCache.invalidateAll()
        cachedRanges = []
        sourceKind = nil
        videoAudio = nil
        sourceError = nil
        currentFrameIndex = 0

        guard let url = sourceURL else {
            markChainDirty(); return
        }

        if isVideoURL(url) {
            do {
                let vs = try await VideoSource(url: url, device: context.device)
                sourceKind = .video(vs)
                let tex = try await vs.frame(atIndex: 0, crop: activeCrop)
                sourceTexture = tex
                let audio = await VideoAudio.make(for: vs.asset)
                if videoSource === vs { videoAudio = audio }
            } catch {
                sourceError = error.localizedDescription
            }
        } else {
            do {
                let tex = try loadTexture(url: url, device: context.device)
                uncroppedStill = tex
                sourceTexture = croppedStill(tex)
                sourceKind = .image
            } catch {
                sourceError = error.localizedDescription
            }
        }
        markChainDirty()
        schedulePrerender()     // a video starts filling its cache right away
    }

    @MainActor
    private func reloadVideoFrame(keepIfCropMoved: Bool = false) async {
        guard let vs = videoSource else { return }
        let index = currentFrameIndex, crop = activeCrop
        do {
            let tex = try await vs.frame(atIndex: index, crop: crop)
            // A newer reload is on its way (scrubbed on, or the crop changed).
            guard index == currentFrameIndex, keepIfCropMoved || crop == activeCrop else { return }
            sourceTexture = tex
            processedSourceTexture = nil    // draw re-processes on main…
            // …unless the cache has this frame: scrubbing then costs only
            // the seek-decode, not the NTSC pass.
            cachedChainInput = Self.frameCacheOff ? nil
                : chainInputCache.lookup(frame: currentFrameIndex, stamp: currentCacheStamp)
            // Scrubbing the transport moves the playhead too, so a keyframed
            // animation follows the frame you land on.
            applyTimeline(atFrame: currentFrameIndex)
            markChainDirty()
        } catch {
            sourceError = error.localizedDescription
        }
    }

    private func isVideoURL(_ url: URL) -> Bool {
        if let type = UTType(filenameExtension: url.pathExtension) {
            return type.conforms(to: .movie) || type.conforms(to: .audiovisualContent)
        }
        let ext = url.pathExtension.lowercased()
        return ["mp4", "mov", "m4v", "avi", "mkv"].contains(ext)
    }

    private func reloadChain() {
        // Preset switches restore stored values; that isn't a user edit.
        let previousSuppress = suppressAutoKey
        suppressAutoKey = true
        defer { suppressAutoKey = previousSuppress }

        chain = nil
        paramDescriptors = []
        paramValues = [:]

        loggedParamErrors.removeAll()

        // Cache hit: reuse the already-compiled chain. Restore the user's
        // previous slider values for this preset (or fall back to defaults).
        // The cached chain still holds the values from its last use, so the
        // restored set must be re-applied.
        if let cached = chainCache[selectedPreset.id] {
            chain = cached
            let params = dedupeByName(cached.parameters())
            paramDescriptors = params
            var values = savedParamValues[selectedPreset.id] ?? [:]
            for p in params where values[p.name] == nil {
                values[p.name] = Self.appShaderDefaults[selectedPreset.id]?[p.name] ?? p.initial
            }
            setAllParams(values)
            chainError = nil
            return
        }

        // Cache miss: compile the chain (slow for crt-royale).
        let presetURL = presetsRoot.appendingPathComponent(selectedPreset.relativePath)
        do {
            let c = try LRShaderChain(presetPath: presetURL.path,
                                      commandQueue: context.queue)
            chainCache[selectedPreset.id] = c
            chain = c
            let params = dedupeByName(c.parameters())
            paramDescriptors = params
            var initial: [String: Float] = [:]
            for p in params { initial[p.name] = p.initial }
            // House defaults, then any values remembered for this preset.
            if let house = Self.appShaderDefaults[selectedPreset.id] {
                initial.merge(house) { _, h in h }
            }
            if let saved = savedParamValues[selectedPreset.id] {
                initial.merge(saved) { _, s in s }
            }
            setAllParams(initial)
            chainError = nil
        } catch {
            chainError = error.localizedDescription
            markChainDirty()
        }
    }

    /// Multi-pass presets re-declare shared params in every pass (crt-royale
    /// reflects 460 entries for ~46 unique params). One runtime value exists
    /// per name, so keep the first declaration of each — otherwise the panel
    /// repeats the whole set per pass and ForEach gets duplicate ids.
    private func dedupeByName(_ params: [LRShaderParam]) -> [LRShaderParam] {
        var seen = Set<String>()
        return params.filter { seen.insert($0.name).inserted }
    }

    // MARK: - parameter setting

    /// Set a single parameter. The one hot path — a slider drag applies just
    /// the changed value instead of re-pushing the whole dict.
    func setParam(_ name: String, _ value: Float) {
        guard paramValues[name] != value else { return }
        paramValues[name] = value
        applyOne(name, value)
        autoKeyIfParked()
        markChainDirty()
    }

    /// Replace all parameter values (reset-all, preset switch).
    func setAllParams(_ values: [String: Float]) {
        paramValues = values
        for (name, value) in values {
            applyOne(name, value)
        }
        autoKeyIfParked()
        markChainDirty()
    }

    /// Names whose setParameter already failed, so each failure logs once
    /// instead of on every slider tick.
    private var loggedParamErrors: Set<String> = []
    private static let log = Logger(subsystem: "local.crt-app", category: "params")

    // MARK: - look files (save/load the whole visual configuration)

    enum LookError: Swift.Error, LocalizedError {
        case badFile
        case feedbackPreset
        var errorDescription: String? {
            switch self {
            case .badFile: return "not a crt-app look file"
            case .feedbackPreset: return "This is a Screen Loop preset — load it from the Screen Loop panel's Presets menu."
            }
        }
    }

    /// The loaded look's one-line description (bundled looks have one; the
    /// MCP server's save_look can write one), kept when it's saved again.
    var lookDescription: String?

    func lookDictionary() -> [String: Any] {
        var look: [String: Any] = [
            // 2: Digital video's Quality on its even curve (0.19).
            // 4: Back tension's longer travel (GlitchSettings.upgraded).
            "version": 4,
            "downscale": [
                "enabled": downscaleEnabled,
                "width": downscaleWidth,
                "preset": downscalePreset,
                "method": downscaleMethod.rawValue,
            ],
            "ntsc": [
                "enabled": ntscEnabled,
                "settings": ntscValues,
            ],
            "shader": [
                "enabled": shaderEnabled,
                "preset": selectedPreset.id,
                "params": paramValues.mapValues { Double($0) },
            ],
            "digital": [
                "enabled": digitalEnabled,
                "values": digitalValues,
            ] as [String: Any],
            "glitch": [
                "enabled": glitchEnabled,
                "values": glitchValues,
            ],
            "view": [
                "integerScale": integerScale,
                "animate": animatePreview,
                "compare": compareEnabled,
            ],
            "timeline": [
                "enabled": timelineEnabled,
                "duration": timelineDuration,
                "fps": timelineFPS,
                "keys": timelineKeys.map { k in
                    [
                        "t": k.t,
                        "easing": k.easing.rawValue,
                        "shader": k.shaderParams.mapValues { Double($0) },
                        "ntsc": k.ntscValues,
                        "glitch": k.glitchValues,
                        "digital": k.digitalValues,
                    ] as [String: Any]
                },
            ],
        ]
        // Only a crop that's on travels with a look: loading a look saved
        // without one leaves the current crop alone (every look made before
        // the crop existed would otherwise switch yours off).
        if let d = lookDescription, !d.isEmpty { look["description"] = d }
        if cropEnabled {
            look["crop"] = ["ratio": cropRatio.label, "x": cropX, "y": cropY, "scale": cropScale] as [String: Any]
        }
        return look
    }

    func saveLook(to url: URL) throws {
        let data = try JSONSerialization.data(withJSONObject: lookDictionary(),
                                              options: [.prettyPrinted, .sortedKeys])
        try data.write(to: url)
    }

    func loadLook(from url: URL) throws {
        // Loading a preset writes every parameter; it must not rewrite the
        // keyframes it is in the middle of restoring.
        let previousSuppress = suppressAutoKey
        suppressAutoKey = true
        defer { suppressAutoKey = previousSuppress }

        let data = try Data(contentsOf: url)
        guard let dict = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw LookError.badFile
        }
        let lookVersion = dict["version"] as? Int ?? 1
        if dict["kind"] as? String == FeedbackPresets.kind { throw LookError.feedbackPreset }
        lookDescription = dict["description"] as? String
        if let c = dict["crop"] as? [String: Any],
           let label = c["ratio"] as? String, let ratio = SourceCrop.Ratio(label: label) {
            // Looks from before the crop could zoom have one position, for
            // the axis it cut.
            let position = c["position"] as? Double ?? 0.5
            func unit(_ key: String) -> Double { min(1, max(0, c[key] as? Double ?? position)) }
            setCrop(SourceCrop(ratio: ratio, x: unit("x"), y: unit("y"),
                               scale: min(SourceCrop.maxScale, max(1, c["scale"] as? Double ?? 1))))
            cropEnabled = true
        }
        if let d = dict["downscale"] as? [String: Any] {
            if let v = d["enabled"] as? Bool { downscaleEnabled = v }
            if let v = d["width"] as? Int { downscaleWidth = DownscaleSpec.clampedWidth(v) }
            if let v = d["preset"] as? String { downscalePreset = v } else { downscalePreset = "Custom" }
            // Old look files carried an explicit height; it is now derived
            // from the source aspect, so it is intentionally ignored.
            if let v = d["method"] as? String, let m = DownscaleMethod(rawValue: v) {
                downscaleMethod = m
            }
        }
        if let n = dict["ntsc"] as? [String: Any] {
            if let settings = n["settings"] as? [String: Any], ntscStage != nil {
                ntscValues = settings
                pushNtscSettings()
            }
            if let v = n["enabled"] as? Bool { ntscEnabled = v }
        }
        if let s = dict["shader"] as? [String: Any] {
            let params = (s["params"] as? [String: Double])?.mapValues { Float($0) } ?? [:]
            if let presetID = s["preset"] as? String,
               let preset = Presets.all.first(where: { $0.id == presetID }) {
                savedParamValues[presetID] = params
                if preset != selectedPreset {
                    selectedPreset = preset       // reloadChain restores params
                } else if !params.isEmpty {
                    setAllParams(paramValues.merging(params) { _, new in new })
                }
            }
            if let v = s["enabled"] as? Bool { shaderEnabled = v }
        }
        // Presets saved before the glitch stage existed load it in its
        // default state: on, every knob healthy — which renders exactly as
        // those presets always looked.
        // Looks from before the VCR panel: their Tape knobs become the
        // physical conditions behind them (GlitchSettings.migrated), with
        // the VCR on for the whole look if the base or any keyframe used
        // one — and only if the Glitch stage was on to play them.
        var vcrFromLegacy: Double? = nil
        if let g = dict["glitch"] as? [String: Any] {
            let values = (g["values"] as? [String: Double]) ?? [:]
            glitchEnabled = (g["enabled"] as? Bool) ?? true
            if values[GlitchParam.vcrID] == nil {
                let rawKeys = ((dict["timeline"] as? [String: Any])?["keys"] as? [[String: Any]]) ?? []
                let keyed = rawKeys.compactMap { $0["glitch"] as? [String: Double] }
                let used = ([values] + keyed).contains { GlitchSettings.migrated($0)[GlitchParam.vcrID] == 1 }
                vcrFromLegacy = used && glitchEnabled ? 1 : 0
            }
            var migrated = GlitchSettings.migrated(GlitchSettings.upgraded(values, lookVersion: lookVersion))
            if let v = vcrFromLegacy { migrated[GlitchParam.vcrID] = v }
            glitchValues = GlitchParam.defaultValues.merging(migrated) { _, new in new }
        } else {
            glitchValues = GlitchParam.defaultValues
            glitchEnabled = true
        }
        // Looks from before the Digital video stage leave it off. The
        // Downscale they carry is the resolution either way.
        if let d = dict["digital"] as? [String: Any] {
            let values = DigitalSettings.migrated((d["values"] as? [String: Double]) ?? [:],
                                                  lookVersion: lookVersion)
            digitalValues = DigitalParam.defaultValues.merging(values) { _, new in new }
            digitalFormatApplied = true
            digitalEnabled = (d["enabled"] as? Bool) ?? false
        } else {
            // Not the last look's values behind a switched-off stage.
            digitalValues = DigitalParam.startingValues
            digitalFormatApplied = false
            digitalEnabled = false
        }
        // The receiver starts over under the new look rather than carrying
        // the last one's state (a rolling picture, lost tracking) into it.
        glitchRenderer?.restart()
        noteChainInputEdited()
        if let v = dict["view"] as? [String: Any] {
            if let b = v["integerScale"] as? Bool { integerScale = b }
            if let b = v["animate"] as? Bool { animatePreview = b }
            if let b = v["compare"] as? Bool { compareEnabled = b }
        }
        if let t = dict["timeline"] as? [String: Any] {
            if let d = t["duration"] as? Double { timelineDuration = Self.clampedTimelineDuration(d) }
            if let f = t["fps"] as? Int { timelineFPS = Self.clampedTimelineFPS(f) }
            if let rawKeys = t["keys"] as? [[String: Any]] {
                timelineKeys = rawKeys.compactMap { k in
                    guard let kt = k["t"] as? Double else { return nil }
                    let easing = (k["easing"] as? String).flatMap(KeyEasing.init(rawValue:)) ?? .linear
                    let shader = (k["shader"] as? [String: Double])?.mapValues { Float($0) } ?? [:]
                    let ntsc = k["ntsc"] as? [String: Any] ?? [:]
                    var glitch = k["glitch"] as? [String: Double] ?? [:]
                    if !glitch.isEmpty {
                        let hadVCR = glitch[GlitchParam.vcrID] != nil
                        glitch = GlitchSettings.migrated(GlitchSettings.upgraded(glitch, lookVersion: lookVersion))
                        if !hadVCR { glitch[GlitchParam.vcrID] = vcrFromLegacy ?? glitchValues[GlitchParam.vcrID] }
                    }
                    let digital = DigitalSettings.migrated(k["digital"] as? [String: Double] ?? [:],
                                                           lookVersion: lookVersion)
                    return Keyframe(t: kt, easing: easing, shaderParams: shader, ntscValues: ntsc,
                                    glitchValues: glitch, digitalValues: digital)
                }.sorted { $0.t < $1.t }
            }
            if let e = t["enabled"] as? Bool { timelineEnabled = e && timelineAvailable }
            // A preset carrying keyframes opens the timeline, whether or not
            // it was open when the preset was saved — otherwise the animation
            // is loaded but invisible, and the preset looks like it did
            // nothing.
            if !timelineKeys.isEmpty && timelineAvailable {
                timelineEnabled = true
                scrubTimeline(to: 0)
            }
        }
        markChainDirty()
    }

    private func applyOne(_ name: String, _ value: Float) {
        guard let chain else { return }
        do {
            try chain.setParameter(name, value: value)
        } catch {
            if loggedParamErrors.insert(name).inserted {
                Self.log.warning("setParameter(\(name)) failed: \(error.localizedDescription)")
            }
        }
    }
}
