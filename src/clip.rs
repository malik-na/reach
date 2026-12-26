//! Clipboard helpers: which formats to carry across, and moving bytes
//! through the pipes Wayland hands us.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::proto::Entries;

/// Offered alongside everything Reach puts on the clipboard, so it can
/// tell its own selections from ones copied locally.
pub const MARKER: &str = "application/x-reach";
pub const TEXT: &str = "text/plain;charset=utf-8";
const TEXT_SOURCES: [&str; 5] = [TEXT, "UTF8_STRING", "text/plain", "STRING", "TEXT"];
const TEXT_ALIASES: [&str; 4] = ["text/plain", "UTF8_STRING", "STRING", "TEXT"];
const KEPT_AS_IS: [&str; 3] = ["text/html", "text/uri-list", "x-special/gnome-copied-files"];

pub const MAX_BYTES: usize = 64 << 20;
pub const READ_TIMEOUT: Duration = Duration::from_secs(3);

/// Identifies one clipboard value: the machine it was copied on, and a
/// counter there. Lets machines skip sending what the other side has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub origin: String,
    pub seq: u64,
}

/// Formats to read from a selection offering `mimes`: (offered type, type to send it as).
pub fn pick(mimes: &[String]) -> Vec<(String, String)> {
    let has = |m: &str| mimes.iter().any(|x| x == m);
    let mut out = vec![];
    if let Some(t) = TEXT_SOURCES.iter().find(|t| has(t)) {
        out.push((t.to_string(), TEXT.to_string()));
    }
    for m in KEPT_AS_IS {
        if has(m) {
            out.push((m.to_string(), m.to_string()));
        }
    }
    let image = if has("image/png") { Some("image/png") } else { mimes.iter().map(String::as_str).find(|m| m.starts_with("image/")) };
    if let Some(m) = image {
        out.push((m.to_string(), m.to_string()));
    }
    out
}

/// Everything to offer when putting `entries` on the clipboard.
pub fn offers(entries: &Entries) -> Vec<String> {
    let mut out: Vec<String> = entries.iter().map(|(m, _)| m.clone()).collect();
    if entries.iter().any(|(m, _)| m == TEXT) {
        out.extend(TEXT_ALIASES.iter().map(|s| s.to_string()));
    }
    out.push(MARKER.to_string());
    out
}

/// The data to hand over when an app asks for `mime`.
pub fn lookup<'a>(entries: &'a Entries, mime: &str) -> Option<&'a [u8]> {
    let mime = if TEXT_ALIASES.contains(&mime) { TEXT } else { mime };
    entries.iter().find(|(m, _)| m == mime).map(|(_, d)| d.as_slice())
}

/// Read a pipe to EOF, giving up after `timeout` or past `cap` bytes.
pub fn read_pipe(fd: OwnedFd, cap: usize, timeout: Duration) -> io::Result<Vec<u8>> {
    rustix::io::ioctl_fionbio(&fd, true)?;
    let deadline = Instant::now() + timeout;
    let mut file = File::from(fd);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() + n > cap {
                    return Err(io::Error::other("clipboard too large"));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "clipboard owner didn't answer"));
                }
                let ts = Timespec { tv_sec: left.as_secs() as _, tv_nsec: left.subsec_nanos() as _ };
                let mut fds = [PollFd::new(&file, PollFlags::IN)];
                poll(&mut fds, Some(&ts))?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Write `data` to the pipe an app gave us, on a thread so a slow reader can't stall Reach.
pub fn write_pipe(fd: OwnedFd, data: Vec<u8>) {
    std::thread::spawn(move || {
        let _ = rustix::io::ioctl_fionbio(&fd, false);
        let _ = File::from(fd).write_all(&data);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_text_html_and_one_image() {
        let picked = pick(&s(&["TEXT", "UTF8_STRING", "text/html", "image/jpeg", "image/png", "application/x-foo"]));
        assert_eq!(
            picked,
            [
                ("UTF8_STRING".into(), TEXT.into()),
                ("text/html".into(), "text/html".into()),
                ("image/png".into(), "image/png".into())
            ]
        );
        assert_eq!(pick(&s(&["image/jpeg", "image/bmp"])), [("image/jpeg".into(), "image/jpeg".into())]);
        assert!(pick(&s(&["application/x-foo"])).is_empty());
    }

    #[test]
    fn offers_aliases_and_marker() {
        let entries: Entries = vec![(TEXT.into(), b"hi".to_vec())];
        let offered = offers(&entries);
        assert!(offered.contains(&"UTF8_STRING".to_string()));
        assert_eq!(offered.last().unwrap(), MARKER);
        assert_eq!(lookup(&entries, "STRING"), Some(&b"hi"[..]));
        assert_eq!(lookup(&entries, "image/png"), None);
    }

    #[test]
    fn reads_pipes_with_cap_and_timeout() {
        let (r, w) = rustix::pipe::pipe().unwrap();
        write_pipe(w, b"hello".to_vec());
        assert_eq!(read_pipe(r, 100, READ_TIMEOUT).unwrap(), b"hello");

        let (r, w) = rustix::pipe::pipe().unwrap();
        write_pipe(w, vec![7; 1000]);
        assert!(read_pipe(r, 10, READ_TIMEOUT).is_err());

        let (r, _w) = rustix::pipe::pipe().unwrap();
        assert_eq!(read_pipe(r, 10, Duration::from_millis(50)).unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
