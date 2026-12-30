//! The engine over the real Drive client and node cache, against a mocked Drive REST API: the crawl,
//! a verified download, a multipart upload and a trash, with the cache and sessions in SQLite.

use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use wasl_core::RunStatus;
use wasl_core::conditions::{Conditions, DeviceState};
use wasl_drive::{DriveClient, DriveClientConfig, DriveEndpoints, DriveError, DriveNodeCache, TokenProvider};
use wasl_engine::{
    DriveRemote, Engine, EngineConfig, Environment, Remote, SystemClock, Trigger, Whereabouts,
};
use wasl_fs::{LocalFs, StdFs};
use wasl_store::{Pair, SharedStore, Store};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

struct Tokens;

#[async_trait]
impl TokenProvider for Tokens {
    async fn access_token(&self, _account: &str) -> Result<String, DriveError> {
        Ok("tok".into())
    }
    async fn invalidate(&self, _account: &str) {}
}

struct Env {
    root: std::path::PathBuf,
    bin: std::path::PathBuf,
    remote: Arc<DriveRemote>,
}

impl Environment for Env {
    fn local_fs(&self, _p: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        Ok(Arc::new(StdFs::new(&self.root, &self.bin)))
    }
    fn remote(&self, _p: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        Ok(self.remote.clone())
    }
    fn device_state(&self) -> DeviceState {
        DeviceState::unrestricted()
    }
}

fn md5(s: &str) -> String {
    wasl_fs::hash_reader(s.as_bytes()).unwrap().md5
}

fn json(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "application/json; charset=utf-8")
}

const ACCOUNT: &str = "me@example.com";

