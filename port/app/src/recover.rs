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
//!   (`relaunch`). On a confirmed loss in Automatic, try another hardware
//!   backend immediately. Otherwise allow one retry first. Remember a
//!   replacement only after a working preview. A third loss within five
//!   minutes is the message and the end.
//!
//! None of this could be tried on real hardware losing a real device: the
//! losses were staged (NTSCRT_TEST_PANIC=window-lost), in the VM.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ntscrt_engine::serde_json;
use std::sync::Mutex;

/// What a restart needs: kept up to date by the window (`App::remember`).
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub source: Option<PathBuf>,
    /// The look, as Save writes it.
    pub look: String,
    pub look_name: Option<String>,
    // A window setting, independent of the preset. A backend switch
    // must not re-enable the setting the user just turned off (#41).
    pub integer_scale: bool,
}

impl Snapshot {
    fn encode(&self) -> String {
        let look: serde_json::Value = serde_json::from_str(&self.look).unwrap_or(serde_json::Value::Null);
        serde_json::json!({
            "source": self.source.as_ref().map(|p| p.to_string_lossy()),
            "look": look, "look_name": self.look_name, "integer_scale": self.integer_scale
        }).to_string()
    }

    fn decode(text: &str) -> Self {
        let v = serde_json::from_str::<serde_json::Value>(text).unwrap_or_default();
        Self {
            source: v.get("source").and_then(|s| s.as_str()).map(PathBuf::from),
            look: v.get("look").map(|l| l.to_string()).unwrap_or_default(),
            look_name: v.get("look_name").and_then(|s| s.as_str()).map(String::from),
            integer_scale: v.get("integer_scale").and_then(|s| s.as_bool()).unwrap_or(true),
        }
    }
}

static SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
/// Why the window's device was lost, once it has been.
static LOST: Mutex<Option<String>> = Mutex::new(None);
/// The window's backend ("vulkan", "dx12", "gl").
static BACKEND: Mutex<Option<String>> = Mutex::new(None);
static HARDWARE: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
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

fn recovery_path(owner: u32) -> PathBuf {
    dir().join(format!("recovery-{owner}.json"))
}

/// Each restart has its own file, shared by that watcher's children.
/// A previous watcher may still be cleaning up when the next one starts.
fn incoming_snapshot() -> Option<PathBuf> {
    let owner = std::env::var("NTSCRT_SNAPSHOT_OWNER").ok()?.parse::<u32>().ok()?;
    Some(recovery_path(owner))
}

pub fn finish_takeover() {
    if let Some(path) = incoming_snapshot() {
        let _ = std::fs::remove_file(path);
    }
}

/// The backend a graphics.txt asks for: the first word of its first line
/// that isn't a comment.
pub fn parse_preference(text: &str) -> Option<&'static str> {
    let word = text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'))?.split_whitespace().next()?.to_ascii_lowercase();
    match word.as_str() {
        "dx12" | "directx" | "directx12" | "d3d12" => Some("dx12"),
        "software" | "warp" => Some("software"),
        "vulkan" | "vk" => Some("vulkan"),
        "gl" | "opengl" => Some("gl"),
        _ => None,
    }
}

/// The graphics system the window and the effects are held to, when
/// graphics.txt names one (Help > Graphics…, by hand, or the app's own
/// doing after a failed start or device loss).
pub fn preferred_backend() -> Option<&'static str> {
    parse_preference(&std::fs::read_to_string(graphics_path()).ok()?)
}

/// Whether the graphics.txt there is one the app wrote itself.
pub fn preference_is_the_apps_own() -> bool {
    std::fs::read_to_string(graphics_path()).is_ok_and(|t| t.contains(AUTOMATIC))
}

/// A start that failed with `from` (None: Automatic) got up with `now`
/// (startup.rs): keep that, so the next start goes straight to it.
pub fn keep_fallback(now: &str, from: Option<&str>) {
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let text = format!(
        "{now}\n{AUTOMATIC} (unix time {when}): NTSCRT couldn't start with {} on this PC, and could with {}.\n# Help > Graphics… changes it (or delete this file). The first line can be: dx12, vulkan, gl or software.\n",
        from.map_or("its usual setting (Automatic)", name_of),
        name_of(now)
    );
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(graphics_path(), text);
}

