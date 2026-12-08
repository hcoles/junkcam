//! The wire protocol between the phone and the receiver. This is the only place that knows
//! the JSON key names; everything else works with these types.
//!
//! Phone to host: `"UCAM"`, version byte, u32 JSON length, JSON [`Handshake`], then packets of
//! `u8 type, u64 pts_us, u32 length, payload` (big-endian; the type byte's low 6 bits are the
//! type, bit 6 [`FLAG_CONFIG`] marks codec parameter sets, bit 7 [`FLAG_KEYFRAME`] a sync frame). Type [`TYPE_STATE`] carries a JSON
//! [`StatePacket`]. Host to phone: `CMD\n{json}\n` lines carrying a [`Command`].
//!
//! Keep in sync with `android/app/src/main/java/com/example/junkcam/StreamService.kt`
//! (`sendHeader`, `applyCommand`, `sendPacket`) and `PROTOCOL.md` at the top of the repo.

use crate::settings::{Cap, Num, Range, Settings, GAIN_MAX, GAIN_MIN};
use serde::{Deserialize, Serialize};
use std::io;

pub const MAGIC: &[u8; 4] = b"UCAM";
pub const VERSION: u8 = 2;

/// Packet types in the low bits of the `u8 type` field of every packet header.
pub const TYPE_VIDEO: u8 = 1;
pub const TYPE_AUDIO: u8 = 2;
pub const TYPE_STATE: u8 = 4;
/// A piece of a recording stored on the phone and sent afterwards; see [`FILE_BEGIN`].
pub const TYPE_FILE: u8 = 8;
pub const TYPE_MASK: u8 = 0x3f;
/// Video flags in the high bits of the type byte, copied from MediaCodec's buffer flags.
pub const FLAG_CONFIG: u8 = 0x40;
pub const FLAG_KEYFRAME: u8 = 0x80;

/// First payload byte of a [`TYPE_FILE`] packet. `FILE_BEGIN` is followed by JSON `{"name","size"}`,
/// `FILE_CHUNK` by the next bytes of the file, and `FILE_END` by the big-endian CRC-32 of the whole file.
pub const FILE_BEGIN: u8 = 0;
pub const FILE_CHUNK: u8 = 1;
pub const FILE_END: u8 = 2;

/// Largest header JSON we accept.
pub const MAX_HEADER_JSON: usize = 65536;
/// Largest single packet we accept.
pub const MAX_PACKET: usize = 64 << 20;

/// A resolution/frame-rate combination the phone can encode.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl Config {
    pub fn label(&self) -> String {
        let base = format!("{}x{}@{}fps", self.width, self.height, self.fps);
        match self.friendly_name() {
            Some(n) => format!("{base} ({n})"),
            None => base,
        }
    }

    pub fn friendly_name(&self) -> Option<&'static str> {
        let (long, short) = (self.width.max(self.height), self.width.min(self.height));
        Some(match (long, short) {
            (640, 480) => "VGA",
            (1280, 720) => "HD",
            (1920, 1080) => "Full HD",
            (2560, 1440) => "QHD",
            (3840, 2160) => "4K",
            (4096, 2160) => "DCI 4K",
            (7680, 4320) => "8K",
            _ => return None,
        })
    }
}

/// One camera the phone offers.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Camera {
    pub id: String,
    pub label: String,
}

/// Phone battery and thermal status, reported every couple of seconds.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default)]
pub struct Telemetry {
    /// Percent, or -1 if unknown.
    pub battery: i32,
    pub charging: bool,
    pub temp_c: Option<f32>,
    /// Android thermal status: -1 unknown, 0 none, 1 light, 2 moderate, 3 severe, 4 critical, 5 emergency, 6 shutdown.
    pub thermal: i32,
    /// Phone manufacturer and model, empty if not reported.
    pub model: String,
}

impl Default for Telemetry {
    fn default() -> Self {
        Telemetry { battery: -1, charging: false, temp_c: None, thermal: -1, model: String::new() }
    }
}

