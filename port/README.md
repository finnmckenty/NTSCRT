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
- `fetch-librashader.sh` + `librashader-wgpu-push-constants.patch` — librashader at the Mac app's pinned commit, with a fix its wgpu runtime needs at that commit.

## Build

```sh
port/fetch-librashader.sh          # once; Git Bash on Windows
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
- When things fail (`app/src/crash.rs`): every panic, and every export that fails, is appended to `%LOCALAPPDATA%\NTSCRT\crash.log` (`NTSCRT_CRASH_DIR=<folder>` puts it elsewhere) with the version, Windows build and graphics adapter; the render thread starts over after a failure (two in two minutes on one graphics adapter set it aside for the next, five in all is the end) and says so in the window; a panic on the window's thread, or a window that can't start, shows a message box first (`NTSCRT_NO_ALERTS=1`: stderr only, for scripts). `NTSCRT_TEST_PANIC=worker` fails the render thread once on its first render, `worker-always` every time, `main` fails the window's thread once a picture is up. `engine-lost` / `engine-lost-always` lose the engine's graphics device instead (the render thread starts over; an adapter that keeps failing is set aside for the next). `window-lost` loses the window's device once a picture is up (`window-lost-once`: not in a run that is itself a restart): the app starts itself again with the picture and the look, on the other of Vulkan and DirectX 12 the second time, and gives up the third (`app/src/recover.rs`; `NTSCRT_RELAUNCH=1` turns that on under the scripted hooks, `0` off everywhere).
- The app starts itself and watches (`app/src/startup.rs`): the process the user opens starts the real one as a child and, if that ends before its window and engine are up (a graphics driver killing the process), starts it again held to DirectX 12, then OpenGL, then Vulkan, and keeps what worked in graphics.txt. Off under the scripted hooks unless `NTSCRT_WATCHDOG=1`. `NTSCRT_TEST_ABORT=<window|engine>:<auto+dx12+gl+vulkan>` ends the process at that point under those modes. `NTSCRT_VIDEO_FRAME=n` opens a clip at a frame.
- `graphics.txt` beside the crash log, first line `dx12`, `vulkan` or `gl`: the one backend used, for the window and the effects (the others are not loaded). Help > Graphics… writes it (`app/src/graphics_ui.rs`; the app writes it itself after two losses in a row) and offers to restart with the picture and the look put back. `NTSCRT_GRAPHICS=1` opens that window at launch, `NTSCRT_GRAPHICS_BACKENDS=dx12+vulkan+gl` lists those whatever the PC has, `NTSCRT_GRAPHICS_CHOOSE=dx12` chooses one once a picture is up, `NTSCRT_GRAPHICS_TEST=dx12` chooses and restarts. `WGPU_BACKEND=dx12` (egui's own variable) with `NTSCRT_BACKEND=dx12` forces both, in 0.30.1 too.
- The app's hooks: `NTSCRT_SOURCE=<picture or clip>`, `NTSCRT_LOOK=<look.json>`, `NTSCRT_CROP=ratio[,x,y,zoom]`, `NTSCRT_COMPARE=1`, `NTSCRT_ZOOM=factor[,pan x,pan y]` (the preview zoomed), `NTSCRT_PLAY=1` (or seconds to wait first), `NTSCRT_PROFILE=1` (where each preview frame's time goes, on stderr), `NTSCRT_ANIMATE=0`; `NTSCRT_EXPORT=<file.png|mp4|gif>` exports once the preview is up (with `NTSCRT_EXPORT_HEVC=1`, `NTSCRT_EXPORT_LOOPS=n`, `NTSCRT_EXPORT_QUALITY=0–3`), writes the result to `<file>.log` and quits; `NTSCRT_DUMP_SETTINGS=<file>` writes the settings an export got; `NTSCRT_SCREEN_LOOP=1` opens Screen Loop (`NTSCRT_SCREEN_LOOP_PRESET=<preset.json>` loads one), `NTSCRT_SCREEN_LOOP_RENDER=<file.mp4|gif>` renders it, writes `<file>.log` and quits; `NTSCRT_UPDATE_URL=<url or release JSON file>`, `NTSCRT_UPDATE_VERSION=<version>` and `NTSCRT_UPDATE_CHECK=0` steer the update check (snapshot, export and render hooks skip it unless `NTSCRT_UPDATE_URL` is set); `NTSCRT_UI_SNAPSHOT=<png>` saves a screenshot of the window once the latest frame is on screen (after `NTSCRT_SNAPSHOT_AFTER` seconds), then quits. `NTSCRT_ABOUT=1` opens Help > About NTSCRT at launch (for a snapshot). `NTSCRT_AUDIO_MUTE=1` runs a clip's sound silently (everything but the samples: use it for any check that plays a clip), `NTSCRT_AUDIO_OFF=1` leaves the sound out; with `NTSCRT_PROFILE=1` playback prints an `[audio]` line a second (how far the sound is from the picture, or why it is quiet) and the sound's threads say what they opened. `NTSCRT_OPEN=vcr,glitch` opens only those sidebar sections; `NTSCRT_GLITCH=vcr=1,tape_mold=0.7` sets glitch knobs. `NTSCRT_CONNECT_SELFTEST=<png>` with `NTSCRT_CLAUDE_HOME=<scratch folder>` runs the Connect to Claude checks against the scratch folder (never the real Claude settings), prints `CONNECT PASS/FAIL` lines on stderr, snapshots the Connect window and quits; `-` instead of a file skips the window (CI).
- `COMPARE_BORDER=n` leaves out n edge pixels. `COMPARE_MAX_MEAN=x` fails above a mean difference of x.
- GitHub Actions runs every case on Windows for each push that touches `port/` (`.github/workflows/windows-port.yml`).

## The Windows VM

`scripts/win-vm.sh [--user] < script.ps1` runs PowerShell in the Parallels VM "Windows 11" through `prlctl`. Repo checkout: `C:\src\NTSCRT`.
