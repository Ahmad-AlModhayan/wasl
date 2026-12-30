//! The daemon through its own protocol (SRS FR-E4's second binding): a real socket of this OS, a
//! real engine and database, Drive and Google sign-in mocked.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use wasl_core::RunStatus;
use wasl_core::conditions::Conditions;
use wasl_drive::DriveEndpoints;
use wasl_engine::Trigger;
use wasl_ipc::{Client, ClientError, ErrorKind, Event, Overall, Paths};
use wasl_proto::{FolderState, FolderStatus, Lang, OverallState, Phase, WaitReason};
use wasl_store::{ChangesetExt, Pair, StorageMode};
use wasld::daemon::DaemonConfig;
use wasld::oauth::OAuthConfig;
use wasld::schedule::Timing;
use wasld::tokens::{MemorySecrets, Secrets};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const ME: &str = "me@example.com";

fn json(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "application/json; charset=utf-8")
}

fn md5(s: &str) -> String {
    wasl_fs::hash_reader(s.as_bytes()).unwrap().md5
}

/// How long Drive takes to answer an upload whose name starts with `slow`, to hold a run.
const SLOW_UPLOAD: Duration = Duration::from_secs(3);

/// Google: OAuth endpoints, and a Drive with folder `A` holding `remote.txt` that accepts
/// uploads. Records the bearer tokens and upload names it saw.
struct Google {
    server: MockServer,
    uploads: Arc<Mutex<Vec<String>>>,
    bearers: Arc<Mutex<Vec<String>>>,
}

