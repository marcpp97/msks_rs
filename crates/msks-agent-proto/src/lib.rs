//! Wire protocol between `msksd` and the guest agent, carried over vsock.
//!
//! A connection serves one command. The host sends `Exec`, then `Stdin`,
//! `Resize`, `Signal` and `Eof` as needed; the guest answers with `Stdout`,
//! `Stderr` (no tty: stdout and stderr are separate; with a tty only
//! `Stdout`) and finally `Exit`. Each frame is `kind: u8`, `len: u32` (big
//! endian), then `len` bytes. Control frames carry JSON; data frames raw bytes.

use serde::{Deserialize, Serialize};

pub mod copy;

/// vsock port the guest agent listens on.
pub const AGENT_PORT: u32 = 1024;

/// vsock port the host listens on for the guest's host-tool calls (guest →
/// host: cloud-hypervisor hands the connection to `<vsock socket>_1025`).
/// The guest sends `Exec` (argv = tool and arguments, cwd), then `Stdin`/`Eof`;
/// the host answers `Stdout`, `Stderr`, `Exit` or `Error`.
pub const HOST_TOOL_PORT: u32 = 1025;
/// A frame's payload may not exceed this (a corrupt length must not allocate).
pub const MAX_FRAME: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Exec = 1,
    Stdin = 2,
    Stdout = 3,
    Stderr = 4,
    Resize = 5,
    Exit = 6,
    Signal = 7,
    Eof = 8,
    Error = 9,
    /// Host → guest: set the wall clock (`{"epoch": secs}`).
    SetTime = 10,
    /// Host → guest: list the persistent sessions (`Stdout` JSON, then `Exit`).
    List = 11,
}

impl Kind {
    fn from_u8(b: u8) -> Option<Kind> {
        Some(match b {
            1 => Kind::Exec,
            2 => Kind::Stdin,
            3 => Kind::Stdout,
            4 => Kind::Stderr,
            5 => Kind::Resize,
            6 => Kind::Exit,
            7 => Kind::Signal,
            8 => Kind::Eof,
            9 => Kind::Error,
            10 => Kind::SetTime,
            11 => Kind::List,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub payload: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    UnknownKind(u8),
    TooLarge(usize),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::UnknownKind(k) => write!(f, "unknown frame kind {k}"),
            DecodeError::TooLarge(n) => write!(f, "frame of {n} bytes exceeds {MAX_FRAME}"),
        }
    }
}
impl std::error::Error for DecodeError {}

impl Frame {
    pub fn new(kind: Kind, payload: impl Into<Vec<u8>>) -> Frame {
        Frame { kind, payload: payload.into() }
    }

    pub fn json<T: Serialize>(kind: Kind, v: &T) -> Frame {
        Frame { kind, payload: serde_json::to_vec(v).expect("serializable") }
    }

    pub fn parse<'a, T: Deserialize<'a>>(&'a self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.payload)
    }

    pub fn exit(code: i32) -> Frame {
        Frame::json(Kind::Exit, &Exit { code })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(5 + self.payload.len());
        v.push(self.kind as u8);
        v.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        v.extend_from_slice(&self.payload);
        v
    }

    /// Take one frame off the front of `buf`; `Ok(None)` if it is incomplete.
    pub fn decode(buf: &mut Vec<u8>) -> Result<Option<Frame>, DecodeError> {
        if buf.len() < 5 {
            return Ok(None);
        }
        let kind = Kind::from_u8(buf[0]).ok_or(DecodeError::UnknownKind(buf[0]))?;
        let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
        if len > MAX_FRAME {
            return Err(DecodeError::TooLarge(len));
        }
        if buf.len() < 5 + len {
            return Ok(None);
        }
        let payload = buf[5..5 + len].to_vec();
        buf.drain(..5 + len);
        Ok(Some(Frame { kind, payload }))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exec {
    /// Program and arguments. Empty with `tty`: the user's login shell.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// User to run as; the agent runs as root and drops to it (default `msks`).
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub cols: u16,
    /// With `tty`: run in (or reattach to) the persistent session of this
    /// name. The pty outlives the connection; closing it only detaches.
    #[serde(default)]
    pub session: Option<String>,
    /// With `session`: never create, fail if there is no such session.
    #[serde(default)]
    pub attach_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resize {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exit {
    /// Exit status, or 128 + signal number if the command was killed.
    pub code: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    pub signo: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTime {
    pub epoch: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip_and_split() {
        let f = Frame::new(Kind::Stdout, b"hola".to_vec());
        let bytes = f.encode();
        let mut buf = bytes[..3].to_vec();
        assert_eq!(Frame::decode(&mut buf), Ok(None));
        buf.extend_from_slice(&bytes[3..]);
        buf.extend_from_slice(&Frame::exit(7).encode());
        assert_eq!(Frame::decode(&mut buf).unwrap(), Some(f));
        let e = Frame::decode(&mut buf).unwrap().unwrap();
        assert_eq!(e.parse::<Exit>().unwrap(), Exit { code: 7 });
        assert!(buf.is_empty());
    }

    #[test]
    fn bad_frames_are_refused() {
        let mut b = vec![99, 0, 0, 0, 0];
        assert_eq!(Frame::decode(&mut b), Err(DecodeError::UnknownKind(99)));
        let mut b = vec![3, 0xff, 0xff, 0xff, 0xff];
        assert!(matches!(Frame::decode(&mut b), Err(DecodeError::TooLarge(_))));
    }

    #[test]
    fn exec_defaults_when_fields_are_missing() {
        let f = Frame::new(Kind::Exec, br#"{"argv":["ls"]}"#.to_vec());
        let e: Exec = f.parse().unwrap();
        assert_eq!(e.argv, ["ls"]);
        assert!(!e.tty && e.user.is_none());
    }
}
