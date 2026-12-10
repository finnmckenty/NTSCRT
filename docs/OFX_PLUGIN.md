# NTSCRT for DaVinci Resolve — building and installing the OpenFX plugin

The plugin in `port/ofx-plugin` runs NTSCRT's whole Windows engine — Digital
video, ntsc-rs, downscale, Glitch/VCR, and the librashader CRT shaders — as an
OpenFX effect, so DaVinci Resolve (and any other OFX host) can apply it to
timeline clips. Every control you see in the NTSCRT app appears as a plugin
parameter, and everything animates with Resolve's keyframes the same way the
app's keyframe timeline animates.

This guide assumes you have never built anything with Rust before. It is four
steps: one-time setup, get the code, build, install.

---

## 1. One-time setup (about 20 minutes)

You need three free things on Windows:

### Git

If you don't have it: download **Git for Windows** from <https://git-scm.com/download/win>,
run the installer, and keep clicking Next — the defaults are fine.

### The Rust compiler

1. Open <https://rustup.rs> and download `rustup-init.exe`.
2. Run it. When it asks, pick option **1) Proceed with standard installation**.
3. It installs the MSVC toolchain by default and then says Rust is installed.
   Close the window.

### The MSVC linker (Visual Studio Build Tools)

Rust on Windows links with Microsoft's tools:

1. Open <https://visualstudio.microsoft.com/downloads/>, scroll to
   **Tools for Visual Studio**, download **Build Tools for Visual Studio 2022**.
2. Run the installer. In the "workload" picker, tick **Desktop development
   with C++** (nothing else is needed).
3. Install (a few GB, takes a while).

You do **not** need LLVM or Clang: the plugin's OpenFX bindings are checked
into the repo (`src/pregenerated.rs`), so a normal build never touches them.

---

## 2. Get the code (about 10 minutes)

1. On GitHub, open <https://github.com/finnmckenty/NTSCRT> and click **Fork**.
2. In your fork, click **Code**, copy the HTTPS URL, then in a terminal:

   ```bat
   git clone https://github.com/<you>/NTSCRT.git
   cd NTSCRT
   git submodule update --init --recursive
   ```

   The submodules pull in the vendored `ntsc-rs` and the RetroArch shader
   collection — both are needed to build.

3. Add the plugin code:

   - **If you have a patch file** (from the wrapper author): `git apply NTSCRT-ofx-plugin.patch`
   - **If you have a folder** (`ofx-plugin/`): copy it into `port/`, then open
     `port/Cargo.toml` and add `"ofx-plugin"` to the members line so it reads:

     ```toml
     members = ["engine", "media", "codec", "spike", "app", "ofx-plugin"]
     ```

---

## 3. Build (5–15 minutes the first time)

One piece of one-time setup first: the port's engine builds against a pinned,
patched librashader checkout that a script creates. From **Git Bash** (the
terminal that came with Git):

```bash
cd /path/to/NTSCRT/port
bash fetch-librashader.sh
```

It clones librashader and applies the port's patch; you'll see it say
`librashader <commit>: patched`. You only ever do this once. (If you build
with `package.ps1` below, it runs the script for you when the folder is
missing.)

Then, in the same terminal:

```bat
cd port
cargo build --release -p ntscrt-ofx-plugin
```

The first build compiles the whole engine, so it takes a few minutes and a lot
of "Compiling" lines scroll past. Later builds take seconds. When it finishes,
the plugin is at:

```
port\target\release\ntscrt_ofx_plugin.dll
```

### Or do steps 4 and 5 in one go

`port\ofx-plugin\package.ps1` builds the plugin and assembles the finished
bundle (plugin + shaders + presets) in one step:

```bat
powershell -ExecutionPolicy Bypass -File port\ofx-plugin\package.ps1
```

It prints where the bundle landed (`port\target\NTSCRT.ofx.bundle`). Skip to
step 4.

---

## 4. Assemble the bundle

Resolve loads OpenFX plugins from bundles — a folder shaped like this:

```
NTSCRT.ofx.bundle
└── Contents
    ├── Win64
    │   └── NTSCRT.ofx          ← the .dll, renamed
    └── Resources
        ├── shaders             ← the CRT shaders (crt/, include/, blurs/)
        ├── presets             ← the looks (the app's preset JSONs)
        └── licenses
```

