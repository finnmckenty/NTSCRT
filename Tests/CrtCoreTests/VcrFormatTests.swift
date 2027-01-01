import XCTest
@testable import CrtCore

/// The deck's picture controls, both fields in a frame, the color circuit
/// following the tape's timing, and the tape formats.
final class VcrFormatTests: XCTestCase {

    private let raster = ReceiverRaster(width: 320, activeLines: 240)

    private func sim(_ values: [String: Double], at time: Double = 1.0) -> ReceiverSimulator {
        let sim = ReceiverSimulator(raster: raster)
        var v = values
        v[GlitchParam.vcrID] = 1
        sim.advance(to: time, settings: GlitchSettings(values: v))
        return sim
    }

    // MARK: - picture controls

    func testThePictureControlsStartNeutral() {
        // Sharpness in the middle and Noise reduction at half are the deck
        // as it has always played.
        XCTAssertEqual(DeckPicture(GlitchSettings()), .neutral)
        XCTAssertEqual(DeckPicture.neutral.peaking, 0)
        XCTAssertEqual(DeckPicture.neutral.cancellerIRE, VcrChannel.cancellerIRE)
    }

    func testThePictureControlsCoverTheirTravel() {
        func picture(_ sharp: Double, _ nr: Double) -> DeckPicture {
            DeckPicture(GlitchSettings(values: ["deck_sharpness": sharp, "deck_noise_reduction": nr]))
        }
        XCTAssertLessThan(picture(-1, 0.5).peaking, 0, "soft cuts fine detail")
        XCTAssertGreaterThan(picture(1, 0.5).peaking, picture(0.5, 0.5).peaking)
        XCTAssertEqual(picture(0, 0).cancellerIRE, 0, "off at the bottom")
        var last: Float = 0
        for n in stride(from: 0.1, through: 1.0, by: 0.1) {
            let c = picture(0, n).cancellerIRE
            XCTAssertGreaterThan(c, last, "more at \(n)")
            last = c
        }
    }

    func testDrawOnlyControlsDontRestartTheTape() {
        // They change how a field is drawn, not how the tape plays: turning
        // one mustn't count as a change to the simulation's timing.
        for id in GlitchParam.vcrDrawOnly {
            XCTAssertNotNil(GlitchParam.byID[id], id)
            XCTAssertFalse(GlitchSettings.timingIDs.contains(id), id)
        }
        XCTAssertTrue(GlitchSettings.timingIDs.contains("tape_format"))
    }

    func testTheFormatsAreKeptButNotShown() {
        // No Format control in the panel or in `describe`; a look or the
        // command line can still set it, and Reset still clears it.
        XCTAssertFalse(GlitchParam.controls(in: .tape).contains { $0.id == "tape_format" })
        XCTAssertNotNil(GlitchParam.byID["tape_format"])
        XCTAssertTrue(GlitchParam.everything(in: .tape).contains { $0.id == "tape_format" })
        XCTAssertEqual(TapeFormat(GlitchSettings(values: ["tape_format": 3])).system, .hi8)
    }

    func testNoiseReductionIsKeptButNotShown() {
        XCTAssertFalse(GlitchParam.controls(in: .deck).contains { $0.id == "deck_noise_reduction" })
        XCTAssertTrue(GlitchParam.everything(in: .deck).contains { $0.id == "deck_noise_reduction" })
        XCTAssertGreaterThan(DeckPicture(GlitchSettings(values: ["deck_noise_reduction": 1])).cancellerIRE,
                             DeckPicture.neutral.cancellerIRE)
    }

    func testTheLineRecordMatchesTheShader() {
        // 15 four-byte fields, as `VcrLine` in the shader.
        XCTAssertEqual(MemoryLayout<VcrLine>.stride, 60)
    }

    // MARK: - both fields

    func testTheFieldBeforeIsTheOtherHeads() {
        let s = sim(["head_mismatch": 1, "head_wear": 0.5])
        let now = s.plan(), before = s.plan(back: 1)
        XCTAssertEqual(before.signalField, now.signalField - 1)
        let mid = raster.activeLines / 2
        XCTAssertNotEqual(now.vcr!.lines[mid].head, before.vcr!.lines[mid].head)
        // (One field earlier: a field's worth of lines, give or take the half line.)
        XCTAssertEqual(Double(Int(now.fieldIndex) - Int(before.fieldIndex)), Double(raster.totalLines), accuracy: 1.5)
        // And asking again gives the same latest field.
        XCTAssertEqual(s.plan().fieldIndex, now.fieldIndex)
    }

    // MARK: - color follows timing

    func testASteadyTapeLeavesTheColorAlone() {
        // No timing error, nothing for the color circuit to catch up with —
        // above the head switch, where every tape jumps.
        let lines = sim([:]).plan().vcr!.lines
        for y in 0..<(raster.activeLines - 8) {
            XCTAssertEqual(lines[y].colorPhase, 0, "row \(y)")
            XCTAssertEqual(lines[y].colorSlope, 0, "row \(y)")
        }
    }

    func testAJumpTurnsTheColorUntilTheDeckCatchesUp() {
        // A crease shortens the tape: the lines after it come early, and
        // the color is turned for some lines below it, then right again.
        var turned = 0, total = 0
        for t in stride(from: 1.0, through: 3.0, by: 0.25) {
            let lines = sim(["tape_creases": 0.8], at: t).plan().vcr!.lines.dropLast(8)
            turned += lines.filter { abs($0.colorPhase) > 0.2 }.count
            total += lines.count
        }
        XCTAssertGreaterThan(turned, 0, "some lines are turned")
        XCTAssertLessThan(turned, total / 2, "most are not: the deck catches up")
    }

    // MARK: - formats

