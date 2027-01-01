import Foundation
import Metal

/// Maps each visible drawable pixel directly to its area of the full
/// render. Uses the export filter, including when zooming or panning.
public final class PreviewCompositor {

    public struct Overlay {
        public var compareEnabled: Bool
        public var compareLineX: Float
        public init(compareEnabled: Bool, compareLineX: Float) {
            self.compareEnabled = compareEnabled
            self.compareLineX = compareLineX
        }
    }

    private let context: MetalContext
    private var library: MTLLibrary?
    private var blitPipeline: MTLRenderPipelineState?
    private var blitLinearPipeline: MTLRenderPipelineState?
    private var compositePipeline: MTLRenderPipelineState?

    public init(context: MetalContext) {
        self.context = context
    }

    // MARK: - composite

    /// Drawing only the visible area avoids allocating a full-size zoom
    /// texture. Even at a fractional render-to-screen ratio the shader sees
    /// every covered texel, including the partial ones at the edges.
    public func composite(primary: MTLTexture,
                          secondary: MTLTexture,
                          into dst: MTLTexture,
                          plan: PreviewScaling,
                          geometry: PreviewGeometry,
                          overlay: Overlay,
                          background: MTLClearColor,
                          commandBuffer cb: MTLCommandBuffer) {
        guard let pipe = compositePipelineState(for: dst.pixelFormat) else { return }
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = dst
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = background
        guard let enc = cb.makeRenderCommandEncoder(descriptor: pass) else { return }
        enc.setRenderPipelineState(pipe)
        enc.setFragmentTexture(primary, index: 0)
        enc.setFragmentTexture(secondary, index: 1)
        // A whole number of display pixels per *render texel* is
        // the only case where a single unfiltered read is exact.
        let repeatX = geometry.targetWidth / plan.renderWidth
        let repeatY = geometry.targetHeight / plan.renderHeight
        let exact = repeatX > 0 && repeatY > 0
            && geometry.targetWidth % plan.renderWidth == 0
            && geometry.targetHeight % plan.renderHeight == 0
        var u = CompositeU(
            compareLineX: overlay.compareLineX,
            compareEnabled: overlay.compareEnabled ? 1 : 0,
            size: SIMD2(UInt32(geometry.targetWidth), UInt32(geometry.targetHeight)),
            origin: SIMD2(Int32(geometry.offsetX), Int32(geometry.offsetY)),
            repeats: exact ? SIMD2(UInt32(repeatX), UInt32(repeatY)) : .zero)
        enc.setFragmentBytes(&u, length: MemoryLayout<CompositeU>.size, index: 0)
        enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 3)
        enc.endEncoding()
    }

    // MARK: - shader-off blit

    /// Scale `source` into `dst` for the shader-off / original view.
    /// Magnifying a small (downscaled) source → nearest, to show its raw
    /// pixels; minifying a full-res original → linear, to avoid single-tap
    /// aliasing.
    public func blitScale(source: MTLTexture, into dst: MTLTexture,
                          background: MTLClearColor, commandBuffer cb: MTLCommandBuffer) {
        let minifying = source.width > dst.width
        guard let pipe = blitPipelineState(for: dst.pixelFormat, linear: minifying) else { return }
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = dst
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = background
        guard let enc = cb.makeRenderCommandEncoder(descriptor: pass) else { return }
        enc.setRenderPipelineState(pipe)
        enc.setFragmentTexture(source, index: 0)
        enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 3)
        enc.endEncoding()
    }

    // MARK: - resources

    private func shaderLibrary() -> MTLLibrary? {
        if let l = library { return l }
        library = try? context.device.makeLibrary(source: Self.shaderSource, options: nil)
        return library
    }

    private func blitPipelineState(for fmt: MTLPixelFormat, linear: Bool) -> MTLRenderPipelineState? {
        if linear, let p = blitLinearPipeline { return p }
        if !linear, let p = blitPipeline { return p }
        guard let lib = shaderLibrary() else { return nil }
        let d = MTLRenderPipelineDescriptor()
        d.vertexFunction = lib.makeFunction(name: "bv_vs")
        d.fragmentFunction = lib.makeFunction(name: linear ? "bv_blit_linear_fs" : "bv_blit_fs")
        d.colorAttachments[0].pixelFormat = fmt
        let p = try? context.device.makeRenderPipelineState(descriptor: d)
        if linear { blitLinearPipeline = p } else { blitPipeline = p }
        return p
    }

    private func compositePipelineState(for fmt: MTLPixelFormat) -> MTLRenderPipelineState? {
        if let p = compositePipeline { return p }
        guard let lib = shaderLibrary() else { return nil }
        let d = MTLRenderPipelineDescriptor()
        d.vertexFunction = lib.makeFunction(name: "bv_vs")
        d.fragmentFunction = lib.makeFunction(name: "bv_composite_fs")
        d.colorAttachments[0].pixelFormat = fmt
        compositePipeline = try? context.device.makeRenderPipelineState(descriptor: d)
        return compositePipeline
    }

    private struct CompositeU {
        var compareLineX: Float
        var compareEnabled: Int32
        var size: SIMD2<UInt32>
        var origin: SIMD2<Int32>
        var repeats: SIMD2<UInt32>
    }

    private static let shaderSource: String = """
    #include <metal_stdlib>
    using namespace metal;

    struct VOut { float4 pos [[position]]; float2 uv; };

    vertex VOut bv_vs(uint vid [[vertex_id]]) {
        float2 p = float2((vid << 1) & 2, vid & 2);
        VOut o;
        o.pos = float4(p * 2.0 - 1.0, 0, 1);
        o.uv  = float2(p.x, 1.0 - p.y);
        return o;
    }

    // Blit for the shader-off/original view. Nearest for magnification
    // (shows raw pixels of a small source instead of smearing them);
    // the linear variant is used when minifying a full-res original.
    fragment float4 bv_blit_fs(VOut in [[stage_in]],
                               texture2d<float> src [[texture(0)]]) {
        constexpr sampler s(filter::nearest, address::clamp_to_edge);
        return src.sample(s, in.uv);
    }

    fragment float4 bv_blit_linear_fs(VOut in [[stage_in]],
                                      texture2d<float> src [[texture(0)]]) {
        constexpr sampler s(filter::linear, address::clamp_to_edge);
        return src.sample(s, in.uv);
    }

    \(Downscaler.areaSampleSource)

    struct CompositeU {
        float compareLineX;
        int compareEnabled;
        uint2 size;
        int2 origin;
        uint2 repeats;
    };

    inline float4 showPixel(texture2d<float> src, uint2 pixel, constant CompositeU& u) {
        if (u.repeats.x != 0u) return src.read(pixel / u.repeats);
        return areaSample(src, pixel, uint2(src.get_width(), src.get_height()), u.size);
    }

    fragment float4 bv_composite_fs(VOut in [[stage_in]],
                                    texture2d<float> primary [[texture(0)]],
                                    texture2d<float> secondary [[texture(1)]],
                                    constant CompositeU& u [[buffer(0)]])
    {
        // The compare line is drawn BEFORE the bounds check so it stays
        // visible over the letterbox bars — otherwise dragging it to
        // either edge culls it and the divider appears to vanish.
        if (u.compareEnabled != 0) {
            float lineWidth = max(fwidth(in.uv.x) * 1.0, 0.0008);
            if (abs(in.uv.x - u.compareLineX) < lineWidth) {
                return float4(1.0, 1.0, 1.0, 1.0);
            }
        }

        // position.xy is already in drawable pixels, at pixel centers.
        // Stay on that grid through odd letterboxes and fractional pans.
        int2 pixel = int2(in.pos.xy) - u.origin;
        if (any(pixel < 0) || any(uint2(pixel) >= u.size))
            return float4(0.05, 0.05, 0.06, 1.0);
        if (u.compareEnabled && in.uv.x >= u.compareLineX)
            return showPixel(secondary, uint2(pixel), u);
        return showPixel(primary, uint2(pixel), u);
    }
    """
}
