//! The state shared between threads, split by lifetime: `AppState` belongs to the process and
//! outlives every phone, `Metrics` is written per packet and read on the UI's 40 ms tick, and
//! `Session` exists only while one phone is connected - so tearing a session down is one
//! assignment that cannot leave a value behind for the next phone.

use crate::cli::Args;
use crate::config::{AudioOut, Output};
use crate::phone::PhoneLink;
use crate::pulse::PulseModules;
use crate::record;
use crate::settings::Settings;
use crate::wire::{self, Config, Telemetry};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub seq: u64,
    pub data: Vec<u8>,
}

/// State that belongs to the process, not to a phone: set once, never cleared on disconnect.
#[derive(Default)]
pub struct AppState {
    /// Terminal UI active (decides whether log lines are also printed to stderr).
    pub tty: bool,
    /// Status line for the adb tunnel.
    pub adb: String,
    /// Audio delay (ms) applied to the next recording that is finished.
    pub av_offset_ms: i32,
    /// Record mode: show nothing at all while a recording runs (space stops it and brings the UI back).
    pub blank_on_record: bool,
    /// Record mode: recordings are written to the phone's storage and sent when they stop, instead of
    /// being recorded from the live stream. Only changes between recordings.
    pub store_mode: bool,
    /// Record mode: PulseAudio/PipeWire source recorded in place of the phone's mic (None = phone mic).
    pub ext_mic: Option<String>,
    /// Record mode: save the extra mic as a separate .wav instead of using it in the video file.
    pub ext_mic_wav: bool,
    /// Running capture for `ext_mic`.
    pub ext_monitor: Option<record::ExtMonitor>,
    /// Phone slots that record mode has already asked for the studio profile.
    pub studio_requested: std::collections::HashSet<usize>,
    /// Profile last asked of the phone in each slot, until its reconnect shows whether it took.
    pub profile_requested: std::collections::HashMap<usize, crate::profile::Profile>,
    /// Recent log lines, oldest first.
    pub lines: VecDeque<String>,
}

/// Measurements one phone's pipeline threads produce and the UI reads on its 40ms tick. The three levels are
/// f32 bit patterns in atomics, so the audio and video threads never hold a lock the UI waits behind.
#[derive(Default)]
pub struct Metrics {
    /// Peak audio level (0..1) since the UI last read it.
    level: AtomicU32,
    /// Video packets per second.
    video_fps: AtomicU32,
    /// Measured video bitrate in Mbit/s.
    video_mbps: AtomicU32,
    /// Latest preview frame.
    frame: Mutex<Option<Arc<Frame>>>,
    /// Other processes that have the video device open.
    users: Mutex<Vec<String>>,
    /// PIDs of our own ffmpeg children (excluded when looking for other users).
    own_pids: Mutex<Vec<u32>>,
}

impl Metrics {
    /// Raises the peak audio level (0..=1). Non-negative f32 bit patterns order like the values, so
    /// an integer max is also a float max.
    pub fn push_audio_peak(&self, peak: f32) {
        self.level.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }

    /// The highest level since this was last called, then zero.
    pub fn take_audio_peak(&self) -> f32 {
        f32::from_bits(self.level.swap(0, Ordering::Relaxed))
    }

    pub fn video_fps(&self) -> f32 {
        f32::from_bits(self.video_fps.load(Ordering::Relaxed))
    }

    pub fn video_mbps(&self) -> f32 {
        f32::from_bits(self.video_mbps.load(Ordering::Relaxed))
    }

    pub fn set_video_stats(&self, fps: f32, mbps: f32) {
        self.video_fps.store(fps.to_bits(), Ordering::Relaxed);
        self.video_mbps.store(mbps.to_bits(), Ordering::Relaxed);
    }

    pub fn frame(&self) -> Option<Arc<Frame>> {
        self.frame.lock().unwrap().clone()
    }

