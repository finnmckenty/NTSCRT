import CrtCore
import Metal

/// VCR plays through the app's healthy receiver. TV Glitch receives the
/// host's picture directly, with no tape transport or deck enabled.
final class Analog {
    private let vcr: Bool
    private let renderer: GlitchRenderer

    init(context: MetalContext, vcr: Bool) throws {
        self.vcr = vcr
        renderer = try GlitchRenderer(context: context)
    }

    static func controls(vcr: Bool) -> [Control] {
        var result: [Control] = []
        func picker(_ id: String, _ label: String, _ conditions: [VcrCondition]) {
            result.append(.choice(id, label, ["Custom"] + conditions.map(\.name), 0,
                                  hint: "Load a starting point, then adjust the controls below."))
        }
        if vcr {
            picker("tape_preset", "Tape condition", VcrCondition.tapes)
            picker("deck_preset", "Deck condition", VcrCondition.decks)
        } else {
            picker("connection_preset", "Connection", VcrCondition.connections)
        }
        result.append(.integer("raster_width", "Raster width (px)", 64...1280, 640,
                               hint: "Internal resolution, up to 1280 pixels per side. Output keeps the timeline dimensions."))
        // The app's Used cassette or RF, typical connection make each
        // effect visible when first dropped onto a clip.
        let defaults = vcr ? VcrCondition.tapes[1].values : VcrCondition.connections[2].values
        let groups: [GlitchParam.Group] = vcr ? [.tape, .deck] : [.reception]
        for group in groups {
            for p in GlitchParam.controls(in: group) {
                let section = p.section ?? group.rawValue
                let value = defaults[p.id] ?? p.defaultValue
                switch p.kind {
                case .toggle:
                    result.append(.toggle(p.id, p.label, value >= 0.5, group: section, hint: p.help))
                case .choice(let names):
                    result.append(.choice(p.id, p.label, names, Int(value), group: section, hint: p.help))
                case .seed:
                    result.append(.integer(p.id, p.label, 1...999_999, Int(value), group: section, hint: p.help))
                case .slider(let low, let high, _, let unit):
                    let label = unit.isEmpty ? p.label : "\(p.label) (\(unit))"
                    result.append(.slider(p.id, label, low...high, value, group: section, hint: p.help))
                }
            }
        }
        return result
    }

    static func preset(_ id: String, _ index: Int) -> [String: Double]? {
        let conditions: [VcrCondition], keys: [String]
        switch id {
        case "tape_preset": (conditions, keys) = (VcrCondition.tapes, VcrCondition.tapeKeys)
        case "deck_preset": (conditions, keys) = (VcrCondition.decks, VcrCondition.deckKeys)
        case "connection_preset": (conditions, keys) = (VcrCondition.connections, VcrCondition.connectionKeys)
        default: return nil
        }
        guard index > 0, index <= conditions.count else { return nil }
        return conditions[index - 1].applied(to: [:], keys: keys)
    }

    /// A recording edit can use the last picture before the cut for a
    /// second. Interlacing needs just the previous field's picture.
    static func lookback(values: [String: Double], fps: Double, index: Int) -> Int {
        if (values["recording_start"] ?? 0) >= 0.5 { return min(index, Int(fps.rounded(.up)) + 1) }
        if (values["both_fields"] ?? 0) >= 0.5 { return min(index, fieldDistance(fps)) }
        return 0
    }

    private static func fieldDistance(_ fps: Double) -> Int {
        max(1, Int((fps / NTSCTiming.fieldRate).rounded()))
    }

    /// A host may render the middle of a long take first. Simulate in
    /// fixed, overlapping windows on the absolute signal clock. The overlap
    /// warms up the servo and sync loops with the actual preceding keys.
    /// Never cache any source pixels, which can change upstream at any time.
    private struct Window: Equatable {
        let raster: ReceiverRaster
        let fps: Double
        let revision: Int
        let start: Int
    }
    private var window: Window?
    private var receiver: ReceiverSimulator?
    private var checkpoints: [(index: Int, state: ReceiverSimulator.Snapshot)] = []
    private var lastIndex = -1
    private var lastValues: [String: Double] = [:]

