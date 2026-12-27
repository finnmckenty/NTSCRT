// Both the Windows engine and the Mac bridge build this same copy.
// Leave the pinned upstream checkout untouched, even during parallel builds.
use std::{env, fs, io, path::Path, process::Command};

fn main() -> io::Result<()> {
    let src = "../ntsc-rs/crates/ntscrs/src/ntsc.rs";
    println!("cargo:rerun-if-changed={src}");
    println!("cargo:rerun-if-changed=ntsc.patch");
    let out = env::var_os("OUT_DIR").unwrap();
    fs::write(
        Path::new(&out).join("ntsc.rs"),
        fs::read_to_string(src)?.replace("\r\n", "\n"),
    )?;
    let status = Command::new("git")
        .current_dir(&out)
        .args(["apply", "--no-index", "--ignore-space-change"])
        .arg(env::current_dir()?.join("ntsc.patch"))
        .status()?;
    assert!(
        status.success(),
        "ntsc.patch no longer applies to the pinned ntsc-rs"
    );
    Ok(())
}