    pub fn set_frame(&self, frame: Arc<Frame>) {
        *self.frame.lock().unwrap() = Some(frame);
    }

    pub fn users(&self) -> Vec<String> {
        self.users.lock().unwrap().clone()
    }

    pub fn set_users(&self, users: Vec<String>) {
        *self.users.lock().unwrap() = users;
    }

    pub fn own_pids(&self) -> Vec<u32> {
        self.own_pids.lock().unwrap().clone()
    }

    pub fn set_own_pids(&self, pids: Vec<u32>) {
        *self.own_pids.lock().unwrap() = pids;
    }

}

/// What the UI asks the pipeline to do. Sent on a channel rather than written into shared state, so
/// the pipeline stays the single owner of the machine these commands drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiCommand {
    /// Space bar: start a recording, or stop the one that is running.
    ToggleRecord,
}

/// Recording state as published by the session thread for the UI to display. Only that thread
/// writes it; the UI only reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecStatus {
    /// The file being recorded, and when it started.
    pub recording: Option<(String, std::time::Instant)>,
    /// When space was pressed; the UI shows the rest of the countdown.
    pub armed: Option<std::time::Instant>,
}

/// Everything that exists only while a phone is connected. Teardown drops the whole struct, so a
/// finished session cannot leave values behind for the next one.
pub struct Session {
    /// Unique for the life of the process; what the selection and teardown refer to.
    pub id: u32,
    /// Lowest free index when the phone connected. It picks the phone's video device and virtual
    /// microphone, and is shown to the user as "phone N" (slot + 1).
    pub slot: usize,
    /// The video device this phone feeds (camera mode only).
    pub device: Option<PathBuf>,
    /// This phone's measurements.
    pub metrics: Arc<Metrics>,
    /// UI -> this phone's session thread. Bounded, and the UI only ever `try_send`s, so a pipeline
    /// that is waiting on the phone can never block the UI.
    pub tx: std::sync::mpsc::SyncSender<UiCommand>,
    /// One-line description of the stream, e.g. "720x1280@30 hevc audio=true".
    pub desc: String,
    /// Command channel to the phone; the UI and the pipeline both write through it.
    pub link: PhoneLink,
    /// Phone-side settings as last reported/sent.
    pub settings: Settings,
    /// Resolution/fps combinations the phone reports as supported.
    pub configs: Vec<Config>,
    pub telemetry: Option<Telemetry>,
    /// The phone's address when it connected over the network (not through the loopback adb tunnel).
    pub wifi_ip: Option<std::net::IpAddr>,
    /// Recording state, published by the session thread as it changes.
    pub rec: RecStatus,
    /// Percent of a stored recording received from this phone so far, while one is on its way.
    pub receiving: Option<u8>,
    /// Ticked in the UI: space starts a recording of this phone. Unticking does not stop one that
    /// is already running.
    pub record: bool,
}

impl Session {
    pub fn new(
        desc: String,
        link: PhoneLink,
        settings: Settings,
        configs: Vec<Config>,
        telemetry: Option<Telemetry>,
    ) -> Session {
        // The receiving end is dropped: the session thread replaces `tx` with its own channel.
        let (tx, _) = std::sync::mpsc::sync_channel(1);
        Session {
            id: 0,
            slot: 0,
            device: None,
            metrics: Arc::new(Metrics::default()),
            tx,
            desc,
            link,
            settings,
            configs,
            telemetry,
            wifi_ip: None,
            rec: RecStatus::default(),
            receiving: None,
            record: true,
        }
    }
}

