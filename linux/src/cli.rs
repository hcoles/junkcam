//! The command line. Parsed once in `main()`; everything past that reads `App::args`.

use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Clone)]
#[command(about = "Receives the Junk Cam Android stream into a v4l2loopback device + virtual microphone")]
pub struct Args {
    /// v4l2loopback device; repeat for several phones, one device each (default: auto-detect every device)
    #[arg(short, long)]
    pub device: Vec<String>,
    #[arg(short, long, default_value_t = 5556)]
    pub port: u16,
    /// Address to listen on. The default only accepts the USB (`adb reverse`) tunnel; use e.g. 0.0.0.0 to accept
    /// phones over Wi-Fi (enter this computer's address and the port in the phone app). USB phones keep working alongside them.
    #[arg(short, long, default_value = "127.0.0.1")]
    pub bind: std::net::IpAddr,
    /// Only set up the adb tunnel for this device serial (default: every attached phone)
    #[arg(short, long)]
    pub serial: Option<String>,
    /// Don't run `adb reverse` automatically
    #[arg(long)]
    pub no_adb: bool,
    /// Don't create the virtual microphone
    #[arg(long)]
    pub no_audio: bool,
    /// Extra ffmpeg video filters, e.g. scale=1920:1080
    #[arg(long, default_value = "")]
    pub vf: String,
    /// Record mode: save video/audio to numbered MKV files in DIR (default: current directory) instead of
    /// feeding the virtual camera/microphone. Recording starts when space is pressed; space again stops it, and the next press starts the next file.
    #[arg(long, value_name = "DIR", num_args = 0..=1, default_missing_value = ".")]
    pub record: Option<PathBuf>,
    /// Record mode: start in store-then-send mode. Each recording is written to the phone's own storage and sent to this
    /// computer when it stops (the phone then deletes its copy). Toggle live with `o`.
    #[arg(long)]
    pub store: bool,
    /// Record mode: audio delay in milliseconds relative to video (negative = audio earlier). Adjust live with [ and ]
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    pub av_offset: i32,
    /// List loopback devices and exit
    #[arg(long)]
    pub list: bool,
    /// Disable the terminal UI / kitty preview (plain log output)
    #[arg(long)]
    pub no_preview: bool,
    /// Show the preview even when other programs have the device open
    #[arg(long)]
    pub preview_always: bool,
    /// Preview width in pixels sent to the terminal
    #[arg(long, default_value_t = 480)]
    pub preview_width: u32,
    /// Preview frames per second
    #[arg(long, default_value_t = 8)]
    pub preview_fps: u32,
    /// Hide the exposure / ISO / shutter / white-balance controls; the phone's camera stays fully automatic
    #[arg(long)]
    pub no_image_controls: bool,
}
