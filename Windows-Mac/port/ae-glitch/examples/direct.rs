//! A frame straight through `core` (no host): checks the plugin's output.
//! direct <in.png> <out.png> <seconds>   (the bench's "rolling" knobs)
use ntscrt_ae_glitch::core;
use ntscrt_engine::glitch::GlitchSettings;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let img = image::open(&a[0]).expect("open").to_rgba8();
    let (w, h) = (img.width() as usize, img.height() as usize);
    let mut px = img.into_raw();
    let mut s = GlitchSettings::default();
    for (k, v) in [("vertical_hold", 0.35), ("horizontal_hold", 0.2), ("signal_strength", 0.45)] {
        s.values.insert(k.into(), v);
    }
    core::process(&mut px, w, h, a[2].parse().unwrap(), &s, None).expect("process");
    image::RgbaImage::from_raw(w as u32, h as u32, px).unwrap().save(&a[1]).expect("save");
}
