import CrtCore
import Metal
import OFXBridge

enum RenderError: Error { case failed, missingResources }

/// All host callbacks and pixel storage are scoped to the current render action.
struct Frame {
    let width, height: Int
    let request: NTSRequest
    let values: [String: Double]
    let valuesAt: (Int) -> [String: Double]
    let earlierBytes: ((Int) -> [UInt8]?)?
    private let gpu: (MetalContext, MTLTexture)?

    var context: MetalContext { gpu!.0 }
    var input: MTLTexture { gpu!.1 }
    var revision: Int { Int(request.revision) }
    var index: Int { Int(request.index) }
    var fps: Double { request.fps }
    var scale: Double { request.scale }
    func value(_ id: String) -> Double { values[id] ?? 0 }
    func aborted() -> Bool { ntsAborted(request.instance) }

    init(width: Int, height: Int, pixels: UnsafePointer<UInt8>, request r: NTSRequest,
         renderer: Renderer) throws {
        self.width = width
        self.height = height
        request = r
        let index = Int(r.index)
        let count = width * height * 4
        valuesAt = { renderer.values(r.instance, time: r.time + Double($0 - index)) }
        values = valuesAt(index)
        let back = r.temporal ? renderer.stage.lookback(values, fps: r.fps, index: index) : 0
        if back > 0 {
            earlierBytes = { i in
                guard i >= index - back, i < index else { return nil }
                var data = [UInt8](repeating: 0, count: count)
                guard ntsEarlier(r.instance, r.time + Double(i - index),
                                 Int32(width), Int32(height), &data) else { return nil }
                return data
            }
        } else {
            earlierBytes = nil
        }
        if let context = renderer.context {
            gpu = (context, try Self.upload(context, pixels, width, height))
        } else {
            gpu = nil // Digital runs entirely on CPU.
        }
    }

    private static func upload(_ context: MetalContext, _ data: UnsafePointer<UInt8>,
                               _ width: Int, _ height: Int) throws -> MTLTexture {
        guard let texture = makeStagingTexture(device: context.device, width: width, height: height)
        else { throw RenderError.failed }
        texture.replace(region: MTLRegionMake2D(0, 0, width, height), mipmapLevel: 0,
                        withBytes: data, bytesPerRow: width * 4)
        return texture
    }

    var earlier: ((Int) -> MTLTexture?)? {
        earlierBytes.map { read in
            { i in
                guard let bytes = read(i) else { return nil }
                return try? Self.upload(context, bytes, width, height)
            }
        }
    }

    func raster(width requested: Int) -> (width: Int, height: Int) {
        let w = max(1, min(width, Int((Double(requested) * scale).rounded())))
        return (w, max(1, Int((Double(w * height) / Double(width)).rounded())))
    }

    func target() throws -> MTLTexture {
        guard let out = makeRenderTarget(device: context.device, width: width, height: height)
        else { throw RenderError.failed }
        return out
    }

    func submit(_ encode: (MTLCommandBuffer) throws -> Void) throws {
        guard let cb = context.queue.makeCommandBuffer() else { throw RenderError.failed }
        try encode(cb)
        cb.commit()
        cb.waitUntilCompleted()
        guard cb.status == .completed else { throw RenderError.failed }
    }

    func resized(_ source: MTLTexture, width: Int, height: Int, method: DownscaleMethod) throws -> MTLTexture {
        if source.width == width && source.height == height { return source }
        guard let out = makeRenderTarget(device: context.device, width: width, height: height)
        else { throw RenderError.failed }
        try submit {
            guard context.downscaler.encode(into: $0, source: source, destination: out, method: method)
            else { throw RenderError.failed }
        }
        return out
    }

    func download(_ image: MTLTexture, into pixels: UnsafeMutablePointer<UInt8>) throws {
        guard image.width == width, image.height == height,
              let staging = makeStagingTexture(device: context.device, width: width, height: height)
        else { throw RenderError.failed }
        try submit {
            guard let blit = $0.makeBlitCommandEncoder() else { throw RenderError.failed }
            blit.copy(from: image, to: staging)
            if staging.storageMode == .managed { blit.synchronize(resource: staging) }
            blit.endEncoding()
        }
        staging.getBytes(pixels, bytesPerRow: width * 4, from: MTLRegionMake2D(0, 0, width, height), mipmapLevel: 0)
    }
}
