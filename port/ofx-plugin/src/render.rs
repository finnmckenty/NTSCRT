//! From OFX parameter values to an engine render: settings built the same way
//! the Windows app builds them (formats and conditions laid over defaults,
//! moved sliders winning), plus the pixel shuffling between the host's image
//! buffers and the engine's RGBA8.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::Mutex;

use ntscrt_engine::codec::{DigitalFormat, DigitalParam, DigitalSettings};
use ntscrt_engine::crop::{Crop, Ratio};
use ntscrt_engine::glitch::{GlitchFrame, GlitchSettings, DECKS, DECK_KEYS, TAPES, TAPE_KEYS};
use ntscrt_engine::serde_json::{Map, Value};
use ntscrt_engine::timeline::{Evaluator, ShaderMeta};
use ntscrt_engine::{
    ntsc_values_json, preset_parameters, DownscaleMethod, DownscaleSpec, Look, NtscSettings,
    ShaderSpec, Settings, CRT_SHADERS,
};

use crate::params::NtscLeaf;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Val {
    Bool(bool),
    Double(f64),
    Int(i32),
    Str(String),
}

pub(crate) type Vals = HashMap<String, Val>;

/// Reader helpers over the collected parameter values. A trait, because
/// `Vals` is a type alias and can't take an inherent impl.
pub(crate) trait ValsExt {
    fn b(&self, id: &str) -> bool;
    fn f(&self, id: &str) -> f64;
    fn i(&self, id: &str) -> i32;
    fn s(&self, id: &str) -> String;
}

impl ValsExt for Vals {
    fn b(&self, id: &str) -> bool {
        matches!(self.get(id), Some(Val::Bool(true)))
    }
    fn f(&self, id: &str) -> f64 {
        match self.get(id) {
            Some(Val::Double(v)) => *v,
            Some(Val::Int(v)) => *v as f64,
            _ => 0.0,
        }
    }
    fn i(&self, id: &str) -> i32 {
        match self.get(id) {
            Some(Val::Int(v)) => *v,
            Some(Val::Bool(v)) => *v as i32,
            Some(Val::Double(v)) => *v as i32,
            _ => 0,
        }
    }
    fn s(&self, id: &str) -> String {
        match self.get(id) {
            Some(Val::Str(v)) => v.clone(),
            _ => String::new(),
        }
    }
}

/// The parameters the plugin keeps its own bookkeeping in: not user
/// controls, so not shown, not greyed, not logged.
pub(crate) fn is_internal(id: &str) -> bool {
    matches!(id, "look_state" | "look_shader")
}

/// The controls not at their default, as `id=value`: what a render was
/// actually asked for, for the debug log.
pub(crate) fn off_defaults(vals: &Vals) -> String {
    use crate::params::Kind;
    let mut out: Vec<String> = Vec::new();
    for def in &crate::params::table().defs {
        let id = def.id.to_string_lossy().into_owned();
        if is_internal(&id) {
            continue;
        }
        let moved = match &def.kind {
            Kind::Group => continue,
            Kind::Bool { default } => vals.b(&id) != *default,
            Kind::Double { default, .. } => (vals.f(&id) - default).abs() > 1e-9,
            Kind::Int { default, .. } | Kind::Choice { default, .. } => vals.i(&id) != *default,
            Kind::String { default, .. } => vals.s(&id) != default.to_string_lossy().as_ref(),
        };
        if !moved {
            continue;
        }
        let shown = match &def.kind {
            Kind::Bool { .. } => if vals.b(&id) { "on" } else { "off" }.to_string(),
            Kind::Int { .. } => vals.i(&id).to_string(),
            Kind::Double { .. } => format!("{:.4}", vals.f(&id)),
            Kind::Choice { options, .. } => options
                .get(vals.i(&id).max(0) as usize)
                .and_then(|o| o.to_str().ok())
                .map(str::to_string)
                .unwrap_or_else(|| vals.i(&id).to_string()),
            Kind::String { .. } => vals.s(&id),
            Kind::Group => unreachable!(),
        };
        out.push(format!("{id}={shown}"));
    }
    // A loaded look moves every control at once; keep the line readable.
    if out.len() > 12 {
        let rest = out.len() - 12;
        out.truncate(12);
        out.push(format!("…+{rest} more"));
    }
    out.join(", ")
}

/// The chosen look's file: 'Look file' when set, else the saved look's NAME
/// found in the looks folder, else the built-in popup's position. The name
/// beats the position: positions shift whenever a look is added upstream,
/// names don't — a reopened project must keep playing the look it saved.
pub(crate) fn look_path(vals: &Vals, ctx: &FrameContext) -> Result<Option<PathBuf>, String> {
    let t = crate::params::table();
    let custom = vals.s("look_file");
    if !custom.trim().is_empty() {
        return Ok(Some(PathBuf::from(custom)));
    }
    let state = vals.s("look_state");
    if !state.trim().is_empty() {
        return match t.look_names.iter().position(|n| n == &state) {
            Some(i) => {
                let Some(dir) = &ctx.presets_root else {
                    return Err("A look is chosen but no looks folder found — set 'Looks folder'".into());
                };
                Ok(Some(dir.join(format!("{}.json", t.look_names[i]))))
            }
            // The saved look no longer exists (removed upstream): the
            // controls keep their values and the animation detaches — the
            // least surprising recovery, and nothing is silently swapped.
            None => Ok(None),
        };
    }
    let builtin = vals.i("look_builtin").max(0) as usize;
    if builtin == 0 {
        return Ok(None);
    }
    let Some(name) = t.look_names.get(builtin - 1) else {
        return Err("Built-in look index out of range".into());
    };
    let Some(dir) = &ctx.presets_root else {
        return Err("Built-in look chosen but no looks folder found — set 'Looks folder'".into());
    };
    Ok(Some(dir.join(format!("{name}.json"))))
}

/// The chosen look, parsed. None with nothing chosen; Err when the choice
/// can't be read (a missing folder or file).
pub(crate) fn chosen_look(vals: &Vals, ctx: &FrameContext) -> Result<Option<Look>, String> {
    match look_path(vals, ctx)? {
        Some(path) => {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            Look::parse(&text).map(Some).map_err(|e| format!("look: {e}"))
        }
        None => Ok(None),
    }
}

/// What loading a look writes: the controls, and the shader values that
/// don't fit them.
pub(crate) struct LookWrites {
    pub params: Vec<(String, Val)>,
    /// The look's shader values beyond the sixteen slots, as the JSON the
    /// plugin keeps with it ("" when there are none).
    pub shader_rest: String,
}

