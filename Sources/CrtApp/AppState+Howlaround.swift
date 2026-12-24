import Foundation
import AppKit
import Metal
import CrtCore

// MARK: - export sizes (shared by the Export popover and the Howlaround panel)

extension AppState {
    /// Video export size: the requested long edge at the source's aspect,
    /// even (H.264 requires it), snapped onto the scanline grid if asked.
    var exportVideoSize: (width: Int, height: Int) {
        let aspect = sourceAspect
        let longEdge = exportLongEdge
        let w: Int, h: Int
        if aspect >= 1 {
            w = longEdge
            h = max(64, Int((Double(longEdge) / Double(aspect)).rounded()))
        } else {
            h = longEdge
            w = max(64, Int((Double(longEdge) * Double(aspect)).rounded()))
        }
        return snappedExportSize(width: w & ~1, height: h & ~1)
    }

    var exportGifSize: (width: Int, height: Int) {
        let w = max(64, gifWidth)
        let h = max(64, Int((Double(w) / Double(sourceAspect)).rounded()))
        return snappedExportSize(width: w & ~1, height: h & ~1)
    }

    /// With snapping on, round onto the scanline grid (see ScanlineGrid).
    func snappedExportSize(width: Int, height: Int) -> (width: Int, height: Int) {
        guard snapExportToScanlineGrid else { return (width, height) }
        let input = chainInputSize
        guard input.width > 0, input.height > 0 else { return (width, height) }
        let s = ScanlineGrid.snappedSize(inputWidth: input.width, inputHeight: input.height,
                                         targetHeight: height,
                                         lineHeight: downscaleSpec?.lineHeight ?? 1)
        return (s.width & ~1, s.height & ~1)
    }

    func exportBitrate(for size: (width: Int, height: Int)) -> Int {
        let fps = videoSource.map { Double($0.frameRate) } ?? Double(timelineFPS)
        return max(2_000_000, Int(Double(size.width * size.height) * fps * exportQuality.bitsPerPixel))
    }

    /// The NTSC stage's settings for an export, nil when it's off.
    var exportNtscJSON: String? {
        (ntscEnabled && ntscAvailable) ? ntscStage?.settingsJSON() : nil
    }

    /// Per-frame keyframe values spread over the whole render, or nil when
    /// nothing is keyed.
    var exportFrameParams: FrameParams? {
        guard timelineEnabled, !timelineKeys.isEmpty, let ev = makeTimelineEvaluator() else { return nil }
        let glitchBase = glitchValues
        let receptionOn = glitchEnabled
        return { i, total in
            let t = total > 1 ? Double(i) / Double(total - 1) : 0
            return (shader: ev.shaderParams(at: t), ntscJSON: ev.ntscJSON(at: t),
                    glitch: ev.glitchSettings(at: t, base: glitchBase, receptionOn: receptionOn))
        }
    }
}

// MARK: - howlaround

extension AppState {
    var howlaroundSettings: HowlaroundSettings { HowlaroundSettings(values: howlaroundValues) }

    func setHowlaroundValue(_ id: String, _ value: Double) {
        setHowlaroundValues([id: value])
    }

    /// Several knobs at once (the preview's dots set up to four), with one
    /// new draft — and none when nothing changed.
    func setHowlaroundValues(_ values: [String: Double]) {
        guard values.contains(where: { howlaroundValues[$0.key] != $0.value }) else { return }
        howlaroundValues.merge(values) { _, new in new }
        scheduleHowlaroundDraft()
    }

    func resetHowlaround() {
        howlaroundValues = HowlaroundParam.defaultValues
        scheduleHowlaroundDraft()
    }

    /// The whole render's length in seconds: what a move spans.
    var howlRenderLength: Double { videoSource?.durationSeconds ?? howlaroundSeconds }

    /// The vanishing point and drift in words, under the preview: "Vanishing
    /// point 20% left, 22% up · drifts to 10% right and back".
    var howlaroundReadout: String {
        let s = howlaroundSettings
        guard s.tvInView else { return "Zoom is 0%: the camera doesn't see the TV, so there's no tunnel." }
        let start = HowlaroundParam.describe(s.vanishingPoint)
        var text = "Vanishing point " + (start == "the middle" ? "in the middle" : start)
        if s.driftTarget == s.vanishingPoint {
            text += " · no drift"
        } else {
            text += " · drifts to " + HowlaroundParam.describe(s.driftTarget) + (s.loop ? " and back" : "")
        }
        return text
    }

