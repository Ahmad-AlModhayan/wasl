//! The previous release next to this one (wasl#27): a `wasld` built from the ref named in
//! `engine/PREVIOUS_RELEASE` runs as a real second daemon beside the `wasld` of this tree. They pair
//! with an invitation, sync a folder both ways, and one removes the other, with each version in each
//! role. The previous release's `wasl` command line also talks to this tree's daemon.
//!
//! The tests drive both daemons through the IPC API of this tree, so they also show that this
//! tree's clients can talk to the previous daemon.
//!
//! Needs the previous release built: `engine/scripts/mixed-version-test.sh` builds it and runs
//! this test. By hand, set `WASL_PREVIOUS_WASLD` and `WASL_PREVIOUS_WASL` to the two binaries
//! (`engine/scripts/build-previous-release.sh` prints them). With either one missing the tests
//! fail and say so; they never skip.
//!
//! If the current protocol range is narrowed on purpose so that the previous release is out of it,
//! pairing is refused (the "needs update" reason, `QuicError::NeedsUpdate`) and these tests fail.
//! That is the signal: change `engine/PREVIOUS_RELEASE`, or make the narrowing deliberate by
//! changing the tests to expect the refusal.

mod support;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use support::{
    CURRENT, Device, PAIR_ID, eventually, expect_file, expect_file_with, id_of, pair, share_folder,
};
use support::{asks, folder_id, has, how_many, remove_many, share_many, some_rounds};
use wasl_core::{Reach, Route};
use wasl_ipc::{Behind, ClientError, Request};
use wasl_proto::{FindBy, Lang};
use wasl_store::Pair;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PREVIOUS_WASLD: &str = "WASL_PREVIOUS_WASLD";
const PREVIOUS_WASL: &str = "WASL_PREVIOUS_WASL";
const HOW: &str = "Run engine/scripts/mixed-version-test.sh: it builds the release named in \
    engine/PREVIOUS_RELEASE and runs this test. This test never skips.";

/// The binary the previous release's daemon (or command line) was built into.
fn previous(var: &str) -> String {
    let path = std::env::var(var).unwrap_or_else(|_| panic!("{var} is not set. {HOW}"));
    assert!(
        PathBuf::from(&path).is_file(),
        "{var} names {path}, which is not a file. {HOW}"
    );
    path
}

/// One device from the previous release and one from this tree, named `old` and `new`.
async fn mixed() -> (tempfile::TempDir, Device, Device) {
    let wasld = previous(PREVIOUS_WASLD);
    let root = tempfile::tempdir().unwrap();
    let old = Device::start(&wasld, root.path(), "Old").await;
    let new = Device::start(CURRENT, root.path(), "New").await;
    (root, old, new)
}

