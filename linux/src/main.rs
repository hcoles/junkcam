//! Junk Cam receiver: takes the H.264/HEVC stream an Android phone sends over `adb reverse`,
//! writes it into a v4l2loopback device so any Linux program sees a webcam, and plays the phone's
//! microphone through a PulseAudio sink. The terminal UI is a preview plus live controls.
//!
//! The modules split by what they own: `cli` the command line, `config` where the streams go,
//! `settings` the phone's control values, `state` the shared state split by lifetime, `wire` the
//! protocol, `phone` the socket, `pipeline` the ffmpeg children, `record` the recorder and the
//! extra-microphone capture, `store` recordings made on the phone and sent afterwards, `session` one
//! connected phone, `devices` the video device, `pulse`
//! the virtual microphone, `proc` child-process lifetimes, `adb` the tunnel, `ui` the terminal.

mod adb;
mod cli;
mod config;
mod devices;
mod error;
mod phone;
mod profile;
mod pipeline;
mod proc;
mod pulse;
mod record;
mod session;
mod settings;
mod state;
mod store;
mod ui;
mod wire;

use crate::adb::adb_loop;
use crate::cli::Args;
use crate::config::{audio_out, AudioOut, Output};
use crate::devices::{device_users_loop, list_loopback_devices, pick_devices};
use crate::error::Error;
use crate::proc::which;
use crate::pulse::{mic_description, source_name, PulseModules};
use crate::state::{App, AppState};
use clap::Parser;
use std::fs;
use std::io::IsTerminal;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn main() {
    let mut args = Args::parse();
    // Listening on every address still accepts the adb tunnel (it dials loopback), so USB and Wi-Fi
    // phones can be connected at the same time. Without adb installed that is just Wi-Fi.
    if !args.bind.is_loopback() && !args.no_adb && !which("adb") {
        eprintln!("adb not found: only phones connecting over Wi-Fi will work");
        args.no_adb = true;
    }
    if args.list {
        for (p, n) in list_loopback_devices() {
            println!("{p} {n}");
        }
        return;
    }
    let mut tools = vec!["ffmpeg"];
    if !args.no_adb {
        tools.push("adb");
    }
    for t in tools {
        if !which(t) {
            eprintln!("{}", Error::Missing(t.into()));
            std::process::exit(1);
        }
    }
    let output = match &args.record {
        Some(dir) => {
            if let Err(e) = fs::create_dir_all(dir) {
                eprintln!("{}", Error::io(format!("creating {}", dir.display()), e));
                std::process::exit(1);
            }
            Output::Record { dir: dir.clone() }
        }
        None => Output::Camera {
            devices: pick_devices(&args.device).unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(1);
            }),
        },
    };

    // Bind before touching audio so a busy port doesn't leave modules behind.
    let listener = TcpListener::bind((args.bind, args.port)).unwrap_or_else(|e| {
        eprintln!("cannot listen on port {}: {e} (is another receiver running?)", args.port);
        std::process::exit(1);
    });
    listener.set_nonblocking(true).unwrap();

    let mut modules = PulseModules::default();
    // The virtual microphone is only created when something other than a recording would consume the audio.
    // Later phones get their own microphone when they connect.
    let (audio, mic_err) = audio_out(args.no_audio, &output, || modules.setup_mic(0));
    let tty = !args.no_preview && std::io::stdout().is_terminal();
    let app = Arc::new(App {
        args: args.clone(),
        output: output.clone(),
        audio,
        stop: AtomicBool::new(false),
        state: Mutex::new(AppState { tty, av_offset_ms: args.av_offset, store_mode: args.store, ..Default::default() }),
        sessions: Mutex::new(vec![]),
        selected: AtomicU32::new(0),
        next_id: AtomicU32::new(1),
        pulse: Mutex::new(modules),
    });
    {
        let a = app.clone();
        ctrlc::set_handler(move || a.stop.store(true, Ordering::Relaxed)).ok();
    }
    match &output {
        Output::Record { dir } => app.log(format!("record mode: saving to {} (press space to start/stop)", dir.display())),
        Output::Camera { devices } => {
            let list: Vec<_> = devices.iter().map(|d| d.display().to_string()).collect();
            app.log(format!("video device(s), one per phone: {}", list.join(", ")));
        }
    }
    app.log(match audio {
        AudioOut::File => "recording audio to file".to_string(),
        AudioOut::VirtualMic => format!("virtual microphone ready: '{}' ({})", source_name(0), mic_description(0)),
        AudioOut::Off => "audio disabled".to_string(),
    });
    if let Some(e) = mic_err {
        app.log(format!("virtual microphone unavailable: {e}"));
    }
    app.log(format!("listening on {}; start streaming from the phone app", SocketAddr::new(args.bind, args.port)));

    let mut threads = vec![];
    if !args.no_adb {
        let a = app.clone();
        threads.push(thread::spawn(move || adb_loop(a)));
    }
    if matches!(output, Output::Camera { .. }) {
        let a = app.clone();
        threads.push(thread::spawn(move || device_users_loop(a)));
    }
    {
        let a = app.clone();
        threads.push(thread::spawn(move || session::serve(a, listener)));
    }

    if tty {
        ui::run(&app);
    } else {
        while !app.stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
        }
    }
    app.stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().ok();
    }
    // Stops the extra-mic capture before exit.
    let monitor = app.state.lock().unwrap().ext_monitor.take();
    drop(monitor);
    let modules = std::mem::take(&mut *app.pulse.lock().unwrap());
    drop(modules);
}
