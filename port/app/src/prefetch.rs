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
            run(|i| reader.frame(i), info, &s);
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
            if self.thread.as_ref().is_none_or(|t| t.is_finished()) {
                return Err(anyhow!("the video decoder stopped"));
            }
            st = cv.wait_timeout(st, std::time::Duration::from_secs(1)).expect("prefetch").0;
        }
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(mut decode: impl FnMut(usize) -> Result<ntscrt_media::Frame>, info: VideoInfo, shared: &(Mutex<State>, Condvar)) {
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
                // Leave the failed position unset until the caller has
                // chosen the frame to retry or seek past.
                if st.error.is_some() {
                    st = cv.wait(st).expect("prefetch");
                    continue;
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
                // Decoding *ahead* may have failed while the requested
                // frame is still cached. There is no next position until
                // the next uncached request restarts decoding.
                if let Some(p) = pos {
                    if p <= (want + ahead).min(last) {
                        break p;
                    }
                }
                st = cv.wait(st).expect("prefetch");
            }
        };
        // Decode without holding the lock.
        let decoded = decode(next);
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

    impl Prefetch {
        /// A small clip already decoded, for playback scheduling tests.
        pub(crate) fn synthetic(total_frames: usize) -> Self {
            let info = VideoInfo { width: 1, height: 1, fps: 30.0, fps_rational: (30, 1), total_frames, duration: total_frames as f64 / 30.0, rotation: 0 };
            let ring = (0..total_frames).map(|n| (n, Arc::new(Image::new(1, 1, vec![n as u8; 4])))).collect();
            let shared = Arc::new((Mutex::new(State { ring, ..Default::default() }), Condvar::new()));
            Self { info, shared, thread: None }
        }
    }

    #[test]
    fn a_bad_future_frame_does_not_kill_the_decoder_or_lose_the_current_picture() {
        let info = VideoInfo { width: 1, height: 1, fps: 3.0, fps_rational: (3, 1), total_frames: 3, duration: 1.0, rotation: 0 };
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let s = shared.clone();
        let thread = std::thread::spawn(move || {
            run(|index| {
                if index == 1 {
                    anyhow::bail!("broken frame");
                }
                Ok(ntscrt_media::Frame { index, width: 1, height: 1, rgba: vec![index as u8; 4] })
            }, info, &s);
        });
        let reader = Prefetch { info, shared, thread: Some(thread) };
        let (lock, cv) = &*reader.shared;
        let (st, _) = cv.wait_timeout_while(lock.lock().unwrap(), std::time::Duration::from_secs(3), |s| s.error.is_none()).unwrap();
        assert!(st.error.is_some());
        drop(st);
        assert_eq!(reader.frame(0).unwrap().rgba[0], 0);
        assert_eq!(reader.frame(1).err().unwrap().to_string(), "broken frame");
        assert_eq!(reader.frame(2).unwrap().rgba[0], 2);
    }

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
