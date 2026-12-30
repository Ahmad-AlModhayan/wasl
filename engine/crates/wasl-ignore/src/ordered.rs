//! Ignore rules in order: the first one that matches a path decides, and `!` keeps what a later
//! rule would leave out. This is Syncthing's reading of `.stignore`, so a folder taken over from it
//! (`crate::syncthing`) keeps the same files in and out.
//!
//! One rule per line, always with `/` between folders and `\` before a character meant literally:
//! - `*` any characters except `/`, `**` any characters, `?` one character except `/`
//! - `[a-z]` one character of a range, `[abc]` one of a list, `[!abc]` one not in it
//! - `{one,two}` either
//! - a leading `/` anchors the rule to the pair's root; without it the rule applies at any depth
//! - a rule also covers everything below what it matches; one that ends in `/` covers only that
//! - `(?i)` before the rule ignores case
//! - in a rule that is plain text around one `**`, the two texts may share characters, as in
//!   Syncthing: `a/**/b` also covers `a/b`. Without a leading `/` that holds in the root only.
//!
//! A folder that a rule leaves out is still walked, and kept, when an earlier `!` rule could keep
//! something inside it.

use regex::Regex;
use std::fmt;
use unicode_normalization::UnicodeNormalization;

/// Why a rule can't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadRule(pub String);

impl fmt::Display for BadRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid rule: {}", self.0)
    }
}

impl std::error::Error for BadRule {}

fn bad<T>(why: &str) -> Result<T, BadRule> {
    Err(BadRule(why.to_owned()))
}

/// The marks in front of a rule, each allowed once and in any order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Marks {
    /// `!`: what matches is kept.
    pub keep: bool,
    /// `(?i)`: case is ignored.
    pub fold: bool,
    /// `(?d)`: Syncthing may delete what matches when it is in the way of deleting its folder.
    pub deletable: bool,
}

/// Splits a rule into its marks and its pattern.
pub(crate) fn marks(line: &str) -> (Marks, &str) {
    let (mut m, mut rest) = (Marks::default(), line);
    loop {
        let (seen, mark) = if rest.starts_with('!') {
            (&mut m.keep, "!")
        } else if rest.starts_with("(?i)") {
            (&mut m.fold, "(?i)")
        } else if rest.starts_with("(?d)") {
            (&mut m.deletable, "(?d)")
        } else {
            return (m, rest);
        };
        // A mark given twice belongs to the pattern.
        if std::mem::replace(seen, true) {
            return (m, rest);
        }
        rest = &rest[mark.len()..];
    }
}

/// Which folders a `!` rule could keep something in.
#[derive(Debug, Clone)]
enum Inside {
    Nothing,
    Anything,
    Matching(Regex),
}

#[derive(Debug, Clone)]
struct Rule {
    text: String,
    keep: bool,
    regex: Regex,
    inside: Inside,
}

impl Rule {
    fn parse(line: &str) -> Result<Rule, BadRule> {
        let line = line.trim();
        let (m, pattern) = marks(line);
        if pattern.is_empty() {
            return bad("no pattern");
        }
        let mut pattern: String = pattern.nfc().collect();
        let mut below = "(?:/.*)?";
        if pattern.ends_with('/') {
            pattern.push_str("**");
        }
        if pattern.ends_with("/**") {
            below = "";
        }
        let flags = if m.fold { "(?is)" } else { "(?s)" };
        let compile = |re: String| Regex::new(&re).map_err(|e| BadRule(e.to_string()));
        let rooted = pattern.strip_prefix('/');
        let (above, p) = match rooted {
            Some(p) => ("", p),
            None => ("(?:.*/)?", pattern.strip_prefix("**/").unwrap_or(&pattern)),
        };
        let mut all = format!("{above}{}", translate(p)?);
        for shared in overlaps(p, m.fold) {
            all.push('|');
            all.push_str(&regex::escape(&shared));
        }
        let regex = compile(format!("{flags}^(?:{all}){below}$"))?;
        let inside = match rooted.filter(|_| m.keep) {
            Some(p) => inside(p, flags),
            None => Inside::Anything,
        };
        Ok(Rule {
            text: line.to_owned(),
            keep: m.keep,
            regex,
            inside,
        })
    }

    /// Whether this `!` rule could keep something inside the folder `dir`.
    fn may_keep_inside(&self, dir: &str) -> bool {
        self.keep
            && match &self.inside {
                Inside::Nothing => false,
                Inside::Anything => true,
                Inside::Matching(r) => r.is_match(dir),
            }
    }
}

