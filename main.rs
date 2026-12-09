// Not used yet; the transfer code switches to it in the next commit.
#[allow(dead_code)]
mod sftp;

use std::env;
use std::io::{self, BufRead};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use std::process::Command;

use serde::{Deserialize, Serialize};

use simple_home_dir::expand_tilde;

// event json examples
// init
// { "event": "init", "operation": "download", "remote": "origin", "concurrent": true, "concurrenttransfers": 3 }
// upload
// { "event": "upload", "oid": "bf3e3e2af9366a3b704ae0c31de5afa64193ebabffde2091936ad2e7510bc03a", "size": 346232, "path": "/path/to/file.png", "action": { "href": "nfs://server/path", "header": { "key": "value" } } }
// download
// { "event": "download", "oid": "22ab5f63670800cc7be06dbed816012b0dc411e774754c7579467d2536a9cf3e", "size": 21245, "action": { "href": "nfs://server/path", "header": { "key": "value" } } }

const MAX_LOG_SIZE: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize, Debug)]
struct EventInit {
    event: String,
    operation: String,
    remote: String,
    concurrent: bool,
    concurrenttransfers: u64,
}

#[derive(Serialize, Deserialize, Debug)]
struct EventTerminate {
    event: String,
}

#[derive(Serialize, Deserialize, Debug)]
struct EventUpload {
    event: String,
    oid: String,
    size: u64,
    path: String,
    action: Option<Action>,
}

#[derive(Serialize, Deserialize, Debug)]
struct EventDownload {
    event: String,
    oid: String,
    size: u64,
    action: Option<Action>,
}

#[derive(Serialize, Deserialize, Debug)]
struct Action {
    href: String,
    header: Header,
}

#[derive(Serialize, Deserialize, Debug)]
struct Header {
    key: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(untagged)]
enum Event {
    Init(EventInit),
    Upload(EventUpload),
    Download(EventDownload),
    Terminate(EventTerminate),
}

#[derive(Serialize, Deserialize, Debug)]
struct DownloadResponse {
    event: String,
    oid: String,
    path: String,
}

#[derive(Serialize, Deserialize, Debug)]
struct UploadResponse {
    event: String,
    oid: String
}

#[derive(Serialize, Deserialize, Debug)]
struct EmptyResponse {}

#[derive(Serialize, Deserialize, Debug)]
struct ErrorResponse {
    event: String,
    oid: String,
    error: Error
}

#[derive(Serialize, Deserialize, Debug)]
struct Error {
    code: u64,
    message: String,
}

enum Response {
    Download(DownloadResponse),
    Upload(UploadResponse),
    Empty(EmptyResponse),
    Error(ErrorResponse),
}


fn respond(obj: Response) {
    // let json = serde_json::to_string(&obj).unwrap()
    // println!("{}", json);
    let json = match obj {
        Response::Download(download_response) => serde_json::to_string(&download_response).unwrap(),
        Response::Upload(upload_response) => serde_json::to_string(&upload_response).unwrap(),
        Response::Empty(empty_response) => serde_json::to_string(&empty_response).unwrap(),
        Response::Error(error_response) => serde_json::to_string(&error_response).unwrap(),
    };

    println!("{}", json);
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

fn get_event (ev: &Event) -> String {
    match ev {
        Event::Init(_) => "init".to_string(),
        Event::Terminate(_) => "terminate".to_string(),
        Event::Upload(_) => "upload".to_string(),
        Event::Download(_) => "download".to_string(),
    }
}

fn main() {
    // get args
    let args: Vec<String> = env::args().collect();

    const VERSION: &str = env!("CARGO_PKG_VERSION");

    // show help version
    if args.len() == 2 && (args[1] == "-h" || args[1] == "--help") {
        println!("git-lfs-agent-scp v{}", VERSION);
        println!("Usage: git-lfs-agent-scp <scp args>");
        // exit
        std::process::exit(0);

    // show version
    } else if args.len() == 2 && (args[1] == "-v" || args[1] == "--version") {
        println!("git-lfs-agent-scp v{}", VERSION);
        // exit
        std::process::exit(0);
    }

    let scp_args = &args[1..];
    let scp_arg_str = scp_args.join(" ");
    let log = Logger::open();

    // read stdin
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        let obj:Event = serde_json::from_str(&line).unwrap();
        let event = get_event(&obj);

        // // write to log for debug (with typename of obj)
        // let mut log_file = get_log_file();
        // log_file.write_all(format!("{}: {}\n", event, line).as_bytes()).unwrap();

        if event == "init" {
            respond(Response::Empty(EmptyResponse {}));
        } else if event == "terminate" {
            // pass
        } else if event == "upload" {
            let ev = match obj {
                Event::Upload(ref e) => e,
                _ => panic!("invalid event"),
            };
            // call scp to upload file
            let src_path = &ev.path;
            // let dst_path = Path::new(&scp_arg_str).join(&ev.oid);
            let sep = "/";
            let dst_path = format!("{}{}{}", &scp_arg_str, sep, &ev.oid);
            let cmd = Command::new("scp")
                .arg(src_path)
                .arg(dst_path)
                .output()
                .expect("failed to execute process");
            if cmd.status.success() {
                respond(Response::Upload(UploadResponse {
                    event: "complete".to_string(),
                    oid: ev.oid.clone(),
                }));
            } else {
                respond(Response::Error(ErrorResponse {
                    event: "complete".to_string(),
                    oid: ev.oid.clone(),
                    error: Error {
                        code: 1,
                        message: "Upload failed".to_string(),
                    },
                }));

                log.log(&format!("upload failed: {:?} ( request json: {:?})", cmd, ev));
            }
        } else if event == "download" {
            let ev = match obj {
                Event::Download(e) => e,
                _ => panic!("invalid event"),
            };
            // call scp to download file
            let (_tmp_file, tmp_path_buf) = tempfile::NamedTempFile::new().unwrap().keep().unwrap();
            let tmp_path = tmp_path_buf.to_str().unwrap();

            let sep = "/";
            // let src_path = Path::new(&scp_arg_str).join(&ev.oid);
            let src_path = format!("{}{}{}", &scp_arg_str, sep, &ev.oid);
            let cmd = Command::new("scp")
                .arg(src_path)
                .arg(tmp_path)
                .output()
                .expect("failed to execute process");
            if cmd.status.success() {
                respond(Response::Download(DownloadResponse {
                    event: "complete".to_string(),
                    oid: ev.oid.clone(),
                    path: tmp_path.to_string(),
                }));
            } else {
                respond(Response::Error(ErrorResponse {
                    event: "complete".to_string(),
                    oid: ev.oid.clone(),
                    error: Error {
                        code: 1,
                        message: "Download failed".to_string(),
                    },
                }));

                log.log(&format!("download failed: {:?} ( request json: {:?})", cmd, ev));
            }
        }
    }
}