/// The exposure the phone settled on, reported when manual exposure is switched on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Exposure {
    pub iso: u32,
    pub shutter_us: u64,
}

/// A type-4 `store` report: what the phone's on-device recording is doing.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct StoreReport {
    /// "recording" or "stopped"; "error" when it could not start or ran out of space.
    pub state: String,
    pub error: Option<String>,
}

/// Everything the phone announces about the stream it is about to send.
///
/// Missing keys fall back to [`Handshake::default`], which is what older phone builds get.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default)]
pub struct Handshake {
    /// "h264" or "hevc".
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Degrees the phone is rotated by; the receiver transposes to match.
    pub rotation: u32,
    pub mirror: bool,
    /// The phone is sending an audio track.
    pub audio: bool,
    pub sample_rate: u32,
    pub channels: u32,

    pub mbps: u32,
    /// Highest bitrate the encoder supports in Mbit/s; 0 from an app that does not report it.
    pub max_mbps: u32,
    pub gain_db: i32,
    /// Absent means "unknown": the receiver then treats the mic as on whenever it wants audio at all.
    pub mic: Option<bool>,

    /// -1 = auto, otherwise manual 0..=100 (0 = far, 100 = closest).
    pub focus: i32,
    pub focus_ok: bool,

    pub camera: String,
    pub cameras: Vec<Camera>,
    /// 0 = landscape, 1 = landscape flipped, 2 = portrait.
    pub orientation: u32,
    /// The phone has an HEVC encoder.
    pub hevc_ok: bool,
    /// Variable bitrate encoding, and whether the phone's encoder supports it.
    pub vbr: bool,
    pub vbr_ok: bool,
    /// Seconds between keyframes.
    pub keyframe_s: u32,
    /// Encoder at maximum effort (quality over speed), and whether the encoder has an effort range.
    pub max_effort: bool,
    pub effort_ok: bool,
    /// Encoder asked to emit frames immediately rather than buffer one, and whether the phone honours the hint (Android 11+).
    pub low_latency: bool,
    pub latency_ok: bool,
    /// Low-light mode, and whether the phone's camera supports it.
    pub lowlight: bool,
    pub lowlight_ok: bool,
    /// Flashlight on, and whether the current camera has a flash unit.
    pub torch: bool,
    pub torch_ok: bool,
    /// Zoom ratio and the range the camera supports (min >= max means no zoom).
    pub zoom: f32,
    pub zoom_min: f32,
    pub zoom_max: f32,
    /// Phone-side auto-framing (follows the largest face), and whether the camera has hardware face detection.
    pub autoframe: bool,
    pub autoframe_ok: bool,

    /// Image controls: exposure compensation (EV), manual ISO + shutter, white-balance preset. Ranges are zero when unsupported.
    pub image_ok: bool,
    pub ev: f32,
    pub ev_min: f32,
    pub ev_max: f32,
    pub ev_step: f32,
    pub manual_ok: bool,
    pub manual_exposure: bool,
    pub iso: u32,
    pub iso_min: u32,
    pub iso_max: u32,
    pub shutter_us: u64,
    pub shutter_min_us: u64,
    pub shutter_max_us: u64,
    /// "auto" or a preset from `wb_modes`.
    pub wb: String,
    pub wb_modes: Vec<String>,

    /// Phone microphone source: "voice", "recognition", "camcorder" or "mic".
    pub audio_mode: String,
    /// Modes the phone can capture; empty when unknown (older app or no mic permission yet), meaning all are offered.
    pub audio_modes_ok: Vec<String>,

    /// Resolution/fps combinations the phone reports as supported.
    pub configs: Vec<Config>,

    /// The phone can record to its own storage and send the file afterwards (`store` command).
    pub store_ok: bool,
}

