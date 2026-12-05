//! What the engine does when the graphics device says no: an error it
//! reports comes back as the render's `Err` (wgpu's own answer is a panic),
//! the engine carries on afterwards, and a lost device is known as lost.

use ntscrt_engine::preview::PreviewPlan;
use ntscrt_engine::{glitch, DownscaleMethod, DownscaleSpec, Engine, Image, Settings};

/// One GPU test at a time: some drivers (the VM's GL) crash creating devices on two threads at once.
static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn picture(w: u32, h: u32) -> Image {
    Image::new(w, h, [90u8, 160, 220, 255].repeat((w * h) as usize))
}

fn plain(downscale: Option<DownscaleSpec>) -> Settings {
    Settings { ntsc: None, downscale, shader: None, frame: 0, glitch: None, digital: None }
}

fn plan(render: (u32, u32), display: (u32, u32)) -> PreviewPlan {
    PreviewPlan { render_width: render.0, render_height: render.1, display_width: display.0, display_height: display.1, display_multiple: 0, render_multiple: 0 }
}

#[test]
fn an_error_from_the_device_is_the_renders_error_and_the_engine_carries_on() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    engine.set_source(picture(64, 48));
    let s = plain(Some(DownscaleSpec { width: 32, height: 24, method: DownscaleMethod::Area, line_height: 1 }));
    // A texture no device makes: a million pixels wide.
    let bad = engine.render_preview(&s, plan((1_000_000, 64), (64, 64)), false, None);
    let said = bad.err().expect("an error, not a picture").to_string();
    assert!(said.contains("graphics device reported an error"), "{said}");
    assert!(engine.lost().is_none(), "an error is not a lost device");
    // And the next frame is a picture.
    let good = engine.render_preview(&s, plan((64, 48), (64, 48)), false, None).expect("a picture after the error");
    assert_eq!((good.width, good.height), (64, 48));
    assert_eq!(&good.rgba[..4], &[90, 160, 220, 255]);
}

#[test]
fn a_picture_or_downscale_too_large_for_the_device_says_so() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    engine.set_source(picture(64, 48));
    let tall = plain(Some(DownscaleSpec { width: 640, height: 400_000, method: DownscaleMethod::Area, line_height: 1 }));
    let said = engine.render(&tall, (64, 48)).err().expect("an error").to_string();
    assert!(said.contains("Downscale can't make a 640 × 400000"), "{said}");
    // (A strip of 1 × 40,000: small to hold, and past every device's limit
    // of 8192, 16384 or 32768 on a side.)
    engine.set_source(picture(1, 40_000));
    let said = engine.render(&plain(None), (64, 48)).err().expect("an error").to_string();
    assert!(said.contains("this picture is 1 × 40000 px"), "{said}");
    engine.set_source(picture(64, 48));
    assert!(engine.render(&plain(None), (64, 48)).is_ok());
}

#[test]
fn a_lost_device_is_known_as_lost() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    engine.set_source(picture(64, 48));
    let s = plain(None);
    assert!(engine.render(&s, (64, 48)).is_ok());
    engine.lose_device_for_testing();
    let said = engine.render(&s, (64, 48)).err().expect("an error").to_string();
    assert!(said.contains("graphics device was lost"), "{said}");
    assert!(engine.lost().is_some());
    // A new engine works (the app makes one).
    drop(engine);
    let mut again = Engine::new().expect("a new engine");
    again.set_source(picture(64, 48));
    assert!(again.render(&s, (64, 48)).is_ok());
}

/// The engine starts on an adapter that has shown it can draw (its
/// self-test), and says which were tried before it.
#[test]
fn the_engine_starts_on_an_adapter_that_passed_its_self_test() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    let a = engine.adapter_info();
    eprintln!("engine on: {} ({:?}, {:?}); passed over: {:?}", a.name, a.backend, a.device_type, engine.passed_over());
    assert!(engine.lost().is_none());
}

/// The VCR's working memory grows with the picture's lines: a frame that
/// would ask the card for more than a gigabyte of it is refused in words
/// (the 640 × 12,800 a clip opened first used to ask for was 1.26 GB).
#[test]
fn the_vcr_refuses_a_picture_that_would_need_gigabytes() {
    assert_eq!(glitch::vcr::work_bytes(360) >> 20, 33);
    assert_eq!(glitch::vcr::work_bytes(12_800) >> 20, 1200);
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    engine.set_source(picture(64, 48));
    let mut tape = glitch::GlitchSettings::default();
    tape.values.insert(glitch::VCR_ID.to_string(), 1.0);
    let tall = DownscaleSpec { width: 640, height: 12_800, method: DownscaleMethod::Area, line_height: 1 };
    let with_vcr = Settings { glitch: Some(glitch::GlitchFrame { settings: tape, time: 0.0, history: None }), ..plain(Some(tall)) };
    let said = engine.render(&with_vcr, (64, 48)).err().expect("an error").to_string();
    assert!(said.contains("the VCR can't play a picture 12800 lines tall"), "{said}");
    // Without the VCR the same picture is only a tall one.
    assert!(engine.render(&plain(Some(tall)), (64, 48)).is_ok());
}

