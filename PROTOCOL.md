# Junk Cam wire protocol

One TCP connection from the phone to the receiver, carried over `adb reverse` (USB) or direct over Wi-Fi. Every integer is
big-endian. Three things describe the same wire and have to agree: this file,
`linux/src/wire.rs` (the receiver's typed definition, the only place that knows the JSON key
names) and `StreamService.kt` (`sendHeader`, `applyCommand`, `sendPacket`).

## Connection

The receiver listens on `127.0.0.1:5556` and accepts any number of phones at once, each as its own independent connection. The phone dials
`localhost:5556` through the `adb reverse` tunnel, so the port is only ever the default: `-p`
moves the receiver's port but not the phone's.

For Wi-Fi the receiver is started with `--bind 0.0.0.0` (the adb tunnel can still be used alongside it) and the phone dials the `host[:port]`
the user typed into the app (default port 5556); the protocol is otherwise identical. The link has
no authentication or encryption.

The phone connects, sends the handshake, and waits for the receiver to acknowledge it with the
single byte `K`; anything else ends the connection. The stream then flows phone → receiver, and
commands flow back on the same socket.

## Handshake (phone → receiver)

| bytes | |
|---|---|
| 4 | `UCAM` |
| 1 | protocol version, `2` |
| 4 | u32 length of the JSON below (at most 64 KiB) |
| n | JSON object |

A magic or version mismatch is a `bad handshake` and the connection is dropped. Every key is
optional: a missing key takes the receiver's default, which is what an older app gets. A key the
receiver does not know is ignored.

**The stream about to be sent**

| key | meaning |
|---|---|
| `codec` | `"h264"` or `"hevc"` |
| `width`, `height`, `fps` | the current mode |
| `rotation` | degrees the phone is rotated by; the receiver transposes to match |
| `mirror` | front camera is mirrored |
| `audio` | an audio track is being sent |
| `sample_rate`, `channels` | PCM format (48 kHz, mono today) |
| `configs` | `[{width, height, fps}]` the phone can encode; entries with a zero component are dropped |

**Values the receiver shows and may change** — each is paired with the range or capability the
phone has for it, so an unsupported control is shown unsupported and sends nothing:

| key | meaning |
|---|---|
| `mbps` | target video bitrate |
| `max_mbps` | highest bitrate the phone's encoder accepts for the current codec (absent from older apps: the receiver assumes 80) |
| `vbr`, `vbr_ok` | variable bitrate, and whether the encoder supports it |
| `hevc_ok` | an HEVC encoder is available |
| `keyframe_s` | seconds between keyframes |
| `max_effort`, `effort_ok` | encoder at maximum effort (quality over speed), and whether the encoder has an effort range |
| `low_latency`, `latency_ok` | encoder asked to emit frames without buffering, and whether the phone honours it (Android 11+) |
| `camera`, `cameras` | current lens id, and `[{id, label}]` on offer |
| `orientation` | 0 landscape, 1 landscape flipped, 2 portrait |
| `mic` | microphone on; absent means "unknown", and the receiver then treats it as on whenever it wants audio at all |
| `gain_db` | Android-side mic gain |
| `audio_mode` | `"voice"`, `"recognition"`, `"camcorder"` or `"mic"` |
| `audio_modes_ok` | modes the phone can capture; empty means unknown (older app, or no mic permission yet), so all are offered |
| `focus`, `focus_ok` | lens position: `-1` auto, else manual `0..=100` |
| `zoom`, `zoom_min`, `zoom_max` | ratio and range; `zoom_min >= zoom_max` means no zoom |
| `autoframe`, `autoframe_ok` | face-following, and whether the camera has hardware face detection |
| `lowlight`, `lowlight_ok` | low-light mode, and whether the camera supports it at this fps |
| `torch`, `torch_ok` | flashlight on, and whether the current camera has a flash unit |
| `image_ok` | the image controls below are available at all |
| `ev`, `ev_min`, `ev_max`, `ev_step` | exposure compensation (ranges zero when unsupported) |
| `manual_ok`, `manual_exposure` | manual exposure, and whether it is on |
| `iso`, `iso_min`, `iso_max` | manual ISO |
| `shutter_us`, `shutter_min_us`, `shutter_max_us` | manual shutter, microseconds |
| `store_ok` | the phone can record to its own storage and send the file afterwards (see Store mode) |
| `wb`, `wb_modes` | `"auto"` or a preset from `wb_modes` (the phone's Camera2 AWB modes) |

## Packets

| bytes | |
|---|---|
| 1 | type (below) |
| 8 | u64 `pts_us` |
| 4 | u32 payload length (at most 64 MiB) |
| n | payload |

The type byte's low 6 bits are the type; the top two bits are flags copied from MediaCodec:

| | |
|---|---|
| `1` | video, Annex-B |
| `2` | audio, PCM s16le |
| `4` | state (JSON, below) |
| `8` | file transfer (Store mode, below) |
| `0x40` | codec parameter sets (with type 1) |
| `0x80` | sync frame (with type 1) |

`pts_us` is the phone's own clock: for video, MediaCodec's `presentationTimeUs`; for audio, the
capture time of the buffer's first sample (`AudioRecord.getTimestamp`). State packets use
`System.nanoTime() / 1000`, which nothing reads.

## State packets (type 4)

Unsolicited state the phone reports back. A JSON object with one or more of:

| key | when |
|---|---|
| `telemetry` | every 2 s: `{model, battery, charging, temp_c, thermal}` — `battery` is percent or -1, `temp_c` null when unknown, `thermal` is Android's thermal status (-1 unknown, 0 none … 6 shutdown) |
| `clock_sync` | once, after the first 30 video frames (below) |
| `exposure` | when manual exposure is switched on: `{iso, shutter_us}`, the values it started from |
| `focus` | after a `-2` command: the lens position autofocus was left at |
| `lowlight_info` | what low-light mode did, when applied |
| `store` | `{state, error?}` for the phone's own recording: `"recording"` once the file has begun, `"stopped"`, or `"error"` with the reason (no storage left, write failure) |
| `settings` | after a command that does not restart the stream: the phone's current values, in the same shape as the handshake JSON, so the receiver shows what was applied rather than what it asked for |
| `quiet` | `true`, every 2 s while the phone is suppressing video and audio (see the `quiet` command) |

## Commands (receiver → phone)

`CMD` on its own line, then one JSON object on the next line. The phone ignores any line that does
not start with `{`. Only the keys present are applied, and a command is never answered directly —
the phone reports the results asynchronously, as State packets: a `settings` packet when nothing
restarts, or a fresh handshake when the stream restarts.

| key | value | restarts the stream |
|---|---|---|
| `width`, `height`, `fps` | a mode from `configs` | yes |
| `camera` | a lens id | yes, if it changes |
| `orientation` | 0, 1 or 2 | yes, if it changes |
| `hevc` | bool | yes, if it changes and is supported |
| `vbr` | bool | yes, if supported and it changes |
| `keyframe_s` | 1..10 seconds between keyframes | yes, if it changes |
| `max_effort` | bool, ignored when the encoder has no effort range | yes, if it changes |
| `low_latency` | bool | yes, if it changes |
| `audio_mode` | `voice` / `recognition` / `camcorder` / `mic` | yes, if audio is live |
| `mic` | bool | only when it turns audio on for the first time |
| `mbps` | 1..`max_mbps` (at most 200) | no |
| `gain_db` | -24..40 | no |
| `focus` | `-1` auto, `-2` hold where autofocus left it (reported back), else `0..=100` | no |
| `zoom` | ratio, clamped to the camera's range | no |
| `autoframe` | bool, ignored without face detection | no |
| `lowlight` | bool, ignored when unsupported | no |
| `torch` | bool, ignored without a flash unit | no |
| `ev` | float EV | no |
| `manual_exposure` | bool; on, the phone reports `{"exposure": {iso, shutter_us}}` | no |
| `iso`, `shutter_us` | applied only while `manual_exposure` is on | no |
| `wb` | `"auto"` or one of `wb_modes` | no |
| `quiet` | with `store: true`: the receiver's screen is blank, so the phone sends no video or audio packets (only config packets and a `{"quiet":true}` type-4 heartbeat every 2 s, since the receiver drops a link silent for 15 s) until `store: false`, after which it forces a keyframe | no |
| `store` | bool; true starts recording to the phone's storage at the next keyframe, false ends it and queues the file for sending | no |
| `file_ack` | a file name from a file transfer that arrived intact; the phone deletes it | no |
| `file_reject` | a file name that arrived damaged; the phone sends it again (at most 3 times per connection) | no |

## Store mode

Recording on the phone instead of from the live stream, so the link cannot damage the recording. The stream (and preview) carry on as normal.
`{"store":true}` makes the phone write the packets it would stream, with the same framing, to a file on its own storage, starting
at the next keyframe; `{"store":false}` closes it. Closed files are sent as type `8` packets while streaming continues, one file at a time, in chunks of at most 128 KiB.
The first payload byte says what the packet is:

| byte | rest of the payload |
|---|---|
| `0` begin | JSON `{"name", "size"}` |
| `1` chunk | the next bytes of the file |
| `2` end | u32 CRC-32 (IEEE) of the whole file |

The receiver writes the file to disk, checks size and CRC, and answers `file_ack` (the phone then deletes the file) or `file_reject`.
Files not acknowledged, including ones from an earlier connection or a recording cut short by a disconnect, are offered again on the next connection.

The file is `UREC`, a version byte (`1`), a u32 JSON length and a JSON header `{codec, width, height, fps, audio, sample_rate, channels, clock_sync}`,
followed by packets exactly as on the wire (`u8 type, u64 pts_us, u32 length, payload`), beginning with the codec parameter sets and a keyframe.
The receiver replays it through the same recorder as a live recording, taking the frame rate and (when `clock_sync` is true) the audio/video offset from `pts_us`.

## Clocks and sync

Video and audio `pts_us` do not necessarily share a clock: some phones encode against a private
epoch. Over the first 30 video frames the phone compares each frame's `pts_us` against two of its
own clocks (`System.nanoTime` and `elapsedRealtimeNanos`); a clock is "steady" when the pts lags it
by 0..1 s with at most 50 ms of spread. If either is steady the phone sends `{"clock_sync": true}`,
meaning the receiver may use `pts_us` for sync: the recorded length is then measured by the phone's
timestamps rather than arrival times, and the gap between the first audio and first video pts
becomes the audio/video offset. Without it both come from arrival times instead. The receiver waits
for the answer before starting a recording, so a recording never mixes the two. `--av-offset MS`,
or `[` / `]` while recording, adds the user's own correction on top.

## Changing the protocol

Bump `wire::VERSION` (and the byte the phone writes) only for an incompatible change; a mismatch
is rejected as `bad handshake` and the connection is dropped. Additive changes — a new optional
key, a new flag bit — keep the version, because both sides ignore what they do not know.
