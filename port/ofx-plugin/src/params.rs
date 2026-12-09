//! The plugin's control surface, built from NTSCRT's own stage descriptors:
//! the NTSC panel from the engine's ntsc-rs settings schema, the Glitch/VCR
//! knobs from `glitch::params`, the Digital video stage from the codec's
//! params, the CRT presets from `CRT_SHADERS`, plus crop and downscale.
//!
//! Every OFX parameter here reads and writes the same values the Windows app,
//! the CLI and look JSONs use, so a look file written by the app opens here
//! and vice versa.

use std::ffi::CString;
use std::collections::HashMap;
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
    /// The built-in CRT presets' own parameters (the app's shader panel),
    /// built once from the preset files. Empty when no shaders folder was
    /// found — the sixteen raw slots then serve every preset.
    pub shader_pool: Vec<PoolEntry>,
    /// Pool entry's OFX id -> its preset (1-based index into CRT_SHADERS).
    pub shader_preset_of: HashMap<String, usize>,
    /// The presets' group ids and their sections' (id, 1-based preset):
    /// shown and opened together with the preset's parameters.
    pub shader_groups: Vec<(String, usize)>,
    /// Pool controls that a gate rule tests ("Requires Curvature" makes
    /// Curvature one): moving one re-greys its preset's dependants.
    pub shader_gate_sources: std::collections::HashSet<String>,
}

impl Table {
    /// Which CRT shader is in use: the built-in preset's 1-based index (0
    /// for none) and whether it is a custom preset file (which wins).
    pub(crate) fn crt_choice(vals: &crate::render::Vals) -> (usize, bool) {
        use crate::render::ValsExt;
        let custom = !vals.s("crt_custom").trim().is_empty();
        ((if custom { 0 } else { vals.i("crt_preset").max(0) as usize }), custom)
    }

    /// Whether a named shader parameter does anything right now: its gate
    /// rule (the app's ParamGates), conditions read from the preset's other
    /// parameters' current values.
    pub(crate) fn shader_gate_open(&self, entry: &PoolEntry, vals: &crate::render::Vals) -> bool {
        let sid = CRT_SHADERS[entry.preset - 1].0;
        let value_of = |name: &str| -> f32 {
            self.shader_pool
                .iter()
                .find(|e| e.preset == entry.preset && e.name == name)
                .map_or(0.0, |e| e.value_of(vals))
        };
        // Hyllian marks preset-overridden parameters with a leading "*".
        if entry.star_gated && value_of("PRESET_OPTION") >= 0.5 {
            return false;
        }
        match shader_gate(sid, &entry.name).and_then(|g| g.condition) {
            None => true,
            Some(GateCondition::AtLeast(n, t)) => value_of(n) >= t,
            Some(GateCondition::Below(n, t)) => value_of(n) < t,
            Some(GateCondition::Never) => false,
        }
    }

    /// The preset (1-based) a parameter group id belongs to: a preset's own
    /// group or one of its sections.
    pub(crate) fn shader_group_of(&self, group_id: &str) -> Option<usize> {
        self.shader_groups.iter().find(|(id, _)| id == group_id).map(|(_, p)| *p)
    }

    /// Whether a built-in preset is the shader in use (a custom preset file
    /// takes its place): its groups and controls are the live ones.
    pub(crate) fn shader_preset_active(&self, preset: usize, vals: &crate::render::Vals) -> bool {
        let (chosen, custom) = Table::crt_choice(vals);
        !custom && chosen == preset
    }
}

/// How a named shader parameter's OFX value maps to the engine's f32.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PoolKind {
    Bool,
    Int,
    Double,
    /// An OFX choice; the engine's value is `lo + index * step`.
    Choice { lo: f32, step: f32, count: usize },
}

/// One named parameter of a built-in CRT preset. The pool is built from the
/// preset files themselves (the same the engine reads), so the CRT panel can
/// show each preset's real parameters — named, ranged, captioned — instead
/// of sixteen raw slots.
#[derive(Clone, Debug)]
pub(crate) struct PoolEntry {
    pub ofx_id: String,
    /// 1-based index into CRT_SHADERS.
    pub preset: usize,
    /// The engine's parameter name (what looks and keyframes store).
    pub name: String,
    pub kind: PoolKind,
    /// The value the control starts at: the app's tweak for this preset
    /// where it has one, else the preset's own initial value.
    pub default: f32,
    /// Hyllian marks the parameters its mask presets override with a
    /// leading "*" in the description: inert unless Mask Preset is CUSTOM.
    pub star_gated: bool,
}

