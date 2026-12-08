//! Terminal UI: a kitty-graphics video preview plus mouse and keyboard control of the phone.
//!
//! The split is by what a file knows: `model` what exists and what is visible, `draw` how it is
//! painted, `kitty` how a frame reaches the screen, `apply` what a control sends to the phone.
//! This file owns the event loop: read input, rebuild the view from shared state, redraw only what
//! changed.

mod apply;
mod draw;
mod kitty;
mod model;

use apply::*;
use draw::*;
use kitty::*;
use model::*;
use crate::state::App;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton,
        MouseEventKind,
    },
    execute, queue,
    style::{Color, Print, SetBackgroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::{self, Write};
use std::sync::atomic::Ordering;
use std::time::Duration;

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = kitty_delete(&mut out);
        let _ = execute!(out, DisableMouseCapture, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

pub fn run(app: &App) {
    let mut out = io::BufWriter::with_capacity(1 << 20, io::stdout());
    if terminal::enable_raw_mode().is_err() {
        app.stop.store(true, Ordering::Relaxed);
        return;
    }
    let _guard = Guard;
    let _ = execute!(out, EnterAlternateScreen, EnableMouseCapture, Hide, Clear(ClearType::All));

    // What each tile showed when it was last drawn, and the newest frame uploaded for it.
    let mut tile_modes: Vec<(u32, Mode)> = vec![];
    let mut last_seqs: std::collections::HashMap<u32, u64> = Default::default();
    let mut last_sel = 0u32;
    let mut last_size = (0u16, 0u16);
    let mut drawn_size = (0u16, 0u16);
    let mut counting = false;
    let mut force = true;
    // The screen is deliberately empty because a recording is running with the blank option on.
    let mut blanked = false;
    // Space was pressed on the blank screen: stay visible until the recording it stops has ended.
    let mut wake = false;
    let mut layout = Layout::default();
    // What is on screen: the loop repaints when the frame it just built differs from it.
    let mut last_view: Option<View> = None;
    let mut last_ui: Option<Ui> = None;
    // Click targets, rebuilt by every draw, and the resolution the UI last followed.
    let mut hits: Vec<Hit> = vec![];
    let mut last_res = (0u32, 0u32, 0u32);
    let mut ui = Ui { focus: ControlId::Res, popup: None, cursor: 0, active: None, level: Meter(0.0), ext_level: Meter(0.0), collapsed: default_collapsed(terminal::size().map_or(24, |s| s.1)) };

    while !app.stop.load(Ordering::Relaxed) {
        if event::poll(Duration::from_millis(40)).unwrap_or(false) {
            match event::read() {
                // While the screen is blank only space (stops the recording, showing the UI) and quit act.
                Ok(Event::Key(k))
                    if blanked
                        && !(k.code == KeyCode::Char(' ')
                            || matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                            || (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL))) => {}
                Ok(Event::Mouse(_)) if blanked => {}
                Ok(Event::Key(k))
                    if k.kind != KeyEventKind::Release
                        && ui.popup.is_some()
                        && !(k.code == KeyCode::Char('q')
                            || (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL))) =>
                {
                    popup_key(app, &mut ui, k.code);
                    force = true;
                }
                Ok(Event::Mouse(m)) if ui.popup.is_some() => {
                    popup_mouse(app, &mut ui, m, layout.popup);
                    force = true;
                }
                Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
                    if (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL))
                        || matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                    {
                        app.stop.store(true, Ordering::Relaxed);
                    }
                    match k.code {
                        KeyCode::Tab | KeyCode::PageDown => cycle_focus(&mut ui, false, image_enabled(app), app.record_mode()),
                        KeyCode::BackTab | KeyCode::PageUp => cycle_focus(&mut ui, true, image_enabled(app), app.record_mode()),
                        KeyCode::Char(d) if d.is_ascii_digit() => {
                            if let Some(c) = CONTROLS.iter().find(|c| c.key == Some(d)) {
                                ui.collapsed.retain(|p| *p != control_def(c.id).panel);
                                ui.focus = c.id;
                            }
                        }
                        KeyCode::Char('s') | KeyCode::Char('S') => toggle_panel(&mut ui, Panel::Source),
                        KeyCode::Char('i') | KeyCode::Char('I') => toggle_panel(&mut ui, Panel::Image),
                        KeyCode::Char('p') | KeyCode::Char('P') => app.select_next(),
                        KeyCode::Char('f') | KeyCode::Char('F') => toggle_focus_auto(app),
                        KeyCode::Char('m') | KeyCode::Char('M') => toggle_mic(app),
                        KeyCode::Char('z') | KeyCode::Char('Z') => cycle_zoom(app),
                        KeyCode::Char('n') | KeyCode::Char('N') => toggle_lowlight(app),
                        KeyCode::Char('t') | KeyCode::Char('T') => toggle_torch(app),
                        KeyCode::Char('a') | KeyCode::Char('A') => toggle_autoframe(app),
                        // Up/down move between options; inside the resolution list they walk its entries first.
                        KeyCode::Up | KeyCode::Char('k') => {
                            if ui.focus == ControlId::Res && ui.cursor > 0 {
                                adjust(app, &mut ui, 1, shift)
                            } else {
                                cycle_focus(&mut ui, true, image_enabled(app), app.record_mode())
                            }
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            let n = app.configs().len();
                            if ui.focus == ControlId::Res && ui.cursor + 1 < n {
                                adjust(app, &mut ui, -1, shift)
                            } else {
                                cycle_focus(&mut ui, false, image_enabled(app), app.record_mode())
                            }
                        }
                        KeyCode::Enter | KeyCode::Right if focus_on_folded(&ui) => {
                            let p = control_def(ui.focus).panel;
                            toggle_panel(&mut ui, p)
                        }
                        KeyCode::Backspace if collapsible(control_def(ui.focus).panel) && !focus_on_folded(&ui) => {
                            let p = control_def(ui.focus).panel;
                            toggle_panel(&mut ui, p)
                        }
                        KeyCode::Right | KeyCode::Char('+') | KeyCode::Char('=') if ui.focus != ControlId::Res => {
                            adjust(app, &mut ui, 1, shift)
                        }
                        KeyCode::Left | KeyCode::Char('-') if ui.focus != ControlId::Res => adjust(app, &mut ui, -1, shift),
                        KeyCode::Char('b') | KeyCode::Char('B') if app.record_mode() => toggle_blank_on_record(app),
                        KeyCode::Char('o') | KeyCode::Char('O') if app.record_mode() => {
                            app.toggle_store_mode();
                        }
                        KeyCode::Char('[') | KeyCode::Char(']') if app.record_mode() => {
                            let step = if shift { 50 } else { 10 };
                            let d = if k.code == KeyCode::Char(']') { step } else { -step };
                            let mut st = app.state.lock().unwrap();
                            st.av_offset_ms += d;
                            let msg = format!("A/V offset {:+}ms (applied when this recording stops)", st.av_offset_ms);
                            drop(st);
                            app.log(msg);
                        }
                        KeyCode::Char(' ') if app.record_mode() => {
                            wake = blanked;
                            // The recorders belong to the session threads; the UI only asks for the toggle.
                            if !app.phone_connected() {
                                app.log("no phone connected");
                            } else if app.toggle_recording() == 0 {
                                app.log("no phone is ticked for recording (r or click its checkbox)");
                            }
                        }
                        KeyCode::Char('r') | KeyCode::Char('R') if app.record_mode() => {
                            if let Some(id) = app.with_session(|s| s.id) {
                                app.toggle_record_box(id);
                            }
                        }
                        KeyCode::Enter | KeyCode::Char(' ') => match ui.focus {
                            ControlId::Res => apply_res(app, ui.cursor),
                            f if is_choice(f) => open_popup(app, &mut ui),
                            ControlId::Mic => toggle_mic(app),
                            ControlId::RecStore => {
                                app.toggle_store_mode();
                            }
                            ControlId::RecBlank => toggle_blank_on_record(app),
                            ControlId::LowLight => toggle_lowlight(app),
                            ControlId::Torch => toggle_torch(app),
                            ControlId::AutoFrame => toggle_autoframe(app),
                            ControlId::Focus => toggle_focus_auto(app),
                            ControlId::ExpMode => toggle_manual(app),
                            _ => {}
                        },
                        _ => {}
                    }
                    force = true;
                }
                Ok(Event::Mouse(m)) => match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        let inside = |(x, y, w, h): (u16, u16, u16, u16)| {
                            m.column >= x && m.column < x + w && m.row >= y && m.row < y + h
                        };
                        let check = layout.checks.iter().find(|(x, y, w, _)| inside((*x, *y, *w, 1)));
                        let tab = layout.tabs.iter().find(|(x, y, w, _)| inside((*x, *y, *w, 1)));
                        let header = layout.headers.iter().find(|(x, y, w, _)| inside((*x, *y, *w, 1)));
                        let tile = layout.previews.iter().find(|(_, r)| inside(*r));
                        if let Some((.., p)) = header {
                            toggle_panel(&mut ui, *p);
                        } else if let Some((.., id)) = check {
                            app.toggle_record_box(*id);
                        } else if let Some((.., id)) = tab {
                            app.selected.store(*id, Ordering::Relaxed);
                        } else if let (Some((id, _)), true) = (tile, m.column < layout.sidebar_x) {
                            app.selected.store(*id, Ordering::Relaxed);
                        } else {
                            handle_click(app, &mut ui, m.column, m.row, &hits);
                        }
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let up = m.kind == MouseEventKind::ScrollUp;
                        if let Some(h) = hits.iter().find(|h| m.row == h.y && m.column >= h.x && m.column < h.x + h.w) {
                            ui.focus = h.control;
                            adjust(app, &mut ui, if up { 1 } else { -1 }, false);
                        }
                    }
                    _ => {}
                },
                Ok(Event::Resize(..)) => force = true,
                _ => {}
            }
        }
        let size = terminal::size().unwrap_or((80, 24));
        let want_blank = app.record_mode() && {
            let rec_running = app.sessions.lock().unwrap().iter().any(|s| s.rec.recording.is_some());
            if !rec_running {
                wake = false;
            }
            rec_running && !wake && app.state.lock().unwrap().blank_on_record
        };
        if want_blank {
            if !blanked {
                blanked = true;
                let _ = kitty_delete(&mut out);
                let _ = queue!(out, SetBackgroundColor(Color::Black), Clear(ClearType::All));
                last_seqs.clear();
                last_view = None;
                last_ui = None;
                tile_modes.clear();
            }
            let _ = out.flush();
            continue;
        }
        if blanked {
            blanked = false;
            force = true;
        }
        if size.0 < 40 || size.1 < 18 {
            let _ = queue!(out, Clear(ClearType::All), MoveTo(0, 0), Print("terminal too small"));
            let _ = out.flush();
            last_size = (0, 0);
            drawn_size = (0, 0);
            layout = Layout::default();
            continue;
        }
        if size != last_size {
            last_size = size;
            force = true;
        }

        let view = {
            // The UI drains the audio peak the audio thread accumulated since the last tick.
            let st = app.state.lock().unwrap();
            let guard = app.sessions.lock().unwrap();
            let sel = app.selected_index(&guard);
            let sess = sel.map(|i| &guard[i]);
            let metrics = sess.map(|s| s.metrics.clone()).unwrap_or_default();
            ui.level = Meter(metrics.take_audio_peak().max(ui.level.0 * 0.85));
            ui.ext_level = Meter(st.ext_monitor.as_ref().map_or(0.0, |m| m.take_level()).max(ui.ext_level.0 * 0.85));
            let mut tiles = vec![];
            let mut frames = vec![];
            for (i, s) in guard.iter().enumerate() {
                let users = s.metrics.users();
                let frame = s.metrics.frame();
                let mode = if !users.is_empty() && !app.args.preview_always {
                    Mode::InUse(users.join(", "))
                } else if frame.is_some() {
                    Mode::Preview
                } else {
                    Mode::Waiting
                };
                tiles.push(Tile {
                    id: s.id,
                    slot: s.slot,
                    mode,
                    selected: Some(i) == sel,
                    recording: s.rec.recording.is_some(),
                    record_box: s.record,
                    countdown: s.rec.armed.map(|t| {
                        crate::record::COUNTDOWN.saturating_sub(t.elapsed()).as_secs_f32().ceil().max(1.0) as u64
                    }),
                    desc: s.desc.clone(),
                    fps: Tenth(s.metrics.video_fps()),
                    mbps: Tenth(s.metrics.video_mbps()),
                });
                frames.push((s.id, frame));
            }
            let countdown = tiles.iter().filter_map(|t| t.countdown).min();
            let rec_active = tiles.iter().filter(|t| t.recording).count();
            let rec_ticked = tiles.iter().filter(|t| t.record_box).count();
            let new_mode = tiles.iter().find(|t| t.selected).map_or(Mode::Waiting, |t| t.mode.clone());
            (
                View {
                    mode: new_mode,
                    session: sess.map(|s| s.desc.clone()),
                    tiles,
                    st: sess.map(|s| s.settings.clone()).unwrap_or_default(),
                    video_fps: Tenth(metrics.video_fps()),
                    mbps_actual: Tenth(metrics.video_mbps()),
                    telemetry: sess.and_then(|s| s.telemetry.clone()),
                    wifi_ip: sess.and_then(|s| s.wifi_ip).map(|ip| ip.to_string()),
                    adb: st.adb.clone(),
                    log: st.lines.iter().rev().take(LOG_LINES as usize).rev().cloned().collect(),
                    configs: sess.map(|s| s.configs.clone()).unwrap_or_default(),
                    av_offset: st.av_offset_ms,
                    countdown,
                    rec_active,
                    rec_ticked,
                    blank_on_record: st.blank_on_record,
                    store_mode: st.store_mode,
                    receiving: guard.iter().filter_map(|s| s.receiving).min(),
                    rec: sess
                        .and_then(|s| s.rec.recording.clone())
                        .map(|(n, t)| (n, t.elapsed().as_secs())),
                    ext_mic: st.ext_mic.clone(),
                    ext_mic_wav: st.ext_mic_wav,
                },
                frames,
            )
        };
        let (view, frames) = view;

        // Track which advertised mode is live, and follow it when a new session starts.
        let res = (view.st.width, view.st.height, view.st.fps);
        if view.session.is_some() && res != last_res {
            last_res = res;
            ui.active = view.configs.iter().position(|c| (c.width, c.height, c.fps) == res);
            if let Some(i) = ui.active {
                ui.cursor = i;
            }
        } else if view.session.is_none() {
            last_res = (0, 0, 0);
            ui.active = None;
        }
        ui.cursor = ui.cursor.min(view.configs.len().saturating_sub(1));

        let sel = view.tiles.iter().find(|t| t.selected).map_or(0, |t| t.id);
        if sel != last_sel {
            // Another phone has other settings, so the option list and followed mode no longer apply.
            last_sel = sel;
            last_res = (0, 0, 0);
            ui.popup = None;
        }
        let modes: Vec<(u32, Mode)> = view.tiles.iter().map(|t| (t.id, t.mode.clone())).collect();
        let full = modes != tile_modes || size != drawn_size || view.countdown.is_some() != counting;
        counting = view.countdown.is_some();
        if full || force || Some(&view) != last_view.as_ref() || Some(&ui) != last_ui.as_ref() {
            if full {
                let _ = kitty_delete(&mut out);
                let _ = queue!(out, SetBackgroundColor(BG), Clear(ClearType::All));
                last_seqs.clear();
            }
            layout = draw(&mut out, app, &view, &ui, size, &mut hits);
            tile_modes = modes;
            drawn_size = size;
            last_view = Some(view.clone());
            last_ui = Some(ui.clone());
            force = false;
        }

        for (i, ((id, (ax, ay, aw, ah)), frame)) in layout.previews.iter().zip(&frames).enumerate() {
            let Some(f) = &frame.1 else { continue };
            let shown = view.tiles.iter().any(|t| t.id == *id && t.mode == Mode::Preview);
            let last = last_seqs.get(id).copied().unwrap_or(0);
            if !shown || *aw == 0 || *ah == 0 || f.seq == last || i >= MAX_TILES {
                continue;
            }
            let (c, r) = fit(f, *aw, *ah);
            let base = IMAGE_ID + 2 * i as u32;
            let img = base + (f.seq & 1) as u32;
            let _ = kitty_show(&mut out, img, f, ax + (aw - c) / 2, ay + (ah - r) / 2, c, r);
            if last != 0 {
                let _ = kitty_delete_id(&mut out, base + 1 - (img - base));
            }
            last_seqs.insert(*id, f.seq);
        }
        let _ = out.flush();
    }
}

