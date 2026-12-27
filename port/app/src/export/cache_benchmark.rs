//! Run in release with --ignored --nocapture --test-threads=1. Compare
//! identical generated RGBA inputs on the same adapter, before encoding.
//! Timings exclude device setup, media I/O and the initial preview bake.

use super::*;
use crate::frame_cache::{stamp, FrameCache};
use crate::producer::{playback_settings, settings_for_frame};
use ntscrt_engine::codec::{DigitalParam, DigitalSettings, DigitalVideoRenderer};
use ntscrt_engine::glitch::{GlitchFrame, GlitchSettings};
use ntscrt_engine::{cpu_stages, digital_unseen, preview, DigitalFrame, DownscaleMethod};

const N: usize = 12;

fn source(w: u32, h: u32, frame: usize) -> Image {
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let x = x + 3 * frame as u32;
            pixels.extend_from_slice(&[x as u8, y as u8, (x ^ y) as u8, 255]);
        }
    }
    Image::new(w, h, pixels)
}

fn report(label: &str, base: Duration, warm: Duration) {
    eprintln!("{label}: {N} identical frames, {:.2} -> {:.2} ms/frame ({:.2}x)",
        base.as_secs_f64() * 1000.0 / N as f64, warm.as_secs_f64() * 1000.0 / N as f64,
        base.as_secs_f64() / warm.as_secs_f64());
}

fn brightness(amount: f64, time: f64) -> GlitchFrame {
    let mut settings = GlitchSettings::default();
    settings.values.insert("brightness".into(), amount);
    GlitchFrame { settings, time, history: None }
}

#[test]
#[ignore = "timed GPU comparison"]
fn still_downstream_edits() {
    let mut engine = Engine::new().unwrap();
    let picture = source(1920, 1080, 0);
    let plain = Settings { ntsc: None, downscale: None, shader: None, frame: 1, glitch: None, digital: None };
    let plan = preview::plan((640, 360), (640, 360), false);
    let mut s = Settings { downscale: Some(DownscaleSpec::for_width(640, (1920, 1080), DownscaleMethod::Lanczos)), ..plain.clone() };
    let mut times = [Duration::ZERO; 2];
    let mut expected = Vec::new();
    for (pass, elapsed) in times.iter_mut().enumerate() {
        engine.forget_source();
        engine.set_source(picture.clone());
        for i in 0..=N {
            // In both cases the full-size source is already uploaded.
            // An untimed render with Downscale off discards the retained
            // texture, leaving upload and readback buffers warm.
            if pass == 0 || i == 0 {
                engine.render_preview(&plain, plan, false, None).unwrap();
            }
            s.glitch = Some(brightness(i as f64 / 50.0, 0.0));
            let start = Instant::now();
            let image = engine.render_preview(&s, plan, false, None).unwrap();
            if i > 0 {
                *elapsed += start.elapsed();
            }
            if pass == 0 {
                expected.push(image);
            } else {
                assert!(expected[i] == image, "still edit {i}");
            }
        }
    }
    assert!(expected[0] != expected[N], "downstream edits must stay live");
    report("paused still 1920x1080 Lanczos to 640x360", times[0], times[1]);
}

