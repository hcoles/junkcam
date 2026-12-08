//! Every control's apply path: what a key, a click or a popup selection sends to the phone. This
//! is the only place in the UI that writes to the session, and numeric controls go through
//! `apply_number`, so clamping to the phone's range happens once for all of them.

use super::model::*;
use crate::profile::Profile;
use crate::settings::{Level, Num, Settings};
use crate::state::App;
use crate::wire::{Command, Config};
use crossterm::event::{KeyCode, MouseButton, MouseEventKind};

pub(crate) fn next_bitrate(cur: u32, max_mbps: u32, up: bool) -> u32 {
    let steps = bitrate_steps(max_mbps);
    if up {
        steps.iter().copied().find(|&b| b > cur).unwrap_or(*steps.last().unwrap())
    } else {
        steps.iter().rev().copied().find(|&b| b < cur).unwrap_or(steps[0])
    }
}

pub(crate) fn set_bitrate(app: &App, mbps: u32) {
    let Some(st) = phone_settings(app) else { return };
    if mbps != st.mbps && app.send_to_phone(&Command { mbps: Some(mbps), ..Default::default() }) {
        app.update_settings(|s| s.mbps = mbps);
        app.log(format!("bitrate set to {mbps} Mbps"));
    }
}

/// Zoom stops offered by `z`; those outside the camera's range are skipped.
pub(crate) const ZOOM_STOPS: [f32; 6] = [0.5, 1.0, 2.0, 3.0, 5.0, 10.0];

/// The one path every numeric control takes: refuse a range the device does not have, clamp and
/// snap the wanted value into it, send only a real change, and remember it once the phone has
/// accepted. Callers log why an unavailable control is unusable; that wording differs per control.
pub(crate) fn apply_number<T: Level>(
    app: &App,
    cur: Num<T>,
    want: T,
    cmd: impl FnOnce(T) -> Command,
    set: impl FnOnce(&mut Settings, T),
) {
    if !cur.range.supported() {
        return;
    }
    let v = T::snap(want, &cur.range);
    if !v.same(cur.value) && app.send_to_phone(&cmd(v)) {
        app.update_settings(|s| set(s, v));
    }
}

/// Applies live on the phone; on multi-lens phones it switches lenses by itself as the ratio crosses lens boundaries.
pub(crate) fn set_zoom(app: &App, z: f32) {
    let Some(st) = phone_settings(app) else { return };
    if !st.zoom.range.supported() {
        app.log("zoom not supported by this camera");
        return;
    }
    apply_number(app, st.zoom, z, |z| Command { zoom: Some(z), ..Default::default() }, |s, z| s.zoom.value = z);
}

/// Multiplicative step, snapping to 1.0x when crossing it.
pub(crate) fn step_zoom(app: &App, dir: i32, big: bool) {
    let Some(st) = phone_settings(app) else { return };
    let z = st.zoom.value;
    let f = if big { 1.5f32 } else { 1.1 };
    let n = if dir > 0 { z * f } else { z / f };
    set_zoom(app, if (z < 1.0 && n > 1.0) || (z > 1.0 && n < 1.0) { 1.0 } else { n });
}

pub(crate) fn cycle_zoom(app: &App) {
    let Some(st) = phone_settings(app) else { return };
    let stops: Vec<f32> = ZOOM_STOPS.iter().copied().filter(|s| *s >= st.zoom.range.min - 0.001 && *s <= st.zoom.range.max + 0.001).collect();
    if let Some(next) = stops.iter().copied().find(|s| *s > st.zoom.value + 0.001).or(stops.first().copied()) {
        set_zoom(app, next);
    }
}

pub(crate) fn set_gain(app: &App, db: i32) {
    let Some(st) = phone_settings(app) else { return };
    apply_number(app, st.gain, db, |v| Command { gain_db: Some(v), ..Default::default() }, |s, v| s.gain.value = v);
}

