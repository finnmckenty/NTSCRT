import Foundation

/// Rainbow noise: a recording started over a tape that wasn't erased.
///
/// A deck without flying erase heads wipes the tape with a full-width erase
/// head a few centimeters ahead of the drum. When recording starts, the tape
/// already between that head and the drum goes under the video heads
/// un-erased. The new picture's FM overwrites the old (it is its own bias),
/// but the old recording's color-under, a long wavelength deep in the
/// coating, partly survives, and plays back mixed into the new color. On a
/// real deck that lasts until the erased tape comes round, a few seconds;
/// here it stays for as long as the switch is on (Finn, 2026-12-19: keyframe
/// the switch to have it come and go).
///
/// What survives is the old recording's color signal at the old recording's
/// timing, which nothing ties to the new one. So:
///
///   - of a blank old recording only its color burst is left: 2.5 µs of
///     color a line, landing wherever the old lines' back porch falls in the
///     new picture — an upright stripe about 5% of the picture wide;
///   - its hue is the old color carrier's phase against the new one. The
///     carrier runs at 40 cycles a line, so sliding the old timing by one
///     line turns the hue 40 times: the stripe's lean (in lines) × 40 is the
///     number of times its hue goes round down the picture, and it changes
///     from field to field as the stripe drifts;
///   - an old recording with a picture adds that picture's color wherever
///     it was strong, through the same turning hue: bands as wide as the
///     things in it. And a tape recorded over more than once can keep
///     something of each recording, each at its own timing.
///
/// One function does all of it: `timing`, the old recording's line timing
/// against the new (µs) as time passes. The shader evaluates the old signal
/// at that offset on every line (VcrStage's `oldBand`).
///
/// **Measured and chosen.** The numbers are measured from one capture of a
/// real deck doing this (NTSCRT issue #31: 648×480, a blank old recording):
/// how fast the offset moves while the deck's servos lock (knots below), its
/// drift and pauses after, the field-to-field jitter, the size of the hue
/// step. In that capture the stripe's lean and its
/// hue's turning agree with the 40-cycles-a-line rule to within the
/// measurement. That the causes are the ones named here (servo lock-up, a
/// splice in the old recording) is inferred, not
/// documented anywhere I found. More than the one stripe (Intensity above about
/// 15%) has no reference footage: it follows from the model, and at the top
/// is busier than a real deck (Finn, 2026-12-19: hyper-real is fine).
public struct RainbowNoise: Equatable, Sendable {
    /// The share of the old recordings' color-under that survives (Color).
    public var level: Float
    /// How much of them there is, 0...1 (Intensity): from the last
    /// recording's burst alone, the one stripe, to that plus the bursts of
    /// recordings before it and the strongly colored things in the old
    /// picture, as bands of different widths (VcrStage's `oldBand`).
    public var amount: Float
    /// 0 SP, 1 LP, 2 EP: a place on the tape takes two or three times as
    /// long to cross the picture at the slower speeds.
    public var speed: Int
    public var seed: UInt64

    /// Color is the surviving share. At half, the stripe on flat gray is as
    /// saturated as the capture's stronger frames.
    public static func level(color: Double) -> Float {
        Float(min(1, max(0, color)))
    }

    public init?(_ s: GlitchSettings) {
        guard s.vcr, s.flag("rainbow_noise") else { return nil }
        level = Self.level(color: s["rainbow_color"])
        amount = Float(min(1, max(0, s["rainbow_intensity"])))
        guard level > 0, amount > 0 else { return nil }
        speed = TapeFormat(s).speed
        seed = UInt64(TapeParams(s).seed) ^ 0x5241_494E
    }

    /// Seconds a place on the tape takes to cross the picture, at SP.
    static var crossingSeconds: Double {
        TapeGeometry.trackLength * cos(TapeGeometry.angle) / (TapeGeometry.advancePerField * NTSCTiming.fieldRate)
    }

    var slow: Double { Double(speed + 1) }

