// glitch-ref: the Mac's receiver simulation (Receiver.swift, GlitchParams.swift,
// compiled as-is) printing field plans as JSON, for checking the Rust port.
//   glitch-ref <width> <height> <time> [key=value ...]
import Foundation

let a = CommandLine.arguments
let w = Int(a[1])!, h = Int(a[2])!, time = Double(a[3])!
var values: [String: Double] = [:]
for kv in a.dropFirst(4) {
    let p = kv.split(separator: "=")
    values[String(p[0])] = Double(p[1])!
}
let settings = GlitchSettings(values: values)
let sim = ReceiverSimulator(raster: ReceiverRaster(width: w, activeLines: h))
// Frame by frame at 30 fps, as playback and export advance.
var t = 0.0
sim.advance(to: 0, settings: settings)
while t < time { t = min(time, t + 1.0 / 30.0); sim.advance(to: t, settings: settings) }
let plan = sim.plan()
let rows = plan.rows.map { r in
    [Double(r.u0), Double(r.fieldLine), Double(r.lenPrev), Double(r.lenCur), Double(r.lenNext),
     Double(r.noiseIRE), Double(r.humIRE), Double(r.burstScale), Double(r.gateShift), Double(r.porchNoiseIRE)]
}
func lines(_ p: VcrFieldPlan?) -> [[Double]] {
    (p?.lines ?? []).map {
        [Double($0.originBase), Double($0.originOffset), Double($0.along0), Double($0.spacing),
         Double($0.grease), Double($0.gain), Double($0.head), Double($0.delta0), Double($0.deltaSlope), Double($0.colorBoost),
         Double($0.colorNoise), Double($0.oldShift), Double($0.oldLevel), Double($0.colorPhase), Double($0.colorSlope)]
    }
}
let vcr = lines(plan.vcr)
// A copy's earlier generations, and how each was recorded.
let earlier = (plan.vcr?.earlier ?? []).map { g -> [String: Any] in
    ["lines": lines(g), "linked": g.linked ? 1 : 0, "ycMismatch": g.ycMismatch, "speed": g.format.speed]
}
let vcrInfo: [String: Any] = plan.vcr.map {
    ["linked": $0.linked ? 1 : 0, "ycMismatch": $0.ycMismatch, "speed": $0.format.speed,
     "oldAmount": Double($0.oldAmount), "oldTime": Double($0.oldTime)]
} ?? [:]
let out: [String: Any] = [
    "time": sim.time, "nominalTrigger": sim.nominalTrigger, "rows": rows, "vcr": vcr,
    "earlier": earlier, "vcrInfo": vcrInfo,
    "chroma": [Double(plan.chromaPhase), Double(plan.chromaGain), Double(plan.killer), plan.colorOn ? 1.0 : 0.0, Double(plan.colorEnvelope)],
    "pictureGain": Double(plan.pictureGain), "ccBits": Int(plan.ccBits), "fieldIndex": Int(plan.fieldIndex),
    "signalField": plan.signalField, "before": lines(sim.plan(back: 1).vcr),
]
print(String(data: try! JSONSerialization.data(withJSONObject: out, options: [.sortedKeys]), encoding: .utf8)!)