#[cfg(test)]
pub(crate) mod test {
    //! Shared fixtures. The UI's parts are only interesting together - a control's apply path, the
    //! panel it appears on and the frame that shows it - so the fixtures live here and each part's
    //! tests reach them through `super::super::test`.

    use super::*;
    use crate::config::{AudioOut, Output};
    use crate::phone::PhoneLink;
    use crate::settings::{Num, Range, Settings};
    use crate::state::Session;
    use crate::wire::Config;
    use clap::Parser;
    use std::io::BufRead;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    /// A frame with something in every part of the screen, for layout and dirty-check tests.
    pub(crate) fn sample_view() -> View {
        View {
            mode: Mode::Preview,
            session: Some("127.0.0.1".to_string()),
            tiles: vec![],
            st: Settings { zoom: Num { value: 1.0, range: Range { min: 1.0, max: 10.0, step: 0.0 } }, ..Default::default() },
            video_fps: Tenth(29.9),
            mbps_actual: Tenth(11.8),
            telemetry: None,
            wifi_ip: None,
            adb: String::new(),
            log: vec!["phone connected".to_string()],
            configs: vec![Config { width: 1280, height: 720, fps: 30 }],
            rec: None,
            av_offset: 0,
            countdown: None,
            rec_active: 0,
            rec_ticked: 0,
            blank_on_record: false,
            store_mode: false,
            receiving: None,
            ext_mic: None,
            ext_mic_wav: false,
        }
    }