impl PoolEntry {
    /// The engine's value for this control's current OFX value.
    pub(crate) fn value_of(&self, vals: &crate::render::Vals) -> f32 {
        use crate::render::ValsExt;
        match &self.kind {
            PoolKind::Bool => vals.b(&self.ofx_id) as i32 as f32,
            PoolKind::Int => vals.i(&self.ofx_id) as f32,
            PoolKind::Double => vals.f(&self.ofx_id) as f32,
            PoolKind::Choice { lo, step, count } => {
                let i = (vals.i(&self.ofx_id).max(0) as usize).min(count.saturating_sub(1));
                lo + i as f32 * step
            }
        }
    }

    /// The control's OFX value for an engine value (a look's).
    pub(crate) fn val_of(&self, v: f32) -> crate::render::Val {
        match &self.kind {
            PoolKind::Bool => crate::render::Val::Bool(v >= 0.5),
            PoolKind::Int => crate::render::Val::Int(v.round() as i32),
            PoolKind::Double => crate::render::Val::Double(v as f64),
            PoolKind::Choice { lo, step, count } => {
                let raw = if *step != 0.0 { (v - lo) / step } else { 0.0 };
                let i = (raw.round() as i32).clamp(0, *count as i32 - 1);
                crate::render::Val::Int(i)
            }
        }
    }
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
        "Each built-in preset's own parameters appear as groups under this one, \
         shown while that preset is chosen (the app's shader panel). 'Shader param \
         1-16' pass raw values by index and serve custom preset files. Built-in \
         parameter names, in slot order:\n",
    );
    if let Some(root) = resolve_shaders("") {
        for (id, name, rel) in CRT_SHADERS {
            match ntscrt_engine::preset_parameters(&root.join(rel)) {
                Ok(ps) => {
                    let names: Vec<&str> = ps.iter().take(16).map(|p| p.name.as_str()).collect();
                    text.push_str(&format!("\n{name}: {}", names.join(", ")));
                }
                Err(e) => text.push_str(&format!("\n{name}: {e}")),
            }
            let _ = id;
        }
    } else {
        text.push_str("\n(set 'Shader presets folder' and reopen the plugin to list them)");
    }
    text
}

// ---- The CRT presets' own parameters (the app's shader panel) ----
//
// The Mac's ShaderPanel presentation rules, ported from the Windows app's
// shader_panel.rs: what control each parameter becomes, its title (the
// description's `[...]` legend pulled out), and the ParamGates table (why a
// control does nothing, and what turns it on).

enum PresentKind {
    Header,
    Toggle,
    Picker,
    Stepper,
    Slider,
}

struct Present {
    kind: PresentKind,
    title: String,
    caption: Option<String>,
    /// Pickers: the choice values (evenly spaced from the minimum).
    choices: Vec<f32>,
    /// Pickers: the choice labels, when the legend names them.
    labels: Vec<String>,
}

/// "Curvature Shape [SPHERE, CYLINDER]" → ("Curvature Shape", "SPHERE, CYLINDER").
fn extract_legend(desc: &str) -> (String, Option<String>) {
    let (Some(open), Some(close)) = (desc.find('['), desc.find(']')) else { return (desc.to_string(), None) };
    if close < open {
        return (desc.to_string(), None);
    }
    let legend = &desc[open + 1..close];
    if legend.trim().is_empty() {
        return (desc.to_string(), None);
    }
    let title = format!("{}{}", &desc[..open], &desc[close + 1..]).replace("  ", " ").trim().to_string();
    (title, Some(legend.to_string()))
}

