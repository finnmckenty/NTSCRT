//! NTSCRT as an OpenFX effect: the Windows engine (`ntscrt-engine`: Digital
//! video, ntsc-rs, downscale, Glitch/VCR, librashader CRT shaders) behind a
//! classic OFX image-effect interface, so DaVinci Resolve — and any other
//! OFX host — can run the whole pipeline on the timeline.
//!
//! Structure and entry points follow ntsc-rs's own OpenFX plugin
//! (crates/openfx-plugin, MIT OR ISC OR Apache-2.0 by valadaptive); the
//! parameter surface and the render path are NTSCRT's own, built from its
//! stage descriptors so the controls match the app and the CLI one for one.

#![allow(non_snake_case)] // OFX's action arguments are inArgs/outArgs

mod bindings;
mod params;
mod render;

use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::{Mutex, OnceLock},
};

use bindings::*;
use ntscrt_engine::{backend_name, Engine, Image};
use params::{table, Kind, StringMode};
use render::{Components, Depth, Val, Vals, ValsExt};

// ---- Debug logging (temporary diagnostics, safe to remove) ----
// Hosts like Resolve run as GUI processes that often capture no stderr, so
// plugin errors vanish. Every step of the render path therefore also appends
// to a log file, so the last line shows the step that failed.
fn olog(msg: &str) {
    use std::io::Write as _;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("ntscrt_ofx_debug.log"))
    else {
        return;
    };
    // One write per line: the host calls actions on several threads at once,
    // and a line written piece by piece comes out interleaved with another's.
    let _ = file.write_all(format!("[{ts}] [NTSCRT] {msg}\n").as_bytes());
}

/// This thread's Windows id, as Resolve's own debug log prints it on every
/// line (`[0x0000abcd]`), so the two logs can be read side by side.
fn tid() -> u32 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    unsafe { GetCurrentThreadId() }
}

/// E4: make the wgpu device during instance creation, not at the first
/// render — E1 showed device creation on the render thread and the Packer's
/// first GL-interop registration on the same thread 64 ms apart, and only
/// the one that went together failed. A failure here is not fatal: the
/// engine is left unmade and the first render retries lazily.
fn precreate_engine() {
    olog(&format!("create-instance: pre-creating the engine tid=0x{:04x}", tid()));
    match with_engine(|_| Ok(())) {
        Ok(()) => olog("create-instance: engine pre-created OK"),
        Err(e) => olog(&format!(
            "create-instance: engine pre-creation failed (first render will retry): {e:#}"
        )),
    }
}

static PLUGIN_INFO: OnceLock<OfxPlugin> = OnceLock::new();
// The plugin struct is a static table of function pointers and strings.
unsafe impl Send for OfxPlugin {}
unsafe impl Sync for OfxPlugin {}
static SHARED: OnceLock<Shared> = OnceLock::new();

struct Shared {
    property_suite: &'static OfxPropertySuiteV1,
    image_effect_suite: &'static OfxImageEffectSuiteV1,
    parameter_suite: &'static OfxParameterSuiteV1,
}

// The suites are immutable host-owned tables of function pointers; sharing
// them across threads is exactly what the host guarantees it supports.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

/// One engine for the whole plugin: OFX hosts render one effect at a time
/// (we declare FullySafe), and the engine owns the GPU device the pipeline
/// runs on. Pixels cross on the CPU; the heavy stages stay on the GPU.
static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn with_engine<T>(f: impl FnOnce(&mut Engine) -> Result<T, anyhow::Error>) -> Result<T, anyhow::Error> {
    let mut guard = ENGINE.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        olog(&format!("engine: creating wgpu device (first render) tid=0x{:04x}", tid()));
        match Engine::new() {
            Ok(mut engine) => {
                // Which graphics system the device ended up on. Every backend
                // is loaded and its adapters looked over before one is picked.
                let info = engine.adapter_info();
                olog(&format!(
                    "engine: created OK on {} ({}; {:?}; driver {} {}) tid=0x{:04x}",
                    backend_name(info.backend),
                    info.name,
                    info.device_type,
                    info.driver,
                    info.driver_info,
                    tid()
                ));
                // A far scrub re-simulates the Glitch receiver on a thread of
                // its own instead of stalling the render; the exact picture
                // lands on the next render of that frame.
                engine.glitch_in_background = true;
                *guard = Some(engine);
            }
            Err(e) => {
                olog(&format!("engine: creation FAILED: {e:#}"));
                return Err(e);
            }
        }
    }
    let result = f(guard.as_mut().unwrap());
    if let Err(e) = &result {
        olog(&format!("engine: render FAILED: {e:#}"));
    }
    result
}

type OfxResult<T> = Result<T, OfxStatus>;

fn suites() -> &'static Shared {
    SHARED.get().expect("NTSCRT: host did not call setHost")
}