`package.ps1` builds all of that for you. If you're doing it by hand:

1. `mkdir "NTSCRT.ofx.bundle\Contents\Win64"`, `mkdir "NTSCRT.ofx.bundle\Contents\Resources"`
2. Copy `port\target\release\ntscrt_ofx_plugin.dll` into `Contents\Win64` and
   rename it **`NTSCRT.ofx`**.
3. Copy these into `Contents\Resources`:
   - `Vendor\slang-shaders\crt`, `Vendor\slang-shaders\include`, and
     `Vendor\slang-shaders\blurs\shaders\royale` (keep that nesting:
     `shaders\blurs\shaders\royale`), all under a folder named `shaders`
   - the repo's `presets` folder
   - `LICENSE` and `THIRD_PARTY_NOTICES.md`

---

## 5. Install and use

1. Copy the whole `NTSCRT.ofx.bundle` folder into:

   ```
   C:\Program Files\Common Files\OFX\Plugins
   ```

   Create the `Plugins` folder if it isn't there (Administrator permission is
   asked for — that's normal). This is exactly where the plugin looks for its
   shaders and presets, so the standard install finds them on its own.

2. Start DaVinci Resolve. In the **Effects Library**, the plugin is under
   **Filters** as **NTSCRT** (group "Filter"). Drop it on a clip in the Edit
   page's Inspector or the Color page's OpenFX panel.

