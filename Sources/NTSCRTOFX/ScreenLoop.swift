import CrtCore
import Metal

enum ScreenLoop {
    static let controls: [Control] = {
        var result: [Control] = [
            .integer("copies", "Feedback passes", 1...32, 12,
                     hint: "Number of trips around the loop. More passes draw deeper copies and cost more to render."),
            .slider("duration", "Move duration (s)", 0.1...120, 5),
        ]
        for p in HowlaroundParam.all {
            let g = p.group.rawValue
            switch p.kind {
            case .toggle:
                result.append(.toggle(p.id, p.label, p.defaultValue >= 0.5, group: g, hint: p.help))
            case .slider(let lo, let hi, _, _, 1):
                result.append(.integer(p.id, p.label, Int(lo)...Int(hi), Int(p.defaultValue), group: g, hint: p.help))
            case .slider(let lo, let hi, _, _, _), .position(let lo, let hi):
                result.append(.slider(p.id, p.label, lo...hi, p.defaultValue, group: g, hint: p.help))
            }
        }
        return result
    }()

    static func lookback(_ values: [String: Double], index: Int) -> Int {
        min(index, 60, Int(values["copies"] ?? 0) * Int(values["delay"] ?? 1))
    }

    /// Replay the delayed pictures leading to this frame, oldest first.
    /// Skipping the intervening frames means the ring only needs one slot
    /// of delay. No downstream OFX nodes are fed back into their own inputs.
    static func render(_ frame: Frame) throws -> MTLTexture {
        var settings = HowlaroundSettings(values: frame.values)
        let delay = settings.delay
        settings.values["delay"] = 1
        let render = HowlaroundRender(settings: settings, length: frame.value("duration"))
        let size = frame.raster(width: 640)
        let loop = try HowlaroundLoop(context: frame.context, render: render, presetPath: "",
                                     shaderEnabled: false, paramValues: [:],
                                     chainInputSize: size, quickPreview: true)
        let pipeline = Pipeline(context: frame.context)
        let first = frame.index - lookback(frame.values, index: frame.index)
        var earliest: MTLTexture?
        for depth in (1...Int(frame.value("copies"))).reversed() where settings.tvInView {
            if frame.aborted() { throw RenderError.failed }
            let i = frame.index - depth * delay
            let scene: MTLTexture
            if i <= first {
                if earliest == nil { earliest = frame.earlier?(first) ?? frame.input }
                scene = earliest ?? frame.input
            } else {
                scene = frame.earlier?(i) ?? frame.input
            }
            let image = try loop.cameraImage(scene: scene, time: Double(i) / frame.fps)
            try frame.submit {
                try loop.feedback.render(into: $0, pipeline: pipeline, input: image,
                                         downscale: nil, frameCount: max(0, i))
            }
            loop.advance()
        }
        return try loop.cameraImage(scene: frame.input, time: Double(frame.index) / frame.fps)
    }
}