/// The folders above what the rooted `pattern` matches: `a/b/c` can keep something in `a` and in
/// `a/b`, and `a/**/c` in `a` and anywhere below it.
fn inside(pattern: &str, flags: &str) -> Inside {
    let mut parts = Vec::new();
    let mut deeper = false;
    for part in pattern.split('/') {
        if part.contains("**") {
            deeper = true;
            break;
        }
        match translate(part) {
            Ok(p) => parts.push(p),
            // A `/` inside `{}` or `[]`: the parts can't be told apart.
            Err(_) => return Inside::Anything,
        }
    }
    if !deeper {
        parts.pop();
    }
    let Some(last) = parts.pop() else {
        return if deeper { Inside::Anything } else { Inside::Nothing };
    };
    let mut re = if deeper { format!("{last}(?:/.*)?") } else { last };
    for p in parts.iter().rev() {
        re = format!("{p}(?:/{re})?");
    }
    Regex::new(&format!("{flags}^{re}$")).map_or(Inside::Anything, Inside::Matching)
}

/// For plain text around one `**`, the names that start with the first text and end with the second
/// but are too short to hold both: `a/**/b` gives `a/b`, and `foo**oo` gives `foo`.
fn overlaps(pattern: &str, fold: bool) -> Vec<String> {
    let mut texts = vec![Vec::new()];
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.next_if_eq(&'*').is_some() => texts.push(Vec::new()),
            '*' | '?' | '[' | '{' => return Vec::new(),
            '\\' => texts.last_mut().expect("never empty").extend(chars.next()),
            _ => texts.last_mut().expect("never empty").push(ch),
        }
    }
    let [start, end] = &texts[..] else {
        return Vec::new();
    };
    let same = |a: &char, b: &char| a == b || (fold && a.to_lowercase().eq(b.to_lowercase()));
    (1..=start.len().min(end.len()))
        .filter(|&n| start[start.len() - n..].iter().zip(end).all(|(a, b)| same(a, b)))
        .map(|n| start.iter().chain(&end[n..]).collect())
        .collect()
}

/// One pattern as a regular expression.
fn translate(pattern: &str) -> Result<String, BadRule> {
    let c: Vec<char> = pattern.chars().collect();
    let literal = |ch: char| regex::escape(ch.encode_utf8(&mut [0; 4]));
    let (mut out, mut i, mut depth) = (String::new(), 0, 0usize);
    while i < c.len() {
        match c[i] {
            '\\' => {
                i += 1;
                match c.get(i) {
                    Some(&ch) => out.push_str(&literal(ch)),
                    None => return bad("nothing after the escape character"),
                }
            }
            '*' if c.get(i + 1) == Some(&'*') => {
                out.push_str(".*");
                i += 1;
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '[' => {
                i += 1;
                let negated = c.get(i) == Some(&'!');
                i += usize::from(negated);
                out.push_str(if negated { "[^" } else { "[" });
                if c.get(i + 1) == Some(&'-') {
                    let (Some(&lo), Some(&hi), Some(']')) = (c.get(i), c.get(i + 2), c.get(i + 3)) else {
                        return bad("a range is written [a-z]");
                    };
                    if hi < lo {
                        return bad("a range that ends before it starts");
                    }
                    out.push_str(&format!("{}-{}", literal(lo), literal(hi)));
                    i += 3;
                } else {
                    let start = i;
                    loop {
                        match c.get(i) {
                            Some(']') => break,
                            Some('\\') => {
                                i += 1;
                                match c.get(i) {
                                    Some(&ch) => out.push_str(&literal(ch)),
                                    None => return bad("[ without ]"),
                                }
                            }
                            Some(&ch) => out.push_str(&literal(ch)),
                            None => return bad("[ without ]"),
                        }
                        i += 1;
                    }
                    if i == start {
                        return bad("nothing between [ and ]");
                    }
                }
                out.push(']');
            }
            '{' => {
                depth += 1;
                out.push_str("(?:");
            }
            '}' if depth > 0 => {
                depth -= 1;
                out.push(')');
            }
            ',' if depth > 0 => out.push('|'),
            ch => out.push_str(&literal(ch)),
        }
        i += 1;
    }
    if depth > 0 {
        return bad("{ without }");
    }
    Ok(out)
}

/// A pair's ordered rules, compiled.
#[derive(Debug, Clone, Default)]
pub struct OrderedRules {
    rules: Vec<Rule>,
}

impl OrderedRules {
    /// Rules that can't be used are left out, as in the pair's other patterns; [`check_rule`] says
    /// which those are before they are saved.
    pub fn new<S: AsRef<str>>(rules: &[S]) -> OrderedRules {
        OrderedRules {
            rules: rules
                .iter()
                .filter_map(|r| Rule::parse(r.as_ref()).ok())
                .collect(),
        }
    }

    /// The rule that leaves `rel` out, as written; `None` when it stays.
    pub fn rejects(&self, rel: &str, is_dir: bool) -> Option<&str> {
        if self.rules.is_empty() {
            return None;
        }
        let rel: String = rel.nfc().collect();
        let at = self.rules.iter().position(|r| r.regex.is_match(&rel))?;
        let rule = &self.rules[at];
        if rule.keep || (is_dir && self.rules[..at].iter().any(|r| r.may_keep_inside(&rel))) {
            return None;
        }
        Some(&rule.text)
    }
}

/// Whether `rule` can be used.
pub fn check_rule(rule: &str) -> Result<(), BadRule> {
    Rule::parse(rule).map(|_| ())
}
