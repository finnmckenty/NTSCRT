# NTSCRT for Windows (in progress)

The Windows version, in Rust on wgpu. Nothing here is used by the Mac app, which stays Swift. Plan and status: [docs/windows-port-plan.md](../docs/windows-port-plan.md).

## What's here

- `engine/` — the pipeline: Digital video → ntsc-rs → downscale (WGSL ports of the Mac's kernels; One field) → Glitch → librashader on wgpu. Plus Screen Loop (`howl/`): the camera, the ring of TV pictures and the vanishing-point pad.
- `codec/` — `ntscrt-codec`, the Digital video stage (camera, DCT codec, Video 1), a port of `Sources/CrtCodec` with its tests; `codec/ref` runs the Swift original for parity.
- `app/` — `ntscrt`, the Windows app (egui): pictures and video, crop, Downscale (all six methods), the Digital video, NTSC, Glitch and CRT panels, looks and presets (the Mac's JSON) with the Digital video formats, the timeline, Screen Loop (drafts as you turn the knobs, renders with the Export settings, its own presets), the Mac's preview (integer scale, Live noise, zoom, Compare) with a clip's sound playing along, Export: PNG, MP4 (H.264/HEVC with the clip's sound, looped) and GIF, and Help > About NTSCRT (`about.rs`; its credit line is in the update prompt too).
- `media/` — video in and out: through Media Foundation on Windows, and through the `ffmpeg` and `ffprobe` executables on other platforms. Windows also reads pictures the `image` crate can't read (HEIC) through Windows Imaging Component. Decoding numbers frames the Mac's way (frame n shows at n × the frame length); MP4 writing carries the source's sound as AAC; and a clip's sound for the preview is in `audio.rs` (the Mac's `AudioSync` and the output thread's bookkeeping, tested on any platform) and `audio_win.rs` (the track decoded to PCM in memory and written to the default output device through WASAPI — up to ten minutes of it, a longer clip plays silent past that). `media-probe` decodes chosen frames to PNGs (`--image` reads a picture through WIC on Windows).
- `app/src/cli/` — the command line and MCP server (`ntscrt render|describe|looks|mcp|help`, the Mac's `Sources/CrtApp/CLI`), driving the app without a window. `app/src/bin/ntscrt-cli.rs` is `ntscrt-cli.exe`, the console launcher for terminals; `claude.rs` + `connect_ui.rs` are Help > Connect to Claude…. `scripts/cli-check.py <exe> <picture> <out dir>` checks it all end to end; `scripts/sync-mcp-text.py` copies the MCP instructions and guide from the Mac.
- `spike/` — `ntscrt-spike`: a still through the engine from the command line, mirroring the Mac's `crt-smoke`. Plus `compare`, which measures how far two PNGs differ, and the `preview-bench` example, which times a preview frame's CPU stages, upload and GPU work for a look and picture size (any platform: `cargo run --release -p ntscrt-spike --example preview-bench -- <picture> <look.json> <width> <height>`).
- `spike/ref-mac/` — `crt-smoke` renders of all seven CRT shaders, with and without NTSC, as references.
- `fetch-librashader.sh` prepares [librashader 0.12.1](../docs/librashader-comparison.md) and a checksum-verified copy of wgpu-hal 30.0.1 with the [Vulkan window timeout fix](https://github.com/gfx-rs/wgpu/pull/11000). Rerun it on existing checkouts when the pins or patches change.

## Build

```sh
port/fetch-librashader.sh          # Git Bash on Windows
cd port && cargo build --release   # target/release/ntscrt(.exe), ntscrt-spike, compare
```

Outside Windows, video decoding and MP4 export run the `ffmpeg` and `ffprobe` executables rather than linking ffmpeg: install ffmpeg so both are on `PATH` (`NTSCRT_FFMPEG` and `NTSCRT_FFPROBE` name them otherwise). That covers the command-line render path; preview sound, packaging and the rest of the desktop app are still Windows work.

## Check against the Mac

From `port/`:

```sh
target/release/ntscrt-spike ../TestAssets/testpattern.png ../Vendor/slang-shaders/crt/crt-royale.slangp out.png 1280 960 320 240 area --ntsc default
COMPARE_BORDER=8 target/release/compare spike/ref-mac/crt-royale-ntsc.png out.png
```

- `NTSCRT_VERSION` at build time stamps the version (CI sets it from the git tag; without it the app is "dev" and doesn't check for updates on its own).
- `NTSCRT_BACKEND=gl|dx12|vulkan|metal` picks the graphics backend (the spike also reads `SPIKE_BACKEND`).
- In Automatic, the window and effects prefer hardware DirectX 12 over Vulkan on the same Intel UHD GPU. Issue #41 recorded repeated loss of both Vulkan devices. The engine still tests each adapter, and Help > Graphics… can still select a backend explicitly.
- [Windows stability investigation](../docs/windows-stability.md) covers the reports, fault tests and remaining hardware checks. `%LOCALAPPDATA%\NTSCRT\crash.log` records errors and `graphics.log` records recent changes of graphics workload, even if no crash handler runs. `NTSCRT_CRASH_DIR=<folder>` redirects both. `NTSCRT_NO_ALERTS=1` sends alerts to stderr for scripts.
- After a system freeze or unexpected power-off, do not try to reproduce it. [windows-graphics-report.ps1](scripts/windows-graphics-report.ps1) prints a local summary of Windows graphics, hardware, power and memory events in UTC, plus current display drivers. It defaults to 14 days and accepts `-Days 30`. It does not start the app or send data.
- `NTSCRT_INTEGER_SCALE=0` starts a test with Integer Scale off. Recovery and Help > Graphics restarts keep the current checkbox setting independently of the look.
- The preview worker starts over after a failure. It sets aside an adapter after one confirmed loss or two panics in two minutes. A third failure on that adapter or five in total within two minutes stop the preview. `NTSCRT_TEST_PANIC=worker` fails the worker once, `worker-always` every time, and `main` the window thread once a picture is up. `engine-lost` and `engine-lost-always` destroy the effects device.
- When the window loses its device, the app restores the picture and look. After a confirmed loss, Automatic tries another hardware backend immediately if one is available. Otherwise it retries once before switching. A third loss in five minutes stops recovery. `NTSCRT_TEST_PANIC=window-lost` destroys the window device on every restart, `window-lost-once` only on the original run, `window-lost-until-switch` until the backend changes. `NTSCRT_RELAUNCH=1` enables restarts under scripted hooks, `0` disables them everywhere.
- At startup the app watches its child process. If it exits abnormally before the window and engine are ready, the watcher tries DirectX 12, OpenGL and Vulkan separately, skipping failed backends. `NTSCRT_WATCHDOG=1` enables this under scripted hooks. `NTSCRT_TEST_ABORT=<window|engine>:<auto+dx12+gl+vulkan>` ends the process at that point under those modes. `NTSCRT_VIDEO_FRAME=n` opens a clip at a frame.
- `graphics.txt` beside the logs selects `dx12`, `vulkan` or `gl` for the window and effects. Help > Graphics… writes the file and offers to restart with the picture and look restored. The app remembers a successful startup fallback or a replacement after device loss once the preview renders. `NTSCRT_GRAPHICS=1` opens the graphics window, `NTSCRT_GRAPHICS_BACKENDS=dx12+vulkan+gl` sets the list for testing, `NTSCRT_GRAPHICS_CHOOSE=dx12` chooses once a picture is up, and `NTSCRT_GRAPHICS_TEST=dx12` chooses and restarts. `WGPU_BACKEND=dx12` with `NTSCRT_BACKEND=dx12` forces both devices.
- The app's hooks: `NTSCRT_SOURCE=<picture or clip>`, `NTSCRT_LOOK=<look.json>`, `NTSCRT_CROP=ratio[,x,y,zoom]`, `NTSCRT_COMPARE=1`, `NTSCRT_ZOOM=factor[,pan x,pan y]` (the preview zoomed), `NTSCRT_PLAY=1` (or seconds to wait first), `NTSCRT_PROFILE=1` (where each preview frame's time goes, on stderr), `NTSCRT_ANIMATE=0`; `NTSCRT_EXPORT=<file.png|mp4|gif>` exports once the preview is up (with `NTSCRT_EXPORT_HEVC=1`, `NTSCRT_EXPORT_LOOPS=n`, `NTSCRT_EXPORT_QUALITY=0–3`), writes the result to `<file>.log` and quits; `NTSCRT_DUMP_SETTINGS=<file>` writes the settings an export got; `NTSCRT_SCREEN_LOOP=1` opens Screen Loop (`NTSCRT_SCREEN_LOOP_PRESET=<preset.json>` loads one), `NTSCRT_SCREEN_LOOP_RENDER=<file.mp4|gif>` renders it, writes `<file>.log` and quits; `NTSCRT_UPDATE_URL=<url or release JSON file>`, `NTSCRT_UPDATE_VERSION=<version>` and `NTSCRT_UPDATE_CHECK=0` steer the update check (snapshot, export and render hooks skip it unless `NTSCRT_UPDATE_URL` is set); `NTSCRT_UI_SNAPSHOT=<png>` saves a screenshot of the window once the latest frame is on screen (after `NTSCRT_SNAPSHOT_AFTER` seconds), then quits. `NTSCRT_ABOUT=1` opens Help > About NTSCRT at launch (for a snapshot). `NTSCRT_AUDIO_MUTE=1` runs a clip's sound silently (everything but the samples: use it for any check that plays a clip), `NTSCRT_AUDIO_OFF=1` leaves the sound out; with `NTSCRT_PROFILE=1` playback prints an `[audio]` line a second (how far the sound is from the picture, or why it is quiet) and the sound's threads say what they opened. `NTSCRT_OPEN=vcr,glitch` opens only those sidebar sections; `NTSCRT_GLITCH=vcr=1,tape_mold=0.7` sets glitch knobs. `NTSCRT_CONNECT_SELFTEST=<png>` with `NTSCRT_CLAUDE_HOME=<scratch folder>` runs the Connect to Claude checks against the scratch folder (never the real Claude settings), prints `CONNECT PASS/FAIL` lines on stderr, snapshots the Connect window and quits; `-` instead of a file skips the window (CI).
- `COMPARE_BORDER=n` leaves out n edge pixels. `COMPARE_MAX_MEAN=x` fails above a mean difference of x.
- GitHub Actions runs every case on Windows for each push that touches `port/` (`.github/workflows/windows-port.yml`).

## The Windows VM

`scripts/win-vm.sh [--user] < script.ps1` runs PowerShell in the Parallels VM "Windows 11" through `prlctl`. Repo checkout: `C:\src\NTSCRT`.