/// Write the choice made in Help > Graphics… (None: Automatic, no file).
pub fn set_preference(backend: Option<&str>) -> std::io::Result<()> {
    match backend {
        None => match std::fs::remove_file(graphics_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
        Some(b) => {
            std::fs::create_dir_all(dir())?;
            std::fs::write(graphics_path(), format!("{b}\n# Chosen in Help > Graphics. The first line can be: dx12, vulkan, gl or software. Delete this file for Automatic.\n"))
        }
    }
}

/// The sole reported hardware/driver combination in #41 froze or shut
/// down Windows across graphics APIs. Precaution in Automatic, not a
/// diagnosis of the driver's internal fault. Leave other PCs unchanged.
fn requires_software(cards: &[(u32, u32, Option<u64>)]) -> bool {
    const REPORTED_DRIVER: u64 = (32 << 48) | (101 << 16) | 7095;
    !cards.is_empty() && cards.iter().all(|&(vendor, device, version)| {
        vendor == 0x8086 && device == 0xa721 && version == Some(REPORTED_DRIVER)
    })
}

pub fn automatic_software() -> bool {
    static SAFE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SAFE.get_or_init(|| {
        #[cfg(windows)]
        unsafe {
            use windows::core::Interface;
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIDevice, DXGI_ADAPTER_FLAG_SOFTWARE};
            let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return false };
            let mut cards = Vec::new();
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                i += 1;
                let Ok(desc) = adapter.GetDesc1() else { return false };
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
                    let version = adapter.CheckInterfaceSupport(&IDXGIDevice::IID).ok().map(|v| v as u64);
                    cards.push((desc.VendorId, desc.DeviceId, version));
                }
            }
            return requires_software(&cards);
        }
        #[cfg(not(windows))]
        false
    })
}

fn software_window_index(infos: &[eframe::wgpu::AdapterInfo], compatible: impl Iterator<Item = usize>) -> Option<usize> {
    compatible.into_iter().find(|&i| infos[i].backend == eframe::wgpu::Backend::Dx12 && infos[i].device_type == eframe::wgpu::DeviceType::Cpu)
}

pub fn software_window_adapter(adapters: &[eframe::wgpu::Adapter], surface: Option<&eframe::wgpu::Surface<'_>>) -> Result<eframe::wgpu::Adapter, String> {
    let infos: Vec<_> = adapters.iter().map(|a| a.get_info()).collect();
    software_window_index(&infos, (0..adapters.len()).filter(|&i| surface.is_none_or(|s| adapters[i].is_surface_supported(s))))
        .map(|i| adapters[i].clone())
        .ok_or_else(|| "Software rendering (DirectX WARP) is unavailable. NTSCRT will not retry on hardware in this mode.".to_string())
}

/// Automatic mode. Keep wgpu's power preference and stable ordering among
/// equals, then apply the same Intel UHD exception as the effects engine.
/// Only adapters that can present to the window participate.
pub fn window_adapter(adapters: &[eframe::wgpu::Adapter], surface: Option<&eframe::wgpu::Surface<'_>>, power: eframe::wgpu::PowerPreference) -> Result<eframe::wgpu::Adapter, String> {
    let infos: Vec<_> = adapters.iter().map(|a| a.get_info()).collect();
    let compatible = (0..adapters.len()).filter(|&i| surface.is_none_or(|s| adapters[i].is_surface_supported(s)));
    choose_window(&infos, compatible, power)
        .map(|i| adapters[i].clone())
        .ok_or_else(|| "No graphics adapter can draw to this window.".to_string())
}

fn choose_window(infos: &[eframe::wgpu::AdapterInfo], compatible: impl Iterator<Item = usize>, power: eframe::wgpu::PowerPreference) -> Option<usize> {
    use eframe::wgpu::{Backend, DeviceType, PowerPreference};
    let mut order: Vec<_> = compatible.collect();
    if power != PowerPreference::None {
        order.sort_by_key(|&i| match infos[i].device_type {
            DeviceType::DiscreteGpu => u8::from(power == PowerPreference::LowPower),
            DeviceType::IntegratedGpu => u8::from(power == PowerPreference::HighPerformance),
            DeviceType::Other => 2,
            DeviceType::VirtualGpu => 3,
            DeviceType::Cpu => 4,
        });
    }
    ntscrt_engine::prefer_uhd_dx12(&mut order, |i| {
        let a = &infos[i];
        let backend = match a.backend {
            Backend::Vulkan => ntscrt_engine::Backend::Vulkan,
            Backend::Dx12 => ntscrt_engine::Backend::Dx12,
            _ => return None,
        };
        (a.device_type == DeviceType::IntegratedGpu)
            .then_some(ntscrt_engine::IntegratedGpuInfo { name: &a.name, vendor: a.vendor, device: a.device, backend })
    });
    order.first().copied()
}