    /// How many copies the current framing shows (nil = they grow instead).
    var howlaroundCopies: Int? {
        howlaroundSettings.visibleCopies(aspect: Double(sourceAspect),
                                         chainHeight: max(16, squareDownscaleSpec?.height ?? chainInputSize.height))
    }

    // Builders: the panel's Render and Draft and the headless check all build
    // their settings here, from the Export builders, so a howlaround gets
    // exactly the look an export would.

    func howlaroundMp4Settings(outputURL: URL, size: (width: Int, height: Int), bitrate: Int,
                               codec: Mp4Exporter.Codec, render: HowlaroundRender,
                               loops: Int) -> Mp4Exporter.Settings {
        var s = mp4ExportSettings(route: videoSource == nil ? .still : .video, outputURL: outputURL,
                                  size: size, bitrate: bitrate, codec: codec)
        // A clip repeats in passes inside the exporter; a still's repeats are
        // rendered frames (see renderHowlaround).
        s.loopCount = videoSource == nil ? 1 : loops
        s.howlaround = render
        // Screen Loop doesn't run Digital video, so no field either.
        s.downscale = squareDownscaleSpec
        return s
    }

    func howlaroundGifSettings(outputURL: URL, size: (width: Int, height: Int),
                               render: HowlaroundRender) -> GifExporter.Settings {
        var s = gifExportSettings(outputURL: outputURL, size: size)
        s.howlaround = render
        s.downscale = squareDownscaleSpec
        return s
    }

    /// Render a howlaround to `url`. `draftSeconds` makes a short render
    /// (of a video: its first seconds); nil renders the whole thing — a still
    /// for `howlaroundSeconds`, a video for its full length.
    @MainActor
    func renderHowlaround(to url: URL, gif: Bool, size: (width: Int, height: Int),
                          draftSeconds: Double?, cancel: HowlaroundCancel?, stream: HowlaroundDraftStream? = nil,
                          progress: @escaping @Sendable (Double) -> Void) async throws {
        howlActiveRenders += 1
        if howlActiveRenders > 1 { howlOverlapSeen = true }
        defer { howlActiveRenders -= 1 }
        let params = paramValues
        let ntscJSON = exportNtscJSON
        let frameParams = exportFrameParams
        let codec = exportFormat.codec ?? .h264
        let bitrate = exportBitrate(for: size)
        // The Export settings' Loop repeats a full render (GIFs loop by
        // themselves); a draft is always one pass.
        let loops = draftSeconds == nil && !gif ? max(1, exportLoopCount) : 1
        let key = !gif && loops == 1 ? howlCacheKey() : nil
        let recording = key != nil && (draftSeconds ?? 0) >= howlRenderLength
        let replay = draftSeconds == nil ? key.flatMap { howlCache.lookup($0) } : nil
        let cache = recording ? HowlaroundMovieCache() : replay
        if ProcessInfo.processInfo.environment["CRT_HOWL_BENCH"] != nil && draftSeconds == nil {
            print("HOWL cache \(replay == nil ? "miss" : "hit")")
        }
        func movie(_ render: HowlaroundRender, frames: Int) -> (Mp4Exporter.Settings, @Sendable (Double) -> Void) {
            var render = render
            let warm = replay == nil ? render.settings.runUpFrames(aspect: Double(sourceAspect),
                                      chainHeight: squareDownscaleSpec?.height ?? chainInputSize.height) : 0
            let total = Double(max(1, frames + warm))
            render.warmupProgress = { done, count in progress(Double(done) / Double(max(1, count)) * Double(warm) / total) }
            var settings = howlaroundMp4Settings(outputURL: url, size: size, bitrate: bitrate,
                                                 codec: codec, render: render, loops: loops)
            settings.loopCache = cache
            if let stream { settings.preview = { stream.receive($0, at: $1) } }
            return (settings, { progress((Double(warm) + $0 * Double(frames)) / total) })
        }
        if let vs = videoSource {
            let length = vs.durationSeconds
            if gif {
                let limit = draftSeconds.map { max(1, Int(($0 * Double(gifFPS)).rounded())) }
                let render = HowlaroundRender(settings: howlaroundSettings, length: length,
                                              frameLimit: limit, cancel: cancel)
                let settings = howlaroundGifSettings(outputURL: url, size: size, render: render)
                try await GifExporter(context: context).exportVideo(
                    source: vs, paramValues: params, settings: settings, ntscSettingsJSON: ntscJSON,
                    frameParams: frameParams, progress: progress)
            } else {
                let limit = draftSeconds.map { max(1, Int(($0 * Double(max(1, vs.frameRate))).rounded())) }
                let render = HowlaroundRender(settings: howlaroundSettings, length: length,
                                              frameLimit: limit, cancel: cancel)
                let (settings, progress) = movie(render, frames: min(limit ?? Int.max, vs.totalFrames * loops))
                try await Mp4Exporter(context: context).export(
                    source: vs, paramValues: params, settings: settings, ntscSettingsJSON: ntscJSON,
                    frameParams: frameParams, progress: progress)
            }
        } else if let source = sourceTexture {
            // A draft of a still covers its start; the move still spans the
            // whole length, so the draft shows the start of the same move.
            let seconds = min(howlaroundSeconds, draftSeconds ?? howlaroundSeconds)
            let render = HowlaroundRender(settings: howlaroundSettings, length: howlaroundSeconds,
                                          cancel: cancel)
            if gif {
                let frames = max(1, Int((seconds * Double(gifFPS)).rounded()))
                let settings = howlaroundGifSettings(outputURL: url, size: size, render: render)
                try await GifExporter(context: context).exportStill(
                    source: source, totalFrames: frames, paramValues: params, settings: settings,
                    ntscSettingsJSON: ntscJSON, frameParams: frameParams, progress: progress)
            } else {
                let fps = timelineFPS
                let frames = max(1, Int((seconds * Double(fps)).rounded())) * loops
                let (settings, progress) = movie(render, frames: frames)
                try await Mp4Exporter(context: context).exportStill(
                    source: source, totalFrames: frames, fps: fps, paramValues: params,
                    settings: settings, ntscSettingsJSON: ntscJSON, frameParams: frameParams,
                    progress: progress)
            }
        } else {
            throw NSError(domain: "VideoFeedback", code: 2,
                          userInfo: [NSLocalizedDescriptionKey: "Open an image or a video first."])
        }
        if recording, let key, let cache, cancel?.isCancelled != true, key == howlCacheKey() {
            howlCache.publish(cache, for: key)
        }
    }

