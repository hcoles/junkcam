//! The ffmpeg video pipeline: phone stream in, v4l2 device (or nothing) plus RGB preview frames out.

use crate::record::Packet;
use crate::proc::{pump_lines, ChildGuard};
use crate::state::{App, Frame, Metrics};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

pub struct VideoParams<'a> {
    pub codec: &'a str,
    pub fps: u32,
    pub rotation: u32,
    pub mirror: bool,
    /// Extra user filter, inserted before the pixel-format conversion.
    pub vf: &'a str,
    pub preview: (u32, u32),
    pub preview_fps: u32,
}

/// The ffmpeg command line (after the program name) for a session. `device` is the v4l2 device
/// to feed; without one (record mode) the video is only decoded for the preview.
pub fn ffmpeg_args(p: &VideoParams, device: Option<&Path>) -> Vec<String> {
    let mut filters: Vec<String> = vec![];
    match p.rotation {
        90 => filters.push("transpose=1".into()),
        180 => filters.push("hflip,vflip".into()),
        270 => filters.push("transpose=2".into()),
        _ => {}
    }
    if p.mirror {
        filters.push("hflip".into());
    }
    if !p.vf.is_empty() {
        filters.push(p.vf.to_string());
    }
    filters.push("format=yuv420p".into());
    let (pw, ph) = p.preview;
    let graph = format!(
        "[0:v]{},split=2[a][b];[b]fps={},scale={pw}:{ph},format=rgb24[p]",
        filters.join(","),
        p.preview_fps.max(1)
    );

    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-nostdin", "-flags", "low_delay"]
        .into_iter()
        .chain(["-probesize", "500000", "-analyzeduration", "0"])
        .map(String::from)
        .collect();
    a.extend(["-framerate".into(), p.fps.to_string(), "-f".into(), p.codec.into(), "-i".into(), "pipe:0".into()]);
    a.extend(["-filter_complex".into(), graph]);
    match device {
        Some(device) => {
            a.extend(["-map", "[a]", "-fps_mode", "passthrough", "-f", "v4l2"].map(String::from));
            a.push(device.display().to_string());
        }
        // Preview only: the recording itself is a lossless remux of the phone's stream.
        None => a.extend(["-map", "[a]", "-an", "-f", "null", "-"].map(String::from)),
    }
    a.extend(["-map", "[p]", "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"].map(String::from));
    a
}

/// Owns the ffmpeg child and its three helper threads; dropping it shuts them down in order.
pub struct VideoPipeline {
    child: Option<ChildGuard>,
    tx: Option<SyncSender<Packet>>,
    failed: Arc<AtomicBool>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    errs: Option<JoinHandle<()>>,
}

impl VideoPipeline {
    pub fn start(app: &Arc<App>, p: &VideoParams, device: Option<&Path>, metrics: Arc<Metrics>) -> io::Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args(ffmpeg_args(p, device))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut vin = child.stdin.take().unwrap();
        let mut vout = child.stdout.take().unwrap();
        let verr = child.stderr.take().unwrap();
        let child = ChildGuard::new(child);

        // Preview frames from ffmpeg's second output.
        let (pw, ph) = p.preview;
        let reader = thread::spawn(move || {
            let mut seq = 0u64;
            loop {
                let mut data = vec![0u8; (pw * ph * 3) as usize];
                if vout.read_exact(&mut data).is_err() {
                    break;
                }
                seq += 1;
                metrics.set_frame(Arc::new(Frame { w: pw, h: ph, seq, data }));
            }
        });

        let a = app.clone();
        let errs = pump_lines(verr, move |line| {
            if line.contains("not enough frames to estimate rate") {
                return;
            }
            a.log(format!("ffmpeg: {line}"));
            if line.contains("VIDIOC_G_FMT") {
                a.log(
                    "hint: the loopback device is in a stuck state (reports neither capture nor output). \
                     Close programs using it and reload it: sudo modprobe -r v4l2loopback && sudo modprobe v4l2loopback",
                );
            }
        });

        // Video goes through its own thread so a slow ffmpeg write can't stall audio delivery.
        let (tx, rx) = sync_channel::<Packet>(64);
        let failed = Arc::new(AtomicBool::new(false));
        let f = failed.clone();
        let writer = thread::spawn(move || {
            for pkt in rx {
                if vin.write_all(&pkt).is_err() {
                    f.store(true, Ordering::Relaxed);
                    break;
                }
            }
        });

        Ok(VideoPipeline {
            child: Some(child),
            tx: Some(tx),
            failed,
            writer: Some(writer),
            reader: Some(reader),
            errs: Some(errs),
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, |c| c.id())
    }

    /// Queues a packet for ffmpeg; fails once ffmpeg has stopped accepting input.
    pub fn send(&self, packet: Packet) -> io::Result<()> {
        let gone = || io::Error::other("ffmpeg exited (is the video device busy or missing?)");
        if self.failed.load(Ordering::Relaxed) {
            return Err(gone());
        }
        self.tx.as_ref().ok_or_else(gone)?.send(packet).map_err(|_| gone())
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        // Closing the channel ends the writer, which drops ffmpeg's stdin; ffmpeg then exits on EOF,
        // which in turn ends the reader and stderr threads.
        drop(self.tx.take());
        if let Some(w) = self.writer.take() {
            w.join().ok();
        }
        drop(self.child.take());
        for t in [self.reader.take(), self.errs.take()].into_iter().flatten() {
            t.join().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn params(rotation: u32, mirror: bool, vf: &'static str) -> VideoParams<'static> {
        VideoParams { codec: "h264", fps: 30, rotation, mirror, vf, preview: (320, 180), preview_fps: 0 }
    }

    fn graph(a: &[String]) -> &str {
        let i = a.iter().position(|s| s == "-filter_complex").unwrap();
        &a[i + 1]
    }

    #[test]
    fn filters_follow_rotation_mirror_and_user_filter() {
        let cam = Some(PathBuf::from("/dev/video10"));
        let a = ffmpeg_args(&params(90, true, "eq=contrast=1.2"), cam.as_deref());
        assert!(graph(&a).starts_with("[0:v]transpose=1,hflip,eq=contrast=1.2,format=yuv420p,split=2"));
        // preview_fps is clamped to at least 1
        assert!(graph(&a).contains("fps=1,scale=320:180"));
        assert!(graph(&ffmpeg_args(&params(0, false, ""), cam.as_deref())).starts_with("[0:v]format=yuv420p,split"));
    }

    #[test]
    fn output_decides_the_first_sink() {
        let cam = PathBuf::from("/dev/video10");
        let a = ffmpeg_args(&params(0, false, ""), Some(&cam));
        assert!(a.windows(2).any(|w| w[0] == "v4l2" && w[1] == "/dev/video10"));

        let a = ffmpeg_args(&params(0, false, ""), None);
        assert!(a.windows(3).any(|w| w == ["-an", "-f", "null"]));
        assert_eq!(a.last().unwrap(), "pipe:1");
    }
}