pub(crate) fn set_focus(app: &App, focus: i32) {
    // -2 asks the phone to hold the lens where autofocus left it; it reports the value back
    let focus = if focus < 0 && focus != -2 { -1 } else { focus.min(100) };
    let Some(st) = phone_settings(app) else { return };
    if !st.focus.supported {
        app.log("manual focus not supported by this camera");
        return;
    }
    if (focus != st.focus.value || focus == -2) && app.send_to_phone(&Command { focus: Some(focus), ..Default::default() }) {
        if focus != -2 {
            app.update_settings(|s| s.focus.value = focus);
        }
        if focus < 0 {
            app.log("focus: auto");
        }
    }
}

pub(crate) fn toggle_focus_auto(app: &App) {
    let Some(st) = phone_settings(app) else { return };
    set_focus(app, if st.focus.value < 0 { -2 } else { -1 });
}

/// The connected phone's settings, or `None` (logged) when no phone is connected.
pub(crate) fn phone_settings(app: &App) -> Option<Settings> {
    match app.settings() {
        Some(st) => Some(st),
        None => {
            app.log("no phone connected");
            None
        }
    }
}

/// Applies live on the phone (no stream restart).
pub(crate) fn toggle_lowlight(app: &App) {
    let Some(st) = phone_settings(app) else { return };
    let (ok, on) = (st.lowlight.supported, !st.lowlight.value);
    if !ok {
        app.log("low light unsupported by this camera");
        return;
    }
    if app.send_to_phone(&Command { lowlight: Some(on), ..Default::default() }) {
        app.update_settings(|s| s.lowlight.value = on);
        app.log(if on { "low light on" } else { "low light off" });
    }
}

/// Applies live on the phone (no stream restart).
pub(crate) fn toggle_torch(app: &App) {
    let Some(st) = phone_settings(app) else { return };
    let (ok, on) = (st.torch.supported, !st.torch.value);
    if !ok {
        app.log("flashlight unavailable on this camera");
        return;
    }
    if app.send_to_phone(&Command { torch: Some(on), ..Default::default() }) {
        app.update_settings(|s| s.torch.value = on);
        app.log(if on { "flashlight on" } else { "flashlight off" });
    }
}

pub(crate) fn toggle_blank_on_record(app: &App) {
    let mut st = app.state.lock().unwrap();
    st.blank_on_record = !st.blank_on_record;
    let msg = if st.blank_on_record {
        "screen will go blank while recording (space stops and shows the UI)"
    } else {
        "screen stays on while recording"
    };
    drop(st);
    app.log(msg);
}

/// Applies live on the phone (no stream restart).
pub(crate) fn toggle_autoframe(app: &App) {
    let Some(st) = phone_settings(app) else { return };
    let (ok, on) = (st.autoframe.supported, !st.autoframe.value);
    if !ok {
        app.log("auto-framing unsupported by this camera (no hardware face detection)");
        return;
    }
    if app.send_to_phone(&Command { autoframe: Some(on), ..Default::default() }) {
        app.update_settings(|s| s.autoframe.value = on);
        app.log(if on { "auto-framing on" } else { "auto-framing off" });
    }
}

/// Exposure compensation in EV; applies live on the phone and only while auto exposure is on.
pub(crate) fn set_ev(app: &App, ev: f32) {
    let Some(st) = phone_settings(app) else { return };
    if !st.ev.range.supported() {
        app.log("exposure compensation unsupported by this camera");
        return;
    }
    if st.manual.value {
        app.log("exposure compensation is unavailable with manual exposure");
        return;
    }
    apply_number(app, st.ev, ev, |ev| Command { ev: Some(ev), ..Default::default() }, |s, ev| s.ev.value = ev);
}

pub(crate) fn toggle_manual(app: &App) {
    let Some(st) = phone_settings(app) else { return };
    if !st.manual.supported {
        app.log("manual exposure unsupported by this camera");
        return;
    }
    if app.send_to_phone(&Command { manual_exposure: Some(!st.manual.value), ..Default::default() }) {
        app.update_settings(|s| s.manual.value = !st.manual.value);
        app.log(if st.manual.value { "exposure: auto" } else { "exposure: manual (starting from the current auto values)" });
    }
}

