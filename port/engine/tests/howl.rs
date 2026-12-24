//! Screen Loop end to end on the GPU: the run-up builds a tunnel (the TV in
//! the camera's frame shows shrinking copies), the counter draws, and the
//! same settings give the same frames.

use ntscrt_engine::{DownscaleMethod, DownscaleSpec, Engine, HowlRender, HowlSettings, Image, Settings};

fn scene(w: u32, h: u32) -> Image {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            // A bright frame around a dark middle: copies show as nested rings.
            let edge = x < w / 10 || x >= w - w / 10 || y < h / 10 || y >= h - h / 10;
            let v = if edge { 240 } else { 20 };
            rgba.extend_from_slice(&[v, (x * 200 / w) as u8, v, 255]);
        }
    }
    Image::new(w, h, rgba)
}

fn settings() -> Settings {
    Settings {
        ntsc: None,
        downscale: Some(DownscaleSpec::for_width(320, (640, 480), DownscaleMethod::Area)),
        shader: None,
        frame: 1,
        glitch: None,
        digital: None,
    }
}

fn run(values: &[(&str, f64)]) -> Option<Vec<Image>> {
    let mut engine = Engine::new().ok()?;
    let mut s = HowlSettings::default();
    for (k, v) in values {
        s.values.insert(k.to_string(), *v);
    }
    let pic = scene(640, 480);
    engine.howl_begin(HowlRender { settings: s, length: 2.0 }, None, (320, 240)).expect("begin");
    engine.howl_run_up(&pic, &settings(), 30.0, &|| false).expect("run-up");
    let mut out = Vec::new();
    for i in 0..3 {
        let cam = engine.howl_camera(&pic, i as f64 / 30.0).expect("camera");
        engine.set_source(cam);
        let mut st = settings();
        st.frame = i + 1;
        out.push(engine.render_export(&st, (640, 480), None).expect("render"));
        engine.howl_advance();
    }
    engine.howl_end();
    Some(out)
}

/// One GPU test at a time: some drivers (the VM's GL) crash creating devices on two threads at once.
static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn the_run_up_builds_a_tunnel() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Some(frames) = run(&[("shake", 0.0), ("center_x", 0.0), ("center_y", 0.0), ("turn", 0.0), ("focus", 0.0)]) else {
        eprintln!("no GPU: skipped");
        return;
    };
    let f = &frames[0];
    if let Some(p) = std::env::var_os("HOWL_DUMP") {
        let mut ppm = format!("P6 {} {} 255\n", f.width, f.height).into_bytes();
        ppm.extend(f.rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]));
        std::fs::write(p, ppm).unwrap();
    }
    let g = |x: u32, y: u32| f.rgba[((y * f.width + x) * 4 + 1) as usize] as i32;
    let r = |x: u32, y: u32| f.rgba[((y * f.width + x) * 4) as usize];
    // The scene's middle is dark; the TV covers it with the copies.
    assert!(r(f.width / 2 + 20, f.height / 2) > 150, "the TV isn't in the middle of the frame");
    // Nested copies: the scene's green ramp restarts at every copy's edge,
    // so the middle row's right half has a jump per copy.
    let row = f.height / 2;
    let jumps = (f.width / 2 + 2..f.width).filter(|&x| g(x, row) - g(x - 1, row) < -6).count();
    assert!(jumps >= 6, "only {jumps} copy edges across the right half");
}

#[test]
fn the_same_settings_give_the_same_frames() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let values = [("shake", 0.6), ("counter", 1.0), ("auto_exposure", 0.5), ("delay", 3.0)];
    let (Some(a), Some(b)) = (run(&values), run(&values)) else { return };
    for (x, y) in a.iter().zip(&b) {
        assert_eq!(x.rgba, y.rgba);
    }
    assert_ne!(a[0].rgba, a[2].rgba, "a handheld camera moves");
}

/// The old camera -> CPU image -> ordinary export route is an independent
/// reference for the fused camera path and the draft's saved signal.
#[test]
fn camera_and_replayed_signals_match_the_original_export() {
    use ntscrt_engine::{glitch, NtscSettings};
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    for (ntsc, exposure, corrected) in [(false, 0.0, false), (false, 0.7, false), (true, 0.7, false), (false, 0.0, true)] {
        let device = if corrected { Engine::new_with_srgb_readback_quirk() } else { Engine::new() };
        let mut engine = match device {
            Ok(e) => e,
            Err(e) if !cfg!(windows) => {
                eprintln!("no GPU: {e:#}");
                return;
            }
            Err(e) => panic!("Windows GPU required: {e:#}"),
        };
        let mut camera = HowlSettings::default();
        for (key, value) in [("zoom", 0.55), ("delay", 3.0), ("focus", 0.4), ("auto_exposure", exposure)] {
            camera.values.insert(key.into(), value);
        }
        let render = HowlRender { settings: camera, length: 1.0 };
        let source = scene(322, 182);
        let spec = DownscaleSpec::for_width(162, (322, 182), DownscaleMethod::Area);
        let mut look = settings();
        look.downscale = Some(spec);
        if ntsc {
            let mut tape = glitch::GlitchSettings::default();
            tape.values.insert(glitch::VCR_ID.into(), 1.0);
            look.glitch = Some(glitch::GlitchFrame { settings: tape, time: 0.0, history: None });
            look.ntsc = Some(NtscSettings::Default);
        }
        let start = |engine: &mut Engine| {
            engine.howl_begin(render.clone(), None, (spec.width, spec.height)).unwrap();
            engine.howl_run_up(&source, &look, 30.0, &|| false).unwrap();
        };
        // Include both tightly packed output rows and rows with GPU padding.
        let sizes = [(320, 180), (326, 184), (320, 180), (326, 184)];
        let mut expected = Vec::new();
        start(&mut engine);
        let mut frames = Vec::new();
        for (i, size) in sizes.into_iter().enumerate() {
            let mut pic = source.clone();
            if i >= 2 {
                pic.rgba.rotate_left(i * 20);
            }
            let mut s = look.clone();
            s.frame = i + 1;
            let seconds = i as f64 / 30.0;
            if let Some(g) = &mut s.glitch {
                g.time = seconds;
            }
            let image = engine.howl_camera(&pic, seconds).unwrap();
            engine.set_source(image);
            expected.push(engine.render_export(&s, size, None).unwrap().rgba);
            engine.howl_advance();
            frames.push((pic, s, seconds));
        }
        engine.reset_howl();
        engine.howl_preview(render.clone(), &scene(160, 90), &look, 30.0, (160, 90), &|| false).unwrap();
        start(&mut engine);
        let mut saved = Vec::new();
        for (i, (pic, settings, time)) in frames.iter().enumerate() {
            let (frame, signal) = engine.howl_frame(pic, *time, i >= 2, settings, sizes[i], true).unwrap();
            assert!(frame.rgba == expected[i], "camera mismatch at {i}, NTSC {ntsc}, exposure {exposure}, correction {corrected}");
            assert_eq!(signal.is_none(), corrected || engine.corrects_readback());
            if let Some(signal) = signal {
                saved.push(signal);
            }
        }
        engine.reset_howl();
        for (i, signal) in saved.iter().enumerate() {
            engine.howl_replay(signal, &frames[i].1, sizes[i], |rgba| {
                assert!(rgba == expected[i], "replay mismatch at {i}");
                Ok(())
            }).unwrap();
        }
    }
}
