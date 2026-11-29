# Knob link protocol, v2

This is the shared reference for Detent (this repo, `src/protocol.rs`) and the knob firmware
(`Cat-in-a-Box-0115/motorized-knob`). Update this file whenever either side changes the protocol. Bump `PROTO_VER` for incompatible changes.

## Transport

- **USB:** the knob is a composite device with **VID `0x303A`** (Espressif) and **PID `0x8D01`** (this project).
  - HID consumer control: volume up/down, mute, play/pause, next, previous. Windows handles these without the app.
  - CDC serial: the data channel below. Detent finds the port by VID/PID and ignores the baud rate.
- **Bluetooth (experimental):** HID-over-GATT carries the same keys. The encrypted custom service
  `edd51a29-b9f2-449c-82e4-b84640dfc3af` carries the same frames, split across writes with response
  (`edd51a2a-b9f2-449c-82e4-b84640dfc3af`) and notifications (`edd51a2b-b9f2-449c-82e4-b84640dfc3af`).
  Detent uses a paired device and switches to USB after a compatible HELLO. Firmware transfers,
  provisioning, weather location and time sync use USB. Both links carry media artwork and UI accent.

## Framing

Each message is `type u8 · len u16 LE · payload[len]`, COBS-encoded and followed by a single `0x00`.
- A receiver drops any frame whose length doesn't match, whose type is unknown, or that has leftover bytes.
- After about 1.1 KB without a `0x00`, the receiver drops everything up to the next `0x00`.

**Field types:**
- Integers are little-endian.
- `str` is a `u8` length followed by that many bytes of UTF-8. The sender cuts it on a character boundary to the
  limit in brackets.
- `opt8` is a `u8` where `0xFF` means missing.

## Messages

