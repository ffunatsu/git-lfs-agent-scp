//! git-lfs custom transfer agent that keeps LFS objects in a plain directory
//! on a server reachable over ssh.
//!
//! One agent process starts the system `ssh` exactly once (`ssh -s <host>
//! sftp`) and transfers every object of the session over that connection.

mod sftp;

use std::env;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use simple_home_dir::expand_tilde;

// event json examples (https://github.com/git-lfs/git-lfs/blob/main/docs/custom-transfers.md)
// init
// { "event": "init", "operation": "download", "remote": "origin", "concurrent": true, "concurrenttransfers": 3 }
// upload
// { "event": "upload", "oid": "bf3e3e2af9366a3b704ae0c31de5afa64193ebabffde2091936ad2e7510bc03a", "size": 346232, "path": "/path/to/file.png", "action": null }
// download
// { "event": "download", "oid": "22ab5f63670800cc7be06dbed816012b0dc411e774754c7579467d2536a9cf3e", "size": 21245, "action": null }
// terminate
// { "event": "terminate" }

#[derive(Deserialize, Default)]
#[serde(default)]
struct Request {
    event: String,
    concurrent: bool,
    concurrenttransfers: u64,
    oid: String,
    path: Option<String>,
}

const MAX_LOG_SIZE: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// destination

/// Where the LFS objects live: a directory on an ssh host, or a local
/// directory (anything scp would treat as a local path).
#[derive(Debug, PartialEq, Clone)]
struct Destination {
    local: bool,
    /// Passed to ssh as is; may be `user@host` or an alias from ~/.ssh/config.
    host: String,
    /// Only set by the `scp://` form.
    port: Option<String>,
    dir: String,
}

fn parse_destination(arg: &str) -> Result<Destination, String> {
    let s = arg.trim();
    if s.is_empty() {
        return Err("no destination given".to_string());
    }
    let local = |dir: &str| Destination { local: true, host: String::new(), port: None, dir: dir.to_string() };
    if let Some(rest) = s.strip_prefix("scp://") {
        let (hostport, dir) = rest.split_once('/').unwrap_or((rest, ""));
        // A port is what follows the last colon, unless that colon is inside [ipv6].
        let (host, port) = match hostport.rfind(':') {
            Some(i) if !hostport[i..].contains(']') => (&hostport[..i], Some(hostport[i + 1..].to_string())),
            _ => (hostport, None),
        };
        let host = strip_brackets(host);
        if host.is_empty() {
            return Err(format!("no host in {:?}", s));
        }
        return Ok(Destination { local: false, host, port, dir: remote_dir(dir) });
    }
    if is_windows_drive_path(s) {
        return Ok(local(s));
    }
    // Same rule as scp: a colon before any slash separates host and path.
    let colon = match s.find("]:") {
        Some(i) if s.starts_with('[') || s[..i].contains("@[") => Some(i + 1),
        _ => s.find(':').filter(|&i| i > 0 && !s[..i].contains(['/', '\\'])),
    };
    match colon {
        Some(i) => Ok(Destination { local: false, host: strip_brackets(&s[..i]), port: None, dir: remote_dir(&s[i + 1..]) }),
        None => Ok(local(s)),
    }
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    cfg!(windows)
        && b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

/// Turns `user@[::1]` into `user@::1`, which is what ssh wants.
fn strip_brackets(h: &str) -> String {
    let (user, host) = match h.split_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, h),
    };
    let host = host.strip_prefix('[').and_then(|x| x.strip_suffix(']')).unwrap_or(host);
    match user {
        Some(u) => format!("{}@{}", u, host),
        None => host.to_string(),
    }
}

/// Relative paths are relative to the home directory, where an SFTP session starts.
fn remote_dir(p: &str) -> String {
    let p = if p == "~" { "" } else { p.strip_prefix("~/").unwrap_or(p) };
    let absolute = p.starts_with('/');
    let parts: Vec<&str> = p.split('/').filter(|x| !x.is_empty() && *x != ".").collect();
    match (absolute, parts.is_empty()) {
        (true, _) => format!("/{}", parts.join("/")),
        (false, true) => ".".to_string(),
        (false, false) => parts.join("/"),
    }
}

