//! The plugin's control surface, built from NTSCRT's own stage descriptors:
//! the NTSC panel from the engine's ntsc-rs settings schema, the Glitch/VCR
//! knobs from `glitch::params`, the Digital video stage from the codec's
//! params, the CRT presets from `CRT_SHADERS`, plus crop and downscale.
//!
//! Every OFX parameter here reads and writes the same values the Windows app,
//! the CLI and look JSONs use, so a look file written by the app opens here
//! and vice versa.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ntscrt_engine::codec::{DigitalFormat, DigitalGroup, DigitalParam, DigitalParamKind};
use ntscrt_engine::glitch::{Group as GlitchGroup, Kind as GlitchKind, DECKS, PARAMS, TAPES, VCR_ID};
use ntscrt_engine::{
    ntsc_default_values, ntsc_settings, DownscaleMethod, NtscKind, NtscSetting, CRT_SHADERS,
};

/// Where the install guide tells you to put the bundle; the shader and look
/// folders are looked for here last, so the standard install finds them on
/// its own.
pub(crate) const BUNDLE_RESOURCES: &str =
    r"C:\Program Files\Common Files\OFX\Plugins\NTSCRT.ofx.bundle\Contents\Resources";

/// Crop ratios in popup order: Off, then square, then portrait, then
/// landscape (the engine's own order, 1:1 index 1).
pub(crate) const CROP_RATIO_OPTIONS: [&str; 10] = [
    "Off", "1:1", "3:4", "2:3", "9:16", "1:2", "4:3", "3:2", "16:9", "2:1",
];

/// A parameter kind, in OFX terms.
pub(crate) enum Kind {
    Bool { default: bool },
    Double { default: f64, min: f64, max: f64 },
    Int { default: i32, min: i32, max: i32 },
    Choice { options: Vec<CString>, default: i32 },
    /// mode: single-line, an existing file, or an existing directory
    String { default: CString, mode: StringMode },
    Group,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum StringMode {
    Single,
    FilePath,
    Directory,
}

pub(crate) struct Def {
    pub id: CString,
    pub label: CString,
    pub hint: CString,
    pub parent: Option<CString>,
    pub kind: Kind,
}

/// How a defined NTSC leaf reads back into the settings JSON.
pub(crate) enum NtscLeaf {
    Bool,
    Int,
    Double,
    /// OFX choice index -> the ntsc-rs value the app stores.
    Enum(Vec<u32>),
}

pub(crate) struct Table {
    pub defs: Vec<Def>,
    /// (OFX id, JSON key, kind) for every NTSC leaf, in panel order.
    pub ntsc_leaves: Vec<(String, String, NtscLeaf)>,
    /// The house NTSC defaults (hidden controls included), as the settings
    /// JSON the engine reads; render overlays the leaves' current values.
    pub ntsc_defaults: ntscrt_engine::serde_json::Map<String, ntscrt_engine::serde_json::Value>,
    /// Glitch knob ids, in `PARAMS` order (OFX id is `gl_` + this).
    pub glitch_ids: Vec<&'static str>,
    /// Built-in look names found next to the plugin (popup order).
    pub look_names: Vec<String>,
    /// The NTSC groups' Enabled switches (a control whose value gates the
    /// switches below it), all of them, nested included.
    pub switch_ids: Vec<String>,
    /// For every NTSC leaf and switch: the switches above it, outermost
    /// first. A control is usable only while its whole chain is on — this is
    /// what greys the panels a switch turns off.
    pub ntsc_paths: Vec<(String, Vec<String>)>,
}

struct Builder {
    defs: Vec<Def>,
    leaves: Vec<(String, String, NtscLeaf)>,
    /// The NTSC switches seen so far, outermost first.
    ntsc_stack: Vec<String>,
    ntsc_paths: Vec<(String, Vec<String>)>,
    switch_ids: Vec<String>,
}

impl Builder {
    fn group(&mut self, id: &str, label: &str, parent: Option<&str>, hint: &str) {
        self.defs.push(Def {
            id: CString::new(id).unwrap(),
            label: CString::new(label).unwrap(),
            hint: CString::new(hint).unwrap(),
            parent: parent.map(|p| CString::new(p).unwrap()),
            kind: Kind::Group,
        });
    }

