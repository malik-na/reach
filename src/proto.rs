//! Wire format: every frame is a little-endian u32 length followed by a
//! one-byte message tag and the message fields.

use std::io::{self, Read, Write};
use std::sync::Arc;

use crate::core::Side;

pub const VERSION: u16 = 4;
/// Room for the biggest clipboard, and what's around it.
const MAX_FRAME: usize = crate::clip::MAX_BYTES + (64 << 10);
/// Nobody gets to send more than this before saying who they are.
const MAX_HELLO: usize = 4 << 10;
/// More formats than a clipboard is ever sent in.
const MAX_ENTRIES: usize = 8;
const MAX_SCREENS: usize = 64;

/// Shared, since it can be big and goes to several places.
pub type Entries = Arc<Vec<(String, Vec<u8>)>>;

#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    /// Machines go by their host key throughout, never by a name.
    /// `clipboard` is for a connection that only brings one clipboard.
    Hello { version: u16, key: String, clipboard: bool },
    Ping,
    /// The cursor arrives on the receiver at `side` edge, `y` (0..1) down it.
    Enter { session: u32, side: Side, y: f32, keymap: Vec<u8> },
    /// The receiver is no longer controlled; `next` is where the cursor went.
    Leave { session: u32, next: String },
    /// Sent by a controlled machine whose cursor hit the edge toward `to`.
    Cross { session: u32, to: String, y: f32 },
    Motion { dx: f32, dy: f32 },
    Button { button: u32, pressed: bool },
    Axis { axis: u32, value: f32 },
    AxisValue120 { axis: u32, value120: i32 },
    AxisSource { source: u32 },
    AxisStop { axis: u32 },
    Frame,
    Key { key: u32, pressed: bool },
    Modifiers { depressed: u32, latched: u32, locked: u32, group: u32 },
    Clipboard { origin: String, seq: u64, entries: Entries },
    /// The keys that follow are from a keyboard with this layout.
    Keymap { keymap: Vec<u8> },
    /// The sender's row of machines, left to right, and when it last changed.
    Arrangement { stamp: u64, screens: Vec<String> },
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer(vec![0; 4]);
        match self {
            Msg::Hello { version, key, clipboard } => {
                w.u8(0);
                w.u16(*version);
                w.str(key);
                w.u8(*clipboard as u8);
            }
            Msg::Ping => w.u8(1),
            Msg::Enter { session, side, y, keymap } => {
                w.u8(2);
                w.u32(*session);
                w.u8(*side as u8);
                w.f32(*y);
                w.bytes(keymap);
            }
            Msg::Leave { session, next } => {
                w.u8(3);
                w.u32(*session);
                w.str(next);
            }
            Msg::Cross { session, to, y } => {
                w.u8(4);
                w.u32(*session);
                w.str(to);
                w.f32(*y);
            }
            Msg::Motion { dx, dy } => {
                w.u8(5);
                w.f32(*dx);
                w.f32(*dy);
            }
            Msg::Button { button, pressed } => {
                w.u8(6);
                w.u32(*button);
                w.u8(*pressed as u8);
            }
            Msg::Axis { axis, value } => {
                w.u8(7);
                w.u32(*axis);
                w.f32(*value);
            }
            Msg::AxisValue120 { axis, value120 } => {
                w.u8(8);
                w.u32(*axis);
                w.u32(*value120 as u32);
            }
            Msg::AxisSource { source } => {
                w.u8(9);
                w.u32(*source);
            }
            Msg::AxisStop { axis } => {
                w.u8(10);
                w.u32(*axis);
            }
            Msg::Frame => w.u8(11),
            Msg::Key { key, pressed } => {
                w.u8(12);
                w.u32(*key);
                w.u8(*pressed as u8);
            }
            Msg::Modifiers { depressed, latched, locked, group } => {
                w.u8(13);
                for v in [depressed, latched, locked, group] {
                    w.u32(*v);
                }
            }
            Msg::Clipboard { origin, seq, entries } => {
                w.u8(14);
                w.str(origin);
                w.u64(*seq);
                w.u32(entries.len() as u32);
                for (mime, data) in entries.iter() {
                    w.str(mime);
                    w.bytes(data);
                }
            }
            Msg::Keymap { keymap } => {
                w.u8(16);
                w.bytes(keymap);
            }
            Msg::Arrangement { stamp, screens } => {
                w.u8(15);
                w.u64(*stamp);
                w.u32(screens.len() as u32);
                for s in screens {
                    w.str(s);
                }
            }
        }
        let len = (w.0.len() - 4) as u32;
        w.0[..4].copy_from_slice(&len.to_le_bytes());
        w.0
    }

    pub fn decode(body: &[u8]) -> io::Result<Msg> {
        let mut r = Reader { b: body };
        let msg = match r.u8()? {
            0 => {
                let (version, key) = (r.u16()?, r.str()?);
                // Say hello to other versions too, so both can tell what's wrong.
                if version != VERSION {
                    return Ok(Msg::Hello { version, key, clipboard: false });
                }
                Msg::Hello { version, key, clipboard: r.u8()? != 0 }
            }
            1 => Msg::Ping,
            2 => Msg::Enter { session: r.u32()?, side: Side::from_u8(r.u8()?)?, y: r.f32()?, keymap: r.bytes()? },
            3 => Msg::Leave { session: r.u32()?, next: r.str()? },
            4 => Msg::Cross { session: r.u32()?, to: r.str()?, y: r.f32()? },
            5 => Msg::Motion { dx: r.f32()?, dy: r.f32()? },
            6 => Msg::Button { button: r.u32()?, pressed: r.u8()? != 0 },
            7 => Msg::Axis { axis: r.u32()?, value: r.f32()? },
            8 => Msg::AxisValue120 { axis: r.u32()?, value120: r.u32()? as i32 },
            9 => Msg::AxisSource { source: r.u32()? },
            10 => Msg::AxisStop { axis: r.u32()? },
            11 => Msg::Frame,
            12 => Msg::Key { key: r.u32()?, pressed: r.u8()? != 0 },
            13 => Msg::Modifiers { depressed: r.u32()?, latched: r.u32()?, locked: r.u32()?, group: r.u32()? },
            14 => {
                let origin = r.str()?;
                let seq = r.u64()?;
                let n = r.u32()? as usize;
                if n > MAX_ENTRIES {
                    return Err(bad("too many clipboard formats"));
                }
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    entries.push((r.str()?, r.bytes()?));
                }
                Msg::Clipboard { origin, seq, entries: Arc::new(entries) }
            }
            15 => {
                let stamp = r.u64()?;
                let n = r.u32()? as usize;
                if n > MAX_SCREENS {
                    return Err(bad("too many screens"));
                }
                let mut screens = Vec::with_capacity(n);
                for _ in 0..n {
                    screens.push(r.str()?);
                }
                Msg::Arrangement { stamp, screens }
            }
            16 => Msg::Keymap { keymap: r.bytes()? },
            t => return Err(bad(format!("unknown message tag {t}"))),
        };
        if !r.b.is_empty() {
            return Err(bad("trailing bytes in message"));
        }
        Ok(msg)
    }
}