/// The look's values as parameter writes: its settings land in the controls
/// and stay editable. Keys absent from the look go back to their defaults
/// (the app's `apply_look` starts every stage from its starting values and
/// lays the look over them); so do the condition and format popups, whose
/// values would otherwise sit under the look's. The crop is left alone when
/// a look has none (the Mac's rule).
pub(crate) fn look_param_writes(look: &Look, ctx: &FrameContext) -> LookWrites {
    use ntscrt_engine::codec::DigitalParam;
    use ntscrt_engine::glitch::Kind as GlitchKind;
    let t = crate::params::table();
    let mut out: Vec<(String, Val)> = Vec::new();

    out.push(("ntsc_on".into(), Val::Bool(look.ntsc_enabled.unwrap_or(true))));
    let ntsc = look.ntsc_settings.clone().unwrap_or_default();
    for (id, key, leaf) in &t.ntsc_leaves {
        let Some(v) = ntsc.get(key) else { continue };
        let write = match leaf {
            crate::params::NtscLeaf::Bool => v.as_bool().map(Val::Bool),
            crate::params::NtscLeaf::Int => v.as_i64().map(|x| Val::Int(x as i32)),
            crate::params::NtscLeaf::Double => v.as_f64().map(Val::Double),
            crate::params::NtscLeaf::Enum(indices) => v.as_u64().and_then(|u| {
                indices.iter().position(|i| *i as u64 == u).map(|i| Val::Int(i as i32))
            }),
        };
        if let Some(w) = write {
            out.push((id.clone(), w));
        }
    }

    // Off in the look: no carrier, whatever width the file names.
    let ds_width = if look.downscale_enabled.unwrap_or(true) { look.downscale_width.unwrap_or(0) } else { 0 };
    out.push(("ds_width".into(), Val::Int(ds_width.min(i32::MAX as u32) as i32)));
    out.push((
        "ds_method".into(),
        Val::Int(
            look.downscale_method
                .filter(|_| ds_width > 0)
                .and_then(|m| DownscaleMethod::ALL.iter().position(|x| *x == m))
                .map_or(0, |i| i as i32),
        ),
    ));

    out.push(("gl_on".into(), Val::Bool(look.glitch_enabled)));
    out.push(("gl_tape_cond".into(), Val::Int(0)));
    out.push(("gl_deck_cond".into(), Val::Int(0)));
    for id in &t.glitch_ids {
        let ofx_id = if *id == "vcr" { "gl_vcr".to_string() } else { format!("gl_{id}") };
        let Some(p) = ntscrt_engine::glitch::params::param(id) else { continue };
        let v = look.glitch_values.values.get(*id).copied().unwrap_or(p.default);
        let write = match p.kind {
            GlitchKind::Toggle => Val::Bool(v >= 0.5),
            GlitchKind::Seed => Val::Int(v as i32),
            GlitchKind::Choice(_) => Val::Int(v as i32),
            GlitchKind::Slider { .. } => Val::Double(v),
        };
        out.push((ofx_id, write));
    }

    // The look stores the Digital stage's values, not a format name: the
    // sliders alone carry it.
    out.push(("dv_on".into(), Val::Bool(look.digital.as_ref().is_some_and(|d| d.0))));
    out.push(("dv_format".into(), Val::Int(0)));
    let none = std::collections::BTreeMap::new();
    let values = look.digital.as_ref().map_or(&none, |d| &d.1);
    for p in DigitalParam::all() {
        let v = values.get(p.id).copied().unwrap_or(p.default_value);
        let write = match p.kind {
            ntscrt_engine::codec::DigitalParamKind::Choice(_) => Val::Int(v as i32),
            ntscrt_engine::codec::DigitalParamKind::Slider { .. } => Val::Double(v),
        };
        out.push((format!("dv_{}", p.id), write));
    }

    let mut preset_idx: i32 = 0;
    let mut shader_rest = String::new();
    if look.shader_enabled.unwrap_or(true) {
        if let Some(id) = &look.shader_preset {
            preset_idx = CRT_SHADERS.iter().position(|(sid, _, _)| sid == id).map_or(0, |i| i as i32 + 1);
        }
    }
    out.push(("crt_preset".into(), Val::Int(preset_idx)));
    out.push(("crt_custom".into(), Val::Str(String::new())));
    // The raw slots go back to 0 either way: a built-in preset's values live
    // in its named controls, a custom preset's in the slots.
    for i in 0..16usize {
        out.push((format!("crt_p{}", i + 1), Val::Double(0.0)));
    }
    if let Some(id) = look.shader_preset.as_ref().filter(|_| preset_idx > 0) {
        let mut rest: Vec<(String, f32)> = Vec::new();
        let pool: Vec<&crate::params::PoolEntry> =
            t.shader_pool.iter().filter(|e| e.preset == preset_idx as usize).collect();
        if pool.is_empty() {
            // No pool (shaders weren't found when the surface was built):
            // the look's values pass through the slots by index, the rest
            // travel as JSON.
            let order: Vec<String> = ctx
                .shaders_root
                .as_ref()
                .and_then(|root| CRT_SHADERS.iter().find(|(sid, _, _)| sid == id).map(|(_, _, rel)| root.join(rel)))
                .and_then(|path| preset_parameters(&path).ok())
                .map(|ps| ps.into_iter().map(|p| p.name).collect())
                .unwrap_or_default();
            for (name, v) in &look.shader_params {
                match order.iter().position(|n| n == name) {
                    Some(i) if i < 16 => out.push((format!("crt_p{}", i + 1), Val::Double(*v as f64))),
                    _ => rest.push((name.clone(), *v)),
                }
            }
        } else {
            // The named controls carry the look's values; a name the look
            // doesn't set keeps the control's default (the app's starting
            // values), and a name this preset has no control for travels in
            // the JSON.
            for e in &pool {
                let v = look
                    .shader_params
                    .iter()
                    .find(|(n, _)| n.as_str() == e.name.as_str())
                    .map_or(e.default, |(_, v)| *v);
                out.push((e.ofx_id.clone(), e.val_of(v)));
            }
            for (name, v) in &look.shader_params {
                if !pool.iter().any(|e| e.name == *name) {
                    rest.push((name.clone(), *v));
                }
            }
        }
        if !rest.is_empty() {
            rest.sort_by(|a, b| a.0.cmp(&b.0));
            let map: Map<String, Value> = rest.into_iter().map(|(n, v)| (n, Value::from(v as f64))).collect();
            // Tied to the preset it was made with: it applies only while
            // that one is chosen (`named_shader_values`).
            let mut wrap = Map::new();
            wrap.insert("look_preset".into(), Value::from(id.clone()));
            wrap.insert("look_params".into(), Value::Object(map));
            shader_rest = Value::Object(wrap).to_string();
        }
    }

    if let Some(c) = &look.crop {
        let label = c.ratio.label();
        if let Some(i) = crate::params::CROP_RATIO_OPTIONS.iter().position(|o| *o == label) {
            out.push(("crop_ratio".into(), Val::Int(i as i32)));
            out.push(("crop_x".into(), Val::Double(c.x)));
            out.push(("crop_y".into(), Val::Double(c.y)));
            out.push(("crop_zoom".into(), Val::Double(c.scale)));
        }
    }
    LookWrites { params: out, shader_rest }
}

/// Named shader values from a JSON parameter. The user's ('Shader params
/// JSON') is taken as it is; the loaded look's (what `look_shader` holds)
/// only while the preset it was made with is `current` — switching presets
/// must not carry them over to parameters that happen to share a name.
/// Text that isn't a JSON object is ignored: a stray paste must not fail
/// every render.
pub(crate) fn named_shader_values(text: &str, current: Option<&str>) -> Map<String, Value> {
    let Ok(obj) = ntscrt_engine::serde_json::from_str::<Map<String, Value>>(text) else {
        return Map::new();
    };
    let Some(wrapped) = obj.get("look_params").and_then(Value::as_object) else {
        return obj;
    };
    let same_preset = obj.get("look_preset").and_then(Value::as_str).zip(current).is_some_and(|(w, c)| w == c);
    if same_preset {
        wrapped.clone()
    } else {
        Map::new()
    }
}

/// Where the picture sits in the output frame: the output's own size when
/// the picture has its shape, else the largest of the picture's shape that
/// fits — it is then centred with black beside it (`write_pixels`), never
/// stretched. A crop cuts the picture to another shape, and the app shows it
/// as that shape.
pub(crate) fn frame_for(picture: (u32, u32), out: (u32, u32)) -> (u32, u32) {
    let (pw, ph) = (picture.0.max(1) as f64, picture.1.max(1) as f64);
    let (ow, oh) = (out.0.max(1) as f64, out.1.max(1) as f64);
    // Downscale heights round to whole lines, so "the same shape" is within
    // a percent — then the output's own size, and nothing is resampled.
    if ((pw / ph) / (ow / oh) - 1.0).abs() < 0.01 {
        return out;
    }
    let k = (ow / pw).min(oh / ph);
    let fit = |p: f64, o: u32| ((p * k).round() as u32).clamp(1, o.max(1));
    (fit(pw, out.0), fit(ph, out.1))
}

/// The crop to cut the source with, before any stage.
pub(crate) fn crop_for(vals: &Vals) -> Option<Crop> {
    let idx = vals.i("crop_ratio");
    let (w, h) = match idx {
        1 => (1, 1),
        2 => (3, 4),
        3 => (2, 3),
        4 => (9, 16),
        5 => (1, 2),
        6 => (4, 3),
        7 => (3, 2),
        8 => (16, 9),
        9 => (2, 1),
        _ => return None,
    };
    Some(Crop {
        ratio: Ratio::new(w, h),
        x: vals.f("crop_x"),
        y: vals.f("crop_y"),
        scale: vals.f("crop_zoom"),
    })
}

/// Everything the render needs besides the pixels.
pub(crate) struct FrameContext {
    pub fps: f64,
    /// The host's render scale (proxy); the Downscale width follows it so the
    /// look stays the same at preview sizes.
    pub scale: f64,
    pub shaders_root: Option<PathBuf>,
    pub presets_root: Option<PathBuf>,
}