fn remote_join(dir: &str, name: &str) -> String {
    match dir {
        "." => name.to_string(),
        "/" => format!("/{}", name),
        _ => format!("{}/{}", dir, name),
    }
}

// ---------------------------------------------------------------------------
// log

/// Appends to a log file shared by all agent processes. Every message is one
/// line written with a single append, so lines of parallel agents never mix,
/// and every line carries the pid of the agent that wrote it.
struct Logger {
    file: Option<File>,
}

impl Logger {
    fn open() -> Logger {
        let path = match env::var_os("GIT_LFS_AGENT_SCP_LOG") {
            Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
            _ => expand_tilde("~/.git-lfs-agent-scp").map(|h| h.join("logs").join("errors.log")),
        };
        let file = path.and_then(|path| {
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            if fs::metadata(&path).map(|m| m.len() > MAX_LOG_SIZE).unwrap_or(false) {
                // Best effort; fails harmlessly while another agent has the file open on Windows.
                let mut old = path.clone().into_os_string();
                old.push(".1");
                let _ = fs::rename(&path, old);
            }
            OpenOptions::new().append(true).create(true).open(&path).ok()
        });
        Logger { file }
    }

    fn log(&self, message: &str) {
        let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
        // git-lfs shows the agent's stderr when run with GIT_TRACE=1.
        eprintln!("git-lfs-agent-scp: {}", message);
        if let Some(mut file) = self.file.as_ref() {
            let line = format!("{} [{}] {}\n", timestamp(), std::process::id(), message);
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// UTC time as 2024-01-31T12:34:56.789Z.
fn timestamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year,
        month,
        day,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        now.subsec_millis()
    )
}

// ---------------------------------------------------------------------------
// progress

/// Turns byte counts into git-lfs progress events. It never reports the same
/// bytes twice, so a transfer restarted after a reconnect stays quiet until
/// it passes the point it had already reached.
struct Progress<'a> {
    oid: &'a str,
    reported: u64,
    last: Option<Instant>,
}

impl Progress<'_> {
    fn set(&mut self, so_far: u64, force: bool) {
        let recent = self.last.is_some_and(|t| t.elapsed() < Duration::from_millis(100));
        if so_far <= self.reported || (!force && recent) {
            return;
        }
        println!(
            "{}",
            json!({"event": "progress", "oid": self.oid, "bytesSoFar": so_far, "bytesSinceLast": so_far - self.reported})
        );
        self.reported = so_far;
        self.last = Some(Instant::now());
    }
}

// ---------------------------------------------------------------------------
// ssh connection

type Session = sftp::Sftp<BufReader<ChildStdout>, ChildStdin>;

/// One running `ssh -s <host> sftp` and the SFTP session on its stdin/stdout.
/// Connecting, authentication, ~/.ssh/config and known_hosts checks are all
/// left to that ssh.
struct Conn {
    child: Child,
    sftp: Session,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    stderr_done: mpsc::Receiver<()>,
}

impl Conn {
    fn open(ssh: &str, extra_args: &[String], dest: &Destination) -> Result<Conn, Failure> {
        let mut cmd = Command::new(ssh);
        // ssh uses the first value it sees for an option, so user supplied
        // arguments go first and win over the defaults below.
        cmd.args(extra_args).args([
            "-oForwardX11=no",
            "-oForwardAgent=no",
            "-oPermitLocalCommand=no",
            "-oClearAllForwardings=yes",
            // Notice a dead connection instead of hanging forever.
            "-oConnectTimeout=30",
            "-oServerAliveInterval=15",
            "-oServerAliveCountMax=4",
        ]);
        if let Some(port) = &dest.port {
            cmd.args(["-p", port]);
        }
        cmd.args(["-s", "--", &dest.host, "sftp"]);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| Failure::Fatal(format!("cannot start {:?}: {}", ssh, e)))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");