/// `a` makes the invitation and `b` joins: the same four words on both, a shared folder that
/// syncs creates, edits and deletes in both directions, and `a` removing `b` ends its changes.
async fn pair_sync_both_ways_and_remove(a: &Device, b: &Device) {
    let (wa, wb) = pair(a, b).await;
    assert_eq!(4, wa.len(), "{wa:?}");
    assert_eq!(wa, wb, "both screens show the same words");
    for (d, other) in [(a, &b.name), (b, &a.name)] {
        let devices = d.client().await.devices().await.unwrap().devices;
        let names: Vec<_> = devices.iter().map(|x| x.name.as_str()).collect();
        assert!(
            names.contains(&other.as_str()),
            "{} lists {other}: {names:?}",
            d.name
        );
    }

    share_folder(a, b).await;
    let both = [a, b];
    std::fs::write(a.path("from-a.txt"), "one").unwrap();
    expect_file(b, &both, "from-a.txt", Some("one")).await;
    std::fs::write(b.path("from-b.txt"), "two").unwrap();
    expect_file(a, &both, "from-b.txt", Some("two")).await;

    std::fs::write(a.path("from-a.txt"), "one, edited").unwrap();
    expect_file(b, &both, "from-a.txt", Some("one, edited")).await;
    std::fs::write(b.path("from-b.txt"), "two, edited").unwrap();
    expect_file(a, &both, "from-b.txt", Some("two, edited")).await;

    // Emptying the folder is a question of its own.
    std::fs::write(a.path("stays.txt"), "stays").unwrap();
    expect_file(b, &both, "stays.txt", Some("stays")).await;
    std::fs::remove_file(a.path("from-a.txt")).unwrap();
    expect_file(b, &both, "from-a.txt", None).await;
    std::fs::remove_file(b.path("from-b.txt")).unwrap();
    expect_file(a, &both, "from-b.txt", None).await;

    // One removes the other: it leaves the list, and a later change no longer reaches it.
    let idb = id_of(b).await;
    let ca = a.client().await;
    ca.remove_device(&idb).await.unwrap();
    let devices = ca.devices().await.unwrap().devices;
    assert!(
        devices.iter().all(|d| d.id != idb),
        "{} still lists {}: {devices:?}",
        a.name,
        b.name
    );
    std::fs::write(a.path("after.txt"), "y").unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < until {
        a.sync_now().await;
        b.sync_now().await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert!(
        !b.path("after.txt").exists(),
        "{} got a change after {} removed it",
        b.name,
        a.name
    );
}

/// The previous release makes the invitation and this tree joins it, then the previous release's
/// daemon shares the folder.
#[tokio::test(flavor = "multi_thread")]
async fn the_previous_release_invites_this_one_pairs_syncs_both_ways_and_removes_it() {
    let (_root, old, new) = mixed().await;
    pair_sync_both_ways_and_remove(&old, &new).await;
}

/// This tree makes the invitation and the previous release joins it, then this tree's daemon
/// shares the folder.
#[tokio::test(flavor = "multi_thread")]
async fn this_release_invites_the_previous_one_pairs_syncs_both_ways_and_removes_it() {
    let (_root, old, new) = mixed().await;
    pair_sync_both_ways_and_remove(&new, &old).await;
}

/// `a` offers the folder. `b` syncs a while, removes its pair and accepts the same share again on
/// another folder: what is there reaches `a`, although `a` has read further in the old pair.
async fn accept_the_same_share_again(a: &Device, b: &Device) {
    pair(a, b).await;
    share_folder(a, b).await;
    let both = [a, b];
    for n in 1..=8 {
        let text = format!("edit {n}");
        std::fs::write(b.path("notes.txt"), &text).unwrap();
        expect_file(a, &both, "notes.txt", Some(&text)).await;
    }

    let (ca, cb) = (a.client().await, b.client().await);
    let ida = id_of(a).await;
    let share = ca.share_pair(PAIR_ID, None).await.unwrap(); // the code it has
    let old = cb.status().await.unwrap().pairs.remove(0).pair;
    cb.delete_pair(&old.id).await.unwrap();
    let second = b.folder.with_file_name(format!("{} second", b.name));
    std::fs::create_dir(&second).unwrap();
    std::fs::write(second.join("new.txt"), "new here").unwrap();
    let again = eventually("the share to be accepted again", &both, || async {
        cb.accept_offer(&share, &ida, &second.display().to_string(), None)
            .await
            .ok()
    })
    .await;
    cb.sync(&again.id, wasl_engine::Trigger::Preview).await.unwrap();
    expect_file(a, &both, "new.txt", Some("new here")).await;
}

/// This tree's daemon accepts again, and the previous release reads its new folder from the start.
#[tokio::test(flavor = "multi_thread")]
async fn the_previous_release_gets_the_files_of_a_share_this_one_accepts_again() {
    let (_root, old, new) = mixed().await;
    accept_the_same_share_again(&old, &new).await;
}

/// The previous release's daemon accepts again and counts from zero, and this tree notices.
#[tokio::test(flavor = "multi_thread")]
async fn this_release_gets_the_files_of_a_share_the_previous_one_accepts_again() {
    let (_root, old, new) = mixed().await;
    accept_the_same_share_again(&new, &old).await;
}

/// Drive is added on this tree's device to a folder it shares with the previous release: the other
/// device keeps syncing with it, before and after, while the Drive side waits.
#[tokio::test(flavor = "multi_thread")]
async fn the_previous_release_keeps_syncing_a_folder_drive_is_added_to() {
    const ME: &str = "me@example.com";
    let json = |body: &str| ResponseTemplate::new(200).set_body_raw(body.to_owned(), "application/json");
    let google = MockServer::start().await;
    for (verb, at, body) in [
        ("POST", "/token", r#"{"access_token":"t","expires_in":3600}"#),
        (
            "GET",
            "/drive/v3/files/A",
            r#"{"id":"A","name":"Sync","mimeType":"application/vnd.google-apps.folder"}"#,
        ),
        ("GET", "/drive/v3/files", r#"{"files":[]}"#),
    ] {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(json(body))
            .mount(&google)
            .await;
    }
    let root = tempfile::tempdir().unwrap();
    let data = wasl_ipc::Paths::at(root.path().join("New/home")).data;
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("miqyas-secrets.json"),
        format!(r#"{{"{ME}":"refresh"}}"#),
    )
    .unwrap();
    let old = Device::start(&previous(PREVIOUS_WASLD), root.path(), "Old").await;
    let new = Device::start_with_drive(CURRENT, root.path(), "New", Some(google.uri())).await;

    pair(&new, &old).await;
    share_folder(&new, &old).await;
    std::fs::write(new.path("before.txt"), "before").unwrap();
    expect_file(&old, &[&new, &old], "before.txt", Some("before")).await;
    let added = eventually("Drive to be added between two syncs", &[&new, &old], || async {
        let request = wasl_ipc::Request::AddDrive {
            id: PAIR_ID.into(),
            account: ME.into(),
            folder_id: Some("A".into()),
            drive_id: None,
            remote_path: "My Drive/Sync".into(),
            create: false,
            lang: None,
        };
        match new.client().await.call::<Pair>(request).await {
            Ok(p) => Some(p),
            Err(e) if e.to_string().contains("syncing") => None,
            Err(e) => panic!("{e:?}"),
        }
    })
    .await;
    assert_eq!(Route::DriveAndDevices, added.route);

    std::fs::write(new.path("from-new.txt"), "new").unwrap();
    std::fs::write(old.path("from-old.txt"), "old").unwrap();
    expect_file(&old, &[&new, &old], "from-new.txt", Some("new")).await;
    expect_file(&new, &[&new, &old], "from-old.txt", Some("old")).await;
    let p = new.client().await.status().await.unwrap().pairs.remove(0).pair;
    assert!(
        p.status.hold_for_preview && p.status.drive_waits,
        "{:?}",
        p.status
    );
    let sent = google.received_requests().await.unwrap();
    // (The devices' own news may go to the account by now; that is no file of the folder.)
    let names = ["before.txt", "from-new.txt", "from-old.txt"];
    assert!(
        sent.iter()
            .all(|r| !names.iter().any(|n| String::from_utf8_lossy(&r.body).contains(n))),
        "no file goes to Drive before its preview"
    );
}

/// `a` shares a folder with all its devices, then `b` is added: how many times `b` is offered it.
/// With `name`, `a`'s app also names `b` on the folder, as apps do for a daemon that doesn't offer
/// such a folder by itself.
async fn offers_of_a_folder_for_all_devices(a: &Device, b: &Device, name: bool) -> usize {
    let mut p = Pair::new(PAIR_ID, "Everyone's", &a.folder.display().to_string());
    p.route = Route::Devices;
    p.reach = Reach::Lan;
    let (ca, cb) = (a.client().await, b.client().await);
    ca.create_pair(p).await.unwrap();
    let share = ca.share_pair(PAIR_ID, None).await.unwrap();
    pair(a, b).await;
    if name {
        ca.share_with(PAIR_ID, true, vec![id_of(b).await]).await.unwrap();
    }
    eventually("the offer to reach the device added later", &[a, b], || async {
        let offers = cb.offers().await.ok()?;
        let of_it = offers.iter().filter(|o| o.share == share).count();
        (of_it > 0).then_some(of_it)
    })
    .await
}

/// A device on the previous release that is added later is offered this tree's folders for all
/// devices, with no app naming it.
#[tokio::test(flavor = "multi_thread")]
async fn the_previous_release_added_later_is_offered_a_folder_for_all_devices() {
    let (_root, old, new) = mixed().await;
    assert_eq!(1, offers_of_a_folder_for_all_devices(&new, &old, false).await);
}

/// The previous release offers only what names a device, so its app names it: that keeps working.
#[tokio::test(flavor = "multi_thread")]
async fn this_release_is_offered_a_folder_the_previous_one_names_it_on() {
    let (_root, old, new) = mixed().await;
    assert_eq!(1, offers_of_a_folder_for_all_devices(&old, &new, true).await);
}

/// An offer of a folder that also syncs with Drive crosses both ways between this release and the
/// one before, which knows nothing of that part of it, and is accepted. Nothing is said about
/// Drive for one from the release before.
#[tokio::test(flavor = "multi_thread")]
async fn an_offer_of_a_folder_with_drive_is_accepted_across_releases() {
    let (_root, old, mut new) = mixed().await;
    for d in [&old, &new] {
        let mut p = Pair::new(&d.name, "Both ways", &d.folder.display().to_string());
        p.route = Route::Devices;
        p.reach = Reach::Lan;
        d.client().await.create_pair(p).await.unwrap();
    }
    // No account is signed in here, so the service makes no folder with Drive itself.
    new.stop();
    wasl_store::Store::open(new.home.join("wasl.db"))
        .unwrap()
        .set_pair_route(&new.name, Route::DriveAndDevices)
        .unwrap();
    new.restart().await;
    pair(&old, &new).await;
    for (from, to) in [(&new, &old), (&old, &new)] {
        let (cf, ct) = (from.client().await, to.client().await);
        let id = from.name.clone();
        let drive_too = id == new.name;
        let share = cf.share_pair(&id, None).await.unwrap();
        cf.share_with(&id, false, vec![id_of(to).await]).await.unwrap();
        let offer = eventually("the offer to arrive", &[from, to], || async {
            let offers = ct.offers().await.ok()?;
            offers.into_iter().find(|o| o.share == share)
        })
        .await;
        assert!(
            !offer.with_drive,
            "the release before doesn't say, or doesn't pass it on"
        );
        let here = to.folder.with_file_name("taken");
        let made = ct
            .accept_offer(&share, &offer.from_device, &here.to_string_lossy(), None)
            .await
            .unwrap();
        assert_eq!(Route::Devices, made.route);
        let sharing = ct.sharing(&made.id).await.unwrap().unwrap();
        assert_eq!(None, sharing.drive_kept_by);
        let there = cf
            .pairs()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.id == id)
            .unwrap();
        assert_eq!(drive_too, there.route == Route::DriveAndDevices);
        cf.delete_pair(&id).await.unwrap();
        ct.delete_pair(&made.id).await.unwrap();
    }
}

/// A previous release's daemon that can't read the requests that watch and stop a preview isn't
/// sent them, and the preview asked on the same connection is answered. From the release that has
/// them on, it answers them.
#[tokio::test(flavor = "multi_thread")]
async fn the_previous_releases_daemon_is_not_asked_what_it_cannot_read() {
    let wasld = previous(PREVIOUS_WASLD);
    let root = tempfile::tempdir().unwrap();
    let old = Device::start(&wasld, root.path(), "Old").await;
    let mut p = Pair::new("watched", "Watched", &old.folder.display().to_string());
    p.route = Route::Devices;
    p.reach = Reach::Lan;
    let client = old.client().await;
    client.create_pair(p).await.unwrap();

    let id = || "watched".to_owned();
    let lang = Lang::En;
    let mut chosen = Pair::new("chosen", "Chosen", &old.folder.display().to_string());
    chosen.route = Route::Devices;
    chosen.reach = Reach::Lan;
    chosen.find_by = FindBy::HomeNetwork;
    // Every request the release before can't read, and those it would do without what was asked.
    let asked = [
        Request::PatchPair {
            id: id(),
            changes: serde_json::json!({"name": "Renamed"}),
            lang: None,
        },
        Request::PreviewProgress { id: id() },
        Request::CancelPreview { id: id() },
        Request::EmptyBinExpecting {
            expected: 0,
            shown: None,
        },
        Request::SuggestedFolders,
        Request::SyncthingFolder {
            folder: old.folder.display().to_string(),
            lang: None,
        },
        Request::SpeedLimits,
        Request::SetSpeedLimits {
            limits: Default::default(),
        },
        Request::DeviceName,
        Request::SetDeviceName { name: "Old".into() },
        Request::DevicePort { lang },
        Request::SetDevicePort { port: None, lang },
        Request::LookForDevices,
        Request::SharePairWith {
            id: id(),
            share: None,
            all: true,
            devices: Vec::new(),
        },
        Request::Diagnostics,
        Request::UpdatePair {
            pair: Pair { id: id(), ..chosen }.into(),
            lang: None,
        },
        Request::InviteDevice {
            find_by: FindBy::HomeNetwork,
        },
        Request::SetSetting {
            key: "bin_retention_days".into(),
            value: "365".into(),
        },
    ];
    let mut wrong = Vec::new();
    for request in asked {
        let what = format!("{request:?}");
        let answer = client.call::<serde_json::Value>(request);
        match tokio::time::timeout(Duration::from_secs(20), answer).await {
            Ok(Ok(_)) if client.protocol >= 2 => {}
            Ok(Err(ClientError::NeedsUpdate { behind: Behind::Peer })) if client.protocol < 2 => {}
            other => wrong.push(format!("{what}: {other:?}")),
        }
    }
    assert!(
        wrong.is_empty(),
        "protocol {}:\n{}\n{}",
        client.protocol,
        wrong.join("\n"),
        old.logs()
    );
    // Whatever it answers, it is the daemon's answer, not a lost connection.
    let preview = client.preview("watched").await;
    assert!(
        matches!(preview, Ok(_) | Err(ClientError::Remote(_))),
        "{preview:?}\n{}",
        old.logs()
    );
    client.pairs().await.unwrap();
}

/// The previous release's command line connects to this tree's daemon and lists its pairs.
#[tokio::test(flavor = "multi_thread")]
async fn the_previous_releases_command_line_lists_the_pairs_of_this_daemon() {
    let wasl = previous(PREVIOUS_WASL);
    let root = tempfile::tempdir().unwrap();
    let new = Device::start(CURRENT, root.path(), "New").await;
    let mut p = Pair::new(
        "cli-pair",
        "Listed by the old CLI",
        &new.folder.display().to_string(),
    );
    p.route = Route::Devices;
    p.reach = Reach::Lan;
    new.client().await.create_pair(p).await.unwrap();

    let run = |args: &'static [&'static str]| {
        let (wasl, home) = (wasl.clone(), new.home.clone());
        tokio::task::spawn_blocking(move || {
            Command::new(wasl)
                .args(args)
                .env("WASL_HOME", home)
                .env("WASL_LANG", "en")
                .env("NO_COLOR", "1")
                .output()
                .unwrap()
        })
    };
    for args in [
        &["pair", "list"][..],
        &["pair", "list", "--json"][..],
        &["status"][..],
    ] {
        let out = run(args).await.unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.status.success(),
            "the previous `wasl {}` failed ({}) against this daemon:\n{stdout}\n{stderr}\n{}",
            args.join(" "),
            out.status,
            new.logs()
        );
        assert!(
            stdout.contains("Listed by the old CLI") || stdout.contains("cli-pair"),
            "the previous `wasl {}` does not list the pair:\n{stdout}\n{stderr}",
            args.join(" ")
        );
    }
}