3. The Inspector shows NTSCRT's groups: **Look**, **Crop**, **Digital video**,
   **NTSC (VHS)**, **Downscale**, **Glitch (TV)** with the VCR tape and deck
   panels, and **CRT display**. Defaults match the app's house defaults, so
   adding the effect with NTSC on and nothing else touched gives the app's
   "new defaults" VHS look. Controls that can't do anything right now are
   greyed, with the reason in the tooltip (a stage that's off, the antenna
   socket without RF in, a CRT parameter its own gate turns off — the same
   rules the app's panels use).

   - **Look** — pick a built-in look from the popup (the app's presets, found
     next to the plugin) or point **Look file** at any look .json. A look
     loads its values **into** the controls, which stay editable — tweak
     freely from there — and plays its keyframe animation over the clip
     (a still loops it on the look's own clock). Setting it back to None
     keeps the values and stops the animation.
   - **Digital video** — picking a **Format** also sets **Downscale width**
     (as the app's picker does), which you can change freely afterwards; the
     picture comes back up to the frame size on its own.
   - **CRT display** — choosing a **Preset** opens that preset's own named
     parameter group (sections like the app's shader panel: Mask, Geometry,
     Beam ...), live and gated the same way. The **Raw shader params** group
     (sixteen slots plus a JSON field) is for **Custom preset file** — a
     .slangp of your own, whose parameters the plugin can't name in advance.

4. Every parameter can be keyframed in Resolve; between keys, values blend
   the way the app's keyframe timeline blends them. Tape/deck "conditions"
   (Moldy, Dirty heads, ...) are popups that set many knobs at once — the
   sliders you actually move override the condition for that knob, as in the
   app.

### Trying it quickly

The **Glitch** stage changes nothing until a knob moves — to see the VCR:
turn **Stage on (reception)** off, **VCR (play from tape)** on, pick
**Tape: Bootleg** and **Deck: Worn heads**. For the CRT: pick
**Preset: CRT Royale**. For a camera look: **Digital video → Stage on**,
**Format: MiniDV**.

---

## Troubleshooting

**`error: linker ... not found` or `link.exe` errors** — the Visual Studio
Build Tools' C++ workload from step 1 is missing or you installed Rust before
it. Re-run `rustup-init.exe` after installing the Build Tools, or restart the
terminal so PATH changes apply.

**`cargo build` says `ofx-plugin` is not a member** — the `members` line in
`port/Cargo.toml` doesn't list `"ofx-plugin"` (see step 2.3).

**Build fails with messages about `vendor/openfx` or `bindgen`** — you set
`NTSCRT_OFX_REGEN=1` without LLVM. A normal build doesn't need it; unset the
variable. Only regenerate bindings if you changed the vendored OFX headers,
and then install LLVM (<https://llvm.org/releases/>, "add LLVM to PATH") and
build with `--features regen`.

**Resolve doesn't show the plugin** — check the bundle really is at
`C:\Program Files\Common Files\OFX\Plugins\NTSCRT.ofx.bundle\Contents\Win64\NTSCRT.ofx`,
and that the file is a `.dll` renamed to `NTSCRT.ofx` (not still named
`ntscrt_ofx_plugin.dll`). Restart Resolve after installing.

**The effect renders black, or errors appear in the timeline** — the CRT
stage couldn't find the shaders folder. In the Inspector, set **CRT display →
Shaders folder** to the `shaders` folder (the one containing `crt/`).

**Nothing happens when I turn a knob** — most Glitch and Digital video
controls are gated by their stage's switch, the way the app's panels are:
**Digital video → Stage on**, **Glitch → Stage on (reception)**, the antenna
socket also needs **RF input**, the tape and deck panels need **VCR (play
from tape)**. Greyed controls say why in the tooltip.

**Something renders wrong and you want to see why** — the plugin keeps a log
at `%TEMP%\ntscrt_ofx_debug.log`. In an ordinary session it holds only what
matters: failures (a render or look that didn't load, a control the host
refused to grey out, a panic) and a few once-a-session lines (the engine
and graphics adapter, which shader is in use). For the full trace — every
action and every step of every render — start Resolve with
`NTSCRT_OFX_LOG=1` set in its environment first. Delete the file, reproduce,
and read the last lines.

**To pick the GPU the engine uses** — set the environment variable
`NTSCRT_BACKEND` to `dx12`, `vulkan` or `gl` before starting Resolve (the
engine picks the high-performance adapter by default).

---

## What's different from the app (known limitations)

- **Evolving tape damage.** The Glitch stage simulates a TV receiver over
  time, and the plugin keeps that receiver running across frames: playback
  builds up the accumulating damage (dirt on the heads, sticky tape coming
  around) exactly like the app's preview, and a knob turn or a scrub
  continues from about a second back instead of starting over. Two edges
  differ from the app: the receiver's clock loops within each minute of
  clip time (harmless — it's hidden in the damage), and a look's keyframes
  that animate the **Glitch** knobs re-derive the receiver per moment rather
  than through the animation.
- **The Digital video stage's datamosh** propagates from frame to frame in
  the app's video exporter; in the plugin each frame is its own keyframe, so
  the mosh shows within the frame but doesn't smear *across* frames.
- **The Screen Loop stage** (the camera pointed at its own TV) isn't part of
  the plugin.
- **The panel is built once.** An OpenFX host builds its parameter panel
  from the plugin's description when the effect loads, so all seven CRT
  presets' parameter groups are always in it (closed until chosen) — a host
  can't add and remove controls per preset. Controls that don't apply are
  greyed with the reason. The **Built-in look** popup is the same: it lists
  the looks found in the default looks folder when the plugin loads; a
  different **Looks folder** needs a reopen (or use **Look file**, which
  reads any look .json straight away).
- **Audio** stays on the original clip, as with any OFX effect.

Everything else — every slider, toggle, choice, format, tape and deck
condition, CRT preset with its own named parameters, look file, look
animation, and keyframing — behaves like the app.

### Measured performance (Ryzen 5 4600G + RTX 5060, Resolve 21.1.1, 720p)

- A typical render: under 50 ms (1043 of 1355 renders in a real editing
  session; median well under). With the Glitch stage running a heavy VCR
  look: ~35 ms per simulated second when the receiver must catch up —
  playback itself is incremental, and after a knob turn or a scrub it
  resumes from about a second back (~54 ms measured).
- The graphics device is created once, when the effect is applied (~0.4-0.9
  s, once per Resolve session); a render's worst case is bounded by the
  receiver's one-minute clock window.

## Licenses

The plugin is MIT, like NTSCRT. It embeds ntsc-rs (MIT OR ISC OR Apache-2.0)
and runs the RetroArch shaders through librashader (MPL-2.0); several CRT
presets are GPL. Distributing the bundle makes the GPL shaders' texts apply —
they're already inside (`Resources\shaders` carries each preset's own notice,
and `Resources\licenses` has the rest). Read `THIRD_PARTY_NOTICES.md`.
