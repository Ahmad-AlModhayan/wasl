//! A folder's chosen way ([`wasl_core::FindBy`]) while files move, and what a folder says when only
//! one of its devices chose. Each device has a home, a Tailscale and an internet address on
//! loopback, with a relay in front of each that counts what goes through it and can be slow.

use super::*;
use serde_json::{Value, json};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Instant;
use tokio::net::UdpSocket;

const HOME: &str = "127.0.0.2";
const TAILSCALE: &str = "127.0.0.3";
const INTERNET: &str = "127.0.0.4";

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn nets() -> wasl_net::Nets {
    at("203.0.113.77", true)
        .with_one_as(ip(HOME), ip("192.168.1.2"))
        .with_one_as(ip(TAILSCALE), ip("100.101.2.3"))
        .with_one_as(ip(INTERNET), ip("203.0.113.9"))
}

fn devices(n: &Node) -> Arc<wasl_devices::Devices> {
    n.daemon.devices.clone().unwrap()
}

/// Lets through `rate` bytes a second (0: all), and counts them.
#[derive(Default)]
struct Meter {
    bytes: AtomicU64,
    rate: AtomicU64,
    free_at: Mutex<Option<Instant>>,
}

impl Meter {
    async fn pass(&self, n: usize) {
        let rate = self.rate.load(SeqCst);
        if rate > 0 {
            let now = Instant::now();
            let until = {
                let mut free_at = self.free_at.lock().unwrap();
                let from = free_at.unwrap_or(now).max(now - Duration::from_millis(30));
                *free_at.insert(from + Duration::from_secs_f64(n as f64 / rate as f64))
            };
            if until > now + Duration::from_millis(20) {
                tokio::time::sleep_until(until.into()).await;
            }
        }
        self.bytes.fetch_add(n as u64, SeqCst);
    }
}

/// A device as one other finds it on one network.
struct Way {
    addr: SocketAddr,
    meter: Arc<Meter>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl Way {
    async fn new(ip: &str, to: &Node) -> Way {
        let to = devices(to).local_addr().unwrap();
        let front = Arc::new(UdpSocket::bind((ip, 0)).await.unwrap());
        let back = Arc::new(UdpSocket::bind((ip, 0)).await.unwrap());
        let addr = front.local_addr().unwrap();
        let meter = Arc::new(Meter::default());
        let asker = Arc::new(Mutex::new(None));
        let there = {
            let (front, back) = (front.clone(), back.clone());
            let (meter, asker) = (meter.clone(), asker.clone());
            tokio::spawn(async move {
                let mut buf = vec![0; 65_536];
                loop {
                    if let Ok((n, from)) = front.recv_from(&mut buf).await {
                        *asker.lock().unwrap() = Some(from);
                        meter.pass(n).await;
                        let _ = back.send_to(&buf[..n], to).await;
                    }
                }
            })
        };
        let counted = meter.clone();
        let here = tokio::spawn(async move {
            let mut buf = vec![0; 65_536];
            loop {
                if let Ok((n, _)) = back.recv_from(&mut buf).await {
                    counted.pass(n).await;
                    let asker: Option<SocketAddr> = *asker.lock().unwrap();
                    if let Some(asker) = asker {
                        let _ = front.send_to(&buf[..n], asker).await;
                    }
                }
            }
        });
        Way {
            addr,
            meter,
            tasks: [there, here],
        }
    }

    fn carried(&self) -> u64 {
        self.meter.bytes.load(SeqCst)
    }
}

impl Drop for Way {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
    }
}

/// Two devices of one group with the folder on both, which may use the internet.
fn two() -> (Node, Node) {
    let [a, b] = ["Laptop", "Desktop"].map(|name| {
        let n = node_with(name, |c| c.nets = nets());
        let mut p = n.daemon.store.lock().get_pair("p").unwrap().unwrap();
        p.reach = wasl_core::Reach::LanAndInternet;
        n.daemon.store.lock().update_pair(&p).unwrap();
        n
    });
    let (da, db) = (devices(&a), devices(&b));
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    (a, b)
}