    fn bool_(&mut self, id: &str, label: &str, parent: &str, default: bool, hint: &str) {
        self.defs.push(Def {
            id: CString::new(id).unwrap(),
            label: CString::new(label).unwrap(),
            hint: CString::new(hint).unwrap(),
            parent: Some(CString::new(parent).unwrap()),
            kind: Kind::Bool { default },
        });
    }

    fn double_(
        &mut self,
        id: &str,
        label: &str,
        parent: &str,
        default: f64,
        min: f64,
        max: f64,
        hint: &str,
    ) {
        self.defs.push(Def {
            id: CString::new(id).unwrap(),
            label: CString::new(label).unwrap(),
            hint: CString::new(hint).unwrap(),
            parent: Some(CString::new(parent).unwrap()),
            kind: Kind::Double { default, min, max },
        });
    }

    fn int_(&mut self, id: &str, label: &str, parent: &str, default: i32, min: i32, max: i32, hint: &str) {
        self.defs.push(Def {
            id: CString::new(id).unwrap(),
            label: CString::new(label).unwrap(),
            hint: CString::new(hint).unwrap(),
            parent: Some(CString::new(parent).unwrap()),
            kind: Kind::Int { default, min, max },
        });
    }

    fn choice(
        &mut self,
        id: &str,
        label: &str,
        parent: &str,
        options: &[String],
        default: i32,
        hint: &str,
    ) {
        self.defs.push(Def {
            id: CString::new(id).unwrap(),
            label: CString::new(label).unwrap(),
            hint: CString::new(hint).unwrap(),
            parent: Some(CString::new(parent).unwrap()),
            kind: Kind::Choice {
                options: options.iter().map(|o| CString::new(o.as_str()).unwrap()).collect(),
                default,
            },
        });
    }

    fn string_(&mut self, id: &str, label: &str, parent: &str, mode: StringMode, hint: &str) {
        self.defs.push(Def {
            id: CString::new(id).unwrap(),
            label: CString::new(label).unwrap(),
            hint: CString::new(hint).unwrap(),
            parent: Some(CString::new(parent).unwrap()),
            kind: Kind::String { default: CString::new("").unwrap(), mode },
        });
    }

    fn pct_hint(unit: &str, percent: bool) -> String {
        if percent {
            "Stored 0-1 (or -1-1), shown in the NTSCRT app as 0-100%.".to_string()
        } else if unit.is_empty() {
            String::new()
        } else {
            format!("Unit: {unit}.")
        }
    }
}

/// Where NTSCRT's `shaders` folder is, for the CRT stage: the parameter's
/// folder, then the engine's own search (NTSCRT_SHADERS env, then the
/// checkout layout), then the standard bundle install.
pub(crate) fn resolve_shaders(param_dir: &str) -> Option<PathBuf> {
    if !param_dir.trim().is_empty() {
        let p = Path::new(param_dir);
        if p.join("crt").is_dir() {
            return Some(p.to_path_buf());
        }
    }
    if let Some(p) = ntscrt_engine::find_shaders() {
        return Some(p);
    }
    let bundle = Path::new(BUNDLE_RESOURCES).join("shaders");
    if bundle.join("crt").is_dir() {
        return Some(bundle);
    }
    None
}

/// Where NTSCRT's `presets` folder (the looks) is, same search order.
pub(crate) fn resolve_presets(param_dir: &str) -> Option<PathBuf> {
    if !param_dir.trim().is_empty() {
        let p = Path::new(param_dir);
        if p.is_dir() {
            return Some(p.to_path_buf());
        }
    }
    if let Some(p) = ntscrt_engine::find_presets() {
        return Some(p);
    }
    let bundle = Path::new(BUNDLE_RESOURCES).join("presets");
    if bundle.is_dir() {
        return Some(bundle);
    }
    None
}

/// A CRT preset's parameter names, for the popup's hint text.
fn preset_hint() -> String {
    let mut text = String::from(
        "Shader param 1-16 pass raw values to the chosen preset's parameters by index \
         (0 leaves the preset's value). Names, in order:\n",
    );
    if let Some(root) = resolve_shaders("") {
        for (id, name, rel) in CRT_SHADERS {
            match ntscrt_engine::preset_parameters(&root.join(rel)) {
                Ok(params) if !params.is_empty() => {
                    let names: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
                    text.push_str(&format!("  {name}: {}\n", names.join(", ")));
                }
                _ => text.push_str(&format!("  {name}: (preset didn't load)\n")),
            }
            let _ = id;
        }
    } else {
        text.push_str("  (set 'Shader presets folder' and reopen the plugin to list them)");
    }
    text
}

/// The looks found in a presets folder, sorted, stems only.
fn looks_in(dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = dir else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| e.path().file_stem()?.to_str().map(str::to_string))
        .collect();
    names.sort();
    names
}

