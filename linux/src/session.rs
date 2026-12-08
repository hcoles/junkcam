//! Accepts the phone connection and pipes the stream through ffmpeg/pacat.

use crate::record::{self, AudioFmt, ExtWav, Packet, Recorder};
use crate::store::{self, Incoming};
use crate::wire::{self, Command as PhoneCommand, Handshake, StatePacket, TYPE_AUDIO, TYPE_FILE, TYPE_STATE, TYPE_VIDEO};
use crate::phone::PhoneLink;
use crate::profile::Profile;
use crate::pipeline::{VideoParams, VideoPipeline};
use crate::proc::ChildGuard;
use crate::pulse::sink_name;
use crate::config::{AudioOut, Output};
use crate::state::{phone_label, App, RecStatus, Session, UiCommand};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Logs a line for one phone, naming it when more than one is connected.
fn say(app: &App, slot: usize, msg: impl AsRef<str>) {
    if app.sessions.lock().unwrap().len() > 1 {
        app.log(format!("[{}] {}", phone_label(slot), msg.as_ref()));
    } else {
        app.log(msg);
    }
}

/// A running recording: written here from the live stream, or by the phone on its own storage.
enum Active {
    Local(Recorder),
    /// Carries the external microphone recorded here while the phone records the video.
    Phone(Option<ExtWav>),
}

/// Numbering of the files a phone's store-mode recordings produce. The extra microphone's .wav is
/// written when recording stops, but the phone's file only arrives later, so the wav's number is
/// queued for that file to take, keeping the two matched.
#[derive(Default)]
struct StoreFiles {
    slot: usize,
    pending: VecDeque<u32>,
    /// Number of the file now being received, put back if it has to be sent again.
    current: Option<u32>,
}

impl StoreFiles {
    /// Gives back the number of a file that will be sent again.
    fn requeue(&mut self) {
        if let Some(c) = self.current.take() {
            self.pending.push_front(c);
        }
    }
}

/// Saves the extra microphone of a store-mode recording as `<prefix>NNNN.wav`. `paired` says a
/// file from the phone is expected to follow and should get the same number.
fn stop_phone_wav(app: &Arc<App>, files: &mut StoreFiles, wav: Option<ExtWav>, finishers: &mut Vec<thread::JoinHandle<()>>, paired: bool) {
    let (Some(wav), Output::Record { dir }) = (wav, &app.output) else { return };
    let slot = files.slot;
    let prefix = record::prefix(slot);
    let mut idx = record::next_index(dir, &prefix);
    if let Some(&last) = files.pending.back().or(files.current.as_ref()) {
        idx = idx.max(last + 1);
    }
    if paired {
        files.pending.push_back(idx);
    }
    let path = dir.join(format!("{prefix}{idx:04}.wav"));
    let app = app.clone();
    finishers.push(thread::spawn(move || match wav.finish(&path) {
        None => app.log(format!("saved {}", path.display())),
        Some(w) => app.log(w),
    }));
}

/// What the UI shows as the file name while the phone holds the recording.
const ON_PHONE: &str = "(on phone)";

/// Recording state machine, owned by the session thread. The UI only sends `UiCommand::ToggleRecord`
/// and reads the published `RecStatus`; it never touches this. `T` is the live file: a `Recorder` in
/// the pipeline, `()` in the tests.
#[derive(Debug, PartialEq)]
pub enum RecState<T> {
    Idle,
    /// Space pressed: the file opens on the first keyframe once the countdown has run out.
    Armed {
        at: Instant,
    },
    Recording {
        rec: T,
        name: String,
        started: Instant,
    },
}

impl<T> RecState<T> {
    /// The space bar. Returns the next state and, when a running file was stopped, the recorder to
    /// finish off. Pressing space during the countdown cancels it.
    pub fn toggle(self, now: Instant) -> (RecState<T>, Option<T>) {
        match self {
            RecState::Recording { rec, .. } => (RecState::Idle, Some(rec)),
            RecState::Armed { .. } => (RecState::Idle, None),
            RecState::Idle => (RecState::Armed { at: now }, None),
        }
    }