    // MARK: draft

    /// The exact loop runs at a fixed size, so the draft shows the same tunnel
    /// the full render will — just less sharp.
    var howlDraftSize: (width: Int, height: Int) {
        let aspect = Double(sourceAspect)
        let long = 480.0
        let w = aspect >= 1 ? long : long * aspect
        let h = aspect >= 1 ? long / aspect : long
        return (max(64, Int(w.rounded())) & ~1, max(64, Int(h.rounded())) & ~1)
    }

    /// Drafts cover the whole render up to this long — a move spans the
    /// whole render, so a short draft would miss most of it.
    static let howlDraftSeconds = 10.0

    /// How long the draft runs: the whole render, up to `howlDraftSeconds`.
    var howlDraftLength: Double {
        min(Self.howlDraftSeconds, videoSource?.durationSeconds ?? howlaroundSeconds)
    }

    // Exclude file settings. Compression and final dimensions are applied
    // after the cached signal. A crop, a timeline edit or new source pixels
    // must invalidate the entire history.
    func howlCacheKey() -> HowlaroundDraftCache.Key? {
        guard howlRenderLength <= Self.howlDraftSeconds,
              let look = try? JSONSerialization.data(withJSONObject: lookDictionary(), options: .sortedKeys)
        else { return nil }
        let url = videoSource?.url
        let modified = url.flatMap { try? FileManager.default.attributesOfItem(atPath: $0.path)[.modificationDate] as? Date }
        guard url == nil || modified != nil else { return nil }
        return .init(sourceVersion: sourceVersion, videoURL: url, modified: modified,
                     look: look, camera: howlaroundSettings, length: howlRenderLength)
    }