#[test]
#[ignore = "timed GPU comparison"]
fn verified_movie_frames() {
    let mut engine = Engine::new().unwrap();
    let path = PathBuf::from("source.mp4");
    let mut job = tests::job("movie.mp4", Media::Video(path.clone()));
    job.settings.ntsc = Some(NtscSettings::Default);
    job.settings.downscale = Some(DownscaleSpec::for_width(320, (960, 540), DownscaleMethod::Area));
    job.size = (640, 360);
    let mut cache = FrameCache::default();
    job.preview = cache.open(path, &engine);
    let mut frames = Vec::new();
    let mut index_time = Duration::ZERO;
    for i in 0..N {
        let s = settings_for_frame(&job.settings, i);
        let src = source(960, 540, i);
        engine.set_source(src.clone());
        let baked = engine.bake(&s, None).unwrap();
        let start = Instant::now();
        assert!(cache.insert_bake(i, stamp(1, None, &s), baked, None, &s, &engine));
        index_time += start.elapsed();
        frames.push(src);
    }
    eprintln!("cold NTSC preview cache insertion, including RGBA digest: {:.3} ms/frame", index_time.as_secs_f64() * 1000.0 / N as f64);
    let preview = job.movie_inputs(&engine).expect("requires an uncorrected readback");
    let mut times = [Duration::ZERO; 2];
    let mut expected = Vec::new();
    for (pass, elapsed) in times.iter_mut().enumerate() {
        engine.forget_source();
        let mut codec = DigitalVideoRenderer::new();
        let prepare = |i: usize, codec: &mut DigitalVideoRenderer| {
            let mut s = settings_for_frame(&job.settings, i);
            s.glitch = Some(brightness(0.12, i as f64 / 30.0));
            let mut src = frames[i].clone();
            let input = if pass == 0 {
                cpu_stages(codec, &s, &mut src, None).unwrap();
                Arc::new(src)
            } else {
                preview.movie_input(i, None, &mut s, &src).expect("verified frame")
            };
            (s, input)
        };
        let mut results = Vec::new();
        let start = Instant::now();
        let mut next = Some(prepare(0, &mut codec));
        for i in 0..N {
            let (s, pic) = next.take().unwrap();
            next = engine.movie_frame(pic, &s, job.size, || (i + 1 < N).then(|| prepare(i + 1, &mut codec)), |rgba| {
                results.push(rgba.to_vec());
                Ok(())
            }).unwrap();
        }
        *elapsed = start.elapsed();
        if pass == 0 {
            expected = results;
        } else {
            assert!(expected == results, "movie pixels changed");
        }
    }
    report("movie stages 960x540 NTSC to 320x180, 640x360 output", times[0], times[1]);
}

#[test]
#[ignore = "timed GPU comparison"]
fn complete_digital_compare() {
    let mut engine = Engine::new().unwrap();
    let digital = DigitalFrame {
        settings: DigitalSettings::new(DigitalParam::starting_values()), frame: 0,
        source_fps: 30.0, capture: (320, 180), history: None, source: Some(1),
    };
    let s = Settings { ntsc: None, downscale: Some(DownscaleSpec::for_width(320, (640, 360), DownscaleMethod::Area)),
        shader: None, frame: 1, glitch: None, digital: Some(digital) };
    let key = stamp(1, None, &s);
    let plan = preview::plan((320, 180), (640, 360), false);
    let mut cache = FrameCache::default();
    let mut frames = Vec::new();
    for i in 0..N {
        let pic = source(640, 360, i);
        engine.set_source(pic.clone());
        let (bake, expected) = engine.bake_and_preview(&settings_for_frame(&s, i), plan, false, None).unwrap();
        assert!(cache.insert(i, key, bake));
        frames.push((pic, expected));
    }
    let mut times = [Duration::ZERO; 2];
    for (pass, elapsed) in times.iter_mut().enumerate() {
        engine.forget_source();
        let mut codec = DigitalVideoRenderer::new();
        let template = playback_settings(&s, pass == 1 && cache.complete(key, N));
        for (i, (pic, expected)) in frames.iter().enumerate() {
            let start = Instant::now();
            let settings = settings_for_frame(&template, i);
            if settings.digital.is_some() {
                digital_unseen(&mut codec, &settings, pic, None);
            }
            let baked = cache.get(i, key).unwrap();
            let image = engine.render_preview_baked(&settings_for_frame(&s, i), plan, false, &baked).unwrap();
            *elapsed += start.elapsed();
            assert!(image == *expected, "Digital Compare frame {i}");
        }
        assert_eq!(template.digital.is_none(), pass == 1);
    }
    report("Digital Compare 640x360, serial codec plus cached preview", times[0], times[1]);
}
