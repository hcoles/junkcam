//! What the UI shows and what it can change: the control table (one row per control: which panel
//! it is on, what kind of value it holds, its key), the per-panel builders, and the state that
//! decides what is visible. No drawing and no input handling - see `draw` and `apply`.

use super::draw::{ACCENT, BAD, BG, DIM, FG, GOOD, WARN, level_frac, spans};
use crate::profile::Profile;
use crate::settings::{Level, Settings};
use crate::state::App;
use crate::wire::{Config, Telemetry};
use crossterm::style::Color;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Mode {
    Waiting,
    InUse(String),
    Preview,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub(crate) enum ControlId {
    /// Record mode: recordings are made on the phone and sent afterwards, instead of from the live stream.
    RecStore,
    /// Record mode: the screen goes blank while recording.
    RecBlank,
    Profile,
    /// Bitrate control mode: CBR or VBR (not the bitrate itself, which is `Bitrate`).
    BitrateMode,
    /// Seconds between keyframes.
    Keyframe,
    /// Encoder effort: normal or maximum.
    Effort,
    /// Encoder latency hint: lowest latency or a frame of buffering.
    Latency,
    Camera,
    Orient,
    Codec,
    AudioSrc,
    ExtMic,
    ExtMicMode,
    LowLight,
    Torch,
    Res,
    Bitrate,
    Zoom,
    AutoFrame,
    Mic,
    Gain,
    /// Lens focus position (auto / manual 0..100).
    Focus,
    Ev,
    ExpMode,
    Iso,
    Shutter,
    Wb,
}

/// (protocol value, label) for the phone's microphone source; voice/recognition/camcorder apply the phone's noise suppression.
pub(crate) const AUDIO_MODES: [(&str, &str); 4] = [
    ("voice", "Voice (noise suppression)"),
    ("recognition", "Recognition (light processing)"),
    ("camcorder", "Camcorder (subject-facing mic)"),
    ("mic", "Raw mic (no processing)"),
];

pub(crate) const ORIENTATIONS: [&str; 3] = ["Landscape", "Landscape (flipped)", "Portrait"];

/// Keyframe intervals offered, in seconds.
pub(crate) const KEYFRAME_SECS: [u32; 5] = [1, 2, 3, 5, 10];

const BITRATES: [u32; 15] = [2, 4, 6, 8, 10, 15, 20, 30, 40, 60, 80, 100, 120, 150, 200];

/// The bitrate steps up to what the phone's encoder supports (80 Mbps when it did not say).
pub(crate) fn bitrate_steps(max_mbps: u32) -> Vec<u32> {
    let max = if max_mbps == 0 { 80 } else { max_mbps };
    let mut steps: Vec<u32> = BITRATES.iter().copied().filter(|&b| b <= max).collect();
    if steps.last().is_none_or(|&l| l < max) {
        steps.push(max);
    }
    steps
}

/// Sidebar panels in display order. Every control belongs to exactly one panel and every
/// panel is drawn in this order, so the tab order and the layout cannot drift apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Panel {
    /// Record mode's stream/store and blanking switches; drawn above the preview, not in the sidebar.
    RecordMode,
    /// Preset that sets values in several other panels.
    Profile,
    Source,
    Image,
    Resolution,
    Bitrate,
    Zoom,
    AutoFrame,
    RecordMic,
    Mic,
    /// Level meter for the record-mode extra microphone; it has no controls of its own.
    ExtMicLevel,
    Focus,
    /// Battery, temperature, thermal throttling and the stream actually received.
    Status,
}

/// How a control responds to Enter, click and the arrow keys.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// Enter or click opens an option list; choosing restarts the phone's stream.
    Choice,
    /// On/off switch.
    Toggle,
    /// Steps through a fixed list of values.
    Cycle,
    /// Numeric value with a device range: stepped with the arrows, dragged with the mouse.
    Number,
    /// Scrollable list with its own cursor.
    List,
}

pub(crate) struct ControlDef {
    pub(crate) id: ControlId,
    pub(crate) panel: Panel,
    pub(crate) kind: Kind,
    /// Number key that focuses this control.
    pub(crate) key: Option<char>,
}

pub(crate) const fn def(id: ControlId, panel: Panel, kind: Kind, key: Option<char>) -> ControlDef {
    ControlDef { id, panel, kind, key }
}

