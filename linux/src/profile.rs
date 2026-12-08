//! Profiles: named sets of settings. The phone knows nothing about them; choosing one sends the
//! values as ordinary settings, and the current profile is whichever set the phone's settings match.

use crate::settings::Settings;
use crate::wire::{Command, Config};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Profile {
    Webcam,
    Studio,
    Studio120,
    StudioZoomed,
    LowFi,
    WebcamFaceTrack,
}

/// What a profile wants, before the phone's capabilities trim it.
struct Plan {
    /// Size as the phone lists it; `None` when the phone offers no modes.
    size: Option<(u32, u32)>,
    fps: u32,
    mbps: u32,
    hevc: bool,
    vbr: bool,
    effort: bool,
    keyframe_s: u32,
    low_latency: bool,
    audio: &'static str,
    /// Zoom ratio to set; `None` leaves zoom alone.
    zoom: Option<f32>,
    /// Auto-framing to set; `None` leaves it alone.
    autoframe: Option<bool>,
}

impl Plan {
    /// The bitrate wanted, held to what the phone's encoder takes (unlimited when it did not say).
    fn mbps_for(&self, st: &Settings) -> u32 {
        if st.max_mbps > 0 {
            self.mbps.min(st.max_mbps)
        } else {
            self.mbps
        }
    }
}

/// A profile resolved against one phone: the values to send and then to find on the phone.
struct Target {
    size: Option<(u32, u32)>,
    fps: u32,
    mbps: u32,
    hevc: bool,
    vbr: bool,
    effort: bool,
    keyframe_s: u32,
    low_latency: bool,
    /// `None` when the phone cannot capture the profile's source.
    audio: Option<&'static str>,
    /// Sent with the profile; checked afterwards only when `*_pinned`.
    zoom: Option<f32>,
    zoom_pinned: bool,
    autoframe: Option<bool>,
    autoframe_pinned: bool,
}

fn landscape(w: u32, h: u32) -> (u32, u32) {
    (w.max(h), w.min(h))
}

fn area(c: &Config) -> u64 {
    c.width as u64 * c.height as u64
}