/// Multiplicative step of a third of a stop (a full stop when `big`).
pub(crate) fn stop_step(v: f64, dir: i32, big: bool) -> f64 {
    let f = 2f64.powf(if big { 1.0 } else { 1.0 / 3.0 });
    if dir > 0 { v * f } else { v / f }
}

pub(crate) fn set_iso(app: &App, iso: u32) {
    let Some(st) = phone_settings(app) else { return };
    if !st.manual.value {
        app.log("ISO needs manual exposure (Enter on the Exposure row)");
        return;
    }
    apply_number(app, st.iso, iso, |v| Command { iso: Some(v), ..Default::default() }, |s, v| s.iso.value = v);
}

pub(crate) fn set_shutter(app: &App, us: u64) {
    let Some(st) = phone_settings(app) else { return };
    if !st.manual.value {
        app.log("shutter needs manual exposure (Enter on the Exposure row)");
        return;
    }
    apply_number(app, st.shutter_us, us, |v| Command { shutter_us: Some(v), ..Default::default() }, |s, v| s.shutter_us.value = v);
}

pub(crate) fn step_iso(app: &App, dir: i32, big: bool) {
    let Some(st) = phone_settings(app) else { return };
    let iso = st.iso.value;
    let n = stop_step(iso as f64, dir, big).round() as u32;
    set_iso(app, if n == iso { (iso as i64 + dir as i64).max(0) as u32 } else { n });
}

pub(crate) fn step_shutter(app: &App, dir: i32, big: bool) {
    let Some(st) = phone_settings(app) else { return };
    let us = st.shutter_us.value;
    let n = stop_step(us as f64, dir, big).round() as u64;
    set_shutter(app, if n == us { (us as i64 + dir as i64).max(0) as u64 } else { n });
}

/// Steps through "auto" followed by the presets the camera supports.
pub(crate) fn step_wb(app: &App, dir: i32) {
    let Some(st) = phone_settings(app) else { return };
    if st.wb_modes.is_empty() {
        app.log("white-balance presets unsupported by this camera");
        return;
    }
    let all: Vec<&str> = std::iter::once("auto").chain(st.wb_modes.iter().map(String::as_str)).collect();
    let i = all.iter().position(|m| *m == st.wb).unwrap_or(0) as i32;
    let next = all[(i + dir).rem_euclid(all.len() as i32) as usize].to_string();
    if app.send_to_phone(&Command { wb: Some(next.clone()), ..Default::default() }) {
        app.update_settings(|s| s.wb = next);
    }
}

pub(crate) fn toggle_mic(app: &App) {
    if !app.mic_usable() {
        app.log("microphone unavailable (audio disabled or pactl/pacat missing)");
        return;
    }
    let Some(st) = phone_settings(app) else { return };
    let on = !st.mic;
    if app.send_to_phone(&Command { mic: Some(on), ..Default::default() }) {
        app.update_settings(|s| s.mic = on);
        app.log(if on { "microphone on" } else { "microphone muted" });
    }
}

