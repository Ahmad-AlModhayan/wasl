//! Tests listen on loopback only. A test program that opens a port on every address makes Windows
//! ask whether to let it through the firewall and leaves a rule behind, one for each build.
//!
//! This reads the source of every crate and fails on code that names every address (or that turns
//! LAN discovery on, which does) without a comment saying why no test opens it on Windows:
//!
//! ```text
//! // every address: <why, and what a test does instead>
//! ```
//!
//! on the same line or at most [`NEAR`] lines above.

use std::path::{Path, PathBuf};

const REASON: &str = "every address:";
const NEAR: usize = 4;

/// Code that opens, or stands for, every address of this computer, or turns LAN discovery on.
/// `before` is the code of the two lines above.
fn names_every_address(code: &str, before: &str) -> bool {
    let named = |s: &str| code.contains(s);
    // Written out with a real port it is an example address, unless it is there to listen at.
    let written = named("\"0.0.0.0:") || named("\"[::]:");
    let to_listen = ["bind", "listen", "const "]
        .iter()
        .any(|s| named(s) || before.contains(s));
    (written && (named(":0\"") || to_listen))
        || ((named("\"0.0.0.0\"") || named("\"::\"")) && to_listen)
        || (named("UNSPECIFIED") && !named("PIN_STATE_UNSPECIFIED"))
        || (named("[0, 0, 0, 0]") && !named("&[0, 0, 0, 0]"))
        || named("::new(0, 0, 0, 0)")
        || named("Lan::new()")
        || named("::listing(")
        || (named("every_address(") && !named("fn "))
        || named("ServiceDaemon::new")
        || (named("bind_responder(") && !named("fn "))
        || named("discover::probe(")
        || named("discover: true")
        || named("discover = true")
        || named("bind_address: None")
        || (named("DeviceConfig::default()") && !named("..DeviceConfig::default()"))
}

fn code(line: &str) -> &str {
    line.split("//").next().unwrap_or_default()
}

/// The lines (from 1) of `source` that need a reason and have none.
fn offences(source: &str) -> Vec<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let starts_config = code(line).contains("DeviceConfig {")
            && !["struct ", "impl ", "-> "].iter().any(|s| line.contains(s));
        // A config that leaves these to the defaults listens on every address and announces.
        let open_config = starts_config && {
            let body: Vec<&str> = lines[i + 1..]
                .iter()
                .take_while(|l| !(l.trim_start().starts_with('}') && indent(l) <= indent(line)))
                .map(|l| l.trim())
                .collect();
            let sets = |field: &str| body.iter().any(|l| l.starts_with(field));
            !sets("listen") || !sets("discover")
        };
        let before: String = lines[i.saturating_sub(2)..i].iter().map(|l| code(l)).collect();
        if (open_config || names_every_address(code(line), &before))
            && !lines[i.saturating_sub(NEAR)..=i]
                .iter()
                .any(|l| l.contains(REASON))
        {
            out.push(i + 1);
        }
    }
    out
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if !path.ends_with("target") {
                sources(&path, out);
            }
        } else if path.extension().is_some_and(|x| x == "rs") && !path.ends_with("loopback_only.rs") {
            out.push(path);
        }
    }
}

#[test]
fn nothing_a_test_runs_listens_beyond_loopback() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    sources(crates, &mut files);
    assert!(files.len() > 100, "found the crates: {}", files.len());
    let mut found = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        for line in offences(&source) {
            found.push(format!("{}:{line}", file.strip_prefix(crates).unwrap().display()));
        }
    }
    assert!(
        found.is_empty(),
        "these name every address of the computer; listen on 127.0.0.1 in tests, or say why not \
         (see wasl-net/tests/loopback_only.rs):\n{}",
        found.join("\n")
    );
}

#[test]
fn a_new_listener_beyond_loopback_is_caught() {
    for bad in [
        r#"let s = UdpSocket::bind("0.0.0.0:0").unwrap();"#,
        r#"let s = TcpListener::bind("[::]:0").unwrap();"#,
        r#"let s = UdpSocket::bind("0.0.0.0:29275").unwrap();"#,
        "let a = SocketAddr::from(([0, 0, 0, 0], 0));",
        "let a = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0);",
        r#"let s = UdpSocket::bind(("0.0.0.0", port)).unwrap();"#,
        r#"const EVERYWHERE: &str = "0.0.0.0:29275";"#,
        "let s = bind_responder(PROBE_PORT).await.unwrap();",
        "let found = discover::probe(token, &targets, wait).await;",
        "let init = DevicesInit { port: 0, discover: true };",
        "cfg.discover = true;",
        "let lan = Lan::new().unwrap();",
        "let lan = Lan::listing(port, lister).unwrap();",
        "let daemon = ServiceDaemon::new_with_port(port).unwrap();",
        "let s = Endpoint::bind(every_address(0));",
        "open(DeviceConfig::default())",
        "let c = DeviceConfig {\n    discover: false,\n    ..DeviceConfig::default()\n};",
        "let c = DeviceConfig {\n    listen,\n    ..DeviceConfig::default()\n};",
    ] {
        assert_eq!(vec![1], offences(bad), "{bad}");
        assert!(offences(&format!("// every address: a reason\n{bad}")).is_empty());
    }
    let wrapped = "let s = Endpoint::bind(\n    \"0.0.0.0:29275\".parse().unwrap(),\n);";
    assert_eq!(vec![2], offences(wrapped));
    for good in [
        r#"let s = UdpSocket::bind("127.0.0.1:0").unwrap();"#,
        "// \"0.0.0.0:0\" in a comment",
        r#"assert!(is_everywhere("0.0.0.0:4000"));"#,
        "let c = DeviceConfig {\n    listen,\n    discover: false,\n    ..DeviceConfig::default()\n};",
        "let c = DeviceConfig {\n    listen: match a {\n        _ => b,\n    },\n    discover: false,\n};",
    ] {
        assert!(offences(good).is_empty(), "{good}");
    }
}