    pub(super) fn sample_ui() -> Ui {
        Ui { focus: ControlId::Res, popup: None, cursor: 0, active: Some(0), level: Meter(0.5), ext_level: Meter(0.0), collapsed: vec![] }
    }

    pub(super) fn app() -> App {
        App {
            args: crate::Args::parse_from(["junkcam"]),
            output: Output::Record { dir: PathBuf::from("/tmp") },
            audio: AudioOut::File,
            stop: AtomicBool::new(false),
            state: Mutex::new(Default::default()),
            sessions: Mutex::new(vec![]),
            selected: Default::default(),
            next_id: std::sync::atomic::AtomicU32::new(1),
            pulse: Default::default(),
        }
    }

    pub(super) fn logged(app: &App) -> Vec<String> {
        app.state.lock().unwrap().lines.iter().cloned().collect()
    }

    /// A connected phone, with its command socket readable by the test.
    pub(super) fn phone(app: &App, settings: Settings) -> std::io::BufReader<std::net::TcpStream> {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let conn = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let peer = l.accept().unwrap().0;
        peer.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
        app.sessions.lock().unwrap().push(Session::new("test".into(), PhoneLink::new(conn), settings, vec![], None));
        std::io::BufReader::new(peer)
    }

    /// The next `CMD` line the phone would see, as JSON so the test can name the keys it expects.
    pub(super) fn next_command(peer: &mut impl BufRead) -> serde_json::Value {
        let mut header = String::new();
        peer.read_line(&mut header).unwrap();
        assert_eq!(header.trim(), "CMD");
        let mut json = String::new();
        peer.read_line(&mut json).unwrap();
        serde_json::from_str(json.trim()).unwrap()
    }

    pub(super) fn expect_nothing(peer: &mut impl BufRead) {
        let mut line = String::new();
        match peer.read_line(&mut line) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            other => panic!("expected no command, got {other:?} ({line:?})"),
        }
    }
}
