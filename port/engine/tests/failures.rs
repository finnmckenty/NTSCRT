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