impl Table {
    pub(crate) fn build() -> Table {
        let mut b = Builder {
            defs: Vec::new(),
            leaves: Vec::new(),
            ntsc_stack: Vec::new(),
            ntsc_paths: Vec::new(),
            switch_ids: Vec::new(),
        };

        // ---- Look: a whole settings file, as the app exports it.
        let looks = looks_in(resolve_presets("").as_deref());
        b.group("look", "Look", None,
            "A whole NTSCRT look: every stage's settings, as saved by the NTSCRT app. \
             When one is set it replaces everything below.");
        let mut look_options = vec!["None".to_string()];
        look_options.extend(looks.iter().cloned());
        b.choice("look_builtin", "Built-in look", "look", &look_options, 0,
            "A look loads its values into the controls below — tweak freely from there — \
             and plays its animation over the clip. Setting it back to None keeps the values \
             and stops the animation.");
        b.string_("look_presets_dir", "Looks folder", "look", StringMode::Directory,
            "NTSCRT's presets folder (the .json look files). Empty searches the plugin's \
             bundle and the NTSCRT_SHADERS-style install paths.");
        b.string_("look_file", "Look file", "look", StringMode::FilePath,
            "A look .json file exported by NTSCRT; loads like a built-in look and wins \
             over the popup.");
        b.string_("look_state", "Loaded look", "look", StringMode::Single,
            "Which look's values the controls hold (set automatically; hidden).");
        b.string_("look_shader", "Look shader values", "look", StringMode::Single,
            "The loaded look's CRT shader values beyond the sixteen sliders (set \
             automatically; hidden; cleared when a preset is picked).");

        // ---- Crop, before every stage.
        b.group("crop", "Crop", None,
            "Cut the source to an aspect ratio before anything else runs.");
        let ratio_opts: Vec<String> = CROP_RATIO_OPTIONS.iter().map(|s| s.to_string()).collect();
        b.choice("crop_ratio", "Aspect ratio", "crop", &ratio_opts, 0, "");
        b.double_("crop_x", "Position x", "crop", 0.5, 0.0, 1.0, "Where the cut sits across (0 left, 1 right).");
        b.double_("crop_y", "Position y", "crop", 0.5, 0.0, 1.0, "Where the cut sits down (0 top, 1 bottom).");
        b.double_("crop_zoom", "Zoom", "crop", 1.0, 1.0, 8.0, "Zoomed-in crop; 1 keeps as much as the ratio allows.");

        // ---- Digital video stage.
        b.group("digital", "Digital video", None,
            "A simulated digital camera and codec ahead of NTSC: sensor, DCT compression, \
             data loss. Blocking, smearing and datamoshing come out of the codec.");
        b.bool_("dv_on", "Stage on", "digital", false,
            "Off: the stage does nothing, whatever its sliders say.");
        let mut fmt_options = vec!["Custom".to_string()];
        fmt_options.extend(DigitalFormat::all().iter().map(|f| f.name.to_string()));
        let fmt_hint = DigitalFormat::all().iter().map(|f| format!("{}: {}", f.name, f.blurb)).collect::<Vec<_>>().join("\n");
        b.choice("dv_format", "Format", "digital", &fmt_options, 0,
            &format!("A format sets the carrier width (the Downscale width) and its own \
                      control values; sliders still override any control you move from its \
                      default. Custom uses the sliders alone.\n{fmt_hint}"));
        b.group("dv_capture", "Capture", Some("digital"), "The simulated camera.");
        b.group("dv_compression", "Compression", Some("digital"), "The simulated codec.");
        b.group("dv_picture", "Picture", Some("digital"), "The camera's picture controls.");
        b.group("dv_errors", "Errors", Some("digital"), "What the channel loses.");
        for p in DigitalParam::all() {
            let id = format!("dv_{}", p.id);
            let parent = match p.group {
                DigitalGroup::Capture => "dv_capture",
                DigitalGroup::Compression => "dv_compression",
                DigitalGroup::Picture => "dv_picture",
                DigitalGroup::Errors => "dv_errors",
            };
            match p.kind {
                DigitalParamKind::Slider { min, max, percent, unit } => {
                    let mut hint = Builder::pct_hint(unit, percent);
                    hint.push_str(p.help);
                    b.double_(&id, p.label, parent, p.default_value, min, max, &hint);
                }
                DigitalParamKind::Choice(opts) => {
                    let opts: Vec<String> = opts.iter().map(|s| s.to_string()).collect();
                    b.choice(&id, p.label, parent, &opts, p.default_value as i32, p.help);
                }
            }
        }

        // ---- NTSC stage: the engine's own schema (the app's VHS panel).
        b.group("ntsc", "NTSC (VHS)", None,
            "The analog signal: composite artifacts, tape noise, head switching — \
             ntsc-rs, with NTSCRT's house defaults.");
        b.bool_("ntsc_on", "Stage on", "ntsc", true,
            "Off passes the picture through with no signal emulation at all.");
        push_ntsc(&mut b, &ntsc_settings(), "ntsc");

        // ---- Downscale: the carrier the later stages work at.
        b.group("downscale", "Downscale", None,
            "The resolution the picture is carried at: everything after it — NTSC, VCR, \
             Glitch, CRT — works on lines this wide. 320 is a 240-line TV picture.");
        b.int_("ds_width", "Width", "downscale", 0, 0, 7680,
            "Carrier width in pixels (0 = off, full resolution). The height follows the \
             picture's shape.");
        let method_opts: Vec<String> = DownscaleMethod::ALL.iter().map(|m| m.display_name().to_string()).collect();
        b.choice("ds_method", "Method", "downscale", &method_opts, 0,
            "Nearest: hard pixels. Nearest+: a narrow Gaussian between the pixels. \
             Bilinear / Bicubic / Lanczos: softer resampling. Area: the whole block averaged (Smooth).");

        // ---- Glitch stage: TV receiver + VCR.
        b.group("glitch", "Glitch (TV)", None,
            "A simulated TV receiver and VCR. The stage changes nothing until a knob is \
             turned; 'Stage on' is the TV's reception, 'VCR (play from tape)' runs the \
             picture through a cassette.");
        b.bool_("gl_on", "Stage on (reception)", "glitch", false,
            "The TV and the signal reaching it. Off, the TV is healthy and only the VCR acts, if it is playing.");
        b.group("gl_reception", "Reception", Some("glitch"), "The TV and the antenna signal.");
        b.group("gl_tape", "VCR tape", Some("glitch"), "The cassette's condition.");
        b.group("gl_deck", "VCR deck", Some("glitch"), "The deck: its heads and transport.");
        let mut tape_options = vec!["None".to_string()];
        tape_options.extend(TAPES.iter().map(|c| c.name.to_string()));
        b.choice("gl_tape_cond", "Tape", "gl_tape", &tape_options, 0,
            "Sets the tape's condition in one go; the sliders below override any control \
             you move from its default. Needs 'VCR (play from tape)' on to be seen.");
        let mut deck_options = vec!["None".to_string()];
        deck_options.extend(DECKS.iter().map(|c| c.name.to_string()));
        b.choice("gl_deck_cond", "Deck", "gl_deck", &deck_options, 0,
            "Sets the deck's condition in one go; the sliders below override any control \
             you move from its default. Needs 'VCR (play from tape)' on to be seen.");
        for p in PARAMS.iter() {
            let id = if p.id == VCR_ID { "gl_vcr".to_string() } else { format!("gl_{}", p.id) };
            let parent = match p.group {
                GlitchGroup::Reception => "gl_reception",
                GlitchGroup::Tape => "gl_tape",
                GlitchGroup::Deck => "gl_deck",
            };
            let label = if p.id == VCR_ID { "VCR (play from tape)" } else { p.label };
            match p.kind {
                GlitchKind::Slider { min, max, percent, unit } => {
                    let mut hint = Builder::pct_hint(unit, percent);
                    hint.push_str(p.help);
                    b.double_(&id, label, parent, p.default, min, max, &hint);
                }
                GlitchKind::Toggle => b.bool_(&id, label, parent, p.default >= 0.5, p.help),
                GlitchKind::Seed => b.int_(&id, label, parent, p.default as i32, 1, 1_000_000, p.help),
                GlitchKind::Choice(opts) => {
                    let opts: Vec<String> = opts.iter().map(|s| s.to_string()).collect();
                    b.choice(&id, label, parent, &opts, p.default as i32, p.help);
                }
            }
        }

        // ---- CRT stage: librashader running RetroArch's shaders.
        b.group("crt", "CRT display", None,
            "The picture drawn on a simulated CRT: RetroArch's shader presets, run \
             through librashader so output matches RetroArch frame for frame.");
        let mut crt_options = vec!["Off".to_string()];
        crt_options.extend(CRT_SHADERS.iter().map(|s| s.1.to_string()));
        b.choice("crt_preset", "Preset", "crt", &crt_options, 0, &preset_hint());
        b.string_("crt_shaders_dir", "Shaders folder", "crt", StringMode::Directory,
            "NTSCRT's shaders folder (with crt/, include/, blurs/ inside). Empty searches \
             the plugin's bundle, NTSCRT_SHADERS, then the standard install.");
        b.string_("crt_custom", "Custom preset file", "crt", StringMode::FilePath,
            "A .slangp preset file of your own; overrides the Preset popup.");
        for i in 0..16usize {
            b.double_(&format!("crt_p{}", i + 1), &format!("Shader param {}", i + 1), "crt",
                0.0, -1_000_000.0, 1_000_000.0, "0 leaves the preset's value; anything else is \
                passed to the chosen preset's parameter of this index.");
        }
        b.string_("crt_json", "Shader params JSON", "crt", StringMode::Single,
            "Extra shader params as a JSON object {\"param name\": value}, applied after \
             the sliders — the exact way to set a specific parameter.");

        let ntsc_defaults = ntsc_default_values();
        Table {
            glitch_ids: PARAMS.iter().map(|p| p.id).collect(),
            defs: b.defs,
            ntsc_leaves: b.leaves,
            ntsc_defaults,
            look_names: looks,
            switch_ids: b.switch_ids,
            ntsc_paths: b.ntsc_paths,
        }
    }
}

