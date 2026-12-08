//! Store-then-send recording. The phone writes the packets it would have streamed to a file on
//! its own storage, so a weak link cannot damage the recording, then sends the file when the
//! recording stops. The file is received into `<prefix>NNNN.ucrec`, acknowledged once it is on
//! disk and intact, and replayed through the ordinary [`Recorder`] to become the usual MKV.
//!
//! The file is `"UREC"`, a version byte, a u32 JSON length and a JSON [`FileHeader`], followed by
//! packets in exactly the stream's framing (`u8 type, u64 pts_us, u32 length, payload`). Keep in
//! sync with `StoreRecorder.kt` and `PROTOCOL.md`.

use crate::error::Error;
use crate::record::{AudioFmt, Recorder};
use crate::wire::{self, FLAG_CONFIG, TYPE_AUDIO, TYPE_MASK, TYPE_VIDEO};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Extension of a received recording that has not been remuxed yet.
pub const EXT: &str = "ucrec";

const MAGIC: &[u8; 4] = b"UREC";
const VERSION: u8 = 1;

const CRC_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// CRC-32 (IEEE), the same as `java.util.zip.CRC32` on the phone.
pub struct Crc32(u32);

impl Crc32 {
    pub fn new() -> Self {
        Crc32(!0)
    }

    pub fn update(&mut self, data: &[u8]) {
        for b in data {
            self.0 = CRC_TABLE[((self.0 ^ *b as u32) & 0xff) as usize] ^ (self.0 >> 8);
        }
    }

    pub fn finish(&self) -> u32 {
        !self.0
    }
}

/// The `FILE_BEGIN` JSON: which file is coming and how big it is.
#[derive(Deserialize)]
struct Offer {
    name: String,
    size: u64,
}

/// A recording being received from the phone, written straight to disk.
pub struct Incoming {
    /// The phone's name for the file, which the acknowledgement quotes back.
    pub name: String,
    pub path: PathBuf,
    size: u64,
    got: u64,
    crc: Crc32,
    out: BufWriter<File>,
}

impl Incoming {
    pub fn begin(path: PathBuf, offer_json: &[u8]) -> Result<Incoming, Error> {
        let offer: Offer = serde_json::from_slice(offer_json)
            .map_err(|e| Error::io("reading the phone's file offer", io::Error::new(io::ErrorKind::InvalidData, e)))?;
        let file = File::create(&path).map_err(|e| Error::io(format!("creating {}", path.display()), e))?;
        Ok(Incoming { name: offer.name, path, size: offer.size, got: 0, crc: Crc32::new(), out: BufWriter::with_capacity(1 << 20, file) })
    }

    pub fn chunk(&mut self, data: &[u8]) -> io::Result<()> {
        self.got += data.len() as u64;
        self.crc.update(data);
        self.out.write_all(data)
    }

    /// Gives up on the file, deleting what arrived.
    pub fn discard(self) {
        drop(self.out);
        fs::remove_file(&self.path).ok();
    }

    /// Whole percent received.
    pub fn percent(&self) -> u8 {
        (self.got * 100 / self.size.max(1)).min(100) as u8
    }

    /// Checks the file against the size the phone offered and its CRC. A damaged file is deleted,
    /// so the phone's resend cannot be mistaken for it.
    pub fn finish(mut self, crc: &[u8]) -> Result<PathBuf, String> {
        let flushed = self.out.flush().and_then(|()| self.out.get_ref().sync_all());
        let want = <[u8; 4]>::try_from(crc).map(u32::from_be_bytes).ok();
        let problem = if let Err(e) = flushed {
            Some(format!("{}: {e}", self.path.display()))
        } else if self.got != self.size {
            Some(format!("got {} of {} bytes", self.got, self.size))
        } else if want != Some(self.crc.finish()) {
            Some("checksum mismatch".to_string())
        } else {
            None
        };
        match problem {
            None => Ok(self.path),
            Some(p) => {
                fs::remove_file(&self.path).ok();
                Err(p)
            }
        }
    }
}

/// What the phone knew about the stream when it began the file.
#[derive(Deserialize)]
#[serde(default)]
pub struct FileHeader {
    pub codec: String,
    pub fps: u32,
    pub audio: bool,
    pub sample_rate: u32,
    pub channels: u32,
    /// Video and audio timestamps share one clock, so their first values give the A/V offset.
    pub clock_sync: bool,
}

impl Default for FileHeader {
    fn default() -> Self {
        FileHeader { codec: "h264".into(), fps: 30, audio: false, sample_rate: 48000, channels: 1, clock_sync: false }
    }
}

