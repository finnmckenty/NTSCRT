//! Playback's producer (the Mac's PlaybackPipeline): while a clip plays, a
//! thread of its own takes the decoded frames in order, crops them and runs
//! the CPU stages (Digital video, NTSC), a few frames ahead of the one
//! showing, so the render thread only does the GPU part. Done one after the
//! other on the render thread, a frame cost both; overlapped, it costs the
//! slower of the two.
//!
//! The Digital stage's codec carries state from frame to frame, so with it
//! on every frame goes through it in order: a producer a little behind
//! makes frames that show a little late; further behind, it runs only the
//! codec (no NTSC) for frames playback has passed, to catch up. Jumping
//! instead would re-run the codec from a keyframe, reading the frames
//! before it again. Without the stage, a producer that falls behind
//! jumps to the frame playback wants.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use ntscrt_engine::codec::DigitalVideoRenderer;
use ntscrt_engine::crop::Crop;
use ntscrt_engine::{Image, Settings};

use crate::prefetch::Prefetch;

/// Frames made ahead of the one playback wants.
const AHEAD: usize = 3;
/// With Digital video: frames this far behind the one playback wants are
/// still made whole (they show a little late)...
const LAG: usize = 6;
/// ...further behind, up to this, only the codec runs; further still (a
/// seek, or a loop back to the start), the producer jumps.
const JUMP: usize = 90;
/// Catching up, a whole frame after this many codec-only ones.
const UNSEEN_RUN: usize = 3;

/// One frame: the cropped picture, and it through the CPU stages (None
/// when the frame cache already holds it baked).
pub struct Produced {
    pub frame: usize,
    pub clean: Image,
    pub processed: Option<Image>,
}

#[derive(Default)]
struct State {
    /// The frame playback wants now.
    want: usize,
    /// The renderer is blocked in `take` until a frame arrives.
    waiting: bool,
    ready: VecDeque<Produced>,
    error: Option<String>,
    stop: bool,
}

pub struct Producer {
    shared: Arc<(Mutex<State>, Condvar)>,
    /// Gives the Digital stage's codec back when it ends.
    thread: Option<JoinHandle<DigitalVideoRenderer>>,
    /// What it was started with: the stamp of its settings and crop.
    pub stamp: u64,
    pub with_clean: bool,
    total: usize,
}

/// The settings for clip frame `n`: its noise seed and Digital frame.
pub fn settings_for_frame(template: &Settings, n: usize) -> Settings {
    let mut s = template.clone();
    s.frame = n + 1;
    if let Some(d) = s.digital.as_mut() {
        d.frame = n as i64;
    }
    s
}

/// When Compare still needs the originals of a fully cached clip, the
/// producer only decodes them. In particular it must not open another
/// decoder for history or run the codec invisibly behind the preview.
pub fn playback_settings(settings: &Settings, complete: bool) -> Settings {
    let mut template = settings.clone();
    if complete {
        template.digital = None;
    }
    template
}

impl Producer {
    /// Start at frame `from`. `cached`: frames the cache holds baked under
    /// these settings, whose CPU stages can be skipped.
    /// `with_clean`: the cropped picture is wanted even for cached frames
    /// (Compare). `digital`: the Digital stage's codec as the render thread
    /// left it, to carry on from (`finish` gives it back).
    #[allow(clippy::too_many_arguments)]
    pub fn start(reader: Arc<Prefetch>, clip: Option<PathBuf>, template: Settings, crop: Option<Crop>, stamp: u64, from: usize, cached: HashSet<usize>, with_clean: bool, digital: DigitalVideoRenderer) -> Self {
        let total = reader.info().total_frames.max(1);
        let shared: Arc<(Mutex<State>, Condvar)> = Arc::new((Mutex::new(State { want: from % total, ..Default::default() }), Condvar::new()));
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("playback producer".into())
            .spawn(move || {
                let mut digital = digital;
                run(&reader, clip, &template, crop, from, &cached, with_clean, &mut digital, &s);
                digital
            })
            .expect("producer thread");
        Self { shared, thread: Some(thread), stamp, with_clean, total }
    }