/// Another folder on both that may use the internet, so a connection over it stays open.
fn share_another(nodes: [&Node; 2]) {
    for n in nodes {
        let root = n.data.with_file_name("other");
        std::fs::create_dir_all(&root).unwrap();
        let mut pair = Pair::new("other", "Other", root.to_str().unwrap());
        pair.route = Route::Devices;
        pair.reach = wasl_core::Reach::LanAndInternet;
        let s = n.daemon.store.lock();
        s.create_pair(&pair).unwrap();
        s.set_share_id("other", &ShareId([9; 16]).to_hex()).unwrap();
    }
}

/// Bytes that no compression makes fewer.
fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15_u64;
    let words = std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    });
    words.take(n / 8).flatten().collect()
}

const SIZE: usize = 30_000_000;
/// What the way left may still carry: packets on the network, and what keeps a connection open.
const REST: u64 = 1_000_000;

fn has_the_file(n: &Node) -> bool {
    std::fs::read(n.root.join("big.bin")).is_ok_and(|b| b == noise(SIZE))
}

/// What a choice in the middle of a transfer led to.
struct Middle {
    a: Node,
    b: Node,
    old: Way,
    _new: Way,
    /// Bytes the old way carried in the two seconds after the choice, and the other in all.
    old_after: u64,
    new_after: u64,
}

/// A takes a big file from B over `old`, held to 5 MB a second. After 3 MB one of them saves `change`.
/// Two seconds later A finds B at `new` too, where a nearer connection may end the old one by itself.
async fn choice_in_the_middle(old: &str, new: &str, change: Value, at_a: bool) -> Middle {
    change_in_the_middle(two(), old, new, change, at_a).await
}

async fn change_in_the_middle(
    (a, b): (Node, Node),
    old: &str,
    new: &str,
    change: Value,
    at_a: bool,
) -> Middle {
    share_another([&a, &b]);
    let (old, new) = (Way::new(old, &b).await, Way::new(new, &b).await);
    old.meter.rate.store(5_000_000, SeqCst);
    devices(&a).connect(old.addr).await.unwrap();
    std::fs::write(b.root.join("big.bin"), noise(SIZE)).unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    let start = old.carried();
    let choose = async {
        while old.carried() < start + 3_000_000 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        save(if at_a { &a } else { &b }, change).await.unwrap();
        let then = old.carried();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let more = old.carried() - then;
        let _ = devices(&a).connect(new.addr).await;
        more
    };
    let both = async { tokio::join!(a.daemon.run("p", Trigger::Manual), choose) };
    let (outcome, old_after) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .expect("the run ends");
    let new_after = new.carried();
    println!("after the choice: {old_after} bytes the way left, {new_after} the other");
    assert!(
        matches!(outcome.status, RunStatus::Success | RunStatus::Skipped),
        "no mistake is shown: {outcome:?}"
    );
    Middle {
        a,
        b,
        old,
        _new: new,
        old_after,
        new_after,
    }
}

