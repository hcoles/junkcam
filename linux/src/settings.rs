//! Phone-side control values. Every control keeps its value next to the range or capability the
//! phone reported for it, so "is this supported? is it in range? did it change?" is one question
//! per control instead of a naming convention, and `Level` gives every numeric type one
//! clamp/snap/compare implementation so all controls share a single apply path.

/// A numeric range the phone reports for a control. `max <= min` means the device has no such
/// control; `step <= 0` means any value in the range is accepted.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Range<T> {
    pub min: T,
    pub max: T,
    /// Quantisation the device accepts (EV today).
    pub step: T,
}

impl<T: Copy + PartialOrd> Range<T> {
    pub fn supported(&self) -> bool {
        self.max > self.min
    }
}

/// A numeric control: the value the phone last reported plus the range the device supports.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Num<T> {
    pub value: T,
    pub range: Range<T>,
}

/// A control that may or may not exist on this device, with the value it last reported.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cap<T> {
    pub value: T,
    pub supported: bool,
}

/// The values numeric controls take. One clamp/snap/compare implementation per type is what lets
/// every control share a single apply path.
pub trait Level: Copy + PartialOrd {
    /// Clamp into the range, then onto the device's step when it reports one.
    fn snap(v: Self, r: &Range<Self>) -> Self;
    /// Whether two values are the same control setting (floats compare with a tolerance).
    fn same(self, other: Self) -> bool;
    /// Value at `frac` of the range, for a click on a slider.
    fn at(r: &Range<Self>, frac: f32) -> Self;
    /// Where `v` sits in the range as 0..=1, for drawing a slider.
    fn frac(r: &Range<Self>, v: Self) -> f32;
}

impl Level for f32 {
    fn snap(v: Self, r: &Range<Self>) -> Self {
        let v = v.clamp(r.min, r.max);
        if r.step > 0.0 { (v / r.step).round() * r.step } else { v }
    }
    fn same(self, other: Self) -> bool {
        (self - other).abs() <= 0.001
    }
    fn at(r: &Range<Self>, frac: f32) -> Self {
        r.min + frac.clamp(0.0, 1.0) * (r.max - r.min)
    }
    fn frac(r: &Range<Self>, v: Self) -> f32 {
        ((v - r.min) / (r.max - r.min)).clamp(0.0, 1.0)
    }
}

impl Level for i32 {
    fn snap(v: Self, r: &Range<Self>) -> Self {
        v.clamp(r.min, r.max)
    }
    fn same(self, other: Self) -> bool {
        self == other
    }
    fn at(r: &Range<Self>, frac: f32) -> Self {
        (r.min as f64 + frac.clamp(0.0, 1.0) as f64 * (r.max - r.min) as f64).round() as Self
    }
    fn frac(r: &Range<Self>, v: Self) -> f32 {
        ((v - r.min) as f64 / (r.max - r.min) as f64).clamp(0.0, 1.0) as f32
    }
}

impl Level for u32 {
    fn snap(v: Self, r: &Range<Self>) -> Self {
        v.clamp(r.min, r.max)
    }
    fn same(self, other: Self) -> bool {
        self == other
    }
    fn at(r: &Range<Self>, frac: f32) -> Self {
        (r.min as f64 + frac.clamp(0.0, 1.0) as f64 * (r.max - r.min) as f64).round() as Self
    }
    fn frac(r: &Range<Self>, v: Self) -> f32 {
        ((v - r.min) as f64 / (r.max - r.min) as f64).clamp(0.0, 1.0) as f32
    }
}

impl Level for u64 {
    fn snap(v: Self, r: &Range<Self>) -> Self {
        v.clamp(r.min, r.max)
    }
    fn same(self, other: Self) -> bool {
        self == other
    }
    fn at(r: &Range<Self>, frac: f32) -> Self {
        (r.min as f64 + frac.clamp(0.0, 1.0) as f64 * (r.max - r.min) as f64).round() as Self
    }
    fn frac(r: &Range<Self>, v: Self) -> f32 {
        ((v - r.min) as f64 / (r.max - r.min) as f64).clamp(0.0, 1.0) as f32
    }
}

/// Gain the receiver's virtual microphone applies, in dB. The range is ours rather than the
/// phone's: the phone only reports the value it was last given.
pub const GAIN_MIN: i32 = -12;
pub const GAIN_MAX: i32 = 36;