/// The backends with a graphics card behind them on this PC (not only
/// Windows' software one), from the adapters the window was offered.
pub fn hardware_backends(state: &eframe::egui_wgpu::RenderState) -> Vec<&'static str> {
    let mut found = Vec::new();
    for adapter in &state.available_adapters {
        let info = adapter.get_info();
        let name = match info.backend {
            eframe::wgpu::Backend::Dx12 => "dx12",
            eframe::wgpu::Backend::Vulkan => "vulkan",
            eframe::wgpu::Backend::Gl => "gl",
            _ => continue,
        };
        if info.device_type != eframe::wgpu::DeviceType::Cpu && !found.contains(&name) {
            found.push(name);
        }
    }
    found
}

/// The window's device is up: note what it is, and listen to it.
pub fn watch_window(state: &eframe::egui_wgpu::RenderState) {
    let info = state.adapter.get_info();
    crate::crash::note("window gpu", format!("{} ({:?}, {:?}, {:04x}:{:04x}, driver {} {})", info.name, info.backend, info.device_type, info.vendor, info.device, info.driver, info.driver_info));
    if crate::startup::mode().is_none() && std::env::var_os("WGPU_BACKEND").is_none() {
        if let Ok(mut list) = HARDWARE.lock() {
            *list = hardware_backends(state);
        }
    }
    if let Ok(mut b) = BACKEND.lock() {
        *b = match info.backend {
            eframe::wgpu::Backend::Vulkan => Some("vulkan".into()),
            eframe::wgpu::Backend::Dx12 if crate::startup::mode() == Some("software") => Some("software".into()),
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
    // Keep only a COM reference to the native device. Capturing the wgpu
    // device in its own callback would keep the whole window device alive.
    #[cfg(windows)]
    let dx = if info.backend == eframe::wgpu::Backend::Dx12 {
        use eframe::wgpu;
        // SAFETY: only query the device, without changing any wgpu state.
        unsafe { state.device.as_hal::<wgpu::hal::api::Dx12>() }.map(|d| d.raw_device().clone())
    } else {
        None
    };
    state.device.set_device_lost_callback(move |reason, message| {
        let why = format!("{reason:?}: {}", if message.trim().is_empty() { "no reason given" } else { message.trim() });
        #[cfg(windows)]
        let why = match dx.as_ref().and_then(|d| unsafe { d.GetDeviceRemovedReason() }.err()) {
            Some(e) => format!("{why}, DirectX says {}", ntscrt_engine::dx12_reason(e.code().0 as u32)),
            None => why,
        };
        if let Ok(mut lost) = LOST.lock() {
            if lost.is_none() {
                crate::crash::log(&format!("the window's graphics device was lost: {why}"));
                *lost = Some(why);
            }
        }
    });
}

/// Keep the DXGI adapters for the lifetime of the window. A thread-local
/// cache releases them under the Windows loader lock at teardown, which
/// can raise exception 0x87A even after a successful DX12 preview.
#[derive(Default)]
pub struct VideoMemory {
    #[cfg(windows)]
    cards: Option<Vec<(String, Option<windows::Win32::Graphics::Dxgi::IDXGIAdapter3>)>>,
}

impl VideoMemory {
    /// Windows counts this process's use across all graphics backends.
    /// Enumerating adapters can wake a sleeping GPU, so only do it once.
    pub fn query(&mut self) -> Option<String> {
        if ntscrt_media::software_only() { return None; }
        #[cfg(windows)]
        unsafe {
            use windows::core::Interface;
            use windows::Win32::Graphics::Dxgi::{
                CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
            };
            let cards = self.cards.get_or_insert_with(|| {
                let mut found = Vec::new();
                let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return found };
                let mut i = 0;
                while let Ok(adapter) = factory.EnumAdapters1(i) {
                    i += 1;
                    let Ok(desc) = adapter.GetDesc1() else { continue };
                    if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                        continue;
                    }
                    let name = String::from_utf16_lossy(&desc.Description);
                    // wgpu may only say "Intel driver". DXGI can also
                    // supply the user-mode driver file version.
                    let version = adapter.CheckInterfaceSupport(&windows::Win32::Graphics::Dxgi::IDXGIDevice::IID).ok()
                        .filter(|&v| v != 0)
                        .map(|v| format!(" (DXGI driver {}.{}.{}.{})", v >> 48, v >> 32 & 65535, v >> 16 & 65535, v & 65535))
                        .unwrap_or_default();
                    found.push((format!("{}{version}: {} MB", name.trim_end_matches('\0').trim(), desc.DedicatedVideoMemory >> 20), adapter.cast::<IDXGIAdapter3>().ok()));
                }
                found
            });
            let said: Vec<String> = cards
                .iter()
                .map(|(card, adapter)| {
                    let mut card = card.clone();
                    if let Some(adapter) = adapter {
                        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                        if adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info).is_ok() {
                            card.push_str(&format!(", this app {} of {} MB allowed", info.CurrentUsage >> 20, info.Budget >> 20));
                        }
                    }
                    card
                })
                .collect();
            (!said.is_empty()).then(|| said.join("; "))
        }
        #[cfg(not(windows))]
        None
    }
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
pub fn take_over() -> Option<(Snapshot, Option<String>)> {
    // A restart the user asked for (Help > Graphics…) says nothing.
    let asked = std::env::var_os("NTSCRT_RESTART").is_some();
    let count = match (streak(), asked) {
        (Some((count, _)), _) => count,
        (None, true) => 0,
        (None, false) => return None,
    };
    let text = incoming_snapshot().and_then(|p| std::fs::read_to_string(p).ok());
    // A driver can still kill this child before the engine starts. Its
    // successor needs the same file until startup::up releases the watcher.
    if !crate::startup::starting() {
        finish_takeover();
    }
    let snapshot = Snapshot::decode(text.as_deref().unwrap_or_default());
    if count == 0 {
        return Some((snapshot, None));
    }
    let mut notice = "NTSCRT started again after its graphics device was lost.".to_string();
    if let Some(b) = recovery_backend() {
        notice.push_str(&format!(" Trying {} (Help > Graphics… to change it).", name_of(b)));
    }
    Some((snapshot, Some(notice)))
}

