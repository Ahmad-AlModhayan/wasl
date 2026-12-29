//! Two daemons on this machine syncing a pair over QUIC on the loopback interface: the device key
//! in the keychain, the group, connections, notify, and removal from the group.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use wasl_core::{Route, RunStatus};
use wasl_devices::DeviceConfig;
use wasl_drive::DriveEndpoints;
use wasl_engine::Trigger;
use wasl_net::ShareId;
use wasl_proto::Lang;
use wasl_store::Pair;
use wasld::daemon::{Daemon, DaemonConfig};
use wasld::oauth::OAuthConfig;
use wasld::tokens::{MemorySecrets, Secrets};

const SHARE: ShareId = ShareId([3; 16]);

struct Node {
    daemon: Arc<Daemon>,
    root: PathBuf,
    secrets: Arc<MemorySecrets>,
    data: PathBuf,
    _dir: tempfile::TempDir,
}

fn config(data: PathBuf, secrets: Arc<MemorySecrets>, name: &str) -> DaemonConfig {
    // Drive is never reached: these pairs sync with devices only.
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
        secrets,
        vault_keys: Arc::new(MemorySecrets::default()),
        drive_endpoints: Some(DriveEndpoints {
            base: format!("{uri}/drive/v3"),
            upload: format!("{uri}/upload/drive/v3"),
        }),
        open_browser: false,
        device_name: name.into(),
        sign_in_timeout: Duration::from_secs(1),
        devices: Some(DeviceConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            discover: false,
            ..DeviceConfig::default()
        }),
        view_backend: None,
        view_refresh: Duration::from_secs(300),
        user_folders: Some(Vec::new()),
    }
}

fn node(name: &str) -> Node {
    node_with(name, |_| {})
}

/// A node whose devices run as `change` sets them up.
fn node_with(name: &str, change: impl FnOnce(&mut DeviceConfig)) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Shared");
    std::fs::create_dir_all(&root).unwrap();
    let data = dir.path().join("data");
    let secrets = Arc::new(MemorySecrets::default());
    let mut cfg = config(data.clone(), secrets.clone(), name);
    change(cfg.devices.as_mut().unwrap());
    let daemon = Daemon::open(cfg).unwrap();
    let mut pair = Pair::new("p", "Shared", root.to_str().unwrap());
    pair.route = Route::Devices;
    daemon.store.lock().create_pair(&pair).unwrap();
    daemon.store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
    Node {
        daemon,
        root,
        secrets,
        data,
        _dir: dir,
    }
}

/// What a restart sees: the node's data folder as a copy. The running daemon keeps its lock on the
/// original (one engine per data folder, wasl#21) and a stopped process isn't possible here, so
/// the "restarted" daemon opens the copy.
///
/// The store is copied with SQLite (`VACUUM INTO`), under the store's own lock, so a task that is
/// still writing (a closing link notes the device, wasl#49) is either in the copy or after it.
/// Copying the files would not do: on Windows SQLite holds byte-range locks on the file while it
/// writes, and a copy that meets one fails with "locked a portion of the file".
fn restart_copy(n: &Node, name: &str) -> PathBuf {
    let to = n.data.with_file_name(name);
    std::fs::create_dir_all(&to).unwrap();
    n.daemon
        .store
        .lock()
        .connection()
        .execute("VACUUM INTO ?1", [to.join("wasl.db").to_str().unwrap()])
        .unwrap();
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let (src, dst) = (e.path(), to.join(e.file_name()));
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().unwrap().is_dir() {
                copy(&src, &dst);
            } else if !name.starts_with("wasl.db") && src.extension().is_none_or(|x| x != "lock") {
                std::fs::copy(&src, &dst).unwrap();
            }
        }
    }
    copy(&n.data, &to);
    to
}

/// A and B in one group, connected both ways.
async fn pair_up() -> (Node, Node) {
    let (a, b) = (node("Laptop"), node("Desktop"));
    join(&a, &b).await;
    (a, b)
}

/// Puts B in A's group and connects the two both ways.
async fn join(a: &Node, b: &Node) {
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), &db.name(), 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    assert_eq!(da.members(), db.members());
    assert_eq!(db.id(), da.connect(db.local_addr().unwrap()).await.unwrap());
    assert_eq!(da.id(), db.connect(da.local_addr().unwrap()).await.unwrap());
}

/// The networks of a device that reaches the loopback interface's peers at `ip`, with
/// Tailscale's adapter up or not there.
fn at(ip: &str, tailscale: bool) -> wasl_net::Nets {
    let adapter = ["100.64.0.1", "fd7a:115c:a1e0::1"].map(|ip| wasl_net::nets::Interface {
        name: "tun0".into(),
        ip: ip.parse().unwrap(),
        up: true,
        broadcast: None,
    });
    let route = adapter.clone().map(|a| a.ip);
    wasl_net::Nets::new(
        Arc::new(move || Ok(if tailscale { adapter.to_vec() } else { Vec::new() })),
        Arc::new(move |to| route.into_iter().find(|a| a.is_ipv4() == to.is_ipv4())),
    )
    .with_loopback_as(ip.parse().unwrap())
}

/// Dials `to` and gives up after a while: a device that refuses this address stays silent.
async fn dials(from: &Node, to: &Node) -> bool {
    let to = to.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    let dial = from.daemon.devices.as_ref().unwrap().connect(to);
    matches!(
        tokio::time::timeout(Duration::from_secs(4), dial).await,
        Ok(Ok(_))
    )
}

/// Whether B's file reaches A when each sees the other at a Tailscale address, with Tailscale's
/// adapter up on each or not. The pair is kept to the home network, on both.
async fn syncs_over_tailscale(ip: &str, on_a: bool, on_b: bool) -> bool {
    let a = node_with("Phone", |c| c.nets = at(ip, on_a));
    let b = node_with("Desktop", |c| c.nets = at(ip, on_b));
    let da = a.daemon.devices.clone().unwrap();
    let db = b.daemon.devices.clone().unwrap();
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    // Each lets the other in only while its own Tailscale is up.
    let (to_b, to_a) = tokio::join!(dials(&a, &b), dials(&b, &a));
    assert_eq!((on_b, on_a), (to_b, to_a), "{ip}");
    let path = match (on_a, on_b) {
        (_, false) => None,
        (true, true) => Some(wasl_devices::LinkPath::Private),
        (false, true) => Some(wasl_devices::LinkPath::Direct),
    };
    assert_eq!(path, da.path_of(&db.id()));
    std::fs::write(b.root.join("song.txt"), b"x").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    a.daemon.run("p", Trigger::Manual).await;
    a.root.join("song.txt").exists()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_kept_to_the_lan_syncs_over_tailscale_while_its_adapter_is_up() {
    for ip in ["100.101.2.3", "fd7a:115c:a1e0::2"] {
        assert!(syncs_over_tailscale(ip, true, true).await, "{ip}");
        // Without the adapter the address could be anyone's, whichever end lacks it.
        assert!(!syncs_over_tailscale(ip, false, true).await, "{ip}");
        assert!(!syncs_over_tailscale(ip, true, false).await, "{ip}");
    }
}

/// Whether `n` answers a QUIC packet of a version nobody speaks, as a scan for open ports sends.
async fn answers_a_scan(n: &Node) -> bool {
    let to = n.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    let scan = tokio::net::UdpSocket::bind((to.ip(), 0)).await.unwrap();
    let mut packet = [0u8; 1200];
    packet[..7].copy_from_slice(&[0xc0, 0x1a, 0x2a, 0x3a, 0x4a, 8, 9]);
    scan.send_to(&packet, to).await.unwrap();
    let mut answer = [0u8; 1500];
    let got = scan.recv_from(&mut answer);
    tokio::time::timeout(Duration::from_millis(700), got)
        .await
        .is_ok()
}

/// Sets how far `n`'s pair may go.
fn set_reach(n: &Node, reach: wasl_core::Reach, paused: bool) {
    let mut pair = n.daemon.store.lock().get_pair("p").unwrap().unwrap();
    pair.reach = reach;
    pair.paused = paused;
    n.daemon.store.lock().update_pair(&pair).unwrap();
}

/// A device that listens on IPv6 and sees the others at `ip`.
fn on_ipv6(name: &str, ip: &str, tailscale: bool) -> Node {
    node_with(name, |c| {
        c.nets = at(ip, tailscale);
        c.listen = "[::1]:0".parse().unwrap();
    })
}

/// A home router gives every device a public IPv6 address, so its port is reachable from outside
/// where the router lets IPv6 through. The rule is the same as for IPv4.
#[tokio::test(flavor = "multi_thread")]
async fn a_public_ipv6_address_is_answered_only_while_a_pair_uses_the_internet() {
    use wasl_core::Reach;
    let a = on_ipv6("Desktop", "2001:db8::9", false);
    let b = on_ipv6("Phone", "fd12:3456::9", false);
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Phone", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    assert!(!answers_a_scan(&a).await, "home only: silent");
    assert!(!dials(&b, &a).await, "home only: a member is not let in either");
    assert!(
        answers_a_scan(&b).await,
        "a unique local address is the home network's"
    );

    set_reach(&a, Reach::LanAndInternet, false);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(answers_a_scan(&a).await);
    assert!(dials(&b, &a).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn ipv6_addresses_of_the_home_and_tailscale_networks_are_answered() {
    let tailscale = "fd7a:115c:a1e0::9";
    for (ip, up, expected) in [
        ("fe80::9", false, true),
        ("fd12:3456::9", false, true),
        (tailscale, true, true),
        (tailscale, false, false),
        ("64:ff9b::a00:9", false, false),
    ] {
        let n = on_ipv6("Desktop", ip, up);
        // An address in Tailscale's range is looked up at the first packet.
        let answers = answers_a_scan(&n).await || answers_a_scan(&n).await;
        assert_eq!(expected, answers, "{ip}, Tailscale up: {up}");
    }
}

/// Two devices with only Tailscale's IPv6 between them.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_crosses_tailscales_ipv6() {
    let ip = "fd7a:115c:a1e0::9";
    let (a, b) = (on_ipv6("Phone", ip, true), on_ipv6("Desktop", ip, true));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    assert!(dials(&a, &b).await && dials(&b, &a).await);
    assert_eq!(Some(wasl_devices::LinkPath::Private), da.path_of(&db.id()));
    std::fs::write(b.root.join("song.txt"), b"x").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    a.daemon.run("p", Trigger::Manual).await;
    assert!(a.root.join("song.txt").exists());
}

/// An address that leads nowhere is silent, as a scan of it or a dial would find.
fn silent() -> std::net::UdpSocket {
    std::net::UdpSocket::bind("127.0.0.1:0").unwrap()
}

/// A name may stand for several addresses, and a code holds several, IPv6 ones among them that this
/// device has no way to.
#[tokio::test(flavor = "multi_thread")]
async fn addresses_that_lead_nowhere_do_not_hold_up_a_connection_or_a_pairing() {
    use wasl_devices::PairingStage;
    let nowhere = [silent(), silent()];
    let (a, b) = (node("Phone"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let mut addrs: Vec<_> = nowhere.iter().map(|s| s.local_addr().unwrap()).collect();
    addrs.push(db.local_addr().unwrap());

    let shown = b.daemon.pairing.as_ref().unwrap().invite().unwrap();
    let mut code = wasl_net::PairingCode::from_qr(shown.code.as_deref().unwrap()).unwrap();
    code.addrs = addrs.clone();
    let start = std::time::Instant::now();
    let joining = a.daemon.pairing.as_ref().unwrap();
    joining.join(&code.to_qr()).unwrap();
    while joining.status().stage != PairingStage::Confirm {
        assert!(start.elapsed() < Duration::from_secs(8), "{:?}", joining.status());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    let start = std::time::Instant::now();
    assert_eq!(db.id(), da.connect_any(&addrs).await.unwrap().unwrap());
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    assert!(da.connect_any(&[]).await.is_none());

    // The reason told is the last address's, also when it is the first to fail.
    let stranger = node("Stranger");
    let refuses = stranger.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    let alone = da.connect(refuses).await.unwrap_err();
    let unusable = "[::1]:1".parse().unwrap();
    let told = da.connect_any(&[unusable, refuses]).await.unwrap().unwrap_err();
    assert_eq!(alone, told);
    let told = da.connect_any(&[refuses, unusable]).await.unwrap().unwrap_err();
    assert_eq!(da.connect(unusable).await.unwrap_err(), told);
}

/// What another device's public address is here, for [`two_ways`].
#[cfg(not(target_os = "macos"))]
const PUBLIC: &str = "127.0.0.2";

/// A with a home-only folder, and B, whose folder uses the internet: A reaches B at home, and at
/// the public address in front of `B`, which a name often gives first. B tells its home
/// address or, like a release from before that, does not. In one group, not connected.
#[cfg(not(target_os = "macos"))]
fn two_ways(tells: bool) -> (Node, Node, std::net::SocketAddr) {
    let a = node_with("Laptop", |c| {
        c.nets =
            at("192.168.1.2", false).with_one_as(PUBLIC.parse().unwrap(), "2001:db8::9".parse().unwrap());
    });
    let b = node_with("Desktop", |c| {
        if tells {
            c.nets = at("192.168.1.3", false);
        }
    });
    set_reach(&b, wasl_core::Reach::LanAndInternet, false);
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    let front = std::net::UdpSocket::bind((PUBLIC, 0)).unwrap();
    let (public, _) = passage_from(front, db.local_addr().unwrap());
    (a, b, public)
}

/// The name of a computer at home often stands for its public IPv6 address first.
#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_name_leads_to_the_home_address_and_a_home_only_folder_syncs() {
    let (a, b, public) = two_ways(true);
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let name = [public, db.local_addr().unwrap()];
    assert_eq!(db.id(), da.connect_any(&name).await.unwrap().unwrap());
    assert_eq!(Some(wasl_devices::LinkPath::Lan), da.path_of(&db.id()));
    std::fs::write(b.root.join("song.txt"), b"x").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    a.daemon.run("p", Trigger::Manual).await;
    assert!(a.root.join("song.txt").exists());
}

/// Also when the name gives the public address alone: the device tells its home one.
#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_link_beyond_the_home_network_gives_way_to_one_at_home() {
    let (a, b, public) = two_ways(true);
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    assert_eq!(db.id(), da.connect_any(&[public]).await.unwrap().unwrap());
    eventually("linked at home", || {
        da.path_of(&db.id()) == Some(wasl_devices::LinkPath::Lan)
    })
    .await;
    std::fs::write(b.root.join("song.txt"), b"x").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    a.daemon.run("p", Trigger::Manual).await;
    assert!(a.root.join("song.txt").exists());
}

/// A device from before addresses were told, whose home address answers later than its public one.
#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_home_address_of_a_name_still_takes_over() {
    let (a, b, public) = two_ways(false);
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let (home, to) = (silent(), db.local_addr().unwrap());
    let name = [public, home.local_addr().unwrap()];
    assert_eq!(db.id(), da.connect_any(&name).await.unwrap().unwrap());
    assert_eq!(Some(wasl_devices::LinkPath::Direct), da.path_of(&db.id()));
    // The home address answers only now, after the link is up: what was sent to it has waited.
    // (Opened after a fixed time, a busy computer could get it answering first.)
    passage_from(home, to);
    eventually("linked at home", || {
        da.path_of(&db.id()) == Some(wasl_devices::LinkPath::Lan)
    })
    .await;
}

/// Home addresses are dialed first, and what one of them said counts for more than what became of a
/// public one.
#[tokio::test(flavor = "multi_thread")]
async fn of_a_name_that_fails_everywhere_the_home_address_is_told() {
    let public = "[::1]:1".parse().unwrap();
    let a = node_with("Phone", |c| {
        c.nets = at("192.168.1.2", false).with_one_as("::1".parse().unwrap(), "2001:db8::9".parse().unwrap());
    });
    let stranger = node("Stranger");
    let refuses = stranger.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    let da = a.daemon.devices.clone().unwrap();
    let alone = da.connect(refuses).await.unwrap_err();
    for name in [[public, refuses], [refuses, public]] {
        assert_eq!(alone, da.connect_any(&name).await.unwrap().unwrap_err());
    }
}

/// Whoever answers for a name could give thousands of addresses.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_is_dialed_at_eight_addresses_at_most() {
    let (a, b) = (node("Phone"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    // Each refuses at once, so that all are dialed in little time.
    let mut name = vec!["[::1]:1".parse().unwrap(); 8];
    name.push(db.local_addr().unwrap());
    assert!(
        da.connect_any(&name).await.unwrap().is_err(),
        "the ninth is left out"
    );
    assert_eq!(db.id(), da.connect_any(&name[1..]).await.unwrap().unwrap());
}

/// A sees B at a public address, B sees A at home; both in one group, not connected.
fn a_with_b_outside() -> (Node, Node) {
    let a = node_with("Desktop", |c| c.nets = at("203.0.113.9", false));
    let b = node("Phone");
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Phone", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    (a, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_outside_the_home_network_is_answered_only_while_a_pair_uses_the_internet() {
    use wasl_core::Reach;
    let (a, b) = a_with_b_outside();
    assert!(!answers_a_scan(&a).await, "home only: silent");
    assert!(!dials(&b, &a).await, "home only: a member is not let in either");
    assert!(answers_a_scan(&b).await, "B sees the same address at home");

    // The setting is changed while A runs.
    set_reach(&a, Reach::LanAndInternet, false);
    set_reach(&b, Reach::LanAndInternet, false);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(answers_a_scan(&a).await);
    assert!(dials(&b, &a).await);
    std::fs::write(a.root.join("song.txt"), b"x").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    assert!(b.root.join("song.txt").exists());

    // A paused pair is still served.
    set_reach(&a, Reach::LanAndInternet, true);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(answers_a_scan(&a).await);

    set_reach(&a, Reach::Lan, false);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!answers_a_scan(&a).await, "silent again");
}

/// Two devices in one group that see each other at `ip`, not connected.
fn both_at(ip: &str, tailscale: bool) -> (Node, Node) {
    let node = |name| node_with(name, |c| c.nets = at(ip, tailscale));
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    (a, b)
}

/// Links `from` to `to` over `path`, with nothing typed.
async fn link(from: &Node, to: &Node, path: wasl_devices::LinkPath) {
    let (from, to) = (
        from.daemon.devices.clone().unwrap(),
        to.daemon.devices.clone().unwrap(),
    );
    let made = from.endpoint().connect(to.local_addr().unwrap(), Some(to.id()));
    from.adopt_link(made.await.unwrap(), path).await;
    assert_eq!(vec![to.id()], from.connected());
}

/// How long a device takes at most to notice that a pair's reach was changed.
const NOTICED: Duration = Duration::from_secs(6);

#[tokio::test(flavor = "multi_thread")]
async fn connections_to_public_addresses_close_once_no_pair_uses_the_internet() {
    use wasl_core::Reach;
    use wasl_devices::LinkPath;
    let (a, b) = both_at("203.0.113.9", false);
    set_reach(&a, Reach::LanAndInternet, false);
    set_reach(&b, Reach::LanAndInternet, false);
    link(&a, &b, LinkPath::Punched).await;
    link(&b, &a, LinkPath::Punched).await;
    let connected = |n: &Node| !n.daemon.devices.as_ref().unwrap().connected().is_empty();

    set_reach(&a, Reach::LanAndInternet, true);
    tokio::time::sleep(NOTICED).await;
    assert!(connected(&a) && connected(&b), "a paused pair is still served");

    set_reach(&a, Reach::Lan, false);
    eventually("the connection A made closes", || !connected(&a)).await;
    eventually("the one B made closes", || !connected(&b)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_at_home_over_tailscale_and_to_a_typed_address_stay_open() {
    use wasl_devices::LinkPath;
    let home = both_at("192.168.1.3", false);
    let tailscale = both_at("100.101.2.3", true);
    let typed = both_at("203.0.113.9", false);
    link(&home.0, &home.1, LinkPath::Lan).await;
    link(&tailscale.0, &tailscale.1, LinkPath::Private).await;
    set_reach(&typed.1, wasl_core::Reach::LanAndInternet, false);
    assert!(dials(&typed.0, &typed.1).await);
    tokio::time::sleep(NOTICED).await;
    for (what, (a, b)) in [("home", &home), ("Tailscale", &tailscale), ("typed", &typed)] {
        let id = b.daemon.devices.as_ref().unwrap().id();
        assert_eq!(vec![id], a.daemon.devices.as_ref().unwrap().connected(), "{what}");
    }
}

/// A device being added has no pair yet, and none that may use the internet.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_added_at_a_typed_address_stays_connected() {
    use wasl_ipc::PairingStage::{Confirm, Paired};
    let far = |c: &mut DeviceConfig| c.nets = at("203.0.113.9", false);
    let (a, b) = (node_with("Laptop", far), node_with("Desktop", far));
    set_reach(&b, wasl_core::Reach::LanAndInternet, false);
    let (pa, pb) = (
        a.daemon.pairing.clone().unwrap(),
        b.daemon.pairing.clone().unwrap(),
    );
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let code = pb.invite().unwrap().short_code.unwrap();
    pa.join_at(&code, &[db.local_addr().unwrap().to_string()])
        .unwrap();
    until(&a, Confirm).await;
    until(&b, Confirm).await;
    pa.confirm(true).unwrap();
    pb.confirm(true).unwrap();
    until(&a, Paired).await;
    tokio::time::sleep(NOTICED).await;
    assert_eq!(vec![db.id()], da.connected());
}

/// While no pair may use the internet a typed public address is not dialed, and the waits grow.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_may_use_the_internet_again_reconnects_within_seconds() {
    use wasl_core::Reach;
    let (a, b) = both_at("203.0.113.9", false);
    set_reach(&b, Reach::LanAndInternet, false);
    assert!(dials(&a, &b).await);
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    db.endpoint().close_accepted(|_| false, |_| false);
    eventually("the link is gone", || da.connected().is_empty()).await;
    tokio::time::sleep(NOTICED).await;
    assert!(da.connected().is_empty());
    set_reach(&a, Reach::LanAndInternet, false);
    eventually("linked again", || da.connected() == [db.id()]).await;
}

/// The packet path must not wait for the store: whoever holds it may be waiting for the endpoint.
#[tokio::test(flavor = "multi_thread")]
async fn a_strangers_packet_never_waits_for_the_store() {
    let (a, _b) = a_with_b_outside();
    let store = a.daemon.store.clone();
    let (held, holding) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _s = store.lock();
        held.send(()).unwrap();
        let _ = released.recv_timeout(Duration::from_secs(20));
    });
    holding.recv().unwrap();
    assert!(!answers_a_scan(&a).await);
    let took = endpoint_lock(&a);
    let _ = release.send(());
    holder.join().unwrap();
    assert!(took < Duration::from_secs(3), "held up by the store: {took:?}");
}

/// How long `n`'s endpoint takes to give its own lock. By the system's clock, on this thread: a
/// blocked endpoint can hold up the runtime's timers too.
fn endpoint_lock(n: &Node) -> Duration {
    let start = std::time::Instant::now();
    n.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    start.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_strangers_packet_never_waits_for_a_route() {
    // Tailscale is up, and the sender's address is in its range but reached another way.
    let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = lookups.clone();
    let adapter = wasl_net::nets::Interface {
        name: "Tailscale".into(),
        ip: "100.64.0.1".parse().unwrap(),
        up: true,
        broadcast: None,
    };
    let a = node_with("Desktop", |c| {
        c.nets = wasl_net::Nets::new(
            Arc::new(move || Ok(vec![adapter.clone()])),
            Arc::new(move |_| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                None
            }),
        )
        .with_loopback_as("100.64.0.9".parse().unwrap());
    });
    let to = a.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    let from = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let start = std::time::Instant::now();
    let mut longest = Duration::ZERO;
    while start.elapsed() < Duration::from_secs(1) {
        for _ in 0..50 {
            from.send_to(&[0xc0; 60], to).unwrap();
        }
        longest = longest.max(endpoint_lock(&a));
    }
    let lookups = lookups.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        longest < Duration::from_millis(250),
        "held up by a lookup: {longest:?}"
    );
    assert!((1..=2).contains(&lookups), "{lookups} lookups");
}

