//! One error type for everything outside the session loop that can fail: helper programs,
//! the loopback device and the file system.
//!
//! The rule is that an error carries the words that explain it. ffmpeg and `pactl` write the
//! actual reason to stderr, and an `io::Error` is meaningless without knowing which file was
//! being opened, so both are captured in the variant rather than dropped at the call site.
//! The session loop keeps `io::Result` because it genuinely branches on `ErrorKind`
//! (disconnect, timeout, would-block); nothing else does.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::Output;

/// A helper program that ran and failed, carrying what it reported.
#[derive(Debug)]
pub struct Failed {
    pub program: String,
    /// How it exited, e.g. `exit status 1`.
    pub status: String,
    /// Its last words: the tail of stderr, or stdout for the tools that write there.
    pub detail: String,
}

#[derive(Debug)]
pub enum Error {
    /// A helper program ran and failed.
    Child(Failed),
    /// A program this one needs is not installed.
    Missing(String),
    /// The v4l2loopback device is missing or in a state that cannot be used.
    Device(String),
    /// A file could not be created or written: what was being done, and the OS error.
    Io { what: String, source: io::Error },
    /// A recording could not be muxed. The spooled streams are left on disk so they can be
    /// muxed by hand instead of being thrown away with the diagnosis.
    Mux { source: Failed, kept: PathBuf },
}

impl Error {
    pub fn io(what: impl Into<String>, source: io::Error) -> Self {
        Error::Io { what: what.into(), source }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Child(e) => write!(f, "{} failed ({}): {}", e.program, e.status, e.detail),
            Error::Missing(p) => write!(f, "{p} not found in PATH"),
            Error::Device(m) => f.write_str(m),
            Error::Io { what, source } => write!(f, "{what}: {source}"),
            Error::Mux { source, kept } => {
                write!(f, "ffmpeg failed ({}): {} - raw data kept as {}", source.status, source.detail, kept.display())
            }
        }
    }
}

impl std::error::Error for Error {}

/// The last few non-empty lines of a failed child's output, on one line: ffmpeg ends with the
/// useful error and fills the rest with a repetition of its own command line.
pub fn tail(o: &Output) -> String {
    let text = String::from_utf8_lossy(if o.stderr.is_empty() { &o.stdout } else { &o.stderr });
    let mut lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.len() > 3 {
        lines = lines.split_off(lines.len() - 3);
    }
    if lines.is_empty() {
        "(no output)".to_string()
    } else {
        lines.join(" | ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(script: &str) -> Output {
        Command::new("sh").args(["-c", script]).output().expect("sh")
    }

    #[test]
    fn a_failed_program_is_reported_with_its_own_words() {
        // ffmpeg repeats its own banner; the last lines are the diagnosis.
        let o = sh("printf 'ffmpeg version x\nthe input file\nsome noise\nincompatible audio stream\n' >&2; exit 1");
        assert_eq!(tail(&o), "the input file | some noise | incompatible audio stream");
        // Some tools report on stdout instead.
        assert_eq!(tail(&sh("printf 'no such module\n'; exit 1")), "no such module");
        // Nothing useful to say, said plainly.
        assert_eq!(tail(&sh("exit 1")), "(no output)");
    }

    #[test]
    fn errors_say_what_was_attempted() {
        let e = Error::io("creating /tmp/rec.part", io::Error::from_raw_os_error(28));
        assert_eq!(e.to_string(), "creating /tmp/rec.part: No space left on device (os error 28)");
        let child = Failed { program: "pactl".into(), status: "exit status 1".into(), detail: "no such module".into() };
        assert_eq!(Error::Child(child).to_string(), "pactl failed (exit status 1): no such module");
        let mux = Error::Mux { source: Failed { program: "ffmpeg".into(), status: "exit status 1".into(), detail: "bad".into() }, kept: PathBuf::from("/x.part") };
        assert_eq!(mux.to_string(), "ffmpeg failed (exit status 1): bad - raw data kept as /x.part");
        assert_eq!(Error::Missing("ffmpeg".into()).to_string(), "ffmpeg not found in PATH");
    }
}
