//! Count *creations*, not just live objects at the end of the frame. In
//! #41 the count stayed flat while three 3840 × 2880 textures turned over
//! each frame. Run in a separate test binary for its own wgpu logger.

use ntscrt_engine::{find_shaders, preview, Engine, Image, Settings, ShaderSpec};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Creations(AtomicUsize);
static TEXTURES: Creations = Creations(AtomicUsize::new(0));

impl log::Log for Creations {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.target().starts_with("wgpu_core::device::")
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) && record.args().to_string().starts_with("Device::create_texture(") {
            self.0.fetch_add(1, Relaxed);
        }
    }

    fn flush(&self) {}
}

#[test]
fn warm_crt_reuses_its_passes_and_output_across_preview_and_export() {
    log::set_logger(&TEXTURES).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    let (Some(root), Ok(mut engine)) = (find_shaders(), Engine::new()) else {
        assert!(!cfg!(windows), "Windows requires the shaders and a working adapter");
        eprintln!("no shaders or GPU: skipped");
        return;
    };
    let source = Image::new(320, 240, [45, 85, 120, 255].repeat(320 * 240));
    engine.set_source(source);
    for preset in ["crt-hyllian", "crtglow_lanczos"] {
        let mut s = Settings {
            ntsc: None, downscale: None, digital: None, glitch: None, frame: 1,
            shader: Some(ShaderSpec { preset: root.join(format!("crt/{preset}.slangp")), params: vec![] }),
        };
        let plan = preview::plan((320, 240), (700, 525), true);
        TEXTURES.0.store(0, Relaxed);
        let first = engine.render_preview(&s, plan, false, None).unwrap();
        assert!(TEXTURES.0.swap(0, Relaxed) > 1, "the allocation trace must be active");
        let repeat = engine.render_preview(&s, plan, false, None).unwrap();
        assert!(first == repeat);
        assert_eq!(TEXTURES.0.swap(0, Relaxed), 1, "{preset}: only the display texture");
        s.frame += 1;
        let fit = preview::plan((320, 240), (700, 525), false);
        let resized = engine.render_preview(&s, fit, false, None).unwrap();
        assert_eq!(TEXTURES.0.swap(0, Relaxed), 1, "{preset}: changing Integer Scale");
        let export = engine.render_export(&s, (700, 525), None).unwrap();
        assert!(resized == export);
        assert_eq!(TEXTURES.0.swap(0, Relaxed), 1, "{preset}: only the export texture");
    }
}
