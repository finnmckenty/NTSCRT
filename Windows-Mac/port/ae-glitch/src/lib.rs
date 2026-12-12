//! Spike: NTSCRT's Glitch stage (the TV receiver) and VCR stage as one
//! After Effects / Premiere Pro effect. `core` is host-independent; `ae` is
//! the Adobe SDK glue (Mac and Windows only).

pub mod core;

#[cfg(any(windows, target_os = "macos"))]
mod ae_glue;
