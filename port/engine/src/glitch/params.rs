//! The Glitch stage's knobs: a port of the Mac's `GlitchParams.swift`. The
//! stage simulates a TV receiver and a VCR transport, so every control is a
//! knob that existed on one of them (or a physical condition of the signal).
//! Defaults describe a healthy set on a clean signal: enabling the stage
//! changes nothing until a knob is turned.

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    /// The TV and the signal reaching it (the Glitch panel).
    Reception,
    /// The cassette's condition (the VCR panel).
    Tape,
    /// The deck: its heads and transport (the VCR panel).
    Deck,
}

impl Group {
    pub const ALL: [Group; 3] = [Group::Reception, Group::Tape, Group::Deck];
    pub fn label(self) -> &'static str {
        match self {
            Group::Reception => "Reception",
            Group::Tape => "Tape",
            Group::Deck => "Deck",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// `percent` controls show 0–100 (or ±100); `unit` labels the rest.
    Slider { min: f64, max: f64, percent: bool, unit: &'static str },
    Toggle,
    /// A whole number picking one of endlessly many variations (which
    /// cassette): a "next one" button, never interpolated.
    Seed,
    /// One of a few named settings, stored as its index.
    Choice(&'static [&'static str]),
}

#[derive(Clone, Copy, Debug)]
pub struct GlitchParam {
    pub id: &'static str,
    pub label: &'static str,
    pub group: Group,
    pub kind: Kind,
    pub default: f64,
    pub help: &'static str,
    /// A heading the control sits under within its group's panel section
    /// (shown where it changes).
    pub section: Option<&'static str>,
}

impl GlitchParam {
    pub fn is_toggle(&self) -> bool {
        self.kind == Kind::Toggle
    }
    /// Stepped, not blended, between keyframes.
    pub fn is_discrete(&self) -> bool {
        matches!(self.kind, Kind::Toggle | Kind::Seed | Kind::Choice(_))
    }
}

/// The VCR panel's on/off switch, kept with the knobs so it is saved,
/// keyframed and exported along with them.
pub const VCR_ID: &str = "vcr";

const fn slider(min: f64, max: f64, percent: bool, unit: &'static str) -> Kind {
    Kind::Slider { min, max, percent, unit }
}

pub const PARAMS: [GlitchParam; 44] = [
    // The antenna socket (composite.rs).
    GlitchParam { id: "rf", label: "RF input", group: Group::Reception, kind: Kind::Toggle, default: 0.0,
        help: "The picture reaches the TV on channel 3 through its antenna socket, as a game console or VCR sent it: one signal carrying brightness and color together, through the tuner, which the set has to pull apart again. Hard edges get colored fringes that differ from line to line and crawl, the finest detail goes, and the tuner's noise is in it. Signal strength, Ghost and Hum below act on that signal: the snow comes out colored and ragged, the ghost in whatever color its delay gives it. Boldest on a low Downscale (256 or 320 wide).", section: Some("Antenna socket") },
    GlitchParam { id: "rf_crawl", label: "Edge crawl", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "How much the set makes of the signal's fast changes: dots crawling beside every change of color, harder outlines, somewhat stronger fringes, and a crisper, grainier picture. It adds little color of its own, and the picture's own color stays where Color puts it. Needs RF input.", section: Some("Antenna socket") },
    GlitchParam { id: "rf_color", label: "Color", group: Group::Reception, kind: slider(0.0, 4.0, true, ""), default: 1.0,
        help: "The picture's own color: black and white at 0, as sent at 100%, garish above. Fringes and noise are Edge crawl's. Needs RF input.", section: Some("Antenna socket") },
    GlitchParam { id: "rf_smear", label: "Tuner smear", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "The color arrives late and takes a while to arrive: it trails to the right of everything it colors and is thin just inside each left edge. The brightness stays where it is. Needs RF input.", section: Some("Antenna socket") },
    GlitchParam { id: "rf_soft", label: "Softness", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "The set passes less of the picture's detail: edges blur, small text merges. Color and levels are untouched. Needs RF input.", section: Some("Antenna socket") },
    GlitchParam { id: "rf_offset", label: "Tuner offset", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "The set tuned off the channel. The picture goes hazy — detail loses contrast, with a soft halo round large shapes — and the color starves: noisier, its hue wandering from line to line, then flickering out to black and white near the end. Needs RF input.", section: Some("Antenna socket") },
    GlitchParam { id: "signal_strength", label: "Signal strength", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 1.0,
        help: "Antenna signal level. Lowering it brings snow first, then flickering and lost color as the color burst drowns, then broken sync as the sync pulses do — the order a real set fails in.", section: Some("Reception") },
    GlitchParam { id: "vertical_hold", label: "Vertical hold", group: Group::Reception, kind: slider(-1.0, 1.0, true, ""), default: 0.0,
        help: "The vertical oscillator's free-running speed. Near the center the sync pulses pull it into lock; past the lock range the picture rolls, with the blanking bar crossing the screen.", section: Some("Reception") },
    GlitchParam { id: "horizontal_hold", label: "Horizontal hold", group: Group::Reception, kind: slider(-1.0, 1.0, true, ""), default: 0.0,
        help: "The horizontal oscillator's free-running speed. Off center the picture slides sideways as the AFC strains to hold it; further and lock breaks — the picture tears into diagonal bands and the color goes wild.", section: Some("Reception") },
    GlitchParam { id: "afc_speed", label: "AFC response", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 0.5,
        help: "How quickly the TV's horizontal AFC follows timing changes. Slow sets ride out noise but bend at the top of the picture on VCR playback (flagging); fast ones track tape timing but jitter in noise.", section: Some("Reception") },
    GlitchParam { id: "brightness", label: "Brightness", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Raises the picture tube's black level, as turning up a TV's brightness did. The blanking intervals and sync pulses become visible when the picture rolls or tears.", section: Some("Reception") },
    GlitchParam { id: "ghost_level", label: "Ghost", group: Group::Reception, kind: slider(-1.0, 1.0, true, ""), default: 0.0,
        help: "A reflected copy of the signal arriving late (multipath). Negative values invert it, as reflections often did. Its color shifts with the delay, because the delayed color carrier arrives at a different phase.", section: Some("Reception") },
    GlitchParam { id: "ghost_delay", label: "Ghost delay", group: Group::Reception, kind: slider(0.2, 12.0, false, "µs"), default: 2.0,
        help: "How late the reflection arrives. 1 µs is about 2% of the picture width — a reflection path roughly 300 m longer than the direct one.", section: Some("Reception") },
    GlitchParam { id: "hum", label: "Hum", group: Group::Reception, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Mains hum leaking into the video: light and dark bars that drift slowly up the picture (60 Hz hum against the 59.94 Hz color field rate), bending the picture where the sync separator is pulled off.", section: Some("Reception") },
    GlitchParam { id: "closed_captions", label: "Caption data", group: Group::Reception, kind: Kind::Toggle, default: 1.0,
        help: "Line 21 carries closed-caption data — the row of dashes visible in the blanking bar when the picture rolls.", section: Some("Reception") },
    GlitchParam { id: "vcr", label: "VCR", group: Group::Deck, kind: Kind::Toggle, default: 0.0,
        help: "Play the picture from a simulated VHS tape: it is recorded as an FM signal on the tape's slanted tracks and read back by the deck's two spinning heads, through everything the tape and heads are doing to it.", section: None },
    GlitchParam { id: "tape_seed", label: "Cassette", group: Group::Tape, kind: Kind::Seed, default: 1.0,
        help: "Which cassette: another one in the same condition, with its own flaws in their own places, its tracks bent a little differently and its sticky patches elsewhere. On a clean tape there's nothing to move, so it looks the same.", section: None },
    GlitchParam { id: "tape_format", label: "Format", group: Group::Tape, kind: Kind::Choice(&super::tape::TapeSystem::NAMES), default: 0.0,
        help: "The kind of cassette and deck. S-VHS is VHS tape and tracks with the picture recorded on a higher, wider-swinging carrier: about 400 lines of detail instead of 240, the same color. Betamax is the same half-inch tape on a larger drum, so the heads cross it faster. Hi8 is an 8 mm camcorder tape: S-VHS's detail on tracks a third as wide, written by a small drum, so a flaw of the same size covers more of the picture and a worn or dirty head costs more.", section: None },
    GlitchParam { id: "tape_speed", label: "Recorded at", group: Group::Tape, kind: Kind::Choice(&["SP", "LP", "EP"]), default: 0.0,
        help: "The tape speed it was recorded at. LP and EP move the tape on half or a third as far between fields, so the tracks are narrower and closer: a slightly noisier picture, color crosstalk from the neighboring tracks that the deck's comb filter has to cancel, flaws that take longer to pass (a damaged stretch of tape plays for three times as long in EP), and less forgiveness of tracking errors and skew. Betamax's three speeds are βI, βII and βIII; Hi8 has SP and LP only.", section: None },
    GlitchParam { id: "tape_generation", label: "Generation", group: Group::Tape, kind: Kind::Choice(&["Original", "Copy", "Copy of a copy", "Third copy"]), default: 0.0,
        help: "How many times the picture was dubbed from tape to tape before this one, at this tape's speed. Each copy is really played back, sent over a composite cable — where the recording deck has to pull picture and color apart again, losing fine detail and mistaking some of it for color — and recorded again: softness, noise, smeared color and every deck's timing errors pile up.", section: None },
    GlitchParam { id: "tape_wear", label: "Wear", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Age and plays. The magnetic coating weakens and roughens, so the heads read a weaker signal over a slightly larger gap — noisier pictures, then sparkles where the signal sinks to the FM threshold — and pinholes appear in the oxide.", section: None },
    GlitchParam { id: "tape_dropouts", label: "Oxide flaws", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Pinholes and flakes missing from the magnetic coating: dropouts. Each is a short dash that starts with a spark, somewhere new every field; turn it up for more of them, a blizzard at the top. With Dropout compensation on the deck fills each dash from the line above; off, they are black and white streaks and they jog the picture. A flaw smaller than one 58 µm track only weakens the signal, and is seen only when the signal is weak already.", section: None },
    GlitchParam { id: "tape_scratches", label: "Scratches", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Scratches along the tape from worn guides. Height across the tape is height in the picture, so a lengthwise scratch is a thin sparkling line right across, at the same height in every field. Turn it up for more lines, not thicker ones.", section: None },
    GlitchParam { id: "tape_creases", label: "Creases", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Folds across the tape. The heads cross each one a little earlier every field, so it sweeps up through the picture as a band of noise over a few seconds; the fold also shortens the track, a timing jump the TV has to chase.", section: None },
    GlitchParam { id: "tape_edge_damage", label: "Edge damage", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Crinkled tape edges, from a deck that chewed it. The tracks start at the bottom edge and end at the top, so the damage lifts the tape off the heads at the top and bottom of the picture.", section: None },
    GlitchParam { id: "tape_mold", label: "Mold", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Fungus colonies, thickest near the edges where it grows in the wound pack. Each one lifts the tape off the heads and eats into the coating, and it sheds — what it sheds collects on the heads.", section: None },
    GlitchParam { id: "tape_sticky", label: "Sticky shed", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "The binder holding the oxide on has soaked up moisture and gone gummy in patches. The tape plays clean until a patch reaches the guides; then it sticks — edges shiver as it squeals, the top of the picture leans and noise creeps in as the tape drags — and tears loose with a sideways lurch. Turn it up for patches that come more often and hold harder. The gummy oxide also clogs the heads.", section: None },
    GlitchParam { id: "tape_vaseline", label: "Vaseline", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "A film smeared on the tape, holding the heads off it. Spacing costs the short-wavelength picture signal far more than the long-wavelength color, so the picture breaks into noise while color survives and smears. It rubs off onto the heads, too.", section: None },
    // What it was recorded over (rainbow.rs).
    GlitchParam { id: "rainbow_noise", label: "Rainbow noise", group: Group::Tape, kind: Kind::Toggle, default: 0.0,
        help: "The recording was made over a tape that already had something on it, and the old recording's color shows through the new picture: a stripe of color that leans and races across for the first second while the deck gets up to speed, then stands upright and drifts, its hue changing down the picture and from moment to moment. It is there for as long as this is on, and starts with the picture; switch it on and off at keyframes to have it start at a cut or come and go.", section: Some("Recorded over") },
    GlitchParam { id: "rainbow_intensity", label: "Intensity", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.5,
        help: "How much of what was on the tape before comes through. Low, it is the one narrow stripe. Turn it up and more join it: more narrow stripes that drift on their own, then wider bands of the old picture's color that shift and change. Needs Rainbow noise.", section: Some("Recorded over") },
    GlitchParam { id: "rainbow_color", label: "Color", group: Group::Tape, kind: slider(0.0, 1.0, true, ""), default: 0.5,
        help: "How strong the stripes' color is: how much of the old color survived under the new recording. Needs Rainbow noise.", section: Some("Recorded over") },
    GlitchParam { id: "head_wear", label: "Head wear", group: Group::Deck, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Worn heads stand less proud of the drum and lose their grip on the tape. Black streaks trail bright edges first; then bands of snow and tearing drift through the picture and come and go, worst at the top and bottom, and the color gets noisy.", section: Some("Heads") },
    GlitchParam { id: "head_dirt", label: "Head dirt", group: Group::Deck, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "Debris already on the heads when play starts. It holds them off the tape; each head carries its own, so one can be clogged while the other is clear — every other field fails. It shifts a little as the tape drags over it, so each head's picture drifts between worse and better.", section: Some("Heads") },
    GlitchParam { id: "dirt_buildup", label: "Dirt buildup", group: Group::Deck, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "How readily the heads collect what the tape sheds — low for a deck that's had a head-cleaning tape, high for one that never has. Every tape sheds a little, so an uncleaned deck clogs for a moment now and then on any tape; shedding tapes (mold, wear, flaws, sticky shed) clog it far more, and worn heads clog more easily. Clogs wipe off or knock loose.", section: Some("Heads") },
    GlitchParam { id: "head_mismatch", label: "Head mismatch", group: Group::Deck, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "How unevenly the two heads have aged: one reads a weaker signal than the other, and since they take turns, field by field, the picture flickers between them.", section: Some("Heads") },
    GlitchParam { id: "head_switch", label: "Head switching", group: Group::Deck, kind: slider(0.0, 8.0, false, "µs"), default: 0.0,
        help: "How far the two heads are from exactly opposite on the drum, as a timing jump when the deck changes heads just before vertical sync. The bottom lines jump sideways and the TV's AFC chases the jump into the top of the next field — the bend called flagging.", section: Some("Heads") },
    GlitchParam { id: "back_tension", label: "Back tension", group: Group::Deck, kind: slider(-1.0, 1.0, true, ""), default: 0.0,
        help: "How hard the supply reel holds the tape back, against the deck that recorded it. Tighter stretches the tape, so each field's lines arrive a little later than the last, and the heads switch with a jump: skew, the top of the picture hooking sideways (further on a TV with a slow AFC response). Too slack and the tension wanders, so the top of the picture waves from side to side, and as the tape loses and regains contact with the heads, the noise at the top comes and goes. Up to half is a deck out of adjustment; past that is a stretched tape or a reel hardly braked at all, and the heads can no longer follow the tracks the whole way down (noise bars, worst on LP and EP).", section: Some("Transport") },
    GlitchParam { id: "transport_flutter", label: "Flutter", group: Group::Deck, kind: slider(0.0, 1.0, true, ""), default: 0.0,
        help: "A tired transport: a worn drum motor and bearings, stretched belts, a lumpy pinch roller. The drum's speed wavers smoothly, so the picture's verticals bow and sway, in a shape that crawls and changes — broad bends on a TV with slow AFC, tighter ones on a fast one — and the capstan, pinch roller and supply reel have distinct cycles, so the tracking breathes at rates set by tape speed. The second half of the travel goes well past any deck still in use.", section: Some("Transport") },
    GlitchParam { id: "tracking_offset", label: "Tracking", group: Group::Deck, kind: slider(-1.0, 1.0, true, ""), default: 0.0,
        help: "The tracking control: it shifts when the tracking servo expects the control-track pulses, moving the tape along so the heads ride beside their tracks instead of on them (±100% is a whole track). The picture holds up until a head is mostly on its neighbor's track, recorded at the other azimuth — then noise bands break out wherever the tracks bend furthest from the heads' path. Tapes recorded on another deck need a little.", section: Some("Controls") },
    GlitchParam { id: "search_speed", label: "Search", group: Group::Deck, kind: slider(1.0, 9.0, false, "×"), default: 1.0,
        help: "Fast-forward picture search: the tape runs n× as fast, so each head's sweep crosses n−1 tracks. On the tracks of its own azimuth it reads picture; on the others, noise, with the color gone where the comb filter cancels it. The bars stand still at odd speeds and drift between them.", section: Some("Controls") },
    GlitchParam { id: "dropout_compensation", label: "Dropout compensation", group: Group::Deck, kind: Kind::Toggle, default: 1.0,
        help: "The deck watches the signal coming off the heads and, where it drops out, repeats the line before — its sync pulse too. On, a dropout is a short smear of the line above. Longer dropouts soften as that line circulates through the delay. Off, it shows as the demodulator's black and white streaks, and one that lands on a sync pulse jogs the picture sideways.", section: Some("Controls") },
    GlitchParam { id: "deck_sharpness", label: "Sharpness", group: Group::Deck, kind: slider(-1.0, 1.0, true, ""), default: 0.0,
        help: "The deck's picture control. Toward sharp, edges get a bright and dark outline either side and fine detail stands out — and so does the grain; the top of the travel goes well past what a real deck's knob did. Toward soft, detail and grain both melt away. In the middle the deck plays the tape as it is.", section: Some("Controls") },
    GlitchParam { id: "deck_noise_reduction", label: "Noise reduction", group: Group::Deck, kind: slider(0.0, 1.0, true, ""), default: 0.5,
        help: "How much of the picture's faint fine detail the deck takes for noise and removes. Half is what every deck does. Off leaves the tape's grain as it comes off the heads; turned up, grain goes and faint texture goes with it, so skin and walls turn smooth and waxy while strong edges stay.", section: Some("Controls") },
    GlitchParam { id: "both_fields", label: "Use both fields", group: Group::Deck, kind: Kind::Toggle, default: 0.0,
        help: "A TV picture is two fields, one from each of the deck's two heads, a sixtieth of a second apart on alternate lines. Off, each frame shows the latest field alone — at 30 frames a second that is always the same head. On, each frame holds the last two fields woven together, as a capture of a tape does: a mismatched or clogged head shows on every other line, and where the two fields sit differently (the jump at the head switch, a wavering tape) edges turn comb-toothed. Takes about twice as long to draw.", section: Some("Controls") },
];

/// VCR controls applied when a field is drawn: they change nothing about how
/// the tape plays over time.
pub const VCR_DRAW_ONLY: [&str; 3] = ["deck_sharpness", "deck_noise_reduction", "both_fields"];

/// Controls kept out of the panels and out of `describe`: they still work
/// when a look or the command line sets them. The tape formats and the
/// deck's Noise reduction make too little difference to be worth their place
/// (Mac: GlitchParam.hidden, 2026-12-21).
pub const HIDDEN: [&str; 2] = ["tape_format", "deck_noise_reduction"];

pub fn param(id: &str) -> Option<&'static GlitchParam> {
    PARAMS.iter().find(|p| p.id == id)
}

/// The controls a panel shows for a group (the VCR switch lives in the VCR
/// panel's header instead).
pub fn controls(group: Group) -> impl Iterator<Item = &'static GlitchParam> {
    everything(group).filter(|p| !HIDDEN.contains(&p.id))
}

/// Every control of a group, the hidden ones too (what a Reset clears).
pub fn everything(group: Group) -> impl Iterator<Item = &'static GlitchParam> {
    PARAMS.iter().filter(move |p| p.group == group && p.id != VCR_ID)
}

/// Knobs that change the simulation's evolving state: anything touching
/// sync, timing or signal level, and everything about the tape and deck (the
/// tape decides where sync is lost; the heads collect dirt as it plays; the
/// dropout compensator decides whether a flaw costs sync). The rest — ghost,
/// brightness, captions — apply when the field is drawn, so changing them
/// never needs the history re-run.
pub fn is_timing(id: &str) -> bool {
    matches!(id, "signal_strength" | "vertical_hold" | "horizontal_hold" | "afc_speed" | "hum" | "rf" | "rf_offset")
        || (!VCR_DRAW_ONLY.contains(&id) && param(id).is_some_and(|p| p.group != Group::Reception))
}

/// A named condition for the VCR panel's Tape and Deck pickers.
#[derive(Clone, Copy, Debug)]
pub struct VcrCondition {
    pub name: &'static str,
    pub help: &'static str,
    pub values: &'static [(&'static str, f64)],
}

pub const TAPE_KEYS: [&str; 10] = [
    "tape_speed", "tape_generation", "tape_wear", "tape_dropouts", "tape_scratches", "tape_creases", "tape_edge_damage", "tape_mold", "tape_sticky", "tape_vaseline",
];
pub const DECK_KEYS: [&str; 7] = ["head_wear", "head_dirt", "dirt_buildup", "head_mismatch", "head_switch", "back_tension", "transport_flutter"];

pub const TAPES: [VcrCondition; 8] = [
    VcrCondition { name: "Brand new", help: "Fresh out of the shrink-wrap.", values: &[] },
    VcrCondition { name: "Used", help: "A rental: played a few dozen times.", values: &[("tape_wear", 0.3), ("tape_dropouts", 0.15), ("tape_scratches", 0.1)] },
    VcrCondition {
        name: "Worn out",
        help: "Played to death in a garage for twenty years.",
        values: &[("tape_wear", 0.75), ("tape_dropouts", 0.5), ("tape_scratches", 0.45), ("tape_creases", 0.15), ("tape_edge_damage", 0.2)],
    },
    VcrCondition { name: "Moldy", help: "Stored somewhere damp.", values: &[("tape_wear", 0.5), ("tape_dropouts", 0.35), ("tape_mold", 0.7), ("tape_edge_damage", 0.1)] },
    VcrCondition { name: "Vaselined", help: "Smeared on purpose.", values: &[("tape_wear", 0.2), ("tape_vaseline", 0.6)] },
    VcrCondition {
        name: "Chewed",
        help: "Eaten by a deck and wound back by hand.",
        values: &[("tape_wear", 0.4), ("tape_dropouts", 0.3), ("tape_scratches", 0.4), ("tape_creases", 0.7), ("tape_edge_damage", 0.7)],
    },
    VcrCondition { name: "Sticky", help: "Its binder is breaking down: it squeals, stutters and sheds.", values: &[("tape_wear", 0.45), ("tape_dropouts", 0.2), ("tape_sticky", 0.75)] },
    VcrCondition {
        name: "Bootleg",
        help: "A copy of a copy, squeezed onto a tape at EP.",
        values: &[("tape_speed", 2.0), ("tape_generation", 2.0), ("tape_wear", 0.35), ("tape_dropouts", 0.15), ("tape_scratches", 0.1)],
    },
];

pub const DECKS: [VcrCondition; 5] = [
    VcrCondition { name: "Clean heads", help: "Freshly cleaned with a head-cleaning tape.", values: &[] },
    VcrCondition {
        name: "Dirty heads",
        help: "Never cleaned: carries some debris, and picks up more.",
        values: &[("head_wear", 0.15), ("head_dirt", 0.4), ("dirt_buildup", 0.55), ("head_mismatch", 0.3)],
    },
    VcrCondition {
        name: "Worn heads",
        help: "Thousands of hours on the drum.",
        values: &[("head_wear", 0.7), ("head_dirt", 0.05), ("dirt_buildup", 0.2), ("head_mismatch", 0.35), ("head_switch", 1.5), ("transport_flutter", 0.2)],
    },
    VcrCondition {
        name: "Worn transport",
        help: "Stretched belts and a slack back-tension band.",
        values: &[("head_wear", 0.2), ("head_switch", 2.0), ("back_tension", -0.5), ("transport_flutter", 0.6)],
    },
    VcrCondition {
        name: "Neglected",
        help: "Worn, filthy, and still in use.",
        values: &[("head_wear", 0.5), ("head_dirt", 0.55), ("dirt_buildup", 0.8), ("head_mismatch", 0.5), ("head_switch", 2.5), ("back_tension", -0.35), ("transport_flutter", 0.45)],
    },
];

/// How the picture reaches the TV: starting points for the RF controls and
/// the knobs that go with a connection (the Glitch panel's Connection
/// picker; Mac: VcrCondition.connections).
pub const CONNECTION_KEYS: [&str; 10] = ["rf", "rf_crawl", "rf_color", "rf_smear", "rf_soft", "rf_offset", "signal_strength", "ghost_level", "ghost_delay", "hum"];

pub const CONNECTIONS: [VcrCondition; 4] = [
    VcrCondition { name: "Direct", help: "Brightness and color arrive apart: nothing in the way.", values: &[] },
    VcrCondition {
        name: "RF, clean",
        help: "Channel 3 through the antenna socket, everything screwed down tight: fringes on edges, the color trailing a little, a little grain, a faint echo after edges.",
        values: &[("rf", 1.0), ("signal_strength", 0.9), ("ghost_level", 0.08), ("ghost_delay", 0.35), ("rf_crawl", 0.1), ("rf_color", 1.3), ("rf_smear", 0.25)],
    },
    VcrCondition {
        name: "RF, typical",
        help: "A console through a switch box: grain, ragged fringes, color trailing to the right, a close ghost, a little soft.",
        values: &[("rf", 1.0), ("signal_strength", 0.82), ("ghost_level", 0.14), ("ghost_delay", 0.4), ("hum", 0.04), ("rf_crawl", 0.25), ("rf_color", 1.75), ("rf_smear", 0.5), ("rf_soft", 0.2)],
    },
    VcrCondition {
        name: "RF, rough",
        help: "A loose switch box on an old set, not quite on the channel: snow, a strong ghost, hum, hard crawling edges, smeared and unsteady color.",
        values: &[("rf", 1.0), ("signal_strength", 0.72), ("ghost_level", 0.24), ("ghost_delay", 0.5), ("hum", 0.1), ("rf_crawl", 0.55), ("rf_color", 2.65), ("rf_smear", 0.75), ("rf_soft", 0.35), ("rf_offset", 0.3)],
    },
];

/// Damage knobs whose slider follows a curve (tape::amount): the tape and
/// deck choices store their realistic amounts, read through `as_before`.
const ON_CURVES: [&str; 6] = ["tape_wear", "tape_dropouts", "tape_scratches", "tape_edge_damage", "tape_creases", "transport_flutter"];

impl VcrCondition {
    /// The slider value this condition sets for `key`. Its damage knobs are
    /// stored as the amounts the tape had before the curves (Mac: asBefore).
    pub fn value(&self, key: &str) -> f64 {
        let raw = self.values.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        match raw {
            Some(v) if ON_CURVES.contains(&key) => super::tape::as_before(key, v),
            Some(v) => v,
            None => param(key).map(|p| p.default).unwrap_or(0.0),
        }
    }

    /// The condition among `list` whose values `s` matches exactly, if any.
    pub fn matching(list: &'static [VcrCondition], keys: &[&str], s: &GlitchSettings) -> Option<&'static VcrCondition> {
        list.iter().find(|c| keys.iter().all(|k| (s.get(k) - c.value(k)).abs() < 1e-6))
    }

    /// Apply this condition's values for `keys` to `s`.
    pub fn apply(&self, keys: &[&str], s: &mut GlitchSettings) {
        for k in keys {
            s.values.insert(k.to_string(), self.value(k));
        }
    }
}

/// Every knob's value at one moment (the flat form looks and keyframes store).
#[derive(Clone, Debug, PartialEq)]
pub struct GlitchSettings {
    pub values: BTreeMap<String, f64>,
}

impl Default for GlitchSettings {
    fn default() -> Self {
        Self { values: PARAMS.iter().map(|p| (p.id.to_string(), p.default)).collect() }
    }
}

impl GlitchSettings {
    /// Missing keys (older looks) fall back to the healthy defaults.
    pub fn from_values<'a>(values: impl IntoIterator<Item = (&'a String, f64)>) -> Self {
        let mut s = Self::default();
        for (k, v) in values {
            s.values.insert(k.clone(), v);
        }
        s
    }

    pub fn get(&self, id: &str) -> f64 {
        self.values.get(id).copied().or_else(|| param(id).map(|p| p.default)).unwrap_or(0.0)
    }

    pub fn flag(&self, id: &str) -> bool {
        self.get(id) >= 0.5
    }

    pub fn timing(&self) -> Vec<(String, f64)> {
        PARAMS.iter().filter(|p| is_timing(p.id)).map(|p| (p.id.to_string(), self.get(p.id))).collect()
    }

    /// Whether the VCR plays the picture (its panel is switched on).
    pub fn vcr(&self) -> bool {
        self.flag(VCR_ID)
    }

    /// What the stage runs with, or None when it doesn't run: the Glitch
    /// panel's knobs only while it is on (off, the TV is healthy and only the
    /// VCR acts, if it is playing).
    pub fn for_stage(reception_on: bool, values: &GlitchSettings) -> Option<GlitchSettings> {
        if reception_on {
            Some(values.clone())
        } else if values.vcr() {
            Some(values.reception_healthy())
        } else {
            None
        }
    }

    /// These settings with every Reception knob back to healthy — the
    /// stage's input when only the VCR panel is on.
    pub fn reception_healthy(&self) -> Self {
        let mut s = self.clone();
        for p in controls(Group::Reception) {
            s.values.insert(p.id.to_string(), p.default);
        }
        s
    }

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
    pub fn migrated(values: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
        let mut v = values.clone();
        if !v.contains_key(VCR_ID) {
            let mut used = false;
            if let Some(c) = v.remove("head_clog").filter(|c| *c > 0.0) {
                v.insert("head_dirt".into(), (c * 0.9).min(1.0));
                used = true;
            }
            if let Some(c) = v.remove("crinkle").filter(|c| *c > 0.0) {
                v.insert("tape_creases".into(), super::tape::as_before("tape_creases", c.min(1.0)));
                used = true;
            }
            if let Some(d) = v.remove("dropouts").filter(|d| *d > 0.0) {
                v.insert("tape_dropouts".into(), super::tape::as_before("tape_dropouts", d.min(1.0)));
                used = true;
            }
            for k in ["head_switch", "timebase_jitter", "tracking", "search_speed"] {
                let healthy = if k == "search_speed" { 1.0 } else { 0.0 };
                if v.get(k).is_some_and(|x| (x - healthy).abs() > 1e-9) {
                    used = true;
                }
            }
            v.insert(VCR_ID.into(), if used { 1.0 } else { 0.0 });
        }
        if let Some(e) = v.remove("tracking") {
            v.insert("tracking_offset".into(), if e > 1e-9 { (0.45 + 0.4 * e).min(1.0) } else { 0.0 });
        }
        if let Some(j) = v.remove("timebase_jitter") {
            v.insert("transport_flutter".into(), super::tape::as_before("transport_flutter", (j / 2.5).clamp(0.0, 1.0)));
        }
        v
    }

    /// A look's values as this version reads them, from a look saved as
    /// `look_version`: before version 3 (0.27.0 and earlier) Wear, Oxide
    /// flaws, Scratches and Edge damage followed straight lines above half
    /// (tape::curve); each becomes the slider position that damaged the tape
    /// the same in 0.28 (tape::knob_in_028: Oxide flaws' curve has moved
    /// since, and looks keep their place on the slider). Run before
    /// `migrated` (older looks' tape keys come out of that already on the
    /// curves).
    ///
    /// Before version 4 Back tension ran straight to its ends; above half it
    /// now goes four times as far (TransportParams::TENSION_TOP_END), so an
    /// older look's setting becomes the position that stretches the tape as
    /// much as it did. Mac: GlitchSettings.upgraded.
    pub fn upgraded(values: &BTreeMap<String, f64>, look_version: i64) -> BTreeMap<String, f64> {
        let mut v = values.clone();
        if look_version >= 4 {
            return v;
        }
        if let Some(k) = v.get("back_tension").copied() {
            let a = k.clamp(-1.0, 1.0);
            let sign = if a < 0.0 { -1.0 } else { 1.0 };
            v.insert("back_tension".into(), sign * super::tape::knob_for_amount_gain(a.abs(), super::transport::TransportParams::TENSION_TOP_END));
        }
        if look_version < 3 {
            for key in super::tape::CURVE_KEYS {
                if let Some(k) = v.get(key).copied() {
                    v.insert(key.into(), super::tape::knob_in_028(key, super::tape::amount_in_027(key, k.clamp(0.0, 1.0))));
                }
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Older looks keep their Back tension: above half, the position that
    /// stretches the tape as much as it did (the Mac's look version 4).
    #[test]
    fn older_looks_keep_their_back_tension() {
        use crate::glitch::transport::TransportParams;
        for k in [-1.0, -0.8, -0.5, -0.2, 0.0, 0.3, 0.5, 0.7709740990990992, 1.0] {
            let old: BTreeMap<String, f64> = [("back_tension".to_string(), k)].into();
            let new = GlitchSettings::upgraded(&old, 3);
            let s = GlitchSettings::from_values(new.iter().map(|(k, v)| (k, *v)));
            assert!((TransportParams::new(&s).tension - k).abs() < 1e-6, "{k}: {}", TransportParams::new(&s).tension);
            // A version 4 look is read as it is.
            assert_eq!(GlitchSettings::upgraded(&old, 4), old);
        }
    }

    /// The Connection picker: each condition is found again from its values,
    /// Direct is every knob at rest, and the RF ones run rougher.
    #[test]
    fn the_connections_run_from_direct_to_a_rough_socket() {
        let base = GlitchSettings::default();
        let mut direct = base.clone();
        direct.values.insert("rf".into(), 1.0);
        direct.values.insert("hum".into(), 0.9);
        CONNECTIONS[0].apply(&CONNECTION_KEYS, &mut direct);
        assert_eq!(direct, base);
        let (mut strength, mut ghost, mut crawl, mut smear) = (1.01, -0.01, -0.01, -0.01);
        for c in &CONNECTIONS {
            let mut s = base.clone();
            s.values.insert("rf_color".into(), 3.9);
            c.apply(&CONNECTION_KEYS, &mut s);
            assert_eq!(VcrCondition::matching(&CONNECTIONS, &CONNECTION_KEYS, &s).map(|m| m.name), Some(c.name));
            if !s.flag("rf") {
                continue;
            }
            assert!(s.get("signal_strength") < strength && s.get("ghost_level") > ghost && s.get("rf_crawl") > crawl && s.get("rf_smear") > smear, "{}", c.name);
            (strength, ghost, crawl, smear) = (s.get("signal_strength"), s.get("ghost_level"), s.get("rf_crawl"), s.get("rf_smear"));
        }
    }

    /// Dropout compensation decides whether a flaw costs sync, so it is a
    /// timing knob now.
    #[test]
    fn dropout_compensation_reruns_the_history() {
        assert!(is_timing("dropout_compensation"));
        assert!(!is_timing("brightness") && !is_timing("ghost_level") && !is_timing("closed_captions"));
    }
}
