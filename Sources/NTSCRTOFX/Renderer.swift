import Foundation
import CrtCore
import Metal
import OFXBridge

final class Renderer {
    let stage: Stage
    let controls: [Control]
    private(set) var context: MetalContext?
    private var draw: ((Frame) throws -> MTLTexture)?

    init(_ stage: Stage) {
        self.stage = stage
        controls = stage.controls
    }

    func values(_ instance: UnsafeMutableRawPointer?, time: Double) -> [String: Double] {
        let shader = stage == .crt ? Int(ntsValue(instance, "shader", time)) : nil
        var result: [String: Double] = [:]
        for c in controls where c.shader == nil || c.shader == shader {
            result[c.id] = ntsValue(instance, c.id, time)
        }
        return result
    }

    func changed(_ instance: UnsafeMutableRawPointer, id: String, time: Double, user: Bool) {
        if stage == .crt && (id.isEmpty || id == "shader") {
            let index = Int(ntsValue(instance, "shader", time))
            for c in controls where c.shader != nil { ntsHide(instance, c.id, c.shader != index) }
        }
        guard user, controls.contains(where: { $0.id == id && $0.preset }) else { return }
        let index = Int(ntsValue(instance, id, time))
        let updates = stage == .digital ? Digital.preset(index) : Analog.preset(id, index)
        if let updates {
            for (key, value) in updates { ntsSetValue(instance, key, value) }
            ntsSetValue(instance, id, 0)
        }
    }

    // Only called under the instance's render lock. No history or command
    // queue is shared across nodes or simultaneous timeline renders.
    func render(_ request: NTSRequest, _ w: Int, _ h: Int, _ pixels: UnsafeMutablePointer<UInt8>) throws {
        if draw == nil && stage != .digital {
            let ctx = try MetalContext()
            context = ctx
            switch stage {
            case .vcr, .glitch: draw = try Analog(context: ctx, vcr: stage == .vcr).render
            case .crop: draw = Crop.render
            case .downscale: draw = Raster(context: ctx).render
            case .crt: draw = try CRT(context: ctx).render
            case .screenloop: draw = ScreenLoop.render
            case .digital: break
            }
        }
        let frame = try Frame(width: w, height: h, pixels: pixels, request: request, renderer: self)
        if let draw {
            try frame.download(draw(frame), into: pixels)
        } else {
            Digital().render(frame, pixels: pixels)
        }
    }
}

private func renderer(_ ref: UnsafeMutableRawPointer) -> Renderer {
    Unmanaged<Renderer>.fromOpaque(ref).takeUnretainedValue()
}

@_cdecl("ntsDescribe")
public func describe(_ name: UnsafePointer<CChar>, _ builder: UnsafeMutableRawPointer) -> Bool {
    guard let stage = Stage(rawValue: String(cString: name)) else { return false }
    return stage.controls.allSatisfy { $0.define(builder) }
}

@_cdecl("ntsCreate")
public func create(_ name: UnsafePointer<CChar>) -> UnsafeMutableRawPointer? {
    guard let stage = Stage(rawValue: String(cString: name)) else { return nil }
    return Unmanaged.passRetained(Renderer(stage)).toOpaque()
}

@_cdecl("ntsDestroy")
public func destroy(_ ref: UnsafeMutableRawPointer) {
    Unmanaged<Renderer>.fromOpaque(ref).release()
}

@_cdecl("ntsChanged")
public func changed(_ ref: UnsafeMutableRawPointer, _ instance: UnsafeMutableRawPointer, _ name: UnsafePointer<CChar>,
             _ time: Double, _ user: Bool) {
    renderer(ref).changed(instance, id: String(cString: name), time: time, user: user)
}

@_cdecl("ntsLookback")
public func lookback(_ ref: UnsafeMutableRawPointer, _ request: UnsafePointer<NTSRequest>) -> Int32 {
    let effect = renderer(ref), r = request.pointee
    return Int32(effect.stage.lookback(effect.values(r.instance, time: r.time), fps: r.fps, index: Int(r.index)))
}

@_cdecl("ntsRender")
public func render(_ ref: UnsafeMutableRawPointer, _ request: UnsafePointer<NTSRequest>,
            _ width: Int32, _ height: Int32, _ pixels: UnsafeMutablePointer<UInt8>) -> Bool {
    autoreleasepool {
        do {
            try renderer(ref).render(request.pointee, Int(width), Int(height), pixels)
            return true
        } catch {
            NSLog("NTSCRT OpenFX \(renderer(ref).stage.rawValue) failed: \(error)")
            return false
        }
    }
}
