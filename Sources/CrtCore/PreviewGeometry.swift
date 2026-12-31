import Foundation

/// One rectangle in drawable pixels for the shader, comparison divider,
/// pan limits and Export viewport. Zoom and pan are already applied. The
/// rectangle can extend outside the drawable without allocating a texture
/// that big.
public struct PreviewGeometry: Equatable {
    public static let maximumZoom: Float = 12

    public let drawableWidth: Int
    public let drawableHeight: Int
    public let targetWidth: Int
    public let targetHeight: Int
    public let offsetX: Int
    public let offsetY: Int
    public let zoom: Float
    public let panX: Float
    public let panY: Float

    /// Resolve the requested zoom against the *picture* grid. The shader
    /// still runs at its own fixed even multiple. For example, a 2× fit
    /// at 245% snaps to 5×, regardless of the render's 6× sampling rate.
    /// Below one whole copy we have to fit until zoom reaches native size.
    public static func picture(plan: PreviewScaling, integerScale: Bool,
                               zoom: Float) -> (width: Int, height: Int, zoom: Float) {
        let z = min(maximumZoom, max(1, zoom))
        if integerScale && plan.renderMultiple > 0 {
            let w = plan.renderWidth / plan.renderMultiple
            let h = plan.renderHeight / plan.renderMultiple
            let fit = Double(max(plan.displayWidth, plan.displayHeight)) / Double(max(w, h))
            let requested = fit * Double(z)
            if requested >= 1 {
                // A fractional fit in a very small window can put the
                // nearest whole copy beyond the zoom control's end stop.
                let k = min(Int(requested.rounded()), Int(fit * Double(maximumZoom)))
                return (w * k, h * k, Float(Double(k) / fit))
            }
        }
        return (Int((Double(plan.displayWidth) * Double(z)).rounded()),
                Int((Double(plan.displayHeight) * Double(z)).rounded()), z)
    }

    public static func make(plan: PreviewScaling,
                            drawableWidth: Int, drawableHeight: Int,
                            integerScale: Bool,
                            zoom: Float, panX: Float, panY: Float) -> PreviewGeometry {
        let size = picture(plan: plan, integerScale: integerScale, zoom: zoom)
        // Snap the origin too. Even a half-pixel offset changes which
        // samples land in a beam. Clamp after rounding for odd view sizes.
        func axis(view: Int, extent: Int, pan: Float) -> (offset: Int, pan: Float) {
            let spare = view - extent
            guard spare < 0 else { return (spare / 2, 0) }
            let limit = panLimit(zoom: 1, viewExtent: Double(view), pictureExtent: Double(extent))
            let clamped = max(-limit, min(limit, pan))
            let start = Double(spare) / 2 + Double(clamped) * Double(extent)
            return (max(spare, min(0, Int(start.rounded()))), clamped)
        }
        let x = axis(view: drawableWidth, extent: size.width, pan: panX)
        let y = axis(view: drawableHeight, extent: size.height, pan: panY)
        return PreviewGeometry(drawableWidth: drawableWidth, drawableHeight: drawableHeight,
                               targetWidth: size.width, targetHeight: size.height,
                               offsetX: x.offset, offsetY: y.offset,
                               zoom: size.zoom, panX: x.pan, panY: y.pan)
    }

    /// Maximum pan in normalized picture units, either way, without
    /// revealing letterbox at the edge of an overflowing picture.
    public static func panLimit(zoom: Float, viewExtent: Double, pictureExtent: Double) -> Float {
        guard pictureExtent > 0 else { return 0 }
        let shown = viewExtent / (pictureExtent * Double(max(1, zoom)))
        return Float(max(0, 0.5 - shown / 2))
    }

    /// Normalized center of the area sampled for this drawable pixel.
    public func uv(px: Int, py: Int) -> SIMD2<Float>? {
        let x = px - offsetX, y = py - offsetY
        guard x >= 0, x < targetWidth, y >= 0, y < targetHeight else { return nil }
        return SIMD2((Float(x) + 0.5) / Float(targetWidth), (Float(y) + 0.5) / Float(targetHeight))
    }

    /// The pixels to copy when exporting the viewport.
    public var visiblePicture: (x: Int, y: Int, width: Int, height: Int)? {
        let x = max(0, offsetX), y = max(0, offsetY)
        let w = min(drawableWidth, offsetX + targetWidth) - x
        let h = min(drawableHeight, offsetY + targetHeight) - y
        guard w > 0, h > 0 else { return nil }
        return (x, y, w, h)
    }

    /// Row containing the sample center, at the drawable's horizontal center.
    public func texelRow(py: Int, textureHeight: Int) -> Int? {
        guard let uv = uv(px: drawableWidth / 2, py: py) else { return nil }
        return min(textureHeight - 1, Int(uv.y * Float(textureHeight)))
    }
}
