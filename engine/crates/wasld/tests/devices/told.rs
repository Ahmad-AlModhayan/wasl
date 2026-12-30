//! What a folder and the devices say when trying again doesn't help: this device was removed, or two
//! names are one name to the devices.

use super::*;
use wasl_proto::{DevicePresence, FolderState, FolderStatus};

fn folder(n: &Node, lang: Lang) -> FolderStatus {
    let mut all = n.daemon.folder_statuses(lang).unwrap();
    assert_eq!(1, all.len());
    all.remove(0)
}

/// The key of what `n` says of its other device.
fn other_device(n: &Node) -> String {
    let all = n.daemon.status(Lang::En).unwrap().devices;
    let others: Vec<String> = all
        .into_iter()
        .filter(|d| !d.this_device)
        .map(|d| d.words.key)
        .collect();
    others.join(" ")
}

async fn until(what: &str, there: impl Fn() -> bool) {
    for _ in 0..200 {
        if there() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("not within ten seconds: {what}");
}

/// B hears of its removal over the connection it has, or at its next try when it had none, whichever of
/// the two made the connection; and it learns nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_says_so_and_no_longer_waits_for_the_other() {
    for connected in [true, false] {
        let (a, b) = pair_up().await;
        let (da, db) = (
            a.daemon.devices.clone().unwrap(),
            b.daemon.devices.clone().unwrap(),
        );
        std::fs::write(a.root.join("before.txt"), b"x").unwrap();
        a.daemon.run("p", Trigger::Manual).await;
        assert_eq!(
            RunStatus::Success,
            b.daemon.run("p", Trigger::Manual).await.status
        );
        assert_eq!(FolderState::Synced, folder(&b, Lang::En).state);
        if !connected {
            // B is away while it is removed.
            db.end_usual_connection(&da.id());
            da.end_usual_connection(&db.id());
        }
        da.remove_member(db.id()).unwrap();
        std::fs::write(a.root.join("after.txt"), b"secret").unwrap();
        a.daemon.run("p", Trigger::Manual).await;

        let r = db.connect(da.local_addr().unwrap()).await;
        let said = r.expect_err("A must not accept it").to_string();
        assert!(said.contains("removed this device"), "{said}");
        until("B says it was removed", || {
            folder(&b, Lang::En).words.key == "folder.device_removed"
        })
        .await;
        let en = folder(&b, Lang::En);
        assert_eq!(FolderState::NeedsYou, en.state);
        assert_eq!(1, en.needs_you.len(), "{:?}", en.needs_you);
        assert!(en.words.text.contains("was removed"), "{}", en.words.text);
        assert!(folder(&b, Lang::Ar).words.text.contains("أُزيل هذا الجهاز"));
        assert_eq!("device.removed_this_device", other_device(&b));

        // A sync by hand says the same, and brings nothing.
        let rb = b.daemon.run("p", Trigger::Manual).await;
        assert_eq!(RunStatus::Skipped, rb.status, "{:?}", rb.message);
        assert!(
            rb.message
                .as_deref()
                .is_some_and(|m| m.contains("removed from your devices")),
            "{:?}",
            rb.message
        );
        assert!(!b.root.join("after.txt").exists());
        // What it knew of the group stays as it was: the removal itself isn't sent to it.
        assert_eq!(2, db.members().len());
        // A has nothing to say about itself.
        assert_ne!("folder.device_removed", folder(&a, Lang::En).words.key);
    }
}

/// Once the only other device is removed, nothing leaves the folder or comes to it: "up to date" would be wrong
/// (wasl#198).
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_no_other_device_syncs_any_more_says_so() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    std::fs::write(a.root.join("before.txt"), b"x").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    until("A is up to date", || {
        folder(&a, Lang::En).state == FolderState::Synced
    })
    .await;

    da.remove_member(db.id()).unwrap();
    let alone = folder(&a, Lang::En);
    assert_eq!(FolderState::Waiting, alone.state, "{}", alone.words.text);
    assert_eq!("folder.no_other_device", alone.words.key);
    assert!(folder(&a, Lang::Ar).words.text.contains("اختر جهازًا"));

    // A sync by hand brings nothing, and changes none of that.
    std::fs::write(a.root.join("after.txt"), b"y").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!("folder.no_other_device", folder(&a, Lang::En).words.key);
}

