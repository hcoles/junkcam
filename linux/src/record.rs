//! Record mode: remuxes the phone's encoded video (no re-encode) and PCM audio (as FLAC) to numbered MKV files.
//!
//! The raw streams are spooled to `.part` files and muxed when the recording stops, so the video frame rate
//! can be set from what the phone actually delivered; a nominal rate drifts against the audio otherwise.

use crate::error::{Error, Failed};
use crate::proc::{pump_lines, run};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Pause between pressing space and recording starting.
pub const COUNTDOWN: std::time::Duration = std::time::Duration::from_secs(3);

/// File name prefix for a phone slot: `phone1_recording_`, `phone2_recording_`, ... Each phone
/// numbers its own files.
pub fn prefix(slot: usize) -> String {
    format!("phone{}_recording_", slot + 1)
}

/// Next unused sequence number in `dir` (one past the highest existing `<prefix>NNNN.*`).
pub fn next_index(dir: &Path, prefix: &str) -> u32 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let rest = name.strip_prefix(prefix)?;
            rest.split('.').next()?.parse::<u32>().ok()
        })
        .max()
        .map_or(1, |m| m + 1)
}

pub fn file_path(dir: &Path, prefix: &str, index: u32) -> PathBuf {
    dir.join(format!("{prefix}{index:04}.mkv"))
}

pub struct AudioFmt {
    pub rate: u32,
    pub channels: u32,
}

/// A received packet, shared between the ffmpeg pipe and the recorder without copying.
pub type Packet = Arc<Vec<u8>>;

struct Spool {
    tx: Option<SyncSender<Packet>>,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
    /// Set by the writer thread when the disk stops accepting data, so the recording can say so.
    failed: Arc<Mutex<Option<io::Error>>>,
}

impl Spool {
    fn new(path: PathBuf) -> Result<Self, Error> {
        let mut file = BufWriter::with_capacity(1 << 20, File::create(&path).map_err(|e| Error::io(format!("creating {}", path.display()), e))?);
        let (tx, rx) = sync_channel::<Packet>(1024);
        let failed = Arc::new(Mutex::new(None));
        let f = failed.clone();
        let path2 = path.clone();
        let thread = thread::spawn(move || {
            for p in rx {
                if let Err(e) = file.write_all(&p) {
                    *f.lock().unwrap() = Some(io::Error::new(e.kind(), format!("{}: {e}", path2.display())));
                    break;
                }
            }
            file.flush().ok();
        });
        Ok(Spool { tx: Some(tx), thread: Some(thread), path, failed })
    }

    fn send(&self, data: Packet) -> bool {
        self.tx.as_ref().is_some_and(|t| t.send(data).is_ok())
    }

    fn close(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            t.join().ok();
        }
    }
}

/// Handle given to a recording for the extra microphone; audio is spooled while it is attached.
#[derive(Clone)]
pub struct ExtMic {
    tap: Tap,
    /// Write a separate .wav next to the video instead of using the audio in the video file.
    pub wav: bool,
}

const EXT_RATE: u32 = 48000;

type Tap = Arc<Mutex<Option<Spool>>>;

/// Captures an extra microphone (PulseAudio/PipeWire source) with ffmpeg for as long as it is selected,
/// so its level can be shown continuously and a recording only has to attach to the running stream.
pub struct ExtMonitor {
    child: Child,
    tap: Tap,
    /// Peak sample (0..32768) since last read.
    level: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
    errlog: Option<JoinHandle<()>>,
}

