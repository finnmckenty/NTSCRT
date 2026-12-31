//! An export is the picture the preview shows (the Mac's
//! ExportMatchesPreviewTests): the real shaders down the preview's path and
//! the export's, into the same number of pixels.
//!
//! CRT shaders draw scanlines and masks in output pixels. The preview
//! rendered at 6× the picture and up; exports rendered straight at the
//! file's size — a 640-wide picture was 6× on screen and 3× in a 1920
//! export, and with the Downscale off 1× or less, where a mask shader showed
//! only its stripes and the aperture shader was black.

use ntscrt_engine::{preview, DownscaleMethod, DownscaleSpec, Engine, Image, Settings, ShaderSpec};

/// One GPU test at a time: some drivers (the VM's GL) crash creating devices on two threads at once.
static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A picture with something for a shader to work on.
fn picture(w: u32, h: u32) -> Image {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (x as f64 / w as f64, y as f64 / h as f64);
            let wave = 0.5 + 0.35 * (u * 19.0).sin() * (v * 13.0).cos();
            let block = if ((u * 8.0) as u32 + (v * 6.0) as u32) % 3 == 0 { 0.25 } else { 0.0 };
            let c = |x: f64| (x * 255.0).clamp(0.0, 255.0) as u8;
            rgba.extend_from_slice(&[c(wave + block * 0.5), c(0.2 + 0.6 * u), c(wave * 0.8 + block), 255]);
        }
    }
    Image::new(w, h, rgba)
}

fn settings(shader: &str, downscale: Option<DownscaleSpec>) -> Option<Settings> {
    let shaders = ntscrt_engine::find_shaders()?;
    let preset = shaders.join("crt").join(format!("{shader}.slangp"));
    preset.is_file().then(|| Settings { ntsc: None, downscale, shader: Some(ShaderSpec { preset, params: Vec::new() }), frame: 1, glitch: None, digital: None })
}

fn largest_difference(a: &Image, b: &Image) -> u8 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    a.rgba.iter().zip(&b.rgba).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

fn mean_luma(i: &Image) -> f64 {
    i.rgba.chunks_exact(4).map(|p| 0.299 * p[0] as f64 + 0.587 * p[1] as f64 + 0.114 * p[2] as f64).sum::<f64>() / (i.rgba.len() / 4) as f64
}

/// Shown and exported at the same number of pixels, the two are the same
/// picture: with a mask shader and without, a small Downscale, a large one,
/// and none.
#[test]
fn an_export_is_the_previews_picture() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    let source = (960u32, 720u32);
    let down = |w: u32| Some(DownscaleSpec::for_width(w, source, DownscaleMethod::Area));
    // (Downscale, size, integer scale in the preview): with integer scale,
    // whole even multiples of the shader's picture.
    let cases = [
        (down(256), (1920u32, 1440u32), false),
        (down(256), (1024, 768), true),
        (down(320), (1920, 1440), true),
        (down(640), (1920, 1440), false),
        (down(640), (1280, 960), true),
        (down(640), (800, 600), false),
        (None, (1920, 1440), true),
        (None, (1280, 960), false),
    ];
    for shader in ["crt-aperture", "crtglow_gauss"] {
        for (downscale, size, integer) in cases {
            let Some(s) = settings(shader, downscale) else {
                eprintln!("no shaders: skipped");
                return;
            };
            let name = format!("{shader}, downscale {:?}, {size:?}, integer {integer}", downscale.map(|d| d.width));
            let input = downscale.map_or(source, |d| (d.width, d.picture_height()));
            let plan = preview::plan(input, size, integer);
            assert_eq!((plan.display_width, plan.display_height), size, "{name}: the test's size must be the preview's");
            engine.set_source(picture(source.0, source.1));
            let shown = engine.render_preview(&s, plan, false, None).expect("preview");
            engine.set_source(picture(source.0, source.1));
            let exported = engine.render_export(&s, size, None).expect("export");
            assert!(largest_difference(&shown, &exported) <= 1, "{name}: {}", largest_difference(&shown, &exported));
            assert!(mean_luma(&exported) > 20.0, "{name}: a picture, not black");
        }
    }
}

fn crop(export: &Image, (x, y): (u32, u32), (w, h): (u32, u32)) -> Image {
    assert!(x + w <= export.width && y + h <= export.height);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let start = ((row * export.width + x) * 4) as usize;
        rgba.extend_from_slice(&export.rgba[start..start + (w * 4) as usize]);
    }
    Image::new(w, h, rgba)
}