        // Pass ssh's stderr through and remember the end of it for error messages.
        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, stderr_done) = mpsc::channel();
        let tail = Arc::clone(&stderr_tail);
        thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let _ = io::stderr().write_all(&buf[..n]);
                let mut tail = tail.lock().unwrap();
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > 2048 {
                    let cut = tail.len() - 2048;
                    tail.drain(..cut);
                }
            }
            let _ = done_tx.send(());
        });

        match sftp::Sftp::new(BufReader::new(stdout), stdin) {
            Ok(sftp) => Ok(Conn { child, sftp, stderr_tail, stderr_done }),
            Err(e) => {
                let how = reap(child, &stderr_tail, &stderr_done);
                Err(Failure::Lost(format!("cannot open sftp session on {}: {} ({})", dest.host, e, how)))
            }
        }
    }

    /// Ends the session and tells how ssh went down, for error messages.
    fn close(self) -> String {
        let Conn { child, sftp, stderr_tail, stderr_done } = self;
        drop(sftp); // closes ssh's stdin, which makes it exit
        reap(child, &stderr_tail, &stderr_done)
    }
}

fn reap(mut child: Child, tail: &Mutex<Vec<u8>>, stderr_done: &mpsc::Receiver<()>) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };
    let _ = stderr_done.recv_timeout(Duration::from_secs(1));
    let said = String::from_utf8_lossy(&tail.lock().unwrap()).split_whitespace().collect::<Vec<_>>().join(" ");
    let mut message = match status {
        Some(s) if s.success() => "ssh exited".to_string(),
        Some(s) => format!("ssh: {}", s),
        None => "ssh was killed".to_string(),
    };
    if !said.is_empty() {
        message = format!("{}: {}", message, said);
    }
    message
}

// ---------------------------------------------------------------------------
// agent

enum Failure {
    /// Reconnecting cannot fix this.
    Fatal(String),
    /// The connection is gone; worth another try after reconnecting.
    Lost(String),
}

impl From<sftp::Error> for Failure {
    fn from(e: sftp::Error) -> Failure {
        if e.is_connection_lost() {
            Failure::Lost(e.to_string())
        } else {
            Failure::Fatal(e.to_string())
        }
    }
}

fn fatal(e: impl Display) -> Failure {
    Failure::Fatal(e.to_string())
}

#[derive(Default)]
struct Stats {
    uploaded: u64,
    skipped: u64,
    downloaded: u64,
    failed: u64,
    bytes: u64,
}

struct Agent {
    dest: Destination,
    ssh: String,
    ssh_args: Vec<String>,
    delays: Vec<Duration>,
    log: Logger,
    conn: Option<Conn>,
    connects: u32,
    dir_ready: bool,
    /// Temporary files of interrupted uploads, to delete once reconnected.
    stale: Vec<String>,
    download_dir: Option<Option<PathBuf>>,
    stats: Stats,
}

impl Agent {
    fn sftp(&mut self) -> &mut Session {
        &mut self.conn.as_mut().expect("connected").sftp
    }

    fn connect(&mut self) -> Result<(), Failure> {
        if self.dest.local || self.conn.is_some() {
            return Ok(());
        }
        self.connects += 1;
        self.conn = Some(Conn::open(&self.ssh, &self.ssh_args, &self.dest)?);
        Ok(())
    }

    fn disconnect(&mut self) -> String {
        self.conn.take().map_or_else(|| "not connected".to_string(), Conn::close)
    }

