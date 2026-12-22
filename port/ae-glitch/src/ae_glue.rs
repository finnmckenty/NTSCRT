//! The After Effects / Premiere Pro effect: knobs from the Glitch stage's
//! table, pixels converted to and from RGBA8, `core::process` between.
//! Modelled on ntsc-rs's own plugin (Vendor/ntsc-rs/crates/ae-plugin).

use after_effects as ae;
use ntscrt_engine::glitch::params::{is_timing, HIDDEN};
use ntscrt_engine::glitch::{GlitchSettings, Group, Kind, GlitchParam, PARAMS, VCR_ID};

use crate::core::{self, TimingHistory};

#[derive(Default)]
struct Plugin {}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum ParamID {
    /// Index into `PARAMS`.
    Knob(u16),
    GroupStart(u8),
    GroupEnd(u8),
}

ae::define_effect!(Plugin, (), ParamID);

/// The knobs' on-disk ids: a project stores each knob's value under its
/// place in this list plus one, so the order here must never change and new
/// knobs go at the end, wherever they sit in `PARAMS`. The first 37 are
/// 0.1.0's.
const DISK_ORDER: [&str; 42] = [
    "rf", "rf_crawl", "rf_color", "rf_smear", "rf_soft", "rf_offset", "signal_strength", "vertical_hold", "horizontal_hold", "afc_speed",
    "brightness", "ghost_level", "ghost_delay", "hum", "closed_captions", "vcr", "tape_seed", "tape_speed", "tape_generation", "tape_wear",
    "tape_dropouts", "tape_scratches", "tape_creases", "tape_edge_damage", "tape_mold", "tape_sticky", "tape_vaseline", "head_wear", "head_dirt",
    "dirt_buildup", "head_mismatch", "head_switch", "back_tension", "transport_flutter", "tracking_offset", "search_speed", "dropout_compensation",
    // After 0.1.0.
    "rainbow_noise", "rainbow_intensity", "rainbow_color", "deck_sharpness", "both_fields",
];

fn disk_id(i: usize) -> i32 {
    let id = PARAMS[i].id;
    DISK_ORDER.iter().position(|k| *k == id).unwrap_or_else(|| panic!("{id} has no on-disk id")) as i32 + 1
}

/// Whether the effect shows this knob (the app's hidden ones stay at their
/// defaults, as they do there).
fn shown(p: &GlitchParam) -> bool {
    !HIDDEN.contains(&p.id)
}

/// Percent sliders show ×100, as the app's panels do.
fn scale(p: &GlitchParam) -> f64 {
    match p.kind {
        Kind::Slider { percent: true, .. } => 100.0,
        _ => 1.0,
    }
}

fn add_knob(params: &mut ae::Parameters<ParamID>, i: usize) -> Result<(), ae::Error> {
    let p = &PARAMS[i];
    let id = ParamID::Knob(i as u16);
    let flags = |d: &mut ae::ParamDef| {
        d.set_id(disk_id(i));
        -1
    };
    match p.kind {
        Kind::Slider { min, max, percent, .. } => {
            let k = scale(p);
            params.add_customized(
                id,
                p.label,
                ae::FloatSliderDef::setup(|f| {
                    f.set_slider_min((min * k) as f32);
                    f.set_valid_min((min * k) as f32);
                    f.set_slider_max((max * k) as f32);
                    f.set_valid_max((max * k) as f32);
                    f.set_default(p.default * k);
                    f.set_value(p.default * k);
                    f.set_precision(if percent { 1 } else { 2 });
                    if percent {
                        f.set_display_flags(ae::ValueDisplayFlag::PERCENT);
                    }
                }),
                flags,
            )
        }
        Kind::Toggle => params.add_customized(
            id,
            p.label,
            ae::CheckBoxDef::setup(|c| {
                c.set_default(p.default >= 0.5);
                c.set_value(p.default >= 0.5);
                // AE won't load the effect with a null checkbox label.
                c.set_label(if p.id == VCR_ID { "Play from tape" } else { "On" });
            }),
            flags,
        ),
        Kind::Seed => params.add_customized(
            id,
            p.label,
            ae::FloatSliderDef::setup(|f| {
                f.set_slider_min(1.0);
                f.set_valid_min(1.0);
                f.set_slider_max(999.0);
                f.set_valid_max(999.0);
                f.set_default(p.default);
                f.set_value(p.default);
                f.set_precision(0);
            }),
            flags,
        ),
        Kind::Choice(options) => params.add_customized(
            id,
            p.label,
            ae::PopupDef::setup(|d| {
                d.set_options(options);
                d.set_default(p.default as i32 + 1);
                d.set_value(p.default as i32 + 1);
            }),
            flags,
        ),
    }
}

