# Windows graphics stability

## Issue 41 follow-up, 29 December 2026 UTC

The [reporter's follow-up](https://github.com/finnmckenty/NTSCRT/issues/41#issuecomment-8170009118) describes two system symptoms. Sometimes Windows freezes until the power button is held down. Sometimes the PC powers off on its own. The reporter says disabling Integer Scale helps. **Do not ask them to reproduce either failure.** The [attached log](https://github.com/user-attachments/files/36880678/crash.log) predates this description. It establishes a window crash and separate effects failures on 0.31.0. It cannot establish which version, backend or settings were active at power loss.

### What the newer logs show

The [next update](https://github.com/finnmckenty/NTSCRT/issues/41#issuecomment-8170692082) reports a shutdown with Integer Scale on and a freeze with it off. The crash log is identical to the earlier one. The new graphics log records 0.34.1 using Intel UHD through DirectX 12. Both sessions opened a 1440 × 1080, 50 fps video with 3,649 frames. The last checkpoint in each session lists no active effects. The log does not say whether playback was paused or what happened at the time of failure. We [asked for existing Windows Reliability Monitor entries](https://github.com/finnmckenty/NTSCRT/issues/41#issuecomment-8171347697).

A paused clip starts filling its cache after 250 ms without a preview request. With effects off, 0.34.1 still uploaded each decoded frame and immediately read back the same pixels. The renderer now caches pixels directly from RAM when possible, including the output of Digital Video and NTSC. Downscale and drivers requiring a colour conversion keep their GPU path. When the displayed preview needs resizing, only the resized image needs to come back from the GPU.

On an 8 GiB Windows 11 VM using software DX12 and a synthetic clip matching the reported dimensions, rate and length, idle cache filling went from 86 upload/readback pairs to zero in **each** scale mode. This saved about 1 GiB of cumulative transfers per run. Cache capacity stayed the same. All 86 frame hashes and the visible preview matched 0.34.1 in both modes. The [regression test](../port/app/tests/preview_transfers.rs) counts uploads, readbacks and submissions. The VM did not reproduce a system freeze or shutdown.

### Why the window crashed

In the log, four Vulkan window failures occurred on 19 December at 17:20:32, 17:20:40, 17:22:09 and 17:22:23 UTC. Each reported `Unexpected error variant (driver implementation is at fault)`, followed by a dropped frame with `Validation` and a panic in egui's index upload. There was enough index space. Twice, the log also recorded surface timeouts and a separate effects device reporting `Device is lost` before the window error. One of those losses surfaced during an idle bake, which does not run the CRT or the display resize. A device can report a previous failure on its next use.

The window uses wgpu 30. Its [Vulkan swapchain](https://github.com/gfx-rs/wgpu/blob/40f4a34ebaf56f9a046231f54125ad046239d3f3/wgpu-hal/src/vulkan/swapchain/native.rs#L460-L513) can successfully acquire an image, then time out waiting for Windows to release it for drawing. In wgpu-hal 30.0.1 the second wait maps a legal `VK_TIMEOUT` to an unexpected device error. wgpu invalidates the window device and discards the original result. The next upload fails on that invalid device. This explains why the driver message is unreliable. See [wgpu issue 9029](https://github.com/gfx-rs/wgpu/issues/9029) and [upstream fix 11000](https://github.com/gfx-rs/wgpu/pull/11000).

In disposable Windows builds, return `Err(vk::Result::TIMEOUT)` at the sixth and seventh calls to the acquisition fence wait **after** a successful image acquisition. Leave the real wait intact on all other calls. The VM used Windows 11 build 26300, a SwiftShader Vulkan window and Parallels OpenGL effects. A still was enough to trigger the failure without Digital Video or a CRT.

| Build | Observed result |
| --- | --- |
| 0.30.1, as in [#17](https://github.com/finnmckenty/NTSCRT/issues/17) | Panic at `renderer.rs:1033` on the first timeout. The original report did not record the window backend. |
| 0.31.0, as in #41 | Same unexpected error, validation warning and staging panic as the attachment. The upload needed 77,700 bytes and had 154,152. |
| 0.34.1 | The new loss handler intervened before the panic. It still treated the timeout as fatal to the window. |
| Local patch on 0.34.1 | Both timeouts returned control to the window. The next wait succeeded and drawing resumed. |

The [backport](../port/wgpu-hal-vulkan-acquire.patch) retains the pending image and synchronization objects across timeouts. Other errors still propagate. The fault injection was confined to test builds. The original log lacks the raw result, so this is a reproduced explanation for the window sequence. It cannot by itself invalidate the separate wgpu 28 effects device or account for a PC powering off.

### What Integer Scale changes

With the reported 1920 × 1440 video and 640-pixel Area downscale, the CRT renders at 3840 × 2880 in both modes. Integer Scale changes the footprint of the final Area filter, readback dimensions and placement. In the test window the display changed from 1280 × 960 to 1740 × 1305 with scaling off. The Digital Video preset's One field option changed the input from 640 × 480 to 640 × 240 while retaining a 4:3 display. The VM previewed a synthetic 50 fps clip in all four combinations with VCR and Hyllian, at reduced playback speed. These tests did not reproduce a system freeze.

Tracing texture creations revealed a cost that the live resource counts below missed. In the pinned librashader wgpu runtime, a pass asking for mipmaps made the preceding output and feedback textures resize on every frame. Both replacements still had one level. NTSCRT also recreated the CRT output. For Hyllian and Glow Lanczos this meant **three new 3840 × 2880 RGBA8 textures per frame**, or 126.56 MiB of texture creation. This measures allocation traffic. It does not measure resident memory growth.

The port now matches pass requests to the single level the runtime actually supplies and reuses the CRT output until resize, bypass or preset change. Warm frames created zero textures of that size. With CRT off, whole-pixel previews can skip the large intermediate. A comparison with 0.34.1 covered six previews and one export each for Hyllian, both Glow variants, Royale and CRT off, switching scale and Digital Video. All 35 images matched byte for byte on each of Metal, Windows OpenGL and Windows software DX12. All seven CRT presets passed the Mac reference comparison on Metal, with NTSC both on and off. The [allocation test](../port/app/tests/preview_allocations.rs) checks warm rendering, scale changes and export.

On stills, Live noise with receiver effects could also submit the same frame on every UI repaint. Advancing receiver time only on a new tick eliminated duplicate requests in a four-DPI scheduling test. Graphics restarts now retain the Integer Scale choice. The new graphics log records the scale setting, raster, planned render and display sizes before work starts, plus rate-limited surface timeouts.

### Separate DX12 failure on exit

The Windows event report caught an Application Error 1000 after normal preview screenshots, with exception `0x0000087A` and no NTSCRT crash log. With a software DX12 window, GL effects and the same test video, the released x64 0.34.1 package and the native ARM64 test build both saved the screenshot and then exited with code 2170. Disabling the graphics memory query alone eliminated the error in two comparison runs.

The query cached DXGI adapter references in thread-local storage. This deferred their release to thread teardown, when [DXGI calls can be unsafe](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/d3d10-graphics-programming-guide-dxgi). The window now owns the cache and each export diagnostic uses a short-lived query. With memory reporting still active, three consecutive DX12 runs exited with code zero. Vulkan and OpenGL controls also passed. This failure occurs as the application closes and does not explain a PC losing power during playback.

### What would identify the system failure

Use existing evidence from the affected PC. Compare the approximate incident time, including time zone, with the latest `graphics.log`, `crash.log` and the output of [windows-graphics-report.ps1](../port/scripts/windows-graphics-report.ps1). The script reads recent Windows events and current driver versions without launching NTSCRT or uploading anything. A display recovery or LiveKernelEvent 141/117 would support a [GPU timeout](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/timeout-detection-and-recovery). Check for bugchecks, WHEA hardware events, thermal shutdowns and low virtual memory as well. [Kernel-Power 41](https://learn.microsoft.com/en-us/troubleshoot/windows-client/performance/event-id-41-restart) is logged on the next boot and by itself establishes only an unclean shutdown. A hard power loss can leave no preceding event.

The same Vulkan window path could explain #17's staging panic if the window used Vulkan. [#34](https://github.com/finnmckenty/NTSCRT/issues/34) describes DX12 exports, outside that path. The CRT allocation issue could apply if CRT was enabled. On software DX12, five consecutive H.264 exports passed with CRT off and another five passed with Hyllian active on both preview and export devices. The [tests](../port/app/src/export.rs) decode the last frame of each six-frame 640 × 480 file. The reporter's failing step is still unknown.

## Earlier review for 0.34.1

Reviewed 27 December 2026 against NTSCRT 0.34.0 (92be276). This covers all 11 Windows launch, preview, graphics and export stability reports in the issue tracker, including closed reports. The fixes below are part of the 0.34.1 update.

## What the evidence establishes

A window device and an effects device run independently. If the driver invalidates both, the first visible error can come from either one. In [#17](https://github.com/finnmckenty/NTSCRT/issues/17) the window already had 132,552 bytes of index space for 81,828 bytes of indices. In [#41](https://github.com/finnmckenty/NTSCRT/issues/41) the window logged a lost device before the index staging failure. Destroying a working device in Windows reproduced that same panic at egui-wgpu's renderer.rs line 1033. Increasing the index buffer would leave the lost device unusable.

The two reports share a downstream failure. The reason Windows or the driver invalidated the physical devices is still unknown. The evidence also identifies several independent application bugs.

| Issue | Evidence and disposition |
| --- | --- |
| [#7](https://github.com/finnmckenty/NTSCRT/issues/7) | CRT Glow (Gaussian) was given a parameter from a different shader. Fixed in 0.26.6. The regression test covers switching presets. |
| [#10](https://github.com/finnmckenty/NTSCRT/issues/10) | Intel HD 520, black preview stuck at GPU startup on 0.27.2. Old versions could choose an adapter without the compute capabilities needed for effects. Capability filtering and the two-picture self-test cover that failure. No retest from this PC. |
| [#11](https://github.com/finnmckenty/NTSCRT/issues/11) | No window. No log or GPU information. The startup watcher covers exits during initialization. The underlying cause remains unknown. |
| [#12](https://github.com/finnmckenty/NTSCRT/issues/12) | Video opening crashed while stills worked. No log. The old clip-size bug and the newly tested error on decoding a future frame can both affect video alone. Neither is proven for this report. |
| [#13](https://github.com/finnmckenty/NTSCRT/issues/13) | GeForce GT 730. Reporter confirmed working preview on 0.30.2 using Vulkan. This is one reason to preserve working Vulkan configurations. |
| [#14](https://github.com/finnmckenty/NTSCRT/issues/14) | Intel HD 6000, black preview with successful exports. Reporter confirmed the preview recovered after the earlier fixes. Preview and export use separate devices. |
| [#16](https://github.com/finnmckenty/NTSCRT/issues/16) | Exit before the window opened. Reporter confirmed the 0.30.3 startup recovery worked. The watchdog can retry with just one backend loaded. |
| [#17](https://github.com/finnmckenty/NTSCRT/issues/17) | RTX 2050, 1080p60, 0.30.1. The archived investigation in [DEVELOPMENT.md](../DEVELOPMENT.md) records Vulkan on the engine and a simultaneous device loss. The window backend was unrecorded. A zero-size video briefly requested a 640 × 12,800 raster, about 1,200 MiB of tape buffers alone. That request was fixed in 0.30.2. The reporter has not confirmed a fix. |
| [#21](https://github.com/finnmckenty/NTSCRT/issues/21) | Radeon HD 7000 family. OpenGL returned an sRGB-encoded test color. The software DX12 fallback separately reported device removal during buffer mapping. The 0.30.4 correction checks both test pictures before accepting the adapter. No retest on this driver. |
| [#34](https://github.com/finnmckenty/NTSCRT/issues/34) | Memory failure after two or three DX12 exports. No adapter, format or failing operation supplied. Encoder retry and step-specific logging shipped in 0.33.2. Five consecutive exports passed here, as did five with a simulated encoder error on the first attempt. There is no evidence identifying the reporter's failing allocation or encoder. |
| [#41](https://github.com/finnmckenty/NTSCRT/issues/41) | Intel UHD, Windows 11. Four Vulkan window losses in the attached 0.31.0 log, including two alongside effects-device loss. The log dates to 19 December, eight days before the report. It shows VCR and CRT with no Digital stage recorded. Digital runs on the CPU. The most recent samples showed 243–1,456 MiB used against a 7,337 MiB budget. The 128 MiB dedicated figure alone cannot establish exhaustion. A transient peak, driver fault or system reset cannot be distinguished from this log. |

## New findings and changes

**Failed frames retained uploads.** A GPU queue holds staged writes through submission. Playback uploaded each decoded frame before validation. A refused frame could return without a submission. Missing shaders also caused a return after queuing image and tape data. Playback now keeps the processed image on the CPU until validation and shader preparation succeed. The next frame drains abandoned queue writes after a later error.

A regression test counts live resources on a real wgpu device. Windows software DirectX 12 supplied these counts. They measure live objects. They do not indicate the amount of committed driver memory. The failure sequence is cumulative.

| After | Before, buffers / textures | Fixed, buffers / textures |
| --- | ---: | ---: |
| Three-generation VCR frame | 17 / 4 | 18 / 4 |
| Bypass the entire Glitch stage | 17 / 4 | 7 / 1 |
| Clear the source | 17 / 3 | 6 / 0 |
| 12 refused playback frames | 29 / 15 | 6 / 0 |
| Then 12 missing shader loads | 305 / 27 | 6 / 0 |

One reusable readback buffer accounts for the extra buffer in the first two fixed rows. Clear releases it. The OpenGL run also returned to zero textures. Its emulated map-write buffers have an asymmetric counter in wgpu-hal 28, so only the DX12 absolute buffer counts are tabulated.

**Successful frames also stressed the allocator.** The full egui texture update allocated fresh storage each frame. The window now updates existing preview, Compare and Screen Loop textures at the origin when sizes match. The engine reuses source and readback allocations after completed submissions. Bypassing VCR releases its work buffers and intermediate images, resizing releases mismatched buffers before allocating replacements, and closing or replacing a clip clears the previous simulation, cached resources and pending background work.

**Export and decode lifetimes.** Speculative baking yields to active exports. Screen Loop stages its black history image once, limits history to 1 GiB and checks GPU completion at least every three warm-up frames. A canceled draft cannot put a known lost engine back into service. All successful COM initialization calls on reader, writer, audio, imaging and encoder enumeration paths now have matching releases on the owning thread, including nested calls. An existing host apartment stays intact. See [Microsoft's COM lifetime rules](https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-coinitializeex). A failed look-ahead decode could leave a cached current frame and no next decoder position. A regression test now exercises the failure and a seek past it. The render worker also detects an exited producer or decoder.

**Device loss.** Both devices poll before creating resources. Windows fault injection previously produced either an invalid mapped shader buffer or the index staging panic before the loss callback ran. The same tests now handle the loss directly. Automatic prefers usable hardware DX12 on the same Intel UHD chip. A confirmed engine loss moves that adapter behind alternatives for the session. A confirmed window loss in Automatic tries another available hardware backend. Without one, or on a manual selection, it gets one retry before switching. Three window losses in five minutes stop automatic recovery. A replacement backend is remembered after the first successful preview. A new startup attempt skips backends already lost in that recovery sequence. If a replacement opens the window but cannot run the effects, the watcher tries the remaining backends. The recovery file stays available across these attempts. If none succeeds, the watcher can reopen a working window to show the graphics troubleshooting steps.

## Verification and remaining evidence

The Windows 11 test VM uses Parallels OpenGL and Microsoft's software DX12 renderer. Tests use an isolated profile. Hardware driver crashes, hardware encoding, and kernel resets cannot be recreated by destroying a wgpu device.

- The isolated patch passed all 230 release tests on the Mac host. In Windows, 233 tests passed, one CPU playback timing test failed, and the opt-in export test ran separately. Both OpenGL and DX12 passed the resource checks.
- The Windows suite measured MiniDV at 42.2 ms per frame against a 40 ms limit. The same unchanged codec test executable had passed at 25.9 ms earlier that day. Standalone reruns also missed the limit, ranging from 52.9 to 332.5 ms under varying host load. The patch does not touch the codec or its thresholds. A later isolated rerun of the same test on the VM passed at 19.8 ms for MiniDV and 7.4 ms for video calls. The variability makes the VM unsuitable for predicting performance on a particular PC.

- The extracted x64 package opened a 1080p60 clip as the first media in a fresh profile. It also played a synthetic 800-frame 1920 × 1440, 50 fps clip with Digital video, 640-pixel area downscaling, VCR and Hyllian CRT. Both produced visible previews and neither recorded a crash. Separate tests verified pixel equality after buffer reuse.
- The native Windows build recovered from separate simulated window and effects device losses. With the startup watcher enabled, destroying the window device twice in succession triggered one OpenGL retry and a switch to software DX12. The preview showed the original clip and look, and the profile retained DX12. The graphics log contained the correct resolution and stages without the test filenames.
- The Windows-only repeated export test holds a preview engine open, starts five distinct H.264 exports on fresh threads in one process and decodes the last frame of each 640 × 480, six-frame file. All five passed. In a second run, `NTSCRT_TEST_ENCODER=finish` forced a simulated out-of-memory error at finalization on each first attempt. All five retries with Windows' software encoder passed the same checks. This exercises retry behavior without reproducing a physical card running out of memory.

## Remaining hardware checks

- The outstanding hardware targets are Intel UHD on the reported Windows build, RTX 2050 opening a video before any still, a legacy Radeon with the sRGB readback issue, and the DX12 export configuration from #34. Use a separate test machine for the Intel UHD comparison. For #34 compare more than three same-format exports with a PNG or GIF control.
- Capture the time and whether just NTSCRT exited, the screen reset, or the whole PC restarted. The test build keeps a bounded local `graphics.log` beside `crash.log` in `%LOCALAPPDATA%\NTSCRT`. It records startup adapter information, driver version when available, video size, stage changes and export starts without media paths. Crash entries include the preview operation and DirectX removal codes when available. For a machine reset, correlate that time with Windows Reliability Monitor and the System log. [Windows GPU timeout recovery](https://learn.microsoft.com/en-us/windows-hardware/drivers/display/timeout-detection-and-recovery) can affect multiple graphics clients. A staging error by itself cannot establish a timeout.

These changes resolve the reproduced application faults. The outstanding hardware reports need current evidence before attributing all of them to a driver, memory exhaustion, or Digital video.