impl ExtMonitor {
    pub fn start(source: &str) -> Result<Self, Error> {
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "pulse", "-i", source])
            .args(["-f", "s16le", "-ar", &EXT_RATE.to_string(), "-ac", "1", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Own process group, so a terminal Ctrl-C doesn't reach ffmpeg and make it complain about a broken pipe.
            .process_group(0)
            .spawn()
            .map_err(|e| Error::io(format!("capturing {source}"), e))?;
        let mut out = child.stdout.take().expect("piped stdout");
        // ffmpeg exits straight away when the source is not there. Keeping its stderr and waiting
        // briefly turns that into an error with the reason in it, instead of a meter that never moves.
        let kept = Arc::new(Mutex::new(String::new()));
        let k = kept.clone();
        let errlog = pump_lines(child.stderr.take().expect("piped stderr"), move |line| {
            let mut b = k.lock().unwrap();
            if !b.is_empty() {
                b.push('\n');
            }
            b.push_str(line);
        });
        thread::sleep(Duration::from_millis(200));
        match child.try_wait() {
            Ok(Some(status)) => {
                errlog.join().ok();
                let detail = std::mem::take(&mut *kept.lock().unwrap());
                return Err(Error::Child(Failed {
                    program: "ffmpeg".into(),
                    status: status.to_string(),
                    detail: if detail.is_empty() { "(no output)".into() } else { detail },
                }));
            }
            Ok(None) => {}
            Err(e) => {
                child.kill().ok();
                child.wait().ok();
                errlog.join().ok();
                return Err(Error::io(format!("capturing {source}"), e));
            }
        }
        let tap: Tap = Arc::new(Mutex::new(None));
        let t = tap.clone();
        let level = Arc::new(AtomicU32::new(0));
        let lv = level.clone();
        let thread = thread::spawn(move || {
            let mut buf = vec![0u8; 9600];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let peak = buf[..n].as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs()).max().unwrap_or(0);
                lv.fetch_max(peak as u32, Ordering::Relaxed);
                if let Some(sp) = t.lock().unwrap().as_ref() {
                    sp.send(Arc::new(buf[..n].to_vec()));
                }
            }
        });
        Ok(ExtMonitor { child, tap, level, thread: Some(thread), errlog: Some(errlog) })
    }

    /// Peak level (0..1) since the previous call.
    pub fn take_level(&self) -> f32 {
        self.level.swap(0, Ordering::Relaxed) as f32 / 32768.0
    }

    pub fn handle(&self, wav: bool) -> ExtMic {
        ExtMic { tap: self.tap.clone(), wav }
    }
}

impl Drop for ExtMonitor {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
        if let Some(t) = self.thread.take() {
            t.join().ok();
        }
        if let Some(t) = self.errlog.take() {
            t.join().ok();
        }
    }
}

/// Converts spooled raw external-mic audio to a .wav, deleting the raw file on success.
fn raw_to_wav(raw: &Path, wav: &Path) -> Option<String> {
    let (raw_s, wav_s) = (raw.display().to_string(), wav.display().to_string());
    let rate = EXT_RATE.to_string();
    let mut a = vec!["-hide_banner", "-loglevel", "warning", "-nostdin", "-y", "-f", "s16le"];
    a.extend(["-ar", &rate, "-ac", "1", "-i", &raw_s, "-c:a", "pcm_s16le", &wav_s]);
    match run("ffmpeg", &a) {
        Ok(_) => {
            let mut w = vec![];
            rm(raw, &mut w);
            w.pop()
        }
        Err(e) => Some(format!("wav conversion failed ({e}); raw audio kept as {raw_s}")),
    }
}

/// The external microphone recorded alongside a recording the phone makes on its own storage.
/// It always ends up as a separate .wav, since the video only arrives later.
pub struct ExtWav {
    cap: ExtCapture,
}

impl ExtWav {
    pub fn start(mic: &ExtMic, raw: PathBuf) -> Result<Self, Error> {
        *mic.tap.lock().unwrap() = Some(Spool::new(raw.clone())?);
        Ok(ExtWav { cap: ExtCapture { tap: mic.tap.clone(), path: raw, wav: true } })
    }

    /// Stops capturing and writes the audio to `wav`. Returns a warning if that failed.
    pub fn finish(mut self, wav: &Path) -> Option<String> {
        self.cap.stop();
        raw_to_wav(&self.cap.path, wav)
    }
}

struct ExtCapture {
    tap: Tap,
    path: PathBuf,
    wav: bool,
}

impl ExtCapture {
    /// Detaches from the live stream and flushes the spooled audio.
    fn stop(&mut self) {
        let sp = self.tap.lock().unwrap().take();
        if let Some(mut sp) = sp {
            sp.close();
        }
    }
}

