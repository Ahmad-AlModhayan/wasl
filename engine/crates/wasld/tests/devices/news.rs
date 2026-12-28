//! What changed here while another device was away reaches it as soon as it is back, also after a
//! restart or a crash of either, and devices that have nothing new for each other say nothing.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Instant;

/// How soon a change is to arrive once the devices are connected. An idle folder runs by itself
/// only after its interval, which is minutes away.
const SOON: Duration = Duration::from_secs(10);

/// Runs what `d` asks for, as the daemon's server does, until it stops. Counts the runs.
pub(super) fn serve(d: &Arc<Daemon>) -> Arc<AtomicUsize> {
    let runs = Arc::new(AtomicUsize::new(0));
    let (mut asked, d, n) = (d.take_notifications().unwrap(), d.clone(), runs.clone());
    tokio::spawn(async move {
        while let Some(id) = asked.recv().await {
            let (d, n) = (d.clone(), n.clone());
            tokio::spawn(async move {
                n.fetch_add(1, SeqCst);
                d.run(&id, Trigger::Instant).await;
            });
        }
    });
    runs
}

/// Puts each of `others` in `a`'s group. Nobody is connected.
fn group(a: &Node, others: &[&Node]) {
    let da = a.daemon.devices.clone().unwrap();
    for (n, o) in (1..).zip(others) {
        let d = o.daemon.devices.clone().unwrap();
        da.add_member(d.public_key(), &d.name(), n).unwrap();
    }
    for o in others {
        let d = o.daemon.devices.clone().unwrap();
        d.join(&da.group_ops(), &da.public_key()).unwrap();
    }
}

async fn dial(from: &Daemon, to: &Daemon) {
    let (from, to) = (from.devices.clone().unwrap(), to.devices.clone().unwrap());
    assert_eq!(to.id(), from.connect(to.local_addr().unwrap()).await.unwrap());
}

