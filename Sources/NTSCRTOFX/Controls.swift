import Foundation
import OFXBridge

struct Control {
    let id, label, group, hint: String
    let kind: Int
    let range: ClosedRange<Double>
    let initial: Double
    var options: [String] = []
    var shader: Int?

    static func slider(_ id: String, _ label: String, _ range: ClosedRange<Double>, _ value: Double,
                       group: String = "", hint: String = "") -> Self {
        Self(id: id, label: label, group: group, hint: hint, kind: NTSFloat, range: range, initial: value)
    }

    static func integer(_ id: String, _ label: String, _ range: ClosedRange<Int>, _ value: Int,
                        group: String = "", hint: String = "") -> Self {
        Self(id: id, label: label, group: group, hint: hint, kind: NTSInteger,
             range: Double(range.lowerBound)...Double(range.upperBound), initial: Double(value))
    }

    static func choice(_ id: String, _ label: String, _ options: [String], _ value: Int,
                       group: String = "", hint: String = "") -> Self {
        Self(id: id, label: label, group: group, hint: hint, kind: NTSChoice,
             range: 0...Double(options.count - 1), initial: Double(value), options: options)
    }

    static func toggle(_ id: String, _ label: String, _ value: Bool,
                       group: String = "", hint: String = "") -> Self {
        Self(id: id, label: label, group: group, hint: hint, kind: NTSToggle,
             range: 0...1, initial: value ? 1 : 0)
    }

    var preset: Bool { id == "format" || id.hasSuffix("_preset") }

    func define(_ builder: UnsafeMutableRawPointer) -> Bool {
        ntsDefine(builder, id, label, group, hint, Int32(kind), range.lowerBound, range.upperBound,
                  initial, options.joined(separator: "\n"), preset, shader.map { $0 != CRT.initial } ?? false)
    }
}

enum Stage: String {
    case crop, digital, downscale, vcr, glitch, crt, screenloop

    var controls: [Control] {
        let effect: [Control]
        switch self {
        case .crop: effect = Crop.controls
        case .digital: effect = Digital.controls
        case .downscale: effect = Raster.controls
        case .vcr, .glitch: effect = Analog.controls(vcr: self == .vcr)
        case .crt: effect = CRT.controls
        case .screenloop: effect = ScreenLoop.controls
        }
        return [.slider("mix", "Mix", 0...1, 1, hint: "Blend the original picture with the effect.")] + effect
    }

    func lookback(_ values: [String: Double], fps: Double, index: Int) -> Int {
        switch self {
        case .digital: return Digital.lookback(values: values, fps: fps, index: index)
        case .vcr: return Analog.lookback(values: values, fps: fps, index: index)
        case .screenloop: return ScreenLoop.lookback(values, index: index)
        default: return 0
        }
    }
}
