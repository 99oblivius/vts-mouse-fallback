# VTS mouse fallback

Lost your face tracking mid-stream? This little VTube Studio plugin keeps your model alive
until it's back. Configure mouse movement to move head, eyes, and more.  
Mouth keeps moving naturally to your voice, and your eyes keep blinking.  
Once the tracker finds your face again, control blends back to it.

It works with VTube Studio's own tracking with support for VBridger.

## Download

- **Windows:** [installer](https://github.com/99oblivius/vts-mouse-fallback/releases/latest/download/vts-mouse-fallback-setup.exe).
  Install it as a user with optional autostart.
- **Linux:** [AppImage](https://github.com/99oblivius/vts-mouse-fallback/releases/latest/download/vts-mouse-fallback-x86_64.AppImage).
  Make it executable and run it.

Older versions are on the [releases page](https://github.com/99oblivius/vts-mouse-fallback/releases).

## Running it

Start VTube Studio and enable its API under *Settings → Start API*. Then start the plugin
and allow it in the permission prompt VTS shows on first connect.

The toggle turns the fallback on or off.

### Settings

| Setting | Default | Range | Meaning |
|---|---|---|---|
| Rate | 60 Hz | 5–60 Hz | Updates sent to VTS per second |
| Ramp | 500 ms | 0–2000 ms | Time for a full blend in or out |
| Engage | 50 ms | 0–3000 ms | How long the face must be lost before the fallback starts |
| Release | 250 ms | 0–3000 ms | How long the face must be back before control returns |

**Tracker**:

- **VTS** (default): VTube Studio's own tracking.
- **VBridger:** pick it whenever VBridger runs.

**Parameters** lists every parameter fallback can control.

Each row has parameter, source, value range, and smoothing.  
Pick your preferred microphone to drive the voice actions on that window as well.

Settings and the VTS token are stored per user, in `%LOCALAPPDATA%\oblivius\vts_mouse_fallback`
on Windows and `~/.config/oblivius/vts_mouse_fallback` on linux. Uninstalling keeps them.

## How it works

- **Face lost:** once the face has been lost for the *Engage* time, the fallback ramps in
  over the *Ramp* time. Each enabled parameter follows its source: mouse X/Y, voice,
  blink, or a fixed value.
- **Face found:** once the face has been back for the *Release* time, the fallback ramps
  out again.
- **VTube Studio tracking:** the fallback injects weighted values and VTS blends them with
  its own tracking.
- **VBridger:** VBridger owns the tracking parameters, so the fallback adds an offset on
  top of them instead, reading VBridger's `VBridgerFaceFound` flag as the face signal.
  When the face returns, the model follows the live camera and the remaining offset fades
  out.

### Command line

| Flag | Effect |
|---|---|
| `--headless` | Runs without a window, using the saved settings |
| `--params` | Lists plugin-added parameters, then streams the tracker's values for a while, to see what changes when tracking is lost (`diagnose.cmd`) |
| `--trace` | Writes `trace.csv` beside the settings: one row per update with the face flag, blend weight and every value read and sent (`trace.cmd`) |

`VTS_URL=ws://host:port` overrides the saved VTS address.

## Building

```bash
cargo build --release
```

Linux builds need the ALSA headers (`libasound2-dev` on Debian and Ubuntu, `alsa-lib` on
Arch). The pinned toolchain (`rust-toolchain.toml`) installs itself through rustup on first
use. With Nix, `nix run github:99oblivius/vts-mouse-fallback` builds and runs it.

Cross-compiling the Windows build from Linux needs [cargo-xwin](https://github.com/rust-cross/cargo-xwin):

```bash
cargo xwin build --release --target x86_64-pc-windows-msvc
```

The Windows build links the C runtime statically (`.cargo/config.toml`), so the `.exe`
runs on a clean install. Copy `diagnose.cmd` and `trace.cmd` next to it.

Pushing a `v*` tag matching the `Cargo.toml` version builds both release downloads and
publishes them.

## License

[MIT](LICENSE). Release bundles include the licenses of the third-party code they contain.

## AI use

VTS mouse fallback is written with AI tools, and its logo was co-created with one. Its developer
makes every directive, design and architecture decision, and reviews, tests and maintains the
code. The app generates no AI content: its voice detection runs a small speech detection model
locally on your device.