/// The control set in display order: panel membership, interaction kind and number keys all
/// come from here. `Focus` is listed as a Toggle because that is what Enter does; its row
/// also carries a manual slider, addressed by hit index.
pub(crate) const CONTROLS: [ControlDef; 27] = [
    def(ControlId::RecStore, Panel::RecordMode, Kind::Toggle, None),
    def(ControlId::RecBlank, Panel::RecordMode, Kind::Toggle, None),
    def(ControlId::Profile, Panel::Profile, Kind::Choice, Some('1')),
    def(ControlId::Camera, Panel::Source, Kind::Choice, Some('2')),
    def(ControlId::Orient, Panel::Source, Kind::Choice, Some('3')),
    def(ControlId::Codec, Panel::Source, Kind::Choice, Some('4')),
    def(ControlId::BitrateMode, Panel::Source, Kind::Choice, Some('5')),
    def(ControlId::Keyframe, Panel::Source, Kind::Choice, None),
    def(ControlId::Effort, Panel::Source, Kind::Choice, None),
    def(ControlId::Latency, Panel::Source, Kind::Choice, None),
    def(ControlId::AudioSrc, Panel::Source, Kind::Choice, None),
    def(ControlId::LowLight, Panel::Source, Kind::Toggle, None),
    def(ControlId::Torch, Panel::Source, Kind::Toggle, None),
    def(ControlId::Ev, Panel::Image, Kind::Number, None),
    def(ControlId::ExpMode, Panel::Image, Kind::Toggle, None),
    def(ControlId::Iso, Panel::Image, Kind::Number, None),
    def(ControlId::Shutter, Panel::Image, Kind::Number, None),
    def(ControlId::Wb, Panel::Image, Kind::Cycle, None),
    def(ControlId::Res, Panel::Resolution, Kind::List, Some('6')),
    def(ControlId::Bitrate, Panel::Bitrate, Kind::Cycle, Some('7')),
    def(ControlId::Zoom, Panel::Zoom, Kind::Number, None),
    def(ControlId::AutoFrame, Panel::AutoFrame, Kind::Toggle, None),
    def(ControlId::ExtMic, Panel::RecordMic, Kind::Choice, None),
    def(ControlId::ExtMicMode, Panel::RecordMic, Kind::Choice, None),
    def(ControlId::Mic, Panel::Mic, Kind::Toggle, Some('8')),
    def(ControlId::Gain, Panel::Mic, Kind::Number, Some('9')),
    def(ControlId::Focus, Panel::Focus, Kind::Toggle, Some('0')),
];

pub(crate) fn control_def(id: ControlId) -> &'static ControlDef {
    CONTROLS.iter().find(|c| c.id == id).expect("control missing from the table")
}

pub(crate) fn is_ext_mic(id: ControlId) -> bool {
    control_def(id).panel == Panel::RecordMic
}

/// Controls whose Enter or click opens an option list.
pub(crate) fn is_choice(id: ControlId) -> bool {
    control_def(id).kind == Kind::Choice
}

/// Panels shown for this session: the image rows need a camera that has them, the record
/// microphone rows need record mode.
pub(crate) fn panel_visible(p: Panel, image: bool, record: bool) -> bool {
    match p {
        Panel::Image => image,
        Panel::RecordMode | Panel::RecordMic | Panel::ExtMicLevel => record,
        _ => true,
    }
}

/// Tab order: the table in display order, minus the panels this session does not show.
pub(crate) fn tab_order(image: bool, record: bool) -> Vec<ControlId> {
    CONTROLS.iter().filter(|c| panel_visible(c.panel, image, record)).map(|c| c.id).collect()
}

pub(crate) fn image_enabled(app: &App) -> bool {
    !app.args.no_image_controls
}

pub(crate) fn wb_label(m: &str) -> String {
    match m {
        "auto" => "Auto",
        "incandescent" => "Incandescent",
        "fluorescent" => "Fluorescent",
        "warm_fluorescent" => "Warm fluorescent",
        "daylight" => "Daylight",
        "cloudy" => "Cloudy",
        "twilight" => "Twilight",
        "shade" => "Shade",
        other => other,
    }
    .to_string()
}

pub(crate) fn shutter_label(us: u64) -> String {
    if us == 0 { "-".to_string() } else if us >= 1_000_000 { format!("{:.1} s", us as f64 / 1e6) } else { format!("1/{} s", (1e6 / us as f64).round() as u64) }
}

/// A clickable row. `control` is the control the row belongs to; `index` selects the widget
/// within it: the resolution list entry, or 0 = the auto switch / 1 = the slider on the focus row.
pub(crate) struct Hit {
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) w: u16,
    pub(crate) control: ControlId,
    pub(crate) index: u16,
}

/// Open option list for a Source row.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Popup {
    pub(crate) focus: ControlId,
    pub(crate) items: Vec<(String, String)>,
    pub(crate) cursor: usize,
    pub(crate) current: String,
}

/// Interaction state. Every field is drawn, so comparing two `Ui`s says whether the screen
/// would change. State that is only remembered between frames - the hit rectangles, the open
/// list's rectangle, the last seen resolution - lives in `run()` instead.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ui {
    pub(crate) focus: ControlId,
    pub(crate) popup: Option<Popup>,
    /// Highlighted resolution; applied only on Enter / click.
    pub(crate) cursor: usize,
    /// Resolution the phone is currently using.
    pub(crate) active: Option<usize>,
    /// Audio peak in dB, drained from the audio thread and decayed each tick.
    pub(crate) level: Meter,
    /// Level of the record-mode extra microphone.
    pub(crate) ext_level: Meter,
    /// Collapsible panels currently folded down to their header row.
    pub(crate) collapsed: Vec<Panel>,
}