    private func simulate(_ frame: Frame, raster: ReceiverRaster) throws -> ReceiverSimulator {
        let fps = frame.fps, index = frame.index
        let interval = max(1, Int(fps.rounded()))
        // The receiver alone is much cheaper than simulating tape contact.
        let length = interval * (vcr ? 12 : 60)
        let start = index - index % length
        let key = Window(raster: raster, fps: fps, revision: frame.revision, start: start)
        let sim: ReceiverSimulator
        if let receiver, receiver.raster == raster {
            sim = receiver
        } else {
            sim = ReceiverSimulator(raster: raster)
            receiver = sim
        }

        // Some hosts update a value without an instance-changed notification.
        // Distinguish an edit to the past from normal keyframe interpolation.
        if key != window || (lastValues != frame.values && frame.valuesAt(lastIndex) != lastValues) {
            window = key
            checkpoints.removeAll()
            let first = max(0, start - Int((ReceiverSimulator.warmup * fps).rounded(.up)))
            let field = (Double(first) / fps + ReceiverSimulator.warmup) * NTSCTiming.fieldRate
            sim.reset(atField: first == 0 ? 0 : Int64(field.rounded(.down)))
            lastIndex = first - 1
        } else if index < lastIndex, let saved = checkpoints.last(where: { $0.index <= index }) {
            sim.restore(saved.state)
            lastIndex = saved.index
        }

        // Even at the exact time of a checkpoint, set the knobs. Snapshots
        // hold the circuit state but no draw-time controls.
        for i in min(index, lastIndex + 1)...index {
            if i % 8 == 0, frame.aborted() {
                window = nil // this partial replay cannot serve a future request
                throw RenderError.failed
            }
            var values = i == index ? frame.values : frame.valuesAt(i)
            values[GlitchParam.vcrID] = vcr ? 1 : 0
            sim.advance(to: Double(i) / fps, settings: GlitchSettings(values: values))
            if i >= start, (i - start) % interval == 0, i > (checkpoints.last?.index ?? -1) {
                checkpoints.append((i, sim.snapshot()))
            }
        }
        lastIndex = index
        lastValues = frame.values
        return sim
    }

    func render(_ frame: Frame) throws -> MTLTexture {
        var size = frame.raster(width: Int(frame.value("raster_width")))
        // Each line needs a full 1820-sample VCR signal irrespective of
        // width. Bound the memory cost on tall clips and narrow crops.
        if size.height > 1280 {
            size.width = max(1, Int((1280 * Double(size.width) / Double(size.height)).rounded()))
            size.height = 1280
        }
        func resize(_ source: MTLTexture) throws -> MTLTexture {
            try frame.resized(source, width: size.width, height: size.height, method: .area)
        }
        let input = try resize(frame.input)
        let sim = try simulate(frame, raster: ReceiverRaster(width: size.width, activeLines: size.height))
        let plan = sim.plan()
        let before = vcr && plan.settings.flag("both_fields") ? sim.plan(back: 1) : nil
        var previous: MTLTexture?, old: MTLTexture?
        let prior = frame.index - Self.fieldDistance(frame.fps)
        if before != nil, prior >= 0, let picture = frame.earlier?(prior) {
            previous = try resize(picture)
        }
        var age = 0.0
        if let start = plan.vcr?.recordingStart {
            age = Double(frame.index) / frame.fps - start
            let cut = frame.index - Int((age * frame.fps).rounded()) - 1
            if cut == prior, let previous {
                old = previous
            } else if cut >= 0, let picture = frame.earlier?(cut) {
                old = try resize(picture)
            }
        }

        guard let cb = frame.context.queue.makeCommandBuffer() else { throw RenderError.failed }
        let result = try renderer.render(into: cb, chainInput: input, plan: plan, before: before,
                                         previous: previous, old: old, age: Float(age))
        cb.commit()
        cb.waitUntilCompleted()
        guard cb.status == .completed else { throw RenderError.failed }
        return try frame.resized(result, width: frame.width, height: frame.height, method: .bilinear)
    }
}
