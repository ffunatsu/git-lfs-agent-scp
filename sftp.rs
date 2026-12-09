//! A small synchronous SFTP (protocol version 3) client that talks over any
//! pair of byte streams, here the stdout / stdin of an `ssh -s <host> sftp`
//! process. Only what the transfer agent needs is implemented.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};

const FXP_INIT: u8 = 1;
const FXP_VERSION: u8 = 2;
const FXP_OPEN: u8 = 3;
const FXP_CLOSE: u8 = 4;
const FXP_READ: u8 = 5;
const FXP_WRITE: u8 = 6;
const FXP_REMOVE: u8 = 13;
const FXP_MKDIR: u8 = 14;
const FXP_STAT: u8 = 17;
const FXP_RENAME: u8 = 18;
const FXP_STATUS: u8 = 101;
const FXP_HANDLE: u8 = 102;
const FXP_DATA: u8 = 103;
const FXP_ATTRS: u8 = 105;
const FXP_EXTENDED: u8 = 200;

const FX_OK: u32 = 0;
const FX_EOF: u32 = 1;
pub const FX_NO_SUCH_FILE: u32 = 2;

pub const OPEN_READ: u32 = 0x01;
pub const OPEN_WRITE: u32 = 0x02;
pub const OPEN_CREAT: u32 = 0x08;
pub const OPEN_TRUNC: u32 = 0x10;

const ATTR_SIZE: u32 = 0x01;
const ATTR_UIDGID: u32 = 0x02;
const ATTR_PERMISSIONS: u32 = 0x04;

const POSIX_RENAME: &str = "posix-rename@openssh.com";

/// Bytes per READ / WRITE request. Every SFTP server accepts 32 KiB.
const CHUNK: usize = 32 * 1024;
/// Requests kept in flight, so throughput does not depend on the round trip time.
const WINDOW: usize = 32;
/// Largest reply we are prepared to receive.
const MAX_PACKET: usize = 1024 * 1024;

#[derive(Debug)]
pub enum Error {
    /// The server answered with an error; the session is still usable.
    Status { code: u32, message: String },
    /// A local file could not be read or written; the session is still usable.
    Local(io::Error),
    /// The connection is gone.
    Io(io::Error),
    /// The server sent something unexpected; the session cannot be trusted any more.
    Protocol(String),
}