/// Panels the user can fold away to make room on a short screen.
pub(crate) fn collapsible(p: Panel) -> bool {
    matches!(p, Panel::Source | Panel::Image)
}

/// Terminal rows below which the collapsible panels start folded, since the whole sidebar no longer fits.
pub(crate) const TALL_ENOUGH: u16 = 50;

pub(crate) fn default_collapsed(rows: u16) -> Vec<Panel> {
    if rows < TALL_ENOUGH { vec![Panel::Source, Panel::Image] } else { vec![] }
}

/// A rate the screen shows to one decimal place. Two readings are equal when the number on
/// screen would be the same, so per-second jitter does not repaint the whole UI.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Tenth(pub(crate) f32);

impl PartialEq for Tenth {
    fn eq(&self, other: &Self) -> bool {
        (self.0 * 10.0).round() == (other.0 * 10.0).round()
    }
}

/// A microphone level in dB, equal when the level meter would draw the same segments. The
/// meter decays every tick; without this the screen would repaint every tick.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Meter(pub(crate) f32);

/// Segments a level meter is compared at: wider than any meter the UI draws.
pub(crate) const METER_STEPS: f32 = 40.0;

impl PartialEq for Meter {
    fn eq(&self, other: &Self) -> bool {
        (level_frac(self.0) * METER_STEPS).round() == (level_frac(other.0) * METER_STEPS).round()
    }
}

/// One connected phone's preview tile and sidebar tab.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tile {
    /// The session id; what clicking the tile or tab selects.
    pub(crate) id: u32,
    /// Slot, shown as "phone N" (slot + 1).
    pub(crate) slot: usize,
    pub(crate) mode: Mode,
    /// This is the phone the sidebar controls.
    pub(crate) selected: bool,
    /// The phone is recording.
    pub(crate) recording: bool,
    /// The record box is ticked: space starts recording this phone.
    pub(crate) record_box: bool,
    /// Seconds left in this phone's pre-recording countdown.
    pub(crate) countdown: Option<u64>,
    /// One-line stream description, e.g. "720x1280@30 hevc audio=true".
    pub(crate) desc: String,
    /// Received video frame rate and bitrate (Mbit/s).
    pub(crate) fps: Tenth,
    pub(crate) mbps: Tenth,
}

/// Everything a frame is drawn from, apart from the process-wide configuration on `App`.
/// `#[derive(PartialEq)]` makes it the dirty check: a field that changes the screen cannot
/// be left out of the comparison, which is how the old 19-field `format!` signature failed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct View {
    pub(crate) mode: Mode,
    pub(crate) session: Option<String>,
    /// Every connected phone, oldest first.
    pub(crate) tiles: Vec<Tile>,
    pub(crate) st: Settings,
    pub(crate) video_fps: Tenth,
    pub(crate) mbps_actual: Tenth,
    pub(crate) telemetry: Option<Telemetry>,
    /// Address of a phone connected over Wi-Fi.
    pub(crate) wifi_ip: Option<String>,
    pub(crate) adb: String,
    pub(crate) log: Vec<String>,
    pub(crate) configs: Vec<Config>,
    /// Current recording file and elapsed seconds (record mode).
    pub(crate) rec: Option<(String, u64)>,
    pub(crate) av_offset: i32,
    /// Seconds left in the pre-recording countdown.
    pub(crate) countdown: Option<u64>,
    /// Phones recording now, and phones with their record box ticked.
    pub(crate) rec_active: usize,
    pub(crate) rec_ticked: usize,
    /// Record mode option: the screen goes blank while recording.
    pub(crate) blank_on_record: bool,
    /// Record mode option: recordings are made on the phone and sent afterwards, and how far the slowest transfer has got.
    pub(crate) store_mode: bool,
    pub(crate) receiving: Option<u8>,
    /// Record mode's extra microphone: the source, and whether it is saved as its own file.
    pub(crate) ext_mic: Option<String>,
    pub(crate) ext_mic_wav: bool,
}

pub(crate) fn thermal_label(t: i32) -> &'static str {
    match t {
        3 => "severe",
        4 => "critical",
        5 => "emergency",
        _ => "shutdown",
    }
}

/// One line of panel content. The panel renderer draws it and registers its click target.
pub(crate) enum Row {
    /// A list row; the focused one is drawn inverted.
    Text { text: String, fg: Color, bg: Color, bold: bool, hit: Option<(ControlId, u16)> },
    /// Coloured runs, e.g. `[●] On: following your face`.
    Spans { spans: Vec<(String, Color, bool)>, hit: Option<(ControlId, u16)> },
    /// A slider.
    Bar { frac: f32, col: Color, hit: Option<(ControlId, u16)> },
    /// An audio level meter.
    Meter { frac: f32 },
}

pub(crate) struct ListItem {
    pub(crate) text: String,
    pub(crate) fg: Color,
    pub(crate) bg: Color,
    pub(crate) bold: bool,
    /// Position in the phone's mode list; the click handler applies that mode.
    pub(crate) index: u16,
}