/// Capture sources available for record mode's extra microphone, as (source name, label).
/// Options for a Source row as (protocol value, label), plus the value currently in use.
pub(crate) fn source_options(st: &Settings, configs: &[Config], f: ControlId) -> (Vec<(String, String)>, String) {
    let pair = |k: &str, l: &str| (k.to_string(), l.to_string());
    match f {
        ControlId::Profile => (
            Profile::ALL.iter().map(|p| (p.key().to_string(), p.label().to_string())).collect(),
            Profile::detect(st, configs).map_or(String::new(), |p| p.key().to_string()),
        ),
        ControlId::Camera => (st.cameras.clone(), st.camera.clone()),
        ControlId::Orient => (
            ORIENTATIONS.iter().enumerate().map(|(i, l)| (i.to_string(), l.to_string())).collect(),
            st.orientation.to_string(),
        ),
        ControlId::Codec => {
            let mut v = vec![pair("h264", "H.264")];
            if st.hevc_ok {
                v.push(pair("hevc", "HEVC"));
            }
            (v, if st.codec == "hevc" { "hevc" } else { "h264" }.to_string())
        }
        ControlId::BitrateMode => {
            let mut v = vec![pair("cbr", "CBR")];
            if st.vbr.supported {
                v.push(pair("vbr", "VBR"));
            }
            (v, if st.vbr.value { "vbr" } else { "cbr" }.to_string())
        }
        ControlId::Keyframe => (
            KEYFRAME_SECS.iter().map(|k| (k.to_string(), format!("{k} s"))).collect(),
            st.keyframe_s.to_string(),
        ),
        ControlId::Effort => {
            let mut v = vec![pair("normal", "Normal")];
            if st.effort.supported {
                v.push(pair("max", "Maximum"));
            }
            (v, if st.effort.value { "max" } else { "normal" }.to_string())
        }
        ControlId::Latency => (
            vec![pair("low", "Lowest (no buffering)"), pair("buffered", "Buffered (one frame)")],
            if st.low_latency.value { "low" } else { "buffered" }.to_string(),
        ),
        ControlId::AudioSrc => (
            AUDIO_MODES
                .iter()
                .filter(|(k, _)| st.audio_modes_ok.is_empty() || st.audio_modes_ok.iter().any(|m| m == k))
                .map(|(k, l)| pair(k, l))
                .collect(),
            st.audio_mode.clone(),
        ),
        _ => (vec![], String::new()),
    }
}

pub(crate) fn open_popup(app: &App, ui: &mut Ui) {
    let Some(st) = phone_settings(app) else { return };
    let (items, current) = match ui.focus {
        ControlId::ExtMic => {
            let mut v = vec![(String::new(), "Phone mic (no extra mic)".to_string())];
            match crate::pulse::list_sources() {
                Ok(sources) => v.extend(sources),
                Err(e) => app.log(format!("cannot list capture sources: {e}")),
            }
            (v, app.state.lock().unwrap().ext_mic.clone().unwrap_or_default())
        }
        ControlId::ExtMicMode => (
            vec![
                ("video".to_string(), "Use in the video file".to_string()),
                ("wav".to_string(), "Separate .wav file".to_string()),
            ],
            if app.state.lock().unwrap().ext_mic_wav { "wav" } else { "video" }.to_string(),
        ),
        _ => source_options(&st, &app.configs(), ui.focus),
    };
    if items.is_empty() {
        return;
    }
    let cursor = items.iter().position(|(k, _)| *k == current).unwrap_or(0);
    ui.popup = Some(Popup { focus: ui.focus, items, cursor, current });
}

