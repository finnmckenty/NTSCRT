//! Run the same test on both revisions with NTSCRT_PROFILE_DIR set to
//! separate directories. See docs/librashader-comparison.md for details.
use super::*;
use std::fs;

fn sample(engine: &Engine, preset: &str, phase: &str) {
    let c = engine.device.get_internal_counters().hal;
    let report = engine.device.generate_allocator_report();
    eprintln!(
        "MEM,{preset},{phase},{},{},{},{},{},{}",
        c.textures.read(),
        c.buffers.read(),
        c.texture_memory.read(),
        c.buffer_memory.read(),
        report.as_ref().map_or(0, |r| r.total_allocated_bytes),
        report.as_ref().map_or(0, |r| r.total_reserved_bytes),
    );
}

// Sharp boundaries, ramps, dark areas and pixel patterns at several frequencies.
fn chart(w: u32, h: u32) -> Image {
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let r = (255 * x / w) as u8;
            let g = (255 * y / h) as u8;
            let b = ((x / 6 + y / 6) * 23) as u8;
            let mut px = match 4 * y / h {
                0 => [r, g, b, 255],
                1 => [r, r, r, 255],
                2 => [
                    (x / 120 % 2 * 255) as u8,
                    (x / 240 % 2 * 255) as u8,
                    (x / 480 % 2 * 255) as u8,
                    255,
                ],
                _ => [b, g, r, 255],
            };
            if (y / 9 + x / 9) % 5 == 0 && x < w / 3 {
                px = [12, 14, 16, 255];
            }
            rgba.extend_from_slice(&px);
        }
    }
    Image::new(w, h, rgba)
}

#[test]
#[ignore = "requires a GPU and writes raw frames to NTSCRT_PROFILE_DIR"]
fn crt_memory_and_pixels() {
    let out =
        PathBuf::from(std::env::var_os("NTSCRT_PROFILE_DIR").expect("set NTSCRT_PROFILE_DIR"));
    fs::create_dir_all(&out).unwrap();
    let shaders = find_shaders().expect("shader directory");
    let input = chart(1920, 1440);
    let mut engine = Engine::new().unwrap();
    let info = engine.adapter_info();
    eprintln!("GPU {:?} {}", info.backend, info.name);
    eprintln!("MEM,preset,phase,textures,buffers,texture_bytes,buffer_bytes,allocated_bytes,reserved_bytes");
    let mut tape = glitch::GlitchSettings::default();
    tape.values.insert(glitch::VCR_ID.to_owned(), 1.);
    let selected = std::env::var("NTSCRT_PROFILE_PRESET").ok();
    for (id, _, rel) in std::iter::once(("off", "", "")).chain(CRT_SHADERS) {
        if selected
            .as_ref()
            .is_some_and(|list| !list.split(',').any(|s| s == id))
        {
            continue;
        }
        let save = |name: &str, frame: Image| {
            let path = out.join(format!("{id}-{name}-{}x{}.rgba", frame.width, frame.height));
            fs::write(path, frame.rgba).unwrap();
        };
        sample(&engine, id, "idle");
        let mut s = Settings {
            ntsc: None,
            downscale: Some(DownscaleSpec::for_width(
                640,
                (1920, 1440),
                DownscaleMethod::Area,
            )),
            digital: None,
            glitch: Some(glitch::GlitchFrame {
                settings: tape.clone(),
                time: 0.,
                history: None,
            }),
            frame: 0,
            shader: (id != "off").then(|| ShaderSpec {
                preset: shaders.join(rel),
                params: app_shader_defaults(id),
            }),
        };
        for (n, phase) in ["first", "warm", "fit"].into_iter().enumerate() {
            s.frame = n;
            s.glitch.as_mut().unwrap().time = n as f64 / 50.;
            let plan = preview::plan((640, 480), (1504, 1128), n != 2);
            engine.set_source(input.clone());
            let (_, picture) = engine.bake_and_preview(&s, plan, false, None).unwrap();
            engine.poll_device(wgpu::PollType::Poll).unwrap();
            sample(&engine, id, phase);
            save(phase, picture);
        }
        save(
            "export",
            engine.render_export(&s, (1920, 1440), None).unwrap(),
        );
        sample(&engine, id, "export");
        s.glitch = None;
        s.frame = 1;
        s.downscale = Some(DownscaleSpec::for_width(
            320,
            (1920, 1440),
            DownscaleMethod::Area,
        ));
        save("plain", engine.render(&s, (1280, 960)).unwrap());
        s.ntsc = Some(NtscSettings::Default);
        save("ntsc", engine.render(&s, (1280, 960)).unwrap());
        engine.forget_source();
        engine.poll_device(wgpu::PollType::Poll).unwrap();
        sample(&engine, id, "clear");
    }
}
