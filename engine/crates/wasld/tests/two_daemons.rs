//! Two real `wasld` processes, each with its own home, on loopback, driven only through the IPC
//! API the way an app does (feature `miqyas`: the test build serves a test folder only).
//! Run with: `cargo test -p wasld --features miqyas --test two_daemons`.

mod support;
use std::time::Duration;
use support::{CURRENT, Device, at_stage, expect_file, expect_file_with, id_of, pair, share_folder};
use support::{asks, folder_id, has, how_many, remove_many, share_many, some_rounds};
use wasl_ipc::PairingStage;

async fn two() -> (tempfile::TempDir, Device, Device) {
    let root = tempfile::tempdir().unwrap();
    let a = Device::start(CURRENT, root.path(), "A").await;
    let b = Device::start(CURRENT, root.path(), "B").await;
    (root, a, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn two_processes_pair_with_an_invitation_and_show_the_same_four_words() {
    let (_root, a, b) = two().await;
    let (wa, wb) = pair(&a, &b).await;
    assert_eq!(4, wa.len(), "{wa:?}");
    assert_eq!(wa, wb, "both screens show the same words");
    for (d, other) in [(&a, "B"), (&b, "A")] {
        let devices = d.client().await.devices().await.unwrap().devices;
        let names: Vec<_> = devices.iter().map(|x| x.name.as_str()).collect();
        assert!(names.contains(&other), "{} lists {other}: {names:?}", d.name);
        assert_eq!(2, devices.len(), "{names:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_folder_syncs_creates_edits_and_deletes_both_ways() {
    let (_root, a, b) = two().await;
    pair(&a, &b).await;
    share_folder(&a, &b).await;
    let both = [&a, &b];

    std::fs::write(a.path("from-a.txt"), "one").unwrap();
    expect_file(&b, &both, "from-a.txt", Some("one")).await;
    std::fs::write(b.path("from-b.txt"), "two").unwrap();
    expect_file(&a, &both, "from-b.txt", Some("two")).await;

    std::fs::write(a.path("from-a.txt"), "one, edited on A").unwrap();
    expect_file(&b, &both, "from-a.txt", Some("one, edited on A")).await;
    std::fs::write(b.path("from-b.txt"), "two, edited on B").unwrap();
    expect_file(&a, &both, "from-b.txt", Some("two, edited on B")).await;

    // Emptying the folder is a question of its own.
    std::fs::write(a.path("stays.txt"), "stays").unwrap();
    expect_file(&b, &both, "stays.txt", Some("stays")).await;
    std::fs::remove_file(a.path("from-a.txt")).unwrap();
    expect_file(&b, &both, "from-a.txt", None).await;
    std::fs::remove_file(b.path("from-b.txt")).unwrap();
    expect_file(&a, &both, "from-b.txt", None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_device_drops_it_from_the_list_and_stops_its_changes() {
    let (_root, a, b) = two().await;
    pair(&a, &b).await;
    share_folder(&a, &b).await;
    let both = [&a, &b];
    std::fs::write(a.path("before.txt"), "x").unwrap();
    expect_file(&b, &both, "before.txt", Some("x")).await;

    let idb = id_of(&b).await;
    let ca = a.client().await;
    ca.remove_device(&idb).await.unwrap();
    let devices = ca.devices().await.unwrap().devices;
    assert!(
        devices.iter().all(|d| d.id != idb),
        "A still lists B: {devices:?}"
    );

    std::fs::write(a.path("after.txt"), "y").unwrap();
    // The same nudged syncs that delivered before.txt, now for five seconds: nothing may arrive.
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < until {
        a.sync_now().await;
        b.sync_now().await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert!(
        !b.path("after.txt").exists(),
        "B got a change after it was removed"
    );
}

/// What an ordinary person does: saves a file and waits. Nothing here asks the daemons to sync.
/// The file is written right after the first sync, before the schedule's next tick has started
/// the folder watchers (wasl#38): the change must still arrive, from the catch-up run.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_syncs_by_itself_without_pressing_sync() {
    let (_root, a, b) = two().await;
    pair(&a, &b).await;
    share_folder(&a, &b).await;
    std::fs::write(a.path("by-itself.txt"), "hello").unwrap();
    expect_file_with(&b, &[&a, &b], "by-itself.txt", Some("hello"), false).await;
}

/// What a person typing the code from another screen might produce: lower case, spaces for the
/// dash, a trailing space.
fn sloppy(short: &str) -> String {
    format!("{} ", short.to_lowercase().replace('-', "  "))
}

/// B types `code` (and says where A listens: loopback has no discovery) and A shows its words;
/// both confirm. Returns B's and A's four words.
async fn join_with_short_code(a: &Device, b: &Device, code: &str) -> (Vec<String>, Vec<String>) {
    let (ca, cb) = (a.client().await, b.client().await);
    let listen = ca.devices().await.unwrap().listen.expect("A listens");
    cb.join_device_at(code, &[listen]).await.unwrap();
    let wa = at_stage(&ca, a, PairingStage::Confirm).await.words;
    let wb = at_stage(&cb, b, PairingStage::Confirm).await.words;
    assert_eq!(wa, wb, "both screens show the same words");
    ca.confirm_pairing(true).await.unwrap();
    cb.confirm_pairing(true).await.unwrap();
    at_stage(&ca, a, PairingStage::Paired).await;
    at_stage(&cb, b, PairingStage::Paired).await;
    (wb, wa)
}

/// Waits for `c`'s pairing to fail and returns it.
async fn failed(c: &wasl_ipc::Client, d: &Device) -> wasl_ipc::PairingStatus {
    support::eventually(&format!("{} to show a failed pairing", d.name), &[d], || async {
        let s = c.pairing_status().await.ok()?;
        (s.stage == PairingStage::Failed).then_some(s)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_short_code_pairs_two_devices_that_then_sync() {
    let (_root, a, b) = two().await;
    let (ca, cb) = (a.client().await, b.client().await);
    let invited = ca.invite_device().await.unwrap();
    let short = invited
        .short_code
        .clone()
        .expect("the invitation shows 8 characters");
    assert_eq!(9, short.len(), "XXXX-XXXX: {short}");
    assert!(invited.code.is_some(), "the QR code is still there");

    let (words, _) = join_with_short_code(&a, &b, &sloppy(&short)).await;
    assert_eq!(4, words.len());
    // The code was used up by the pairing.
    assert_eq!(None, ca.pairing_status().await.unwrap().short_code);

    let (la, lb) = (
        ca.devices().await.unwrap().listen.unwrap(),
        cb.devices().await.unwrap().listen.unwrap(),
    );
    ca.connect_device(&lb).await.unwrap();
    cb.connect_device(&la).await.unwrap();
    for (d, other) in [(&a, "B"), (&b, "A")] {
        let names: Vec<String> = d
            .client()
            .await
            .devices()
            .await
            .unwrap()
            .devices
            .into_iter()
            .map(|x| x.name)
            .collect();
        assert!(
            names.iter().any(|n| n == other),
            "{} lists {other}: {names:?}",
            d.name
        );
    }
    share_folder(&a, &b).await;
    std::fs::write(a.path("typed.txt"), "paired by a typed code").unwrap();
    expect_file(&b, &[&a, &b], "typed.txt", Some("paired by a typed code")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_short_code_fails_in_plain_words_on_both_devices() {
    let (_root, a, b) = two().await;
    let (ca, cb) = (a.client().await, b.client().await);
    let short = ca.invite_device().await.unwrap().short_code.unwrap();
    // Same shape, other characters: change the first one.
    let first = short.chars().next().unwrap();
    let other = if first == '2' { '3' } else { '2' };
    let wrong = format!("{other}{}", &short[1..]);
    let listen = ca.devices().await.unwrap().listen.unwrap();
    cb.join_device_at(&wrong, &[listen]).await.unwrap();

    let sb = failed(&cb, &b).await;
    assert_eq!(Some("pair.wrong_code"), sb.failure.as_deref(), "{sb:?}");
    assert!(sb.message.unwrap().contains("didn't match"));
    // The device showing the code is told too, instead of waiting on a dead code.
    let sa = failed(&ca, &a).await;
    assert_eq!(Some("pair.cancelled"), sa.failure.as_deref(), "{sa:?}");

    // Not a code at all: nothing is started.
    cb.join_device_at("hello", &[]).await.unwrap();
    let junk = failed(&cb, &b).await;
    assert_eq!(Some("pair.bad_code"), junk.failure.as_deref());
    // Two devices that never met share nothing, on either side.
    assert_eq!(1, ca.devices().await.unwrap().devices.len());
    assert_eq!(1, cb.devices().await.unwrap().devices.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_that_never_heard_of_it_pairs_again_as_a_new_one() {
    let (_root, a, mut b) = two().await;
    pair(&a, &b).await;
    let (ca, old_b) = (a.client().await, id_of(&b).await);

    // B is away (closed laptop) when A removes it, so it never learns of the removal.
    b.stop();
    ca.remove_device(&old_b).await.unwrap();
    b.restart().await;
    let cb = b.client().await;
    assert_eq!(old_b, id_of(&b).await, "B still holds its old key");

    // B tries to come back with its old key on a fresh code.
    let short = ca.invite_device().await.unwrap().short_code.unwrap();
    let listen = ca.devices().await.unwrap().listen.unwrap();
    cb.join_device_at(&short, std::slice::from_ref(&listen))
        .await
        .unwrap();
    let refused = failed(&cb, &b).await;
    assert_eq!(
        Some("pair.device_removed"),
        refused.failure.as_deref(),
        "{refused:?}"
    );
    // A refused it before the code was used up: A is still waiting with the same code.
    let still = ca.pairing_status().await.unwrap();
    assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
    assert_eq!(Some(short.clone()), still.short_code);

    // On restart B has recorded the removal: a new key and no leftovers.
    b.restart().await;
    let new_b = id_of(&b).await;
    assert_ne!(old_b, new_b, "B took a new key");
    assert_eq!(1, b.client().await.devices().await.unwrap().devices.len());

    // The very same code still works for it.
    join_with_short_code(&a, &b, &short).await;
    let ids: Vec<String> = ca
        .devices()
        .await
        .unwrap()
        .devices
        .into_iter()
        .map(|d| d.id)
        .collect();
    assert!(ids.contains(&new_b), "A lists the new B: {ids:?}");
    assert!(!ids.contains(&old_b), "A does not list the old B: {ids:?}");

    // The new B is a full member: a shared folder syncs both ways.
    let cb = b.client().await;
    let (la, lb) = (
        ca.devices().await.unwrap().listen.unwrap(),
        cb.devices().await.unwrap().listen.unwrap(),
    );
    ca.connect_device(&lb).await.unwrap();
    cb.connect_device(&la).await.unwrap();
    share_folder(&a, &b).await;
    let both = [&a, &b];
    std::fs::write(a.path("again-from-a.txt"), "welcome back").unwrap();
    expect_file(&b, &both, "again-from-a.txt", Some("welcome back")).await;
    std::fs::write(b.path("again-from-b.txt"), "thanks").unwrap();
    expect_file(&a, &both, "again-from-b.txt", Some("thanks")).await;
}

/// Pairs `a` and `b`, then removes each from the other's group while the other is offline so
/// neither knows it was removed and neither lists the other. Returns `(old_a, old_b)`.
async fn mutually_removed(a: &mut Device, b: &mut Device) -> (String, String) {
    pair(a, b).await;
    let (old_a, old_b) = (id_of(a).await, id_of(b).await);

    b.stop();
    a.client().await.remove_device(&old_b).await.unwrap();

    a.stop();
    b.restart().await;
    b.client().await.remove_device(&old_a).await.unwrap();

    a.restart().await;
    assert_eq!(old_a, id_of(a).await, "A still holds its old key");
    assert_eq!(old_b, id_of(b).await, "B still holds its old key");
    assert_eq!(1, a.client().await.devices().await.unwrap().devices.len());
    assert_eq!(1, b.client().await.devices().await.unwrap().devices.len());
    (old_a, old_b)
}

/// `joiner` joins `inviter` using a scanned QR code and both confirm the matching words.
async fn join_with_qr_code(inviter: &Device, joiner: &Device, qr: &str) {
    let (ci, cj) = (inviter.client().await, joiner.client().await);
    cj.join_device(qr).await.unwrap();
    let wi = at_stage(&ci, inviter, PairingStage::Confirm).await.words;
    let wj = at_stage(&cj, joiner, PairingStage::Confirm).await.words;
    assert_eq!(wi, wj, "both screens show the same words");
    ci.confirm_pairing(true).await.unwrap();
    cj.confirm_pairing(true).await.unwrap();
    at_stage(&ci, inviter, PairingStage::Paired).await;
    at_stage(&cj, joiner, PairingStage::Paired).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_that_removed_each_other_pair_again_with_a_short_code() {
    for a_invites in [true, false] {
        let (_root, mut a, mut b) = two().await;
        let (old_a, old_b) = mutually_removed(&mut a, &mut b).await;
        let (inviter, joiner, old_joiner) = if a_invites {
            (&a, &mut b, old_b)
        } else {
            (&b, &mut a, old_a)
        };
        let (ci, cj) = (inviter.client().await, joiner.client().await);
        let short = ci.invite_device().await.unwrap().short_code.unwrap();
        let listen = ci.devices().await.unwrap().listen.unwrap();
        cj.join_device_at(&short, std::slice::from_ref(&listen))
            .await
            .unwrap();
        let refused = failed(&cj, joiner).await;
        assert_eq!(
            Some("pair.device_removed"),
            refused.failure.as_deref(),
            "a_invites={a_invites}: {refused:?}"
        );
        let still = ci.pairing_status().await.unwrap();
        assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
        assert_eq!(Some(short.clone()), still.short_code);

        joiner.restart().await;
        let new_joiner = id_of(joiner).await;
        assert_ne!(old_joiner, new_joiner, "joiner took a new key");
        let cj = joiner.client().await;
        assert_eq!(1, cj.devices().await.unwrap().devices.len());

        join_with_short_code(inviter, joiner, &short).await;
        let inviter_ids: Vec<String> = ci
            .devices()
            .await
            .unwrap()
            .devices
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert!(inviter_ids.contains(&new_joiner), "{inviter_ids:?}");
        assert!(!inviter_ids.contains(&old_joiner), "{inviter_ids:?}");
        let inviter_id = id_of(inviter).await;
        let joiner_ids: Vec<String> = cj
            .devices()
            .await
            .unwrap()
            .devices
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert!(joiner_ids.contains(&inviter_id), "{joiner_ids:?}");

        let (li, lj) = (
            ci.devices().await.unwrap().listen.unwrap(),
            cj.devices().await.unwrap().listen.unwrap(),
        );
        ci.connect_device(&lj).await.unwrap();
        cj.connect_device(&li).await.unwrap();
        share_folder(inviter, joiner).await;
        let both = [inviter, &*joiner];
        std::fs::write(inviter.path("back-from-inviter.txt"), "hello again").unwrap();
        expect_file(joiner, &both, "back-from-inviter.txt", Some("hello again")).await;
        std::fs::write(joiner.path("back-from-joiner.txt"), "glad to be back").unwrap();
        expect_file(inviter, &both, "back-from-joiner.txt", Some("glad to be back")).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_that_removed_each_other_pair_again_with_a_qr_code() {
    let (_root, mut a, mut b) = two().await;
    let (_old_a, old_b) = mutually_removed(&mut a, &mut b).await;
    let (ca, cb) = (a.client().await, b.client().await);
    let invited = ca.invite_device().await.unwrap();
    let qr = invited.code.unwrap();
    let short = invited.short_code.unwrap();
    cb.join_device(&qr).await.unwrap();
    let refused = failed(&cb, &b).await;
    assert_eq!(
        Some("pair.device_removed"),
        refused.failure.as_deref(),
        "{refused:?}"
    );
    let still = ca.pairing_status().await.unwrap();
    assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
    assert_eq!(Some(qr.clone()), still.code);
    assert_eq!(Some(short), still.short_code);

    b.restart().await;
    let new_b = id_of(&b).await;
    assert_ne!(old_b, new_b, "B took a new key");
    let cb = b.client().await;
    assert_eq!(1, cb.devices().await.unwrap().devices.len());

    join_with_qr_code(&a, &b, &qr).await;
    let ids: Vec<String> = ca
        .devices()
        .await
        .unwrap()
        .devices
        .into_iter()
        .map(|d| d.id)
        .collect();
    assert!(ids.contains(&new_b), "A lists the new B: {ids:?}");
    assert!(!ids.contains(&old_b), "A does not list the old B: {ids:?}");

    let (la, lb) = (
        ca.devices().await.unwrap().listen.unwrap(),
        cb.devices().await.unwrap().listen.unwrap(),
    );
    ca.connect_device(&lb).await.unwrap();
    cb.connect_device(&la).await.unwrap();
    share_folder(&a, &b).await;
    let both = [&a, &b];
    std::fs::write(a.path("qr-from-a.txt"), "hello via qr").unwrap();
    expect_file(&b, &both, "qr-from-a.txt", Some("hello via qr")).await;
    std::fs::write(b.path("qr-from-b.txt"), "hi back via qr").unwrap();
    expect_file(&a, &both, "qr-from-b.txt", Some("hi back via qr")).await;
}

/// `len` bytes that neither compress nor repeat (nor match another `seed`'s), so every one of
/// them has to be sent.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed + 1);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// A speed limit holds what the devices send each other: the receiver's limit for receiving, the
/// sender's for sending. It can be changed while a transfer waits, and the daemon still answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_speed_limit_holds_a_transfer_between_devices() {
    let (_root, a, b) = two().await;
    pair(&a, &b).await;
    share_folder(&a, &b).await;
    let (ca, cb) = (a.client().await, b.client().await);

    for (n, (limited, key)) in (0..).zip([(&cb, "speed_limit_down"), (&ca, "speed_limit_up")]) {
        // 2 MiB at 256 KiB/s is about 8 seconds.
        limited.set_setting(key, "262144").await.unwrap();
        let body = noise(n, 2 << 20);
        let name = format!("held-{n}.bin");
        let started = std::time::Instant::now();
        std::fs::write(a.path(&name), &body).unwrap();
        arrives(&a, &b, &name, &body).await;
        let took = started.elapsed();
        assert!(took >= Duration::from_secs(6), "{key}: arrived after {took:?}");
        limited.set_setting(key, "0").await.unwrap();

        // At the lowest limit, 8 MiB takes a minute; the limit is lifted while it waits.
        limited.set_setting(key, "131072").await.unwrap();
        let body = noise(n + 2, 8 << 20);
        let name = format!("lifted-{n}.bin");
        std::fs::write(a.path(&name), &body).unwrap();
        for _ in 0..10 {
            a.sync_now().await;
            b.sync_now().await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        assert!(!b.path(&name).exists(), "{key}: not through at the lowest limit");
        let asked = std::time::Instant::now();
        limited.status().await.unwrap();
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "{key}: {:?}",
            asked.elapsed()
        );
        limited.set_setting(key, "0").await.unwrap();
        let lifted = std::time::Instant::now();
        arrives(&a, &b, &name, &body).await;
        assert!(
            lifted.elapsed() < Duration::from_secs(40),
            "{key}: {:?} after the limit was lifted",
            lifted.elapsed()
        );
    }
}

/// Waits until `name` on `to` holds `body`, without printing the bytes on a failure.
async fn arrives(from: &Device, to: &Device, name: &str, body: &[u8]) {
    support::eventually(&format!("{name} on {}", to.name), &[from, to], || async {
        if std::fs::read(to.path(name)).ok().as_deref() == Some(body) {
            return Some(());
        }
        from.sync_now().await;
        to.sync_now().await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        None
    })
    .await;
}

/// Many deletions between two services (docs/DEVICE_SYNC.md §4.1), both ways round.
#[tokio::test(flavor = "multi_thread")]
async fn many_deletions_on_one_device_wait_for_an_answer_on_it() {
    let (_root, a, mut b) = two().await;
    share_many(&a, &b, 100).await;
    remove_many(&b, 100).await;
    asks(&b, &[&a, &b], 100).await;
    some_rounds(&[&a, &b]).await;
    assert_eq!((100, 0), (how_many(&a), how_many(&b)));
    b.restart().await;
    asks(&b, &[&a, &b], 100).await;
    assert_eq!((100, 0), (how_many(&a), how_many(&b)));
    let c = b.client().await;
    let id = &folder_id(&b).await;
    c.restore_deletions(id).await.unwrap();
    has(&b, &[&a, &b], 100).await;
    assert!(!c.pair(id).await.unwrap().unwrap().status.pending_approval);

    remove_many(&a, 85).await;
    asks(&a, &[&a, &b], 85).await;
    a.client().await.approve_once(&folder_id(&a).await).await.unwrap();
    has(&b, &[&a, &b], 15).await;
    for d in [&a, &b] {
        let p = d.client().await.pair(&folder_id(d).await).await.unwrap().unwrap();
        assert!(!p.status.pending_approval, "{}", d.name);
    }
}

/// While a file is copied both services say the folder is syncing, the one that gets it with numbers,
/// and neither says "up to date" before it is there. A pause ends it.
#[tokio::test(flavor = "multi_thread")]
async fn both_devices_say_syncing_until_a_file_is_there_and_a_pause_ends_it() {
    use wasl_proto::FolderState::{Synced, Syncing};
    let (_root, a, b) = two().await;
    pair(&a, &b).await;
    share_folder(&a, &b).await;
    let (ca, cb) = (a.client().await, b.client().await);
    std::fs::write(a.path("first.txt"), "first").unwrap();
    expect_file(&b, &[&a, &b], "first.txt", Some("first")).await;

    cb.set_setting("speed_limit_down", "524288").await.unwrap();
    std::fs::write(a.path("big.bin"), noise(1, 3 << 20)).unwrap();
    let (mut here, mut there, mut last) = (0, 0, 0);
    let mut before = false;
    for _ in 0..300 {
        let from = ca.status().await.unwrap().pairs.remove(0).status.unwrap();
        let to = cb.status().await.unwrap().pairs.remove(0);
        let arrived = b.path("big.bin").exists();
        if let Some(p) = &to.progress {
            // One answer is put together while the run goes on: the state may be a moment older.
            let state = to.status.as_ref().map(|s| s.state);
            assert!(!before || state == Some(Syncing), "{state:?}");
            assert_eq!(3 << 20, p.bytes_total);
            assert!(p.bytes_done >= last, "{} after {last}", p.bytes_done);
            last = p.bytes_done;
            here += 1;
        }
        before = to.progress.is_some();
        if from.words.key == "folder.sending" {
            assert_eq!(Syncing, from.state);
            there += 1;
        }
        assert!(here == 0 || arrived || from.state != Synced, "{from:?}");
        if arrived {
            break;
        }
        a.sync_now().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(here > 5 && there > 5, "syncing: {here} times on B, {there} on A");
    support::eventually("both up to date", &[&a, &b], || async {
        for c in [&ca, &cb] {
            let now = c.status().await.unwrap().pairs.remove(0).status.unwrap();
            if now.state != Synced {
                return None;
            }
        }
        Some(())
    })
    .await;

    std::fs::write(a.path("bigger.bin"), noise(2, 20 << 20)).unwrap();
    support::eventually("B fetching", &[&a, &b], || async {
        a.sync_now().await;
        let now = cb.status().await.unwrap().pairs.remove(0);
        now.progress.filter(|p| p.bytes_done > 0).map(|_| ())
    })
    .await;
    cb.set_paused(&support::folder_id(&b).await, true, None)
        .await
        .unwrap();
    // At once, and it stays so: the run has really ended.
    for _ in 0..2 {
        let now = cb.status().await.unwrap().pairs.remove(0);
        assert!(!now.running && now.progress.is_none(), "{now:?}");
        assert_eq!("folder.paused", now.status.unwrap().words.key);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    assert!(!b.path("bigger.bin").exists());
}

/// Whether `d` says that it is connected to its one other device.
async fn says_connected(d: &Device) -> bool {
    let known = d.client().await.devices().await.unwrap().devices;
    known.iter().any(|x| !x.this_device && x.connected)
}

/// Both say they are connected and a new file made on each reaches the other one, nobody doing
/// anything. It takes about 6 seconds, as on devices that were never apart (wasl#184: a minute, or
/// never); more is left for a slow machine.
async fn in_touch_again(a: &Device, b: &Device, when: &str) {
    let start = std::time::Instant::now();
    let name = |d: &Device| format!("{} {when}.txt", d.name);
    for d in [a, b] {
        std::fs::write(d.path(&name(d)), "new").unwrap();
    }
    loop {
        let here = (a.path(&name(b)).exists(), b.path(&name(a)).exists());
        let say = (says_connected(a).await, says_connected(b).await);
        if here == (true, true) && say == (true, true) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{when}: files here {here:?}, connected {say:?}\n{}\n{}",
            a.logs(),
            b.logs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Each of the two is killed and started again in turn. `same_port`: as an installed one; otherwise
/// it is somewhere else after each start, as when another program holds its port.
async fn each_starts_again(first: &str, same_port: bool) {
    let root = tempfile::tempdir().unwrap();
    let (mut a, mut b) = if same_port {
        (
            Device::start_with_a_port(CURRENT, root.path(), "A").await,
            Device::start_with_a_port(CURRENT, root.path(), "B").await,
        )
    } else {
        (
            Device::start(CURRENT, root.path(), "A").await,
            Device::start(CURRENT, root.path(), "B").await,
        )
    };
    pair(&a, &b).await;
    share_folder(&a, &b).await;
    in_touch_again(&a, &b, "at first").await;
    for n in 0..2 {
        let d = if (first == "A") == (n == 0) {
            &mut a
        } else {
            &mut b
        };
        d.restart().await;
        let when = format!("after {} started again", d.name);
        in_touch_again(&a, &b, &when).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_goes_each_way_after_the_inviting_and_then_the_joined_device_was_killed() {
    each_starts_again("A", true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_goes_each_way_after_the_joined_and_then_the_inviting_device_was_killed() {
    each_starts_again("B", true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_goes_each_way_after_each_device_was_killed_and_came_back_at_another_port() {
    each_starts_again("B", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_quits_is_shown_as_gone_and_a_file_goes_each_way_when_it_is_back() {
    let root = tempfile::tempdir().unwrap();
    let a = Device::start_with_a_port(CURRENT, root.path(), "A").await;
    let mut b = Device::start_with_a_port(CURRENT, root.path(), "B").await;
    pair(&a, &b).await;
    share_folder(&a, &b).await;
    b.client().await.shutdown().await.unwrap();
    let quit = std::time::Instant::now();
    while says_connected(&a).await {
        assert!(quit.elapsed() < Duration::from_secs(10), "{}", a.logs());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    b.restart().await;
    in_touch_again(&a, &b, "after it was back").await;
}
