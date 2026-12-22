//! Repeat motion with its Burn, the Pattern of the random faults, the camera's
//! exposure and white balance lag, and the retired Fixed bitrate.
//! (`DigitalVideoMoshTests.swift`; pixels are RGBA here.)

use super::digital_video::{check_jumps_match_playing, frame, mean_difference, played, s, CAPTURE, SIZE};
use crate::codec::*;
use crate::params::*;
use crate::renderer::*;
use crate::video1::*;

const STREAM: [(&str, f64); 7] = [
    ("frame_rate", 30.0),
    ("fields", 0.0),
    ("sensor_noise", 0.0),
    ("noise_reduction", 0.0),
    ("quality", 0.8),
    ("chroma", 2.0),
    ("keyframe_interval", 3.0),
];

fn stream(more: &[(&str, f64)]) -> DigitalSettings {
    let mut v = STREAM.to_vec();
    v.extend_from_slice(more);
    s(&v)
}

/// Frames 0..<count of a still picture.
fn still(settings: &DigitalSettings, count: i64) -> Vec<Vec<u8>> {
    let mut r = DigitalVideoRenderer::new();
    (0..count)
        .map(|n| {
            let mut px = frame(0, None);
            r.process(n, &mut px, SIZE.0, SIZE.1, SIZE.0 * 4, CAPTURE, 30.0, settings, None, None, None);
            px
        })
        .collect()
}

// MARK: - off by default

#[test]
fn the_newest_controls_start_neutral() {
    let d = DigitalSettings::default();
    for id in ["repeat_motion", "exposure_lag", "white_balance_lag", "fixed_bitrate"] {
        assert_eq!(d.get(id), 0.0, "{id}");
        for f in DigitalFormat::all() {
            assert_eq!(f.settings().get(id), 0.0, "{} {id}", f.id);
        }
    }
    assert_eq!(d.pattern(), 1);
    // Burn works on Repeat motion, and Pattern on the faults: alone, neither
    // touches the picture.
    let plain = played(&stream(&[]), 12, Some(6), None);
    assert!(played(&stream(&[("repeat_burn", 1.0), ("pattern", 5.0)]), 12, Some(6), None) == plain);
}

// MARK: - repeat motion

/// While a frame repeats, what the source does no longer matters: the decoder
/// is only handed that one frame.
#[test]
fn a_repeat_ignores_the_frames_that_follow() {
    let st = stream(&[("repeat_motion", 0.5), ("repeat_burn", 1.0)]);
    let run = |frozen_from: i64| -> Vec<Vec<u8>> {
        let mut r = DigitalVideoRenderer::new();
        (0..24)
            .map(|n: i64| {
                let mut px = frame(n.min(frozen_from), None);
                let mut visitor = |i: i64, body: &mut dyn FnMut(&[u8], usize, usize, usize)| {
                    body(&frame(i, None), SIZE.0, SIZE.1, SIZE.0 * 4);
                    true
                };
                r.process(n, &mut px, SIZE.0, SIZE.1, SIZE.0 * 4, CAPTURE, 30.0, &st, None, Some(&mut visitor), None);
                px
            })
            .collect()
    };
    let (moving, stopped) = (run(i64::MAX), run(4));
    // The first frame to move is 1; it lasts half a second (to 15).
    for n in 0..=15 {
        assert!(moving[n] == stopped[n], "frame {n}");
    }
    assert!(moving[16] != stopped[16]);
    // And the picture keeps moving on its own meanwhile.
    for n in 5..=15 {
        assert!(stopped[n] != stopped[n - 1], "frame {n}");
    }
    // Straight after the frame it caught, it isn't the real clip.
    let real = played(&stream(&[]), 16, None, None);
    assert!(moving[1] == real[1]);
    assert!(mean_difference(&moving[15], &real[15]) > 2.0);
}

