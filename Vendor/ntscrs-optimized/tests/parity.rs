// Compare with the actual pinned upstream crate on each architecture. A
// golden file from one SIMD implementation would not test this contract.
use std::time::Instant;

fn pixels(w: usize, h: usize) -> Vec<u8> {
    (0..4 * w * h)
        .map(|i| ((i * 73) ^ (i / 29)) as u8)
        .collect()
}

#[test]
fn matches_upstream_on_all_fields_and_demodulators() {
    for (width, height) in [(319, 1), (16, 17), (64, 32), (127, 71)] {
        let source = pixels(width, height);
        for field in 0..6u8 {
            for demod in 0..4u8 {
                let frame = (field * 4 + demod) as usize;
                macro_rules! render {
                    ($lib:ident, $format:ident) => {{
                        let mut bytes = source.clone();
                        let mut effect = $lib::NtscEffect::default();
                        effect.random_seed = 33 + frame as i32;
                        effect.use_field = field.try_into().unwrap();
                        effect.chroma_demodulation = demod.try_into().unwrap();
                        effect.apply_effect_to_buffer::<$lib::yiq_fielding::$format, u8>(
                            (width, height),
                            &mut bytes,
                            frame,
                            [1.0; 2],
                        );
                        bytes
                    }};
                }
                for (a, b) in [
                    (render!(reference, Bgrx), render!(ntsc_rs, Bgrx)),
                    (render!(reference, Rgbx), render!(ntsc_rs, Rgbx)),
                ] {
                    let first = a.iter().zip(&b).position(|(a, b)| a != b);
                    assert_eq!(first, None, "{width}x{height} field {field} demod {demod}");
                }
            }
        }
    }
}

#[test]
#[ignore = "timing test, run with --release --ignored --nocapture"]
fn benchmark_ntsc() {
    for (w, h) in [(1920, 1080), (3840, 2160)] {
        let pixels = pixels(w, h);
        let mut before = Vec::new();
        let mut after = Vec::new();
        let original = reference::NtscEffect::default();
        let optimized = ntsc_rs::NtscEffect::default();
        for frame in 0..21 {
            macro_rules! timed {
                ($engine:ident, $lib:ident, $samples:ident) => {{
                    let mut image = pixels.clone();
                    let start = Instant::now();
                    $engine.apply_effect_to_buffer::<$lib::yiq_fielding::Rgbx, u8>(
                        (w, h),
                        &mut image,
                        frame,
                        [1.0; 2],
                    );
                    if frame > 0 {
                        $samples.push(start.elapsed().as_micros());
                    }
                    image
                }};
            }
            let (a, b) = if frame % 2 == 0 {
                (
                    timed!(original, reference, before),
                    timed!(optimized, ntsc_rs, after),
                )
            } else {
                (
                    timed!(optimized, ntsc_rs, after),
                    timed!(original, reference, before),
                )
            };
            assert!(a == b, "{w}x{h} frame {frame}");
        }
        before.sort();
        after.sort();
        println!(
            "{w}x{h}, 20 frames, median before/after in us: {} / {}",
            (before[9] + before[10]) / 2,
            (after[9] + after[10]) / 2
        );
    }
}
