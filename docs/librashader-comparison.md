# CRT memory and rendering with librashader 0.12.1

29 December 2026 UTC. Baseline `a0d3433` includes the [Windows fixes for #41](windows-stability.md) and the same measurement tools as the trial. Both builds use [the same shaders](https://github.com/libretro/slang-shaders/tree/cb01f2f238700eed7ec1c859be1737a9fbcdcb7c) and NTSCRT’s optimized ntsc-rs 0.9.4.

The baseline uses [librashader 0.10.1](https://github.com/SnowflakePowered/librashader/tree/76462c030b75c4f2d56e5386c3d4d7d1128318b8). It creates a second set of render targets to retain previous frames. [0.12.1](https://github.com/SnowflakePowered/librashader/tree/07ac790cdb9826f37cf8e1daf5011f03e3c4daa7) [allocates those textures only for passes that read feedback](https://github.com/SnowflakePowered/librashader/blob/07ac790cdb9826f37cf8e1daf5011f03e3c4daa7/librashader-runtime/src/framebuffer.rs#L227-L254). The native Mac comparison isolates the library. The Windows engine also moves from wgpu 28 to 30.0.1, the same version as the app window. The two devices remain separate.

## Live allocations in MiB

The two tests measure different parts of the pipeline. Compare the old and new builds within each test.

| Shader | DX12 engine before | After | Saved | Metal chain before | After | Saved |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Aperture | 191.69 | 149.50 | 22.0% | 84.83 | 42.64 | 49.7% |
| Easymode | 191.69 | 149.50 | 22.0% | 84.83 | 42.64 | 49.7% |
| Glow Gaussian | 388.44 | 248.25 | 36.1% | 282.33 | 141.39 | 49.9% |
| Glow Lanczos | 388.44 | 248.25 | 36.1% | 282.33 | 141.39 | 49.9% |
| Hyllian | 380.44 | 202.12 | 46.9% | 273.23 | 136.98 | 49.9% |
| Royale | 553.75 | 333.38 | 39.8% | 445.66 | 225.27 | 49.5% |
| CRT Sim | 202.00 | 156.25 | 22.6% | 95.09 | 49.16 | 48.3% |

- **Mac** uses the native Metal bridge on an Apple M1 Max. Each shader runs in a fresh process. The value is the change in `MTLDevice.currentAllocatedSize` from just before chain creation until after 12 completed frames. The 640 × 480 input, 3840 × 2880 BGRA8 output and readback buffer are already allocated at the start. Each chain uses the shader’s own defaults.
- **Windows** uses the Microsoft Basic Render Driver (software DX12) in Parallels. The figures cover the effects engine’s live textures and buffers after the second preview readback. A synthetic 1920 × 1440 source is downscaled with Area to 640 × 480. VCR is on. CRT uses the app defaults at 3840 × 2880 with Integer Scale displaying 1280 × 960. There is no window, decoder or audio device in the measurement.

With CRT off, the DX12 engine held 64.94 MiB in both builds. For Hyllian, Royale and both Glow variants, the allocator reduced the total space it reserved from 768 to 512 MiB. For the three lighter shaders, it reserved 512 MiB in both builds. After unloading the source, each run returned to zero textures and 0.75 MiB of live buffers in a 256 MiB reservation.

These snapshots measure neither peak hardware VRAM nor the entire application. Earlier work on #41 reduced repeated allocations between frames. This experiment measures what remains allocated once rendering has settled. A smaller working set may help a machine under memory pressure. The tests do not establish the cause of the reported PC freeze or power loss. No physical Windows GPU or Vulkan presentation was tested here.

## Picture comparison

- The Mac native bridge produced identical raw bytes across each 12-frame sequence for all seven shaders (84 frames). The Intel slices also matched when run through Rosetta on the same Mac. The existing ABI 2 bridge loaded the universal library without any header changes.
- Two inputs, `game-frame.png` and `testpattern.png`, with NTSC on and off gave 28 matching PNGs with the same named CRT settings. The unmodified smoke test also matched all 28 after restoring parameter order.
- The Rust CLI rendered all 49 saved looks on Metal, 31 with CRT enabled. At 0.5 seconds on the game frame and a 1280-pixel long edge, all 49 PNGs matched byte for byte.
- The Rust renderer matched 48 out of 48 full RGBA frames on each of Metal, Windows DX12 and Windows OpenGL (Parallels). Each test compared the same backend before and after the upgrade. For each shader and a CRT-off control, the [probe](../port/engine/src/crt_profile.rs) captured the first and second previews, a 1504 × 1128 preview with Integer Scale off, a 1920 × 1440 export and two 1280 × 960 renders with NTSC off and on.
- The upgraded Rust engine on Metal passed all 14 comparisons against the native Mac reference PNGs. This separate cross-renderer check uses the existing 8-pixel crop and 1.0 out of 255 mean error limit. The largest mean was 0.242 for CRT Sim with NTSC.

### Why Royale used to look different

[crt-smoke](../Sources/CrtSmoke/main.swift) writes the midpoint of the first slider as a readback test. [Upstream changed the order](https://github.com/SnowflakePowered/librashader/commit/db8b869774c56654398a47aaf9bfc8c87c69c89c). On Royale, the test used to set `convergence_offset_x_g` to its default of 0. It now set `mask_sample_mode_desired` to 1 instead of 0. That produced a mean absolute RGB difference of about 8 levels out of 255. Setting the mask to the same mode in both libraries eliminated the difference in all eight comparisons, testing both modes.

Hyllian also relies on declaration order for section headings. The [shared patch](../licenses/librashader-parameter-order.patch) keeps the first declaration of each parameter and applies preset overrides by name. All 171 controls across the seven shaders matched the previous labels, ranges, steps, defaults and order. The [regression test](../port/engine/tests/mac_parity.rs) checks the order.

The Windows build retains [serial OpenGL compilation](../port/librashader-wgpu-serial-gl.patch), the [Vulkan timeout fix](../port/wgpu-hal-vulkan-acquire.patch) and the single-level pass texture workaround. This release already contains the old push-constant fix.

## Repeat the measurements

Use separate checkouts of `a0d3433` and this revision, both with submodules initialized. Keep old and new output directories separate. Use the same computer, backend, GPU and shader files for each pair.

Build each Mac library using the commands for its revision in [DEVELOPMENT.md](../DEVELOPMENT.md). From either checkout run the following, substituting the two library paths.

```sh
scripts/measure-crt-memory.sh /path/to/old/librashader.dylib > old.tsv
scripts/measure-crt-memory.sh /path/to/new/librashader.dylib > new.tsv
diff <(cut -f1,7 old.tsv) <(cut -f1,7 new.tsv)
```

For the Rust engine, use Git Bash on Windows or a shell on macOS. Run once in each checkout. Set `NTSCRT_BACKEND` to `dx12`, `gl` or `metal`. The engine test needs about 280 MiB of disk space per run.

```sh
port/fetch-librashader.sh
cd port
export NTSCRT_BACKEND=dx12
export NTSCRT_PROFILE_DIR="$PWD/target/frames-$NTSCRT_BACKEND"
cargo test --locked --release -p ntscrt-engine --lib crt_memory_and_pixels -- --ignored --nocapture
```

Compare the output directories with `diff -qr`. Each RGBA8 file has its dimensions in the name. The `MEM` rows in the test output include counts, texture and buffer bytes, live allocated bytes and reserved bytes. Only DX12 provided useful byte counts on these machines. A zero from an unsupported counter gives no memory information.

## Separate ntsc-rs check

Keep the optimized 0.9.4 core for historical renders. [0.9.7](https://github.com/ntsc-rs/ntsc-rs/releases/tag/v0.9.7) read all 49 settings payloads but changed the CPU output for all 38 NTSC-enabled looks on a 640 × 480 chart at frame 7. It [removed phase controls](https://github.com/ntsc-rs/ntsc-rs/commit/7ebb1aa5a88f7e5249c879f8addd083b8f6966cc), including the offset of 3 used by 37 of those looks. [The random generator changed too](https://github.com/ntsc-rs/ntsc-rs/commit/2e62530da72e40130b5b62d0c17c4bf8c1328415). CPU timing showed no consistent improvement.

An isolated prototype brought over only [2D and 2D Adaptive](https://github.com/ntsc-rs/ntsc-rs/commit/b21ff89547b4070e3455072826ad56cf0c08581a). All 294 comparisons with the existing CPU output matched across 49 settings payloads, three frame numbers and two pixel formats on Apple Silicon. The new modes matched upstream in 60 controlled comparisons with noise disabled and phase offset zero. Adaptive reduced flicker on a static red and cyan checkerboard but showed more false color than the existing two-line comb on fine gray stripes. These are candidates for optional controls. This branch leaves ntsc-rs unchanged.
