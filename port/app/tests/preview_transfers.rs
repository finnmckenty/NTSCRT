//! Count transfers even when the engine reuses its textures and buffers.
//! This test binary owns the process-wide wgpu logger.
use ntscrt_engine::{preview, DownscaleMethod, DownscaleSpec, Engine, Image, NtscSettings, Settings};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Transfers {
    uploads: AtomicUsize,
    reads: AtomicUsize,
    submits: AtomicUsize,
}

static GPU: Transfers = Transfers {
    uploads: AtomicUsize::new(0),
    reads: AtomicUsize::new(0),
    submits: AtomicUsize::new(0),
};

impl log::Log for Transfers {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        meta.target().starts_with("wgpu_core::")
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let counter = match record.args().to_string().as_str() {
                "Queue::write_texture" => &self.uploads,
                "Queue::submit" => &self.submits,
                s if s.starts_with("CommandEncoder::copy_texture_to_buffer ") => &self.reads,
                _ => return,
            };
            counter.fetch_add(1, Relaxed);
        }
    }

    fn flush(&self) {}
}

fn transfers() -> (usize, usize, usize) {
    (GPU.uploads.swap(0, Relaxed), GPU.reads.swap(0, Relaxed), GPU.submits.swap(0, Relaxed))
}

#[test]
fn cache_only_transfers_pixels_the_gpu_needs_to_process() {
    log::set_logger(&GPU).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    let Ok(mut engine) = Engine::new() else {
        assert!(!cfg!(windows), "Windows requires a working adapter");
        return;
    };
    let size = (67, 41);
    let picture = |n: u8| Image::new(size.0, size.1, (0..67 * 41 * 4).map(|i| (i as u8).wrapping_add(n)).collect());
    let mut s = Settings { ntsc: None, digital: None, downscale: None, glitch: None, shader: None, frame: 0 };
    let native = preview::plan(size, size, true);
    let fit = preview::plan(size, (88, 54), false);

    // Positive control for the trace hooks. Downscale runs on the GPU.
    transfers();
    engine.set_source(picture(0));
    s.downscale = Some(DownscaleSpec::for_width(32, size, DownscaleMethod::Area));
    assert_eq!(engine.bake(&s, None).unwrap().width, 32);
    assert_eq!(transfers(), (1, 1, 1), "one upload, readback and submission");
    s.downscale = None;
    if engine.raw_readback() {
        // A paused clip fills its cache with successive decoded frames.
        for n in 1..=12 {
            engine.set_source(picture(n));
            assert!(engine.bake(&s, None).unwrap() == picture(n));
        }
        assert_eq!(transfers(), (0, 0, 0), "idle cache fill");

        engine.set_source(picture(20));
        let (baked, shown) = engine.bake_and_preview(&s, native, false, None).unwrap();
        assert!(baked == picture(20) && shown == baked);
        assert!(engine.render_preview_baked(&s, native, false, &baked).unwrap() == baked);
        assert_eq!(transfers(), (0, 0, 0), "native-size frame and cached replay");

        // The playback producer already applied the CPU stages. Compare
        // needs the clean source, but the cache needs the processed pixels.
        s.ntsc = Some(NtscSettings::Default);
        engine.set_prepared(picture(30), picture(31), &s);
        let (baked, shown) = engine.bake_and_preview(&s, fit, false, None).unwrap();
        assert!(baked == picture(31) && engine.source_image() == Some(&picture(30)));
        assert_eq!(transfers(), (1, 1, 1), "read the resized preview only");
        assert!(engine.render_preview_baked(&s, fit, false, &baked).unwrap() == shown);
        transfers();
        engine.set_source(picture(40));
        let processed = engine.bake(&s, None).unwrap();
        assert_eq!(transfers(), (0, 0, 0), "NTSC is a CPU stage");
        assert!(engine.render(&s, size).unwrap() == processed);
    }
    drop(engine);

    // A driver with the sRGB quirk still needs the original conversion.
    let mut engine = Engine::new_with_srgb_readback_quirk().unwrap();
    s.ntsc = None;
    engine.set_source(picture(50));
    let reference = engine.render(&s, size).unwrap();
    transfers();
    engine.set_source(picture(50));
    assert!(engine.bake(&s, None).unwrap() == reference);
    assert_eq!(transfers(), (1, 1, 1), "corrected readback");
}
