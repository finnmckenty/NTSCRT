//! From OFX parameter values to an engine render: settings built the same way
//! the Windows app builds them (formats and conditions laid over defaults,
//! moved sliders winning), plus the pixel shuffling between the host's image
//! buffers and the engine's RGBA8.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use ntscrt_engine::codec::{DigitalFormat, DigitalParam, DigitalSettings};
use ntscrt_engine::crop::{Crop, Ratio};
use ntscrt_engine::glitch::{GlitchFrame, GlitchSettings, DECKS, DECK_KEYS, TAPES, TAPE_KEYS};
use ntscrt_engine::serde_json::{Map, Value};
use ntscrt_engine::{
    ntsc_values_json, preset_parameters, DownscaleMethod, DownscaleSpec, Look, NtscSettings,
    ShaderSpec, Settings, CRT_SHADERS,
};

use crate::params::NtscLeaf;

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

/// The controls not at their default, as `id=value`: what a render was
/// actually asked for, for the debug log.
pub(crate) fn off_defaults(vals: &Vals) -> String {
    use crate::params::Kind;
    let mut out: Vec<String> = Vec::new();
    for def in &crate::params::table().defs {
        let id = def.id.to_string_lossy().into_owned();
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
    out.join(", ")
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

/// Build the engine settings from the parameters at one moment. `time` is the
/// frame the host asked for; the engine seeds its noise with it, so renders
/// are deterministic wherever the host jumps.
pub(crate) fn build_settings(
    vals: &Vals,
    source: (u32, u32),
    time: f64,
    ctx: &FrameContext,
) -> Result<Settings, String> {
    let t = crate::params::table();
    let frame = time.floor().max(0.0) as usize;

    // A look file replaces everything else.
    let mut look_file = vals.s("look_file");
    if look_file.is_empty() {
        let builtin = vals.i("look_builtin").max(0) as usize;
        if builtin > 0 {
            let Some(name) = t.look_names.get(builtin - 1) else {
                return Err("Built-in look index out of range".into());
            };
            let Some(dir) = &ctx.presets_root else {
                return Err("Built-in look chosen but no looks folder found — set 'Looks folder'".into());
            };
            look_file = dir.join(format!("{name}.json")).to_string_lossy().into_owned();
        }
    }
    if !look_file.is_empty() {
        let Some(shaders) = &ctx.shaders_root else {
            return Err("The look needs NTSCRT's shaders folder — set 'Shaders folder' under CRT display".into());
        };
        let text = std::fs::read_to_string(&look_file)
            .map_err(|e| format!("read {}: {e}", look_file))?;
        let look = Look::parse(&text).map_err(|e| format!("look: {e}"))?;
        return look
            .render_settings(source, shaders.as_path(), frame)
            .map_err(|e| format!("look: {e}"));
    }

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
    let mut digital = None;
    let mut one_field = false;
    if vals.b("dv_on") {
        let fmt_idx = vals.i("dv_format").max(0) as usize;
        let mut map: Map<String, Value> = Map::new();
        if fmt_idx > 0 {
            if let Some(f) = DigitalFormat::all().get(fmt_idx - 1) {
                // A format also sets the carrier width.
                let width = (((f.width as f64) * ctx.scale).round() as u32).max(16);
                downscale = Some(DownscaleSpec::for_width(width, source, method));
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
            let p = ntscrt_engine::glitch::params::param(id).expect("known glitch param");
            let v = match p.kind {
                ntscrt_engine::glitch::Kind::Toggle => vals.b(&ofx_id) as i32 as f64,
                ntscrt_engine::glitch::Kind::Seed => vals.i(&ofx_id) as f64,
                ntscrt_engine::glitch::Kind::Choice(_) => vals.i(&ofx_id) as f64,
                ntscrt_engine::glitch::Kind::Slider { .. } => vals.f(&ofx_id),
            };
            if v != p.default {
                s.values.insert(id.to_string(), v);
            }
        }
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
    let preset_idx = vals.i("crt_preset").max(0) as usize;
    let preset: Option<PathBuf> = if !custom.trim().is_empty() {
        Some(PathBuf::from(custom))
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
        for i in 0..16usize {
            let v = vals.f(&format!("crt_p{}", i + 1));
            if v != 0.0 {
                if let Some(sp) = meta.get(i) {
                    params.push((sp.name.clone(), v as f32));
                }
            }
        }
        let json_text = vals.s("crt_json");
        if !json_text.trim().is_empty() {
            let obj: Map<String, Value> = ntscrt_engine::serde_json::from_str(&json_text)
                .map_err(|e| format!("Shader params JSON: {e}"))?;
            for (k, v) in obj {
                if let Some(f) = v.as_f64() {
                    params.retain(|(n, _)| *n != k);
                    params.push((k, f as f32));
                }
            }
        }
        shader = Some(ShaderSpec { preset, params });
    }

    Ok(Settings { ntsc, downscale, shader, frame, glitch, digital })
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
    fn digital_format_sets_the_carrier_width() {
        let mut vals = default_vals();
        vals.insert("dv_on".into(), Val::Bool(true));
        vals.insert("dv_format".into(), Val::Int(3)); // MiniDV (720 wide)
        let ctx = FrameContext { fps: 30.0, scale: 1.0, shaders_root: None, presets_root: None };
        let settings = build_settings(&vals, (1920, 1080), 0.0, &ctx).expect("builds");
        let downscale = settings.downscale.expect("a digital format sets the carrier");
        assert_eq!(downscale.width, 720);
        let digital = settings.digital.expect("digital stage on");
        assert_eq!(digital.settings.fields(), ntscrt_engine::codec::FieldMode::OneField);
        // One field halves the lines (1080's shape at 720 wide).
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
        read.extend(["crt_preset".to_string(), "crt_custom".to_string(), "crt_shaders_dir".to_string(), "crt_json".to_string()]);
        read.extend((1..=16).map(|i| format!("crt_p{i}")));
        read.extend(["ds_width".to_string(), "ds_method".to_string()]);
        read.extend(["crop_ratio".to_string(), "crop_x".to_string(), "crop_y".to_string(), "crop_zoom".to_string()]);
        read.extend(["look_builtin".to_string(), "look_file".to_string(), "look_presets_dir".to_string()]);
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
}