impl Profile {
    pub(crate) const ALL: [Profile; 6] = [
        Profile::Webcam,
        Profile::WebcamFaceTrack,
        Profile::Studio,
        Profile::Studio120,
        Profile::StudioZoomed,
        Profile::LowFi,
    ];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Profile::Webcam => "webcam",
            Profile::Studio => "studio",
            Profile::Studio120 => "studio_120",
            Profile::LowFi => "lowfi",
            Profile::StudioZoomed => "studio_zoomed",
            Profile::WebcamFaceTrack => "webcam_face_track",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Profile::Webcam => "Webcam (low latency)",
            Profile::Studio => "Studio (quality)",
            Profile::Studio120 => "Studio 120 Mbps",
            Profile::LowFi => "Low fi",
            Profile::StudioZoomed => "Studio Zoomed",
            Profile::WebcamFaceTrack => "Webcam face track",
        }
    }

    pub(crate) fn from_key(key: &str) -> Option<Profile> {
        Profile::ALL.into_iter().find(|p| p.key() == key)
    }

    fn plan(self, configs: &[Config]) -> Plan {
        // Odd sizes such as 1920x1088 (encoder alignment) are only a fallback when no standard size is offered.
        let largest = configs
            .iter()
            .filter(|c| c.friendly_name().is_some())
            .max_by_key(|c| area(c))
            .or_else(|| configs.iter().max_by_key(|c| area(c)));
        let full_hd = configs
            .iter()
            .find(|c| landscape(c.width, c.height) == (1920, 1080));
        match self {
            Profile::Webcam | Profile::WebcamFaceTrack => Plan {
                size: full_hd.or(largest).map(|c| (c.width, c.height)),
                fps: 30,
                mbps: 20,
                hevc: false,
                vbr: false,
                effort: false,
                keyframe_s: 1,
                low_latency: true,
                audio: "voice",
                zoom: None,
                autoframe: (self == Profile::WebcamFaceTrack).then_some(true),
            },
            Profile::Studio | Profile::Studio120 | Profile::StudioZoomed => Plan {
                size: largest.map(|c| (c.width, c.height)),
                fps: 30,
                mbps: if self == Profile::Studio120 { 120 } else { 60 },
                hevc: true,
                vbr: true,
                effort: true,
                keyframe_s: 2,
                low_latency: false,
                audio: "camcorder",
                zoom: (self == Profile::StudioZoomed).then_some(1.4),
                autoframe: None,
            },
            Profile::LowFi => {
                // The smallest size of at least 640x480 (else the smallest there is), at 24 fps when offered.
                let big_enough =
                    |c: &&Config| c.width.max(c.height) >= 640 && c.width.min(c.height) >= 480;
                let smallest = configs
                    .iter()
                    .filter(big_enough)
                    .min_by_key(|c| area(c))
                    .or_else(|| configs.iter().min_by_key(|c| area(c)));
                let rates = |c: &Config| {
                    configs
                        .iter()
                        .filter(|o| (o.width, o.height) == (c.width, c.height))
                        .map(|o| o.fps)
                        .collect::<Vec<_>>()
                };
                let fps = smallest.map_or(24, |c| {
                    let r = rates(c);
                    if r.contains(&24) {
                        24
                    } else {
                        r.into_iter().min().unwrap_or(24)
                    }
                });
                Plan {
                    size: smallest.map(|c| (c.width, c.height)),
                    fps,
                    mbps: 2,
                    hevc: false,
                    vbr: false,
                    effort: false,
                    keyframe_s: 2,
                    low_latency: false,
                    audio: "voice",
                    zoom: None,
                    autoframe: None,
                }
            }
        }
    }

    /// What this profile asks of this phone, with everything the phone cannot do already trimmed.
    /// `command` sends it and `shortfalls` checks the phone against it, so they cannot disagree.
    fn target(self, st: &Settings, configs: &[Config]) -> Target {
        let p = self.plan(configs);
        let audio_ok =
            st.audio_modes_ok.is_empty() || st.audio_modes_ok.iter().any(|m| m == p.audio);
        Target {
            size: p.size,
            fps: p.fps,
            mbps: p.mbps_for(st),
            hevc: p.hevc && st.hevc_ok,
            vbr: p.vbr && st.vbr.supported,
            effort: p.effort && st.effort.supported,
            keyframe_s: p.keyframe_s,
            low_latency: p.low_latency,
            audio: audio_ok.then_some(p.audio),
            // Profiles that do not pin zoom or auto-framing still switch them off, else a leftover
            // from a zoomed or face-tracking profile would make `detect` report that one instead.
            // Only the pinned ones are held against the phone afterwards: other zoom is the user's.
            zoom: p.zoom.or(Some(1.0)).filter(|_| st.zoom.range.supported()),
            zoom_pinned: p.zoom.is_some() && st.zoom.range.supported(),
            autoframe: p
                .autoframe
                .or(Some(false))
                .filter(|_| st.autoframe.supported),
            autoframe_pinned: p.autoframe.is_some() && st.autoframe.supported,
        }
    }

    /// The settings that apply this profile.
    pub(crate) fn command(self, st: &Settings, configs: &[Config]) -> Command {
        let t = self.target(st, configs);
        Command {
            width: t.size.map(|s| s.0),
            height: t.size.map(|s| s.1),
            fps: t.size.map(|_| t.fps),
            mbps: Some(t.mbps),
            hevc: Some(t.hevc),
            vbr: Some(t.vbr),
            keyframe_s: Some(t.keyframe_s),
            max_effort: Some(t.effort),
            low_latency: Some(t.low_latency),
            audio_mode: t.audio.map(str::to_string),
            zoom: t.zoom,
            autoframe: t.autoframe,
            ..Default::default()
        }
    }

    /// How the phone's settings differ from this profile, as "wanted X, got Y" phrases; empty when they match.
    pub(crate) fn shortfalls(self, st: &Settings, configs: &[Config]) -> Vec<String> {
        let t = self.target(st, configs);
        let mut out = vec![];
        let mut check = |name: &str, ok: bool, want: String, got: String| {
            if !ok {
                out.push(format!("{name} {got} instead of {want}"));
            }
        };
        let codec = |hevc: bool| if hevc { "HEVC" } else { "H.264" }.to_string();
        check(
            "codec",
            (st.codec == "hevc") == t.hevc,
            codec(t.hevc),
            codec(st.codec == "hevc"),
        );
        let on = |b: bool| if b { "on" } else { "off" }.to_string();
        check("VBR", st.vbr.value == t.vbr, on(t.vbr), on(st.vbr.value));
        check(
            "max effort",
            st.effort.value == t.effort,
            on(t.effort),
            on(st.effort.value),
        );
        check(
            "bitrate",
            st.mbps == t.mbps,
            format!("{} Mbps", t.mbps),
            format!("{} Mbps", st.mbps),
        );
        check(
            "frame rate",
            st.fps == t.fps,
            format!("{} fps", t.fps),
            format!("{} fps", st.fps),
        );
        check(
            "keyframes",
            st.keyframe_s == t.keyframe_s,
            format!("{} s", t.keyframe_s),
            format!("{} s", st.keyframe_s),
        );
        let latency = |low: bool| if low { "lowest" } else { "buffered" }.to_string();
        check(
            "latency",
            st.low_latency.value == t.low_latency,
            latency(t.low_latency),
            latency(st.low_latency.value),
        );
        if let Some((w, h)) = t.size {
            check(
                "size",
                landscape(w, h) == landscape(st.width, st.height),
                format!("{w}x{h}"),
                format!("{}x{}", st.width, st.height),
            );
        }
        if let Some(a) = t.audio {
            check(
                "audio source",
                st.audio_mode == a,
                a.to_string(),
                st.audio_mode.clone(),
            );
        }
        if let Some(z) = t.zoom.filter(|_| t.zoom_pinned) {
            check(
                "zoom",
                (st.zoom.value - z).abs() < 0.05,
                format!("{z:.1}x"),
                format!("{:.1}x", st.zoom.value),
            );
        }
        if let Some(a) = t.autoframe.filter(|_| t.autoframe_pinned) {
            check(
                "auto-frame",
                st.autoframe.value == a,
                on(a),
                on(st.autoframe.value),
            );
        }
        out
    }

    /// The profile the phone's settings amount to, or `None` once any of them departs from every profile.
    pub(crate) fn detect(st: &Settings, configs: &[Config]) -> Option<Profile> {
        // The profile that pins the most settings is the most specific match, so it wins over one it overlaps.
        let pins = |p: &Profile| {
            let t = p.target(st, configs);
            t.zoom_pinned as u32 + t.autoframe_pinned as u32
        };
        Profile::ALL
            .into_iter()
            .filter(|p| p.shortfalls(st, configs).is_empty())
            .max_by_key(pins)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test::sample_view;

    fn configs() -> [Config; 3] {
        [
            Config {
                width: 3840,
                height: 2160,
                fps: 30,
            },
            Config {
                width: 1920,
                height: 1080,
                fps: 30,
            },
            Config {
                width: 640,
                height: 480,
                fps: 24,
            },
        ]
    }

    /// Applies a command's values to the settings the way the phone would.
    fn apply(st: &mut Settings, c: &Command) {
        (st.width, st.height, st.fps) = (c.width.unwrap(), c.height.unwrap(), c.fps.unwrap());
        st.mbps = c.mbps.unwrap();
        st.codec = if c.hevc.unwrap() { "hevc" } else { "h264" }.into();
        st.vbr.value = c.vbr.unwrap() && st.vbr.supported;
        st.effort.value = c.max_effort.unwrap() && st.effort.supported;
        st.keyframe_s = c.keyframe_s.unwrap();
        st.low_latency.value = c.low_latency.unwrap();
        st.zoom.value = c.zoom.unwrap_or(st.zoom.value);
        st.autoframe.value = c.autoframe.unwrap_or(st.autoframe.value);
        if let Some(a) = &c.audio_mode {
            st.audio_mode = a.clone();
        }
    }

    #[test]
    fn each_profile_reads_back_once_applied() {
        let configs = configs();
        for p in Profile::ALL {
            let mut st = sample_view().st;
            st.hevc_ok = true;
            st.vbr.supported = true;
            st.effort.supported = true;
            st.audio_modes_ok = vec![];
            st.autoframe.supported = true;
            st.zoom.range = crate::settings::Range {
                min: 1.0,
                max: 10.0,
                step: 0.0,
            };
            let cmd = p.command(&st, &configs);
            apply(&mut st, &cmd);
            assert_eq!(Profile::detect(&st, &configs), Some(p), "{p:?}");
        }
    }

    #[test]
    fn plain_profiles_clear_zoom_and_face_tracking_left_by_others() {
        let configs = configs();
        let mut st = sample_view().st;
        st.hevc_ok = true;
        st.autoframe.supported = true;
        st.zoom.range = crate::settings::Range {
            min: 1.0,
            max: 10.0,
            step: 0.0,
        };
        for (first, then) in [
            (Profile::WebcamFaceTrack, Profile::Webcam),
            (Profile::StudioZoomed, Profile::Studio),
        ] {
            let cmd = first.command(&st, &configs);
            apply(&mut st, &cmd);
            assert_eq!(Profile::detect(&st, &configs), Some(first));
            let cmd = then.command(&st, &configs);
            apply(&mut st, &cmd);
            assert_eq!(Profile::detect(&st, &configs), Some(then));
        }
    }

    #[test]
    fn studio_picks_a_standard_size_over_a_larger_odd_one() {
        let st = sample_view().st;
        let configs = [
            Config {
                width: 1920,
                height: 1088,
                fps: 30,
            },
            Config {
                width: 1920,
                height: 1080,
                fps: 30,
            },
        ];
        let c = Profile::Studio.command(&st, &configs);
        assert_eq!((c.width, c.height), (Some(1920), Some(1080)));
    }

    /// A phone as the Android app behaves: sizes depend on the codec, a codec change that drops the
    /// current size falls back to 1080p, and a requested size the codec lacks becomes the largest one below it.
    struct FakePhone {
        st: Settings,
        h264: Vec<Config>,
        hevc: Vec<Config>,
    }

    impl FakePhone {
        fn new(h264: Vec<Config>, hevc: Vec<Config>) -> FakePhone {
            let mut st = sample_view().st;
            st.hevc_ok = true;
            st.vbr.supported = true;
            st.effort.supported = true;
            st.autoframe.supported = true;
            st.max_mbps = 100;
            st.codec = "h264".into();
            st.audio_modes_ok = vec![];
            (st.width, st.height) = (1920, 1080);
            FakePhone { st, h264, hevc }
        }

        /// What the receiver sees in the handshake: the modes of the codec in use.
        fn configs(&self) -> Vec<Config> {
            if self.st.codec == "hevc" {
                self.hevc.clone()
            } else {
                self.h264.clone()
            }
        }

        fn apply(&mut self, c: &Command) {
            let st = &mut self.st;
            if let Some(h) = c.hevc {
                let codec = if h && st.hevc_ok { "hevc" } else { "h264" };
                if codec != st.codec {
                    st.codec = codec.into();
                    let modes = if h { &self.hevc } else { &self.h264 };
                    if !modes
                        .iter()
                        .any(|m| (m.width, m.height) == (st.width, st.height))
                    {
                        (st.width, st.height) = (1920, 1080);
                    }
                }
            }
            let modes = if st.codec == "hevc" {
                &self.hevc
            } else {
                &self.h264
            };
            if let (Some(w), Some(h), Some(f)) = (c.width, c.height, c.fps) {
                let fits = |m: &&Config| m.width as u64 * m.height as u64 <= w as u64 * h as u64;
                let exact = modes.iter().find(|m| (m.width, m.height) == (w, h));
                if let Some(m) = exact.or_else(|| modes.iter().filter(fits).max_by_key(|m| area(m)))
                {
                    (st.width, st.height, st.fps) = (m.width, m.height, f);
                }
            }
            if let Some(k) = c.keyframe_s {
                st.keyframe_s = k;
            }
            if let Some(e) = c.max_effort {
                st.effort.value = e && st.effort.supported;
            }
            if let Some(l) = c.low_latency {
                st.low_latency.value = l;
            }
            if let Some(v) = c.vbr {
                st.vbr.value = v && st.vbr.supported;
            }
            if let Some(z) = c.zoom {
                st.zoom.value = z;
            }
            if let Some(a) = c.autoframe {
                st.autoframe.value = a && st.autoframe.supported;
            }
            if let Some(a) = &c.audio_mode {
                st.audio_mode = a.clone();
            }
            if let Some(m) = c.mbps {
                st.mbps = m.clamp(1, st.max_mbps);
            }
        }
    }

    fn standard_modes() -> Vec<Config> {
        vec![
            Config {
                width: 3840,
                height: 2160,
                fps: 30,
            },
            Config {
                width: 1920,
                height: 1080,
                fps: 30,
            },
            Config {
                width: 640,
                height: 480,
                fps: 24,
            },
        ]
    }

    /// Whatever profile was active before, choosing another must read back as that other one.
    #[test]
    fn every_profile_switch_reads_back_as_the_chosen_profile() {
        let phones = [
            ("same sizes", standard_modes(), standard_modes()),
            (
                "hevc lacks 4K",
                standard_modes(),
                standard_modes()[1..].to_vec(),
            ),
        ];
        for (name, h264, hevc) in phones {
            for from in Profile::ALL {
                for to in Profile::ALL {
                    let mut phone = FakePhone::new(h264.clone(), hevc.clone());
                    for p in [from, to] {
                        let cmd = p.command(&phone.st, &phone.configs());
                        phone.apply(&cmd);
                    }
                    let seen = Profile::detect(&phone.st, &phone.configs());
                    assert_eq!(seen, Some(to), "{name}: {from:?} then {to:?}");
                }
            }
        }
    }

    #[test]
    fn a_changed_setting_leaves_no_profile() {
        let configs = configs();
        let mut st = sample_view().st;
        let cmd = Profile::Webcam.command(&st, &configs);
        apply(&mut st, &cmd);
        st.mbps = 25;
        assert_eq!(Profile::detect(&st, &configs), None);
    }

    #[test]
    fn low_fi_picks_a_small_slow_stream_and_is_sent_as_plain_settings() {
        let st = sample_view().st;
        let c = Profile::LowFi.command(&st, &configs());
        assert_eq!(
            (c.width, c.height, c.fps, c.mbps),
            (Some(640), Some(480), Some(24), Some(2))
        );
        assert_eq!(
            (c.hevc, c.vbr, c.low_latency),
            (Some(false), Some(false), Some(false))
        );
    }

    #[test]
    fn shortfalls_name_what_the_phone_did_not_apply() {
        let configs = configs();
        let mut st = sample_view().st;
        let cmd = Profile::Webcam.command(&st, &configs);
        apply(&mut st, &cmd);
        assert!(Profile::Webcam.shortfalls(&st, &configs).is_empty());
        (st.width, st.height) = (1280, 720);
        assert_eq!(
            Profile::Webcam.shortfalls(&st, &configs),
            ["size 1280x720 instead of 1920x1080"]
        );
    }

    #[test]
    fn keys_round_trip() {
        for p in Profile::ALL {
            assert_eq!(Profile::from_key(p.key()), Some(p));
        }
    }
}
