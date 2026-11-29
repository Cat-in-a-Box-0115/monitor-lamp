# Detent on macOS

Detent supports Apple Silicon with macOS 12.3 or later. Install Rust and the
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

## Now playing

Open **Music** or the **Spotify desktop app**, then open **Settings → Now
playing** in Detent. Click **Allow** next to the player and approve macOS
Automation access. Detent discovers open players without starting them.
If access was denied, enable the player under **System Settings → Privacy &
Security → Automation → Detent**. Use the app bundle when testing permissions.

| Player | Popup and knob | Artwork |
|---|---|---|
| Music | Title, artist, play/pause, next, previous, position and seek for tracks with a usable timeline | Image data from the current track, when Music provides it |
| Spotify desktop | Title, artist, play/pause, next, previous, position and seek for tracks with a usable timeline | Downloaded from the Spotify image CDN when the track supplies a supported URL |
| Browsers and other players | Unavailable | Unavailable |

A playing app takes priority over a paused app. If both apps have the same
playback state, Detent keeps the current source, or uses Spotify when there
is no current source. Detent verifies the process and track again before
sending a command. Live streams and tracks with missing or rejected seek
positions show **Seeking unavailable**.

The knob uses the same synced lyric lookup and timing as on Windows. Lyrics
depend on a usable playback position and a matching lyric sheet. Album
backlighting uses the player's cover while playing and holds its last
colour when paused or when the cover is unavailable.

### macOS API choice

The backend uses public Apple Events based on the two apps' AppleScript
dictionaries. ScriptingBridge addresses the same per-player dictionaries.
Sending the events directly allows PID targeting and a bounded reply time
without launching a script interpreter or either player. The dictionaries
were inspected on Apple Silicon with macOS 26.6.2 (25G83), Music 1.6.6 and
Spotify 1.3.11.2657. Spotify's player position is in seconds and its
duration is in milliseconds. [Apple Events API](https://developer.apple.com/documentation/foundation/nsappleeventdescriptor)
and [Spotify duration measurements](https://github.com/bkuberek/spmeta/blob/main/docs/research/macos-applescript.md).

MediaRemote is private. The framework and the now-playing, command, and seek
symbols are present on 26.6.2. A direct probe returned no metadata in the
restricted session, where live playback could not be established. Published
adapter work reports entitlement checks starting in 15.4 and uses an
entitled system interpreter as a workaround. Detent uses the supported
per-player interfaces for reads and commands. [MediaRemote adapter findings](https://github.com/ungive/mediaremote-adapter).

Apple's Media Player and Now Playing frameworks let apps publish and handle
their own sessions. MusicKit's system player covers Music playback with
separate Music authorization. Spotify's Web API needs OAuth, and its
playback controls are Premium-only. Browser scripting is per site and
requires opt-in settings in browsers such as Safari. Each route
covers its own app, account, or browser context.
[Now Playing](https://developer.apple.com/documentation/NowPlaying),
[MusicKit system player](https://developer.apple.com/documentation/musickit/systemmusicplayer),
[Spotify playback API](https://developer.spotify.com/documentation/web-api/reference/seek-to-position-in-currently-playing-track),
[Safari Developer settings](https://developer.apple.com/documentation/safari-developer-tools/developer-settings).

### Desktop verification

In a normal Mac login session, open the signed bundle and test both allowing
and denying Automation. Play and pause a track in each app. Check cover,
position, seek readback and next/previous in the popup and on the knob.
Switch between players while a seek is pending and confirm that the new
player stays untouched. Verify lyrics on a known match and try the Album
lamp mode. Include a Music track streamed from Apple Music and a Spotify
track with artwork. These checks require the players, their media and the
knob on the Mac.

## Unavailable on macOS

Per-app volume and mixer pins, DDC monitor brightness, Surface Dial, Brush / Undo,
GPU and temperature stats, and now playing from browsers and other players.