/// Build the engine settings from the parameters at one moment. The
/// parameters hold whatever a loaded look put there (the host syncs them),
/// so a look needs no branch of its own here; its animation is laid over
/// the result afterwards (`apply_animation`). `time` seeds the noise and
/// clocks the stages — the clocks are corrected for the clip afterwards
/// (`apply_timing`).
pub(crate) fn build_settings(
    vals: &Vals,
    source: (u32, u32),
    time: f64,
    ctx: &FrameContext,
) -> Result<Settings, String> {
    let t = crate::params::table();
    let frame = time.floor().max(0.0) as usize;

    // Downscale: the carrier the later stages work at.
    let ds_width = vals.i("ds_width");
    let method = DownscaleMethod::ALL
        .get(vals.i("ds_method").clamp(0, 5) as usize)
        .copied()
        .unwrap_or(DownscaleMethod::Nearest);
    let mut downscale = if ds_width > 0 {
        let width = (((ds_width as f64) * ctx.scale).round() as u32).max(16);
        Some(DownscaleSpec::for_width(width, source, method))
    } else {
        None
    };

    // Digital video: a format laid over the defaults, moved sliders on top.
    // A format's carrier width was written into 'Downscale width' when it
    // was picked (the app's picker does the same), so the width stays where
    // the user can change it afterwards.
    let mut digital = None;
    let mut one_field = false;
    if vals.b("dv_on") {
        let fmt_idx = vals.i("dv_format").max(0) as usize;
        let mut map: Map<String, Value> = Map::new();
        if fmt_idx > 0 {
            if let Some(f) = DigitalFormat::all().get(fmt_idx - 1) {
                for (k, v) in f.values_map() {
                    map.insert(k, Value::from(v));
                }
            }
        }
        for p in DigitalParam::all() {
            let v = vals.f(&format!("dv_{}", p.id));
            if v != p.default_value {
                map.insert(p.id.to_string(), Value::from(v));
            }
        }
        one_field = map
            .get("fields")
            .and_then(|v| v.as_f64())
            .map(|f| f as i64 == 1)
            .unwrap_or(false);
        let ds_dims = downscale.as_ref().map(|s| (s.width, s.height));
        digital = Some(ntscrt_engine::DigitalFrame {
            settings: DigitalSettings::new(map.iter().filter_map(|(k, v)| v.as_f64().map(|f| (k.as_str(), f)))),
            frame: frame as i64,
            source_fps: ctx.fps,
            capture: ntscrt_engine::DigitalFrame::capture_size(source, ds_dims),
            history: None,
        });
    }
    // One field (the Digital video stage's "fields" control) halves the lines.
    if one_field {
        downscale = downscale.map(|s| s.one_field());
    }

    // NTSC: the house defaults, then every panel control's current value.
    let ntsc = if vals.b("ntsc_on") {
        let mut map = t.ntsc_defaults.clone();
        for (id, key, leaf) in &t.ntsc_leaves {
            let value = match leaf {
                NtscLeaf::Bool => Value::from(vals.b(id)),
                NtscLeaf::Int => Value::from(vals.i(id) as i64),
                NtscLeaf::Double => Value::from(vals.f(id)),
                NtscLeaf::Enum(indices) => {
                    let idx = vals.i(id).clamp(0, indices.len() as i32 - 1).max(0) as usize;
                    Value::from(indices[idx] as u64)
                }
            };
            map.insert(key.clone(), value);
        }
        Some(NtscSettings::Json(ntsc_values_json(&map)))
    } else {
        None
    };

    // Glitch: conditions first, then any slider moved from its default.
    let mut glitch = None;
    if vals.b("gl_on") || vals.b("gl_vcr") {
        let s = glitch_settings(vals, t);
        if let Some(stage) = GlitchSettings::for_stage(vals.b("gl_on"), &s) {
            glitch = Some(GlitchFrame {
                settings: stage,
                time: frame as f64 / ctx.fps.max(1.0),
                history: None,
            });
        }
    }

    // CRT: a preset (or custom .slangp), with the sliders' and JSON's params.
    let mut shader = None;
    let custom = vals.s("crt_custom");
    let custom_used = !custom.trim().is_empty();
    let preset_idx = vals.i("crt_preset").max(0) as usize;
    let preset: Option<PathBuf> = if custom_used {
        Some(PathBuf::from(&custom))
    } else if preset_idx > 0 {
        let Some(root) = &ctx.shaders_root else {
            return Err("CRT preset chosen but no shaders folder found — set 'Shaders folder'".into());
        };
        Some(root.join(CRT_SHADERS[preset_idx - 1].2))
    } else {
        None
    };
    if let Some(preset) = preset {
        let meta = preset_parameters(&preset)
            .map_err(|e| format!("preset {}: {e}", preset.display()))?;
        let mut params: Vec<(String, f32)> = Vec::new();
        // A built-in preset starts from the app's values for it (the Mac's
        // tweaks over the preset's own), as the app's shader panel does.
        if preset_idx > 0 && !custom_used {
            params.extend(ntscrt_engine::app_shader_defaults(CRT_SHADERS[preset_idx - 1].0));
        }
        // The raw slots serve custom preset files, whose parameters aren't
        // known here; a built-in preset's own named parameters carry the
        // values instead (the pool, below).
        if custom_used {
            for i in 0..16usize {
                let v = vals.f(&format!("crt_p{}", i + 1));
                if v != 0.0 {
                    if let Some(sp) = meta.get(i) {
                        params.retain(|(n, _)| *n != sp.name);
                        params.push((sp.name.clone(), v as f32));
                    }
                }
            }
        }
        // Named values: the user's JSON, then the loaded look's (the ones
        // its sixteen slots can't hold), while its preset is the one chosen.
        let current_preset = if custom_used { None } else { CRT_SHADERS.get(preset_idx.wrapping_sub(1)).map(|s| s.0) };
        for (text, current) in [(vals.s("crt_json"), None), (vals.s("look_shader"), current_preset)] {
            if text.trim().is_empty() {
                continue;
            }
            for (k, v) in named_shader_values(&text, current) {
                if let Some(f) = v.as_f64() {
                    params.retain(|(n, _)| *n != k);
                    params.push((k, f as f32));
                }
            }
        }
        // The chosen preset's own named parameters, on top of everything:
        // they are the panel the user actually moves. (A look's values were
        // written into these same controls when it loaded.)
        if !custom_used {
            for e in &crate::params::table().shader_pool {
                if e.preset != preset_idx {
                    continue;
                }
                let v = e.value_of(vals);
                params.retain(|(n, _)| *n != e.name);
                params.push((e.name.clone(), v));
            }
        }
        shader = Some(ShaderSpec { preset, params });
    }

    Ok(Settings { ntsc, downscale, shader, frame, glitch, digital })
}

/// The Glitch panel's values as the stage sees them: the condition popups'
/// knobs, then every control moved from its default. Built even when the
/// reception is off — a playing VCR (`gl_vcr`) runs the stage by itself, and
/// a keyframe can switch it on mid-clip.
pub(crate) fn glitch_settings(vals: &Vals, t: &crate::params::Table) -> GlitchSettings {
    use ntscrt_engine::glitch::Kind as GlitchKind;
    let mut s = GlitchSettings::default();
    let tape = vals.i("gl_tape_cond").max(0) as usize;
    if tape > 0 {
        if let Some(c) = TAPES.get(tape - 1) {
            c.apply(&TAPE_KEYS, &mut s);
        }
    }
    let deck = vals.i("gl_deck_cond").max(0) as usize;
    if deck > 0 {
        if let Some(c) = DECKS.get(deck - 1) {
            c.apply(&DECK_KEYS, &mut s);
        }
    }
    for id in &t.glitch_ids {
        let ofx_id = if *id == "vcr" { "gl_vcr".to_string() } else { format!("gl_{id}") };
        let Some(p) = ntscrt_engine::glitch::params::param(id) else { continue };
        let v = match p.kind {
            GlitchKind::Toggle => vals.b(&ofx_id) as i32 as f64,
            GlitchKind::Seed => vals.i(&ofx_id) as f64,
            GlitchKind::Choice(_) => vals.i(&ofx_id) as f64,
            GlitchKind::Slider { .. } => vals.f(&ofx_id),
        };
        if v != p.default {
            s.values.insert(id.to_string(), v);
        }
    }
    s
}

// ---- Null render (experiment E1: is the graphics device what breaks Resolve?) ----

static NULL_RENDER: OnceLock<bool> = OnceLock::new();