unsafe fn set_host_info_inner(host: *mut OfxHost) -> OfxResult<()> {
    if let Some(host_struct) = host.as_ref() {
        let host = host_struct.host.as_ref().ok_or(OfxStat::kOfxStatFailed)?;
        let fetchSuite = host_struct.fetchSuite.ok_or(OfxStat::kOfxStatFailed)?;
        let property_suite = (fetchSuite)(host as *const _ as _, kOfxPropertySuite.as_ptr(), 1)
            as *const OfxPropertySuiteV1;
        let image_effect_suite =
            (fetchSuite)(host as *const _ as _, kOfxImageEffectSuite.as_ptr(), 1)
                as *const OfxImageEffectSuiteV1;
        let parameter_suite = (fetchSuite)(host as *const _ as _, kOfxParameterSuite.as_ptr(), 1)
            as *const OfxParameterSuiteV1;

        SHARED
            .set(Shared {
                property_suite: property_suite.as_ref().ok_or(OfxStat::kOfxStatFailed)?,
                image_effect_suite: image_effect_suite.as_ref().ok_or(OfxStat::kOfxStatFailed)?,
                parameter_suite: parameter_suite.as_ref().ok_or(OfxStat::kOfxStatFailed)?,
            })
            .map_err(|_| OfxStat::kOfxStatFailed)?;
        Ok(())
    } else {
        Err(OfxStat::kOfxStatFailed)
    }
}

unsafe extern "C" fn set_host_info(host: *mut OfxHost) {
    olog("setHost: fetching suites");
    if let Err(e) = set_host_info_inner(host) {
        olog(&format!("setHost: FAILED ({e:?})"));
        panic!("NTSCRT: host did not provide the required suites");
    }
    olog("setHost: suites fetched OK");
    // Said the once, at the top of the log: which render path this session takes.
    render::null_render();
}

// ---- Actions ----

unsafe fn action_describe(descriptor: OfxImageEffectHandle) -> OfxResult<()> {
    let sh = suites();
    let propSetString = sh.property_suite.propSetString.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetInt = sh.property_suite.propSetInt.ok_or(OfxStat::kOfxStatFailed)?;
    let mut effectProps: OfxPropertySetHandle = ptr::null_mut();
    (sh.image_effect_suite.getPropertySet.ok_or(OfxStat::kOfxStatFailed)?)(descriptor, &mut effectProps)
        .ofx_ok()?;

    propSetString(effectProps, kOfxPropLabel.as_ptr(), 0, c"NTSCRT".as_ptr()).ofx_ok()?;
    propSetString(effectProps, kOfxImageEffectPluginPropGrouping.as_ptr(), 0, c"Filter".as_ptr())
        .ofx_ok()?;

    propSetString(
        effectProps,
        kOfxImageEffectPropSupportedContexts.as_ptr(),
        0,
        kOfxImageEffectContextFilter.as_ptr(),
    )
    .ofx_ok()?;
    // Resolve looks the plugin up in the general context too.
    propSetString(
        effectProps,
        kOfxImageEffectPropSupportedContexts.as_ptr(),
        1,
        kOfxImageEffectContextGeneral.as_ptr(),
    )
    .ofx_ok()?;

    // The engine takes RGBA8, but the conversions here handle everything an
    // OFX host hands over, so the host never has to convert for us.
    for (i, depth) in [kOfxBitDepthFloat, kOfxBitDepthShort, kOfxBitDepthByte].into_iter().enumerate() {
        propSetString(effectProps, kOfxImageEffectPropSupportedPixelDepths.as_ptr(), i as i32, depth.as_ptr())
            .ofx_ok()?;
    }

    propSetString(
        effectProps,
        kOfxImageEffectPluginRenderThreadSafety.as_ptr(),
        0,
        kOfxImageEffectRenderFullySafe.as_ptr(),
    )
    .ofx_ok()?;
    propSetInt(effectProps, kOfxImageEffectPluginPropHostFrameThreading.as_ptr(), 0, 0).ofx_ok()?;
    // Whole images only: the pipeline works on complete fields/frames.
    propSetInt(effectProps, kOfxImageEffectPropSupportsTiles.as_ptr(), 0, 0).ofx_ok()?;

    Ok(())
}