pub(crate) enum Body {
    Rows(Vec<Row>),
    /// The resolution list: the only panel whose height flexes.
    List { empty: &'static str, items: Vec<ListItem>, cursor: usize, min_rows: usize, max_rows: usize },
}

pub(crate) struct PanelSpec {
    pub(crate) panel: Panel,
    pub(crate) title: String,
    pub(crate) focused: bool,
    /// Shown as a single header row; only the collapsible panels ever set this.
    pub(crate) collapsed: bool,
    pub(crate) body: Body,
}

impl PanelSpec {
    /// Height needed to show everything the panel wants.
    pub(crate) fn desired(&self) -> usize {
        self.height_for(true)
    }

    /// Height needed to stay useful; flexible panels may be squeezed to this.
    pub(crate) fn minimum(&self) -> usize {
        self.height_for(false)
    }

    /// Panels that go first when the sidebar is too short: they only report state, they do
    /// not hold a control the user is trying to reach.
    pub(crate) fn expendable(&self) -> bool {
        matches!(self.panel, Panel::Status | Panel::ExtMicLevel)
    }

    fn height_for(&self, want: bool) -> usize {
        if self.collapsed {
            return 1;
        }
        let rows = match &self.body {
            Body::Rows(r) => r.len(),
            Body::List { min_rows, max_rows, .. } => if want { *max_rows } else { *min_rows },
        };
        rows + 2
    }
}

/// True when the focused control belongs to this panel, which is what highlights its frame.
pub(crate) fn panel_focused(ui: &Ui, p: Panel) -> bool {
    control_def(ui.focus).panel == p
}

/// Rows of plain list items, the focused one inverted; used by the Source and Record mic panels.
pub(crate) fn text_rows(ui: &Ui, rows: &[(ControlId, String)]) -> Vec<Row> {
    rows.iter()
        .map(|(f, text)| Row::Text {
            text: text.clone(),
            fg: if ui.focus == *f { Color::Black } else { FG },
            bg: if ui.focus == *f { ACCENT } else { BG },
            bold: ui.focus == *f,
            hit: Some((*f, 0)),
        })
        .collect()
}

/// The profile preset; it reads "Custom" once any setting it controls has been changed.
pub(crate) fn panel_profile(v: &View, ui: &Ui) -> PanelSpec {
    let rows = [(ControlId::Profile, Profile::detect(&v.st, &v.configs).map_or("Custom", Profile::label).to_string())];
    PanelSpec {
        panel: Panel::Profile,
        title: "Profile".to_string(),
        focused: panel_focused(ui, Panel::Profile),
        collapsed: false,
        body: Body::Rows(text_rows(ui, &rows)),
    }
}

/// Camera, orientation, codec, rate control, audio source and night mode. Every choice
/// restarts the phone's stream.
pub(crate) fn panel_source(v: &View, ui: &Ui) -> PanelSpec {
    let st = &v.st;
    let cam = st.cameras.iter().find(|(id, _)| *id == st.camera).map_or("unknown", |(_, l)| l.as_str());
    let codec = if st.codec == "hevc" { "HEVC" } else if st.hevc_ok { "H.264" } else { "H.264 (no HEVC)" };
    let rate = if !st.vbr.supported { "CBR (VBR unsupported)" } else if st.vbr.value { "VBR" } else { "CBR" };
    let effort = if !st.effort.supported { "Normal (no max)" } else if st.effort.value { "Maximum" } else { "Normal" };
    let latency = if st.low_latency.value { "Lowest" } else { "Buffered" };
    let audio = AUDIO_MODES.iter().find(|(k, _)| *k == st.audio_mode).map_or("Voice (noise suppression)", |(_, l)| *l);
    let lowlight = if !st.lowlight.supported { "Off (unsupported)" } else if st.lowlight.value { "On" } else { "Off" };
    let torch = if !st.torch.supported { "Off (no flash)" } else if st.torch.value { "On" } else { "Off" };
    let rows = [
        (ControlId::Camera, format!("Camera  {cam}")),
        (ControlId::Orient, format!("Orient  {}", ORIENTATIONS[(st.orientation as usize).min(2)])),
        (ControlId::Codec, format!("Codec   {codec}")),
        (ControlId::BitrateMode, format!("Rate    {rate}")),
        (ControlId::Keyframe, format!("Keyframe {} s", st.keyframe_s)),
        (ControlId::Effort, format!("Effort  {effort}")),
        (ControlId::Latency, format!("Latency {latency}")),
        (ControlId::AudioSrc, format!("Audio   {audio}")),
        (ControlId::LowLight, format!("Night   {lowlight}")),
        (ControlId::Torch, format!("Torch   {torch}")),
    ];
    PanelSpec {
        panel: Panel::Source,
        title: "Source  [n = night, t = torch]".to_string(),
        focused: panel_focused(ui, Panel::Source),
        collapsed: false,
        body: Body::Rows(text_rows(ui, &rows)),
    }
}

/// Exposure compensation, manual exposure with ISO and shutter, and the white-balance preset.
/// Rows the camera cannot honour are dimmed rather than hidden.
pub(crate) fn panel_image(v: &View, ui: &Ui) -> PanelSpec {
    let st = &v.st;
    let ev_ok = st.ev.range.supported();
    let ev = if !ev_ok { "unsupported".to_string() } else if st.manual.value { "n/a (manual)".to_string() } else { format!("{:+.1} EV", st.ev.value) };
    let mode = if !st.manual.supported { "Auto (manual unsupported)" } else if st.manual.value { "Manual" } else { "Auto" };
    let iso = if st.manual.value { st.iso.value.to_string() } else { "auto".to_string() };
    let shutter = if st.manual.value { shutter_label(st.shutter_us.value) } else { "auto".to_string() };
    let wb = if st.wb_modes.is_empty() { "unsupported".to_string() } else { wb_label(&st.wb) };
    let rows = [
        (ControlId::Ev, format!("Comp.    {ev}"), ev_ok && !st.manual.value),
        (ControlId::ExpMode, format!("Exposure {mode}"), st.manual.supported),
        (ControlId::Iso, format!("ISO      {iso}"), st.manual.value),
        (ControlId::Shutter, format!("Shutter  {shutter}"), st.manual.value),
        (ControlId::Wb, format!("WB       {wb}"), !st.wb_modes.is_empty()),
    ];
    PanelSpec {
        panel: Panel::Image,
        title: "Image  [←→ adjust, Enter = auto/manual]".to_string(),
        focused: panel_focused(ui, Panel::Image),
        collapsed: false,
        body: Body::Rows(
            rows.iter()
                .map(|(f, text, enabled)| Row::Text {
                    text: text.clone(),
                    fg: if ui.focus == *f { Color::Black } else if *enabled { FG } else { DIM },
                    bg: if ui.focus == *f { ACCENT } else { BG },
                    bold: ui.focus == *f,
                    hit: Some((*f, 0)),
                })
                .collect(),
        ),
    }
}

/// Every mode the phone advertised; highlighted when live, marked when selected.
pub(crate) fn panel_resolution(v: &View, ui: &Ui) -> PanelSpec {
    let cur = ui.cursor.min(v.configs.len().saturating_sub(1));
    let items = v
        .configs
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let active = ui.active == Some(i);
            let sel = i == cur && ui.focus == ControlId::Res;
            ListItem {
                text: format!("{} {}{}", if i == cur { "▸" } else { " " }, c.label(), if active { "  ● live" } else { "" }),
                fg: if sel { Color::Black } else if active { GOOD } else { FG },
                bg: if sel { ACCENT } else { BG },
                bold: sel,
                index: i as u16,
            }
        })
        .collect();
    PanelSpec {
        panel: Panel::Resolution,
        title: "Resolution  [Enter]".to_string(),
        focused: panel_focused(ui, Panel::Resolution),
        collapsed: false,
        body: Body::List {
            empty: "phone has not reported modes",
            items,
            cursor: cur,
            min_rows: 1,
            max_rows: v.configs.len().clamp(1, 6),
        },
    }
}

