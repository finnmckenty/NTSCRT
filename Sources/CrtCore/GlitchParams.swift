import Foundation

/// One control of the glitch stage. The stage simulates a TV receiver and a
/// VCR playing a tape, so every control is a knob that existed on one of them
/// or a physical condition of the tape or the signal — glitches come out of
/// the simulated circuits' and materials' response, never from drawing them.
public struct GlitchParam: Identifiable, Sendable {
    public enum Group: String, CaseIterable, Sendable {
        /// The TV and the signal reaching it (the Glitch panel).
        case reception = "Reception"
        /// The cassette's condition (the VCR panel).
        case tape = "Tape"
        /// The deck: its heads and transport (the VCR panel).
        case deck = "Deck"
    }
    public enum Kind: Sendable, Equatable {
        /// `percent` controls are shown as 0–100 (or ±100); `unit` labels
        /// the rest (µs).
        case slider(min: Double, max: Double, percent: Bool, unit: String)
        case toggle
        /// A whole number that picks one of endlessly many variations (which
        /// cassette); shown as a "new one" button, never interpolated.
        case seed
        /// One of a few named settings, stored as its index.
        case choice([String])
    }

    public let id: String
    public let label: String
    public let group: Group
    public let kind: Kind
    public let defaultValue: Double
    public let help: String
    /// A heading the control sits under within its group's panel section
    /// (shown where it changes).
    public let section: String?

    public init(id: String, label: String, group: Group, kind: Kind, defaultValue: Double,
                help: String, section: String? = nil) {
        self.id = id; self.label = label; self.group = group; self.kind = kind
        self.defaultValue = defaultValue; self.help = help; self.section = section
    }

    public var isToggle: Bool { kind == .toggle }
    /// Stepped, not blended, between keyframes.
    public var isDiscrete: Bool {
        switch kind {
        case .toggle, .seed, .choice: return true
        case .slider: return false
        }
    }

    /// The VCR panel's on/off switch, kept with the knobs so it is saved,
    /// keyframed and exported along with them.
    public static let vcrID = "vcr"

    /// Defaults describe a healthy set on a clean signal, and a new tape in a
    /// clean deck: enabling the stage changes nothing until a knob is turned
    /// (the VCR itself, once switched on, always plays like VHS).
    public static let all: [GlitchParam] = reception + vcr