#[test]
fn a_keyframe_ends_a_repeat() {
    let normal = played(&stream(&[("keyframe_interval", 0.5)]), 32, None, None);
    let repeated = played(&stream(&[("keyframe_interval", 0.5), ("repeat_motion", 4.0)]), 32, None, None);
    assert!(repeated[15] == normal[15], "the keyframe puts it right");
    assert!(repeated[30] == normal[30]);
    assert!(repeated[14] != normal[14]);
    // Datamoshed, the keyframes are gone and it runs on through them.
    let moshed = played(&stream(&[("keyframe_interval", 0.5), ("repeat_motion", 4.0), ("datamosh", 1.0)]), 32, None, None);
    assert!(mean_difference(&moshed[30], &normal[30]) > mean_difference(&repeated[29], &normal[29]));
}

/// Nothing moves in a still, so there is nothing to repeat.
#[test]
fn a_still_has_no_motion_to_repeat() {
    assert!(still(&stream(&[("repeat_motion", 2.0)]), 20) == still(&stream(&[]), 20));
}

#[test]
fn burn_adds_the_corrections_again_and_again() {
    assert_eq!(DigitalCodec::burn(1.0, 50), 1.0, "in full every time");
    assert_eq!(DigitalCodec::burn(0.0, 1), 0.0, "only the motion");
    assert_eq!(DigitalCodec::burn(0.0, 0), 1.0, "the frame itself is never weakened");
    for t in 1..20 {
        assert!(DigitalCodec::burn(0.5, t + 1) < DigitalCodec::burn(0.5, t));
        assert!(DigitalCodec::burn(0.25, t) < DigitalCodec::burn(0.5, t));
    }
    // The more of them, the further the colors leave the clip's own.
    let histogram = |px: &[u8]| -> Vec<f64> {
        let mut h = vec![0f64; 48];
        for p in px.chunks_exact(4) {
            for c in 0..3 {
                h[c * 16 + p[c] as usize / 16] += 1.0;
            }
        }
        h
    };
    let real = histogram(&played(&stream(&[]), 1, None, None)[0]);
    let far = |burn: f64| -> f64 {
        let out = played(&stream(&[("repeat_motion", 2.0), ("repeat_burn", burn)]), 50, None, None);
        histogram(&out[49]).iter().zip(&real).map(|(a, b)| (a - b).abs()).sum()
    };
    assert!(far(1.0) > 1.1 * far(0.0));
}

#[test]
fn repeats_look_the_same_jumped_to_as_played() {
    let cut = Some(16);
    check_jumps_match_playing(&stream(&[("repeat_motion", 0.4)]), 40, cut, None, "repeat");
    check_jumps_match_playing(
        &stream(&[("repeat_motion", 0.7), ("repeat_burn", 1.0), ("datamosh", 0.7), ("keyframe_interval", 0.3), ("data_loss", 0.4), ("deblocking", 0.5), ("pattern", 3.0)]),
        40, cut, None, "repeat + mosh",
    );
    check_jumps_match_playing(
        &stream(&[("repeat_motion", 0.5), ("bitrate_limit", 0.9), ("rate_buffer", 0.2), ("datamosh", 1.0), ("keyframe_interval", 0.4), ("mosh_motion", 1.0)]),
        40, cut, None, "repeat, starved",
    );
    let history = DigitalHistory::new(21, |n| stream(&[("repeat_motion", if n > 10 && n < 28 { 0.5 } else { 0.0 }), ("repeat_burn", n as f64 / 40.0)]));
    check_jumps_match_playing(&stream(&[]), 40, cut, Some(&history), "repeat keyframed");
}

// MARK: - the pattern