fn present(p: &ntscrt_engine::ShaderParam) -> Present {
    let empty = Present { kind: PresentKind::Slider, title: String::new(), caption: None, choices: Vec::new(), labels: Vec::new() };
    let (lo, hi, step) = (p.minimum as f64, p.maximum as f64, p.step as f64);
    let range = hi - lo;
    let desc = p.description.trim();
    if range <= 0.0 {
        return Present { kind: PresentKind::Header, title: desc.to_string(), ..empty };
    }
    let fallback = if desc.is_empty() { p.name.clone() } else { desc.to_string() };
    if step <= 0.0 {
        return Present { title: fallback, ..empty };
    }
    let (stripped, legend) = extract_legend(desc);
    let title = if stripped.is_empty() { p.name.clone() } else { stripped };
    let steps = range / step;
    let discrete = (steps - steps.round()).abs() < 1e-3;
    let count = steps.round() as i64 + 1;
    let int_step = step == step.round() && lo == lo.round() && hi == hi.round();
    if discrete && (2..=8).contains(&count) {
        let labels = legend
            .as_ref()
            .and_then(|l| {
                let t: Vec<String> = l.split(',').map(|s| s.trim().to_string()).collect();
                (t.len() as i64 == count && t.iter().all(|s| !s.is_empty())).then_some(t)
            })
            .unwrap_or_default();
        if count == 2 && lo == 0.0 && hi == 1.0 && int_step && labels.is_empty() {
            return Present { kind: PresentKind::Toggle, title, caption: legend, ..empty };
        }
        let choices: Vec<f32> = (0..count).map(|i| (lo + i as f64 * step) as f32).collect();
        let caption = if labels.is_empty() { legend } else { None };
        return Present { kind: PresentKind::Picker, title, caption, choices, labels };
    }
    if int_step && discrete && count <= 32 {
        return Present { kind: PresentKind::Stepper, title, caption: legend, ..empty };
    }
    Present { title, caption: legend, ..empty }
}

fn format_choice(v: f32) -> String {
    if v == v.round() {
        format!("{}", v as i64)
    } else {
        format!("{v:.3}").trim_end_matches('0').to_string()
    }
}

/// OFX parameter ids: letters, digits, underscores.
fn sanitize_param_id(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect()
}

