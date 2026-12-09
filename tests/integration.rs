//! Drives the built agent the way git-lfs does.
//!
//! `ssh` is replaced by examples/fake_ssh.rs, which counts how often it is
//! started (= ssh connections) and serves SFTP from a temporary directory with
//! the real OpenSSH `sftp-server`. Tests that need it are skipped when no
//! `sftp-server` is found; set SFTP_SERVER to point at one.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const AGENT: &str = env!("CARGO_BIN_EXE_git-lfs-agent-scp");
const HOST: &str = "lfs-test-host";

fn fake_ssh() -> PathBuf {
    let name = if cfg!(windows) { "fake_ssh.exe" } else { "fake_ssh" };
    Path::new(AGENT).parent().unwrap().join("examples").join(name)
}

fn sftp_server() -> Option<PathBuf> {
    let candidates = [
        "/usr/libexec/sftp-server",
        "/usr/lib/openssh/sftp-server",
        "/usr/lib/ssh/sftp-server",
        "/usr/libexec/openssh/sftp-server",
        "C:/Program Files/Git/usr/lib/ssh/sftp-server.exe",
        "C:/Windows/System32/OpenSSH/sftp-server.exe",
    ];
    std::env::var_os("SFTP_SERVER")
        .map(PathBuf::from)
        .into_iter()
        .chain(candidates.iter().map(PathBuf::from))
        .find(|p| p.is_file())
}

/// A temporary "server": `root` is the home directory an SFTP session starts in.
struct Server {
    _dir: TempDir,
    work: PathBuf,
    root: PathBuf,
    state: PathBuf,
    env: Vec<(String, String)>,
}

impl Server {
    /// None (test skipped) when there is no sftp-server on this machine.
    fn start() -> Option<Server> {
        let Some(sftp_server) = sftp_server() else {
            eprintln!("skipped: no OpenSSH sftp-server found (set SFTP_SERVER)");
            return None;
        };
        let mut server = Server::local();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        server.env.extend([
            ("GIT_LFS_AGENT_SCP_SSH".to_string(), s(&fake_ssh())),
            ("GIT_LFS_AGENT_SCP_SSH_ARGS".to_string(), String::new()),
            ("FAKE_SSH_STATE".to_string(), s(&server.state)),
            ("FAKE_SSH_ROOT".to_string(), s(&server.root)),
            ("FAKE_SSH_SFTP_SERVER".to_string(), s(&sftp_server)),
        ]);
        Some(server)
    }

    /// Only temporary directories and a private log file, no ssh.
    fn local() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        // Windows: drop the \\?\ prefix canonicalize adds; msys programs do not understand it.
        let base = PathBuf::from(base.to_string_lossy().trim_start_matches(r"\\?\"));
        let (work, root, state) = (base.join("work"), base.join("home"), base.join("state"));
        for d in [&work, &root, &state] {
            fs::create_dir(d).unwrap();
        }
        let env = vec![
            ("GIT_LFS_AGENT_SCP_LOG".to_string(), state.join("agent.log").to_string_lossy().into_owned()),
            ("GIT_LFS_AGENT_SCP_RETRY_DELAYS".to_string(), "200ms,200ms,200ms".to_string()),
        ];
        Server { _dir: dir, work, root, state, env }
    }

    fn drop_connections_after(&mut self, limits: &str) {
        self.env.push(("FAKE_SSH_DROP_AFTER".to_string(), limits.to_string()));
    }

    fn connections(&self) -> Vec<String> {
        fs::read_to_string(self.state.join("connections"))
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn last_log_line(&self) -> String {
        let log = fs::read_to_string(self.state.join("agent.log")).unwrap();
        log.trim_end().lines().last().unwrap().to_string()
    }

    /// Plays one git-lfs session: init, one request per object, terminate.
    fn run(&self, dest: &str, operation: &str, objects: &[Object]) -> Vec<Value> {
        let mut input = json!({"event": "init", "operation": operation, "remote": "origin",
                               "concurrent": false, "concurrenttransfers": 1})
        .to_string()
            + "\n";
        for o in objects {
            let mut req = json!({"event": operation, "oid": o.oid, "size": o.data.len(), "action": null});
            if operation == "upload" {
                req["path"] = json!(o.path.to_string_lossy());
            }
            input += &(req.to_string() + "\n");
        }
        input += "{\"event\":\"terminate\"}\n";

        let mut child = Command::new(AGENT)
            .arg(dest)
            .current_dir(&self.work)
            .envs(self.env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let feeder = std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
        let out = child.wait_with_output().unwrap();
        feeder.join().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "agent failed: {}", stderr);
        let replies: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad reply {:?}: {}", l, e)))
            .collect();
        assert!(!replies.is_empty(), "no reply from the agent: {}", stderr);
        replies
    }
}

struct Object {
    oid: String,
    path: PathBuf,
    data: Vec<u8>,
}

/// Small deterministic generator, so the tests need no extra crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n + 8);
        while v.len() < n {
            v.extend_from_slice(&self.next().to_le_bytes());
        }
        v.truncate(n);
        v
    }
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{:02x}", b)).collect()
}

