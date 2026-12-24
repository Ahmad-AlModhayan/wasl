//! File-system side of the engine: local file access, scanning, hashing, atomic installs and the
//! recycle bin (SRS FR-C1, FR-F5, FR-N10).
//!
//! Everything goes through the [`LocalFs`] trait so the engine never touches a path it built
//! itself: [`StdFs`] serves desktop and Android's All files access, and Android implements the trait
//! over the Storage Access Framework. Every relative path is checked by [`check_rel`] first.
//!
//! Name mapping is pure, so it lives in `wasl-core` (the planner needs it); it is re-exported here.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod hash;
mod local;
mod scan;
mod std_fs;

pub use hash::{ContentHash, hash_reader};
pub use local::{
    FsEntry, LocalFs, ReadablePath, UnsafePath, check_rel, check_rel_on, is_internal_name, is_unsafe_path,
    unsafe_path_why,
};
pub use scan::{ScanOutcome, scan, scan_under};
pub use std_fs::StdFs;
pub use wasl_core::names;

/// Suffix of a download in progress, next to its target. Never synced, never listed.
pub const PART_SUFFIX: &str = ".wasl-part";

/// Suffix of the encrypted copy of a download in progress from a vault.
pub const CIPHER_PART_SUFFIX: &str = ".dsv.wasl-part";

/// The name of a file of Wasl's own: `name`, then `ending`. Where a disk may refuse one that long, a
/// cut `name` with a hash of the whole one, so two long names with the same start stay apart.
pub fn own_name(name: &str, ending: &str) -> String {
    let room = names::MAX_NAME_BYTES.saturating_sub(ending.len());
    if name.len() <= room {
        return format!("{name}{ending}");
    }
    let hash = blake3::hash(name.as_bytes()).to_hex();
    let hash = &hash[..16];
    let mut cut = room.saturating_sub(hash.len() + 1);
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}.{hash}{ending}", &name[..cut])
}