    static let reception: [GlitchParam] = [
        // The antenna socket (see CompositeSignal.swift).
        GlitchParam(
            id: "rf", label: "RF input", group: .reception, kind: .toggle, defaultValue: 0,
            help: "The picture reaches the TV on channel 3 through its antenna socket, as a game console or VCR sent it: one signal carrying brightness and color together, through the tuner, which the set has to pull apart again. Hard edges get colored fringes that differ from line to line and crawl, the finest detail goes, and the tuner's noise is in it. Signal strength, Ghost and Hum below act on that signal: the snow comes out colored and ragged, the ghost in whatever color its delay gives it. Boldest on a low Downscale (256 or 320 wide).",
            section: "Antenna socket"),
        GlitchParam(
            id: "rf_crawl", label: "Edge crawl", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "How much the set makes of the signal's fast changes: dots crawling beside every change of color, harder outlines, somewhat stronger fringes, and a crisper, grainier picture. It adds little color of its own, and the picture's own color stays where Color puts it. Needs RF input.",
            section: "Antenna socket"),
        GlitchParam(
            id: "rf_color", label: "Color", group: .reception,
            kind: .slider(min: 0, max: CompositeSignal.mostColor, percent: true, unit: ""), defaultValue: 1,
            help: "The picture's own color: black and white at 0, as sent at 100%, garish above. Fringes and noise are Edge crawl's. Needs RF input.",
            section: "Antenna socket"),
        GlitchParam(
            id: "rf_smear", label: "Tuner smear", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The color arrives late and takes a while to arrive: it trails to the right of everything it colors and is thin just inside each left edge. The brightness stays where it is. Needs RF input.",
            section: "Antenna socket"),
        GlitchParam(
            id: "rf_soft", label: "Softness", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The set passes less of the picture's detail: edges blur, small text merges. Color and levels are untouched. Needs RF input.",
            section: "Antenna socket"),
        GlitchParam(
            id: "rf_offset", label: "Tuner offset", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The set tuned off the channel. The picture goes hazy — detail loses contrast, with a soft halo round large shapes — and the color starves: noisier, its hue wandering from line to line, then flickering out to black and white near the end. Needs RF input.",
            section: "Antenna socket"),
        GlitchParam(
            id: "signal_strength", label: "Signal strength", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 1,
            help: "Antenna signal level. Lowering it brings snow first, then flickering and lost color as the color burst drowns, then broken sync as the sync pulses do — the order a real set fails in.",
            section: "Reception"),
        GlitchParam(
            id: "vertical_hold", label: "Vertical hold", group: .reception,
            kind: .slider(min: -1, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The vertical oscillator's free-running speed. Near the center the sync pulses pull it into lock; past the lock range the picture rolls, with the blanking bar crossing the screen.",
            section: "Reception"),
        GlitchParam(
            id: "horizontal_hold", label: "Horizontal hold", group: .reception,
            kind: .slider(min: -1, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The horizontal oscillator's free-running speed. Off center the picture slides sideways as the AFC strains to hold it; further and lock breaks — the picture tears into diagonal bands and the color goes wild.",
            section: "Reception"),
        GlitchParam(
            id: "afc_speed", label: "AFC response", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0.5,
            help: "How quickly the TV's horizontal AFC follows timing changes. Slow sets ride out noise but bend at the top of the picture on VCR playback (flagging); fast ones track tape timing but jitter in noise.",
            section: "Reception"),
        GlitchParam(
            id: "brightness", label: "Brightness", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Raises the picture tube's black level, as turning up a TV's brightness did. The blanking intervals and sync pulses become visible when the picture rolls or tears.",
            section: "Reception"),
        GlitchParam(
            id: "ghost_level", label: "Ghost", group: .reception,
            kind: .slider(min: -1, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "A reflected copy of the signal arriving late (multipath). Negative values invert it, as reflections often did. Its color shifts with the delay, because the delayed color carrier arrives at a different phase.",
            section: "Reception"),
        GlitchParam(
            id: "ghost_delay", label: "Ghost delay", group: .reception,
            kind: .slider(min: 0.2, max: 12, percent: false, unit: "µs"), defaultValue: 2,
            help: "How late the reflection arrives. 1 µs is about 2% of the picture width — a reflection path roughly 300 m longer than the direct one.",
            section: "Reception"),
        GlitchParam(
            id: "hum", label: "Hum", group: .reception,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Mains hum leaking into the video: light and dark bars that drift slowly up the picture (60 Hz hum against the 59.94 Hz color field rate), bending the picture where the sync separator is pulled off.",
            section: "Reception"),
        GlitchParam(
            id: "closed_captions", label: "Caption data", group: .reception,
            kind: .toggle, defaultValue: 1,
            help: "Line 21 carries closed-caption data — the row of dashes visible in the blanking bar when the picture rolls.",
            section: "Reception"),
    ]

    static let vcr: [GlitchParam] = [
        GlitchParam(
            id: vcrID, label: "VCR", group: .deck, kind: .toggle, defaultValue: 0,
            help: "Play the picture from a simulated VHS tape: it is recorded as an FM signal on the tape's slanted tracks and read back by the deck's two spinning heads, through everything the tape and heads are doing to it."),

        // The tape.
        GlitchParam(
            id: "tape_seed", label: "Cassette", group: .tape, kind: .seed, defaultValue: 1,
            help: "Which cassette: another one in the same condition, with its own flaws in their own places, its tracks bent a little differently and its sticky patches elsewhere. On a clean tape there's nothing to move, so it looks the same."),
        GlitchParam(
            id: "tape_format", label: "Format", group: .tape, kind: .choice(TapeSystem.names), defaultValue: 0,
            help: "The kind of cassette and deck. S-VHS is VHS tape and tracks with the picture recorded on a higher, wider-swinging carrier: about 400 lines of detail instead of 240, the same color. Betamax is the same half-inch tape on a larger drum, so the heads cross it faster. Hi8 is an 8 mm camcorder tape: S-VHS's detail on tracks a third as wide, written by a small drum, so a flaw of the same size covers more of the picture and a worn or dirty head costs more."),
        GlitchParam(
            id: "tape_speed", label: "Recorded at", group: .tape, kind: .choice(TapeFormat.names), defaultValue: 0,
            help: "The tape speed it was recorded at. LP and EP move the tape on half or a third as far between fields, so the tracks are narrower and closer: a slightly noisier picture, color crosstalk from the neighboring tracks that the deck's comb filter has to cancel, flaws that take longer to pass (a damaged stretch of tape plays for three times as long in EP), and less forgiveness of tracking errors and skew. Betamax's three speeds are βI, βII and βIII; Hi8 has SP and LP only."),
        GlitchParam(
            id: "tape_generation", label: "Generation", group: .tape,
            kind: .choice(["Original", "Copy", "Copy of a copy", "Third copy"]), defaultValue: 0,
            help: "How many times the picture was dubbed from tape to tape before this one, at this tape's speed. Each copy is really played back, sent over a composite cable — where the recording deck has to pull picture and color apart again, losing fine detail and mistaking some of it for color — and recorded again: softness, noise, smeared color and every deck's timing errors pile up."),
        GlitchParam(
            id: "tape_wear", label: "Wear", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Age and plays. The magnetic coating weakens and roughens, so the heads read a weaker signal over a slightly larger gap — noisier pictures, then sparkles where the signal sinks to the FM threshold — and pinholes appear in the oxide."),
        GlitchParam(
            id: "tape_dropouts", label: "Oxide flaws", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Pinholes and flakes missing from the magnetic coating: dropouts. Each is a short dash that starts with a spark, somewhere new every field; turn it up for more of them, a blizzard at the top. With Dropout compensation on the deck fills each dash from the line above; off, they are black and white streaks and they jog the picture. A flaw smaller than one 58 µm track only weakens the signal, and is seen only when the signal is weak already."),
        GlitchParam(
            id: "tape_scratches", label: "Scratches", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Scratches along the tape from worn guides. Height across the tape is height in the picture, so a lengthwise scratch is a thin sparkling line right across, at the same height in every field. Turn it up for more lines, not thicker ones."),
        GlitchParam(
            id: "tape_creases", label: "Creases", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Folds across the tape. The heads cross each one a little earlier every field, so it sweeps up through the picture as a band of noise over a few seconds; the fold also shortens the track, a timing jump the TV has to chase."),
        GlitchParam(
            id: "tape_edge_damage", label: "Edge damage", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Crinkled tape edges, from a deck that chewed it. The tracks start at the bottom edge and end at the top, so the damage lifts the tape off the heads at the top and bottom of the picture."),
        GlitchParam(
            id: "tape_mold", label: "Mold", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Fungus colonies, thickest near the edges where it grows in the wound pack. Each one lifts the tape off the heads and eats into the coating, and it sheds — what it sheds collects on the heads."),
        GlitchParam(
            id: "tape_sticky", label: "Sticky shed", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The binder holding the oxide on has soaked up moisture and gone gummy in patches. The tape plays clean until a patch reaches the guides; then it sticks — edges shiver as it squeals, the top of the picture leans and noise creeps in as the tape drags — and tears loose with a sideways lurch. Turn it up for patches that come more often and hold harder. The gummy oxide also clogs the heads."),
        GlitchParam(
            id: "tape_vaseline", label: "Vaseline", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "A film smeared on the tape, holding the heads off it. Spacing costs the short-wavelength picture signal far more than the long-wavelength color, so the picture breaks into noise while color survives and smears. It rubs off onto the heads, too."),

        GlitchParam(
            id: "recording_start", label: "Recording start", group: .tape, kind: .toggle, defaultValue: 0,
            help: "Start a recording here. The control track jumps and the deck catches up. On a clip the previous shot’s color leaks through briefly. Switch on at a cut, then off before the next cut to rearm.",
            section: "Recorded over"),

        // What it was recorded over (RainbowNoise.swift).
        GlitchParam(
            id: "rainbow_noise", label: "Rainbow noise", group: .tape, kind: .toggle, defaultValue: 0,
            help: "The recording was made over a tape that already had something on it, and the old recording's color shows through the new picture: a stripe of color that leans and races across for the first second while the deck gets up to speed, then stands upright and drifts, its hue changing down the picture and from moment to moment. It is there for as long as this is on, and starts with the picture; switch it on and off at keyframes to have it start at a cut or come and go.",
            section: "Recorded over"),
        GlitchParam(
            id: "rainbow_intensity", label: "Intensity", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0.5,
            help: "How much of what was on the tape before comes through. Low, it is the one narrow stripe. Turn it up and more join it: more narrow stripes that drift on their own, then wider bands of the old picture's color that shift and change. Needs Rainbow noise.",
            section: "Recorded over"),
        GlitchParam(
            id: "rainbow_color", label: "Color", group: .tape,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0.5,
            help: "How strong the stripes' color is: how much of the old color survived under the new recording. Needs Rainbow noise.",
            section: "Recorded over"),

        // The deck: its heads...
        GlitchParam(
            id: "head_wear", label: "Head wear", group: .deck,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Worn heads stand less proud of the drum and lose their grip on the tape. Black streaks trail bright edges first; then bands of snow and tearing drift through the picture and come and go, worst at the top and bottom, and the color gets noisy.",
            section: "Heads"),
        GlitchParam(
            id: "head_dirt", label: "Head dirt", group: .deck,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "Debris already on the heads when play starts. It holds them off the tape; each head carries its own, so one can be clogged while the other is clear — every other field fails. It shifts a little as the tape drags over it, so each head's picture drifts between worse and better.",
            section: "Heads"),
        GlitchParam(
            id: "dirt_buildup", label: "Dirt buildup", group: .deck,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "How readily the heads collect what the tape sheds — low for a deck that's had a head-cleaning tape, high for one that never has. Every tape sheds a little, so an uncleaned deck clogs for a moment now and then on any tape; shedding tapes (mold, wear, flaws, sticky shed) clog it far more, and worn heads clog more easily. Clogs wipe off or knock loose.",
            section: "Heads"),
        GlitchParam(
            id: "head_mismatch", label: "Head mismatch", group: .deck,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "How unevenly the two heads have aged: one reads a weaker signal than the other, and since they take turns, field by field, the picture flickers between them.",
            section: "Heads"),
        GlitchParam(
            id: "head_switch", label: "Head switching", group: .deck,
            kind: .slider(min: 0, max: 8, percent: false, unit: "µs"), defaultValue: 0,
            help: "How far the two heads are from exactly opposite on the drum, as a timing jump when the deck changes heads just before vertical sync. The bottom lines jump sideways and the TV's AFC chases the jump into the top of the next field — the bend called flagging.",
            section: "Heads"),

        // ...its transport...
        GlitchParam(
            id: "back_tension", label: "Back tension", group: .deck,
            kind: .slider(min: -1, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "How hard the supply reel holds the tape back, against the deck that recorded it. Tighter stretches the tape, so each field's lines arrive a little later than the last, and the heads switch with a jump: skew, the top of the picture hooking sideways (further on a TV with a slow AFC response). Too slack and the tension wanders, so the top of the picture waves from side to side, and as the tape loses and regains contact with the heads, the noise at the top comes and goes. Up to half is a deck out of adjustment; past that is a stretched tape or a reel hardly braked at all, and the heads can no longer follow the tracks the whole way down (noise bars, worst on LP and EP).",
            section: "Transport"),
        GlitchParam(
            id: "transport_flutter", label: "Flutter", group: .deck,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "A tired transport: a worn drum motor and bearings, stretched belts, a lumpy pinch roller. The drum's speed wavers smoothly, so the picture's verticals bow and sway, in a shape that crawls and changes — broad bends on a TV with slow AFC, tighter ones on a fast one — and the capstan, pinch roller and supply reel have distinct cycles, so the tracking breathes at rates set by tape speed. The second half of the travel goes well past any deck still in use.",
            section: "Transport"),

        // ...and the controls on its front.
        GlitchParam(
            id: "tracking_offset", label: "Tracking", group: .deck,
            kind: .slider(min: -1, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The tracking control: it shifts when the tracking servo expects the control-track pulses, moving the tape along so the heads ride beside their tracks instead of on them (±100% is a whole track). The picture holds up until a head is mostly on its neighbor's track, recorded at the other azimuth — then noise bands break out wherever the tracks bend furthest from the heads' path. Tapes recorded on another deck need a little.",
            section: "Controls"),
        GlitchParam(
            id: "auto_tracking", label: "Auto tracking", group: .deck, kind: .toggle, defaultValue: 0,
            help: "The deck starts at the Tracking setting, then seeks a clearer picture. Leave this off to keep the noise bands you dialed in. Turn it on at a keyframe to show the deck recovering.",
            section: "Controls"),
        GlitchParam(
            id: "search_speed", label: "Search", group: .deck,
            kind: .slider(min: 1, max: 9, percent: false, unit: "×"), defaultValue: 1,
            help: "Fast-forward picture search: the tape runs n× as fast, so each head's sweep crosses n−1 tracks. On the tracks of its own azimuth it reads picture; on the others, noise, with the color gone where the comb filter cancels it. The bars stand still at odd speeds and drift between them.",
            section: "Controls"),
        GlitchParam(
            id: "dropout_compensation", label: "Dropout compensation", group: .deck,
            kind: .toggle, defaultValue: 1,
            help: "The deck watches the signal coming off the heads and, where it drops out, repeats the line before — its sync pulse too. On, a dropout is a short smear of the line above. Longer dropouts soften as that line circulates through the delay. Off, it shows as the demodulator's black and white streaks, and one that lands on a sync pulse jogs the picture sideways.",
            section: "Controls"),
        GlitchParam(
            id: "deck_sharpness", label: "Sharpness", group: .deck,
            kind: .slider(min: -1, max: 1, percent: true, unit: ""), defaultValue: 0,
            help: "The deck's picture control. Toward sharp, edges get a bright and dark outline either side and fine detail stands out — and so does the grain; the top of the travel goes well past what a real deck's knob did. Toward soft, detail and grain both melt away. In the middle the deck plays the tape as it is.",
            section: "Controls"),
        GlitchParam(
            id: "deck_noise_reduction", label: "Noise reduction", group: .deck,
            kind: .slider(min: 0, max: 1, percent: true, unit: ""), defaultValue: 0.5,
            help: "How much of the picture's faint fine detail the deck takes for noise and removes. Half is what every deck does. Off leaves the tape's grain as it comes off the heads; turned up, grain goes and faint texture goes with it, so skin and walls turn smooth and waxy while strong edges stay.",
            section: "Controls"),
        GlitchParam(
            id: "both_fields", label: "Use both fields", group: .deck, kind: .toggle, defaultValue: 0,
            help: "A TV picture is two fields, one from each of the deck's two heads, a sixtieth of a second apart on alternate lines. Off, each frame shows the latest field alone — at 30 frames a second that is always the same head. On, alternate lines come from successive moments on a video clip. Moving edges show fine comb teeth. On any source, a mismatched or clogged head shows on every other line, and where the two fields sit differently (the jump at the head switch, a wavering tape) edges turn comb-toothed. Takes about twice as long to draw.",
            section: "Controls"),
    ]

    /// VCR controls applied when a field is drawn: they change nothing about
    /// how the tape plays over time.
    public static let vcrDrawOnly: Set<String> = ["deck_sharpness", "deck_noise_reduction", "both_fields"]

    public static let byID: [String: GlitchParam] =
        Dictionary(uniqueKeysWithValues: all.map { ($0.id, $0) })

    public static var defaultValues: [String: Double] {
        Dictionary(uniqueKeysWithValues: all.map { ($0.id, $0.defaultValue) })
    }

    /// The controls a panel shows for a group (the VCR switch lives in the
    /// VCR panel's header instead).
    public static func controls(in group: Group) -> [GlitchParam] {
        all.filter { $0.group == group && $0.id != vcrID && !hidden.contains($0.id) }
    }

    /// Controls kept out of the panels and out of `describe`: they still
    /// work when a look or the command line sets them. The tape formats
    /// (Finn, 2026-12-21: "It doesn't make enough of a difference to
    /// matter… this just adds complexity without any payoff"), and the
    /// deck's Noise reduction (same day: "seems redundant versus just
    /// leaving one of the other noise generation settings at a lower
    /// value"; it was the weakest VCR control, and he had it removed).
    public static let hidden: Set<String> = ["tape_format", "deck_noise_reduction"]

    /// Every control of a group, the hidden ones too (what a Reset clears).
    public static func everything(in group: Group) -> [GlitchParam] {
        all.filter { $0.group == group && $0.id != vcrID }
    }
}

/// A named condition for the VCR panel's Tape and Deck pickers: a starting
/// point for that group's knobs, which can then be adjusted.
/// The knob setting that damages a tape as `amount` did before the damage
/// knobs' top ends were strengthened (TapeParams.topEndGains), for values
/// that must keep their look: the tape choices and migrated old looks.
func asBefore(_ key: String, _ amount: Double) -> Double {
    TapeParams.knobIn028(key, forAmount: amount)
}

public struct VcrCondition: Identifiable, Sendable {
    public let name: String
    public let help: String
    public let values: [String: Double]
    public var id: String { name }

    /// The knobs a picker sets: a tape's condition, or a deck's heads (not
    /// the transport knobs, nor dropout compensation).
    public static let tapeKeys = ["tape_speed", "tape_generation", "tape_wear", "tape_dropouts",
                                  "tape_scratches", "tape_creases", "tape_edge_damage", "tape_mold",
                                  "tape_sticky", "tape_vaseline"]
    public static let deckKeys = ["head_wear", "head_dirt", "dirt_buildup", "head_mismatch",
                                  "head_switch", "back_tension", "transport_flutter"]

    public static let tapes: [VcrCondition] = [
        VcrCondition(name: "Brand new", help: "Fresh out of the shrink-wrap.",
                     values: [:]),
        VcrCondition(name: "Used", help: "A rental: played a few dozen times.",
                     values: ["tape_wear": asBefore("tape_wear", 0.3), "tape_dropouts": asBefore("tape_dropouts", 0.15), "tape_scratches": asBefore("tape_scratches", 0.1)]),
        VcrCondition(name: "Worn out", help: "Played to death in a garage for twenty years.",
                     values: ["tape_wear": asBefore("tape_wear", 0.75), "tape_dropouts": asBefore("tape_dropouts", 0.5), "tape_scratches": asBefore("tape_scratches", 0.45),
                              "tape_creases": 0.15, "tape_edge_damage": asBefore("tape_edge_damage", 0.2)]),
        VcrCondition(name: "Moldy", help: "Stored somewhere damp.",
                     values: ["tape_wear": asBefore("tape_wear", 0.5), "tape_dropouts": asBefore("tape_dropouts", 0.35), "tape_mold": 0.7,
                              "tape_edge_damage": asBefore("tape_edge_damage", 0.1)]),
        VcrCondition(name: "Vaselined", help: "Smeared on purpose.",
                     values: ["tape_wear": asBefore("tape_wear", 0.2), "tape_vaseline": 0.6]),
        VcrCondition(name: "Chewed", help: "Eaten by a deck and wound back by hand.",
                     values: ["tape_wear": asBefore("tape_wear", 0.4), "tape_dropouts": asBefore("tape_dropouts", 0.3), "tape_scratches": asBefore("tape_scratches", 0.4),
                              "tape_creases": asBefore("tape_creases", 0.7),
                              "tape_edge_damage": asBefore("tape_edge_damage", 0.7)]),
        VcrCondition(name: "Sticky", help: "Its binder is breaking down: it squeals, stutters and sheds.",
                     values: ["tape_wear": asBefore("tape_wear", 0.45), "tape_dropouts": asBefore("tape_dropouts", 0.2), "tape_sticky": 0.75]),
        VcrCondition(name: "Bootleg", help: "A copy of a copy, squeezed onto a tape at EP.",
                     values: ["tape_speed": 2, "tape_generation": 2, "tape_wear": asBefore("tape_wear", 0.35),
                              "tape_dropouts": asBefore("tape_dropouts", 0.15), "tape_scratches": asBefore("tape_scratches", 0.1)]),
    ]

    public static let decks: [VcrCondition] = [
        VcrCondition(name: "Clean heads", help: "Freshly cleaned with a head-cleaning tape.",
                     values: [:]),
        VcrCondition(name: "Dirty heads", help: "Never cleaned: carries some debris, and picks up more.",
                     values: ["head_wear": 0.15, "head_dirt": 0.4, "dirt_buildup": 0.55,
                              "head_mismatch": 0.3]),
        VcrCondition(name: "Worn heads", help: "Thousands of hours on the drum.",
                     values: ["head_wear": 0.7, "head_dirt": 0.05, "dirt_buildup": 0.2,
                              "head_mismatch": 0.35, "head_switch": 1.5, "transport_flutter": 0.2]),
        VcrCondition(name: "Worn transport", help: "Stretched belts and a slack back-tension band.",
                     values: ["head_wear": 0.2, "head_switch": 2, "back_tension": -0.5,
                              "transport_flutter": asBefore("transport_flutter", 0.6)]),
        VcrCondition(name: "Neglected", help: "Worn, filthy, and still in use.",
                     values: ["head_wear": 0.5, "head_dirt": 0.55, "dirt_buildup": 0.8,
                              "head_mismatch": 0.5, "head_switch": 2.5, "back_tension": -0.35,
                              "transport_flutter": 0.45]),
    ]

    /// The knobs the Glitch panel's Connection picker sets: how the picture
    /// reaches the TV.
    public static let connectionKeys = ["rf", "rf_crawl", "rf_color", "rf_smear", "rf_soft", "rf_offset",
                                        "signal_strength", "ghost_level", "ghost_delay", "hum"]

    /// How the picture reaches the TV: starting points for the RF controls
    /// and the knobs that go with a connection.
    public static let connections: [VcrCondition] = [
        VcrCondition(name: "Direct", help: "Brightness and color arrive apart: nothing in the way.",
                     values: [:]),
        VcrCondition(name: "RF, clean", help: "Channel 3 through the antenna socket, everything screwed down tight: fringes on edges, the color trailing a little, a little grain, a faint echo after edges.",
                     values: ["rf": 1, "signal_strength": 0.9, "ghost_level": 0.08, "ghost_delay": 0.35,
                              "rf_crawl": 0.1, "rf_color": 1.3, "rf_smear": 0.25]),
        VcrCondition(name: "RF, typical", help: "A console through a switch box: grain, ragged fringes, color trailing to the right, a close ghost, a little soft.",
                     values: ["rf": 1, "signal_strength": 0.82, "ghost_level": 0.14, "ghost_delay": 0.4,
                              "hum": 0.04, "rf_crawl": 0.25, "rf_color": 1.75, "rf_smear": 0.5, "rf_soft": 0.2]),
        VcrCondition(name: "RF, rough", help: "A loose switch box on an old set, not quite on the channel: snow, a strong ghost, hum, hard crawling edges, smeared and unsteady color.",
                     values: ["rf": 1, "signal_strength": 0.72, "ghost_level": 0.24, "ghost_delay": 0.5,
                              "hum": 0.1, "rf_crawl": 0.55, "rf_color": 2.65, "rf_smear": 0.75, "rf_soft": 0.35,
                              "rf_offset": 0.3]),
    ]

    /// The condition whose values `values` match exactly, if any.
    public static func matching(_ list: [VcrCondition], keys: [String],
                                in values: [String: Double]) -> VcrCondition? {
        list.first { c in
            keys.allSatisfy { k in
                abs((values[k] ?? GlitchParam.byID[k]?.defaultValue ?? 0)
                    - (c.values[k] ?? GlitchParam.byID[k]?.defaultValue ?? 0)) < 1e-6
            }
        }
    }

    /// `values` with this condition applied to `keys`.
    public func applied(to values: [String: Double], keys: [String]) -> [String: Double] {
        var out = values
        for k in keys { out[k] = self.values[k] ?? GlitchParam.byID[k]?.defaultValue ?? 0 }
        return out
    }
}

/// The glitch stage's settings for one moment: every knob's value, keyed by
/// `GlitchParam.id` (the same flat form presets and keyframes store).
public struct GlitchSettings: Equatable, Sendable {
    public var values: [String: Double]

    public init(values: [String: Double] = GlitchParam.defaultValues) {
        // Missing keys (older presets) fall back to the healthy defaults.
        self.values = GlitchParam.defaultValues.merging(values) { _, new in new }
    }

    public subscript(_ id: String) -> Double {
        values[id] ?? GlitchParam.byID[id]?.defaultValue ?? 0
    }

    public func flag(_ id: String) -> Bool { self[id] >= 0.5 }

    /// Whether the VCR plays the picture (its panel is switched on).
    public var vcr: Bool { flag(GlitchParam.vcrID) }

    /// These settings with every Reception knob back to healthy — the
    /// stage's input when only the VCR panel is on.
    public var receptionHealthy: GlitchSettings {
        var v = values
        for p in GlitchParam.reception { v[p.id] = p.defaultValue }
        return GlitchSettings(values: v)
    }

    /// These settings with the VCR switched off.
    public var withoutVCR: GlitchSettings {
        var v = values
        v[GlitchParam.vcrID] = 0
        return GlitchSettings(values: v)
    }

    /// Knobs that change the simulation's evolving state: anything touching
    /// sync, timing or signal level, and everything about the tape and deck
    /// (the tape decides where sync is lost; the heads collect dirt as it
    /// plays; the dropout compensator decides whether a flaw costs sync).
    /// The rest — ghost, brightness, caption data — are applied when the
    /// field is drawn, so changing them never needs the history re-run.
    public static let timingIDs: Set<String> = Set(
        ["signal_strength", "vertical_hold", "horizontal_hold", "afc_speed", "hum", "rf", "rf_offset"]
        + GlitchParam.vcr.map(\.id).filter { !GlitchParam.vcrDrawOnly.contains($0) })

    public var timing: [String: Double] { values.filter { Self.timingIDs.contains($0.key) } }

    /// Values saved by older versions, in today's terms.
    ///
    /// Before the VCR panel, the Tape knobs were effects drawn on the
    /// signal; their nearest physical causes are a flawed or creased tape
    /// and dirty heads, and a look that used any of them gets the VCR
    /// switched on (it was playing a tape). Values that already have the
    /// VCR key keep its setting.
    ///
    /// Before the transport was simulated (0.24), Tracking was an amount of
    /// error that drew a noise band, and Time-base jitter was in µs: they
    /// become a tracking offset that puts the heads near the edge of their
    /// tracks, and Flutter.
    /// A look's values as this version reads them, from a look saved as
    /// `lookVersion`: before version 3 (0.27.0 and earlier) Wear, Oxide
    /// flaws, Scratches and Edge damage followed straight lines above half
    /// (see TapeParams.curves); each becomes the slider position that damaged
    /// the tape the same in 0.28 (TapeParams.knobIn028: Oxide flaws' curve
    /// has moved since, and looks keep their place on the slider). (Before
    /// `migrated`: older looks' tape keys come out of that already on these
    /// curves.)
    ///
    /// Before version 4 Back tension ran straight to its ends; above half
    /// it now goes four times as far (TransportParams.tensionTopEnd), so an
    /// older look's setting becomes the position that stretches the tape as
    /// much as it did.
    public static func upgraded(_ values: [String: Double], lookVersion: Int) -> [String: Double] {
        guard lookVersion < 4 else { return values }
        var v = values
        if let k = v["back_tension"] {
            let a = min(1, max(-1, k))
            v["back_tension"] = (a < 0 ? -1 : 1) * TapeParams.knob(forAmount: abs(a), gain: TransportParams.tensionTopEnd)
        }
        guard lookVersion < 3 else { return v }
        for key in TapeParams.curves.keys {
            guard let k = v[key] else { continue }
            v[key] = TapeParams.knobIn028(key, forAmount: TapeParams.amountIn027(key, min(1, max(0, k))))
        }
        return v
    }

    public static func migrated(_ values: [String: Double]) -> [String: Double] {
        var v = values
        if v[GlitchParam.vcrID] == nil {
            let kept = ["head_switch", "timebase_jitter", "tracking", "search_speed"]
            var usedTape = false
            if let c = v.removeValue(forKey: "head_clog"), c > 0 {
                v["head_dirt"] = min(1, c * 0.9)
                usedTape = true
            }
            if let c = v.removeValue(forKey: "crinkle"), c > 0 {
                v["tape_creases"] = asBefore("tape_creases", min(1, c))
                usedTape = true
            }
            if let d = v.removeValue(forKey: "dropouts"), d > 0 {
                v["tape_dropouts"] = asBefore("tape_dropouts", min(1, d))
                usedTape = true
            }
            for k in kept {
                let healthy: Double = k == "search_speed" ? 1 : 0
                if let x = v[k], abs(x - healthy) > 1e-9 { usedTape = true }
            }
            v[GlitchParam.vcrID] = usedTape ? 1 : 0
        }
        if let e = v.removeValue(forKey: "tracking") {
            v["tracking_offset"] = e > 1e-9 ? min(1, 0.45 + 0.4 * e) : 0
        }
        if let j = v.removeValue(forKey: "timebase_jitter") {
            v["transport_flutter"] = asBefore("transport_flutter", min(1, max(0, j / 2.5)))
        }
        return v
    }
}