unsafe fn define_params(param_set: OfxParamSetHandle) -> OfxResult<()> {
    let sh = suites();
    let paramDefine = sh.parameter_suite.paramDefine.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetString = sh.property_suite.propSetString.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetInt = sh.property_suite.propSetInt.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetDouble = sh.property_suite.propSetDouble.ok_or(OfxStat::kOfxStatFailed)?;

    for def in &table().defs {
        let mut props: OfxPropertySetHandle = ptr::null_mut();
        let type_name = match &def.kind {
            Kind::Group => kOfxParamTypeGroup,
            Kind::Bool { .. } => kOfxParamTypeBoolean,
            Kind::Double { .. } => kOfxParamTypeDouble,
            Kind::Int { .. } => kOfxParamTypeInteger,
            Kind::Choice { .. } => kOfxParamTypeChoice,
            Kind::String { .. } => kOfxParamTypeString,
        };
        paramDefine(param_set, type_name.as_ptr(), def.id.as_ptr(), &mut props).ofx_ok()?;
        if props.is_null() {
            return Err(OfxStat::kOfxStatFailed);
        }

        propSetString(props, kOfxPropLabel.as_ptr(), 0, def.label.as_ptr()).ofx_ok()?;
        if !def.hint.is_empty() {
            propSetString(props, kOfxParamPropHint.as_ptr(), 0, def.hint.as_ptr()).ofx_ok()?;
        }
        if let Some(parent) = &def.parent {
            propSetString(props, kOfxParamPropParent.as_ptr(), 0, parent.as_ptr()).ofx_ok()?;
        }

        match &def.kind {
            Kind::Group => {}
            Kind::Bool { default } => {
                propSetInt(props, kOfxParamPropDefault.as_ptr(), 0, *default as i32).ofx_ok()?;
            }
            Kind::Double { default, min, max } => {
                propSetDouble(props, kOfxParamPropDefault.as_ptr(), 0, *default).ofx_ok()?;
                propSetDouble(props, kOfxParamPropMin.as_ptr(), 0, *min).ofx_ok()?;
                propSetDouble(props, kOfxParamPropDisplayMin.as_ptr(), 0, *min).ofx_ok()?;
                propSetDouble(props, kOfxParamPropMax.as_ptr(), 0, *max).ofx_ok()?;
                propSetDouble(props, kOfxParamPropDisplayMax.as_ptr(), 0, *max).ofx_ok()?;
            }
            Kind::Int { default, min, max } => {
                propSetInt(props, kOfxParamPropDefault.as_ptr(), 0, *default).ofx_ok()?;
                propSetInt(props, kOfxParamPropMin.as_ptr(), 0, *min).ofx_ok()?;
                propSetInt(props, kOfxParamPropDisplayMin.as_ptr(), 0, *min).ofx_ok()?;
                propSetInt(props, kOfxParamPropMax.as_ptr(), 0, *max).ofx_ok()?;
                propSetInt(props, kOfxParamPropDisplayMax.as_ptr(), 0, *max).ofx_ok()?;
            }
            Kind::Choice { options, default } => {
                for (i, option) in options.iter().enumerate() {
                    propSetString(
                        props,
                        kOfxParamPropChoiceOption.as_ptr(),
                        i as i32,
                        option.as_ptr(),
                    )
                    .ofx_ok()?;
                }
                propSetInt(props, kOfxParamPropDefault.as_ptr(), 0, *default).ofx_ok()?;
            }
            Kind::String { default, mode } => {
                let mode_name = match mode {
                    StringMode::Single => kOfxParamStringIsSingleLine,
                    StringMode::FilePath => kOfxParamStringIsFilePath,
                    StringMode::Directory => kOfxParamStringIsDirectoryPath,
                };
                propSetString(props, kOfxParamPropStringMode.as_ptr(), 0, mode_name.as_ptr())
                    .ofx_ok()?;
                propSetString(props, kOfxParamPropDefault.as_ptr(), 0, default.as_ptr()).ofx_ok()?;
            }
        }
    }
    Ok(())
}

unsafe fn action_describe_in_context(descriptor: OfxImageEffectHandle) -> OfxResult<()> {
    let sh = suites();
    let clipDefine = sh.image_effect_suite.clipDefine.ok_or(OfxStat::kOfxStatFailed)?;
    let getParamSet = sh.image_effect_suite.getParamSet.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetString = sh.property_suite.propSetString.ok_or(OfxStat::kOfxStatFailed)?;

    let mut props: OfxPropertySetHandle = ptr::null_mut();
    clipDefine(descriptor, c"Output".as_ptr(), &mut props).ofx_ok()?;
    if props.is_null() {
        return Err(OfxStat::kOfxStatFailed);
    }
    propSetString(props, kOfxImageEffectPropSupportedComponents.as_ptr(), 0, kOfxImageComponentRGBA.as_ptr())
        .ofx_ok()?;
    propSetString(props, kOfxImageEffectPropSupportedComponents.as_ptr(), 1, kOfxImageComponentRGB.as_ptr())
        .ofx_ok()?;

    let mut props: OfxPropertySetHandle = ptr::null_mut();
    clipDefine(descriptor, c"Source".as_ptr(), &mut props).ofx_ok()?;
    if props.is_null() {
        return Err(OfxStat::kOfxStatFailed);
    }
    propSetString(props, kOfxImageEffectPropSupportedComponents.as_ptr(), 0, kOfxImageComponentRGBA.as_ptr())
        .ofx_ok()?;
    propSetString(props, kOfxImageEffectPropSupportedComponents.as_ptr(), 1, kOfxImageComponentRGB.as_ptr())
        .ofx_ok()?;

    let mut param_set: OfxParamSetHandle = ptr::null_mut();
    getParamSet(descriptor, &mut param_set).ofx_ok()?;
    define_params(param_set)?;
    Ok(())
}

unsafe fn action_get_regions_of_interest(
    descriptor: OfxImageEffectHandle,
    inArgs: OfxPropertySetHandle,
    outArgs: OfxPropertySetHandle,
) -> OfxResult<()> {
    let sh = suites();
    let propGetDouble = sh.property_suite.propGetDouble.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetDoubleN = sh.property_suite.propSetDoubleN.ok_or(OfxStat::kOfxStatFailed)?;
    let clipGetHandle = sh.image_effect_suite.clipGetHandle.ok_or(OfxStat::kOfxStatFailed)?;
    let clipGetRegionOfDefinition = sh
        .image_effect_suite
        .clipGetRegionOfDefinition
        .ok_or(OfxStat::kOfxStatFailed)?;

    let mut sourceClip: OfxImageClipHandle = ptr::null_mut();
    clipGetHandle(descriptor, c"Source".as_ptr(), &mut sourceClip, ptr::null_mut()).ofx_ok()?;
    let mut sourceRoD = OfxRectD { x1: 0.0, y1: 0.0, x2: 0.0, y2: 0.0 };
    let mut time: OfxTime = 0.0;
    propGetDouble(inArgs, kOfxPropTime.as_ptr(), 0, &mut time).ofx_ok()?;
    clipGetRegionOfDefinition(sourceClip, time, &mut sourceRoD).ofx_ok()?;

    propSetDoubleN(
        outArgs,
        c"OfxImageClipPropRoI_Source".as_ptr(),
        4,
        ptr::addr_of_mut!(sourceRoD) as *mut _,
    )
    .ofx_ok()?;
    Ok(())
}