/// A folder the other device was only offered, or no longer has, isn't up to date: nothing of it gets there
/// (wasl#198). It is again once the other device syncs it.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_the_other_device_does_not_have_says_so_until_it_does() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    std::fs::write(a.root.join("first.txt"), b"x").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    until("A is up to date", || {
        folder(&a, Lang::En).state == FolderState::Synced
    })
    .await;

    // B drops it. A hears so when the two compare what they share, without a run and also from a B too old to
    // be asked about the folder itself.
    let share = b.daemon.store.lock().share_id("p").unwrap().unwrap();
    b.daemon.store.lock().remove_share_id("p").unwrap();
    da.exchange_groups().await;
    assert_eq!("folder.not_there", folder(&a, Lang::En).words.key);
    b.daemon.store.lock().set_share_id("p", &share).unwrap();
    da.exchange_groups().await;
    assert_eq!(FolderState::Synced, folder(&a, Lang::En).state);
    b.daemon.store.lock().remove_share_id("p").unwrap();

    // A run says it too.
    std::fs::write(a.root.join("before.txt"), b"x").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    let en = folder(&a, Lang::En);
    assert_eq!("folder.not_there", en.words.key, "{}", en.words.text);
    assert_eq!(FolderState::Waiting, en.state);
    assert!(en.words.text.contains("Desktop"), "{}", en.words.text);
    assert!(folder(&a, Lang::Ar).words.text.contains("افتح وصل هناك"));

    // The other device adds it and fetches it: A hears that without a run of its own.
    b.daemon.store.lock().set_share_id("p", &share).unwrap();
    assert_eq!(
        RunStatus::Success,
        b.daemon.run("p", Trigger::Manual).await.status
    );
    assert!(b.root.join("before.txt").exists());
    until("A no longer says so", || {
        folder(&a, Lang::En).words.key != "folder.not_there"
    })
    .await;
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(FolderState::Synced, folder(&a, Lang::En).state);

    // B drops it again and goes away: it won't sync "when it is back online".
    b.daemon.store.lock().remove_share_id("p").unwrap();
    da.exchange_groups().await;
    db.end_usual_connection(&da.id());
    da.end_usual_connection(&db.id());
    until("B is away", || {
        folder(&a, Lang::En).peers[0].state != DevicePresence::Online
    })
    .await;
    assert_eq!("folder.not_there", folder(&a, Lang::En).words.key);
}

/// Three devices: one said it doesn't have the folder and is away. The folder doesn't wait for it, as nothing
/// would come of that (wasl#198). It does wait for one that has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_does_not_wait_for_a_device_that_does_not_have_it() {
    let (a, b) = pair_up().await;
    let c = node("Phone");
    let of = |n: &Node| n.daemon.devices.clone().unwrap();
    let (da, db, dc) = (of(&a), of(&b), of(&c));
    c.daemon.store.lock().remove_share_id("p").unwrap();
    da.add_member(dc.public_key(), "Phone", 1).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    da.connect(dc.local_addr().unwrap()).await.unwrap();
    std::fs::write(a.root.join("first.txt"), b"x").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    da.exchange_groups().await;
    assert_eq!(2, folder(&a, Lang::En).peers.len());

    let away = async |other: &Arc<wasl_devices::Devices>, name: &str| {
        other.close();
        da.end_usual_connection(&other.id());
        until("it is away", || {
            let peers = folder(&a, Lang::En).peers;
            peers
                .iter()
                .any(|p| p.name == name && p.state != DevicePresence::Online)
        })
        .await;
    };
    away(&dc, "Phone").await;
    let en = folder(&a, Lang::En);
    assert_eq!(FolderState::Synced, en.state, "{}", en.words.text);
    assert_eq!(2, en.peers.len(), "it is still listed");
    away(&db, "Desktop").await;
    let en = folder(&a, Lang::En);
    assert_eq!(FolderState::Waiting, en.state, "{}", en.words.text);
    assert_eq!(
        Some("Desktop"),
        en.words.values.device.as_deref(),
        "{}",
        en.words.text
    );
}