impl Default for Handshake {
    fn default() -> Self {
        Handshake {
            codec: "h264".into(),
            width: 1280,
            height: 720,
            fps: 30,
            rotation: 0,
            mirror: false,
            audio: false,
            sample_rate: 48000,
            channels: 1,
            mbps: 20,
            max_mbps: 0,
            gain_db: 0,
            mic: None,
            focus: -1,
            focus_ok: false,
            camera: String::new(),
            cameras: vec![],
            orientation: 0,
            hevc_ok: false,
            vbr: false,
            vbr_ok: false,
            keyframe_s: 1,
            max_effort: false,
            effort_ok: false,
            low_latency: true,
            latency_ok: false,
            lowlight: false,
            lowlight_ok: false,
            torch: false,
            torch_ok: false,
            zoom: 1.0,
            zoom_min: 1.0,
            zoom_max: 1.0,
            autoframe: false,
            autoframe_ok: false,
            image_ok: false,
            ev: 0.0,
            ev_min: 0.0,
            ev_max: 0.0,
            ev_step: 0.0,
            manual_ok: false,
            manual_exposure: false,
            iso: 0,
            iso_min: 0,
            iso_max: 0,
            shutter_us: 0,
            shutter_min_us: 0,
            shutter_max_us: 0,
            wb: "auto".into(),
            wb_modes: vec![],
            audio_mode: "voice".into(),
            audio_modes_ok: vec![],
            configs: vec![],
            store_ok: false,
        }
    }
}

impl Handshake {
    pub fn hevc(&self) -> bool {
        self.codec == "hevc"
    }

    /// Advertised modes, dropping anything the phone reported with a zero component.
    /// Named resolutions come first, highest quality/cost first (largest size, then highest fps); the rest follow the same way.
    pub fn configs(&self) -> Vec<Config> {
        let mut v: Vec<Config> =
            self.configs.iter().filter(|c| c.width > 0 && c.height > 0 && c.fps > 0).cloned().collect();
        v.sort_by_key(|c| {
            (c.friendly_name().is_none(), std::cmp::Reverse(c.width as u64 * c.height as u64), std::cmp::Reverse(c.fps))
        });
        v
    }

    /// The phone side of the UI model. `want_audio` is the receiver's decision about whether it
    /// can carry audio at all, which the phone cannot know.
    pub fn settings(&self, want_audio: bool) -> Settings {
        Settings {
            width: self.width,
            height: self.height,
            fps: self.fps,
            mbps: self.mbps,
            max_mbps: self.max_mbps,
            gain: Num { value: self.gain_db, range: Range { min: GAIN_MIN, max: GAIN_MAX, step: 0 } },
            focus: Cap { value: self.focus, supported: self.focus_ok },
            mic: self.mic.unwrap_or(want_audio) && want_audio,
            audio: want_audio,
            codec: self.codec.clone(),
            camera: self.camera.clone(),
            cameras: self
                .cameras
                .iter()
                .map(|c| {
                    let label = if c.label.is_empty() { c.id.as_str() } else { c.label.as_str() };
                    (c.id.clone(), label.to_string())
                })
                .collect(),
            orientation: self.orientation,
            hevc_ok: self.hevc_ok,
            vbr: Cap { value: self.vbr, supported: self.vbr_ok },
            keyframe_s: self.keyframe_s,
            effort: Cap { value: self.max_effort, supported: self.effort_ok },
            low_latency: Cap { value: self.low_latency, supported: self.latency_ok },
            lowlight: Cap { value: self.lowlight, supported: self.lowlight_ok },
            torch: Cap { value: self.torch, supported: self.torch_ok },
            zoom: Num { value: self.zoom, range: Range { min: self.zoom_min, max: self.zoom_max, step: 0.0 } },
            autoframe: Cap { value: self.autoframe, supported: self.autoframe_ok },
            image_ok: self.image_ok,
            ev: Num { value: self.ev, range: Range { min: self.ev_min, max: self.ev_max, step: self.ev_step } },
            manual: Cap { value: self.manual_exposure, supported: self.manual_ok },
            iso: Num { value: self.iso, range: Range { min: self.iso_min, max: self.iso_max, step: 0 } },
            shutter_us: Num { value: self.shutter_us, range: Range { min: self.shutter_min_us, max: self.shutter_max_us, step: 0 } },
            wb: self.wb.clone(),
            wb_modes: self.wb_modes.clone(),
            audio_mode: self.audio_mode.clone(),
            audio_modes_ok: self.audio_modes_ok.clone(),
        }
    }
}