async fn google() -> Google {
    let server = MockServer::builder().start().await;
    let uploads = Arc::new(Mutex::new(Vec::new()));
    let bearers = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(|req: &Request| {
            let body = String::from_utf8_lossy(&req.body);
            if body.contains("grant_type=authorization_code") && body.contains("code=good-code") {
                json(r#"{"access_token":"fresh","refresh_token":"refresh-new","expires_in":3600}"#.into())
            } else if body.contains("grant_type=refresh_token") {
                json(r#"{"access_token":"refreshed","expires_in":3600}"#.into())
            } else {
                ResponseTemplate::new(400).set_body_string(r#"{"error":"invalid_grant"}"#)
            }
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/userinfo"))
        .respond_with(json(format!(r#"{{"email":"{ME}"}}"#)))
        .mount(&server)
        .await;
    let b = bearers.clone();
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/root"))
        .respond_with(move |req: &Request| {
            if let Some(v) = req.headers.get("authorization") {
                b.lock().unwrap().push(v.to_str().unwrap_or("").to_owned());
            }
            json(r#"{"id":"ROOT","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#.into())
        })
        .mount(&server)
        .await;
    // The pair's folder, which a first (live) listing checks is still there.
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/A"))
        .respond_with(json(
            r#"{"id":"A","name":"Sync","mimeType":"application/vnd.google-apps.folder","parents":["ROOT"]}"#
                .into(),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/changes/startPageToken"))
        .respond_with(json(r#"{"startPageToken":"7"}"#.into()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/changes"))
        .respond_with(json(r#"{"newStartPageToken":"7","changes":[]}"#.into()))
        .mount(&server)
        .await;
    let remote = "from drive";
    Mock::given(method("GET"))
        .and(path("/drive/v3/files"))
        .respond_with(json(format!(
            r#"{{"files":[
                {{"id":"A","name":"Sync","mimeType":"application/vnd.google-apps.folder","parents":["ROOT"]}},
                {{"id":"B","name":"remote.txt","mimeType":"text/plain","parents":["A"],"size":"{}","md5Checksum":"{}","modifiedTime":"2026-01-02T03:04:05.000Z","version":"2"}}
            ]}}"#,
            remote.len(),
            md5(remote)
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/B"))
        .and(query_param("alt", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(remote.as_bytes().to_vec()))
        .mount(&server)
        .await;
    // A view's range read checks the file is still the listed version.
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/B"))
        .and(query_param("fields", "id,version,md5Checksum"))
        .respond_with(json(format!(
            r#"{{"id":"B","version":"2","md5Checksum":"{}"}}"#,
            md5(remote)
        )))
        .mount(&server)
        .await;
    let up = uploads.clone();
    Mock::given(method("POST"))
        .and(path("/upload/drive/v3/files"))
        .respond_with(move |req: &Request| {
            let body = String::from_utf8_lossy(&req.body).into_owned();
            let content = body
                .split("\r\n\r\n")
                .nth(2)
                .and_then(|s| s.split("\r\n--").next())
                .unwrap_or("")
                .to_owned();
            let name = body
                .split("\"name\":\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap_or("file")
                .to_owned();
            let mut u = up.lock().unwrap();
            u.push(name.clone());
            let answer = json(format!(
                r#"{{"id":"U{}","name":"{name}","mimeType":"text/plain","parents":["A"],"size":"{}","md5Checksum":"{}","version":"1"}}"#,
                u.len(),
                content.len(),
                md5(&content)
            ));
            if name.starts_with("slow") {
                answer.set_delay(SLOW_UPLOAD)
            } else {
                answer
            }
        })
        .mount(&server)
        .await;
    Google {
        server,
        uploads,
        bearers,
    }
}

struct Running {
    paths: Paths,
    secrets: Arc<MemorySecrets>,
    vault_keys: Arc<MemorySecrets>,
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

async fn start(g: &Google, signed_in: bool) -> Running {
    start_with(g, signed_in, None).await
}

async fn start_with(
    g: &Google,
    signed_in: bool,
    view_backend: Option<Arc<dyn wasld::views::Backend>>,
) -> Running {
    start_full(g, signed_in, view_backend, None).await
}

/// With `devices`, the daemon has a device id, so agent changes go to the op-log (ADR-0002).
async fn start_full(
    g: &Google,
    signed_in: bool,
    view_backend: Option<Arc<dyn wasld::views::Backend>>,
    devices: Option<wasl_devices::DeviceConfig>,
) -> Running {
    start_seeded(g, signed_in, view_backend, devices, None).await
}

/// `seed` writes to the database before the daemon opens it (a second store can't be opened
/// beside a running daemon: one engine per data folder).
async fn start_seeded(
    g: &Google,
    signed_in: bool,
    view_backend: Option<Arc<dyn wasld::views::Backend>>,
    devices: Option<wasl_devices::DeviceConfig>,
    seed: Option<&dyn Fn(&wasl_store::Store)>,
) -> Running {
    let seed = seed.map(|f| move |s: &wasl_store::Store, _: &std::path::Path| f(s));
    start_timed(
        g,
        signed_in,
        view_backend,
        devices,
        seed.as_ref().map(|f| f as &Seed<'_>),
        test_timing(),
    )
    .await
}

fn test_timing() -> Timing {
    Timing {
        tick: Duration::from_millis(100),
        settle: Duration::from_millis(400),
        skip_wait: Duration::from_secs(1),
        bin_purge_every: Duration::from_secs(3600),
        check: Duration::from_secs(30),
        retry: wasl_proto::RetryPolicy::DEFAULT,
    }
}

/// Fills the database before the daemon starts: the store and the sync root.
type Seed<'a> = dyn Fn(&wasl_store::Store, &std::path::Path) + 'a;

async fn start_timed(
    g: &Google,
    signed_in: bool,
    view_backend: Option<Arc<dyn wasld::views::Backend>>,
    devices: Option<wasl_devices::DeviceConfig>,
    seed: Option<&Seed<'_>>,
    timing: Timing,
) -> Running {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Sync");
    std::fs::create_dir_all(&root).unwrap();
    // Stand-ins for the person's own folders; `Music` isn't there.
    let user_folders = {
        use wasl_ipc::SuggestedKind::{Desktop, Documents, Music, Pictures};
        for name in ["Documents", "Pictures"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        vec![
            (Documents, dir.path().join("Documents")),
            (Pictures, dir.path().join("Pictures")),
            (Music, dir.path().join("Music")),
            (Desktop, root.clone()),
        ]
    };
    let paths = Paths::at(dir.path().join("data"));
    if let Some(seed) = seed {
        std::fs::create_dir_all(&paths.data).unwrap();
        seed(
            &wasl_store::Store::open(paths.data.join("wasl.db")).unwrap(),
            &root,
        );
    }
    let secrets = Arc::new(MemorySecrets::default());
    let vault_keys = Arc::new(MemorySecrets::default());
    if signed_in {
        secrets.set(ME, "refresh-old").unwrap();
    }
    let uri = g.server.uri();
    let cfg = DaemonConfig {
        data_dir: paths.data.clone(),
        oauth: OAuthConfig {
            client_id: "test-client".into(),
            client_secret: "test-secret".into(),
            auth_url: format!("{uri}/auth"),
            token_url: format!("{uri}/token"),
            userinfo_url: format!("{uri}/userinfo"),
            scopes: vec!["openid".into(), "email".into()],
        },
        secrets: secrets.clone(),
        vault_keys: vault_keys.clone(),
        drive_endpoints: Some(DriveEndpoints {
            base: format!("{uri}/drive/v3"),
            upload: format!("{uri}/upload/drive/v3"),
        }),
        open_browser: false,
        device_name: "Test PC".into(),
        sign_in_timeout: Duration::from_secs(10),
        devices,
        view_backend,
        view_refresh: Duration::from_secs(300),
        user_folders: Some(user_folders),
    };
    let p = paths.clone();
    let handle = tokio::spawn(async move { wasld::serve(&p, cfg, timing).await });
    // Wait for the socket. A loaded machine can take longer than the five seconds this once waited
    // to bring the daemon up (#48), so wait until it answers or ends, not for a fixed time.
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    while Client::connect(&paths).await.is_err() {
        assert!(!handle.is_finished(), "the daemon ended before it answered");
        assert!(
            std::time::Instant::now() < deadline,
            "the daemon didn't answer within two minutes"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Running {
        paths,
        secrets,
        vault_keys,
        _dir: dir,
        root,
        handle,
    }
}

fn pair(root: &std::path::Path) -> Pair {
    let mut p = Pair::new("p1", "Sync", root.to_str().unwrap());
    p.account_id = Some(ME.into());
    p.drive_folder_id = Some("A".into());
    p.remote_path = "My Drive/Sync".into();
    p.conditions = Conditions::none();
    p.storage_mode = StorageMode::Files;
    p.instant_sync = false;
    p.interval_minutes = 600;
    p
}

/// Why an item is left out, over the pipe: typed, and worded in the language the request asked for,
/// in the preview and in the run's log. The English an older client reads stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_skip_says_why_in_the_callers_language() {
    use wasl_proto::PlanReason;
    let g = google().await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("big.bin"), [0u8; 64]).unwrap();
    let c = Client::connect(&d.paths).await.unwrap().with_lang(Lang::Ar);
    let mut p = pair(&d.root);
    p.size_limit = 16;
    c.create_pair(p).await.unwrap();
    let preview = c.preview("p1").await.unwrap();
    assert!(preview.plan.actions.iter().any(|a| matches!(
        a,
        wasl_proto::Action::Skip { key, reason, why: Some(PlanReason::SizeLimit), .. }
            if key == "big.bin" && reason == "larger than the pair's size limit"
    )));
    let ar = PlanReason::SizeLimit.words(Lang::Ar);
    let said = preview
        .reason_words
        .iter()
        .find(|r| r.reason == PlanReason::SizeLimit);
    assert_eq!(Some(&ar), said.map(|r| &r.words));

    // The run says how each part ended: this folder syncs only with Drive.
    let parts = c.sync_parts("p1", Trigger::Preview).await.unwrap();
    assert_eq!(Some(&parts.outcome), parts.drive.as_ref());
    assert_eq!(None, parts.devices);
    let run = parts.outcome;
    let events = c.run_events(&run.run_id).await.unwrap();
    let skip = events.iter().find(|e| e.action == "SKIP").expect("the skip");
    assert_eq!("larger than the pair's size limit", skip.message);
    assert_eq!(Some(&ar), skip.words.as_ref());
    // Only a skip has a reason to word.
    assert!(events.iter().all(|e| e.action == "SKIP" || e.words.is_none()));

    // The folder's short word comes with its status.
    let status = c.status_in(Lang::Ar).await.unwrap();
    let folder = status.pairs[0].status.as_ref().expect("a folder status");
    assert_eq!("تمت المزامنة", folder.short.as_ref().unwrap().text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_runs_end_to_end_through_the_daemon() {
    let g = google().await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("local.txt"), "from this computer").unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    assert_eq!(Overall::Idle, c.status().await.unwrap().overall);

    let mut p = pair(&d.root);
    p.status.hold_for_preview = true;
    c.create_pair(p).await.unwrap();
    let preview = c.preview("p1").await.unwrap();
    assert_eq!(
        (1, 1),
        (preview.plan.summary.uploads, preview.plan.summary.downloads)
    );
    let run = c.sync("p1", Trigger::Preview).await.unwrap();
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert_eq!(
        "from drive",
        std::fs::read_to_string(d.root.join("remote.txt")).unwrap()
    );
    assert_eq!(vec!["local.txt".to_string()], *g.uploads.lock().unwrap());
    assert!(
        g.bearers.lock().unwrap().iter().all(|b| b == "Bearer refreshed"),
        "the keychain's refresh token gave the access token"
    );

    let status = c.status().await.unwrap();
    assert_eq!(Overall::UpToDate, status.overall);
    assert_eq!(1, status.pairs.len());
    assert_eq!(Some(RunStatus::Success), status.pairs[0].pair.status.last_status);
    let runs = c.runs(Some("p1"), 10).await.unwrap();
    assert!(
        c.run_events(&runs[0].id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.action == "UPLOAD")
    );
    // The run's files left out are asked for in the caller's language (issue #56): this run left
    // none, and a run that isn't there is a typed not-found, not a failure of the daemon.
    for lang in [Lang::En, Lang::Ar] {
        assert!(c.run_items(&runs[0].id, lang).await.unwrap().is_empty());
    }
    assert_eq!(
        Some(ErrorKind::NotFound),
        c.run_items("no-such-run", Lang::En).await.unwrap_err().kind()
    );

    c.set_paused("p1", true, Some("by test".into())).await.unwrap();
    assert_eq!(Overall::Paused, c.status().await.unwrap().overall);
    c.shutdown().await.unwrap();
    assert!(d.handle.await.unwrap().is_ok(), "shutdown ends serve");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_sign_in_while_one_waits_joins_it() {
    // #147 M4: Settings, Problems, the New pair sheet and first run each start a sign-in, from more than one
    // window. Only one may wait at a time; another call gets the same address, and no second browser opens.
    let g = google().await;
    let d = start(&g, false).await;
    let a = Client::connect(&d.paths).await.unwrap();
    let b = Client::connect(&d.paths).await.unwrap();
    let first = a.add_account().await.unwrap();
    let second = b.add_account().await.unwrap();
    assert_eq!(first, second);
    a.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn google_sign_in_completes_through_the_loopback_redirect() {
    let g = google().await;
    let d = start(&g, false).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut events = c.subscribe().await.unwrap();
    let url = c.add_account().await.unwrap();
    assert!(url.starts_with(&format!("{}/auth?", g.server.uri())));
    assert!(url.contains("code_challenge_method=S256"));
    let q: std::collections::HashMap<String, String> = url
        .split_once('?')
        .unwrap()
        .1
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.replace("%3A", ":").replace("%2F", "/")))
        .collect();
    let redirect = q["redirect_uri"].clone();
    let state = q["state"].clone();

    // A stray request without our state is ignored; the browser's redirect completes it.
    let http = reqwest::Client::new();
    let stray = http
        .get(format!("{redirect}?code=evil&state=wrong"))
        .send()
        .await
        .unwrap();
    assert_eq!(404, stray.status().as_u16());
    let page = http
        .get(format!("{redirect}?code=good-code&state={state}"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("Signed in"));

    let added = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Some(Event::AccountAdded { account }) => return account,
                Some(Event::AccountFailed { message }) => panic!("{message}"),
                Some(_) => continue,
                None => panic!("events ended"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ME, added.email);
    assert_eq!(Some("refresh-new".into()), d.secrets.get(ME));
    assert_eq!(
        vec![ME.to_string()],
        c.accounts()
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.id)
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_in_the_folder_syncs_without_asking() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    p.instant_sync = true;
    c.create_pair(p).await.unwrap();
    // The first merge needs the preview; after it the pair runs on its own.
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    tokio::time::sleep(Duration::from_millis(3500)).await; // the watcher is up

    std::fs::write(d.root.join("new.txt"), "written later").unwrap();
    let uploaded = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if g.uploads.lock().unwrap().iter().any(|n| n == "new.txt") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(uploaded.is_ok(), "the watcher's hint started a run");
    let runs = c.runs(Some("p1"), 10).await.unwrap();
    assert_eq!("instant", runs[0].trigger);
}

/// A pair that syncs on change, past its preview, with its watcher up.
/// Returns the instant runs so far: when the first sync ends before the watcher starts, the pair
/// has one catch-up run (wasl#38) that the tests below do not count.
async fn syncing_on_change(c: &Client, d: &Running) -> usize {
    let mut p = pair(&d.root);
    p.instant_sync = true;
    c.create_pair(p).await.unwrap();
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    tokio::time::sleep(Duration::from_millis(3500)).await;
    instant_runs(c).await
}

/// Whether Drive saw an upload of `name` within `wait`.
async fn uploaded(g: &Google, name: &str, wait: Duration) -> bool {
    tokio::time::timeout(wait, async {
        while !g.uploads.lock().unwrap().iter().any(|n| n == name) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .is_ok()
}

async fn instant_runs(c: &Client) -> usize {
    let runs = c.runs(Some("p1"), 20).await.unwrap();
    runs.iter().filter(|r| r.trigger == "instant").count()
}

/// Seen on the Mac (issue #50): a file written while the watcher's run was in flight waited
/// for the next trigger.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_during_a_run_gets_a_follow_up_run() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let before = syncing_on_change(&c, &d).await;

    std::fs::write(d.root.join("slow.txt"), "held").unwrap();
    assert!(
        uploaded(&g, "slow.txt", Duration::from_secs(15)).await,
        "the watcher started a run"
    );
    // That run is now held on the slow upload, past its scan.
    std::fs::write(d.root.join("during.txt"), "written mid-run").unwrap();

    assert!(
        uploaded(&g, "during.txt", Duration::from_secs(15)).await,
        "the change during the run got a run of its own"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        before + 2,
        instant_runs(&c).await,
        "the watcher's run and its follow-up"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn several_changes_during_a_run_give_one_follow_up_run() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let before = syncing_on_change(&c, &d).await;

    std::fs::write(d.root.join("slow.txt"), "held").unwrap();
    assert!(
        uploaded(&g, "slow.txt", Duration::from_secs(15)).await,
        "the watcher started a run"
    );
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(d.root.join(name), name).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    for name in ["a.txt", "b.txt", "c.txt"] {
        assert!(
            uploaded(&g, name, Duration::from_secs(15)).await,
            "{name} went in the follow-up"
        );
    }
    // Past the settle time, so a second follow-up would have started.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert_eq!(
        before + 2,
        instant_runs(&c).await,
        "the watcher's run and one follow-up"
    );
    let mut uploads = g.uploads.lock().unwrap().clone();
    uploads.sort();
    assert_eq!(
        vec!["a.txt", "b.txt", "c.txt", "slow.txt"],
        uploads,
        "each file went up once"
    );
}

/// Issue #88: a sync the person started is followed like the watcher's runs, and its own file
/// doesn't run the pair again. The pair is set to sync on change only once that sync is on its way, so
/// no run of the watcher's own starts ahead of it and leaves it skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_during_a_manual_sync_gets_one_follow_up_run() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    std::fs::write(d.root.join("slow.txt"), "held").unwrap();

    let manual = {
        let c = Client::connect(&d.paths).await.unwrap();
        tokio::spawn(async move { c.sync("p1", Trigger::Manual).await.unwrap().status })
    };
    let running = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let runs = c.runs(Some("p1"), 10).await.unwrap();
            if runs[0].trigger == "manual" && runs[0].status == RunStatus::Running {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(running.is_ok(), "the manual sync started");
    assert!(
        uploaded(&g, "slow.txt", Duration::from_secs(15)).await,
        "the manual sync reached the slow upload"
    );
    // That sync is now held on the slow upload, past its scan. Instant sync is turned on only
    // now, so no event left over from writing slow.txt can start a watcher run first.
    let mut p = c.pair("p1").await.unwrap().unwrap();
    p.instant_sync = true;
    c.update_pair(p).await.unwrap();
    // A few ticks, for the watcher to be up.
    tokio::time::sleep(Duration::from_millis(500)).await;
    std::fs::write(d.root.join("during.txt"), "written mid-sync").unwrap();

    assert_eq!(RunStatus::Success, manual.await.unwrap());
    assert!(
        uploaded(&g, "during.txt", Duration::from_secs(15)).await,
        "the change during the sync got a run of its own"
    );
    // Past the settle time, so a second follow-up would have started.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let runs = c.runs(Some("p1"), 20).await.unwrap();
    let triggers: Vec<&str> = runs.iter().map(|r| r.trigger.as_str()).collect();
    assert_eq!(vec!["instant", "manual", "preview"], triggers, "one follow-up");
    let mut uploads = g.uploads.lock().unwrap().clone();
    uploads.sort();
    assert_eq!(vec!["during.txt", "slow.txt"], uploads, "each file went up once");
}

/// Issue #88: the scheduler took every change in the 3 s after its run for the run's own writes.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_right_after_a_run_ends_still_runs_the_pair() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let before = syncing_on_change(&c, &d).await;

    std::fs::write(d.root.join("slow.txt"), "held").unwrap();
    assert!(
        uploaded(&g, "slow.txt", Duration::from_secs(15)).await,
        "the watcher started a run"
    );
    let ended = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let runs = c.runs(Some("p1"), 10).await.unwrap();
            if runs[0].trigger == "instant" && runs[0].ended_at.is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(ended.is_ok(), "the watcher's run ended");
    std::fs::write(d.root.join("after.txt"), "written as the run ended").unwrap();

    assert!(
        uploaded(&g, "after.txt", Duration::from_secs(15)).await,
        "the change got a run of its own"
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        before + 2,
        instant_runs(&c).await,
        "the watcher's run and one for the change"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ignore_explain_names_the_pair_setting_the_planner_skips_by() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    std::fs::create_dir_all(d.root.join(".claude/skills/handoff")).unwrap();
    std::fs::write(d.root.join(".claude/skills/handoff/SKILL.md"), "skill").unwrap();
    std::fs::write(d.root.join("big.bin"), [0u8; 64]).unwrap();
    std::fs::write(d.root.join("small.txt"), "ok").unwrap();
    let mut p = pair(&d.root);
    assert!(!p.sync_hidden, "hidden files are skipped by default");
    p.excluded_subfolders = vec!["Private".into()];
    p.size_limit = 16;
    c.create_pair(p).await.unwrap();

    let hidden = c
        .ignore_explain("p1", ".claude/skills/handoff/SKILL.md")
        .await
        .unwrap();
    assert!(hidden.ignored);
    assert_eq!(Some("hidden files and folders are skipped".into()), hidden.rule);
    assert_eq!(Some("pair settings".into()), hidden.source);
    let private = c.ignore_explain("p1", "Private/notes.txt").await.unwrap();
    assert_eq!(
        (true, Some("the subfolder Private is left out".into())),
        (private.ignored, private.rule)
    );
    let big = c.ignore_explain("p1", "big.bin").await.unwrap();
    assert_eq!(
        (true, Some("larger than the pair's size limit".into())),
        (big.ignored, big.rule)
    );
    let small = c.ignore_explain("p1", "small.txt").await.unwrap();
    assert!(!small.ignored && small.rule.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn ignore_explain_names_the_rule_and_bad_pairs_are_refused() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    std::fs::write(
        d.root.join(".waslignore"),
        "# build output\nbuild/\n*.log\n!keep.log\n",
    )
    .unwrap();
    std::fs::create_dir_all(d.root.join("build")).unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();

    let e = c.ignore_explain("p1", "build/out.o").await.unwrap();
    assert!(e.ignored);
    assert_eq!(Some("build/".into()), e.rule);
    assert_eq!(Some(".waslignore:2".into()), e.source);
    // As in git, a file inside an ignored folder cannot be re-included; one outside can.
    let log = c.ignore_explain("p1", "debug.log").await.unwrap();
    assert_eq!((true, Some(".waslignore:3".into())), (log.ignored, log.source));
    let keep = c.ignore_explain("p1", "keep.log").await.unwrap();
    assert_eq!((false, Some("!keep.log".into())), (keep.ignored, keep.rule));
    let plain = c.ignore_explain("p1", "notes.txt").await.unwrap();
    assert!(!plain.ignored && plain.rule.is_none());

    let mut relative = pair(&d.root);
    relative.id = "p2".into();
    relative.local_root = "Sync".into();
    let err = c.create_pair(relative).await.unwrap_err();
    assert_eq!(Some(ErrorKind::Invalid), err.kind());
    let mut escape = pair(&d.root);
    escape.id = "../x".into();
    assert_eq!(
        Some(ErrorKind::Invalid),
        c.create_pair(escape).await.unwrap_err().kind()
    );
    assert_eq!(
        Some(ErrorKind::NotFound),
        c.preview("missing").await.unwrap_err().kind()
    );
}

/// E2E 2026-10: `wasl pair add` twice on one folder, or on a folder inside a pair, made two pairs
/// on the same files (the phone refuses that). Both clients now get the same answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_on_another_pairs_files_is_refused() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();

    for (id, root) in [
        ("same", d.root.clone()),
        ("inside", d.root.join("sub")),
        ("around", d.root.parent().unwrap().to_path_buf()),
    ] {
        let mut p = pair(&root);
        p.id = id.into();
        let e = c.create_pair(p).await.unwrap_err();
        assert_eq!(Some(ErrorKind::Invalid), e.kind(), "{id}");
    }
    let mut beside = pair(&d.root.with_file_name("beside"));
    beside.id = "beside".into();
    c.create_pair(beside.clone()).await.unwrap();
    beside.local_root = d.root.join("deeper").to_str().unwrap().into();
    assert_eq!(
        Some(ErrorKind::Invalid),
        c.update_pair(beside).await.unwrap_err().kind(),
        "moving a pair onto another's files is refused too"
    );
    let mut same = pair(&d.root);
    same.name = "Renamed".into();
    c.update_pair(same).await.unwrap();
}

/// Security review 2026-10: a pair on the daemon's own folder would upload its database, the IPC
/// token and staged files to Drive, and a download could overwrite them.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_on_the_daemons_own_folder_is_refused() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    for (id, root) in [
        ("data", d.paths.data.clone()),
        ("inside", d.paths.data.join("bin")),
        ("around", d.paths.data.parent().unwrap().to_path_buf()),
    ] {
        let mut p = pair(&root);
        p.id = id.into();
        let e = c.create_pair(p).await.unwrap_err();
        assert_eq!(Some(ErrorKind::Invalid), e.kind(), "{id}");
        assert!(e.to_string().contains("Wasl keeps its own data"), "{id}: {e}");
    }
    let mut p = pair(&d.root);
    c.create_pair(p.clone()).await.unwrap();
    p.local_root = d.paths.data.join("x").to_str().unwrap().into();
    assert_eq!(
        Some(ErrorKind::Invalid),
        c.update_pair(p).await.unwrap_err().kind(),
        "moving a pair onto the data folder is refused too"
    );
}

/// wasl#61: a pair-rule refusal is worded by the engine's catalogue in the caller's language,
/// with the key and the folders as values for a script or an agent, the same as on the phone.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_rule_refusal_is_worded_in_the_callers_language_with_its_key_and_values() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    let mut rival = pair(&d.root.join("sub"));
    rival.id = "rival".into();

    let rule = |e: wasl_ipc::ClientError| match e {
        wasl_ipc::ClientError::Remote(r) => *r.pair_rule.expect("typed"),
        other => panic!("not a refusal: {other}"),
    };
    let en = rule(c.create_pair_in(rival.clone(), Lang::En).await.unwrap_err());
    assert_eq!("pair.overlaps", en.key);
    assert_eq!(Some(rival.local_root.clone()), en.values.folder);
    assert_eq!(Some("Sync".to_string()), en.values.other);
    assert!(
        en.text.starts_with(&rival.local_root) && en.text.contains("Choose another folder"),
        "{}",
        en.text
    );

    let ar = rule(c.create_pair_in(rival.clone(), Lang::Ar).await.unwrap_err());
    assert_eq!(en.key, ar.key);
    assert_eq!(en.values, ar.values);
    assert!(
        ar.text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)),
        "{}",
        ar.text
    );

    // Without a language (an older client) the answer stays English and its message still reads.
    let old = c.create_pair(rival.clone()).await.unwrap_err();
    assert_eq!(Some(ErrorKind::Invalid), old.kind());
    assert_eq!(en.text, old.to_string());

    // An edit is worded the same way.
    let mut other = pair(&d.root.with_file_name("elsewhere"));
    other.id = "other".into();
    other.name = "Elsewhere".into();
    c.create_pair(other.clone()).await.unwrap();
    other.local_root = d.root.join("deeper").to_str().unwrap().into();
    let edit = rule(c.update_pair_in(other, Lang::Ar).await.unwrap_err());
    assert_eq!("pair.overlaps", edit.key);
    assert_eq!(Some("Sync".to_string()), edit.values.other);
}

/// The person in the confirmation tests: answers each dialog by the changeset's label, and
/// records what each dialog was shown. One for the whole test binary (the confirmer is
/// process-wide); tests tell their changesets apart by label.
struct Person {
    seen: Mutex<Vec<wasld::daemon::ConfirmAsk>>,
}

#[async_trait::async_trait]
impl wasld::daemon::Confirmer for Person {
    async fn ask(
        &self,
        ask: wasld::daemon::ConfirmAsk,
    ) -> Result<Option<wasld::daemon::ConfirmAnswer>, String> {
        self.seen.lock().unwrap().push(ask.clone());
        let label = ask.label.clone().unwrap_or_default();
        if label.contains("slow") {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let mut answer = wasld::daemon::ConfirmAnswer {
            changeset_id: ask.changeset_id.clone(),
            token: ask.token.clone(),
            accept: true,
        };
        if label.contains("decline") {
            answer.accept = false;
        }
        if label.contains("forge") {
            answer.token = "guessed".into();
        }
        if label.contains("silent") {
            return Ok(None);
        }
        Ok(Some(answer))
    }
}

fn person() -> &'static Person {
    static P: std::sync::OnceLock<Arc<Person>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let p = Arc::new(Person {
            seen: Mutex::new(Vec::new()),
        });
        wasld::daemon::use_confirmer(p.clone());
        p
    })
}

/// A held changeset whose label tells [`Person`] how to answer.
async fn held(c: &Client, d: &Running, label: &str) -> wasl_store::Changeset {
    c.create_pair(pair(&d.root)).await.unwrap();
    let root = d.root.to_str().unwrap();
    let cs = c
        .agent_begin(root, "claude-code", Some(label), None)
        .await
        .unwrap();
    std::fs::write(d.root.join("new.txt"), "by the agent").unwrap();
    c.agent_end(Some(&cs.id), None, None)
        .await
        .unwrap()
        .expect("the agent changed something")
}

async fn status_after(c: &Client, id: &str, wait: Duration) -> wasl_store::ChangesetStatus {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let s = c.agent_changeset(id).await.unwrap().changeset.status;
        if s != wasl_store::ChangesetStatus::Held || std::time::Instant::now() >= deadline {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Security review 2026-10: the daemon itself refuses an accept from a client that found an agent
/// marker, and records which client accepted.
#[tokio::test(flavor = "multi_thread")]
async fn an_accept_from_inside_an_agent_is_refused_by_the_daemon() {
    person();
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let held = held(&c, &d, "marker").await;

    let e = c
        .agent_accept_as(&held.id, Some("cli"), Some("CLAUDECODE"))
        .await
        .unwrap_err();
    assert_eq!(Some(ErrorKind::Permission), e.kind(), "{e}");
    assert!(e.to_string().contains("CLAUDECODE"), "{e}");
    let still = c.agent_changeset(&held.id).await.unwrap();
    assert_eq!(wasl_store::ChangesetStatus::Held, still.changeset.status);
    assert_eq!(None, still.decided_by);
    assert!(
        !person()
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|a| a.changeset_id == held.id),
        "no dialog for a refused request"
    );

    let asked = c.agent_accept_as(&held.id, Some("cli"), None).await.unwrap();
    assert_eq!(
        wasl_store::ChangesetStatus::Accepted,
        status_after(&c, &held.id, Duration::from_secs(10)).await
    );
    let done = c.agent_changeset(&held.id).await.unwrap();
    assert_eq!(Some("cli".to_owned()), done.decided_by);
    let seen = person().seen.lock().unwrap().clone();
    let shown = seen.iter().find(|a| a.changeset_id == held.id).unwrap();
    assert_eq!(asked.code, shown.code, "the dialog shows the code the client got");
    assert_eq!("claude-code", shown.agent);
    assert_eq!(1, shown.items);
    assert_eq!("cli", shown.asked_by);
}

/// Security review S3-1: a request alone never accepts. The changeset waits until the dialog the
/// daemon started answers with the token it was given; a declined, forged or missing answer
/// leaves it held, and the token never travels over the IPC.
#[tokio::test(flavor = "multi_thread")]
async fn an_accept_needs_the_persons_confirmation_in_the_app() {
    person();
    let g = google().await;
    for label in ["decline", "forge", "silent"] {
        let d = start(&g, true).await;
        let c = Client::connect(&d.paths).await.unwrap();
        let held = held(&c, &d, label).await;
        let asked = c.agent_accept_as(&held.id, None, None).await.unwrap();
        assert_eq!(6, asked.code.len());
        assert!(asked.expires_in_secs > 0);
        // The client's answer carries the code, never the token.
        let token = person()
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|a| a.changeset_id == held.id)
            .map(|a| a.token.clone());
        if let Some(token) = token {
            assert!(!serde_json::to_string(&asked).unwrap().contains(&token));
        }
        assert_eq!(
            wasl_store::ChangesetStatus::Held,
            status_after(&c, &held.id, Duration::from_millis(800)).await,
            "{label}"
        );
        // Used up, and declined or unanswered: asking again at once opens no dialog and says how
        // long to wait, so an agent asking in a loop cannot keep a dialog on screen.
        let dialogs = || {
            person()
                .seen
                .lock()
                .unwrap()
                .iter()
                .filter(|a| a.changeset_id == held.id)
                .count()
        };
        let shown = dialogs();
        let again = c.agent_accept_as(&held.id, None, None).await.unwrap();
        assert!(
            again
                .retry_in_secs
                .is_some_and(|s| s > 50 && s <= wasld::daemon::COOLDOWN_FIRST.as_secs()),
            "{label}: {again:?}"
        );
        assert!(again.code.is_empty(), "{label}");
        assert_eq!(shown, dialogs(), "{label}: no new dialog");
        // Revert stays open to anyone: it only puts earlier versions back.
        tokio::time::sleep(Duration::from_millis(200)).await;
        c.agent_revert(&held.id).await.unwrap();
        assert!(!d.root.join("new.txt").exists(), "{label}");
    }
}

/// Security review S3-1: one dialog at a time. Asking again for the same changeset answers with
/// the code already shown; another changeset waits its turn.
#[tokio::test(flavor = "multi_thread")]
async fn one_confirmation_at_a_time() {
    person();
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let first = held(&c, &d, "slow first").await;
    let asked = c.agent_accept_as(&first.id, Some("desktop"), None).await.unwrap();
    let twice = c.agent_accept_as(&first.id, Some("desktop"), None).await.unwrap();
    assert_eq!(asked.code, twice.code);
    // A second changeset, in a subfolder of the same pair.
    let sub = d.root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let cs = c
        .agent_begin(sub.to_str().unwrap(), "gemini", Some("second"), None)
        .await
        .unwrap();
    std::fs::write(sub.join("b.txt"), "b").unwrap();
    let second = c.agent_end(Some(&cs.id), None, None).await.unwrap().unwrap();
    let e = c.agent_accept_as(&second.id, None, None).await.unwrap_err();
    assert_eq!(Some(ErrorKind::Busy), e.kind(), "{e}");
    assert_eq!(
        1,
        person()
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.changeset_id == first.id)
            .count(),
        "one dialog for the first"
    );
    assert_eq!(
        wasl_store::ChangesetStatus::Accepted,
        status_after(&c, &first.id, Duration::from_secs(10)).await
    );
    // Its turn now.
    c.agent_accept_as(&second.id, None, None).await.unwrap();
    assert_eq!(
        wasl_store::ChangesetStatus::Accepted,
        status_after(&c, &second.id, Duration::from_secs(10)).await
    );
}

/// Found on real Drive: a pair added from the CLI was synced by the schedule before anyone saw
/// its plan. Every new pair now waits for its preview, whichever client created it.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_pair_waits_for_its_preview_before_anything_moves() {
    let g = google().await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("local.txt"), "here").unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    p.instant_sync = true;
    p.interval_minutes = 1;
    p.status.hold_for_preview = false; // the client did not ask for the hold
    c.create_pair(p).await.unwrap();

    std::fs::write(d.root.join("later.txt"), "changed").unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await; // many ticks, past the settle time
    assert!(
        c.runs(Some("p1"), 10).await.unwrap().is_empty(),
        "nothing ran by itself"
    );
    assert!(g.uploads.lock().unwrap().is_empty());
    let st = c.status().await.unwrap();
    assert!(st.pairs[0].pair.status.hold_for_preview);
    // A folder waiting for its first preview is something only the person can move on: needs you.
    assert_eq!(Overall::NeedsYou, st.overall);

    // A manual sync is refused the same way; the preview's start runs it.
    let manual = c.sync("p1", Trigger::Manual).await.unwrap();
    assert_eq!(RunStatus::Skipped, manual.status);
    assert_eq!(Some(wasl_engine::HOLD_MESSAGE.to_string()), manual.message);
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    assert!(!c.pair("p1").await.unwrap().unwrap().status.hold_for_preview);
}

/// #94: a pair pointed at another folder started from the old folder's baseline, so its next run
/// read every old file as deleted.
#[tokio::test(flavor = "multi_thread")]
async fn changing_a_pairs_local_folder_holds_it_and_its_first_run_is_a_preview_not_deletions() {
    let g = google().await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("local.txt"), "from this computer").unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );

    // A rename keeps the state: no hold, the same baseline.
    let synced = c.status().await.unwrap().pairs[0].folder_bytes;
    assert!(synced.is_some());
    let mut renamed = c.pair("p1").await.unwrap().unwrap();
    renamed.name = "Renamed".into();
    c.update_pair(renamed).await.unwrap();
    let st = c.status().await.unwrap();
    assert!(
        !st.pairs[0].pair.status.hold_for_preview,
        "a rename keeps its state"
    );
    assert_eq!(synced, st.pairs[0].folder_bytes);

    // Another folder: held, and its preview deletes nothing.
    let other = d.root.parent().unwrap().join("Other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("other.txt"), "new folder").unwrap();
    let mut moved = c.pair("p1").await.unwrap().unwrap();
    moved.local_root = other.to_str().unwrap().into();
    c.update_pair(moved).await.unwrap();
    let st = c.status().await.unwrap();
    assert!(st.pairs[0].pair.status.hold_for_preview);
    assert_eq!(None, st.pairs[0].folder_bytes, "the old baseline is gone");
    let manual = c.sync("p1", Trigger::Manual).await.unwrap();
    assert_eq!(Some(wasl_engine::HOLD_MESSAGE.to_string()), manual.message);
    let preview = c.preview("p1").await.unwrap().plan.summary;
    assert_eq!(
        (0, 0),
        (preview.delete_local, preview.delete_remote),
        "{preview:?}"
    );
    assert_eq!(1, preview.uploads, "{preview:?}");
    assert!(d.root.join("local.txt").exists(), "the old folder is left alone");
}

/// #91: what the desktop's tables and sidebar show, from the last run and the system.
#[tokio::test(flavor = "multi_thread")]
async fn the_status_carries_folder_size_skipped_count_peers_and_free_space() {
    let g = google().await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("local.txt"), "from this computer").unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    let before = c.status().await.unwrap();
    assert_eq!(
        (None, None),
        (before.pairs[0].folder_bytes, before.pairs[0].skipped)
    );
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );

    let st = &c.status().await.unwrap().pairs[0];
    let both = ("from this computer".len() + "from drive".len()) as u64;
    assert_eq!(
        Some(both),
        st.folder_bytes,
        "both files, as the baseline has them"
    );
    assert_eq!(Some(0), st.skipped);
    assert!(st.peers.is_empty(), "a Drive pair syncs with no device");
    assert!(st.free_bytes.is_some_and(|b| b > 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn views_work_through_the_daemon() {
    let g = google().await;
    let backend = Arc::new(wasld::views::MemoryBackend::default());
    let d = start_with(&g, true, Some(backend.clone())).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let local = d.root.parent().unwrap().join("Drive view");
    let view = c
        .add_view(wasl_ipc::NewView {
            name: "Sync on demand".into(),
            account_id: ME.into(),
            drive_folder_id: "A".into(),
            drive_id: None,
            remote_path: "My Drive/Sync".into(),
            local_path: local.display().to_string(),
            cache_limit: None,
        })
        .await
        .unwrap();
    assert_eq!(None, view.last_error);
    assert_eq!(wasld::views::DEFAULT_CACHE_LIMIT, view.cache_limit);
    let info = c.views().await.unwrap();
    assert!(info.supported);
    let st = &info.views[0];
    assert!(st.mounted);
    assert_eq!((1, "from drive".len() as u64), (st.files, st.bytes));
    assert_eq!(
        Some(vec!["remote.txt".to_string()]),
        backend.shown.lock().unwrap().get(&view.id).cloned()
    );

    let file = local.join("remote.txt").display().to_string();
    c.pin_path(&file).await.unwrap();
    assert_eq!(10, c.views().await.unwrap().views[0].pinned_bytes);
    c.unpin_path(&file).await.unwrap();
    assert_eq!(0, c.views().await.unwrap().views[0].pinned_bytes);
    c.refresh_view(&view.id).await.unwrap();
    c.set_view_cache_limit(&view.id, 1 << 20).await.unwrap();
    c.set_view_enabled(&view.id, false).await.unwrap();
    assert!(!c.views().await.unwrap().views[0].mounted);
    c.set_view_enabled(&view.id, true).await.unwrap();
    assert!(c.views().await.unwrap().views[0].mounted);

    // A view is read-only: no pair may sync in or around it.
    let e = c.create_pair(pair(&local.join("inside"))).await.unwrap_err();
    assert_eq!(Some(ErrorKind::Invalid), e.kind());
    assert!(g.uploads.lock().unwrap().is_empty(), "a view never uploads");
    // Nor may an edit point a pair there: the desktop's edit skipped this rule (wasl#12).
    let mut mine = pair(&d.root);
    c.create_pair(mine.clone()).await.unwrap();
    mine.local_root = local.join("inside").display().to_string();
    let e = c.update_pair(mine).await.unwrap_err();
    assert_eq!(Some(ErrorKind::Invalid), e.kind());
    assert!(e.to_string().contains("read-only"), "{e}");

    c.remove_view(&view.id, false).await.unwrap();
    assert!(c.views().await.unwrap().views.is_empty());
    let e = c.pin_path(&file).await.unwrap_err();
    assert_eq!(Some(ErrorKind::NotFound), e.kind());
    c.shutdown().await.unwrap();
    assert!(d.handle.await.unwrap().is_ok());
}

/// A vault v2 at the cheapest cost readers accept, as a computer that saw it records it.
fn known_vault(passphrase: &str) -> wasl_store::VaultRecord {
    use wasl_crypto::v2::{KdfParams, VaultKeysV2, keys, vault_json::VaultManifestV2};
    let salt = [9u8; 16];
    let ikm = keys::argon2id(passphrase, &salt, KdfParams::MIN).unwrap();
    let manifest = VaultManifestV2::create(
        "Private",
        &salt,
        KdfParams::MIN,
        &VaultKeysV2::from_ikm(&ikm).key_check(),
        1_760_000_000_000,
    );
    wasl_store::VaultRecord {
        id: "vault-1".into(),
        name: "Private".into(),
        format_version: 2,
        kdf_params_json: "{}".into(),
        key_check: manifest.key_check_bytes().unwrap().to_vec(),
        manifest_json: manifest.to_json(),
        account_id: Some(ME.into()),
        drive_folder_id: Some("V".into()),
        drive_id: None,
        remote_path: "My Drive/Private".into(),
        created_at: 1_760_000_000_000,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn vaults_unlock_and_lock_through_the_daemon() {
    let g = google().await;
    let d = start_seeded(
        &g,
        true,
        None,
        None,
        Some(&|s| s.put_vault(&known_vault("correct horse battery")).unwrap()),
    )
    .await;
    let c = Client::connect(&d.paths).await.unwrap();
    let listed = c.vaults().await.unwrap();
    assert_eq!(1, listed.len());
    assert_eq!(
        ("Private", 2, false),
        (listed[0].name.as_str(), listed[0].version, listed[0].unlocked)
    );

    let wrong = c
        .unlock_vault("vault-1", wasl_ipc::Passphrase::new("not it"))
        .await
        .unwrap_err();
    assert_eq!(Some(ErrorKind::Invalid), wrong.kind());
    assert!(wrong.to_string().contains("Wrong passphrase"), "{wrong}");
    // The refusal arrives typed, and in the language the connection asks for.
    let arabic = Client::connect(&d.paths)
        .await
        .unwrap()
        .with_lang(wasl_proto::words::Lang::Ar);
    let wrong = arabic
        .unlock_vault("vault-1", wasl_ipc::Passphrase::new("not it"))
        .await
        .unwrap_err();
    let wasl_ipc::ClientError::Remote(wrong) = wrong else {
        panic!("{wrong}");
    };
    let entry = wrong.entry.expect("every refusal carries its entry");
    assert_eq!("vault.wrong_passphrase", entry.key);
    assert!(entry.text.starts_with("عبارة المرور"), "{}", entry.text);
    assert!(wrong.message.starts_with("Wrong passphrase"));
    assert_eq!(
        None,
        d.vault_keys.get("vault-1"),
        "nothing kept for a wrong passphrase"
    );

    let open = c
        .unlock_vault("vault-1", wasl_ipc::Passphrase::new("correct horse battery"))
        .await
        .unwrap();
    assert!(open.unlocked);
    let kept = d.vault_keys.get("vault-1").unwrap();
    assert!(
        kept.starts_with("2:") && kept.len() == 2 + 64,
        "the 32-byte Argon2id output, as hex"
    );
    assert!(!kept.contains("correct horse"), "never the passphrase");
    assert!(c.vaults().await.unwrap()[0].unlocked);

    c.lock_vault("vault-1").await.unwrap();
    assert_eq!(None, d.vault_keys.get("vault-1"));
    assert!(!c.vaults().await.unwrap()[0].unlocked);
    let e = c.lock_vault("nope").await.unwrap_err();
    assert_eq!(Some(ErrorKind::NotFound), e.kind());

    // A pair can't name a vault this computer doesn't know.
    let mut p = pair(&d.root);
    p.vault_id = Some("nope".into());
    assert_eq!(
        Some(ErrorKind::NotFound),
        c.create_pair(p).await.unwrap_err().kind()
    );
    // A Drive folder that can't be read (here: gone) can't be checked for a vault: refused, not
    // created as a plain pair. The same when an existing pair moves to it.
    let mut p = pair(&d.root);
    p.drive_folder_id = Some("Z".into());
    assert!(c.create_pair(p).await.is_err());
    assert!(c.pair("p1").await.unwrap().is_none());
    c.create_pair(pair(&d.root)).await.unwrap();
    let mut moved = c.pair("p1").await.unwrap().unwrap();
    moved.drive_folder_id = Some("Z".into());
    assert!(c.update_pair(moved).await.is_err());
    assert_eq!(
        Some("A"),
        c.pair("p1").await.unwrap().unwrap().drive_folder_id.as_deref()
    );
    c.shutdown().await.unwrap();
    assert!(d.handle.await.unwrap().is_ok());
}

/// ADR-0002 Read format through the daemon (#48): an agent's held work is in the op-log under
/// this device, listed with its op count and shown with its operations.
#[tokio::test(flavor = "multi_thread")]
async fn the_op_log_is_read_through_the_daemon() {
    let g = google().await;
    let devices = wasl_devices::DeviceConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        discover: false,
        ..Default::default()
    };
    let d = start_full(&g, true, None, Some(devices)).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let held = held(&c, &d, "op-log").await;

    let page = c.oplog_list(&wasl_store::OplogFilter::default()).await.unwrap();
    assert_eq!(wasl_engine::OPLOG_FORMAT_VERSION, page.version);
    let cs = page
        .changesets
        .iter()
        .find(|cs| cs.id == held.id)
        .expect("listed");
    assert_eq!("agent:claude-code", cs.actor);
    assert_eq!(wasl_store::OplogStatus::Staged, cs.status);
    assert_eq!(Some(1), cs.op_count);
    assert!(cs.origin_device.starts_with("WASL-"), "{}", cs.origin_device);
    let me = c.devices().await.unwrap().devices;
    let me = me.iter().find(|i| i.this_device).expect("this device is listed");
    assert_eq!(me.id, cs.origin_device);
    assert_eq!(
        Some(&me.name),
        cs.origin_device_name.as_ref(),
        "named from the device list"
    );
    assert_eq!(None, cs.operations);
    let other = wasl_store::OplogFilter {
        actor: Some("agent:gemini".into()),
        ..Default::default()
    };
    assert!(c.oplog_list(&other).await.unwrap().changesets.is_empty());
    // Each filter reaches the store through the IPC: a match keeps the changeset, a miss drops it.
    let listed = |f: wasl_store::OplogFilter| {
        let c = &c;
        let id = held.id.clone();
        async move {
            c.oplog_list(&f)
                .await
                .unwrap()
                .changesets
                .iter()
                .any(|cs| cs.id == id)
        }
    };
    let status = |s| wasl_store::OplogFilter {
        status: Some(s),
        ..Default::default()
    };
    assert!(listed(status(wasl_store::OplogStatus::Staged)).await);
    assert!(!listed(status(wasl_store::OplogStatus::Committed)).await);
    let since = |t| wasl_store::OplogFilter {
        since: Some(t),
        ..Default::default()
    };
    assert!(listed(since(held.started_at - 60_000)).await);
    assert!(!listed(since(held.started_at + 3_600_000)).await);
    let pair = |p: &str| wasl_store::OplogFilter {
        pair: Some(p.into()),
        ..Default::default()
    };
    assert!(listed(pair(held.pair().unwrap())).await);
    assert!(!listed(pair("ffff0000-0000-4000-8000-000000000000")).await);
    let limit = |n| wasl_store::OplogFilter {
        limit: Some(n),
        ..Default::default()
    };
    assert!(listed(limit(1)).await, "the newest");
    assert!(!listed(limit(0)).await);

    let shown = c.oplog_show(None, &held.id).await.unwrap();
    let ops = shown.changesets[0].operations.as_ref().unwrap();
    assert_eq!(1, ops.len());
    assert_eq!("create", ops[0].op);
    assert_eq!(
        (&cs.origin_device, &held.id),
        (&ops[0].origin_device, &ops[0].changeset_id)
    );
    assert_eq!(cs.origin_device_name, shown.changesets[0].origin_device_name);
    assert!(ops[0].entity.ends_with("/new.txt"), "{}", ops[0].entity);
    let same = c.oplog_show(Some(&cs.origin_device), &held.id).await.unwrap();
    assert_eq!(shown, same, "a bare id is this device");
    let e = c.oplog_show(Some("WASL-0000"), &held.id).await.unwrap_err();
    assert_eq!(Some(ErrorKind::NotFound), e.kind(), "{e}");
    assert_eq!(
        wasl_store::ChangesetStatus::Held,
        c.agent_changeset(&held.id).await.unwrap().changeset.status,
        "reading decides nothing"
    );
}

/// Security review M1 (#134): an agent holding the IPC token can't get its held changes out by
/// removing its pair and making it again on the same folders. Deleting the pair, or pointing it at
/// other folders, is refused while a changeset is open or held; once the person reverts (or
/// accepts) it, the pair can go.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_changeset_survives_deleting_and_recreating_its_pair() {
    person();
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let held = held(&c, &d, "bypass").await;

    // The agent's attempt: remove the pair, make it again, approve its preview, sync.
    let refused = c.delete_pair("p1").await;
    let _ = c.create_pair(pair(&d.root)).await;
    let _ = c.approve_once("p1").await;
    let _ = c.sync("p1", Trigger::Preview).await;
    assert!(
        !uploaded(&g, "new.txt", Duration::from_millis(500)).await,
        "the agent's held file reached Drive without the person's confirmation"
    );
    let e = refused.expect_err("deleting a pair with a held changeset is refused");
    assert_eq!(Some(ErrorKind::Invalid), e.kind(), "{e}");
    assert_eq!(
        wasl_store::ChangesetStatus::Held,
        c.agent_changeset(&held.id).await.unwrap().changeset.status
    );

    // Pointing the pair at another Drive folder is refused the same way.
    let mut moved = pair(&d.root);
    moved.drive_folder_id = Some("B".into());
    let e = c.update_pair(moved).await.expect_err("re-pointing is refused");
    assert_eq!(Some(ErrorKind::Invalid), e.kind(), "{e}");

    // Once the person settles the changeset, the pair can be removed.
    c.agent_revert(&held.id).await.unwrap();
    c.delete_pair("p1").await.unwrap();
}

// ---------------------------------------------------------------- one status per folder (#29)

async fn folder(c: &Client, id: &str) -> FolderStatus {
    let st = c.status().await.unwrap();
    st.pairs
        .into_iter()
        .find(|p| p.pair.id == id)
        .and_then(|p| p.status)
        .expect("the daemon sends each folder's status")
}

fn keys(s: &FolderStatus) -> Vec<&str> {
    s.needs_you.iter().map(|r| r.key.as_str()).collect()
}

/// A slow preview with Drive can be watched and stopped by the same client that asked for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_preview_can_be_watched_and_stopped() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Arc::new(Client::connect(&d.paths).await.unwrap());
    let mut p = pair(&d.root);
    p.status.hold_for_preview = true;
    c.create_pair(p).await.unwrap();
    // The account's first read is behind it; from here Drive takes long to answer what changed,
    // until this guard is dropped.
    c.preview("p1").await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let slow = Mock::given(method("GET"))
        .and(path("/drive/v3/changes"))
        .respond_with(
            json(r#"{"newStartPageToken":"7","changes":[]}"#.into()).set_delay(Duration::from_secs(20)),
        )
        .with_priority(1)
        .mount_as_scoped(&g.server)
        .await;
    assert_eq!(None, c.preview_progress("p1").await.unwrap());

    let preview = tokio::spawn({
        let c = c.clone();
        async move { c.preview("p1").await }
    });
    let seen = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match c.preview_progress("p1").await.unwrap() {
                Some(seen) if seen.phase == Phase::ListingRemote => break seen,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the preview is not reported");
    assert_eq!("p1", seen.pair_id);

    c.cancel_preview("p1").await.unwrap();
    let e = tokio::time::timeout(Duration::from_secs(10), preview)
        .await
        .expect("cancel did not end the preview")
        .unwrap()
        .unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert_eq!(None, c.preview_progress("p1").await.unwrap());
    // With no preview being made, there is nothing to stop.
    c.cancel_preview("p1").await.unwrap();
    drop(slow);
    c.preview("p1").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_waiting_for_its_first_preview_needs_you() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    p.status.hold_for_preview = true;
    c.create_pair(p).await.unwrap();

    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::NeedsYou, s.state, "{s:?}");
    assert_eq!(vec!["folder.first_preview"], keys(&s));
    assert_eq!(Some(wasl_proto::Fix::Review), s.needs_you[0].fix);
    let st = c.status().await.unwrap();
    let overall = st.overall_status.unwrap();
    assert_eq!(OverallState::NeedsYou, overall.state);
    assert_eq!(1, overall.needs_you);
    assert_eq!(Overall::NeedsYou, st.overall, "the older field says the same");

    // Starting from the preview moves it on: synced, nothing asked of the person.
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    let s = folder(&c, "p1").await;
    assert_eq!(
        (FolderState::Synced, "folder.synced"),
        (s.state, s.words.key.as_str())
    );
    assert!(s.needs_you.is_empty());
    assert_eq!(1, s.last_runs.len());
    assert_eq!(RunStatus::Success, s.last_runs[0].status);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_run_is_partly_synced_never_synced_or_failed() {
    let g = google().await;
    // Drive answers an upload of a file called bad-... with content that isn't the file's: that file
    // fails its check and the rest of the run goes on.
    Mock::given(method("POST"))
        .and(path("/upload/drive/v3/files"))
        .and(wiremock::matchers::body_string_contains("\"name\":\"bad"))
        .respond_with(json(
            r#"{"id":"X","name":"bad.txt","mimeType":"text/plain","parents":["A"],"size":"1","md5Checksum":"00000000000000000000000000000000","version":"1"}"#
                .into(),
        ))
        .with_priority(1)
        .mount(&g.server)
        .await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("bad.txt"), "refused").unwrap();
    std::fs::write(d.root.join("good.txt"), "fine").unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    let run = c.sync("p1", Trigger::Preview).await.unwrap();
    assert_eq!(RunStatus::Partial, run.status, "{:?}", run.message);

    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::PartlySynced, s.state, "{s:?}");
    assert_eq!(1, s.counts.not_moved);
    assert!(s.words.key.starts_with("run.partial"), "{}", s.words.key);
    assert!(s.needs_you.is_empty());
    let st = c.status().await.unwrap();
    let overall = st.overall_status.unwrap();
    assert_eq!(OverallState::PartlySynced, overall.state);
    assert_eq!("Partly synced", overall.words.text);
    assert_ne!(Overall::UpToDate, st.overall, "never 'synced'");
    assert_eq!(RunStatus::Partial, s.last_runs[0].status);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_local_disk_needs_you_with_the_storage_fix() {
    let g = google().await;
    // The full-disk error is what the system says; the platform's own number makes it "disk full".
    let os_error = if cfg!(windows) { 112 } else { 28 };
    let d = start_seeded(
        &g,
        true,
        None,
        None,
        Some(&|store| {
            let mut p = pair(std::path::Path::new("/seeded"));
            p.status.last_status = Some(RunStatus::Failed);
            p.status.last_error_kind = Some(wasl_proto::ErrorKind::Io);
            p.status.last_error = Some(format!("write failed (os error {os_error})"));
            // Just run, so the schedule (600 minutes) doesn't start a run of its own and the folder
            // reads as the failed run left it (#48). With a run long ago it is due at the first
            // tick, and a loaded machine reads the status in the middle of that run.
            p.status.last_run_at = Some({
                use wasl_engine::Clock as _;
                wasl_engine::SystemClock.now_ms()
            });
            p.status.consecutive_failures = 1;
            store.create_pair(&p).unwrap();
        }),
    )
    .await;
    let c = Client::connect(&d.paths).await.unwrap();
    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::NeedsYou, s.state, "{s:?}");
    assert_eq!(vec!["error.disk_full"], keys(&s));
    assert_eq!(Some(wasl_proto::Fix::OpenStorageSettings), s.needs_you[0].fix);
    assert_eq!(1, c.status().await.unwrap().overall_status.unwrap().needs_you);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signed_out_account_needs_you_to_sign_in_again() {
    let g = google().await;
    // The account's sign-in was refused earlier (its row says so), and the keychain has no token.
    let d = start_seeded(
        &g,
        false,
        None,
        None,
        Some(&|store| {
            store.set_account_email(ME, ME).unwrap();
            store
                .set_account_auth_error(ME, Some("Sign in to this Google account again."))
                .unwrap();
            let mut p = pair(std::path::Path::new("/seeded"));
            p.status.hold_for_preview = false;
            // Just run, so the folder isn't due at the first tick (#65). A run asks the token
            // source for the token, finds the keychain empty and files the cause as unreadable,
            // which is right for a real sync and not what this test seeds: a loaded machine read
            // the status after that run, not before it.
            p.status.last_run_at = Some({
                use wasl_engine::Clock as _;
                wasl_engine::SystemClock.now_ms()
            });
            store.create_pair(&p).unwrap();
        }),
    )
    .await;
    let c = Client::connect(&d.paths).await.unwrap();

    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::NeedsYou, s.state, "{s:?}");
    assert_eq!(vec!["error.auth"], keys(&s), "one item, not one per cause");
    assert_eq!(Some(wasl_proto::Fix::SignInAgain), s.needs_you[0].fix);
    let st = c.status().await.unwrap();
    assert_eq!(Overall::NeedsYou, st.overall);
    assert_eq!(
        1,
        st.overall_status.unwrap().needs_you,
        "the account's item is the folder's, counted once"
    );
}

/// Issue #33: a sign-in the keychain can't give up again says so, in the folder's words and in the
/// account list, from the typed cause; the other cause still reads as Google ending the sign-in.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_that_cannot_be_read_says_so_for_the_folder_and_the_account() {
    let g = google().await;
    let d = start_seeded(
        &g,
        false,
        None,
        None,
        Some(&|store| {
            store.set_account_email(ME, ME).unwrap();
            store
                .set_account_sign_in_problem(
                    ME,
                    wasl_proto::SignInCause::Unreadable,
                    "Sign in to this Google account again.",
                )
                .unwrap();
            let mut p = pair(std::path::Path::new("/seeded"));
            p.status.hold_for_preview = false;
            store.create_pair(&p).unwrap();
        }),
    )
    .await;
    let c = Client::connect(&d.paths).await.unwrap();
    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::NeedsYou, s.state, "{s:?}");
    assert_eq!(vec!["error.sign_in_unreadable"], keys(&s));
    assert_eq!(Some(wasl_proto::Fix::SignInAgain), s.needs_you[0].fix);
    let accounts = c.accounts().await.unwrap();
    assert_eq!(Some(wasl_proto::SignInCause::Unreadable), accounts[0].sign_in);
    assert!(accounts[0].auth_error.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_folder_is_waiting_because_paused() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    c.sync("p1", Trigger::Preview).await.unwrap();
    c.set_paused("p1", true, None).await.unwrap();
    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::Waiting, s.state, "{s:?}");
    assert_eq!(Some(WaitReason::Paused), s.wait);
    assert_eq!("folder.paused", s.words.key);
    assert_eq!(Overall::Paused, c.status().await.unwrap().overall);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_network_is_waiting_not_failed() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    drop(g); // Google can't be reached any more
    let run = c.sync("p1", Trigger::Manual).await.unwrap();
    assert_eq!(RunStatus::Failed, run.status, "{:?}", run.message);

    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::Waiting, s.state, "{s:?}");
    assert_eq!(Some(WaitReason::NoNetwork), s.wait);
    assert_eq!("folder.waiting_no_network", s.words.key);
    assert!(s.needs_you.is_empty());
    let retry = s.retry.expect("the engine says it will try again (#30)");
    assert_eq!(
        (1, wasl_proto::retry::MAX_TRIES),
        (retry.attempt, retry.max_tries)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn conditions_that_hold_the_next_run_are_waiting_for_the_schedule() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    p.conditions.require_vpn = true; // this computer has none up
    c.create_pair(p).await.unwrap();
    c.sync("p1", Trigger::Preview).await.unwrap();
    let s = folder(&c, "p1").await;
    assert_eq!(
        (FolderState::Waiting, Some(WaitReason::Schedule)),
        (s.state, s.wait),
        "{s:?}"
    );
    assert_eq!(Some(wasl_proto::Blocker::WaitingForVpn), s.blocker);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_needs_you_count_is_the_number_of_needs_you_items_across_folders() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let other = d.root.parent().unwrap().join("Other");
    std::fs::create_dir_all(&other).unwrap();
    for (id, root) in [("p1", d.root.clone()), ("p2", other)] {
        let mut p = pair(&root);
        p.id = id.into();
        p.name = id.into();
        p.status.hold_for_preview = true;
        c.create_pair(p).await.unwrap();
    }
    let st = c.status().await.unwrap();
    let items: usize = st
        .pairs
        .iter()
        .map(|p| p.status.as_ref().unwrap().needs_you.len())
        .sum();
    let overall = st.overall_status.unwrap();
    assert_eq!(2, items);
    assert_eq!(
        items as u32, overall.needs_you,
        "the count is the number of items"
    );
    assert_eq!(OverallState::NeedsYou, overall.state);
    assert_eq!("2 things need you", overall.needs_you_words.unwrap().text);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_status_request_takes_a_language() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    p.status.hold_for_preview = true;
    c.create_pair(p).await.unwrap();

    let en = c.status_in(Lang::En).await.unwrap();
    let ar = c.status_in(Lang::Ar).await.unwrap();
    let (en_f, ar_f) = (
        en.pairs[0].status.clone().unwrap(),
        ar.pairs[0].status.clone().unwrap(),
    );
    assert_eq!(keys(&en_f), keys(&ar_f), "the same keys");
    assert_eq!(
        en_f.needs_you[0].values, ar_f.needs_you[0].values,
        "the same values"
    );
    assert_eq!(en_f.needs_you[0].fix, ar_f.needs_you[0].fix);
    assert_eq!(
        "Look over what Wasl will do in Sync, then start syncing.",
        en_f.needs_you[0].text
    );
    assert_eq!(
        "راجع ما سيفعله وصل في Sync ثم ابدأ المزامنة.",
        ar_f.needs_you[0].text
    );
    assert_eq!("Needs you", en.overall_status.as_ref().unwrap().words.text);
    assert_eq!("يحتاج إليك", ar.overall_status.as_ref().unwrap().words.text);
    // No language asked: English.
    assert_eq!(en_f, folder(&c, "p1").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_status_change_sends_an_event_with_the_new_status() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut events = c.subscribe_statuses(Lang::Ar).await.unwrap();
    let plain = Client::connect(&d.paths).await.unwrap();
    let mut plain_events = plain.subscribe().await.unwrap();

    let mut p = pair(&d.root);
    p.status.hold_for_preview = true;
    c.create_pair(p).await.unwrap();
    let first = next_status(&mut events, |s| s.state == FolderState::NeedsYou).await;
    assert_eq!(vec!["folder.first_preview"], keys(&first));
    assert!(
        first.words.text.contains("يحتاج"),
        "worded in Arabic: {}",
        first.words.text
    );

    c.sync("p1", Trigger::Preview).await.unwrap();
    let synced = next_status(&mut events, |s| s.state == FolderState::Synced).await;
    assert_eq!("folder.synced", synced.words.key);

    // A client that didn't ask never gets the event, and still gets the others.
    let mut saw_changed = false;
    while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(300), plain_events.recv()).await {
        assert!(!matches!(e, Event::FolderStatus { .. }), "{e:?}");
        saw_changed |= matches!(e, Event::Changed);
    }
    assert!(saw_changed);
}

async fn next_status(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    want: impl Fn(&FolderStatus) -> bool,
) -> FolderStatus {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(Event::FolderStatus { pair_id, status }) if want(&status) => {
                    assert_eq!("p1", pair_id);
                    return *status;
                }
                Some(_) => continue,
                None => panic!("events ended"),
            }
        }
    })
    .await
    .expect("the status event arrives")
}

// ---- the same situations through the daemon and through the phone's binding (issue #31)

#[path = "../../wasl-engine/tests/common/status_scenarios.rs"]
mod scenarios;

/// Each shared situation, seeded into the daemon's database, reads as the expectation says, in
/// English and in Arabic (the same state and keys, other words). The phone binding's tests run the
/// same situations against the same expectations.
#[tokio::test(flavor = "multi_thread")]
async fn the_shared_status_scenarios_read_as_expected_through_the_daemon() {
    let root = std::env::temp_dir().join("wasl-status-scenario");
    let root = root.to_str().unwrap().to_owned();
    for sc in scenarios::scenarios() {
        let g = google().await;
        let d = start_seeded(&g, true, None, None, Some(&|s| (sc.seed)(s, &root))).await;
        let c = Client::connect(&d.paths).await.unwrap();
        let en = c.status_in(Lang::En).await.unwrap();
        let status = en.pairs[0].status.clone().expect("the daemon sends the status");
        assert_eq!(None, scenarios::mismatch(&status, &sc.expect), "{}", sc.name);
        let overall = en.overall_status.unwrap();
        assert_eq!(sc.expect.overall, overall.state, "{}: the whole app", sc.name);
        let ar = c.status_in(Lang::Ar).await.unwrap().pairs[0]
            .status
            .clone()
            .unwrap();
        assert_eq!(
            None,
            scenarios::mismatch(&ar, &sc.expect),
            "{} in Arabic: the same keys",
            sc.name
        );
        assert_ne!(status.words.text, ar.words.text, "{}: other words", sc.name);
        d.handle.abort();
    }
}

// ---------------------------------------------------------------- a passing failure is retried (#30)

/// A retry policy with the real number of tries and pauses a test can wait for.
const FAST_RETRY: wasl_proto::RetryPolicy = wasl_proto::RetryPolicy {
    tries: wasl_proto::retry::MAX_TRIES,
    delays_ms: &[4_000, 4_000, 4_000, 4_000],
};

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A folder whose last run just failed `failures` times in a row with `kind`.
fn failed_just_now(
    kind: wasl_proto::ErrorKind,
    failures: u32,
    instant_sync: bool,
) -> impl Fn(&wasl_store::Store, &std::path::Path) {
    move |store, root| {
        let mut p = pair(root);
        p.instant_sync = instant_sync;
        p.status.hold_for_preview = false;
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(kind);
        p.status.last_error = Some("the failure".into());
        p.status.last_run_at = Some(now_ms());
        p.status.consecutive_failures = failures;
        store.create_pair(&p).unwrap();
    }
}

async fn runs(c: &Client) -> usize {
    c.runs(Some("p1"), 50).await.unwrap().len()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_retries_a_passing_failure_on_the_policys_clock_and_it_never_needs_you() {
    let g = google().await;
    let seed = failed_just_now(wasl_proto::ErrorKind::Network, 1, false);
    let timing = Timing {
        retry: FAST_RETRY,
        ..test_timing()
    };
    let d = start_timed(&g, true, None, None, Some(&seed), timing).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut events = c.subscribe_statuses(Lang::En).await.unwrap();

    // Waiting, nothing asked of the person.
    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::Waiting, s.state, "{s:?}");
    assert!(s.needs_you.is_empty());
    assert_eq!(Some(1), s.retry.map(|r| r.attempt));
    assert_eq!(0, runs(&c).await);
    let overall = c.status().await.unwrap().overall_status.unwrap();
    assert_eq!((OverallState::Waiting, 0), (overall.state, overall.needs_you));

    // Not before the pause is over, though the folder is due on its own interval nowhere near.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(0, runs(&c).await, "the pause is kept");

    // Then the engine tries again, Drive answers, and the folder is synced.
    // At no point on the way did a status ask for the person: every status up to Synced is checked.
    let synced = next_status(&mut events, |s| {
        assert!(s.needs_you.is_empty(), "{s:?}");
        assert_ne!(FolderState::NeedsYou, s.state, "{s:?}");
        s.state == FolderState::Synced
    })
    .await;
    assert!(synced.needs_you.is_empty() && synced.retry.is_none());
    assert_eq!(1, runs(&c).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_but_the_policy_starts_a_folder_that_is_waiting_to_retry() {
    let g = google().await;
    let seed = failed_just_now(wasl_proto::ErrorKind::Server, 2, true);
    // When the pause ends: the seeded run's time and the policy's pause after two failures. The
    // proof is the run's own start time against it, not how long the test waited (#65): a loaded
    // machine can take longer than the pause to start the daemon, and then no pause is left to
    // break, but the run still must not start before it ends.
    let pause_ends = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let ends = pause_ends.clone();
    let seeded = move |store: &wasl_store::Store, root: &std::path::Path| {
        seed(store, root);
        let ran_at = store
            .get_pair("p1")
            .unwrap()
            .and_then(|p| p.status.last_run_at)
            .expect("the seeded folder has run");
        let pause = FAST_RETRY.delay_after_ms(2).expect("a pause after two failures");
        ends.store(
            ran_at + i64::try_from(pause).unwrap(),
            std::sync::atomic::Ordering::SeqCst,
        );
    };
    let timing = Timing {
        retry: FAST_RETRY,
        ..test_timing()
    };
    let d = start_timed(&g, true, None, None, Some(&seeded), timing).await;
    let c = Client::connect(&d.paths).await.unwrap();
    // A change in the folder would run it within a moment on any other day (it syncs on change).
    std::fs::write(d.root.join("new.txt"), "n").unwrap();
    // The folder's first run comes when the policy says; the long guard is for a hang only.
    let started = tokio::time::timeout(Duration::from_secs(120), async {
        while runs(&c).await == 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(started.is_ok(), "the retry never started");
    let first = c.runs(Some("p1"), 50).await.unwrap().pop().unwrap();
    let pause_ends = pause_ends.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        first.started_at >= pause_ends,
        "a change cut the pause short: the run started {} ms before it ended",
        pause_ends - first.started_at
    );
    assert_eq!("schedule", first.trigger);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lasting_failure_is_not_retried_and_needs_you_at_once() {
    let g = google().await;
    let seed = failed_just_now(wasl_proto::ErrorKind::NotFound, 1, false);
    let timing = Timing {
        retry: FAST_RETRY,
        ..test_timing()
    };
    let d = start_timed(&g, true, None, None, Some(&seed), timing).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::NeedsYou, s.state, "{s:?}");
    assert_eq!(vec!["error.not_found"], keys(&s));
    assert!(s.retry.is_none());
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    assert_eq!(0, runs(&c).await, "no retry for a failure that lasts");
}

#[tokio::test(flavor = "multi_thread")]
async fn once_the_policy_gives_up_the_folder_needs_you_once_and_is_not_retried() {
    let g = google().await;
    let seed = failed_just_now(
        wasl_proto::ErrorKind::Network,
        wasl_proto::retry::MAX_TRIES,
        false,
    );
    let timing = Timing {
        retry: FAST_RETRY,
        ..test_timing()
    };
    let d = start_timed(&g, true, None, None, Some(&seed), timing).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let s = folder(&c, "p1").await;
    assert_eq!(FolderState::NeedsYou, s.state, "{s:?}");
    assert_eq!(vec!["error.network"], keys(&s));
    assert_eq!(Some(wasl_proto::Fix::Retry), s.needs_you[0].fix);
    assert_eq!(1, c.status().await.unwrap().overall_status.unwrap().needs_you);
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    assert_eq!(0, runs(&c).await, "it gave up; its own interval is next");

    // "Try again" works and clears it.
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Manual).await.unwrap().status
    );
    let s = folder(&c, "p1").await;
    assert_eq!((FolderState::Synced, 0), (s.state, s.needs_you.len()));
}

/// This computer has a name of its own while device sync is off: what a person types, trimmed,
/// with Arabic and emoji kept, and refused in words when there is nothing in it or too much.
#[tokio::test(flavor = "multi_thread")]
async fn this_computer_is_named_while_device_sync_is_off() {
    use wasl_proto::words::Lang;
    let g = google().await;
    let d = start(&g, false).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let first = c.device_name().await.unwrap();
    assert_eq!(("Test PC", false), (first.name.as_str(), first.chosen));

    let named = c.set_device_name("  حاسوب المكتب 👩‍💻 \n").await.unwrap();
    assert_eq!(("حاسوب المكتب 👩‍💻", true), (named.name.as_str(), named.chosen));
    assert_eq!(named, c.device_name().await.unwrap());

    let ar = Client::connect(&d.paths).await.unwrap().with_lang(Lang::Ar);
    for (typed, key) in [
        (" \u{200F}\u{200D} ".to_string(), "refused.device_name_empty"),
        ("x".repeat(65), "refused.device_name_long"),
    ] {
        let wasl_ipc::ClientError::Remote(e) = ar.set_device_name(&typed).await.unwrap_err() else {
            panic!("{key}: not a refusal")
        };
        let entry = e.entry.expect("worded");
        assert_eq!(key, entry.key);
        assert!(
            entry.text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)),
            "{}",
            entry.text
        );
    }
    assert_eq!(
        named,
        c.device_name().await.unwrap(),
        "a refused name changes nothing"
    );

    // The generic setting keeps the same rule.
    assert!(c.set_setting("device_name", "  ").await.is_err());
    c.set_setting("device_name", " Desk ").await.unwrap();
    assert_eq!(Some("Desk".into()), c.setting("device_name").await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_counts_what_the_ignore_rules_left_out() {
    let g = google().await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("local.txt"), "kept").unwrap();
    std::fs::write(d.root.join("a.log"), "left out by the pair's pattern").unwrap();
    std::fs::create_dir(d.root.join("node_modules")).unwrap();
    std::fs::write(d.root.join("node_modules").join("one.js"), "x").unwrap();
    std::fs::write(d.root.join("node_modules").join("two.js"), "x").unwrap();
    // Wasl's own part of a download: never counted, whatever the rules say.
    std::fs::write(d.root.join("big.bin.wasl-part"), "half").unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    p.exclude_patterns = vec!["*.log".into(), "*.wasl-part".into()];
    p.presets = vec!["node".into()];
    p.status.hold_for_preview = true;
    c.create_pair(p).await.unwrap();
    let run = c.sync("p1", Trigger::Preview).await.unwrap();
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);

    let status = c.status().await.unwrap();
    assert_eq!(
        Some(2),
        status.pairs[0].skipped,
        "a.log and the node_modules folder, which counts once"
    );
    assert_eq!(Some(2), status.pairs[0].status.as_ref().unwrap().counts.skipped);
    let stats = c.runs(Some("p1"), 1).await.unwrap()[0].stats.clone();
    assert_eq!((0, 2), (stats.skipped, stats.ignored));
    c.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pair_patch_changes_only_the_fields_it_names() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    p.exclude_patterns = vec!["*.log".into()];
    c.create_pair(p).await.unwrap();
    c.set_paused("p1", true, Some("by test".into())).await.unwrap();

    c.patch_pair(
        "p1",
        serde_json::json!({"name": "Renamed", "interval_minutes": 30}),
    )
    .await
    .unwrap();
    let after = c.pair("p1").await.unwrap().unwrap();
    assert_eq!(("Renamed", 30), (after.name.as_str(), after.interval_minutes));
    assert_eq!(vec!["*.log".to_string()], after.exclude_patterns);
    assert!(after.paused, "what the patch doesn't name stays");
    assert_eq!(Some("by test"), after.pause_reason.as_deref());

    // null clears an optional field.
    c.patch_pair("p1", serde_json::json!({"pause_reason": null}))
        .await
        .unwrap();
    assert_eq!(None, c.pair("p1").await.unwrap().unwrap().pause_reason);

    for bad in [
        serde_json::json!({"nmae": "typo"}),
        serde_json::json!({"id": "p2"}),
        serde_json::json!({"status": {}}),
        serde_json::json!({"created_at": 1}),
        serde_json::json!({"interval_minutes": "soon"}),
        serde_json::json!({"name": "Half", "local_root": null}),
        serde_json::json!(["name"]),
    ] {
        let refused = c.patch_pair("p1", bad.clone()).await.unwrap_err();
        assert_eq!(Some(ErrorKind::Invalid), refused.kind(), "{bad}: {refused}");
    }
    assert_eq!("Renamed", c.pair("p1").await.unwrap().unwrap().name);

    // The pair rules hold for a patch as for a whole save.
    let data = d.paths.data.to_str().unwrap().to_owned();
    let refused = c
        .patch_pair_in("p1", serde_json::json!({"local_root": data}), Lang::Ar)
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, wasl_ipc::ClientError::Remote(r) if r.pair_rule.is_some()),
        "{refused}"
    );
    assert_eq!(
        Some(ErrorKind::NotFound),
        c.patch_pair("no-such-pair", serde_json::json!({"name": "x"}))
            .await
            .unwrap_err()
            .kind()
    );
    c.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bin_that_changed_since_it_was_shown_is_not_emptied() {
    let g = google().await;
    let seed = |s: &wasl_store::Store, root: &std::path::Path| {
        s.create_pair(&pair(root)).unwrap();
        for n in ["one", "two"] {
            s.add_to_bin(&wasl_store::NewBinEntry {
                id: n.into(),
                pair_id: "p1".into(),
                side: wasl_store::BinSide::Drive,
                key: format!("{n}.txt"),
                reason: "DELETED".into(),
                location: String::new(),
                deleted_at: 1,
                expires_at: i64::MAX,
                size: 3,
                account_id: None,
                remote_file_id: None,
                display_name: None,
                pair_name: None,
            })
            .unwrap();
        }
    };
    let d = start_timed(&g, true, None, None, Some(&seed as &Seed<'_>), test_timing()).await;
    let c = Client::connect(&d.paths).await.unwrap();
    assert_eq!(2, c.bin_entries(None).await.unwrap().len());

    // Shown when it held one file; another has been binned since.
    let refused = c.empty_bin_expecting(1).await.unwrap_err();
    assert_eq!(Some(ErrorKind::Busy), refused.kind(), "{refused}");
    let wasl_ipc::ClientError::Remote(remote) = &refused else {
        panic!("not a refusal: {refused}")
    };
    let entry = remote.entry.as_ref().expect("the refusal has words");
    assert_eq!(
        ("refused.bin_changed", Some(2)),
        (entry.key.as_str(), entry.values.count)
    );
    assert_eq!(2, c.bin_entries(None).await.unwrap().len(), "nothing is deleted");

    // As many as were shown, but not the same ones: one went and another came.
    let ids: Vec<String> = c
        .bin_entries(None)
        .await
        .unwrap()
        .into_iter()
        .map(|b| b.entry.id)
        .collect();
    let shown = |shown: [&str; 2]| {
        let request = serde_json::json!({"op": "empty_bin_expecting", "expected": 2, "shown": shown});
        c.call::<u32>(serde_json::from_value(request).unwrap())
    };
    let refused = shown([&ids[0], "gone-since"]).await.unwrap_err();
    assert_eq!(Some(ErrorKind::Busy), refused.kind(), "{refused}");
    assert_eq!(2, c.bin_entries(None).await.unwrap().len(), "nothing is deleted");

    assert_eq!(2, shown([&ids[0], &ids[1]]).await.unwrap());
    assert!(c.bin_entries(None).await.unwrap().is_empty());
    c.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suggested_folders_are_the_persons_own_that_a_new_pair_could_take() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let names = |found: Vec<wasl_ipc::SuggestedFolder>| {
        found.into_iter().map(|f| (f.kind, f.name)).collect::<Vec<_>>()
    };
    use wasl_ipc::SuggestedKind::{Desktop, Documents, Pictures};
    // `Music` isn't there, so it isn't suggested.
    assert_eq!(
        vec![
            (Documents, "Documents".to_string()),
            (Pictures, "Pictures".to_string()),
            (Desktop, "Sync".to_string()),
        ],
        names(c.suggested_folders().await.unwrap())
    );
    // A folder a pair already syncs is not suggested again.
    c.create_pair(pair(&d.root)).await.unwrap();
    let left = c.suggested_folders().await.unwrap();
    assert!(left.iter().all(|f| std::path::Path::new(&f.path).is_dir()));
    assert_eq!(
        vec![
            (Documents, "Documents".to_string()),
            (Pictures, "Pictures".to_string()),
        ],
        names(left)
    );
    c.shutdown().await.unwrap();
}

/// A folder move waits for Drive to say whether the new folder is a vault. Pausing another pair
/// doesn't wait behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pausing_a_pair_does_not_wait_for_another_pairs_edit() {
    let g = google().await;
    let asked = Arc::new(Mutex::new(false));
    let seen = asked.clone();
    // The new folder's first answer takes a while.
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/SLOWDIR"))
        .respond_with(move |_: &Request| {
            *seen.lock().unwrap() = true;
            json(r#"{"id":"SLOWDIR","name":"Slow","mimeType":"application/vnd.google-apps.folder"}"#.into())
                .set_delay(Duration::from_secs(15))
        })
        .mount(&g.server)
        .await;
    // The second pair's Drive folder: a folder of its own, which Drive answers for however far
    // the first read of the account has got. (`B` is a file, and passed only once it was read.)
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/OTHERDIR"))
        .respond_with(json(
            r#"{"id":"OTHERDIR","name":"Other","mimeType":"application/vnd.google-apps.folder","parents":["ROOT"]}"#
                .into(),
        ))
        .mount(&g.server)
        .await;
    let d = start(&g, true).await;
    let second = d.root.with_file_name("Second");
    std::fs::create_dir_all(&second).unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    let mut other = pair(&second);
    other.id = "p2".into();
    other.drive_folder_id = Some("OTHERDIR".into());
    c.create_pair(other).await.unwrap();

    let mover = Client::connect(&d.paths).await.unwrap();
    let moving = tokio::spawn(async move {
        mover
            .patch_pair("p1", serde_json::json!({"drive_folder_id": "SLOWDIR"}))
            .await
    });
    while !*asked.lock().unwrap() {
        assert!(!moving.is_finished(), "the move never asked Drive");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    c.set_paused("p2", true, None).await.unwrap();
    assert!(
        !moving.is_finished(),
        "the pause waited for the other pair's move"
    );
    moving.abort();
    c.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn diagnostics_over_the_socket_name_no_account_folder_or_file() {
    let g = google().await;
    let d = start(&g, true).await;
    std::fs::write(d.root.join("planted-file.txt"), "planted-content").unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    let mut named = pair(&d.root);
    named.name = "planted-folder".into();
    c.create_pair(named).await.unwrap();
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );

    let text = c.diagnostics().await.unwrap();
    assert!(text.contains("start program=wasld version="), "{text}");
    assert!(text.contains("folders: 1"), "{text}");
    assert!(text.contains("run.end"), "{text}");
    for planted in [
        "planted",
        ME,
        "from drive",
        "fresh",
        "refresh-",
        d.root.to_str().unwrap(),
    ] {
        assert!(!text.contains(planted), "{planted} in {text}");
    }
    let file = std::fs::read_to_string(d.paths.data.join("logs").join("wasl.log")).unwrap();
    assert!(text.ends_with(&file), "{text}\n---\n{file}");
    c.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_that_lasts_is_tried_less_and_less_often() {
    let g = google().await;
    let timing = Timing {
        skip_wait: Duration::from_millis(300),
        ..test_timing()
    };
    let d = start_timed(&g, true, None, None, None, timing).await;
    let c = Client::connect(&d.paths).await.unwrap();
    c.create_pair(pair(&d.root)).await.unwrap();
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    // The folder on this computer goes, with a change still waiting: every run fails the same way.
    let mut p = c.pair("p1").await.unwrap().unwrap();
    p.instant_sync = true;
    c.update_pair(p).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let before = c.runs(Some("p1"), 100).await.unwrap().len();
    std::fs::remove_dir_all(&d.root).unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    let failed = c.runs(Some("p1"), 100).await.unwrap().len() - before;
    // Waits of 0.3, 0.6, 1.5 and 4.5 s: at most five runs in six seconds, not twenty.
    assert!((1..=5).contains(&failed), "{failed} runs");
    c.shutdown().await.unwrap();
}

/// A drive unplugged and plugged in again, as a folder moved away and back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_comes_back_is_synced_at_once_and_watched_again() {
    let g = google().await;
    let timing = Timing {
        skip_wait: Duration::from_secs(300),
        ..test_timing()
    };
    let d = start_timed(&g, true, None, None, None, timing).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let notes = d.root.join("notes.txt");
    std::fs::write(&notes, "one").unwrap();
    let written = std::fs::metadata(&notes).unwrap().modified().unwrap();
    let mut p = pair(&d.root);
    p.instant_sync = true;
    c.create_pair(p).await.unwrap();
    assert_eq!(
        RunStatus::Success,
        c.sync("p1", Trigger::Preview).await.unwrap().status
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // An edit is still waiting to be synced when the folder goes, so the next run finds it gone.
    std::fs::write(&notes, "one and two").unwrap();
    let away = d.root.with_file_name("unplugged");
    std::fs::rename(&d.root, &away).unwrap();
    let missing = async {
        loop {
            let st = c.pair("p1").await.unwrap().unwrap().status;
            if st.last_error_kind == Some(wasl_proto::ErrorKind::FolderMissing) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), missing)
        .await
        .unwrap();
    let runs = c.runs(Some("p1"), 100).await.unwrap().len();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        runs,
        c.runs(Some("p1"), 100).await.unwrap().len(),
        "no run while it is away"
    );

    // The edit is taken back, as this stand-in for Drive has no file to change.
    std::fs::write(away.join("notes.txt"), "one").unwrap();
    let f = std::fs::File::options().write(true).open(away.join("notes.txt"));
    f.unwrap().set_modified(written).unwrap();
    std::fs::write(away.join("while-away.txt"), "edited elsewhere").unwrap();
    std::fs::rename(&away, &d.root).unwrap();
    assert!(
        uploaded(&g, "while-away.txt", Duration::from_secs(20)).await,
        "the five minutes it had to wait are over"
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    std::fs::write(d.root.join("later.txt"), "after it was back").unwrap();
    assert!(
        uploaded(&g, "later.txt", Duration::from_secs(20)).await,
        "its changes are seen again"
    );
    c.shutdown().await.unwrap();
}

/// The same for a pair that syncs on its interval only (ten hours), gone since before the daemon started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_comes_back_gets_a_run_at_once_also_on_an_interval() {
    let g = google().await;
    let timing = Timing {
        skip_wait: Duration::from_secs(300),
        ..test_timing()
    };
    let gone = |store: &wasl_store::Store, root: &std::path::Path| {
        std::fs::remove_dir(root).unwrap();
        let mut p = pair(root);
        p.status.hold_for_preview = false;
        store.create_pair(&p).unwrap();
    };
    let d = start_timed(&g, true, None, None, Some(&gone), timing).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let missing = async {
        while c.pair("p1").await.unwrap().unwrap().status.last_error_kind
            != Some(wasl_proto::ErrorKind::FolderMissing)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), missing)
        .await
        .unwrap();
    std::fs::create_dir(&d.root).unwrap();
    // The next run found the folder: it says something else now.
    let again = async {
        while c.pair("p1").await.unwrap().unwrap().status.last_error_kind
            == Some(wasl_proto::ErrorKind::FolderMissing)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), again)
        .await
        .unwrap();
    assert_eq!(2, c.runs(Some("p1"), 9).await.unwrap().len());
    c.shutdown().await.unwrap();
}

/// Waits until the last run of `p1` did, or didn't, find its folder gone.
async fn found_gone(c: &Client, gone: bool) {
    let said = async {
        while (c.pair("p1").await.unwrap().unwrap().status.last_error_kind
            == Some(wasl_proto::ErrorKind::FolderMissing))
            != gone
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), said).await.unwrap();
}

/// The run that found it gone was one the person asked for: it comes back all the same (#231). On an
/// interval of ten hours, and synced on every change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_sync_now_found_gone_is_synced_once_it_is_back() {
    for instant in [false, true] {
        let g = google().await;
        let d = start_timed(&g, true, None, None, None, test_timing()).await;
        let c = Client::connect(&d.paths).await.unwrap();
        std::fs::write(d.root.join("notes.txt"), "one").unwrap();
        let mut p = pair(&d.root);
        p.instant_sync = instant;
        c.create_pair(p).await.unwrap();
        c.sync("p1", Trigger::Preview).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let away = d.root.with_file_name("unplugged");
        // Twice: what was noted of the first time doesn't hide the second.
        for _ in 0..2 {
            std::fs::rename(&d.root, &away).unwrap();
            let run = c.sync("p1", Trigger::Manual).await.unwrap();
            assert_eq!(RunStatus::Failed, run.status);
            found_gone(&c, true).await;
            let runs = c.runs(Some("p1"), 100).await.unwrap().len();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let since = c.runs(Some("p1"), 100).await.unwrap().len() - runs;
            assert_eq!(0, since, "no run while it is away");
            std::fs::rename(&away, &d.root).unwrap();
            found_gone(&c, false).await;
        }
        c.shutdown().await.unwrap();
    }
}

/// The service ended while the folder was away, and starts when it is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_came_back_while_the_service_was_off_is_synced_when_it_starts() {
    let g = google().await;
    let seed = |store: &wasl_store::Store, root: &std::path::Path| {
        let mut p = pair(root);
        p.status.hold_for_preview = false;
        p.status.last_run_at = Some(wasl_engine::Clock::now_ms(&wasl_engine::SystemClock));
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(wasl_proto::ErrorKind::FolderMissing);
        store.create_pair(&p).unwrap();
        store.set_pair_status("p1", &p.status).unwrap();
    };
    let d = start_timed(&g, true, None, None, Some(&seed), test_timing()).await;
    let c = Client::connect(&d.paths).await.unwrap();
    found_gone(&c, false).await;
    c.shutdown().await.unwrap();
}

/// It is back, and its run waits for something else: no device near, or its conditions. It isn't said to
/// be gone any longer, and isn't tried again and again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_came_back_is_not_said_to_be_gone_while_its_run_waits() {
    let g = google().await;
    for alone in [true, false] {
        let seed = |store: &wasl_store::Store, root: &std::path::Path| {
            let mut p = pair(root);
            if alone {
                (p.route, p.account_id, p.drive_folder_id) = (wasl_core::Route::Devices, None, None);
            } else {
                p.conditions.ssid_allow = vec!["no such network".into()];
            }
            store.create_pair(&p).unwrap();
            p.status.hold_for_preview = false;
            p.status.last_run_at = Some(wasl_engine::Clock::now_ms(&wasl_engine::SystemClock));
            p.status.last_success_at = Some(1_000);
            p.status.last_status = Some(RunStatus::Failed);
            p.status.last_error = Some("gone".into());
            p.status.last_error_kind = Some(wasl_proto::ErrorKind::FolderMissing);
            store.set_pair_status("p1", &p.status).unwrap();
        };
        let devices = wasl_devices::DeviceConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            discover: false,
            ..Default::default()
        };
        let d = start_timed(&g, true, None, Some(devices), Some(&seed), test_timing()).await;
        let c = Client::connect(&d.paths).await.unwrap();
        found_gone(&c, false).await;
        let st = c.pair("p1").await.unwrap().unwrap().status;
        assert_eq!((None, Some(1_000)), (st.last_error, st.last_success_at));
        assert_eq!(Some(RunStatus::Skipped), st.last_status);
        // Such a run leaves no row in the history. The log has a line for each look for a device.
        let log = d.paths.data.join("logs").join("wasl.log");
        let looks = || {
            std::fs::read_to_string(&log)
                .unwrap()
                .matches("devices.start")
                .count()
        };
        let before = looks();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(looks() - before <= 1, "alone: {alone}, {} more", looks() - before);
        c.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drive_is_added_to_a_folder_that_syncs_with_devices() {
    let g = google().await;
    let d = start(&g, true).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut p = pair(&d.root);
    (p.route, p.account_id, p.drive_folder_id) = (wasl_core::Route::Devices, None, None);
    c.create_pair(p).await.unwrap();
    let key = |e: ClientError| match e {
        ClientError::Remote(r) => {
            let entry = r.pair_rule.or(r.entry);
            entry.unwrap_or_else(|| panic!("{} has no words", r.message)).key
        }
        other => panic!("{other}"),
    };

    let gone = c
        .add_drive("p1", "nobody@example.com", "My Drive/Sync", false, Lang::Ar)
        .await;
    assert_eq!("pair.drive_signed_out", key(gone.unwrap_err()));
    let missing = c.add_drive("p1", ME, "My Drive/Nowhere", false, Lang::En).await;
    assert_eq!("refused.no_drive_folder_named", key(missing.unwrap_err()));

    let added = c
        .add_drive("p1", ME, "My Drive/Sync", false, Lang::En)
        .await
        .unwrap();
    assert_eq!(Some("A"), added.drive_folder_id.as_deref());
    assert!(added.status.hold_for_preview);
    assert!(g.uploads.lock().unwrap().is_empty(), "nothing before the preview");
    let twice = c.add_drive("p1", ME, "My Drive/Sync", false, Lang::En).await;
    assert_eq!("pair.has_drive", key(twice.unwrap_err()));

    std::fs::write(d.root.join("mine.txt"), "mine").unwrap();
    let plan = c.preview("p1").await.unwrap().plan.summary;
    assert_eq!((1, 1), (plan.uploads, plan.downloads));
    let run = c.sync("p1", Trigger::Preview).await.unwrap();
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert!(d.root.join("remote.txt").exists());
    assert_eq!(vec!["mine.txt"], *g.uploads.lock().unwrap());
    c.shutdown().await.unwrap();
}

/// The speed limit holds an upload to Drive too, and the daemon answers while it waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_speed_limit_holds_an_upload_to_drive() {
    let g = google().await;
    let d = start(&g, true).await;
    // 1.5 MiB at 256 KiB/s is about 6 seconds.
    std::fs::write(d.root.join("big.txt"), "a".repeat(3 << 19)).unwrap();
    let c = Client::connect(&d.paths).await.unwrap();
    c.set_setting("speed_limit_up", "262144").await.unwrap();
    assert_eq!(262_144, c.speed_limits().await.unwrap().up);
    c.create_pair(pair(&d.root)).await.unwrap();
    let other = Client::connect(&d.paths).await.unwrap();
    let started = std::time::Instant::now();
    let run = tokio::spawn(async move { c.sync("p1", Trigger::Preview).await });
    tokio::time::sleep(Duration::from_secs(2)).await;
    let asked = std::time::Instant::now();
    other.status().await.unwrap();
    assert!(asked.elapsed() < Duration::from_secs(2), "{:?}", asked.elapsed());
    assert_eq!(RunStatus::Success, run.await.unwrap().unwrap().status);
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(4), "uploaded after {took:?}");
    // The typed call: a very low limit is raised, and 0 is none.
    let mut limits = wasl_proto::engine::SpeedLimits { up: 1, down: 0 };
    assert_eq!(131_072, other.set_speed_limits(limits).await.unwrap().up);
    limits.up = 0;
    assert_eq!(limits, other.set_speed_limits(limits).await.unwrap());
}