/// Start the app again with the picture and the look it has (the user's
/// own doing: Help > Graphics…, Restart now). The caller closes this one.
pub fn restart_now() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    spawn_with_snapshot(fresh(exe).env("NTSCRT_RESTART", "1").env_remove("NTSCRT_RECOVERY"))
}

/// The app started over as if by the user: none of this run's own start-up
/// (it may be a watched child held to one graphics system: startup.rs), and
/// what it opens comes from the snapshot, not from this run's hooks.
fn fresh(exe: PathBuf) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    for key in ["NTSCRT_CHILD", "NTSCRT_STARTING", "NTSCRT_GRAPHICS_MODE", "NTSCRT_GRAPHICS_FELL_BACK", "NTSCRT_LOST_GRAPHICS", "NTSCRT_SOURCE", "NTSCRT_LOOK", "NTSCRT_INTEGER_SCALE"] {
        command.env_remove(key);
    }
    command.env_remove("NTSCRT_RETRY_NO_DEVICE").env_remove("NTSCRT_SNAPSHOT_OWNER");
    command
}

/// What the next run opens: the snapshot, where `take_over` looks for it.
fn spawn_with_snapshot(child: &mut std::process::Command) -> bool {
    let owner = std::process::id();
    let path = recovery_path(owner);
    if let Some(s) = SNAPSHOT.lock().ok().and_then(|s| s.clone()) {
        let _ = std::fs::create_dir_all(dir());
        if std::fs::write(&path, s.encode()).is_ok() {
            child.env("NTSCRT_SNAPSHOT_OWNER", owner.to_string());
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    if child.spawn().is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(path);
        false
    }
}

fn name_of(backend: &str) -> &'static str {
    match backend {
        "dx12" => "DirectX 12",
        "software" => "Software (DirectX WARP)",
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

/// Carry failed backends across the process boundary. The startup
/// watchdog must not send a failed recovery straight back to one of them.
pub fn failed_backends() -> Vec<&'static str> {
    std::env::var("NTSCRT_LOST_GRAPHICS").unwrap_or_default().split(',').filter_map(parse_preference).collect()
}

pub fn recovery_backend() -> Option<&'static str> {
    if failed_backends().is_empty() { None } else { crate::startup::mode() }
}