fn make_objects(dir: &Path, sizes: &[usize]) -> Vec<Object> {
    let mut rng = Rng(0x9E3779B97F4A7C15 ^ sizes.len() as u64);
    sizes
        .iter()
        .map(|&size| {
            let data = rng.bytes(size);
            let oid = sha256(&data);
            let path = dir.join(&oid);
            fs::write(&path, &data).unwrap();
            Object { oid, path, data }
        })
        .collect()
}

fn small_sizes(n: usize) -> Vec<usize> {
    let mut rng = Rng(1);
    (0..n).map(|_| (rng.next() % (64 * 1024)) as usize).collect()
}

/// Checks the init reply and returns the complete events by oid.
fn completed<'a>(replies: &'a [Value], objects: &[Object]) -> HashMap<String, &'a Value> {
    assert!(replies[0].get("error").is_none(), "init failed: {}", replies[0]);
    let done: HashMap<String, &Value> = replies[1..]
        .iter()
        .filter(|r| r["event"] == "complete")
        .map(|r| (r["oid"].as_str().unwrap().to_string(), r))
        .collect();
    assert_eq!(done.len(), objects.len(), "one complete event per object");
    done
}

fn all_ok<'a>(replies: &'a [Value], objects: &[Object]) -> HashMap<String, &'a Value> {
    let done = completed(replies, objects);
    for r in done.values() {
        assert!(r.get("error").is_none(), "transfer failed: {}", r);
    }
    done
}

fn check_store(dir: &Path, objects: &[Object]) {
    let names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    let leftovers: Vec<&String> = names.iter().filter(|n| n.contains(".tmp-")).collect();
    assert!(leftovers.is_empty(), "temporary files left on the server: {:?}", leftovers);
    assert_eq!(names.len(), objects.len(), "number of objects on the server");
    for o in objects {
        assert!(fs::read(dir.join(&o.oid)).unwrap() == o.data, "{}: content differs on the server", o.oid);
    }
}

fn check_downloads(done: &HashMap<String, &Value>, objects: &[Object]) {
    for o in objects {
        let path = done[&o.oid]["path"].as_str().unwrap();
        let got = fs::read(path).unwrap();
        fs::remove_file(path).unwrap();
        assert!(got == o.data, "{}: downloaded content differs", o.oid);
    }
}

fn check_progress(replies: &[Value], oid: &str, size: u64) {
    let (mut events, mut sum, mut last) = (0, 0u64, 0u64);
    for r in replies.iter().filter(|r| r["event"] == "progress" && r["oid"] == oid) {
        let so_far = r["bytesSoFar"].as_u64().unwrap();
        assert!(so_far > last, "progress went from {} to {}", last, so_far);
        events += 1;
        sum += r["bytesSinceLast"].as_u64().unwrap();
        last = so_far;
    }
    assert!(events > 0 && sum == size && last == size, "progress: {} events, sum {}, last {}, size {}", events, sum, last, size);
}

/// 300 small objects, a large one and an empty one go up, are skipped on a
/// second push and come back down. Each session may start ssh exactly once.
#[test]
fn one_connection_per_session() {
    let Some(server) = Server::start() else { return };
    const BIG: usize = 24 * 1024 * 1024;
    let mut sizes = small_sizes(300);
    sizes.extend([BIG, 0]);
    let objects = make_objects(&server.work, &sizes);
    let dest = format!("{}:git-lfs/Some_repo", HOST);
    let store = server.root.join("git-lfs").join("Some_repo");

    let replies = server.run(&dest, "upload", &objects);
    all_ok(&replies, &objects);
    let connections = server.connections();
    assert_eq!(connections.len(), 1, "upload of {} objects: ssh connections", objects.len());
    assert!(connections[0].ends_with(&format!("-s -- {} sftp", HOST)), "ssh arguments: {}", connections[0]);
    check_store(&store, &objects);
    check_progress(&replies, &objects[300].oid, BIG as u64);
    println!("upload:   {}", server.last_log_line());

    // Second push: everything is already there, nothing is sent again.
    let before = fs::metadata(store.join(&objects[300].oid)).unwrap().modified().unwrap();
    all_ok(&server.run(&dest, "upload", &objects), &objects);
    assert_eq!(server.connections().len(), 2, "second upload: one more ssh connection");
    let after = fs::metadata(store.join(&objects[300].oid)).unwrap().modified().unwrap();
    assert_eq!(before, after, "an existing object was uploaded again");
    let line = server.last_log_line();
    assert!(line.contains(&format!("uploaded 0, already on server {},", objects.len())), "{}", line);
    println!("re-push:  {}", line);

    let replies = server.run(&dest, "download", &objects);
    check_downloads(&all_ok(&replies, &objects), &objects);
    assert_eq!(server.connections().len(), 3, "download: one more ssh connection");
    check_progress(&replies, &objects[300].oid, BIG as u64);
    println!("download: {}", server.last_log_line());
}