pub fn write_msg(w: &mut impl Write, msg: &Msg) -> io::Result<()> {
    w.write_all(&msg.encode())
}

pub fn read_msg(r: &mut impl Read) -> io::Result<Msg> {
    read_frame(r, MAX_FRAME)
}

pub fn read_hello(r: &mut impl Read) -> io::Result<Msg> {
    read_frame(r, MAX_HELLO)
}

fn read_frame(r: &mut impl Read, max: usize) -> io::Result<Msg> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > max {
        return Err(bad(format!("bad frame length {len}")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Msg::decode(&body)
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
    }
    fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
}

struct Reader<'a> {
    b: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.b.len() < n {
            return Err(bad("truncated message"));
        }
        let (head, tail) = self.b.split_at(n);
        self.b = tail;
        Ok(head)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let n = self.u32()? as usize;
        Ok(self.take(n)?.to_vec())
    }
    fn str(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?).map_err(|_| bad("invalid utf-8"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_message() {
        let msgs = vec![
            Msg::Hello { version: VERSION, key: "ssh-ed25519 AAAA".into(), clipboard: true },
            Msg::Ping,
            Msg::Enter { session: 7, side: Side::Right, y: 0.25, keymap: b"xkb_keymap {}".to_vec() },
            Msg::Leave { session: 7, next: "b".into() },
            Msg::Cross { session: 7, to: "c".into(), y: 0.5 },
            Msg::Motion { dx: -1.5, dy: 3.25 },
            Msg::Button { button: 272, pressed: true },
            Msg::Axis { axis: 1, value: -10.0 },
            Msg::AxisValue120 { axis: 0, value120: -120 },
            Msg::AxisSource { source: 1 },
            Msg::AxisStop { axis: 0 },
            Msg::Frame,
            Msg::Key { key: 30, pressed: false },
            Msg::Modifiers { depressed: 1, latched: 2, locked: 3, group: 4 },
            Msg::Clipboard {
                origin: "a".into(),
                seq: u64::MAX,
                entries: vec![("text/plain;charset=utf-8".into(), b"hi".to_vec()), ("image/png".into(), vec![0; 300])].into(),
            },
            Msg::Arrangement { stamp: 1_763_000_000_000, screens: vec!["ssh-ed25519 AAAA".into()] },
            Msg::Arrangement { stamp: 0, screens: vec![] },
            Msg::Keymap { keymap: b"xkb_keymap {}".to_vec() },
        ];
        let mut wire = Vec::new();
        for m in &msgs {
            write_msg(&mut wire, m).unwrap();
        }
        let mut r = &wire[..];
        for m in &msgs {
            assert_eq!(&read_msg(&mut r).unwrap(), m);
        }
        assert!(r.is_empty());
    }

    #[test]
    fn rejects_garbage() {
        assert!(read_msg(&mut &[0u8, 0, 0, 0][..]).is_err());
        assert!(read_msg(&mut &[2u8, 0, 0, 0, 99, 0][..]).is_err());
        assert!(Msg::decode(&[5, 0, 0]).is_err());
        assert!(Msg::decode(&[1, 0]).is_err());
    }
}