/// Five failed runs of one folder a moment ago (the history lets old ones go), the newest first in the list, and what is left in their causes.
fn failed_runs(store: &wasl_store::Store, pair: &str) {
    use wasl_proto::ErrorKind as K;
    let cause = "refused at C:\\Users\\sam\\Private\\tax.pdf for me@example.com, \
                 Authorization: Bearer ya29.a0AfH6SMBsecret";
    for (n, kind) in [
        None,
        Some(K::Quota),
        Some(K::Network),
        Some(K::Network),
        Some(K::Network),
    ]
    .into_iter()
    .enumerate()
    {
        let (id, at) = (format!("r{n}"), now_ms() - 60_000 + 1_000 * n as i64);
        store.start_run(&id, pair, "manual", at).unwrap();
        let stats = wasl_store::RunStats::default();
        store
            .finish_run_with_kind(
                &id,
                wasl_core::RunStatus::Failed,
                &stats,
                Some(cause),
                kind,
                at + 1,
            )
            .unwrap();
    }
}

fn clean(words: &wasl_proto::Rendered) {
    let all = format!("{words:?}");
    for secret in ["ya29", "me@example.com", "Private"] {
        assert!(!all.contains(secret), "{secret} in {all}");
    }
    assert!(words.details.is_some(), "{all}");
}