/// The replacement has drawn a picture. Until then graphics.txt still
/// holds the user's original choice, even if the new driver can't start.
pub fn keep_recovery(backend: &str) {
    let text = format!(
        "{backend}\n{AUTOMATIC} after a graphics device loss. Help > Graphics… changes it.\n"
    );
    let _ = std::fs::create_dir_all(dir());
    if let Err(e) = std::fs::write(graphics_path(), text) {
        crate::crash::log(&format!("couldn't save the working graphics setting: {e}"));
    }
}

fn next_step(streak: Option<(u32, u64)>, now: u64, backend: Option<&str>, hardware: &[&str], failed: &[&str], confirmed: bool) -> (Step, (u32, u64)) {
    let (count, first) = streak.filter(|&(_, first)| now.saturating_sub(first) <= STREAK_SECONDS).unwrap_or((0, now));
    if backend == Some("software") || count >= 2 {
        return (Step::GiveUp, (count, first));
    }
    let options = ["dx12", "vulkan", "gl"];
    let untried = |b: &&str| Some(*b) != backend && (count == 0 || !failed.contains(b));
    let other = options.into_iter().filter(untried).find(|b| hardware.contains(b));
    let step = if count == 0 {
        // A panic without a device-lost callback is weaker evidence.
        // A manual preference only enumerates that one backend.
        other.filter(|_| confirmed).map_or(Step::Again, Step::Other)
    } else if backend.is_some() {
        other.or_else(|| options.into_iter().find(untried)).map_or(Step::GiveUp, Step::Other)
    } else {
        Step::GiveUp
    };
    (step, (count + 1, first))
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
    if !enabled() || crate::startup::mode() == Some("software") {
        return false;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let backend = BACKEND.lock().ok().and_then(|b| b.clone());
    let hardware = HARDWARE.lock().map(|v| v.clone()).unwrap_or_default();
    let mut failed = failed_backends();
    let (step, (count, first)) = next_step(streak(), now, backend.as_deref(), &hardware, &failed, window_lost().is_some());
    let Ok(exe) = std::env::current_exe() else { return false };
    let mut child = fresh(exe);
    match step {
        Step::GiveUp => {
            if preference_is_the_apps_own() {
                let _ = std::fs::remove_file(graphics_path());
            }
            crate::crash::log("the window's graphics device keeps being lost: not starting again");
            return false;
        }
        Step::Other(b) => {
            if count == 1 {
                failed.clear();
            }
            if let Some(previous) = backend.as_deref().and_then(parse_preference) {
                failed.push(previous);
            }
            child.env("NTSCRT_GRAPHICS_MODE", b).env("NTSCRT_LOST_GRAPHICS", failed.join(","));
            crate::crash::log(&format!("the window's graphics device was lost: starting again on {}", name_of(b)));
        }
        Step::Again => crate::crash::log("starting again after the window's graphics device was lost"),
    }
    spawn_with_snapshot(child.env("NTSCRT_RECOVERY", format!("{count},{first}")).env_remove("NTSCRT_RESTART"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_keeps_integer_scale_independent_of_the_look() {
        let mut app = crate::App::headless();
        for on in [true, false, true] {
            app.integer_scale = on;
            app.remember_now();
            let saved = app.remembered.as_ref().unwrap();
            assert_eq!(Snapshot::decode(&saved.encode()).integer_scale, on);
        }
        assert!(Snapshot::decode(r#"{"look":{}}"#).integer_scale);
    }

    #[test]
    fn recovery_sees_digital_toggles_before_the_first_preview() {
        let mut app = crate::App::headless();
        let ctx = eframe::egui::Context::default();
        app.remember_now();
        for enabled in [true, false] {
            app.digital_enabled = enabled;
            ctx.run_ui(Default::default(), |ui| app.sidebar_contents(ui)).textures_delta.clear();
            let snapshot = app.remembered.as_ref().unwrap();
            let look = ntscrt_engine::Look::parse(&snapshot.look).unwrap();
            assert_eq!(look.digital.unwrap().0, enabled);
        }
    }

    #[test]
    fn automatic_uses_hardware_dx12_on_uhd_when_it_can_draw_to_the_window() {
        use eframe::wgpu::{AdapterInfo, Backend::*, DeviceType::*, PowerPreference::*};
        let mut vk = AdapterInfo::new(IntegratedGpu, Vulkan);
        vk.name = "Intel(R) UHD Graphics".into();
        vk.vendor = 0x8086;
        vk.device = 0x9bc4;
        let dx = AdapterInfo { backend: Dx12, ..vk.clone() };
        let mut all = [vk, AdapterInfo::new(Cpu, Dx12), dx, AdapterInfo::new(DiscreteGpu, Vulkan)];
        assert_eq!(choose_window(&all, 0..3, HighPerformance), Some(2));
        assert_eq!(choose_window(&all, 0..2, HighPerformance), Some(0)); // only software DX12 can present
        assert_eq!(choose_window(&all, 0..4, HighPerformance), Some(3));
        assert_eq!(choose_window(&all, 0..4, LowPower), Some(2));
        assert_eq!(choose_window(&all, 0..0, HighPerformance), Option::None);
        all[2].device += 1;
        assert_eq!(choose_window(&all, 0..3, HighPerformance), Some(0));
    }

    #[test]
    fn confirmed_loss_switches_to_other_hardware_and_never_bounces_back() {
        let all = ["vulkan", "dx12", "gl"];
        assert_eq!(next_step(None, 1000, Some("vulkan"), &all, &[], true), (Step::Other("dx12"), (1, 1000)));
        assert_eq!(next_step(None, 1000, Some("dx12"), &all, &[], true).0, Step::Other("vulkan"));
        assert_eq!(next_step(None, 1000, Some("vulkan"), &["gl", "vulkan"], &[], true).0, Step::Other("gl"));
        assert_eq!(next_step(Some((1, 1000)), 1020, Some("dx12"), &[], &["vulkan"], true).0, Step::Other("gl"));
        assert_eq!(next_step(Some((2, 1000)), 1040, Some("gl"), &[], &["vulkan", "dx12"], true).0, Step::GiveUp);
    }

    #[test]
    fn one_retry_for_uncertain_loss_or_no_other_hardware_then_a_new_backend() {
        assert_eq!(next_step(None, 1000, Some("vulkan"), &["dx12"], &[], false).0, Step::Again);
        assert_eq!(next_step(None, 1000, Some("gl"), &["gl"], &[], true).0, Step::Again);
        for b in ["vulkan", "gl"] {
            assert_eq!(next_step(Some((1, 1000)), 1020, Some(b), &[], &[], true), (Step::Other("dx12"), (2, 1000)));
        }
        assert_eq!(next_step(Some((1, 1000)), 1020, None, &[], &[], true).0, Step::GiveUp);
        assert_eq!(next_step(Some((2, 1000)), 5000, Some("dx12"), &[], &[], true), (Step::Again, (1, 5000)));
    }

    #[test]
    fn only_reported_driver_without_alternative_hardware_uses_safe_default() {
        let reported = (0x8086, 0xa721, Some((32u64 << 48) | (101 << 16) | 7095));
        assert!(requires_software(&[reported]));
        assert!(!requires_software(&[]));
        assert!(!requires_software(&[(reported.0, reported.1, None)]));
        assert!(!requires_software(&[(reported.0, reported.1, Some(reported.2.unwrap() + 1))]));
        assert!(!requires_software(&[reported, (0x10de, 1, None)]));
    }

    #[test]
    fn software_window_never_selects_hardware_or_other_backend() {
        use eframe::wgpu::{AdapterInfo, Backend::*, DeviceType::*};
        let all = [AdapterInfo::new(IntegratedGpu, Dx12), AdapterInfo::new(Cpu, Vulkan), AdapterInfo::new(Cpu, Dx12)];
        assert_eq!(software_window_index(&all, 0..3), Some(2));
        assert_eq!(software_window_index(&all, 0..2), None);
        assert_eq!(software_window_index(&all, 2..3), Some(2));
        assert_eq!(next_step(None, 1000, Some("software"), &["dx12", "vulkan"], &[], true).0, Step::GiveUp);
    }

    #[test]
    fn graphics_txt_names_a_backend_on_its_first_line() {
        assert_eq!(parse_preference("dx12\n# set by NTSCRT …\n"), Some("dx12"));
        assert_eq!(parse_preference("# a comment\n\n  Vulkan  \n"), Some("vulkan"));
        assert_eq!(parse_preference("opengl"), Some("gl"));
        assert_eq!(parse_preference("software"), Some("software"));
        assert_eq!(parse_preference("warp"), Some("software"));
        assert_eq!(parse_preference("fast please"), None);
        assert_eq!(parse_preference(""), None);
    }
}
