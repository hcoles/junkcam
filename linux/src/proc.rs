//! Subprocess helpers shared by the pipeline and the PulseAudio setup.

use crate::error::{Error, Failed, tail};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long a child gets to exit by itself (after its stdin closes) before it is killed.
const GRACE: Duration = Duration::from_secs(2);

/// Runs a helper program and returns its stdout. A failure carries the exit status and the
/// program's own words, which is the only part of ffmpeg or `pactl` that explains anything.
pub fn run<S: AsRef<std::ffi::OsStr>>(program: &str, args: &[S]) -> Result<String, Error> {
    let o = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| Error::io(format!("{program} failed to start"), e))?;
    if !o.status.success() {
        return Err(Error::Child(Failed {
            program: program.to_string(),
            status: o.status.to_string(),
            detail: tail(&o),
        }));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

pub fn which(tool: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| Path::new(&d).join(tool).is_file()))
        .unwrap_or(false)
}

/// Owns a child process: on drop it closes stdin, waits a short grace period, then kills and reaps it.
pub struct ChildGuard(Child);

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        ChildGuard(child)
    }

    pub fn id(&self) -> u32 {
        self.0.id()
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let c = &mut self.0;
        drop(c.stdin.take());
        let t = Instant::now();
        while t.elapsed() < GRACE && matches!(c.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(20));
        }
        if matches!(c.try_wait(), Ok(None)) {
            c.kill().ok();
            c.wait().ok();
        }
    }
}

/// Reads a child's stderr line by line on a thread until it closes.
pub fn pump_lines(stream: impl Read + Send + 'static, mut on_line: impl FnMut(&str) + Send + 'static) -> JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            on_line(&line);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_helper_is_reported_with_its_exit_and_its_words() {
        let ok = run("sh", &["-c", "printf '  loaded  \n'"]).expect("sh");
        assert_eq!(ok, "loaded");

        let e = run("sh", &["-c", "printf 'no such module\n' >&2; exit 2"]).expect_err("refused");
        let crate::error::Error::Child(f) = &e else { panic!("expected a failed program, got {e}") };
        assert_eq!(f.program, "sh");
        assert!(f.status.contains('2'), "how it exited: {}", f.status);
        assert_eq!(f.detail, "no such module");
    }

    #[test]
    fn a_helper_that_cannot_start_says_which_one() {
        let e = run("definitely-not-a-command", &[] as &[&str]).expect_err("missing");
        assert!(e.to_string().starts_with("definitely-not-a-command failed to start:"), "{e}");
    }
}