    /// Runs `op`, reconnecting and retrying when the ssh connection is lost.
    /// Errors reported by a server that is still answering are returned as is.
    fn retry<T>(&mut self, what: &str, mut op: impl FnMut(&mut Agent) -> Result<T, Failure>) -> Result<T, String> {
        let mut attempt = 0;
        loop {
            let problem = match self.connect().and_then(|_| op(self)) {
                Ok(value) => return Ok(value),
                Err(Failure::Fatal(message)) => return Err(message),
                Err(Failure::Lost(message)) if self.conn.is_some() => format!("{} ({})", message, self.disconnect()),
                Err(Failure::Lost(message)) => message,
            };
            if attempt >= self.delays.len() {
                return Err(format!("giving up after {} attempts: {}", attempt + 1, problem));
            }
            let delay = self.delays[attempt];
            self.log.log(&format!(
                "{}: connection problem (attempt {}/{}), retrying in {:?}: {}",
                what,
                attempt + 1,
                self.delays.len() + 1,
                delay,
                problem
            ));
            thread::sleep(delay);
            attempt += 1;
        }
    }

    /// Stores the file as `<dir>/<oid>`. An object that is already there with
    /// the right size is left alone. New objects are written under a temporary
    /// name and renamed, so a half written file never has the final name.
    fn upload(&mut self, req: &Request, progress: &mut Progress) -> Result<Option<String>, String> {
        let path = req.path.as_deref().ok_or("upload request without a path")?;
        let size = fs::metadata(path).map_err(|e| format!("{}: {}", path, e))?.len();
        let skipped = self.retry(&format!("upload {}", req.oid), |agent| {
            if agent.dest.local {
                agent.upload_local(path, &req.oid, size, progress)
            } else {
                agent.upload_remote(path, &req.oid, size, progress)
            }
        })?;
        progress.set(size, true);
        if skipped {
            self.stats.skipped += 1;
        } else {
            self.stats.uploaded += 1;
            self.stats.bytes += size;
        }
        Ok(None)
    }

    fn upload_remote(&mut self, path: &str, oid: &str, size: u64, progress: &mut Progress) -> Result<bool, Failure> {
        while let Some(tmp) = self.stale.pop() {
            if let Err(e) = self.sftp().remove(&tmp) {
                if e.is_connection_lost() {
                    self.stale.push(tmp);
                    return Err(e.into());
                }
            }
        }
        let dst = remote_join(&self.dest.dir, oid);
        if let Some(attrs) = self.sftp().stat(&dst)? {
            if attrs.is_regular_file() && attrs.size == Some(size) {
                return Ok(true);
            }
        }
        if !self.dir_ready {
            let dir = self.dest.dir.clone();
            self.sftp().mkdir_all(&dir)?;
            self.dir_ready = true;
        }
        let tmp = format!("{}.tmp-{}", dst, unique_suffix());
        let result = match self.put(path, &tmp, size, progress) {
            Ok(()) => self.sftp().rename(&tmp, &dst),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            if e.is_connection_lost() || self.sftp().remove(&tmp).is_err() {
                self.stale.push(tmp);
            }
            return Err(e.into());
        }
        Ok(false)
    }

    fn put(&mut self, path: &str, tmp: &str, size: u64, progress: &mut Progress) -> sftp::Result<()> {
        let mut src = File::open(path).map_err(sftp::Error::Local)?;
        let sftp = self.sftp();
        let handle = sftp.open(tmp, sftp::OPEN_WRITE | sftp::OPEN_CREAT | sftp::OPEN_TRUNC)?;
        let written = sftp.write_from(&handle, &mut src, &mut |n| progress.set(n, false));
        let closed = match &written {
            Err(e) if e.is_connection_lost() => Ok(()),
            _ => sftp.close(&handle),
        };
        let sent = written?;
        closed?;
        if sent != size {
            let message = format!("file changed during upload: sent {} of {} bytes", sent, size);
            return Err(sftp::Error::Local(io::Error::other(message)));
        }
        match sftp.stat(tmp)? {
            Some(attrs) if attrs.size == Some(size) => Ok(()),
            other => Err(sftp::Error::Status {
                code: 4,
                message: format!("server has {:?} of {} bytes", other.and_then(|a| a.size).unwrap_or(0), size),
            }),
        }
    }

