//! The video device: finding a v4l2loopback device to write to, and finding out which other
//! programs have it open (which is what decides whether the preview is shown).

use crate::error::Error;
use crate::state::App;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub(crate) fn list_loopback_devices() -> Vec<(String, String)> {
    let mut devs = vec![];
    let Ok(rd) = fs::read_dir("/sys/class/video4linux") else { return vec![] };
    for e in rd.flatten() {
        let p = e.path();
        let fname = e.file_name().to_string_lossy().to_string();
        let Some(num) = fname.strip_prefix("video").and_then(|n| n.parse::<u32>().ok()) else { continue };
        let real = fs::canonicalize(&p).unwrap_or_default();
        if !real.to_string_lossy().contains("/devices/virtual/") {
            continue;
        }
        let name = fs::read_to_string(p.join("name")).unwrap_or_default().trim().to_string();
        devs.push((num, format!("/dev/{fname}"), name));
    }
    devs.sort();
    devs.into_iter().map(|(_, p, n)| (p, n)).collect()
}

/// The devices phones may use, in the order they are handed out: the ones asked for, else every
/// loopback device found (USB-named ones first, as before).
pub(crate) fn pick_devices(requested: &[String]) -> Result<Vec<PathBuf>, Error> {
    if !requested.is_empty() {
        return Ok(requested.iter().map(PathBuf::from).collect());
    }
    let devs = list_loopback_devices();
    if devs.is_empty() {
        return Err(Error::Device(
            "No v4l2loopback device found. Create one with:\n  \
            sudo modprobe v4l2loopback devices=1 video_nr=10 card_label=\"Junk Cam\" exclusive_caps=1\n\
            or pass --device /dev/videoN."
                .into(),
        ));
    }
    let (usb, other): (Vec<_>, Vec<_>) = devs.into_iter().partition(|(_, n)| n.to_lowercase().contains("usb"));
    Ok(usb.into_iter().chain(other).map(|(p, _)| PathBuf::from(p)).collect())
}

/// Finds other processes that have a phone's video device open, and publishes them to that
/// phone's metrics. Our own ffmpeg children are not "other programs".
pub(crate) fn device_users_loop(app: Arc<App>) {
    let me = std::process::id();
    while !app.stop.load(Ordering::Relaxed) {
        // (session id, device, metrics) for every phone feeding a device, and every pid that is ours.
        let (phones, own): (Vec<_>, Vec<u32>) = {
            let v = app.sessions.lock().unwrap();
            let phones = v
                .iter()
                .filter_map(|s| Some((s.device.clone()?, s.metrics.clone())))
                .map(|(d, m)| (fs::canonicalize(&d).unwrap_or(d), m))
                .collect::<Vec<_>>();
            let own = v.iter().flat_map(|s| s.metrics.own_pids()).collect();
            (phones, own)
        };
        let mut users: Vec<Vec<String>> = vec![vec![]; phones.len()];
        if let Ok(procs) = fs::read_dir("/proc") {
            for p in procs.flatten() {
                let Some(pid) = p.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
                if pid == me || own.contains(&pid) {
                    continue;
                }
                let Ok(fds) = fs::read_dir(p.path().join("fd")) else { continue };
                let open: Vec<PathBuf> = fds.flatten().filter_map(|fd| fs::read_link(fd.path()).ok()).collect();
                for (i, (target, _)) in phones.iter().enumerate() {
                    if open.contains(target) {
                        let comm = fs::read_to_string(p.path().join("comm")).unwrap_or_default();
                        users[i].push(format!("{} ({})", comm.trim(), pid));
                    }
                }
            }
        }
        for ((_, metrics), mut u) in phones.iter().zip(users) {
            u.sort();
            metrics.set_users(u);
        }
        for _ in 0..10 {
            if app.stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}
