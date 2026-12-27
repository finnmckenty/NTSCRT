// Use the pinned submodule directly except for the scheduling changes in ntsc.rs.
#[path = "../../ntsc-rs/crates/ntscrs/src"]
mod upstream {
    pub(crate) mod filter;
    pub(crate) mod noise;
    pub(crate) mod random;
    pub mod settings;
    pub(crate) mod shift;
    pub(crate) mod thread_pool;
    pub mod yiq_fielding;
}

pub use settings::standard::{NtscEffect, NtscEffectFullSettings};
use upstream::{filter, noise, random, shift, thread_pool};
pub use upstream::{settings, yiq_fielding};

mod ntsc {
    include!(concat!(env!("OUT_DIR"), "/ntsc.rs"));
}