/// A folder kept to the home network, and its device connected over the internet only: nothing of it goes
/// there, so it isn't up to date (wasl#198).
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_kept_to_the_home_network_says_that_its_device_is_not_there() {
    let (a, b) = both_at("203.0.113.9", false);
    std::fs::write(a.root.join("first.txt"), b"x").unwrap();
    // Another folder of the two may use the internet, so the connection stays.
    for n in [&a, &b] {
        let mut far = Pair::new("far", "Far", n.root.with_file_name("far").to_str().unwrap());
        (far.route, far.reach) = (wasl_core::Route::Devices, wasl_core::Reach::LanAndInternet);
        let s = n.daemon.store.lock();
        s.create_pair(&far).unwrap();
        s.set_share_id("far", &wasl_net::ShareId([8; 16]).to_hex())
            .unwrap();
    }
    let of = |n: &Node| {
        let all = n.daemon.folder_statuses(Lang::En).unwrap();
        all.into_iter().find(|f| f.pair_id == "p").unwrap()
    };
    a.daemon.run("p", Trigger::Manual).await;
    link(&a, &b, wasl_devices::LinkPath::Punched).await;
    let en = of(&a);
    assert_eq!("folder.none_at_home", en.words.key, "{}", en.words.text);
    assert_eq!(FolderState::Waiting, en.state);
    assert!(en.find_by.is_automatic(), "what was chosen stays as it is");
}

/// A folder that waits for its preview gives its list to nobody. A device that starts first, and has none of the
/// files, isn't up to date: its preview and its status name the device to start the folder on (wasl#208).
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_the_other_device_has_not_started_says_so_until_it_is_started() {
    for with_files in [true, false] {
        let (a, b) = pair_up().await;
        if with_files {
            std::fs::write(a.root.join("song.txt"), b"x").unwrap();
        }
        for n in [&a, &b] {
            let mut st = n.daemon.store.lock().get_pair("p").unwrap().unwrap().status;
            st.hold_for_preview = true;
            n.daemon.store.lock().set_pair_status("p", &st).unwrap();
        }

        news::serve(&b.daemon);

        // B is empty, so there is nothing here to compare: the wait is still said.
        let early = preview_of(&b).await.unwrap();
        let keys: Vec<&str> = early.note_words.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(vec!["wait.not_started_there"], keys, "files: {with_files}");
        let wait = &early.note_words[0];
        assert!(wait.text.contains("Start the folder on Laptop"), "{}", wait.text);
        assert_ne!(wait.text, wait.in_lang(Lang::Ar).text);
        assert_eq!(early.plan.summary.warnings, vec![wait.text.clone()]);
        // What B itself waits for comes first.
        assert_eq!(FolderState::NeedsYou, folder(&b, Lang::En).state);

        assert_eq!(
            RunStatus::Success,
            b.daemon.run("p", Trigger::Preview).await.status
        );
        let en = folder(&b, Lang::En);
        assert_eq!("folder.start_there", en.words.key, "{}", en.words.text);
        assert_eq!(
            (FolderState::Waiting, Some(wasl_proto::WaitReason::Device)),
            (en.state, en.wait)
        );
        assert!(folder(&b, Lang::Ar).words.text.contains("افتح وصل هناك"));
        // Read again at the next connection, so B still knows it after a restart.
        let from_a = a.daemon.devices.as_ref().unwrap().id().to_string();
        let unread = || b.daemon.store.lock().news_from(&from_a).unwrap().len();
        assert_eq!(1, unread());

        // Started there: B hears so and has the files, without a run by hand.
        assert_eq!(
            RunStatus::Success,
            a.daemon.run("p", Trigger::Preview).await.status
        );
        until("B is up to date", || {
            folder(&b, Lang::En).state == FolderState::Synced
                && (!with_files || b.root.join("song.txt").exists())
        })
        .await;
        until("A is up to date", || {
            folder(&a, Lang::En).state == FolderState::Synced
        })
        .await;
        until("B has read all of it", || unread() == 0).await;
        assert!(preview_of(&b).await.unwrap().note_words.is_empty());
    }
}