#[test]
fn each_pattern_is_another_draw_of_the_same_faults() {
    assert_eq!(DigitalCodec::seed(1234, 1), 1234, "1 is the draw every earlier look has");
    for (name, values) in [
        ("packets", vec![("data_loss", 0.6)]),
        ("DV tape", vec![("data_loss", 0.6), ("loss_pattern", 1.0), ("keyframe_interval", 0.0)]),
        ("clogged head", vec![("data_loss", 0.6), ("loss_pattern", 2.0), ("keyframe_interval", 0.0)]),
        ("bit errors", vec![("bit_errors", 0.8)]),
        ("Video 1", vec![("codec", 1.0), ("data_loss", 0.6)]),
        ("repeats", vec![("repeat_motion", 0.3)]),
    ] {
        let draw = |p: f64| {
            let mut v = values.clone();
            v.push(("pattern", p));
            played(&stream(&v), 24, None, None)
        };
        let one = played(&stream(&values), 24, None, None);
        assert!(draw(1.0) == one, "{name}");
        let (two, three) = (draw(2.0), draw(3.0));
        assert!(two != one && three != one && two != three, "{name}");
        assert!(draw(2.0) == two, "{name}: repeatable");
    }
    // Datamosh at half: which keyframes go missing.
    let dropped = |p: i64| -> Vec<bool> { (1..40).map(|k| DigitalCodec::drops_key(k, 0.5, p)).collect() };
    assert_ne!(dropped(1), dropped(2));
    assert_ne!(dropped(2), dropped(3));
    // The amount stays what it was: about half of them, in any pattern.
    let share = (1..=50).flat_map(dropped).filter(|&d| d).count();
    assert!((share as f64 / (50.0 * 39.0) - 0.5).abs() < 0.05);
}

// MARK: - the camera catching up

type Level<'a> = &'a dyn Fn(i64) -> [f64; 3];

/// A flat-lit scene whose light is `level(n)` (red, green, blue), 0…1.
fn lit_frame(n: i64, level: Level) -> Vec<u8> {
    let (w, h) = SIZE;
    let l = level(n);
    let mut px = vec![255u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let t = 0.4 + 0.6 * ((x / 24 + y / 24) % 3) as f64 / 2.0;
            let i = (y * w + x) * 4;
            for c in 0..3 {
                px[i + c] = (255.0 * l[c] * t) as u8;
            }
        }
    }
    px
}

fn lit(r: &mut DigitalVideoRenderer, n: i64, st: &DigitalSettings, source: Option<u64>, level: Level) -> Vec<u8> {
    let mut px = lit_frame(n, level);
    let mut visitor = |i: i64, body: &mut dyn FnMut(&[u8], usize, usize, usize)| {
        body(&lit_frame(i, level), SIZE.0, SIZE.1, SIZE.0 * 4);
        true
    };
    r.process(n, &mut px, SIZE.0, SIZE.1, SIZE.0 * 4, CAPTURE, 30.0, st, None, Some(&mut visitor), source);
    px
}

fn mean(px: &[u8]) -> [f64; 3] {
    let mut sum = [0u64; 3];
    for p in px.chunks_exact(4) {
        for c in 0..3 {
            sum[c] += p[c] as u64;
        }
    }
    sum.map(|v| v as f64 / (px.len() / 4) as f64)
}

fn alone(more: &[(&str, f64)]) -> DigitalSettings {
    let mut v = vec![("keyframe_interval", 0.0)];
    v.extend_from_slice(more);
    stream(&v)
}

#[test]
fn steady_light_has_nothing_to_catch_up_with() {
    let level = |_: i64| [0.5, 0.4, 0.3];
    let lag = alone(&[("exposure_lag", 1.0), ("white_balance_lag", 1.0)]);
    let (mut a, mut b) = (DigitalVideoRenderer::new(), DigitalVideoRenderer::new());
    for n in 0..10 {
        assert!(lit(&mut a, n, &lag, None, &level) == lit(&mut b, n, &alone(&[]), None, &level), "frame {n}");
    }
    // And neither does a still.
    assert!(still(&lag, 6) == still(&alone(&[]), 6));
}

/// How much brighter (or, by channel, redder) `lag` is than the settled
/// camera at frames `n`.
fn off(lag: &DigitalSettings, frames: impl Iterator<Item = i64>, level: Level) -> Vec<[f64; 3]> {
    let (mut a, mut b) = (DigitalVideoRenderer::new(), DigitalVideoRenderer::new());
    let plain = alone(&[]);
    frames
        .map(|n| {
            let (x, y) = (mean(&lit(&mut a, n, lag, None, level)), mean(&lit(&mut b, n, &plain, None, level)));
            [x[0] - y[0], x[1] - y[1], x[2] - y[2]]
        })
        .collect()
}

