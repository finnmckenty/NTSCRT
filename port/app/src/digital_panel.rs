//! The Digital video panel: the Mac's DigitalVideoPanel — a camera and a
//! real block codec ahead of the NTSC stage, in four groups. Only the
//! controls the chosen codec has are shown; a control that does nothing
//! until another is turned up is dimmed, with the reason as its tooltip.

use std::collections::BTreeMap;

use eframe::egui;
use ntscrt_engine::codec::{ChromaSubsampling, DigitalGroup, DigitalParam, DigitalParamKind, DigitalSettings};
use ntscrt_engine::timeline::Keyframe;

use crate::ntsc_panel::edited;

/// Returns true when a control changed. `bitrate` is the Bitrate limit as a
/// real rate for the picture on screen ("≈ 163 kbps at 320 × 240, 15 fps"),
/// shown under its slider; `clip` whether the source is one (rather than a
/// still); `keys` the timeline's, for the one button that acts on them all.
pub fn controls(ui: &mut egui::Ui, values: &mut BTreeMap<String, f64>, keys: &mut [Keyframe], bitrate: Option<&str>, clip: bool) -> bool {
    let mut changed = false;
    let settings = DigitalSettings::new(values.iter().map(|(k, v)| (k.clone(), *v)));
    let codec = settings.codec();
    for group in DigitalGroup::ALL {
        egui::CollapsingHeader::new(egui::RichText::new(group.label()).strong()).id_salt(("digital", group.label())).default_open(true).show(ui, |ui| {
            for p in DigitalParam::all().iter().filter(|p| p.group == group && p.applies(codec) && !p.is_retired()) {
                let v = settings.get(p.id);
                let reason = idle_reason(p.id, &settings, clip);
                let help = reason.unwrap_or(p.help);
                ui.add_enabled_ui(reason.is_none(), |ui| match p.kind {
                    DigitalParamKind::Choice(names) => {
                        let mut i = (v.round() as usize).min(names.len().saturating_sub(1));
                        ui.horizontal(|ui| {
                            ui.label(p.label).on_hover_text(help);
                            let before = i;
                            egui::ComboBox::from_id_salt(("digital-choice", p.id)).selected_text(names.get(i).copied().unwrap_or("")).show_ui(ui, |ui| {
                                for (n, name) in names.iter().enumerate() {
                                    ui.selectable_value(&mut i, n, *name);
                                }
                            });
                            if i != before {
                                values.insert(p.id.to_string(), i as f64);
                                changed = true;
                            }
                        });
                    }
                    DigitalParamKind::Seed => {
                        ui.horizontal(|ui| {
                            ui.label(p.label).on_hover_text(help);
                            ui.weak(format!("#{}", v.round() as i64)).on_hover_text(help);
                            if ui.small_button("New pattern").on_hover_text(help).clicked() {
                                values.insert(p.id.to_string(), v.round() + 1.0);
                                changed = true;
                            }
                        });
                    }
                    DigitalParamKind::Slider { min, max, percent, unit } => {
                        ui.label(p.label).on_hover_text(help);
                        let (scale, suffix) = if percent { (100.0, "%".to_string()) } else { (1.0, format!(" {unit}")) };
                        let mut shown = v * scale;
                        let mut slider = egui::Slider::new(&mut shown, min * scale..=max * scale).suffix(suffix);
                        slider = match p.step {
                            Some(s) => slider.step_by(s * scale).max_decimals(0),
                            None => slider.max_decimals(if percent { 0 } else { 2 }),
                        };
                        let r = ui.add(slider).on_hover_text(help);
                        if r.double_clicked() {
                            // As on the Mac: double-click returns to the control's default.
                            values.insert(p.id.to_string(), p.default_value);
                            changed = true;
                        } else if edited(&r) {
                            let v = shown / scale;
                            values.insert(p.id.to_string(), p.step.map_or(v, |s| (v / s).round() * s));
                            changed = true;
                        }
                        if p.id == "bitrate_limit" && reason.is_none() {
                            if let Some(label) = bitrate {
                                ui.weak(label);
                            }
                        }
                    }
                });
                if p.id == "bitrate_limit" && settings.get("fixed_bitrate") > 0.0 {
                    changed |= old_fixed_bitrate(ui, settings.get("fixed_bitrate"), values, keys);
                }
            }
        });
    }
    changed
}

/// Looks saved while there was a Fixed bitrate slider still use it, so they
/// keep their picture; this says so, and turns it off (at every keyframe
/// too). Returns true when it did.
fn old_fixed_bitrate(ui: &mut egui::Ui, amount: f64, values: &mut BTreeMap<String, f64>, keys: &mut [Keyframe]) -> bool {
    egui::Frame::new()
        .fill(egui::Color32::from_rgba_unmultiplied(255, 149, 0, 30))
        .corner_radius(6.0)
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.label(egui::RichText::new(format!("This look uses the old Fixed bitrate, at {}%. Bitrate limit replaces it.", (amount * 100.0).round())).small());
            let off = ui.small_button("Turn it off").clicked();
            if off {
                clear_fixed_bitrate(values, keys);
            }
            off
        })
        .inner
}

fn clear_fixed_bitrate(values: &mut BTreeMap<String, f64>, keys: &mut [Keyframe]) {
    values.insert("fixed_bitrate".into(), 0.0);
    for k in keys {
        if let Some(v) = k.digital.get_mut("fixed_bitrate") {
            *v = 0.0.into();
        }
    }
}

