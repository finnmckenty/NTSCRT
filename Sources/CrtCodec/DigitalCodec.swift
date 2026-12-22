import Foundation

// The Digital video stage's codec: a small, real block-transform video codec
// in the MPEG/H.263/DV family, run on the CPU at the capture resolution.
//
// - Pictures are Y′CbCr (BT.601) with subsampled color, coded in 8×8 DCT
//   blocks against the JPEG reference quantization tables.
// - Keyframes are coded alone; between them each 16×16 macroblock is
//   predicted from the previous picture by a motion vector (to half a
//   pixel), and only the quantized difference is sent — or, where the
//   previous picture has nothing like it, the block is sent whole.
// - A cut gets a keyframe of its own, wherever it falls.
// - The Block size control scales that whole structure: 4×4 or 16×16
//   transforms, with macroblocks always twice the transform's size.
// - The encoder and decoder each keep their own reference picture. They
//   agree until data is lost or a keyframe is thrown away; after that the
//   decoder applies the encoder's motion and differences to the wrong
//   picture — which is exactly what packet-loss smearing and datamoshing
//   are. Neither is drawn.
//
// Everything is deterministic: the same captures and settings give the same
// pictures, bit for bit, however the work is split across cores.

/// One plane of samples on the 0…255 scale, padded to whole blocks.
final class CodecPlane {
    let width: Int
    let height: Int
    let data: UnsafeMutablePointer<Float>

    init(width: Int, height: Int, fill: Float = 0) {
        self.width = width
        self.height = height
        data = .allocate(capacity: width * height)
        data.initialize(repeating: fill, count: width * height)
    }

    deinit { data.deallocate() }

    func copy() -> CodecPlane {
        let p = CodecPlane(width: width, height: height)
        p.data.update(from: data, count: width * height)
        return p
    }

    func assign(from other: CodecPlane) {
        precondition(other.width == width && other.height == height)
        data.update(from: other.data, count: width * height)
    }

    @inline(__always) func clamped(_ x: Int, _ y: Int) -> Float {
        data[min(height - 1, max(0, y)) * width + min(width - 1, max(0, x))]
    }
}

/// A picture: brightness and two color-difference planes.
final class CodecPicture {
    let y: CodecPlane
    let cb: CodecPlane
    let cr: CodecPlane
    var planes: [CodecPlane] { [y, cb, cr] }

    init(geometry g: CodecGeometry) {
        y = CodecPlane(width: g.lumaW, height: g.lumaH, fill: 0)
        cb = CodecPlane(width: g.chromaW, height: g.chromaH, fill: 128)
        cr = CodecPlane(width: g.chromaW, height: g.chromaH, fill: 128)
    }

    private init(y: CodecPlane, cb: CodecPlane, cr: CodecPlane) {
        self.y = y; self.cb = cb; self.cr = cr
    }

    func copy() -> CodecPicture { CodecPicture(y: y.copy(), cb: cb.copy(), cr: cr.copy()) }

    func assign(from other: CodecPicture) {
        y.assign(from: other.y); cb.assign(from: other.cb); cr.assign(from: other.cr)
    }

    var byteCount: Int { (y.width * y.height + 2 * cb.width * cb.height) * MemoryLayout<Float>.size }
}

/// Sizes of the coded picture: the visible capture, padded to whole
/// macroblocks (luma) and whole transform blocks (color).
struct CodecGeometry: Equatable, Hashable {
    let width: Int
    let height: Int
    let chroma: ChromaSubsampling
    /// The transform's size: 8 (the family's own), 4 or 16.
    let block: Int

    init(width: Int, height: Int, chroma: ChromaSubsampling, block: Int = 8) {
        self.width = width; self.height = height; self.chroma = chroma; self.block = block
    }

    /// A macroblock (the unit of motion and of lost data): two blocks
    /// each way.
    var mb: Int { block * 2 }
    var lumaW: Int { (width + mb - 1) / mb * mb }
    var lumaH: Int { (height + mb - 1) / mb * mb }
    var sx: Int { chroma.factors.x }
    var sy: Int { chroma.factors.y }
    var chromaW: Int { (lumaW / sx + block - 1) / block * block }
    var chromaH: Int { (lumaH / sy + block - 1) / block * block }
    var mbCols: Int { lumaW / mb }
    var mbRows: Int { lumaH / mb }
    var mbCount: Int { mbCols * mbRows }
}

/// What a capture is coded as.
enum CodecFrameKind: Equatable {
    /// Every frame on its own (Motion JPEG, DV): no prediction at all.
    case intraOnly
    /// A keyframe in a predicted stream.
    case key
    /// A keyframe the decoder never receives (datamosh).
    case droppedKey
    /// A frame predicted from the previous one.
    case predicted
}

/// Motion vector of one macroblock, in half luma pixels.
struct MotionVector: Equatable, Hashable {
    var dx: Int32 = 0
    var dy: Int32 = 0
}

/// What a decoder gets of a predicted frame. Never changed once made, so
/// copies of the state share it.
struct CodedFrame {
    let vectors: [MotionVector]
    let whole: [Bool]
    let residual: CodecPicture
    /// The quantizer step (for the deblocking filter).
    let step: Float
    /// Enough of the picture moves for it to be worth repeating.
    let moves: Bool
}

/// The codec's state between frames.
final class CodecState {
    let geometry: CodecGeometry
    /// The encoder's reference: what a perfect decoder would hold.
    var encoder: CodecPicture?
    /// The decoder's reference: what this decoder actually holds.
    var decoder: CodecPicture?
    /// The previous frame's vectors (the motion search's first guess).
    var vectors: [MotionVector]
    /// The decoder's picture differs from the encoder's.
    var diverged = false
    /// Bits waiting in the encoder's buffer (the Bitrate limit): what the
    /// frames since the last keyframe spent beyond their share.
    var bufferFill: Double = 0
    /// The quantizer step of the picture the decoder shows (it stays the
    /// same picture through frames the encoder skips).
    var shownStep: Float = 0
    /// Repeat motion: the frame the decoder is stuck on, and how many times
    /// it has been given it again.
    var repeated: (frame: CodedFrame, times: Int)?
    /// The last keyframe or cut (repeats start over there), and how many
    /// predicted frames have come since.
    var restartedAt = 0
    var sinceRestart = 0

    init(geometry: CodecGeometry) {
        self.geometry = geometry
        vectors = Array(repeating: MotionVector(), count: geometry.mbCount)
    }

    func copy() -> CodecState {
        let s = CodecState(geometry: geometry)
        s.encoder = encoder?.copy()
        s.decoder = decoder === encoder ? s.encoder : decoder?.copy()
        s.vectors = vectors
        s.diverged = diverged
        s.bufferFill = bufferFill
        s.shownStep = shownStep
        s.repeated = repeated
        s.restartedAt = restartedAt
        s.sinceRestart = sinceRestart
        return s
    }
}

enum DigitalCodec {

    // MARK: - quantization

    /// JPEG reference tables (ITU T.81 Annex K), natural order.
    static let lumaTable: [Float] = [
        16, 11, 10, 16, 24, 40, 51, 61,
        12, 12, 14, 19, 26, 58, 60, 55,
        14, 13, 16, 24, 40, 57, 69, 56,
        14, 17, 22, 29, 51, 87, 80, 62,
        18, 22, 37, 56, 68, 109, 103, 77,
        24, 35, 55, 64, 81, 104, 113, 92,
        49, 64, 78, 87, 103, 121, 120, 101,
        72, 92, 95, 98, 112, 100, 103, 99,
    ]
    static let chromaTable: [Float] = [
        17, 18, 24, 47, 99, 99, 99, 99,
        18, 21, 26, 66, 99, 99, 99, 99,
        24, 26, 56, 99, 99, 99, 99, 99,
        47, 66, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99,
    ]

    /// The quantizer scale (a multiple of the reference tables) for the
    /// Quality control: 25× at 0 (JPEG quality 2) to 0.1× at 1 (JPEG 95).
    /// Measured damage grows with the square root of the step (mean error
    /// ∝ scale^0.51 across the whole range), so the square root is what
    /// runs linearly: every step of the slider changes the damage by the
    /// same amount. JPEG's own quality number (used before 0.19) spent
    /// two thirds of the damage in its bottom tenth.
    static let scaleRoots: (worst: Double, best: Double) = (5, 0.1.squareRoot())
    static func tableScale(quality: Double) -> Float {
        let q = min(1, max(0, quality))
        let r = scaleRoots.worst + (scaleRoots.best - scaleRoots.worst) * q
        return Float(r * r)
    }

    /// A Quality value from before 0.19 (JPEG quality 2 + 93u), as today's
    /// slider value giving the same quantizer.
    static func qualityFromJPEGScale(_ old: Double) -> Double {
        let q = 2 + 93 * min(1, max(0, old))
        let scale = (q < 50 ? 5000 / q : 200 - 2 * q) / 100
        return min(1, max(0, (scaleRoots.worst - scale.squareRoot()) / (scaleRoots.worst - scaleRoots.best)))
    }

    /// Step sizes for one frame. Keyframes use the perceptual tables;
    /// differences use a flat step, as MPEG's non-intra matrix does.
    struct Steps {
        var luma: [Float]
        var chroma: [Float]
        var inter: Float
        /// The transform's size the tables are for.
        let block: Int
        /// The multiple of the reference tables.
        let scale: Float
        /// Block averages kept fine whatever the scale (a stream with
        /// keyframes), or quantized along with the rest (JPEG).
        let fineAverages: Bool

        init(quality: Double, squeeze: Float, block: Int = 8, fineAverages: Bool = false) {
            self.init(scale: tableScale(quality: quality) * squeeze, block: block, fineAverages: fineAverages)
        }

        init(scale s: Float, block: Int = 8, fineAverages: Bool = false) {
            self.block = block
            self.fineAverages = fineAverages
            scale = s
            luma = table(lumaTable, block: block).map { max(1, ($0 * s).rounded()) }
            chroma = table(chromaTable, block: block).map { max(1, ($0 * s).rounded()) }
            inter = max(1, 16 * s * blockGain(block))
            if fineAverages {
                let average = averageStep(scale: s) * blockGain(block)
                luma[0] = max(1, average.rounded()); chroma[0] = luma[0]
            }
        }