    /// How fast the old timing slides against the new while the recording
    /// deck's drum and capstan servos lock (µs per second, by seconds since
    /// the recording started). Measured from the capture, from the stripe's
    /// lean and its hue's turning in each frame.
    static let lockUp: [(t: Double, rate: Double)] = [
        (0, -1300), (0.07, -1100), (0.2, -270), (0.24, 0), (0.33, 1000), (0.47, 1000),
        (0.6, 500), (0.73, 300), (0.87, 90), (1.0, 40), (1.15, 0),
    ]
    /// Once locked the offset drifts at about this rate, in stops and starts
    /// (the capture: 55 µs a second on average, with two pauses).
    static let driftRate = 55.0
    /// And it jitters from field to field (the capture: ±0.5 µs while the
    /// stripe stands still).
    static let jitterUS = 0.25

    /// µs per second at `t` seconds.
    func rate(_ t: Double) -> Double {
        // Each cassette's deck locks a little differently.
        let size = 0.8 + 0.4 * GlitchRandom.uniform(seed, 1, 0)
        let pace = 0.88 + 0.24 * GlitchRandom.uniform(seed, 2, 0)
        let ts = t / pace
        var fast = 0.0
        let k = Self.lockUp
        if ts < k[k.count - 1].t {
            var i = 0
            while i + 2 < k.count, ts >= k[i + 1].t { i += 1 }
            let f = min(1, max(0, (ts - k[i].t) / (k[i + 1].t - k[i].t)))
            fast = k[i].rate + (k[i + 1].rate - k[i].rate) * f
        }
        let settled = min(1, max(0, (ts - 0.75) / 0.3))
        let hunt = max(0, 1 + 1.7 * GlitchRandom.value(seed, 3, t * 1.3))
        return size * fast + settled * Self.driftRate * hunt
    }

    /// The old recording's line timing against the new, µs, `t` seconds
    /// after the recording started: the rate, summed (1 ms steps).
    func timing(_ t: Double, table: [Double]) -> Double {
        let x = min(Double(table.count - 1), max(0, t * 1000))
        let i = min(table.count - 2, Int(x))
        return table[i] + (table[i + 1] - table[i]) * (x - Double(i))
    }

    /// The table, long enough for `seconds`. It is there for as long as the
    /// switch is on, so the table grows as time passes (`extend`).
    func timingTable(seconds: Double = 30) -> [Double] {
        // Where the old lines start is anyone's guess.
        var out = [NTSCTiming.line * GlitchRandom.uniform(seed, 4, 0)]
        extend(&out, seconds: seconds)
        return out
    }

    func extend(_ table: inout [Double], seconds: Double) {
        let n = Int((seconds + 0.1) * 1000) + 2
        guard n > table.count else { return }
        table.reserveCapacity(n)
        for i in table.count..<n {
            table.append(table[i - 1] + rate((Double(i) - 0.5) / 1000) / 1000)
        }
    }

    /// A splice in the old recording (where an earlier recording on the tape
    /// itself began): a place on the tape where its timing jumps, so the hue
    /// steps there. It enters at the top and moves down the picture as the
    /// tape does. The capture has one, 0.57 s in, worth 0.7 µs (160°).
    /// Others follow, one somewhere in every five seconds of tape (a choice).
    func spliceAt(_ n: Int64) -> Double {
        let u = GlitchRandom.uniform(seed, 5, n)
        return (n == 0 ? 0.3 + 0.6 * u : 5 * (Double(n) + u)) * slow
    }
    func spliceJump(_ n: Int64) -> Double {
        (0.5 + 0.4 * GlitchRandom.uniform(seed, 6, n)) * (GlitchRandom.uniform(seed, 7, n) < 0.5 ? -1 : 1)
    }

    /// One line's share of the old recording: `t` seconds after the
    /// recording started, `down` of the way down the head's sweep, in field
    /// `field`. `shift` is the old timing (µs, within a line); `level` what
    /// survives there.
    public func line(t: Double, down: Double, field: Int64, table: [Double]) -> (shift: Float, level: Float) {
        guard t >= 0 else { return (0, 0) }
        let crossing = Self.crossingSeconds * slow
        var tau = timing(t, table: table)
        // Every splice that has reached this far down the picture.
        let reached = t - down * crossing
        var n: Int64 = 0
        while spliceAt(n) < reached, n < 100_000 { tau += spliceJump(n); n += 1 }
        tau += Self.jitterUS * GlitchRandom.gauss(seed, 8, field)
        let h = NTSCTiming.line
        tau -= h * (tau / h).rounded(.down)
        return (Float(tau), level)
    }
}
