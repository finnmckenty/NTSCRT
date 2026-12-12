//! Asks for frames the way a host can — shuffled, and jumping far — and
//! checks every one matches the same frame rendered in order, timing both.
//!
//! cargo run --release -p ntscrt-ae-glitch --example order-bench -- [width height seconds]

use std::time::Instant;

use ntscrt_ae_glitch::core::{self, TimingHistory};
use ntscrt_engine::glitch::{GlitchSettings, PARAMS};

fn bars(w: usize, h: usize) -> Vec<u8> {
    let colors = [[192, 192, 192], [192, 192, 0], [0, 192, 192], [0, 192, 0], [192, 0, 192], [192, 0, 0], [0, 0, 192]];
    let mut px = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let c = if y > h * 3 / 4 { [(x * 255 / w) as u8; 3] } else { colors[x * 7 / w] };
            px.extend_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    px
}

fn look(name: &str) -> GlitchSettings {
    let mut s = GlitchSettings::default();
    let set = |s: &mut GlitchSettings, k: &str, v: f64| {
        s.values.insert(k.into(), v);
    };
    match name {
        "rolling" => {
            set(&mut s, "vertical_hold", 0.35);
            set(&mut s, "horizontal_hold", 0.2);
            set(&mut s, "signal_strength", 0.45);
        }
        "vcr" => {
            set(&mut s, "vcr", 1.0);
            set(&mut s, "tape_wear", 0.6);
            set(&mut s, "tape_creases", 0.5);
            set(&mut s, "tape_sticky", 0.5);
            set(&mut s, "transport_flutter", 0.4);
            set(&mut s, "tape_speed", 2.0);
        }
        _ => unreachable!(),
    }
    s
}

fn checksum(px: &[u8]) -> u64 {
    px.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let w: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(1920);
    let h: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(1080);
    let secs: f64 = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(10.0);
    let fps = 30000.0 / 1001.0;
    let fd = 1.0 / fps;
    let n = (secs * fps) as usize;
    let src = bars(w, h);
    println!("{}  {w}×{h}, {n} frames ({secs} s)", core::adapter_name());

    for name in ["rolling", "vcr", "keyframed"] {
        // "keyframed": the rolling look with vertical hold ramping 0 → 0.5.
        let settings_at = |i: usize| {
            if name == "keyframed" {
                let mut s = look("rolling");
                s.values.insert("vertical_hold".into(), 0.5 * i as f64 / n as f64);
                s
            } else {
                look(name)
            }
        };
        let history_to = |_i: usize| -> Option<TimingHistory> {
            if name != "keyframed" {
                return None;
            }
            let ids: Vec<&'static str> = PARAMS.iter().filter(|p| ntscrt_engine::glitch::params::is_timing(p.id)).map(|p| p.id).collect();
            let frames = (0..n).map(|k| { let s = settings_at(k); ids.iter().map(|id| s.get(id)).collect() }).collect();
            Some(TimingHistory { frame_duration: fd, ids, frames })
        };
        let render = |i: usize| {
            let mut px = src.clone();
            core::process(&mut px, w, h, i as f64 * fd, &settings_at(i), history_to(i)).expect("process");
            checksum(&px)
        };

        core::clear_pool();
        let t = Instant::now();
        let in_order: Vec<u64> = (0..n).map(render).collect();
        let seq_ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;

        // Shuffled (a fixed LCG so runs compare), cold pool.
        let mut order: Vec<usize> = (0..n).collect();
        let mut x = 12345u64;
        for i in (1..n).rev() {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            order.swap(i, (x >> 33) as usize % (i + 1));
        }
        core::clear_pool();
        let t = Instant::now();
        let mut worst = 0.0f64;
        let mut mismatches = 0;
        for &i in &order {
            let f = Instant::now();
            if render(i) != in_order[i] {
                mismatches += 1;
            }
            worst = worst.max(f.elapsed().as_secs_f64() * 1000.0);
        }
        let shuf_ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;

        // Cold: one frame at the end, nothing simulated yet (a render
        // farm's first frame, or a scrub straight to the end).
        core::clear_pool();
        let t = Instant::now();
        let last = render(n - 1);
        let cold_ms = t.elapsed().as_secs_f64() * 1000.0;

        let changed = in_order.iter().filter(|c| **c != checksum(&src)).count();
        println!(
            "{name:>9}: in order {seq_ms:.1} ms/frame · shuffled {shuf_ms:.1} ms/frame (worst {worst:.0} ms) · cold jump to {secs:.0} s {cold_ms:.0} ms · {} of {n} frames differ by order{} · {changed} frames changed",
            mismatches,
            if last == in_order[n - 1] { "" } else { " · COLD JUMP DIFFERS" },
        );
    }
}