/// A knob's value at `time` (None: the current frame's).
fn read_knob(params: &ae::Parameters<ParamID>, i: usize, at: Option<(i32, i32, u32)>) -> Result<f64, ae::Error> {
    let p = &PARAMS[i];
    if !shown(p) {
        return Ok(p.default);
    }
    let id = ParamID::Knob(i as u16);
    let d = match at {
        Some((t, step, scale)) => params.get_at(id, Some(t), Some(step), Some(scale))?,
        None => params.get(id)?,
    };
    Ok(match p.kind {
        Kind::Slider { .. } => d.as_float_slider()?.value() / scale(p),
        Kind::Seed => d.as_float_slider()?.value().round(),
        Kind::Toggle => d.as_checkbox()?.value() as i32 as f64,
        Kind::Choice(_) => (d.as_popup()?.value() - 1).max(0) as f64,
    })
}

#[derive(Clone, Copy, Debug)]
enum Format {
    /// After Effects: ARGB, 8 bit / 16 bit (0–32768) / float.
    Argb8,
    Argb16,
    Argb32f,
    /// Premiere: BGRA, 8 bit / float.
    Bgra8,
    Bgra32f,
}

impl Format {
    fn bytes(self) -> usize {
        match self {
            Format::Argb8 | Format::Bgra8 => 4,
            Format::Argb16 => 8,
            Format::Argb32f | Format::Bgra32f => 16,
        }
    }
    /// Byte offset of R, G, B within a pixel, in channel units.
    fn rgb(self) -> [usize; 3] {
        match self {
            Format::Argb8 | Format::Argb16 | Format::Argb32f => [1, 2, 3],
            Format::Bgra8 | Format::Bgra32f => [2, 1, 0],
        }
    }
    fn alpha(self) -> usize {
        match self {
            Format::Argb8 | Format::Argb16 | Format::Argb32f => 0,
            Format::Bgra8 | Format::Bgra32f => 3,
        }
    }
}

fn ae_format(f: ae::PixelFormat) -> Result<Format, ae::Error> {
    match f {
        ae::PixelFormat::Argb32 => Ok(Format::Argb8),
        ae::PixelFormat::Argb64 => Ok(Format::Argb16),
        ae::PixelFormat::Argb128 => Ok(Format::Argb32f),
        _ => Err(ae::Error::BadCallbackParameter),
    }
}

fn pr_format(f: ae::pr::PixelFormat) -> Result<Format, ae::Error> {
    match f {
        ae::pr::PixelFormat::Bgra4444_8u => Ok(Format::Bgra8),
        ae::pr::PixelFormat::Bgra4444_32f => Ok(Format::Bgra32f),
        _ => Err(ae::Error::BadCallbackParameter),
    }
}

/// Where row `y` starts in a layer's buffer (rows run upward when the
/// stride is negative).
fn row_start(layer: &ae::Layer, y: usize) -> usize {
    let stride = layer.buffer_stride();
    if layer.row_bytes() < 0 {
        (layer.height() - 1 - y) * stride
    } else {
        y * stride
    }
}

fn read_channel(buf: &[u8], at: usize, f: Format) -> f32 {
    match f {
        Format::Argb8 | Format::Bgra8 => buf[at] as f32 / 255.0,
        Format::Argb16 => u16::from_ne_bytes([buf[at], buf[at + 1]]) as f32 / 32768.0,
        Format::Argb32f | Format::Bgra32f => f32::from_ne_bytes(buf[at..at + 4].try_into().unwrap()),
    }
}

fn write_channel(buf: &mut [u8], at: usize, f: Format, v: f32) {
    let v = v.clamp(0.0, 1.0);
    match f {
        Format::Argb8 | Format::Bgra8 => buf[at] = (v * 255.0).round() as u8,
        Format::Argb16 => buf[at..at + 2].copy_from_slice(&((v * 32768.0).round() as u16).to_ne_bytes()),
        Format::Argb32f | Format::Bgra32f => buf[at..at + 4].copy_from_slice(&v.to_ne_bytes()),
    }
}