    /// True while the countdown after the space bar is still running.
    pub fn counting_down(&self, now: Instant) -> bool {
        matches!(self, RecState::Armed { at } if now.duration_since(*at) < record::COUNTDOWN)
    }

    /// What the UI shows for this state.
    pub fn status(&self) -> RecStatus {
        match self {
            RecState::Idle => RecStatus::default(),
            RecState::Armed { at } => RecStatus { recording: None, armed: Some(*at) },
            RecState::Recording { name, started, .. } => {
                RecStatus { recording: Some((name.clone(), *started)), armed: None }
            }
        }
    }
}

/// Asks the phone to start recording to its own storage. A phone app that predates the feature
/// would ignore the command and never send a file, so it is refused up front.
fn start_on_phone(app: &App, link: &PhoneLink, supported: bool, now: Instant, slot: usize) -> RecState<Active> {
    if !supported {
        app.log("this phone app cannot record to its own storage: update it, or press o for stream mode");
        return RecState::Idle;
    }
    let (quiet, ext) = {
        let st = app.state.lock().unwrap();
        (st.blank_on_record, st.ext_monitor.as_ref().map(|m| m.handle(true)))
    };
    // The record mic is captured here next to the phone's own recording and kept as a separate .wav.
    let wav = match (&app.output, ext) {
        (Output::Record { dir }, Some(mic)) => {
            let raw = dir.join(format!("{}store.extaudio.part", record::prefix(slot)));
            match ExtWav::start(&mic, raw) {
                Ok(w) => Some(w),
                Err(e) => {
                    app.log(format!("cannot record the extra microphone: {e}"));
                    None
                }
            }
        }
        _ => None,
    };
    match link.send(&PhoneCommand { store: Some(true), quiet: Some(quiet), ..Default::default() }) {
        Ok(()) => {
            app.log(if quiet {
                "recording on the phone, preview paused while the screen is blank (space to stop; the file is sent then)"
            } else {
                "recording on the phone (space to stop; the file is sent then)"
            });
            RecState::Recording { rec: Active::Phone(wav), name: ON_PHONE.to_string(), started: now }
        }
        Err(e) => {
            app.log(format!("could not tell the phone to record: {e}"));
            if let (Some(w), Output::Record { dir }) = (wav, &app.output) {
                let prefix = record::prefix(slot);
                w.finish(&dir.join(format!("{prefix}{:04}.wav", record::next_index(dir, &prefix))));
            }
            RecState::Idle
        }
    }
}

/// Hands the recording state to the UI. Called whenever the state changes, not per packet.
fn publish(app: &App, id: u32, rec: &RecState<Active>) {
    let status = rec.status();
    app.with_session_id(id, |s| s.rec = status);
}

/// Runs every UI command queued since the last pass. Also called while waiting for data, so the
/// space bar works even when the phone has stopped sending frames.
#[allow(clippy::too_many_arguments)]
fn drain_commands(
    app: &Arc<App>,
    id: u32,
    rx: &Receiver<UiCommand>,
    rec: &mut RecState<Active>,
    finishers: &mut Vec<thread::JoinHandle<()>>,
    link: &PhoneLink,
    files: &mut StoreFiles,
    clock_known: bool,
) {
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            // Starting waits for the phone's clock check, which decides how the file is synced.
            UiCommand::ToggleRecord if !clock_known && matches!(rec, RecState::Idle) => {
                app.log("not ready to record yet: waiting for the phone's clock check (about a second)");
            }
            UiCommand::ToggleRecord => {
                let (next, stopped) = std::mem::replace(rec, RecState::Idle).toggle(Instant::now());
                *rec = next;
                publish(app, id, rec);
                match stopped {
                    Some(Active::Local(r)) => {
                        app.log("recording stopped (space to start a new file)");
                        finishers.push(finisher(app.clone(), r));
                    }
                    Some(Active::Phone(wav)) => {
                        stop_phone_wav(app, files, wav, finishers, true);
                        match link.send(&PhoneCommand { store: Some(false), ..Default::default() }) {
                            Ok(()) => app.log("recording stopped: the phone is sending its file (space to start a new one)"),
                            Err(e) => app.log(format!("could not tell the phone to stop recording: {e}")),
                        }
                    }
                    None => {}
                }
            }
        }
    }
}