fn arabic(text: &str) -> bool {
    text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c))
}

/// A run older than the newest three had only the engine's raw English: every run in the list now
/// says how it ended, in the language asked for.
#[tokio::test]
async fn every_run_in_the_list_carries_its_words() {
    let g = google().await;
    let d = start_seeded(
        &g,
        false,
        None,
        None,
        Some(&|store| {
            store.set_account_email(ME, ME).unwrap();
            let mut p = pair(std::path::Path::new("/seeded"));
            p.enabled = false;
            store.create_pair(&p).unwrap();
            failed_runs(store, "p1");
        }),
    )
    .await;
    let en = Client::connect(&d.paths)
        .await
        .unwrap()
        .runs(None, 10)
        .await
        .unwrap();
    let ar = Client::connect(&d.paths)
        .await
        .unwrap()
        .with_lang(wasl_proto::Lang::Ar)
        .runs(Some("p1"), 10)
        .await
        .unwrap();
    let keys = |runs: &[wasl_proto::RunRecord]| -> Vec<String> {
        runs.iter()
            .map(|r| r.words.as_ref().unwrap().key.clone())
            .collect()
    };
    assert_eq!(
        vec![
            "error.network",
            "error.network",
            "error.network",
            "error.quota",
            wasl_proto::words::FALLBACK
        ],
        keys(&en)
    );
    assert_eq!(keys(&en), keys(&ar));
    for (en, ar) in en.iter().zip(&ar) {
        let (e, a) = (en.words.as_ref().unwrap(), ar.words.as_ref().unwrap());
        assert!(!arabic(&e.text) && arabic(&a.text), "{} {}", e.text, a.text);
        assert_eq!(e.fix, a.fix);
        clean(e);
        clean(a);
        assert!(
            en.message.as_ref().unwrap().starts_with("refused at"),
            "as before"
        );
    }
}

