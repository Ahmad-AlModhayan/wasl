//! wasl#21: a second engine on one data folder refuses to open.

use std::sync::Arc;
use std::time::Duration;
use wasl_drive::DriveEndpoints;
use wasld::daemon::{Daemon, DaemonConfig};
use wasld::oauth::OAuthConfig;
use wasld::tokens::MemorySecrets;

fn config(data: std::path::PathBuf) -> DaemonConfig {
    let uri = "http://127.0.0.1:9";
    DaemonConfig {
        data_dir: data,
        oauth: OAuthConfig {
            client_id: "test".into(),
            client_secret: "test".into(),
            auth_url: format!("{uri}/auth"),
            token_url: format!("{uri}/token"),
            userinfo_url: format!("{uri}/userinfo"),
            scopes: vec![],
        },
        secrets: Arc::new(MemorySecrets::default()),
        vault_keys: Arc::new(MemorySecrets::default()),
        drive_endpoints: Some(DriveEndpoints {
            base: format!("{uri}/drive/v3"),
            upload: format!("{uri}/upload/drive/v3"),
        }),
        open_browser: false,
        device_name: "Test".into(),
        sign_in_timeout: Duration::from_secs(1),
        devices: None,
        view_backend: None,
        view_refresh: Duration::from_secs(300),
        user_folders: Some(Vec::new()),
    }
}

/// The real `wasld` binary, started on a folder another engine has open, exits with the reason
/// and the first engine keeps working.
#[test]
fn a_second_wasld_on_the_same_home_exits_and_the_first_keeps_running() {
    let dir = tempfile::tempdir().unwrap();
    let first = Daemon::open(config(dir.path().to_path_buf())).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_wasld"))
        .arg("--home")
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another Wasl is already running"), "{err}");
    assert_eq!(22, first.store.lock().schema_version().unwrap());
}

/// A service that was asked to stop holds the folder a moment longer than its pipe: the next one
/// waits for that instead of ending (#225).
#[test]
fn a_start_right_after_a_stop_waits_for_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let going = Daemon::open(config(dir.path().to_path_buf())).unwrap();
    let goodbye = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(600));
        drop(going);
    });
    let next = Daemon::open(config(dir.path().to_path_buf()));
    goodbye.join().unwrap();
    assert!(next.is_ok(), "{:?}", next.err());
}

#[test]
fn two_daemons_in_one_process_on_one_folder_the_second_fails_and_on_two_folders_both_open() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let _one = Daemon::open(config(a.path().to_path_buf())).unwrap();
    let err = Daemon::open(config(a.path().to_path_buf()))
        .err()
        .expect("refused");
    assert!(err.contains("another Wasl is already running"), "{err}");
    let _two = Daemon::open(config(b.path().to_path_buf())).unwrap();
}

/// The access rule of the pipe `name`, as a client that opened it reads it back.
#[cfg(windows)]
fn pipe_rule(name: &str) -> String {
    let name = name.trim_start_matches(r"\\.\pipe\");
    let script = format!(
        "$p = New-Object IO.Pipes.NamedPipeClientStream('.', '{name}', [IO.Pipes.PipeDirection]::InOut); \
         $p.Connect(5000); $p.GetAccessControl().GetSecurityDescriptorSddlForm('Access')"
    );
    let out = std::process::Command::new("powershell")
        .env_remove("PSModulePath")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && err.is_empty(), "{err}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// The running daemon's pipe is open to this user and SYSTEM and nobody else, and this user's
/// client still gets an answer. Windows keeps one rule for all instances of a pipe, the first
/// one's, so this reads the rule in force and not how each instance was made.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn only_this_user_and_system_can_open_the_daemons_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let paths = wasl_ipc::Paths::at(dir.path());
    paths.ensure().unwrap();
    let (at, cfg) = (paths.clone(), config(paths.data.clone()));
    let daemon =
        tokio::spawn(async move { wasld::serve(&at, cfg, wasld::schedule::Timing::default()).await });
    let me = std::process::Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    let me = String::from_utf8_lossy(&me.stdout);
    let sid = me.trim().rsplit(',').next().unwrap().trim_matches('"');
    let mut client = None;
    for _ in 0..600 {
        match wasl_ipc::Client::connect(&paths).await {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let client = client.expect("this user's client connects");
    // The first instance is taken by the client above; these are later ones.
    for _ in 0..2 {
        let name = paths.pipe_name();
        let rule = tokio::task::spawn_blocking(move || pipe_rule(&name))
            .await
            .unwrap();
        // FA is what "everything" reads back as on a pipe, LA the built-in Administrator.
        let aces: Vec<&str> = rule
            .strip_prefix("D:P")
            .unwrap_or_else(|| panic!("nothing inherited: {rule}"))
            .split_inclusive(')')
            .collect();
        assert_eq!(2, aces.len(), "{rule}");
        let me = if sid.ends_with("-500") { "LA" } else { sid };
        for who in [me, "SY"] {
            assert!(
                aces.iter().any(|a| *a == format!("(A;;FA;;;{who})")),
                "{who} in {rule}"
            );
        }
    }
    drop(client);
    daemon.abort();
}

/// A name another user's process took first, whatever its rule: wasld says what is wrong and what to do, not that it already runs.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_pipe_name_another_user_took_first_is_refused_clearly() {
    use tokio::net::windows::named_pipe::ServerOptions;
    let dir = tempfile::tempdir().unwrap();
    let paths = wasl_ipc::Paths::at(dir.path());
    paths.ensure().unwrap();
    // One that keeps this user out, and one anybody may open but with a single instance.
    for (rule, instances) in [("D:P(A;;GA;;;SY)", 254), ("D:P(A;;GA;;;WD)", 1)] {
        let theirs = wasl_vfs_windows::pipe::create_as(
            ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(instances),
            &paths.pipe_name(),
            rule,
        )
        .unwrap();
        let err = wasld::serve(
            &paths,
            config(paths.data.clone()),
            wasld::schedule::Timing::default(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("another user of this computer"), "{rule}: {err}");
        assert!(err.contains(&paths.pipe_name()), "{rule}: {err}");
        assert!(!err.contains("already running"), "{rule}: {err}");
        drop(theirs);
    }
}

#[test]
fn the_version_says_it_is_the_engines() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_wasld"))
        .arg("--version")
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    let start = format!("wasld {} (", env!("CARGO_PKG_VERSION"));
    assert!(said.starts_with(&start), "{said}");
    assert!(
        said.contains("sync engine") || said.contains("test build"),
        "{said}"
    );
}
