# NTSCRT for DaVinci Resolve

Seven independent OpenFX filters for macOS 14 or later. One bundle registers all seven under **NTSCRT**. Drop just one on a clip or put several in series. Each instance has its own settings, animation and Mix control. At zero Mix the source passes through unchanged.

## Install the Mac beta

1. Quit Resolve. [Download the signed installer](https://github.com/finnmckenty/NTSCRT/releases/download/openfx-v1.0.0-beta.1/NTSCRT-OpenFX-1.0.0.pkg) and open it. It installs `NTSCRT.ofx.bundle` in [the Mac OpenFX directory](https://openfx.readthedocs.io/en/main/Reference/ofxPackaging.html#installation-location), `/Library/OFX/Plugins/`. The standalone NTSCRT app is optional.
2. Open Resolve and search for **NTSCRT** in Effects. Try **VCR** on a clean clip. Choose a tape condition, then adjust tracking or wear. Preset menus load values into the controls and return to their first entry.
3. To remove the effects, quit the host and remove only `/Library/OFX/Plugins/NTSCRT.ofx.bundle`.

For manual installation, [download the disk image](https://github.com/finnmckenty/NTSCRT/releases/download/openfx-v1.0.0-beta.1/NTSCRT-OpenFX-1.0.0.dmg) and follow the enclosed [instructions](Install.txt). Choose one installation method.

The beta supports Apple Silicon and Intel Macs. Its OpenFX tests use a small host that drives the actual plug-in binary. Resolve still needs an in-app check.

## Choosing effects

| Filter | What it does |
| --- | --- |
| Crop | Frame the shot at 4:3, square, portrait or another ratio. Zoom and reposition the shot. The unused part of the timeline frame stays black. |
| Digital Video | Use a camera and codec such as MiniDV, Webcam or Datamosh. The format menu loads a starting point for the camera and compression controls. |
| Downscale | Reduce the raster with a choice of six sampling filters, then enlarge it with hard pixel edges. |
| VCR | Pick a cassette and deck, adjust playback or damage the tape. The receiving TV is healthy. |
| TV Glitch | Tune a TV directly, including RF reception, sync loss, ghosting and snow. There is no tape in this signal path. |
| CRT | Select one of the seven bundled display shaders. The inspector shows its parameters. Raster width sets the density of the lines. |
| Screen Loop | Film the source and delayed copies of that same shot. Adjust the camera, delay and number of feedback passes. The loop contains only this effect. |

For an analog chain, try **Digital Video → [ntsc-rs](https://github.com/ntsc-rs/ntsc-rs) → Downscale → VCR → TV Glitch → CRT**. Skip any step. Install ntsc-rs separately for composite encoding. If you use VCR, try turning off tape effects in ntsc-rs. Screen Loop can go before or after any of the others.

Every effect returns a full timeline frame. For example, VCR and CRT can each work at 640 pixels wide on a 1920-wide timeline without adding Downscale. Separate nodes exchange rendered pictures, so a stack can differ from the app's shared low-resolution signal path.

## Rendering notes

- Use display-referred SDR footage. The host supplies float or 8-bit RGBA. Effects process RGB through NTSCRT's 8-bit pipeline. Mix blends back into the original host pixels at their original precision, keeping the source alpha matte in place.
- The plug-ins request CPU buffers. The digital codec runs on CPU and the other effects use Metal internally. Large frames, deep feedback and long codec histories can be expensive.
- Resolve can ask for frames in any order. Digital Video and Screen Loop look back up to 60 source frames. Screen Loop holds the oldest available frame for deeper copies and uses the current camera settings for the loop. When the host offers no temporal image access, the effects use the current source picture for earlier frames. VCR requests earlier pictures for both fields and recording edits.
- The tape and receiver use short overlapping simulation windows on the clip clock. Accumulated dirt, an unlocked picture or a sustained recording disturbance can change at the boundaries (about 12 seconds for VCR and 60 seconds for TV Glitch).
- Proxy renders scale the working raster to the requested render scale. Check scanlines and small defects at full timeline quality.

## Build and verify

Use the [Mac build prerequisites](../DEVELOPMENT.md#prerequisites). The nested submodule supplies the OpenFX headers only. The build uses the app's CLI to read the CRT control definitions on a Metal-capable Mac. The completed plug-in is self-contained.

```sh
git submodule update --init --recursive
./scripts/build-ofx.sh
./scripts/test-ofx.sh
./scripts/package-ofx.sh
```

The builder includes each architecture available in the local librashader build. With both Rust targets installed this gives a universal Mac bundle. The installer script checks architecture coverage, the bundle signature and the package file list. It produces an unsigned `dist/NTSCRT-OpenFX.pkg` for local testing. Neither script installs into the system directory.

For distribution, use the version in `OFX/Info.plist`, both Rust targets, a Developer ID Application identity and [the app's notarization profile](../DEVELOPMENT.md#releasing-signed--notarized-dmg). The package also needs a Developer ID Installer identity.

```sh
./scripts/make-release.sh 1.0.0 --openfx
./scripts/make-release.sh 1.0.0 --openfx-dmg
```

The release script signs and tests the bundle, signs the selected download, submits it for notarization, staples the ticket and verifies Gatekeeper acceptance. Publish the resulting versioned files under an `openfx-` tag. Keep beta releases marked as prereleases so the app updater follows the desktop releases.

For a Resolve check, apply one effect at a time to a moving clip. Confirm its controls appear, animate Mix, scrub backwards, then reopen the project and compare a rendered section to the viewer. Try a second instance with different settings and a separate ntsc-rs node.