        /// The same kind of steps at another scale.
        func at(scale s: Float) -> Steps { Steps(scale: s, block: block, fineAverages: fineAverages) }
    }

    /// The scale of a real encoder's coarsest quantizer (MPEG and H.263's
    /// 31: a difference step of 62) — Quality 65%.
    static let coarsestRealScale: Float = 62.0 / 16
    /// The step of a block's average in a stream with keyframes. MPEG-1,
    /// H.263 and MPEG-4 all send it in steps of 8 (one brightness level)
    /// however coarse everything else gets, which is why starved video goes
    /// soft and blocky but keeps its colors. Below Quality 65%, past where
    /// real encoders stop, it coarsens too, slowly at first and by the
    /// bottom as far as JPEG's would: flat slabs of the wrong color. (With
    /// it held fine, everything under 45% looked the same.)
    static func averageStep(scale: Float) -> Float {
        8 * pow(max(1, scale / coarsestRealScale), 2.1)
    }

    /// A difference coefficient's level, as H.263 quantizes: nothing until
    /// it passes 1.25 steps, so small changes and noise send nothing and
    /// blocks go stale instead of filling with stray patterns.
    @inline(__always) static func differenceLevel(_ c: Float, _ step: Float) -> Float {
        let q = abs(c) / step - 0.25
        return q < 1 ? 0 : (c < 0 ? -q.rounded(.down) : q.rounded(.down))
    }
    /// The value it decodes to: the middle of what rounds to that level.
    @inline(__always) static func differenceValue(_ level: Float, _ step: Float) -> Float {
        level == 0 ? 0 : (level < 0 ? level - 0.5 : level + 0.5) * step
    }

    /// A reference table for an n×n transform: each coefficient takes the
    /// step of the 8×8 one at the same spatial frequency (between two, for
    /// 16×16), times `blockGain`.
    static func table(_ base: [Float], block n: Int) -> [Float] {
        guard n != 8 else { return base }
        let gain = blockGain(n)
        var out = [Float](repeating: 0, count: n * n)
        for v in 0..<n {
            for u in 0..<n {
                let fu = Float(u) * 8 / Float(n), fv = Float(v) * 8 / Float(n)
                let u0 = min(7, Int(fu)), v0 = min(7, Int(fv))
                let u1 = min(7, u0 + 1), v1 = min(7, v0 + 1)
                let tu = fu - Float(u0), tv = fv - Float(v0)
                let top = base[v0 * 8 + u0] + (base[v0 * 8 + u1] - base[v0 * 8 + u0]) * tu
                let bottom = base[v1 * 8 + u0] + (base[v1 * 8 + u1] - base[v1 * 8 + u0]) * tu
                out[v * n + u] = (top + (bottom - top) * tv) * gain
            }
        }
        return out
    }

    /// How the steps grow with the transform's size. An orthonormal
    /// transform's coefficients grow with its size (a flat block's average
    /// is n times its level), so the same step is finer in a big block and
    /// coarser in a small one; this keeps the damage at one Quality about
    /// the same whatever the block.
    static func blockGain(_ n: Int) -> Float { pow(Float(n) / 8, blockGainPower) }
    static let blockGainPower: Float = 0.5

    // MARK: - DCT

    /// Orthonormal 8-point DCT-II basis, C[u * 8 + x].
    static let basis: [Float] = makeBasis(8)
    static let basis4: [Float] = makeBasis(4)
    static let basis16: [Float] = makeBasis(16)

    /// The n-point basis, C[u * n + x].
    static func basis(_ n: Int) -> [Float] { n == 4 ? basis4 : (n == 16 ? basis16 : basis) }

    static func makeBasis(_ n: Int) -> [Float] {
        var c = [Float](repeating: 0, count: n * n)
        for u in 0..<n {
            let a = u == 0 ? (1.0 / Double(n)).squareRoot() : (2.0 / Double(n)).squareRoot()
            for x in 0..<n {
                c[u * n + x] = Float(a * cos(Double(2 * x + 1) * Double(u) * .pi / Double(2 * n)))
            }
        }
        return c
    }

    /// out[u,v] = Σ C[u,x] C[v,y] in[x,y] — `input` row-major with `stride`.
    @inline(__always)
    static func forwardDCT(_ input: UnsafePointer<Float>, stride: Int,
                           _ out: UnsafeMutablePointer<Float>, _ tmp: UnsafeMutablePointer<Float>,
                           _ c: UnsafePointer<Float>, n: Int = 8) {
        // Rows: tmp[y, u] = Σx C[u,x] in[y,x]
        for y in 0..<n {
            let row = input + y * stride
            for u in 0..<n {
                let cu = c + u * n
                var s: Float = 0
                for x in 0..<n { s += cu[x] * row[x] }
                tmp[y * n + u] = s
            }
        }
        // Columns: out[v, u] = Σy C[v,y] tmp[y,u]
        for v in 0..<n {
            let cv = c + v * n
            for u in 0..<n {
                var s: Float = 0
                for y in 0..<n { s += cv[y] * tmp[y * n + u] }
                out[v * n + u] = s
            }
        }
    }

    /// The inverse: out[y,x] = Σ C[v,y] C[u,x] coef[v,u].
    @inline(__always)
    static func inverseDCT(_ coef: UnsafePointer<Float>, _ out: UnsafeMutablePointer<Float>,
                           stride: Int, _ tmp: UnsafeMutablePointer<Float>,
                           _ c: UnsafePointer<Float>, n: Int = 8) {
        // Columns: tmp[y, u] = Σv C[v,y] coef[v,u]
        for y in 0..<n {
            for u in 0..<n {
                var s: Float = 0
                for v in 0..<n { s += c[v * n + y] * coef[v * n + u] }
                tmp[y * n + u] = s
            }
        }
        // Rows: out[y, x] = Σu C[u,x] tmp[y,u]
        for y in 0..<n {
            let row = out + y * stride
            for x in 0..<n {
                var s: Float = 0
                for u in 0..<n { s += c[u * n + x] * tmp[y * n + u] }
                row[x] = s
            }
        }
    }

    /// Run `body(row)` for every row of n×n tiles in a plane, across cores.
    /// Each row gets its own scratch (3 × n² floats).
    static func forEachTileRow(_ rows: Int, block n: Int = 8,
                               _ body: (Int, UnsafeMutablePointer<Float>) -> Void) {
        DispatchQueue.concurrentPerform(iterations: rows) { r in
            let scratch = UnsafeMutablePointer<Float>.allocate(capacity: 3 * n * n)
            defer { scratch.deallocate() }
            body(r, scratch)
        }
    }

    // MARK: - keyframes

