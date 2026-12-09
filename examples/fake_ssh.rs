//! Stand-in for `ssh`, used by tests/integration.rs through GIT_LFS_AGENT_SCP_SSH.
//!
//! Every start counts as one ssh connection: it appends its arguments as a
//! line to `$FAKE_SSH_STATE/connections`, then serves SFTP on stdin/stdout
//! by running the real OpenSSH `sftp-server` (`$FAKE_SSH_SFTP_SERVER`) inside
//! `$FAKE_SSH_ROOT`, which plays the role of the home directory.
//!
//! `$FAKE_SSH_DROP_AFTER` (e.g. "300000,300000") makes the n-th connection
//! die after that many bytes from the client, like a server that resets
//! connections in the middle of a transfer.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{exit, Command, Stdio};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let state = env::var("FAKE_SSH_STATE").expect("FAKE_SSH_STATE");
    let server = env::var("FAKE_SSH_SFTP_SERVER").expect("FAKE_SSH_SFTP_SERVER");
    let root = env::var("FAKE_SSH_ROOT").expect("FAKE_SSH_ROOT");

    let log = Path::new(&state).join("connections");
    let index = fs::read_to_string(&log).map(|s| s.lines().count()).unwrap_or(0);
    let mut file = OpenOptions::new().append(true).create(true).open(&log).expect("connection log");
    writeln!(file, "{}", args.join(" ")).expect("connection log");

    // The agent must ask for the sftp subsystem of the host it was given.
    let n = args.len();
    if n < 4 || args[n - 4] != "-s" || args[n - 3] != "--" || args[n - 1] != "sftp" {
        eprintln!("fake_ssh: unexpected arguments {:?}", args);
        exit(2);
    }

    let limit = env::var("FAKE_SSH_DROP_AFTER")
        .ok()
        .and_then(|v| v.split(',').nth(index).and_then(|x| x.trim().parse::<u64>().ok()))
        .filter(|&x| x > 0);

    let mut cmd = Command::new(server);
    cmd.current_dir(root);
    let Some(limit) = limit else {
        exit(cmd.status().expect("start sftp-server").code().unwrap_or(1));
    };

    cmd.stdin(Stdio::piped());
    let mut child = cmd.spawn().expect("start sftp-server");
    let mut to_server = child.stdin.take().unwrap();
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 16 * 1024];
    let mut seen = 0u64;
    loop {
        let n = stdin.read(&mut buf).unwrap_or(0);
        if n == 0 {
            drop(to_server);
            exit(child.wait().ok().and_then(|s| s.code()).unwrap_or(1));
        }
        seen += n as u64;
        if seen >= limit {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!("fake_ssh: Connection reset by peer (simulated)");
            exit(255);
        }
        if to_server.write_all(&buf[..n]).is_err() {
            exit(255);
        }
    }
}