/// Why a control does nothing right now: it works on another that's at 0,
/// or on a clip.
fn idle_reason(id: &str, s: &DigitalSettings, clip: bool) -> Option<&'static str> {
    match id {
        "datamosh" if s.get("keyframe_interval") <= 0.0 => Some("Set a keyframe interval above 0 first — datamoshing throws keyframes away."),
        "low_light_noise" if s.get("sensor_noise") <= 0.0 => Some("Turn up Sensor noise first — this sets how much it grows in the dark."),
        "sharpening_width" if s.get("sharpening") <= 0.0 => Some("Turn up Sharpening first — this sets how wide its halos reach."),
        "dark_outlines" if s.get("sharpening") <= 0.0 => Some("Turn up Sharpening first — this sets how dark its outlines are."),
        "chroma_upsampling" if s.chroma() == ChromaSubsampling::Full => Some("Set Color below 4:4:4 first — at full resolution there is nothing to scale back up."),
        "loss_pattern" if s.get("data_loss") <= 0.0 => Some("Turn up Data loss first — this sets where it falls."),
        "concealment" if s.get("data_loss") <= 0.0 => Some("Turn up Data loss first — this sets what shows where data was lost."),
        "rate_buffer" if s.get("bitrate_limit") <= 0.0 => Some("Turn up Bitrate limit first — this sets how many bits it lets the codec borrow."),
        "rate_buffer" if s.get("keyframe_interval") <= 0.0 => {
            Some("Set a keyframe interval above 0 first — with every frame compressed on its own, each gets the same bits and there is nothing to borrow.")
        }
        "mosh_motion" if s.get("keyframe_interval") <= 0.0 => {
            Some("Set a keyframe interval above 0 first — added motion acts on the frames between keyframes.")
        }
        "repeat_motion" if s.get("keyframe_interval") <= 0.0 => {
            Some("Set a keyframe interval above 0 first — only the frames between keyframes carry motion to repeat.")
        }
        "repeat_burn" if s.get("keyframe_interval") <= 0.0 || s.get("repeat_motion") <= 0.0 => {
            Some("Turn up Repeat motion first (it needs a keyframe interval above 0) — this sets what it does to color.")
        }
        "pattern"
            if s.effective("data_loss") <= 0.0
                && s.effective("bit_errors") <= 0.0
                && (s.get("keyframe_interval") <= 0.0 || (s.effective("datamosh") <= 0.0 && s.effective("repeat_motion") <= 0.0)) =>
        {
            Some("Turn up Data loss, Bit errors, Datamosh or Repeat motion first — this picks where they strike.")
        }
        "exposure_lag" | "white_balance_lag" if !clip => {
            Some("Needs a clip — a still picture's light never changes, so there is nothing for the camera to catch up with.")
        }
        "mosh_speed" if s.get("keyframe_interval") <= 0.0 || s.get("mosh_motion") < 0.5 => {
            Some("Choose an Added motion first (and a keyframe interval above 0) — this sets its speed.")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Turn it off" clears the old Fixed bitrate at every keyframe that has
    /// it, and adds it to none that don't.
    #[test]
    fn fixed_bitrate_turns_off_everywhere() {
        let json = r#"{"version":2,"digital":{"enabled":true,"values":{"fixed_bitrate":0.4}},
            "timeline":{"enabled":true,"keys":[{"t":0,"digital":{"fixed_bitrate":0.4,"quality":0.5}},{"t":1,"digital":{"quality":0.2}}]}}"#;
        let mut look = ntscrt_engine::Look::parse(json).expect("look");
        let mut values = look.digital.take().expect("digital").1;
        clear_fixed_bitrate(&mut values, &mut look.keys);
        assert_eq!(values["fixed_bitrate"], 0.0);
        assert_eq!(look.keys[0].digital["fixed_bitrate"], 0.0);
        assert_eq!(look.keys[0].digital["quality"], 0.5);
        assert!(!look.keys[1].digital.contains_key("fixed_bitrate"));
    }

    #[test]
    fn dark_outlines_wait_for_sharpening() {
        let with = |v: f64| DigitalSettings::new([("sharpening".to_string(), v)]);
        assert!(idle_reason("dark_outlines", &with(0.0), false).is_some());
        assert!(idle_reason("dark_outlines", &with(0.5), false).is_none());
    }

    #[test]
    fn the_newest_controls_say_what_they_wait_for() {
        let with = |more: &[(&str, f64)]| DigitalSettings::new(DigitalParam::default_values().into_iter().chain(more.iter().map(|(k, v)| (k.to_string(), *v))));
        let off = with(&[("keyframe_interval", 0.0)]);
        for id in ["repeat_motion", "repeat_burn", "pattern", "exposure_lag", "white_balance_lag"] {
            assert!(idle_reason(id, &off, false).is_some(), "{id}");
        }
        let on = with(&[("keyframe_interval", 2.0), ("repeat_motion", 0.5)]);
        for id in ["repeat_motion", "repeat_burn", "pattern", "exposure_lag", "white_balance_lag"] {
            assert!(idle_reason(id, &on, true).is_none(), "{id}");
        }
        // Without keyframes there is no motion for the pattern to pick from,
        // but lost data it can still place.
        assert!(idle_reason("pattern", &with(&[("keyframe_interval", 0.0), ("data_loss", 0.2)]), false).is_none());
    }
}
