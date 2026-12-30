//! Safety guards that stop a plan and ask (SRS FR-F2, FR-F3).

use crate::model::{BlockKind, BlockSide};
use serde::{Deserialize, Serialize};
use wasl_proto::words::{Lang, Rendered, Values, render};

/// The percentage rule only applies to batches of at least this many files, so deleting one file
/// from a small folder doesn't stop the sync.
pub const PERCENT_FLOOR: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardConfig {
    /// Stop when a plan deletes more than `mass_delete_min_files` files or more than
    /// `mass_delete_threshold_percent` of a side.
    pub mass_delete_guard: bool,
    pub mass_delete_min_files: u32,
    pub mass_delete_threshold_percent: u32,
    /// Stop before the first sync merges two folders that both already have files.
    pub first_merge_guard: bool,
    /// The user approved this run once (from the preview or the "Needs you" prompt).
    pub approved_once: bool,
}

impl Default for GuardConfig {
    /// The defaults of SRS FR-F3: more than 20 files or more than 5%.
    fn default() -> Self {
        GuardConfig {
            mass_delete_guard: true,
            mass_delete_min_files: 20,
            mass_delete_threshold_percent: 5,
            first_merge_guard: true,
            approved_once: false,
        }
    }
}

/// File counts a plan is judged on. Folders are not counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GuardInput {
    pub baseline_files: u32,
    pub local_files: u32,
    pub remote_files: u32,
    pub delete_local_files: u32,
    pub delete_remote_files: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Block {
    pub kind: BlockKind,
    pub side: Option<BlockSide>,
    pub count: u32,
    pub percent: u32,
    pub reason: String,
}

/// Integer percentage, 0 when `total` is 0.
pub fn pct(n: u32, total: u32) -> u32 {
    if total == 0 {
        0
    } else {
        (u64::from(n) * 100 / u64::from(total)) as u32
    }
}

/// Why `block` holds a plan, from the catalogue, in English.
pub fn held(block: &Block, removes_here: u32, removes_drive: u32) -> Rendered {
    let mut count = block.count;
    let key = match (block.kind, block.side) {
        (BlockKind::Deletions, Some(BlockSide::Device)) => "plan.held_delete_device",
        (BlockKind::Deletions, Some(BlockSide::Devices)) => "plan.held_delete_devices",
        (BlockKind::Deletions, _) => "plan.held_delete_drive",
        (BlockKind::Wipe, Some(BlockSide::Device)) => "plan.held_empty_drive",
        (BlockKind::Wipe, Some(BlockSide::Devices)) => "plan.held_empty_folder_devices",
        (BlockKind::Wipe, _) => "plan.held_empty_folder",
        // A mirror's first sync removes files on one side: say how many.
        (BlockKind::FirstMerge, _) if removes_here > 0 => {
            count = removes_here;
            "plan.held_first_merge_removes_here"
        }
        (BlockKind::FirstMerge, _) if removes_drive > 0 => {
            count = removes_drive;
            "plan.held_first_merge_removes_drive"
        }
        (BlockKind::FirstMerge, _) => "plan.held_first_merge",
    };
    let values = Values::default().count(u64::from(count));
    render(key, &values, Lang::En, None, &[], &mut |_| {})
}

/// A stop between devices: the block, and its words from the catalogue in English.
pub type Stop = (Block, Rendered);

/// The guard on a scan for the other devices: `gone` of the `before` files the folder had are gone
/// from this device, `now` are left, and recording that deletes them on the others.
pub fn gone_here(cfg: &GuardConfig, before: u32, now: u32, gone: u32) -> Option<Stop> {
    let input = GuardInput {
        baseline_files: before,
        local_files: now,
        remote_files: before,
        delete_remote_files: gone,
        ..GuardInput::default()
    };
    between_devices(cfg, &input, Some(BlockSide::Devices))
}

/// The guard on what another device sends: it would delete `delete` of the `here` files on this one
/// that nobody was asked about, and leave `left` of them.
pub fn arriving(cfg: &GuardConfig, here: u32, left: u32, delete: u32) -> Option<Stop> {
    let input = GuardInput {
        baseline_files: here,
        local_files: here,
        remote_files: left,
        delete_local_files: delete,
        ..GuardInput::default()
    };
    between_devices(cfg, &input, Some(BlockSide::Device))
}

impl GuardConfig {
    /// For files a person was asked about and did not answer: they stay held, however few they are.
    pub fn still_asking(self) -> GuardConfig {
        GuardConfig {
            mass_delete_min_files: 0,
            approved_once: false,
            ..self
        }
    }
}