    /// Snapshot on the main thread, then do all decoding and GPU work on
    /// the same serial schedule as the exact draft. Film the first video
    /// frame, even if the transport is parked somewhere else.
    @MainActor
    private func quickHowlaroundImage(cancel: HowlaroundCancel) async -> CGImage? {
        let video = videoSource, still = sourceTexture, crop = activeCrop
        let render = HowlaroundRender(settings: howlaroundSettings, length: howlRenderLength, cancel: cancel)
        let fps = video.map { Double($0.frameRate) } ?? Double(timelineFPS)
        let preview = howlPreview ?? HowlaroundPreview(context: context)
        howlPreview = preview
        let version = sourceVersion, size = howlDraftSize, scale = squareDownscaleSpec
        let preset = presetsRoot.appendingPathComponent(selectedPreset.relativePath).path
        let shader = shaderEnabled, first = exportFrameParams?(0, 1)
        let params = first?.shader ?? paramValues
        let ntsc = exportNtscJSON.map { first?.ntscJSON ?? $0 }
        let glitch = glitchStageActive ? (first?.glitch ?? stageGlitchSettings) : nil
        return await Task.detached(priority: .userInitiated) { () -> CGImage? in
            try? preview.image(still: still, video: video, crop: crop, version: version,
                               fps: fps, render: render, downscale: scale, presetPath: preset,
                               shaderEnabled: shader, params: params, ntscJSON: ntsc, glitch: glitch, size: size)
        }.value
    }

    /// One worker owns the queue. During a drag, let one quick frame finish
    /// and take the newest settings next. Canceling it at every mouse event
    /// would starve the preview. Exact drafts always cancel on the first edit.
    func scheduleHowlaroundDraft(delay: Duration = .milliseconds(350)) {
        guard sourceTexture != nil || videoSource != nil else { return }
        howlCache.clear()
        if howlRenderWorking {
            howlDraftRequested = true
            return
        }
        howlDraftGeneration += 1
        howlDraftDue = .now + delay
        howlDraftRequested = true
        howlDraftCancel?.cancel()
        howlDebounce?.cancel()
        guard howlDraftTask == nil else { return }
        howlDraftWorking = true
        howlDraftTask = Task { @MainActor [weak self] in
            guard let self else { return }
            while self.howlDraftRequested && !self.howlRenderWorking {
                self.howlDraftRequested = false
                let generation = self.howlDraftGeneration
                self.howlDraftProgress = 0
                self.howlDraftStatus = "Updating draft…"
                if self.howlPanelOpen {
                    let cancel = HowlaroundCancel()
                    self.howlQuickCancel = cancel
                    let started = Date()
                    if let image = await self.quickHowlaroundImage(cancel: cancel), !cancel.isCancelled {
                        self.howlQuickPreview = true
                        self.howlDraftImage = image
                        self.logHowlTime("quick", from: started)
                    }
                    self.howlQuickCancel = nil
                }
                guard generation == self.howlDraftGeneration else { continue }
                let due = self.howlDraftDue
                if due > .now {
                    let wait = Task<Void, Never> { try? await Task.sleep(until: due, clock: .continuous) }
                    self.howlDebounce = wait
                    await wait.value
                    self.howlDebounce = nil
                }
                guard generation == self.howlDraftGeneration, !self.howlRenderWorking else { continue }
                await self.writeHowlaroundDraft(generation: generation)
            }
            self.howlDraftWorking = false
            self.howlDraftTask = nil
        }
    }

    private func logHowlTime(_ event: String, from start: Date) {
        if ProcessInfo.processInfo.environment["CRT_HOWL_BENCH"] != nil {
            print(String(format: "HOWL %@ %.3f s", event, Date().timeIntervalSince(start)))
        }
    }