unsafe fn action_get_clip_preferences(outArgs: OfxPropertySetHandle) -> OfxResult<()> {
    let sh = suites();
    let propSetInt = sh.property_suite.propSetInt.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetString = sh.property_suite.propSetString.ok_or(OfxStat::kOfxStatFailed)?;
    // The noise animates, so every frame is worth rendering again.
    propSetInt(outArgs, kOfxImageEffectFrameVarying.as_ptr(), 0, 1).ofx_ok()?;
    propSetString(
        outArgs,
        kOfxImageEffectPropPreMultiplication.as_ptr(),
        0,
        kOfxImageOpaque.as_ptr(),
    )
    .ofx_ok()?;
    Ok(())
}

/// Every parameter's value at one moment, keyed by OFX id.
unsafe fn collect_values(param_set: OfxParamSetHandle, time: OfxTime) -> OfxResult<Vals> {
    let sh = suites();
    let paramGetHandle = sh.parameter_suite.paramGetHandle.ok_or(OfxStat::kOfxStatFailed)?;
    let paramGetValueAtTime = sh
        .parameter_suite
        .paramGetValueAtTime
        .ok_or(OfxStat::kOfxStatFailed)?;
    let paramGetValue = sh.parameter_suite.paramGetValue.ok_or(OfxStat::kOfxStatFailed)?;

    let mut out: Vals = HashMap::new();
    for def in &table().defs {
        let kind = match &def.kind {
            Kind::Group => continue,
            other => other,
        };
        let mut param: OfxParamHandle = ptr::null_mut();
        paramGetHandle(param_set, def.id.as_ptr(), &mut param, ptr::null_mut()).ofx_ok()?;
        let value = match kind {
            Kind::Bool { .. } => {
                let mut v: c_int = 0;
                paramGetValueAtTime(param, time, ptr::addr_of_mut!(v).cast::<c_void>()).ofx_ok()?;
                Val::Bool(v != 0)
            }
            Kind::Int { .. } | Kind::Choice { .. } => {
                let mut v: c_int = 0;
                paramGetValueAtTime(param, time, ptr::addr_of_mut!(v).cast::<c_void>()).ofx_ok()?;
                Val::Int(v)
            }
            Kind::Double { .. } => {
                let mut v: f64 = 0.0;
                paramGetValueAtTime(param, time, ptr::addr_of_mut!(v).cast::<c_void>()).ofx_ok()?;
                Val::Double(v)
            }
            Kind::String { .. } => {
                // String values go through the (variadic) paramGetValue; the
                // returned char* is owned by the parameter.
                let mut cstr: *mut c_char = ptr::null_mut();
                paramGetValue(param, ptr::addr_of_mut!(cstr)).ofx_ok()?;
                Val::Str(if cstr.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(cstr).to_string_lossy().into_owned()
                })
            }
            Kind::Group => unreachable!(),
        };
        out.insert(def.id.to_string_lossy().into_owned(), value);
    }
    Ok(out)
}

struct OfxClipImage(OfxPropertySetHandle);

impl Drop for OfxClipImage {
    fn drop(&mut self) {
        let sh = suites();
        if let Some(release) = sh.image_effect_suite.clipReleaseImage {
            unsafe { let _ = release(self.0); }
        }
    }
}

fn clip_depth(name: &CStr) -> OfxResult<Depth> {
    match name {
        n if n == kOfxBitDepthByte => Ok(Depth::U8),
        n if n == kOfxBitDepthShort => Ok(Depth::U16),
        n if n == kOfxBitDepthFloat => Ok(Depth::F32),
        _ => Err(OfxStat::kOfxStatErrUnsupported),
    }
}

fn clip_components(name: &CStr) -> OfxResult<Components> {
    match name {
        n if n == kOfxImageComponentRGB => Ok(Components::Rgb),
        n if n == kOfxImageComponentRGBA => Ok(Components::Rgba),
        _ => Err(OfxStat::kOfxStatErrUnsupported),
    }
}

/// (row bytes, bounds, data pointer) of a fetched image.
unsafe fn image_buffer(props: OfxPropertySetHandle) -> OfxResult<(i32, (i32, i32, i32, i32), *mut c_void)> {
    let sh = suites();
    let propGetInt = sh.property_suite.propGetInt.ok_or(OfxStat::kOfxStatFailed)?;
    let propGetIntN = sh.property_suite.propGetIntN.ok_or(OfxStat::kOfxStatFailed)?;
    let propGetPointer = sh.property_suite.propGetPointer.ok_or(OfxStat::kOfxStatFailed)?;
    let mut row_bytes: c_int = 0;
    propGetInt(props, kOfxImagePropRowBytes.as_ptr(), 0, &mut row_bytes).ofx_ok()?;
    let mut bounds = OfxRectI { x1: 0, y1: 0, x2: 0, y2: 0 };
    propGetIntN(props, kOfxImagePropBounds.as_ptr(), 4, ptr::addr_of_mut!(bounds) as *mut _).ofx_ok()?;
    let mut data: *mut c_void = ptr::null_mut();
    propGetPointer(props, kOfxImagePropData.as_ptr(), 0, &mut data).ofx_ok()?;
    Ok((row_bytes, (bounds.x1, bounds.y1, bounds.x2, bounds.y2), data))
}

