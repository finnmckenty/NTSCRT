//! What the app does about the *window's* graphics device failing.
//!
//! The window (egui, on its own wgpu device) and the engine (its own device,
//! on the render thread) fail differently. The engine can be thrown away and
//! made again in place (worker.rs). The window can't: egui's renderer has no
//! way back from a lost device — its next frame panics ("Failed to create
//! staging buffer for index data", egui-wgpu's renderer.rs:1033, the report
//! of 2026-11-30 from an RTX 2050 laptop on 0.30.1: wgpu says nothing when a
//! write is refused for a lost device, and egui panics on the refusal).
//!
//! So:
//! - Errors the window's device reports are written to the log rather than
//!   panicked on (wgpu's default): a texture it won't make is a blank
//!   picture and a line in the log, not the app closing.
//! - When the device is lost, the reason is written down as it is said (the
//!   panic that follows says nothing of it).
//! - The app then starts itself again with the picture and the look it had
//!   (`relaunch`), instead of only showing a message and closing. If the
//!   device is lost again within minutes, the next start has the window and
//!   the effects on the other of Windows' two graphics interfaces (Vulkan
//!   ↔ DirectX 12), and says so in `graphics.txt` beside the log, which
//!   every later start reads. A third loss is the message and the end.
//!
//! None of this could be tried on real hardware losing a real device: the
//! losses were staged (NTSCRT_TEST_PANIC=window-lost), in the VM.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ntscrt_engine::serde_json;
use std::sync::Mutex;

/// What a restart needs: kept up to date by the window (`App::remember`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub source: Option<PathBuf>,
    /// The look, as Save writes it.
    pub look: String,
    pub look_name: Option<String>,
}

static SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
/// Why the window's device was lost, once it has been.
static LOST: Mutex<Option<String>> = Mutex::new(None);
/// The window's backend ("vulkan", "dx12", "gl").
static BACKEND: Mutex<Option<String>> = Mutex::new(None);
static ERRORS: AtomicUsize = AtomicUsize::new(0);

/// Losses this close together are one fault, not two.
const STREAK_SECONDS: u64 = 300;
/// The line that marks a graphics.txt the app wrote itself.
const AUTOMATIC: &str = "# set by NTSCRT";

fn dir() -> PathBuf {
    crate::crash::log_path().parent().map(PathBuf::from).unwrap_or_default()
}

pub fn graphics_path() -> PathBuf {
    dir().join("graphics.txt")
}

fn recovery_path() -> PathBuf {
    dir().join("recovery.json")
}

/// The backend a graphics.txt asks for: the first word of its first line
/// that isn't a comment.
pub fn parse_preference(text: &str) -> Option<&'static str> {
    let word = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'))?.split_whitespace().next()?.to_ascii_lowercase();
    match word.as_str() {
        "dx12" | "directx" | "directx12" | "d3d12" => Some("dx12"),
        "vulkan" | "vk" => Some("vulkan"),
        "gl" | "opengl" => Some("gl"),
        _ => None,
    }
}

/// The backend to try first for the window and the effects, when
/// graphics.txt names one (by hand, or by `relaunch`).
pub fn preferred_backend() -> Option<&'static str> {
    parse_preference(&std::fs::read_to_string(graphics_path()).ok()?)
}

/// The window's device is up: note what it is, and listen to it.
pub fn watch_window(state: &eframe::egui_wgpu::RenderState) {
    let info = state.adapter.get_info();
    crate::crash::note("window gpu", format!("{} ({:?}, {:?}, driver {} {})", info.name, info.backend, info.device_type, info.driver, info.driver_info));
    if let Ok(mut b) = BACKEND.lock() {
        *b = match info.backend {
            eframe::wgpu::Backend::Vulkan => Some("vulkan".into()),
            eframe::wgpu::Backend::Dx12 => Some("dx12".into()),
            eframe::wgpu::Backend::Gl => Some("gl".into()),
            _ => None,
        };
    }
    state.device.on_uncaptured_error(std::sync::Arc::new(|e: eframe::wgpu::Error| {
        // (The first few: a texture that wasn't made fails again each frame.)
        if ERRORS.fetch_add(1, Ordering::Relaxed) < 5 {
            crate::crash::log(&format!("the window's graphics device reported an error (the app carries on):\n{e}"));
        }
    }));
    state.device.set_device_lost_callback(|reason, message| {
        let why = format!("{reason:?}: {}", if message.trim().is_empty() { "no reason given" } else { message.trim() });
        if let Ok(mut lost) = LOST.lock() {
            if lost.is_none() {
                crate::crash::log(&format!("the window's graphics device was lost: {why}"));
                *lost = Some(why);
            }
        }
    });
}