/// The first two connections die mid transfer; the agent has to reconnect and
/// still deliver every object, without leaving temporary files behind.
#[test]
fn reconnects_after_dropped_connections() {
    let Some(mut server) = Server::start() else { return };
    server.drop_connections_after("300000,300000");
    let objects = make_objects(&server.work, &[32 * 1024; 40]);

    all_ok(&server.run(&format!("{}:store", HOST), "upload", &objects), &objects);
    assert_eq!(server.connections().len(), 3, "ssh connections (two were cut)");
    check_store(&server.root.join("store"), &objects);
    println!("{}", server.last_log_line());
}

#[test]
fn gives_up_when_the_connection_keeps_dropping() {
    let Some(mut server) = Server::start() else { return };
    server.drop_connections_after("50000,50000,50000,50000,50000,50000");
    let objects = make_objects(&server.work, &[200 * 1024]);

    let replies = server.run(&format!("{}:store", HOST), "upload", &objects);
    let done = completed(&replies, &objects);
    let message = done[&objects[0].oid]["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("giving up after 4 attempts"), "{}", done[&objects[0].oid]);
    assert_eq!(server.connections().len(), 4, "1 connection + 3 retries");
}

#[test]
fn download_verifies_sha256() {
    let Some(server) = Server::start() else { return };
    let objects = make_objects(&server.work, &[5000, 6000]);
    let store = server.root.join("store");
    fs::create_dir(&store).unwrap();
    // One object is truncated on the server, as an interrupted scp leaves it.
    fs::write(store.join(&objects[0].oid), &objects[0].data[..1234]).unwrap();
    fs::write(store.join(&objects[1].oid), &objects[1].data).unwrap();
    let dest = format!("{}:store", HOST);

    let replies = server.run(&dest, "download", &objects);
    let done = completed(&replies, &objects);
    let message = done[&objects[0].oid]["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("SHA-256 mismatch"), "truncated object: {}", done[&objects[0].oid]);
    assert!(done[&objects[1].oid].get("error").is_none(), "good object: {}", done[&objects[1].oid]);
    fs::remove_file(done[&objects[1].oid]["path"].as_str().unwrap()).unwrap();
    assert_eq!(server.connections().len(), 1);

    // Pushing again repairs the truncated object, because its size is wrong.
    all_ok(&server.run(&dest, "upload", &objects), &objects);
    check_store(&store, &objects);
}

#[test]
fn missing_object_is_an_error_not_a_retry() {
    let Some(server) = Server::start() else { return };
    let objects = make_objects(&server.work, &[100]);
    let replies = server.run(&format!("{}:store", HOST), "download", &objects);
    let done = completed(&replies, &objects);
    assert!(done[&objects[0].oid].get("error").is_some());
    assert_eq!(server.connections().len(), 1, "a missing file must not cause reconnects");
}

#[test]
fn init_reports_a_failed_connection() {
    let Some(mut server) = Server::start() else { return };
    // An "ssh" that cannot be started at all.
    server.env.push(("GIT_LFS_AGENT_SCP_SSH".to_string(), "no-such-ssh-program".to_string()));
    let objects = make_objects(&server.work, &[10]);
    let replies = server.run(&format!("{}:store", HOST), "upload", &objects);
    assert_eq!(replies[0]["error"]["code"], 32, "{}", replies[0]);
}

#[test]
fn local_directory_destination() {
    let server = Server::local();
    let objects = make_objects(&server.work, &small_sizes(20));
    let store = server.root.join("store");
    let dest = store.to_string_lossy().into_owned();
    all_ok(&server.run(&dest, "upload", &objects), &objects);
    check_store(&store, &objects);
    check_downloads(&all_ok(&server.run(&dest, "download", &objects), &objects), &objects);
}

/// Several agents logging at the same time must not mix their lines.
#[test]
fn log_lines_stay_whole() {
    let server = Server::local();
    let objects = make_objects(&server.work, &[0; 1]);
    let mut missing = Vec::new();
    for i in 0..100 {
        // 100 uploads of files that do not exist: each one logs a line.
        let oid = sha256(format!("missing {}", i).as_bytes());
        missing.push(Object { path: server.work.join(format!("missing-{}", i)), oid, data: Vec::new() });
    }
    drop(objects);
    const AGENTS: usize = 6;
    let dest = server.root.join("store").to_string_lossy().into_owned();
    std::thread::scope(|scope| {
        for _ in 0..AGENTS {
            scope.spawn(|| server.run(&dest, "upload", &missing));
        }
    });
    let log = fs::read_to_string(server.state.join("agent.log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), AGENTS * (missing.len() + 1), "number of log lines");
    for line in lines {
        let mut parts = line.splitn(3, ' ');
        let (time, pid, message) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap_or(""));
        let pid_ok = pid.starts_with('[') && pid.ends_with(']') && pid[1..pid.len() - 1].parse::<u32>().is_ok();
        let message_ok = (message.starts_with("upload ") && message.contains(" failed: ")) || message.starts_with("session done ");
        assert!(time.len() == 24 && time.ends_with('Z') && pid_ok && message_ok, "mangled log line: {:?}", line);
    }
}

fn git(dir: &Path, env: &[(String, String)], args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(dir).envs(env.iter().cloned()).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {}: {}", args.join(" "), text);
    text
}

/// The real thing: `git push` and `git lfs pull` of a few hundred LFS files.
#[test]
fn git_lfs_push_and_pull() {
    let Some(server) = Server::start() else { return };
    if !Command::new("git").args(["lfs", "version"]).output().map(|o| o.status.success()).unwrap_or(false) {
        eprintln!("skipped: git-lfs is not installed");
        return;
    }
    let mut env = server.env.clone();
    for (k, v) in [
        ("GIT_CONFIG_GLOBAL", server.state.join("gitconfig").to_string_lossy().as_ref()),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@example.com"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@example.com"),
    ] {
        env.push((k.to_string(), v.to_string()));
    }
    let (src, bare, clone) = (server.work.join("src"), server.work.join("remote.git"), server.work.join("clone"));
    let configure = |dir: &Path| {
        git(dir, &env, &["lfs", "install", "--local"]);
        git(dir, &env, &["config", "lfs.standalonetransferagent", "scp"]);
        git(dir, &env, &["config", "lfs.customtransfer.scp.path", &AGENT.replace('\\', "/")]);
        git(dir, &env, &["config", "lfs.customtransfer.scp.args", &format!("{}:git-lfs/e2e", HOST)]);
        git(dir, &env, &["config", "lfs.customtransfer.scp.concurrent", "false"]);
    };

    git(&server.work, &env, &["init", "--bare", bare.to_str().unwrap()]);
    git(&server.work, &env, &["init", src.to_str().unwrap()]);
    configure(&src);
    git(&src, &env, &["lfs", "track", "*.bin"]);
    const FILES: usize = 400;
    let mut rng = Rng(7);
    let mut want = Vec::new();
    for i in 0..FILES {
        let size = 1 + (rng.next() % (48 * 1024)) as usize;
        let data = rng.bytes(size);
        let name = format!("asset{:03}.bin", i);
        fs::write(src.join(&name), &data).unwrap();
        want.push((name, data));
    }
    git(&src, &env, &["add", "--all"]);
    git(&src, &env, &["commit", "-q", "-m", "assets"]);
    git(&src, &env, &["remote", "add", "origin", bare.to_str().unwrap()]);

    git(&src, &env, &["push", "origin", "HEAD:refs/heads/main"]);
    assert_eq!(server.connections().len(), 1, "git push of {} LFS files: ssh connections", FILES);
    let stored = fs::read_dir(server.root.join("git-lfs").join("e2e")).unwrap().count();
    assert_eq!(stored, FILES, "objects on the server");
    println!("push: {}", server.last_log_line());

    let mut clone_env = env.clone();
    clone_env.push(("GIT_LFS_SKIP_SMUDGE".to_string(), "1".to_string()));
    git(&server.work, &clone_env, &["clone", "-q", "--branch", "main", bare.to_str().unwrap(), clone.to_str().unwrap()]);
    configure(&clone);
    git(&clone, &env, &["lfs", "pull"]);
    assert_eq!(server.connections().len(), 2, "git lfs pull: one more ssh connection");
    for (name, data) in &want {
        assert!(fs::read(clone.join(name)).unwrap() == *data, "{} differs after git lfs pull", name);
    }
    println!("pull: {}", server.last_log_line());
}