pub struct Recorder {
    pub path: PathBuf,
    ext: Option<ExtCapture>,
    codec: String,
    nominal_fps: u32,
    audio_fmt: Option<AudioFmt>,
    video: Spool,
    audio: Option<Spool>,
    frames: u64,
    first: Option<Instant>,
    last: Option<Instant>,
    /// The phone stamps video and audio from one clock, so packet pts can replace arrival times.
    phone_clock: bool,
    /// Packets are replayed from a file, so arrival times mean nothing and the length comes from pts.
    replay: bool,
    first_video_pts: Option<u64>,
    last_video_pts: Option<u64>,
    first_audio_pts: Option<u64>,
}

impl Recorder {
    pub fn start(path: PathBuf, codec: &str, fps: u32, audio: Option<AudioFmt>, ext_mic: Option<ExtMic>, phone_clock: bool) -> Result<Self, Error> {
        let part = |kind: &str| path.with_extension(format!("{kind}.part"));
        let video = Spool::new(part("video"))?;
        let ext = match ext_mic {
            Some(m) => {
                let ext_path = part("extaudio");
                *m.tap.lock().unwrap() = Some(Spool::new(ext_path.clone())?);
                Some(ExtCapture { tap: m.tap.clone(), path: ext_path, wav: m.wav })
            }
            None => None,
        };
        // An external mic replacing the video's audio makes the phone's audio unnecessary.
        let replaced = ext.as_ref().is_some_and(|e| !e.wav);
        let audio = if replaced { None } else { audio };
        let audio_spool = match &audio {
            Some(_) => Some(Spool::new(part("audio"))?),
            None => None,
        };
        Ok(Recorder {
            ext,
            path,
            codec: codec.to_string(),
            nominal_fps: fps,
            audio_fmt: audio,
            video,
            audio: audio_spool,
            frames: 0,
            first: None,
            last: None,
            phone_clock,
            replay: false,
            first_video_pts: None,
            last_video_pts: None,
            first_audio_pts: None,
        })
    }

    /// For packets read back from a file rather than received live.
    pub fn use_pts_for_duration(&mut self) {
        self.replay = true;
    }

    /// Returns false if the video can no longer be written.
    pub fn video(&mut self, data: Packet, is_frame: bool, pts_us: u64) -> bool {
        if is_frame {
            let now = Instant::now();
            self.first.get_or_insert(now);
            self.last = Some(now);
            self.first_video_pts.get_or_insert(pts_us);
            self.last_video_pts = Some(pts_us);
            self.frames += 1;
        }
        self.video.send(data)
    }

    pub fn audio(&mut self, data: Packet, pts_us: u64) {
        if let Some(a) = &self.audio {
            self.first_audio_pts.get_or_insert(pts_us);
            a.send(data);
        }
    }

    /// Seconds between the first and last recorded frame: by the phone's timestamps when it
    /// vouched for its clock (immune to network and scheduling jitter), else by arrival time.
    fn delivered_secs(&self) -> Option<f64> {
        if (self.phone_clock || self.replay)
            && let (Some(a), Some(b)) = (self.first_video_pts, self.last_video_pts)
        {
            return Some(b.saturating_sub(a) as f64 / 1e6);
        }
        Some(self.last?.duration_since(self.first?).as_secs_f64())
    }

    /// How much later the phone's audio began than its video, in ms (negative: earlier). Zero
    /// without a shared clock, where the user's offset is the only correction.
    fn clock_offset_ms(&self) -> i32 {
        match (self.phone_clock, self.first_video_pts, self.first_audio_pts) {
            (true, Some(v), Some(a)) => ((a as i64 - v as i64) / 1000) as i32,
            _ => 0,
        }
    }

    /// Why a spool stopped accepting data (disk full, permissions, file deleted). Without it a
    /// failed write is indistinguishable from every other reason a recording stops.
    pub fn write_error(&self) -> Option<String> {
        [Some(&self.video), self.audio.as_ref()]
            .into_iter()
            .flatten()
            .find_map(|s| s.failed.lock().unwrap().as_ref().map(ToString::to_string))
    }