/// The history keeps 90 days, as on the phone, and what a folder's status reads of its latest runs
/// whatever their age.
#[tokio::test(flavor = "multi_thread")]
async fn old_runs_leave_the_history_but_a_folders_latest_stay() {
    const DAY: i64 = 24 * 3600 * 1000;
    let g = google().await;
    let seed = |s: &wasl_store::Store, root: &std::path::Path| {
        let mut busy = pair(root);
        busy.status.hold_for_preview = true;
        s.create_pair(&busy).unwrap();
        for days in [200, 150, 100, 91, 89, 3, 2, 1] {
            let id = format!("run{days}");
            s.start_run(&id, "p1", "schedule", now_ms() - days * DAY).unwrap();
            let stats = wasl_store::RunStats::default();
            s.finish_run(&id, RunStatus::Success, &stats, None, now_ms() - days * DAY)
                .unwrap();
        }
    };
    let d = start_timed(&g, true, None, None, Some(&seed), test_timing()).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let mut left = Vec::new();
    for _ in 0..100 {
        let runs = c.runs(Some("p1"), 50).await.unwrap();
        left = runs.into_iter().map(|r| r.id).collect();
        if left.len() < 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(vec!["run1", "run2", "run3", "run89"], left);
    c.shutdown().await.unwrap();
    d.handle.await.unwrap().unwrap();
}

/// A patch sets and clears a pair's ordered rules, also those of a pair that never had any.
#[tokio::test(flavor = "multi_thread")]
async fn a_patch_takes_the_ordered_rules() {
    let g = google().await;
    // Held, so that no run of its own is in the way of the moves below.
    let seed = |s: &wasl_store::Store, root: &std::path::Path| {
        let mut held = pair(root);
        held.status.hold_for_preview = true;
        s.create_pair(&held).unwrap();
    };
    let d = start_timed(&g, true, None, None, Some(&seed), test_timing()).await;
    let c = Client::connect(&d.paths).await.unwrap();
    for (value, stored) in [
        (serde_json::json!(["!/Keep", "*.tmp"]), vec!["!/Keep", "*.tmp"]),
        (serde_json::json!([]), vec![]),
        (serde_json::json!(["*.bak"]), vec!["*.bak"]),
        (serde_json::Value::Null, vec![]),
    ] {
        c.patch_pair("p1", serde_json::json!({ "ordered_rules": value }))
            .await
            .unwrap();
        let now = c.pair("p1").await.unwrap().unwrap().ordered_rules;
        assert_eq!(stored, now.unwrap_or_default(), "{value}");
    }
    // Named in a patch that also moves the pair they are the caller's, also when they are the same.
    let rules = serde_json::json!(["*.bak"]);
    let to = |dir: &str| d.root.with_file_name(dir).to_str().unwrap().to_owned();
    let named = serde_json::json!({ "ordered_rules": rules });
    c.patch_pair("p1", named).await.unwrap();
    let both = serde_json::json!({ "ordered_rules": rules, "local_root": to("Pictures") });
    c.patch_pair("p1", both).await.unwrap();
    let now = c.pair("p1").await.unwrap().unwrap().ordered_rules;
    assert_eq!(Some(vec!["*.bak".to_owned()]), now);
    let moved = serde_json::json!({ "local_root": to("Documents") });
    c.patch_pair("p1", moved).await.unwrap();
    let now = c.pair("p1").await.unwrap().unwrap().ordered_rules;
    assert_eq!(Some(Vec::new()), now);
    c.shutdown().await.unwrap();
    d.handle.await.unwrap().unwrap();
}

/// History without the automatic checks that changed nothing, which would otherwise push the runs
/// that did change something past the limit.
#[tokio::test]
async fn the_runs_that_matter_can_be_asked_for_alone() {
    use wasl_proto::{RunStats, RunStatus};
    let g = google().await;
    let seed = |s: &wasl_store::Store, root: &std::path::Path| {
        s.create_pair(&pair(root)).unwrap();
        // Recent: old runs are removed from the history when the service starts.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let add = |n: i64, id: &str, trigger: &str, status: Option<RunStatus>, stats: RunStats| {
            let n = now - 60_000 + n;
            s.start_run(id, "p1", trigger, n).unwrap();
            if let Some(status) = status {
                s.finish_run(id, status, &stats, None, n).unwrap();
            }
        };
        let none = RunStats::default;
        // Each count on its own, then what changed nothing: newer, so a limit taken first would
        // leave only these.
        let counts: [(&str, RunStats); 7] = [
            (
                "uploaded",
                RunStats {
                    uploaded: 1,
                    ..none()
                },
            ),
            (
                "downloaded",
                RunStats {
                    downloaded: 1,
                    ..none()
                },
            ),
            (
                "exported",
                RunStats {
                    exported: 1,
                    ..none()
                },
            ),
            (
                "deleted_local",
                RunStats {
                    deleted_local: 1,
                    ..none()
                },
            ),
            (
                "deleted_remote",
                RunStats {
                    deleted_remote: 1,
                    ..none()
                },
            ),
            (
                "conflicts",
                RunStats {
                    conflicts: 1,
                    ..none()
                },
            ),
            ("errors", RunStats { errors: 1, ..none() }),
        ];
        for (n, (id, stats)) in (1..).zip(counts) {
            add(n, id, "schedule", Some(RunStatus::Success), stats);
        }
        add(10, "failed", "schedule", Some(RunStatus::Failed), none());
        add(11, "by-hand", "manual", Some(RunStatus::Success), none());
        add(12, "from-preview", "preview", Some(RunStatus::Skipped), none());
        add(13, "running", "instant", None, none());
        for (n, trigger) in (20..).zip(["schedule", "instant", "automation"]) {
            add(
                n,
                &format!("quiet-{trigger}"),
                trigger,
                Some(RunStatus::Success),
                none(),
            );
        }
        add(30, "skipped", "schedule", Some(RunStatus::Skipped), none());
    };
    let d = start_timed(&g, true, None, None, Some(&seed as &Seed<'_>), test_timing()).await;
    let c = Client::connect(&d.paths).await.unwrap();
    let ids = |request: serde_json::Value| {
        let c = &c;
        async move {
            let runs: Vec<wasl_proto::RunRecord> =
                c.call(serde_json::from_value(request).unwrap()).await.unwrap();
            runs.into_iter().map(|r| r.id).collect::<Vec<_>>()
        }
    };
    // Without the field, as before.
    let all = ids(serde_json::json!({"op": "runs", "pair_id": null, "limit": 4})).await;
    assert_eq!(
        vec!["skipped", "quiet-automation", "quiet-instant", "quiet-schedule"],
        all
    );
    let notable =
        ids(serde_json::json!({"op": "runs", "pair_id": "p1", "limit": 100, "notable": true})).await;
    // The start of the service closed the run left open as cancelled, so the first good check
    // after it is listed too (#195).
    assert_eq!(
        vec![
            "quiet-schedule",
            "running",
            "from-preview",
            "by-hand",
            "failed",
            "errors",
            "conflicts",
            "deleted_remote",
            "deleted_local",
            "exported",
            "downloaded",
            "uploaded"
        ],
        notable
    );
    let two = ids(serde_json::json!({"op": "runs", "pair_id": null, "limit": 2, "notable": true})).await;
    assert_eq!(vec!["quiet-schedule", "running"], two, "the limit comes after");
    c.shutdown().await.unwrap();
}
