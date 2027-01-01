//! What happens when something in the app fails where nobody is looking.
//!
//! The Windows build has no console (`windows_subsystem = "windows"`), so a
//! panic used to leave no trace: on the preview's thread it left a black
//! preview and a window that carried on as if nothing had happened; on the
//! window's thread the app closed without a word; a window that couldn't
//! start was a click on the icon and nothing (issues #10 to #14, 0.30.0).
//!
//! Now every panic is written to a log the user can send
//! (`%LOCALAPPDATA%\NTSCRT\crash.log`), the thread that failed can say why
//! (`last`), and a failure of the window's own thread, or of the window to
//! start at all, shows a message first.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// The last panic's one-line description, for the thread that caught it.
static LAST: Mutex<Option<String>> = Mutex::new(None);
/// What the log says of this run: the version, and the graphics adapter once
/// it is known.
static CONTEXT: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

/// What the graphics libraries (wgpu, its backends, egui's renderer) said
/// at warning level or above lately, each with how many times in a row.
/// They say it through `log`, which nothing was listening to: the driver's
/// own reason for an error or a lost device ended there, unheard. The next
/// entry in the crash log carries them.
static RECENT: Mutex<std::collections::VecDeque<(String, u32)>> = Mutex::new(std::collections::VecDeque::new());
/// How many are kept.
const RECENT_KEPT: usize = 24;

struct Recent;

impl log::Log for Recent {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut line = format!("{} {}: {}", record.level(), record.target(), record.args()).replace('\n', " ");
        if line.len() > 400 {
            let cut = (0..=400).rev().find(|&i| line.is_char_boundary(i)).unwrap_or(0);
            line.truncate(cut);
            line.push('…');
        }
        if let Ok(mut recent) = RECENT.lock() {
            match recent.back_mut() {
                Some((last, times)) if *last == line => *times += 1,
                _ => {
                    if recent.len() == RECENT_KEPT {
                        recent.pop_front();
                    }
                    recent.push_back((line, 1));
                }
            }
        }
    }

    fn flush(&self) {}
}

static RECENT_LOGGER: Recent = Recent;

/// Listen to what the graphics libraries say (see `RECENT`).
pub fn listen() {
    if log::set_logger(&RECENT_LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

/// Where the log is kept.
pub fn log_path() -> PathBuf {
    let dir = std::env::var_os("NTSCRT_CRASH_DIR")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("NTSCRT");
    dir.join("crash.log")
}

/// Note something worth knowing about this run in any later log entry.
pub fn note(key: &'static str, value: impl Into<String>) {
    if let Ok(mut c) = CONTEXT.lock() {
        let value = value.into();
        match c.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => c.push((key, value)),
        }
    }
}

/// `note`, and whether that changed what was noted.
pub fn note_changed(key: &'static str, value: &str) -> bool {
    let same = CONTEXT.lock().is_ok_and(|c| c.iter().any(|(k, v)| *k == key && v == value));
    note(key, value);
    !same
}

/// The last panic's description (and forget it).
pub fn take_last() -> Option<String> {
    LAST.lock().ok().and_then(|mut l| l.take())
}

/// A hard reset may leave no panic or device callback (#41). Keep the
/// most recent changes of graphics workload separately from errors. This
/// contains no file paths, look names, pixels or graphics library messages.
pub fn graphics_checkpoint(what: &str) {
    if !cfg!(windows) { return }
    let Some(mut f) = open_log(log_path().with_file_name("graphics.log"), 128 << 10) else { return };
    let _ = writeln!(f, "{} — {what}", context(true));
}

fn open_log(path: PathBuf, limit: u64) -> Option<std::fs::File> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    let mut options = std::fs::OpenOptions::new();
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > limit) {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    options.create(true).open(path).ok()
}

fn context(graphics_only: bool) -> String {
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let context = CONTEXT.lock().map(|c| c.iter()
        .filter(|(k, _)| !graphics_only || matches!(*k, "os" | "memory" | "window gpu" | "gpu" | "video memory" | "held to" | "stages" | "picture" | "integer scale" | "preview work"))
        .map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("; ")).unwrap_or_default();
    format!("[unix {when}] NTSCRT {} ({}); {context}", crate::update::current_version(), std::env::consts::OS)
}

/// Append an entry to the log. Never fails loudly: this runs while things
/// are already going wrong.
pub fn log(what: &str) {
    let Some(mut f) = open_log(log_path(), 1 << 20) else { return };
    // What the graphics libraries said since the last entry.
    let said: Vec<String> = RECENT
        .lock()
        .map(|mut r| r.drain(..).map(|(line, times)| if times > 1 { format!("  {line} (×{times})") } else { format!("  {line}") }).collect())
        .unwrap_or_default();
    let said = if said.is_empty() { String::new() } else { format!("\nthe graphics libraries said, before this:\n{}", said.join("\n")) };
    let _ = writeln!(f, "{}\n{what}{said}\n", context(false));
}

/// A panic's payload as text.
fn payload(info: &std::panic::PanicHookInfo) -> String {
    let p = info.payload();
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "(no message)".into())
}