enum GateCondition {
    AtLeast(&'static str, f32),
    Below(&'static str, f32),
    Never,
}

struct ShaderGate {
    condition: Option<GateCondition>,
    hint: &'static str,
}

const fn g(condition: GateCondition, hint: &'static str) -> ShaderGate {
    ShaderGate { condition: Some(condition), hint }
}
const fn info(hint: &'static str) -> ShaderGate {
    ShaderGate { condition: None, hint }
}

/// The app's ParamGates table (every rule verified on the Mac with
/// crt-sweep). A gate only explains when a control does something; its hint
/// is always shown, its rule greys the control.
fn shader_gate(preset: &str, name: &str) -> Option<ShaderGate> {
    use GateCondition::*;
    let curvature = |n: &str| matches!(n, "warpX" | "warpY" | "cornersize" | "cornersmooth" | "noise_amt");
    match preset {
        "glow_gauss" | "glow_lanczos" => {
            if curvature(name) {
                Some(g(AtLeast("CURVATURE", 0.5), "Requires Curvature"))
            } else if matches!(name, "maskDark" | "maskLight") {
                Some(g(AtLeast("shadowMask", 0.5), "Requires Mask Effect > 0"))
            } else {
                None
            }
        }
        "hyllian" => match name {
            "GLOW_WHITEPOINT" | "GLOW_ROLLOFF" | "GLOW_RADIUS" | "GLOW_STRENGTH" => {
                Some(g(AtLeast("GLOW_ENABLE", 0.5), "Requires Enable Glow"))
            }
            "h_shape" | "h_radius" | "h_cornersize" | "h_cornersmooth" => Some(g(AtLeast("h_curvature", 0.5), "Requires Curvature")),
            "DISPLAY_RES" => Some(g(AtLeast("PRESET_OPTION", 0.5), "Only used by non-CUSTOM mask presets")),
            "MASK_STRENGTH" => Some(g(Below("PRESET_OPTION", 0.5), "Overridden unless Mask Preset is CUSTOM")),
            "MONITOR_SUBPIXELS" => Some(info("Only affects RGB-triad mask layouts")),
            _ => None,
        },
        "royale" => match name {
            "geom_tilt_angle_x" | "geom_tilt_angle_y" | "geom_view_dist" | "geom_radius" | "aa_cubic_c" => {
                Some(g(AtLeast("geom_mode_runtime", 0.5), "Requires Geometry Mode ≠ flat"))
            }
            "mask_num_triads_desired" => Some(g(AtLeast("mask_specify_num_triads", 0.5), "Requires Specify Number of Triads")),
            "interlace_detect_toggle" | "interlace_bff" => Some(info("Needs a ≥480-line input")),
            "interlace_1080i" => Some(info("Needs a 1080-line input")),
            "aa_subpixel_r_offset_x_runtime" | "aa_subpixel_r_offset_y_runtime" | "aa_gauss_sigma" | "beam_horiz_sigma" => {
                Some(g(Never, "Static in this shader build"))
            }
            _ => None,
        },
        "easymode" if name == "MASK_DOT_HEIGHT" => Some(g(AtLeast("MASK_STAGGER", 1.0), "Requires Mask Stagger > 0")),
        "aperture" if name == "SCANLINE_OFFSET" => Some(info("Only shifts at even output÷input scale factors")),
        "sim" if name == "animate_artifacts" => Some(info("Visible with Animate on")),
        _ => None,
    }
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
            "A .slangp preset file of your own; overrides the Preset popup (its parameters \
             are then set with 'Raw shader params' below).");

        // ---- The presets' own parameters: a static pool built from the
        // preset files, one group per preset (sections as subgroups), so the
        // CRT panel shows each preset's real parameters — named, ranged,
        // captioned, gated — as the app's shader panel does. A host builds
        // its panel once, when the effect is described (the OFX 'secret'
        // flag is a definition-time property), so every preset's group is
        // in it: closed to start with, and the chosen preset's is the one
        // in use — hosts that do re-read the flag live hide the rest.
        let mut shader_pool: Vec<PoolEntry> = Vec::new();
        let mut shader_preset_of: HashMap<String, usize> = HashMap::new();
        let mut shader_groups: Vec<(String, usize)> = Vec::new();
        if let Some(root) = resolve_shaders("") {
            for (pi, (sid, sname, rel)) in CRT_SHADERS.iter().enumerate() {
                let preset = pi + 1;
                let Ok(params) = ntscrt_engine::preset_parameters(&root.join(rel)) else { continue };
                let app_defaults = ntscrt_engine::app_shader_defaults(sid);
                let group_id = format!("sh_{sid}");
                b.group(&group_id, sname, Some("crt"),
                    &format!("{sname}'s own parameters, as the app's shader panel shows them. \
                              In use while this preset is chosen (open the group); a control \
                              that does nothing right now is greyed with the reason."));
                shader_groups.push((group_id.clone(), preset));
                let mut section: Option<(String, String)> = None;
                let mut sections = 0usize;
                let mut comment = String::new();
                for p in params {
                    let pres = present(&p);
                    if matches!(pres.kind, PresentKind::Header) {
                        let title = p.description.trim();
                        if title.starts_with("//") {
                            if !comment.is_empty() {
                                comment.push(' ');
                            }
                            comment.push_str(title);
                        } else if title.is_empty() {
                            // An empty header closes the section (the app's rule).
                            section = None;
                        } else {
                            sections += 1;
                            // The group is created when its first parameter
                            // arrives, so an empty section never shows.
                            section = Some((format!("{group_id}_s{sections}"), title.trim_end_matches(':').to_string()));
                        }
                        continue;
                    }
                    let parent = match &section {
                        Some((id, title)) => {
                            if !b.defs.iter().any(|d| d.id.to_string_lossy() == *id) {
                                b.group(id, title, Some(&group_id), "");
                                shader_groups.push((id.clone(), preset));
                            }
                            id.clone()
                        }
                        None => group_id.clone(),
                    };
                    // The same parameter can serve several passes of a
                    // preset: one control for it — a second would fight the
                    // first (the later push wins at render, at its default).
                    if shader_pool.iter().any(|e| e.preset == preset && e.name == p.name) {
                        continue;
                    }
                    let ofx_base = format!("sh_{sid}_{}", sanitize_param_id(&p.name));
                    let mut ofx_id = ofx_base.clone();
                    let mut n = 2;
                    while shader_preset_of.contains_key(&ofx_id) {
                        ofx_id = format!("{ofx_base}_{n}");
                        n += 1;
                    }
                    let default = app_defaults
                        .iter()
                        .find(|(dn, _)| dn == &p.name)
                        .map_or(p.initial, |(_, v)| *v);
                    let star_gated = *sid == "hyllian" && p.description.trim().starts_with('*');
                    let mut hint_parts: Vec<String> = Vec::new();
                    if let Some(c) = &pres.caption {
                        if !c.is_empty() {
                            hint_parts.push(c.clone());
                        }
                    }
                    if !comment.is_empty() {
                        hint_parts.push(std::mem::take(&mut comment));
                    }
                    hint_parts.push(format!("Engine parameter: {}", p.name));
                    if let Some(gate) = shader_gate(sid, &p.name) {
                        hint_parts.push(gate.hint.to_string());
                    }
                    if star_gated {
                        hint_parts.push("Overridden unless Mask Preset is CUSTOM".to_string());
                    }
                    let hint = hint_parts.join("\n");
                    let kind = match pres.kind {
                        PresentKind::Toggle => {
                            b.bool_(&ofx_id, &pres.title, &parent, default >= 0.5, &hint);
                            PoolKind::Bool
                        }
                        PresentKind::Picker => {
                            let labels = if pres.labels.is_empty() {
                                pres.choices.iter().map(|c| format_choice(*c)).collect::<Vec<_>>()
                            } else {
                                pres.labels.clone()
                            };
                            let idx = pres.choices.iter().position(|c| (c - default).abs() < 1e-4).unwrap_or(0);
                            b.choice(&ofx_id, &pres.title, &parent, &labels, idx as i32, &hint);
                            PoolKind::Choice {
                                lo: *pres.choices.first().unwrap_or(&0.0),
                                step: pres.choices.get(1).map_or(1.0, |c| c - pres.choices[0]),
                                count: pres.choices.len(),
                            }
                        }
                        PresentKind::Stepper => {
                            b.int_(&ofx_id, &pres.title, &parent, default.round() as i32, p.minimum.round() as i32, p.maximum.round() as i32, &hint);
                            PoolKind::Int
                        }
                        _ => {
                            b.double_(&ofx_id, &pres.title, &parent, default as f64, p.minimum as f64, p.maximum as f64, &hint);
                            PoolKind::Double
                        }
                    };
                    shader_pool.push(PoolEntry { ofx_id: ofx_id.clone(), preset, name: p.name.clone(), kind, default, star_gated });
                    shader_preset_of.insert(ofx_id, preset);
                }
            }
        }
        // The controls whose value a gate rule tests.
        let mut shader_gate_sources: std::collections::HashSet<String> = std::collections::HashSet::new();
        for e in &shader_pool {
            if let Some(gate) = shader_gate(CRT_SHADERS[e.preset - 1].0, &e.name) {
                let tested = match &gate.condition {
                    Some(GateCondition::AtLeast(n, _)) | Some(GateCondition::Below(n, _)) => Some(*n),
                    _ => None,
                };
                if let Some(n) = tested {
                    if let Some(src) = shader_pool.iter().find(|s| s.preset == e.preset && s.name == n) {
                        shader_gate_sources.insert(src.ofx_id.clone());
                    }
                }
            }
        }

        // ---- Raw slots: a custom preset file's parameters by index. Its
        // parameters aren't known when this surface is built, so they keep
        // the numbered slots (0 leaves the preset's own value).
        b.group("crt_raw", "Raw shader params (custom preset files)", Some("crt"),
            "For a custom preset file: slot n passes a value to that preset's nth parameter \
             (0 leaves the preset's own), and the JSON sets them by name. A built-in preset \
             uses its own named group above instead, so these are off while one is chosen.");
        for i in 0..16usize {
            b.double_(&format!("crt_p{}", i + 1), &format!("Shader param {}", i + 1), "crt_raw",
                0.0, -1_000_000.0, 1_000_000.0, "0 leaves the preset's value; anything else is \
                passed to the chosen custom preset's parameter of this index.");
        }
        b.string_("crt_json", "Shader params JSON", "crt_raw", StringMode::Single,
            "Extra shader params as a JSON object {\"param name\": value}, applied after the \
             slots. Ignored when it isn't a JSON object.");

        let ntsc_defaults = ntsc_default_values();
        Table {
            glitch_ids: PARAMS.iter().map(|p| p.id).collect(),
            defs: b.defs,
            ntsc_leaves: b.leaves,
            ntsc_defaults,
            look_names: looks,
            switch_ids: b.switch_ids,
            ntsc_paths: b.ntsc_paths,
            shader_pool,
            shader_preset_of,
            shader_groups,
            shader_gate_sources,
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
