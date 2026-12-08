//! The phone's command channel: the single writer for the socket the session thread accepted.

use crate::wire::Command;
use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

/// Handle on the connected phone's command socket. Cloned freely and cheap: the UI writes control
/// changes to it and the pipeline writes the profile it needs for recording, so both are clients of
/// this type rather than of each other.
#[derive(Clone)]
pub struct PhoneLink {
    conn: Arc<Mutex<TcpStream>>,
}

impl PhoneLink {
    pub fn new(conn: TcpStream) -> PhoneLink {
        PhoneLink { conn: Arc::new(Mutex::new(conn)) }
    }

    /// Encodes one command and writes it. A phone that has gone away reports an error here; the
    /// session thread is the one that notices and tears the session down.
    pub fn send(&self, cmd: &Command) -> io::Result<()> {
        self.conn.lock().unwrap().write_all(&cmd.encode()?)
    }
}

#[cfg(test)]
mod tests {
    use super::PhoneLink;
    use crate::wire::Command;
    use std::io::Read;

    /// The link is the only writer, so what the phone sees is exactly `Command::encode`.
    #[test]
    fn send_writes_one_framed_command() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let link = PhoneLink::new(std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap());
        let mut peer = l.accept().unwrap().0;
        let want = [
            Command { mbps: Some(40), ..Default::default() }.encode().unwrap(),
            Command { zoom: Some(2.0), ..Default::default() }.encode().unwrap(),
        ]
        .concat();
        link.send(&Command { mbps: Some(40), ..Default::default() }).unwrap();
        link.send(&Command { zoom: Some(2.0), ..Default::default() }).unwrap();

        let mut got = vec![0u8; want.len()];
        peer.read_exact(&mut got).unwrap();
        assert_eq!(got, want, "the phone sees exactly two framed commands");
    }

    /// A phone that has gone away is an error, not a panic.
    #[test]
    fn send_to_a_dropped_phone_fails() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let link = PhoneLink::new(std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap());
        // Dropping the peer closes the connection, but the close only reaches the writer once
        // the kernel has processed it: the first write can still land in the socket buffer.
        drop(l.accept().unwrap().0);
        let mut failed = false;
        for _ in 0..50 {
            if link.send(&Command { mbps: Some(1), ..Default::default() }).is_err() {
                failed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(failed, "a dead phone must be reported to the caller");
    }
}