/// Sends the chosen option to the phone (camera, orientation, codec, rate, profile and audio changes restart its stream).
pub(crate) fn apply_choice(app: &App, f: ControlId, value: &str, label: &str) {
    if is_ext_mic(f) {
        if f == ControlId::ExtMic {
            // Started before taking the state lock: spawning a capture process must not hold up the
            // pipeline, which reads the same lock every time it opens a file.
            let started = (!value.is_empty()).then(|| crate::record::ExtMonitor::start(value));
            let mut st = app.state.lock().unwrap();
            // Dropping the old monitor stops its capture.
            st.ext_monitor = None;
            match started {
                None => st.ext_mic = None,
                Some(Ok(m)) => {
                    st.ext_monitor = Some(m);
                    st.ext_mic = Some(value.to_string());
                }
                Some(Err(e)) => {
                    drop(st);
                    app.log(format!("cannot capture {value}: {e}"));
                    return;
                }
            }
        } else {
            app.state.lock().unwrap().ext_mic_wav = value == "wav";
        }
        app.log(format!("record mic: {label} (applies to the next recording)"));
        return;
    }
    let (cmd, what) = match f {
        ControlId::Profile => {
            let Some(profile) = Profile::from_key(value) else { return };
            let Some(st) = phone_settings(app) else { return };
            let cmd = profile.command(&st, &app.configs());
            if app.send_to_phone(&cmd) {
                app.expect_profile(profile);
                app.log(format!("profile: {label} - phone will reconnect"));
            }
            return;
        }
        ControlId::Camera => (Command { camera: Some(value.into()), ..Default::default() }, "camera"),
        ControlId::Orient =>
            (Command { orientation: Some(value.parse::<u32>().unwrap_or(0)), ..Default::default() }, "orientation"),
        ControlId::Codec => (Command { hevc: Some(value == "hevc"), ..Default::default() }, "codec"),
        ControlId::BitrateMode => (Command { vbr: Some(value == "vbr"), ..Default::default() }, "rate control"),
        ControlId::Keyframe =>
            (Command { keyframe_s: Some(value.parse::<u32>().unwrap_or(1)), ..Default::default() }, "keyframe interval"),
        ControlId::Effort => (Command { max_effort: Some(value == "max"), ..Default::default() }, "encoder effort"),
        ControlId::Latency => (Command { low_latency: Some(value == "low"), ..Default::default() }, "encoder latency"),
        ControlId::AudioSrc => (Command { audio_mode: Some(value.into()), ..Default::default() }, "audio source"),
        _ => return,
    };
    if app.send_to_phone(&cmd) {
        app.log(format!("{what}: {label} - phone will reconnect"));
    }
}

pub(crate) fn popup_select(app: &App, ui: &mut Ui) {
    let Some(p) = ui.popup.take() else { return };
    if let Some((value, label)) = p.items.get(p.cursor)
        && *value != p.current
    {
        apply_choice(app, p.focus, value, label);
    }
}

pub(crate) fn popup_move(ui: &mut Ui, delta: i32) {
    if let Some(p) = ui.popup.as_mut() {
        p.cursor = (p.cursor as i32 + delta).clamp(0, p.items.len() as i32 - 1) as usize;
    }
}

/// Keys while the option list is open; nothing changes until Enter/Space selects an entry.
pub(crate) fn popup_key(app: &App, ui: &mut Ui, code: KeyCode) {
    match code {
        KeyCode::Up | KeyCode::Char('k') => popup_move(ui, -1),
        KeyCode::Down | KeyCode::Char('j') => popup_move(ui, 1),
        KeyCode::Enter | KeyCode::Char(' ') => popup_select(app, ui),
        KeyCode::Esc => ui.popup = None,
        _ => {}
    }
}

pub(crate) fn popup_mouse(app: &App, ui: &mut Ui, m: crossterm::event::MouseEvent, rect: Option<(u16, u16, u16, u16)>) {
    match m.kind {
        MouseEventKind::ScrollUp => popup_move(ui, -1),
        MouseEventKind::ScrollDown => popup_move(ui, 1),
        MouseEventKind::Down(MouseButton::Left) => {
            let Some((rx, ry, rw, rh)) = rect else { return };
            if m.column >= rx && m.column < rx + rw && m.row > ry && m.row + 1 < ry + rh {
                if let Some(p) = ui.popup.as_mut() {
                    p.cursor = (m.row - ry - 1) as usize;
                }
                popup_select(app, ui);
            } else {
                ui.popup = None;
            }
        }
        _ => {}
    }
}

pub(crate) fn apply_res(app: &App, i: usize) {
    let c = app.configs().into_iter().nth(i);
    if let Some(c) = c
        && app.send_to_phone(&Command { width: Some(c.width), height: Some(c.height), fps: Some(c.fps), ..Default::default() })
    {
        app.log(format!("applying {} - phone will reconnect", c.label()));
    }
}

