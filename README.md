# `git-lfs-agent-scp`

A custom transfer agent for [`git-lfs`](https://git-lfs.github.com/) that stores LFS objects in a plain directory on a server you can reach with [`ssh`](https://www.openssh.com/).
This transfer agent makes it possible to use `git-lfs` in situations where the remote only speaks `ssh`.
This is useful if you do not want to install a `git-lfs` server.

The agent starts the system `ssh` **once per transfer session** (`ssh -s <host> sftp`) and moves every file over that single connection with SFTP.
Connecting is left entirely to `ssh`, so your `~/.ssh/config` (host aliases, ports, keys, `ProxyJump`, ...) and `known_hosts` checks apply as usual.
It does not rely on `ControlMaster`, so it behaves the same on Windows, macOS and Linux.

## Usage

Configure your local git repository as follows

```sh
$ git config lfs.standalonetransferagent scp # <1>
$ git config lfs.customtransfer.scp.path git-lfs-agent-scp # <2>
$ git config lfs.customtransfer.scp.args $DESTINATION # <3>
$ git config lfs.customtransfer.scp.concurrent false # <4> REQUIRED
```
1. tell `git-lfs` to use the transfer agent named "scp"
2. tell `git-lfs` what the name of the program is of the transfer agent
3. `$DESTINATION` is the place files tracked by `git-lfs` are stored when running `$ git push` and fetched from when running `$ git pull`
4. **required**: tell `git-lfs` to run one agent process instead of several in parallel

- **NOTE**: `$DESTINATION` has the same form as an `scp` target.
      As an example, `server.example.com:/home/git/my-lfs-files` ships files to a remote server over `ssh`.
      A path that does not start with `/` is relative to the home directory on the server.
      `scp://[user@]host[:port]/path` and a local directory are accepted too.

### Why `concurrent false` is required

Without it `git-lfs` starts `lfs.concurrenttransfers` agent processes at the same time (8 by default), and every process opens its own ssh connection.
Shared hosting providers often limit simultaneous or frequent ssh connections and answer with `Connection closed` / `Connection reset by peer`, or lock you out for a while.
With `concurrent false` a whole `git push` or `git lfs pull` uses exactly one ssh connection.
The agent writes a warning to its log when it is started without this setting.

## What the agent does

- **One connection**: all uploads / downloads of a session share one ssh connection.
- **Skips what is already there**: before uploading, the size of the file on the server is checked; if it matches, nothing is sent.
- **No half written files**: uploads go to `<oid>.tmp-<random>` and are renamed to `<oid>` only when complete.
- **Reconnects**: when the connection drops, the agent waits and reconnects (after 5s, 10s, 20s, 40s and 60s), then repeats the interrupted file. After that it gives up and reports the error to `git-lfs`.
- **Verifies downloads**: the SHA-256 of every downloaded file is compared with its oid before it is handed to `git-lfs`.
- **Progress**: byte progress is reported to `git-lfs`, so the progress meter moves during large files.

### Log

Errors, reconnects and a one line summary per session (including the number of ssh connections used) are appended to `~/.git-lfs-agent-scp/logs/errors.log`.
Every line starts with a UTC timestamp and the process id of the agent. The same messages go to stderr, which `git-lfs` shows when run with `GIT_TRACE=1`.

### Environment variables

| variable | meaning | default |
| --- | --- | --- |
| `GIT_LFS_AGENT_SCP_SSH` | ssh program to run | `ssh` (first one in `PATH`) |
| `GIT_LFS_AGENT_SCP_SSH_ARGS` | extra arguments for ssh, e.g. `-F /path/to/config` or `-p 2222` | none |
| `GIT_LFS_AGENT_SCP_RETRY_DELAYS` | waits before each reconnect attempt, e.g. `10s,30s,60s`; empty disables reconnecting | `5s,10s,20s,40s,60s` |
| `GIT_LFS_AGENT_SCP_LOG` | log file | `~/.git-lfs-agent-scp/logs/errors.log` |

### Notes

- The server must offer the SFTP subsystem (every stock OpenSSH server does).
- Authentication has to work without typing into the agent: use a key with `ssh-agent`, or a key without passphrase. Check with `ssh -s $HOST sftp </dev/null`.
- On Windows a destination like `x:/dir` (one letter before the colon) is a drive path, as with `scp`.
- If the agent is killed in the middle of an upload, a `<oid>.tmp-*` file can stay on the server. It is safe to delete.

## Install

Download pre-built executable binary from [Releases page](https://github.com/funatsufumiya/git-lfs-agent-scp/releases) (unzip it and move to `/usr/local/bin` or `C:¥Windows¥System32`).

## Build

Clone the source and run:

```bash
$ cargo build --release # just build
$ cargo install --path . # build and install
```

## Test

```bash
$ cargo test
```

The integration tests (`tests/integration.rs`) run the agent the way `git-lfs` does, including a real `git push` / `git lfs pull` of 400 files.
`ssh` is replaced by a stand-in (`examples/fake_ssh.rs`) that counts how often it is started and serves SFTP from a temporary directory with the OpenSSH `sftp-server` found on the machine (set `SFTP_SERVER` if it is somewhere unusual; without one these tests are skipped). No network and no real server are involved.

## Cross build

- from mac (arm64), build mac x64

```bash
$ rustup target add x86_64-apple-darwin
$ cargo build --release --target=x86_64-apple-darwin

# aarch64
# rustup target add aarch64-apple-darwin
# cargo build --release --target=aarch64-apple-darwin
```

- from mac, build linux

see https://github.com/rust-lang/rust/issues/34282#issuecomment-796182029

```bash
$ brew tap SergioBenitez/osxct
$ brew install x86_64-unknown-linux-gnu
$ brew tap messense/macos-cross-toolchains
$ brew install aarch64-unknown-linux-gnu
$ rustup target add x86_64-unknown-linux-gnu
$ rustup target add aarch64-unknown-linux-gnu
$ CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-unknown-linux-gnu-gcc cargo build --release --target=x86_64-unknown-linux-gnu

$ CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-unknown-linux-gnu-gcc cargo build --release --target=aarch64-unknown-linux-gnu
```

- from mac, build windows

```bash
$ brew install mingw-w64
$ rustup target add x86_64-pc-windows-gnu
$ CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-w64-mingw32-gcc cargo build --release --target=x86_64-pc-windows-gnu
```

## Acknowledgements

This project was created with fork from https://github.com/tdons/git-lfs-agent-scp
