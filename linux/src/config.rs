//! Where the streams go: `Output` for video, `AudioOut` for audio, and the one function that
//! decides the second from the first.

use crate::error::Error;
use std::path::PathBuf;

/// Where the video goes. Decided once in `main()`; the rest of the program matches on this type
/// instead of re-testing `args.record`, and "record mode with a device string" is unrepresentable.
#[derive(Clone, Debug)]
pub enum Output {
    /// Feed v4l2loopback devices, which other applications open as webcams. Each connected phone
    /// takes the next free device, so this is also the limit on simultaneous phones.
    Camera { devices: Vec<PathBuf> },
    /// Save numbered MKV files in a directory.
    Record { dir: PathBuf },
}

/// What happens to the phone's audio track. Decided once in `main()`: `--no-audio`, record mode
/// and a virtual microphone that cannot be created are three different answers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AudioOut {
    /// Into the virtual microphone, for applications that record audio.
    VirtualMic,
    /// Into the recorded video file.
    File,
    /// Dropped.
    Off,
}

/// Where the phone's audio goes. `mic` creates the virtual microphone and is only called when the
/// audio would actually go there, so record mode and `--no-audio` never touch PulseAudio.
/// Which audio destination applies, plus the reason the virtual microphone was not usable when
/// that is why the answer is Off. "audio disabled" on its own used to hide a PulseAudio failure.
pub(crate) fn audio_out(no_audio: bool, output: &Output, mic: impl FnOnce() -> Result<(), Error>) -> (AudioOut, Option<String>) {
    if no_audio {
        (AudioOut::Off, None)
    } else if matches!(output, Output::Record { .. }) {
        (AudioOut::File, None)
    } else {
        match mic() {
            Ok(()) => (AudioOut::VirtualMic, None),
            Err(e) => (AudioOut::Off, Some(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{audio_out, AudioOut, Output};
    use crate::error::Error;
    use std::path::PathBuf;

    fn camera() -> Output {
        Output::Camera { devices: vec![PathBuf::from("/dev/video0")] }
    }

    fn record() -> Output {
        Output::Record { dir: PathBuf::from("/tmp/junkcam") }
    }

    #[test]
    fn audio_destination() {
        let calls = std::cell::Cell::new(0u32);
        let mic = || {
            calls.set(calls.get() + 1);
            Ok(())
        };
        assert_eq!(audio_out(false, &camera(), mic), (AudioOut::VirtualMic, None));
        assert_eq!(calls.get(), 1, "camera mode creates the virtual microphone");

        // Record mode writes audio into the file and must not touch PulseAudio at all.
        assert_eq!(audio_out(false, &record(), mic), (AudioOut::File, None));
        assert_eq!(calls.get(), 1, "record mode never loads PulseAudio modules");

        assert_eq!(
            audio_out(true, &camera(), || panic!("--no-audio must not load modules")),
            (AudioOut::Off, None)
        );
        assert_eq!(audio_out(true, &record(), || Ok(())), (AudioOut::Off, None));
        // No pactl/pacat, or the modules were refused: the reason reaches the log instead of the bin.
        let (dest, why) = audio_out(false, &camera(), || Err(Error::Missing("pactl".into())));
        assert_eq!(dest, AudioOut::Off);
        assert_eq!(why.as_deref(), Some("pactl not found in PATH"));
    }
}