    fn upload_local(&mut self, path: &str, oid: &str, size: u64, progress: &mut Progress) -> Result<bool, Failure> {
        let dir = PathBuf::from(&self.dest.dir);
        let dst = dir.join(oid);
        if fs::metadata(&dst).map(|m| m.is_file() && m.len() == size).unwrap_or(false) {
            return Ok(true);
        }
        fs::create_dir_all(&dir).map_err(fatal)?;
        let tmp = dir.join(format!("{}.tmp-{}", oid, unique_suffix()));
        let copied = (|| {
            let mut src = File::open(path)?;
            let mut out = File::create(&tmp)?;
            copy(&mut src, &mut out, &mut |n| progress.set(n, false))?;
            drop(out);
            fs::rename(&tmp, &dst)
        })();
        if let Err(e) = copied {
            let _ = fs::remove_file(&tmp);
            return Err(fatal(e));
        }
        Ok(false)
    }

    /// Fetches `<dir>/<oid>` into a temporary file and checks that its SHA-256
    /// is the oid before handing it to git-lfs.
    fn download(&mut self, req: &Request, progress: &mut Progress) -> Result<Option<String>, String> {
        let dir = self.download_dir();
        let (path, size) = self.retry(&format!("download {}", req.oid), |agent| {
            agent.download_once(&req.oid, dir.as_ref(), progress)
        })?;
        progress.set(size, true);
        self.stats.downloaded += 1;
        self.stats.bytes += size;
        Ok(Some(path))
    }

    fn download_once(&mut self, oid: &str, dir: Option<&PathBuf>, progress: &mut Progress) -> Result<(String, u64), Failure> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("git-lfs-agent-scp-");
        let mut tmp = match dir {
            Some(dir) => builder.tempfile_in(dir),
            None => builder.tempfile(),
        }
        .map_err(fatal)?; // deleted again on every error path below

        let mut out = HashWriter { file: tmp.as_file_mut(), hasher: Sha256::new() };
        let size = if self.dest.local {
            let mut src = File::open(PathBuf::from(&self.dest.dir).join(oid)).map_err(fatal)?;
            copy(&mut src, &mut out, &mut |n| progress.set(n, false)).map_err(fatal)?
        } else {
            let src = remote_join(&self.dest.dir, oid);
            let sftp = self.sftp();
            let size = match sftp.stat(&src)? {
                Some(attrs) => attrs.size.ok_or_else(|| fatal("server does not report the file size"))?,
                None => return Err(fatal(format!("{} is not on the server", src))),
            };
            let handle = sftp.open(&src, sftp::OPEN_READ)?;
            let read = sftp.read_to(&handle, size, &mut out, &mut |n| progress.set(n, false));
            if !matches!(&read, Err(e) if e.is_connection_lost()) {
                sftp.close(&handle)?;
            }
            read?
        };
        let got: String = out.hasher.finalize().iter().map(|b| format!("{:02x}", b)).collect();
        if got != oid {
            return Err(fatal(format!(
                "SHA-256 mismatch: the file on the server is {} bytes with hash {}",
                size, got
            )));
        }
        let (file, path) = tmp.keep().map_err(fatal)?;
        drop(file); // git-lfs moves the file, which needs it closed on Windows
        Ok((path.to_string_lossy().into_owned(), size))
    }

    /// Prefers the repository's own lfs/tmp so that git-lfs can move the
    /// result into place with a rename even when the system temp directory is
    /// on another drive. None means the system temp directory.
    fn download_dir(&mut self) -> Option<PathBuf> {
        if self.download_dir.is_none() {
            let dir = Command::new("git")
                .args(["rev-parse", "--git-path", "lfs/tmp"])
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
                .and_then(|dir| std::path::absolute(dir).ok())
                .filter(|dir| fs::create_dir_all(dir).is_ok());
            self.download_dir = Some(dir);
        }
        self.download_dir.clone().flatten()
    }

    fn transfer(&mut self, req: &Request) {
        let mut progress = Progress { oid: &req.oid, reported: 0, last: None };
        let valid = req.oid.len() == 64 && req.oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let result = if !valid {
            Err(format!("invalid oid {:?}", req.oid))
        } else if req.event == "upload" {
            self.upload(req, &mut progress)
        } else {
            self.download(req, &mut progress)
        };
        match result {
            Ok(Some(path)) => println!("{}", json!({"event": "complete", "oid": req.oid, "path": path})),
            Ok(None) => println!("{}", json!({"event": "complete", "oid": req.oid})),
            Err(message) => {
                self.stats.failed += 1;
                self.log.log(&format!("{} {} failed: {}", req.event, req.oid, message));
                let message = format!("{} failed: {}", req.event, message);
                println!("{}", json!({"event": "complete", "oid": req.oid, "error": {"code": 1, "message": message}}));
            }
        }
    }
}

