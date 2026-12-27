//! A clip's baked frames (the Mac's ChainInputCache): each frame's chain
//! input with Digital video and NTSC done and the Downscale applied, kept
//! per frame so a clip that has played once plays back, and scrubs, with
//! no decoding or CPU stages at all. Entries are the Downscale's size
//! (about 300 KB at 320 px).
//!
//! Each entry remembers what it was baked with (a stamp); a lookup under
//! another stamp misses. Over the budget, entries baked with anything else
//! go first; when only current ones are left, the rest of the clip streams
//! live (no eviction: a loop that doesn't fit would evict exactly the
//! frames it needs next).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use ntscrt_engine::crop::Crop;
use ntscrt_engine::{AdapterInfo, DownscaleSpec, Engine, Image, NtscSettings, Settings};

/// The budget: a sixteenth of the PC's memory, between 128 MB and 1 GiB —
/// 1 GiB from 16 GB up, 512 MB on an 8 GB PC. (It was 1 GiB whatever the
/// PC, as the Mac's is in effect; a paused clip is baked ahead until the
/// budget is full, so a clip open was 1.2 GB of an 8 GB laptop: issue #14.
/// Past the budget the rest of the clip plays as it did without a cache.)
pub fn capacity_for(physical_memory: Option<u64>) -> usize {
    const MOST: u64 = 1 << 30;
    const LEAST: u64 = 128 << 20;
    physical_memory.map_or(MOST, |p| (p / 16).clamp(LEAST, MOST)) as usize
}

fn capacity() -> usize {
    static CAPACITY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAPACITY.get_or_init(|| capacity_for(physical_memory()))
}

/// The PC's memory, in bytes.
pub fn physical_memory() -> Option<u64> {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() {
            return Some(status.ullTotalPhys);
        }
    }
    None
}

/// What is left of the PC's memory, for the crash log: free of what it has,
/// and what Windows can still promise (memory and page file together:
/// graphics memory counts against it too, so running out of that is an "out
/// of memory" with a graphics card half empty).
pub fn memory_left() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() {
            return Some(format!(
                "this PC: {} MB free of {}, {} MB left with the page file",
                status.ullAvailPhys >> 20,
                status.ullTotalPhys >> 20,
                status.ullAvailPageFile >> 20
            ));
        }
    }
    None
}

#[derive(Default)]
pub struct FrameCache {
    entries: HashMap<usize, (u64, Arc<Image>)>,
    bytes: usize,
    /// The stamps frames were baked under, the latest last.
    recent: Vec<u64>,
    export: Option<Arc<ExportFrames>>,
    complete: Option<(u64, usize)>,
}

/// A read-only view for movie export. One per open clip and graphics
/// device. Weak handles let preview eviction immediately reclaim the
/// pictures, even during an export. Only the current look is advertised.
pub struct ExportFrames {
    path: PathBuf,
    adapter: AdapterInfo,
    inputs: Mutex<Inputs>,
}

#[derive(Default)]
struct Inputs {
    crop: Option<Crop>,
    ntsc: Option<NtscSettings>,
    downscale: Option<DownscaleSpec>,
    frames: HashMap<usize, VerifiedFrame>,
}

#[derive(Clone)]
struct VerifiedFrame {
    size: (u32, u32),
    digest: blake3::Hash,
    baked: Weak<Image>,
}

impl ExportFrames {
    pub fn compatible(&self, path: &Path, engine: &Engine) -> bool {
        engine.raw_readback() && self.path == path && &self.adapter == engine.adapter_info()
    }

    /// A seek can give a different frame than sequential decode, even
    /// under the same frame number. Check the *actual* cropped pixels,
    /// independent of the preview's stamp or the decoder's timestamps.
    pub fn movie_input(&self, frame: usize, crop: Option<Crop>, s: &mut Settings, source: &Image) -> Option<Arc<Image>> {
        let entry = self.inputs.lock().ok()?.candidate(frame, crop, s)?;
        let baked = entry.verify(source)?;
        // movie_frame starts after the CPU stages. This input has also
        // been downscaled, so its first GPU stage should be Glitch.
        s.downscale = None;
        Some(baked)
    }

