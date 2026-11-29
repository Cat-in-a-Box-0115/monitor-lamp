# Detent on macOS

Phase 1 supports Apple Silicon with macOS 12.3 or later. Install Rust and the
Xcode Command Line Tools. From the repository on the Mac:

```sh
cargo build --locked
cargo run --locked
```

To build and open an ad hoc signed menu-bar app instead:

```sh
./tools/bundle-macos.sh          # USB serial
./tools/bundle-macos.sh --ble    # USB serial and experimental Bluetooth
open target/Detent.app
```

Click the menu-bar icon for the popup. Right-click for **Open Detent**, lamp
actions, screen sync, and **Quit**. Set the lamp IP and token in **Settings →
Lamp**. Settings and the log live under `~/Library/Application Support/Detent/`.

**Open at login** is opt-in at **Settings → General** when running from the
bundle. Move the app to a stable location such as `/Applications` first. The
setting writes `~/Library/LaunchAgents/com.detent.Detent.plist` and takes effect
at the next sign-in. If you move the app later, open it at the new location so
Detent can update the agent.

## Permissions and devices

- **Lamp control** needs Local Network access on macOS 15 or later. If the lamp
  connection test fails, check **System Settings → Privacy & Security → Local Network**.
- **Screen sync** requests Screen Recording when you select **Match screen**.
  If denied, allow Detent under **System Settings → Privacy & Security →
  Screen & System Audio Recording**, then reopen it. ScreenCaptureKit samples
  the main display and excludes audio.
- **USB** finds the knob by VID/PID on its `/dev/cu.*` port. Setup and firmware
  updates use USB. For **BLE**, enable pairing on the knob, then scan in
  **Settings → Knob** and select the device. Allow Bluetooth access when macOS
  asks. Connecting over USB takes precedence. Rebuilding an ad hoc signed app
  can require permission approval again.
- **Per-app knob modes** use the frontmost application. Choose a macOS
  `.app` in **Settings → Apps**. Grant **Accessibility** in Privacy &
  Security for scroll and zoom. The Apps page shows whether Detent has access.
- **Volume and mic mute** use the default Core Audio devices. Some outputs
  expose fixed volume, and some inputs lack a writable hardware mute control.
  Detent reports either control as unavailable when the device lacks it.

## Unavailable on macOS

Per-app volume and mixer pins, DDC monitor brightness, Surface Dial, Brush / Undo, and GPU
and temperature stats. Now playing, media transport, cover art, lyrics, and
album-driven lighting are deferred to Phase 2.
