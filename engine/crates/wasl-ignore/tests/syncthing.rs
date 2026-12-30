//! Taking over `.stignore`: read as Syncthing reads it (https://docs.syncthing.net/users/ignoring.html),
//! with every line that isn't carried over named.

use std::collections::BTreeMap;
use wasl_ignore::IgnoreRules;
use wasl_ignore::legacy::{PairRule, PathFilter};
use wasl_ignore::ordered::{OrderedRules, check_rule};
use wasl_ignore::syncthing::{Import, MAX_RULES, ReadError, Reason, System, import};

const LINUX: System = System {
    backslash_separates: false,
    ignores_case: false,
};
const WINDOWS: System = System {
    backslash_separates: true,
    ignores_case: true,
};

fn read(system: System, files: &[(&str, &str)]) -> Import {
    let files: BTreeMap<&str, &str> = files.iter().copied().collect();
    import(system, &mut |p| match files.get(p) {
        Some(&"\0") => Err(ReadError::Unreadable),
        Some(t) => Ok((*t).to_owned()),
        None => Err(ReadError::Missing),
    })
}

fn rules(import: &Import) -> IgnoreRules {
    let none: &[String] = &[];
    IgnoreRules::builder()
        .pair_patterns(PathFilter::new(none, none, none, true).with_ordered(OrderedRules::new(&import.rules)))
        .build()
        .unwrap()
}

/// The paths of `all` that stay; a trailing `/` marks a folder.
fn kept<'a>(system: System, stignore: &str, all: &[&'a str]) -> Vec<&'a str> {
    let i = read(system, &[(".stignore", stignore)]);
    assert_eq!(
        Vec::<Reason>::new(),
        i.problems
            .iter()
            .map(|p| p.reason)
            .filter(|r| !r.carried())
            .collect::<Vec<_>>()
    );
    let r = rules(&i);
    all.iter()
        .filter(|p| !r.is_ignored(p.trim_end_matches('/'), p.ends_with('/')))
        .copied()
        .collect()
}

fn problems(i: &Import) -> Vec<(&str, usize, &str, Reason)> {
    i.problems
        .iter()
        .map(|p| (p.file.as_str(), p.line, p.text.as_str(), p.reason))
        .collect()
}

#[test]
fn the_example_in_syncthings_manual_reads_the_same() {
    let all = [
        ".DS_Store",
        "foo",
        "foofoo",
        "bar/",
        "bar/baz",
        "bar/quux",
        "bar/quuz",
        "bar2/",
        "bar2/baz",
        "bar2/frobble",
        "My Pictures/",
        "My Pictures/Img15.PNG",
    ];
    let stignore = "(?d).DS_Store\n!frobble\n!quuz\nfoo\n*2\nqu*\n(?i)my pictures\n";
    // One difference: Syncthing walks `My Pictures` for a `frobble` and leaves the folder itself out
    // when there is none. Here such a folder stays, empty on the other device: a folder that came
    // and went with what is in it would read as deleted.
    let expected = vec![
        "foofoo",
        "bar/",
        "bar/baz",
        "bar/quuz",
        "bar2/",
        "bar2/frobble",
        "My Pictures/",
    ];
    assert_eq!(expected, kept(LINUX, stignore, &all));
}