/// Two devices on the internet that meet through their offers and dial each other at once.
#[tokio::test(flavor = "multi_thread")]
async fn devices_on_the_internet_still_meet_in_the_middle() {
    use wasl_net::{holepunch, rendezvous};
    let far = |c: &mut DeviceConfig| c.nets = at("203.0.113.9", false);
    let (a, b) = (node_with("Desktop", far), node_with("Phone", far));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Phone", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    set_reach(&a, wasl_core::Reach::LanAndInternet, false);
    set_reach(&b, wasl_core::Reach::LanAndInternet, false);
    tokio::time::sleep(Duration::from_millis(1100)).await;

    let rv = Arc::new(rendezvous::MemoryRendezvous::new());
    let cfg = || holepunch::PunchConfig {
        lead: Duration::from_millis(300),
        answer_wait: Duration::from_secs(10),
        poll: Duration::from_millis(50),
        ..holepunch::PunchConfig::default()
    };
    let addrs = |d: &wasl_devices::Devices| rendezvous::Addrs {
        lan: vec![d.local_addr().unwrap()],
        ..rendezvous::Addrs::default()
    };
    let answering = {
        let (rv, db) = (rv.clone(), db.clone());
        tokio::spawn(async move {
            let mut guard = rendezvous::ReplayGuard::new(256);
            loop {
                let got = holepunch::answer(
                    db.endpoint(),
                    wasl_core::Reach::LanAndInternet,
                    rv.as_ref(),
                    db.key(),
                    &addrs(&db),
                    &|pk: &[u8; 32]| db.trusts_key(pk),
                    &|_: &wasl_net::DeviceId| true,
                    &mut guard,
                    &mut holepunch::AnswerLimits::default(),
                    &cfg(),
                )
                .await
                .unwrap();
                if let Some((_, made)) = got.into_iter().next() {
                    return made.is_ok();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };
    let dialed = holepunch::dial(
        da.endpoint(),
        wasl_core::Reach::LanAndInternet,
        rv.as_ref(),
        da.key(),
        &addrs(&da),
        db.id(),
        &|pk: &[u8; 32]| da.trusts_key(pk),
        &cfg(),
    )
    .await;
    assert!(dialed.is_ok());
    assert!(answering.await.unwrap());
}

/// A loopback port nothing uses now. Below those the system hands out, or a test running beside this one could be
/// given it before it is used.
fn free_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    loop {
        let n = std::process::id() + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let port = u16::try_from(12_000 + n % 16_000).unwrap();
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_the_port_and_a_taken_one_falls_back() {
    let port = free_port();
    let listen = |c: &mut DeviceConfig| c.listen.set_port(port);
    let a = node_with("Laptop", listen);
    let da = a.daemon.devices.clone().unwrap();
    assert_eq!(port, da.local_addr().unwrap().port());
    assert!(!da.port(Lang::En).taken);

    // Another device on the same port: it gets a free one, says so, and still connects.
    let b = node_with("Desktop", listen);
    let db = b.daemon.devices.clone().unwrap();
    let p = db.port(Lang::En);
    assert!(p.taken && p.listening != port && p.chosen == port && !p.restart_needed);
    assert_eq!("device.port_taken", p.words.unwrap().key);
    // Choosing the port it already fell back to needs no restart.
    db.set_port(Some(p.listening)).unwrap();
    let kept = db.port(Lang::En);
    assert!(!kept.restart_needed && !kept.taken && kept.words.is_none());
    join(&a, &b).await;

    // Closed with a connection open and still held by its owner, the port is free again.
    da.close();
    let again = node_with("Laptop again", listen);
    let p = again.daemon.devices.as_ref().unwrap().port(Lang::En);
    assert_eq!((port, false, None), (p.listening, p.taken, p.words));
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_dropped_without_closing_free_their_port() {
    let dir = tempfile::tempdir().unwrap();
    let store = wasl_store::Store::open(dir.path().join("wasl.db")).unwrap();
    let cfg = DeviceConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        discover: false,
        ..DeviceConfig::default()
    };
    let (devices, _news) = wasl_devices::Devices::open(
        dir.path(),
        &wasl_net::MemoryKeyStore::default(),
        wasl_store::SharedStore::new(store),
        Arc::new(|_| Err(wasl_engine::EngineError::Cancelled)),
        "Phone",
        &cfg,
    )
    .unwrap();
    let addr = devices.local_addr().unwrap();
    drop(devices);
    tokio::time::sleep(Duration::from_millis(900)).await;
    std::net::UdpSocket::bind(addr).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chosen_port_is_used_from_the_next_start() {
    let port = free_port();
    let n = node("Laptop");
    let set = |port| wasl_ipc::Request::SetDevicePort { port, lang: Lang::En };
    let ask = async |r| -> wasl_ipc::DevicePort {
        serde_json::from_value(n.daemon.handle(r).await.unwrap()).unwrap()
    };
    assert!(n.daemon.handle(set(Some(80))).await.is_err());
    let p = ask(set(Some(port))).await;
    assert!(p.restart_needed && p.chosen == port && p.listening != port);
    let data = restart_copy(&n, "restarted");
    let d = Daemon::open(config(data, n.secrets.clone(), "Laptop")).unwrap();
    let p = d.devices.as_ref().unwrap().port(Lang::En);
    assert_eq!((port, port, false), (p.listening, p.chosen, p.restart_needed));
    let p = ask(set(None)).await;
    assert!(!p.restart_needed);
}

/// `n` started again on a copy of its data, at the port and networks `change` gives it.
fn restarted(n: &Node, name: &str, change: impl FnOnce(&mut DeviceConfig)) -> Arc<Daemon> {
    let mut cfg = config(restart_copy(n, "restarted"), n.secrets.clone(), name);
    change(cfg.devices.as_mut().unwrap());
    Daemon::open(cfg).unwrap()
}

/// Waits until `from` has a link of its own to `to`.
async fn linked(from: &Daemon, to: &Daemon) {
    let (d, id) = (from.devices.clone().unwrap(), to.devices.as_ref().unwrap().id());
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !d.connected().contains(&id) {
        assert!(std::time::Instant::now() < end, "no link after 20 s");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// B in A's group, with A finding B on its own: nobody types an address.
async fn meet(a: &Node, b: &Node) {
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    assert_eq!(Some(db.id()), da.connect_found(&[db.local_addr().unwrap()]).await);
}

/// What `n` keeps about where `id` is.
fn saved(n: &Node, id: &wasl_net::DeviceId) -> Option<String> {
    n.daemon.store.lock().device_addresses(&id.to_string()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn after_both_restart_they_reconnect_over_tailscale_with_no_typing() {
    let (pa, pb) = (free_port(), free_port());
    let on = |port: u16| {
        move |c: &mut DeviceConfig| {
            c.listen.set_port(port);
            c.nets = at("100.101.2.3", true);
        }
    };
    let (a, b) = (node_with("Phone", on(pa)), node_with("Desktop", on(pb)));
    meet(&a, &b).await;
    // B never dialed A by hand: it has A's address from A, and dials back.
    linked(&b.daemon, &a.daemon).await;
    a.daemon.devices.as_ref().unwrap().close();
    b.daemon.devices.as_ref().unwrap().close();

    let a2 = restarted(&a, "Phone", on(pa));
    let b2 = restarted(&b, "Desktop", on(pb));
    linked(&a2, &b2).await;
    linked(&b2, &a2).await;
    let (da, db) = (a2.devices.clone().unwrap(), b2.devices.clone().unwrap());
    assert_eq!(Some(wasl_devices::LinkPath::Private), da.path_of(&db.id()));
    assert_eq!(Some(wasl_devices::LinkPath::Private), db.path_of(&da.id()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_tailscale_address_is_not_dialed_while_tailscale_is_off() {
    let (pa, pb) = (free_port(), free_port());
    let on = |port: u16, tailscale: bool| {
        move |c: &mut DeviceConfig| {
            c.listen.set_port(port);
            c.nets = at("100.101.2.3", tailscale);
        }
    };
    let (a, b) = (
        node_with("Phone", on(pa, true)),
        node_with("Desktop", on(pb, true)),
    );
    meet(&a, &b).await;
    linked(&b.daemon, &a.daemon).await;
    a.daemon.devices.as_ref().unwrap().close();
    // The address could be a stranger's on a carrier's network now.
    let a2 = restarted(&a, "Phone", on(pa, false));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(a2.devices.as_ref().unwrap().connected().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_fell_back_to_a_free_port_sends_its_real_one() {
    let held = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let taken = held.local_addr().unwrap().port();
    let a = node_with("Phone", |c| c.nets = at("100.101.2.3", true));
    let b = node_with("Desktop", |c| {
        c.nets = at("100.101.2.3", true);
        c.listen.set_port(taken);
    });
    let db = b.daemon.devices.clone().unwrap();
    assert!(db.port(Lang::En).taken);
    // B dials A, so A knows only what B tells it.
    let da = a.daemon.devices.clone().unwrap();
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    db.connect_found(&[da.local_addr().unwrap()]).await.unwrap();
    let kept = saved(&a, &db.id()).unwrap();
    assert!(
        kept.contains(&db.local_addr().unwrap().to_string()) && !kept.contains(&format!(":{taken}")),
        "{kept}"
    );
    linked(&a.daemon, &b.daemon).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_found_again_during_a_transfer_does_not_cut_it() {
    let (a, b) = pair_up().await;
    let mut noise = vec![0u8; 40 << 20];
    for (i, w) in noise.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let mixed = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        w.copy_from_slice(
            &(mixed ^ (mixed >> 29))
                .wrapping_mul(0xbf58_476d_1ce4_e5b9)
                .to_le_bytes(),
        );
    }
    std::fs::write(b.root.join("big.bin"), &noise).unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let run = {
        let a = a.daemon.clone();
        tokio::spawn(async move { a.run("p", Trigger::Manual).await })
    };
    // Discovery finds B over and over, from the start of the run to its end.
    let mut found = 0;
    while !run.is_finished() {
        assert_eq!(Some(db.id()), da.connect_found(&[db.local_addr().unwrap()]).await);
        found += 1;
    }
    let out = run.await.unwrap();
    assert_eq!(RunStatus::Success, out.status, "{out:?}");
    assert!(
        std::fs::read(a.root.join("big.bin")).unwrap() == noise,
        "all of it"
    );
    assert!(found > 1, "found during the run");
}

/// Passes packets between whoever sends to it and `to`, until it is told to stop: then both ends
/// hear nothing any more, as when a device loses its power or its network.
fn passage(to: std::net::SocketAddr) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicBool>) {
    passage_from(std::net::UdpSocket::bind("127.0.0.1:0").unwrap(), to)
}

/// [`passage`] with this front.
fn passage_from(
    front: std::net::UdpSocket,
    to: std::net::SocketAddr,
) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicBool>) {
    let front = Arc::new(front);
    let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let addr = front.local_addr().unwrap();
    let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let from = Arc::new(std::sync::Mutex::new(None));
    for (rx, tx, out) in [(front.clone(), back.clone(), true), (back, front, false)] {
        rx.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let (cut, from) = (cut.clone(), from.clone());
        std::thread::spawn(move || {
            let mut buf = [0; 65536];
            while !cut.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok((n, sender)) = rx.recv_from(&mut buf) else {
                    continue;
                };
                if cut.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let target = if out {
                    *from.lock().unwrap() = Some(sender);
                    Some(to)
                } else {
                    *from.lock().unwrap()
                };
                let _ = target.map(|t| tx.send_to(&buf[..n], t));
            }
        });
    }
    (addr, cut)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_connection_gives_way_to_the_new_one() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    let (through, cut) = passage(db.local_addr().unwrap());
    da.connect(through).await.unwrap();
    std::fs::write(b.root.join("new.txt"), b"x").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    cut.store(true, std::sync::atomic::Ordering::Relaxed);
    // The connection still looks open, and would for half a minute.
    assert_eq!(vec![db.id()], da.connected());
    let start = std::time::Instant::now();
    assert_eq!(Some(db.id()), da.connect_found(&[db.local_addr().unwrap()]).await);
    a.daemon.run("p", Trigger::Manual).await;
    assert!(a.root.join("new.txt").exists() && start.elapsed() < Duration::from_secs(10));
}

/// A device that takes long to say what it shares.
struct Slow(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl wasl_net::PeerService for Slow {
    async fn shared(&self, _: wasl_net::DeviceId) -> Vec<ShareId> {
        self.0.notify_one();
        tokio::time::sleep(Duration::from_secs(20)).await;
        Vec::new()
    }
    async fn changes_since(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: u64,
        _: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk_list(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<Vec<u8>> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn notify(&self, _: wasl_net::DeviceId, _: ShareId, _: u64) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_connection_is_replaced_leaves_the_new_one() {
    let a = node("Laptop");
    let da = a.daemon.devices.clone().unwrap();
    let key = wasl_net::DeviceKey::generate().unwrap();
    da.add_member(key.public(), "Desktop", 1).unwrap();
    let loopback = "127.0.0.1:0".parse().unwrap();
    let b = wasl_net::Endpoint::bind(loopback, &key, Arc::new(|_| true)).unwrap();
    let asked = Arc::new(tokio::sync::Notify::new());
    b.serve(Arc::new(Slow(asked.clone())));
    let at = b.local_addr().unwrap();
    let mut pair = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    pair.reach = wasl_core::Reach::LanAndInternet;
    a.daemon.store.lock().update_pair(&pair).unwrap();
    // A connection beyond the home network, which gives way to the one discovery makes.
    let far = da.endpoint().connect(at, Some(b.id())).await.unwrap();
    da.adopt_link(far, wasl_devices::LinkPath::Punched).await;
    let run = {
        let da = da.clone();
        tokio::spawn(async move { da.sync_pair(&pair, Trigger::Schedule).await })
    };
    tokio::time::timeout(Duration::from_secs(10), asked.notified())
        .await
        .unwrap();
    assert_eq!(Some(b.id()), da.connect_found(&[at]).await);
    let _ = run.await.unwrap();
    assert_eq!(vec![b.id()], da.connected());
}

/// A computer on a network that blocks discovery finds nobody, and the other device finds it. The
/// link that device opens counts on both sides, and the computer keeps the address it came from:
/// it dials the device back by itself, also after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_the_other_device_opened_counts_on_both_and_is_dialed_back() {
    let (pc, pp) = (free_port(), free_port());
    // At an address of the home network: a loopback one is never passed on to other devices.
    let on = |port: u16| {
        move |c: &mut DeviceConfig| {
            c.listen.set_port(port);
            c.nets = at("192.168.1.9", false);
        }
    };
    let (computer, phone) = (node_with("Computer", on(pc)), node_with("Phone", on(pp)));
    let (dc, dp) = (
        computer.daemon.devices.clone().unwrap(),
        phone.daemon.devices.clone().unwrap(),
    );
    dc.add_member(dp.public_key(), "Phone", 1).unwrap();
    dp.join(&dc.group_ops(), &dc.public_key()).unwrap();

    // Discovery is off on both here. Only the phone is told where the computer is, as if it had
    // found it; the computer is never told anything.
    assert_eq!(Some(dc.id()), dp.connect_found(&[dc.local_addr().unwrap()]).await);
    linked(&computer.daemon, &phone.daemon).await;
    linked(&phone.daemon, &computer.daemon).await;

    // Started again on another port, the computer can't be found at its old one: the link that
    // comes back is the one the computer opens.
    // Not within two seconds of its last message: what a device repeats that soon isn't looked at.
    tokio::time::sleep(Duration::from_secs(3)).await;
    dc.close();
    let again = restarted(&computer, "Computer", |c| c.nets = at("192.168.1.9", false));
    linked(&again, &phone.daemon).await;
    linked(&phone.daemon, &again).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_address_is_dialed_again_after_a_restart() {
    // Beyond both networks, where only what was typed is known, with a pair that may go there.
    let far = |c: &mut DeviceConfig| c.nets = at("203.0.113.9", false);
    let (a, b) = (node_with("Laptop", far), node_with("Desktop", far));
    for n in [&a, &b] {
        let s = n.daemon.store.lock();
        let mut p = s.get_pair("p").unwrap().unwrap();
        p.reach = wasl_core::Reach::LanAndInternet;
        s.update_pair(&p).unwrap();
    }
    join(&a, &b).await;
    a.daemon.devices.as_ref().unwrap().close();
    let a2 = restarted(&a, "Laptop", far);
    linked(&a2, &b.daemon).await;

    // With no pair on the internet it is not dialed on its own.
    a2.devices.as_ref().unwrap().close();
    {
        let s = a.daemon.store.lock();
        let mut p = s.get_pair("p").unwrap().unwrap();
        p.reach = wasl_core::Reach::Lan;
        s.update_pair(&p).unwrap();
    }
    let mut cfg = config(restart_copy(&a, "again"), a.secrets.clone(), "Laptop");
    far(cfg.devices.as_mut().unwrap());
    let a3 = Daemon::open(cfg).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(a3.devices.as_ref().unwrap().connected().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn addresses_are_kept_only_for_the_member_that_sent_them() {
    use wasl_net::PeerLink;
    let nets = |c: &mut DeviceConfig| c.nets = at("192.168.1.9", false);
    let (a, b, c) = (
        node_with("Phone", nets),
        node_with("Desktop", nets),
        node_with("Tablet", nets),
    );
    let of = |n: &Node| n.daemon.devices.clone().unwrap();
    let (da, db, dc) = (of(&a), of(&b), of(&c));
    let at_a = da.local_addr().unwrap();
    meet(&a, &b).await;
    let addrs =
        |list: &[&str]| -> Vec<std::net::SocketAddr> { list.iter().map(|a| a.parse().unwrap()).collect() };

    // A stranger may connect while a pairing code is open. Nothing it says is kept, and it is
    // told nothing.
    a.daemon.pairing.as_ref().unwrap().invite().unwrap();
    let link = dc
        .endpoint()
        .connect_trusting(at_a, Arc::new(|_| true))
        .await
        .unwrap();
    assert_eq!(
        Ok(Vec::new()),
        link.addresses(addrs(&["192.168.1.66:4000"])).await
    );
    assert_eq!(None, saved(&a, &dc.id()));

    // A member speaks for itself alone, and only of home and Tailscale addresses.
    let before = saved(&a, &db.id());
    da.add_member(dc.public_key(), "Tablet", 1).unwrap();
    let sent = addrs(&[
        "192.168.1.66:4000",
        "100.70.1.1:4001",
        "8.8.8.8:4002",
        "192.168.1.66:53",
        "0.0.0.0:4003",
        "224.0.0.251:4004",
        "169.254.1.1:4005",
        "[2001:db8::1]:4006",
    ]);
    link.addresses(sent.clone()).await.unwrap();
    let kept = saved(&a, &dc.id()).unwrap();
    for (addr, keep) in sent
        .iter()
        .zip([true, true, false, false, false, false, false, false])
    {
        assert_eq!(keep, kept.contains(&format!("\"{addr}\"")), "{addr} in {kept}");
    }
    assert_eq!(before, saved(&a, &db.id()), "B's addresses are B's to change");

    da.remove_member(dc.id()).unwrap();
    assert_eq!(None, saved(&a, &dc.id()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_at_a_tailscale_address_is_refused() {
    let a = node_with("Phone", |c| c.nets = at("100.101.2.3", true));
    let stranger = node_with("Desktop", |c| c.nets = at("100.101.2.3", true));
    let da = a.daemon.devices.clone().unwrap();
    let ds = stranger.daemon.devices.clone().unwrap();
    assert!(da.connect(ds.local_addr().unwrap()).await.is_err());
    // Nor when it dials: this device's key is pinned the same way at every address.
    let link = ds
        .endpoint()
        .connect_trusting(da.local_addr().unwrap(), Arc::new(|_| true))
        .await;
    assert!(link.is_err(), "a stranger got a link");
}

/// A run that left something asks for the next one itself, and only until nothing is left.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn what_a_run_left_starts_the_next_run() {
    use std::os::windows::fs::OpenOptionsExt;
    let (a, b) = pair_up().await;
    std::fs::write(a.root.join("f.txt"), b"one").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    std::fs::write(a.root.join("f.txt"), b"edited").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    // Open in a program on B that lets it be read, not replaced.
    let mut how = std::fs::OpenOptions::new();
    let open = how.read(true).share_mode(1).open(b.root.join("f.txt")).unwrap();
    let mut asked = b.daemon.take_notifications().unwrap();
    while asked.try_recv().is_ok() {}
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(b"one".to_vec(), std::fs::read(b.root.join("f.txt")).unwrap());
    assert!(asked.try_recv().is_err(), "not at once: the file is still open");
    drop(open);
    let next = tokio::time::timeout(Duration::from_secs(30), asked.recv()).await;
    assert_eq!(Some("p".to_owned()), next.expect("no run was asked for"));
    b.daemon.run("p", Trigger::Instant).await;
    assert_eq!(b"edited".to_vec(), std::fs::read(b.root.join("f.txt")).unwrap());
    let more = tokio::time::timeout(Duration::from_secs(35), asked.recv()).await;
    assert!(more.is_err(), "nothing is left, and a run was asked for");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_daemons_sync_a_pair_and_notify_each_other() {
    let (a, b) = pair_up().await;
    let mut b_notified = b.daemon.take_notifications().unwrap();
    std::fs::write(a.root.join("from-a.txt"), b"hello B").unwrap();
    std::fs::write(a.root.join("left-out.log"), b"not for B").unwrap();
    {
        let s = a.daemon.store.lock();
        let mut p = s.get_pair("p").unwrap().unwrap();
        p.exclude_patterns = vec!["*.log".into()];
        s.update_pair(&p).unwrap();
    }
    std::fs::create_dir_all(a.root.join("نصوص")).unwrap();
    std::fs::write(a.root.join("نصوص/ملف.txt"), "مرحبا".as_bytes()).unwrap();

    let ra = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Success, ra.status, "{:?}", ra.message);
    // A told B; B runs on that, as the daemon's server would.
    let notified = tokio::time::timeout(Duration::from_secs(5), b_notified.recv())
        .await
        .unwrap();
    assert_eq!(Some("p".to_string()), notified);
    let rb = b.daemon.run("p", Trigger::Instant).await;
    assert_eq!(RunStatus::Success, rb.status, "{:?}", rb.message);
    let status = b.daemon.store.lock().get_pair("p").unwrap().unwrap().status;
    assert_eq!(
        Some(RunStatus::Success),
        status.last_status,
        "device runs are recorded"
    );
    assert!(status.last_success_at.is_some());
    assert_eq!(
        Some(1),
        a.daemon.store.lock().last_skipped("p").unwrap(),
        "a device run counts what the rules left out too"
    );
    assert_eq!(
        b"hello B".to_vec(),
        std::fs::read(b.root.join("from-a.txt")).unwrap()
    );
    assert_eq!(
        "مرحبا".as_bytes(),
        std::fs::read(b.root.join("نصوص/ملف.txt")).unwrap()
    );

    // And back.
    std::fs::write(b.root.join("from-b.txt"), b"hello A").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    a.daemon.run("p", Trigger::Instant).await;
    assert_eq!(
        b"hello A".to_vec(),
        std::fs::read(a.root.join("from-b.txt")).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_device_says_what_it_is_and_the_others_keep_it() {
    use wasl_proto::DeviceKind;
    let a = node_with("Laptop", |c| c.kind = DeviceKind::Laptop);
    let b = node_with("Desktop", |c| c.kind = DeviceKind::Phone);
    join(&a, &b).await;
    let seen = |n: &Node, id: wasl_net::DeviceId| {
        let list = n.daemon.devices.as_ref().unwrap().device_infos();
        list.into_iter().find(|d| d.id == id.to_string()).unwrap().kind
    };
    let (ia, ib) = (
        a.daemon.devices.as_ref().unwrap().id(),
        b.daemon.devices.as_ref().unwrap().id(),
    );
    assert_eq!(Some(DeviceKind::Laptop), seen(&a, ia), "itself");
    eventually("A knows what B is", || seen(&a, ib) == Some(DeviceKind::Phone)).await;
    eventually("B knows what A is", || seen(&b, ia) == Some(DeviceKind::Laptop)).await;
    // Kept, for when the other is away.
    let kinds = a.daemon.store.lock().device_kinds().unwrap();
    assert!(kinds.contains(&(ib.to_string(), "phone".into())), "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_and_the_group_survive_a_restart() {
    let (a, _b) = pair_up().await;
    let da = a.daemon.devices.clone().unwrap();
    let (id, members) = (da.id(), da.members());
    assert!(
        a.secrets.get("device-key").is_some(),
        "the seed is in the keychain"
    );
    da.close();
    drop(da);
    let data = restart_copy(&a, "data-restarted");
    let damaged = restart_copy(&a, "data-damaged");
    let again = Daemon::open(config(data.clone(), a.secrets.clone(), "Laptop")).unwrap();
    let d2 = again.devices.clone().unwrap();
    assert_eq!(id, d2.id());
    assert_eq!(members, d2.members());

    // A damaged group file is refused, not silently replaced.
    d2.close();
    let path = damaged.join("group.json");
    let text = std::fs::read_to_string(&path)
        .unwrap()
        .replace("Desktop", "Desk top");
    std::fs::write(&path, text).unwrap();
    assert!(Daemon::open(config(damaged.clone(), a.secrets.clone(), "Laptop")).is_err());
}

/// A task still writes to the store when a restart copy is taken, as the note a closing link
/// leaves does (wasl#49). The copy must not trip over the writer's lock, and must open as a store.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_copy_is_taken_while_the_store_is_being_written() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let n = node("Laptop");
    let store = n.daemon.store.clone();
    // Stops the writer however the test ends, so a failed assertion leaves no thread spinning.
    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = Stop(Arc::new(AtomicBool::new(false)));
    let writer = {
        let stop = stop.0.clone();
        std::thread::spawn(move || {
            let mut at = 0;
            while !stop.load(Ordering::Relaxed) {
                at += 1;
                store.lock().note_device_seen("writer", at).unwrap();
                std::thread::yield_now();
            }
        })
    };
    for i in 0..20 {
        let copy = restart_copy(&n, &format!("data-copy-{i}"));
        let opened = wasl_store::Store::open(copy.join("wasl.db")).unwrap();
        assert!(opened.get_pair("p").unwrap().is_some(), "copy {i} has the pair");
    }
    drop(stop);
    writer.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_is_cut_off() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    std::fs::write(a.root.join("before.txt"), b"x").unwrap();
    a.daemon.run("p", Trigger::Manual).await;

    da.remove_member(db.id()).unwrap();
    assert!(da.connected().is_empty());
    std::fs::write(a.root.join("after.txt"), b"secret").unwrap();
    a.daemon.run("p", Trigger::Manual).await;

    // A closed B's own link too, and B gets nothing new.
    let rb = b.daemon.run("p", Trigger::Manual).await;
    assert!(!b.root.join("after.txt").exists(), "{:?}", rb.message);
    assert!(db.connect(da.local_addr().unwrap()).await.is_err());
}

/// `len` bytes that don't compress, different for each `seed`.
fn music(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn put(n: &Node, rel: &str, bytes: &[u8], mtime_s: u64) {
    let p = n.root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, bytes).unwrap();
    let at = std::time::UNIX_EPOCH + Duration::from_secs(mtime_s);
    std::fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

/// Every file in the folder: its bytes and time.
fn tree(root: &std::path::Path) -> std::collections::BTreeMap<String, (Vec<u8>, std::time::SystemTime)> {
    let mut out = std::collections::BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
                continue;
            }
            let rel = e
                .path()
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .replace('\\', "/");
            let at = e.metadata().unwrap().modified().unwrap();
            out.insert(rel, (std::fs::read(e.path()).unwrap(), at));
        }
    }
    out
}

async fn preview_of(n: &Node) -> Result<wasl_engine::Preview, wasl_ipc::RemoteError> {
    let v = n
        .daemon
        .handle(wasl_ipc::Request::Preview { id: "p".into() })
        .await?;
    Ok(serde_json::from_value(v).unwrap())
}

/// An empty folder that isn't waiting for a preview is counted as before: every file here is sent.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_folder_that_is_not_waiting_is_still_sent_everything() {
    let (a, _b) = pair_up().await;
    put(&a, "one.txt", b"one", 1_600_000_000);
    let preview = preview_of(&a).await.unwrap();
    let s = &preview.plan.summary;
    assert_eq!((1, 0), (s.uploads, s.not_compared), "{s:?}");
    let keys: Vec<&str> = preview.note_words.iter().map(|w| w.key.as_str()).collect();
    assert_eq!(vec!["wait.start_there_first"], keys);
}

/// A folder two devices kept in step with Syncthing: the first preview says it is already the same,
/// and only the one file that differs is ever sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_taken_over_from_syncthing_sends_only_what_differs() {
    const FILES: usize = 300;
    const CHANGED: usize = 200_000;
    let (a, b) = pair_up().await;
    for i in 0..FILES {
        let (rel, bytes) = (
            format!("Album {}/{i:03}.flac", i % 12),
            music(2_000, i as u64 + 1),
        );
        put(&a, &rel, &bytes, 1_600_000_000 + i as u64);
        put(&b, &rel, &bytes, 1_650_000_000 + 7 * i as u64);
    }
    // The same songs, their names spelled in another case or with the accent apart.
    let spelled = [
        ("Live/Song.flac", "Live/song.flac"),
        ("Live/Caf\u{e9}.flac", "Live/Cafe\u{301}.flac"),
    ];
    for (n, (on_a, on_b)) in spelled.iter().enumerate() {
        let bytes = music(2_000, 1_000 + n as u64);
        put(&a, on_a, &bytes, 1_600_000_000);
        put(&b, on_b, &bytes, 1_650_000_000);
    }
    put(&a, "Album 0/changed.flac", &music(CHANGED, 5_001), 1_600_000_000);
    put(&b, "Album 0/changed.flac", &music(CHANGED, 5_002), 1_650_000_000);
    // What Syncthing keeps for itself, and a folder its rules leave out, on one device each.
    for own in [
        ".stfolder/m.txt",
        ".stversions/old.flac",
        "Album 0/~syncthing~x.flac.tmp",
        "Album 0/.syncthing.y.flac.tmp",
        "Podcasts/news.mp3",
        "Podcasts/skip/x.mp3",
    ] {
        put(&a, own, b"stays here", 1_600_000_000);
    }
    let stignore = "!/Podcasts/keep.mp3\n(?d)/Podcasts\n";
    put(&a, ".stignore", stignore.as_bytes(), 1_600_000_000);
    let asked = a
        .daemon
        .handle(wasl_ipc::Request::SyncthingFolder {
            folder: a.root.to_str().unwrap().into(),
            lang: Some(wasl_proto::Lang::Ar),
        })
        .await
        .unwrap();
    let asked: wasl_proto::syncthing::SyncthingFolder = serde_json::from_value(asked).unwrap();
    assert!(asked.is_syncthing);
    assert_eq!(2, asked.rules.len());
    assert_eq!(1, asked.problems.len(), "the (?d) alone isn't carried: {asked:?}");
    assert_eq!("syncthing.keeps_ignored", asked.problems[0].words.key);
    assert!(asked.problems[0].words.text.contains("وصل"));

    for (n, rules) in [(&a, Some(asked.rules.clone())), (&b, None)] {
        let mut p = n.daemon.store.lock().get_pair("p").unwrap().unwrap();
        p.sync_hidden = true;
        p.ordered_rules = rules;
        n.daemon.store.lock().update_pair(&p).unwrap();
        let mut st = p.status;
        st.hold_for_preview = true;
        n.daemon.store.lock().set_pair_status("p", &st).unwrap();
    }
    let (was_a, was_b) = (tree(&a.root), tree(&b.root));

    // The other side still waits for its own preview: its list isn't given, so nothing is counted as
    // to be sent to it, and how many files here aren't compared yet is said.
    for n in [&a, &b] {
        let early = preview_of(n).await.unwrap();
        let s = &early.plan.summary;
        assert_eq!((0, 0, 0), (s.uploads, s.downloads, s.unchanged), "{s:?}");
        assert!(early.plan.actions.is_empty(), "{:?}", early.plan.actions);
        assert!(s.not_compared > FILES as u32, "{s:?}");
        assert_eq!(s.local_files, s.not_compared, "{s:?}");
        let wait = match early.note_words.as_slice() {
            [w] if w.key == "wait.not_compared_yet" => w,
            other => panic!("{other:?}"),
        };
        assert_eq!(Some(u64::from(s.not_compared)), wait.values.count);
        assert!(wait.text.contains("aren't copied again"), "{}", wait.text);
        assert!(wait.text.contains("on either device"), "{}", wait.text);
        assert_ne!(wait.text, wait.in_lang(Lang::Ar).text);
        assert_eq!(early.plan.summary.warnings, vec![wait.text.clone()]);
    }

    a.daemon.run("p", Trigger::Preview).await;
    // This side is started by now, so only the other one is left to start.
    let left = preview_of(&a).await.unwrap();
    let keys: Vec<&str> = left.note_words.iter().map(|w| w.key.as_str()).collect();
    assert_eq!(vec!["wait.start_on_that_device"], keys);
    let wait = &left.note_words[0];
    assert!(
        wait.text.contains("Start the folder on Desktop."),
        "{}",
        wait.text
    );
    assert_ne!(wait.text, wait.in_lang(Lang::Ar).text);
    let p = preview_of(&b).await.unwrap();
    let s = &p.plan.summary;
    assert_eq!(FILES as u32, s.unchanged, "already the same: {s:?}");
    assert_eq!(0, s.not_compared, "{s:?}");
    assert_eq!(
        (0, 0, 1, 0),
        (s.uploads, s.downloads, s.conflicts, s.delete_local),
        "{s:?}"
    );
    assert_eq!(4, s.skips, "both spellings of both names are held: {s:?}");
    for (on_a, on_b) in &spelled {
        assert!(
            p.notes.iter().any(|n| n.contains(on_a) && n.contains(on_b)),
            "{:?}",
            p.notes
        );
    }
    assert_eq!(was_b, tree(&b.root), "a preview changes nothing");
    let held = b
        .daemon
        .store
        .lock()
        .get_pair("p")
        .unwrap()
        .unwrap()
        .status
        .hold_for_preview;
    assert!(held, "and starts nothing");

    let (mut bytes, mut files) = (0, 0);
    for (n, trigger) in [
        (&b, Trigger::Preview),
        (&a, Trigger::Manual),
        (&b, Trigger::Manual),
        (&a, Trigger::Manual),
    ] {
        let s = n.daemon.run("p", trigger).await.summary.unwrap();
        bytes += s.download_bytes;
        files += s.downloads;
    }
    // Both versions of it: the one that won, and the other as the copy kept beside it.
    assert_eq!((2, 2 * CHANGED as u64), (files, bytes));
    let (now_a, now_b) = (tree(&a.root), tree(&b.root));
    for (was, now) in [(&was_a, &now_a), (&was_b, &now_b)] {
        for (rel, f) in was.iter().filter(|(r, _)| !r.contains("changed")) {
            assert_eq!(Some(f), now.get(rel), "{rel} is as it was");
        }
        assert_eq!(was.len() + 1, now.len(), "only the kept copy is new");
    }
    assert!(
        !now_b
            .keys()
            .any(|k| k.contains(".st") || k.contains("syncthing") || k.contains("Podcasts"))
    );
}

/// The preview of a pair that syncs only with devices says why there is nothing to compare with,
/// and by the entry's key whether that is something to wait for (`wait.`) or to change
/// (`refused.`).
#[tokio::test(flavor = "multi_thread")]
async fn a_devices_only_preview_names_why_it_cannot_compare() {
    // Offered to no device: nothing to wait for.
    let a = node("Solo");
    refused_as(&a, "refused.no_device_for_folder", None).await;

    // Its device is not connected.
    let (a, b) = (node("Laptop"), node("Desktop"));
    let db = b.daemon.devices.clone().unwrap();
    a.daemon
        .devices
        .clone()
        .unwrap()
        .add_member(db.public_key(), &db.name(), 1)
        .unwrap();
    refused_as(&a, "wait.device_not_connected", Some("Desktop")).await;

    // Connected, and it has not accepted the folder.
    let (a, b) = pair_up().await;
    b.daemon
        .store
        .lock()
        .set_share_id("p", &ShareId([9; 16]).to_hex())
        .unwrap();
    refused_as(&a, "wait.folder_not_accepted", Some("Desktop")).await;
}

async fn refused_as(n: &Node, key: &str, device: Option<&str>) {
    let e = preview_of(n).await.unwrap_err();
    let entry = e.entry.unwrap_or_else(|| panic!("no entry for {}", e.message));
    assert_eq!(key, entry.key, "{}", e.message);
    assert_eq!(device, entry.values.device.as_deref(), "{}", e.message);
    assert_eq!(e.message, entry.text);
    assert_ne!(entry.text, entry.in_lang(Lang::Ar).text);
}

/// A preview that is waiting or reading is listed for its progress, and "cancel preview" ends it.
#[tokio::test(flavor = "multi_thread")]
async fn a_devices_only_preview_can_be_watched_and_stopped() {
    let (a, _b) = pair_up().await;
    // A run holds the folder: the preview waits for it.
    let held = a.daemon.engine.pair_locks().try_acquire("p").unwrap();
    let waiting = {
        let d = a.daemon.clone();
        tokio::spawn(async move { d.handle(wasl_ipc::Request::Preview { id: "p".into() }).await })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.daemon.engine.preview_progress("p").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the preview is not listed");
    a.daemon.engine.cancel_preview("p");
    let e = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("cancel did not end the preview")
        .unwrap()
        .unwrap_err();
    assert!(e.message.contains("cancelled"), "{}", e.message);
    drop(held);
    assert!(a.daemon.engine.preview_progress("p").is_none());
    preview_of(&a).await.unwrap();
}

/// The service's requests report and stop the preview of a folder that syncs with devices only.
#[tokio::test(flavor = "multi_thread")]
async fn a_devices_only_preview_is_watched_and_stopped_by_request() {
    use wasl_ipc::Request;
    let (a, _b) = pair_up().await;
    let progress = async || {
        let v = a
            .daemon
            .handle(Request::PreviewProgress { id: "p".into() })
            .await
            .unwrap();
        serde_json::from_value::<Option<wasl_proto::Progress>>(v).unwrap()
    };
    // A run holds the folder: the preview waits for it.
    let held = a.daemon.engine.pair_locks().try_acquire("p").unwrap();
    let waiting = {
        let d = a.daemon.clone();
        tokio::spawn(async move { d.handle(Request::Preview { id: "p".into() }).await })
    };
    let seen = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(seen) = progress().await {
                break seen;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the preview is not reported");
    assert_eq!("p", seen.pair_id);
    a.daemon
        .handle(Request::CancelPreview { id: "p".into() })
        .await
        .unwrap();
    let e = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("cancel did not end the preview")
        .unwrap()
        .unwrap_err();
    assert!(e.message.contains("cancelled"), "{}", e.message);
    drop(held);
    assert_eq!(None, progress().await);
}

/// The removed device's own connection, on which it asks nothing, ends with the removal: also while
/// a pairing code is open, when any other device may be connected.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_devices_open_connection_ends_at_once() {
    for pairing in [false, true] {
        let (a, b) = pair_up().await;
        let (da, db) = (
            a.daemon.devices.clone().unwrap(),
            b.daemon.devices.clone().unwrap(),
        );
        let to_a = da.local_addr().unwrap();
        let link = db.endpoint().connect(to_a, Some(da.id())).await.unwrap();
        if pairing {
            da.open_pairing(Arc::new(Nothing));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(link.is_open());
        da.remove_member(db.id()).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(2), link.closed()).await;
        assert!(ended.is_ok(), "still connected, pairing open: {pairing}");
    }
}

/// Another member's news of the removal cuts the device off too, and members stay connected.
#[tokio::test(flavor = "multi_thread")]
async fn news_of_a_removal_ends_only_the_removed_devices_connection() {
    let (a, b) = pair_up().await;
    let c = node("Phone");
    join(&a, &c).await;
    let [da, db, dc] = [&a, &b, &c].map(|n| n.daemon.devices.clone().unwrap());
    db.receive_ops(&da.group_ops()).unwrap();
    let to_b = db.local_addr().unwrap();
    let from_a = da.endpoint().connect(to_b, Some(db.id())).await.unwrap();
    let from_c = dc.endpoint().connect(to_b, Some(db.id())).await.unwrap();
    let removal = da.remove_member(dc.id()).unwrap();
    db.receive_ops(&[removal]).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(2), from_c.closed()).await;
    assert!(ended.is_ok(), "C is still connected to B");
    assert!(from_a.is_open());
}

/// C adds D while A removes C: once B hears of both, D is no member either, though nobody removed it.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_whose_adding_no_longer_counts_is_disconnected_too() {
    // Nobody is connected to A, so A does not hear of D from B.
    let nodes = ["Laptop", "Desktop", "Phone", "Tablet"].map(node);
    let [da, db, dc, dd] = nodes.each_ref().map(|n| n.daemon.devices.clone().unwrap());
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    da.add_member(dc.public_key(), "Phone", 2).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    dc.add_member(dd.public_key(), "Tablet", 3).unwrap();
    dd.join(&dc.group_ops(), &dc.public_key()).unwrap();
    db.receive_ops(&dc.group_ops()).unwrap();
    let to_b = db.local_addr().unwrap();
    let from_d = dd.endpoint().connect(to_b, Some(db.id())).await.unwrap();
    let removal = da.remove_member(dc.id()).unwrap();
    db.receive_ops(&[removal]).unwrap();
    assert!(!db.trusts_key(&dd.public_key()));
    assert!(!db.group_removed(&dd.id()));
    let ended = tokio::time::timeout(Duration::from_secs(2), from_d.closed()).await;
    assert!(ended.is_ok(), "D is still connected to B");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_not_shared_yet_is_skipped_with_a_reason() {
    let a = node("Solo");
    a.daemon
        .store
        .lock()
        .connection()
        .execute("DELETE FROM pair_shares", [])
        .unwrap();
    let r = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Skipped, r.status);
    assert!(r.message.unwrap().contains("isn't shared"));
}

/// #101 review: a shared device-only pair moved to another folder loses its share. It stays a
/// device-only pair, held; its preview lifts the hold, and it waits to be shared again.
#[tokio::test(flavor = "multi_thread")]
async fn a_shared_device_only_pair_moved_to_another_folder_stays_held_until_shared_again() {
    let a = node("Solo");
    let other = a.root.parent().unwrap().join("Other");
    std::fs::create_dir_all(&other).unwrap();
    let mut moved = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    moved.local_root = other.to_str().unwrap().into();
    assert!(a.daemon.store.lock().update_pair(&moved).unwrap());
    let got = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    assert_eq!(Route::Devices, got.route);
    assert!(got.status.hold_for_preview);

    let manual = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(Some(wasl_engine::HOLD_MESSAGE.to_string()), manual.message);
    let preview = a.daemon.run("p", Trigger::Preview).await;
    assert_eq!(RunStatus::Skipped, preview.status);
    assert!(preview.message.unwrap().contains("isn't shared"));
    let got = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    assert!(
        got.status.hold_for_preview,
        "an unshared pair's preview keeps the hold"
    );

    // Shared again, the next run still waits for a preview instead of syncing.
    a.daemon.store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
    let next = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(Some(wasl_engine::HOLD_MESSAGE.to_string()), next.message);
    let got = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    assert!(got.status.hold_for_preview);
    // Now a preview lifts it.
    a.daemon.run("p", Trigger::Preview).await;
    let got = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    assert!(
        !got.status.hold_for_preview,
        "the shared pair's preview lifted the hold"
    );
}

/// #94: the same rule without the daemon. The FFI starts a preview with `engine.sync(Preview)`,
/// which writes `approve_once`, then calls `Devices::sync_pair`: an unshared held pair keeps its
/// hold there too, and the approval is used up.
#[tokio::test(flavor = "multi_thread")]
async fn an_unshared_held_pair_keeps_its_hold_when_devices_sync_it_directly() {
    let a = node("Solo");
    let other = a.root.parent().unwrap().join("Other");
    std::fs::create_dir_all(&other).unwrap();
    let mut moved = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    moved.local_root = other.to_str().unwrap().into();
    assert!(a.daemon.store.lock().update_pair(&moved).unwrap());
    let devices = a.daemon.devices.clone().unwrap();

    // What `engine.sync(Preview)` writes before the devices run.
    a.daemon.store.lock().set_approve_once("p").unwrap();
    let pair = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    assert!(pair.status.hold_for_preview && pair.status.approve_once);
    let r = devices.sync_pair(&pair, Trigger::Manual).await;
    assert_eq!(RunStatus::Skipped, r.status);
    assert_eq!(Some(wasl_devices::NOT_SHARED.to_string()), r.message);
    let got = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    assert!(got.status.hold_for_preview, "an unshared pair keeps its hold");
    assert!(!got.status.approve_once, "the approval is used up");

    // Shared again, a run without a fresh approval still waits for the preview.
    a.daemon.store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
    let r = devices.sync_pair(&got, Trigger::Manual).await;
    assert_eq!(Some(wasl_engine::HOLD_MESSAGE.to_string()), r.message);
    assert!(
        a.daemon
            .store
            .lock()
            .get_pair("p")
            .unwrap()
            .unwrap()
            .status
            .hold_for_preview
    );

    // A fresh approval on the shared pair lifts the hold.
    a.daemon.store.lock().set_approve_once("p").unwrap();
    devices.sync_pair(&got, Trigger::Manual).await;
    let got = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    assert!(
        !got.status.hold_for_preview,
        "the shared pair's approval lifted the hold"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_are_listed_shared_and_removed_through_the_protocol() {
    use wasl_ipc::{DevicesInfo, Request};
    let (a, b) = pair_up().await;
    let info: DevicesInfo = serde_json::from_value(a.daemon.handle(Request::Devices).await.unwrap()).unwrap();
    assert!(info.enabled);
    assert_eq!(2, info.devices.len());
    let me = info.devices.iter().find(|d| d.this_device).unwrap();
    assert_eq!("Laptop", me.name);
    let other = info.devices.iter().find(|d| !d.this_device).unwrap();
    assert!(other.connected);

    // This computer cannot remove itself here; an unknown ID is refused.
    assert!(
        a.daemon
            .handle(Request::RemoveDevice { id: me.id.clone() })
            .await
            .is_err()
    );
    assert!(
        a.daemon
            .handle(Request::RemoveDevice {
                id: "WASL-NOPE".into()
            })
            .await
            .is_err()
    );

    // Sharing a Drive-only pair adds devices to its route; a code joins the same share.
    let mut drive_only = Pair::new("q", "Docs", a.root.to_str().unwrap());
    drive_only.drive_folder_id = Some("F".into());
    a.daemon.store.lock().create_pair(&drive_only).unwrap();
    let code: String = serde_json::from_value(
        a.daemon
            .handle(Request::SharePair {
                id: "q".into(),
                share: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    let q = a.daemon.store.lock().get_pair("q").unwrap().unwrap();
    assert_eq!(Route::DriveAndDevices, q.route);
    // Sharing again keeps the code; it can be read back.
    let again: String = serde_json::from_value(
        a.daemon
            .handle(Request::SharePair {
                id: "q".into(),
                share: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(code, again);
    let read: Option<String> = serde_json::from_value(
        a.daemon
            .handle(Request::ShareCode { id: "q".into() })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(Some(code.clone()), read);
    assert!(
        a.daemon
            .handle(Request::SharePair {
                id: "p".into(),
                share: Some(code.clone())
            })
            .await
            .is_err(),
        "one code names one pair here"
    );
    let mut on_b = Pair::new("q2", "Docs", b.root.to_str().unwrap());
    on_b.route = Route::Devices;
    b.daemon.store.lock().create_pair(&on_b).unwrap();
    b.daemon
        .handle(Request::SharePair {
            id: "q2".into(),
            share: Some(code.clone()),
        })
        .await
        .unwrap();
    assert_eq!(Some(code), b.daemon.store.lock().share_id("q2").unwrap());
    a.daemon
        .handle(Request::UnsharePair { id: "q".into() })
        .await
        .unwrap();
    assert_eq!(
        Route::Drive,
        a.daemon.store.lock().get_pair("q").unwrap().unwrap().route
    );

    a.daemon
        .handle(Request::RemoveDevice { id: other.id.clone() })
        .await
        .unwrap();
    let info: DevicesInfo = serde_json::from_value(a.daemon.handle(Request::Devices).await.unwrap()).unwrap();
    assert_eq!(1, info.devices.len());
}

/// Waits until `node`'s pairing reaches `stage` (or fails).
async fn until(node: &Node, stage: wasl_ipc::PairingStage) -> wasl_ipc::PairingStatus {
    let p = node.daemon.pairing.clone().unwrap();
    for _ in 0..200 {
        let s = p.status();
        if s.stage == stage || s.stage == wasl_ipc::PairingStage::Failed {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("pairing never reached {stage:?}: {:?}", p.status());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_computers_pair_with_a_code_and_then_sync() {
    use wasl_ipc::PairingStage::*;
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (pa, pb) = (
        a.daemon.pairing.clone().unwrap(),
        b.daemon.pairing.clone().unwrap(),
    );
    let invite = pa.invite().unwrap();
    assert_eq!(Waiting, invite.stage);
    pb.join(invite.code.as_deref().unwrap()).unwrap();

    let (sa, sb) = (until(&a, Confirm).await, until(&b, Confirm).await);
    assert_eq!(Confirm, sa.stage, "{sa:?}");
    assert_eq!(Confirm, sb.stage, "{sb:?}");
    assert_eq!(4, sa.words.len());
    assert_eq!(sa.words, sb.words, "both screens show the same words");
    // Beside the words, each screen can show which device is asking.
    let (ida, idb) = (
        a.daemon.devices.as_ref().unwrap().id().to_string(),
        b.daemon.devices.as_ref().unwrap().id().to_string(),
    );
    assert_eq!(Some(idb.clone()), sa.peer_id);
    assert_eq!(Some("Desktop".into()), sa.peer_name, "known from the first round");
    assert_eq!(Some(ida), sb.peer_id);

    pa.confirm(true).unwrap();
    pb.confirm(true).unwrap();
    let (sa, sb) = (until(&a, Paired).await, until(&b, Paired).await);
    assert_eq!(Paired, sa.stage, "{sa:?}");
    assert_eq!(Paired, sb.stage, "{sb:?}");
    assert_eq!(Some("Desktop".into()), sa.peer_name);
    assert_eq!(Some("Laptop".into()), sb.peer_name);

    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    assert_eq!(da.members(), db.members());
    assert_eq!(2, da.members().len());

    // Now they sync like any two members.
    da.connect(db.local_addr().unwrap()).await.unwrap();
    std::fs::write(a.root.join("after-pairing.txt"), b"hi").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        b"hi".to_vec(),
        std::fs::read(b.root.join("after-pairing.txt")).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn different_words_add_no_one_and_a_stranger_reads_nothing_while_a_code_is_open() {
    use wasl_ipc::PairingStage::*;
    let (a, b) = (node("Laptop"), node("Stranger"));
    std::fs::write(a.root.join("private.txt"), b"secret").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    let pa = a.daemon.pairing.clone().unwrap();
    pa.invite().unwrap();

    // While the code is open the stranger can connect, but asks for the pair in vain.
    let db = b.daemon.devices.clone().unwrap();
    let da = a.daemon.devices.clone().unwrap();
    let stranger = wasl_net::Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        db.key(),
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let link = stranger
        .connect(da.local_addr().unwrap(), Some(da.id()))
        .await
        .unwrap();
    use wasl_net::PeerLink as _;
    assert!(link.shared().await.unwrap().is_empty());
    assert!(link.changes_since(SHARE, 0, 100).await.is_err());

    // The words do not match for the person on A: nothing is added, and the code is closed.
    let pb = b.daemon.pairing.clone().unwrap();
    let code = pa.status().code.unwrap();
    pb.join(&code).unwrap();
    until(&a, Confirm).await;
    pa.confirm(false).unwrap();
    assert_eq!(Failed, until(&b, Paired).await.stage);
    assert_eq!(1, da.members().len());
    assert!(
        link.shared().await.is_err(),
        "the stranger's connection is refused once the code closes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_code_never_makes_a_stranger_a_sync_source_and_junk_does_not_use_it_up() {
    use wasl_ipc::PairingStage::*;
    use wasl_net::PeerLink as _;
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let pa = a.daemon.pairing.clone().unwrap();
    let code = pa.invite().unwrap().code.unwrap();

    // A's endpoint lets any key in while the code is open, but A never keeps a stranger as a
    // device to sync with, in either direction.
    assert!(da.connect(db.local_addr().unwrap()).await.is_err());
    assert!(da.connected().is_empty());

    // A round that opens without a Hello is refused and leaves the code usable.
    let stranger = wasl_net::Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &wasl_net::DeviceKey::from_seed(&[77; 32]),
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let link = stranger
        .connect(da.local_addr().unwrap(), Some(da.id()))
        .await
        .unwrap();
    assert!(
        link.pair(wasl_net::PairRound {
            msgs: Vec::new(),
            name: None
        })
        .await
        .is_err()
    );
    let pb = b.daemon.pairing.clone().unwrap();
    pb.join(&code).unwrap();
    assert_eq!(Confirm, until(&b, Confirm).await.stage);

    // The joiner says no: the inviter's code closes at once.
    pb.confirm(false).unwrap();
    assert_eq!(Failed, until(&a, Paired).await.stage);
    assert!(link.shared().await.is_err(), "the code is closed for everyone");
}

/// Waits (up to 10 s) until `cond` holds.
async fn eventually(what: &str, cond: impl Fn() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never: {what}");
}

/// Another member removes the device that is being added while the words show (#188): neither
/// screen is left waiting, and the device is told why.
#[tokio::test(flavor = "multi_thread")]
async fn a_joiner_removed_while_the_words_show_ends_the_pairing_on_both() {
    use wasl_ipc::PairingStage::*;
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (pa, pb) = (
        a.daemon.pairing.clone().unwrap(),
        b.daemon.pairing.clone().unwrap(),
    );
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let invite = pa.invite().unwrap();
    pb.join(invite.code.as_deref().unwrap()).unwrap();
    assert_eq!(Confirm, until(&a, Confirm).await.stage);
    assert_eq!(Confirm, until(&b, Confirm).await.stage);
    // What the news of another member's addition and removal does here.
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    da.remove_member(db.id()).unwrap();
    // Each person may still answer: the answer changes nothing.
    let _ = pb.confirm(true);
    let _ = pa.confirm(true);
    let (sa, sb) = (until(&a, Failed).await, until(&b, Failed).await);
    assert_eq!(Some("pair.other"), sa.failure.as_deref(), "{sa:?}");
    assert_eq!(Some("pair.device_removed"), sb.failure.as_deref(), "{sb:?}");
    assert_eq!(1, da.members().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removal_and_an_addition_reach_the_other_members() {
    let (a, b, c) = (node("Laptop"), node("Desktop"), node("Tablet"));
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    da.add_member(dc.public_key(), "Tablet", 2).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    for (x, y) in [
        (&da, &db),
        (&db, &da),
        (&db, &dc),
        (&dc, &db),
        (&da, &dc),
        (&dc, &da),
    ] {
        assert_eq!(y.id(), x.connect(y.local_addr().unwrap()).await.unwrap());
    }

    // C's person keeps B (A added both, so B is new to C), so C's runs ask B.
    dc.keep_device(db.id()).unwrap();

    // A removes C. A tells B, B asks A for the news and cuts C off at once.
    da.remove_member(dc.id()).unwrap();
    eventually("B learns of the removal", || !db.trusts_key(&dc.public_key())).await;
    // B closes its link to C in the same step that drops trust.
    assert!(!db.connected().contains(&dc.id()));
    std::fs::write(b.root.join("after.txt"), b"not for C").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    // B closes C's own link too, without waiting for C to ask for something, and C gets nothing; a
    // new connection is refused at the handshake.
    eventually("C's link to B closes", || !dc.connected().contains(&db.id())).await;
    c.daemon.run("p", Trigger::Manual).await;
    assert!(!c.root.join("after.txt").exists());
    assert!(dc.connect(db.local_addr().unwrap()).await.is_err());

    // D is paired through A; B, connected to A, trusts it too, and they sync directly.
    let d = node("Phone");
    let dd = d.daemon.devices.clone().unwrap();
    da.add_member(dd.public_key(), "Phone", 3).unwrap();
    dd.join(&da.group_ops(), &da.public_key()).unwrap();
    eventually("B learns of the addition", || db.trusts_key(&dd.public_key())).await;
    // A added both, so B and D are new to each other (docs/INTRODUCTIONS.md §3.1): each side's
    // person keeps the other before they sync.
    db.keep_device(dd.id()).unwrap();
    dd.keep_device(db.id()).unwrap();
    assert_eq!(db.id(), dd.connect(db.local_addr().unwrap()).await.unwrap());
    d.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        b"not for C".to_vec(),
        std::fs::read(d.root.join("after.txt")).unwrap()
    );
    assert_eq!(da.members(), db.members());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_kept_to_the_lan_never_syncs_over_a_link_beyond_it() {
    // B sees A out on the internet, so it makes no connection home for A to answer with one.
    let (a, b) = (
        node("Laptop"),
        node_with("Desktop", |c| c.nets = at("203.0.113.5", false)),
    );
    set_reach(&b, wasl_core::Reach::LanAndInternet, false);
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    // A's link to B is one made over the internet (as a hole punch would be).
    let link = da
        .endpoint()
        .connect(db.local_addr().unwrap(), Some(db.id()))
        .await
        .unwrap();
    da.adopt_link(link, wasl_devices::LinkPath::Punched).await;
    std::fs::write(b.root.join("far.txt"), b"x").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    // Reach "LAN" (the default): nothing comes over it.
    a.daemon.run("p", Trigger::Manual).await;
    assert!(!a.root.join("far.txt").exists());
    // Reach "LAN and internet": it does.
    let mut pair = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    pair.reach = wasl_core::Reach::LanAndInternet;
    a.daemon.store.lock().update_pair(&pair).unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    assert!(a.root.join("far.txt").exists());
}

/// Answers nothing.
struct Nothing;

#[async_trait::async_trait]
impl wasl_net::PeerService for Nothing {
    async fn shared(&self, _: wasl_net::DeviceId) -> Vec<ShareId> {
        Vec::new()
    }
    async fn changes_since(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: u64,
        _: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk_list(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<Vec<u8>> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn notify(&self, _: wasl_net::DeviceId, _: ShareId, _: u64) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_found_on_the_lan_never_sees_this_device_even_while_a_code_is_open() {
    let a = node("Laptop");
    let da = a.daemon.devices.clone().unwrap();
    a.daemon.pairing.clone().unwrap().invite().unwrap();
    let asked: Arc<std::sync::Mutex<Vec<[u8; 32]>>> = Arc::default();
    let seen = asked.clone();
    let stranger = wasl_net::Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &wasl_net::DeviceKey::from_seed(&[66; 32]),
        Arc::new(move |pk: &[u8; 32]| {
            seen.lock().unwrap().push(*pk);
            true
        }),
    )
    .unwrap();
    stranger.serve(Arc::new(Nothing));
    assert_eq!(None, da.connect_found(&[stranger.local_addr().unwrap()]).await);
    assert!(
        asked.lock().unwrap().is_empty(),
        "A refused the stranger before showing its own certificate"
    );
    assert!(da.connected().is_empty());
}

/// A, B and C in one group (A added both); B and C connected to each other, A to nobody.
async fn three_with_a_apart() -> (Node, Node, Node) {
    let (a, b, c) = (node("Laptop"), node("Desktop"), node("Tablet"));
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    da.add_member(dc.public_key(), "Tablet", 2).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    assert_eq!(dc.id(), db.connect(dc.local_addr().unwrap()).await.unwrap());
    assert_eq!(db.id(), dc.connect(db.local_addr().unwrap()).await.unwrap());
    (a, b, c)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removal_reaches_a_member_that_never_meets_the_remover() {
    // S2-1: A removes C while B is away (B and A are never online together). B later reads the
    // group files in the app-data folder and cuts C off.
    let (a, b, c) = three_with_a_apart().await;
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    let app_data = wasl_net::rendezvous::MemoryRendezvous::new();
    da.remove_member(dc.id()).unwrap();
    wasl_devices::board::publish(&da, &app_data).await.unwrap();
    // C publishes too (it does not know yet); nobody reads a removed device's file.
    wasl_devices::board::publish(&dc, &app_data).await.unwrap();
    assert!(db.trusts_key(&dc.public_key()), "B has not heard yet");

    assert!(wasl_devices::board::read(&db, &app_data).await.unwrap());
    assert!(!db.trusts_key(&dc.public_key()));
    assert!(!db.connected().contains(&dc.id()), "C's link closed at once");
    std::fs::write(b.root.join("after.txt"), b"not for C").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    c.daemon.run("p", Trigger::Manual).await;
    assert!(!c.root.join("after.txt").exists());
    assert!(dc.connect(db.local_addr().unwrap()).await.is_err());
    assert_eq!(da.members(), db.members());
    // Read again: nothing new.
    assert!(!wasl_devices::board::read(&db, &app_data).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_group_files_are_written_on_change_and_read_at_start() {
    let (a, b, c) = three_with_a_apart().await;
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    let app_data: Arc<dyn wasl_net::rendezvous::Rendezvous> =
        Arc::new(wasl_net::rendezvous::MemoryRendezvous::new());
    let fast = wasl_devices::BoardTiming {
        check_every: Duration::from_millis(20),
        read_every: Duration::from_millis(50),
    };
    let store = app_data.clone();
    let on_a = tokio::spawn(wasl_devices::board::run(
        da.clone(),
        move || Some(store.clone()),
        fast,
    ));
    da.remove_member(dc.id()).unwrap();
    let name = wasl_net::rendezvous::group_file_name(&da.genesis(), &da.id());
    let mut written = false;
    for _ in 0..200 {
        if let Some(bytes) = app_data.get(&name).await.unwrap() {
            let ops = wasl_net::rendezvous::parse_group_file(&bytes).unwrap();
            if ops.len() == da.group_ops().len() {
                written = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(written, "A wrote its removal of C");
    // B starts its loop later and reads at once.
    let store = app_data.clone();
    let on_b = tokio::spawn(wasl_devices::board::run(
        db.clone(),
        move || Some(store.clone()),
        fast,
    ));
    eventually("B learns of the removal from the app-data folder", || {
        !db.trusts_key(&dc.public_key())
    })
    .await;
    // No store (devices on the LAN only): the loop leaves the folder alone.
    use wasl_net::rendezvous::Rendezvous as _;
    let quiet = wasl_net::rendezvous::MemoryRendezvous::new();
    let on_c = tokio::spawn(wasl_devices::board::run(dc.clone(), || None, fast));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(quiet.list("").await.unwrap().is_empty());
    for t in [on_a, on_b, on_c] {
        t.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_signers_operations_are_taken_in_at_a_bounded_rate() {
    // S2-2: however many operations a member sends at once, each signer's are taken in at most
    // OPS_PER_SIGNER_PER_MINUTE a minute; the rest come again at a later exchange.
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    let extra = wasl_net::group::OPS_PER_SIGNER_PER_MINUTE + 6;
    for n in 0..extra {
        let k = wasl_net::DeviceKey::from_seed(&[n as u8 + 10; 32]);
        da.add_member(k.public(), "Extra", 2).unwrap();
    }
    assert!(db.receive_ops(&da.group_ops()).unwrap());
    assert_eq!(db.members().len(), 2 + wasl_net::group::OPS_PER_SIGNER_PER_MINUTE);
    // Taken in already: sending them again costs nothing and changes nothing.
    assert!(!db.receive_ops(&da.group_ops()).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn forged_operations_in_a_members_name_do_not_use_up_its_share() {
    // Anyone who can write a group file (a removed device that still has the Google account) can
    // claim any signer. Operations whose signature does not check against that member's key cost
    // the member nothing, so its real removal still gets in at once.
    let (a, b, c) = (node("Laptop"), node("Desktop"), node("Tablet"));
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    da.add_member(dc.public_key(), "Tablet", 2).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    assert!(db.trusts_key(&dc.public_key()));
    let heads = da.group_heads();
    let mut flood = Vec::new();
    for n in 0..(2 * wasl_net::group::OPS_PER_SIGNER_PER_MINUTE) {
        let mut seed = [9u8; 32];
        seed[0] = n as u8;
        let k = wasl_net::DeviceKey::from_seed(&seed);
        flood.push(wasl_net::GroupOp {
            change: wasl_net::group::Change::Add(wasl_net::GroupDevice {
                id: k.id(),
                name: "Junk".into(),
                pk: k.public(),
                added_at: 3,
                added_by: da.id(),
            }),
            parents: heads.clone(),
            signed_by: da.id(),
            signature: [7; 64],
        });
    }
    da.remove_member(dc.id()).unwrap();
    flood.extend(da.group_ops());
    db.receive_ops(&flood).unwrap();
    assert!(!db.trusts_key(&dc.public_key()), "A's removal of C got in");
    assert!(db.members().iter().all(|m| m.name != "Junk"));
}

#[tokio::test(flavor = "multi_thread")]
async fn this_devices_group_file_is_put_back_when_someone_else_changes_it() {
    // A removed device that still has the Google account can overwrite or delete the remover's
    // file in the app-data folder, to keep the news of its removal from devices that rely on
    // Drive. The remover reads its own file back every read round and writes it again.
    let (a, _b, c) = three_with_a_apart().await;
    let (da, dc) = (
        a.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    let app_data: Arc<dyn wasl_net::rendezvous::Rendezvous> =
        Arc::new(wasl_net::rendezvous::MemoryRendezvous::new());
    let fast = wasl_devices::BoardTiming {
        check_every: Duration::from_millis(20),
        read_every: Duration::from_millis(100),
    };
    let store = app_data.clone();
    let on_a = tokio::spawn(wasl_devices::board::run(
        da.clone(),
        move || Some(store.clone()),
        fast,
    ));
    da.remove_member(dc.id()).unwrap();
    let name = wasl_net::rendezvous::group_file_name(&da.genesis(), &da.id());
    let whole = || {
        let (app_data, name, da) = (app_data.clone(), name.clone(), da.clone());
        async move {
            app_data
                .get(&name)
                .await
                .unwrap()
                .and_then(|b| wasl_net::rendezvous::parse_group_file(&b).ok())
                .is_some_and(|ops| ops.len() == da.group_ops().len())
        }
    };
    let mut ok = false;
    for _ in 0..200 {
        if whole().await {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ok, "A wrote its removal of C");
    // C overwrites A's file with an older group, then deletes it: each time it comes back.
    let old = wasl_net::rendezvous::group_file(
        &da.group_ops()[..da.group_ops().len() - 1],
        wasl_net::rendezvous::MAX_GROUP_FILE_BYTES,
    );
    app_data.put(&name, old).await.unwrap();
    let mut back = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if whole().await {
            back = true;
            break;
        }
    }
    assert!(back, "an overwritten file is written again");
    app_data.delete(&name).await.unwrap();
    let mut back = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if whole().await {
            back = true;
            break;
        }
    }
    assert!(back, "a deleted file is written again");
    on_a.abort();
}

// ------------------------------------------------------------- introductions (2026-10)

async fn devices_info(node: &Node) -> wasl_ipc::DevicesInfo {
    serde_json::from_value(node.daemon.handle(wasl_ipc::Request::Devices).await.unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_added_by_another_is_new_and_gets_nothing_until_kept() {
    use wasl_ipc::Request;
    // A adds B, then C; both join through A. On B, A is known (joined through it) and C is new.
    let (a, b, c) = three_with_a_apart().await;
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    let info = devices_info(&b).await;
    let on_b = |id: wasl_net::DeviceId| info.devices.iter().find(|d| d.id == id.to_string()).unwrap();
    assert!(on_b(db.id()).known && on_b(da.id()).known);
    let new = on_b(dc.id());
    assert!(!new.known);
    assert_eq!(Some(da.id().to_string()), new.added_by, "who brought it in");
    // On A, which added both, nobody is new.
    assert!(devices_info(&a).await.devices.iter().all(|d| d.known));

    // B's pair is shared with all its devices: C still gets nothing from B.
    std::fs::write(b.root.join("on-b.txt"), b"for my devices").unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    c.daemon.run("p", Trigger::Manual).await;
    assert!(!c.root.join("on-b.txt").exists());

    // Kept on B: C syncs.
    b.daemon
        .handle(Request::KeepDevice {
            id: dc.id().to_string(),
        })
        .await
        .unwrap();
    assert!(devices_info(&b).await.devices.iter().all(|d| d.known));
    // B is new on C too, and each side decides for itself: C takes nothing from B until kept.
    c.daemon.run("p", Trigger::Manual).await;
    assert!(!c.root.join("on-b.txt").exists());
    dc.keep_device(db.id()).unwrap();
    c.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        b"for my devices".to_vec(),
        std::fs::read(c.root.join("on-b.txt")).unwrap()
    );
    // Keeping a stranger is refused.
    assert!(
        b.daemon
            .handle(Request::KeepDevice {
                id: wasl_net::DeviceKey::from_seed(&[99; 32]).id().to_string()
            })
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_shared_with_chosen_devices_is_served_only_to_them() {
    use wasl_ipc::{PairSharing, Request};
    // A added B and C itself, so both are known on A; A shares its pair with B only.
    let (a, b) = pair_up().await;
    let c = node("Tablet");
    let (da, dc) = (
        a.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    da.add_member(dc.public_key(), "Tablet", 2).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    assert_eq!(da.id(), dc.connect(da.local_addr().unwrap()).await.unwrap());
    let b_id = b.daemon.devices.as_ref().unwrap().id().to_string();
    a.daemon
        .handle(Request::ShareWith {
            id: "p".into(),
            all: false,
            devices: vec![b_id.clone()],
        })
        .await
        .unwrap();
    let sharing: Option<PairSharing> = serde_json::from_value(
        a.daemon
            .handle(Request::Sharing { id: "p".into() })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        Some(PairSharing {
            share: SHARE.to_hex(),
            all_devices: false,
            devices: vec![b_id.clone()],
            drive_kept_by: None,
        }),
        sharing
    );

    std::fs::write(a.root.join("plan.txt"), b"for B").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    c.daemon.run("p", Trigger::Manual).await;
    assert!(!c.root.join("plan.txt").exists(), "C is not on the list");
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(b"for B".to_vec(), std::fs::read(b.root.join("plan.txt")).unwrap());

    // Off the list: B is stopped at its next request.
    a.daemon
        .handle(Request::ShareWith {
            id: "p".into(),
            all: false,
            devices: vec![],
        })
        .await
        .unwrap();
    std::fs::write(a.root.join("later.txt"), b"not for B").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    assert!(!b.root.join("later.txt").exists());

    // Only members, never this device, and only a shared pair.
    for (id, devices) in [
        ("p", vec![da.id().to_string()]),
        (
            "p",
            vec![wasl_net::DeviceKey::from_seed(&[99; 32]).id().to_string()],
        ),
        ("p", vec!["junk".to_string()]),
        ("nope", vec![b_id.clone()]),
    ] {
        assert!(
            a.daemon
                .handle(Request::ShareWith {
                    id: id.into(),
                    all: false,
                    devices
                })
                .await
                .is_err()
        );
    }
}

async fn offers(node: &Node) -> Vec<wasl_ipc::OfferInfo> {
    serde_json::from_value(node.daemon.handle(wasl_ipc::Request::Offers).await.unwrap()).unwrap()
}

/// Waits (up to 10 s) until `node` holds offers matching `cond`.
async fn offers_until(
    node: &Node,
    what: &str,
    cond: impl Fn(&[wasl_ipc::OfferInfo]) -> bool,
) -> Vec<wasl_ipc::OfferInfo> {
    for _ in 0..200 {
        let o = offers(node).await;
        if cond(&o) {
            return o;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never: {what}: {:?}", offers(node).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_is_offered_declined_withdrawn_and_accepted() {
    use wasl_ipc::{OfferStatus, Request};
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    // A has a second folder, Projects, synced with devices.
    let projects = a.root.parent().unwrap().join("Projects");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(projects.join("plan.md"), b"twelve bytes").unwrap();
    std::fs::write(projects.join("notes.txt"), b"abc").unwrap();
    let mut pair = Pair::new("projects", "Projects", projects.to_str().unwrap());
    pair.route = Route::Devices;
    a.daemon.store.lock().create_pair(&pair).unwrap();
    a.daemon
        .handle(Request::SharePair {
            id: "projects".into(),
            share: None,
        })
        .await
        .unwrap();
    a.daemon.run("projects", Trigger::Manual).await; // indexes it

    // Offering it to B: B hears at once (A says its group changed) and sees name and counts.
    let share_with = |devices: Vec<String>| Request::ShareWith {
        id: "projects".into(),
        all: false,
        devices,
    };
    a.daemon
        .handle(share_with(vec![db.id().to_string()]))
        .await
        .unwrap();
    let got = offers_until(&b, "B sees the offer", |o| !o.is_empty()).await;
    assert_eq!(1, got.len());
    let o = &got[0];
    assert_eq!(
        ("Projects", "Laptop", 2, 15, OfferStatus::New),
        (o.name.as_str(), o.from_name.as_str(), o.files, o.bytes, o.status)
    );
    assert_eq!(da.id().to_string(), o.from_device);
    let share = o.share.clone();

    // Declined: hidden, kept as declined while A still offers it.
    b.daemon
        .handle(Request::DeclineOffer {
            share: share.clone(),
            from: da.id().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(OfferStatus::Declined, offers(&b).await[0].status);
    db.exchange_groups().await;
    assert_eq!(OfferStatus::Declined, offers(&b).await[0].status);

    // Withdrawn: gone.
    a.daemon.handle(share_with(vec![])).await.unwrap();
    offers_until(&b, "the offer is withdrawn", <[_]>::is_empty).await;

    // Offered again and accepted: a pair on B, held for its first preview.
    a.daemon
        .handle(share_with(vec![db.id().to_string()]))
        .await
        .unwrap();
    offers_until(&b, "B sees it again", |o| {
        o.len() == 1 && o[0].status == OfferStatus::New
    })
    .await;
    let here = b.root.parent().unwrap().join("Projects on B");
    let accept = |name: Option<String>| Request::AcceptOffer {
        share: share.clone(),
        from: da.id().to_string(),
        local_root: here.to_string_lossy().into_owned(),
        name,
        lang: None,
    };
    // The pair rules are wasl-pairs' here too (wasl#60): a folder on Wasl's own data or on
    // another pair's files is refused with the same typed words as a new pair, in
    // the caller's language, and nothing is saved.
    let before = b.daemon.store.lock().list_pairs().unwrap().len();
    for (key, root) in [
        ("pair.own_data", b.data.join("bin")),
        ("pair.overlaps", b.root.join("inside")),
    ] {
        let refused = b
            .daemon
            .handle(Request::AcceptOffer {
                share: share.clone(),
                from: da.id().to_string(),
                local_root: root.to_string_lossy().into_owned(),
                name: None,
                lang: Some(Lang::Ar),
            })
            .await
            .unwrap_err();
        let words = *refused.pair_rule.expect("typed words");
        assert_eq!(key, words.key);
        assert!(
            words.text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)),
            "{}",
            words.text
        );
        assert!(!root.exists(), "a refused folder isn't made: {}", root.display());
    }
    assert_eq!(before, b.daemon.store.lock().list_pairs().unwrap().len());
    let made: Pair = serde_json::from_value(b.daemon.handle(accept(None)).await.unwrap()).unwrap();
    assert_eq!(("Projects", Route::Devices), (made.name.as_str(), made.route));
    assert!(made.status.hold_for_preview);
    assert_eq!(
        Some(share.clone()),
        b.daemon.store.lock().share_id(&made.id).unwrap()
    );
    assert_eq!(OfferStatus::Accepted, offers(&b).await[0].status);
    // Shared with A only: accepting never widens who the folder reaches.
    let sharing: Option<wasl_ipc::PairSharing> = serde_json::from_value(
        b.daemon
            .handle(Request::Sharing { id: made.id.clone() })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        Some((false, vec![da.id().to_string()])),
        sharing.map(|s| (s.all_devices, s.devices))
    );
    assert!(
        b.daemon.handle(accept(Some("Again".into()))).await.is_err(),
        "a share a pair here already syncs is refused"
    );
    // B now lists A on the pair it accepted, but A's own folder is no offer to A (review of #28).
    db.exchange_groups().await;
    da.exchange_groups().await;
    assert!(
        offers(&a).await.is_empty(),
        "A isn't offered its own folder back: {:?}",
        offers(&a).await
    );

    // Nothing moves before the preview; starting from it syncs.
    let held = b.daemon.run(&made.id, Trigger::Manual).await;
    assert_eq!(RunStatus::Skipped, held.status);
    assert!(!here.join("plan.md").exists());
    let r = b.daemon.run(&made.id, Trigger::Preview).await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(
        b"twelve bytes".to_vec(),
        std::fs::read(here.join("plan.md")).unwrap()
    );

    // An accepted offer stays when the sender stops offering it.
    a.daemon.handle(share_with(vec![])).await.unwrap();
    db.exchange_groups().await;
    assert_eq!(OfferStatus::Accepted, offers(&b).await[0].status);
}

/// A folder that also syncs with Drive, taken on a device with no Google account: it syncs with
/// devices only there and says who keeps the Drive copy. The one offering it keeps Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_also_syncs_with_drive_is_taken_for_devices_only() {
    use wasl_ipc::Request;
    let (a, b) = two_at_home().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    for (id, route) in [("Projects", Route::DriveAndDevices), ("Photos", Route::Devices)] {
        let folder = a.root.parent().unwrap().join(id);
        std::fs::create_dir_all(&folder).unwrap();
        let mut pair = Pair::new(id, id, folder.to_str().unwrap());
        pair.route = route;
        if route == Route::DriveAndDevices {
            pair.account_id = Some("me@example.com".into());
            pair.drive_folder_id = Some("folder".into());
        }
        a.daemon.store.lock().create_pair(&pair).unwrap();
        let share = Request::SharePairWith {
            id: id.into(),
            share: None,
            all: false,
            devices: vec![db.id().to_string()],
        };
        a.daemon.handle(share).await.unwrap();
    }
    db.exchange_groups().await;
    let got = offers_until(&b, "B sees both", |o| o.len() == 2).await;
    let kept_by = |id: String| db.sharing(&id).unwrap().unwrap().drive_kept_by;
    let mut taken = Vec::new();
    for (name, with_drive) in [("Projects", true), ("Photos", false)] {
        let offer = got.iter().find(|o| o.name == name).unwrap();
        assert_eq!(with_drive, offer.with_drive, "{name}");
        let here = b.root.parent().unwrap().join(name);
        let accept = Request::AcceptOffer {
            share: offer.share.clone(),
            from: offer.from_device.clone(),
            local_root: here.to_string_lossy().into_owned(),
            name: None,
            lang: None,
        };
        let made: Pair = serde_json::from_value(b.daemon.handle(accept).await.unwrap()).unwrap();
        assert_eq!((Route::Devices, None), (made.route, made.account_id));
        assert_eq!(with_drive.then(|| "Laptop".to_string()), kept_by(made.id.clone()));
        taken.push(made.id);
    }
    // Nothing changed on A: it still syncs with Drive, and with B.
    let there = a.daemon.store.lock().get_pair("Projects").unwrap().unwrap();
    assert_eq!(Route::DriveAndDevices, there.route);
    assert_eq!(vec![id(&b)], da.sharing("Projects").unwrap().unwrap().devices);
    assert_eq!(None, da.sharing("Projects").unwrap().unwrap().drive_kept_by);

    // A stops syncing it with Drive: B hears at the next exchange.
    a.daemon
        .store
        .lock()
        .set_pair_route("Projects", Route::Devices)
        .unwrap();
    db.exchange_groups().await;
    assert_eq!(None, kept_by(taken[0].clone()));
}

/// `n` shares a folder `name` of its own, with one file, with all its devices.
async fn share_with_all(n: &Node, name: &str) {
    let folder = n.root.parent().unwrap().join(name);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("plan.md"), b"twelve bytes").unwrap();
    let mut pair = Pair::new(name, name, folder.to_str().unwrap());
    pair.route = Route::Devices;
    n.daemon.store.lock().create_pair(&pair).unwrap();
    n.daemon
        .handle(wasl_ipc::Request::SharePair {
            id: name.into(),
            share: None,
        })
        .await
        .unwrap();
}

fn id(n: &Node) -> String {
    n.daemon.devices.as_ref().unwrap().id().to_string()
}

/// Name, sender and state of every offer `n` holds.
async fn offered(n: &Node) -> Vec<(String, String, wasl_ipc::OfferStatus)> {
    let all = offers(n).await.into_iter();
    all.map(|o| (o.name, o.from_name, o.status)).collect()
}

/// Each side of a pairing, the one that showed the code and the one that read it, offers the other
/// its folders for all devices, at once and with no device named on them.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_added_later_is_offered_the_folders_for_all_devices() {
    use wasl_ipc::OfferStatus::New;
    let (a, b) = (node("Laptop"), node("Desktop"));
    share_with_all(&a, "Projects").await;
    share_with_all(&b, "Photos").await;
    pair_with_code(&a, &b).await;
    // A finds the device it added on the network, which is off in these tests.
    let (da, db) = (
        a.daemon.devices.as_ref().unwrap(),
        b.daemon.devices.as_ref().unwrap(),
    );
    da.connect(db.local_addr().unwrap()).await.unwrap();
    offers_until(&b, "B is offered A's folder", |o| !o.is_empty()).await;
    offers_until(&a, "A is offered B's folder", |o| !o.is_empty()).await;
    let row = |name: &str, from: &str| vec![(name.to_owned(), from.to_owned(), New)];
    assert_eq!(row("Projects", "Laptop"), offered(&b).await);
    assert_eq!(row("Photos", "Desktop"), offered(&a).await);
}

/// Three devices: A added B and C, so C is new on B. B offers it nothing until B's person keeps it,
/// then the folders for all devices, once, and never one for chosen devices.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_another_one_added_is_offered_folders_once_it_is_kept() {
    use wasl_ipc::{OfferStatus::*, Request};
    let (a, b, c) = three_with_a_apart().await;
    let (db, dc) = (
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    share_with_all(&b, "Everyone").await;
    share_with_all(&b, "Chosen").await;
    let scope = |pair: &str, all, devices| Request::ShareWith {
        id: pair.into(),
        all,
        devices,
    };
    b.daemon
        .handle(scope("Chosen", false, vec![id(&a)]))
        .await
        .unwrap();
    dc.exchange_groups().await;
    assert_eq!(0, offered(&c).await.len(), "not kept yet");

    b.daemon.handle(Request::KeepDevice { id: id(&c) }).await.unwrap();
    let got = offers_until(&c, "C is offered the folder", |o| !o.is_empty()).await;
    let everyone = |state| vec![("Everyone".to_owned(), "Desktop".to_owned(), state)];
    assert_eq!(everyone(New), offered(&c).await);

    // Declined, it isn't asked again, also when an app names the device on the folder too.
    let decline = Request::DeclineOffer {
        share: got[0].share.clone(),
        from: id(&b),
    };
    c.daemon.handle(decline).await.unwrap();
    for named in [vec![id(&c)], vec![]] {
        b.daemon.handle(scope("Everyone", true, named)).await.unwrap();
        dc.exchange_groups().await;
        assert_eq!(everyone(Declined), offered(&c).await);
    }

    // Removed: nothing from that moment.
    db.remove_member(dc.id()).unwrap();
    assert!(
        b.daemon
            .store
            .lock()
            .shares_offered_to(&id(&c))
            .unwrap()
            .is_empty()
    );
}

/// A device another one added is new here. Pairing with it here too says it is ours: the words were
/// checked on both.
#[tokio::test(flavor = "multi_thread")]
async fn pairing_with_a_new_device_keeps_it() {
    let (_a, b, c) = three_with_a_apart().await;
    share_with_all(&b, "Everyone").await;
    pair_with_code(&b, &c).await;
    assert!(devices_info(&b).await.devices.iter().all(|d| d.known));
    offers_until(&c, "C is offered the folder", |o| !o.is_empty()).await;
}

/// Asked over the internet, a device leaves out the folders it keeps to the home network. That is
/// no withdrawal: back home, a folder declined before is not asked about again.
#[tokio::test(flavor = "multi_thread")]
async fn a_declined_folder_is_not_asked_about_again_after_a_trip() {
    use wasl_ipc::{OfferStatus::*, Request};
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    share_with_all(&a, "Projects").await;
    da.share_with("Projects", false, &[db.id()]).unwrap();
    link(&b, &a, wasl_devices::LinkPath::Punched).await;
    let got = offers_until(&b, "B sees the offer", |o| !o.is_empty()).await;
    let decline = Request::DeclineOffer {
        share: got[0].share.clone(),
        from: id(&a),
    };
    b.daemon.handle(decline).await.unwrap();

    // Left out of the answer for a while, as a folder kept to the home network is.
    for enabled in [false, true] {
        {
            let s = a.daemon.store.lock();
            let mut pair = s.get_pair("Projects").unwrap().unwrap();
            pair.enabled = enabled;
            s.update_pair(&pair).unwrap();
        }
        db.exchange_groups().await;
        let states: Vec<_> = offers(&b).await.iter().map(|o| o.status).collect();
        assert_eq!(vec![Declined], states, "offered: {enabled}");
    }

    // At home, a folder that is not offered any more was withdrawn.
    db.connect(da.local_addr().unwrap()).await.unwrap();
    da.share_with("Projects", false, &[]).unwrap();
    db.exchange_groups().await;
    offers_until(&b, "the offer is withdrawn", <[_]>::is_empty).await;
}

/// Two devices sync one folder for all devices. One removes it, and is not asked to take it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_removed_a_folder_for_all_devices_is_not_asked_to_take_it_back() {
    let (_a, b) = pair_up().await;
    let db = b.daemon.devices.clone().unwrap();
    db.exchange_groups().await;
    b.daemon
        .handle(wasl_ipc::Request::DeletePair {
            id: "p".into(),
            lang: None,
        })
        .await
        .unwrap();
    db.exchange_groups().await;
    let now = offers(&b).await;
    assert_eq!(1, now.len(), "still there to accept: {now:?}");
    assert_eq!(wasl_ipc::OfferStatus::Declined, now[0].status);
}

/// A offers B a folder of its own, "Projects" with one file: its share.
async fn offer_projects(a: &Node, b: &Node) -> String {
    use wasl_ipc::Request;
    let projects = a.root.parent().unwrap().join("Projects");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(projects.join("plan.md"), b"twelve bytes").unwrap();
    let mut pair = Pair::new("projects", "Projects", projects.to_str().unwrap());
    pair.route = Route::Devices;
    a.daemon.store.lock().create_pair(&pair).unwrap();
    a.daemon
        .handle(Request::SharePair {
            id: "projects".into(),
            share: None,
        })
        .await
        .unwrap();
    a.daemon.run("projects", Trigger::Manual).await; // indexes it
    a.daemon
        .handle(Request::ShareWith {
            id: "projects".into(),
            all: false,
            devices: vec![b.daemon.devices.as_ref().unwrap().id().to_string()],
        })
        .await
        .unwrap();
    offers_until(b, "B sees the offer", |o| !o.is_empty()).await[0]
        .share
        .clone()
}

/// CONTEXT.md, "Accepting an offer": a folder that already syncs through Drive joins the offer by
/// adding Devices to its route. It used to be refused as overlapping its own pair.
#[tokio::test(flavor = "multi_thread")]
async fn accepting_onto_a_folder_synced_through_drive_adds_devices_to_its_pair() {
    use wasl_ipc::{OfferStatus, Request};
    let (a, b) = pair_up().await;
    let from = a.daemon.devices.as_ref().unwrap().id().to_string();
    let share = offer_projects(&a, &b).await;
    let here = b.root.parent().unwrap().join("Work");
    std::fs::create_dir_all(&here).unwrap();
    let mut pair = Pair::new("work", "Work", here.to_str().unwrap());
    pair.account_id = Some("me@example.com".into());
    pair.drive_folder_id = Some("drive-folder".into());
    b.daemon.store.lock().create_pair(&pair).unwrap();
    let before = b.daemon.store.lock().list_pairs().unwrap().len();

    let accepted: Pair = serde_json::from_value(
        b.daemon
            .handle(Request::AcceptOffer {
                share: share.clone(),
                from: from.clone(),
                local_root: here.to_string_lossy().into_owned(),
                name: None,
                lang: None,
            })
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        ("work", "Work", Route::DriveAndDevices, Some("drive-folder")),
        (
            accepted.id.as_str(),
            accepted.name.as_str(),
            accepted.route,
            accepted.drive_folder_id.as_deref()
        )
    );
    assert!(accepted.status.hold_for_preview, "the changed pair waits");
    {
        let s = b.daemon.store.lock();
        assert_eq!(before, s.list_pairs().unwrap().len(), "no second pair");
        assert_eq!(Some(accepted), s.get_pair("work").unwrap());
        assert_eq!(Some(share), s.share_id("work").unwrap());
        // Narrow: the offering device only.
        assert_eq!(Some(false), s.share_all_devices("work").unwrap());
        assert_eq!(vec![from], s.share_devices("work").unwrap());
    }
    assert_eq!(OfferStatus::Accepted, offers(&b).await[0].status);

    // Nothing moves on either side of the route before the preview.
    let held = b.daemon.run("work", Trigger::Manual).await;
    assert_eq!(RunStatus::Skipped, held.status, "{:?}", held.message);
    assert!(!here.join("plan.md").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_makes_each_side_know_the_other() {
    use wasl_ipc::PairingStage::*;
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (pa, pb) = (
        a.daemon.pairing.clone().unwrap(),
        b.daemon.pairing.clone().unwrap(),
    );
    pb.join(pa.invite().unwrap().code.as_deref().unwrap()).unwrap();
    assert_eq!(Confirm, until(&a, Confirm).await.stage);
    assert_eq!(Confirm, until(&b, Confirm).await.stage);
    pa.confirm(true).unwrap();
    pb.confirm(true).unwrap();
    assert_eq!(Paired, until(&a, Paired).await.stage);
    assert_eq!(Paired, until(&b, Paired).await.stage);
    let (ia, ib) = (devices_info(&a).await, devices_info(&b).await);
    assert_eq!(2, ia.devices.len());
    assert!(
        ia.devices.iter().all(|d| d.known),
        "the inviter knows its new device"
    );
    assert!(ib.devices.iter().all(|d| d.known), "the joiner knows the inviter");
    let joiner = ia.devices.iter().find(|d| !d.this_device).unwrap();
    assert_eq!(
        Some(a.daemon.devices.as_ref().unwrap().id().to_string()),
        joiner.added_by
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn members_present_when_notes_are_first_made_are_known() {
    // An upgrade: B synced before introductions, so it has no note on anyone yet.
    let (_a, b, c) = three_with_a_apart().await;
    let secrets = b.secrets.clone();
    let c_id = c.daemon.devices.as_ref().unwrap().id().to_string();
    assert_eq!(Some(false), b.daemon.store.lock().device_known(&c_id).unwrap());
    b.daemon
        .store
        .lock()
        .connection()
        .execute("DELETE FROM device_notes", [])
        .unwrap();
    b.daemon.devices.as_ref().unwrap().close();
    let data = restart_copy(&b, "data-restarted");
    let again = Daemon::open(config(data, secrets, "Desktop")).unwrap();
    let info: wasl_ipc::DevicesInfo =
        serde_json::from_value(again.handle(wasl_ipc::Request::Devices).await.unwrap()).unwrap();
    assert_eq!(3, info.devices.len());
    assert!(info.devices.iter().all(|d| d.known), "{info:?}");
    assert_eq!(Some(true), again.store.lock().device_known(&c_id).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_never_pulls_from_a_device_it_does_not_share_with() {
    // C joined through A, so C is new on B. C keeps B and offers its files to it: B still takes
    // nothing from C until B's person keeps C (security review 2026-10).
    let (_a, b, c) = three_with_a_apart().await;
    let (db, dc) = (
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    dc.keep_device(db.id()).unwrap();
    std::fs::write(c.root.join("from-c.txt"), b"unasked").unwrap();
    c.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    assert!(
        !b.root.join("from-c.txt").exists(),
        "B pulled from a device new here"
    );
    db.keep_device(dc.id()).unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        b"unasked".to_vec(),
        std::fs::read(b.root.join("from-c.txt")).unwrap()
    );
}

/// ADR-0002 Read format (#48): a changeset from another listed device carries that device's name;
/// one from a device the list doesn't know, or no longer lists, carries `null`.
#[tokio::test(flavor = "multi_thread")]
async fn the_op_log_names_a_listed_device_and_leaves_an_unknown_or_removed_one_unnamed() {
    use wasl_ipc::Request;
    const UNKNOWN: &str = "WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV";
    let (a, phone) = (node("Laptop"), node("Phone"));
    let da = a.daemon.devices.clone().unwrap();
    let dp = phone.daemon.devices.clone().unwrap();
    da.add_member(dp.public_key(), "Phone", 1).unwrap();
    let phone_id = dp.id().to_string();
    for (device, id) in [
        (phone_id.as_str(), "1790000000000-1"),
        (UNKNOWN, "1790000000000-2"),
    ] {
        a.daemon
            .store
            .lock()
            .oplog_open(&wasl_store::NewChangeset {
                key: wasl_store::OplogKey::new(device, id),
                actor: "agent:claude-code".into(),
                label: None,
                scope: wasl_store::folder_uri("p", ""),
                opened_at: 1_790_000_000_000,
            })
            .unwrap();
    }
    let names = || async {
        let list = Request::OplogList {
            actor: None,
            status: None,
            since: None,
            pair: None,
            limit: 10,
        };
        let page: wasl_engine::OplogPage =
            serde_json::from_value(a.daemon.handle(list).await.unwrap()).unwrap();
        let mut names: Vec<(String, Option<String>)> = page
            .changesets
            .into_iter()
            .map(|c| (c.origin_device, c.origin_device_name))
            .collect();
        names.sort();
        names
    };
    let mut want = vec![
        (phone_id.clone(), Some("Phone".to_owned())),
        (UNKNOWN.to_owned(), None),
    ];
    want.sort();
    assert_eq!(want, names().await);
    let show = Request::OplogShow {
        origin_device: Some(phone_id.clone()),
        id: "1790000000000-1".into(),
    };
    let shown: wasl_engine::OplogPage = serde_json::from_value(a.daemon.handle(show).await.unwrap()).unwrap();
    assert_eq!(Some("Phone"), shown.changesets[0].origin_device_name.as_deref());

    da.remove_member(dp.id()).unwrap();
    assert!(
        names().await.iter().all(|(_, name)| name.is_none()),
        "a removed device is no longer named"
    );
}

/// #148 item 7: a run with devices only said "0 up, 0 down, 0 deleted" whatever it moved, and
/// `wasl history` had no row for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_run_counts_what_it_moved_and_is_in_the_history() {
    let (a, b) = pair_up().await;
    std::fs::write(a.root.join("one.txt"), b"1").unwrap();
    std::fs::write(a.root.join("two.txt"), b"2").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    let r = b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let s = r.summary.expect("a summary");
    assert_eq!((2, 0, 0), (s.downloads, s.delete_local, s.uploads), "{s:?}");
    assert!(
        r.message
            .as_deref()
            .unwrap_or_default()
            .contains("from 1 device(s)"),
        "{:?}",
        r.message
    );
    std::fs::remove_file(a.root.join("one.txt")).unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    let r = b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(1, r.summary.expect("a summary").delete_local);
    let runs = b.daemon.store.lock().runs(Some("p"), 10).unwrap();
    assert_eq!(2, runs.len(), "{runs:?}");
    assert_eq!(1, runs[0].stats.deleted_local, "{runs:?}");
    assert_eq!("manual", runs[0].trigger);
    assert!(runs.iter().all(|r| r.status == RunStatus::Success));
}

/// #148 items 2 and 9: with no device to sync with (none yet, or none that has accepted the
/// folder), the run said "Synced with devices".
#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_no_device_to_sync_with_is_not_a_sync() {
    let a = node("Solo");
    std::fs::write(a.root.join("here.txt"), b"x").unwrap();
    let r = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Skipped, r.status, "{:?}", r.message);
    assert_eq!(Some(wasl_devices::NO_PEER), r.message.as_deref());
    let status = a.daemon.store.lock().get_pair("p").unwrap().unwrap().status;
    assert_eq!(None, status.last_success_at);
}

/// wasl#20: one lock per pair covers Drive and device runs. A device run started while another
/// run holds the pair waits its turn, and a Drive-side start while a run holds the pair reports
/// "already syncing"; once the holder ends, both go through. Other pairs are not held.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_run_and_a_drive_run_of_one_pair_never_overlap() {
    let a = node("Laptop");
    let engine = &a.daemon.engine;
    let devices = a.daemon.devices.clone().unwrap();
    let pair = a.daemon.store.lock().get_pair("p").unwrap().unwrap();

    // A Drive-side run holds the pair.
    let held = engine.pair_locks().try_acquire("p").unwrap();

    // A device run waits behind it (nothing about it finishes while the lock is held).
    let (d2, p2) = (devices.clone(), pair.clone());
    let run = tokio::spawn(async move { d2.sync_pair(&p2, Trigger::Manual).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!run.is_finished(), "the device run waits for the pair's lock");

    // A Drive-side start meanwhile reports instead of running alongside.
    let r = engine.sync("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Skipped, r.status);
    assert_eq!(Some(wasl_engine::ALREADY_RUNNING.to_string()), r.message);

    // Another pair is free.
    assert!(engine.pair_locks().try_acquire("other").is_some());

    drop(held);
    let r = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(Some("Already syncing".to_string()), r.message);
    // The device run released the lock when it ended.
    assert!(!engine.pair_locks().is_held("p"));
    let r = engine.sync("p", Trigger::Manual).await;
    assert_ne!(Some(wasl_engine::ALREADY_RUNNING.to_string()), r.message, "{r:?}");
}

/// wasl#20: a device run dropped while it waits for the pair's lock frees its place, so the next
/// run isn't turned away as "already syncing with devices" for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_run_dropped_while_it_waits_leaves_nothing_behind() {
    let a = node("Laptop");
    let devices = a.daemon.devices.clone().unwrap();
    let pair = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    let held = a.daemon.engine.pair_locks().try_acquire("p").unwrap();
    let (d2, p2) = (devices.clone(), pair.clone());
    let waiting = tokio::spawn(async move { d2.sync_pair(&p2, Trigger::Manual).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    waiting.abort();
    let _ = waiting.await;
    drop(held);
    let r = tokio::time::timeout(Duration::from_secs(10), devices.sync_pair(&pair, Trigger::Manual))
        .await
        .unwrap();
    assert_ne!(Some("Already syncing with devices".to_string()), r.message);
}

// ---- where each device stands, and the folder that waits for one (issue #32)

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Sets when `device` was last seen on `node`, whatever it was (a test's way to age a device).
fn seen_ago(node: &Node, device: &str, ago_ms: i64) {
    let s = node.daemon.store.lock();
    s.connection()
        .execute(
            &format!(
                "INSERT INTO device_seen (device_id, last_seen_at) VALUES ('{device}', {at})
                 ON CONFLICT(device_id) DO UPDATE SET last_seen_at = {at}",
                at = now_ms() - ago_ms
            ),
            [],
        )
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_shared_with_an_offline_device_says_which_device_it_waits_for() {
    use wasl_ipc::Request;
    use wasl_proto::{DevicePresence, FolderState, Lang, WaitReason};
    const MIN: i64 = 60_000;
    const DAY: i64 = 24 * 60 * MIN;
    let (a, _b) = pair_up().await;
    let r = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);

    // B is connected: online, and the folder is up to date.
    let st = a.daemon.status(Lang::En).unwrap();
    let b = st.devices.iter().find(|d| !d.this_device).unwrap();
    assert_eq!(
        (DevicePresence::Online, "device.online", "Online"),
        (b.state, b.words.key.as_str(), b.words.text.as_str())
    );
    let folder = st.pairs[0].status.clone().unwrap();
    assert_eq!(FolderState::Synced, folder.state);
    assert_eq!(1, folder.peers.len());
    assert_eq!(DevicePresence::Online, folder.peers[0].state);

    // A third device joined the group and was never connected.
    let tablet = node("Tablet");
    let dt = tablet.daemon.devices.clone().unwrap();
    let da = a.daemon.devices.clone().unwrap();
    da.add_member(dt.public_key(), "Tablet", 2).unwrap();
    let tablet_id = dt.id().to_string();
    let status_of = |lang| a.daemon.status(lang).unwrap();
    let tablet_in =
        |st: &wasl_ipc::DaemonStatus| st.devices.iter().find(|d| d.id == tablet_id).cloned().unwrap();

    // Never seen: can't reach, and the folder says so by name.
    let st = status_of(Lang::En);
    assert_eq!(DevicePresence::CantReach, tablet_in(&st).state);
    let folder = st.pairs[0].status.clone().unwrap();
    assert_eq!(
        (
            FolderState::Waiting,
            Some(WaitReason::Device),
            "folder.cant_reach_device"
        ),
        (folder.state, folder.wait, folder.words.key.as_str())
    );
    assert_eq!(
        "Wasl can't reach Tablet, so Shared isn't synced there.",
        folder.words.text
    );

    // Offline for 5 minutes: last seen, with the time, and the folder waits for it.
    seen_ago(&a, &tablet_id, 5 * MIN + 1_000);
    let st = status_of(Lang::En);
    let t = tablet_in(&st);
    assert_eq!(
        (DevicePresence::LastSeen, "device.last_seen_minutes", Some(5)),
        (t.state, t.words.key.as_str(), t.words.values.count)
    );
    assert_eq!("Last seen 5 minutes ago", t.words.text);
    assert!(t.last_seen_at.is_some());
    let folder = st.pairs[0].status.clone().unwrap();
    assert_eq!("folder.waiting_device", folder.words.key);
    assert_eq!("Shared will sync when Tablet is back online.", folder.words.text);
    assert_eq!(Some("Tablet"), folder.words.values.device.as_deref());
    assert_eq!(
        wasl_proto::OverallState::Waiting,
        st.overall_status.unwrap().state
    );

    // The same state, key and values in Arabic.
    let ar = status_of(Lang::Ar);
    let t_ar = tablet_in(&ar);
    assert_eq!(
        (t.state, &t.words.key, &t.words.values),
        (t_ar.state, &t_ar.words.key, &t_ar.words.values)
    );
    assert_eq!("آخر ظهور قبل 5 دقائق", t_ar.words.text);
    let folder_ar = ar.pairs[0].status.clone().unwrap();
    assert_eq!("folder.waiting_device", folder_ar.words.key);
    assert_eq!(
        "ستتم مزامنة Shared عندما يعود Tablet إلى الاتصال.",
        folder_ar.words.text
    );

    // Offline for 3 days.
    seen_ago(&a, &tablet_id, 3 * DAY + 1_000);
    let t = tablet_in(&status_of(Lang::En));
    assert_eq!(
        ("device.last_seen_days", Some(3)),
        (t.words.key.as_str(), t.words.values.count)
    );
    assert_eq!("Last seen 3 days ago", t.words.text);
    assert_eq!("آخر ظهور قبل 3 أيام", tablet_in(&status_of(Lang::Ar)).words.text);

    // Long gone: can't reach again.
    seen_ago(&a, &tablet_id, 31 * DAY);
    assert_eq!(DevicePresence::CantReach, tablet_in(&status_of(Lang::En)).state);

    // A folder that also syncs with Drive stays up to date: its Drive copy is current.
    seen_ago(&a, &tablet_id, 5 * MIN);
    a.daemon
        .store
        .lock()
        .set_pair_route("p", Route::DriveAndDevices)
        .unwrap();
    let folder = status_of(Lang::En).pairs[0].status.clone().unwrap();
    assert_eq!(FolderState::Synced, folder.state);
    assert!(
        folder
            .peers
            .iter()
            .any(|p| p.name == "Tablet" && p.state == DevicePresence::LastSeen)
    );

    // `--json` and the protocol carry the same: stable keys and the time as a value.
    let v = serde_json::to_value(status_of(Lang::En)).unwrap();
    let keys: Vec<&str> = v["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["words"]["key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"device.last_seen_minutes"), "{keys:?}");
    let _ = Request::Status { lang: None };
}

/// A device that goes away is shown as offline at once, not at the next check.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_goes_away_is_last_seen_just_now() {
    use wasl_proto::{DevicePresence, FolderState, Lang};
    let (a, b) = pair_up().await;
    let r = a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    b.daemon.devices.as_ref().unwrap().close();
    eventually("A sees B go", || {
        a.daemon
            .status(Lang::En)
            .map(|st| {
                st.devices
                    .iter()
                    .any(|d| !d.this_device && d.state == DevicePresence::LastSeen)
            })
            .unwrap_or(false)
    })
    .await;
    let st = a.daemon.status(Lang::En).unwrap();
    let b_status = st.devices.iter().find(|d| !d.this_device).unwrap();
    assert_eq!("Last seen a moment ago", b_status.words.text);
    let folder = st.pairs[0].status.clone().unwrap();
    assert_eq!(FolderState::Waiting, folder.state);
    assert_eq!("Shared will sync when Desktop is back online.", folder.words.text);
}

/// Rows in every table the store keeps per device that name `id` (wasl#13).
fn rows_about(n: &Node, id: &str) -> Vec<(&'static str, i64)> {
    let store = n.daemon.store.lock();
    let c = store.connection();
    [
        ("device_notes", "device_id"),
        ("device_seen", "device_id"),
        ("pair_share_devices", "device_id"),
        ("received_offers", "from_device"),
        ("peer_progress", "peer"),
        ("device_news", "device_id"),
    ]
    .into_iter()
    .map(|(table, col)| {
        let n: i64 = c
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE {col} = ?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap();
        (table, n)
    })
    .filter(|(_, n)| *n > 0)
    .collect()
}

/// Pairs `b` into `a`'s group with a code, in process, the way the apps do.
async fn pair_with_code(a: &Node, b: &Node) {
    use wasl_ipc::PairingStage::*;
    let (pa, pb) = (
        a.daemon.pairing.clone().unwrap(),
        b.daemon.pairing.clone().unwrap(),
    );
    let code = pa.invite().unwrap().code.unwrap();
    pb.join(&code).unwrap();
    let (sa, sb) = (until(a, Confirm).await, until(b, Confirm).await);
    assert_eq!(sa.words, sb.words, "{sa:?} {sb:?}");
    pa.confirm(true).unwrap();
    pb.confirm(true).unwrap();
    assert_eq!(Paired, until(a, Paired).await.stage);
    assert_eq!(Paired, until(b, Paired).await.stage);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_device_clears_every_row_kept_about_it() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let idb = db.id().to_string();
    // What A holds about B: a share by name, an offer from it, when it was seen, how far its
    // index was read.
    da.share_with("p", false, &[db.id()]).unwrap();
    {
        let mut s = a.daemon.store.lock();
        s.put_received_offers(
            &idb,
            &[wasl_store::NewOffer {
                share: "ab".repeat(16),
                name: "Photos".into(),
                files: 1,
                bytes: 1,
                with_drive: true,
            }],
            1,
        )
        .unwrap();
        s.set_peer_since("p", &idb, 7).unwrap();
        s.note_device_seen(&idb, 5).unwrap();
        s.note_news_from("p", &idb).unwrap();
    }
    let before: Vec<_> = rows_about(&a, &idb).into_iter().map(|(t, _)| t).collect();
    for t in [
        "device_notes",
        "device_seen",
        "pair_share_devices",
        "received_offers",
        "peer_progress",
        "device_news",
    ] {
        assert!(before.contains(&t), "A holds a {t} row about B: {before:?}");
    }

    assert!(saved(&a, &db.id()).is_some(), "A keeps the address typed for B");

    da.remove_member(db.id()).unwrap();
    assert_eq!(None, saved(&a, &db.id()));
    assert!(
        rows_about(&a, &idb).is_empty(),
        "rows about the removed device remain: {:?}",
        rows_about(&a, &idb)
    );
    assert!(
        a.daemon
            .store
            .lock()
            .device_notes()
            .unwrap()
            .iter()
            .all(|(d, _)| *d != idb)
    );
    assert!(da.offers().is_empty());
    assert_eq!(1, da.device_infos().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_opens_with_a_group_of_its_own_and_pairs_again() {
    use wasl_ipc::PairingStage::*;
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let old_b = db.id();
    da.remove_member(old_b).unwrap();
    // B was away: what it restarts with is its data folder, and A's group file now lists the
    // removal (it reaches B through the group file in Drive).
    db.close();
    drop(db);
    let data = restart_copy(&b, "data-b-removed");
    std::fs::copy(a.data.join("group.json"), data.join("group.json")).unwrap();
    let b2 = Daemon::open(config(data, b.secrets.clone(), "Desktop")).unwrap();
    let db2 = b2.devices.clone().unwrap();
    assert_ne!(
        old_b,
        db2.id(),
        "a removed key is never a member again: B takes a new one"
    );
    assert_eq!(1, db2.members().len(), "a group of its own");
    assert_eq!(db2.id(), db2.members()[0].id);
    let leftovers = {
        let s = b2.store.lock();
        s.device_notes().unwrap()
    };
    assert_eq!(
        vec![db2.id().to_string()],
        leftovers.into_iter().map(|(d, _)| d).collect::<Vec<_>>(),
        "only itself is noted"
    );

    // A new invitation from A, and B pairs as a new device.
    let b = Node {
        daemon: b2,
        root: b.root.clone(),
        secrets: b.secrets.clone(),
        data: b.data.clone(),
        _dir: tempfile::tempdir().unwrap(),
    };
    pair_with_code(&a, &b).await;
    let members = da.members();
    assert_eq!(2, members.len(), "{members:?}");
    assert!(members.iter().any(|m| m.id == db2.id()));
    assert!(members.iter().all(|m| m.id != old_b), "the old B stays gone");
    assert_eq!(da.members(), db2.members());
    // And they sync.
    da.connect(db2.local_addr().unwrap()).await.unwrap();
    std::fs::write(a.root.join("again.txt"), b"back").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(Paired, until(&a, Paired).await.stage);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_device_leaves_the_old_entry_marked_not_seen_and_pairs_as_new() {
    use wasl_proto::{DevicePresence, Lang};
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let old_b = db.id();
    assert!(da.connected().contains(&old_b));
    db.close();
    drop(db);
    // B's identity is reset: its data stays, its key is gone from the keychain.
    let data = restart_copy(&b, "data-b-reset");
    let fresh_secrets = Arc::new(MemorySecrets::default());
    let b2 = Daemon::open(config(data, fresh_secrets.clone(), "Desktop")).unwrap();
    let db2 = b2.devices.clone().unwrap();
    assert_ne!(old_b, db2.id());
    let b = Node {
        daemon: b2,
        root: b.root.clone(),
        secrets: fresh_secrets,
        data: b.data.clone(),
        _dir: tempfile::tempdir().unwrap(),
    };
    pair_with_code(&a, &b).await;

    let statuses = da.device_statuses(Lang::En);
    assert_eq!(3, statuses.len(), "{statuses:?}");
    let old = statuses.iter().find(|s| s.id == old_b.to_string()).unwrap();
    assert_ne!(
        DevicePresence::Online,
        old.state,
        "the old B is not online: {old:?}"
    );
    assert!(
        old.last_seen_at.is_some(),
        "it says when it was last seen: {old:?}"
    );
    let new = statuses.iter().find(|s| s.id == db2.id().to_string()).unwrap();
    assert!(!new.this_device);
    assert_eq!("Desktop", new.name);
}

/// A device answers with a new key where a member was last reached: the refusal stands, and both
/// sides are told that it was reset, with the entry to remove or pair again named.
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_device_is_named_on_both_sides_and_still_refused() {
    use wasl_devices::ConnectError;
    use wasl_proto::ResetSide;
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let (old_b, addr_a, addr_b) = (db.id(), da.local_addr().unwrap(), db.local_addr().unwrap());
    db.close();
    drop(db);
    // B's key is gone from its keychain; its data and its port stay.
    let mut cfg = config(
        restart_copy(&b, "data-b-reset"),
        Arc::new(MemorySecrets::default()),
        "Desktop",
    );
    cfg.devices.as_mut().unwrap().listen = addr_b;
    let b2 = Daemon::open(cfg).unwrap();
    let db2 = b2.devices.clone().unwrap();
    assert_eq!(addr_b, db2.local_addr().unwrap());
    let group = da.group_ops();

    let Err(ConnectError::WasReset(r)) = da.connect(addr_b).await else {
        panic!("a new key where a member was reached is a reset device");
    };
    assert_eq!(
        (ResetSide::Peer, old_b.to_string(), "Desktop"),
        (r.side, r.device.clone(), r.name.as_str())
    );
    let Err(ConnectError::WasReset(r)) = db2.connect(addr_a).await else {
        panic!("the reset device is told it was reset");
    };
    assert_eq!(
        (ResetSide::This, da.id().to_string(), "Laptop"),
        (r.side, r.device.clone(), r.name.as_str())
    );
    // Named, and nothing more: neither is let in, and neither group changed.
    assert!(!da.connected().contains(&db2.id()), "{:?}", da.connected());
    assert!(db2.connected().is_empty());
    assert_eq!(group, da.group_ops());
    assert_eq!(1, db2.members().len());

    // The daemon's answer: typed beside the network failure an older client reads.
    let err = a
        .daemon
        .handle(wasl_ipc::Request::ConnectDevice {
            address: addr_b.to_string(),
        })
        .await
        .unwrap_err()
        .worded(None);
    assert_eq!(wasl_ipc::ErrorKind::Network, err.kind);
    assert_eq!("device.peer_was_reset", err.entry.unwrap().key);
    assert_eq!(old_b.to_string(), err.was_reset.unwrap().device);

    // Reset once more before it was paired again: it still knows its old devices.
    db2.close();
    drop(db2);
    let b2 = Node {
        daemon: b2,
        root: b.root.clone(),
        secrets: Arc::new(MemorySecrets::default()),
        data: b.data.with_file_name("data-b-reset"),
        _dir: tempfile::tempdir().unwrap(),
    };
    let twice = restart_copy(&b2, "data-b-again");
    let b3 = Daemon::open(config(twice, Arc::new(MemorySecrets::default()), "Desktop")).unwrap();
    let db3 = b3.devices.clone().unwrap();
    assert!(matches!(
        db3.connect(addr_a).await,
        Err(ConnectError::WasReset(_))
    ));
    // In a group with it again, that is over.
    db3.add_member(da.public_key(), "Laptop", 3).unwrap();
    assert_eq!(None, b3.store.lock().former_device(&da.id().to_string()).unwrap());

    // The old entry removed, there is no device to call reset.
    let key = wasl_net::DeviceKey::from_seed(&[87; 32]);
    let other = loop {
        match wasl_net::Endpoint::bind(addr_b, &key, Arc::new(|_: &[u8; 32]| true)) {
            Ok(ep) => break ep,
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    };
    other.serve(Arc::new(Nothing));
    assert!(matches!(da.connect(addr_b).await, Err(ConnectError::WasReset(_))));
    da.remove_member(old_b).unwrap();
    assert!(matches!(da.connect(addr_b).await, Err(ConnectError::Failed(_))));
}

/// Another key is no sign of a reset on its own: a stranger at an address no member had, a
/// stranger where a member that is connected now was reached, and a removed device stay refused
/// with no such reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_or_a_removed_device_is_not_called_reset() {
    use wasl_devices::ConnectError;
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let failed = async |addr| matches!(da.connect(addr).await, Err(ConnectError::Failed(_)));
    let stranger = node("Laptop 2");
    let addr = stranger.daemon.devices.clone().unwrap().local_addr().unwrap();
    assert!(failed(addr).await, "no member was ever there");
    let known_at = |id: wasl_net::DeviceId, addr: std::net::SocketAddr| {
        let row = format!(r#"{{"worked":"{addr}"}}"#);
        let store = a.daemon.store.lock();
        store.set_device_addresses(&id.to_string(), &row).unwrap();
    };
    known_at(db.id(), addr);
    assert!(da.connected().contains(&db.id()));
    assert!(failed(addr).await, "that member is connected");

    let (id, addr) = (db.id(), db.local_addr().unwrap());
    da.remove_member(id).unwrap();
    let tablet = wasl_net::DeviceKey::from_seed(&[88; 32]);
    da.add_member(tablet.public(), "Tablet", 2).unwrap();
    known_at(tablet.id(), addr);
    assert!(failed(addr).await, "a removed device is not a reset one");
}

/// A device removed from its group takes a new key too, and is not told that it was reset.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_was_removed_keeps_nothing_of_the_old_group() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    let addr = da.local_addr().unwrap();
    db.note_removed().unwrap();
    db.close();
    drop(db);
    let b2 = Daemon::open(config(
        restart_copy(&b, "data-b-removed"),
        b.secrets.clone(),
        "Desktop",
    ))
    .unwrap();
    assert!(matches!(
        b2.devices.clone().unwrap().connect(addr).await,
        Err(wasl_devices::ConnectError::Failed(_))
    ));
}

/// A member of A's group that speaks `range`, as a device from another release would.
fn peer_speaking(range: wasl_net::proto::VersionRange, seed: u8) -> (wasl_net::Endpoint, [u8; 32]) {
    let key = wasl_net::DeviceKey::from_seed(&[seed; 32]);
    let ep = wasl_net::Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap()
    .with_protocol_range(range);
    ep.serve(Arc::new(Nothing));
    (ep, key.public())
}

/// wasl#36: a device on another protocol version is refused with a typed reason that says which
/// side is behind and names the device, through the library and through the daemon's answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_on_another_protocol_version_is_refused_with_a_typed_reason() {
    use wasl_devices::ConnectError;
    use wasl_ipc::{ErrorKind, Request};
    use wasl_net::proto::VersionRange;
    use wasl_proto::UpdateSide;

    let a = node("Laptop");
    let da = a.daemon.devices.clone().unwrap();

    // A device that speaks only newer versions: this one is behind.
    let (newer, newer_pk) = peer_speaking(VersionRange { min: 2, max: 3 }, 71);
    da.add_member(newer_pk, "Tablet", 1).unwrap();
    let newer_addr = newer.local_addr().unwrap();
    let Err(ConnectError::NeedsUpdate(n)) = da.connect(newer_addr).await else {
        panic!("a peer that needs a newer version is refused with a reason");
    };
    assert_eq!(UpdateSide::This, n.behind);
    assert_eq!(Some("Tablet"), n.name.as_deref());
    assert_eq!(
        wasl_net::DeviceKey::from_seed(&[71; 32]).id().to_string(),
        n.device
    );
    assert_eq!("device.this_needs_update", n.words.key);

    // The daemon's answer keeps the old shape (a network failure) and adds the typed reason.
    let err = a
        .daemon
        .handle(Request::ConnectDevice {
            address: newer_addr.to_string(),
        })
        .await
        .unwrap_err();
    assert_eq!(ErrorKind::Network, err.kind);
    let n = err.needs_update.expect("the typed reason rides along");
    assert_eq!(UpdateSide::This, n.behind);
    assert_eq!(Some("Tablet"), n.name.as_deref());
    assert!(err.message.contains(&n.words.text), "{}", err.message);

    // A device that speaks only older versions: it is the one behind.
    let (older, older_pk) = peer_speaking(VersionRange { min: 0, max: 0 }, 72);
    da.add_member(older_pk, "Phone", 2).unwrap();
    let err = a
        .daemon
        .handle(Request::ConnectDevice {
            address: older.local_addr().unwrap().to_string(),
        })
        .await
        .unwrap_err();
    let n = err.needs_update.expect("the typed reason rides along");
    assert_eq!(UpdateSide::Peer, n.behind);
    assert_eq!(Some("Phone"), n.name.as_deref());
    assert_eq!("device.peer_needs_update", n.words.key);

    // Anything else stays a plain network failure, with no typed reason: here a device that is
    // not in the group (a closed port would wait out a handshake timeout instead).
    let (stranger, _) = peer_speaking(VersionRange { min: 2, max: 3 }, 73);
    let err = a
        .daemon
        .handle(Request::ConnectDevice {
            address: stranger.local_addr().unwrap().to_string(),
        })
        .await
        .unwrap_err();
    assert_eq!(ErrorKind::Network, err.kind);
    assert!(err.needs_update.is_none());
}

/// Pairing with a device on another protocol version says which of the two needs an update, in
/// words that name no device: neither has said its name by then.
#[tokio::test(flavor = "multi_thread")]
async fn pairing_with_a_device_on_another_protocol_version_says_which_one_to_update() {
    use wasl_net::proto::VersionRange;
    let (a, other) = (node("Laptop"), node("Tablet"));
    let code = other.daemon.pairing.clone().unwrap().invite().unwrap();
    let pairing = a.daemon.pairing.clone().unwrap();
    for (range, seed, key) in [
        (VersionRange { min: 2, max: 3 }, 74, "pair.this_needs_update"),
        (VersionRange { min: 0, max: 0 }, 75, "pair.other_needs_update"),
    ] {
        let (peer, _) = peer_speaking(range, seed);
        let at = peer.local_addr().unwrap().to_string();
        pairing
            .join_at(code.short_code.as_deref().unwrap(), &[at])
            .unwrap();
        let failed = until(&a, wasl_ipc::PairingStage::Failed).await;
        assert_eq!(Some(key), failed.failure.as_deref());
        let said = failed.message.unwrap();
        assert!(said.contains("Update Wasl on") && !said.contains('{'), "{said}");
    }
}

async fn rename(n: &Node, name: &str) {
    n.daemon
        .handle(wasl_ipc::Request::SetDeviceName { name: name.into() })
        .await
        .unwrap();
}

/// What `n` calls the device `of` in its device list.
fn name_of(n: &Node, of: &Node) -> String {
    let id = of.daemon.devices.as_ref().unwrap().id();
    let devices = n.daemon.devices.as_ref().unwrap();
    let member = devices.members().into_iter().find(|m| m.id == id);
    member.expect("a member").name
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_name_reaches_the_paired_devices_and_outlasts_a_restart() {
    let (a, b) = pair_up().await;
    rename(&a, "Study").await;
    assert_eq!("Study", name_of(&a, &a));
    eventually("B hears A's new name", || name_of(&b, &a) == "Study").await;
    let listed = devices_info(&b).await.devices;
    assert!(listed.iter().any(|d| !d.this_device && d.name == "Study"));

    // B keeps it with A away: the copy has no connection to A.
    let copy = restart_copy(&b, "restarted");
    let back = Daemon::open(config(copy, b.secrets.clone(), "Desktop")).unwrap();
    let devices = back.devices.clone().unwrap();
    let a_id = a.daemon.devices.as_ref().unwrap().id();
    let member = devices.members().into_iter().find(|m| m.id == a_id).unwrap();
    assert_eq!("Study", member.name);
}

/// One side dialing is enough for both names: a device whose address was typed here may never
/// dial back. A rename made while apart arrives at the next connection.
#[tokio::test(flavor = "multi_thread")]
async fn names_travel_both_ways_over_one_connection() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    rename(&a, "Study").await;
    rename(&b, "مكتب").await;
    da.connect(db.local_addr().unwrap()).await.unwrap();
    eventually("B hears A", || name_of(&b, &a) == "Study").await;
    eventually("A hears B", || name_of(&a, &b) == "مكتب").await;

    // Only A holds a connection: A's rename is told at once, B's at A's next exchange.
    rename(&a, "Studio").await;
    eventually("B is told", || name_of(&b, &a) == "Studio").await;
    rename(&b, "Kitchen").await;
    da.exchange_groups().await;
    assert_eq!("Kitchen", name_of(&a, &b));
}

/// A system that says no name: the daemon and the device list give the same stand-in.
#[tokio::test(flavor = "multi_thread")]
async fn a_computer_with_no_name_has_one_name_everywhere() {
    let n = node(" ");
    let named = n.daemon.handle(wasl_ipc::Request::DeviceName).await.unwrap();
    let devices = n.daemon.devices.as_ref().unwrap();
    assert_eq!(devices.name(), named["name"].as_str().unwrap());
}

/// Two of one person's devices, connected at home, with only the folder p, which
/// both have.
async fn two_at_home() -> (Node, Node) {
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    db.connect(da.local_addr().unwrap()).await.unwrap();
    (a, b)
}

/// The person at `n` says no to every offer that waits; how many there were.
async fn decline_all(n: &Node) -> usize {
    let waiting = offers(n).await.into_iter();
    let waiting: Vec<_> = waiting
        .filter(|o| o.status == wasl_ipc::OfferStatus::New)
        .collect();
    for o in &waiting {
        let decline = wasl_ipc::Request::DeclineOffer {
            share: o.share.clone(),
            from: o.from_device.clone(),
        };
        n.daemon.handle(decline).await.unwrap();
    }
    waiting.len()
}

/// The folders `n` is asked about, by name.
async fn asked(n: &Node) -> Vec<String> {
    let all = offered(n).await.into_iter();
    all.filter(|(_, _, s)| *s == wasl_ipc::OfferStatus::New)
        .map(|(name, ..)| name)
        .collect()
}

/// An answer holds 64 folders. One that drops out of a full answer was not withdrawn: back in it,
/// a declined one is not asked about again.
#[tokio::test(flavor = "multi_thread")]
async fn a_declined_folder_that_drops_out_of_a_full_answer_is_not_asked_about_again() {
    let (a, b) = two_at_home().await;
    let db = b.daemon.devices.clone().unwrap();
    let share = |name: String| {
        let folder = a.root.parent().unwrap().join(&name);
        std::fs::create_dir_all(&folder).unwrap();
        let mut pair = Pair::new(&name, &name, folder.to_str().unwrap());
        pair.route = Route::Devices;
        let s = a.daemon.store.lock();
        s.create_pair(&pair).unwrap();
        s.set_share_id(&name, &wasl_net::ShareId::random().to_hex())
            .unwrap();
    };
    for i in 0..70 {
        share(format!("f{i:02}"));
    }
    db.exchange_groups().await;
    assert_eq!(64, decline_all(&b).await);
    // One that comes earlier pushes the last one out, then goes again.
    share("a".into());
    db.exchange_groups().await;
    assert_eq!(vec!["a"], asked(&b).await);
    a.daemon.store.lock().delete_pair("a").unwrap();
    db.exchange_groups().await;
    assert_eq!(Vec::<String>::new(), asked(&b).await);
}

/// A name with nothing to show is no withdrawal: the folder keeps the name and the answer it had.
#[tokio::test(flavor = "multi_thread")]
async fn a_declined_folder_given_an_invisible_name_is_not_asked_about_again() {
    let (a, b) = two_at_home().await;
    let db = b.daemon.devices.clone().unwrap();
    share_with_all(&a, "Projects").await;
    db.exchange_groups().await;
    assert_eq!(1, decline_all(&b).await);
    for name in ["\u{202e}\u{200f}", "Projects"] {
        {
            let s = a.daemon.store.lock();
            let mut pair = s.get_pair("Projects").unwrap().unwrap();
            pair.name = name.into();
            s.update_pair(&pair).unwrap();
        }
        db.exchange_groups().await;
        let row = (
            "Projects".into(),
            "Laptop".into(),
            wasl_ipc::OfferStatus::Declined,
        );
        assert_eq!(vec![row], offered(&b).await, "called {name:?}");
    }
}

/// A join that can't be saved leaves what was noted about the other device as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_join_that_cannot_be_saved_leaves_the_other_device_not_known() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    // A folder where the group is written first.
    let group = [b.data.join("devices/group.json"), b.data.join("group.json")];
    let group = group.iter().find(|p| p.exists()).unwrap();
    std::fs::create_dir(group.with_extension("json.tmp")).unwrap();
    let note = || b.daemon.store.lock().device_known(&id(&a)).unwrap();
    for before in [None, Some(false)] {
        if let Some(known) = before {
            b.daemon.store.lock().set_device_known(&id(&a), known).unwrap();
        }
        assert!(db.join(&da.group_ops(), &da.public_key()).is_err());
        assert_eq!(before, note());
    }
}

/// Joining another group leaves the devices of the old one behind, and what was noted about them:
/// a no said to one of them would otherwise hide a folder for good.
#[tokio::test(flavor = "multi_thread")]
async fn devices_of_the_group_left_for_another_are_forgotten() {
    let (a, b, c) = (node("Laptop"), node("Desktop"), node("Phone"));
    let [da, db, dc] = [&a, &b, &c].map(|n| n.daemon.devices.clone().unwrap());
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    let known = |n: &Node| b.daemon.store.lock().device_known(&id(n)).unwrap();
    // The same group once more, from a member that hasn't heard of the device added here.
    let d = node("Tablet");
    let dd = d.daemon.devices.clone().unwrap();
    db.add_member(dd.public_key(), "Tablet", 2).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    assert_eq!((Some(true), Some(true)), (known(&a), known(&d)));
    // It stays known through a restart, before the group's news of it is back.
    let again = restarted(&b, "Desktop", |_| {});
    let kept = again.store.lock().device_known(&id(&d)).unwrap();
    assert_eq!(Some(true), kept);

    dc.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&dc.group_ops(), &dc.public_key()).unwrap();
    assert_eq!((None, Some(true), Some(true)), (known(&a), known(&b), known(&c)));
}

/// Sets how the folder's devices find each other on `n`, as an app does.
async fn find_by(n: &Node, by: &str) -> Result<(), String> {
    save(n, serde_json::json!({ "find_by": by })).await
}

/// Saves these settings of the folder on `n` at once.
async fn save(n: &Node, changes: serde_json::Value) -> Result<(), String> {
    let patch = wasl_ipc::Request::PatchPair {
        id: "p".into(),
        changes,
        lang: None,
    };
    let done = n.daemon.handle(patch).await;
    done.map(|_| ()).map_err(|e| format!("{e:?}"))
}

/// What the folder on `n` says about its way, when it leads to no device.
fn note(n: &Node) -> Option<String> {
    let pair = n.daemon.store.lock().get_pair("p").unwrap().unwrap();
    let facts = wasl_proto::Facts {
        pair: &pair,
        running: false,
        open_conflicts: 0,
        signed_out: false,
        sign_in_cause: None,
        blocker: None,
        free_bytes: None,
        skipped: None,
        runs: &[],
    };
    let status = wasl_proto::folder_status(&facts, Lang::En, &mut |_| {});
    let d = n.daemon.devices.as_ref().unwrap();
    let status = d.with_peers(vec![status], Lang::En).remove(0);
    assert_eq!(pair.find_by, status.find_by);
    status.route_note.map(|n| n.key)
}

/// Puts `file` in `from`'s folder, runs both, and tells whether it reached `to`.
async fn crosses(from: &Node, to: &Node, file: &str) -> bool {
    std::fs::write(from.root.join(file), b"x").unwrap();
    from.daemon.run("p", Trigger::Manual).await;
    to.daemon.run("p", Trigger::Manual).await;
    to.root.join(file).exists()
}

/// Whether B's file reaches A, and what A's folder then says about its way, when each sees the
/// other at `ip` with Tailscale up, and the folder's devices find each other `on_a` and `on_b`.
async fn comes(ip: &str, on_a: &str, on_b: &str) -> (bool, Option<String>) {
    let a = node_with("Phone", |c| c.nets = at(ip, true));
    let b = node_with("Desktop", |c| c.nets = at(ip, true));
    find_by(&a, on_a).await.unwrap();
    find_by(&b, on_b).await.unwrap();
    meet(&a, &b).await;
    (crosses(&b, &a, "song.txt").await, note(&a))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_syncs_only_the_way_it_asks_for_on_both_ends() {
    let (home, tailscale) = ("192.168.1.9", "100.101.2.3");
    for (ip, on_a, on_b, reaches, says) in [
        (home, "home_network", "automatic", true, None),
        (home, "automatic", "home_network", true, None),
        (
            home,
            "tailscale",
            "automatic",
            false,
            Some("folder.none_on_tailscale"),
        ),
        // The one that answers keeps to its choice too, and the one that asks says so.
        (home, "automatic", "tailscale", false, Some("folder.refused_way")),
        (tailscale, "tailscale", "tailscale", true, None),
        (
            tailscale,
            "home_network",
            "automatic",
            false,
            Some("folder.none_at_home"),
        ),
        (
            tailscale,
            "automatic",
            "home_network",
            false,
            Some("folder.refused_way"),
        ),
    ] {
        let (came, said) = comes(ip, on_a, on_b).await;
        assert_eq!((reaches, says), (came, said.as_deref()), "{ip}: {on_a}, {on_b}");
    }
}

/// Passes packets between whoever sends to the returned address and `to`, until dropped.
#[cfg(not(target_os = "macos"))]
struct Relay(std::net::SocketAddr, tokio::task::JoinHandle<()>);

#[cfg(not(target_os = "macos"))]
impl Relay {
    async fn new(to: std::net::SocketAddr) -> Relay {
        Relay::at("127.0.0.2", to).await
    }

    async fn at(ip: &str, to: std::net::SocketAddr) -> Relay {
        let front = tokio::net::UdpSocket::bind((ip, 0)).await.unwrap();
        let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = front.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut out, mut home) = (vec![0; 65_536], vec![0; 65_536]);
            let mut asker = None;
            loop {
                tokio::select! {
                    Ok((n, from)) = front.recv_from(&mut out) => {
                        asker = Some(from);
                        let _ = back.send_to(&out[..n], to).await;
                    }
                    Ok((n, _)) = back.recv_from(&mut home) => {
                        if let Some(asker) = asker {
                            let _ = front.send_to(&home[..n], asker).await;
                        }
                    }
                }
            }
        });
        Relay(addr, task)
    }
}

#[cfg(not(target_os = "macos"))]
impl Drop for Relay {
    fn drop(&mut self) {
        self.1.abort();
    }
}

// macOS has no loopback address but 127.0.0.1.
#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_typed_address_gets_a_connection_of_its_own_beside_the_usual_one() {
    let (a, b) = pair_up().await;
    let da = a.daemon.devices.clone().unwrap();
    let db = b.daemon.devices.clone().unwrap();
    find_by(&a, "127.0.0.3:9").await.unwrap();
    assert_eq!(Some("folder.none_at_address"), note(&a).as_deref());
    assert!(!crosses(&b, &a, "one.txt").await, "not over the usual connection");

    // Dialed now, not at the next minute, while the usual connection stays.
    let typed = Relay::new(db.local_addr().unwrap()).await;
    find_by(&a, &typed.0.to_string()).await.unwrap();
    eventually("a connection to the typed address", || note(&a).is_none()).await;
    assert_eq!(Some(wasl_devices::LinkPath::Lan), da.path_of(&db.id()));
    assert!(crosses(&b, &a, "two.txt").await);

    // An address that can't be one is refused, and the folder keeps the one it had.
    let refused = find_by(&a, "my desk").await.unwrap_err();
    assert!(refused.contains("pair.bad_address"), "{refused}");
    let kept = a.daemon.store.lock().get_pair("p").unwrap().unwrap().find_by;
    assert_eq!(typed.0.to_string(), kept.as_str());

    // A paused folder can still be synced by hand, so its connection stays.
    a.daemon.store.lock().set_paused("p", true, None).unwrap();
    da.look_for_devices();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(1, da.further_connections());
    a.daemon.store.lock().set_paused("p", false, None).unwrap();

    // Being asked for by a folder keeps nobody in: a removed device loses this connection too.
    da.remove_member(db.id()).unwrap();
    assert_eq!(0, da.further_connections());
    assert!(!crosses(&b, &a, "three.txt").await);
}

#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_folders_own_connection_takes_over_when_the_usual_one_ends() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    let da = a.daemon.devices.clone().unwrap();
    let db = b.daemon.devices.clone().unwrap();
    da.add_member(db.public_key(), "Desktop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    // Each connection goes through a relay of its own, so the usual one can be cut alone.
    let to = db.local_addr().unwrap();
    let usual = Relay::at("127.0.0.4", to).await;
    let far = Relay::new(to).await;
    da.connect(usual.0).await.unwrap();
    find_by(&a, &far.0.to_string()).await.unwrap();
    eventually("a connection to the typed address", || {
        da.further_connections() == 1
    })
    .await;
    drop(usual);
    da.end_usual_connection(&db.id());
    eventually("the other to take its place", || da.further_connections() == 0).await;
    assert!(da.connected().contains(&db.id()), "still online");
    assert!(crosses(&b, &a, "song.txt").await);
}

#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_folders_own_connection_does_not_keep_the_usual_one_from_coming_back() {
    let (a, b) = pair_up().await;
    let da = a.daemon.devices.clone().unwrap();
    let db = b.daemon.devices.clone().unwrap();
    let far = Relay::new(db.local_addr().unwrap()).await;
    find_by(&a, &far.0.to_string()).await.unwrap();
    eventually("a connection to the typed address", || {
        da.further_connections() == 1
    })
    .await;
    da.end_usual_connection(&db.id());
    eventually("the usual one to end", || !da.connected().contains(&db.id())).await;
    eventually("the usual one to be back", || da.connected().contains(&db.id())).await;
    assert_eq!(1, da.further_connections(), "beside the folder's own");
}

/// Two folders ask for one way, and only the one that is not paused may use the internet for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_folder_does_not_hold_up_another_with_the_same_way() {
    let (a, b) = pair_up().await;
    let da = a.daemon.devices.clone().unwrap();
    let id = b.daemon.devices.as_ref().unwrap().id();
    for (name, share, paused) in [("q", 7, true), ("r", 8, false)] {
        let root = a.data.with_file_name(name);
        std::fs::create_dir_all(&root).unwrap();
        let mut pair = Pair::new(name, name, root.to_str().unwrap());
        pair.route = Route::Devices;
        pair.reach = wasl_core::Reach::LanAndInternet;
        pair.paused = paused;
        pair.find_by = "203.0.113.5:4242".to_owned().into();
        let s = a.daemon.store.lock();
        s.create_pair(&pair).unwrap();
        s.set_share_id(name, &ShareId([share; 16]).to_hex()).unwrap();
    }
    assert_eq!(vec![("203.0.113.5:4242".to_owned(), true)], da.ways_to(&id));
}

/// A folder is offered to the others whichever way its devices are to find each other.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_with_a_chosen_way_is_still_offered() {
    let (a, b) = pair_up().await;
    let (da, db) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
    );
    db.share_with("p", false, &[da.id()]).unwrap();
    find_by(&b, "tailscale").await.unwrap();
    let addr = db.local_addr().unwrap();
    let link = da.endpoint().connect(addr, Some(db.id())).await.unwrap();
    use wasl_net::PeerLink as _;
    assert!(
        !link.shared().await.unwrap().contains(&SHARE),
        "not served this way"
    );
    assert_eq!(1, link.offers().await.unwrap().len());
}

#[cfg(not(target_os = "macos"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_no_folder_asks_for_any_more_is_closed() {
    let (a, b) = pair_up().await;
    let da = a.daemon.devices.clone().unwrap();
    let to = b.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    let typed = Relay::new(to).await;
    find_by(&a, &typed.0.to_string()).await.unwrap();
    eventually("a connection to the typed address", || {
        da.further_connections() == 1
    })
    .await;
    find_by(&a, "automatic").await.unwrap();
    eventually("that connection to end", || da.further_connections() == 0).await;
    assert!(crosses(&b, &a, "song.txt").await, "over the usual connection");
}

/// Asks `n` for a code that leads to it `by` one way. An error is the catalogue's key.
async fn invited(n: &Node, by: &str) -> Result<wasl_ipc::PairingStatus, String> {
    let ask = wasl_ipc::Request::InviteDevice {
        find_by: by.to_owned().into(),
    };
    match n.daemon.handle(ask).await {
        Ok(v) => Ok(serde_json::from_value(v).unwrap()),
        Err(e) => Err(e.entry.unwrap().key),
    }
}

fn code_addrs(s: &wasl_ipc::PairingStatus) -> Vec<std::net::SocketAddr> {
    let code = wasl_net::PairingCode::from_qr(s.code.as_deref().unwrap()).unwrap();
    code.addrs.clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_leads_to_this_device_the_way_that_was_chosen() {
    use wasl_ipc::PairingStage::*;
    let own = |n: &Node| n.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    let home = node("Laptop");
    let pairing = home.daemon.pairing.clone().unwrap();
    for (by, key) in [
        ("tailscale", "pair.tailscale_off"),
        ("100.64.0.7:4242", "pair.tailscale_off"),
        ("my desk", "pair.bad_address"),
        ("203.0.113.5:4242", "pair.address_too_far"),
    ] {
        assert_eq!(key, invited(&home, by).await.unwrap_err(), "{by}");
        assert_eq!(Idle, pairing.status().stage, "no code was made");
    }
    // A typed address without a port gets this device's own.
    for by in ["automatic", "home_network", "127.0.0.1"] {
        let s = invited(&home, by).await.unwrap();
        assert_eq!((vec![own(&home)], by), (code_addrs(&s), s.find_by.as_str()));
        assert_eq!(9, s.short_code.unwrap().len(), "the letters stay as they are");
        pairing.cancel();
    }

    // Over Tailscale, to the end.
    let on = |c: &mut DeviceConfig| c.nets = at("100.101.2.3", true);
    let (a, b) = (node_with("Laptop", on), node_with("Phone", on));
    assert_eq!("pair.not_at_home", invited(&a, "home_network").await.unwrap_err());
    let s = invited(&a, "tailscale").await.unwrap();
    assert_eq!(vec![own(&a)], code_addrs(&s));
    let (pa, pb) = (
        a.daemon.pairing.clone().unwrap(),
        b.daemon.pairing.clone().unwrap(),
    );
    pb.join(s.code.as_deref().unwrap()).unwrap();
    assert_eq!(Confirm, until(&a, Confirm).await.stage);
    assert_eq!(Confirm, until(&b, Confirm).await.stage);
    pa.confirm(true).unwrap();
    pb.confirm(true).unwrap();
    assert_eq!(Paired, until(&a, Paired).await.stage);
    assert_eq!(Paired, until(&b, Paired).await.stage);
}

#[path = "devices/kept.rs"]
mod kept;
// macOS has no loopback address but 127.0.0.1.
#[cfg(not(target_os = "macos"))]
#[path = "devices/news.rs"]
mod news;
#[path = "devices/noticed.rs"]
mod noticed;
#[path = "devices/told.rs"]
mod told;
#[path = "devices/ways.rs"]
mod ways;

/// Shared with one device in one call: the other one, which asks all the time, never hears of it,
/// and the chosen one is told at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_shared_with_chosen_devices_in_one_call_is_seen_by_no_other() {
    use wasl_ipc::{PairSharing, Request};
    use wasl_net::PeerLink;
    let (a, b) = two_at_home().await;
    let c = node("Tablet");
    let (da, dc) = (
        a.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    da.add_member(dc.public_key(), "Tablet", 2).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    // Each looks for the others by itself, which is off in these tests: A tells B over its own.
    let to_b = b.daemon.devices.as_ref().unwrap().local_addr().unwrap();
    da.connect(to_b).await.unwrap();
    let ask = dc.endpoint().connect(da.local_addr().unwrap(), Some(da.id()));
    let ask = ask.await.unwrap();
    let asking = tokio::spawn(async move {
        let mut seen = 0;
        for _ in 0..200 {
            let offered = ask.offers().await.unwrap().into_iter().map(|o| o.share);
            let shared = ask.shared().await.unwrap();
            // Every device of these tests has the folder p.
            seen += offered.chain(shared).filter(|s| *s != SHARE).count();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        seen
    });
    let folder = a.root.parent().unwrap().join("Projects");
    std::fs::create_dir_all(&folder).unwrap();
    let mut pair = Pair::new("Projects", "Projects", folder.to_str().unwrap());
    pair.route = Route::Devices;
    a.daemon.store.lock().create_pair(&pair).unwrap();
    let share_with = |id: &str, devices: Vec<String>| Request::SharePairWith {
        id: id.into(),
        share: None,
        all: false,
        devices,
    };
    // Refused: nothing is shared.
    for devices in [vec![id(&a)], vec!["junk".into()]] {
        assert!(a.daemon.handle(share_with("Projects", devices)).await.is_err());
    }
    assert!(a.daemon.handle(share_with("nope", vec![id(&b)])).await.is_err());
    for code in ["junk".to_string(), SHARE.to_hex()] {
        let with_code = Request::SharePairWith {
            id: "Projects".into(),
            share: Some(code),
            all: true,
            devices: vec![],
        };
        assert!(
            a.daemon.handle(with_code).await.is_err(),
            "no code, or another folder's"
        );
    }
    assert_eq!(None, da.sharing("Projects").unwrap());

    tokio::time::sleep(Duration::from_millis(100)).await;
    let share = a.daemon.handle(share_with("Projects", vec![id(&b)])).await;
    let share: String = serde_json::from_value(share.unwrap()).unwrap();
    let got = offers_until(&b, "B is told at once", |o| !o.is_empty()).await;
    assert_eq!(share, got[0].share);
    let sharing = PairSharing {
        share,
        all_devices: false,
        devices: vec![id(&b)],
        drive_kept_by: None,
    };
    assert_eq!(Some(sharing), da.sharing("Projects").unwrap());
    assert_eq!(0, asking.await.unwrap(), "C was never shown it");
    // What `wasl pair share` asks for without devices: it leaves the choice as it is.
    let plain = Request::SharePair {
        id: "Projects".into(),
        share: None,
    };
    a.daemon.handle(plain).await.unwrap();
    let left = da.sharing("Projects").unwrap().unwrap();
    assert_eq!((false, vec![id(&b)]), (left.all_devices, left.devices));

    // With all devices, by a code of another device: told at once too, no device named.
    let code = wasl_net::ShareId::random().to_hex();
    let folder = a.root.parent().unwrap().join("Photos");
    std::fs::create_dir_all(&folder).unwrap();
    let mut pair = Pair::new("Photos", "Photos", folder.to_str().unwrap());
    pair.route = Route::Devices;
    a.daemon.store.lock().create_pair(&pair).unwrap();
    let with_all = Request::SharePairWith {
        id: "Photos".into(),
        share: Some(code.clone()),
        all: true,
        devices: vec![],
    };
    a.daemon.handle(with_all).await.unwrap();
    offers_until(&b, "B is told at once", |o| o.iter().any(|o| o.share == code)).await;
}

/// A join stopped between its two saves has noted the other device as known, and the group doesn't
/// have it. When another device brings that one in later, it is new here until it is kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_join_stopped_half_way_leaves_the_other_device_not_known() {
    let (a, b, d) = (node("Laptop"), node("Desktop"), node("Phone"));
    let devices = |n: &Node| n.daemon.devices.clone().unwrap();
    b.daemon.store.lock().start_join(&id(&a)).unwrap();
    assert_eq!(Some(true), b.daemon.store.lock().device_known(&id(&a)).unwrap());
    let again = restarted(&b, "Desktop", |_| {});
    assert_eq!(None, again.store.lock().device_known(&id(&a)).unwrap());
    let db = again.devices.clone().unwrap();
    db.add_member(devices(&d).public_key(), "Phone", 2).unwrap();
    devices(&d).join(&db.group_ops(), &db.public_key()).unwrap();
    devices(&d)
        .add_member(devices(&a).public_key(), "Laptop", 3)
        .unwrap();
    db.receive_ops(&devices(&d).group_ops()).unwrap();
    assert_eq!(Some(false), again.store.lock().device_known(&id(&a)).unwrap());
    let own = db.id().to_string();
    assert_eq!(Some(true), again.store.lock().device_known(&own).unwrap());
}

/// How the folder stands on `n`, as its screens show it.
fn folder_now(n: &Node) -> wasl_proto::FolderStatus {
    n.daemon.folder_statuses(Lang::En).unwrap().remove(0)
}

/// Lets `secs` seconds go by since the folder's last try on `n`.
fn pass(n: &Node, secs: u64) {
    let s = n.daemon.store.lock();
    let mut st = s.get_pair("p").unwrap().unwrap().status;
    st.last_run_at = st.last_run_at.map(|at| at - secs as i64 * 1000);
    s.set_pair_status("p", &st).unwrap();
}

/// Three devices, and a program on one of them has a file open that another one edits.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_held_open_is_named_until_it_is_let_go() {
    use std::os::windows::fs::OpenOptionsExt;
    use wasl_proto::FolderState;
    let (a, b, c) = (node("Laptop"), node("Desktop"), node("Tablet"));
    join(&a, &b).await;
    let (da, db, dc) = (
        a.daemon.devices.clone().unwrap(),
        b.daemon.devices.clone().unwrap(),
        c.daemon.devices.clone().unwrap(),
    );
    da.add_member(dc.public_key(), "Tablet", 1).unwrap();
    dc.join(&da.group_ops(), &da.public_key()).unwrap();
    da.connect(dc.local_addr().unwrap()).await.unwrap();
    eventually("B knows C", || db.members().len() == 3).await;
    db.connect(dc.local_addr().unwrap()).await.unwrap();
    dc.connect(da.local_addr().unwrap()).await.unwrap();
    dc.connect(db.local_addr().unwrap()).await.unwrap();
    std::fs::write(a.root.join("plan.txt"), b"one").unwrap();
    for n in [&a, &b, &c] {
        n.daemon.run("p", Trigger::Manual).await;
    }
    assert_eq!(FolderState::Synced, folder_now(&b).state);

    let mut how = std::fs::OpenOptions::new();
    let open = how
        .read(true)
        .share_mode(1)
        .open(b.root.join("plan.txt"))
        .unwrap();
    std::fs::write(a.root.join("plan.txt"), b"edited").unwrap();
    std::fs::write(a.root.join("other.txt"), b"other").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    c.daemon.run("p", Trigger::Manual).await;
    assert_eq!(FolderState::Synced, folder_now(&c).state, "only B is held up");
    let mut asked = b.daemon.take_notifications().unwrap();
    while asked.try_recv().is_ok() {}
    let run = b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Partial, run.status, "{:?}", run.message);
    assert!(b.root.join("other.txt").exists(), "the rest goes on");
    let now = folder_now(&b);
    assert_eq!(
        (FolderState::PartlySynced, "run.file_open", 1),
        (now.state, now.words.key.as_str(), now.counts.not_moved),
    );
    let said = &now.words.text;
    assert!(said.contains("open in another program"), "{said}");
    assert!(
        now.words.details.as_ref().unwrap().contains("plan.txt"),
        "{now:?}"
    );

    // Tried often, but not for long.
    for _ in 0..wasl_proto::retry::MAX_TRIES {
        b.daemon.run("p", Trigger::Manual).await;
    }
    assert_eq!(FolderState::PartlySynced, folder_now(&b).state);
    // For a long time: in the end it asks for a hand.
    for pause in wasl_proto::retry::BACKOFF_SECS {
        assert_eq!(FolderState::PartlySynced, folder_now(&b).state);
        pass(&b, pause);
        b.daemon.run("p", Trigger::Schedule).await;
    }
    let now = folder_now(&b);
    assert_eq!(
        (FolderState::NeedsYou, vec!["run.file_open"]),
        (now.state, now.needs_you.iter().map(|w| w.key.as_str()).collect()),
    );

    drop(open);
    while asked.try_recv().is_ok() {}
    // Its interval or its own retry starts the next run: that is asked for here.
    b.daemon.run("p", Trigger::Schedule).await;
    assert_eq!(
        b"edited".to_vec(),
        std::fs::read(b.root.join("plan.txt")).unwrap()
    );
    let now = folder_now(&b);
    assert_eq!((FolderState::Synced, 0), (now.state, now.needs_you.len()));
}

/// A device whose file list `answers` one after the other: `true` is an empty one, `false` an error.
struct Lists {
    asked: Arc<tokio::sync::Notify>,
    answers: std::sync::Mutex<Vec<bool>>,
}

#[async_trait::async_trait]
impl wasl_net::PeerService for Lists {
    async fn shared(&self, _: wasl_net::DeviceId) -> Vec<ShareId> {
        vec![SHARE]
    }
    async fn changes_since(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        since: u64,
        _: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        self.asked.notify_one();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut left = self.answers.lock().unwrap();
        if left.is_empty() {
            // Says that there is more, and never gets there.
            return Ok(wasl_net::IndexPage {
                entries: Vec::new(),
                next_since: since,
                more: true,
                waits_for_preview: false,
                waits_for_conditions: false,
                asked: Vec::new(),
            });
        }
        if left.len() > 1 { left.remove(0) } else { left[0] }
            .then(|| wasl_net::IndexPage {
                entries: Vec::new(),
                next_since: since,
                more: false,
                waits_for_preview: false,
                waits_for_conditions: false,
                asked: Vec::new(),
            })
            .ok_or(wasl_net::PeerError::Remote("busy".into()))
    }
    async fn chunk_list(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk(
        &self,
        _: wasl_net::DeviceId,
        _: ShareId,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<Vec<u8>> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn notify(&self, _: wasl_net::DeviceId, _: ShareId, _: u64) {}
}

/// Adds to `n` a device that gives these `answers`.
async fn with_lists(n: &Node, answers: &[bool]) -> (wasl_net::Endpoint, Arc<tokio::sync::Notify>) {
    let d = n.daemon.devices.clone().unwrap();
    let key = wasl_net::DeviceKey::generate().unwrap();
    d.add_member(key.public(), "Tablet", 1).unwrap();
    let e = wasl_net::Endpoint::bind("127.0.0.1:0".parse().unwrap(), &key, Arc::new(|_| true)).unwrap();
    let asked = Arc::new(tokio::sync::Notify::new());
    e.serve(Arc::new(Lists {
        asked: asked.clone(),
        answers: std::sync::Mutex::new(answers.to_vec()),
    }));
    d.connect(e.local_addr().unwrap()).await.unwrap();
    (e, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sync_another_device_breaks_off_is_tried_again_and_then_needs_the_person() {
    use wasl_proto::{FolderState, WaitReason};
    let b = node("Desktop");
    let (_c, _) = with_lists(&b, &[false]).await;
    let run = b.daemon.run("p", Trigger::Schedule).await;
    assert_eq!(RunStatus::Partial, run.status, "{:?}", run.message);
    let now = folder_now(&b);
    assert_eq!(
        (FolderState::Waiting, Some(WaitReason::Retrying)),
        (now.state, now.wait),
        "{now:?}"
    );
    assert!(!now.words.text.contains("Google"), "{}", now.words.text);
    assert_eq!(1, now.retry.unwrap().attempt);
    // A run something else starts before the pause is over is not one of the tries.
    // It doesn't put the next one off either.
    let next = folder_now(&b).retry;
    b.daemon.run("p", Trigger::Instant).await;
    assert_eq!(next, folder_now(&b).retry);
    for pause in wasl_proto::retry::BACKOFF_SECS {
        assert_eq!(FolderState::Waiting, folder_now(&b).state);
        pass(&b, pause);
        b.daemon.run("p", Trigger::Schedule).await;
    }
    let now = folder_now(&b);
    assert_eq!((FolderState::NeedsYou, None), (now.state, now.retry), "{now:?}");
    assert!(!now.words.text.contains("Google"), "{}", now.words.text);
}

/// Never a raw error: the words name the device, whether its connection broke or it couldn't answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_preview_another_device_breaks_off_says_what_happened() {
    let b = node("Desktop");
    let (c, asked) = with_lists(&b, &[false]).await;
    refused_as(&b, "wait.device_no_answer", Some("Tablet")).await;
    asked.notified().await;
    let cut = async {
        asked.notified().await;
        c.close();
    };
    tokio::join!(refused_as(&b, "wait.device_not_connected", Some("Tablet")), cut);
    let b = node("Desktop");
    let _c = with_lists(&b, &[]).await;
    refused_as(&b, "wait.device_no_answer", Some("Tablet")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_broke_off_and_left_is_waited_for() {
    use wasl_proto::{FolderState, WaitReason};
    let b = node("Desktop");
    {
        // Synced before.
        let s = b.daemon.store.lock();
        let mut st = s.get_pair("p").unwrap().unwrap().status;
        st.last_success_at = Some(1);
        s.set_pair_status("p", &st).unwrap();
    }
    let (c, _) = with_lists(&b, &[false]).await;
    b.daemon.run("p", Trigger::Schedule).await;
    assert!(folder_now(&b).retry.is_some());
    c.close();
    let d = b.daemon.devices.clone().unwrap();
    eventually("C is gone", || d.connected().is_empty()).await;
    pass(&b, 30);
    assert_eq!(
        RunStatus::Skipped,
        b.daemon.run("p", Trigger::Schedule).await.status
    );
    let now = folder_now(&b);
    assert_eq!(
        (FolderState::Waiting, Some(WaitReason::Device), None),
        (now.state, now.wait, now.retry),
        "{now:?}"
    );
    let pair = b.daemon.store.lock().get_pair("p").unwrap().unwrap();
    let due = wasld::schedule::due(&pair, None, pair.status.last_success_at.unwrap());
    assert!(due, "it doesn't wait for its interval once C is back");
}

/// The one device with the new version is gone: closing the file is not what the folder waits for.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_held_open_is_not_named_once_nobody_has_another_version() {
    use std::os::windows::fs::OpenOptionsExt;
    use wasl_proto::{FolderState, WaitReason};
    let (a, b) = pair_up().await;
    std::fs::write(a.root.join("f.txt"), b"one").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    let mut how = std::fs::OpenOptions::new();
    let _open = how.read(true).share_mode(1).open(b.root.join("f.txt")).unwrap();
    std::fs::write(a.root.join("f.txt"), b"edited").unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!("run.file_open", folder_now(&b).words.key);
    a.daemon.devices.as_ref().unwrap().close();
    let d = b.daemon.devices.clone().unwrap();
    eventually("A is gone", || d.connected().is_empty()).await;
    b.daemon.run("p", Trigger::Schedule).await;
    let now = folder_now(&b);
    assert_eq!(
        (FolderState::Waiting, Some(WaitReason::Device)),
        (now.state, now.wait),
        "{now:?}"
    );
}

/// Runs B, which gets a 3,000 byte file from A, and asks for another round while the third device
/// answers. Returns the one row this leaves in B's history.
async fn two_rounds(answers: &[bool], gone_after: bool) -> wasl_store::RunRecord {
    let (a, b) = pair_up().await;
    let (c, asked) = with_lists(&b, answers).await;
    std::fs::write(a.root.join("f.bin"), music(3000, 1)).unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    let d = b.daemon.clone();
    let clock = std::time::Instant::now();
    let run = tokio::spawn(async move { d.run("p", Trigger::Manual).await });
    asked.notified().await;
    let second = b.daemon.run("p", Trigger::Instant).await;
    assert_eq!(RunStatus::Skipped, second.status, "the first run does it");
    if gone_after {
        tokio::time::sleep(Duration::from_millis(1600)).await;
        c.close();
    }
    let out = run.await.unwrap();
    assert!(b.root.join("f.bin").exists(), "{out:?}");
    let rows = b.daemon.store.lock().runs(Some("p"), 10).unwrap();
    assert_eq!(1, rows.len(), "{rows:?}");
    let row = rows.into_iter().next().unwrap();
    // #202: it was recorded as beginning when it ended.
    let took = row.ended_at.unwrap() - row.started_at;
    let at_least = if gone_after { 1600 } else { 0 };
    let at_most = i64::try_from(clock.elapsed().as_millis()).unwrap();
    assert!((at_least..=at_most).contains(&took), "{took} of {at_most} ms");
    row
}

#[tokio::test(flavor = "multi_thread")]
async fn the_history_has_what_every_round_of_a_run_received() {
    let row = two_rounds(&[true], false).await;
    assert_eq!(RunStatus::Success, row.status, "{:?}", row.message);
    assert_eq!((1, 3000), (row.stats.downloaded, row.stats.bytes_down));
    // What failed in the first round and went through in the second is not a failure.
    let row = two_rounds(&[false, true], false).await;
    assert_eq!(RunStatus::Success, row.status, "{:?}", row.message);
    assert_eq!((1, 3000), (row.stats.downloaded, row.stats.bytes_down));
    // Nor does a failure in the second hide what the first one received.
    let row = two_rounds(&[true, false], false).await;
    assert_eq!(RunStatus::Partial, row.status, "{:?}", row.message);
    assert_eq!((1, 3000), (row.stats.downloaded, row.stats.bytes_down));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_failed_and_left_is_not_forgotten_by_the_next_round() {
    let row = two_rounds(&[false], true).await;
    assert_eq!(RunStatus::Partial, row.status, "{:?}", row.message);
    assert_eq!((1, 3000), (row.stats.downloaded, row.stats.bytes_down));
}

/// A folder that syncs with devices and has Drive added beside them, not due for hours. Its account
/// isn't signed in, so the Drive part of a run fails for good; `a` is on its own, so its devices part
/// has nobody to sync with and only the Drive part leaves a run in the history.
fn drive_added(a: &Node) {
    let s = a.daemon.store.lock();
    let mut p = s.get_pair("p").unwrap().unwrap();
    p.instant_sync = false;
    p.interval_minutes = 600;
    s.update_pair(&p).unwrap();
    p.account_id = Some("me@example.com".into());
    p.drive_folder_id = Some("A".into());
    p.route = Route::DriveAndDevices;
    s.add_drive(&p).unwrap();
    let mut st = s.get_pair("p").unwrap().unwrap().status;
    st.last_run_at = Some(wasl_engine::Clock::now_ms(&wasl_engine::SystemClock));
    s.set_pair_status("p", &st).unwrap();
    assert!(s.get_pair("p").unwrap().unwrap().status.only_drive_waits());
}

fn quick_schedule(a: &Node) -> tokio::task::JoinHandle<()> {
    let timing = wasld::schedule::Timing {
        tick: Duration::from_millis(50),
        skip_wait: Duration::from_millis(100),
        ..Default::default()
    };
    tokio::spawn(wasld::schedule::run(a.daemon.clone(), timing))
}

fn runs_of(a: &Node) -> usize {
    a.daemon.store.lock().runs(Some("p"), 50).unwrap().len()
}

async fn first_run(a: &Node) {
    for _ in 0..200 {
        if runs_of(a) > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("Drive didn't start within ten seconds");
}

/// Start pressed on the Drive preview while a run with devices goes on, longer than the start waits:
/// Drive has its turn when that run ends, whoever began it, and not hours later. One that fails is not
/// started again and again for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_start_of_the_drive_side_runs_once_when_the_run_with_devices_ends() {
    let a = node("Laptop");
    drive_added(&a);
    let schedule = quick_schedule(&a);
    let with_devices = a.daemon.engine.pair_locks().try_acquire("p").unwrap();
    let r = a.daemon.run("p", Trigger::Preview).await;
    assert_eq!(Some(wasl_pairs::DRIVE_STARTS_NEXT), r.message.as_deref(), "{r:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(0, runs_of(&a), "the devices still sync");
    drop(with_devices);
    first_run(&a).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        1,
        runs_of(&a),
        "a Drive part that failed waits for the usual retry"
    );
    schedule.abort();
}

/// The same after a restart of the service, also when the run before it failed for good: that may
/// have been the devices' own. A folder that is paused isn't run.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_start_of_the_drive_side_outlives_the_service_and_waits_while_paused() {
    let a = node("Laptop");
    drive_added(&a);
    {
        let s = a.daemon.store.lock();
        let mut st = s.get_pair("p").unwrap().unwrap().status;
        st.last_status = Some(RunStatus::Failed);
        st.last_error_kind = Some(wasl_core::ErrorKind::Io);
        st.approve_once = true;
        s.set_pair_status("p", &st).unwrap();
        s.set_paused("p", true, None).unwrap();
    }
    let schedule = quick_schedule(&a);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(0, runs_of(&a), "paused");
    a.daemon.store.lock().set_paused("p", false, None).unwrap();
    first_run(&a).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(1, runs_of(&a));
    schedule.abort();
}

#[path = "devices/counts.rs"]
mod counts;