/// A type-4 packet: unsolicited state the phone reports back.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct StatePacket {
    /// The lens position the phone held after a `-2` (hold where autofocus left it) command.
    pub focus: Option<i32>,
    pub telemetry: Option<Telemetry>,
    /// The values manual exposure started from.
    pub exposure: Option<Exposure>,
    /// What low-light mode did, when it is applied.
    pub lowlight_info: Option<String>,
    /// Sent once after the first frames: whether video and audio pts share one clock.
    pub clock_sync: Option<bool>,
    /// The phone's on-device recording started, stopped or failed.
    pub store: Option<StoreReport>,
    /// Everything the phone is now set to, sent after each command that did not restart its stream.
    pub settings: Option<Box<Handshake>>,
}

/// A setting change for the phone. Only the fields that are set are sent; every key here must be
/// one the phone's `applyCommand` understands.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Command {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gain_db: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<bool>,
    /// -1 auto, -2 hold where autofocus left it, otherwise 0..=100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orientation: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hevc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vbr: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyframe_s: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_effort: Option<bool>,
    /// With `store: true`: the host screen is blank, so the phone may stop streaming while it records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_latency: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lowlight: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autoframe: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ev: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_exposure: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutter_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wb: Option<String>,
    /// Start (true) or stop (false) recording to the phone's own storage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    /// A stored recording (by the name in its `FILE_BEGIN`) arrived intact: the phone may delete it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_ack: Option<String>,
    /// It arrived damaged: send it again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_reject: Option<String>,
}

