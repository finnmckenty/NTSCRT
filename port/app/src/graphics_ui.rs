//! Help > Graphics…: which of Windows' graphics systems NTSCRT draws with.
//!
//! 0.30.2 could be told only through a text file (`graphics.txt` beside the
//! crash log: recover.rs), which is no way to ask anybody to change a
//! setting. This window writes that file: Automatic (no file, with a
//! DirectX 12 preference on Intel UHD), or DirectX 12, Vulkan or OpenGL
//! alone, for the window and the effects. It takes effect at the next
//! start, which the window offers to do there and then, with the picture and
//! the look put back (recover::restart_now).
//!
//! `NTSCRT_GRAPHICS=1` opens the window at launch (with `NTSCRT_UI_SNAPSHOT`,
//! for a look at it); `NTSCRT_GRAPHICS_BACKENDS=dx12+vulkan+gl` lists those
//! as available whatever the PC has (the VM has OpenGL alone);
//! `NTSCRT_GRAPHICS_CHOOSE=dx12` chooses one once a picture is up, and
//! `NTSCRT_GRAPHICS_TEST=dx12` chooses it and restarts.

use eframe::egui;

use crate::recover;

/// The order they are listed in, and what each is called.
const BACKENDS: [(&str, &str); 4] = [("dx12", "DirectX 12"), ("vulkan", "Vulkan"), ("gl", "OpenGL"), ("software", "Software (DirectX WARP, slower)")];

pub struct GraphicsWindow {
    open: bool,
    /// The backends with a graphics card behind them here, when that is
    /// known (a run held to one never looks at the others).
    available: Option<Vec<&'static str>>,
    /// The choice as it stands (None: Automatic), and as it was at launch.
    chosen: Option<&'static str>,
    at_launch: Option<&'static str>,
    /// The choice at launch was the app's own after a graphics failure.
    automatic: bool,
    recovery: Option<&'static str>,
    error: Option<String>,
}

impl GraphicsWindow {
    pub fn new(available: Option<Vec<&'static str>>) -> Self {
        let available = match std::env::var("NTSCRT_GRAPHICS_BACKENDS") {
            Ok(list) => Some(BACKENDS.iter().map(|b| b.0).filter(|b| list.split(|c: char| !c.is_ascii_alphanumeric()).any(|x| x == *b)).collect()),
            Err(_) => available,
        };
        let chosen = crate::startup::mode();
        Self { open: std::env::var("NTSCRT_GRAPHICS").as_deref() == Ok("1"), available, chosen, at_launch: chosen, automatic: recover::preference_is_the_apps_own(), recovery: recover::recovery_backend(), error: None }
    }

    pub fn preview_worked(&mut self) {
        if let Some(b) = self.recovery.take().filter(|b| Some(*b) == self.chosen) {
            recover::keep_recovery(b);
            self.automatic = true;
        }
    }

    pub fn open(&mut self) {
        self.open = true;
    }

    /// Worth a menu item: there is more than one way to draw here, or one
    /// has been chosen already.
    pub fn has_a_choice(&self) -> bool {
        cfg!(windows) || self.chosen.is_some() || self.available.as_ref().is_none_or(|a| a.len() > 1)
    }

    /// Choose (and write the file). For the launch hook, too.
    pub fn choose(&mut self, backend: Option<&'static str>) {
        match recover::set_preference(backend) {
            Ok(()) => {
                self.chosen = backend;
                self.error = None;
            }
            Err(e) => self.error = Some(format!("Couldn't save the choice: {e}")),
        }
    }

    /// The window. `in_use`: the status line's adapter ("NVIDIA … (Vulkan)").
    /// `busy`: why a restart must wait, if it must. True when the user asks
    /// to restart now.
    pub fn show(&mut self, ctx: &egui::Context, in_use: &str, busy: Option<&str>) -> bool {
        if !self.open {
            return false;
        }
        let mut restart = false;
        let mut open = self.open;
        egui::Window::new("Graphics").open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.add_space(4.0);
            ui.label("Which of Windows' graphics systems NTSCRT draws with.");
            ui.label(egui::RichText::new("Leave it on Automatic unless the preview stays black, or NTSCRT closes or restarts by itself. Then try another.").weak());
            ui.add_space(8.0);
            let mut choice = self.chosen;
            ui.radio_value(&mut choice, None, "Automatic (recommended)");
            for (id, name) in BACKENDS {
                // Listed unless it is known not to be here (and one named
                // in the file stays listed whatever is known).
                let missing = id != "software" && self.available.as_ref().is_some_and(|a| !a.contains(&id));
                if id == "software" && !cfg!(windows) { continue; }
                if !missing || self.chosen == Some(id) {
                    let label = if missing { format!("{name} (not found on this PC)") } else { name.to_string() };
                    ui.radio_value(&mut choice, Some(id), label);
                }
            }
            if choice != self.chosen {
                self.choose(choice);
            }
            ui.add_space(8.0);
            if recover::automatic_software() {
                ui.label("Automatic uses software on this Intel UHD driver because system freezes were reported. Hardware choices can reintroduce the risk.");
            }
            ui.label(egui::RichText::new(format!("In use now: {in_use}")).weak());
            // Chosen, in force since launch, and still not what is drawing:
            // it couldn't be used here (no such adapter, or it failed the
            // engine's self-test) and NTSCRT fell back. Say so.
            if let Some((id, name)) = BACKENDS.iter().find(|b| Some(b.0) == self.chosen && self.chosen == self.at_launch) {
                let tag = match *id {
                    "dx12" | "software" => "(Dx12",
                    "vulkan" => "(Vulkan",
                    _ => "(Gl",
                };
                if in_use.contains('(') && !in_use.contains(tag) {
                    ui.label(egui::RichText::new(format!("{name} couldn't be used here, so NTSCRT fell back to this.")).weak());
                }
            }
            if self.automatic && self.chosen == self.at_launch {
                ui.label(egui::RichText::new("NTSCRT chose this after a graphics failure.").weak());
            }
            if let Some(e) = &self.error {
                ui.colored_label(egui::Color32::LIGHT_RED, e);
            }
            if self.chosen != self.at_launch {
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(2.0);
                ui.label("This takes effect when NTSCRT starts again.");
                ui.horizontal(|ui| {
                    if ui.add_enabled(busy.is_none(), egui::Button::new("Restart now")).on_hover_text("Your picture and look come back as they are.").clicked() {
                        restart = true;
                    }
                    if let Some(why) = busy {
                        ui.weak(why);
                    }
                });
            }
            ui.add_space(4.0);
        });
        self.open = open;
        restart
    }
}
