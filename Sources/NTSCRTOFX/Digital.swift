import CrtCore

/// A full camera and decoder per render. OFX can ask for frames in any
/// order, or change the upstream node without changing any of our knobs.
final class Digital {
    static let controls: [Control] = {
        var result: [Control] = [
            .choice("format", "Load format", ["Custom"] + DigitalFormat.all.map(\.name), 0,
                    hint: "Sets all camera and codec controls to the selected format. You can adjust them afterwards."),
            .integer("capture_width", "Capture width (px)", 16...1280, 720,
                     hint: "The camera records at this width and scales back to the timeline resolution."),
        ]
        for group in DigitalParam.Group.allCases {
            for p in DigitalParam.all where p.group == group && !DigitalParam.retired.contains(p.id) {
                let value = DigitalParam.startingValues[p.id] ?? p.defaultValue
                let hint = (p.applies(to: .blockColors) ? "" : "DCT only. ") + p.help
                switch p.kind {
                case .choice(let options):
                    result.append(.choice(p.id, p.label, options, Int(value), group: group.rawValue, hint: hint))
                case .seed:
                    result.append(.integer(p.id, p.label, 1...999_999, Int(value), group: group.rawValue, hint: hint))
                case .slider(let low, let high, _, let unit):
                    let label = unit.isEmpty ? p.label : "\(p.label) (\(unit))"
                    if p.step == 1 {
                        result.append(.integer(p.id, label, Int(low)...Int(high), Int(value),
                                               group: group.rawValue, hint: hint))
                    } else {
                        result.append(.slider(p.id, label, low...high, value, group: group.rawValue, hint: hint))
                    }
                }
            }
        }
        return result
    }()

    static func preset(_ index: Int) -> [String: Double]? {
        guard index > 0, index <= DigitalFormat.all.count else { return nil }
        let format = DigitalFormat.all[index - 1]
        var values = DigitalSettings(values: format.values).values
        for id in DigitalParam.retired { values.removeValue(forKey: id) }
        values["capture_width"] = Double(format.width)
        return values
    }

    /// Keep both GetFramesNeeded and the codec inside a bounded window.
    /// With Datamosh at 100%, the last good key could be hours ago.
    static func lookback(values: [String: Double], fps: Double, index: Int) -> Int {
        let settings = DigitalSettings(values: values)
        let timing = DigitalTiming(sourceFPS: fps, settings: settings)
        let limit = min(index, 60)
        if settings["exposure_lag"] > 0 || settings["white_balance_lag"] > 0 { return limit }

        let capture = timing.capture(ofFrame: index)
        let first: Int
        if timing.intraOnly {
            // Packet loss needs just the last picture. DV damage can
            // leave blocks frozen until a whole track reads clean.
            if settings["data_loss"] > 0 && settings["loss_pattern"] != 0 { return limit }
            first = max(0, capture - (settings["data_loss"] > 0 ? 1 : 0))
        } else {
            if settings.effective("datamosh") > 0 { return limit }
            first = capture - capture % timing.keyframeEvery
        }
        let start = timing.frame(ofCapture: first) - (settings.fields.isInterlaced ? 1 : 0)
        return min(limit, index - start)
    }

    func render(_ frame: Frame, pixels: UnsafeMutableRawPointer) {
        let w = frame.width, h = frame.height
        let width = Int((frame.value("capture_width") * frame.scale).rounded())
        let size = DigitalVideoRenderer.captureSize(width: w, height: h, captureWidth: width)
        let back = Self.lookback(values: frame.values, fps: frame.fps, index: frame.index)
        let renderer = DigitalVideoRenderer(earliestFrame: frame.index - back)
        let settings = DigitalSettings(values: frame.values)
        let history = DigitalHistory(id: frame.revision) { index in
            index == frame.index ? settings : DigitalSettings(values: frame.valuesAt(index))
        }
        let earlier: DigitalFrameVisitor? = frame.earlierBytes.map { read in
            { index, visit in
                guard let bytes = read(index), bytes.count == w * h * 4 else { return false }
                bytes.withUnsafeBytes { visit($0.baseAddress!, w, h, w * 4) }
                return true
            }
        }
        renderer.process(frame: frame.index, pixels: pixels, width: w, height: h,
                         rowBytes: w * 4, captureSize: size, sourceFPS: frame.fps,
                         settings: settings, history: history, earlier: earlier)
    }
}