pub struct App {
    pub args: Args,
    /// Where the video stream goes.
    pub output: Output,
    /// Where the phone's audio track goes.
    pub audio: AudioOut,
    pub stop: AtomicBool,
    /// Process-scoped state; survives disconnects.
    pub state: Mutex<AppState>,
    /// The connected phones, oldest first; empty between sessions.
    pub sessions: Mutex<Vec<Session>>,
    /// Id of the phone the UI controls. If it is not (or no longer) connected, the oldest phone is used.
    pub selected: AtomicU32,
    /// Source of session ids; ids start at 1 so 0 can mean "none selected".
    pub next_id: AtomicU32,
    /// PulseAudio modules loaded for the virtual microphones, unloaded at exit.
    pub pulse: Mutex<PulseModules>,
}

/// What a phone is called on screen and in the log.
pub fn phone_label(slot: usize) -> String {
    format!("phone {}", slot + 1)
}

impl App {
    pub fn log(&self, msg: impl AsRef<str>) {
        let mut st = self.state.lock().unwrap();
        if !st.tty {
            eprintln!("{}", msg.as_ref());
        }
        st.lines.push_back(msg.as_ref().to_string());
        while st.lines.len() > 50 {
            st.lines.pop_front();
        }
    }

    /// True when the stream is saved to files instead of fed to the virtual camera.
    pub fn record_mode(&self) -> bool {
        matches!(self.output, Output::Record { .. })
    }

    /// True when the phone's audio is used at all: the virtual microphone, or the recording file.
    pub fn mic_usable(&self) -> bool {
        self.audio != AudioOut::Off
    }

    /// Index in `sessions` of the phone the UI controls: the selected one, else the oldest.
    pub fn selected_index(&self, sessions: &[Session]) -> Option<usize> {
        let sel = self.selected.load(Ordering::Relaxed);
        sessions.iter().position(|s| s.id == sel).or(if sessions.is_empty() { None } else { Some(0) })
    }

    /// Runs `f` on the selected phone's session, or does nothing when no phone is connected.
    /// Must not be called while the sessions lock is already held.
    pub fn with_session<T>(&self, f: impl FnOnce(&mut Session) -> T) -> Option<T> {
        let mut v = self.sessions.lock().unwrap();
        let i = self.selected_index(&v)?;
        Some(f(&mut v[i]))
    }

    /// Runs `f` on the session with this id, if it is still connected.
    pub fn with_session_id<T>(&self, id: u32, f: impl FnOnce(&mut Session) -> T) -> Option<T> {
        self.sessions.lock().unwrap().iter_mut().find(|s| s.id == id).map(f)
    }

    /// True while at least one phone is connected.
    pub fn phone_connected(&self) -> bool {
        !self.sessions.lock().unwrap().is_empty()
    }

    /// Moves the selection to the next connected phone.
    pub fn select_next(&self) {
        let v = self.sessions.lock().unwrap();
        if let Some(i) = self.selected_index(&v) {
            self.selected.store(v[(i + 1) % v.len()].id, Ordering::Relaxed);
        }
    }

    /// Hands a UI command to one phone's session thread. Never blocks: the queue is short and the
    /// pipeline may be sitting in a socket read.
    pub fn send_ui_command(&self, id: u32, cmd: UiCommand) {
        if self.with_session_id(id, |s| s.tx.try_send(cmd).is_ok()) != Some(true) {
            self.log("the stream is not accepting commands right now");
        }
    }

    /// The space bar. While any phone is counting down or recording, every such phone is stopped;
    /// otherwise every phone with its record box ticked starts. Returns how many phones were told.
    pub fn toggle_recording(&self) -> usize {
        let ids: Vec<u32> = {
            let v = self.sessions.lock().unwrap();
            let active = |s: &&Session| s.rec.recording.is_some() || s.rec.armed.is_some();
            if v.iter().any(|s| active(&s)) {
                v.iter().filter(active).map(|s| s.id).collect()
            } else {
                v.iter().filter(|s| s.record).map(|s| s.id).collect()
            }
        };
        for id in &ids {
            self.send_ui_command(*id, UiCommand::ToggleRecord);
        }
        ids.len()
    }