#[test]
fn each_part_of_the_syntax_matches_as_syncthing_does() {
    // (rule, what it leaves out, what it doesn't)
    let cases: &[(&str, &[&str], &[&str])] = &[
        (
            "foo",
            &["foo", "a/foo", "foo/x", "a/foo/b/c"],
            &["foofoo", "a/xfoo"],
        ),
        ("/foo", &["foo", "foo/x"], &["a/foo"]),
        ("te*ne", &["telephone", "s/telephone"], &["tele/phone"]),
        ("te**ne", &["telephone", "tele/sub/dir/phone"], &["telephones"]),
        ("te??st", &["tebest"], &["teb/st", "test"]),
        ("[a-c]x", &["ax", "cx"], &["dx", "-x", "Ax"]),
        ("[ab-]x", &["ax", "-x"], &["cx"]),
        ("[!ab]x", &["cx"], &["ax", "bx"]),
        ("{banana,pine*}", &["banana", "pineapple"], &["apple"]),
        ("*.{jpg,{png,gif}}", &["a.jpg", "b/a.gif"], &["a.bmp"]),
        ("some/dir/", &["some/dir/x", "a/some/dir/x"], &["some/dir"]),
        // As Syncthing 2.2.0 does: `a/b` starts with `a/` and ends with `/b`. Only in the root.
        (
            "a/**/b",
            &["a/x/b", "a/x/y/b", "a/b", "a/b/c", "x/a/y/b"],
            &["x/a/b", "a/xb", "ab"],
        ),
        ("/a/**/b", &["a/x/b", "a/b"], &["x/a/b"]),
        ("foo**oo", &["foo", "fooo", "foo/x/oo"], &["fo", "x/foo"]),
        ("(?i)a/**/b", &["A/B"], &["AB"]),
        ("a/**/b*", &["a/x/bc"], &["a/b", "a/bc"]),
        ("a/**/x/**/b", &["a/1/x/2/b"], &["a/x/b"]),
        ("**/foo", &["foo", "a/foo"], &["afoo"]),
        ("(?i)test", &["test", "TEST", "a/tEsT/x"], &["tests"]),
        ("test", &["test"], &["TEST"]),
        (r"\{banana\}", &["{banana}"], &["banana"]),
        (r"/ex\[3\].t+t", &["ex[3].t+t"], &["ex3.t+t", "ex[3].ttt"]),
        ("file // comment", &["file // comment"], &["file "]),
        ("caf\u{e9}", &["cafe\u{301}", "caf\u{e9}"], &["cafe"]),
        ("#tag", &["#tag"], &["tag"]),
        ("a,b", &["a,b"], &["a", "b"]),
    ];
    for (rule, out, stay) in cases {
        let all: Vec<&str> = out.iter().chain(*stay).copied().collect();
        assert_eq!(stay.to_vec(), kept(LINUX, rule, &all), "{rule}");
    }
}

#[test]
fn the_first_rule_that_matches_decides() {
    let all = ["a.flac", "a.jpg", "x/cover.jpg", "x/b.jpg"];
    assert_eq!(
        vec!["a.flac", "x/cover.jpg"],
        kept(LINUX, "!cover.jpg\n*.jpg", &all)
    );
    assert_eq!(vec!["a.flac"], kept(LINUX, "*.jpg\n!cover.jpg", &all));
}

#[test]
fn only_folders_that_can_hold_something_kept_are_kept() {
    // The common "sync only these" list: nothing but `Music` and what is in it is even walked.
    let all = ["Music/", "Music/a.flac", "Other/", "Other/Music/", "b.txt"];
    assert_eq!(vec!["Music/", "Music/a.flac"], kept(LINUX, "!/Music\n*", &all));
    let all = ["a/", "a/b/", "a/b/c.flac", "a/b/d.flac", "a/z/", "z/"];
    assert_eq!(
        vec!["a/", "a/b/", "a/b/c.flac"],
        kept(LINUX, "!/a/b/c.*\n*", &all)
    );
    let all = ["a/", "a/x/", "a/x/y/", "a/x/y/k.flac", "a/x/n.txt", "z/"];
    assert_eq!(
        vec!["a/", "a/x/", "a/x/y/", "a/x/y/k.flac"],
        kept(LINUX, "!/a/**/*.flac\n*", &all)
    );
    // Any folder can hold one of these.
    let all = ["p/", "p/k.flac", "p/n.txt"];
    assert_eq!(vec!["p/", "p/k.flac"], kept(LINUX, "!*.flac\n*", &all));
    // A folder left out before any `!` stays out.
    let all = ["foo/", "foo/k.flac", "p/", "p/k.flac"];
    assert_eq!(vec!["p/", "p/k.flac"], kept(LINUX, "/foo\n!*.flac\n*", &all));
}

#[test]
fn windows_rules_use_its_separator_escape_and_case() {
    let all = ["Dir/Sub/x", "dir/sub/x", "{a}", "a"];
    assert_eq!(vec!["a"], kept(WINDOWS, "/dir\\sub\n|{a|}", &all));
    // A file that says so uses `\` to escape, on every system.
    let shared = "// shared\n\n#escape=\\\n/dir/sub\n\\{a\\}";
    assert_eq!(vec!["a"], kept(WINDOWS, shared, &all));
    assert_eq!(vec!["Dir/Sub/x", "a"], kept(LINUX, shared, &all));
    assert_eq!(
        vec!["!(?i)/keep"],
        read(WINDOWS, &[(".stignore", "(?i)!/keep")]).rules
    );
}