async fn asking_side(old: &str, new: &str, by: &str) {
    let m = choice_in_the_middle(old, new, json!({ "find_by": by }), true).await;
    assert!(
        m.old_after < REST,
        "{} bytes went on over the way left",
        m.old_after
    );
    assert!(has_the_file(&m.a), "it goes on over the way chosen");
    assert!(m.new_after > 25_000_000, "{}", m.new_after);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_sync_leaves_tailscale_when_home_is_chosen_where_it_runs() {
    asking_side(TAILSCALE, HOME, "home_network").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_sync_leaves_the_internet_when_tailscale_is_chosen_where_it_runs() {
    asking_side(INTERNET, TAILSCALE, "tailscale").await;
}

async fn serving_side(old: &str, new: &str, by: &str) {
    let m = choice_in_the_middle(old, new, json!({ "find_by": by }), false).await;
    assert!(
        m.old_after < REST,
        "{} bytes went on over the way left",
        m.old_after
    );
    // The same choice on both, as the words ask for.
    let before = m.old.carried();
    find_by(&m.a, by).await.unwrap();
    for _ in 0..20 {
        m.a.daemon.run("p", Trigger::Manual).await;
        if m.a.root.join("big.bin").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(has_the_file(&m.a));
    assert!(m.old.carried() - before < REST);
    assert_eq!(None, note(&m.a));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_served_over_tailscale_is_cut_when_home_is_chosen_there() {
    serving_side(TAILSCALE, HOME, "home_network").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_served_over_the_internet_is_cut_when_tailscale_is_chosen_there() {
    serving_side(INTERNET, TAILSCALE, "tailscale").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_sync_goes_on_when_its_connection_fits_the_choice() {
    let m = choice_in_the_middle(TAILSCALE, HOME, json!({ "find_by": "tailscale" }), true).await;
    assert!(has_the_file(&m.a));
    assert!(m.old_after > 5_000_000 && m.new_after < REST);
}

/// The way and the reach in one save, on the device that serves: all that was asked for before it
/// stops, however much that is.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_served_is_cut_when_one_save_changes_the_way_and_the_reach() {
    use wasl_net::PeerLink as _;
    let (a, b) = two();
    share_another([&a, &b]);
    let way = Way::new(INTERNET, &b).await;
    std::fs::write(b.root.join("big.bin"), noise(SIZE)).unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    let key = devices(&b).public_key();
    let trust = Arc::new(move |pk: &[u8; 32]| *pk == key);
    let link = devices(&a)
        .endpoint()
        .connect_trusting(way.addr, trust)
        .await
        .unwrap();
    let page = link.changes_since(SHARE, 0, 10).await.unwrap();
    let file = page.entries.iter().find(|(name, _)| name == "big.bin").unwrap();
    let hex = file.1.hash.clone().unwrap();
    let hash = std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap());
    let list = link.chunk_list(SHARE, "big.bin", hash).await.unwrap();
    way.meter.rate.store(5_000_000, SeqCst);
    let start = way.carried();
    let mut asked = tokio::task::JoinSet::new();
    for chunk in list.chunks {
        let link = link.clone();
        asked.spawn(async move { link.chunk(SHARE, chunk.hash).await });
    }
    while way.carried() < start + 3_000_000 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    save(&b, json!({ "find_by": "home_network", "reach": "lan" }))
        .await
        .unwrap();
    let then = way.carried();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = way.carried() - then;
    assert!(after < REST, "{after} bytes went on over the way left");
    let answers = asked.join_all().await;
    assert!(answers.contains(&Err(wasl_net::PeerError::NotShared)));
    assert!(link.is_open(), "the other folder may still use it");
}

/// The same save in the middle of a run: neither device shows a mistake, both say why.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_cut_by_a_save_of_the_way_and_the_reach_says_why() {
    let change = json!({ "find_by": "home_network", "reach": "lan" });
    let m = choice_in_the_middle(INTERNET, INTERNET, change, false).await;
    assert!(m.old_after < REST, "{} bytes went on", m.old_after);
    assert_eq!(Some("folder.refused_way"), note(&m.a).as_deref());
    // B says it of a device it is connected to.
    let home_of_a = Way::new(HOME, &m.a).await;
    devices(&m.b).connect(home_of_a.addr).await.unwrap();
    assert_eq!(Some("folder.asked_another_way"), note(&m.b).as_deref());
}

/// And on the device that asks: automatic takes every connection, but not over the internet any more.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_sync_stops_when_one_save_changes_the_way_and_the_reach() {
    let (a, b) = two();
    // B's internet address, as `nets` has it.
    find_by(&a, "203.0.113.9:9").await.unwrap();
    let change = json!({ "find_by": "automatic", "reach": "lan" });
    let m = change_in_the_middle((a, b), INTERNET, INTERNET, change, true).await;
    assert!(m.old_after < REST, "{} bytes went on", m.old_after);
    assert!(!has_the_file(&m.a));
}

/// The scan finds a new file, and another way is chosen before the other device is told of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_is_told_also_when_the_choice_changes_meanwhile() {
    let (a, b) = two();
    let (tailscale, home) = (Way::new(TAILSCALE, &b).await, Way::new(HOME, &b).await);
    devices(&a).connect(tailscale.addr).await.unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    let mut told = b.daemon.take_notifications().unwrap();
    std::fs::write(a.root.join("new"), b"new").unwrap();
    // So slow that the run is still asking B what it shares.
    tailscale.meter.rate.store(100, SeqCst);
    let choose = async {
        let found = || a.daemon.store.lock().index_totals("p").unwrap();
        while found().is_none_or(|(files, _)| files == 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        while told.try_recv().is_ok() {}
        find_by(&a, "home_network").await.unwrap();
        devices(&a).connect(home.addr).await.unwrap();
    };
    tokio::join!(a.daemon.run("p", Trigger::Instant), choose);
    let heard = tokio::time::timeout(Duration::from_secs(5), told.recv()).await;
    assert_eq!(Ok(Some("p".to_owned())), heard);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_choice_taken_back_at_once_goes_on_over_the_connection_that_fits() {
    let (a, b) = two();
    let way = Way::new(TAILSCALE, &b).await;
    way.meter.rate.store(5_000_000, SeqCst);
    devices(&a).connect(way.addr).await.unwrap();
    std::fs::write(b.root.join("big.bin"), noise(SIZE)).unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    let start = way.carried();
    let choose = async {
        while way.carried() < start + 3_000_000 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        find_by(&a, "home_network").await.unwrap();
        // The run waits for a connection at home by then.
        tokio::time::sleep(Duration::from_millis(500)).await;
        find_by(&a, "automatic").await.unwrap();
        way.meter.rate.store(0, SeqCst);
    };
    let (outcome, ()) = tokio::join!(a.daemon.run("p", Trigger::Manual), choose);
    assert_eq!(RunStatus::Success, outcome.status, "{outcome:?}");
    assert!(has_the_file(&a));
}

/// A previews B's many files over a slow connection, and B chooses another way in the middle.
async fn preview_cut_by_the_other(a: &Node, b: &Node) -> Result<wasl_engine::Preview, wasl_ipc::RemoteError> {
    let way = many_files_over(a, b, TAILSCALE, 100_000).await;
    let choose = choose_after(&way, b, json!({ "find_by": "home_network" }));
    let (preview, ()) = tokio::join!(preview_of(a), choose);
    assert_eq!(Some("folder.refused_way"), note(a).as_deref());
    preview
}

/// B has many files, and A reaches it over `net`, which carries `rate` bytes a second.
async fn many_files_over(a: &Node, b: &Node, net: &str, rate: u64) -> Way {
    let way = Way::new(net, b).await;
    devices(a).connect(way.addr).await.unwrap();
    for i in 0..2000 {
        std::fs::write(b.root.join(format!("of B {i:0>64}")), b"b").unwrap();
    }
    b.daemon.run("p", Trigger::Manual).await;
    way.meter.rate.store(rate, SeqCst);
    way
}

/// `change` is saved on `n` once `way` has carried some of the list of files.
async fn choose_after(way: &Way, n: &Node, change: Value) {
    let start = way.carried();
    while way.carried() < start + 50_000 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    save(n, change).await.unwrap();
}

/// No other folder keeps the connection open, and it is so slow that it is closed before the other
/// device can be asked why: the reason comes with its end.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_closed_with_the_choice_still_says_why() {
    let home_only = json!({ "find_by": "home_network", "reach": "lan" });
    for preview in [true, false] {
        let (a, b) = two();
        let way = many_files_over(&a, &b, INTERNET, 60_000).await;
        let choose = choose_after(&way, &b, home_only.clone());
        if preview {
            tokio::join!(refused_as(&a, "folder.refused_way", Some("Desktop")), choose);
        } else {
            let (run, ()) = tokio::join!(a.daemon.run("p", Trigger::Manual), choose);
            assert!(
                !matches!(run.status, RunStatus::Partial | RunStatus::Failed),
                "{run:?}"
            );
        }
        eventually("the connection is closed", || devices(&a).connected().is_empty()).await;
        assert_eq!(Some("folder.refused_way"), note(&a).as_deref());
        synced_before(&a);
        assert_eq!("folder.refused_way", folder_now(&a).words.key);
    }
}

/// So nothing but its devices holds the folder.
fn synced_before(n: &Node) {
    let s = n.daemon.store.lock();
    let mut p = s.get_pair("p").unwrap().unwrap();
    p.status.last_success_at = Some(1);
    p.status.hold_for_preview = false;
    s.set_pair_status("p", &p.status).unwrap();
}

/// Nothing runs while the other device closes the connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_closed_in_a_quiet_moment_says_why() {
    let (a, b) = two();
    let way = Way::new(INTERNET, &b).await;
    devices(&a).connect(way.addr).await.unwrap();
    synced_before(&a);
    save(&b, json!({ "find_by": "home_network", "reach": "lan" }))
        .await
        .unwrap();
    eventually("the connection is closed", || devices(&a).connected().is_empty()).await;
    eventually("it says why", || folder_now(&a).words.key == "folder.refused_way").await;
    refused_as(&a, "folder.refused_way", Some("Desktop")).await;
}

/// The connection that ends was there for another folder: this one still syncs at home.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_still_syncs_another_way_is_not_said_to_be_refused() {
    let (a, b) = two();
    share_another([&a, &b]);
    let (home, internet) = (Way::new(HOME, &b).await, Way::new(INTERNET, &b).await);
    let address = "203.0.113.9:9".to_owned();
    for (n, by) in [
        (&a, wasl_core::FindBy::Address { address }),
        (&b, wasl_core::FindBy::HomeNetwork),
    ] {
        let s = n.daemon.store.lock();
        let mut other = s.get_pair("other").unwrap().unwrap();
        if by == wasl_core::FindBy::HomeNetwork {
            other.reach = wasl_core::Reach::Lan;
        }
        other.find_by = by;
        s.update_pair(&other).unwrap();
    }
    devices(&a).connect(home.addr).await.unwrap();
    devices(&a).connect(internet.addr).await.unwrap();
    assert_eq!(1, devices(&a).further_connections());
    save(&b, json!({ "find_by": "home_network", "reach": "lan" }))
        .await
        .unwrap();
    eventually("it is closed", || devices(&a).further_connections() == 0).await;
    // Time to take in what came with its end.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(None, note(&a));
}