    /// The newest frame made up to `want` (older ones are dropped), waiting
    /// for one if there's none yet.
    pub fn take(&self, want: usize) -> anyhow::Result<Produced> {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().expect("producer");
        st.want = want % self.total;
        cv.notify_all();
        let total = self.total;
        loop {
            let want = st.want;
            // On a short loop even a frame just ahead is less than JUMP
            // behind the other way around. Don't drain the lookahead
            // instead of showing the requested frame.
            let i = st.ready.iter().position(|p| p.frame == want)
                .or_else(|| st.ready.iter().rposition(|p| {
                    ahead(p.frame, want, total) > AHEAD && behind(p.frame, want, total) <= JUMP
                }))
                .or_else(|| st.ready.iter().position(|p| ahead(p.frame, want, total) <= AHEAD));
            if let Some(i) = i {
                let p = st.ready.drain(..=i).next_back().expect("one");
                cv.notify_all();
                return Ok(p);
            }
            // Nothing near `want` (it jumped): make room for frames that are.
            st.ready.clear();
            if let Some(e) = st.error.take() {
                cv.notify_all();
                return Err(anyhow::anyhow!(e));
            }
            if self.thread.as_ref().is_none_or(|t| t.is_finished()) {
                return Err(anyhow::anyhow!("the playback producer stopped"));
            }
            st.waiting = true;
            cv.notify_all();
            st = cv.wait_timeout(st, std::time::Duration::from_secs(1)).expect("producer").0;
            st.waiting = false;
        }
    }
}

/// How many frames `n` is before `want`, around a clip of `total` (0 = it).
fn behind(n: usize, want: usize, total: usize) -> usize {
    (want + total - n % total) % total
}

/// How many frames `n` is past `want`, around the clip.
fn ahead(n: usize, want: usize, total: usize) -> usize {
    (n % total + total - want) % total
}

impl Producer {
    /// Stop, and give back the Digital stage's codec.
    pub fn finish(mut self) -> DigitalVideoRenderer {
        self.stop().unwrap_or_default()
    }