pub(crate) fn panel_bitrate(v: &View, ui: &Ui) -> PanelSpec {
    PanelSpec {
        panel: Panel::Bitrate,
        title: format!("Bitrate  {} Mbps", v.st.mbps),
        focused: panel_focused(ui, Panel::Bitrate),
        collapsed: false,
        body: Body::Rows(vec![Row::Bar {
            frac: v.st.mbps as f32 / *bitrate_steps(v.st.max_mbps).last().unwrap() as f32,
            col: ACCENT,
            hit: Some((ControlId::Bitrate, 0)),
        }]),
    }
}

pub(crate) fn panel_zoom(v: &View, ui: &Ui) -> PanelSpec {
    let ok = v.st.zoom.range.supported();
    PanelSpec {
        panel: Panel::Zoom,
        title: if ok { format!("Zoom  {:.1}x  [z]", v.st.zoom.value) } else { "Zoom  unsupported by camera".to_string() },
        focused: panel_focused(ui, Panel::Zoom),
        collapsed: false,
        body: Body::Rows(vec![Row::Bar {
            // Logarithmic, like the zoom slider's click target: equal distances are equal factors.
            frac: if ok {
                ((v.st.zoom.value / v.st.zoom.range.min).ln() / (v.st.zoom.range.max / v.st.zoom.range.min).ln()).clamp(0.0, 1.0)
            } else {
                0.0
            },
            col: if ok { ACCENT } else { DIM },
            hit: Some((ControlId::Zoom, 0)),
        }]),
    }
}

/// The phone follows the largest face with its sensor crop.
pub(crate) fn panel_autoframe(v: &View, ui: &Ui) -> PanelSpec {
    let st = &v.st;
    let (label, col) = if !st.autoframe.supported {
        ("unsupported by camera", DIM)
    } else if !st.autoframe.value {
        ("Off", FG)
    } else if st.zoom.value < 1.0 {
        ("On (paused on ultrawide)", WARN)
    } else {
        ("On: following your face", GOOD)
    };
    PanelSpec {
        panel: Panel::AutoFrame,
        title: "Auto-frame  [a]".to_string(),
        focused: panel_focused(ui, Panel::AutoFrame),
        collapsed: false,
        body: Body::Rows(vec![Row::Spans {
            spans: spans(if st.autoframe.value { "[●] " } else { "[ ] " }, label, col),
            hit: Some((ControlId::AutoFrame, 0)),
        }]),
    }
}