    /// Switches between recording from the live stream and recording on the phone. Refused while a
    /// recording or its countdown is running, because the mode decides where that file is written.
    pub fn toggle_store_mode(&self) -> bool {
        if self.sessions.lock().unwrap().iter().any(|s| s.rec.recording.is_some() || s.rec.armed.is_some()) {
            self.log("stop the recording before switching between stream and store mode");
            return false;
        }
        let store = {
            let mut st = self.state.lock().unwrap();
            st.store_mode = !st.store_mode;
            st.store_mode
        };
        self.log(if store {
            "store mode: recordings go to the phone's storage and are sent when stopped (extra mic not used)"
        } else {
            "stream mode: recordings are made from the live stream"
        });
        true
    }

    /// Ticks or unticks a phone's record box.
    pub fn toggle_record_box(&self, id: u32) {
        self.with_session_id(id, |s| s.record = !s.record);
    }

    /// Writes a control change to the connected phone. Logs the reason and returns false when the
    /// command did not go out, which is what every control handler wants.
    pub fn send_to_phone(&self, cmd: &wire::Command) -> bool {
        let Some(link) = self.with_session(|s| s.link.clone()) else {
            self.log("no active session to send settings to");
            return false;
        };
        match link.send(cmd) {
            Ok(()) => true,
            Err(e) => {
                self.log(format!("sending settings failed: {e}"));
                false
            }
        }
    }

    /// Remembers that the selected phone was asked for `profile`, so its next connection can say what it did not apply.
    pub fn expect_profile(&self, profile: crate::profile::Profile) {
        if let Some(slot) = self.with_session(|s| s.slot) {
            self.state.lock().unwrap().profile_requested.insert(slot, profile);
        }
    }

    /// The phone's settings as last reported/sent, or `None` when no phone is connected.
    pub fn settings(&self) -> Option<Settings> {
        self.with_session(|s| s.settings.clone())
    }