unsafe fn action_render(
    descriptor: OfxImageEffectHandle,
    inArgs: OfxPropertySetHandle,
) -> OfxResult<()> {
    let sh = suites();
    let propGetDouble = sh.property_suite.propGetDouble.ok_or(OfxStat::kOfxStatFailed)?;
    let propGetString = sh.property_suite.propGetString.ok_or(OfxStat::kOfxStatFailed)?;
    let clipGetHandle = sh.image_effect_suite.clipGetHandle.ok_or(OfxStat::kOfxStatFailed)?;
    let clipGetImage = sh.image_effect_suite.clipGetImage.ok_or(OfxStat::kOfxStatFailed)?;
    let clipGetPropertySet = sh.image_effect_suite.clipGetPropertySet;
    let getParamSet = sh.image_effect_suite.getParamSet.ok_or(OfxStat::kOfxStatFailed)?;

    let mut time: OfxTime = 0.0;
    propGetDouble(inArgs, kOfxPropTime.as_ptr(), 0, &mut time).ofx_ok()?;
    olog(&format!("render: enter, time={time}"));
    let started = std::time::Instant::now();
    if render::null_render() {
        olog("null-render path ACTIVE (NTSCRT_NULL_RENDER=1)");
    }

    let mut outputClip: OfxImageClipHandle = ptr::null_mut();
    clipGetHandle(descriptor, c"Output".as_ptr(), &mut outputClip, ptr::null_mut()).ofx_ok()?;
    let mut sourceClip: OfxImageClipHandle = ptr::null_mut();
    clipGetHandle(descriptor, c"Source".as_ptr(), &mut sourceClip, ptr::null_mut()).ofx_ok()?;
    olog("render: clips resolved");

    let mut outputImg: OfxPropertySetHandle = ptr::null_mut();
    clipGetImage(outputClip, time, ptr::null_mut(), &mut outputImg).ofx_ok()?;
    let mut sourceImg: OfxPropertySetHandle = ptr::null_mut();
    clipGetImage(sourceClip, time, ptr::null_mut(), &mut sourceImg).ofx_ok()?;
    let outputImg = OfxClipImage(outputImg);
    let sourceImg = OfxClipImage(sourceImg);
    olog("render: images fetched");

    // The Glitch receiver's clock, the Digital codec's frame counter and the
    // NTSC noise seed all run from the clip's first frame, as the app's clips
    // do. The timeline's absolute time (a still an hour into a project is
    // frame 86400) had the receiver simulate 3,600 s from its warm-up before
    // it showed anything — ~13 s per re-run, ~49 s with the tuner in the
    // signal — which was the Edit page's "delay".
    let clip_time = {
        let range: Option<(f64, f64)> = (|| {
            let get = sh.image_effect_suite.clipGetPropertySet?;
            let mut props: OfxPropertySetHandle = ptr::null_mut();
            get(outputClip, &mut props).ofx_ok().ok()?;
            let mut fr = [0.0f64; 2];
            sh.property_suite
                .propGetDoubleN?(props, kOfxImageEffectPropFrameRange.as_ptr(), 2, fr.as_mut_ptr())
                .ofx_ok()
                .ok()?;
            Some((fr[0], fr[1]))
        })();
        match range {
            Some((first, last)) => {
                let rel = (time - first).max(0.0);
                olog(&format!("render: clip range [{first}, {last}] -> clip time {rel:.3} (timeline {time})"));
                rel
            }
            None => {
                olog("render: no clip frame range; stages run on the timeline time");
                time
            }
        }
    };

    let img_string = |props: OfxPropertySetHandle, name: *const c_char| -> OfxResult<CString> {
        let mut cstr: *mut c_char = ptr::null_mut();
        propGetString(props, name, 0, &mut cstr).ofx_ok()?;
        Ok(CString::from(CStr::from_ptr(cstr)))
    };

    let source_depth =
        clip_depth(&img_string(sourceImg.0, kOfxImageEffectPropPixelDepth.as_ptr())? )?;
    let source_comps =
        clip_components(&img_string(sourceImg.0, kOfxImageEffectPropComponents.as_ptr())?)?;
    let output_depth =
        clip_depth(&img_string(outputImg.0, kOfxImageEffectPropPixelDepth.as_ptr())?)?;
    let output_comps =
        clip_components(&img_string(outputImg.0, kOfxImageEffectPropComponents.as_ptr())?)?;
    // Un-premultiply the source only when the host says it's premultiplied;
    // most video is opaque, so this rarely matters in practice.
    let source_premult = img_string(sourceImg.0, kOfxImageEffectPropPreMultiplication.as_ptr())?
        == *kOfxImagePreMultiplied;
    let depth_name = |d: Depth| match d {
        Depth::U8 => "byte",
        Depth::U16 => "short",
        Depth::F32 => "float",
    };
    let comps_name = |c: Components| match c {
        Components::Rgb => "rgb",
        Components::Rgba => "rgba",
    };
    olog(&format!(
        "render: src={}/{} out={}/{} src_premult={}",
        depth_name(source_depth),
        comps_name(source_comps),
        depth_name(output_depth),
        comps_name(output_comps),
        source_premult
    ));

    let (src_row_bytes, src_bounds, src_ptr) = image_buffer(sourceImg.0)?;
    let (dst_row_bytes, dst_bounds, dst_ptr) = image_buffer(outputImg.0)?;
    let src_w = (src_bounds.2 - src_bounds.0) as usize;
    let src_h = (src_bounds.3 - src_bounds.1) as usize;
    let dst_w = (dst_bounds.2 - dst_bounds.0) as usize;
    let dst_h = (dst_bounds.3 - dst_bounds.1) as usize;
    if src_ptr.is_null() || dst_ptr.is_null() || src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0
    {
        olog(&format!(
            "render: FAILED - null pointer or zero-size image (src={src_w}x{src_h} dst={dst_w}x{dst_h}, src_ptr null: {}, dst_ptr null: {})",
            src_ptr.is_null(),
            dst_ptr.is_null()
        ));
        return Err(OfxStat::kOfxStatFailed);
    }
    olog(&format!(
        "render: src bounds={src_bounds:?} row_bytes={src_row_bytes}, dst bounds={dst_bounds:?} row_bytes={dst_row_bytes}"
    ));

    // The clip's frame rate times the glitch's evolving state and the Digital
    // video stage's capture clock; a still or a coy rate falls back to 30.
    let fps = clipGetPropertySet
        .and_then(|get| {
            let mut props: OfxPropertySetHandle = ptr::null_mut();
            get(outputClip, &mut props).ofx_ok().ok()?;
            let mut fps: f64 = 0.0;
            propGetDouble(props, kOfxImageEffectPropFrameRate.as_ptr(), 0, &mut fps).ofx_ok().ok()?;
            (fps > 0.0).then_some(fps)
        })
        .unwrap_or(30.0);
    olog(&format!("render: fps={fps}"));

    // Proxy scale: previews render smaller, so the carrier width follows.
    let mut scale_x = 1.0;
    propGetDouble(sourceImg.0, kOfxImageEffectPropRenderScale.as_ptr(), 0, &mut scale_x)
        .ofx_ok()
        .ok();
    olog(&format!("render: render_scale={scale_x}"));

    let mut param_set: OfxParamSetHandle = ptr::null_mut();
    getParamSet(descriptor, &mut param_set).ofx_ok()?;
    let vals = collect_values(param_set, time)?;
    olog(&format!(
        "render: parameter values collected; off-default: [{}]",
        render::off_defaults(&vals)
    ));

    let mut rgba = render::gather_source(
        src_ptr,
        src_row_bytes,
        src_bounds,
        source_depth,
        source_comps,
        source_premult,
    );
    let mut w = src_w;
    let mut h = src_h;
    // The null-render experiment: the gathered source goes straight back
    // out — no engine, so no graphics device and no shaders anywhere in
    // the process — while everything the host side of OpenFX does (clip
    // preferences, image fetch, formats, parameter reads) is unchanged.
    if render::null_render() {
        render::write_pixels(
            rgba,
            w,
            h,
            dst_ptr,
            dst_row_bytes,
            dst_bounds,
            output_depth,
            output_comps,
        );
        olog(&format!("null-render copy OK {w}x{h}"));
        return Ok(());
    }
    if let Some(crop) = render::crop_for(&vals) {
        let (cx, cy, cw, ch) = crop.rect(w as u32, h as u32);
        let (cw, ch) = (cw as usize, ch as usize);
        if cw > 0 && ch > 0 && (cw != w || ch != h) {
            let mut cut = vec![0u8; cw * ch * 4];
            for row in 0..ch {
                let from = ((cy as usize + row) * w + cx as usize) * 4;
                let to = row * cw * 4;
                cut[to..to + cw * 4].copy_from_slice(&rgba[from..from + cw * 4]);
            }
            rgba = cut;
            w = cw;
            h = ch;
        }
    }
    olog(&format!("render: source gathered {w}x{h}"));

    // Skip re-uploading identical pixels: the engine keeps its CPU stages
    // (Digital video, NTSC — the expensive part) keyed on the source, and
    // re-setting the same picture throws that away every render. On the Edit
    // page, where every parameter nudge re-renders at once, that was most of
    // the wait between moving a slider and seeing it.
    static LAST_SOURCE: Mutex<Option<Image>> = Mutex::new(None);
    let same_picture = {
        let guard = LAST_SOURCE.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .is_some_and(|last| last.width == w as u32 && last.height == h as u32 && last.rgba == rgba)
    };
    let same_picture = if same_picture {
        olog("render: source unchanged; the engine keeps its prepared picture");
        true
    } else {
        false
    };

    let ctx = render::FrameContext {
        fps,
        scale: if scale_x > 0.0 { scale_x } else { 1.0 },
        shaders_root: params::resolve_shaders(&vals.s("crt_shaders_dir")),
        presets_root: params::resolve_presets(&vals.s("look_presets_dir")),
    };
    let settings = render::build_settings(&vals, (w as u32, h as u32), clip_time, &ctx).map_err(|e| {
        olog(&format!("render: build_settings FAILED: {e}"));
        eprintln!("NTSCRT: {e}");
        OfxStat::kOfxStatFailed
    })?;
    olog("render: settings built");

    let result = with_engine(|engine| {
        if !same_picture {
            engine.set_source(Image::new(w as u32, h as u32, rgba.clone()));
            *LAST_SOURCE.lock().unwrap_or_else(|p| p.into_inner()) = Some(Image::new(w as u32, h as u32, rgba));
        }
        engine.render(&settings, (dst_w as u32, dst_h as u32))
    })
    .map_err(|e| {
        olog(&format!("render: engine render FAILED: {e:#}"));
        eprintln!("NTSCRT render failed: {e:#}");
        OfxStat::kOfxStatFailed
    })?;
    olog(&format!(
        "render: engine rendered {}x{}",
        result.width, result.height
    ));

    render::write_dest(
        result.rgba,
        result.width as usize,
        result.height as usize,
        dst_ptr,
        dst_row_bytes,
        dst_bounds,
        output_depth,
        output_comps,
    );
    olog(&format!(
        "render: output written OK in {:.1} ms (tid=0x{:04x})",
        started.elapsed().as_secs_f64() * 1000.0,
        tid()
    ));
    Ok(())
}