#[test]
fn included_files_and_comments_are_followed() {
    let i = read(
        LINUX,
        &[
            (
                ".stignore",
                "// mine\n\n!/keep\n#include lists/shared.txt\n*.tmp\n",
            ),
            (
                "lists/shared.txt",
                "/keep\n// theirs\n#include more.txt\n#include ../top.txt",
            ),
            ("lists/more.txt", "*.bak"),
            ("top.txt", "*.old\n*.bak"),
        ],
    );
    assert_eq!(vec!["!/keep", "/keep", "*.bak", "*.old", "*.tmp"], i.rules);
    assert!(i.problems.is_empty(), "{:?}", i.problems);
}

#[test]
fn every_line_not_carried_over_is_named_with_its_reason() {
    let i = read(
        LINUX,
        &[
            (
                ".stignore",
                "good\n[a-\n{a,b\n!\n#include gone.txt\n#include ../../etc/x\n#include\n#include a.txt\n\
                 #include b.txt\n#include ./a.txt\n#include pic.jpg\n#escape=|\n(?d)Thumbs.db\n[a-zA-Z]\n",
            ),
            ("a.txt", "from-a"),
            ("b.txt", "[z-a]"),
            ("pic.jpg", "\0"),
        ],
    );
    assert_eq!(vec!["good", "from-a", "Thumbs.db"], i.rules);
    assert_eq!(
        vec![
            (".stignore", 2, "[a-", Reason::BadPattern),
            (".stignore", 3, "{a,b", Reason::BadPattern),
            (".stignore", 4, "!", Reason::BadPattern),
            (".stignore", 5, "#include gone.txt", Reason::IncludeMissing),
            (".stignore", 6, "#include ../../etc/x", Reason::IncludeOutside),
            (".stignore", 7, "#include", Reason::IncludeMissing),
            ("b.txt", 1, "[z-a]", Reason::BadPattern),
            (".stignore", 10, "#include ./a.txt", Reason::IncludeTwice),
            (".stignore", 11, "#include pic.jpg", Reason::Unreadable),
            (".stignore", 12, "#escape=|", Reason::BadEscape),
            (".stignore", 13, "(?d)Thumbs.db", Reason::KeepsIgnored),
            (".stignore", 14, "[a-zA-Z]", Reason::BadPattern),
        ],
        problems(&i)
    );
    let i = read(LINUX, &[(".stignore", "\0")]);
    assert_eq!(vec![(".stignore", 0, "", Reason::Unreadable)], problems(&i));
    let windows = read(WINDOWS, &[(".stignore", "#include D:\\lists\\x.txt")]);
    assert_eq!(Reason::IncludeOutside, windows.problems[0].reason);
}

#[test]
fn a_list_past_the_limit_names_what_it_leaves_out() {
    let text: String = (0..MAX_RULES + 2).map(|n| format!("/f{n}\n")).collect();
    let i = read(LINUX, &[(".stignore", &text)]);
    assert_eq!(MAX_RULES, i.rules.len());
    let left: Vec<_> = i.problems.iter().map(|p| (p.text.as_str(), p.reason)).collect();
    assert_eq!(
        vec![("/f2000", Reason::TooMany), ("/f2001", Reason::TooMany)],
        left
    );
}

#[test]
fn every_rule_carried_over_can_be_used() {
    for rule in ["!!a", "(?d)(?i)!b", "!(?i)!c", "(?i)(?i)d"] {
        for system in [LINUX, WINDOWS] {
            for r in read(system, &[(".stignore", rule)]).rules {
                check_rule(&r).unwrap();
            }
        }
    }
}

#[test]
fn syncthings_own_files_never_sync_and_say_so() {
    let own = [
        ".stfolder",
        ".stfolder/syncthing-folder-1.txt",
        ".stversions/a~20240101.flac",
        ".stignore",
        ".stversions/Music/a~20240101.flac",
        "Music/.syncthing.a.flac.tmp",
        "Music/~syncthing~a.flac.tmp",
        ".STFOLDER",
    ];
    let none: &[String] = &[];
    let r = IgnoreRules::builder()
        .pair_patterns(PathFilter::new(none, none, none, true))
        .build()
        .unwrap();
    for p in own {
        let why = r.check(p, false).rule.and_then(|m| m.pair_rule);
        assert_eq!(Some(PairRule::Syncthing), why, "{p}");
    }
    for name in [
        ".stfolders",
        "stignore",
        "syncthing.txt",
        "~sync",
        "é.stfolder",
        ".syncthin\u{e9}",
        // Below the root Syncthing syncs these like any other file.
        "Music/.stfolder",
        "Music/.stignore",
        "Music/.stversions/a~20240101.flac",
    ] {
        assert!(!r.is_ignored(name, false), "{name}");
    }
}