/// After a restart the removed device has a new key and a group of its own. Its folder still says what
/// happened, until the device is added again.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_goes_on_saying_so_until_it_is_added_again() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.remove_member(db.id()).unwrap();
    until("B says it was removed", || {
        folder(&b, Lang::En).words.key == "folder.device_removed"
    })
    .await;
    let old = db.id();
    let again = Daemon::open(config(restart_copy(&b, "again"), b.secrets.clone(), "Desktop")).unwrap();
    let d = again.devices.clone().unwrap();
    assert_ne!(old, d.id(), "a new key");
    let key = || again.folder_statuses(Lang::En).unwrap()[0].words.key.clone();
    assert_eq!("folder.device_removed_add", key());

    da.add_member(d.public_key(), &d.name(), 1).unwrap();
    d.join(&da.group_ops(), &da.public_key()).unwrap();
    assert_ne!("folder.device_removed_add", key());
    assert_eq!(da.id(), d.connect(da.local_addr().unwrap()).await.unwrap());
}

/// While a code is open, a device answers whoever calls, a removed one too. That isn't being let in again:
/// the removed device goes on saying what happened.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_code_does_not_take_a_removal_back() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.remove_member(db.id()).unwrap();
    until("B says it was removed", || {
        folder(&b, Lang::En).words.key == "folder.device_removed"
    })
    .await;
    a.daemon.pairing.as_ref().unwrap().invite().unwrap();
    let _ = db.connect(da.local_addr().unwrap()).await;
    assert!(
        db.connected().contains(&da.id()),
        "A answers while its code is open"
    );
    assert_eq!("folder.device_removed", folder(&b, Lang::En).words.key);
    assert_eq!("device.removed_this_device", other_device(&b));
    // The restart it asks for still gives it a new key.
    let again = Daemon::open(config(restart_copy(&b, "again"), b.secrets.clone(), "Desktop")).unwrap();
    assert_ne!(db.id(), again.devices.as_ref().unwrap().id());
}

/// Only the removed device is told. One that never was in the group is refused as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_is_not_told_about_removals() {
    let (a, b) = pair_up().await;
    let c = node("Stranger");
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    da.remove_member(db.id()).unwrap();
    // C trusts A, so it gets as far as A's own check.
    dc.add_member(da.public_key(), &da.name(), 1).unwrap();
    let said = dc
        .connect(da.local_addr().unwrap())
        .await
        .expect_err("A doesn't know C")
        .to_string();
    assert!(!said.contains("removed"), "{said}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_ne!("folder.device_removed", folder(&c, Lang::En).words.key);
}