/// The plugin's control surface, built once.
pub(crate) fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(Table::build)
}

/// Walk the engine's NTSC schema into OFX definitions, Groups becoming an OFX
/// group with an Enabled checkbox (the JSON bool), Sections plain subgroups.
fn push_ntsc(b: &mut Builder, settings: &[NtscSetting], parent: &str) {
    let defaults = &table_placeholder();
    for s in settings {
        if ntscrt_engine::HIDDEN_FROM_PANEL.contains(&s.name.as_str()) {
            continue;
        }
        let id = format!("ntsc_{}", s.name);
        match &s.kind {
            NtscKind::Group { children } => {
                let group_id = format!("ntscg_{}", s.name);
                b.group(&group_id, &s.label, Some(parent), s.description.as_deref().unwrap_or(""));
                let on = defaults.get(&s.name).and_then(|v| v.as_bool()).unwrap_or(false);
                b.bool_(&id, "Enabled", &group_id, on, "");
                // The switch is a setting like its children, and is read back
                // into the JSON with them: without this, a group the house
                // defaults leave off (VHS, head switching, tracking noise)
                // could never be switched on, and its sliders did nothing.
                b.leaves.push((id.clone(), s.name.clone(), NtscLeaf::Bool));
                b.switch_ids.push(id.clone());
                b.ntsc_paths.push((id.clone(), b.ntsc_stack.clone()));
                b.ntsc_stack.push(id);
                push_ntsc(b, children, &group_id);
                b.ntsc_stack.pop();
            }
            NtscKind::Section { children } => {
                let group_id = format!("ntscg_{}", s.name);
                b.group(&group_id, &s.label, Some(parent), s.description.as_deref().unwrap_or(""));
                push_ntsc(b, children, &group_id);
            }
            NtscKind::Boolean => {
                let on = defaults.get(&s.name).and_then(|v| v.as_bool()).unwrap_or(false);
                b.bool_(&id, &s.label, parent, on, s.description.as_deref().unwrap_or(""));
                b.leaves.push((id.clone(), s.name.clone(), NtscLeaf::Bool));
                b.ntsc_paths.push((id, b.ntsc_stack.clone()));
            }
            NtscKind::Int { min, max } => {
                let d = defaults.get(&s.name).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                b.int_(&id, &s.label, parent, d, *min, *max, s.description.as_deref().unwrap_or(""));
                b.leaves.push((id.clone(), s.name.clone(), NtscLeaf::Int));
                b.ntsc_paths.push((id, b.ntsc_stack.clone()));
            }
            NtscKind::Percentage { .. } => {
                let d = defaults.get(&s.name).and_then(|v| v.as_f64()).unwrap_or(0.0);
                b.double_(&id, &s.label, parent, d, 0.0, 1.0, s.description.as_deref().unwrap_or(""));
                b.leaves.push((id.clone(), s.name.clone(), NtscLeaf::Double));
                b.ntsc_paths.push((id, b.ntsc_stack.clone()));
            }
            NtscKind::Float { min, max, .. } => {
                let d = defaults.get(&s.name).and_then(|v| v.as_f64()).unwrap_or(0.0);
                b.double_(&id, &s.label, parent, d, *min as f64, *max as f64, s.description.as_deref().unwrap_or(""));
                b.leaves.push((id.clone(), s.name.clone(), NtscLeaf::Double));
                b.ntsc_paths.push((id, b.ntsc_stack.clone()));
            }
            NtscKind::Enumeration { options } => {
                let indices: Vec<u32> = options.iter().map(|o| o.1).collect();
                let labels: Vec<String> = options.iter().map(|o| o.0.clone()).collect();
                let value = defaults.get(&s.name).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let default = indices.iter().position(|i| *i == value).unwrap_or(0) as i32;
                b.choice(&id, &s.label, parent, &labels, default, s.description.as_deref().unwrap_or(""));
                b.leaves.push((id.clone(), s.name.clone(), NtscLeaf::Enum(indices)));
                b.ntsc_paths.push((id, b.ntsc_stack.clone()));
            }
        }
    }
}

/// `push_ntsc` runs before the Table exists (it *is* the table); the defaults
/// it reads come straight from the engine, memoized here.
fn table_placeholder() -> &'static ntscrt_engine::serde_json::Map<String, ntscrt_engine::serde_json::Value> {
    static DEFAULTS: OnceLock<ntscrt_engine::serde_json::Map<String, ntscrt_engine::serde_json::Value>> =
        OnceLock::new();
    DEFAULTS.get_or_init(ntsc_default_values)
}