| Type | Name | Direction | Payload |
|---|---|---|---|
| 0x01 | HELLO | both | `proto u8, caps u32, version str[15]` |
| 0x10 | NOW_PLAYING | app → knob | `playing u8, pos_ms u32, dur_ms u32, title str[39], artist str[31]` |
| 0x11 | COVER | app → knob | `art_id u32, w u16, h u16, chunk u16, chunks u16, data[≤1024]`: RGB565 LE, row-major |
| 0x12 | LYRICS | app → knob | `line_id u32, prev str[63], cur str[95], next str[63]` |
| 0x13 | LYRICS_NONE | app → knob | (empty) |
| 0x14 | PC_STATS | app → knob | `cpu_pct opt8, cpu_c opt8, gpu_pct opt8, gpu_c opt8, ram_pct opt8, host str[23]` |
| 0x15 | AUDIO_APPS | app → knob | `n u8 (≤ 8)`, then n × `id u32, vol u8 (0–100), muted u8, name str[23]` |
| 0x16 | MIC | app → knob | `state u8`: 0 on, 1 muted, 0xFF no microphone |
| 0x17 | MONITOR | app → knob | `bright opt8` (0–100); missing = no monitor takes brightness over DDC/CI |
| 0x18 | FOCUS | app → knob | `mode u8, label str[23]`: the program in front. Modes: 0 volume, 1 scroll, 2 zoom, 3 sideways, 4 undo/redo (dial extension only), 5 Surface Dial (bit 12) |
| 0x19 | VOLUME | app → knob | `value opt8` (0–100), `mute u8` (0 or 1). Default Windows playback endpoint. |
| 0x1a | MEDIA_SOURCE | app → knob | `name str[23], can_seek u8, accent_rgb u32, track_id u32`. Empty clears the source. |
| 0x1b | MEDIA_BACKGROUND | app → knob | Same chunk format as COVER, for the darkened colour wash. Detent sends 120 × 120 on USB and 60 × 60 over Bluetooth. The knob scales either to fit. |
| 0x1c | LYRICS_TRANSLATED | app → knob | LYRICS fields plus `translation str[95]`. |
| 0x1d | DIAL_MODE | app → knob | `selection u8, app str[23], focus_id u32`: current picker choice and foreground identity. An empty app means no selectable window. |
| 0x1e | UI_ACCENT | app → knob | `rgb u32` (0xRRGGBB). Knob UI colour, independent of the cover accent in MEDIA_SOURCE. |
| 0x20 | PROVISION | app → knob | `ssid str[32], pass str[64], lamp_ip str[15], lamp_token str[32]` (token as 32 hex chars) |
| 0x21 | TIME | app → knob | `unix u32, tz_min i16` (minutes east of UTC) |
| 0x22 | WEATHER_LOCATION | app → knob | `latitude str[12], longitude str[12]` (decimal degrees, signed). |
| 0x30 | LAMP_STATE | knob → app, both with bit 14 | `changed u8, power u8, bright u8 (1–100), ct u16 (K), bg_power u8, bg_rgb u32 (0xRRGGBB)`. `changed` bits: 1 power, 2 brightness, 4 warmth, 8 backlight power, 16 backlight colour |
| 0x31 | LOG | knob → app | `text str[200]` |
| 0x32 | SET_APP_VOLUME | knob → app | `id u32, vol u8, muted u8` |
| 0x33 | SET_MIC | knob → app | `muted u8` |
| 0x34 | SET_MONITOR | knob → app | `bright u8` (0–100) |
| 0x35 | TURN | knob → app | `mode u8, steps i8`: detents turned in an app mode (the mode from the last FOCUS), positive = clockwise |
| 0x36 | SEEK | knob → app | `position_ms u32, track_id u32`. Position is relative to the selected session's start. |
| 0x37 | MEDIA_CONTROL | knob → app | `action u8, track_id u32`. Actions are 0 play/pause, 1 next, 2 previous. |
| 0x38 | SET_DIAL_MODE | knob → app | `selection u8, app str[23], focus_id u32`: choice for the advertised foreground window. |
| 0x39 | SCOPED_TURN | knob → app | `mode u8, steps i8, focus_id u32`: detents for the advertised foreground window. Positive = clockwise. |
| 0x40 | FW_BEGIN | app → knob | `size u32, crc32 u32, version str[15]` |
| 0x41 | FW_DATA | app → knob | `offset u32, data[≤1024]` |
| 0x42 | FW_END | app → knob | (empty) |
| 0x43 | FW_STATUS | knob → app | `state u8, offset u32, text str[63]`. States: 0 ok, 1 error, 2 done |
| 0x44 | FW_BUILD_DIGEST | app → knob (USB) | `request_id u32` |
| 0x44 | FW_BUILD_DIGEST | knob → app (USB) | `request_id u32, elf_sha256[32]`: echoed request ID and raw digest bytes in descriptor order |

## Rules

- **Media extensions:** HELLO capability bit 8 advertises source metadata, artwork backgrounds,
  separate translations and selected-session commands. Older firmware ignores MEDIA_SOURCE and
  receives the existing combined original/translated LYRICS message. Older Detent keeps HID media
  controls and provides no scrub capability. Each artwork stream has its own chunk assembly.

- **Surface Dial:** HELLO capability bit 12 advertises support for value 5 in FOCUS, DIAL_MODE and
  SET_DIAL_MODE. The knob sends Windows Radial Controller HID input in this mode over the active USB
  or BLE link. It sends no TURN or SCOPED_TURN for value 5. Detent maps Surface Dial to volume when
  sending to a knob without bit 12, and a knob receiving an unknown FOCUS mode uses volume. Peers
  without bit 9 still receive FOCUS but no DIAL_MODE.
  Both codec suites check exact COBS frames for FOCUS, DIAL_MODE and SET_DIAL_MODE with Surface Dial
  and the label `Paint` (focus ID `0x00051208` on the two selection messages).
- **Bluetooth artwork:** HELLO capability bit 10 means the knob can receive artwork over Bluetooth.
  Detent skips Bluetooth images on older knobs that advertise only the media extensions bit.