impl Error {
    /// True when the session must be thrown away (and may be re-established).
    pub fn is_connection_lost(&self) -> bool {
        matches!(self, Error::Io(_) | Error::Protocol(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Status { code, message } => write!(f, "{} (sftp status {})", message, code),
            Error::Local(e) => write!(f, "{}", e),
            Error::Io(e) => write!(f, "connection lost: {}", e),
            Error::Protocol(m) => write!(f, "sftp protocol error: {}", m),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct Attrs {
    pub size: Option<u64>,
    pub permissions: Option<u32>,
}

impl Attrs {
    pub fn is_regular_file(&self) -> bool {
        match self.permissions {
            Some(p) => p & 0o170000 == 0o100000,
            None => true,
        }
    }
}

struct Packet(Vec<u8>);

impl Packet {
    fn new(kind: u8) -> Packet {
        Packet(vec![0, 0, 0, 0, kind])
    }
    fn u32(mut self, v: u32) -> Packet {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u64(mut self, v: u64) -> Packet {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn bytes(mut self, v: &[u8]) -> Packet {
        self.0.extend_from_slice(&(v.len() as u32).to_be_bytes());
        self.0.extend_from_slice(v);
        self
    }
    /// Fills in the length, counting `extra` bytes that will be written after this buffer.
    fn finish(mut self, extra: usize) -> Vec<u8> {
        let len = (self.0.len() - 4 + extra) as u32;
        self.0[..4].copy_from_slice(&len.to_be_bytes());
        self.0
    }
}

struct Parser<'a>(&'a [u8]);

impl<'a> Parser<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(Error::Protocol("truncated packet".into()));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
}

pub struct Sftp<R: Read, W: Write> {
    r: R,
    w: W,
    next_id: u32,
    extensions: Vec<String>,
}

impl<R: Read, W: Write> Sftp<R, W> {
    /// Performs the version handshake.
    pub fn new(r: R, w: W) -> Result<Sftp<R, W>> {
        let mut s = Sftp { r, w, next_id: 1, extensions: Vec::new() };
        s.write(&Packet::new(FXP_INIT).u32(3).finish(0))?;
        let (kind, body) = s.read_packet()?;
        if kind != FXP_VERSION {
            return Err(Error::Protocol(format!("expected a version packet, got type {}", kind)));
        }
        let mut p = Parser(&body);
        let version = p.u32()?;
        if version < 3 {
            return Err(Error::Protocol(format!("server speaks sftp version {}", version)));
        }
        while !p.0.is_empty() {
            let name = String::from_utf8_lossy(p.bytes()?).into_owned();
            p.bytes()?;
            s.extensions.push(name);
        }
        Ok(s)
    }

    fn write(&mut self, buf: &[u8]) -> Result<()> {
        self.w.write_all(buf).and_then(|_| self.w.flush()).map_err(Error::Io)
    }

    fn read_packet(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        self.r.read_exact(&mut head).map_err(Error::Io)?;
        let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_PACKET {
            return Err(Error::Protocol(format!("bad packet length {}", len)));
        }
        let mut body = vec![0u8; len - 1];
        self.r.read_exact(&mut body).map_err(Error::Io)?;
        Ok((head[4], body))
    }

    fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    /// Sends one request and returns the reply with the request id stripped.
    fn roundtrip(&mut self, kind: u8, build: impl FnOnce(Packet) -> Packet) -> Result<(u8, Vec<u8>)> {
        let id = self.id();
        self.write(&build(Packet::new(kind).u32(id)).finish(0))?;
        let (kind, body) = self.read_packet()?;
        let mut p = Parser(&body);
        if p.u32()? != id {
            return Err(Error::Protocol("reply to a different request".into()));
        }
        Ok((kind, p.0.to_vec()))
    }

    fn status(kind: u8, body: &[u8]) -> Result<()> {
        if kind != FXP_STATUS {
            return Err(Error::Protocol(format!("expected a status packet, got type {}", kind)));
        }
        let mut p = Parser(body);
        let code = p.u32()?;
        if code == FX_OK {
            return Ok(());
        }
        let message = match p.bytes() {
            Ok(m) if !m.is_empty() => String::from_utf8_lossy(m).into_owned(),
            _ => "request failed".to_string(),
        };
        Err(Error::Status { code, message })
    }

    fn simple(&mut self, kind: u8, build: impl FnOnce(Packet) -> Packet) -> Result<()> {
        let (kind, body) = self.roundtrip(kind, build)?;
        Self::status(kind, &body)
    }

    /// Returns None when the path does not exist.
    pub fn stat(&mut self, path: &str) -> Result<Option<Attrs>> {
        let (kind, body) = self.roundtrip(FXP_STAT, |p| p.bytes(path.as_bytes()))?;
        if kind != FXP_ATTRS {
            return match Self::status(kind, &body) {
                Err(Error::Status { code: FX_NO_SUCH_FILE, .. }) => Ok(None),
                Err(e) => Err(e),
                Ok(()) => Err(Error::Protocol("stat answered with success but no attributes".into())),
            };
        }
        let mut p = Parser(&body);
        let flags = p.u32()?;
        let mut attrs = Attrs { size: None, permissions: None };
        if flags & ATTR_SIZE != 0 {
            attrs.size = Some(p.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            p.take(8)?;
        }
        if flags & ATTR_PERMISSIONS != 0 {
            attrs.permissions = Some(p.u32()?);
        }
        Ok(Some(attrs))
    }

    pub fn open(&mut self, path: &str, flags: u32) -> Result<Vec<u8>> {
        let (kind, body) = self.roundtrip(FXP_OPEN, |p| p.bytes(path.as_bytes()).u32(flags).u32(0))?;
        if kind != FXP_HANDLE {
            Self::status(kind, &body)?;
            return Err(Error::Protocol("open answered with success but no handle".into()));
        }
        Ok(Parser(&body).bytes()?.to_vec())
    }

    pub fn close(&mut self, handle: &[u8]) -> Result<()> {
        self.simple(FXP_CLOSE, |p| p.bytes(handle))
    }

    pub fn remove(&mut self, path: &str) -> Result<()> {
        self.simple(FXP_REMOVE, |p| p.bytes(path.as_bytes()))
    }

    pub fn mkdir(&mut self, path: &str) -> Result<()> {
        self.simple(FXP_MKDIR, |p| p.bytes(path.as_bytes()).u32(0))
    }

    /// Creates a directory and its missing parents.
    pub fn mkdir_all(&mut self, path: &str) -> Result<()> {
        let mut prefix = String::new();
        for (i, part) in path.split('/').enumerate() {
            if i > 0 {
                prefix.push('/');
            }
            prefix.push_str(part);
            if part.is_empty() || part == "." || self.stat(&prefix)?.is_some() {
                continue;
            }
            if let Err(e) = self.mkdir(&prefix) {
                // Somebody else may have created it in the meantime.
                if e.is_connection_lost() || self.stat(&prefix)?.is_none() {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Renames, replacing an existing target.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        if self.extensions.iter().any(|e| e == POSIX_RENAME) {
            return self.simple(FXP_EXTENDED, |p| {
                p.bytes(POSIX_RENAME.as_bytes()).bytes(from.as_bytes()).bytes(to.as_bytes())
            });
        }
        // Plain SFTP rename refuses to overwrite.
        match self.remove(to) {
            Err(e) if e.is_connection_lost() => return Err(e),
            _ => {}
        }
        self.simple(FXP_RENAME, |p| p.bytes(from.as_bytes()).bytes(to.as_bytes()))
    }

    fn read_status_reply(&mut self) -> Result<()> {
        let (kind, body) = self.read_packet()?;
        let mut p = Parser(&body);
        p.u32()?;
        Self::status(kind, p.0)
    }

    /// Writes everything `src` yields to the open file, starting at offset 0.
    /// `progress` is called with the number of bytes sent so far.
    pub fn write_from(&mut self, handle: &[u8], src: &mut dyn Read, progress: &mut dyn FnMut(u64)) -> Result<u64> {
        let mut buf = vec![0u8; CHUNK];
        let mut offset = 0u64;
        let mut in_flight = 0usize;
        let mut failed: Option<Error> = None;
        while failed.is_none() {
            let n = match read_full(src, &mut buf) {
                Ok(n) => n,
                Err(e) => {
                    failed = Some(Error::Local(e));
                    break;
                }
            };
            if n == 0 {
                break;
            }
            let id = self.id();
            let head = Packet::new(FXP_WRITE).u32(id).bytes(handle).u64(offset).u32(n as u32).finish(n);
            self.w.write_all(&head).and_then(|_| self.w.write_all(&buf[..n])).map_err(Error::Io)?;
            offset += n as u64;
            in_flight += 1;
            progress(offset);
            if in_flight >= WINDOW {
                in_flight -= 1;
                match self.read_status_reply() {
                    Err(e) if !e.is_connection_lost() => failed = Some(e),
                    r => r?,
                }
            }
            if n < CHUNK {
                break;
            }
        }
        self.w.flush().map_err(Error::Io)?;
        // Collect every outstanding reply so the session stays in step even after a failure.
        for _ in 0..in_flight {
            match self.read_status_reply() {
                Err(e) if !e.is_connection_lost() => {
                    failed.get_or_insert(e);
                }
                r => r?,
            }
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(offset),
        }
    }

    fn read_request(&mut self, handle: &[u8], offset: u64, len: usize) -> (u32, Vec<u8>) {
        let id = self.id();
        (id, Packet::new(FXP_READ).u32(id).bytes(handle).u64(offset).u32(len as u32).finish(0))
    }

    fn parse_data(kind: u8, body: &[u8]) -> Result<Vec<u8>> {
        if kind == FXP_DATA {
            return Ok(Parser(body).bytes()?.to_vec());
        }
        match Self::status(kind, body) {
            Err(Error::Status { code: FX_EOF, .. }) => Err(Error::Protocol("file is shorter than its size".into())),
            Err(e) => Err(e),
            Ok(()) => Err(Error::Protocol("read answered with success but no data".into())),
        }
    }

    /// Copies the first `size` bytes of the open file to `dst`, in order.
    /// `progress` is called with the number of bytes received so far.
    pub fn read_to(&mut self, handle: &[u8], size: u64, dst: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> Result<u64> {
        // Keep one batch of requests well below the size of an OS pipe buffer:
        // the replies are only read after the whole batch has been written.
        let window = WINDOW.min(2048 / (handle.len() + 32)).max(1);
        let mut offset = 0u64;
        while offset < size {
            let mut requests = Vec::new();
            let mut batch = Vec::new();
            let mut next = offset;
            while next < size && requests.len() < window {
                let want = CHUNK.min((size - next) as usize);
                let (id, packet) = self.read_request(handle, next, want);
                batch.extend_from_slice(&packet);
                requests.push((id, next, want));
                next += want as u64;
            }
            self.write(&batch)?;
            let mut replies = HashMap::new();
            for _ in &requests {
                let (kind, body) = self.read_packet()?;
                let mut p = Parser(&body);
                let id = p.u32()?;
                replies.insert(id, (kind, p.0.to_vec()));
            }
            for (id, start, want) in requests {
                let (kind, body) = replies.remove(&id).ok_or_else(|| Error::Protocol("missing reply".into()))?;
                let mut data = Self::parse_data(kind, &body)?;
                let mut got = 0usize;
                loop {
                    if data.is_empty() || data.len() > want - got {
                        return Err(Error::Protocol("read returned an unexpected amount of data".into()));
                    }
                    dst.write_all(&data).map_err(Error::Local)?;
                    got += data.len();
                    progress(start + got as u64);
                    if got == want {
                        break;
                    }
                    // A server may answer with less than was asked for; fetch the rest.
                    let (kind, body) = self.roundtrip(FXP_READ, |p| {
                        p.bytes(handle).u64(start + got as u64).u32((want - got) as u32)
                    })?;
                    data = Self::parse_data(kind, &body)?;
                }
            }
            offset = next;
        }
        Ok(offset)
    }
}

/// Reads until `buf` is full or the source ends.
fn read_full(src: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match src.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}