#[tokio::test]
async fn a_pair_syncs_through_the_drive_api() {
    let server = MockServer::builder().start().await;
    let remote_content = "hello from drive";
    let remote_md5 = md5(remote_content);
    let local_content = "hello from the device";
    let local_md5 = md5(local_content);

    // The crawl: the root, the changes token taken first, one page of files, no changes since.
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/root"))
        .respond_with(json(
            r#"{"id":"ROOT","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#.into(),
        ))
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
        .respond_with(json(r#"{"startPageToken":"100"}"#.into()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files"))
        .respond_with(json(format!(
            r#"{{"files":[
                {{"id":"A","name":"Sync","mimeType":"application/vnd.google-apps.folder","parents":["ROOT"],"modifiedTime":"2026-01-01T00:00:00.000Z"}},
                {{"id":"B","name":"remote.txt","mimeType":"text/plain","parents":["A"],"size":"{}","md5Checksum":"{remote_md5}","modifiedTime":"2026-01-02T03:04:05.000Z","version":"3"}}
            ]}}"#,
            remote_content.len()
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/changes"))
        .respond_with(json(r#"{"newStartPageToken":"100","changes":[]}"#.into()))
        .mount(&server)
        .await;
    // The download.
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/B"))
        .and(query_param("alt", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(remote_content.as_bytes().to_vec()))
        .mount(&server)
        .await;
    // The upload answers with the MD5 of what the device sent.
    let uploaded: Arc<Mutex<Vec<String>>> = Arc::default();
    {
        let uploaded = uploaded.clone();
        let local_md5 = local_md5.clone();
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("uploadType", "multipart"))
            .respond_with(move |req: &Request| {
                uploaded.lock().unwrap().push(String::from_utf8_lossy(&req.body).into_owned());
                json(format!(
                    r#"{{"id":"C","name":"local.txt","mimeType":"text/plain","parents":["A"],"size":"{}","md5Checksum":"{local_md5}","modifiedTime":"2026-01-03T00:00:00.000Z","version":"1"}}"#,
                    local_content.len()
                ))
            })
            .mount(&server)
            .await;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("pair");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("local.txt"), local_content).unwrap();

    let store = SharedStore::new(Store::open(dir.path().join("wasl.db")).unwrap());
    let http = DriveClient::http_client_builder().build().unwrap();
    let client = Arc::new(DriveClient::with_http(
        http,
        Arc::new(Tokens),
        DriveClientConfig {
            endpoints: DriveEndpoints {
                base: format!("{}/drive/v3", server.uri()),
                upload: format!("{}/upload/drive/v3", server.uri()),
            },
            ..DriveClientConfig::default()
        },
    ));
    let cache = Arc::new(DriveNodeCache::new(client.clone(), Arc::new(store.clone())));
    let remote = Arc::new(DriveRemote {
        account: ACCOUNT.into(),
        client,
        cache,
        sessions: Arc::new(store.clone()),
        flagged: Default::default(),
    });
    let mut pair = Pair::new("p", "Sync", root.to_str().unwrap());
    pair.account_id = Some(ACCOUNT.into());
    pair.drive_folder_id = Some("A".into());
    pair.conditions = Conditions::none();
    store.lock().create_pair(&pair).unwrap();
    let env = Arc::new(Env {
        root: root.clone(),
        bin: dir.path().join("bin"),
        remote,
    });
    let engine = Engine::new(
        store.clone(),
        env,
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    );

    // Both sides have a file: the first sync waits for the preview; starting from it syncs both ways.
    assert_eq!(RunStatus::Blocked, engine.sync("p", Trigger::Manual).await.status);
    let run = engine.sync("p", Trigger::Preview).await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert_eq!(
        remote_content,
        std::fs::read_to_string(root.join("remote.txt")).unwrap()
    );
    let bodies = uploaded.lock().unwrap();
    assert_eq!(1, bodies.len());
    assert!(
        bodies[0].contains(local_content) && bodies[0].contains(r#""parents":["A"]"#),
        "{}",
        bodies[0]
    );

    // The Drive cache and the baseline are in SQLite now.
    let s = store.lock();
    assert!(
        s.drive_nodes(ACCOUNT).unwrap().iter().any(|n| n.id == "C"),
        "the upload was remembered"
    );
    let base = s.load_baseline("p").unwrap();
    assert_eq!(Some(local_md5), base["local.txt"].remote_md5);
    assert_eq!(Some(remote_md5), base["remote.txt"].local_hash);
}

#[tokio::test]
async fn a_download_that_does_not_match_drives_md5_is_rejected() {
    let server = MockServer::builder().start().await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/root"))
        .respond_with(json(
            r#"{"id":"ROOT","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#.into(),
        ))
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
        .respond_with(json(r#"{"startPageToken":"1"}"#.into()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files"))
        .respond_with(json(r#"{"files":[
            {"id":"A","name":"Sync","mimeType":"application/vnd.google-apps.folder","parents":["ROOT"]},
            {"id":"B","name":"x.bin","mimeType":"application/octet-stream","parents":["A"],"size":"4","md5Checksum":"00000000000000000000000000000000","version":"1"}
        ]}"#.into()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/changes"))
        .respond_with(json(r#"{"newStartPageToken":"1","changes":[]}"#.into()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/B"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"evil".to_vec()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("pair");
    std::fs::create_dir_all(&root).unwrap();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let client = Arc::new(DriveClient::with_http(
        DriveClient::http_client_builder().build().unwrap(),
        Arc::new(Tokens),
        DriveClientConfig {
            endpoints: DriveEndpoints {
                base: format!("{}/drive/v3", server.uri()),
                upload: format!("{}/upload/drive/v3", server.uri()),
            },
            ..DriveClientConfig::default()
        },
    ));
    let cache = Arc::new(DriveNodeCache::new(client.clone(), Arc::new(store.clone())));
    let remote = Arc::new(DriveRemote {
        account: ACCOUNT.into(),
        client,
        cache,
        sessions: Arc::new(store.clone()),
        flagged: Default::default(),
    });
    let mut pair = Pair::new("p", "Sync", root.to_str().unwrap());
    pair.account_id = Some(ACCOUNT.into());
    pair.drive_folder_id = Some("A".into());
    pair.conditions = Conditions::none();
    store.lock().create_pair(&pair).unwrap();
    let env = Arc::new(Env {
        root: root.clone(),
        bin: dir.path().join("bin"),
        remote,
    });
    let engine = Engine::new(
        store.clone(),
        env,
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    );

    let run = engine.sync("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Partial, run.status, "{:?}", run.message);
    assert!(
        !root.join("x.bin").exists(),
        "unverified content never lands in the folder"
    );
    assert!(
        std::fs::read_dir(&root).unwrap().next().is_none(),
        "no part file left behind"
    );
    assert!(
        store.lock().load_baseline("p").unwrap().is_empty(),
        "nothing recorded as synced"
    );
}

/// Drive's scan flags ordinary files as malware (a vite.config.ts, 2026-10) and refuses them unless
/// the request acknowledges it. The user's own file syncs, and the log says what happened.
#[tokio::test]
async fn a_file_drive_flags_as_malware_syncs_with_a_note() {
    let server = MockServer::builder().start().await;
    let content = "export default {}";
    let content_md5 = md5(content);
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/root"))
        .respond_with(json(
            r#"{"id":"ROOT","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#.into(),
        ))
        .mount(&server)
        .await;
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
        .respond_with(json(r#"{"startPageToken":"1"}"#.into()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files"))
        .respond_with(json(format!(
            r#"{{"files":[
            {{"id":"A","name":"Sync","mimeType":"application/vnd.google-apps.folder","parents":["ROOT"]}},
            {{"id":"B","name":"vite.config.ts","mimeType":"text/plain","parents":["A"],"size":"{}","md5Checksum":"{content_md5}","version":"1"}}
        ]}}"#,
            content.len()
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/changes"))
        .respond_with(json(r#"{"newStartPageToken":"1","changes":[]}"#.into()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/B"))
        .and(query_param("acknowledgeAbuse", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content.as_bytes().to_vec()))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/B"))
        .respond_with(
            ResponseTemplate::new(403).set_body_raw(
                r#"{"error":{"code":403,"message":"This file has been identified as malware or spam and cannot be downloaded.","errors":[{"reason":"cannotDownloadAbusiveFile"}]}}"#,
                "application/json",
            ),
        )
        .with_priority(2)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("pair");
    std::fs::create_dir_all(&root).unwrap();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let client = Arc::new(DriveClient::with_http(
        DriveClient::http_client_builder().build().unwrap(),
        Arc::new(Tokens),
        DriveClientConfig {
            endpoints: DriveEndpoints {
                base: format!("{}/drive/v3", server.uri()),
                upload: format!("{}/upload/drive/v3", server.uri()),
            },
            ..DriveClientConfig::default()
        },
    ));
    let cache = Arc::new(DriveNodeCache::new(client.clone(), Arc::new(store.clone())));
    let remote = Arc::new(DriveRemote {
        account: ACCOUNT.into(),
        client,
        cache,
        sessions: Arc::new(store.clone()),
        flagged: Default::default(),
    });
    let mut pair = Pair::new("p", "Sync", root.to_str().unwrap());
    pair.account_id = Some(ACCOUNT.into());
    pair.drive_folder_id = Some("A".into());
    pair.conditions = Conditions::none();
    store.lock().create_pair(&pair).unwrap();
    let env = Arc::new(Env {
        root: root.clone(),
        bin: dir.path().join("bin"),
        remote,
    });
    let engine = Engine::new(
        store.clone(),
        env,
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    );

    let run = engine.sync("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert_eq!(
        content,
        std::fs::read_to_string(root.join("vite.config.ts")).unwrap()
    );
    let events = store.lock().run_events(&run.run_id).unwrap();
    assert!(
        events.iter().any(|e| e.level == wasl_store::EventLevel::Warn
            && e.key.as_deref() == Some("vite.config.ts")
            && e.message.contains("flagged this file as malware")),
        "{events:?}"
    );
}

/// "Delete forever" removes a file from Drive only while it is in Drive's bin: a bin row that names
/// a live file (an edited import, a file restored in Drive since) never deletes it.
#[tokio::test]
async fn a_permanent_delete_spares_a_file_that_is_not_in_drives_bin() {
    let server = MockServer::builder().start().await;
    for (id, trashed) in [("live", false), ("binned", true)] {
        Mock::given(method("GET"))
            .and(path(format!("/drive/v3/files/{id}")))
            .respond_with(json(format!(
                r#"{{"id":"{id}","name":"{id}.txt","mimeType":"text/plain","trashed":{trashed}}}"#
            )))
            .mount(&server)
            .await;
    }
    let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = deleted.clone();
    Mock::given(method("DELETE"))
        .respond_with(move |req: &Request| {
            seen.lock().unwrap().push(req.url.path().to_owned());
            ResponseTemplate::new(204)
        })
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = SharedStore::new(Store::open(dir.path().join("wasl.db")).unwrap());
    let client = Arc::new(DriveClient::with_http(
        DriveClient::http_client_builder().build().unwrap(),
        Arc::new(Tokens),
        DriveClientConfig {
            endpoints: DriveEndpoints {
                base: format!("{}/drive/v3", server.uri()),
                upload: format!("{}/upload/drive/v3", server.uri()),
            },
            ..DriveClientConfig::default()
        },
    ));
    let remote = DriveRemote {
        account: ACCOUNT.into(),
        client: client.clone(),
        cache: Arc::new(DriveNodeCache::new(client, Arc::new(store.clone()))),
        sessions: Arc::new(store.clone()),
        flagged: Default::default(),
    };

    let refused = remote.delete_permanently("live").await;
    assert!(refused.is_err(), "a live file is left alone");
    remote.delete_permanently("binned").await.unwrap();
    remote.delete_permanently("gone").await.unwrap();
    assert_eq!(
        vec!["/drive/v3/files/binned".to_string()],
        *deleted.lock().unwrap()
    );
}

/// What another device uploaded a moment ago, found by its name before Drive's change list has it,
/// is in every listing once it is taken in: a listing without it would read as deleted on Drive.
#[tokio::test]
async fn an_item_found_by_name_is_in_the_next_listing_though_the_change_list_is_late() {
    let server = MockServer::builder().start().await;
    let get = |p: &str| Mock::given(method("GET")).and(path(format!("/drive/v3/{p}")));
    let folder = r#""mimeType":"application/vnd.google-apps.folder""#;
    let late = |id: &str, more: &str| {
        format!(
            r#"{{"id":"{id}","name":"late.txt","mimeType":"text/plain","size":"4","md5Checksum":"{}","version":"1","createdTime":"2026-01-03T00:00:00.000Z",{more}}}"#,
            md5("late")
        )
    };
    let c = late("C", r#""parents":["A"]"#);
    let answers = [
        (
            "files/root",
            format!(r#"{{"id":"ROOT","name":"My Drive",{folder}}}"#),
        ),
        (
            "files/A",
            format!(r#"{{"id":"A","name":"Sync",{folder},"parents":["ROOT"]}}"#),
        ),
        ("files/C", c.clone()),
        ("changes/startPageToken", r#"{"startPageToken":"7"}"#.into()),
        ("changes", r#"{"newStartPageToken":"7","changes":[]}"#.into()),
    ];
    for (p, body) in answers {
        get(p).respond_with(json(body)).mount(&server).await;
    }
    // The search still shows one that is in the bin, one that was moved away,
    // and one whose folder this account can no longer see.
    let hidden = late("F", r#""trashed":false"#);
    let (binned, moved) = (
        late("D", r#""parents":["A"],"trashed":true"#),
        late("E", r#""parents":["ROOT"]"#),
    );
    get("files")
        .and(query_param(
            "q",
            "'A' in parents and name = 'late.txt' and trashed = false",
        ))
        .respond_with(json(format!(r#"{{"files":[{binned},{hidden},{moved},{c}]}}"#)))
        .mount(&server)
        .await;
    get("files")
        .respond_with(json(format!(
            r#"{{"files":[{{"id":"A","name":"Sync",{folder},"parents":["ROOT"]}}]}}"#
        )))
        .mount(&server)
        .await;

    let store = SharedStore::new(Store::open_in_memory().unwrap());
    store.lock().set_account_email(ACCOUNT, ACCOUNT).unwrap();
    let client = Arc::new(DriveClient::with_http(
        DriveClient::http_client_builder().build().unwrap(),
        Arc::new(Tokens),
        DriveClientConfig {
            endpoints: DriveEndpoints {
                base: format!("{}/drive/v3", server.uri()),
                upload: format!("{}/upload/drive/v3", server.uri()),
            },
            ..DriveClientConfig::default()
        },
    ));
    let cache = Arc::new(DriveNodeCache::new(client.clone(), Arc::new(store.clone())));
    let remote = DriveRemote {
        account: ACCOUNT.into(),
        client,
        cache: cache.clone(),
        sessions: Arc::new(store.clone()),
        flagged: Default::default(),
    };
    cache.refresh(ACCOUNT, None, true).await.unwrap();
    assert!(remote.list_subtree("A", None).await.unwrap().entries.is_empty());
    let found = remote.named("A", "late.txt", None).await.unwrap();
    let ids: Vec<_> = found.iter().map(|n| n.info.id.as_str()).collect();
    assert_eq!(vec!["C"], ids);
    remote.take_in("A", "C").await.unwrap().expect("it is there");
    assert!(
        remote.take_in("ROOT", "C").await.unwrap().is_none(),
        "it is elsewhere"
    );
    let listed = remote.list_subtree("A", None).await.unwrap().entries;
    assert_eq!(
        vec!["late.txt"],
        listed.iter().map(|e| &e.key).collect::<Vec<_>>()
    );
    assert_eq!(vec!["A", "ROOT"], remote.folders_above("A").await.unwrap());
    // My Drive's alias is answered with its own ID.
    assert_eq!(vec!["ROOT"], remote.folders_above("root").await.unwrap());
    // And a folder saved as all of My Drive finds what is directly in it.
    let found = remote.named("root", "Sync", None).await.unwrap();
    assert_eq!(vec!["A"], found.iter().map(|n| &n.info.id).collect::<Vec<_>>());
    assert!(remote.take_in("root", "A").await.unwrap().is_some());
}

/// Where an item is, asked by its id: an item in the bin and one that isn't there are answers, and
/// Drive not answering is an error, never "gone".
#[tokio::test]
async fn drive_says_where_an_item_is_by_its_id() {
    let server = MockServer::builder().start().await;
    for (id, more) in [
        ("here", r#""trashed":false,"parents":["DIR"]"#),
        ("binned", r#""trashed":true,"parents":["DIR"]"#),
        ("both", r#""trashed":false,"parents":["ELSEWHERE","DIR"]"#),
        ("shared", r#""trashed":false"#),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/drive/v3/files/{id}")))
            .respond_with(json(format!(
                r#"{{"id":"{id}","name":"{id}","mimeType":"text/plain",{more}}}"#
            )))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/drive/v3/files/refused"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = SharedStore::new(Store::open(dir.path().join("wasl.db")).unwrap());
    let client = Arc::new(DriveClient::with_http(
        DriveClient::http_client_builder().build().unwrap(),
        Arc::new(Tokens),
        DriveClientConfig {
            endpoints: DriveEndpoints {
                base: format!("{}/drive/v3", server.uri()),
                upload: format!("{}/upload/drive/v3", server.uri()),
            },
            ..DriveClientConfig::default()
        },
    ));
    let remote = DriveRemote {
        account: ACCOUNT.into(),
        client: client.clone(),
        cache: Arc::new(DriveNodeCache::new(client, Arc::new(store.clone()))),
        sessions: Arc::new(store.clone()),
        flagged: Default::default(),
    };

    let here = remote.whereabouts("here").await.unwrap();
    assert_eq!(Whereabouts::In(vec!["DIR".into()]), here);
    let both = Whereabouts::In(vec!["ELSEWHERE".into(), "DIR".into()]);
    assert_eq!(both, remote.whereabouts("both").await.unwrap());
    assert_eq!(Whereabouts::Gone, remote.whereabouts("binned").await.unwrap());
    assert_eq!(Whereabouts::Gone, remote.whereabouts("nothing").await.unwrap());
    assert_eq!(
        Whereabouts::In(Vec::new()),
        remote.whereabouts("shared").await.unwrap()
    );
    assert!(remote.whereabouts("refused").await.is_err());
}

/// An encrypted folder at the top of My Drive, saved by its alias, while Drive's items name it by
/// its ID. Listed as empty, every file in it would be deleted on this device.
#[tokio::test]
async fn an_encrypted_my_drive_named_by_its_alias_lists_the_same() {
    use wasl_crypto::v2::{DirId, Placement, VaultKeysV2, names};

    let keys = Arc::new(VaultKeysV2::from_ikm(&[0x42; 32]));
    let top_file = names::encrypt_name(&keys, &DirId::ROOT, "top.txt").unwrap();
    let folder = names::encrypt_name(&keys, &DirId::ROOT, "docs").unwrap();
    let dir_id = DirId::random().unwrap();
    let at = Placement::from_encrypted(&DirId::ROOT, &folder).unwrap();
    let prop = dir_id.to_property(&keys, &at);
    let inner_file = names::encrypt_name(&keys, &dir_id, "inside.txt").unwrap();

    let file = |id: &str, name: &str, parent: &str| {
        format!(
            r#"{{"id":"{id}","name":"{name}","mimeType":"application/octet-stream","parents":["{parent}"],
                "size":"9","md5Checksum":"{id}","modifiedTime":"2026-01-02T03:04:05.000Z","version":"1"}}"#
        )
    };
    let in_root = format!(
        r#"{},{{"id":"DOCS","name":"{folder}","mimeType":"application/vnd.google-apps.folder",
            "parents":["ROOT"],"appProperties":{{"wasl.dir":"{prop}"}},"version":"1"}}"#,
        file("TOP", &top_file, "ROOT")
    );
    let in_docs = file("INSIDE", &inner_file, "DOCS");

    let server = MockServer::builder().start().await;
    let get = |p: &str| Mock::given(method("GET")).and(path(format!("/drive/v3/{p}")));
    for id in ["root", "ROOT"] {
        get(&format!("files/{id}"))
            .respond_with(json(
                r#"{"id":"ROOT","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#.into(),
            ))
            .mount(&server)
            .await;
    }
    get("changes/startPageToken")
        .respond_with(json(r#"{"startPageToken":"1"}"#.into()))
        .mount(&server)
        .await;
    get("changes")
        .respond_with(json(r#"{"newStartPageToken":"1","changes":[]}"#.into()))
        .mount(&server)
        .await;
    // Folder by folder for the first, live listing; anything else is the full read.
    for (id, files) in [("root", &in_root), ("ROOT", &in_root), ("DOCS", &in_docs)] {
        get("files")
            .and(query_param("q", format!("'{id}' in parents and trashed = false")))
            .respond_with(json(format!(r#"{{"files":[{files}]}}"#)))
            .mount(&server)
            .await;
    }
    get("files")
        .respond_with(json(format!(r#"{{"files":[{in_root},{in_docs}]}}"#)))
        .with_priority(9)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    for (i, saved_as) in ["ROOT", "root"].into_iter().enumerate() {
        let store = SharedStore::new(Store::open(dir.path().join(format!("{i}.db"))).unwrap());
        store.lock().set_account_email(ACCOUNT, ACCOUNT).unwrap();
        let client = Arc::new(DriveClient::with_http(
            DriveClient::http_client_builder().build().unwrap(),
            Arc::new(Tokens),
            DriveClientConfig {
                endpoints: DriveEndpoints {
                    base: format!("{}/drive/v3", server.uri()),
                    upload: format!("{}/upload/drive/v3", server.uri()),
                },
                ..DriveClientConfig::default()
            },
        ));
        let cache = Arc::new(DriveNodeCache::new(client.clone(), Arc::new(store.clone())));
        let vault = wasl_engine::VaultV2Remote::new(
            Arc::new(DriveRemote {
                account: ACCOUNT.into(),
                client,
                cache: cache.clone(),
                sessions: Arc::new(store.clone()),
                flagged: Default::default(),
            }),
            keys.clone(),
            dir.path().join("tmp"),
        );
        for from in ["live", "cache"] {
            let listing = vault.list_subtree(saved_as, None).await.unwrap();
            let mut listed: Vec<&str> = listing.entries.iter().map(|e| e.key.as_str()).collect();
            listed.sort_unstable();
            assert_eq!(
                vec!["docs", "docs/inside.txt", "top.txt"],
                listed,
                "{saved_as}, {from}"
            );
            cache.refresh(ACCOUNT, None, false).await.unwrap();
        }
    }
}

/// Id, name, the folders it is in, and its content; none for a folder.
type FakeItem = (
    &'static str,
    &'static str,
    Vec<&'static str>,
    Option<&'static str>,
);

/// A Drive with the items it is given. Answers the crawl, live listings, the change feed, downloads
/// and taking an item out of a folder.
#[derive(Default)]
struct FakeDrive {
    items: Mutex<Vec<FakeItem>>,
    changed: Mutex<Vec<&'static str>>,
}

impl FakeDrive {
    fn item(&self, id: &str) -> Option<String> {
        let items = self.items.lock().unwrap();
        let (id, name, folders, content) = items.iter().find(|i| i.0 == id)?;
        let more = content.map_or(
            r#""mimeType":"application/vnd.google-apps.folder""#.to_owned(),
            |c| {
                let md5 = md5(c);
                format!(
                    r#""mimeType":"text/plain","size":"{}","md5Checksum":"{md5}""#,
                    c.len()
                )
            },
        );
        Some(format!(
            r#"{{"id":"{id}","name":"{name}","parents":{folders:?},"modifiedTime":"2020-01-02T03:04:05.000Z","version":"3",{more}}}"#
        ))
    }

    /// Puts the item in these folders and says so in the change feed.
    fn now_in(&self, id: &'static str, folders: &[&'static str]) {
        let mut items = self.items.lock().unwrap();
        items.iter_mut().find(|i| i.0 == id).unwrap().2 = folders.to_vec();
        self.changed.lock().unwrap().push(id);
    }

    fn answer(&self, req: &Request) -> ResponseTemplate {
        let query = |k: &str| req.url.query_pairs().find(|q| q.0 == k).map(|q| q.1.into_owned());
        let what = req.url.path().strip_prefix("/drive/v3/").unwrap();
        match what {
            "changes/startPageToken" => json(r#"{"startPageToken":"100"}"#.into()),
            "changes" => {
                let changed: Vec<String> = std::mem::take(&mut *self.changed.lock().unwrap())
                    .iter()
                    .map(|id| format!(r#"{{"fileId":"{id}","file":{}}}"#, self.item(id).unwrap()))
                    .collect();
                json(format!(
                    r#"{{"newStartPageToken":"100","changes":[{}]}}"#,
                    changed.join(",")
                ))
            }
            "files" => {
                let q = query("q").unwrap();
                let folder = q.strip_prefix('\'').and_then(|q| q.split('\'').next());
                let ids: Vec<&str> = self
                    .items
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|i| folder.is_none_or(|f| i.2.contains(&f)))
                    .map(|i| i.0)
                    .collect();
                let files: Vec<String> = ids.iter().map(|id| self.item(id).unwrap()).collect();
                json(format!(r#"{{"files":[{}]}}"#, files.join(",")))
            }
            "files/root" => json(
                r#"{"id":"ROOT","name":"My Drive","mimeType":"application/vnd.google-apps.folder"}"#.into(),
            ),
            file => {
                let id = file.strip_prefix("files/").unwrap();
                match self.item(id) {
                    None => ResponseTemplate::new(404),
                    Some(_) if query("alt").is_some() => {
                        let items = self.items.lock().unwrap();
                        let content = items.iter().find(|i| i.0 == id).unwrap().3.unwrap();
                        ResponseTemplate::new(200).set_body_bytes(content.as_bytes().to_vec())
                    }
                    Some(i) => json(i),
                }
            }
        }
    }
}

/// The engine over `server`, with the pair `p` between `root` and the Drive folder A.
fn engine_on(store: &SharedStore, server: &MockServer, dir: &std::path::Path) -> (Engine, Arc<DriveRemote>) {
    let client = Arc::new(DriveClient::with_http(
        DriveClient::http_client_builder().build().unwrap(),
        Arc::new(Tokens),
        DriveClientConfig {
            endpoints: DriveEndpoints {
                base: format!("{}/drive/v3", server.uri()),
                upload: format!("{}/upload/drive/v3", server.uri()),
            },
            ..DriveClientConfig::default()
        },
    ));
    let remote = Arc::new(DriveRemote {
        account: ACCOUNT.into(),
        client: client.clone(),
        cache: Arc::new(DriveNodeCache::new(client, Arc::new(store.clone()))),
        sessions: Arc::new(store.clone()),
        flagged: Default::default(),
    });
    let env = Arc::new(Env {
        root: dir.join("pair"),
        bin: dir.join("bin"),
        remote: remote.clone(),
    });
    let config = EngineConfig::default();
    let engine = Engine::new(store.clone(), env, Arc::new(SystemClock), config, None);
    (engine, remote)
}

/// Old items on Drive can be in several folders. A cache written before all of them were kept knows
/// the first one only: such a file, and what is in such a folder, stays here all the same, and Drive
/// isn't read from the start again for it. From then on the change feed says when it leaves the
/// folder and when it is back.
#[tokio::test]
async fn an_item_in_several_folders_stays_after_an_upgrade_and_follows_the_change_feed() {
    let drive = Arc::new(FakeDrive::default());
    drive.items.lock().unwrap().extend([
        ("A", "Sync", vec!["ROOT"], None),
        ("E", "Elsewhere", vec!["ROOT"], None),
        ("K1", "keep1.txt", vec!["A"], Some("keep 1")),
        ("K2", "keep2.txt", vec!["A"], Some("keep 2")),
        ("K3", "keep3.txt", vec!["A"], Some("keep 3")),
        ("B", "both.txt", vec!["E", "A"], Some("in both")),
        ("D", "shared", vec!["E", "A"], None),
        ("F", "inside.txt", vec!["D"], Some("inside")),
    ]);
    let server = MockServer::builder().start().await;
    let answers = drive.clone();
    Mock::given(method("GET"))
        .respond_with(move |req: &Request| answers.answer(req))
        .mount(&server)
        .await;
    // How often Drive was read from the start, and asked about B itself.
    let asked = async || {
        let all = server.received_requests().await.unwrap();
        let crawls = all.iter().filter(|r| {
            let mut q = r.url.query_pairs();
            r.url.path() == "/drive/v3/files" && q.any(|(k, v)| k == "q" && v == "trashed = false")
        });
        let about = all.iter().filter(|r| r.url.path() == "/drive/v3/files/B");
        (crawls.count(), about.count())
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("pair");
    std::fs::create_dir_all(&root).unwrap();
    let here =
        || ["both.txt", "shared/inside.txt", "keep1.txt"].map(|f| std::fs::read_to_string(root.join(f)).ok());
    let all = ["in both", "inside", "keep 1"].map(|s| Some(s.to_owned()));

    // The version before: the first listing is live and shows every item, the crawl fills the cache.
    let old = dir.path().join("old.db");
    {
        let store = SharedStore::new(Store::open(dir.path().join("first.db")).unwrap());
        let mut pair = Pair::new("p", "Sync", root.to_str().unwrap());
        pair.account_id = Some(ACCOUNT.into());
        pair.drive_folder_id = Some("A".into());
        pair.conditions = Conditions::none();
        store.lock().create_pair(&pair).unwrap();
        let (engine, remote) = engine_on(&store, &server, dir.path());
        let run = engine.sync("p", Trigger::Manual).await;
        assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
        assert_eq!(all, here());
        remote.cache.refresh(ACCOUNT, None, false).await.unwrap();
        assert!(!store.lock().drive_nodes(ACCOUNT).unwrap().is_empty());
        let conn = rusqlite::Connection::open(dir.path().join("first.db")).unwrap();
        conn.execute("VACUUM INTO ?1", [old.to_str().unwrap()]).unwrap();
    }
    {
        let conn = rusqlite::Connection::open(&old).unwrap();
        // Refused when the column isn't there.
        let _ = conn.execute("ALTER TABLE drive_nodes DROP COLUMN other_parents_json", []);
        conn.execute_batch(
            "ALTER TABLE conflicts DROP COLUMN between_devices; ALTER TABLE conflicts DROP COLUMN other_device;
             ALTER TABLE conflicts DROP COLUMN both_here; ALTER TABLE conflicts DROP COLUMN awaited;
             DROP INDEX device_index_asked; ALTER TABLE device_index DROP COLUMN asked;
             DROP TABLE removed_pairs; DROP TABLE device_holds; DROP TABLE device_held; ALTER TABLE blocked_plans DROP COLUMN stop_id;
             ALTER TABLE run_events DROP COLUMN from_device; ALTER TABLE run_events DROP COLUMN moved_from;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 18).unwrap();
    }

    let store = SharedStore::new(Store::open(&old).unwrap());
    let (engine, _) = engine_on(&store, &server, dir.path());
    let sync = async || {
        let run = engine.sync("p", Trigger::Manual).await;
        assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    };
    let (crawls, about) = asked().await;
    sync().await;
    assert_eq!(all, here());
    assert_eq!((crawls, about + 1), asked().await);
    // Drive's answer is in the cache: the listing has them, and nothing is asked again.
    sync().await;
    assert_eq!(all, here());
    assert_eq!((crawls, about + 1), asked().await);

    drive.now_in("B", &["E"]);
    drive.now_in("D", &["E"]);
    sync().await;
    assert_eq!([None, None, all[2].clone()], here());
    drive.now_in("B", &["E", "A"]);
    drive.now_in("D", &["E", "A"]);
    sync().await;
    assert_eq!(all, here());
    assert_eq!(crawls, asked().await.0);
}

/// The first listing is read live, the later ones come from the cache. Both have an item in each of
/// its folders with all that is inside it, and neither loops when folders are inside each other.
#[tokio::test]
async fn a_live_and_a_cached_listing_have_an_item_in_each_of_its_folders() {
    let drive = Arc::new(FakeDrive::default());
    drive.items.lock().unwrap().extend([
        ("A", "Sync", vec!["ROOT"], None),
        ("E", "Elsewhere", vec!["ROOT"], None),
        ("1", "one", vec!["A", "L"], None),
        ("2", "two", vec!["A"], None),
        ("L", "loop", vec!["1"], None),
        ("X", "x.txt", vec!["E", "1", "2"], Some("x")),
        ("D", "D", vec!["E", "1", "2"], None),
        ("F", "f.txt", vec!["D"], Some("f")),
    ]);
    let server = MockServer::builder().start().await;
    let answers = drive.clone();
    Mock::given(method("GET"))
        .respond_with(move |req: &Request| answers.answer(req))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = SharedStore::new(Store::open(dir.path().join("wasl.db")).unwrap());
    store.lock().set_account_email(ACCOUNT, ACCOUNT).unwrap();
    let (_, remote) = engine_on(&store, &server, dir.path());
    let keys = async || {
        let listed = remote.list_subtree("A", None).await.unwrap();
        assert!(listed.duplicates.is_empty());
        let mut keys: Vec<String> = listed.entries.into_iter().map(|e| e.key).collect();
        keys.sort();
        keys
    };
    let all = vec![
        "one",
        "one/D",
        "one/D/f.txt",
        "one/loop",
        "one/loop/one",
        "one/x.txt",
        "two",
        "two/D",
        "two/D/f.txt",
        "two/x.txt",
    ];
    assert_eq!(all, keys().await, "live");
    remote.cache.refresh(ACCOUNT, None, false).await.unwrap();
    let live = server.received_requests().await.unwrap().len();
    assert_eq!(all, keys().await, "from the cache");
    let after = server.received_requests().await.unwrap();
    assert!(after[live..].iter().all(|r| r.url.path() == "/drive/v3/changes"));

    // What is above a folder is above each of its folders.
    let mut above = remote.folders_above("D").await.unwrap();
    assert_eq!("D", above[0]);
    above.sort();
    assert_eq!(vec!["1", "2", "A", "D", "E", "L", "ROOT"], above);

    // Taken out of one folder, the item stays in its others; in its only one, nothing is done.
    let answers = drive.clone();
    Mock::given(method("PATCH"))
        .and(path("/drive/v3/files/X"))
        .and(query_param("removeParents", "1"))
        .respond_with(move |_: &Request| {
            answers.now_in("X", &["E", "2"]);
            json(answers.item("X").unwrap())
        })
        .expect(1)
        .mount(&server)
        .await;
    assert!(remote.leave_folder("X", "1").await.unwrap());
    // It is out already, as when another device was quicker: no second request.
    assert!(remote.leave_folder("X", "1").await.unwrap());
    assert!(!remote.leave_folder("F", "D").await.unwrap());
    let left: Vec<&str> = all.into_iter().filter(|k| *k != "one/x.txt").collect();
    assert_eq!(left, keys().await);
}