#[test]
fn exposure_comes_in_off_and_catches_up() {
    // Light goes up at 20 and down again at 200 (after it has settled).
    let level = |n: i64| [if (20..200).contains(&n) { 0.6 } else { 0.3 }; 3];
    for amount in [0.3, 1.0] {
        let o = off(&alone(&[("exposure_lag", amount)]), [19, 20, 141, 200, 321].into_iter(), &level);
        assert_eq!(o[0][1], 0.0, "before the change ({amount})");
        assert!(o[1][1] > 8.0, "too bright at first ({amount})");
        assert_eq!(o[2][1], 0.0, "settled after four seconds ({amount})");
        assert!(o[3][1] < -8.0, "too dark at first ({amount})");
        assert_eq!(o[4][1], 0.0);
    }
    // At the top it hunts: past the right exposure and back. At 30% it glides.
    let swing: Vec<f64> = off(&alone(&[("exposure_lag", 1.0)]), 20..100, &level).iter().map(|o| o[1]).collect();
    let glide: Vec<f64> = off(&alone(&[("exposure_lag", 0.3)]), 20..100, &level).iter().map(|o| o[1]).collect();
    let least = |v: &[f64]| v.iter().cloned().fold(f64::INFINITY, f64::min);
    let over = |v: &[f64]| v.iter().map(|x| x.max(0.0)).sum::<f64>();
    assert!(least(&swing) < -8.0, "it overshoots");
    assert!(least(&glide) > -4.0);
    assert!(over(&glide) < over(&swing));
}

#[test]
fn white_balance_comes_in_cast_and_catches_up() {
    // Daylight to a warm lamp, equally bright.
    let level = |n: i64| if n >= 20 { [0.6, 0.4, 0.22] } else { [0.45, 0.45, 0.45] };
    let o = off(&alone(&[("white_balance_lag", 0.7)]), [19, 20, 201].into_iter(), &level);
    assert_eq!(o[0], [0.0; 3]);
    assert!(o[1][0] > 5.0 && o[1][2] < -5.0, "the lamp comes in too orange: {:?}", o[1]);
    assert_eq!(o[2], [0.0; 3], "and is right after six seconds");
}

#[test]
fn the_camera_reacts_the_same_jumped_to_as_played() {
    let level = |n: i64| {
        let t = n as f64 / 30.0;
        [0.35 + 0.25 * (t * 2.2).sin(), 0.4 + 0.2 * (t * 1.3 + 1.0).sin(), if n > 50 { 0.15 } else { 0.5 }]
    };
    for (label, values) in [
        ("alone", vec![("exposure_lag", 0.8), ("white_balance_lag", 0.6), ("keyframe_interval", 0.0)]),
        ("stream", vec![("exposure_lag", 0.8), ("white_balance_lag", 0.6), ("keyframe_interval", 0.5), ("ccd_response", 0.6), ("fields", 2.0)]),
        ("15 fps", vec![("exposure_lag", 0.5), ("frame_rate", 15.0), ("datamosh", 1.0), ("keyframe_interval", 0.5)]),
    ] {
        let st = stream(&values);
        let mut r = DigitalVideoRenderer::new();
        let straight: Vec<Vec<u8>> = (0..80).map(|n| lit(&mut r, n, &st, None, &level)).collect();
        let mut jumper = DigitalVideoRenderer::new();
        for n in [79i64, 5, 60, 31, 78] {
            assert!(lit(&mut jumper, n, &st, None, &level) == straight[n as usize], "{label}: frame {n}");
        }
        assert!(lit(&mut DigitalVideoRenderer::new(), 66, &st, None, &level) == straight[66], "{label}: fresh");
    }
}