    /// Frame rate the phone actually delivered, falling back to the nominal rate for short or implausible runs.
    fn measured_fps(&self) -> f64 {
        let nominal = self.nominal_fps.max(1) as f64;
        if let Some(secs) = self.delivered_secs()
            && self.frames >= 60
            && secs > 2.0
        {
            let fps = (self.frames - 1) as f64 / secs;
            if fps > nominal * 0.25 && fps < nominal * 1.5 {
                return fps;
            }
        }
        nominal
    }

    /// The ffmpeg command line that muxes the raw spools, built apart from the mux itself so the
    /// timing logic can be tested without ffmpeg (see `mux_command_line_*`).
    ///
    /// Raw streams carry no timestamps; the phone encodes without B-frames, so
    /// pts == dts == frame number / measured fps, which is what `setts=ts=N/{fps}/TB` synthesises.
    /// A positive `offset_ms` (first frame later than the recording started) delays the audio via
    /// `-itsoffset`; a negative one delays the video instead, so every timestamp stays >= 0.
    fn mux_args(&self, audio_in: Option<&(u32, u32, PathBuf)>, offset_ms: i32) -> Vec<String> {
        let fps = format!("{:.3}", self.measured_fps());
        let ts = |d: &str| format!("setts=ts=N/{fps}/TB{d}");
        let off = format!("{:.3}", offset_ms.unsigned_abs() as f64 / 1000.0);
        let video_delay = if offset_ms < 0 && audio_in.is_some() { format!("+{off}/TB") } else { String::new() };
        let mut args: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-nostdin", "-y"]
            .into_iter()
            .map(String::from)
            .collect();
        args.extend([
            "-framerate".into(), fps.clone(),
            "-f".into(), self.codec.clone(),
            "-i".into(), self.video.path.display().to_string(),
        ]);
        match audio_in {
            Some((rate, ch, path)) => {
                if offset_ms > 0 {
                    args.extend(["-itsoffset".into(), off]);
                }
                args.extend([
                    "-f".into(), "s16le".into(),
                    "-ar".into(), rate.to_string(),
                    "-ac".into(), ch.to_string(),
                    "-i".into(), path.display().to_string(),
                    "-map".into(), "0:v".into(), "-map".into(), "1:a".into(),
                    "-c:v".into(), "copy".into(), "-bsf:v".into(), ts(&video_delay),
                    "-c:a".into(), "flac".into(),
                ]);
            }
            None => args.extend(["-map".into(), "0:v".into(), "-c:v".into(), "copy".into(), "-bsf:v".into(), ts("")]),
        }
        args.push(self.path.display().to_string());
        args
    }

    /// Closes the spools and muxes them into the final file. `Ok` carries warnings: things that
    /// did not work but left a usable recording behind.
    pub fn finish(mut self, offset_ms: i32) -> Result<Vec<String>, Error> {
        self.video.close();
        if let Some(a) = self.audio.as_mut() {
            a.close();
        }
        if let Some(e) = self.ext.as_mut() {
            e.stop();
        }
        let mut warnings = vec![];
        // The external microphone can be kept as its own .wav instead of going into the video file.
        if let Some(raw) = self.ext.as_ref().filter(|e| e.wav).map(|e| e.path.clone()) {
            warnings.extend(raw_to_wav(&raw, &self.path.with_extension("wav")));
        }
        // Audio stream for the video file: the external mic when it replaces the phone's audio, else the phone's.
        let audio_in: Option<(u32, u32, PathBuf)> = match (&self.ext, &self.audio_fmt, &self.audio) {
            (Some(e), _, _) if !e.wav => Some((EXT_RATE, 1, e.path.clone())),
            (_, Some(f), Some(a)) => Some((f.rate, f.channels, a.path.clone())),
            _ => None,
        };
        // Only the phone's own audio shares its clock; an external mic is aligned by the user's offset alone.
        let phone_audio = !self.ext.as_ref().is_some_and(|e| !e.wav);
        let offset_ms = offset_ms.saturating_add(if phone_audio { self.clock_offset_ms() } else { 0 });
        let args = self.mux_args(audio_in.as_ref(), offset_ms);
        if let Err(e) = run("ffmpeg", &args) {
            let source = match e {
                Error::Child(f) => f,
                other => return Err(other),
            };
            return Err(Error::Mux { source, kept: self.video.path.clone() });
        }
        // The spools are only redundant once the mux has produced a file.
        rm(&self.video.path, &mut warnings);
        if let Some((_, _, p)) = &audio_in {
            rm(p, &mut warnings);
        }
        Ok(warnings)
    }
}