pub struct Packet {
    pub kind: u8,
    pub flags: u8,
    pub pts_us: u64,
    pub payload: Vec<u8>,
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

pub fn read_header(r: &mut impl Read) -> io::Result<FileHeader> {
    let mut head = [0u8; 9];
    r.read_exact(&mut head)?;
    if &head[..4] != MAGIC || head[4] != VERSION {
        return Err(invalid("not a Junk Cam recording"));
    }
    let n = u32::from_be_bytes(head[5..9].try_into().unwrap()) as usize;
    if n > wire::MAX_HEADER_JSON {
        return Err(invalid("bad header"));
    }
    let mut json = vec![0u8; n];
    r.read_exact(&mut json)?;
    serde_json::from_slice(&json).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The next packet, or `None` at the end. A phone that died mid-write leaves a torn last packet,
/// which ends the recording instead of failing it.
pub fn read_packet(r: &mut impl Read) -> io::Result<Option<Packet>> {
    let mut head = [0u8; 13];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(head[9..13].try_into().unwrap()) as usize;
    if len > wire::MAX_PACKET {
        return Err(invalid("oversized packet"));
    }
    let mut payload = vec![0u8; len];
    match r.read_exact(&mut payload) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    Ok(Some(Packet { kind: head[0] & TYPE_MASK, flags: head[0] & !TYPE_MASK, pts_us: u64::from_be_bytes(head[1..9].try_into().unwrap()), payload }))
}

/// Remuxes a received recording to `dst`, deleting `src` once the MKV exists.
pub fn replay(src: &Path, dst: PathBuf, offset_ms: i32) -> Result<Vec<String>, Error> {
    let io_err = |what: &str, e: io::Error| Error::io(format!("{what} {}", src.display()), e);
    let mut r = BufReader::with_capacity(1 << 20, File::open(src).map_err(|e| io_err("opening", e))?);
    let h = read_header(&mut r).map_err(|e| io_err("reading", e))?;
    let afmt = h.audio.then_some(AudioFmt { rate: h.sample_rate, channels: h.channels });
    let mut rec = Recorder::start(dst, &h.codec, h.fps, afmt, None, h.clock_sync)?;
    rec.use_pts_for_duration();
    let mut result = Ok(());
    while let Some(p) = read_packet(&mut r).map_err(|e| io_err("reading", e))? {
        let payload = Arc::new(p.payload);
        match p.kind {
            TYPE_VIDEO => {
                if !rec.video(payload, p.flags & FLAG_CONFIG == 0, p.pts_us) {
                    result = Err(Error::io("writing the recording", io::Error::other(rec.write_error().unwrap_or_else(|| "writer stopped".into()))));
                    break;
                }
            }
            TYPE_AUDIO => rec.audio(payload, p.pts_us),
            _ => {}
        }
    }
    // Finishing also closes the spools, so it runs even when writing failed.
    let finished = rec.finish(offset_ms);
    result?;
    let mut warnings = finished?;
    if let Err(e) = fs::remove_file(src) {
        warnings.push(format!("could not remove {}: {e}", src.display()));
    }
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(kind: u8, pts: u64, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![kind];
        v.extend(pts.to_be_bytes());
        v.extend((payload.len() as u32).to_be_bytes());
        v.extend(payload);
        v
    }

    fn file(header: &str, packets: &[Vec<u8>]) -> Vec<u8> {
        let mut v = b"UREC\x01".to_vec();
        v.extend((header.len() as u32).to_be_bytes());
        v.extend(header.as_bytes());
        for p in packets {
            v.extend(p);
        }
        v
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        let mut c = Crc32::new();
        c.update(b"1234");
        c.update(b"56789");
        assert_eq!(c.finish(), 0xCBF4_3926, "the phone's java.util.zip.CRC32 must agree");
    }

    #[test]
    fn a_file_reads_back_as_header_then_packets() {
        let bytes = file(r#"{"codec":"hevc","fps":60,"audio":true,"clock_sync":true}"#, &[
            packet(TYPE_VIDEO | FLAG_CONFIG, 7, b"params"),
            packet(TYPE_AUDIO, 9, b"pcm"),
        ]);
        let mut r = &bytes[..];
        let h = read_header(&mut r).unwrap();
        assert_eq!((h.codec.as_str(), h.fps, h.audio, h.clock_sync, h.sample_rate), ("hevc", 60, true, true, 48000));
        let p = read_packet(&mut r).unwrap().unwrap();
        assert_eq!((p.kind, p.flags, p.pts_us, p.payload.as_slice()), (TYPE_VIDEO, FLAG_CONFIG, 7, &b"params"[..]));
        assert_eq!(read_packet(&mut r).unwrap().unwrap().kind, TYPE_AUDIO);
        assert!(read_packet(&mut r).unwrap().is_none());
    }

    #[test]
    fn a_torn_last_packet_ends_the_recording_quietly() {
        let mut bytes = file("{}", &[packet(TYPE_VIDEO, 1, b"whole")]);
        bytes.extend(&packet(TYPE_VIDEO, 2, b"torn off")[..15]);
        let mut r = &bytes[..];
        read_header(&mut r).unwrap();
        assert!(read_packet(&mut r).unwrap().is_some());
        assert!(read_packet(&mut r).unwrap().is_none());
    }

    #[test]
    fn something_else_is_not_a_recording() {
        assert!(read_header(&mut &b"RIFF\x00\x00\x00\x00\x00\x00\x00"[..]).is_err());
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("junkcam-store-{tag}-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_received_file_is_kept_only_when_it_is_whole_and_matches_its_checksum() {
        let d = dir("incoming");
        let mut crc = Crc32::new();
        crc.update(b"hello world");
        let good = crc.finish().to_be_bytes();
        let offer = br#"{"name":"a.ucrec","size":11}"#;

        let mut i = Incoming::begin(d.join("ok.ucrec"), offer).unwrap();
        i.chunk(b"hello ").unwrap();
        assert_eq!(i.percent(), 54);
        i.chunk(b"world").unwrap();
        assert_eq!(i.name, "a.ucrec");
        let path = i.finish(&good).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"hello world");

        let mut i = Incoming::begin(d.join("bad.ucrec"), offer).unwrap();
        i.chunk(b"hello wxrld").unwrap();
        assert_eq!(i.finish(&good).unwrap_err(), "checksum mismatch");
        assert!(!d.join("bad.ucrec").exists(), "a damaged copy must not be left to look like a recording");

        let mut i = Incoming::begin(d.join("short.ucrec"), offer).unwrap();
        i.chunk(b"hello").unwrap();
        assert_eq!(i.finish(&good).unwrap_err(), "got 5 of 11 bytes");
        fs::remove_dir_all(&d).ok();
    }
}