fn stripes(w: u32, h: u32, shift: u32) -> Image {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let v = if (x + y + shift) / 5 % 2 == 0 { 230 } else { 30 };
            rgba.extend_from_slice(&[v, ((x * 7 + shift * 40) % 256) as u8, ((y * 3) % 256) as u8, 255]);
        }
    }
    Image::new(w, h, rgba)
}

/// The VCR's working buffers are kept from one frame to the next (they
/// were made new for each through 0.30.2). Nothing of the frame before may
/// show: a picture, then another, then the first again at the same moment
/// of the tape comes out as it did the first time, to the pixel — on a
/// third-generation tape, which uses every buffer three times over.
#[test]
fn the_vcrs_kept_buffers_carry_nothing_from_one_frame_to_the_next() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    let mut tape = glitch::GlitchSettings::default();
    for (k, v) in [(glitch::VCR_ID, 1.0), ("tape_generation", 3.0), ("tape_wear", 0.4), ("tape_dropouts", 0.5), ("head_switch", 6.0)] {
        tape.values.insert(k.to_string(), v);
    }
    let spec = DownscaleSpec { width: 160, height: 120, method: DownscaleMethod::Area, line_height: 1 };
    let s = Settings { glitch: Some(glitch::GlitchFrame { settings: tape, time: 0.0, history: None }), ..plain(Some(spec)) };
    engine.set_source(stripes(320, 240, 0));
    let first = engine.render(&s, (160, 120)).expect("first");
    engine.set_source(stripes(320, 240, 3));
    let other = engine.render(&s, (160, 120)).expect("another picture");
    assert_ne!(first.rgba, other.rgba, "the two pictures differ");
    engine.set_source(stripes(320, 240, 0));
    let again = engine.render(&s, (160, 120)).expect("the first again");
    assert_eq!(first.rgba, again.rgba, "the first picture again is the first picture");
    // And as a new engine draws it.
    drop(engine);
    let mut fresh = Engine::new().expect("a new engine");
    fresh.set_source(stripes(320, 240, 0));
    assert_eq!(first.rgba, fresh.render(&s, (160, 120)).expect("fresh").rgba);
}

/// An export without the CRT enlarges the picture by one whole multiple
/// before filtering it down. Where that overshoots what the device can hold
/// it goes straight to the size asked; a size no device makes is said so.
#[test]
fn an_export_stays_within_what_the_device_can_make() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    engine.set_source(stripes(400, 40, 0));
    // 4000 × 20 to 1024 × 576: the multiple is 29, 116,000 px wide.
    let wide = plain(Some(DownscaleSpec { width: 4000, height: 20, method: DownscaleMethod::Area, line_height: 1 }));
    let out = engine.render_export(&wide, (1024, 576), None).expect("an export");
    assert_eq!((out.width, out.height), (1024, 576));
    let said = engine.render_export(&wide, (100_000, 576), None).err().expect("an error").to_string();
    assert!(said.contains("can't make a 100000 × 576 picture"), "{said}");
}

/// Issue #21's driver hands pictures back sRGB-encoded (a flat [200, 120,
/// 40] as [229, 182, 110]). Staged on this adapter: the engine sees it in
/// its self-test, decodes what it reads back, and its pictures are right —
/// through the Downscale alone and through the VCR and the TV.
#[test]
fn a_driver_that_reads_pictures_back_srgb_encoded_is_put_right() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    if Engine::new().is_err() {
        eprintln!("no GPU: skipped");
        return;
    }
    let mut engine = Engine::new_with_srgb_readback_quirk().expect("an engine all the same");
    assert!(engine.corrects_readback());
    let flat = |c: [u8; 4]| Image::new(64, 48, c.repeat(64 * 48));
    let spec = DownscaleSpec { width: 32, height: 24, method: DownscaleMethod::Area, line_height: 1 };
    for color in [[200u8, 120, 40, 255], [16, 90, 250, 255], [255, 255, 255, 255], [0, 0, 0, 255]] {
        engine.set_source(flat(color));
        let out = engine.render(&plain(Some(spec)), (32, 24)).expect("a picture");
        for c in 0..3 {
            // (Encoding and decoding a byte loses a level or two.)
            assert!((out.rgba[c] as i32 - color[c] as i32).abs() <= 2, "{color:?} came back {:?}", &out.rgba[..4]);
        }
    }
    // An adapter without the fault isn't touched.
    drop(engine);
    assert!(!Engine::new().expect("an engine").corrects_readback());
}