pub(crate) fn adjust(app: &App, ui: &mut Ui, dir: i32, big: bool) {
    match ui.focus {
        ControlId::RecStore => {
            app.toggle_store_mode();
            return;
        }
        ControlId::RecBlank => {
            toggle_blank_on_record(app);
            return;
        }
        _ => {}
    }
    let Some(st) = phone_settings(app) else { return };
    match ui.focus {
        ControlId::RecStore | ControlId::RecBlank => {}
        ControlId::Profile | ControlId::BitrateMode | ControlId::Keyframe | ControlId::Effort | ControlId::Latency | ControlId::Camera | ControlId::Orient | ControlId::Codec | ControlId::AudioSrc | ControlId::ExtMic | ControlId::ExtMicMode => {}
        ControlId::Bitrate => set_bitrate(app, next_bitrate(st.mbps, st.max_mbps, dir > 0)),
        ControlId::Gain => set_gain(app, st.gain.value + dir * if big { 3 } else { 1 }),
        ControlId::Zoom => step_zoom(app, dir, big),
        ControlId::Mic => toggle_mic(app),
        ControlId::LowLight => toggle_lowlight(app),
        ControlId::Torch => toggle_torch(app),
        ControlId::Ev => set_ev(app, st.ev.value + dir as f32 * st.ev.range.step.max(0.1) * if big { 3.0 } else { 1.0 }),
        ControlId::ExpMode => toggle_manual(app),
        ControlId::Iso => step_iso(app, dir, big),
        ControlId::Shutter => step_shutter(app, dir, big),
        ControlId::Wb => step_wb(app, dir),
        ControlId::AutoFrame => toggle_autoframe(app),
        ControlId::Focus => {
            let step = if big { 10 } else { 2 };
            set_focus(app, if st.focus.value < 0 { -2 } else { (st.focus.value + dir * step).clamp(0, 100) });
        }
        ControlId::Res => {
            let n = app.configs().len();
            if n > 0 {
                ui.cursor = (ui.cursor as i64 - dir as i64).clamp(0, n as i64 - 1) as usize;
            }
        }
    }
}

pub(crate) fn handle_click(app: &App, ui: &mut Ui, x: u16, y: u16, hits: &[Hit]) {
    let Some(h) = hits.iter().find(|h| y == h.y && x >= h.x && x < h.x + h.w) else { return };
    let (hx, hw, f, index) = (h.x, h.w, h.control, h.index);
    ui.focus = f;
    let frac = if hw > 1 { (x - hx) as f32 / (hw - 1) as f32 } else { 0.0 };
    if is_choice(f) {
        open_popup(app, ui);
        return;
    }
    match (f, index) {
        (ControlId::Res, i) => {
            ui.cursor = i as usize;
            apply_res(app, i as usize);
        }
        (ControlId::LowLight, _) => toggle_lowlight(app),
        (ControlId::Torch, _) => toggle_torch(app),
        (ControlId::RecStore, _) => {
            app.toggle_store_mode();
        }
        (ControlId::RecBlank, _) => toggle_blank_on_record(app),
        (ControlId::Mic, _) => toggle_mic(app),
        (ControlId::AutoFrame, _) => toggle_autoframe(app),
        (ControlId::ExpMode, _) => toggle_manual(app),
        (ControlId::Focus, 0) => toggle_focus_auto(app),
        (ControlId::Focus, _) => set_focus(app, (frac * 100.0).round() as i32),
        (ControlId::Wb, _) => step_wb(app, 1),
        (ControlId::Bitrate, _) => {
            let Some(st) = phone_settings(app) else { return };
            let steps = bitrate_steps(st.max_mbps);
            let i = (frac * (steps.len() - 1) as f32).round() as usize;
            set_bitrate(app, steps[i.min(steps.len() - 1)]);
        }
        (ControlId::Zoom, _) => {
            let Some(st) = phone_settings(app) else { return };
            // Logarithmic slider: equal distances are equal zoom factors.
            set_zoom(app, st.zoom.range.min * (st.zoom.range.max / st.zoom.range.min).powf(frac));
        }
        (ControlId::Gain, _) => {
            let Some(st) = phone_settings(app) else { return };
            set_gain(app, i32::at(&st.gain.range, frac));
        }
        (ControlId::Ev, _) => {
            let Some(st) = phone_settings(app) else { return };
            set_ev(app, st.ev.range.min + frac * (st.ev.range.max - st.ev.range.min));
        }
        (ControlId::Iso, _) => {
            let Some(st) = phone_settings(app) else { return };
            if st.manual.value && st.iso.range.min > 0 {
                // Logarithmic, like the zoom slider.
                let r = st.iso.range.max as f64 / st.iso.range.min as f64;
                set_iso(app, (st.iso.range.min as f64 * r.powf(frac as f64)).round() as u32);
            } else {
                set_iso(app, st.iso.value);
            }
        }
        (ControlId::Shutter, _) => {
            let Some(st) = phone_settings(app) else { return };
            if st.manual.value && st.shutter_us.range.min > 0 {
                let r = st.shutter_us.range.max as f64 / st.shutter_us.range.min as f64;
                set_shutter(app, (st.shutter_us.range.min as f64 * r.powf(frac as f64)).round() as u64);
            } else {
                set_shutter(app, st.shutter_us.value);
            }
        }
        _ => {}
    }
}

