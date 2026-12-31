import Foundation
import Metal
import CrtCore
import CrtAppBridge
import OFXBridge

final class Raster {
    static let controls: [Control] = [
        .integer("width", "Raster width (px)", DownscaleSpec.widthRange, 320,
                 hint: "Sample at this resolution and return the result at the timeline size."),
        .choice("method", "Sampling", DownscaleMethod.allCases.map(\.displayName), 1),
    ]
    private let bypass: ShaderBypass

    init(context: MetalContext) { bypass = ShaderBypass(context: context) }

    func render(_ frame: Frame) throws -> MTLTexture {
        let size = frame.raster(width: Int(frame.value("width")))
        let method = DownscaleMethod.allCases[Int(frame.value("method"))]
        let spec = DownscaleSpec(width: size.width, height: size.height, method: method)
        let result = try frame.target()
        try frame.submit {
            try bypass.encode(into: $0, inputTexture: frame.input, outputTexture: result, downscale: spec)
        }
        return result
    }
}

/// Build-time output of the app's 'describe crt --crt all'. Preserve its
/// option values and display names without compiling shaders in the host's scanner.
private struct ShaderControl: Decodable {
    let id, label, kind: String
    let min, max, `default`: Double
    let values: [Double]?
    let options: [String]?
    let note: String?

    func control(_ prefix: String, index: Int) -> Control {
        let name = prefix + id, hint = note ?? ""
        var c: Control
        switch kind {
        case "toggle": c = .toggle(name, label, `default` >= 0.5, hint: hint)
        case "integer": c = .integer(name, label, Int(min)...Int(max), Int(`default`), hint: hint)
        case "choice" where values != nil:
            let v = values!
            let names = options ?? v.map { String(format: "%.4g", $0) }
            c = .choice(name, label, names, v.firstIndex(of: `default`) ?? 0, hint: hint)
        default: c = .slider(name, label, min...max, `default`, hint: hint)
        }
        c.shader = index
        return c
    }
}

private struct ShaderSchema: Decodable {
    let id: String
    let params: [ShaderControl]
    var prefix: String { "crt_" + id + "_" }
}

final class CRT {
    private static let contents = URL(fileURLWithPath: String(cString: ntsBinaryPath()))
        .deletingLastPathComponent().deletingLastPathComponent()
    private static let schemas: [ShaderSchema] = {
        let url = contents.appendingPathComponent("Resources/shaders.json")
        guard let data = try? Data(contentsOf: url),
              let list = try? JSONDecoder().decode([ShaderSchema].self, from: data),
              list.map(\.id) == Presets.all.map(\.id) else { return [] }
        return list
    }()
    private static let library = Result {
        try LRShaderChain.loadLibrary(contents.appendingPathComponent("Frameworks/librashader.dylib").path)
    }
    static let initial = Presets.all.firstIndex { $0.id == "glow_gauss" } ?? 0
    static let controls: [Control] = {
        var result: [Control] = [
            .choice("shader", "Display", Presets.all.map(\.displayName), initial),
            .integer("raster_width", "Raster width (px)", DownscaleSpec.widthRange, 640,
                     hint: "Set the scanline density independently of the timeline resolution."),
        ]
        for (index, schema) in schemas.enumerated() {
            result += schema.params.map { $0.control(schema.prefix, index: index) }
        }
        return result
    }()

    private let pipeline: Pipeline
    private let bypass: ShaderBypass
    private var current: (index: Int, chain: LRShaderChain)?
    private var pass: SupersampledPass?

    init(context: MetalContext) throws {
        guard !Self.schemas.isEmpty else { throw RenderError.missingResources }
        try Self.library.get()
        pipeline = Pipeline(context: context)
        bypass = ShaderBypass(context: context)
    }

    func render(_ frame: Frame) throws -> MTLTexture {
        let index = Int(frame.value("shader"))
        let schema = Self.schemas[index]
        if current?.index != index {
            let path = Self.contents.appendingPathComponent("Resources/slang-shaders/")
                .appendingPathComponent(Presets.all[index].relativePath)
            current = (index, try LRShaderChain(presetPath: path.path, commandQueue: frame.context.queue))
        }
        guard let chain = current?.chain else { throw RenderError.failed }
        for p in schema.params {
            let value = frame.value(schema.prefix + p.id)
            let mapped = p.values.flatMap { $0.indices.contains(Int(value)) ? $0[Int(value)] : nil }
            try chain.setParameter(p.id, value: Float(mapped ?? value))
        }

        let size = frame.raster(width: Int(frame.value("raster_width")))
        let spec = DownscaleSpec(width: size.width, height: size.height, method: .area)
        let target = (width: frame.width, height: frame.height)
        let result = try frame.target()
        if let render = SupersampledPass.renderSize(chainInput: size, target: target), render != target {
            if pass?.renderWidth != render.width || pass?.renderHeight != render.height {
                pass = SupersampledPass.make(device: frame.context.device, chainInput: size, target: target)
            }
            guard pass != nil else { throw RenderError.failed }
        } else { pass = nil }
        try frame.submit {
            try ExportFrame.encode(into: $0, pipeline: pipeline, chain: chain, bypass: bypass,
                                   supersample: pass, glitch: nil, inputTexture: frame.input,
                                   outputTexture: result, downscale: spec, frameCount: frame.index)
        }
        return result
    }
}

/// A filter cannot resize a Resolve timeline. Fit the selected portion
/// back into the original canvas without stretching faces.
enum Crop {
    private static let ratios = SourceCrop.landscape + [.square] + SourceCrop.portrait
    static let controls: [Control] = [
        .choice("aspect", "Aspect ratio", ratios.map(\.label) + ["Source"], 0),
        .slider("zoom", "Zoom", 1...SourceCrop.maxScale, 1),
        .slider("position_x", "Horizontal position", 0...1, 0.5),
        .slider("position_y", "Vertical position", 0...1, 0.5),
    ]

    static func render(_ frame: Frame) throws -> MTLTexture {
        let index = Int(frame.value("aspect"))
        let ratio = ratios.indices.contains(index) ? ratios[index] : SourceCrop.Ratio(frame.width, frame.height)
        let crop = SourceCrop(ratio: ratio, x: frame.value("position_x"), y: frame.value("position_y"),
                              scale: frame.value("zoom"))
        let picture = try crop.apply(to: frame.input, queue: frame.context.queue)
        let size = crop.largest(width: frame.width, height: frame.height)
        let scaled = try frame.resized(picture, width: size.width, height: size.height, method: .bilinear)
        if size == (frame.width, frame.height) { return scaled }

        let output = try frame.target()
        try frame.submit { cb in
            let pass = MTLRenderPassDescriptor()
            pass.colorAttachments[0].texture = output
            pass.colorAttachments[0].loadAction = .clear
            pass.colorAttachments[0].storeAction = .store
            pass.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 1)
            guard let clear = cb.makeRenderCommandEncoder(descriptor: pass) else { throw RenderError.failed }
            clear.endEncoding()
            guard let blit = cb.makeBlitCommandEncoder() else { throw RenderError.failed }
            blit.copy(from: scaled, sourceSlice: 0, sourceLevel: 0, sourceOrigin: MTLOrigin(),
                      sourceSize: MTLSize(width: size.width, height: size.height, depth: 1),
                      to: output, destinationSlice: 0, destinationLevel: 0,
                      destinationOrigin: MTLOrigin(x: (frame.width - size.width) / 2,
                                                  y: (frame.height - size.height) / 2, z: 0))
            blit.endEncoding()
        }
        return output
    }
}
