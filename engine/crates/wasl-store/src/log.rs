//! A small rotating log, so a reported failure has something to go on. Only fixed words, numbers
//! and a tag made from a folder's id can be written: [`Value`] has no way to hold a file name, a
//! file's content, an address or a token. Nothing is uploaded; the person copies it themselves.
//!
//! A log that can't be written is left unwritten: logging never fails anything else.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// The log in use; the older ones are `wasl.1.log` (newest) to `wasl.3.log`.
const CURRENT: &str = "wasl.log";
const OLD: usize = 3;
const MAX_BYTES: u64 = 512 * 1024;
/// One line at a time in the whole process: two handles on one folder rotate it once.
static WRITING: Mutex<()> = Mutex::new(());

/// What a field of a log line can hold.
#[derive(Debug, Clone, Copy)]
pub enum Value {
    Word(&'static str),
    Num(u64),
    /// A folder or a device, by a number made from its id: the same one reads the same on every line.
    Tag(u32),
}

impl Value {
    /// The tag for the folder with this pair id.
    pub fn folder(pair_id: &str) -> Value {
        // The id itself is chosen by whoever made the folder, so it isn't written.
        Value::Tag(tag(pair_id))
    }

    /// The tag for the device with this id, which isn't written either.
    pub fn device(id: &str) -> Value {
        Value::Tag(tag(id))
    }
}

/// FNV-1a.
fn tag(id: &str) -> u32 {
    id.bytes()
        .fold(0x811c_9dc5, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Word(w) => f.write_str(w),
            Value::Num(n) => write!(f, "{n}"),
            Value::Tag(n) => write!(f, "{n:08x}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Log {
    dir: Arc<PathBuf>,
    max_bytes: u64,
}

impl Log {
    /// The log kept in `dir`, which is made at the first line.
    pub fn in_dir(dir: impl Into<PathBuf>) -> Log {
        Log {
            dir: Arc::new(dir.into()),
            max_bytes: MAX_BYTES,
        }
    }

    /// Writes one line: when, what happened, then its fields.
    pub fn event(&self, what: &'static str, fields: &[(&'static str, Value)]) {
        let mut line = format!("{} {what}", stamp(now_ms()));
        for (key, value) in fields {
            line.push_str(&format!(" {key}={value}"));
        }
        line.push('\n');
        self.write(&line);
    }

    /// The first line of a run of the program: what runs, and on what.
    pub fn started(&self, program: &'static str) {
        self.event(
            "start",
            &[
                ("program", Value::Word(program)),
                ("version", Value::Word(env!("CARGO_PKG_VERSION"))),
                ("os", Value::Word(std::env::consts::OS)),
                ("arch", Value::Word(std::env::consts::ARCH)),
            ],
        );
    }

    /// Records panics from now on, by the source file's own name and line. The message is left
    /// out: it can quote a path.
    pub fn record_panics(&self) {
        let log = self.clone();
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(at) = info.location() {
                log.panicked(at.file(), at.line());
            }
            before(info);
        }));
    }

    fn panicked(&self, file: &str, line: u32) {
        // Only the last part, and only if it looks like one of the source files: the whole path
        // names the folder the program was built in.
        let name = file.rsplit(['/', '\\']).next().unwrap_or_default();
        let plain = name.ends_with(".rs")
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.".contains(c));
        let name = if plain { name } else { "unknown" };
        self.write(&format!("{} panic file={name} line={line}\n", stamp(now_ms())));
    }

    fn write(&self, line: &str) {
        // A panic while writing must not take later lines with it.
        let _one = WRITING.lock().unwrap_or_else(|p| p.into_inner());
        let dir = &*self.dir;
        if fs::create_dir_all(dir).is_err() {
            return;
        }
        let path = dir.join(CURRENT);
        let size = fs::metadata(&path).map_or(0, |m| m.len());
        // A log that can't be moved aside grows for a while, then takes no more.
        if size > 0 && size + line.len() as u64 > self.max_bytes && !rotate(dir) && size > self.max_bytes * 2
        {
            return;
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// The newest lines, oldest first, in at most `max` bytes of whole lines.
    pub fn tail(&self, max: usize) -> String {
        let _one = WRITING.lock().unwrap_or_else(|p| p.into_inner());
        let dir = &*self.dir;
        let mut text = String::new();
        for n in (0..=OLD).rev() {
            text.push_str(&fs::read_to_string(dir.join(file_name(n))).unwrap_or_default());
        }
        if text.len() <= max {
            return text;
        }
        let mut from = text.len() - max;
        while !text.is_char_boundary(from) {
            from += 1;
        }
        let rest = &text[from..];
        // Unless the cut fell between two lines, the first one left is half of one.
        if text.as_bytes()[from - 1] == b'\n' {
            rest.to_owned()
        } else {
            rest.split_once('\n').map_or("", |(_, whole)| whole).to_owned()
        }
    }
}

fn file_name(n: usize) -> String {
    match n {
        0 => CURRENT.to_owned(),
        n => format!("wasl.{n}.log"),
    }
}

/// Moves each file one older. The current one goes aside first: when something holds it, the older
/// ones stay as they are rather than being dropped one by one.
fn rotate(dir: &Path) -> bool {
    let aside = dir.join("wasl.rotating");
    if fs::rename(dir.join(CURRENT), &aside).is_err() {
        return false;
    }
    for n in (1..OLD).rev() {
        let _ = fs::rename(dir.join(file_name(n)), dir.join(file_name(n + 1)));
    }
    if fs::rename(&aside, dir.join(file_name(1))).is_ok() {
        return true;
    }
    // Back where it is read from, rather than left aside and written over next time.
    let _ = fs::rename(&aside, dir.join(CURRENT));
    false
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A UTC time as `2026-01-31T23:59:59Z`.
pub fn stamp(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, day) = (secs / 86_400, secs % 86_400);
    // Days since 1970 to a calendar date, counting years from 1 March so a leap day ends one.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        day / 3600,
        day % 3600 / 60,
        day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_as_utc_dates() {
        assert_eq!("1970-01-01T00:00:00Z", stamp(0));
        assert_eq!("2000-02-29T23:59:59Z", stamp(951_868_799_000));
        assert_eq!("2026-12-23T00:00:00Z", stamp(1_797_984_000_000));
    }

    #[test]
    fn the_log_rotates_and_keeps_only_a_few_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Log::in_dir(dir.path().join("logs"));
        log.max_bytes = 200;
        for n in 0..100 {
            log.event("tick", &[("n", Value::Num(n))]);
        }
        let mut names: Vec<String> = fs::read_dir(dir.path().join("logs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(vec!["wasl.1.log", "wasl.2.log", "wasl.3.log", "wasl.log"], names);
        for name in &names {
            assert!(fs::metadata(dir.path().join("logs").join(name)).unwrap().len() <= 200);
        }
        // Oldest first, ending with the last line written.
        let ns: Vec<u64> = log
            .tail(usize::MAX)
            .lines()
            .map(|l| l.rsplit_once("n=").unwrap().1.parse().unwrap())
            .collect();
        assert_eq!(Some(&99), ns.last());
        assert!(ns.windows(2).all(|w| w[1] == w[0] + 1), "{ns:?}");
    }

    #[test]
    fn a_log_that_cannot_be_moved_aside_keeps_the_older_ones_and_stops_growing() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Log::in_dir(dir.path());
        log.max_bytes = 200;
        fs::write(dir.path().join("wasl.3.log"), "oldest\n").unwrap();
        // A folder in the way of the name the current file is moved to.
        fs::create_dir(dir.path().join("wasl.rotating")).unwrap();
        fs::write(dir.path().join("wasl.rotating").join("x"), "x").unwrap();
        for n in 0..100 {
            log.event("tick", &[("n", Value::Num(n))]);
        }
        assert_eq!(
            "oldest\n",
            fs::read_to_string(dir.path().join("wasl.3.log")).unwrap()
        );
        assert!(fs::metadata(dir.path().join(CURRENT)).unwrap().len() < 600);
    }

    #[test]
    fn a_tail_keeps_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::in_dir(dir.path());
        log.event("first", &[]);
        log.event("second", &[]);
        let all = log.tail(usize::MAX);
        let last = all.lines().last().unwrap();
        assert_eq!(format!("{last}\n"), log.tail(last.len() + 1));
        assert_eq!(format!("{last}\n"), log.tail(last.len() + 5));
        assert_eq!("", log.tail(3));
    }

    #[test]
    fn a_panic_is_recorded_without_the_folder_it_was_built_in() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::in_dir(dir.path());
        log.panicked("C:\\Users\\planted\\wasl\\src\\engine.rs", 7);
        log.panicked("/home/planted", 8);
        let text = log.tail(usize::MAX);
        assert!(text.contains("panic file=engine.rs line=7"), "{text}");
        assert!(text.contains("panic file=unknown line=8"), "{text}");
        assert!(!text.contains("planted"), "{text}");
    }
}