/// The parameter an instance change is about (`OfxActionInstanceChanged`).
unsafe fn changed_param(inArgs: OfxPropertySetHandle) -> Option<String> {
    let propGetString = suites().property_suite.propGetString?;
    let mut cstr: *mut c_char = ptr::null_mut();
    propGetString(inArgs, kOfxPropName.as_ptr(), 0, &mut cstr).ofx_ok().ok()?;
    if cstr.is_null() {
        None
    } else {
        Some(CStr::from_ptr(cstr).to_string_lossy().into_owned())
    }
}

/// The antenna-socket knobs: inert unless the tuner is in the signal ("Needs
/// RF input", the engine's own words for each of them).
const ANTENNA_SOCKET: [&str; 5] =
    ["gl_rf_crawl", "gl_rf_color", "gl_rf_smear", "gl_rf_soft", "gl_rf_offset"];

/// The switches whose value changes what other controls may do. Moving one
/// re-applies the grey-out; moving anything else doesn't have to.
fn is_gate(name: &str) -> bool {
    matches!(
        name,
        "look_builtin"
            | "look_file"
            | "ntsc_on"
            | "dv_on"
            | "gl_on"
            | "gl_vcr"
            | "gl_rf"
            | "crt_preset"
            | "crt_custom"
    ) || params::table().switch_ids.iter().any(|s| s == name)
}