/// The control that stands for a panel while it is folded: Tab lands on it and the header shows the focus.
fn first_control(p: Panel) -> ControlId {
    CONTROLS.iter().find(|c| c.panel == p).map_or(ControlId::Profile, |c| c.id)
}

/// True when the focus is on a folded panel, which Enter or Right then opens.
pub(crate) fn focus_on_folded(ui: &Ui) -> bool {
    ui.collapsed.contains(&control_def(ui.focus).panel)
}

/// Folds or unfolds a collapsible panel. Folding it moves focus off its hidden controls.
pub(crate) fn toggle_panel(ui: &mut Ui, p: Panel) {
    if !collapsible(p) {
        return;
    }
    if let Some(i) = ui.collapsed.iter().position(|c| *c == p) {
        ui.collapsed.remove(i);
    } else {
        ui.collapsed.push(p);
        if control_def(ui.focus).panel == p {
            ui.focus = first_control(p);
        }
    }
}

pub(crate) fn cycle_focus(ui: &mut Ui, back: bool, image: bool, record: bool) {
    let mut order = tab_order(image, record);
    order.retain(|f| {
        let p = control_def(*f).panel;
        !ui.collapsed.contains(&p) || *f == first_control(p)
    });
    let i = order.iter().position(|f| *f == ui.focus).unwrap_or(0);
    let n = order.len();
    ui.focus = order[(i + if back { n - 1 } else { 1 }) % n];
}

#[cfg(test)]
mod tests {
    use super::super::test::{app, expect_nothing, logged, next_command, phone};
    use super::*;
    use crate::settings::{Cap, GAIN_MAX, GAIN_MIN, Num, Range, Settings};

    /// Every numeric control goes through one apply path: clamp into the range the phone reported,
    /// send only a real change, and remember the value only once the phone has it.
    #[test]
    fn numeric_controls_clamp_before_reaching_the_phone() {
        let app = app();
        let mut peer = phone(
            &app,
            Settings {
                manual: Cap { value: true, supported: true },
                iso: Num { value: 100, range: Range { min: 50, max: 6400, step: 0 } },
                gain: Num { value: 3, range: Range { min: GAIN_MIN, max: GAIN_MAX, step: 0 } },
                ev: Num { value: 0.0, range: Range { min: -2.0, max: 2.0, step: 0.5 } },
                ..Default::default()
            },
        );

        set_iso(&app, 10_000);
        assert_eq!(next_command(&mut peer), serde_json::json!({ "iso": 6400 }), "clamped to the top of the phone's range");
        assert_eq!(app.settings().unwrap().iso.value, 6400);

        set_iso(&app, 6400);
        expect_nothing(&mut peer);

        // Exposure compensation is refused while exposure is manual, so the phone hears nothing.
        set_ev(&app, 1.0);
        expect_nothing(&mut peer);
        assert!(logged(&app).iter().any(|l| l.contains("manual exposure")));

        // Gain is the one numeric control whose range is ours rather than the phone's.
        set_gain(&app, 999);
        assert_eq!(next_command(&mut peer), serde_json::json!({ "gain_db": 36 }));
        set_gain(&app, -999);
        assert_eq!(next_command(&mut peer), serde_json::json!({ "gain_db": -12 }));

        // A camera with no zoom range says so instead of sending a meaningless 0.
        set_zoom(&app, 2.0);
        expect_nothing(&mut peer);
        assert!(logged(&app).iter().any(|l| l.starts_with("zoom not supported")));
    }