/// Removes a spool that has been consumed, warning instead of failing when it will not go.
fn rm(path: &Path, warnings: &mut Vec<String>) {
    if let Err(e) = fs::remove_file(path) {
        warnings.push(format!("could not remove {}: {e}", path.display()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Recorder that never started a helper: enough state to exercise the numbering, the frame
    /// rate and the mux command line, which are the parts that can corrupt a finished file.
    fn recorder(dir: &Path, codec: &str, nominal_fps: u32) -> Recorder {
        Recorder {
            path: file_path(dir, &prefix(0), 1),
            ext: None,
            codec: codec.into(),
            nominal_fps,
            audio_fmt: None,
            video: Spool::new(dir.join("video.part")).unwrap(),
            audio: None,
            frames: 0,
            first: None,
            last: None,
            phone_clock: false,
            replay: false,
            first_video_pts: None,
            last_video_pts: None,
            first_audio_pts: None,
        }
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("webcam-record-{}-{}", tag, std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn numbering_continues_past_the_highest_existing_file() {
        let d = dir("index");
        let p1 = prefix(0);
        assert_eq!(next_index(&d, &p1), 1);
        for name in [
            "phone1_recording_0003.mkv",
            "phone1_recording_0007.mkv",
            "phone1_recording_0007.part",
            "notes.txt",
            "phone1_recording_x.mkv",
            "phone2_recording_0020.mkv",
        ] {
            fs::write(d.join(name), b"x").unwrap();
        }
        assert_eq!(next_index(&d, &p1), 8);
        assert_eq!(next_index(&d, &prefix(1)), 21, "each phone numbers its own files");
        assert_eq!(file_path(&d, &p1, 8).file_name().unwrap().to_str().unwrap(), "phone1_recording_0008.mkv");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn the_frame_rate_comes_from_what_the_phone_delivered() {
        let d = dir("fps");
        let started = Instant::now();
        let mut r = recorder(&d, "h264", 30);
        r.frames = 301;
        r.first = Some(started);
        r.last = Some(started + Duration::from_secs_f64(10.0));
        assert!((r.measured_fps() - 30.0).abs() < 0.01);

        r.frames = 101;
        r.last = Some(started + Duration::from_secs_f64(10.0));
        assert!((r.measured_fps() - 10.0).abs() < 0.01, "a phone delivering 10 fps must not be muxed at 30");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn short_or_implausible_runs_keep_the_nominal_frame_rate() {
        let d = dir("fps-fallback");
        let started = Instant::now();
        let mut r = recorder(&d, "h264", 30);

        // Too few frames to measure.
        r.frames = 30;
        r.first = Some(started);
        r.last = Some(started + Duration::from_secs_f64(1.0));
        assert_eq!(r.measured_fps(), 30.0);

        // Too short to measure.
        r.frames = 300;
        r.last = Some(started + Duration::from_millis(500));
        assert_eq!(r.measured_fps(), 30.0);

        // A gap in the stream would imply 3 fps; that is not a frame rate, it is a stall.
        r.frames = 31;
        r.last = Some(started + Duration::from_secs_f64(10.0));
        assert_eq!(r.measured_fps(), 30.0);

        r.frames = 0;
        r.first = None;
        r.last = None;
        assert_eq!(r.measured_fps(), 30.0);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn mux_command_line_without_audio_synthesises_timestamps_from_the_measured_rate() {
        let d = dir("mux-video-only");
        let started = Instant::now();
        let mut r = recorder(&d, "h264", 30);
        r.frames = 299;
        r.first = Some(started);
        r.last = Some(started + Duration::from_secs_f64(10.0));
        let args = r.mux_args(None, 0);
        let joined = args.join(" ");
        assert!(joined.contains("-framerate 29.800"), "{joined}");
        assert!(joined.contains("-f h264 -i "), "{joined}");
        assert!(joined.contains("-bsf:v setts=ts=N/29.800/TB"), "{joined}");
        assert!(!joined.contains("-itsoffset"), "nothing to sync against: {joined}");
        assert!(!joined.contains("-map 1:a"), "{joined}");
        assert_eq!(args.last().unwrap(), &r.path.display().to_string());
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn mux_command_line_delays_whichever_stream_started_late() {
        let d = dir("mux-offset");
        let started = Instant::now();
        let mut r = recorder(&d, "h264", 30);
        r.frames = 299;
        r.first = Some(started);
        r.last = Some(started + Duration::from_secs_f64(10.0));
        let audio = (48000u32, 2u32, d.join("audio.part"));

        // The first frame arrived 500 ms after the audio began: delay the audio.
        let joined = r.mux_args(Some(&audio), 500).join(" ");
        assert!(joined.contains("-itsoffset 0.500"), "{joined}");
        assert!(joined.contains("-bsf:v setts=ts=N/29.800/TB "), "{joined}");
        assert!(joined.contains("-f s16le -ar 48000 -ac 2"), "{joined}");
        assert!(joined.contains("-map 0:v -map 1:a -c:v copy"), "{joined}");
        assert!(joined.contains("-c:a flac"), "{joined}");

        // The frame arrived before the audio: delay the video instead, keeping timestamps >= 0.
        let joined = r.mux_args(Some(&audio), -500).join(" ");
        assert!(!joined.contains("-itsoffset"), "{joined}");
        assert!(joined.contains("-bsf:v setts=ts=N/29.800/TB+0.500/TB"), "{joined}");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_vouched_phone_clock_replaces_arrival_times() {
        let d = dir("phone-clock");
        let started = Instant::now();
        let mut r = recorder(&d, "h264", 30);
        r.phone_clock = true;
        r.frames = 301;
        // Arrival times say 20 s (a stall); the phone's own timestamps say 10 s.
        r.first = Some(started);
        r.last = Some(started + Duration::from_secs_f64(20.0));
        r.first_video_pts = Some(5_000_000);
        r.last_video_pts = Some(15_000_000);
        assert!((r.measured_fps() - 30.0).abs() < 0.01);

        // Video began 110 ms (capture time) before the first audio sample: the audio is delayed.
        r.first_audio_pts = Some(5_110_000);
        assert_eq!(r.clock_offset_ms(), 110);
        r.first_audio_pts = Some(4_950_000);
        assert_eq!(r.clock_offset_ms(), -50);

        r.phone_clock = false;
        assert_eq!(r.clock_offset_ms(), 0, "without a shared clock only the user's offset applies");
        assert!((r.measured_fps() - 15.0).abs() < 0.01, "arrival times again: 300 frames in 20 s");
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_recording_that_cannot_be_created_names_the_file() {
        let Err(e) = Recorder::start(PathBuf::from("/nonexistent-dir/rec.mkv"), "h264", 30, None, None, false)
        else {
            panic!("a spool cannot be created in a directory that does not exist");
        };
        assert_eq!(
            e.to_string(),
            "creating /nonexistent-dir/rec.video.part: No such file or directory (os error 2)"
        );
    }

    #[test]
    fn a_recording_that_is_writing_reports_no_fault() {
        let dir = std::env::temp_dir().join(format!("junkcam-write-error-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("tmp dir");
        let mut r = Recorder::start(file_path(&dir, &prefix(0), 1), "h264", 30, None, None, false).expect("spool");
        assert!(r.video(Arc::new(vec![0, 0, 0, 1]), true, 0));
        assert_eq!(r.write_error(), None, "a spool that is writing has not failed");
        drop(r);
        fs::remove_dir_all(&dir).ok();
    }
}