pub fn serve(app: Arc<App>, listener: TcpListener) {
    let mut threads: Vec<thread::JoinHandle<()>> = vec![];
    while !app.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((conn, _)) => {
                conn.set_nonblocking(false).ok();
                conn.set_nodelay(true).ok();
                conn.set_write_timeout(Some(Duration::from_secs(2))).ok();
                conn.set_read_timeout(Some(Duration::from_millis(500))).ok();
                // Each phone gets its own thread, so one stalled stream never delays another.
                let app = app.clone();
                threads.retain(|t| !t.is_finished());
                threads.push(thread::spawn(move || run_session(&app, conn)));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    for t in threads {
        t.join().ok();
    }
}

/// One phone's connection from accept to teardown.
fn run_session(app: &Arc<App>, conn: TcpStream) {
    let peer = conn.peer_addr().ok().map(|a| a.ip());
    let id = app.next_id.fetch_add(1, Ordering::Relaxed);
    let mut slot = None;
    let res = session(app, id, conn, peer, &mut slot);
    // Everything from the finished session goes in one step: settings, resolutions, measurements
    // and recording state included.
    app.sessions.lock().unwrap().retain(|s| s.id != id);
    let slot = slot.unwrap_or(0);
    match &res {
        Ok(()) => {}
        Err(e) if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => say(app, slot, "phone disconnected"),
        Err(e) => say(app, slot, format!("session error: {e}")),
    }
}

/// What we have already warned about, so each condition is logged once when it starts (and again if it clears and returns).
#[derive(Default)]
struct Warned {
    thermal: i32,
    battery_low: bool,
    hot: bool,
}

fn thermal_name(t: i32) -> &'static str {
    match t {
        1 => "light",
        2 => "moderate",
        3 => "severe",
        4 => "critical",
        5 => "emergency",
        6 => "shutdown",
        _ => "none",
    }
}

fn warn_telemetry(app: &App, slot: usize, t: &crate::wire::Telemetry, w: &mut Warned) {
    // Throttling starts around "moderate"; the phone may then drop frames or lower its clocks.
    if t.thermal != w.thermal && (t.thermal >= 2 || w.thermal >= 2) {
        if t.thermal >= 2 {
            say(app, slot, format!(
                "phone thermal status {}: it may throttle and drop frames - lower the resolution/bitrate or cool the phone",
                thermal_name(t.thermal)
            ));
        } else {
            say(app, slot, "phone thermal status back to normal");
        }
    }
    w.thermal = t.thermal;
    let hot = t.temp_c.is_some_and(|c| c >= 42.0);
    if hot && !w.hot {
        say(app, slot, format!("phone battery is hot ({:.1}°C)", t.temp_c.unwrap_or(0.0)));
    }
    w.hot = hot;
    let low = t.battery >= 0 && t.battery <= 15 && !t.charging;
    if low && !w.battery_low {
        say(app, slot, format!("phone battery low ({}%) and not charging", t.battery));
    }
    w.battery_low = low;
}

fn finisher(app: Arc<App>, r: Recorder) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let path = r.path.display().to_string();
        let offset = app.state.lock().unwrap().av_offset_ms;
        match r.finish(offset) {
            Ok(warnings) => {
                app.log(format!("saved {path}"));
                for w in warnings {
                    app.log(w);
                }
            }
            Err(e) => app.log(format!("{path}: {e}")),
        }
    })
}

