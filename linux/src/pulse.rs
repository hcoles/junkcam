//! PulseAudio plumbing: the virtual microphone and input-source listing.

use crate::error::Error;
use crate::proc::{run, which};

const SINK: &str = "junkcam_sink";
const SOURCE: &str = "junkcam_mic";

/// Name of a phone slot's null sink. Slot 0 keeps the original names; each further phone gets its
/// own sink and microphone so their audio is never mixed.
pub fn sink_name(slot: usize) -> String {
    if slot == 0 { SINK.to_string() } else { format!("{SINK}_{slot}") }
}

pub fn source_name(slot: usize) -> String {
    if slot == 0 { SOURCE.to_string() } else { format!("{SOURCE}_{slot}") }
}

/// What applications list the microphone as.
pub fn mic_description(slot: usize) -> String {
    if slot == 0 { "Junk-Cam-Microphone".to_string() } else { format!("Junk-Cam-Microphone-{}", slot + 1) }
}

fn pactl(args: &[&str]) -> Result<String, Error> {
    run("pactl", args)
}

/// The PulseAudio modules this process loaded; they are unloaded (newest first) on drop.
#[derive(Default)]
pub struct PulseModules(Vec<String>);

impl PulseModules {
    /// Null sink + remapped source so applications see a real microphone. The error says why
    /// not, which used to be discarded and reported as plain "audio disabled".
    pub fn setup_mic(&mut self, slot: usize) -> Result<(), Error> {
        if !which("pactl") || !which("pacat") {
            return Err(Error::Missing("pactl/pacat (virtual microphone)".into()));
        }
        let has = |kind: &str, name: &str| -> Result<bool, Error> {
            Ok(pactl(&["list", "short", kind])?.lines().any(|l| l.split('\t').nth(1) == Some(name)))
        };
        let (sink, source) = (sink_name(slot), source_name(slot));
        if !has("sinks", &sink)? {
            self.load_null_sink(&sink, slot)?;
        }
        if !has("sources", &source)? {
            self.load_remap_source(&sink, &source, slot)?;
        }
        Ok(())
    }

    fn load(&mut self, args: &[&str]) -> Result<(), Error> {
        self.0.push(pactl(args)?);
        Ok(())
    }

    fn load_null_sink(&mut self, sink: &str, slot: usize) -> Result<(), Error> {
        let desc = if slot == 0 { "Junk-Cam-Audio".to_string() } else { format!("Junk-Cam-Audio-{}", slot + 1) };
        self.load(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={sink}"),
            &format!("sink_properties=device.description={desc}"),
        ])
    }

    fn load_remap_source(&mut self, sink: &str, source: &str, slot: usize) -> Result<(), Error> {
        self.load(&[
            "load-module",
            "module-remap-source",
            &format!("master={sink}.monitor"),
            &format!("source_name={source}"),
            &format!("source_properties=device.description={}", mic_description(slot)),
        ])
    }
}

impl Drop for PulseModules {
    fn drop(&mut self) {
        for m in self.0.iter().rev() {
            // Unloading at exit cannot do anything with a failure beyond reporting it, and the
            // terminal is gone by then.
            let _ = pactl(&["unload-module", m]);
        }
    }
}

/// Capture sources (excluding monitors) as (source name, label).
pub fn list_sources() -> Result<Vec<(String, String)>, Error> {
    let o = pactl(&["list", "short", "sources"])?;
    Ok(o.lines()
        .filter_map(|l| l.split('\t').nth(1))
        .filter(|n| !n.ends_with(".monitor"))
        .map(|n| (n.to_string(), n.to_string()))
        .collect())
}