/// The first line of a panic's message, without the long path to a crate's
/// source: what a status line has room for.
fn brief(message: &str, location: &str) -> String {
    let first = message.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("(no message)");
    // wgpu's validation errors say what failed on the lines after "Caused by:".
    let cause: Vec<&str> = message.lines().map(str::trim).skip_while(|l| *l != "Caused by:").skip(1).take(2).filter(|l| !l.is_empty()).collect();
    let place = location.rsplit(['\\', '/']).next().unwrap_or(location);
    if cause.is_empty() {
        format!("{first} ({place})")
    } else {
        format!("{first}: {} ({place})", cause.join(" "))
    }
}

/// Log every panic, remember it for whoever catches it, and when it is the
/// window's own thread (the app is about to close) say so first.
pub fn install() {
    listen();
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_string();
        let location = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_else(|| "unknown place".into());
        let message = payload(info);
        log(&format!("panic on the {name} thread at {location}:\n{message}"));
        if let Ok(mut last) = LAST.lock() {
            *last = Some(brief(&message, &location));
        }
        before(info);
        // The window's graphics device gone (said by the device itself, or
        // by where the failure is: egui's renderer and wgpu have no way back
        // from it): start again with the picture and the look, where that
        // is on (recover.rs), rather than only say so and close.
        // A watched start that hasn't got as far as a window: the watcher
        // starts it again another way (startup.rs); nothing to say yet.
        if name == "main" && crate::startup::starting() {
            std::process::exit(101);
        }
        let graphics = name == "main" && (crate::recover::window_lost().is_some() || location.contains("egui-wgpu") || location.contains("wgpu-"));
        if graphics && crate::recover::relaunch() {
            std::process::exit(1);
        }
        if name == "main" {
            // (A graphics device that keeps going: there is a setting to try.)
            let hint = if graphics { "\n\nIf this keeps happening, open NTSCRT again and try another setting in Help > Graphics…" } else { "" };
            alert(&format!(
                "NTSCRT ran into a problem and has to close.\n\n{}{hint}\n\nThe details are in:\n{}\n\nPlease send that file with a bug report: github.com/finnmckenty/NTSCRT/issues",
                brief(&message, &location),
                log_path().display()
            ));
        }
    }));
}

/// The window couldn't start (no graphics adapter it can draw with, most
/// likely): log it and say so, where there used to be nothing at all.
pub fn startup_failed(error: &str) {
    log(&format!("the window couldn't start: {error}"));
    alert(&format!(
        "NTSCRT couldn't open its window.\n\n{error}\n\nThis usually means the graphics driver is too old or missing: NTSCRT needs DirectX 12, Vulkan or OpenGL 3.3 to draw its window. Updating the graphics driver may fix it.\n\nThe details are in:\n{}",
        log_path().display()
    ));
}

/// A message box (Windows); elsewhere, and under the scripted hooks, stderr.
pub fn alert(text: &str) {
    eprintln!("{text}");
    if std::env::var_os("NTSCRT_NO_ALERTS").is_some() {
        return;
    }
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        unsafe {
            MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("NTSCRT"), MB_OK | MB_ICONERROR);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A status line gets the message's first line and where it came from,
    /// and for a wgpu validation error what failed.
    #[test]
    fn a_panic_is_described_in_a_line() {
        assert_eq!(
            brief("Could not lock adapter context. This is most-likely a deadlock.", r"C:\Users\x\.cargo\registry\src\index\wgpu-hal-28.0.1\src\gles\device.rs:542"),
            "Could not lock adapter context. This is most-likely a deadlock. (device.rs:542)"
        );
        let wgpu = "wgpu error: Validation Error\n\nCaused by:\n  In Device::create_compute_pipeline, label = 'downscale_nearest'\n    Downlevel flags DownlevelFlags(COMPUTE_SHADERS) are required but not supported on the device.\nThis is not an invalid use";
        assert_eq!(
            brief(wgpu, "wgpu_core.rs:1537"),
            "wgpu error: Validation Error: In Device::create_compute_pipeline, label = 'downscale_nearest' Downlevel flags DownlevelFlags(COMPUTE_SHADERS) are required but not supported on the device. (wgpu_core.rs:1537)"
        );
        assert_eq!(brief("", "a.rs:1"), "(no message) (a.rs:1)");
    }

    /// The log is written where it is asked for, and carries the run's notes.
    #[test]
    fn the_log_is_written_with_its_notes() {
        let dir = std::env::temp_dir().join(format!("ntscrt-crash-test-{}", std::process::id()));
        std::env::set_var("NTSCRT_CRASH_DIR", &dir);
        let _ = std::fs::remove_dir_all(&dir);
        note("gpu", "Test adapter (Gl)");
        // What a graphics library says at warning level is in the next
        // entry (once, with a count when it repeats); what it says below
        // that is not.
        listen();
        log::warn!(target: "wgpu_hal::vulkan", "the device said no");
        log::warn!(target: "wgpu_hal::vulkan", "the device said no");
        log::info!(target: "wgpu_hal::vulkan", "nothing to see");
        log("something failed");
        let text = std::fs::read_to_string(log_path()).unwrap();
        assert!(text.contains("something failed") && text.contains("gpu: Test adapter (Gl)") && text.contains("NTSCRT "), "{text}");
        assert!(text.contains("WARN wgpu_hal::vulkan: the device said no (×2)") && !text.contains("nothing to see"), "{text}");
        log("something else failed");
        let text = std::fs::read_to_string(log_path()).unwrap();
        assert_eq!(text.matches("the device said no").count(), 1, "said once: {text}");
        let _ = std::fs::remove_dir_all(&dir);
        std::env::remove_var("NTSCRT_CRASH_DIR");
    }
}
