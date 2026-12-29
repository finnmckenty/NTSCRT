//! Getting to a window on a PC where a graphics system takes the whole
//! process down on the way.
//!
//! Issue #16 (0.30.2): "opening and then immediately closing before window
//! pops up… it doesnt launch unless i use command prompt to launch with
//! something like dx12". No message, no crash log: not a panic, then, but
//! the process killed inside a graphics driver while it was being started
//! (an access violation in a Vulkan driver or one of the layers other
//! programs hook into it is the usual way), which nothing inside the process
//! can catch or report.
//!
//! So the app is started by itself. The program the user opens (the
//! watcher) draws nothing: it starts the real app as a child and waits until
//! the child says it is up — its window drawn and the effects' engine made
//! and tested — or dies first. A child that dies first is started again with
//! one graphics system only: DirectX 12, then OpenGL, then Vulkan (a
//! restriction, not a preference: the others are never loaded). The first
//! that gets up is written to graphics.txt, so the next start goes straight
//! to it, and the window says what happened. If none does, the watcher says
//! so. Once the child is up the watcher exits.
//!
//! Off under the scripted hooks (they want one process and its exit code)
//! unless NTSCRT_WATCHDOG=1; never with NTSCRT_WATCHDOG=0; Windows only
//! otherwise. NTSCRT_TEST_ABORT=<window|engine>:<mode+mode…> kills the
//! process at that point under those modes, as a driver would (the VM's
//! drivers don't): e.g. `window:auto+dx12`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::recover;

/// What a failed start is tried with next, in this order.
pub const FALLBACKS: [&str; 3] = ["dx12", "gl", "vulkan"];
/// How long the watcher waits for a child that neither gets up nor dies
/// (shaders compiling on a slow PC): after this it leaves it to it.
const WATCH_FOR: Duration = Duration::from_secs(120);
/// The window opened but this replacement couldn't run the effects.
const NO_EFFECTS: i32 = 73;

/// This run is a watched child that hasn't said it is up yet.
static STARTING: AtomicBool = AtomicBool::new(false);

/// The graphics system this run is held to (None: Automatic, all of them):
/// the watcher's word, else graphics.txt.
pub fn mode() -> Option<&'static str> {
    let chosen = match std::env::var("NTSCRT_GRAPHICS_MODE") {
        Ok(m) => recover::parse_preference(&m),
        Err(_) => recover::preferred_backend(),
    };
    chosen.or_else(|| recover::automatic_software().then_some("software"))
}