    fn record(&self, frame: usize, crop: Option<Crop>, s: &Settings, source: &Image, baked: &Arc<Image>) {
        // A GPU-only downscale can cost less than reading all the source
        // pixels on the CPU. Don't add hashing to that preview path.
        if s.digital.is_some() || s.ntsc.is_none() || s.frame != frame + 1 {
            return;
        }
        // Never hold the shared lock while hashing a large picture.
        let entry = VerifiedFrame {
            size: (source.width, source.height),
            digest: blake3::hash(&source.rgba),
            baked: Arc::downgrade(baked),
        };
        if let Ok(mut inputs) = self.inputs.lock() {
            if !inputs.matches(crop, s) {
                *inputs = Inputs { crop, ntsc: s.ntsc.clone(), downscale: s.downscale, frames: HashMap::new() };
            }
            inputs.frames.insert(frame, entry);
        }
    }
}

impl Inputs {
    fn matches(&self, crop: Option<Crop>, s: &Settings) -> bool {
        self.crop == crop && self.ntsc == s.ntsc && self.downscale == s.downscale
    }

    fn candidate(&self, frame: usize, crop: Option<Crop>, s: &Settings) -> Option<VerifiedFrame> {
        if s.digital.is_some() || s.ntsc.is_none() || s.frame != frame + 1 || !self.matches(crop, s) {
            return None;
        }
        self.frames.get(&frame).cloned()
    }
}

impl VerifiedFrame {
    fn verify(self, source: &Image) -> Option<Arc<Image>> {
        let baked = self.baked.upgrade()?;
        (self.size == (source.width, source.height) && self.digest == blake3::hash(&source.rgba)).then_some(baked)
    }
}

/// What a frame's bake depends on, besides the frame: the clip, the crop,
/// and the settings ahead of the Glitch stage (Digital video's per-frame
/// number left out: it's the frame).
pub fn stamp(clip: u64, crop: Option<Crop>, s: &Settings) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    clip.hash(&mut h);
    format!("{crop:?}").hash(&mut h);
    format!("{:?}", s.ntsc).hash(&mut h);
    format!("{:?}", s.downscale).hash(&mut h);
    if let Some(d) = &s.digital {
        format!("{:?} {} {:?} {:?}", d.settings, d.source_fps, d.capture, d.history.as_ref().map(|h| h.0.id)).hash(&mut h);
        d.source.hash(&mut h);
    }
    h.finish()
}

impl FrameCache {
    pub fn open(&mut self, path: PathBuf, engine: &Engine) -> Option<Arc<ExportFrames>> {
        self.clear();
        self.export = engine.raw_readback().then(|| Arc::new(ExportFrames {
            path, adapter: engine.adapter_info().clone(), inputs: Mutex::default(),
        }));
        self.export.clone()
    }

    pub fn insert_bake(&mut self, frame: usize, stamp: u64, image: Image, crop: Option<Crop>, settings: &Settings, engine: &Engine) -> bool {
        if !self.insert(frame, stamp, image) {
            return false;
        }
        if let (Some(export), Some(source)) = (&self.export, engine.source_image()) {
            export.record(frame, crop, settings, source, &self.entries[&frame].1);
        }
        true
    }

    pub fn get(&self, frame: usize, stamp: u64) -> Option<Arc<Image>> {
        self.entries.get(&frame).filter(|e| e.0 == stamp).map(|e| e.1.clone())
    }

    /// The frames held for `stamp`.
    pub fn frames(&self, stamp: u64) -> std::collections::HashSet<usize> {
        self.entries.iter().filter(|(_, e)| e.0 == stamp).map(|(f, _)| *f).collect()
    }

    /// Frames held for `stamp`.
    pub fn count(&self, stamp: u64) -> usize {
        self.entries.values().filter(|e| e.0 == stamp).count()
    }

    /// A complete pass is the only time playback can neglect the
    /// Digital codec's history. Check coverage (not just a count) and
    /// remember it only until the next insertion, eviction or clear.
    pub fn complete(&mut self, stamp: u64, total: usize) -> bool {
        if self.complete == Some((stamp, total)) {
            return true;
        }
        if total == 0 || self.entries.len() < total || !(0..total).all(|f| self.entries.get(&f).is_some_and(|e| e.0 == stamp)) {
            return false;
        }
        self.complete = Some((stamp, total));
        true
    }