    /// Records a settings change locally; does nothing when no phone is connected.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        self.with_session(|s| f(&mut s.settings));
    }

    /// Resolutions the phone offers; empty when no phone is connected.
    pub fn configs(&self) -> Vec<Config> {
        self.with_session(|s| s.configs.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::{App, AppState, AudioOut, Metrics, Output, Session};
    use crate::cli::Args;
    use crate::phone::PhoneLink;
    use crate::settings::Settings;
    use crate::wire::Config;
    use clap::Parser;
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::Mutex;

    fn camera() -> Output {
        Output::Camera { devices: vec![std::path::PathBuf::from("/dev/video0")] }
    }

    fn record() -> Output {
        Output::Record { dir: std::path::PathBuf::from("/tmp/junkcam") }
    }

    /// An App with fresh state and no interesting command line.
    fn test_app(output: Output, audio: AudioOut) -> App {
        App {
            args: Args::parse_from(["junkcam"]),
            output,
            audio,
            stop: AtomicBool::new(false),
            state: Mutex::new(AppState::default()),
            sessions: Mutex::new(vec![]),
            selected: AtomicU32::new(0),
            next_id: AtomicU32::new(1),
            pulse: Mutex::new(Default::default()),
        }
    }

    #[test]
    fn output_mode() {
        let app = |o: Output| test_app(o, AudioOut::Off);
        assert!(app(record()).record_mode());
        assert!(!app(camera()).record_mode());
    }

    /// A connected phone, without a real one: its `link` is only written to by `send_to_phone`.
    fn session(app: &App, settings: Settings, configs: Vec<Config>) -> u32 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let conn = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let mut s = Session::new("720x1280@30 h264 audio=true".into(), PhoneLink::new(conn), settings, configs, None);
        s.id = app.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = s.id;
        app.sessions.lock().unwrap().push(s);
        id
    }

    /// The bug this split fixes: settings used to outlive the phone that reported them, so the UI
    /// kept showing (and sending to) the previous session's values.
    #[test]
    fn session_state_dies_with_the_session() {
        let app = test_app(record(), AudioOut::File);
        // Nothing to read or change before a phone connects.
        assert!(!app.phone_connected());
        assert_eq!(app.settings(), None);
        assert!(app.configs().is_empty());
        app.update_settings(|s| s.mbps = 80);

        let st = Settings { mbps: 8, ..Default::default() };
        session(
            &app,
            st,
            vec![Config { width: 720, height: 1280, fps: 30 }, Config { width: 1080, height: 1920, fps: 30 }],
        );
        assert_eq!(app.settings().unwrap().mbps, 8);
        assert_eq!(app.configs().len(), 2);
        app.update_settings(|s| s.mbps = 15);
        assert_eq!(app.settings().unwrap().mbps, 15);

        // Teardown: one assignment, and every per-phone value is gone.
        app.sessions.lock().unwrap().clear();
        assert_eq!(app.settings(), None);
        assert!(app.configs().is_empty());
        assert!(app.with_session(|s| s.metrics.video_mbps()).is_none());
    }

    #[test]
    fn controls_follow_the_selected_phone() {
        let app = test_app(record(), AudioOut::File);
        let first = session(&app, Settings { mbps: 1, ..Default::default() }, vec![]);
        let second = session(&app, Settings { mbps: 2, ..Default::default() }, vec![]);
        assert_eq!(app.settings().unwrap().mbps, 1, "the oldest phone is used until one is selected");

        app.select_next();
        assert_eq!(app.settings().unwrap().mbps, 2);
        app.update_settings(|s| s.mbps = 9);
        assert_eq!(app.with_session_id(first, |s| s.settings.mbps), Some(1), "other phones are untouched");

        // The selected phone going away hands control back to the one that is left.
        app.sessions.lock().unwrap().retain(|s| s.id != second);
        assert_eq!(app.settings().unwrap().mbps, 1);
    }

    #[test]
    fn space_starts_ticked_phones_and_stops_whatever_is_running() {
        let app = test_app(record(), AudioOut::File);
        assert_eq!(app.toggle_recording(), 0, "nothing connected");
        let (a, b) = (session(&app, Settings::default(), vec![]), session(&app, Settings::default(), vec![]));
        app.toggle_record_box(b);
        assert_eq!(app.toggle_recording(), 1, "only the ticked phone starts");

        // Phone b is not ticked but is recording: space stops it, and does not start a.
        app.with_session_id(b, |s| s.rec.armed = Some(std::time::Instant::now()));
        let ids = app.toggle_recording();
        assert_eq!(ids, 1);
        app.with_session_id(a, |s| s.rec.armed = Some(std::time::Instant::now()));
        assert_eq!(app.toggle_recording(), 2, "every running phone is stopped together");
    }

    #[test]
    fn the_recording_mode_only_changes_between_recordings() {
        let app = test_app(record(), AudioOut::File);
        let id = session(&app, Settings::default(), vec![]);
        assert!(app.toggle_store_mode());
        assert!(app.state.lock().unwrap().store_mode);

        app.with_session_id(id, |s| s.rec.recording = Some(("(on phone)".into(), std::time::Instant::now())));
        assert!(!app.toggle_store_mode(), "the running file was started in the other mode");
        assert!(app.state.lock().unwrap().store_mode);

        app.with_session_id(id, |s| s.rec.recording = None);
        assert!(app.toggle_store_mode());
        assert!(!app.state.lock().unwrap().store_mode);
    }

    #[test]
    fn audio_peak_accumulates_until_read() {
        let m = Metrics::default();
        assert_eq!(m.take_audio_peak(), 0.0);
        m.push_audio_peak(0.25);
        m.push_audio_peak(0.1);
        m.push_audio_peak(0.5);
        assert_eq!(m.take_audio_peak(), 0.5);
        assert_eq!(m.take_audio_peak(), 0.0, "reading resets the peak");
    }
}