    /// Code `source` with no prediction into `recon`.
    static func codeIntra(_ source: CodecPicture, into recon: CodecPicture, steps: Steps) {
        let n = steps.block, nn = n * n
        basis(n).withUnsafeBufferPointer { cb in
            let c = cb.baseAddress!
            for (i, (src, dst)) in zip(source.planes, recon.planes).enumerated() {
                let table = i == 0 ? steps.luma : steps.chroma
                table.withUnsafeBufferPointer { tp in
                    let t = tp.baseAddress!
                    let w = src.width
                    forEachTileRow(src.height / n, block: n) { ty, scratch in
                        let block = scratch, coef = scratch + nn, tmp = scratch + 2 * nn
                        for tx in 0..<(w / n) {
                            let origin = ty * n * w + tx * n
                            for y in 0..<n {
                                for x in 0..<n { block[y * n + x] = src.data[origin + y * w + x] - 128 }
                            }
                            // (The usual size by its number, so the
                            // compiler unrolls it: a little faster.)
                            if n == 8 { forwardDCT(block, stride: 8, coef, tmp, c, n: 8) }
                            else { forwardDCT(block, stride: n, coef, tmp, c, n: n) }
                            for k in 0..<nn {
                                // JPEG rounding: to the nearest step.
                                coef[k] = (coef[k] / t[k]).rounded() * t[k]
                            }
                            if n == 8 { inverseDCT(coef, block, stride: 8, tmp, c, n: 8) }
                            else { inverseDCT(coef, block, stride: n, tmp, c, n: n) }
                            for y in 0..<n {
                                for x in 0..<n {
                                    dst.data[origin + y * w + x] = (block[y * n + x] + 128).rounded().clamped(0, 255)
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - prediction

    /// Sum of absolute differences between the source macroblock at
    /// (bx, by) and the reference displaced by (dx, dy), giving up past
    /// `limit`.
    @inline(__always)
    static func sad(_ src: CodecPlane, _ ref: CodecPlane, bx: Int, by: Int,
                    dx: Int, dy: Int, limit: Float, size m: Int = 16) -> Float {
        let w = src.width
        let rx = bx + dx, ry = by + dy
        var total: Float = 0
        if rx >= 0, ry >= 0, rx + m <= ref.width, ry + m <= ref.height {
            for y in 0..<m {
                let s = src.data + (by + y) * w + bx
                let r = ref.data + (ry + y) * w + rx
                for x in 0..<m { total += abs(s[x] - r[x]) }
                if total >= limit { return total }
            }
        } else {
            for y in 0..<m {
                let s = src.data + (by + y) * w + bx
                for x in 0..<m { total += abs(s[x] - ref.clamped(rx + x, ry + y)) }
                if total >= limit { return total }
            }
        }
        return total
    }

    static let searchRange = 24

    /// As `sad`, against the reference displaced by half pixels: between
    /// pixels, the mean of the two (or four) around.
    @inline(__always)
    static func halfSAD(_ src: CodecPlane, _ ref: CodecPlane, bx: Int, by: Int,
                        hx: Int, hy: Int, limit: Float, size m: Int) -> Float {
        let fx = hx & 1, fy = hy & 1
        let rx = bx + (hx >> 1), ry = by + (hy >> 1)
        if fx == 0 && fy == 0 { return sad(src, ref, bx: bx, by: by, dx: hx >> 1, dy: hy >> 1, limit: limit, size: m) }
        let w = src.width
        var total: Float = 0
        let inside = rx >= 0 && ry >= 0 && rx + m + 1 <= ref.width && ry + m + 1 <= ref.height
        for y in 0..<m {
            let s = src.data + (by + y) * w + bx
            if inside {
                let a = ref.data + (ry + y) * w + rx, b = a + fy * w
                for x in 0..<m { total += abs(s[x] - (a[x] + a[x + fx] + b[x] + b[x + fx]) / 4) }
            } else {
                for x in 0..<m {
                    let v = ref.clamped(rx + x, ry + y) + ref.clamped(rx + x + fx, ry + y)
                        + ref.clamped(rx + x, ry + y + fy) + ref.clamped(rx + x + fx, ry + y + fy)
                    total += abs(s[x] - v / 4)
                }
            }
            if total >= limit { return total }
        }
        return total
    }

    /// Bits one part of a vector costs, sent as its change from the one
    /// before (half pixels).
    @inline(__always) static func vectorPartBits(_ d: Int) -> Int {
        1 + 2 * (Int.bitWidth - abs(d).leadingZeroBitCount)
    }

    /// How a predicted frame codes each macroblock.
    struct Motion {
        var vectors: [MotionVector]
        /// Sent whole, with no prediction: the last picture has nothing
        /// close enough to start from.
        var whole: [Bool]
        /// The mean absolute error of the best prediction, per pixel.
        var error: Float
        /// How much of the picture has to be sent whole.
        var wholeShare: Float
    }

    /// Motion search for every macroblock: the colocated vector from the
    /// last frame, the left neighbor's and zero as starting points, then a
    /// shrinking diamond of whole pixels, then the half pixels around the
    /// best. A vector unlike the one before it has to earn the bits it
    /// costs (more so the coarser the quantizer), which keeps plain areas
    /// moving together. Rows run in parallel (each only uses its own left
    /// neighbor), so the result doesn't depend on the core count.
    static func searchMotion(_ source: CodecPicture, reference: CodecPicture,
                             previous: [MotionVector], geometry g: CodecGeometry, step: Float) -> Motion {
        var vectors = [MotionVector](repeating: MotionVector(), count: g.mbCount)
        var whole = [Bool](repeating: false, count: g.mbCount)
        var rowError = [Float](repeating: 0, count: g.mbRows)
        let src = source.y, ref = reference.y
        let m = g.mb
        let area = Float(m * m) / 256
        // A small bias keeps still areas still (48 for a 16×16 block).
        let stillBias = -48 * area
        let bitCost = min(12, max(1, step / 5)) * area
        // MPEG-2's reference encoder's rule (Test Model 5): a block is sent
        // whole when the prediction is bad (a mean square error over 64)
        // and worse than the block's own spread around its average.
        let badError = 64 * Float(m * m)
        // 4:1:1's color blocks are two macroblocks wide, so those pair up.
        let pair = max(1, g.sx * g.block / m)
        vectors.withUnsafeMutableBufferPointer { vp in
            whole.withUnsafeMutableBufferPointer { wp in
                rowError.withUnsafeMutableBufferPointer { ep in
                    let out = vp.baseAddress!, modes = wp.baseAddress!, err = ep.baseAddress!
                    DispatchQueue.concurrentPerform(iterations: g.mbRows) { my in
                        var left = MotionVector()
                        var sum: Float = 0
                        var pairPredicted: Float = 0, pairOwn: Float = 0, pairSize: Float = 0
                        for mx in 0..<g.mbCols {
                            let bx = mx * m, by = my * m
                            let r = searchRange
                            func bias(_ hx: Int, _ hy: Int) -> Float {
                                (hx == 0 && hy == 0 ? stillBias : 0)
                                    + bitCost * Float(vectorPartBits(hx - Int(left.dx)) + vectorPartBits(hy - Int(left.dy)))
                            }
                            func cost(_ v: (Int, Int), _ limit: Float) -> Float {
                                guard abs(v.0) <= r, abs(v.1) <= r else { return .infinity }
                                let b = bias(2 * v.0, 2 * v.1)
                                return sad(src, ref, bx: bx, by: by, dx: v.0, dy: v.1, limit: limit - b, size: m) + b
                            }
                            var best = (0, 0)
                            var bestCost = cost(best, .infinity)
                            for cand in [previous[my * g.mbCols + mx], left] {
                                let v = (Int(cand.dx) >> 1, Int(cand.dy) >> 1)
                                if v == best { continue }
                                let cst = cost(v, bestCost)
                                if cst < bestCost { bestCost = cst; best = v }
                            }
                            var step = 8
                            while step >= 1 {
                                var moved = true
                                var guardCount = 0
                                while moved && guardCount < 8 {
                                    moved = false
                                    guardCount += 1
                                    for d in [(step, 0), (-step, 0), (0, step), (0, -step)] {
                                        let v = (best.0 + d.0, best.1 + d.1)
                                        let cst = cost(v, bestCost)
                                        if cst < bestCost { bestCost = cst; best = v; moved = true }
                                    }
                                }
                                step /= 2
                            }
                            let center = (2 * best.0, 2 * best.1)
                            var half = center
                            for dy in -1...1 {
                                for dx in -1...1 where dx != 0 || dy != 0 {
                                    let v = (center.0 + dx, center.1 + dy)
                                    let b = bias(v.0, v.1)
                                    let cst = halfSAD(src, ref, bx: bx, by: by, hx: v.0, hy: v.1,
                                                      limit: bestCost - b, size: m) + b
                                    if cst < bestCost { bestCost = cst; half = v }
                                }
                            }
                            let mv = MotionVector(dx: Int32(half.0), dy: Int32(half.1))
                            out[my * g.mbCols + mx] = mv
                            left = mv
                            let judged = judge(src, ref, bx: bx, by: by, hx: half.0, hy: half.1, size: m)
                            sum += judged.error
                            pairPredicted += judged.predicted; pairOwn += judged.own; pairSize += 1
                            if (mx + 1) % pair == 0 || mx == g.mbCols - 1 {
                                let isWhole = pairPredicted > badError * pairSize && pairOwn < pairPredicted
                                for k in (mx + 1 - Int(pairSize))...mx { modes[my * g.mbCols + k] = isWhole }
                                pairPredicted = 0; pairOwn = 0; pairSize = 0
                            }
                        }
                        err[my] = sum
                    }
                }
            }
        }
        let total = rowError.reduce(0, +)
        return Motion(vectors: vectors, whole: whole, error: total / Float(g.lumaW * g.lumaH),
                      wholeShare: Float(whole.lazy.filter { $0 }.count) / Float(max(1, g.mbCount)))
    }

    /// A macroblock against its best prediction: the sum of absolute
    /// errors, the sum of their squares, and the squares of the block's own
    /// spread around its average.
    private static func judge(_ src: CodecPlane, _ ref: CodecPlane, bx: Int, by: Int, hx: Int, hy: Int,
                              size m: Int) -> (error: Float, predicted: Float, own: Float) {
        let fx = hx & 1, fy = hy & 1, rx = bx + (hx >> 1), ry = by + (hy >> 1)
        let w = src.width
        var error: Float = 0, predicted: Float = 0, total: Float = 0, squares: Float = 0
        let inside = rx >= 0 && ry >= 0 && rx + m + 1 <= ref.width && ry + m + 1 <= ref.height
        for y in 0..<m {
            let s = src.data + (by + y) * w + bx
            for x in 0..<m {
                let v: Float
                if inside {
                    let a = ref.data + (ry + y) * w + rx + x, b = a + fy * w
                    v = (a[0] + a[fx] + b[0] + b[fx]) / 4
                } else {
                    v = (ref.clamped(rx + x, ry + y) + ref.clamped(rx + x + fx, ry + y)
                         + ref.clamped(rx + x, ry + y + fy) + ref.clamped(rx + x + fx, ry + y + fy)) / 4
                }
                let d = s[x] - v
                error += abs(d); predicted += d * d
                total += s[x]; squares += s[x] * s[x]
            }
        }
        return (error, predicted, max(0, squares - total * total / Float(m * m)))
    }

    /// A luma vector's part as half pixels of a plane `f` times smaller. In
    /// between, it goes to the half pixel, as H.263 does.
    @inline(__always) static func scaledVector(_ v: Int32, by f: Int) -> Int {
        guard f > 1 else { return Int(v) }
        let v = Int(v)
        let lo = Int((Double(v) / Double(f)).rounded(.down)), rest = v - lo * f
        if rest * 2 == f { return lo & 1 == 0 ? lo + 1 : lo }
        return rest * 2 > f ? lo + 1 : lo
    }

    /// Fill `prediction` with `reference` moved by each macroblock's
    /// vector; mid-gray (what a whole block's coefficients are taken from)
    /// for the ones sent whole. Between pixels the prediction is the mean
    /// of its neighbors, rounded up on even frames and down on odd ones, as
    /// MPEG-4 alternates it: always up would brighten a picture that is
    /// passed along for hundreds of frames, which a datamosh's is.
    static func compensate(_ reference: CodecPicture, vectors: [MotionVector], whole: [Bool], index: Int,
                           geometry g: CodecGeometry, into prediction: CodecPicture) {
        let down: Float = index & 1 == 0 ? 0 : 1
        for (i, (ref, dst)) in zip(reference.planes, prediction.planes).enumerated() {
            let fx = i == 0 ? 1 : g.sx, fy = i == 0 ? 1 : g.sy
            let bw = g.mb / fx, bh = g.mb / fy
            let w = dst.width
            DispatchQueue.concurrentPerform(iterations: g.mbRows) { my in
                for mx in 0..<g.mbCols {
                    let k = my * g.mbCols + mx
                    let x0 = mx * bw, y0 = my * bh
                    let y1 = min(dst.height, y0 + bh), n = min(w, x0 + bw) - x0
                    guard n > 0, y0 < y1 else { continue }
                    if whole[k] {
                        for y in y0..<y1 { (dst.data + y * w + x0).update(repeating: 128, count: n) }
                        continue
                    }
                    let hx = scaledVector(vectors[k].dx, by: fx), hy = scaledVector(vectors[k].dy, by: fy)
                    let px = hx & 1, py = hy & 1, dx = hx >> 1, dy = hy >> 1
                    let inside = x0 + dx >= 0 && x0 + dx + n + 1 <= w && y0 + dy >= 0 && y1 + dy + 1 <= ref.height
                    for y in y0..<y1 {
                        let out = dst.data + y * w + x0
                        if inside {
                            let a = ref.data + (y + dy) * w + x0 + dx, b = a + py * w
                            switch (px, py) {
                            case (0, 0): out.update(from: a, count: n)
                            case (1, 0): for x in 0..<n { out[x] = ((a[x] + a[x + 1] + 1 - down) / 2).rounded(.down) }
                            case (0, _): for x in 0..<n { out[x] = ((a[x] + b[x] + 1 - down) / 2).rounded(.down) }
                            default:
                                for x in 0..<n {
                                    out[x] = ((a[x] + a[x + 1] + b[x] + b[x + 1] + 2 - down) / 4).rounded(.down)
                                }
                            }
                        } else {
                            for x in 0..<n {
                                let sx = x0 + x + dx, sy = y + dy
                                if px == 0 && py == 0 { out[x] = ref.clamped(sx, sy); continue }
                                let v = ref.clamped(sx, sy) + ref.clamped(sx + px, sy)
                                    + ref.clamped(sx, sy + py) + ref.clamped(sx + px, sy + py)
                                // (One way between, each pixel counts twice.)
                                out[x] = px == 1 && py == 1 ? ((v + 2 - down) / 4).rounded(.down)
                                    : ((v / 2 + 1 - down) / 2).rounded(.down)
                            }
                        }
                    }
                }
            }
            // Color planes padded past the last macroblock follow the edge.
            if bw * g.mbCols < w || bh * g.mbRows < dst.height {
                for y in 0..<dst.height {
                    for x in 0..<w where x >= bw * g.mbCols || y >= bh * g.mbRows {
                        dst.data[y * w + x] = dst.clamped(min(x, bw * g.mbCols - 1), min(y, bh * g.mbRows - 1))
                    }
                }
            }
        }
    }

    /// The macroblock a tile belongs to, in plane `plane`.
    @inline(__always)
    static func macroblock(ofTile tx: Int, _ ty: Int, plane: Int, geometry g: CodecGeometry) -> Int {
        let fx = plane == 0 ? 1 : g.sx, fy = plane == 0 ? 1 : g.sy
        return min(g.mbRows - 1, ty * g.block * fy / g.mb) * g.mbCols + min(g.mbCols - 1, tx * g.block * fx / g.mb)
    }

    /// Quantize the difference between `source` and `prediction`, writing
    /// the difference the decoder reconstructs into `residual`. Blocks sent
    /// whole go through a keyframe's tables.
    static func codeResidual(_ source: CodecPicture, prediction: CodecPicture, steps: Steps, whole: [Bool],
                             geometry g: CodecGeometry, into residual: CodecPicture) {
        let n = steps.block, nn = n * n, step = steps.inter
        basis(n).withUnsafeBufferPointer { cb in
            let c = cb.baseAddress!
            for (i, (src, (pred, dst))) in zip(source.planes, zip(prediction.planes, residual.planes)).enumerated() {
                let w = src.width
                (i == 0 ? steps.luma : steps.chroma).withUnsafeBufferPointer { tp in
                    let t = tp.baseAddress!
                    forEachTileRow(src.height / n, block: n) { ty, scratch in
                        let block = scratch, coef = scratch + nn, tmp = scratch + 2 * nn
                        for tx in 0..<(w / n) {
                            let origin = ty * n * w + tx * n
                            for y in 0..<n {
                                for x in 0..<n {
                                    let k = origin + y * w + x
                                    block[y * n + x] = src.data[k] - pred.data[k]
                                }
                            }
                            if n == 8 { forwardDCT(block, stride: 8, coef, tmp, c, n: 8) }
                            else { forwardDCT(block, stride: n, coef, tmp, c, n: n) }
                            var any = false
                            if whole[macroblock(ofTile: tx, ty, plane: i, geometry: g)] {
                                for k in 0..<nn {
                                    let level = (coef[k] / t[k]).rounded()
                                    coef[k] = level * t[k]
                                    if level != 0 { any = true }
                                }
                            } else {
                                for k in 0..<nn {
                                    let level = differenceLevel(coef[k], step)
                                    coef[k] = differenceValue(level, step)
                                    if level != 0 { any = true }
                                }
                            }
                            if any {
                                if n == 8 { inverseDCT(coef, dst.data + origin, stride: w, tmp, c, n: 8) }
                                else { inverseDCT(coef, dst.data + origin, stride: w, tmp, c, n: n) }
                            } else {
                                for y in 0..<n {
                                    (dst.data + origin + y * w).update(repeating: 0, count: n)
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// recon = clamp(round(prediction + residual)), skipping lost macroblocks'
    /// residual when `lost` is given. `fade` weakens the residual, except in
    /// the macroblocks sent `whole` (theirs is the picture itself).
    static func reconstruct(prediction: CodecPicture, residual: CodecPicture,
                            lost: [Bool]?, fade: (amount: Float, whole: [Bool])? = nil,
                            geometry g: CodecGeometry, into recon: CodecPicture) {
        for (i, (pred, (res, dst))) in zip(prediction.planes, zip(residual.planes, recon.planes)).enumerated() {
            let fx = i == 0 ? 1 : g.sx, fy = i == 0 ? 1 : g.sy
            let w = dst.width
            let m = g.mb
            DispatchQueue.concurrentPerform(iterations: dst.height) { y in
                let my = min(g.mbRows - 1, y * fy / m)
                for x in 0..<w {
                    let k = y * w + x
                    var v = pred.data[k]
                    let mb = my * g.mbCols + min(g.mbCols - 1, x * fx / m)
                    if lost?[mb] != true {
                        if let fade, !fade.whole[mb] { v += res.data[k] * fade.amount } else { v += res.data[k] }
                    }
                    dst.data[k] = v.rounded().clamped(0, 255)
                }
            }
        }
    }

    // MARK: - errors

    /// The seed of something random under the Pattern control: pattern 1 is
    /// the seed itself, every other number another draw altogether.
    static func seed(_ base: UInt64, pattern: Int) -> UInt64 {
        guard pattern > 1 else { return base }
        var mix = SplitMix(seed: base ^ UInt64(pattern) &* 0xA076_1D64_78BD_642F)
        return mix.next()
    }

    /// Where Data loss falls (the Loss pattern control).
    enum LossPattern: Int {
        /// Runs of blocks in reading order: a stream's lost packets.
        case packets = 0
        /// DV tape dropouts: each track's blocks lie scattered over five
        /// rectangles of the picture.
        case dvTape
        /// One of a DV deck's two heads clogged: every other track.
        case cloggedHead
    }

    /// Which macroblocks frame `index` loses: runs of blocks (a lost packet
    /// or a damaged stretch of tape), mostly short, sometimes a row or more.
    /// `draw` is the Pattern control.
    static func lostBlocks(amount: Double, index: Int, geometry g: CodecGeometry,
                           pattern: LossPattern = .packets, draw: Int = 1) -> [Bool]? {
        guard amount > 0 else { return nil }
        switch pattern {
        case .packets: break
        case .dvTape: return dvTapeLoss(amount: amount, index: index, geometry: g, draw: draw)
        case .cloggedHead: return cloggedHeadLoss(amount: amount, index: index, geometry: g, draw: draw)
        }
        var lost = [Bool](repeating: false, count: g.mbCount)
        var rng = SplitMix(seed: seed(UInt64(bitPattern: Int64(index)) &* 0x9E37_79B9 ^ 0x10C5, pattern: draw))
        let meanRun = 1 + Double(g.mbCols) * 2 / 3
        let start = min(1, amount * 0.3 / meanRun)
        var i = 0
        var any = false
        while i < g.mbCount {
            if rng.unit() < start {
                let u = rng.unit()
                let run = 1 + Int(u * u * Double(2 * g.mbCols))
                for j in i..<min(g.mbCount, i + run) { lost[j] = true }
                any = true
                i += run
            } else {
                i += 1
            }
        }
        return any ? lost : nil
    }

    // DV's layout (SMPTE 314M, 525/60): the picture is 50 superblocks, 5
    // across and 10 down, each 27 macroblocks. A frame is 10 tracks on
    // the tape. Track i holds, block by block in step, the superblocks at
    // rows i+2, i+6, i+8, i and i+4 of columns 2, 1, 3, 0 and 4: a stretch
    // of one track is the same stretch of five rectangles spread over the
    // picture. Row i's superblocks all lie on tracks of i's parity, so a
    // deck's two heads (alternate tracks) each own every other band.
    static let dvRows = 10, dvColumns = 5
    /// On tape, a patch holds the last picture the decoder showed, which
    /// could reach back without limit. Every this many captures the tape
    /// reads clean (a clogged head clears for a moment, as they do), so a
    /// frame's picture never depends on more than that much before it.
    static let tapeRefresh = 24
    static let dvTrackOrder: [(rowOffset: Int, column: Int)] = [(2, 2), (6, 1), (8, 3), (0, 0), (4, 4)]

    /// The macroblocks of superblock (row, column), in the order DV writes
    /// them: down the first column of blocks, up the next, and so on.
    static func dvSuperblock(row: Int, column: Int, geometry g: CodecGeometry) -> [Int] {
        let rows = min(dvRows, g.mbRows), cols = min(dvColumns, g.mbCols)
        guard row < rows, column < cols else { return [] }
        let y0 = row * g.mbRows / rows, y1 = (row + 1) * g.mbRows / rows
        let x0 = column * g.mbCols / cols, x1 = (column + 1) * g.mbCols / cols
        var out: [Int] = []
        out.reserveCapacity((y1 - y0) * (x1 - x0))
        for x in x0..<x1 {
            let ys = (x - x0) % 2 == 0 ? Array(y0..<y1) : Array((y0..<y1).reversed())
            for y in ys { out.append(y * g.mbCols + x) }
        }
        return out
    }

    /// Mark the stretch [from, to) (fractions of a track) of track `track`.
    static func loseDVStretch(track: Int, from: Double, to: Double, geometry g: CodecGeometry,
                              into lost: inout [Bool]) {
        let rows = min(dvRows, g.mbRows)
        for (offset, column) in dvTrackOrder {
            let blocks = dvSuperblock(row: (track + offset * rows / dvRows) % rows, column: column, geometry: g)
            guard !blocks.isEmpty else { continue }
            let a = Int((from * Double(blocks.count)).rounded(.down))
            let b = max(a + 1, Int((to * Double(blocks.count)).rounded(.up)))
            for k in a..<min(blocks.count, b) { lost[blocks[k]] = true }
        }
    }

    /// DV tape dropouts: short stretches of single tracks, now and then a
    /// whole track, and scratches along the tape, which cross every track
    /// at the same place and stay for a while.
    static func dvTapeLoss(amount: Double, index: Int, geometry g: CodecGeometry, draw: Int = 1) -> [Bool]? {
        guard index % tapeRefresh != 0 else { return nil }
        var lost = [Bool](repeating: false, count: g.mbCount)
        var any = false
        var rng = SplitMix(seed: seed(UInt64(bitPattern: Int64(index)) &* 0x9E37_79B9 ^ 0xD7A9E, pattern: draw))
        for track in 0..<dvRows where rng.unit() < amount * 0.6 {
            let u = rng.unit()
            if u > 1 - 0.25 * amount {
                loseDVStretch(track: track, from: 0, to: 1, geometry: g, into: &lost)
            } else {
                let start = rng.unit(), v = rng.unit()
                loseDVStretch(track: track, from: start, to: min(1, start + 0.04 + 0.5 * v * v * amount),
                              geometry: g, into: &lost)
            }
            any = true
        }
        // A scratch: the same few blocks of every track, for about half a
        // second of tape.
        var slow = SplitMix(seed: seed(UInt64(bitPattern: Int64(index / 14)) &* 0xC2B2_AE3D ^ 0x5C4A7C, pattern: draw))
        if slow.unit() < amount * 0.7 {
            let start = slow.unit() * 0.94, width = 0.04 + 0.1 * slow.unit() * amount
            for track in 0..<dvRows {
                loseDVStretch(track: track, from: start, to: start + width, geometry: g, into: &lost)
            }
            any = true
        }
        return any ? lost : nil
    }

    /// A clogged head: the odd tracks read badly, more or less so as the
    /// dirt shifts. Their bands lose runs of blocks; badly clogged, all.
    static func cloggedHeadLoss(amount: Double, index: Int, geometry g: CodecGeometry, draw: Int = 1) -> [Bool]? {
        guard index % tapeRefresh != 0 else { return nil }
        var lost = [Bool](repeating: false, count: g.mbCount)
        var any = false
        // How bad it is right now: drifting over a second or so.
        func level(_ step: Int) -> Double {
            var r = SplitMix(seed: seed(UInt64(bitPattern: Int64(step)) &* 0xA24B_AED4 ^ 0xC106, pattern: draw))
            return r.unit()
        }
        let t = Double(index) / 24
        let i0 = Int(t.rounded(.down)), f = t - Double(i0)
        let drift = level(i0) + (level(i0 + 1) - level(i0)) * f * f * (3 - 2 * f)
        let clog = min(1, amount * (0.7 + 0.6 * drift))
        let chance = min(1, clog * clog * 1.6)
        var rng = SplitMix(seed: seed(UInt64(bitPattern: Int64(index)) &* 0x9E37_79B9 ^ 0xC106_6ED, pattern: draw))
        let rows = min(dvRows, g.mbRows), cols = min(dvColumns, g.mbCols)
        for row in stride(from: 1, to: rows, by: 2) {
            for column in 0..<cols {
                let blocks = dvSuperblock(row: row, column: column, geometry: g)
                var k = 0
                while k < blocks.count {
                    let run = 1 + Int(rng.unit() * 6)
                    if rng.unit() < chance {
                        for j in k..<min(blocks.count, k + run) { lost[blocks[j]] = true }
                        any = true
                    }
                    k += run
                }
            }
        }
        return any ? lost : nil
    }

    // MARK: - concealment (what the decoder puts where data was lost)

    enum Concealment: Int {
        /// The same place in the last picture (or, between keyframes, the
        /// last picture moved by a guessed vector).
        case lastPicture = 0
        /// Nothing: flat gray.
        case gray
        /// Nothing: an all-zero picture, which is green.
        case green
        /// The row of pixels above the gap, repeated down through it.
        case stretched
    }

    /// Fill the lost macroblocks of `target` (modes other than the last
    /// picture, which the caller has already put there). A stretch from a
    /// lost block above carries on down; at the top edge the patch stays.
    static func conceal(_ target: CodecPicture, lost: [Bool], mode: Concealment, geometry g: CodecGeometry) {
        guard mode != .lastPicture else { return }
        for (i, plane) in target.planes.enumerated() {
            let fx = i == 0 ? 1 : g.sx, fy = i == 0 ? 1 : g.sy
            let bw = g.mb / fx, bh = g.mb / fy
            let w = plane.width
            let fill: Float = mode == .gray ? 128 : 0
            for my in 0..<g.mbRows {
                for mx in 0..<g.mbCols where lost[my * g.mbCols + mx] {
                    let x0 = mx * bw, y0 = my * bh
                    let x1 = min(w, x0 + bw), y1 = min(plane.height, y0 + bh)
                    guard x0 < x1, y0 < y1 else { continue }
                    switch mode {
                    case .stretched:
                        guard y0 > 0 else { continue }
                        for y in y0..<y1 {
                            (plane.data + y * w + x0).update(from: plane.data + (y0 - 1) * w + x0, count: x1 - x0)
                        }
                    default:
                        for y in y0..<y1 { (plane.data + y * w + x0).update(repeating: fill, count: x1 - x0) }
                    }
                }
            }
        }
    }

    // MARK: - bit errors (data that arrives damaged)

    /// One piece of damage, in the terms of the coded stream. Each is what
    /// one wrong bit does to a block codec's data: applied to the decoded
    /// picture, which by the transform's linearity is the same as decoding
    /// the damaged coefficients.
    enum BitError {
        /// A block's coefficient (u across, v down) off by `amount`: the
        /// block shows that cosine pattern. `tile` is the tile within the
        /// plane.
        case coefficient(plane: Int, tileX: Int, tileY: Int, u: Int, v: Int, amount: Float)
        /// A block's average off by `amount`. Averages are sent as the
        /// difference from the block before, so every block after it in the
        /// row is off too — or, where nothing resets the chain, the rest of
        /// the picture (`toEnd`).
        case average(plane: Int, mbX: Int, mbY: Int, amount: Float, toEnd: Bool)
        /// The decoder losing its place: the rest of the row's blocks land
        /// `by` macroblocks along.
        case displaced(mbX: Int, mbY: Int, by: Int)
    }

    /// The damage frame `index` takes.
    static func bitErrors(amount: Double, index: Int, geometry g: CodecGeometry, draw: Int = 1) -> [BitError] {
        guard amount > 0 else { return [] }
        var out: [BitError] = []
        var rng = SplitMix(seed: seed(UInt64(bitPattern: Int64(index)) &* 0x8CB9_2BA7 ^ 0xB17E_44, pattern: draw))
        let chance = 0.035 * pow(min(1, amount), 1.3)
        for my in 0..<g.mbRows {
            for mx in 0..<g.mbCols where rng.unit() < chance {
                let kind = rng.unit()
                if kind < 0.45 {
                    // A short burst of wrong coefficients.
                    let plane = [0, 0, 0, 0, 0, 0, 1, 2][Int(rng.unit() * 8)]
                    // The macroblock's first tile in that plane (luma has
                    // two rows of them).
                    let fx = plane == 0 ? 1 : g.sx, fy = plane == 0 ? 1 : g.sy
                    let tileX = mx * g.mb / fx / g.block
                    let tileY = my * g.mb / fy / g.block + (plane == 0 ? Int(rng.unit() * 2) : 0)
                    let count = 1 + Int(rng.unit() * rng.unit() * 5)
                    for n in 0..<count {
                        let a = rng.unit(), b = rng.unit()
                        let u = Int(a * a * Double(g.block)), v = Int(b * b * Double(g.block))
                        let size = Float(300 + 700 * rng.unit()) * (rng.unit() < 0.5 ? -1 : 1)
                        out.append(.coefficient(plane: plane, tileX: tileX + n, tileY: tileY,
                                                u: u, v: (u == 0 && v == 0) ? 1 : v, amount: size))
                    }
                } else if kind < 0.8 {
                    let plane = [0, 0, 1, 2][Int(rng.unit() * 4)]
                    let size = Float(15 + 75 * rng.unit()) * (rng.unit() < 0.5 ? -1 : 1)
                    out.append(.average(plane: plane, mbX: mx, mbY: my, amount: size, toEnd: rng.unit() < 0.05))
                } else {
                    out.append(.displaced(mbX: mx, mbY: my, by: 1 + Int(rng.unit() * 3)))
                }
            }
        }
        return out
    }

    /// Apply `errors` to a decoded picture, in place.
    static func damage(_ p: CodecPicture, with errors: [BitError], geometry g: CodecGeometry) {
        let planes = p.planes
        let n = g.block, basis = Self.basis(n)
        // (A wrong coefficient is as visible whatever the block: a bigger
        // transform spreads the same value over more pixels.)
        let gain = Float(n) / 8
        for error in errors {
            switch error {
            case let .coefficient(pl, tx, ty, u, v, amount):
                let plane = planes[pl]
                guard tx * n + n <= plane.width, ty * n + n <= plane.height else { continue }
                for y in 0..<n {
                    let cv = basis[v * n + y] * amount * gain
                    let row = plane.data + (ty * n + y) * plane.width + tx * n
                    for x in 0..<n { row[x] = (row[x] + cv * basis[u * n + x]).rounded().clamped(0, 255) }
                }
            case let .average(pl, mx, my, amount, toEnd):
                let plane = planes[pl]
                let fx = pl == 0 ? 1 : g.sx, fy = pl == 0 ? 1 : g.sy
                let bw = g.mb / fx, bh = g.mb / fy
                let rows = toEnd ? my..<g.mbRows : my..<(my + 1)
                for r in rows {
                    let x0 = r == my ? mx * bw : 0
                    for y in (r * bh)..<min(plane.height, (r + 1) * bh) {
                        let row = plane.data + y * plane.width
                        for x in x0..<plane.width { row[x] = (row[x] + amount).clamped(0, 255) }
                    }
                }
            case let .displaced(mx, my, by):
                for (pl, plane) in planes.enumerated() {
                    let fx = pl == 0 ? 1 : g.sx, fy = pl == 0 ? 1 : g.sy
                    let bw = g.mb / fx, bh = g.mb / fy
                    let from = mx * bw, shift = by * bw
                    guard from + shift < plane.width else { continue }
                    for y in (my * bh)..<min(plane.height, (my + 1) * bh) {
                        let row = plane.data + y * plane.width
                        // Right to left, so each pixel is read before it's
                        // written over.
                        var x = plane.width - 1
                        while x >= from + shift { row[x] = row[x - shift]; x -= 1 }
                    }
                }
            }
        }
    }

    // MARK: - added motion (vectors that never happened)

    /// The Added motion control's field for capture `index`: one vector a
    /// macroblock, in half pixels. A speed below half a pixel a frame moves
    /// on some frames and not others, so that on average it's right.
    /// `speed` is the fraction of 1/40 of the picture's width its edge
    /// moves per frame. Vectors point where the prediction reads from, so
    /// the picture moves the other way.
    static func addedMotion(kind: Int, speed: Double, index: Int, geometry g: CodecGeometry) -> [MotionVector]? {
        guard kind != 0, speed != 0, index > 0 else { return nil }
        let top = 2 * speed * Double(g.width) / 40
        let cx = Double(g.width) / 2, cy = Double(g.height) / 2
        let reach = max(cx, cy)
        var out = [MotionVector](repeating: MotionVector(), count: g.mbCount)
        var any = false
        /// This frame's whole share of a speed of `v` half pixels a frame.
        func step(_ v: Double) -> Int32 {
            Int32((Double(index) * v).rounded() - (Double(index - 1) * v).rounded())
        }
        for my in 0..<g.mbRows {
            for mx in 0..<g.mbCols {
                let x = (Double(mx * g.mb + g.mb / 2) - cx) / reach, y = (Double(my * g.mb + g.mb / 2) - cy) / reach
                let v: (Double, Double)
                switch kind {
                case 1: v = (top, 0)
                case 2: v = (0, top)
                case 3: v = (top * x, top * y)
                default: v = (-top * y, top * x)
                }
                let mv = MotionVector(dx: -step(v.0), dy: -step(v.1))
                if mv.dx != 0 || mv.dy != 0 { any = true }
                out[my * g.mbCols + mx] = mv
            }
        }
        return any ? out : nil
    }

    /// Whether the keyframe numbered `keyIndex` is thrown away.
    static func dropsKey(_ keyIndex: Int, amount: Double, draw: Int = 1) -> Bool {
        guard amount > 0, keyIndex > 0 else { return false }
        var rng = SplitMix(seed: seed(UInt64(keyIndex) &* 0xD1B5_4A32_D192_ED03 ^ 0xDA7A, pattern: draw))
        return rng.unit() < amount
    }

    // MARK: - complexity (the fixed-bitrate squeeze)

    /// How much a fixed bitrate coarsens this frame's quantizer: in
    /// proportion to how much there is to code, against a typical frame.
    static func squeeze(complexity: Float, typical: Float, strictness: Double) -> Float {
        guard strictness > 0 else { return 1 }
        let ratio = max(0.05, complexity / typical)
        return min(6, max(0.5, pow(ratio, Float(strictness))))
    }

    /// Mean absolute gradient of the luma — how much detail a keyframe holds.
    static func detail(_ p: CodecPicture, geometry g: CodecGeometry) -> Float {
        let w = p.y.width
        var rows = [Float](repeating: 0, count: g.height)
        rows.withUnsafeMutableBufferPointer { rp in
            let out = rp.baseAddress!
            DispatchQueue.concurrentPerform(iterations: g.height) { y in
                var s: Float = 0
                let row = p.y.data + y * w
                let below = p.y.data + min(g.height - 1, y + 1) * w
                for x in 0..<(g.width - 1) {
                    s += abs(row[x + 1] - row[x]) + abs(below[x] - row[x])
                }
                out[y] = s
            }
        }
        return rows.reduce(0, +) / Float(g.width * g.height)
    }

    // MARK: - a real bitrate (the Bitrate limit)

    /// The coarsest the Bitrate limit may push the quantizer (Quality 46%):
    /// about as far as real encoders' quantizers went. Blocks flatten to
    /// their averages, but the averages stay near the right color — past
    /// this, differences round to such large steps that the picture turns
    /// to posterized garbage no starved encoder ever sent. A frame that
    /// doesn't fit even so is skipped, or takes what it takes.
    static let coarsestScale: Float = 8

    /// The transform of `source` (less 128, a keyframe) or of its
    /// difference from `prediction`: every tile's coefficients, in place
    /// of its pixels. Made once, so trying a quantizer costs only a count.
    static func coefficients(of source: CodecPicture, minus prediction: CodecPicture?,
                             geometry g: CodecGeometry) -> CodecPicture {
        let out = CodecPicture(geometry: g)
        let n = g.block, nn = n * n
        basis(n).withUnsafeBufferPointer { cb in
            let c = cb.baseAddress!
            for (i, (src, dst)) in zip(source.planes, out.planes).enumerated() {
                let pred = prediction?.planes[i]
                let w = src.width
                forEachTileRow(src.height / n, block: n) { ty, scratch in
                    let block = scratch, coef = scratch + nn, tmp = scratch + 2 * nn
                    for tx in 0..<(w / n) {
                        let origin = ty * n * w + tx * n
                        for y in 0..<n {
                            for x in 0..<n {
                                let k = origin + y * w + x
                                block[y * n + x] = src.data[k] - (pred?.data[k] ?? 128)
                            }
                        }
                        forwardDCT(block, stride: n, coef, tmp, c, n: n)
                        for y in 0..<n {
                            (dst.data + origin + y * w).update(from: coef + y * n, count: n)
                        }
                    }
                }
            }
        }
        return out
    }

    /// Bits one quantized value costs in a run-length code: a few for
    /// where it is and its sign, and two more each time it doubles.
    @inline(__always) static func levelBits(_ level: Float) -> Int {
        let a = Int(abs(level))
        return a == 0 ? 0 : 2 + 2 * (Int.bitWidth - a.leadingZeroBitCount)
    }

    /// An estimate of the bits a frame takes at `steps`, from its
    /// `coefficients`: each value that survives the quantizer by its size,
    /// a keyframe's block averages as their change from the block before,
    /// and a little for every block sent. The same rounding as `codeIntra`
    /// and `codeResidual`, so it counts exactly what they will keep.
    /// `whole` marks a predicted frame's macroblocks that are coded as a
    /// keyframe's are.
    static func bits(_ coefficients: CodecPicture, steps: Steps, intra: Bool,
                     whole: (modes: [Bool], geometry: CodecGeometry)? = nil) -> Int {
        let n = steps.block, nn = n * n
        var total = 0
        for (i, plane) in coefficients.planes.enumerated() {
            let table = i == 0 ? steps.luma : steps.chroma
            let w = plane.width, rows = plane.height / n
            var rowBits = [Int](repeating: 0, count: rows)
            rowBits.withUnsafeMutableBufferPointer { rp in
                table.withUnsafeBufferPointer { tp in
                    let out = rp.baseAddress!, t = tp.baseAddress!
                    DispatchQueue.concurrentPerform(iterations: rows) { ty in
                        var sum = 0
                        var lastAverage: Float = 0
                        for tx in 0..<(w / n) {
                            let origin = plane.data + ty * n * w + tx * n
                            var block = 0
                            let alone = intra || whole.map {
                                $0.modes[macroblock(ofTile: tx, ty, plane: i, geometry: $0.geometry)]
                            } ?? false
                            // (The chain of averages starts over after a
                            // block that has none.)
                            if !alone { lastAverage = 0 }
                            for k in 0..<nn {
                                let c = origin[(k / n) * w + k % n]
                                if alone {
                                    let level = (c / t[k]).rounded()
                                    if k == 0 {
                                        block += 2 + levelBits(level - lastAverage)
                                        lastAverage = level
                                    } else {
                                        block += levelBits(level)
                                    }
                                } else {
                                    block += levelBits(differenceLevel(c, steps.inter))
                                }
                            }
                            // The end-of-block mark; a difference block with
                            // nothing in it is one bit in its macroblock.
                            sum += block > 0 ? block + 2 : 0
                        }
                        out[ty] = sum
                    }
                }
            }
            total += rowBits.reduce(0, +)
        }
        return total
    }

    /// Bits for a predicted frame's vectors (each as its change from the
    /// one to its left) and its one-bit-a-macroblock map of what was sent.
    static func vectorBits(_ vectors: [MotionVector], geometry g: CodecGeometry) -> Int {
        var total = g.mbCount
        for my in 0..<g.mbRows {
            var left = MotionVector()
            for mx in 0..<g.mbCols {
                let v = vectors[my * g.mbCols + mx]
                total += vectorPartBits(Int(v.dx - left.dx)) + vectorPartBits(Int(v.dy - left.dy))
                left = v
            }
        }
        return total
    }

    /// The finest quantizer, from `start` down to `coarsestScale`, at which
    /// the frame fits `budget` bits, and what it then costs.
    static func fit(_ coefficients: CodecPicture, start: Steps, intra: Bool,
                    whole: (modes: [Bool], geometry: CodecGeometry)? = nil,
                    budget: Double) -> (steps: Steps, bits: Int) {
        let first = bits(coefficients, steps: start, intra: intra, whole: whole)
        guard Double(first) > budget, start.scale < coarsestScale else { return (start, first) }
        let coarsest = start.at(scale: coarsestScale)
        let most = bits(coefficients, steps: coarsest, intra: intra, whole: whole)
        guard Double(most) <= budget else { return (coarsest, most) }
        var lo = log(start.scale), hi = log(coarsestScale)
        var best = (steps: coarsest, bits: most)
        for _ in 0..<8 {
            let mid = (lo + hi) / 2
            let steps = start.at(scale: exp(mid))
            let cost = bits(coefficients, steps: steps, intra: intra, whole: whole)
            if Double(cost) <= budget { hi = mid; best = (steps, cost) } else { lo = mid }
        }
        return best
    }

    // MARK: - one frame

    /// Settings that act on one frame.
    struct FrameSettings {
        var quality: Double
        var fixedBitrate: Double
        var dataLoss: Double
        var lossPattern: LossPattern = .packets
        var concealment: Concealment = .lastPicture
        var bitErrors: Double = 0
        /// Added motion: which (0 none) and how fast (−1…1).
        var motion: Int = 0
        var motionSpeed: Double = 0
        /// The Bitrate limit: bits a frame may spend for each pixel of the
        /// picture (0: no limit), and the buffer's size in frames' worth.
        var bitsPerPixel: Double = 0
        var bufferFrames: Double = 0
        /// Datamosh: the chance that a keyframe at a cut is thrown away
        /// (the renderer decides the timed ones).
        var datamosh: Double = 0
        /// Repeat motion: how many more times the decoder is given a frame
        /// it gets stuck on (0: it never does).
        var repeats: Int = 0
        /// How much of the frame's differences each repeat adds again (the
        /// Burn control, 0…1).
        var burn: Double = 1
        /// Which draw of everything random (the Pattern control).
        var pattern: Int = 1
    }

    // MARK: - repeated motion (the decoder stuck on one frame)

    /// What the decoder is given for a predicted frame: `fresh`, the one
    /// the encoder sent (nil when it sent none), or with Repeat motion the
    /// frame it is stuck on, once more. A datamosher does this by copying
    /// one frame of the file many times over: each copy moves the picture
    /// by the same vectors and adds the same differences again, so what was
    /// moving streaks onward and its corrections burn in (`burn`). The encoder
    /// never knows, so when the repeats end the clip's motion carries on
    /// from the smeared picture.
    ///
    /// The first repeat starts with the first frame after a keyframe or a
    /// cut (Pattern 1; other patterns wait up to one repeat's length, for
    /// other moments), and only on a frame in which something moves: a
    /// still moment repeated would just be a freeze.
    static func arriving(_ state: CodecState, fresh: CodedFrame?, settings s: FrameSettings) -> CodedFrame? {
        state.sinceRestart += 1
        guard s.repeats > 0 else { state.repeated = nil; return fresh }
        if let r = state.repeated, r.times < s.repeats {
            state.repeated = (r.frame, r.times + 1)
            return r.frame
        }
        state.repeated = nil
        guard let fresh, fresh.moves, state.sinceRestart > repeatDelay(state.restartedAt, settings: s) else { return fresh }
        state.repeated = (fresh, 0)
        return fresh
    }

    static func repeatDelay(_ restart: Int, settings s: FrameSettings) -> Int {
        guard s.pattern > 1 else { return 0 }
        var rng = SplitMix(seed: seed(UInt64(bitPattern: Int64(restart)) &* 0x9E37_79B9 ^ 0xB100, pattern: s.pattern))
        return Int(rng.unit() * Double(s.repeats + 1))
    }

    /// How strongly the `times`th repeat adds the frame's differences
    /// again. A real copied frame adds them in full every time (Burn 100%),
    /// and a correction of three levels made thirty times is ninety: colors
    /// run off to white, black or neon, and one small correction over a
    /// whole sky turns the sky navy. Below that each repeat adds less than
    /// the one before (a half comes to about ten times the correction in
    /// all, however long it goes on), down to none: only the motion.
    static func burn(_ amount: Double, times: Int) -> Float {
        guard times > 0, amount < 1 else { return 1 }
        return Float(pow(max(0, amount), 0.15 * Double(times)))
    }

    /// The share of the picture that has to move for a frame to be repeated.
    static let movingShare = 0.02
    static func moves(_ motion: Motion) -> Bool {
        var n = 0
        for (v, whole) in zip(motion.vectors, motion.whole) where whole || v.dx != 0 || v.dy != 0 { n += 1 }
        return Double(n) >= max(1, movingShare * Double(motion.vectors.count))
    }

    /// The decoder's side of a predicted frame, when it can't just take the
    /// encoder's picture: `frame` applied to whatever picture it holds.
    private static func decode(_ state: CodecState, _ frame: CodedFrame, reference: CodecPicture, lost: [Bool]?,
                               errors: [BitError], added: [MotionVector]?, index: Int, settings s: FrameSettings) {
        let g = state.geometry
        // The decoder moves its own picture: the encoder's vectors, except
        // where they were lost — there it guesses from the block above, and
        // gets no difference at all. Blocks sent whole don't need its
        // picture: they land as they are.
        var vectors = frame.vectors
        var whole = frame.whole
        if let lost {
            for i in 0..<g.mbCount where lost[i] {
                let above = i - g.mbCols
                vectors[i] = above >= 0 && !lost[above] ? vectors[above] : MotionVector()
                whole[i] = false
            }
        }
        // Motion that never happened, on top of the real one: the
        // differences were made for the real one, so nothing puts the
        // picture back.
        if let added {
            for i in 0..<g.mbCount {
                vectors[i].dx += added[i].dx
                vectors[i].dy += added[i].dy
            }
        }
        let prediction = CodecPicture(geometry: g)
        compensate(state.decoder ?? reference, vectors: vectors, whole: whole, index: index, geometry: g, into: prediction)
        let recon = CodecPicture(geometry: g)
        let fade = burn(s.burn, times: state.repeated?.times ?? 0)
        reconstruct(prediction: prediction, residual: frame.residual, lost: lost,
                    fade: fade < 1 ? (fade, whole) : nil, geometry: g, into: recon)
        damage(recon, with: errors, geometry: g)
        if let lost { conceal(recon, lost: lost, mode: s.concealment, geometry: g) }
        state.decoder = recon
        state.diverged = true
    }

    /// A frame the encoder sent nothing for: the decoder shows what it has,
    /// or carries on with the frame it is stuck on. Returns the quantizer
    /// step of what it shows.
    private static func decodeNothing(_ state: CodecState, held: CodecPicture, index: Int,
                                      settings s: FrameSettings) -> (picture: CodecPicture, step: Float) {
        guard let frame = arriving(state, fresh: nil, settings: s) else { return (held, state.shownStep) }
        decode(state, frame, reference: held, lost: nil, errors: [],
               added: addedMotion(kind: s.motion, speed: s.motionSpeed, index: index, geometry: state.geometry),
               index: index, settings: s)
        state.shownStep = frame.step
        return (state.decoder!, frame.step)
    }

    /// A keyframe or a cut: Repeat motion starts over.
    private static func restartRepeats(_ state: CodecState, index: Int) {
        state.repeated = nil
        state.restartedAt = index
        state.sinceRestart = 0
    }

    /// How much of a frame has to be sent whole before the encoder calls it
    /// a cut and sends a keyframe.
    static let cutShare: Float = 0.6

    /// Whether the keyframe the encoder puts at a cut, capture `index`, is
    /// thrown away.
    static func dropsCut(_ index: Int, amount: Double, draw: Int = 1) -> Bool {
        guard amount > 0 else { return false }
        var rng = SplitMix(seed: seed(UInt64(bitPattern: Int64(index)) &* 0xD1B5_4A32_D192_ED03 ^ 0xC07, pattern: draw))
        return rng.unit() < amount
    }

    /// Code `source` as `kind`, advancing `state`. Returns the picture the
    /// decoder shows (its reference — not a copy; read it before the next
    /// step) and the quantizer step for the deblocking filter.
    @discardableResult
    static func step(_ state: CodecState, source: CodecPicture, kind: CodecFrameKind,
                     index: Int, settings s: FrameSettings) -> (picture: CodecPicture, step: Float) {
        let g = state.geometry
        let lost = lostBlocks(amount: s.dataLoss, index: index, geometry: g, pattern: s.lossPattern,
                              draw: s.pattern)

        switch kind {
        case .intraOnly, .key, .droppedKey:
            let squeeze = Self.squeeze(complexity: detail(source, geometry: g), typical: 14,
                                       strictness: s.fixedBitrate)
            var steps = Steps(quality: s.quality, squeeze: squeeze, block: g.block,
                              fineAverages: kind != .intraOnly)
            if s.bitsPerPixel > 0 {
                // A frame coded alone gets its own share and no more (DV:
                // the same bits for every frame). A keyframe opens a fresh
                // buffer and may fill it — what it takes beyond its share
                // the frames after it have to give back.
                let share = s.bitsPerPixel * Double(g.width * g.height)
                let buffer = kind == .intraOnly ? 0 : s.bufferFrames * share
                let fitted = fit(coefficients(of: source, minus: nil, geometry: g), start: steps,
                                 intra: true, budget: share + buffer)
                steps = fitted.steps
                state.bufferFill = min(buffer, max(0, Double(fitted.bits) - share))
            } else {
                state.bufferFill = 0
            }
            // What a lost block is patched from: the previous frame as
            // coded (a stream's packets: the damage lasts one frame), or on
            // tape the picture the decoder last showed, which holds until
            // new data arrives — a clogged head's bands freeze.
            let previous = s.lossPattern == .packets ? state.encoder : (state.decoder ?? state.encoder)
            let recon = CodecPicture(geometry: g)
            codeIntra(source, into: recon, steps: steps)
            state.encoder = recon
            state.vectors = Array(repeating: MotionVector(), count: g.mbCount)
            switch kind {
            case .intraOnly:
                // Each frame stands alone; a lost block is patched from the
                // previous frame (DV's error concealment) and the damage is
                // gone by the next one.
                let errors = bitErrors(amount: s.bitErrors, index: index, geometry: g, draw: s.pattern)
                let patched = lost != nil && (previous != nil || s.concealment != .lastPicture)
                if patched || !errors.isEmpty {
                    let shown = recon.copy()
                    damage(shown, with: errors, geometry: g)
                    if patched, let lost {
                        if s.concealment == .lastPicture, let previous {
                            copyBlocks(from: previous, into: shown, where: lost, geometry: g)
                        } else {
                            // (Stretched leaves the top row's gaps to the patch.)
                            if s.concealment == .stretched, let previous {
                                var top = [Bool](repeating: false, count: g.mbCount)
                                for mx in 0..<g.mbCols { top[mx] = lost[mx] }
                                copyBlocks(from: previous, into: shown, where: top, geometry: g)
                            }
                            conceal(shown, lost: lost, mode: s.concealment, geometry: g)
                        }
                    }
                    state.decoder = shown
                    state.diverged = true
                } else {
                    state.decoder = recon
                    state.diverged = false
                }
            case .key:
                // Keyframes arrive whole (streams protect them).
                state.decoder = recon
                state.diverged = false
                restartRepeats(state, index: index)
            default:
                // Never arrives: the decoder holds its old picture (or goes
                // on with the frame it is stuck on).
                if let held = state.decoder {
                    state.diverged = true
                    state.shownStep = steps.inter
                    return decodeNothing(state, held: held, index: index, settings: s)
                }
                state.decoder = recon.copy()
                state.diverged = true
            }
            state.shownStep = steps.inter
            return (state.decoder!, steps.inter)

        case .predicted:
            guard let encRef = state.encoder else {
                return step(state, source: source, kind: .key, index: index, settings: s)
            }
            let motion = searchMotion(source, reference: encRef, previous: state.vectors, geometry: g,
                                      step: Steps(quality: s.quality, squeeze: 1, block: g.block).inter)
            if motion.wholeShare > cutShare {
                return stepCut(state, source: source, index: index, settings: s, lost: lost)
            }
            let squeeze = Self.squeeze(complexity: motion.error, typical: 3, strictness: s.fixedBitrate)
            var steps = Steps(quality: s.quality, squeeze: squeeze, block: g.block, fineAverages: true)
            let prediction = CodecPicture(geometry: g)
            compensate(encRef, vectors: motion.vectors, whole: motion.whole, index: index, geometry: g,
                       into: prediction)
            if s.bitsPerPixel > 0 {
                // Its share, plus whatever room the buffer has left. With
                // the buffer full, a cut (a whole new picture to send as a
                // difference) has to fit one frame's share: it lands as
                // coarse blocks, and the frames after it sharpen them.
                let share = s.bitsPerPixel * Double(g.width * g.height)
                let buffer = s.bufferFrames * share
                let sent = Double(vectorBits(motion.vectors, geometry: g))
                let room = share + max(0, buffer - state.bufferFill)
                let fitted = fit(coefficients(of: source, minus: prediction, geometry: g), start: steps,
                                 intra: false, whole: (motion.whole, g), budget: room - sent)
                if Double(fitted.bits) + sent > room, state.bufferFill > 0, let held = state.decoder {
                    // Too much even at the coarsest: the encoder sends
                    // nothing and waits for the buffer to drain. The
                    // picture freezes — the stutter of a starved stream.
                    state.bufferFill = max(0, state.bufferFill - share)
                    return decodeNothing(state, held: held, index: index, settings: s)
                }
                steps = fitted.steps
                state.bufferFill = min(buffer, max(0, state.bufferFill + Double(fitted.bits) + sent - share))
            } else {
                state.bufferFill = 0
            }
            let residual = CodecPicture(geometry: g)
            codeResidual(source, prediction: prediction, steps: steps, whole: motion.whole, geometry: g,
                         into: residual)
            let encRecon = CodecPicture(geometry: g)
            reconstruct(prediction: prediction, residual: residual, lost: nil, geometry: g, into: encRecon)

            let errors = bitErrors(amount: s.bitErrors, index: index, geometry: g, draw: s.pattern)
            let added = addedMotion(kind: s.motion, speed: s.motionSpeed, index: index, geometry: g)
            let sent = CodedFrame(vectors: motion.vectors, whole: motion.whole, residual: residual,
                                  step: steps.inter, moves: s.repeats > 0 && moves(motion))
            let frame = arriving(state, fresh: sent, settings: s) ?? sent
            let stuck = (state.repeated?.times ?? 0) > 0
            if !state.diverged && lost == nil && errors.isEmpty && added == nil && !stuck {
                state.decoder = encRecon
            } else {
                decode(state, frame, reference: encRef, lost: lost, errors: errors, added: added, index: index,
                       settings: s)
            }
            state.encoder = encRecon
            state.vectors = motion.vectors
            state.shownStep = frame.step
            return (state.decoder!, frame.step)
        }
    }

    /// A frame the last picture can't predict: a cut. The encoder sends a
    /// keyframe there and then, as real ones do. It is a frame of the
    /// stream like any other — unlike the timed keyframes it comes out of
    /// the same buffer, it can lose data on the way, and Datamosh can throw
    /// it away, which is a datamosh as people make them: the old scene
    /// stays up and the new one's motion drags it around.
    private static func stepCut(_ state: CodecState, source: CodecPicture, index: Int, settings s: FrameSettings,
                                lost: [Bool]?) -> (picture: CodecPicture, step: Float) {
        let g = state.geometry
        let squeeze = Self.squeeze(complexity: detail(source, geometry: g), typical: 14, strictness: s.fixedBitrate)
        var steps = Steps(quality: s.quality, squeeze: squeeze, block: g.block, fineAverages: true)
        if s.bitsPerPixel > 0 {
            let share = s.bitsPerPixel * Double(g.width * g.height)
            let buffer = s.bufferFrames * share
            let room = share + max(0, buffer - state.bufferFill)
            let fitted = fit(coefficients(of: source, minus: nil, geometry: g), start: steps, intra: true, budget: room)
            if Double(fitted.bits) > room, state.bufferFill > 0, let held = state.decoder {
                // No room even at the coarsest: wait, as for any frame.
                state.bufferFill = max(0, state.bufferFill - share)
                return decodeNothing(state, held: held, index: index, settings: s)
            }
            steps = fitted.steps
            state.bufferFill = min(buffer, max(0, state.bufferFill + Double(fitted.bits) - share))
        } else {
            state.bufferFill = 0
        }
        let before = state.decoder
        let recon = CodecPicture(geometry: g)
        codeIntra(source, into: recon, steps: steps)
        state.encoder = recon
        state.vectors = Array(repeating: MotionVector(), count: g.mbCount)
        state.shownStep = steps.inter
        restartRepeats(state, index: index)
        if let before, dropsCut(index, amount: s.datamosh, draw: s.pattern) {
            state.diverged = true
            return (before, steps.inter)
        }
        let errors = bitErrors(amount: s.bitErrors, index: index, geometry: g, draw: s.pattern)
        guard lost != nil || !errors.isEmpty else {
            state.decoder = recon
            state.diverged = false
            return (recon, steps.inter)
        }
        let shown = recon.copy()
        damage(shown, with: errors, geometry: g)
        if let lost {
            if let before { copyBlocks(from: before, into: shown, where: lost, geometry: g) }
            conceal(shown, lost: lost, mode: s.concealment, geometry: g)
        }
        state.decoder = shown
        state.diverged = true
        return (shown, steps.inter)
    }

    /// Copy whole macroblocks of `source` over `target` where `mask` is set.
    static func copyBlocks(from source: CodecPicture, into target: CodecPicture,
                           where mask: [Bool], geometry g: CodecGeometry) {
        for (i, (src, dst)) in zip(source.planes, target.planes).enumerated() {
            let fx = i == 0 ? 1 : g.sx, fy = i == 0 ? 1 : g.sy
            let w = dst.width
            for y in 0..<dst.height {
                let my = min(g.mbRows - 1, y * fy / g.mb)
                for x in 0..<w where mask[my * g.mbCols + min(g.mbCols - 1, x * fx / g.mb)] {
                    dst.data[y * w + x] = src.data[y * w + x]
                }
            }
        }
    }

    // MARK: - deblocking (the decoder's display filter)

    /// Smooth steps across block edges that are small enough to be
    /// quantization rather than picture edges, as H.264's loop filter does.
    static func deblock(_ p: CodecPicture, strength: Double, step: Float, block n: Int = 8) {
        guard strength > 0 else { return }
        let w8 = Float(strength)
        let threshold = Float(strength) * (4 + 0.9 * step)
        for plane in p.planes {
            let w = plane.width, h = plane.height
            func filter(_ a: Int, _ b: Int, _ c: Int, _ d: Int) {
                // a, b | c, d across the edge.
                let p1 = plane.data[a], p0 = plane.data[b], q0 = plane.data[c], q1 = plane.data[d]
                let delta = q0 - p0
                guard abs(delta) < threshold, abs(p1 - p0) < threshold / 2, abs(q1 - q0) < threshold / 2 else { return }
                plane.data[b] = p0 + delta * 0.375 * w8
                plane.data[c] = q0 - delta * 0.375 * w8
                plane.data[a] = p1 + delta * 0.125 * w8
                plane.data[d] = q1 - delta * 0.125 * w8
            }
            for y in 0..<h {
                var x = n
                while x < w {
                    let k = y * w + x
                    filter(k - 2, k - 1, k, k + 1)
                    x += n
                }
            }
            var y = n
            while y < h {
                for x in 0..<w {
                    let k = y * w + x
                    filter(k - 2 * w, k - w, k, k + w)
                }
                y += n
            }
        }
    }
}

// MARK: - small helpers

extension Float {
    @inline(__always) func clamped(_ lo: Float, _ hi: Float) -> Float { Swift.min(hi, Swift.max(lo, self)) }
}

/// SplitMix64: a small, fast, seedable generator for deterministic noise
/// and error patterns.
struct SplitMix {
    private var state: UInt64
    init(seed: UInt64) { state = seed }
    mutating func next() -> UInt64 {
        state &+= 0x9E37_79B9_7F4A_7C15
        var z = state
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        return z ^ (z >> 31)
    }
    /// Uniform in [0, 1).
    mutating func unit() -> Double { Double(next() >> 11) / Double(1 << 53) }
}