/// Waits until `n` has `file`, and prints how long that took since `from`.
async fn arrives(n: &Node, file: &str, from: Instant) {
    while !n.root.join(file).exists() {
        assert!(from.elapsed() < SOON, "{file} hasn't come after {SOON:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    println!("{file} came after {} ms", from.elapsed().as_millis());
}

/// Waits until none of `runs` went up for three seconds; how many there were then.
async fn quiet(runs: &[Arc<AtomicUsize>]) -> usize {
    let sum = || runs.iter().map(|r| r.load(SeqCst)).sum::<usize>();
    let (begin, mut n, mut since) = (Instant::now(), sum(), Instant::now());
    while since.elapsed() < Duration::from_secs(3) {
        assert!(
            begin.elapsed() < Duration::from_secs(40),
            "still running: {n} runs"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        if sum() != n {
            (n, since) = (sum(), Instant::now());
        }
    }
    n
}

/// How much news `n` keeps, told to it or still to tell.
fn kept(n: &Node) -> i64 {
    let store = n.daemon.store.lock();
    let count = "SELECT COUNT(*) FROM device_news";
    store.connection().query_row(count, [], |r| r.get(0)).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_made_while_a_device_was_away_comes_when_it_is_back() {
    for changed_dials_first in [true, false] {
        let (a, b) = (node("Laptop"), node("Desktop"));
        group(&a, &[&b]);
        let runs = [serve(&a.daemon), serve(&b.daemon)];
        std::fs::write(a.root.join("new.txt"), "x").unwrap();
        a.daemon.run("p", Trigger::Instant).await;
        assert!(!b.root.join("new.txt").exists());

        let back = Instant::now();
        let (first, second) = if changed_dials_first { (&a, &b) } else { (&b, &a) };
        dial(&first.daemon, &second.daemon).await;
        // The device that is told may have no connection of its own to read over yet.
        tokio::time::sleep(Duration::from_millis(500)).await;
        dial(&second.daemon, &first.daemon).await;
        arrives(&b, "new.txt", back).await;
        let n = quiet(&runs).await;
        println!("{n} runs");
        assert!(n <= 4, "{n} runs for one file");
        assert_eq!((0, 0), (kept(&a), kept(&b)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_told_after_a_restart_of_the_device_it_was_made_on() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    group(&a, &[&b]);
    serve(&b.daemon);
    std::fs::write(a.root.join("new.txt"), "x").unwrap();
    a.daemon.run("p", Trigger::Instant).await;
    a.daemon.devices.as_ref().unwrap().close();
    let again = restarted(&a, "Laptop", |_| {});
    let back = Instant::now();
    dial(&again, &b.daemon).await;
    dial(&b.daemon, &again).await;
    arrives(&b, "new.txt", back).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_told_after_the_run_that_found_it_was_killed() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    group(&a, &[&b]);
    serve(&b.daemon);
    // A third device that never answers holds the run after its scan.
    let da = a.daemon.devices.clone().unwrap();
    let key = wasl_net::DeviceKey::generate().unwrap();
    da.add_member(key.public(), "Tablet", 9).unwrap();
    let at = "127.0.0.1:0".parse().unwrap();
    let c = wasl_net::Endpoint::bind(at, &key, Arc::new(|_| true)).unwrap();
    let asked = Arc::new(tokio::sync::Notify::new());
    c.serve(Arc::new(Slow(asked.clone())));
    da.connect(c.local_addr().unwrap()).await.unwrap();

    std::fs::write(a.root.join("new.txt"), "x").unwrap();
    let daemon = a.daemon.clone();
    let run = tokio::spawn(async move { daemon.run("p", Trigger::Instant).await });
    let held = tokio::time::timeout(Duration::from_secs(10), asked.notified()).await;
    held.expect("the run got to the third device");
    run.abort();
    let _ = run.await;
    da.close();
    let again = restarted(&a, "Laptop", |_| {});
    let back = Instant::now();
    dial(&again, &b.daemon).await;
    dial(&b.daemon, &again).await;
    arrives(&b, "new.txt", back).await;
}

/// The device that was told stops before it read anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_was_told_and_stopped_reads_when_it_is_connected_again() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    group(&a, &[&b]);
    let mut asked = b.daemon.take_notifications().unwrap();
    std::fs::write(a.root.join("new.txt"), "x").unwrap();
    dial(&a.daemon, &b.daemon).await;
    a.daemon.run("p", Trigger::Instant).await;
    assert_eq!(Some("p".to_owned()), asked.recv().await);
    b.daemon.devices.as_ref().unwrap().close();
    let again = restarted(&b, "Desktop", |_| {});
    serve(&again);
    let back = Instant::now();
    dial(&again, &a.daemon).await;
    arrives(&b, "new.txt", back).await;
}

/// The connection a folder's way takes comes later than a run waits for one.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_told_once_the_folders_way_has_a_connection() {
    let (a, b) = pair_up().await;
    serve(&b.daemon);
    find_by(&a, "tailscale").await.unwrap();
    std::fs::write(a.root.join("new.txt"), "x").unwrap();
    a.daemon.run("p", Trigger::Instant).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!b.root.join("new.txt").exists());
    let back = Instant::now();
    find_by(&a, "automatic").await.unwrap();
    arrives(&b, "new.txt", back).await;
}

/// The device that is told is the one whose folder waits for another way.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_told_another_way_is_read_once_the_way_chosen_there_has_a_connection() {
    let (a, b) = pair_up().await;
    let runs = [serve(&b.daemon)];
    find_by(&b, "tailscale").await.unwrap();
    quiet(&runs).await;
    let before = runs[0].load(SeqCst);
    std::fs::write(a.root.join("new.txt"), "x").unwrap();
    a.daemon.run("p", Trigger::Instant).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!b.root.join("new.txt").exists());
    assert_eq!(before, runs[0].load(SeqCst), "nothing to run for yet");
    let back = Instant::now();
    find_by(&b, "automatic").await.unwrap();
    arrives(&b, "new.txt", back).await;
}

/// While a folder waits for its preview nothing of it is given, so nothing of it is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_told_once_the_folder_was_started() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    group(&a, &[&b]);
    serve(&b.daemon);
    std::fs::write(a.root.join("new.txt"), "x").unwrap();
    a.daemon.run("p", Trigger::Instant).await;
    let hold = |on: bool| {
        let s = a.daemon.store.lock();
        let mut st = s.get_pair("p").unwrap().unwrap().status;
        st.hold_for_preview = on;
        s.set_pair_status("p", &st).unwrap();
    };
    hold(true);
    dial(&a.daemon, &b.daemon).await;
    dial(&b.daemon, &a.daemon).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!b.root.join("new.txt").exists());
    assert_eq!(1, kept(&a), "still to be told");
    hold(false);
    let back = Instant::now();
    a.daemon.run("p", Trigger::Instant).await;
    arrives(&b, "new.txt", back).await;
}