/// Phone-side settings as last reported/sent. Every control keeps its value next to the range or
/// capability the phone reported for it, so "is this supported?" is one field, not a naming convention.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub mbps: u32,
    /// Highest bitrate the phone's encoder takes; 0 when the app did not say.
    pub max_mbps: u32,
    pub gain: Num<i32>,
    /// Lens position: -1 = auto, otherwise manual 0..=100 (0 = far, 100 = closest).
    pub focus: Cap<i32>,
    pub mic: bool,
    /// The receiver has a virtual microphone and the phone is sending audio.
    pub audio: bool,
    pub codec: String,
    /// Selected camera id and the cameras the phone offers as (id, label).
    pub camera: String,
    pub cameras: Vec<(String, String)>,
    /// 0 = landscape, 1 = landscape flipped, 2 = portrait.
    pub orientation: u32,
    /// The phone has an HEVC encoder.
    pub hevc_ok: bool,
    /// Variable bitrate encoding, and whether the phone's encoder supports it.
    pub vbr: Cap<bool>,
    /// Seconds between keyframes.
    pub keyframe_s: u32,
    /// Encoder at maximum effort (quality over speed), and whether the encoder has an effort range.
    pub effort: Cap<bool>,
    /// Encoder emits frames immediately instead of buffering one, and whether the phone honours the hint.
    pub low_latency: Cap<bool>,
    /// Low-light mode (phone brightens, receiver denoises), and whether the phone's camera supports it.
    pub lowlight: Cap<bool>,
    /// Phone flashlight (torch), and whether the current camera has a flash unit.
    pub torch: Cap<bool>,
    /// Zoom ratio and the range the camera supports (an empty range means no zoom).
    pub zoom: Num<f32>,
    /// Phone-side auto-framing (follows the largest face), and whether the camera has hardware face detection.
    pub autoframe: Cap<bool>,
    /// Image controls: exposure compensation (EV), manual ISO + shutter, white-balance preset.
    pub image_ok: bool,
    pub ev: Num<f32>,
    /// Manual exposure, and whether the camera supports it.
    pub manual: Cap<bool>,
    pub iso: Num<u32>,
    pub shutter_us: Num<u64>,
    /// "auto" or a preset from `wb_modes`.
    pub wb: String,
    pub wb_modes: Vec<String>,
    /// Phone microphone source: "voice", "recognition", "camcorder" or "mic".
    pub audio_mode: String,
    /// Modes the phone can capture; empty when unknown (older app or no mic permission yet), meaning all are offered.
    pub audio_modes_ok: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::{Level, Range};

    /// A range the phone left at zero means "this camera has no such control".
    #[test]
    fn empty_ranges_mean_unsupported() {
        assert!(!Range::<f32>::default().supported());
        assert!(!Range { min: 1.0f32, max: 1.0, step: 0.5 }.supported());
        assert!(Range { min: 1.0f32, max: 4.0, step: 0.0 }.supported());
        assert!(Range { min: 50u32, max: 6400, step: 0 }.supported());
    }

    /// One clamp/snap per numeric type is what lets every control share a single apply path.
    #[test]
    fn values_snap_into_their_range() {
        let ev = Range { min: -2.0f32, max: 2.0, step: 0.5 };
        assert_eq!(f32::snap(9.0, &ev), 2.0, "clamped to the top of the range");
        assert_eq!(f32::snap(0.7, &ev), 0.5, "then onto the step the device accepts");
        assert_eq!(f32::snap(0.8, &ev), 1.0);
        let zoom = Range { min: 0.6f32, max: 10.0, step: 0.0 };
        assert_eq!(f32::snap(0.1, &zoom), 0.6, "a step of zero leaves the value continuous");
        assert_eq!(u32::snap(10_000, &Range { min: 50, max: 6400, step: 0 }), 6400);
        assert_eq!(u64::snap(5, &Range { min: 30, max: 1_000_000, step: 0 }), 30);
    }

    /// Floats compare with a tolerance, so dragging a slider back to where it started does not
    /// resend the value the phone already has.
    #[test]
    fn unchanged_values_are_the_same_setting() {
        assert!(f32::same(1.0, 1.0004));
        assert!(!f32::same(1.0, 1.01));
        assert!(u32::same(6400, 6400));
        assert!(!u64::same(30, 31));
    }
}