/// Each graphics card's memory as Windows counts it, for the crash log:
/// what it has, and what this app holds of what Windows will let it hold
/// (whichever of DirectX 12, Vulkan and OpenGL the app draws with: Windows
/// counts them together). A card short of memory is one way to lose a
/// device, and nothing in the log said how much there was.
pub fn video_memory() -> Option<String> {
    #[cfg(windows)]
    unsafe {
        use windows::core::Interface;
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
        };
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut cards = Vec::new();
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let name = String::from_utf16_lossy(&desc.Description);
            let mut card = format!("{}: {} MB", name.trim_end_matches('\0').trim(), desc.DedicatedVideoMemory >> 20);
            if let Ok(adapter) = adapter.cast::<IDXGIAdapter3>() {
                let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                if adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info).is_ok() {
                    card.push_str(&format!(", this app {} of {} MB allowed", info.CurrentUsage >> 20, info.Budget >> 20));
                }
            }
            cards.push(card);
        }
        return (!cards.is_empty()).then(|| cards.join("; "));
    }
    #[cfg(not(windows))]
    None
}

/// Why the window's device was lost, if it has been.
pub fn window_lost() -> Option<String> {
    LOST.lock().ok().and_then(|l| l.clone())
}

pub fn remember(snapshot: Snapshot) {
    if let Ok(mut s) = SNAPSHOT.lock() {
        *s = Some(snapshot);
    }
}

/// What the last run left for this one, when this is a restart after a
/// graphics failure: the picture and look to open, and what to tell the
/// user.
pub fn take_over() -> Option<(Snapshot, String)> {
    let (count, _) = streak()?;
    let text = std::fs::read_to_string(recovery_path()).ok();
    let _ = std::fs::remove_file(recovery_path());
    let snapshot = text
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|v| Snapshot {
            source: v.get("source").and_then(|s| s.as_str()).map(PathBuf::from),
            look: v.get("look").map(|l| l.to_string()).unwrap_or_default(),
            look_name: v.get("look_name").and_then(|s| s.as_str()).map(String::from),
        })
        .unwrap_or_default();
    let mut notice = "NTSCRT started again after its graphics device was lost.".to_string();
    if count >= 2 {
        if let Some(b) = preferred_backend() {
            notice.push_str(&format!(" It happened twice, so it now tries {} first (graphics.txt, beside crash.log).", name_of(b)));
        }
    }
    Some((snapshot, notice))
}

fn name_of(backend: &str) -> &'static str {
    match backend {
        "dx12" => "DirectX 12",
        "vulkan" => "Vulkan",
        _ => "OpenGL",
    }
}

