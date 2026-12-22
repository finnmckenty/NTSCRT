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
use std::sync::Arc;

use ntscrt_engine::crop::Crop;
use ntscrt_engine::{Image, Settings};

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
    }
    h.finish()
}

impl FrameCache {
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
        self.bytes = 0;
        self.recent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