/// Whether a control is usable right now, from the gates' values. Resolve
/// greys a control whose `kOfxParamPropEnabled` is 0 — the ntsc-rs plugin
/// does the same for its own stage switches.
fn control_enabled(id: &str, parent: Option<&str>, vals: &Vals) -> bool {
    let t = params::table();
    // A chosen look replaces every stage control (build_settings returns it
    // alone; everything below it is unread).
    if !vals.s("look_file").trim().is_empty() || vals.i("look_builtin") != 0 {
        return matches!(id, "look_builtin" | "look_file" | "look_presets_dir");
    }
    // The gates themselves, and the always-usable pickers.
    if matches!(
        id,
        "look_builtin" | "look_file" | "look_presets_dir" | "ntsc_on" | "dv_on" | "gl_on"
            | "gl_vcr" | "gl_rf" | "crt_preset" | "crt_custom" | "crt_shaders_dir" | "dv_format"
    ) {
        return true;
    }
    // NTSC leaves and group switches: the stage and every switch above them.
    if let Some((_, path)) = t.ntsc_paths.iter().find(|(p, _)| p == id) {
        return vals.b("ntsc_on") && path.iter().all(|gate| vals.b(gate));
    }
    if id.starts_with("dv_") {
        return vals.b("dv_on");
    }
    if parent == Some("gl_tape") || parent == Some("gl_deck") {
        // The cassette's and deck's knobs show only while it plays.
        return vals.b("gl_vcr");
    }
    if ANTENNA_SOCKET.contains(&id) {
        return vals.b("gl_on") && vals.b("gl_rf");
    }
    if id.starts_with("gl_") {
        return vals.b("gl_on");
    }
    if id.starts_with("crt_p") || id == "crt_json" {
        return !(vals.i("crt_preset") == 0 && vals.s("crt_custom").trim().is_empty());
    }
    true
}