/// A refusal is forgotten once the other device lists the folder again.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_taken_back_is_not_the_reason_later() {
    let (a, b) = two();
    let way = Way::new(TAILSCALE, &b).await;
    devices(&a).connect(way.addr).await.unwrap();
    find_by(&b, "home_network").await.unwrap();
    refused_as(&a, "folder.refused_way", Some("Desktop")).await;
    find_by(&b, "automatic").await.unwrap();
    preview_of(&a).await.unwrap();
    devices(&b).close();
    eventually("B is gone", || devices(&a).connected().is_empty()).await;
    refused_as(&a, "wait.device_not_connected", Some("Desktop")).await;
    assert_ne!(Some("folder.refused_way"), note(&a).as_deref());
}

/// The connection ends the same way when the folder is switched off there, or only taken off the
/// internet: nobody chose a way then, and nothing is said about one.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_closed_for_something_else_says_nothing_about_a_way() {
    for change in [json!({ "enabled": false }), json!({ "reach": "lan" })] {
        let (a, b) = two();
        let way = many_files_over(&a, &b, INTERNET, 60_000).await;
        let choose = choose_after(&way, &b, change);
        let (refused, ()) = tokio::join!(preview_of(&a), choose);
        let key = refused.unwrap_err().entry.expect("words of the catalogue").key;
        assert!(key.starts_with("wait."), "{key}");
        eventually("the connection is closed", || devices(&a).connected().is_empty()).await;
        assert_ne!(Some("folder.refused_way"), note(&a).as_deref());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preview_cut_by_the_other_device_says_what_a_run_says() {
    let (a, b) = two();
    let refused = preview_cut_by_the_other(&a, &b).await.unwrap_err();
    let entry = refused.entry.expect("words of the catalogue");
    assert_eq!("folder.refused_way", entry.key);
    assert_eq!(Some("Desktop"), entry.values.device.as_deref());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preview_cut_by_one_device_goes_on_with_the_others() {
    let (a, b) = two();
    let c = node_with("Tablet", |c| c.nets = nets());
    let (da, dc) = (devices(&a), devices(&c));
    da.add_member(dc.public_key(), "Tablet", 2).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    let home = Way::new(HOME, &c).await;
    da.connect(home.addr).await.unwrap();
    std::fs::write(c.root.join("from_c"), b"c").unwrap();
    c.daemon.run("p", Trigger::Manual).await;
    let seen = format!("{:?}", preview_cut_by_the_other(&a, &b).await.unwrap());
    assert!(seen.contains("from_c") && !seen.contains("of B"), "{seen}");
}

/// The apps released so far save a whole folder without the choice, which they don't know.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_by_an_app_that_does_not_know_the_choice_keeps_it() {
    let a = node("Phone");
    find_by(&a, "home_network").await.unwrap();
    let stored = || a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    for (knows, by) in [(false, "home_network"), (true, "automatic")] {
        let mut pair = serde_json::to_value(stored()).unwrap();
        pair["name"] = "Songs".into();
        if knows {
            pair["find_by"] = "automatic".into();
        } else {
            pair.as_object_mut().unwrap().remove("find_by").unwrap();
        }
        let request = serde_json::to_value(wasl_ipc::Request::UpdatePair {
            pair: stored().into(),
            lang: None,
        });
        let mut request = request.unwrap();
        *request.pointer_mut("/pair").unwrap() = pair;
        let request: wasl_ipc::Request = serde_json::from_value(request).unwrap();
        a.daemon.handle(request).await.unwrap();
        let now = stored();
        assert_eq!(("Songs", by), (now.name.as_str(), now.find_by.as_str()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn both_devices_say_that_only_one_of_them_chose() {
    let (a, b) = two();
    let (home, tailscale) = (Way::new(HOME, &b).await, Way::new(TAILSCALE, &b).await);
    let home_of_a = Way::new(HOME, &a).await;
    devices(&a).connect(home.addr).await.unwrap();
    devices(&b).connect(home_of_a.addr).await.unwrap();
    find_by(&a, "tailscale").await.unwrap();
    devices(&a).connect(tailscale.addr).await.unwrap();
    std::fs::write(a.root.join("from_a"), b"a").unwrap();
    std::fs::write(b.root.join("from_b"), b"b").unwrap();
    for _ in 0..2 {
        b.daemon.run("p", Trigger::Manual).await;
        a.daemon.run("p", Trigger::Manual).await;
    }
    assert!(a.root.join("from_b").exists(), "A asks over Tailscale");
    assert!(!b.root.join("from_a").exists(), "B asks at home, and A refuses");
    let says = |n: &Node| note(n).unwrap_or_default();
    assert_eq!(
        ("folder.asked_another_way", "folder.refused_way"),
        (&*says(&a), &*says(&b))
    );
    // A preview says the same.
    refused_as(&b, "folder.refused_way", Some("Laptop")).await;

    // And it goes when the folder syncs again.
    find_by(&a, "automatic").await.unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    assert!(b.root.join("from_a").exists());
    assert_eq!((None, None), (note(&a), note(&b)));
}

/// Refused because it isn't shared with the asker, not for the way.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_said_about_the_way_of_a_folder_that_is_not_shared() {
    let (a, b) = two();
    let home_of_a = Way::new(HOME, &a).await;
    devices(&b).connect(home_of_a.addr).await.unwrap();
    find_by(&a, "tailscale").await.unwrap();
    devices(&a).share_with("p", false, &[]).unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    assert_ne!(Some("folder.refused_way"), note(&b).as_deref());
    assert_ne!(Some("folder.asked_another_way"), note(&a).as_deref());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_folder_asks_for_its_way_without_the_internet() {
    let (a, b) = two();
    find_by(&a, "203.0.113.9:4242").await.unwrap();
    let asks = || devices(&a).ways_to(&devices(&b).id());
    assert_eq!(vec![("203.0.113.9:4242".to_owned(), true)], asks());
    a.daemon.store.lock().set_paused("p", true, None).unwrap();
    assert_eq!(vec![("203.0.113.9:4242".to_owned(), false)], asks());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_off_the_folders_list_gets_no_connection_for_it() {
    let (a, b) = two();
    let (home, typed) = (Way::new(HOME, &b).await, Way::new(TAILSCALE, &b).await);
    devices(&a).connect(home.addr).await.unwrap();
    devices(&a).share_with("p", false, &[]).unwrap();
    find_by(&a, &typed.addr.to_string()).await.unwrap();
    assert!(devices(&a).ways_to(&devices(&b).id()).is_empty());
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!((0, 0), (devices(&a).further_connections(), typed.carried()));
    devices(&a).share_with("p", true, &[]).unwrap();
    devices(&a).folder_saved();
    eventually("a connection once it is on the list", || {
        devices(&a).further_connections() == 1
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_further_connection_no_folder_wants_is_closed_as_soon_as_it_is_made() {
    let (a, b) = two();
    let (home, tailscale) = (Way::new(HOME, &b).await, Way::new(TAILSCALE, &b).await);
    devices(&a).connect(home.addr).await.unwrap();
    let key = devices(&b).public_key();
    let further = devices(&a)
        .endpoint()
        .connect_trusting(tailscale.addr, Arc::new(move |pk: &[u8; 32]| *pk == key))
        .await
        .unwrap();
    let way = wasl_devices::LinkPath::Private;
    devices(&a).adopt_link(further.clone(), way).await;
    assert!(!further.is_open());
    assert_eq!(0, devices(&a).further_connections());
}

/// Once a nearer choice leaves no folder that may use the internet, no connection over it stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_nearer_choice_ends_the_connection_over_the_internet() {
    let (a, b) = two();
    let internet = Way::new(INTERNET, &b).await;
    let key = devices(&b).public_key();
    let trust: wasl_net::Trust = Arc::new(move |pk: &[u8; 32]| *pk == key);
    let da = devices(&a);
    let dial = da.endpoint().connect_trusting(internet.addr, trust);
    let link = dial.await.unwrap();
    let direct = wasl_devices::LinkPath::Direct;
    da.adopt_link(link.clone(), direct).await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert!(link.is_open(), "the folder may use the internet");
    find_by(&a, "tailscale").await.unwrap();
    eventually("the connection to end", || !link.is_open()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_choice_holds_over_ipv6_as_over_ipv4() {
    let (home, tailscale) = ("fd12:3456::9", "fd7a:115c:a1e0::9");
    for (ip, by, comes) in [
        (home, "home_network", true),
        (home, "tailscale", false),
        (tailscale, "tailscale", true),
        (tailscale, "home_network", false),
    ] {
        let (a, b) = (on_ipv6("Phone", ip, true), on_ipv6("Desktop", ip, true));
        find_by(&a, by).await.unwrap();
        find_by(&b, by).await.unwrap();
        meet(&a, &b).await;
        assert_eq!(comes, crosses(&b, &a, "song.txt").await, "{by} at {ip}");
        assert_eq!(!comes, note(&a).is_some(), "{by} at {ip}");
    }
}

/// A tells B over the home network, and B's folder takes only Tailscale, over which B is connected.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_told_another_way_is_read_at_once_over_the_way_chosen_here() {
    let (a, b) = two();
    let (home, tailscale) = (Way::new(HOME, &b).await, Way::new(TAILSCALE, &a).await);
    find_by(&b, "tailscale").await.unwrap();
    devices(&a).connect(home.addr).await.unwrap();
    devices(&b).connect(tailscale.addr).await.unwrap();
    let mut told = b.daemon.take_notifications().unwrap();
    std::fs::write(a.root.join("new"), b"new").unwrap();
    a.daemon.run("p", Trigger::Instant).await;
    let heard = tokio::time::timeout(Duration::from_secs(5), told.recv()).await;
    assert_eq!(Ok(Some("p".to_owned())), heard);
    b.daemon.run("p", Trigger::Instant).await;
    assert!(b.root.join("new").exists());
}
