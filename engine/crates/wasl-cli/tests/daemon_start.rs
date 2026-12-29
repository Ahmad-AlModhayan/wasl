//! `wasl daemon start` with its output captured through a pipe, as a script captures it (#223).
//!
//! The service it starts is this program under the name `wasld`: its own harness, so that it can
//! play both parts. It writes its process id into `WASL_HOME`, and only that process is stopped.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use wasl_ipc::{Handler, Paths, RemoteError, Request, Server, ok};

const PID_FILE: &str = "service.pid";

struct Service;

#[async_trait::async_trait]
impl Handler for Service {
    async fn handle(&self, request: Request) -> Result<serde_json::Value, RemoteError> {
        if let Request::Shutdown = request {
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                std::process::exit(0);
            });
        }
        ok(())
    }
}

/// The part of `wasld`. It ends by itself after two minutes, whatever becomes of the test.
fn serve() {
    let paths = Paths::for_user().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let server = Server::bind(&paths, Arc::new(Service), "test").unwrap();
        std::fs::write(paths.data.join(PID_FILE), std::process::id().to_string()).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(120), server.serve()).await;
    });
}

/// Stops the service this test started, if it is still there when the test ends.
struct Stop(PathBuf);

impl Drop for Stop {
    fn drop(&mut self) {
        let Ok(pid) = std::fs::read_to_string(&self.0) else {
            return;
        };
        let mut kill = if cfg!(windows) {
            let mut c = Command::new("taskkill");
            c.args(["/F", "/PID", &pid]);
            c
        } else {
            let mut c = Command::new("kill");
            c.args(["-9", &pid]);
            c
        };
        let _ = kill.stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

/// Runs `wasl` with both outputs on pipes, and waits for it and then for the pipes to end. `None`
/// when they don't end in time.
fn captured(wasl: &Path, home: &Path, args: &[&str]) -> Option<(ExitStatus, String)> {
    let mut child = Command::new(wasl)
        .args(args)
        .env("WASL_HOME", home)
        .env("WASL_LANG", "en")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let (done, ended) = mpsc::channel();
    std::thread::spawn(move || {
        let mut said = String::new();
        let _ = out.read_to_string(&mut said);
        let _ = err.read_to_string(&mut said);
        let _ = done.send((child.wait().unwrap(), said));
    });
    ended.recv_timeout(Duration::from_secs(30)).ok()
}

fn main() {
    let me = std::env::current_exe().unwrap();
    if me.file_stem().is_some_and(|n| n == "wasld") {
        return serve();
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    // `wasl` looks for the service next to itself.
    let suffix = std::env::consts::EXE_SUFFIX;
    let wasl = dir.path().join(format!("wasl{suffix}"));
    std::fs::copy(env!("CARGO_BIN_EXE_wasl"), &wasl).unwrap();
    std::fs::copy(&me, dir.path().join(format!("wasld{suffix}"))).unwrap();
    let _stop = Stop(home.join(PID_FILE));

    let (status, said) = captured(&wasl, &home, &["daemon", "start"])
        .expect("the capture of `wasl daemon start` never ended: the service holds its pipe");
    assert!(status.success(), "{said}");
    assert!(said.contains("test"), "the service that answered: {said}");

    let (status, said) = captured(&wasl, &home, &["daemon", "stop"]).expect("`daemon stop` hung");
    assert!(status.success(), "{said}");
    println!("test capturing_daemon_start_ends ... ok");
}