/// With `NTSCRT_NULL_RENDER=1` a render passes the gathered source straight
/// to the output. No engine is made, so no graphics device exists in the
/// process, while the OpenFX side (clip preferences, image fetch, pixel
/// formats) runs exactly as it always does. Resolve's "GPU memory is full"
/// toast then either goes (our device) or stays (the OpenFX side).
///
/// Read the once per process — nothing outside can change the environment
/// of a running process — and logged with it, so the start of the debug
/// log says which path the session took.
pub(crate) fn null_render() -> bool {
    *NULL_RENDER.get_or_init(|| {
        let raw = std::env::var("NTSCRT_NULL_RENDER").unwrap_or_default();
        let on = matches!(raw.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        crate::olog(&format!(
            "null-render mode: {} (NTSCRT_NULL_RENDER={raw:?})",
            if on { "ON" } else { "off" }
        ));
        on
    })
}

// ---- Clocks ----

/// The stages' clocks for one render. A video runs them on its own clip
/// time (the app's clips do); a still has no clip clock, so the look's
/// animation loops on the look's own length there — the app's still
/// playback. The timeline's absolute time would otherwise have the
/// receiver simulate hours since its warm-up before showing a frame.
pub(crate) struct Timing {
    /// The look's animation at 0…1 over its length (unused without keys).
    pub anim_t: f64,
    /// The Glitch receiver's clock, in seconds.
    pub receiver_seconds: f64,
    /// The NTSC noise seed and the loop's frame.
    pub seed: usize,
    /// The Digital camera's frame counter and rate.
    pub digital_frame: i64,
    pub digital_fps: f64,
}

/// The look's own still-playback length and rate: its timeline's, else the
/// app's default 5 s at 30 fps. Capped at a minute — the Glitch receiver
/// re-simulates to the moment, so a longer loop costs real time per frame.
fn still_length(vals: &Vals, ctx: &FrameContext) -> (usize, f64) {
    match chosen_look(vals, ctx) {
        Ok(Some(look)) => {
            let fps = look.timeline_fps.unwrap_or(30).max(1) as f64;
            let seconds = look.timeline_duration.unwrap_or(5.0).clamp(0.5, RECEIVER_WINDOW);
            ((seconds * fps).round().max(1.0) as usize, fps)
        }
        _ => (150, 30.0),
    }
}

/// The Glitch receiver's clock loops within this window. Its renderer
/// re-simulates the signal from a warm-up to the moment when it can't resume
/// from a checkpoint — a scrub, a loop wrap — so the window bounds that
/// worst case; a wrap is once a minute, hidden in the damage.
pub(crate) const RECEIVER_WINDOW: f64 = 60.0;

/// Per-instance Glitch epochs. A look load restarts the receiver for THAT
/// clip only (a new look mustn't inherit the last one's rolling picture); a
/// knob turn or a scrub must not reset it; and another clip rendering at the
/// same time must never share the checkpoints. The instance handle is mixed
/// into the history id — the engine clears its checkpoints whenever an id
/// changes, so two instances at the same epoch still can't collide.
static INSTANCE_GLITCH_EPOCHS: std::sync::LazyLock<Mutex<HashMap<usize, u64>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// This instance's Glitch epoch, mixed with its handle.
pub(crate) fn glitch_epoch_for(instance: usize) -> u64 {
    let epochs = INSTANCE_GLITCH_EPOCHS.lock().unwrap_or_else(|p| p.into_inner());
    let epoch = epochs.get(&instance).copied().unwrap_or(1);
    epoch ^ (instance as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// A look loaded on this instance: its receiver restarts.
pub(crate) fn bump_glitch_epoch_for(instance: usize) {
    let mut epochs = INSTANCE_GLITCH_EPOCHS.lock().unwrap_or_else(|p| p.into_inner());
    *epochs.entry(instance).or_insert(1) += 1;
}

/// The instance is gone: forget its epoch.
pub(crate) fn forget_glitch_epoch(instance: usize) {
    INSTANCE_GLITCH_EPOCHS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&instance);
}

/// Give the Glitch receiver its history: the controls are the settings
/// function (a knob turn continues the running TV instead of rewinding it —
/// the checkpoints then resume about a second back, measured ~35 ms per
/// simulated second at 720p against a full window's ~2 s), keyed by the
/// look epoch. A look whose keys animate the glitch knobs keeps
/// `history: None` — its settings are a function of time the engine would
/// have to re-derive for each moment, and the capped clock bounds that.
pub(crate) fn attach_receiver_history(s: &mut Settings, fps: f64, epoch: u64) {
    let Some(g) = s.glitch.as_mut() else { return };
    if g.history.is_some() {
        return;
    }
    let snapshot = g.settings.clone();
    g.history = Some(ntscrt_engine::glitch::GlitchHistory {
        frame_duration: 1.0 / fps.max(1.0),
        id: epoch,
        settings_at: std::sync::Arc::new(move |_| snapshot.clone()),
    });
}

pub(crate) fn timing(
    vals: &Vals,
    ctx: &FrameContext,
    still: bool,
    frames: i64,
    time: f64,
    clip_first: f64,
) -> Timing {
    if still {
        let (dur_frames, dur_fps) = still_length(vals, ctx);
        let f = (time.floor().max(0.0) as i64).rem_euclid(dur_frames.max(1) as i64) as f64;
        Timing {
            anim_t: f / (dur_frames.saturating_sub(1) as f64).max(1.0),
            receiver_seconds: f / dur_fps,
            seed: f as usize,
            digital_frame: f as i64,
            digital_fps: dur_fps,
        }
    } else {
        let rel = (time - clip_first).max(0.0);
        let frame = rel.floor();
        let total = (frames.max(1) as f64 - 1.0).max(1.0);
        Timing {
            anim_t: (frame / total).clamp(0.0, 1.0),
            receiver_seconds: (frame / ctx.fps.max(1.0)).rem_euclid(RECEIVER_WINDOW),
            seed: frame as usize,
            digital_frame: frame as i64,
            digital_fps: ctx.fps.max(1.0),
        }
    }
}

/// Put the clocks into the built settings (build_settings seeds them from a
/// placeholder; only the host knows the clip's first frame and length).
pub(crate) fn apply_timing(s: &mut Settings, t: &Timing) {
    s.frame = t.seed;
    if let Some(g) = s.glitch.as_mut() {
        g.time = t.receiver_seconds;
    }
    if let Some(d) = s.digital.as_mut() {
        d.frame = t.digital_frame;
        d.source_fps = t.digital_fps;
    }
}

/// Lay the chosen look's animation over the settings: its keyframes at `t`
/// (0…1) land on top of the values the controls hold — only what a key
/// names moves, exactly as the app's timeline does. Returns whether the
/// look's keys animate the Glitch knobs (they are a function of time, so
/// the receiver's history must stay off).
pub(crate) fn apply_animation(s: &mut Settings, vals: &Vals, ctx: &FrameContext, t: f64) -> Result<bool, String> {
    let Some(look) = chosen_look(vals, ctx)? else { return Ok(false) };
    if look.keys.is_empty() {
        return Ok(false);
    }
    let mut meta = HashMap::new();
    if let (Some(root), Some(id)) = (&ctx.shaders_root, &look.shader_preset) {
        if let Some((_, _, rel)) = CRT_SHADERS.iter().find(|(sid, _, _)| sid == id) {
            if let Ok(ps) = preset_parameters(&root.join(rel)) {
                for p in ps {
                    meta.insert(p.name, ShaderMeta { minimum: p.minimum, maximum: p.maximum, step: p.step });
                }
            }
        }
    }
    let Some(ev) = Evaluator::new(&look.keys, meta, &ntscrt_engine::ntsc_settings()) else {
        return Ok(false);
    };
    if let Some(shader) = s.shader.as_mut() {
        let mut values: HashMap<String, f32> = shader.params.iter().cloned().collect();
        values.extend(ev.shader(t));
        shader.params = values.into_iter().collect();
        shader.params.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if let Some(NtscSettings::Json(json)) = s.ntsc.as_mut() {
        let mut map: Map<String, Value> =
            ntscrt_engine::serde_json::from_str(json).map_err(|e| format!("look animation: {e}"))?;
        for (k, v) in ev.ntsc(t) {
            map.insert(k, v);
        }
        *json = ntsc_values_json(&map);
    }
    // Only over a stage that is on, as the app's export does: keys move the
    // knobs a running stage has, they don't switch a stage on.
    if let Some(g) = s.glitch.as_mut() {
        for (k, v) in ev.glitch(t) {
            if let Some(f) = v.as_f64() {
                g.settings.values.insert(k, f);
            }
        }
    }
    if let Some(d) = s.digital.as_mut() {
        for (k, v) in ev.digital(t) {
            if let Some(f) = v.as_f64() {
                d.settings.values.insert(k, f);
            }
        }
    }
    Ok(look.keys.iter().any(|k| !k.glitch.is_empty()))
}

// ---- Pixels ----

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Depth {
    U8,
    U16,
    F32,
}

impl Depth {
    pub(crate) fn bytes(self) -> usize {
        match self {
            Depth::U8 => 1,
            Depth::U16 => 2,
            Depth::F32 => 4,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Components {
    Rgb,
    Rgba,
}

impl Components {
    pub(crate) fn count(self) -> usize {
        match self {
            Components::Rgb => 3,
            Components::Rgba => 4,
        }
    }
}

/// The host's image as the engine's RGBA8, top row first. OFX images sit
/// bottom-up for positive row bytes (the pointer is the lowest-y row), so
/// rows flip; negative row bytes point at the top row already.
pub(crate) unsafe fn gather_source(
    ptr: *const std::ffi::c_void,
    row_bytes: i32,
    bounds: (i32, i32, i32, i32),
    depth: Depth,
    comps: Components,
    premult: bool,
) -> Vec<u8> {
    let (x1, y1, x2, y2) = bounds;
    let w = (x2 - x1) as usize;
    let h = (y2 - y1) as usize;
    let stride = row_bytes.unsigned_abs() as usize;
    let (first, flip) = if row_bytes < 0 {
        ((ptr as *const u8).sub(stride * (h - 1)), false)
    } else {
        (ptr as *const u8, true)
    };
    let px = comps.count() * depth.bytes();
    let mut out = vec![0u8; w * h * 4];
    for row in 0..h {
        let mem_row = if flip { h - 1 - row } else { row };
        let src = first.add(mem_row * stride);
        let dst = out.as_mut_ptr().add(row * w * 4);
        for col in 0..w {
            let s = src.add(col * px);
            let d = dst.add(col * 4);
            let (mut r, mut g, mut b) = match depth {
                Depth::U8 => (s.read() as u32, s.add(1).read() as u32, s.add(2).read() as u32),
                Depth::U16 => (
                    (s.cast::<u16>().read() as u32 * 255 + 32767) / 65535,
                    (s.add(2).cast::<u16>().read() as u32 * 255 + 32767) / 65535,
                    (s.add(4).cast::<u16>().read() as u32 * 255 + 32767) / 65535,
                ),
                Depth::F32 => (
                    (s.cast::<f32>().read().clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                    (s.add(4).cast::<f32>().read().clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                    (s.add(8).cast::<f32>().read().clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                ),
            };
            let a = match (comps, depth) {
                (Components::Rgba, Depth::U8) => s.add(3).read() as u32,
                (Components::Rgba, Depth::U16) => (s.add(6).cast::<u16>().read() as u32 * 255 + 32767) / 65535,
                (Components::Rgba, Depth::F32) => (s.add(12).cast::<f32>().read().clamp(0.0, 1.0) * 255.0 + 0.5) as u32,
                _ => 255,
            };
            // Premultiplied sources get straightened for the engine (the
            // app's own unpremultiply, so results match its exports).
            if premult && a > 0 && a < 255 {
                r = (r * 255 + a / 2) / a;
                g = (g * 255 + a / 2) / a;
                b = (b * 255 + a / 2) / a;
            }
            d.write(r.min(255) as u8);
            d.add(1).write(g.min(255) as u8);
            d.add(2).write(b.min(255) as u8);
            d.add(3).write(a.min(255) as u8);
        }
    }
    out
}

/// The engine's RGBA8 (premultiplied, top row first, as the app's exports
/// are) into the host's output buffer, centered if the sizes differ.
pub(crate) unsafe fn write_dest(
    mut result: Vec<u8>,
    rw: usize,
    rh: usize,
    ptr: *mut std::ffi::c_void,
    row_bytes: i32,
    bounds: (i32, i32, i32, i32),
    depth: Depth,
    comps: Components,
) {
    // As the app's PNG exports: unpremultiply what the engine wrote.
    for p in result.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in 0..3 {
                p[c] = ((p[c] as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    write_pixels(result, rw, rh, ptr, row_bytes, bounds, depth, comps)
}

/// Straight (unpremultiplied) RGBA8, top row first, into the host's output
/// buffer: black (transparent) everywhere, then the picture centered.
pub(crate) unsafe fn write_pixels(
    result: Vec<u8>,
    rw: usize,
    rh: usize,
    ptr: *mut std::ffi::c_void,
    row_bytes: i32,
    bounds: (i32, i32, i32, i32),
    depth: Depth,
    comps: Components,
) {
    let (x1, y1, x2, y2) = bounds;
    let w = (x2 - x1) as usize;
    let h = (y2 - y1) as usize;

    let stride = row_bytes.unsigned_abs() as usize;
    let (first, flip) = if row_bytes < 0 {
        ((ptr as *mut u8).sub(stride * (h - 1)), false)
    } else {
        (ptr as *mut u8, true)
    };
    let px = comps.count() * depth.bytes();

    // Black (transparent) everywhere, then the overlapping region centered.
    for row in 0..h {
        let mem_row = if flip { h - 1 - row } else { row };
        let dst = first.add(mem_row * stride);
        for col in 0..w {
            let d = dst.add(col * px);
            for c in 0..comps.count() {
                match depth {
                    Depth::U8 => d.add(c).write(0),
                    Depth::U16 => d.add(c * 2).cast::<u16>().write(0),
                    Depth::F32 => d.add(c * 4).cast::<f32>().write(0.0),
                }
            }
        }
    }

    let cw = rw.min(w);
    let ch = rh.min(h);
    let rx = (rw - cw) / 2;
    let ry = (rh - ch) / 2;
    let dx = (w - cw) / 2;
    let dy = (h - ch) / 2;
    for row in 0..ch {
        let src_row = &result[(ry + row) * rw * 4 + rx * 4..(ry + row) * rw * 4 + (rx + cw) * 4];
        let mem_row = if flip { h - 1 - (dy + row) } else { dy + row };
        let dst = first.add(mem_row * stride).add(dx * px);
        for col in 0..cw {
            let s = &src_row[col * 4..col * 4 + 4];
            let d = dst.add(col * px);
            match depth {
                Depth::U8 => {
                    d.write(s[0]);
                    d.add(1).write(s[1]);
                    d.add(2).write(s[2]);
                    if comps == Components::Rgba {
                        d.add(3).write(s[3]);
                    }
                }
                Depth::U16 => {
                    d.cast::<u16>().write(s[0] as u16 * 257);
                    d.add(2).cast::<u16>().write(s[1] as u16 * 257);
                    d.add(4).cast::<u16>().write(s[2] as u16 * 257);
                    if comps == Components::Rgba {
                        d.add(6).cast::<u16>().write(s[3] as u16 * 257);
                    }
                }
                Depth::F32 => {
                    d.cast::<f32>().write(s[0] as f32 / 255.0);
                    d.add(4).cast::<f32>().write(s[1] as f32 / 255.0);
                    d.add(8).cast::<f32>().write(s[2] as f32 / 255.0);
                    if comps == Components::Rgba {
                        d.add(12).cast::<f32>().write(s[3] as f32 / 255.0);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::{table, Kind};
    use std::collections::HashMap;

    /// Every parameter at its default: the app's house state, with every
    /// stage off except NTSC.
    fn default_vals() -> Vals {
        let mut vals: Vals = HashMap::new();
        for def in &table().defs {
            let value = match &def.kind {
                Kind::Bool { default } => Val::Bool(*default),
                Kind::Double { default, .. } => Val::Double(*default),
                Kind::Int { default, .. } => Val::Int(*default),
                Kind::Choice { default, .. } => Val::Int(*default),
                Kind::String { .. } => Val::Str(String::new()),
                Kind::Group => continue,
            };
            vals.insert(def.id.to_string_lossy().into_owned(), value);
        }
        vals
    }

    #[test]
    fn defaults_build_the_house_state() {
        crate::params::table(); // build the control surface first
        let vals = default_vals();
        let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
        let settings = build_settings(&vals, (1920, 1080), 0.0, &ctx).expect("defaults build");

        // NTSC is on, with the house JSON; no other stage is running.
        match &settings.ntsc {
            Some(NtscSettings::Json(json)) => {
                let parsed: ntscrt_engine::serde_json::Value =
                    ntscrt_engine::serde_json::from_str(json).expect("valid JSON");
                assert_eq!(parsed["vhs_settings"], ntscrt_engine::serde_json::json!(false));
                assert!(parsed.get("scale_settings").is_some(), "house defaults carry the master intensity");
            }
            other => panic!("expected house NTSC JSON, got {other:?}"),
        }
        assert!(settings.downscale.is_none());
        assert!(settings.shader.is_none());
        assert!(settings.glitch.is_none());
        assert!(settings.digital.is_none());
        assert_eq!(settings.frame, 0);
    }

    #[test]
    fn frame_number_seeds_the_render() {
        let vals = default_vals();
        let ctx = FrameContext { fps: 25.0, scale: 1.0, shaders_root: None, presets_root: None };
        let settings = build_settings(&vals, (640, 480), 41.0, &ctx).expect("builds");
        assert_eq!(settings.frame, 41);
    }

    #[test]
    fn vcr_conditions_and_moved_sliders() {
        let mut vals = default_vals();
        vals.insert("gl_vcr".into(), Val::Bool(true));
        vals.insert("gl_tape_cond".into(), Val::Int(4)); // Moldy
        vals.insert("gl_tape_mold".into(), Val::Double(0.9)); // moved from 0.7
        vals.insert("gl_on".into(), Val::Bool(false)); // reception off, VCR plays
        let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
        let settings = build_settings(&vals, (640, 480), 1.0, &ctx).expect("builds");
        let glitch = settings.glitch.expect("VCR playing runs the stage");
        assert!(glitch.settings.vcr(), "VCR switch is on");
        // The Moldy condition set wear (through its curve) and edge damage;
        // the moved mold slider overrides the condition's 0.7 with 0.9.
        assert!((glitch.settings.get("tape_mold") - 0.9).abs() < 1e-9);
        assert!(glitch.settings.get("tape_wear") > 0.0, "condition applied tape wear");
    }

    #[test]
    fn digital_format_leaves_the_width_to_ds_width() {
        let mut vals = default_vals();
        vals.insert("dv_on".into(), Val::Bool(true));
        // MiniDV (720 wide): picking it wrote 720 into ds_width (lib.rs's
        // InstanceChanged); the user then lowered it — ds_width wins.
        vals.insert("dv_format".into(), Val::Int(3));
        vals.insert("ds_width".into(), Val::Int(480));
        let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
        let settings = build_settings(&vals, (1920, 1080), 0.0, &ctx).expect("builds");
        let downscale = settings.downscale.expect("ds_width drives the carrier");
        assert_eq!(downscale.width, 480, "the format set ds_width, which stays the user's");
        let digital = settings.digital.expect("digital stage on");
        assert_eq!(digital.settings.fields(), ntscrt_engine::codec::FieldMode::OneField);
        // One field halves the lines (1080's shape at 480 wide).
        assert_eq!(downscale.line_height, 2);
        assert!(digital.capture.0 > 0);
    }

    #[test]
    fn crt_without_a_shaders_folder_errors_clearly() {
        let mut vals = default_vals();
        vals.insert("crt_preset".into(), Val::Int(6)); // CRT Royale
        let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
        let err = build_settings(&vals, (1920, 1080), 0.0, &ctx).unwrap_err();
        assert!(err.contains("shaders folder"), "got: {err}");
    }

    #[test]
    fn downscale_width_and_method() {
        let mut vals = default_vals();
        vals.insert("ds_width".into(), Val::Int(320));
        vals.insert("ds_method".into(), Val::Int(5)); // Area
        let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
        let settings = build_settings(&vals, (1920, 1080), 0.0, &ctx).expect("builds");
        let spec = settings.downscale.expect("width set");
        assert_eq!(spec.width, 320);
        assert_eq!(spec.method, DownscaleMethod::Area);
    }

    #[test]
    fn crop_ratio_cuts_the_source() {
        assert!(crop_for(&default_vals()).is_none(), "Off means no crop");
        let mut vals = default_vals();
        vals.insert("crop_ratio".into(), Val::Int(8)); // 16:9
        let crop = crop_for(&vals).expect("crop set");
        assert_eq!(crop.ratio.value(), 16.0 / 9.0);
    }

    #[test]
    fn source_pixels_arrive_top_first_and_right_way_up() {
        // 2x2 RGBA8, bottom-up (positive row bytes): bottom row r=0 g=0 b=0,
        // top row r=255 g=128 b=0, no alpha.
        let mut mem = [0u8; 16];
        mem[0..4].copy_from_slice(&[0, 0, 0, 255]);
        mem[4..8].copy_from_slice(&[0, 0, 0, 255]);
        mem[8..12].copy_from_slice(&[255, 128, 0, 255]);
        mem[12..16].copy_from_slice(&[255, 128, 0, 255]);
        let out = unsafe {
            gather_source(
                mem.as_ptr() as *const std::ffi::c_void,
                8,
                (0, 0, 2, 2),
                Depth::U8,
                Components::Rgba,
                false,
            )
        };
        assert_eq!(&out[0..4], &[255, 128, 0, 255], "row 0 of the output is the top row");
        assert_eq!(&out[8..12], &[0, 0, 0, 255], "row 1 is the bottom row");
    }

    /// E1's pass-through is `gather_source` into `write_pixels`: what a host
    /// hands over must come back out unchanged, in every depth and component
    /// set there is, padded rows included. (8-bit values throughout, so the
    /// engine's RGBA8 loses nothing and the buffers compare outright.)
    #[test]
    fn pass_through_keeps_every_format() {
        let (w, h) = (3usize, 2usize);
        for depth in [Depth::U8, Depth::U16, Depth::F32] {
            for comps in [Components::Rgb, Components::Rgba] {
                let px = comps.count() * depth.bytes();
                let stride = w * px + 16;
                // Bottom-up for positive row bytes: the top row is last in memory.
                let mut src = vec![0xeeu8; stride * h];
                for row in 0..h {
                    for col in 0..w {
                        let base = ((row * w + col) * 7 + 13) as u32;
                        let mut v = vec![base, base + 40, base + 90];
                        if comps == Components::Rgba {
                            // One see-through pixel, the rest opaque.
                            v.push(if (row, col) == (0, 0) { 128 } else { 255 });
                        }
                        let at = (h - 1 - row) * stride + col * px;
                        for (c, v) in v.iter().enumerate() {
                            match depth {
                                Depth::U8 => src[at + c] = *v as u8,
                                Depth::U16 => {
                                    src[at + c * 2..at + c * 2 + 2].copy_from_slice(&(*v as u16 * 257).to_ne_bytes())
                                }
                                Depth::F32 => {
                                    src[at + c * 4..at + c * 4 + 4].copy_from_slice(&(*v as f32 / 255.0).to_ne_bytes())
                                }
                            }
                        }
                    }
                }
                let bounds = (0, 0, w as i32, h as i32);
                let out = unsafe {
                    gather_source(
                        src.as_ptr() as *const std::ffi::c_void,
                        stride as i32,
                        bounds,
                        depth,
                        comps,
                        false,
                    )
                };
                let mut dst = vec![0xeeu8; src.len()];
                unsafe {
                    write_pixels(
                        out,
                        w,
                        h,
                        dst.as_mut_ptr() as *mut std::ffi::c_void,
                        stride as i32,
                        bounds,
                        depth,
                        comps,
                    )
                };
                assert_eq!(dst, src, "{} bytes deep, {} components", depth.bytes(), comps.count());
            }
        }
    }

    /// The controls `build_settings` reads, by its own rules.
    fn read_ids() -> std::collections::BTreeSet<String> {
        let t = crate::params::table();
        let mut read: std::collections::BTreeSet<String> = t.ntsc_leaves.iter().map(|(id, _, _)| id.clone()).collect();
        read.extend(["ntsc_on".to_string(), "dv_on".to_string(), "dv_format".to_string()]);
        read.extend(ntscrt_engine::codec::DigitalParam::all().iter().map(|p| format!("dv_{}", p.id)));
        read.extend(["gl_on".to_string(), "gl_tape_cond".to_string(), "gl_deck_cond".to_string()]);
        read.extend(t.glitch_ids.iter().map(|id| if *id == "vcr" { "gl_vcr".to_string() } else { format!("gl_{id}") }));
        read.extend(["crt_preset".to_string(), "crt_custom".to_string(), "crt_shaders_dir".to_string(), "crt_json".to_string(), "look_shader".to_string()]);
        // A preset's named parameters: read when their preset is chosen.
        read.extend(table().shader_pool.iter().map(|e| e.ofx_id.clone()));
        read.extend((1..=16).map(|i| format!("crt_p{i}")));
        read.extend(["ds_width".to_string(), "ds_method".to_string()]);
        read.extend(["crop_ratio".to_string(), "crop_x".to_string(), "crop_y".to_string(), "crop_zoom".to_string()]);
        read.extend(["look_builtin".to_string(), "look_file".to_string(), "look_presets_dir".to_string()]);
        // Read by the host, not build_settings: the animation gate (lib.rs)
        // and the look-sync's changed check.
        read.extend(["look_state".to_string()]);
        read
    }

    /// A control that nothing reads is a slider that silently does nothing
    /// (the NTSC groups' Enabled switches once were: eleven of them).
    #[test]
    fn every_parameter_reaches_the_settings() {
        let read = read_ids();
        let dead: Vec<String> = table()
            .defs
            .iter()
            .filter(|d| !matches!(d.kind, Kind::Group))
            .filter(|d| !read.contains(d.id.to_string_lossy().as_ref()))
            .map(|d| d.id.to_string_lossy().into_owned())
            .collect();
        assert!(dead.is_empty(), "nothing reads these: {dead:?}");
    }

    /// The house defaults leave VHS, head switching and tracking noise off.
    /// Their Enabled switches turn them on — and switch any other group off.
    #[test]
    fn group_switches_reach_the_json() {
        let json_of = |vals: &Vals| -> ntscrt_engine::serde_json::Value {
            let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
            let settings = build_settings(vals, (640, 480), 0.0, &ctx).expect("builds");
            let Some(NtscSettings::Json(json)) = &settings.ntsc else { panic!("NTSC is on by default") };
            ntscrt_engine::serde_json::from_str(json).expect("valid JSON")
        };
        let at_defaults = json_of(&default_vals());
        for off in ["vhs_settings", "head_switching", "tracking_noise"] {
            assert_eq!(at_defaults[off], false, "{off} is off by default");
        }
        let mut vals = default_vals();
        for id in ["ntsc_vhs_settings", "ntsc_head_switching", "ntsc_tracking_noise", "ntsc_composite_noise"] {
            vals.insert(id.into(), Val::Bool(true));
        }
        let on = json_of(&vals);
        for key in ["vhs_settings", "head_switching", "tracking_noise", "composite_noise"] {
            assert_eq!(on[key], true, "{key} switched on");
        }
        for id in ["ntsc_vhs_settings", "ntsc_composite_noise"] {
            vals.insert(id.into(), Val::Bool(false));
        }
        let off = json_of(&vals);
        assert_eq!(off["vhs_settings"], false);
        assert_eq!(off["composite_noise"], false);
        assert_eq!(off["head_switching"], true, "untouched by the others");
    }

    /// The gated stages end to end, through a real engine: Glitch (TV), the
    /// VCR and Digital video each need their switch on before their knobs do
    /// anything, and the antenna-socket knobs need the RF switch — without
    /// the gate a moved knob is stored and then never seen, which reads as a
    /// dead slider. This pins the gated paths to actually change the picture.
    #[test]
    fn gated_stages_change_the_picture() {
        let mut engine = ntscrt_engine::Engine::new().expect("a graphics adapter for the test");
        let (w, h) = (256u32, 144u32);
        let px: Vec<u8> = (0..h as usize)
            .flat_map(|y| {
                (0..w as usize).flat_map(move |x| {
                    [(x * 255 / w as usize) as u8, (y * 255 / h as usize) as u8, ((x + y) % 256) as u8, 255]
                })
            })
            .collect();
        let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
        let mut render = |vals: &Vals| {
            engine.set_source(ntscrt_engine::Image::new(w, h, px.clone()));
            let settings = build_settings(vals, (w, h), 0.0, &ctx).expect("settings build");
            engine.render(&settings, (w, h)).expect("render")
        };
        let mut stages_off = default_vals();
        for id in ["ntsc_on", "gl_on", "gl_vcr", "dv_on"] {
            stages_off.insert(id.into(), Val::Bool(false));
        }
        let baseline = render(&stages_off);

        // The TV with RF in and the tuner smearing.
        let mut v = stages_off.clone();
        v.insert("gl_on".into(), Val::Bool(true));
        v.insert("gl_rf".into(), Val::Bool(true));
        v.insert("gl_rf_smear".into(), Val::Double(0.6));
        assert!(render(&v).rgba != baseline.rgba, "RF tuner smear changed nothing");

        // The VCR playing a moldy cassette.
        let mut v = stages_off.clone();
        v.insert("gl_vcr".into(), Val::Bool(true));
        v.insert("gl_tape_mold".into(), Val::Double(0.8));
        assert!(render(&v).rgba != baseline.rgba, "a moldy VCR tape changed nothing");

        // The digital camera smearing.
        let mut v = stages_off.clone();
        v.insert("dv_on".into(), Val::Bool(true));
        v.insert("dv_smear".into(), Val::Double(0.9));
        assert!(render(&v).rgba != baseline.rgba, "digital vertical smear changed nothing");
    }

    #[test]
    fn a_still_loops_on_the_looks_own_clock() {
        let vals = default_vals();
        let ctx = FrameContext { fps: 24.0, scale: 1.0, shaders_root: None, presets_root: None };
        // Nothing chosen: the app's default still timeline, 5 s at 30 fps.
        assert_eq!(timing(&vals, &ctx, true, 1, 0.0, 0.0).seed, 0);
        let t = timing(&vals, &ctx, true, 1, 100.0, 0.0);
        assert_eq!(t.seed, 100, "inside the loop the frame is itself");
        assert!((t.receiver_seconds - 100.0 / 30.0).abs() < 1e-9);
        // An hour in, the loop has wrapped: the receiver never sees 3,600 s.
        let t = timing(&vals, &ctx, true, 1, 86400.0, 0.0);
        assert_eq!(t.seed, 86400 % 150);
        assert!(t.receiver_seconds < 5.0, "the still's clock stays inside the loop");
    }

    #[test]
    fn a_clip_runs_the_clock_from_its_first_frame() {
        let vals = default_vals();
        let ctx = FrameContext { fps: 24.0, scale: 1.0, shaders_root: None, presets_root: None };
        // 98 frames sitting an hour into the timeline.
        let t = timing(&vals, &ctx, false, 98, 86406.0, 86400.0);
        assert_eq!(t.seed, 6);
        assert!((t.receiver_seconds - 6.0 / 24.0).abs() < 1e-9);
        assert!((t.anim_t - 6.0 / 97.0).abs() < 1e-9, "the animation stretches over the clip");
    }

    #[test]
    fn a_look_loads_into_the_controls_and_animates_over_them() {
        crate::params::table(); // build the control surface first
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let ctx = FrameContext {
            fps: 30.0,
            scale: 1.0,
            shaders_root: Some(root.join("Vendor/slang-shaders")),
            presets_root: Some(root.join("presets")),
        };
        let mut vals = default_vals();
        vals.insert(
            "look_file".into(),
            Val::Str(root.join("presets/2 second glitch.json").to_string_lossy().into_owned()),
        );
        let look = chosen_look(&vals, &ctx).expect("parses").expect("a look is chosen");
        assert!(look.keys.len() > 1, "the look carries its animation");

        // Loading (sync_look's writes): the look's values in the controls' terms.
        let writes: std::collections::HashMap<String, Val> =
            look_param_writes(&look, &ctx).params.into_iter().collect();
        let Val::Int(ds) = writes["ds_width"] else { panic!("ds_width") };
        assert_eq!(ds as u32, look.downscale_width.unwrap_or(0), "the carrier width comes along");
        let Val::Bool(gl) = writes["gl_on"] else { panic!("gl_on") };
        assert_eq!(gl, look.glitch_enabled);
        let Val::Bool(nt) = writes["ntsc_on"] else { panic!("ntsc_on") };
        assert_eq!(nt, look.ntsc_enabled.unwrap_or(true));

        // Rendering: the writes become the controls' values (sync_look did it
        // on the host), then the keys land on top as the clip plays.
        for (id, val) in look_param_writes(&look, &ctx).params {
            vals.insert(id, val);
        }
        let mut settings = build_settings(&vals, (640, 360), 0.0, &ctx).expect("builds with the look loaded");
        let t = timing(&vals, &ctx, false, 300, 150.0, 0.0); // frame 150 of 300
        apply_timing(&mut settings, &t);
        assert_eq!(settings.frame, 150);
        let snapshot = |s: &Settings| {
            format!(
                "{}|{:?}|{:?}",
                match &s.ntsc {
                    Some(NtscSettings::Json(j)) => j.clone(),
                    _ => String::new(),
                },
                s.glitch.as_ref().map(|g| &g.settings.values),
                s.shader.as_ref().map(|h| &h.params),
            )
        };
        apply_animation(&mut settings, &vals, &ctx, t.anim_t).expect("animates");
        let mid = snapshot(&settings);
        apply_animation(&mut settings, &vals, &ctx, 0.0).expect("animates");
        let start = snapshot(&settings);
        assert_ne!(mid, start, "the look's animation moves the settings with time");
    }

    /// The chosen preset's named parameters — its own controls, as the app's
    /// shader panel — reach the shader by their engine names, a moved slider
    /// winning over the preset's initial, and a look's value landing in the
    /// control (the pool's value mapping both ways).
    #[test]
    fn named_parameters_reach_the_shader() {
        // For the record: each preset's pool size.
        let sizes: Vec<String> = (1..=CRT_SHADERS.len())
            .map(|pi| {
                let n = table().shader_pool.iter().filter(|e| e.preset == pi).count();
                format!("{}={}", CRT_SHADERS[pi - 1].0, n)
            })
            .collect();
        eprintln!("shader pool: {}", sizes.join(" "));
        let royale: Vec<_> = table().shader_pool.iter().filter(|e| e.preset == 6).collect();
        if royale.is_empty() {
            // No shaders folder where the test runs; the pool is optional
            // (the raw slots serve every preset then).
            return;
        }
        assert!(royale.len() > 10, "royale's pool is built ({})", royale.len());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let ctx = FrameContext {
            fps: 30.0,
            scale: 1.0,
            shaders_root: Some(root.join("Vendor/slang-shaders")),
            presets_root: None,
        };
        let mut vals = default_vals();
        vals.insert("crt_preset".into(), Val::Int(6)); // CRT Royale
        let settings = build_settings(&vals, (640, 360), 0.0, &ctx).expect("builds");
        let shader = settings.shader.expect("a preset is chosen");
        let names: std::collections::HashSet<&String> = shader.params.iter().map(|(n, _)| n).collect();
        for e in &royale {
            assert!(names.contains(&e.name), "{} ({}) missing from the shader's params", e.name, e.ofx_id);
        }
        // A moved slider wins, at its engine name.
        let slider = royale.iter().find(|e| matches!(e.kind, crate::params::PoolKind::Double)).expect("a slider");
        let wanted = slider.default + 1.0;
        vals.insert(slider.ofx_id.clone(), Val::Double(wanted as f64));
        let settings = build_settings(&vals, (640, 360), 0.0, &ctx).expect("builds");
        let got = settings
            .shader
            .unwrap()
            .params
            .iter()
            .find(|(n, _)| n == &slider.name)
            .expect("the slider's parameter")
            .1;
        assert!((got - wanted).abs() < 1e-4, "{:?} -> {got}", slider.name);
        // A picker's index maps back to its engine value.
        if let Some(pick) = royale.iter().find(|e| matches!(e.kind, crate::params::PoolKind::Choice { count: 2.., .. })) {
            let crate::params::PoolKind::Choice { lo, step, .. } = &pick.kind else { unreachable!() };
            vals.insert(pick.ofx_id.clone(), Val::Int(1));
            let settings = build_settings(&vals, (640, 360), 0.0, &ctx).expect("builds");
            let got = settings.shader.unwrap().params.iter().find(|(n, _)| n == &pick.name).unwrap().1;
            assert!((got - (lo + step)).abs() < 1e-4, "{:?} index 1 -> {got}", pick.name);
        }
    }

    /// The Glitch receiver re-simulates to the moment when it can't resume
    /// from a checkpoint, so its clock must stay in a bounded window however
    /// long the clip — the app's clips are short; a timeline is not.
    #[test]
    fn the_receivers_clock_stays_in_its_window() {
        let vals = default_vals();
        let ctx = FrameContext { fps: 24.0, scale: 1.0, shaders_root: None, presets_root: None };
        // Two hours in: the clock wrapped (60 s window), the rest didn't.
        let t = timing(&vals, &ctx, false, 200_000, 172_800.0, 0.0);
        assert_eq!(t.seed, 172_800.0 as usize);
        assert!(t.receiver_seconds <= RECEIVER_WINDOW, "receiver stays bounded");
        // Consecutive frames stay consecutive until the wrap.
        let a = timing(&vals, &ctx, false, 200_000, 100.0, 0.0);
        let b = timing(&vals, &ctx, false, 200_000, 101.0, 0.0);
        assert!((b.receiver_seconds - a.receiver_seconds - 1.0 / 24.0).abs() < 1e-9);
    }

    /// The frame the picture is drawn into keeps the picture's shape: the
    /// same shape at the output's own size (nothing resampled), a differently
    /// shaped one at the largest of its own that fits, black beside it.
    #[test]
    fn the_frame_keeps_the_pictures_shape() {
        assert_eq!(frame_for((1280, 720), (1280, 720)), (1280, 720));
        // A downscale keeps the shape (heights round to whole lines).
        assert_eq!(frame_for((480, 270), (1280, 720)), (1280, 720));
        // One field: the picture's true height is the lines times two.
        assert_eq!(frame_for((480, 135 * 2), (1280, 720)), (1280, 720));
        // A 4:3 picture in a 16:9 frame: pillarboxed at its own shape.
        assert_eq!(frame_for((960, 720), (1280, 720)), (960, 720));
        // A taller picture than the frame: height caps, width follows.
        let (w, h) = frame_for((640, 960), (1280, 720));
        assert_eq!(h, 720);
        assert_eq!(w, 480);
    }

    /// Measured costs of the Glitch receiver's re-simulations, as the
    /// performance numbers for the receiver-history work: how long the stage
    /// takes to reach each moment of a heavy VCR look's clip when it cannot
    /// resume from a checkpoint (the kind of render a look load, a far scrub
    /// or a knob move costs). Said to stderr with --nocapture; the last
    /// number bounds what the plugin's exact-render worst case is.
    #[test]
    fn receiver_resimulation_costs() {
        let mut engine = ntscrt_engine::Engine::new().expect("a graphics adapter for the test");
        // Heavy VCR look: the whole tape panel worn, reception off.
        let mut vals = default_vals();
        vals.insert("ntsc_on".into(), Val::Bool(false));
        vals.insert("gl_vcr".into(), Val::Bool(true));
        vals.insert("gl_tape_wear".into(), Val::Double(0.8));
        vals.insert("gl_tape_dropouts".into(), Val::Double(0.6));
        vals.insert("gl_tape_mold".into(), Val::Double(0.5));
        vals.insert("gl_head_switch".into(), Val::Double(6.0));
        vals.insert("gl_tracking_offset".into(), Val::Double(0.3));
        let ctx = FrameContext { fps: 25.0, scale: 1.0, shaders_root: None, presets_root: None };
        for (w, h) in [(1280u32, 720u32), (1920, 1080)] {
            let settings = build_settings(&vals, (w, h), 0.0, &ctx).expect("builds");
            engine.set_source(ntscrt_engine::Image::new(
                w,
                h,
                vec![128; (w as usize) * (h as usize) * 4],
            ));
            let mut total = 0.0f64;
            let mut per_second = Vec::new();
            for second in [0.0, 1.0, 3.0, 10.0, 30.0, 60.0, 120.0] {
                let mut s = settings.clone();
                apply_timing(&mut s, &timing(&vals, &ctx, false, 6000, second * ctx.fps, 0.0));
                let t = std::time::Instant::now();
                engine.render(&s, (w, h)).expect("renders");
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                per_second.push(format!("{}s={:.0}ms", second, ms));
                if second > 0.0 {
                    total += ms;
                }
            }
            eprintln!("receiver at {w}x{h}: {}", per_second.join(" "));
            eprintln!("  (each render re-simulates from the warm-up: ms ~= warmup + seconds*rate)");
            let _ = total;
        }
    }

    /// The receiver history pays for itself: after a checkpointed run, a
    /// turned knob resumes about a second back instead of re-simulating the
    /// whole capped window (measured ~35 ms per simulated second at 720p,
    /// so a half-minute re-run costs about a second).
    #[test]
    fn receiver_history_resumes_after_a_knob_change() {
        let mut engine = ntscrt_engine::Engine::new().expect("a graphics adapter for the test");
        let (w, h) = (1280u32, 720u32);
        engine.set_source(ntscrt_engine::Image::new(w, h, vec![128; w as usize * h as usize * 4]));
        let ctx = FrameContext { fps: 25.0, scale: 1.0, shaders_root: None, presets_root: None };
        let render_at = |engine: &mut ntscrt_engine::Engine, mold: f64| -> f64 {
            let mut vals = default_vals();
            vals.insert("ntsc_on".into(), Val::Bool(false));
            vals.insert("gl_vcr".into(), Val::Bool(true));
            vals.insert("gl_tape_wear".into(), Val::Double(0.8));
            vals.insert("gl_tape_mold".into(), Val::Double(mold));
            let mut s = build_settings(&vals, (w, h), 30.0 * ctx.fps, &ctx).expect("builds");
            apply_timing(&mut s, &timing(&vals, &ctx, false, 6000, 30.0 * ctx.fps, 0.0));
            attach_receiver_history(&mut s, ctx.fps, 7);
            let t = std::time::Instant::now();
            engine.render(&s, (w, h)).expect("renders");
            t.elapsed().as_secs_f64() * 1000.0
        };
        let first = render_at(&mut engine, 0.5);
        let after_knob = render_at(&mut engine, 0.8);
        // Same knobs again: nothing needs re-simulating, so this is one
        // idle frame's cost on this machine (a knob change adds the
        // re-simulation on top of it).
        let knob_idle = render_at(&mut engine, 0.8);
        eprintln!(
            "receiver history: first={first:.0} ms, after a knob change={after_knob:.0} ms, knob-idle={knob_idle:.0} ms"
        );
        // A resumed knob change re-simulates about a second; a broken one
        // re-simulates the whole capped window (30 of this look's seconds,
        // which `first` includes). Judged against this machine's own
        // numbers, so the check holds on CI's software renderer too.
        assert!(
            after_knob - knob_idle < first * 0.5,
            "a knob change should resume from a checkpoint (the re-simulation took {:.0} ms; a full re-run was {first:.0} ms)",
            (after_knob - knob_idle).max(0.0)
        );
    }
}
