//! The `adb reverse` tunnel, retried until the phone is attached.

use crate::error::Error;
use crate::proc::run;
use crate::state::App;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Serials of the attached devices that are ready for commands, as listed by `adb devices`.
fn attached(list: &str) -> Vec<String> {
    list.lines()
        .skip(1)
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let serial = f.next()?;
            (f.next() == Some("device")).then(|| serial.to_string())
        })
        .collect()
}

/// Runs `adb reverse` for one device. `Ok` or the complaint adb printed.
fn reverse(serial: &str, port: &str) -> Result<(), String> {
    let args = ["-s", serial, "reverse", port, port];
    match run("adb", &args) {
        Ok(_) => Ok(()),
        // "adb:" is already the prefix of the log line, so only the complaint is repeated.
        Err(Error::Child(f)) => Err(f.detail),
        Err(e) => Err(e.to_string()),
    }
}

pub(crate) fn adb_loop(app: Arc<App>) {
    let port = format!("tcp:{}", app.args.port);
    let mut last = String::new();
    while !app.stop.load(Ordering::Relaxed) {
        let (ready, problem) = match run("adb", &["devices"]) {
            Ok(list) => {
                let all = attached(&list);
                let ready: Vec<String> = match &app.args.serial {
                    Some(s) => all.into_iter().filter(|d| d == s).collect(),
                    None => all,
                };
                (ready, None)
            }
            Err(Error::Child(f)) => (vec![], Some(f.detail)),
            Err(e) => (vec![], Some(e.to_string())),
        };
        let mut tunnelled = vec![];
        let mut failed = vec![];
        for serial in &ready {
            match reverse(serial, &port) {
                Ok(()) => tunnelled.push(serial.clone()),
                Err(e) => failed.push(format!("{serial}: {e}")),
            }
        }
        let state = if let Some(p) = problem {
            format!("waiting for phone ({p})")
        } else if !failed.is_empty() {
            format!("waiting for phone ({})", failed.join("; "))
        } else if tunnelled.is_empty() {
            "waiting for phone (no device attached)".to_string()
        } else {
            format!("{} phone(s) connected, tunnel ready", tunnelled.len())
        };
        if state != last {
            app.log(format!("adb: {state}"));
            app.state.lock().unwrap().adb = match tunnelled.len() {
                0 => "no phone".into(),
                1 => "phone attached".into(),
                n => format!("{n} phones attached"),
            };
            last = state;
        }
        for _ in 0..20 {
            if app.stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::attached;

    #[test]
    fn only_ready_devices_are_tunnelled() {
        let out = "List of devices attached\nR58M123\tdevice\nemulator-5554\tdevice\nABCDEF\tunauthorized\nXYZ\toffline\n";
        assert_eq!(attached(out), ["R58M123", "emulator-5554"]);
        assert!(attached("List of devices attached\n").is_empty());
    }
}
