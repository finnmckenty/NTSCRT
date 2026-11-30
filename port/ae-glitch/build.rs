//! The PiPL resource After Effects and Premiere read to list the effect.
use std::ffi::OsStr;

#[rustfmt::skip]
fn main() {
    let mac = std::env::var_os("CARGO_CFG_TARGET_OS").as_deref() == Some(OsStr::new("macos"));
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() && !mac {
        return;
    }
    use pipl::*;
    pipl::plugin_build(vec![
        Property::Kind(PIPLType::AEEffect),
        Property::Name("NTSCRT Glitch"),
        Property::Category("NTSCRT"),
        #[cfg(target_os = "windows")]
        Property::CodeWin64X86("EffectMain"),
        #[cfg(target_os = "macos")]
        Property::CodeMacIntel64("EffectMain"),
        #[cfg(target_os = "macos")]
        Property::CodeMacARM64("EffectMain"),
        Property::AE_PiPL_Version { major: 2, minor: 0 },
        Property::AE_Effect_Spec_Version { major: 13, minor: 28 },
        Property::AE_Effect_Version { version: 0, subversion: 1, bugversion: 0, stage: Stage::Develop, build: 1 },
        Property::AE_Effect_Info_Flags(0),
        Property::AE_Effect_Global_OutFlags(
            // The picture moves on its own (rolling, tape flaws): every frame differs.
            OutFlags::NonParamVary |
            // Knobs are read at other times (keyframed timing history).
            OutFlags::WideTimeInput |
            OutFlags::DeepColorAware
        ),
        Property::AE_Effect_Global_OutFlags_2(
            OutFlags2::SupportsSmartRender |
            OutFlags2::FloatColorAware |
            OutFlags2::AutomaticWideTimeInput |
            OutFlags2::SupportsThreadedRendering |
            OutFlags2::SupportsGetFlattenedSequenceData
        ),
        Property::AE_Effect_Match_Name("NTSCRT Glitch"),
        Property::AE_Reserved_Info(8),
        Property::AE_Effect_Support_URL("https://github.com/finnmckenty/NTSCRT"),
    ]);
}
