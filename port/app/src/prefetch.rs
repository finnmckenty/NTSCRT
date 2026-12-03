//! A clip's frames decoded ahead, in order, on a thread of their own (the
//! Mac's playback producer, for decoding): playback asks for frames a few
//! at a time ahead of the last, and a decoder that seeks for each of those
//! spends most of its time going back to keyframes. Here the thread keeps
//! reading on past the frame last asked for, so the next ones are ready;
//! a jump backward or far ahead seeks once.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use anyhow::{anyhow, Result};
use ntscrt_engine::Image;
use ntscrt_media::{VideoInfo, VideoReader};

/// Frames decoded past the one asked for, at most.
const AHEAD: usize = 12;
/// What the decoded frames kept may come to (those ahead, and the few kept
/// behind): twelve ahead is 133 MB of a 1080p clip, and was 530 MB of a 4K
/// one.
const KEPT_BYTES: usize = 256 << 20;

/// How many frames to decode ahead of a clip this size: as many as fit the
/// budget with the four kept besides, between 2 and `AHEAD`.
pub fn ahead_for(width: u32, height: u32) -> usize {
    let frame = (width as usize * height as usize * 4).max(1);
    (KEPT_BYTES / frame).saturating_sub(4).clamp(2, AHEAD)
}
/// Further than this past what's decoded, seek rather than read on.
const SEEK_PAST: usize = 24;

#[derive(Default)]
struct State {
    /// The frame last asked for.
    want: usize,
    /// Decoded frames, in order.
    ring: VecDeque<(usize, Arc<Image>)>,
    error: Option<String>,
    stop: bool,
}

pub struct Prefetch {
    shared: Arc<(Mutex<State>, Condvar)>,
    thread: Option<JoinHandle<()>>,
    info: VideoInfo,
}

impl Prefetch {
    pub fn open(path: &Path) -> Result<Self> {
        let shared: Arc<(Mutex<State>, Condvar)> = Arc::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let path = path.to_path_buf();
        let s = shared.clone();
        let thread = std::thread::spawn(move || {
            let mut reader = match VideoReader::open(&path) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let info = reader.info();
            let _ = tx.send(Ok(info));
            run(&mut reader, info, &s);
        });
        let info = rx.recv().map_err(|_| anyhow!("the decoder stopped"))??;
        Ok(Self { shared, thread: Some(thread), info })
    }

    pub fn info(&self) -> VideoInfo {
        self.info
    }

    /// Frame `index` (held to the clip), waiting for it if need be.
    pub fn frame(&self, index: usize) -> Result<Arc<Image>> {
        let index = index.min(self.info.total_frames.saturating_sub(1));
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().expect("prefetch");
        st.want = index;
        st.error = None;
        cv.notify_all();
        loop {
            if let Some((_, img)) = st.ring.iter().find(|(n, _)| *n == index) {
                return Ok(img.clone());
            }
            if let Some(e) = st.error.take() {
                return Err(anyhow!(e));
            }
            st = cv.wait(st).expect("prefetch");
        }
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        lock.lock().expect("prefetch").stop = true;
        cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(reader: &mut VideoReader, info: VideoInfo, shared: &(Mutex<State>, Condvar)) {
    let (lock, cv) = shared;
    let last = info.total_frames.saturating_sub(1);
    let ahead = ahead_for(info.width, info.height);
    // The next frame this thread will decode.
    let mut pos: Option<usize> = None;
    loop {
        let next = {
            let mut st = lock.lock().expect("prefetch");
            loop {
                if st.stop {
                    return;
                }
                let want = st.want;
                // Drop what's behind the one asked for, but keep the newest
                // of those (playback shows it while decoding catches up)
                // and a frame or two before it.
                while st.ring.len() > 3 && st.ring[3].0 <= want {
                    st.ring.pop_front();
                }
                let have = |n: usize| st.ring.iter().any(|(m, _)| *m == n);
                // Off the decoded run (it's contiguous: before its start, or
                // far past its end): start over there.
                let restart = !have(want)
                    && match pos {
                        None => true,
                        Some(p) => want < st.ring.front().map_or(p, |f| f.0) || want > p + SEEK_PAST,
                    };
                if restart {
                    st.ring.clear();
                    pos = Some(want);
                }
                let p = pos.expect("set");
                if p <= (want + ahead).min(last) && st.error.is_none() {
                    break p;
                }
                st = cv.wait(st).expect("prefetch");
            }
        };
        // Decode without holding the lock.
        let decoded = reader.frame(next);
        let mut st = lock.lock().expect("prefetch");
        match decoded {
            Ok(f) => {
                st.ring.push_back((next, Arc::new(Image::new(f.width, f.height, f.rgba))));
                pos = Some(next + 1);
            }
            Err(e) => {
                st.error = Some(format!("{e:#}"));
                pos = None;
            }
        }
        cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_frames_are_read_less_far_ahead() {
        assert_eq!(ahead_for(640, 480), 12);
        assert_eq!(ahead_for(1920, 1080), 12);
        assert_eq!(ahead_for(2560, 1440), 12);
        // 4K: 33 MB a frame, seven in 256 MB, three of them ahead.
        assert_eq!(ahead_for(3840, 2160), 4);
        assert_eq!(ahead_for(7680, 4320), 2);
        assert_eq!(ahead_for(0, 0), 12);
    }
}
