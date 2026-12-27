use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=src/pregenerated.rs");
    println!("cargo:rerun-if-env-changed=NTSCRT_OFX_REGEN");

    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Bindings are checked in (src/pregenerated.rs), so a normal build needs
    // no LLVM. Set NTSCRT_OFX_REGEN=1 and build with --features regen (and a
    // libclang available) to regenerate them from vendor/openfx's headers.
    if env::var("NTSCRT_OFX_REGEN").as_deref() == Ok("1") && env::var("CARGO_FEATURE_REGEN").is_ok()
    {
        #[cfg(feature = "regen")]
        {
            let bindings = bindgen::Builder::default()
                .header("wrapper.h")
                // libc headers some hosts lack (the libclang wheel ships none);
                // the stubs only cover stdbool.h, stddef.h and limits.h.
                .clang_arg("-Ibindgen-stubs")
                .blocklist_function("OfxGetNumberOfPlugins")
                .blocklist_function("OfxGetPlugin")
                // We wrap the OfxStatus enum in a newtype struct so we can annotate it with #[must_use].
                .blocklist_type("OfxStatus")
                .blocklist_var("kOfxStat.+")
                .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
                .generate_cstr(true)
                .generate()
                .expect("Unable to generate bindings");
            bindings
                .write_to_file(out_path.join("bindings.rs"))
                .expect("Couldn't write bindings!");
        }
        #[cfg(not(feature = "regen"))]
        panic!("NTSCRT_OFX_REGEN=1 needs the regen feature (which pulls in bindgen): cargo build --features regen");
    } else {
        std::fs::copy(
            std::path::Path::new("src/pregenerated.rs"),
            out_path.join("bindings.rs"),
        )
        .expect("checked-in OpenFX bindings (src/pregenerated.rs) are missing; build with --features regen and NTSCRT_OFX_REGEN=1 to regenerate them");
    }
}