    /// Frames baked under other settings than `current` are kept for going
    /// back to them (a control switched off and on again), but only up to a
    /// quarter of the budget: past that the oldest settings' go. (They went
    /// only when the whole budget was full, so a short clip and a few
    /// changes of mind held it several times over.)
    fn trim_stale(&mut self, current: u64) {
        let limit = capacity() / 4;
        loop {
            let stale: usize = self.entries.values().filter(|e| e.0 != current).map(|e| e.1.rgba.len()).sum();
            if stale <= limit {
                return;
            }
            let Some(oldest) = self.recent.iter().copied().find(|s| *s != current) else { return };
            self.recent.retain(|s| *s != oldest);
            let gone: Vec<usize> = self.entries.iter().filter(|(_, e)| e.0 == oldest).map(|(f, _)| *f).collect();
            if gone.is_empty() && !self.recent.iter().any(|s| *s != current) {
                return;
            }
            for f in gone {
                if let Some(e) = self.entries.remove(&f) {
                    self.bytes -= e.1.rgba.len();
                }
            }
        }
    }

    /// False when the budget is spent (nothing stored).
    pub fn insert(&mut self, frame: usize, stamp: u64, image: Image) -> bool {
        self.complete = None;
        if self.recent.last() != Some(&stamp) {
            self.recent.retain(|s| *s != stamp);
            self.recent.push(stamp);
            self.trim_stale(stamp);
        }
        let n = image.rgba.len();
        let old = self.entries.get(&frame).map_or(0, |e| e.1.rgba.len());
        if self.bytes - old + n > capacity() {
            // Make room from entries baked with other settings.
            let stale: Vec<usize> = self.entries.iter().filter(|(_, e)| e.0 != stamp).map(|(f, _)| *f).collect();
            for f in stale {
                if let Some(e) = self.entries.remove(&f) {
                    self.bytes -= e.1.rgba.len();
                }
            }
            let old = self.entries.get(&frame).map_or(0, |e| e.1.rgba.len());
            if self.bytes - old + n > capacity() {
                return false;
            }
        }
        if let Some(e) = self.entries.insert(frame, (stamp, Arc::new(image))) {
            self.bytes -= e.1.rgba.len();
        }
        self.bytes += n;
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.complete = None;
        self.export = None;
        self.bytes = 0;
        self.recent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntscrt_engine::{DigitalFrame, DownscaleMethod, ShaderSpec};

    fn settings() -> Settings {
        Settings {
            ntsc: Some(NtscSettings::Default),
            downscale: Some(DownscaleSpec::for_width(32, (64, 48), DownscaleMethod::Area)),
            shader: None, glitch: None, frame: 4, digital: None,
        }
    }

    fn digital() -> DigitalFrame {
        DigitalFrame {
            frame: 3, source: Some(7), source_fps: 30.0, capture: (32, 24),
            settings: Default::default(), history: None,
        }
    }

    #[test]
    fn movie_inputs_require_matching_pixels_seed_and_every_upstream_setting() {
        let mut source = Image::new(64, 48, vec![4; 64 * 48 * 4]);
        let bake = Arc::new(Image::new(32, 24, vec![6; 32 * 24 * 4]));
        let s = settings();
        let mut inputs = Inputs { crop: None, ntsc: s.ntsc.clone(), downscale: s.downscale, frames: HashMap::new() };
        inputs.frames.insert(3, VerifiedFrame {
            size: (64, 48), digest: blake3::hash(&source.rgba), baked: Arc::downgrade(&bake),
        });
        let candidate = || inputs.candidate(3, None, &s).unwrap();
        assert!(Arc::ptr_eq(&bake, &candidate().verify(&source).unwrap()));
        assert!(inputs.candidate(4, None, &s).is_none());
        assert!(inputs.candidate(3, Some(Crop::new(ntscrt_engine::crop::Ratio::SQUARE)), &s).is_none());
        for changed in [
            Settings { frame: 5, ..s.clone() },
            Settings { ntsc: None, ..s.clone() },
            Settings { digital: Some(digital()), ..s.clone() },
            Settings { downscale: None, ..s.clone() },
            Settings { downscale: Some(DownscaleSpec::for_width(32, (64, 48), DownscaleMethod::Nearest)), ..s.clone() },
        ] {
            assert!(inputs.candidate(3, None, &changed).is_none());
        }
        let downstream = Settings { shader: Some(ShaderSpec { preset: "other".into(), params: vec![] }), ..s.clone() };
        assert!(inputs.candidate(3, None, &downstream).is_some());
        source.rgba[77] ^= 1;
        assert!(candidate().verify(&source).is_none(), "different decoded pixels");
        source.rgba[77] ^= 1;
        let shape = Image::new(48, 64, source.rgba.clone());
        assert!(candidate().verify(&shape).is_none(), "same bytes, different dimensions");
        drop(bake);
        assert!(candidate().verify(&source).is_none(), "eviction must release the bake");
    }

    #[test]
    fn digital_playback_needs_contiguous_current_frames_and_restarts_after_a_miss() {
        let mut cache = FrameCache::default();
        let s = Settings { digital: Some(digital()), ..settings() };
        let current = stamp(1, None, &s);
        let mut changed = s.clone();
        changed.digital.as_mut().unwrap().capture.0 += 1;
        let other = stamp(1, None, &changed);
        let pic = || Image::new(2, 2, vec![7; 16]);
        assert!(!cache.complete(current, 0));
        for f in [0, 1, 3] {
            cache.insert(f, current, pic());
        }
        assert!(!cache.complete(current, 3), "frame 2 is missing");
        cache.insert(2, current, pic());
        assert!(cache.complete(current, 4));
        assert!(crate::producer::playback_settings(&s, cache.complete(current, 4)).digital.is_none());
        assert!(!cache.complete(other, 4));
        assert!(!cache.complete(stamp(2, None, &s), 4));
        cache.insert(2, other, pic());
        assert!(!cache.complete(current, 4));
        assert_eq!(crate::producer::playback_settings(&s, cache.complete(current, 4)), s);
        cache.insert(2, current, pic());
        assert!(cache.complete(current, 4));
        cache.clear();
        assert!(!cache.complete(current, 4));
    }

    #[test]
    fn misses_under_another_stamp_and_makes_room_from_stale_entries() {
        let mut c = FrameCache::default();
        let img = || Image::new(2, 2, vec![0; 16]);
        c.insert(3, 1, img());
        assert!(c.get(3, 1).is_some());
        assert!(c.get(3, 2).is_none());
        c.insert(3, 2, img());
        assert_eq!(c.bytes, 16, "replacing a frame doesn't double count");
        c.clear();
        assert_eq!(c.bytes, 0);
    }

    #[test]
    fn the_budget_is_a_sixteenth_of_the_pcs_memory_within_limits() {
        const GB: u64 = 1 << 30;
        assert_eq!(capacity_for(Some(64 * GB)), 1 << 30);
        assert_eq!(capacity_for(Some(16 * GB)), 1 << 30);
        assert_eq!(capacity_for(Some(8 * GB)), 1 << 29);
        assert_eq!(capacity_for(Some(4 * GB)), 1 << 28);
        assert_eq!(capacity_for(Some(GB)), 128 << 20);
        assert_eq!(capacity_for(None), 1 << 30);
    }

    /// Frames baked under earlier settings stay while they are small, and
    /// the oldest settings' go first once they are not.
    #[test]
    fn frames_of_earlier_settings_are_kept_only_up_to_a_quarter_of_the_budget() {
        let mut c = FrameCache::default();
        let limit = capacity() / 4;
        // Three frames a third of the limit each under settings 1: within it.
        let rows = (limit / 3 / 4096) as u32;
        let big = || Image::new(1024, rows, vec![0; 4096 * rows as usize]);
        for f in 0..3 {
            assert!(c.insert(f, 1, big()));
        }
        // New settings: the old frames are within the limit, and stay.
        assert!(c.insert(10, 2, big()));
        assert_eq!(c.count(1), 3);
        // More under settings 2, then settings 3: now 1 and 2 together are
        // past the limit, and the older (1) goes; 2 is within it and stays.
        assert!(c.insert(11, 2, big()));
        assert!(c.insert(20, 3, big()));
        assert_eq!((c.count(1), c.count(2), c.count(3)), (0, 2, 1));
        assert_eq!(c.bytes, 3 * 4096 * rows as usize);
        // Back to settings 2: its frames are there.
        assert!(c.get(10, 2).is_some());
    }
}