/// The input as RGBA8 at the output's size, placed at its origin (black
/// elsewhere, as a TV shows nothing there).
fn to_rgba8(input: &ae::Layer, f: Format, out_w: usize, out_h: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; out_w * out_h * 4];
    for p in rgba.chunks_mut(4) {
        p[3] = 255;
    }
    let origin = input.origin();
    let (ox, oy) = (origin.h.max(0) as usize, origin.v.max(0) as usize);
    let buf = input.buffer();
    let ch = f.bytes() / 4;
    let [r, g, b] = f.rgb();
    for y in 0..input.height().min(out_h.saturating_sub(oy)) {
        let row = row_start(input, y);
        for x in 0..input.width().min(out_w.saturating_sub(ox)) {
            let px = row + x * f.bytes();
            let o = ((y + oy) * out_w + x + ox) * 4;
            for (k, c) in [r, g, b].into_iter().enumerate() {
                rgba[o + k] = (read_channel(buf, px + c * ch, f).clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
    rgba
}

/// Write RGBA8 back, opaque (the TV's picture covers the whole screen).
fn from_rgba8(rgba: &[u8], output: &mut ae::Layer, f: Format) {
    let (w, h) = (output.width(), output.height());
    let starts: Vec<usize> = (0..h).map(|y| row_start(output, y)).collect();
    let buf = output.buffer_mut();
    let ch = f.bytes() / 4;
    let [r, g, b] = f.rgb();
    for y in 0..h {
        for x in 0..w {
            let px = starts[y] + x * f.bytes();
            let o = (y * w + x) * 4;
            for (k, c) in [r, g, b].into_iter().enumerate() {
                write_channel(buf, px + c * ch, f, rgba[o + k] as f32 / 255.0);
            }
            write_channel(buf, px + f.alpha() * ch, f, 1.0);
        }
    }
}

fn ceil_mul(n: i32, s: ae::RationalScale) -> i32 {
    let v = n as i64 * s.num as i64;
    let d = s.den as i64;
    ((v + d - 1) / d) as i32
}

impl AdobePluginGlobal for Plugin {
    fn params_setup(&self, params: &mut ae::Parameters<ParamID>, _: ae::InData, _: ae::OutData) -> Result<(), ae::Error> {
        let groups = [(0u8, "Reception (TV)", &[Group::Reception][..]), (1u8, "VCR", &[Group::Deck, Group::Tape][..])];
        for (g, name, members) in groups {
            params.add_group(ParamID::GroupStart(g), ParamID::GroupEnd(g), name, g != 0, |params| {
                if g == 1 {
                    // The VCR switch heads its group.
                    let vcr = PARAMS.iter().position(|p| p.id == VCR_ID).expect("vcr");
                    add_knob(params, vcr)?;
                }
                for (i, p) in PARAMS.iter().enumerate() {
                    if members.contains(&p.group) && p.id != VCR_ID && shown(p) {
                        add_knob(params, i)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn handle_command(&mut self, command: ae::Command, in_data: ae::InData, mut out_data: ae::OutData, params: &mut ae::Parameters<ParamID>) -> Result<(), ae::Error> {
        match command {
            ae::Command::GlobalSetup => {
                if in_data.is_premiere() {
                    let pf = ae::pf::suites::PixelFormat::new()?;
                    pf.clear_supported_pixel_formats(in_data.effect_ref())?;
                    pf.add_supported_pixel_format(in_data.effect_ref(), ae::pr::PixelFormat::Bgra4444_8u)?;
                    pf.add_supported_pixel_format(in_data.effect_ref(), ae::pr::PixelFormat::Bgra4444_32f)?;
                }
            }
            ae::Command::About => {
                out_data.set_return_msg(&format!(
                    "NTSCRT Glitch (spike)\r\rThe TV receiver and VCR from NTSCRT.\rGPU: {}",
                    core::adapter_name()
                ));
            }
            ae::Command::Render { in_layer, out_layer } => {
                // Premiere's path (After Effects uses SmartFX below).
                if !in_data.is_premiere() {
                    return Err(ae::Error::BadCallbackParameter);
                }
                let f = pr_format(in_layer.pr_pixel_format()?)?;
                render(&in_data, params, &in_layer, out_layer, f)?;
            }
            ae::Command::SmartPreRender { mut extra } => {
                let mut req = extra.output_request();
                req.preserve_rgb_of_zero_alpha = 1;
                req.rect.left = 0;
                req.rect.top = 0;
                req.rect.right = ceil_mul(in_data.width(), in_data.downsample_x());
                req.rect.bottom = ceil_mul(in_data.height(), in_data.downsample_y());
                let res = extra.callbacks().checkout_layer(0, 0, &req, in_data.current_time(), in_data.time_step(), in_data.time_scale())?;
                let rect = ae::Rect {
                    left: 0,
                    top: 0,
                    right: ceil_mul(res.ref_width, in_data.downsample_x()),
                    bottom: ceil_mul(res.ref_height, in_data.downsample_y()),
                };
                extra.set_result_rect(rect);
                extra.set_max_result_rect(rect);
                extra.set_returns_extra_pixels(true);
            }
            ae::Command::SmartRender { extra } => {
                let Some(input) = extra.callbacks().checkout_layer_pixels(0)? else { return Ok(()) };
                let Some(output) = extra.callbacks().checkout_output()? else { return Ok(()) };
                let f = ae_format(input.pixel_format()?)?;
                render(&in_data, params, &input, output, f)?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn render(in_data: &ae::InData, params: &ae::Parameters<ParamID>, input: &ae::Layer, mut output: ae::Layer, f: Format) -> Result<(), ae::Error> {
    let started = std::time::Instant::now();
    let mut settings = GlitchSettings::default();
    for (i, p) in PARAMS.iter().enumerate() {
        settings.values.insert(p.id.to_string(), read_knob(params, i, None)?);
    }
    let (w, h) = (output.width(), output.height());
    let time = in_data.current_timestamp();

    // The timing knobs at every frame of the layer, so keyframes on them
    // re-simulate exactly (the history decides where the picture has rolled
    // to). The whole layer, not just up to this frame: every frame then
    // shares one history and its checkpoints. Constant knobs collapse back
    // to "no history" in core.
    let step = if in_data.time_step() != 0 { in_data.time_step() } else { in_data.local_time_step() };
    let scale = in_data.time_scale();
    let total = unsafe { (*in_data.as_ptr()).total_time };
    let history = if step > 0 && scale > 0 && !core::is_identity(&settings) {
        let timing: Vec<usize> = PARAMS.iter().enumerate().filter(|(_, p)| is_timing(p.id)).map(|(i, _)| i).collect();
        let n = total.max(in_data.current_time()) / step;
        let mut frames = Vec::with_capacity(n as usize + 1);
        for k in 0..=n {
            let mut row = Vec::with_capacity(timing.len());
            for &i in &timing {
                row.push(read_knob(params, i, Some((k * step, step, scale)))?);
            }
            frames.push(row);
        }
        Some(TimingHistory { frame_duration: step as f64 / scale as f64, ids: timing.iter().map(|&i| PARAMS[i].id).collect(), frames })
    } else {
        None
    };
    let sampled = started.elapsed();

    let mut rgba = to_rgba8(input, f, w, h);
    if let Err(e) = core::process(&mut rgba, w, h, time, &settings, history) {
        eprintln!("ntscrt-ae-glitch: {e}");
        return Err(ae::Error::Generic);
    }
    from_rgba8(&rgba, &mut output, f);
    if std::env::var_os("NTSCRT_AE_LOG").is_some() {
        eprintln!(
            "ntscrt-ae-glitch: t={time:.3}s {w}x{h} {f:?} sample {:.1} ms total {:.1} ms",
            sampled.as_secs_f64() * 1000.0,
            started.elapsed().as_secs_f64() * 1000.0
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every knob the effect shows has an id of its own, and 0.1.0's keep
    /// the ones its projects were saved with.
    #[test]
    fn knob_ids_are_fixed() {
        let mut ids: Vec<i32> = PARAMS.iter().enumerate().filter(|(_, p)| shown(p)).map(|(i, _)| disk_id(i)).collect();
        ids.sort();
        assert_eq!(ids, (1..=DISK_ORDER.len() as i32).collect::<Vec<_>>());
        let id = |name: &str| disk_id(PARAMS.iter().position(|p| p.id == name).unwrap());
        assert_eq!([id("rf"), id("vcr"), id("tape_speed"), id("head_wear"), id("dropout_compensation")], [1, 16, 18, 28, 37]);
    }
}