    /// The step the phone reports is applied before sending, so the phone never sees a value it
    /// cannot represent.
    #[test]
    fn stepped_controls_send_the_nearest_step() {
        let app = app();
        let mut peer = phone(
            &app,
            Settings { ev: Num { value: 0.0, range: Range { min: -2.0, max: 2.0, step: 0.5 } }, ..Default::default() },
        );
        set_ev(&app, 0.7);
        assert_eq!(next_command(&mut peer), serde_json::json!({ "ev": 0.5 }));
    }

    /// The capture process is spawned before the state lock is taken, so the pipeline is never held
    /// up by it. Whatever the spawn does, the selection and the live capture have to agree.
    #[test]
    fn ext_mic_selection_and_capture_stay_in_step() {
        let app = app();
        apply_choice(&app, ControlId::ExtMic, "alsa_input.does-not-exist", "missing source");
        {
            let st = app.state.lock().unwrap();
            assert_eq!(st.ext_mic.is_some(), st.ext_monitor.is_some(), "a failed source must not stay selected");
        }
        assert!(logged(&app).iter().any(|l| l.starts_with("record mic:") || l.starts_with("cannot capture")));
    }

    /// The UI maths that has no other way of being checked: bitrate steps, audio meters,
    /// shutter labels and the preview geometry.
    #[test]
    fn bitrate_steps_walk_the_table_and_stop_at_the_ends() {
        assert_eq!(next_bitrate(2, 80, true), 4);
        assert_eq!(next_bitrate(15, 80, true), 20);
        assert_eq!(next_bitrate(15, 80, false), 10);
        // A value the phone chose freely still steps onto the nearest table entry.
        assert_eq!(next_bitrate(3, 80, true), 4);
        assert_eq!(next_bitrate(3, 80, false), 2);
        // The ends stay put rather than wrapping.
        assert_eq!(next_bitrate(80, 80, true), 80);
        assert_eq!(next_bitrate(2, 80, false), 2);
        assert_eq!(next_bitrate(0, 80, false), 2);
        // The phone's encoder limit sets the top: standard steps above 80, its own maximum at the end.
        assert_eq!(next_bitrate(80, 130, true), 100);
        assert_eq!(next_bitrate(120, 130, true), 130);
        assert_eq!(next_bitrate(130, 130, true), 130);
        assert_eq!(next_bitrate(30, 45, true), 40);
        assert_eq!(next_bitrate(40, 45, true), 45);
    }

    #[test]
    fn exposure_steps_are_stops_and_thirds_of_stops() {
        assert_eq!(stop_step(100.0, 1, true), 200.0);
        assert_eq!(stop_step(100.0, -1, true), 50.0);
        // A third of a stop: the ISO the phone accepts is the nearest whole number.
        assert_eq!(stop_step(100.0, 1, false).round(), 126.0);
        assert_eq!(stop_step(100.0, -1, false).round(), 79.0);
        // Reversing a step returns to the start, which is what makes the keys feel exact.
        for big in [true, false] {
            assert!((stop_step(stop_step(400.0, 1, big), -1, big) - 400.0).abs() < 1e-9);
        }
    }

    #[test]
    fn phone_mic_clears_the_external_capture() {
        let app = app();
        apply_choice(&app, ControlId::ExtMic, "", "Phone mic");
        {
            let st = app.state.lock().unwrap();
            assert!(st.ext_mic.is_none());
            assert!(st.ext_monitor.is_none());
        }
        assert!(logged(&app).iter().any(|l| l.starts_with("record mic: Phone mic")));
    }
}