/// The next graphics system to try after those in `tried` have failed.
pub fn next_mode(tried: &[Option<&'static str>]) -> Option<&'static str> {
    FALLBACKS.iter().copied().find(|m| !tried.contains(&Some(*m)))
}

/// Only an automatic replacement may give up a working window to try
/// another backend. A normal start keeps the no-device explanation.
fn fallback(mode: Option<&'static str>, tried: &[Option<&'static str>], failed: &[&'static str]) -> (Option<&'static str>, bool) {
    if mode == Some("software") {
        // Do not restart on unsafe hardware merely because WARP failed.
        return (None, false);
    }
    let mut excluded = tried.to_vec();
    excluded.push(mode);
    excluded.extend(failed.iter().copied().map(Some));
    let next = next_mode(&excluded);
    let retry_no_device = mode.is_some() && next.is_some() && (!tried.is_empty() || !failed.is_empty());
    (next, retry_no_device)
}

fn name(mode: Option<&str>) -> &'static str {
    match mode {
        Some("dx12") => "DirectX 12",
        Some("software") => "Software (DirectX WARP)",
        Some("vulkan") => "Vulkan",
        Some("gl") => "OpenGL",
        _ => "Automatic",
    }
}

fn watching() -> bool {
    if std::env::var_os("NTSCRT_CHILD").is_some() {
        return false;
    }
    match std::env::var("NTSCRT_WATCHDOG").as_deref() {
        Ok("1") => true,
        Ok(_) => false,
        Err(_) => cfg!(windows) && !["NTSCRT_NO_ALERTS", "NTSCRT_UI_SNAPSHOT", "NTSCRT_EXPORT", "NTSCRT_SCREEN_LOOP_RENDER", "NTSCRT_CONNECT_SELFTEST"].iter().any(|k| std::env::var_os(k).is_some()),
    }
}

/// The watcher's part. Some(exit code) when this process was the watcher
/// and is done; None when this process is to be the app itself.
pub fn watch() -> Option<i32> {
    if !watching() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let dir = crate::crash::log_path().parent().map(PathBuf::from)?;
    let marker = dir.join(format!("starting-{}.txt", std::process::id()));
    let chosen = mode();
    let failed = recover::failed_backends();
    let mut mode = chosen;
    let mut tried: Vec<Option<&'static str>> = Vec::new();
    let mut window_only = None;
    loop {
        let _ = std::fs::create_dir_all(&dir);
        if std::fs::write(&marker, mode.unwrap_or("auto")).is_err() {
            // Nowhere to keep the marker: be the app, unwatched, as before.
            return None;
        }
        let mut child = std::process::Command::new(&exe);
        child.args(std::env::args_os().skip(1)).env("NTSCRT_CHILD", "1").env("NTSCRT_STARTING", &marker).env("NTSCRT_GRAPHICS_MODE", mode.unwrap_or("auto"));
        let (next, retry_no_device) = fallback(mode, &tried, &failed);
        if retry_no_device {
            child.env("NTSCRT_RETRY_NO_DEVICE", "1");
        } else {
            child.env_remove("NTSCRT_RETRY_NO_DEVICE");
        }
        match tried.first() {
            // What it couldn't start with, for the window to say.
            Some(first) => child.env("NTSCRT_GRAPHICS_FELL_BACK", first.unwrap_or("auto")),
            None => child.env_remove("NTSCRT_GRAPHICS_FELL_BACK"),
        };
        let Ok(mut child) = child.spawn() else {
            let _ = std::fs::remove_file(&marker);
            return None;
        };
        let began = Instant::now();
        let status = loop {
            if let Ok(Some(status)) = child.try_wait() {
                break status;
            }
            // Up (it removed the marker), or still on its way after a long
            // while: either way it is on its own from here.
            if !marker.exists() {
                return Some(0);
            }
            if began.elapsed() > WATCH_FOR {
                let _ = std::fs::remove_file(&marker);
                return Some(0);
            }
            std::thread::sleep(Duration::from_millis(150));
        };
        let code = status.code().unwrap_or(1);
        // It got up and then ended, or was closed before it was up: its own
        // business.
        if !marker.exists() || code == 0 {
            let _ = std::fs::remove_file(&marker);
            recover::finish_takeover();
            return Some(code);
        }
        tried.push(mode);
        if retry_no_device && code == NO_EFFECTS {
            window_only = mode;
        }
        // If the remaining drivers couldn't even open a window, go back
        // once to one that could, to show the usual no-device guidance.
        let next = next.or_else(|| window_only.take());
        crate::crash::log(&format!(
            "NTSCRT ended before its window was up, on {} (exit code {code:#x}): {}",
            name(mode),
            next.map_or("nothing left to try".to_string(), |n| format!("starting again on {} only", name(Some(n))))
        ));
        match next {
            Some(n) => mode = Some(n),
            None => {
                let _ = std::fs::remove_file(&marker);
                recover::finish_takeover();
                let list: Vec<&str> = tried.iter().map(|m| name(*m)).collect();
                crate::crash::alert(&format!(
                    "NTSCRT couldn't start on this PC.\n\nIt closed before its window opened with each graphics system it tried ({}). Updating the graphics driver is the most likely fix.\n\nThe details are in:\n{}\n\nPlease send that file with a bug report: github.com/finnmckenty/NTSCRT/issues",
                    list.join(", "),
                    crate::crash::log_path().display()
                ));
                return Some(code);
            }
        }
    }
}

/// The child's part, first thing: it is being watched until `up`.
pub fn begin() {
    STARTING.store(std::env::var_os("NTSCRT_STARTING").is_some(), Ordering::Relaxed);
}

/// A watched child not yet up: a failure now is the watcher's to handle
/// (start again another way), not one to stop and tell the user about.
pub fn starting() -> bool {
    STARTING.load(Ordering::Relaxed)
}

/// The window is drawn and the engine made: tell the watcher (once). When
/// this start was a fallback, the graphics system that worked is kept for
/// next time, and what to tell the user comes back.
pub fn up(engine_worked: bool) -> Option<String> {
    if !STARTING.swap(false, Ordering::Relaxed) {
        return None;
    }
    if let Some(marker) = std::env::var_os("NTSCRT_STARTING") {
        if !engine_worked && std::env::var_os("NTSCRT_RETRY_NO_DEVICE").is_some() && std::path::Path::new(&marker).exists() {
            // Leave both marker and recovery snapshot for the next child.
            std::process::exit(NO_EFFECTS);
        }
        let _ = std::fs::remove_file(marker);
        recover::finish_takeover();
    }
    // A working window alone doesn't prove that this choice can draw
    // effects. Recovery also waits for the first successful preview.
    if !engine_worked || recover::recovery_backend().is_some() {
        return None;
    }
    let from = std::env::var("NTSCRT_GRAPHICS_FELL_BACK").ok()?;
    let now = mode()?;
    recover::keep_fallback(now, recover::parse_preference(&from));
    Some(format!(
        "NTSCRT couldn't start with {} on this PC, so it now uses {} (Help > Graphics… to change it).",
        match recover::parse_preference(&from) {
            None => "its usual graphics setting".to_string(),
            m => name(m).to_string(),
        },
        name(Some(now))
    ))
}

/// NTSCRT_TEST_ABORT=<window|engine>:<mode+mode…>: end the process here as a
/// crash inside a driver would, when this run's mode is one of those.
pub fn test_abort(phase: &str) {
    let Ok(spec) = std::env::var("NTSCRT_TEST_ABORT") else { return };
    let Some((at, modes)) = spec.split_once(':') else { return };
    let mine = mode().unwrap_or("auto");
    if at == phase && modes.split('+').any(|m| m == mine) {
        std::process::abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_replacements_with_an_untried_backend_retry_a_missing_engine() {
        assert_eq!(fallback(None, &[], &[]), (Some("dx12"), false));
        assert_eq!(fallback(Some("software"), &[], &[]), (None, false));
        assert_eq!(fallback(Some("gl"), &[], &[]), (Some("dx12"), false));
        assert_eq!(fallback(Some("gl"), &[], &["dx12"]), (Some("vulkan"), true));
        assert_eq!(fallback(Some("dx12"), &[None], &[]), (Some("gl"), true));
        assert_eq!(fallback(Some("vulkan"), &[Some("gl")], &["dx12"]), (None, false));
        assert_eq!(fallback(Some("gl"), &[Some("gl"), Some("vulkan")], &["dx12"]), (None, false));
    }

    #[test]
    fn a_failed_start_goes_to_directx_then_opengl_then_vulkan_then_stops() {
        assert_eq!(next_mode(&[None]), Some("dx12"));
        assert_eq!(next_mode(&[None, Some("dx12")]), Some("gl"));
        assert_eq!(next_mode(&[None, Some("dx12"), Some("gl")]), Some("vulkan"));
        assert_eq!(next_mode(&[None, Some("dx12"), Some("gl"), Some("vulkan")]), None);
        // One chosen by hand that fails is not tried again.
        assert_eq!(next_mode(&[Some("dx12")]), Some("gl"));
        assert_eq!(next_mode(&[Some("vulkan")]), Some("dx12"));
    }
}