struct HashWriter<'a> {
    file: &'a mut File,
    hasher: Sha256,
}

impl Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write_all(buf)?;
        self.hasher.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn copy(src: &mut dyn Read, dst: &mut dyn Write, progress: &mut dyn FnMut(u64)) -> io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        dst.write_all(&buf[..n])?;
        total += n as u64;
        progress(total);
    }
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, COUNTER.fetch_add(1, Ordering::Relaxed))
}

// ---------------------------------------------------------------------------
// settings from the environment

/// Splits on spaces; double quotes keep a value with spaces together.
fn split_args(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut started) = (false, false);
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            ' ' | '\t' if !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            _ => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

/// How long to wait before each reconnect attempt, e.g. "5s,10s,500ms".
fn retry_delays() -> Vec<Duration> {
    match env::var("GIT_LFS_AGENT_SCP_RETRY_DELAYS") {
        Ok(v) => v.split(',').filter_map(|f| parse_duration(f.trim())).collect(),
        Err(_) => [5, 10, 20, 40, 60].into_iter().map(Duration::from_secs).collect(),
    }
}

fn parse_duration(s: &str) -> Option<Duration> {
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.trim().parse().ok().map(Duration::from_millis);
    }
    s.strip_suffix('s').unwrap_or(s).trim().parse().ok().map(Duration::from_secs)
}

// ---------------------------------------------------------------------------