/// At 2× fit and 245.37% zoom, picking individual rows of a 6× render
/// produced a band every 53 rows. Also check a pan (+36, -36) at 3×
/// and an odd-sized view magnified beyond the shader render at 7×.
#[test]
fn integer_zoom_matches_the_visible_export_pixels() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut engine = match Engine::new() {
        Ok(engine) => engine,
        Err(error) if !cfg!(windows) => {
            eprintln!("zoom comparison skipped: {error:#}");
            return;
        }
        Err(error) => panic!("zoom comparison requires a working Windows adapter: {error:#}"),
    };
    // View size, requested zoom, expected export edge, first visible pixel.
    let cases = [
        ((1884, 1492), 2.4537266, 1920, (18, 214)),
        ((1024, 902), 1.5, 1152, (28, 161)),
        ((1023, 901), 3.56, 2688, (979, 13)),
    ];
    for shader in ["crtglow_gauss", "crt-aperture"] {
        let Some(s) = settings(shader, None) else {
            assert!(!cfg!(windows), "missing shader: {shader}");
            eprintln!("no shaders: skipped");
            return;
        };
        for (size, zoom, edge, origin) in cases {
            let plan = preview::plan((384, 384), size, true);
            assert_eq!(plan.display_multiple, 2);
            let (full, _) = plan.zoomed(true, zoom);
            assert_eq!(full, (edge, edge));
            let target = preview::PreviewTarget::Viewport { picture: full, origin, size };
            engine.set_source(picture(384, 384));
            let shown = engine.render_preview(&s, plan, target, None).expect("zoomed preview");
            engine.set_source(picture(384, 384));
            let exported = engine.render_export(&s, full, None).expect("export");
            let expected = crop(&exported, origin, size);
            assert!(mean_luma(&expected) > 20.0);
            let difference = largest_difference(&shown, &expected);
            assert!(difference <= 1, "{shader}, zoom {zoom}, {edge}px export: {difference}");
        }
    }

    // With the CRT off the visible region can match the source dimensions.
    // Neither video cache path should pass through the unzoomed frame.
    let size = (321, 239);
    let s = Settings { ntsc: None, downscale: None, digital: None, glitch: None, shader: None, frame: 0 };
    let plan = preview::plan(size, size, true);
    let (full, _) = plan.zoomed(true, 7.0);
    let origin = (195, 277);
    let target = preview::PreviewTarget::Viewport { picture: full, origin, size };
    engine.set_source(picture(size.0, size.1));
    let exported = engine.render_export(&s, full, None).expect("export without CRT");
    let expected = crop(&exported, origin, size);
    let (baked, fresh) = engine.bake_and_preview(&s, plan, target, None).expect("bake and preview");
    let cached = engine.render_preview_baked(&s, plan, target, &baked).expect("cached preview");
    assert!(largest_difference(&fresh, &expected) <= 1);
    assert!(largest_difference(&cached, &expected) <= 1);
}

/// A large still with the Downscale off: the shader is given at least two
/// rows a line, so there is a picture — in the preview and in an export
/// smaller than the still. (The aperture shader divides by the whole number
/// of rows a line: black below one, and at one for 2544 lines, whose
/// reciprocal rounds down.)
#[test]
fn a_large_picture_with_the_downscale_off_is_not_black() {
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut engine) = Engine::new() else {
        eprintln!("no GPU: skipped");
        return;
    };
    let source = (1904u32, 2544u32);
    for shader in ["crt-aperture", "crtglow_gauss"] {
        let Some(s) = settings(shader, None) else {
            eprintln!("no shaders: skipped");
            return;
        };
        let plan = preview::plan(source, (1436, 1920), true);
        assert!(plan.render_multiple >= 2);
        engine.set_source(picture(source.0, source.1));
        let shown = engine.render_preview(&s, plan, false, None).expect("preview");
        assert!(mean_luma(&shown) > 40.0, "{shader}: the preview ({})", mean_luma(&shown));
        for size in [(1436u32, 1920u32), (718, 960), (1904, 2544)] {
            let exported = engine.render_export(&s, size, None).expect("export");
            assert!(mean_luma(&exported) > 40.0, "{shader}: an export at {size:?} ({})", mean_luma(&exported));
        }
    }
}

/// Check the bytes going into the movie writer, before lossy compression.
/// Exercise both a tight readback and a padded row, including buffer reuse.
#[test]
fn movie_writer_gets_the_previews_vcr_pixels_in_order() {
    use ntscrt_engine::{codec, cpu_stages, glitch, NtscSettings};
    let _gpu = GPU.lock().unwrap_or_else(|e| e.into_inner());
    let mut preview = match Engine::new() {
        Ok(engine) => engine,
        Err(error) if !cfg!(windows) => {
            eprintln!("movie comparison skipped: {error:#}");
            return;
        }
        Err(error) => panic!("movie comparison requires a working Windows adapter: {error:#}"),
    };
    let mut movie = Engine::new().unwrap();
    let mut digital = codec::DigitalVideoRenderer::new();
    let mut tape = glitch::GlitchSettings::default();
    tape.values.insert(glitch::VCR_ID.into(), 1.0);
    tape.values.insert("tape_speed".into(), 2.0);
    tape.values.insert("tape_dropouts".into(), 0.6);
    for (i, width) in [128, 128, 130, 130, 128].into_iter().enumerate() {
        let size = (width * 2, 192);
        let mut source = picture(320, 240);
        source.rgba.rotate_left(i * 4);
        tape.values.insert("tape_generation".into(), (i % 4) as f64);
        tape.values.insert("both_fields".into(), (i % 2) as f64);
        tape.values.insert("deck_sharpness".into(), (i as f64 - 2.0) / 3.0);
        let settings = Settings {
            shader: None, frame: i + 1, digital: None, ntsc: Some(NtscSettings::Default),
            downscale: Some(DownscaleSpec { width, height: 96, method: DownscaleMethod::Area, line_height: 1 }),
            glitch: Some(glitch::GlitchFrame { settings: tape.clone(), time: i as f64 / 30.0, history: None }),
        };
        let plan = preview::PreviewPlan {
            render_width: size.0, render_height: size.1, display_width: size.0, display_height: size.1,
            display_multiple: 2, render_multiple: 2,
        };
        preview.set_source(source.clone());
        let expected = preview.render_preview(&settings, plan, false, None).unwrap();
        cpu_stages(&mut digital, &settings, &mut source, None).unwrap();
        let prepared = std::cell::Cell::new(false);
        movie.movie_frame(source, &settings, size, || prepared.set(true), |rgba| {
            assert!(prepared.get());
            assert!(rgba == expected.rgba, "movie frame {i} differed from the preview");
            Ok(())
        }).unwrap();
    }
}