/// Record mode's stream/store and screen blanking switches.
pub(crate) fn panel_record_mode(v: &View, ui: &Ui) -> PanelSpec {
    let row = |id: ControlId, on: bool, label: &str| {
        let f = ui.focus == id;
        let (mark, col) = if f { (if on { "[●] " } else { "[ ] " }, ACCENT) } else if on { ("[●] ", GOOD) } else { ("[ ] ", DIM) };
        Row::Spans { spans: spans(mark, label, col), hit: Some((id, 0)) }
    };
    PanelSpec {
        panel: Panel::RecordMode,
        title: "Record mode  [o] store  [b] blank".to_string(),
        focused: panel_focused(ui, Panel::RecordMode),
        collapsed: false,
        body: Body::Rows(vec![
            row(ControlId::RecStore, v.store_mode, if v.store_mode { "Store: record on phone, send when stopped" } else { "Stream: record from the live stream" }),
            row(ControlId::RecBlank, v.blank_on_record, "Blank screen while recording"),
        ]),
    }
}

/// Record mode's extra microphone and where its audio goes.
pub(crate) fn panel_record_mic(v: &View, ui: &Ui) -> PanelSpec {
    let (mic, wav) = (v.ext_mic.as_deref(), v.ext_mic_wav);
    let rows = [
        (ControlId::ExtMic, format!("Mic     {}", mic.unwrap_or("Phone mic"))),
        (ControlId::ExtMicMode, format!("Save as {}", if wav { "Separate .wav" } else { "In the video file" })),
    ];
    PanelSpec {
        panel: Panel::RecordMic,
        title: "Record mic".to_string(),
        focused: panel_focused(ui, Panel::RecordMic),
        collapsed: false,
        body: Body::Rows(text_rows(ui, &rows)),
    }
}

pub(crate) fn panel_mic(app: &App, v: &View, ui: &Ui) -> PanelSpec {
    let live = v.session.is_some();
    let (label, col) = if !app.mic_usable() {
        ("unavailable".to_string(), DIM)
    } else if !live {
        (if v.st.mic { "ON" } else { "OFF" }.to_string(), DIM)
    } else if v.st.mic {
        ("ON  (sending)".to_string(), GOOD)
    } else {
        ("OFF (muted)".to_string(), BAD)
    };
    PanelSpec {
        panel: Panel::Mic,
        title: format!("Phone microphone  [m]  gain {:+} dB", v.st.gain.value),
        focused: panel_focused(ui, Panel::Mic),
        collapsed: false,
        body: Body::Rows(vec![
            Row::Spans { spans: spans(if v.st.mic { "[●] " } else { "[ ] " }, label, col), hit: Some((ControlId::Mic, 0)) },
            Row::Meter { frac: if v.st.mic { level_frac(ui.level.0) } else { 0.0 } },
            Row::Bar { frac: i32::frac(&v.st.gain.range, v.st.gain.value), col: ACCENT, hit: Some((ControlId::Gain, 0)) },
        ]),
    }
}

/// Level of the record-mode extra microphone.
pub(crate) fn panel_ext_level(v: &View, ui: &Ui) -> PanelSpec {
    let name = v.ext_mic.clone().unwrap_or_default();
    PanelSpec {
        panel: Panel::ExtMicLevel,
        title: "Record mic level".to_string(),
        focused: is_ext_mic(ui.focus),
        collapsed: false,
        body: Body::Rows(vec![
            Row::Text { text: format!(" {name}"), fg: FG, bg: BG, bold: false, hit: None },
            Row::Meter { frac: level_frac(ui.ext_level.0) },
        ]),
    }
}

/// Lens focus: the auto switch and, when auto is off, the manual slider.
pub(crate) fn panel_focus(v: &View, ui: &Ui) -> PanelSpec {
    let st = &v.st;
    let title = if !st.focus.supported {
        "Focus  fixed".to_string()
    } else if st.focus.value < 0 {
        "Focus  Auto  [f]".to_string()
    } else {
        format!("Focus  Manual {}%  [f]", st.focus.value)
    };
    let col = if !st.focus.supported { DIM } else if st.focus.value < 0 { GOOD } else { FG };
    let label = if !st.focus.supported { "unsupported by camera" } else if st.focus.value < 0 { "Auto" } else { "Auto off (manual)" };
    let manual = st.focus.supported && st.focus.value >= 0;
    PanelSpec {
        panel: Panel::Focus,
        title,
        focused: panel_focused(ui, Panel::Focus),
        collapsed: false,
        body: Body::Rows(vec![
            Row::Spans { spans: spans(if st.focus.value < 0 { "[●] " } else { "[ ] " }, label, col), hit: Some((ControlId::Focus, 0)) },
            Row::Bar { frac: if manual { st.focus.value as f32 / 100.0 } else { 0.0 }, col: if manual { ACCENT } else { DIM }, hit: Some((ControlId::Focus, 1)) },
        ]),
    }
}