/// Two folders that sync with Drive too were started, and Drive doesn't work on either device: the approval stays
/// unused, and the two don't start each other over and over (wasl#208).
#[tokio::test(flavor = "multi_thread")]
async fn two_started_folders_whose_drive_side_fails_come_to_rest() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    group(&a, &[&b]);
    for n in [&a, &b] {
        let s = n.daemon.store.lock();
        s.set_pair_route("p", wasl_core::Route::DriveAndDevices).unwrap();
        let mut st = s.get_pair("p").unwrap().unwrap().status;
        (st.hold_for_preview, st.approve_once) = (true, true);
        s.set_pair_status("p", &st).unwrap();
    }
    let runs = [serve(&a.daemon), serve(&b.daemon)];
    dial(&a.daemon, &b.daemon).await;
    dial(&b.daemon, &a.daemon).await;
    a.daemon.run("p", Trigger::Manual).await;
    let n = quiet(&runs).await;
    assert!(n <= 4, "{n} runs");
    let st = a.daemon.store.lock().get_pair("p").unwrap().unwrap().status;
    assert!(st.hold_for_preview && st.approve_once, "Drive never took it");
}

/// What can't be read any more doesn't run the folder at every connection from then on.
#[tokio::test(flavor = "multi_thread")]
async fn news_of_a_folder_that_is_no_longer_shared_goes() {
    for other_stopped in [true, false] {
        let (a, b) = (node("Laptop"), node("Desktop"));
        group(&a, &[&b]);
        let runs = [serve(&b.daemon)];
        let id = a.daemon.devices.as_ref().unwrap().id().to_string();
        b.daemon.store.lock().note_news_from("p", &id).unwrap();
        let stopped = if other_stopped { &a } else { &b };
        let none = stopped.daemon.store.lock().set_share_scope("p", false, &[]);
        none.unwrap();
        dial(&b.daemon, &a.daemon).await;
        quiet(&runs).await;
        assert_eq!(0, kept(&b), "the other device stopped: {other_stopped}");
    }
}

/// A sync that the other device broke off goes on when it is connected again, though it said nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_that_was_broken_off_goes_on_when_the_device_is_back() {
    let b = node("Desktop");
    let (c, _) = with_lists(&b, &[false, true]).await;
    let run = b.daemon.run("p", Trigger::Schedule).await;
    assert_eq!(RunStatus::Partial, run.status, "{:?}", run.message);
    let d = b.daemon.devices.clone().unwrap();
    d.end_usual_connection(&d.connected()[0]);
    eventually("C is gone", || d.connected().is_empty()).await;
    let mut asked = b.daemon.take_notifications().unwrap();
    d.connect(c.local_addr().unwrap()).await.unwrap();
    // Well before the 15 seconds of the first retry.
    let next = tokio::time::timeout(Duration::from_secs(5), asked.recv()).await;
    assert_eq!(Ok(Some("p".to_owned())), next);
    b.daemon.run("p", Trigger::Instant).await;
    assert_eq!(0, kept(&b), "read now");
}

#[tokio::test(flavor = "multi_thread")]
async fn three_devices_that_meet_again_stop_talking() {
    let (a, b, c) = (node("Laptop"), node("Desktop"), node("Tablet"));
    group(&a, &[&b, &c]);
    let all = [&a, &b, &c];
    let runs = all.map(|n| serve(&n.daemon));
    // Each has news for both others.
    for (i, n) in all.iter().enumerate() {
        std::fs::write(n.root.join(format!("{i}.txt")), "x").unwrap();
        std::fs::write(n.root.join("same.txt"), "the same").unwrap();
        n.daemon.run("p", Trigger::Instant).await;
    }
    let back = Instant::now();
    for (from, to) in [(&a, &b), (&b, &a), (&b, &c), (&c, &b), (&a, &c), (&c, &a)] {
        dial(&from.daemon, &to.daemon).await;
    }
    for n in all {
        for i in 0..3 {
            arrives(n, &format!("{i}.txt"), back).await;
        }
    }
    let met = quiet(&runs).await;
    println!("three devices with news for each other: {met} runs");
    // One change, everyone there.
    std::fs::write(a.root.join("one.txt"), "x").unwrap();
    let changed = Instant::now();
    a.daemon.run("p", Trigger::Instant).await;
    for n in [&b, &c] {
        arrives(n, "one.txt", changed).await;
    }
    let one = quiet(&runs).await - met;
    println!("one change among three: {one} runs");
    // Nothing changed: a run says nothing to anyone.
    for n in all {
        n.daemon.run("p", Trigger::Instant).await;
    }
    assert_eq!(met + one, quiet(&runs).await, "told of nothing");
    assert!(met <= 18, "{met} runs until quiet");
    assert!(one <= 6, "{one} runs for one change");
    assert!(all.iter().all(|n| kept(n) == 0));
}