fn main() {
    // get args
    let args: Vec<String> = env::args().collect();

    const VERSION: &str = env!("CARGO_PKG_VERSION");

    // show help version
    if args.len() == 2 && (args[1] == "-h" || args[1] == "--help") {
        println!("git-lfs-agent-scp v{}", VERSION);
        println!("Usage: git-lfs-agent-scp <destination>");
        println!("  <destination> is [user@]host:path, scp://[user@]host[:port]/path, or a local directory");
        std::process::exit(0);

    // show version
    } else if args.len() == 2 && (args[1] == "-v" || args[1] == "--version") {
        println!("git-lfs-agent-scp v{}", VERSION);
        std::process::exit(0);
    }

    let log = Logger::open();
    let dest = match parse_destination(&args[1..].join(" ")) {
        Ok(dest) => dest,
        Err(e) => {
            log.log(&format!("bad arguments {:?}: {}", &args[1..], e));
            std::process::exit(2);
        }
    };

    let mut agent = Agent {
        dest,
        ssh: env::var("GIT_LFS_AGENT_SCP_SSH").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "ssh".to_string()),
        ssh_args: split_args(&env::var("GIT_LFS_AGENT_SCP_SSH_ARGS").unwrap_or_default()),
        delays: retry_delays(),
        log,
        conn: None,
        connects: 0,
        dir_ready: false,
        stale: Vec::new(),
        download_dir: None,
        stats: Stats::default(),
    };
    let started = Instant::now();

    // read stdin
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(req) => req,
            Err(e) => {
                agent.log.log(&format!("ignoring malformed request {:?}: {}", line, e));
                continue;
            }
        };
        match req.event.as_str() {
            "init" => {
                if req.concurrent && req.concurrenttransfers > 1 && !agent.dest.local {
                    agent.log.log(&format!(
                        "warning: git-lfs runs up to {} agents at once, each with its own ssh connection; \
                         set `git config lfs.customtransfer.<name>.concurrent false`",
                        req.concurrenttransfers
                    ));
                }
                match agent.retry("init", |_| Ok(())) {
                    Ok(()) => println!("{{}}"),
                    Err(message) => {
                        agent.log.log(&format!("init failed: {}", message));
                        println!("{}", json!({"error": {"code": 32, "message": message}}));
                    }
                }
            }
            "upload" | "download" => agent.transfer(&req),
            "terminate" => break,
            other => agent.log.log(&format!("ignoring unknown event {:?}", other)),
        }
    }

    agent.disconnect();
    let s = &agent.stats;
    if s.uploaded + s.skipped + s.downloaded + s.failed > 0 {
        agent.log.log(&format!(
            "session done in {:.3}s: uploaded {}, already on server {}, downloaded {}, failed {}, {} bytes, ssh connections {}",
            started.elapsed().as_secs_f64(),
            s.uploaded,
            s.skipped,
            s.downloaded,
            s.failed,
            s.bytes,
            agent.connects
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(host: &str, port: Option<&str>, dir: &str) -> Destination {
        Destination { local: false, host: host.to_string(), port: port.map(str::to_string), dir: dir.to_string() }
    }

    fn local(dir: &str) -> Destination {
        Destination { local: true, host: String::new(), port: None, dir: dir.to_string() }
    }

    #[test]
    fn destinations() {
        let cases = [
            ("anno-git-lfs-server:git-lfs/Karatsu_ue5", remote("anno-git-lfs-server", None, "git-lfs/Karatsu_ue5")),
            ("anno-git-lfs-server:~/git-lfs/Karatsu_ue5/", remote("anno-git-lfs-server", None, "git-lfs/Karatsu_ue5")),
            ("user@server.example.com:/home/git/my-lfs-files", remote("user@server.example.com", None, "/home/git/my-lfs-files")),
            ("host:", remote("host", None, ".")),
            ("host:dir with space", remote("host", None, "dir with space")),
            ("user@[::1]:lfs", remote("user@::1", None, "lfs")),
            ("scp://user@host:2222/git-lfs/x", remote("user@host", Some("2222"), "git-lfs/x")),
            ("scp://host//abs/path", remote("host", None, "/abs/path")),
            ("/tmp/lfs", local("/tmp/lfs")),
            ("./rel:odd", local("./rel:odd")),
            ("plain-dir", local("plain-dir")),
        ];
        for (arg, want) in cases {
            assert_eq!(parse_destination(arg), Ok(want), "{}", arg);
        }
        assert!(parse_destination("").is_err());
        if cfg!(windows) {
            assert_eq!(parse_destination(r"C:\lfs\store"), Ok(local(r"C:\lfs\store")));
            assert_eq!(parse_destination("D:/lfs"), Ok(local("D:/lfs")));
        }
    }

    #[test]
    fn remote_paths() {
        assert_eq!(remote_join(".", "abc"), "abc");
        assert_eq!(remote_join("/", "abc"), "/abc");
        assert_eq!(remote_join("git-lfs/x", "abc"), "git-lfs/x/abc");
    }

    #[test]
    fn environment_values() {
        assert_eq!(split_args(r#"-F "C:/my dir/config"  -p 2222"#), ["-F", "C:/my dir/config", "-p", "2222"]);
        assert_eq!(parse_duration("200ms"), Some(Duration::from_millis(200)));
        assert_eq!(parse_duration("5s"), Some(Duration::from_secs(5)));
        assert_eq!(parse_duration("7"), Some(Duration::from_secs(7)));
        assert_eq!(parse_duration("x"), None);
    }

    #[test]
    fn timestamps_look_right() {
        let t = timestamp();
        assert_eq!(t.len(), 24, "{}", t);
        assert!(t.starts_with("20") && t.ends_with('Z'), "{}", t);
    }
}
