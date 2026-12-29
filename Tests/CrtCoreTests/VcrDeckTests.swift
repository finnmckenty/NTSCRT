import XCTest
@testable import CrtCore

final class VcrDeckTests: XCTestCase {
    func testHeadWearCompensationIsLimitedToVhsEp() {
        func wear(_ value: Double, _ system: TapeSystem, _ speed: Int) -> Float {
            DeckParams(GlitchSettings(values: ["head_wear": value, "tape_format": Double(system.rawValue),
                                               "tape_speed": Double(speed)])).wear
        }
        for system in TapeSystem.allCases {
            for speed in system.speedNames.indices {
                XCTAssertEqual(wear(0, system, speed), 0)
                XCTAssertEqual(wear(1, system, speed), 1)
                for value in [0.15, 0.25, 0.5, 0.75] {
                    let original = powf(Float(value), 0.85)
                    if system == .vhs && speed == 2 && value > 0.5 {
                        XCTAssertGreaterThan(wear(value, system, speed), original)
                    } else {
                        XCTAssertEqual(wear(value, system, speed), original, accuracy: 0.00001)
                    }
                }
            }
        }
    }

    func testRecordingFilter() {
        func gain(_ mhz: Double) -> Double {
            var g = Double(VcrChannel.recordTaps[0])
            for i in 1..<VcrChannel.recordTaps.count {
                g += 2 * Double(VcrChannel.recordTaps[i]) * cos(2 * .pi * Double(i) * mhz / VcrChannel.sampleRate)
            }
            return abs(g)
        }
        XCTAssertEqual(gain(0), 1, accuracy: 0.00001)
        XCTAssertEqual(gain(2), 1, accuracy: 0.02)
        XCTAssertLessThan(gain(NTSCTiming.subcarrierMHz), 0.03)
        XCTAssertLessThan(gain(4.5), 0.003)
    }

    func testAutoTrackingAcquiresFromBothDirections() {
        for speed in 0...2 {
            for offset in [-0.82, 0.82] {
                let s = GlitchSettings(values: ["vcr": 1, "tracking_offset": offset,
                                               "tape_speed": Double(speed), "auto_tracking": 1])
                let servo = TransportSimulator(linesPerField: 262, seed: 1, settings: s)
                servo.advance(through: 0)
                servo.advance(through: 119 * 262)
                XCTAssertGreaterThan(abs(wrap2(servo.line(119 * 262).delta)), 0.8)
                let end: Int64 = 230 * 262
                servo.advance(through: end)
                XCTAssertLessThan(abs(wrap2(servo.line(end).delta)), 0.12, "speed \(speed), offset \(offset)")
            }
        }
    }

    func testEditIsEdgeTriggeredAndSurvivesSeek() throws {
        let sim = ReceiverSimulator(raster: ReceiverRaster(width: 320, activeLines: 240))
        let off = GlitchSettings(values: ["vcr": 1])
        let on = GlitchSettings(values: ["vcr": 1, "recording_start": 1])
        sim.advance(to: 0.4, settings: off)
        sim.advance(to: 0.5, settings: on)
        let snap = sim.snapshot()
        sim.advance(to: 0.7, settings: on)
        let plan = try XCTUnwrap(sim.plan().vcr)
        XCTAssertEqual(plan.recordingStart, 0.5)
        sim.advance(to: 1.7, settings: on)
        XCTAssertNil(sim.plan().vcr?.recordingStart)
        sim.advance(to: 1.8, settings: off)
        sim.advance(to: 1.9, settings: on)
        XCTAssertEqual(sim.plan().vcr?.recordingStart, 1.9)
        sim.restore(snap)
        sim.advance(to: 0.7, settings: on)
        XCTAssertEqual(sim.plan().vcr?.recordingStart, 0.5)
        XCTAssertEqual(sim.plan().vcr?.lines[120].colorPhase, plan.lines[120].colorPhase)
    }

    func testManualTrackingKeepsTheDistortionUntilAutoTrackingIsEnabled() {
        let manual = GlitchSettings(values: ["vcr": 1, "tracking_offset": 0.82])
        let servo = TransportSimulator(linesPerField: 262, seed: 1, settings: manual)
        servo.advance(through: 0)
        servo.advance(through: 230 * 262)
        XCTAssertGreaterThan(abs(wrap2(servo.line(230 * 262).delta)), 0.8)
        var auto = manual
        auto.values["auto_tracking"] = 1
        servo.update(auto)
        servo.advance(through: 320 * 262)
        XCTAssertLessThan(abs(wrap2(servo.line(320 * 262).delta)), 0.12)
    }

    func testVcrControlsArePictureOnly() {
        let ids = Set((GlitchParam.controls(in: .deck) + GlitchParam.controls(in: .tape)).map(\.id))
        XCTAssertTrue(ids.isDisjoint(with: ["vhs_audio", "audio_hiss", "audio_wow"]))
        XCTAssertTrue(ids.isSuperset(of: ["both_fields", "recording_start", "auto_tracking", "dropout_compensation"]))
    }
}