/// `Case Song.mp3` on one device and `case song.mp3` on the other: both say which names clash and that
/// one needs a new name, everything else counts as synced, and the new name is all it takes.
#[tokio::test(flavor = "multi_thread")]
async fn names_that_clash_are_named_and_the_rest_counts_as_synced() {
    let (a, b) = pair_up().await;
    std::fs::write(a.root.join("Case Song.mp3"), b"a's song").unwrap();
    std::fs::write(b.root.join("case song.mp3"), b"b's song, another").unwrap();
    for i in 0..5 {
        std::fs::write(a.root.join(format!("{i}.mp3")), format!("{i}")).unwrap();
    }
    for _ in 0..2 {
        a.daemon.run("p", Trigger::Manual).await;
        b.daemon.run("p", Trigger::Manual).await;
    }
    assert!(b.root.join("4.mp3").exists());
    for n in [&a, &b] {
        let said = folder(n, Lang::En);
        let of = &n.daemon.devices.as_ref().unwrap().name();
        assert_eq!("folder.names_clash", said.words.key, "{of}: {}", said.words.text);
        assert_eq!(FolderState::NeedsYou, said.state);
        assert_eq!(1, said.needs_you.len());
        for name in ["Case Song.mp3", "case song.mp3"] {
            assert!(said.words.text.contains(name), "{of}: {}", said.words.text);
            assert!(folder(n, Lang::Ar).words.text.contains(name));
        }
        assert!(
            !said.words.text.contains("try again"),
            "{of}: {}",
            said.words.text
        );
        assert!(said.last_synced_at.is_some(), "{of}: the other files are in step");
        let run = &said.last_runs[0];
        assert_eq!("folder.names_clash", run.words.as_ref().unwrap().key);
        let items = n.daemon.engine.run_items(&run.run_id, Lang::En).unwrap();
        assert_eq!(2, items.len(), "{of}: the run's report lists them: {items:?}");
    }

    std::fs::rename(b.root.join("case song.mp3"), b.root.join("Other song.mp3")).unwrap();
    for _ in 0..2 {
        b.daemon.run("p", Trigger::Manual).await;
        a.daemon.run("p", Trigger::Manual).await;
    }
    for n in [&a, &b] {
        assert_eq!(FolderState::Synced, folder(n, Lang::En).state);
        assert_eq!(7, std::fs::read_dir(&n.root).unwrap().count());
    }
}

/// A folder that was moved or whose drive is unplugged: "couldn't read or write a file" sent the person
/// looking for a file.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_is_gone_is_said_to_be_gone() {
    let (a, b) = pair_up().await;
    std::fs::write(a.root.join("one.txt"), b"one").unwrap();
    for n in [&a, &b] {
        n.daemon.run("p", Trigger::Manual).await;
    }
    std::fs::rename(&a.root, a.root.with_file_name("Moved")).unwrap();
    let r = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Failed, r.status);
    for lang in [Lang::En, Lang::Ar] {
        let needs = folder(&a, lang).needs_you;
        let said: Vec<_> = needs.iter().map(|w| (w.key.as_str(), w.fix)).collect();
        assert_eq!(
            vec![("error.folder_missing", Some(wasl_proto::Fix::OpenFolder))],
            said
        );
    }
    b.daemon.run("p", Trigger::Manual).await;
    assert!(b.root.join("one.txt").exists());
}

/// It is back while no device is near, or while its conditions hold it: the run that waits for them saw it,
/// and the folder is no longer said to be gone (#231). While it is gone, that stays said.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_is_back_is_not_said_to_be_gone_while_its_run_waits() {
    for by_conditions in [false, true] {
        let (a, b) = pair_up().await;
        std::fs::write(a.root.join("one.txt"), b"one").unwrap();
        for n in [&a, &b] {
            n.daemon.run("p", Trigger::Manual).await;
        }
        drop(b);
        let held = async |on: bool| {
            let mut p = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
            p.conditions.ssid_allow = if on {
                vec!["no such network".into()]
            } else {
                Vec::new()
            };
            a.daemon.store.lock().update_pair(&p).unwrap();
        };
        let gone = || {
            let needs = folder(&a, Lang::En).needs_you;
            needs.iter().any(|w| w.key == "error.folder_missing")
        };
        let away = a.root.with_file_name("Moved");
        std::fs::rename(&a.root, &away).unwrap();
        a.daemon.run("p", Trigger::Manual).await;
        assert!(gone());
        held(by_conditions).await;
        let waits = a.daemon.run("p", Trigger::Schedule).await;
        assert!(gone(), "by conditions: {by_conditions}, {waits:?}");
        std::fs::rename(&away, &a.root).unwrap();
        let waits = a.daemon.run("p", Trigger::Schedule).await;
        assert_eq!(RunStatus::Skipped, waits.status, "{waits:?}");
        assert!(!gone(), "by conditions: {by_conditions}");
    }
}