    func testVHSIsTheGeometryItAlwaysWas() {
        let f = TapeFormat(GlitchSettings())
        XCTAssertEqual(f.system, .vhs)
        XCTAssertEqual(f.width, TapeGeometry.width)
        XCTAssertEqual(f.writingSpeed, TapeGeometry.writingSpeed)
        XCTAssertEqual(f.angle, TapeGeometry.angle)
        XCTAssertEqual(f.trackLength, TapeGeometry.trackLength)
        XCTAssertEqual(f.lineLength, TapeGeometry.lineLength)
        XCTAssertEqual(f.advancePerField, TapeGeometry.advancePerField)
        XCTAssertEqual(f.trackPitch, TapeGeometry.trackPitch)
        XCTAssertEqual(TapeSystem.vhs.finenessScale, 1)
        XCTAssertEqual(TapeSystem.vhs.noise, VcrChannel.noise)
        XCTAssertEqual(TapeSystem.vhs.colorUnderMHz, VcrChannel.colorUnderMHz)
        XCTAssertEqual(TapeSystem.vhs.syncTipMHz, VcrChannel.syncTipMHz)
        XCTAssertEqual(TapeSystem.vhs.lumaMHz, VcrChannel.lumaMHz)
        XCTAssertEqual(TapeSystem.vhs.recordMHz, 2.9)
        XCTAssertEqual(f.channelGain(mhz: 4, spacing: 0.2, gap: 0.3),
                       VcrChannel.channelGain(mhz: 4, spacing: 0.2, gap: 0.3))
    }

    func testEachFormatsFiguresAgree() {
        // Tape speed through the track angle gives the published track
        // pitch, and the track spans the format's video area.
        func pitch(_ s: TapeSystem, _ speed: Int) -> Double { TapeFormat(speed: speed, system: s).trackPitch * 1000 }
        XCTAssertEqual(pitch(.svhs, 0), 58, accuracy: 0.5)
        XCTAssertEqual(pitch(.betamax, 0), 58.5, accuracy: 0.5)
        XCTAssertEqual(pitch(.betamax, 1), 29.2, accuracy: 0.3)
        XCTAssertEqual(pitch(.betamax, 2), 19.5, accuracy: 0.3)
        XCTAssertEqual(pitch(.hi8, 0), 20.5, accuracy: 0.3)
        for s in TapeSystem.allCases {
            let f = TapeFormat(speed: 0, system: s)
            let top = f.trackStart + f.trackLength * sin(f.angle)
            XCTAssertLessThan(top, f.width, "\(s.name): the track stays on the tape")
            XCTAssertGreaterThan(top, f.width * 0.8, "\(s.name): and uses most of it")
            XCTAssertEqual(s.speedNames.count, s.headWidths.count, s.name)
            XCTAssertEqual(s.speedNames.count, s.noiseScales.count, s.name)
            // The carrier stays inside what the demodulator and the
            // sampling rate can carry.
            XCTAssertLessThan(s.fmLimitsMHz.1, VcrChannel.sampleRate / 2, s.name)
            XCTAssertLessThan(s.fmBandMHz.1, VcrChannel.sampleRate / 2, s.name)
            XCTAssertGreaterThan(s.fmBandMHz.0, s.colorUnderMHz + 0.5, "\(s.name): clear of the color")
        }
        XCTAssertEqual(TapeSystem.betamax.colorUnderMHz, 0.688, accuracy: 0.001)
        XCTAssertEqual(TapeSystem.hi8.colorUnderMHz, 0.743, accuracy: 0.001)
    }

    func testHi8HasTwoSpeeds() {
        XCTAssertEqual(TapeFormat(speed: 2, system: .hi8).speed, 1)
        XCTAssertEqual(TapeFormat(speed: 2, system: .betamax).speed, 2)
        let s = GlitchSettings(values: ["tape_format": 3, "tape_speed": 2])
        XCTAssertEqual(TapeFormat(s).speed, 1)
    }

    func testWearCostsEveryFormatTheSameCarrier() {
        // The Tape and Deck knobs mean the same in each format: the white
        // carrier loses as much to a given knob's spacing.
        func loss(_ s: TapeSystem) -> Double {
            let f = TapeFormat(speed: 0, system: s)
            let white = s.syncTipMHz + s.deviationMHz
            return f.channelGain(mhz: white, spacing: 0.3, gap: 0) / f.channelGain(mhz: white, spacing: 0, gap: 0)
        }
        for s in TapeSystem.allCases { XCTAssertEqual(loss(s), loss(.vhs), accuracy: 1e-9, s.name) }
        // And each has VHS's carrier-to-noise across its own band.
        for s in TapeSystem.allCases {
            XCTAssertEqual(VcrChannel.carrierToNoiseDB(s), VcrChannel.carrierToNoiseDB(.vhs), accuracy: 1e-6, s.name)
        }
    }

    func testEveryFormatPlays() {
        // The receiver's plan is whole in each format and speed.
        for s in TapeSystem.allCases {
            for speed in 0..<s.speedNames.count {
                let plan = sim(["tape_format": Double(s.rawValue), "tape_speed": Double(speed),
                                "tape_wear": 0.5, "head_wear": 0.4, "tape_creases": 0.4]).plan()
                let v = plan.vcr!
                XCTAssertEqual(v.format.system, s)
                XCTAssertEqual(v.lines.count, raster.activeLines)
                XCTAssertEqual(v.tape.width, Float(s.tapeWidth))
                for l in v.lines {
                    XCTAssertTrue(l.along0.isFinite && l.spacing.isFinite && l.gain.isFinite && l.delta0.isFinite,
                                  "\(s.name) speed \(speed)")
                    XCTAssertLessThan(abs(l.delta0), 0.6, "\(s.name) speed \(speed): on its track")
                }
            }
        }
    }
}