impl Command {
    /// The bytes to write to the phone: one `CMD` marker line, then the JSON on its own line.
    /// The phone ignores any line that does not start with `{`.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(b"CMD\n");
        out.extend_from_slice(serde_json::to_string(self)?.as_bytes());
        out.push(b'\n');
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header as the current phone app sends it, trimmed to the interesting parts.
    const HEADER: &str = r#"{
        "codec":"hevc","width":3840,"height":2160,"fps":30,"rotation":90,"mirror":false,
        "audio":true,"sample_rate":48000,"channels":1,"mbps":60,"gain_db":3,"mic":true,
        "focus":-1,"focus_ok":true,"camera":"0","cameras":[{"id":"0","label":"Back"},
        {"id":"1","label":"Front"}],"orientation":2,"hevc_ok":true,
        "vbr":true,"vbr_ok":true,"lowlight":false,"lowlight_ok":true,"zoom":1.0,
        "zoom_min":0.6,"zoom_max":10.0,"autoframe":true,"autoframe_ok":true,"image_ok":true,
        "ev":0.0,"ev_min":-20.0,"ev_max":20.0,"ev_step":0.0333,"manual_ok":true,
        "manual_exposure":false,"iso":100,"iso_min":50,"iso_max":6400,"shutter_us":33000,
        "shutter_min_us":30,"shutter_max_us":1000000,"wb":"auto","wb_modes":["daylight","shade"],
        "audio_mode":"voice","audio_modes_ok":["voice","mic"],
        "configs":[{"width":3840,"height":2160,"fps":30},{"width":0,"height":0,"fps":0}]}"#;

    #[test]
    fn header_parses() {
        let h: Handshake = serde_json::from_str(HEADER).unwrap();
        assert!(h.hevc());
        assert_eq!((h.width, h.height, h.fps), (3840, 2160, 30));
        assert_eq!(h.cameras.len(), 2);
        assert_eq!(h.cameras[1].label, "Front");
        assert_eq!(h.zoom_min, 0.6);
        assert_eq!(h.wb_modes, ["daylight", "shade"]);
        // Zeroed modes are dropped rather than offered in the UI.
        assert_eq!(h.configs().len(), 1);
        assert_eq!(h.configs()[0].label(), "3840x2160@30fps (4K)");
    }

    #[test]
    fn header_defaults_for_older_apps() {
        let h: Handshake = serde_json::from_str("{}").unwrap();
        assert_eq!(h, Handshake::default());
        assert_eq!(h.codec, "h264");
        assert_eq!((h.width, h.height, h.fps), (1280, 720, 30));
        assert_eq!(h.sample_rate, 48000);
        assert_eq!(h.focus, -1, "auto focus");
        assert_eq!(h.zoom, 1.0);
        assert_eq!(h.wb, "auto");
    }

    #[test]
    fn settings_follows_the_receiver_for_audio() {
        let h: Handshake = serde_json::from_str(r#"{"mic":true}"#).unwrap();
        // The phone offers audio, but the receiver has no virtual microphone.
        let s = h.settings(false);
        assert!(!s.audio);
        assert!(!s.mic);
        // mic absent: assume it follows the audio track.
        let h: Handshake = serde_json::from_str("{}").unwrap();
        assert!(h.settings(true).mic);
        assert!(h.settings(true).audio);
    }

    /// The flat wire keys become value+range and value+capability pairs; the wire format itself
    /// does not change.
    #[test]
    fn settings_keeps_values_next_to_their_ranges() {
        let s = serde_json::from_str::<Handshake>(HEADER).unwrap().settings(true);
        assert_eq!(s.zoom, Num { value: 1.0, range: Range { min: 0.6, max: 10.0, step: 0.0 } });
        // Gain is the one numeric control whose range the receiver owns.
        assert_eq!(s.gain, Num { value: 3, range: Range { min: GAIN_MIN, max: GAIN_MAX, step: 0 } });
        assert_eq!(s.ev.range, Range { min: -20.0, max: 20.0, step: 0.0333 });
        assert_eq!(s.iso, Num { value: 100, range: Range { min: 50, max: 6400, step: 0 } });
        assert_eq!(s.shutter_us, Num { value: 33000, range: Range { min: 30, max: 1_000_000, step: 0 } });
        assert_eq!(s.focus, Cap { value: -1, supported: true });
        assert_eq!(s.manual, Cap { value: false, supported: true });
        assert_eq!(s.lowlight, Cap { value: false, supported: true });
        assert_eq!(s.autoframe, Cap { value: true, supported: true });
        assert_eq!(s.vbr, Cap { value: true, supported: true });

        // A phone that reports nothing leaves every control unsupported, not half available.
        let s = serde_json::from_str::<Handshake>("{}").unwrap().settings(false);
        assert!(!s.zoom.range.supported());
        assert!(!s.ev.range.supported());
        assert!(!s.iso.range.supported());
        assert!(!s.shutter_us.range.supported());
        assert!(!s.focus.supported);
        assert!(!s.manual.supported);
    }

    #[test]
    fn command_omits_unset_fields() {
        let c = Command { mbps: Some(12), ..Default::default() };
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"mbps":12}"#);
        assert_eq!(serde_json::to_string(&Command::default()).unwrap(), "{}");
        let c = Command { width: Some(1280), height: Some(720), fps: Some(30), ..Default::default() };
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"width":1280,"height":720,"fps":30}"#);
    }

    #[test]
    fn command_framing() {
        let b = Command { lowlight: Some(true), ..Default::default() }.encode().unwrap();
        assert_eq!(b, b"CMD\n{\"lowlight\":true}\n");
    }

    /// Guards against renaming a Command field away from a key the phone understands.
    #[test]
    fn command_keys_match_the_protocol() {
        let all = Command {
            width: Some(0), height: Some(0), fps: Some(0), mbps: Some(0), gain_db: Some(0),
            mic: Some(false), focus: Some(0), camera: Some(String::new()), orientation: Some(0),
            hevc: Some(false), vbr: Some(false), keyframe_s: Some(0), max_effort: Some(false),
            low_latency: Some(false),
            audio_mode: Some(String::new()), lowlight: Some(false), torch: Some(false), zoom: Some(0.0),
            autoframe: Some(false), ev: Some(0.0), manual_exposure: Some(false), iso: Some(0),
            shutter_us: Some(0), wb: Some(String::new()), store: Some(true), file_ack: Some(String::new()),
            file_reject: Some(String::new()), quiet: Some(true),
        };
        let v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&all).unwrap()).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "audio_mode", "autoframe", "camera", "ev", "file_ack", "file_reject", "focus", "fps", "gain_db", "height",
                "hevc", "iso", "keyframe_s", "low_latency", "lowlight", "manual_exposure", "max_effort", "mbps",
                "mic", "orientation", "quiet", "shutter_us", "store", "torch", "vbr", "wb", "width", "zoom"
            ]
        );
    }

    #[test]
    fn nested_objects_tolerate_missing_keys() {
        let h: Handshake = serde_json::from_str(
            r#"{"cameras":[{"id":"0"}],"configs":[{"width":1280,"height":720}]}"#,
        )
        .unwrap();
        // An older app that leaves keys out must not break the connection.
        assert_eq!(h.settings(true).cameras, [("0".into(), "0".into())]);
        assert_eq!(h.configs(), []);
        let p: StatePacket = serde_json::from_str(r#"{"exposure":{"iso":200}}"#).unwrap();
        assert_eq!(p.exposure, Some(Exposure { iso: 200, shutter_us: 0 }));
    }

    #[test]
    fn a_settings_snapshot_arrives_as_a_state_packet() {
        let p: StatePacket = serde_json::from_str(r#"{"settings":{"zoom":1.4,"autoframe":true}}"#).unwrap();
        let hs = p.settings.unwrap();
        assert_eq!((hs.zoom, hs.autoframe), (1.4, true));
    }

    #[test]
    fn resolutions_are_named_by_size_when_the_phone_does_not_name_them() {
        let name = |w: u32, h: u32| Config { width: w, height: h, ..Default::default() }.friendly_name();
        assert_eq!(name(1920, 1080), Some("Full HD"));
        assert_eq!(name(1080, 1920), Some("Full HD"), "a portrait phone reports the same mode");
        assert_eq!(name(3840, 2160), Some("4K"));
        assert_eq!(name(4096, 2160), Some("DCI 4K"), "not 4K: the cinema width");
        assert_eq!(name(1280, 720), Some("HD"));
        assert_eq!(name(1600, 900), None, "an unusual mode is shown as its pixel size");
    }

    #[test]
    fn state_packets() {
        let p: StatePacket = serde_json::from_str(r#"{"focus":42}"#).unwrap();
        assert_eq!(p.focus, Some(42));
        assert_eq!(p.clock_sync, None);
        let p: StatePacket = serde_json::from_str(r#"{"clock_sync":true}"#).unwrap();
        assert_eq!(p.clock_sync, Some(true));
        assert_eq!(p.telemetry, None);

        let p: StatePacket = serde_json::from_str(
            r#"{"telemetry":{"model":"Pixel 7","battery":81,"charging":false,"temp_c":null,"thermal":2}}"#,
        )
        .unwrap();
        let t = p.telemetry.unwrap();
        assert_eq!(t.model, "Pixel 7");
        assert_eq!(t.temp_c, None, "the phone sends null when it has no temperature");
        assert_eq!(t.thermal, 2);

        let p: StatePacket = serde_json::from_str(r#"{"exposure":{"iso":640,"shutter_us":8333}}"#).unwrap();
        assert_eq!(p.exposure, Some(Exposure { iso: 640, shutter_us: 8333 }));

        let p: StatePacket = serde_json::from_str(r#"{"store":{"state":"error","error":"no space"}}"#).unwrap();
        assert_eq!(p.store, Some(StoreReport { state: "error".into(), error: Some("no space".into()) }));

        let p: StatePacket = serde_json::from_str(r#"{"lowlight_info":"4x30ms"}"#).unwrap();
        assert_eq!(p.lowlight_info.as_deref(), Some("4x30ms"));

        // Telemetry with keys missing keeps "unknown" rather than 0.
        let p: StatePacket = serde_json::from_str(r#"{"telemetry":{}}"#).unwrap();
        let t = p.telemetry.unwrap();
        assert_eq!((t.battery, t.thermal), (-1, -1));
    }
}