/// Takes in one `TYPE_FILE` packet of a recording the phone made on its own storage. An intact file
/// is acknowledged so the phone can delete it, then remuxed in the background.
fn receive_file(
    app: &Arc<App>,
    id: u32,
    link: &PhoneLink,
    payload: &[u8],
    incoming: &mut Option<Incoming>,
    files: &mut StoreFiles,
    finishers: &mut Vec<thread::JoinHandle<()>>,
) {
    let Output::Record { dir } = &app.output else { return };
    let Some((&part, body)) = payload.split_first() else { return };
    match part {
        wire::FILE_BEGIN => {
            if let Some(old) = incoming.take() {
                old.discard();
                files.requeue();
            }
            let slot = files.slot;
            let prefix = record::prefix(slot);
            let idx = files.pending.pop_front().unwrap_or_else(|| record::next_index(dir, &prefix));
            let path = dir.join(format!("{prefix}{idx:04}.{}", store::EXT));
            match Incoming::begin(path, body) {
                Ok(i) => {
                    say(app, files.slot, "receiving the recording from the phone");
                    files.current = Some(idx);
                    *incoming = Some(i);
                }
                Err(e) => {
                    files.pending.push_front(idx);
                    say(app, files.slot, format!("cannot receive the phone's recording: {e}"));
                }
            }
        }
        wire::FILE_CHUNK => {
            let Some(i) = incoming else { return };
            if let Err(e) = i.chunk(body) {
                say(app, files.slot, format!("receiving the phone's recording failed: {e} (it stays on the phone)"));
                incoming.take().map(Incoming::discard);
                files.requeue();
                app.with_session_id(id, |s| s.receiving = None);
            } else {
                let pct = i.percent();
                app.with_session_id(id, |s| {
                    if s.receiving != Some(pct) {
                        s.receiving = Some(pct);
                    }
                });
            }
        }
        wire::FILE_END => {
            let Some(i) = incoming.take() else { return };
            app.with_session_id(id, |s| s.receiving = None);
            let name = i.name.clone();
            match i.finish(body) {
                Ok(src) => {
                    files.current = None;
                    let ack = PhoneCommand { file_ack: Some(name), ..Default::default() };
                    if let Err(e) = link.send(&ack) {
                        say(app, files.slot, format!("could not acknowledge the recording: {e} (the phone will send it again)"));
                    }
                    finishers.push(remuxer(app.clone(), src));
                }
                Err(why) => {
                    files.requeue();
                    say(app, files.slot, format!("the phone's recording arrived damaged ({why}); asking for it again"));
                    if let Err(e) = link.send(&PhoneCommand { file_reject: Some(name), ..Default::default() }) {
                        say(app, files.slot, format!("could not ask the phone to resend: {e}"));
                    }
                }
            }
        }
        _ => {}
    }
}

/// Turns a received recording into the MKV, keeping the received file if that fails.
fn remuxer(app: Arc<App>, src: std::path::PathBuf) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let dst = src.with_extension("mkv");
        let offset = app.state.lock().unwrap().av_offset_ms;
        match store::replay(&src, dst.clone(), offset) {
            Ok(warnings) => {
                app.log(format!("saved {}", dst.display()));
                for w in warnings {
                    app.log(w);
                }
            }
            Err(e) => app.log(format!("{}: {e} (the received file was kept as {})", dst.display(), src.display())),
        }
    })
}