/// Battery, temperature, thermal throttling and the stream actually received.
pub(crate) fn panel_status(v: &View) -> PanelSpec {
    let t = v.telemetry.as_ref();
    let title = match t.map(|t| t.model.as_str()) {
        Some(m) if !m.is_empty() => format!("Phone status: {m}"),
        _ => "Phone status".to_string(),
    };
    let (batt, batt_col) = match t {
        Some(t) if t.battery >= 0 => (
            format!("{}%{}", t.battery, if t.charging { " (charging)" } else { "" }),
            if t.charging { GOOD } else if t.battery <= 15 { BAD } else if t.battery <= 30 { WARN } else { FG },
        ),
        _ => ("unknown".to_string(), DIM),
    };
    let (temp, temp_col) = match t.and_then(|t| t.temp_c) {
        Some(c) => (format!("{c:.1} °C"), if c >= 42.0 { BAD } else if c >= 38.0 { WARN } else { FG }),
        None => ("unknown".to_string(), DIM),
    };
    let (thermal, thermal_col) = match t.map(|t| t.thermal) {
        Some(th) if th >= 3 => (format!("THROTTLING ({})", thermal_label(th)), BAD),
        Some(2) => ("THROTTLING (moderate)".to_string(), WARN),
        Some(1) => ("light".to_string(), FG),
        Some(0) => ("normal".to_string(), GOOD),
        _ => ("unknown".to_string(), DIM),
    };
    let live = v.session.is_some();
    let stream = if live { format!("{:.1} fps  {:.1} Mbps", v.video_fps.0, v.mbps_actual.0) } else { "no stream".to_string() };
    let mut rows = vec![
        ("Battery ", batt, batt_col),
        ("Temp    ", temp, temp_col),
        ("Thermal ", thermal, thermal_col),
        ("Stream  ", stream, if live { FG } else { DIM }),
    ];
    if let Some(ip) = &v.wifi_ip {
        rows.insert(0, ("Wi-Fi   ", ip.clone(), FG));
    }
    PanelSpec {
        panel: Panel::Status,
        title,
        focused: false,
        collapsed: false,
        body: Body::Rows(
            rows.iter()
                .map(|(label, text, col)| Row::Spans {
                    spans: vec![(label.to_string(), DIM, false), (text.clone(), *col, false)],
                    hit: None,
                })
                .collect(),
        ),
    }
}