- **Dial mode extension:** HELLO capability bit 9 advertises the picker and scoped turns. FOCUS describes the
  effective behavior, and DIAL_MODE describes the saved choice: 0 auto, 1 volume, 2 scroll, 3 zoom, 4 brush/undo, 5 Surface Dial (bit 12).
  Auto uses the configured per-app rule. Other choices are saved for the full executable path.
  Detent publishes FOCUS before DIAL_MODE, verifies the window identity and app label on selection, and
  drops scoped turns whose identity or mode is stale. Counter-clockwise undo sends Ctrl+Z and clockwise redo
  sends Ctrl+Y. Older knobs get legacy FOCUS/TURN with volume in place of undo/redo.

- **On connect:**
  - Both sides send HELLO.
  - The app sends current VOLUME, TIME (USB), NOW_PLAYING, MEDIA_SOURCE, LYRICS or LYRICS_NONE,
    UI_ACCENT, artwork, PC_STATS, AUDIO_APPS, MIC, MONITOR, FOCUS and DIAL_MODE (each once known and supported).
    USB and Bluetooth queue artwork after the live state snapshot.
  - Detent waits up to 5 s for the knob's HELLO before sending the snapshot or enabling firmware updates.
    A different `proto` ends the session with a logged error; update the older side.
  - After a reconnect, the app sends everything again. When nothing is playing, the snapshot still includes an empty,
    stopped NOW_PLAYING so the knob clears an old song.
- **COVER:**
  - Detent sends NOW_PLAYING and MEDIA_SOURCE before the first image chunk for each track.
    It sends the background first, then the 150 × 150 cover.
  - Image IDs are deduplicated per track and connection. A new track cancels queued artwork on both transports.
    The receiver accepts square edges up to 360 px.
  - Detent checks for live messages and incoming traffic after each art chunk. It logs the time from the
    first chunk through the final write for each completed image.
  - The knob shows a cover only once all `chunks` chunks for one `art_id` have arrived. A new `art_id` throws away
    a half-received cover.
- **UI_ACCENT:** Sent in the snapshot and whenever the Detent selection changes. Old firmware ignores this type.
  The knob can use its built-in theme colour until it receives the setting. Detent defaults to Teal (`#2EC4B6`).
- **NOW_PLAYING:**
  - Sent on changes and every 5 s while playing to correct drift, or every 1 s at a reported rate other than 1×.
    Detent can replace a queued same-track position or duration update with a newer one between control,
    artwork, and lyric changes.
  - The knob extrapolates the position at 1× between messages while `playing`.
  - Detent excludes sessions reporting SMTC Video. Browser media requires the Show browser media setting, off by default.
- **LYRICS:**
  - Sent when the line or its translation changes. Detent uses LYRICS_TRANSLATED with capability bit 8
    when translations are enabled and the active line has a translation. Melodia cache matches take priority
    over LRCLIB. Detent records the initial cache lookup result and translated line count per track.
  - `line_id` 0 means "before the first line". Any other change of `line_id` means a new line, even if the text is
    the same.
- **PC_STATS:** sent every 2 s.
- **LAMP_STATE:**
  - The knob sends it after each command it sends to the lamp (over Wi-Fi, miIO), with `changed` naming what that
    command set and the other fields holding the full state.
  - Detent treats it as a manual change: a brightness or warmth change pauses time of day, and a backlight change
    stops screen sync and colour modes.
  - HELLO capability bit 14 (`0x00004000`) enables backlight control through Detent over USB or BLE when both
    peers advertise it. The knob sets bit 5 (`0x20`) in `changed` to request control. Bits 3 and 4 select the
    requested backlight properties. A request with only bit 5 asks Detent to read the lamp. Ignore fields
    outside the requested properties.
  - Detent sends back the observed lamp state with `changed = 0`. A direct Wi-Fi report keeps the original
    meaning and leaves bit 5 clear. The frame layout and protocol version stay the same.
- **PROVISION:**
  - Sent only when the user presses "Set up knob" in Detent.
  - The knob stores it in NVS and connects to Wi-Fi.
  - Detent never saves the Wi-Fi password.
- **AUDIO_APPS and MIC:**
  - Sent when they change (Detent reads the Windows mixer every 500 ms).
  - One entry per app, for the default output device: Chrome's many sessions are one "Chrome". `id` is a hash of the
    app's name, so it stays the same across restarts.
  - SET_APP_VOLUME sets every session of that app. While the user is turning, the knob keeps showing its own value
    and ignores AUDIO_APPS for that app for about 500 ms, so older readings don't make it jump back.
  - SET_MIC mutes or unmutes the default recording device.