    fn stop(&mut self) -> Option<DigitalVideoRenderer> {
        let (lock, cv) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        cv.notify_all();
        self.thread.take().and_then(|t| t.join().ok())
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run(reader: &Prefetch, clip: Option<PathBuf>, template: &Settings, crop: Option<Crop>, from: usize, cached: &HashSet<usize>, with_clean: bool, digital: &mut DigitalVideoRenderer, shared: &(Mutex<State>, Condvar)) {
    let (lock, cv) = shared;
    let total = reader.info().total_frames.max(1);
    let digital_on = template.digital.is_some();
    let ntsc_on = template.ntsc.is_some();
    // Codec-only frames since the last whole one.
    let mut unseen = 0;
    let profile = std::env::var_os("NTSCRT_PROFILE").is_some();
    // The Digital stage's earlier frames, for its re-runs (opened when needed).
    let mut earlier = if digital_on { clip.and_then(|p| crate::clip_frames::ClipFrames::open(&p, crop).ok()) } else { None };
    let mut next = from % total;
    loop {
        // Wait for room, then decide which frame is next and whether
        // playback has already passed it (only the codec needs it then).
        let (n, dropped) = {
            let mut st = lock.lock().expect("producer");
            loop {
                if st.stop {
                    return;
                }
                let want = st.want;
                let past = ahead(next, want, total);
                if past <= AHEAD {
                    if st.ready.len() <= AHEAD {
                        // Only skip speculative frames. A direct request
                        // takes precedence over the startup cache snapshot.
                        if past != 0 && !digital_on && !with_clean && cached.contains(&next) {
                            next = (next + 1) % total;
                            continue;
                        }
                        break (next, false);
                    }
                } else if past > AHEAD + 1 {
                    // Behind `want`, or it jumped.
                    // A little behind (or with NTSC off, when skipping it
                    // saves nothing): whole frames, shown late. Further:
                    // only the codec, but every few frames a whole one so
                    // the picture keeps moving.
                    let late = behind(next, want, total);
                    if digital_on && (late <= LAG || !ntsc_on) && late <= JUMP {
                        if st.ready.len() <= AHEAD {
                            break (next, false);
                        }
                    } else if digital_on && late <= JUMP {
                        unseen += 1;
                        if unseen > UNSEEN_RUN {
                            unseen = 0;
                            break (next, false);
                        }
                        break (next, true);
                    } else {
                        next = want;
                        continue;
                    }
                } else if st.waiting && st.ready.is_empty() {
                    // At the lookahead limit, the queue may already have
                    // been consumed or skipped as cached. Playback can't
                    // advance until we supply a frame for this request.
                    break (want, false);
                }
                // AHEAD past `want` already: wait for playback.
                st = cv.wait(st).expect("producer");
            }
        };
        let t = std::time::Instant::now();
        let mut decoded_ms = 0.0;
        let made = (|| -> anyhow::Result<Produced> {
            let pic = reader.frame(n)?;
            decoded_ms = t.elapsed().as_secs_f64() * 1000.0;
            let clean = match crop {
                Some(c) => c.apply(&pic),
                None => pic.as_ref().clone(),
            };
            let s = settings_for_frame(template, n);
            if !digital_on && cached.contains(&n) {
                return Ok(Produced { frame: n, clean, processed: None });
            }
            if dropped || cached.contains(&n) {
                // Only the codec, to keep its state.
                crate::clip_frames::with_visitor(&mut earlier, |v| ntscrt_engine::digital_unseen(digital, &s, &clean, v));
                return Ok(Produced { frame: n, clean, processed: None });
            }
            let mut processed = clean.clone();
            crate::clip_frames::with_visitor(&mut earlier, |v| ntscrt_engine::cpu_stages(digital, &s, &mut processed, v))?;
            Ok(Produced { frame: n, clean, processed: Some(processed) })
        })();
        if profile {
            let total = t.elapsed().as_secs_f64() * 1000.0;
            let what = if dropped { "codec only" } else { "whole" };
            eprintln!("profile producer {n} ({what}): decode {decoded_ms:.1} ms, CPU stages {:.1} ms, codec re-run {}", total - decoded_ms, digital.last_run_length);
        }
        let mut st = lock.lock().expect("producer");
        match made {
            Ok(p) => {
                // Frames playback has passed aren't queued; the rest are, in order.
                if !dropped {
                    st.ready.push_back(p);
                }
                next = (n + 1) % total;
            }
            Err(e) => {
                st.error = Some(format!("{e:#}"));
                cv.notify_all();
                // Wait for the caller to observe the error. It may retry
                // the same frame, so a changed playhead isn't required.
                while !st.stop && st.error.is_some() {
                    st = cv.wait(st).expect("producer");
                }
                next = st.want % total;
                continue;
            }
        }
        cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // Start with a full lookahead so the outcome doesn't depend on thread timing.
    fn play(total: usize, cached: &[usize], compare: bool, requests: &[usize]) -> Vec<usize> {
        let settings = Settings { ntsc: None, downscale: None, shader: None, frame: 0, glitch: None, digital: None };
        let producer = Producer::start(Arc::new(Prefetch::synthetic(total)), None, settings, None, 1,
            requests[0], cached.iter().copied().collect(), compare, DigitalVideoRenderer::new());
        let (lock, cv) = &*producer.shared;
        let timeout = Duration::from_secs(3);
        let (st, _) = cv.wait_timeout_while(lock.lock().unwrap(), timeout, |s| s.ready.len() <= AHEAD).unwrap();
        assert_eq!(st.ready.len(), AHEAD + 1);
        drop(st);
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let producer = &producer;
            scope.spawn(move || {
                for &n in requests {
                    let frame = producer.take(n).map(|p| p.frame);
                    if tx.send(frame).is_err() { return; }
                }
            });
            requests.iter().map(|n| {
                rx.recv_timeout(timeout).unwrap_or_else(|_| {
                    // Unblock the scoped thread even if the stall regresses.
                    lock.lock().unwrap().error = Some("timed out".into());
                    cv.notify_all();
                    panic!("playback stalled waiting for frame {n}");
                }).unwrap()
            }).collect()
        })
    }

    #[test]
    fn short_clip_plays_up_to_a_cached_loop_start_in_order() {
        assert_eq!(play(60, &[0], false, &[56, 57, 58, 59]), [56, 57, 58, 59]);
    }

    #[test]
    fn a_cached_loop_start_cannot_starve_a_repeat_of_the_last_frame() {
        // The next three frames are cached, so the producer skips all
        // of them. The renderer still needs the last frame again.
        let requests = [43, 44, 45, 46, 46];
        assert_eq!(play(47, &[0, 1, 2], false, &requests), requests);
    }

    #[test]
    fn repeated_compare_requests_cannot_exhaust_the_lookahead() {
        let shown = play(240, &[], true, &[0; AHEAD + 2]);
        assert_eq!(shown.last(), Some(&0));
    }

    #[test]
    fn an_exited_producer_cannot_leave_the_renderer_waiting_for_a_frame() {
        let producer = Producer {
            shared: Default::default(), thread: Some(std::thread::spawn(DigitalVideoRenderer::new)),
            stamp: 1, with_clean: false, total: 10,
        };
        assert_eq!(producer.take(0).err().unwrap().to_string(), "the playback producer stopped");
    }

    #[test]
    fn distances_go_around_the_loop() {
        // A 100-frame clip: frame 98 is 3 before frame 1, and frame 2 one past it.
        assert_eq!(behind(98, 1, 100), 3);
        assert_eq!(ahead(2, 1, 100), 1);
        assert_eq!(behind(5, 5, 100), 0);
        assert_eq!(ahead(5, 5, 100), 0);
        // Frame 1 just after a wrap is far "behind" frame 98 the long way round.
        assert_eq!(behind(1, 98, 100), 97);
        assert_eq!(ahead(1, 98, 100), 3);
    }

    #[test]
    fn a_frames_settings_carry_its_seed_and_digital_frame() {
        let template = Settings { ntsc: None, downscale: None, shader: None, frame: 0, glitch: None, digital: None };
        let s = settings_for_frame(&template, 41);
        assert_eq!(s.frame, 42);
    }
}