/// Sidebar panels, built in the order the control table lists their controls.
pub(crate) fn build_panels(app: &App, v: &View, ui: &Ui) -> Vec<PanelSpec> {
    let (image, record) = (image_enabled(app), app.record_mode());
    let ext_mic = record && v.ext_mic.is_some();
    let mut p = vec![panel_profile(v, ui), panel_source(v, ui)];
    if panel_visible(Panel::Image, image, record) {
        p.push(panel_image(v, ui));
    }
    p.push(panel_resolution(v, ui));
    p.push(panel_bitrate(v, ui));
    p.push(panel_zoom(v, ui));
    p.push(panel_autoframe(v, ui));
    if panel_visible(Panel::RecordMic, image, record) {
        p.push(panel_record_mic(v, ui));
    }
    p.push(panel_mic(app, v, ui));
    if ext_mic {
        p.push(panel_ext_level(v, ui));
    }
    p.push(panel_focus(v, ui));
    p.push(panel_status(v));
    for s in &mut p {
        s.collapsed = ui.collapsed.contains(&s.panel);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::super::test::{app, sample_ui, sample_view};
    use super::*;

    /// The table is the only source of the control set: tab order, number keys, click targets
    /// and panel membership all read it, so a control missing from it would be unreachable.
    #[test]
    fn the_table_lists_every_control_exactly_once() {
        let all = [
            ControlId::RecStore,
            ControlId::RecBlank,
            ControlId::Profile,
            ControlId::BitrateMode,
            ControlId::Keyframe,
            ControlId::Effort,
            ControlId::Latency,
            ControlId::Camera,
            ControlId::Orient,
            ControlId::Codec,
            ControlId::AudioSrc,
            ControlId::ExtMic,
            ControlId::ExtMicMode,
            ControlId::LowLight,
            ControlId::Torch,
            ControlId::Res,
            ControlId::Bitrate,
            ControlId::Zoom,
            ControlId::AutoFrame,
            ControlId::Mic,
            ControlId::Gain,
            ControlId::Focus,
            ControlId::Ev,
            ControlId::ExpMode,
            ControlId::Iso,
            ControlId::Shutter,
            ControlId::Wb,
        ];
        assert_eq!(CONTROLS.len(), all.len());
        for id in all {
            assert_eq!(CONTROLS.iter().filter(|c| c.id == id).count(), 1, "{id:?} in the table");
        }
    }

    #[test]
    fn number_keys_are_unique() {
        let keys: Vec<char> = CONTROLS.iter().filter_map(|c| c.key).collect();
        assert_eq!(keys.len(), 10);
        for k in &keys {
            assert_eq!(keys.iter().filter(|j| *j == k).count(), 1, "key {k}");
        }
    }

    #[test]
    fn tab_order_follows_the_table_and_skips_hidden_panels() {
        assert_eq!(tab_order(true, true).len(), CONTROLS.len());
        assert_eq!(tab_order(true, true).first(), Some(&ControlId::RecStore));
        assert_eq!(tab_order(true, false).first(), Some(&ControlId::Profile));
        // The image panel (5 rows) needs a camera that has it, the record mic rows (2) need record mode.
        assert_eq!(tab_order(false, true).len(), CONTROLS.len() - 5);
        assert_eq!(tab_order(true, false).len(), CONTROLS.len() - 4);
        assert!(!tab_order(true, false).contains(&ControlId::ExtMic));
        assert!(!tab_order(true, false).contains(&ControlId::RecStore));
        assert!(!tab_order(false, true).contains(&ControlId::Iso));
        assert!(panel_visible(Panel::Image, true, false) && !panel_visible(Panel::Image, false, true));
        assert!(panel_visible(Panel::RecordMic, false, true) && !panel_visible(Panel::RecordMic, false, false));
        assert!(panel_visible(Panel::Source, false, false));
    }

    /// The panel builders and the control table have to agree on the order of things, or the
    /// highlighted frame and the tab order point at different panels.
    #[test]
    fn panels_are_built_in_the_order_the_table_lists_them() {
        let app = app();
        let view = sample_view();
        let ui = sample_ui();
        let built: Vec<Panel> = build_panels(&app, &view, &ui).iter().map(|p| p.panel).collect();
        let mut want: Vec<Panel> = vec![];
        // The record mode panel is drawn above the preview, not built with the sidebar.
        for c in CONTROLS.iter().filter(|c| c.panel != Panel::RecordMode) {
            if !want.contains(&c.panel) {
                want.push(c.panel);
            }
        }
        // The status panel has no controls, so it is not in the table.
        want.push(Panel::Status);
        assert_eq!(built, want);
    }

    /// The dirty check is derived equality on `View` and `Ui`: a field that changes the
    /// screen is compared whether the author remembered it or not.
    #[test]
    fn every_change_to_the_frame_is_a_change_to_the_screen() {
        let base = sample_view();
        for changed in [
            View { log: vec!["phone connected".to_string(), "recording started".to_string()], ..base.clone() },
            View { telemetry: Some(Telemetry { battery: 80, ..Default::default() }), ..base.clone() },
            View { ext_mic: Some("alsa_input".to_string()), ..base.clone() },
            View { rec: Some(("recording_0001".to_string(), 3)), ..base.clone() },
            View { countdown: Some(2), ..base.clone() },
            View { av_offset: -20, ..base.clone() },
            View { store_mode: true, ..base.clone() },
            View { receiving: Some(40), ..base.clone() },
            View { configs: vec![Config { width: 640, height: 360, fps: 30 }], ..base.clone() },
            View { session: Some("10.0.0.5".to_string()), ..base.clone() },
        ] {
            assert_ne!(base, changed);
        }
        let mut settings = sample_view().st;
        settings.zoom.value = 2.0;
        assert_ne!(base, View { st: settings, ..base.clone() });

        let ui = sample_ui();
        assert_ne!(ui, Ui { focus: ControlId::Zoom, ..ui.clone() });
        assert_ne!(ui, Ui { cursor: 1, ..ui.clone() });
        assert_ne!(
            ui,
            Ui {
                popup: Some(Popup { focus: ControlId::Camera, items: vec![("1".into(), "Front".into())], cursor: 0, current: "0".into() }),
                ..ui.clone()
            }
        );
    }

    /// Rates and meters are compared at the granularity the screen draws, so the stats
    /// thread and the level decay do not repaint the UI every tick.
    #[test]
    fn jitter_below_the_screen_resolution_does_not_redraw() {
        assert_eq!(Tenth(12.34), Tenth(12.31));
        assert_eq!(Tenth(12.34), Tenth(12.349));
        assert_ne!(Tenth(12.34), Tenth(12.36));
        assert_eq!(Meter(0.5), Meter(0.5001));
        assert_ne!(Meter(0.5), Meter(0.4));

        let base = sample_view();
        let jittered = View { video_fps: Tenth(base.video_fps.0 + 0.01), mbps_actual: Tenth(base.mbps_actual.0 + 0.02), ..base.clone() };
        assert_eq!(base, jittered);
        let ui = sample_ui();
        assert_eq!(ui, Ui { level: Meter(ui.level.0 * 0.999), ..ui.clone() });
    }

    #[test]
    fn shutter_times_are_read_as_the_phone_shows_them() {
        assert_eq!(shutter_label(0), "-");
        assert_eq!(shutter_label(1_000_000), "1.0 s");
        assert_eq!(shutter_label(10_000_000), "10.0 s");
        assert_eq!(shutter_label(33333), "1/30 s");
        assert_eq!(shutter_label(1_000_000_000), "1000.0 s");
    }
}