- **MONITOR:**
  - Sent at start, after each applied or attempted brightness write, and when the level changes on the monitor itself (read every minute).
  - SET_MONITOR applies to every monitor that supports DDC/CI. MONITOR reports the first DDC/CI brightness reading,
    including after a refused or rounded write. The knob previews the requested level for about 500 ms after a turn.
- **FOCUS and TURN:**
  - FOCUS is sent whenever the program in front changes. Base rules come from `appModes` in Detent's settings.
    The Turn modes list stores Surface Dial as `"surfaceDial"`. A choice saved from the knob for the same executable
    overrides this rule until the user cycles back to AUTO on the knob.
  - In mode 0 the knob works as the volume knob (HID keys). In modes 1–3 it sends TURN instead, with the mode it
    is in. Detent drops a TURN whose mode isn't the current one (sent just before a switch). Detent turns that
    into mouse-wheel input for the window under the pointer:
    - scroll: the plain wheel, with clockwise scrolling down. Fusion 360 and KiCad zoom with this.
    - zoom: Ctrl + wheel, with clockwise zooming in.
    - sideways: the horizontal wheel, with clockwise moving right.
  - The knob shows `label` while an app mode is active. A long press could hand the turn back to volume
    (knob firmware decides).
- **Firmware update** (Detent: "update firmware"):
  - Detent rechecks the COM mapping for a known factory USB serial before sending firmware. If it
    cannot verify that mapping, it closes the session and asks the user to reconnect before retrying.
  1. The app sends FW_BEGIN. The knob prepares its spare OTA slot (erasing can take a few seconds; the app waits up
     to 90 s in the preparing phase), then answers FW_STATUS ok with offset 0. New firmware may erase
     progressively while writing instead. Detent logs the preparation and transfer phase timings.
  2. The app sends FW_DATA at the offset the knob asked for. The knob writes it and answers FW_STATUS ok with the
     next offset it wants. It may ask for the same offset again to get a chunk resent. The app gives up after 3 s
     without an answer, or after 3 answers in a row that make no progress.
  3. After the last chunk the app sends FW_END. The knob checks the size and the CRC-32 (IEEE, as in zlib and
     `esp_rom_crc32_le`), marks the new slot to boot, answers FW_STATUS done and reboots.
  4. FW_STATUS error (with `text`) at any point stops the update; the knob keeps running its old firmware.
  - After FW_STATUS done or a missing FW_END reply, Detent waits up to 60 s to confirm the running firmware
    on a new USB session with the same factory USB serial. If Windows cannot report that serial before
    the transfer, Detent reports the update as unconfirmed. HELLO capability bit 13 (`0x00002000`) advertises FW_BUILD_DIGEST
    support. If both USB peers advertise it, Detent sends a request and the knob replies with
    `esp_app_get_description()->app_elf_sha256` after any pending OTA boot validation has passed.
    Detent checks the reply's request ID and compares the digest to the selected image's
    `esp_app_desc_t.app_elf_sha256` (32 bytes at file offset 176). A matching nonzero digest confirms which
    build is running, including when two builds share a version string. Reflashing identical bytes cannot
    prove a fresh install. A missing, zero or mismatched digest leaves the build unconfirmed.
  - Firmware without bit 13 uses the HELLO version check. A matching version confirms the update only if it
    differs from the previously reported version and fits HELLO's 15-byte limit. Seeing the previous version
    suggests rollback when a different version was expected.
  - The image is the app `.bin` from the ESP-IDF build. Detent checks its image/app-description headers,
    project name `knob_v0`, ESP32-S31 target chip, nonempty version and 4 MiB slot limit before sending.
  - While an update runs, the app sends nothing else. After it, the knob reconnects and gets a new snapshot.
    Wi-Fi and weather setup controls are unavailable until a fresh session is ready. The selected image is
    tied to the verified session that opened the file picker; reconnecting or swapping knobs invalidates it.