/// NTSCRT_RECOVERY=<restarts so far>,<when the first was, unix seconds>.
fn streak() -> Option<(u32, u64)> {
    let v = std::env::var("NTSCRT_RECOVERY").ok()?;
    let (count, first) = v.split_once(',')?;
    Some((count.trim().parse().ok()?, first.trim().parse().ok()?))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// Start again as it was.
    Again,
    /// Start again on this backend.
    Other(&'static str),
    /// Enough: say so and close.
    GiveUp,
}

/// What to do about a lost window device: the step, and the streak the next
/// run is told of. `streak`: this run's (None when it wasn't a restart).
pub fn next_step(streak: Option<(u32, u64)>, now: u64, backend: Option<&str>) -> (Step, (u32, u64)) {
    match streak {
        Some((count, first)) if now.saturating_sub(first) <= STREAK_SECONDS => match (count, backend) {
            (0, _) => (Step::Again, (1, first)),
            (1, Some("vulkan")) => (Step::Other("dx12"), (2, first)),
            (1, Some("dx12")) => (Step::Other("vulkan"), (2, first)),
            _ => (Step::GiveUp, (count, first)),
        },
        _ => (Step::Again, (1, now)),
    }
}

/// Whether the app restarts itself: not under the scripted hooks (which
/// want one run and its exit code) unless NTSCRT_RELAUNCH=1 asks; never
/// with NTSCRT_RELAUNCH=0.
fn enabled() -> bool {
    match std::env::var("NTSCRT_RELAUNCH").as_deref() {
        Ok("1") => true,
        Ok(_) => false,
        Err(_) => !["NTSCRT_NO_ALERTS", "NTSCRT_UI_SNAPSHOT", "NTSCRT_EXPORT", "NTSCRT_SCREEN_LOOP_RENDER", "NTSCRT_CONNECT_SELFTEST"].iter().any(|k| std::env::var_os(k).is_some()),
    }
}

/// The window's device is gone and the app is about to close: start it
/// again with what it had. False when it shouldn't or couldn't (the caller
/// then says what happened, as before).
pub fn relaunch() -> bool {
    if !enabled() {
        return false;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let backend = BACKEND.lock().ok().and_then(|b| b.clone());
    let (step, (count, first)) = next_step(streak(), now, backend.as_deref());
    match step {
        Step::GiveUp => {
            // The other backend was no better: leave no trace of the try.
            if std::fs::read_to_string(graphics_path()).is_ok_and(|t| t.contains(AUTOMATIC)) {
                let _ = std::fs::remove_file(graphics_path());
            }
            crate::crash::log("the window's graphics device keeps being lost: not starting again");
            return false;
        }
        Step::Other(b) => {
            let text = format!(
                "{b}\n{AUTOMATIC} (unix time {now}): the graphics device was lost twice in a row on {}, so NTSCRT\n# now tries {} first. Delete this file to go back. The first line can be: dx12, vulkan or gl.\n",
                backend.as_deref().map_or("the default", name_of),
                name_of(b)
            );
            let _ = std::fs::create_dir_all(dir());
            if std::fs::write(graphics_path(), text).is_err() {
                return false;
            }
            crate::crash::log(&format!("the window's graphics device was lost again: starting again on {}", name_of(b)));
        }
        Step::Again => crate::crash::log("starting again after the window's graphics device was lost"),
    }
    if let Some(s) = SNAPSHOT.lock().ok().and_then(|s| s.clone()) {
        let look: serde_json::Value = serde_json::from_str(&s.look).unwrap_or(serde_json::Value::Null);
        let v = serde_json::json!({ "source": s.source.as_ref().map(|p| p.to_string_lossy()), "look": look, "look_name": s.look_name });
        let _ = std::fs::create_dir_all(dir());
        let _ = std::fs::write(recovery_path(), v.to_string());
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    // (What it opens comes from the snapshot, not from this run's hooks.)
    std::process::Command::new(exe).env("NTSCRT_RECOVERY", format!("{count},{first}")).env_remove("NTSCRT_SOURCE").env_remove("NTSCRT_LOOK").spawn().is_ok()
}

/// Which adapter the window is drawn with when graphics.txt names a backend:
/// wgpu's own order for high performance (a discrete GPU first, the CPU
/// last), that backend's first within each kind, and only ones that can
/// draw to the window. `kinds`: each adapter's backend and its kind's rank.
pub fn window_adapter(kinds: &[(&str, u8)], usable: &[bool], preferred: &str) -> Option<usize> {
    let mut order: Vec<usize> = (0..kinds.len()).filter(|&i| usable.get(i).copied().unwrap_or(false)).collect();
    order.sort_by_key(|&i| (kinds[i].1, kinds[i].0 != preferred));
    order.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_takes_the_named_backend_on_the_best_kind_of_adapter_that_can_draw() {
        // Vulkan and DirectX 12 on the discrete GPU, DirectX 12 on the
        // integrated one, the CPU.
        let kinds = [("vulkan", 1), ("dx12", 1), ("dx12", 2), ("dx12", 5)];
        assert_eq!(window_adapter(&kinds, &[true; 4], "dx12"), Some(1));
        assert_eq!(window_adapter(&kinds, &[true; 4], "vulkan"), Some(0));
        // A backend that isn't here: the usual choice.
        assert_eq!(window_adapter(&kinds, &[true; 4], "gl"), Some(0));
        // One that can't draw to the window is never chosen.
        assert_eq!(window_adapter(&kinds, &[true, false, true, true], "dx12"), Some(0));
        assert_eq!(window_adapter(&kinds, &[false; 4], "dx12"), None);
    }

    #[test]
    fn the_first_loss_starts_again_the_second_changes_backend_the_third_stops() {
        assert_eq!(next_step(None, 1000, Some("vulkan")), (Step::Again, (1, 1000)));
        assert_eq!(next_step(Some((1, 1000)), 1020, Some("vulkan")), (Step::Other("dx12"), (2, 1000)));
        assert_eq!(next_step(Some((1, 1000)), 1020, Some("dx12")), (Step::Other("vulkan"), (2, 1000)));
        assert_eq!(next_step(Some((2, 1000)), 1040, Some("dx12")).0, Step::GiveUp);
        // OpenGL has no other to go to.
        assert_eq!(next_step(Some((1, 1000)), 1020, Some("gl")).0, Step::GiveUp);
        assert_eq!(next_step(Some((1, 1000)), 1020, None).0, Step::GiveUp);
    }

    #[test]
    fn a_loss_long_after_the_last_is_a_new_one() {
        assert_eq!(next_step(Some((2, 1000)), 1000 + STREAK_SECONDS + 1, Some("dx12")), (Step::Again, (1, 1000 + STREAK_SECONDS + 1)));
        assert_eq!(next_step(Some((1, 1000)), 5000, Some("vulkan")), (Step::Again, (1, 5000)));
    }

    #[test]
    fn graphics_txt_names_a_backend_on_its_first_line() {
        assert_eq!(parse_preference("dx12\n# set by NTSCRT …\n"), Some("dx12"));
        assert_eq!(parse_preference("# a comment\n\n  Vulkan  \n"), Some("vulkan"));
        assert_eq!(parse_preference("opengl"), Some("gl"));
        assert_eq!(parse_preference("fast please"), None);
        assert_eq!(parse_preference(""), None);
    }
}