/// Grey out every control its gates turn off, on this instance's parameters.
unsafe fn update_enabled_states(instance: OfxImageEffectHandle) -> OfxResult<()> {
    let sh = suites();
    let getParamSet = sh.image_effect_suite.getParamSet.ok_or(OfxStat::kOfxStatFailed)?;
    let paramGetHandle = sh.parameter_suite.paramGetHandle.ok_or(OfxStat::kOfxStatFailed)?;
    let paramGetPropertySet = sh
        .parameter_suite
        .paramGetPropertySet
        .ok_or(OfxStat::kOfxStatFailed)?;
    let paramGetValueAtTime = sh
        .parameter_suite
        .paramGetValueAtTime
        .ok_or(OfxStat::kOfxStatFailed)?;
    let paramGetValue = sh.parameter_suite.paramGetValue.ok_or(OfxStat::kOfxStatFailed)?;
    let propSetInt = sh.property_suite.propSetInt.ok_or(OfxStat::kOfxStatFailed)?;

    let mut param_set: OfxParamSetHandle = ptr::null_mut();
    getParamSet(instance, &mut param_set).ofx_ok()?;

    // The gates' current values, read once.
    let mut vals: Vals = HashMap::new();
    for def in &table().defs {
        let id = def.id.to_string_lossy().into_owned();
        let gate_kind = match &def.kind {
            Kind::Bool { .. } if is_gate(&id) => "bool",
            Kind::Int { .. } | Kind::Choice { .. } if is_gate(&id) => "int",
            Kind::String { .. } if id == "look_file" || id == "crt_custom" => "string",
            _ => continue,
        };
        let mut param: OfxParamHandle = ptr::null_mut();
        paramGetHandle(param_set, def.id.as_ptr(), &mut param, ptr::null_mut()).ofx_ok()?;
        let value = match gate_kind {
            "bool" => {
                let mut v: c_int = 0;
                paramGetValueAtTime(param, 0.0, ptr::addr_of_mut!(v).cast::<c_void>()).ofx_ok()?;
                Val::Bool(v != 0)
            }
            "int" => {
                let mut v: c_int = 0;
                paramGetValueAtTime(param, 0.0, ptr::addr_of_mut!(v).cast::<c_void>()).ofx_ok()?;
                Val::Int(v)
            }
            _ => {
                let mut cstr: *mut c_char = ptr::null_mut();
                paramGetValue(param, ptr::addr_of_mut!(cstr)).ofx_ok()?;
                Val::Str(if cstr.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(cstr).to_string_lossy().into_owned()
                })
            }
        };
        vals.insert(id, value);
    }

    for def in &table().defs {
        if matches!(def.kind, Kind::Group) {
            continue;
        }
        let id = def.id.to_string_lossy().into_owned();
        let parent = def.parent.as_deref().and_then(|p| p.to_str().ok());
        let enabled = control_enabled(&id, parent, &vals);
        let mut param: OfxParamHandle = ptr::null_mut();
        if paramGetHandle(param_set, def.id.as_ptr(), &mut param, ptr::null_mut())
            .ofx_ok()
            .is_err()
        {
            continue;
        }
        let mut prop_set: OfxPropertySetHandle = ptr::null_mut();
        if paramGetPropertySet(param, &mut prop_set).ofx_ok().is_err() {
            continue;
        }
        propSetInt(prop_set, kOfxParamPropEnabled.as_ptr(), 0, enabled as c_int).ofx_ok()?;
    }
    Ok(())
}

unsafe extern "C" fn main_entry(
    action: *const c_char,
    handle: *const c_void,
    inArgs: OfxPropertySetHandle,
    outArgs: OfxPropertySetHandle,
) -> OfxStatus {
    let effect = handle as OfxImageEffectHandle;
    let action = CStr::from_ptr(action);
    let action_name = action.to_string_lossy().into_owned();
    // Which instance, and for a parameter change which parameter: the slider
    // audit reads these against the values the next render collected.
    let mut detail = String::new();
    if !handle.is_null() {
        detail.push_str(&format!(" inst=0x{:x}", handle as usize));
    }
    if action == kOfxActionInstanceChanged {
        if let Some(name) = changed_param(inArgs) {
            detail.push_str(&format!(" param={name}"));
        }
    }
    olog(&format!("action: {action_name}{detail}"));

    let result = if action == kOfxActionLoad {
        Ok(())
    } else if action == kOfxActionDescribe {
        action_describe(effect)
    } else if action == kOfxImageEffectActionDescribeInContext {
        action_describe_in_context(effect)
    } else if action == kOfxImageEffectActionGetRegionsOfInterest {
        action_get_regions_of_interest(effect, inArgs, outArgs)
    } else if action == kOfxImageEffectActionGetClipPreferences {
        action_get_clip_preferences(outArgs)
    } else if action == kOfxActionInstanceChanged {
        // The grey-out follows the gate switches; nothing to do for the rest
        // (a slider drag fires this dozens of times a second).
        let changed = changed_param(inArgs).unwrap_or_default();
        if is_gate(&changed) {
            match update_enabled_states(effect) {
                Ok(()) => olog("action: controls re-greyed to the gates"),
                Err(e) => olog(&format!("action: grey-out FAILED ({e:?})")),
            }
        }
        Ok(())
    } else if action == kOfxImageEffectActionRender {
        action_render(effect, inArgs)
    } else if action == kOfxActionCreateInstance || action == kOfxActionDestroyInstance {
        // Handled (even as no-ops) or Resolve loads the plugin but never shows
        // its controls nor renders anything.
        if action == kOfxActionCreateInstance {
            if !render::null_render() {
                precreate_engine();
            }
            if let Err(e) = update_enabled_states(effect) {
                olog(&format!("create-instance: initial grey-out FAILED ({e:?})"));
            }
        }
        Ok(())
    } else {
        Err(OfxStat::kOfxStatReplyDefault)
    };

    match result {
        Ok(()) => {
            olog(&format!("action {action_name} -> OK"));
            OfxStat::kOfxStatOK
        }
        Err(e) => {
            olog(&format!("action {action_name} -> FAILED ({e:?})"));
            e
        }
    }
}

#[no_mangle]
pub extern "C" fn OfxGetNumberOfPlugins() -> c_int {
    1
}

#[no_mangle]
pub extern "C" fn OfxGetPlugin(nth: c_int) -> *const OfxPlugin {
    if nth != 0 {
        return ptr::null();
    }

    // So Resolve doesn't swallow the panic info.
    std::panic::set_hook(Box::new(|info| {
        olog(&format!("PANIC: {info}"));
        println!("{info:?}");
    }));

    let plugin_info: &'static OfxPlugin = PLUGIN_INFO.get_or_init(|| OfxPlugin {
        pluginApi: kOfxImageEffectPluginApi.as_ptr(),
        apiVersion: 1,
        pluginIdentifier: c"dev.ntscrt:NTSCRT".as_ptr(),
        pluginVersionMajor: 1,
        pluginVersionMinor: 0,
        setHost: Some(set_host_info),
        mainEntry: Some(main_entry),
    });
    plugin_info as *const _
}