/// Every run these devices have in their history, once there was no new one for five seconds.
async fn runs_until_quiet(all: &[&Device]) -> usize {
    let begin = std::time::Instant::now();
    let (mut n, mut since) = (0, std::time::Instant::now());
    while since.elapsed() < Duration::from_secs(5) {
        assert!(
            begin.elapsed() < Duration::from_secs(50),
            "still running: {n} runs"
        );
        let mut now = 0;
        for d in all {
            now += d.client().await.runs(None, 1000).await.unwrap().len();
        }
        if now != n {
            (n, since) = (now, std::time::Instant::now());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    n
}

async fn listen_of(d: &Device) -> String {
    let info = d.client().await.devices().await.unwrap();
    info.listen.expect("it listens")
}

/// Three devices, one of them on the previous release. A change made while one is away reaches it
/// once it is back, with nobody asking for a sync, whichever release it runs. Then all three stop.
#[tokio::test(flavor = "multi_thread")]
async fn what_changed_while_one_of_three_was_away_comes_and_then_all_are_quiet() {
    let (root, mut old, mut new) = mixed().await;
    let third = Device::start(CURRENT, root.path(), "Third").await;
    pair(&new, &old).await;
    pair(&new, &third).await;
    share_folder(&new, &old).await;
    let (cn, co, ct) = (new.client().await, old.client().await, third.client().await);
    let (id_new, id_old, id_third) = (id_of(&new).await, id_of(&old).await, id_of(&third).await);
    eventually(
        "the first two to know the third",
        &[&new, &old, &third],
        || async {
            let known = co.devices().await.ok()?.devices;
            known.iter().any(|d| d.id == id_third).then_some(())
        },
    )
    .await;
    co.connect_device(&listen_of(&third).await).await.unwrap();
    ct.connect_device(&listen_of(&old).await).await.unwrap();
    let share = cn.share_pair(PAIR_ID, None).await.unwrap();
    cn.share_with(PAIR_ID, false, vec![id_old.clone(), id_third.clone()])
        .await
        .unwrap();
    let folder = third.folder.display().to_string();
    let p = eventually("the third to accept", &[&new, &third], || async {
        ct.accept_offer(&share, &id_new, &folder, None).await.ok()
    })
    .await;
    ct.share_with(&p.id, false, vec![id_new.clone(), id_old.clone()])
        .await
        .unwrap();
    let theirs = co.status().await.unwrap().pairs.remove(0).pair.id;
    co.share_with(&theirs, false, vec![id_new, id_third])
        .await
        .unwrap();
    ct.sync(&p.id, wasl_engine::Trigger::Preview).await.unwrap();
    std::fs::write(new.path("first.txt"), "x").unwrap();
    for d in [&old, &third] {
        expect_file(d, &[&new, &old, &third], "first.txt", Some("x")).await;
    }
    drop((cn, co, ct));
    let mut before = runs_until_quiet(&[&new, &old, &third]).await;

    for (away_is_old, away_dials_first) in [(true, true), (true, false), (false, true), (false, false)] {
        let (away, here) = if away_is_old {
            (&mut old, &new)
        } else {
            (&mut new, &old)
        };
        let first = if away_dials_first { "it" } else { "the other" };
        let name = format!("while {} was away, {first} dials first.txt", away.name);
        away.stop();
        std::fs::write(here.path(&name), "x").unwrap();
        expect_file_with(&third, &[here, &third], &name, Some("x"), false).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        away.restart().await;
        let back = std::time::Instant::now();
        // Loopback has no discovery, and its addresses are not dialed again after a restart.
        let listens = [listen_of(away).await, listen_of(here).await];
        let (ca, ch) = (away.client().await, here.client().await);
        if away_dials_first {
            ca.connect_device(&listens[1]).await.unwrap();
            ch.connect_device(&listens[0]).await.unwrap();
        } else {
            ch.connect_device(&listens[0]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            ca.connect_device(&listens[1]).await.unwrap();
        }
        expect_file_with(away, &[&third], &name, Some("x"), false).await;
        let after = back.elapsed();
        println!("{name}: after {} ms", after.as_millis());
        // Any service that has just started runs its folders once after about 7 seconds, and that
        // brings the change in the other three cases: 0.5.0 tells only who is connected as it
        // changes, and forgets what it is told before it has a connection of its own.
        if away_is_old && away_dials_first {
            assert!(after < Duration::from_secs(5), "told as it connects: {after:?}");
        }
        let third_listens = listen_of(&third).await;
        ca.connect_device(&third_listens).await.unwrap();
        third.client().await.connect_device(&listens[0]).await.unwrap();
        let runs = runs_until_quiet(&[&new, &old, &third]).await;
        println!("{} runs until quiet", runs - before);
        assert!(runs - before <= 20, "{} runs for one file", runs - before);
        before = runs;
    }
}

/// The previous release tells nobody that many deletions were asked about: this one asks where they
/// arrive. What this one's person agreed to, the previous release carries out as it always did.
#[tokio::test(flavor = "multi_thread")]
async fn many_deletions_with_the_previous_release_are_asked_about_on_this_one() {
    let (_root, old, new) = mixed().await;
    let both = [&old, &new];
    share_many(&old, &new, 204).await;
    remove_many(&old, 170).await;
    asks(&new, &both, 170).await;
    some_rounds(&both).await;
    assert_eq!(204, how_many(&new));
    // Its files win again, there too.
    let c = new.client().await;
    let id = &folder_id(&new).await;
    assert_eq!(170, c.restore_deletions(id).await.unwrap());
    has(&old, &both, 204).await;
    assert_eq!(204, how_many(&new));

    remove_many(&old, 170).await;
    asks(&new, &both, 170).await;
    c.approve_once(id).await.unwrap();
    has(&new, &both, 34).await;

    std::fs::write(new.path("stays.txt"), "stays").unwrap();
    expect_file(&old, &both, "stays.txt", Some("stays")).await;
    for i in 170..204 {
        std::fs::remove_file(new.path(&format!("many-{i}.txt"))).unwrap();
    }
    asks(&new, &both, 34).await;
    some_rounds(&both).await;
    assert_eq!(34, how_many(&old), "it hears nothing before the answer");
    c.approve_once(id).await.unwrap();
    has(&old, &both, 0).await;
}

/// The previous release says nothing at the end of a transfer, so what it has shows in its own index:
/// this one still says "sending" and "up to date" at the right time, and shows what it gets.
#[tokio::test(flavor = "multi_thread")]
async fn progress_and_up_to_date_hold_with_the_previous_release() {
    use wasl_proto::FolderState::{Synced, Syncing};
    let (_root, old, new) = mixed().await;
    pair(&new, &old).await;
    share_folder(&new, &old).await;
    let all = [&old, &new];
    let c = new.client().await;
    let body = |seed: u32| -> Vec<u8> {
        let mut x = seed | 1;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        };
        (0..2 << 20).map(|_| next()).collect()
    };
    for (key, from, to, name) in [
        ("speed_limit_up", &new, &old, "to-old.bin"),
        ("speed_limit_down", &old, &new, "to-new.bin"),
    ] {
        c.set_setting(key, "524288").await.unwrap();
        std::fs::write(from.path(name), body(name.bytes().map(u32::from).sum())).unwrap();
        let (mut sending, mut fetching) = (0, 0);
        for _ in 0..300 {
            let now = c.status().await.unwrap().pairs.remove(0);
            let state = now.status.unwrap();
            if state.words.key == "folder.sending" {
                assert_eq!(Syncing, state.state);
                sending += 1;
            }
            fetching += usize::from(now.progress.is_some_and(|p| p.bytes_total == 2 << 20));
            if to.path(name).exists() {
                break;
            }
            from.sync_now().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        match key {
            "speed_limit_up" => assert!(sending > 5, "sending {sending} times"),
            _ => assert!(fetching > 5, "fetching {fetching} times"),
        }
        eventually("up to date here", &all, || async {
            let now = c.status().await.ok()?.pairs.remove(0).status?;
            (now.state == Synced).then_some(())
        })
        .await;
    }
}

/// Waits for `c`'s pairing to fail and returns it.
async fn failed(c: &wasl_ipc::Client, d: &Device) -> wasl_ipc::PairingStatus {
    eventually(&format!("{} to show a failed pairing", d.name), &[d], || async {
        let s = c.pairing_status().await.ok()?;
        (s.stage == wasl_ipc::PairingStage::Failed).then_some(s)
    })
    .await
}

/// `joiner` joins `inviter` using a typed short code and confirms the matching four words.
async fn join_with_short_code(inviter: &Device, joiner: &Device, code: &str) {
    use wasl_ipc::PairingStage;
    let (ci, cj) = (inviter.client().await, joiner.client().await);
    let listen = ci.devices().await.unwrap().listen.expect("inviter listens");
    cj.join_device_at(code, &[listen]).await.unwrap();
    let wi = support::at_stage(&ci, inviter, PairingStage::Confirm).await.words;
    let wj = support::at_stage(&cj, joiner, PairingStage::Confirm).await.words;
    assert_eq!(wi, wj, "both screens show the same words");
    ci.confirm_pairing(true).await.unwrap();
    cj.confirm_pairing(true).await.unwrap();
    support::at_stage(&ci, inviter, PairingStage::Paired).await;
    support::at_stage(&cj, joiner, PairingStage::Paired).await;
}

/// One-way removal recovery works with the previous release in either role: the removed device
/// learns of it, keeps the inviter's code open, restarts with a new key, pairs again with the
/// same code, and syncs a shared folder both ways.
#[tokio::test(flavor = "multi_thread")]
async fn removed_device_recovery_works_with_the_previous_release_on_either_side() {
    use wasl_ipc::PairingStage;
    for new_invites in [true, false] {
        let (_root, mut old, mut new) = mixed().await;
        let (inviter, joiner) = if new_invites {
            (&new, &mut old)
        } else {
            (&old, &mut new)
        };
        pair(inviter, joiner).await;
        let (ci, old_joiner) = (inviter.client().await, id_of(joiner).await);

        joiner.stop();
        ci.remove_device(&old_joiner).await.unwrap();
        joiner.restart().await;
        let cj = joiner.client().await;
        assert_eq!(old_joiner, id_of(joiner).await);

        let short = ci.invite_device().await.unwrap().short_code.unwrap();
        let listen = ci.devices().await.unwrap().listen.unwrap();
        cj.join_device_at(&short, std::slice::from_ref(&listen))
            .await
            .unwrap();
        let refused = failed(&cj, joiner).await;
        assert_eq!(
            Some("pair.device_removed"),
            refused.failure.as_deref(),
            "new_invites={new_invites}: {refused:?}"
        );
        let still = ci.pairing_status().await.unwrap();
        assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
        assert_eq!(Some(short.clone()), still.short_code);

        joiner.restart().await;
        let new_joiner = id_of(joiner).await;
        assert_ne!(old_joiner, new_joiner, "new_invites={new_invites}");
        join_with_short_code(inviter, joiner, &short).await;

        let cj = joiner.client().await;
        let (li, lj) = (
            ci.devices().await.unwrap().listen.unwrap(),
            cj.devices().await.unwrap().listen.unwrap(),
        );
        ci.connect_device(&lj).await.unwrap();
        cj.connect_device(&li).await.unwrap();
        share_folder(inviter, joiner).await;
        let both = [inviter, &*joiner];
        std::fs::write(inviter.path("back-a.txt"), "welcome back").unwrap();
        expect_file(joiner, &both, "back-a.txt", Some("welcome back")).await;
        std::fs::write(joiner.path("back-b.txt"), "thanks").unwrap();
        expect_file(inviter, &both, "back-b.txt", Some("thanks")).await;
    }
}