fn read_full(conn: &mut TcpStream, buf: &mut [u8], app: &App, on_wait: &mut dyn FnMut()) -> io::Result<()> {
    let mut got = 0;
    let mut last = Instant::now();
    while got < buf.len() {
        if app.stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match conn.read(&mut buf[got..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                got += n;
                last = Instant::now();
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                on_wait();
                if last.elapsed() > IDLE_TIMEOUT {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Runs one phone's session until it ends. `slot_out` receives the phone's slot as soon as it has one,
/// so the caller can name the phone in the message about how the session ended.
fn session(app: &Arc<App>, id: u32, mut conn: TcpStream, peer: Option<std::net::IpAddr>, slot_out: &mut Option<usize>) -> io::Result<()> {
    let mut head = [0u8; 9];
    read_full(&mut conn, &mut head, app, &mut || {})?;
    if &head[..4] != wire::MAGIC || head[4] != wire::VERSION {
        let hint = if &head[..4] == b"CNXN" { " (that is the adb server probing, not a phone; harmless)" } else { "" };
        let msg = format!(
            "bad handshake: got magic {:02x?} version {} (expected {:02x?} version {}){hint}",
            &head[..4],
            head[4],
            wire::MAGIC,
            wire::VERSION
        );
        return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
    }
    let n = u32::from_be_bytes(head[5..9].try_into().unwrap()) as usize;
    if n > wire::MAX_HEADER_JSON {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad header"));
    }
    let mut json = vec![0u8; n];
    read_full(&mut conn, &mut json, app, &mut || {})?;
    let hs: Handshake = serde_json::from_slice(&json).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let (w, h, fps) = (hs.width, hs.height, hs.fps);
    let rot = hs.rotation;
    let mirror = hs.mirror;
    let codec = if hs.hevc() { "hevc" } else { "h264" };
    let want_audio = hs.audio && app.audio != AudioOut::Off;
    let (ow, oh) = if rot == 90 || rot == 270 { (h, w) } else { (w, h) };
    let pw = app.args.preview_width.max(16) & !1;
    let ph = ((pw as u64 * oh as u64 / ow.max(1) as u64) as u32).max(2) & !1;

    let configs = hs.configs();
    let settings = hs.settings(want_audio);
    let desc = format!("{ow}x{oh}@{fps} {codec} audio={want_audio}");
    let studio = Profile::detect(&settings, &configs) == Some(Profile::Studio);
    let app_settings = settings.clone();
    let studio_cmd = Profile::Studio.command(&settings, &configs);
    let wifi_ip = peer.filter(|ip| !ip.is_loopback());
    let mut sess = Session::new(desc.clone(), PhoneLink::new(conn.try_clone()?), settings, configs.clone(), None);
    sess.id = id;
    sess.wifi_ip = wifi_ip;
    let metrics = sess.metrics.clone();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel::<UiCommand>(8);
    sess.tx = cmd_tx;
    let link = sess.link.clone();
    // The lowest free slot decides this phone's video device and microphone. Claiming it and
    // publishing the session is one step, so two phones connecting together cannot share a slot.
    let (slot, device) = {
        let mut v = app.sessions.lock().unwrap();
        let slot = (0..).find(|s| !v.iter().any(|x| x.slot == *s)).unwrap();
        let device = match &app.output {
            Output::Camera { devices } => match devices.get(slot) {
                Some(d) => Some(d.clone()),
                None => {
                    return Err(io::Error::other(format!(
                        "no free video device for another phone ({} configured); add v4l2loopback devices and pass them with -d",
                        devices.len()
                    )));
                }
            },
            Output::Record { .. } => None,
        };
        sess.slot = slot;
        sess.device = device.clone();
        v.push(sess);
        (slot, device)
    };
    *slot_out = Some(slot);
    // The first phone to connect is the one the UI controls until the user picks another.
    let _ = app.selected.compare_exchange(0, id, Ordering::Relaxed, Ordering::Relaxed);
    conn.write_all(b"K")?;
    say(app, slot, format!("phone connected: {desc}"));
    if let Some(d) = &device {
        say(app, slot, format!("feeding {}", d.display()));
    }
    if !configs.is_empty() {
        say(app, slot, format!("phone supports {} resolution/fps combination(s)", configs.len()));
    }
    let requested = app.state.lock().unwrap().profile_requested.remove(&slot);
    if let Some(p) = requested {
        let short = p.shortfalls(&app_settings, &configs);
        if !short.is_empty() {
            say(app, slot, format!("{} was not fully applied: {}", p.label(), short.join(", ")));
        }
    }
    // Record mode defaults to the studio profile; the phone restarts the stream and reconnects.
    if app.record_mode() {
        let ask = {
            let mut st = app.state.lock().unwrap();
            !studio && st.studio_requested.insert(slot)
        };
        if ask {
            say(app, slot, "record mode: switching phone to studio profile");
            app.state.lock().unwrap().profile_requested.insert(slot, Profile::Studio);
            if let Err(e) = link.send(&studio_cmd) {
                say(app, slot, format!("sending settings failed: {e}"));
            }
        }
    }
    let conn = Arc::new(Mutex::new(conn));

    let video = VideoPipeline::start(
        app,
        &VideoParams {
            codec,
            fps,
            rotation: rot,
            mirror,
            vf: &app.args.vf,
            preview: (pw, ph),
            preview_fps: app.args.preview_fps,
        },
        device.as_deref(),
        metrics.clone(),
    )?;

    let mut audio = None;
    if want_audio && app.audio == AudioOut::VirtualMic {
        let mic = app.pulse.lock().unwrap().setup_mic(slot);
        if let Err(e) = &mic {
            say(app, slot, format!("virtual microphone unavailable: {e}"));
        }
        audio = mic.ok().and_then(|()| Command::new("pacat")
            .args(["--playback", &format!("--device={}", sink_name(slot)), "--raw", "--format=s16le"])
            .arg(format!("--rate={}", hs.sample_rate))
            .arg(format!("--channels={}", hs.channels))
            .args(["--latency-msec=100", "--client-name=junkcam"])
            .stdin(Stdio::piped())
            .spawn()
            .ok()
            .map(ChildGuard::new));
    }
    let mut ain = audio.as_mut().and_then(|a| a.child_mut().stdin.take());
    let mut pids = vec![video.pid()];
    pids.extend(audio.as_ref().map(|a| a.id()));
    metrics.set_own_pids(pids);

    let mut rec: RecState<Active> = RecState::Idle;
    let mut incoming: Option<Incoming> = None;
    let mut files = StoreFiles { slot, ..Default::default() };
    let mut rec_params: Packet = Arc::new(vec![]);
    let mut finishers: Vec<thread::JoinHandle<()>> = vec![];
    // None until the phone has checked its clocks; recording cannot start before that.
    let mut clock_sync: Option<bool> = None;

    let result = (|| -> io::Result<()> {
        let mut count = 0u32;
        let mut last = Instant::now();
        let mut vbytes = 0usize;
        let mut warned = Warned::default();
        loop {
            drain_commands(app, id, &cmd_rx, &mut rec, &mut finishers, &link, &mut files, clock_sync.is_some());
            let mut ph_buf = [0u8; 13];
            {
                let mut stream = conn.lock().unwrap();
                read_full(&mut stream, &mut ph_buf, app, &mut || drain_commands(app, id, &cmd_rx, &mut rec, &mut finishers, &link, &mut files, clock_sync.is_some()))?;
            }
            let ptype = ph_buf[0] & wire::TYPE_MASK;
            let pts_us = u64::from_be_bytes(ph_buf[1..9].try_into().unwrap());
            let config = ph_buf[0] & wire::FLAG_CONFIG != 0;
            let keyframe = ph_buf[0] & wire::FLAG_KEYFRAME != 0;
            let len = u32::from_be_bytes(ph_buf[9..13].try_into().unwrap()) as usize;
            if len > wire::MAX_PACKET {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized packet"));
            }
            let mut buf = vec![0u8; len];
            {
                let mut stream = conn.lock().unwrap();
                read_full(&mut stream, &mut buf, app, &mut || drain_commands(app, id, &cmd_rx, &mut rec, &mut finishers, &link, &mut files, clock_sync.is_some()))?;
            }
            let payload: Packet = Arc::new(buf);
            match ptype {
                TYPE_VIDEO => {
                    video.send(payload.clone())?;
                    count += 1;
                    vbytes += payload.len();
                    if let Output::Record { dir } = &app.output {
                        if config {
                            rec_params = payload.clone();
                        }
                        // New files always begin on a keyframe, preceded by the codec parameter sets.
                        let now = Instant::now();
                        // On the phone the file starts at the keyframe it forces, so nothing waits for one here.
                        let store_mode = app.state.lock().unwrap().store_mode;
                        if (keyframe || store_mode) && matches!(rec, RecState::Armed { .. }) && !rec.counting_down(now) {
                            rec = if store_mode {
                                start_on_phone(app, &link, hs.store_ok, now, slot)
                            } else {
                                let prefix = record::prefix(slot);
                                let path = record::file_path(dir, &prefix, record::next_index(dir, &prefix));
                                let afmt = want_audio.then_some(AudioFmt { rate: hs.sample_rate, channels: hs.channels });
                                let ext = {
                                    let st = app.state.lock().unwrap();
                                    st.ext_monitor.as_ref().map(|m| m.handle(st.ext_mic_wav))
                                };
                                match Recorder::start(path.clone(), codec, fps, afmt, ext, clock_sync == Some(true)) {
                                    Ok(mut r) => {
                                        // Repeating parameter sets already inside the keyframe is harmless.
                                        r.video(rec_params.clone(), false, pts_us);
                                        let name = path.display().to_string();
                                        app.log(format!("recording to {name}"));
                                        RecState::Recording { rec: Active::Local(r), name, started: now }
                                    }
                                    Err(e) => {
                                        app.log(format!("cannot start recording: {e}"));
                                        RecState::Idle
                                    }
                                }
                            };
                            publish(app, id, &rec);
                        }
                        if let RecState::Recording { rec: Active::Local(r), .. } = &mut rec
                            && !r.video(payload.clone(), !config, pts_us)
                        {
                            match r.write_error() {
                                // A disk that stopped accepting data says so; anything else is the phone's stream stopping.
                                Some(e) => app.log(format!("recording stopped: {e} (press space to start a new file)")),
                                None => app.log("recorder stopped unexpectedly (press space to start a new file)"),
                            }
                            rec = RecState::Idle;
                            publish(app, id, &rec);
                        }
                    }
                }
                TYPE_AUDIO => {
                    let peak = payload
                        .as_chunks::<2>().0.iter()
                        .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
                        .max()
                        .unwrap_or(0);
                    metrics.push_audio_peak(peak as f32 / 32768.0);
                    if let RecState::Recording { rec: Active::Local(r), .. } = &mut rec {
                        r.audio(payload.clone(), pts_us);
                    }
                    if let Some(a) = ain.as_mut()
                        && a.write_all(&payload).is_err()
                    {
                        ain = None;
                    }
                }
                TYPE_FILE => receive_file(app, id, &link, &payload, &mut incoming, &mut files, &mut finishers),
                TYPE_STATE => {
                    if let Ok(p) = serde_json::from_slice::<StatePacket>(&payload) {
                        if let Some(r) = p.store
                            && r.state == "error"
                            && matches!(rec, RecState::Recording { rec: Active::Phone(_), .. })
                        {
                            say(app, slot, format!("recording on the phone failed: {}", r.error.as_deref().unwrap_or("unknown error")));
                            if let RecState::Recording { rec: Active::Phone(wav), .. } = std::mem::replace(&mut rec, RecState::Idle) {
                                stop_phone_wav(app, &mut files, wav, &mut finishers, false);
                            }
                            publish(app, id, &rec);
                        }
                        if let Some(c) = p.clock_sync {
                            clock_sync = Some(c);
                            app.log(if c { "phone clocks agree: recordings sync by timestamp" } else { "phone clocks differ: recordings sync by arrival time" });
                        }
                        if let Some(hs) = p.settings {
                            app.with_session_id(id, |s| {
                                s.settings = hs.settings(want_audio);
                                s.configs = hs.configs();
                            });
                            // A profile that needed no restart is judged here instead of at a reconnect.
                            let requested = app.state.lock().unwrap().profile_requested.remove(&slot);
                            if let Some(want) = requested {
                                let short = want.shortfalls(&hs.settings(want_audio), &hs.configs());
                                if !short.is_empty() {
                                    say(app, slot, format!("{} was not fully applied: {}", want.label(), short.join(", ")));
                                }
                            }
                        }
                        if let Some(f) = p.focus {
                            app.with_session_id(id, |s| s.settings.focus.value = f);
                        }
                        if let Some(t) = p.telemetry {
                            warn_telemetry(app, slot, &t, &mut warned);
                            app.with_session_id(id, |s| s.telemetry = Some(t));
                        }
                        if let Some(e) = p.exposure {
                            app.with_session_id(id, |s| {
                                s.settings.iso.value = e.iso;
                                s.settings.shutter_us.value = e.shutter_us;
                            });
                        }
                        if let Some(i) = p.lowlight_info {
                            say(app, slot, format!("low light applied: {i}"));
                        }
                    }
                }
                _ => {}
            }
            let el = last.elapsed();
            if el >= Duration::from_secs(1) {
                let secs = el.as_secs_f32();
                metrics.set_video_stats(count as f32 / secs, vbytes as f32 * 8.0 / 1e6 / secs);
                count = 0;
                vbytes = 0;
                last = Instant::now();
            }
        }
    })();

    // A recording on the phone carries on without us: its file is sent the next time the phone connects.
    match rec {
        RecState::Recording { rec: Active::Local(r), .. } => finishers.push(finisher(app.clone(), r)),
        RecState::Recording { rec: Active::Phone(wav), .. } => stop_phone_wav(app, &mut files, wav, &mut finishers, false),
        _ => {}
    }
    if let Some(i) = incoming {
        i.discard();
    }
    for f in finishers {
        f.join().ok();
    }
    drop(video);
    drop(ain);
    drop(audio);
    result
}

#[cfg(test)]
mod tests {
    use super::RecState;
    use crate::state::RecStatus;
    use std::time::{Duration, Instant};

    fn recording(at: Instant) -> RecState<()> {
        RecState::Recording { rec: (), name: "phone1_recording_0001.mkv".into(), started: at }
    }

    /// `()` stands in for the live file, so the machine can be tested without ffmpeg.
    #[test]
    fn space_arms_then_cancels() {
        let now = Instant::now();
        let (s, stopped) = RecState::<()>::Idle.toggle(now);
        assert!(stopped.is_none(), "arming writes nothing");
        assert!(matches!(s, RecState::Armed { at } if at == now));

        // A second press during the countdown cancels it before a file is ever opened.
        let (s, stopped) = s.toggle(now + Duration::from_secs(1));
        assert!(stopped.is_none());
        assert_eq!(s, RecState::Idle);
    }

    #[test]
    fn space_stops_a_running_recording_and_hands_over_the_file() {
        let now = Instant::now();
        let (s, stopped) = recording(now).toggle(now + Duration::from_secs(30));
        assert_eq!(stopped, Some(()), "the live recorder must be finished off, not dropped");
        assert_eq!(s, RecState::Idle);
    }

    #[test]
    fn only_an_armed_state_can_start_a_file() {
        let at = Instant::now();
        let armed = RecState::<()>::Armed { at };
        assert!(armed.counting_down(at + crate::record::COUNTDOWN - Duration::from_millis(1)));
        assert!(!armed.counting_down(at + crate::record::COUNTDOWN));
        assert!(!RecState::<()>::Idle.counting_down(at + crate::record::COUNTDOWN));
        assert!(!recording(at).counting_down(at + crate::record::COUNTDOWN));
    }

    #[test]
    fn status_shows_the_file_or_the_countdown() {
        let now = Instant::now();
        assert_eq!(RecStatus::default(), RecState::<()>::Idle.status());
        assert_eq!(RecStatus { recording: None, armed: Some(now) }, RecState::<()>::Armed { at: now }.status());
        assert_eq!(
            RecStatus { recording: Some(("phone1_recording_0001.mkv".into(), now)), armed: None },
            recording(now).status()
        );
    }
}