    func howlDraftFile(_ generation: Int) -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("ntscrt-feedback-draft-\(howlDraftID)-\(generation).mp4")
    }

    @MainActor
    private func writeHowlaroundDraft(generation: Int) async {
        let cancel = HowlaroundCancel()
        howlDraftCancel = cancel
        let url = howlDraftFile(generation)
        let started = Date()
        let stream = HowlaroundDraftStream(size: howlDraftSize, duration: howlDraftLength)
        howlDraftPosition = 0
        let player = Task { @MainActor in
            var first = true
            await stream.play { image, elapsed in
                guard generation == self.howlDraftGeneration else { return }
                if first {
                    self.logHowlTime("first exact", from: started)
                    first = false
                }
                self.howlQuickPreview = false
                self.howlDraftPosition = elapsed
                self.howlDraftImage = image
            }
        }
        defer {
            player.cancel()
            howlDraftCancel = nil
        }
        do {
            try await renderHowlaround(to: url, gif: false, size: howlDraftSize,
                                       draftSeconds: Self.howlDraftSeconds, cancel: cancel, stream: stream) { p in
                Task { @MainActor in
                    if generation == self.howlDraftGeneration { self.howlDraftProgress = p }
                }
            }
            guard generation == howlDraftGeneration else { throw CancellationError() }
            if let old = howlDraftURL, old != url { try? FileManager.default.removeItem(at: old) }
            howlDraftURL = url
            howlDraftImage = nil
            howlQuickPreview = false
            logHowlTime("complete draft", from: started)
            howlDraftStatus = String(format: "Draft · %.1f s at %d px · rendered in %.1f s",
                                     howlDraftLength, howlDraftSize.width, Date().timeIntervalSince(started))
        } catch {
            try? FileManager.default.removeItem(at: url)
            if generation == howlDraftGeneration { howlDraftStatus = "Draft failed: \(error.localizedDescription)" }
        }
    }

    @MainActor
    func stopHowlaroundDraft() async {
        howlDraftGeneration += 1
        howlDraftRequested = false
        howlQuickCancel?.cancel()
        howlDebounce?.cancel()
        howlDraftCancel?.cancel()
        await howlDraftTask?.value
    }

    // MARK: full render

    func renderHowlaroundFile(to url: URL) {
        let gif = exportFormat.isGIF
        let size = gif ? exportGifSize : exportVideoSize
        let interruptedDraft = howlDraftWorking
        let cancel = HowlaroundCancel()
        howlRenderCancel = cancel
        howlRenderWorking = true
        howlRenderProgress = 0
        howlRenderStatus = "Rendering…"
        howlLastOutput = nil
        exportInProgress = true
        Task { @MainActor in
            await self.stopHowlaroundDraft()
            do {
                try await self.renderHowlaround(to: url, gif: gif, size: size, draftSeconds: nil,
                                                cancel: cancel) { p in
                    Task { @MainActor in self.howlRenderProgress = p }
                }
                self.howlRenderStatus = "Wrote \(url.lastPathComponent) (\(size.width) × \(size.height))"
                self.howlLastOutput = url
            } catch is CancellationError {
                try? FileManager.default.removeItem(at: url)
                self.howlRenderStatus = "Render canceled"
            } catch {
                self.howlRenderStatus = "Render failed: \(error.localizedDescription)"
            }
            self.howlRenderWorking = false
            self.howlRenderProgress = 1
            self.howlRenderCancel = nil
            // Closed meanwhile: nothing else is holding the preview paused.
            if !self.howlPanelOpen {
                self.exportInProgress = false
            } else if interruptedDraft || self.howlDraftRequested {
                // Rendering during a drag can leave a provisional still on
                // screen. Restore the exact movie even if Render was canceled.
                self.scheduleHowlaroundDraft(delay: .zero)
            }
        }
    }

    func cancelHowlaroundRender() {
        howlRenderCancel?.cancel()
    }

    // MARK: presets (their own folder — FeedbackPresets)

    func saveFeedbackPreset(to url: URL) throws {
        // Version 2: the American ids and the drift as a line (see
        // HowlaroundParam.migrated, which reads version 1 too).
        var dict: [String: Any] = ["kind": FeedbackPresets.kind, "version": 2, "values": howlaroundValues]
        if videoSource == nil { dict["seconds"] = howlaroundSeconds }
        let data = try JSONSerialization.data(withJSONObject: dict, options: [.prettyPrinted, .sortedKeys])
        try data.write(to: url)
    }

    func loadFeedbackPreset(from url: URL) throws {
        let data = try Data(contentsOf: url)
        guard let dict = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              dict["kind"] as? String == FeedbackPresets.kind,
              let values = dict["values"] as? [String: Double] else {
            throw NSError(domain: "VideoFeedback", code: 3, userInfo: [NSLocalizedDescriptionKey:
                "Not a Screen Loop preset. Look presets load from the toolbar's Preset menu."])
        }
        howlaroundValues = HowlaroundParam.defaultValues.merging(HowlaroundParam.migrated(values)) { _, new in new }
        if let seconds = dict["seconds"] as? Double { howlaroundSeconds = min(60, max(0.5, seconds)) }
        scheduleHowlaroundDraft()
    }
}
