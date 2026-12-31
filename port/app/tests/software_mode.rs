// Exercise the actual Windows executable, not just the adapter policy.
// A separate process avoids mutating process-wide graphics mode in parallel tests.
#[cfg(windows)]
#[test]
fn software_mode_renders_digital_video_with_conflicting_hardware_preference() {
    use std::{fs, process::Command};
    let temp = std::env::temp_dir().join(format!("ntscrt-warp-test-{}", std::process::id()));
    fs::create_dir_all(&temp).unwrap();
    let source = temp.join("source.png");
    let output = temp.join("output.png");
    let _ = fs::remove_file(&output);
    image::RgbaImage::from_fn(64, 48, |x, y| {
        image::Rgba([(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8, 255])
    }).save(&source).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_ntscrt"))
        .env("NTSCRT_GRAPHICS_MODE", "software")
        .env("NTSCRT_BACKEND", "vulkan")
        .env("NTSCRT_CRASH_DIR", &temp)
        .env("NTSCRT_NO_ALERTS", "1")
        .arg("render").arg(&source).arg("-o").arg(&output)
        .args(["--look", "Toy camera", "--long-edge", "128"])
        .output().unwrap();
    assert!(result.status.success(), "{result:?}");
    let image = image::open(&output).unwrap();
    assert!(image.width() > 0 && image.height() > 0);
    let _ = fs::remove_dir_all(&temp);
}