/// The same thresholds as for Drive, in the words for devices.
fn between_devices(cfg: &GuardConfig, input: &GuardInput, side: Option<BlockSide>) -> Option<Stop> {
    let cfg = GuardConfig {
        first_merge_guard: false,
        ..*cfg
    };
    let mut block = Block {
        side,
        ..evaluate(&cfg, input)?
    };
    let words = match (block.kind, side) {
        (BlockKind::Wipe, Some(BlockSide::Device)) => render(
            "plan.held_empty_devices",
            &Values::default(),
            Lang::En,
            None,
            &[],
            &mut |_| {},
        ),
        _ => held(&block, 0, 0),
    };
    block.reason.clone_from(&words.text);
    Some((block, words))
}

/// The guard that stops this plan, if any. Later rules take precedence, as in 1.1.4: a wipe beats
/// a mass deletion, and a device-side deletion beats a Drive-side one.
pub fn evaluate(cfg: &GuardConfig, t: &GuardInput) -> Option<Block> {
    if cfg.approved_once {
        return None;
    }
    let mut block = None;
    if cfg.mass_delete_guard {
        let exceeds = |n: u32, total: u32| {
            n > cfg.mass_delete_min_files
                || (n >= PERCENT_FLOOR
                    && total > 0
                    && u64::from(n) * 100 > u64::from(cfg.mass_delete_threshold_percent) * u64::from(total))
        };
        let remote_total = t.baseline_files.max(t.remote_files);
        let local_total = t.baseline_files.max(t.local_files);
        if exceeds(t.delete_remote_files, remote_total) {
            let (n, p) = (t.delete_remote_files, pct(t.delete_remote_files, remote_total));
            block = Some(Block {
                kind: BlockKind::Deletions,
                side: Some(BlockSide::Drive),
                count: n,
                percent: p,
                reason: format!(
                    "This sync would delete {n} files on Drive, {p}% of the folder. Drive still has every file until you decide."
                ),
            });
        }
        if exceeds(t.delete_local_files, local_total) {
            let (n, p) = (t.delete_local_files, pct(t.delete_local_files, local_total));
            block = Some(Block {
                kind: BlockKind::Deletions,
                side: Some(BlockSide::Device),
                count: n,
                percent: p,
                reason: format!(
                    "This sync would delete {n} files on this device, {p}% of the folder. This device still has every file until you decide."
                ),
            });
        }
        if t.baseline_files > 0 && t.local_files == 0 && t.delete_remote_files > 0 {
            block = Some(Block {
                kind: BlockKind::Wipe,
                side: Some(BlockSide::Drive),
                count: t.delete_remote_files,
                percent: 100,
                reason: "The folder on this device is empty but was synced before. Wasl won't empty Drive to match it."
                    .to_owned(),
            });
        }
        if t.baseline_files > 0 && t.remote_files == 0 && t.delete_local_files > 0 {
            block = Some(Block {
                kind: BlockKind::Wipe,
                side: Some(BlockSide::Device),
                count: t.delete_local_files,
                percent: 100,
                reason: "The Drive folder is empty but was synced before. Wasl won't empty this device's folder to match it."
                    .to_owned(),
            });
        }
    }
    if block.is_none()
        && cfg.first_merge_guard
        && t.baseline_files == 0
        && t.local_files > 0
        && t.remote_files > 0
    {
        block = Some(Block {
            kind: BlockKind::FirstMerge,
            side: None,
            count: 0,
            percent: 0,
            reason: first_merge_reason(t),
        });
    }
    block
}

/// What a first sync of two folders that both have files does. Two-way and one-way methods delete
/// nothing; a mirror makes one side match the other, and says how many files that removes.
fn first_merge_reason(t: &GuardInput) -> String {
    let mut s = format!(
        "The first sync merges two folders that both have files: {} on this device and {} on Drive.",
        t.local_files, t.remote_files
    );
    match (t.delete_local_files, t.delete_remote_files) {
        (0, 0) => s.push_str(" Nothing is deleted."),
        (here, drive) => {
            if here > 0 {
                s.push_str(&format!(
                    " {here} files only on this device go to its recycle bin, so it matches Drive."
                ));
            }
            if drive > 0 {
                s.push_str(&format!(
                    " {drive} files only on Drive go to Drive's bin, so it matches this device."
                ));
            }
        }
    }
    s
}

#[cfg(test)]
mod held_tests {
    use super::*;

    /// A mirror's first sync removes files on one side, so its reason says how many.
    #[test]
    fn a_held_first_sync_counts_what_a_mirror_would_remove() {
        let block = Block {
            kind: BlockKind::FirstMerge,
            side: None,
            count: 0,
            percent: 0,
            reason: String::new(),
        };
        for (here, drive, key, count) in [
            (0, 0, "plan.held_first_merge", 0),
            (3, 0, "plan.held_first_merge_removes_here", 3),
            (0, 2, "plan.held_first_merge_removes_drive", 2),
        ] {
            let held = held(&block, here, drive);
            assert_eq!((key, Some(count)), (held.key.as_str(), held.values.count));
        }
    }
}