/// The preview keeps one renderer across clips: another clip's light isn't
/// remembered.
#[test]
fn another_clips_light_is_forgotten() {
    let dark = |_: i64| [0.2; 3];
    let bright = |n: i64| [if n < 60 { 0.7 } else { 0.5 }; 3];
    let st = alone(&[("exposure_lag", 1.0)]);
    let mut shared = DigitalVideoRenderer::new();
    for n in 0..50 {
        lit(&mut shared, n, &st, Some(1), &dark);
    }
    assert!(lit(&mut shared, 70, &st, Some(2), &bright) == lit(&mut DigitalVideoRenderer::new(), 70, &st, Some(2), &bright));
}

// MARK: - one bitrate control

/// Fixed bitrate has no slider any more, but looks saved with it keep it.
#[test]
fn fixed_bitrate_still_works_in_saved_looks() {
    assert!(DigitalParam::by_id("fixed_bitrate").unwrap().is_retired());
    let old = played(&stream(&[("fixed_bitrate", 0.8)]), 10, None, None);
    assert!(mean_difference(&old[9], &played(&stream(&[]), 10, None, None)[9]) > 0.2);
}

#[test]
fn video_1_keeps_to_the_bitrate_limit() {
    let g = CodecGeometry::new(128, 96, ChromaSubsampling::Full);
    let mut source = CodecPicture::new(&g);
    for y in 0..g.luma_h() {
        for x in 0..g.luma_w() {
            let k = y * g.luma_w() + x;
            source.y.data[k] = (128.0 + 60.0 * (x as f64 / 5.0).sin() + 40.0 * (y as f64 / 3.7).sin()) as f32;
            source.cb.data[k] = 128.0;
            source.cr.data[k] = (128.0 + 30.0 * (x as f64 / 11.0).sin()) as f32;
        }
    }
    // The count is what the choices cost, and falls as they coarsen.
    let errors = Video1Codec::block_errors(&source, None, &g);
    assert_eq!(errors.len(), 32 * 24);
    assert_eq!(Video1Codec::bits(&errors, 1e9), errors.len() as i64 * 16, "all one color");
    let costs: Vec<i64> = [1.0, 10.0, 100.0, 1000.0, 10_000.0, 100_000.0].iter().map(|&l| Video1Codec::bits(&errors, l)).collect();
    assert!(costs.windows(2).all(|p| p[1] <= p[0]), "{costs:?}");
    // The same picture again is one run of skipped blocks.
    assert_eq!(Video1Codec::bits(&Video1Codec::block_errors(&source, Some(&source), &g), 1.0), Video1Codec::SKIP_BITS);
    // The fit is within its budget, and no coarser than it has to be.
    let most = Video1Codec::bits(&errors, 10.0);
    let (_, bits) = Video1Codec::fit(&errors, 10.0, most as f64 * 0.5);
    assert!(bits <= most / 2 && bits > most / 4, "{bits} of {most}");
    assert_eq!(Video1Codec::fit(&errors, 10.0, most as f64).0, 10.0, "room enough: untouched");

    // On the clip: tighter is worse, then it skips frames.
    let v1 = |more: &[(&str, f64)]| {
        let mut v = vec![("codec", 1.0), ("keyframe_interval", 1.0), ("quality", 0.9), ("rate_buffer", 0.2)];
        v.extend_from_slice(more);
        stream(&v)
    };
    let free = played(&v1(&[]), 28, None, None);
    let runs: Vec<Vec<Vec<u8>>> = [0.8, 0.9, 1.0].iter().map(|&l| played(&v1(&[("bitrate_limit", l)]), 28, None, None)).collect();
    let damage: Vec<f64> = runs.iter().map(|out| (0..28).map(|n| mean_difference(&out[n], &free[n])).sum()).collect();
    assert!(damage[0] < damage[1] && damage[1] < damage[2], "{damage:?}");
    assert!((1..28).filter(|&n| runs[2][n] == runs[2][n - 1]).count() > 5);
    check_jumps_match_playing(&v1(&[("bitrate_limit", 0.8), ("keyframe_interval", 0.5), ("data_loss", 0.3)]), 40, Some(16), None, "Video 1, limited");
}
