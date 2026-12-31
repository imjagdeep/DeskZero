//! The mover: executes a plan safely.
//!
//! Guarantees:
//! - never deletes anything (replace quarantines the old file instead)
//! - retries locked files with backoff before giving up
//! - falls back to copy+remove across volumes (rename can't span drives)
//! - records everything it did into history (including per-item failures)
//! - `NeedsDecision` ops never execute here; the caller resolves them first

use crate::fsutil::{already_there, free_target, occupied};
use crate::history::{self, FailedItem, HistoryEntry, HistoryItem, HistoryKind};
use crate::types::{PlanStatus, PlannedOp};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ExecuteResult {
    pub entry: HistoryEntry,
    /// Ops that were skipped at execute time (e.g. unresolved NeedsDecision).
    pub skipped: Vec<PlannedOp>,
}

#[derive(Debug, Clone)]
pub enum AskResolution {
    /// Execute-time behaviour for ops still marked NeedsDecision.
    Skip,
}

/// Execute a plan, recording the outcome in `history_path`.
/// `op_counter` feeds history id generation; pass a shared counter.
pub fn execute(
    plan: &[PlannedOp],
    history_path: &Path,
    quarantine_dir: &Path,
    op_counter: &mut u64,
    ask: AskResolution,
) -> io::Result<ExecuteResult> {
    execute_labeled(plan, history_path, quarantine_dir, op_counter, ask, None)
}

/// `execute` for the file browser: the batch is recorded with a label
/// ("Moved") so History shows what the user did, not "Organized".
pub fn execute_labeled(
    plan: &[PlannedOp],
    history_path: &Path,
    quarantine_dir: &Path,
    op_counter: &mut u64,
    ask: AskResolution,
    label: Option<&str>,
) -> io::Result<ExecuteResult> {
    let mut items: Vec<HistoryItem> = Vec::new();
    let mut quarantined: Vec<HistoryItem> = Vec::new();
    let mut failed: Vec<FailedItem> = Vec::new();
    let mut skipped: Vec<PlannedOp> = Vec::new();

    for op in plan {
        match &op.status {
            PlanStatus::Move { replace } => match move_one(op, *replace, quarantine_dir) {
                Ok(stash) => {
                    items.push(HistoryItem {
                        src: op.src.clone(),
                        dst: op.dst.clone(),
                    });
                    if let Some(stash) = stash {
                        quarantined.push(HistoryItem {
                            src: op.dst.clone(),
                            dst: stash,
                        });
                    }
                }
                Err(e) => {
                    tracing::warn!("move failed {}: {e}", op.src.display());
                    failed.push(FailedItem {
                        src: op.src.clone(),
                        error: e.to_string(),
                    });
                }
            },
            PlanStatus::Noop => {}
            PlanStatus::Skip { .. } => skipped.push(op.clone()),
            PlanStatus::NeedsDecision => match ask {
                AskResolution::Skip => skipped.push(op.clone()),
            },
        }
    }

    *op_counter += 1;
    let entry = HistoryEntry {
        id: history::new_op_id(*op_counter),
        ts: chrono::Utc::now(),
        kind: HistoryKind::Move,
        items,
        quarantined,
        failed,
        label: label.map(String::from),
    };
    if !entry.items.is_empty() || !entry.failed.is_empty() {
        history::append(history_path, &entry)?;
    }
    Ok(ExecuteResult { entry, skipped })
}

/// Reverse the successful items of a history entry, recording an undo entry.
/// Items unwind in reverse order; quarantined (replaced) files are restored
/// to their original destination after the incoming file is moved back.
pub fn undo(
    entry: &HistoryEntry,
    history_path: &Path,
    op_counter: &mut u64,
) -> io::Result<HistoryEntry> {
    undo_with_cleanup(entry, history_path, op_counter, &[])
}

/// Undo, then remove folders the batch left empty (e.g. `Images/2026/10`).
/// Walks up from each moved-out file's folder, removing only empty folders,
/// and never removes a folder in `protect` (DeskZero, watch folders) or
/// any folder that contains the restored file.
pub fn undo_with_cleanup(
    entry: &HistoryEntry,
    history_path: &Path,
    op_counter: &mut u64,
    protect: &[PathBuf],
) -> io::Result<HistoryEntry> {
    let mut restored: Vec<HistoryItem> = Vec::new();
    let mut failed: Vec<FailedItem> = Vec::new();

    for item in entry.items.iter().rev() {
        // dst may not exist (user moved it away since); that's a soft failure.
        match move_raw(&item.dst, &item.src) {
            Ok(()) => restored.push(HistoryItem {
                src: item.dst.clone(),
                dst: item.src.clone(),
            }),
            Err(e) => failed.push(FailedItem {
                src: item.dst.clone(),
                error: format!("undo failed: {e}"),
            }),
        }
    }
    // Put back whatever Replace parked in quarantine.
    for item in entry.quarantined.iter().rev() {
        match move_raw(&item.dst, &item.src) {
            Ok(()) => restored.push(HistoryItem {
                src: item.dst.clone(),
                dst: item.src.clone(),
            }),
            Err(e) => failed.push(FailedItem {
                src: item.dst.clone(),
                error: format!("quarantine restore failed: {e}"),
            }),
        }
    }

    if !protect.is_empty() {
        for item in &restored {
            // item.src is where the file was (now empty spot), item.dst where it is again.
            remove_empty_parents(&item.src, &item.dst, protect);
        }
    }

    *op_counter += 1;
    let undo_entry = HistoryEntry {
        id: history::new_op_id(*op_counter),
        ts: chrono::Utc::now(),
        kind: HistoryKind::Undo,
        items: restored,
        quarantined: Vec::new(),
        failed,
        label: None,
    };
    history::append(history_path, &undo_entry)?;
    Ok(undo_entry)
}

/// Move one planned op. Returns the quarantine path when a Replace parked
/// the previous destination somewhere safe.
fn move_one(op: &PlannedOp, replace: bool, quarantine_dir: &Path) -> io::Result<Option<PathBuf>> {
    if let Some(parent) = op.dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if replace && crate::fsutil::dest_exists(&op.dst)? {
        // Never destroy content: park the replaced file in the quarantine
        // area instead of deleting it. Undo moves it back.
        fs::create_dir_all(quarantine_dir)?;
        // The same two files can be replaced again later: never reuse a name.
        let stash = free_target(&quarantine_dir.join(op.quarantine_name()), &[])?;
        move_with_retry(&op.dst, &stash)?;
        if let Err(e) = move_with_retry(&op.src, &op.dst) {
            // Nothing came in: put the old file back where it was.
            if let Err(back) = move_raw(&stash, &op.dst) {
                return Err(io::Error::new(
                    back.kind(),
                    format!("{e}; the old file is kept at {}", stash.display()),
                ));
            }
            return Err(e);
        }
        return Ok(Some(stash));
    }
    move_with_retry(&op.src, &op.dst)?;
    Ok(None)
}

impl PlannedOp {
    /// Unique file name for the quarantined copy of a replaced destination.
    fn quarantine_name(&self) -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.src.hash(&mut h);
        self.dst.hash(&mut h);
        format!(
            "{:016x}_{}",
            h.finish(),
            self.src
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        )
    }
}

/// Move with locked-file retry (Windows): 250 ms, 500 ms, 1 s, 2 s.
fn move_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
    let delays = [250u64, 500, 1000, 2000, 4000];
    let mut last_err: Option<io::Error> = None;
    for (attempt, ms) in delays.iter().enumerate() {
        match move_raw(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if is_transient(&e) && attempt < delays.len() - 1 => {
                tracing::debug!("locked, retrying in {ms} ms: {}", src.display());
                sleep(Duration::from_millis(*ms));
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.expect("retry loop returned without result"))
}

/// Errors that pass by themselves: another program has the file open, which
/// only Windows refuses. A missing file or a folder without permission stays
/// that way, so waiting would only hold everything up.
fn is_transient(e: &io::Error) -> bool {
    #[cfg(windows)]
    {
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const ERROR_CLOUD_FILE_NOT_SUPPORTED: i32 = 395;
        matches!(
            e.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_CLOUD_FILE_NOT_SUPPORTED)
        )
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

/// Rename, falling back to copy+remove for cross-volume moves. Never
/// replaces a file that is already at `dst` (a plain rename would).
fn move_raw(src: &Path, dst: &Path) -> io::Result<()> {
    if occupied(src, dst) {
        return Err(already_there(dst));
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // EXDEV (unix) / "cannot move across volumes" (Windows): copy.
            if is_cross_volume(&rename_err) {
                copy_remove(src, dst)
            } else {
                Err(rename_err)
            }
        }
    }
}

fn remove_empty_parents(vacated: &Path, restored_to: &Path, protect: &[PathBuf]) {
    let mut dir = vacated.parent();
    for _ in 0..4 {
        let Some(d) = dir else { return };
        let protected =
            protect.iter().any(|p| crate::fsutil::paths_equal(p, d)) || restored_to.starts_with(d);
        // remove_dir only succeeds on an empty folder: never deletes content.
        if protected || fs::remove_dir(d).is_err() {
            return;
        }
        dir = d.parent();
    }
}

fn is_cross_volume(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(EXDEV)
    }
    #[cfg(windows)]
    {
        // ERROR_NOT_SAME_DEVICE = 17
        e.raw_os_error() == Some(17)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = e;
        false
    }
}

#[cfg(unix)]
const EXDEV: i32 = 18;

fn copy_remove(src: &Path, dst: &Path) -> io::Result<()> {
    if src.is_dir() {
        // Not something to do halfway: a folder is copied by the user, then
        // the original deleted once the copy is there.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a folder can't be moved to another drive; copy it there, then delete this one",
        ));
    }
    let modified = fs::metadata(src).and_then(|m| m.modified());
    let moved = fs::copy(src, dst).and_then(|_| {
        // A copy is dated today; sorting by date needs the real one.
        let dated = modified.and_then(|t| {
            fs::File::options()
                .write(true)
                .open(dst)
                .and_then(|f| f.set_modified(t))
        });
        if let Err(e) = dated {
            tracing::debug!("kept today's date on {}: {e}", dst.display());
        }
        fs::remove_file(src)
    });
    if moved.is_err() {
        // The original is still there: don't leave half a file or a second one.
        if let Err(e) = fs::remove_file(dst) {
            tracing::debug!("no partial copy to remove at {}: {e}", dst.display());
        }
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::plan_inputs;
    use crate::types::{PlanMode, Settings};

    fn settings_with_super(sf: &Path) -> Settings {
        Settings {
            organize_root: Some(sf.to_path_buf()),
            ..Settings::default()
        }
    }

    #[test]
    fn execute_moves_and_records_history() {
        let tmp = tempfile::tempdir().unwrap();
        let sf = tmp.path().join("DeskZero");
        fs::create_dir_all(&sf).unwrap();
        let pdf = tmp.path().join("report.pdf");
        fs::write(&pdf, b"data").unwrap();

        let settings = settings_with_super(&sf);
        let plan = plan_inputs(
            std::slice::from_ref(&pdf),
            &[],
            &settings,
            PlanMode::OrganizeRoot,
        );
        let mut counter = 0u64;
        let result = execute(
            &plan,
            &tmp.path().join("history.jsonl"),
            &tmp.path().join("quarantine"),
            &mut counter,
            AskResolution::Skip,
        )
        .unwrap();

        assert!(sf.join("Documents").join("report.pdf").exists());
        assert!(!pdf.exists());
        assert_eq!(result.entry.items.len(), 1);
        assert!(result.entry.failed.is_empty());

        // History on disk round-trips.
        let entries = history::read(&tmp.path().join("history.jsonl"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, HistoryKind::Move);
    }

    #[test]
    fn undo_restores_original_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let sf = tmp.path().join("DeskZero");
        fs::create_dir_all(&sf).unwrap();
        let pdf = tmp.path().join("report.pdf");
        fs::write(&pdf, b"data").unwrap();
        let jpg = tmp.path().join("photo.jpg");
        fs::write(&jpg, b"img").unwrap();

        let settings = settings_with_super(&sf);
        let inputs = vec![pdf.clone(), jpg.clone()];
        let plan = plan_inputs(&inputs, &[], &settings, PlanMode::OrganizeRoot);
        let mut counter = 0u64;
        let hist = tmp.path().join("history.jsonl");
        let result = execute(
            &plan,
            &hist,
            &tmp.path().join("quarantine"),
            &mut counter,
            AskResolution::Skip,
        )
        .unwrap();

        let undo_entry = undo(&result.entry, &hist, &mut counter).unwrap();
        assert!(pdf.exists());
        assert!(jpg.exists());
        assert!(!sf.join("Documents").join("report.pdf").exists());
        assert_eq!(undo_entry.items.len(), 2);
        assert_eq!(undo_entry.kind, HistoryKind::Undo);
    }

    #[test]
    fn replace_quarantines_instead_of_deleting() {
        let tmp = tempfile::tempdir().unwrap();
        let sf = tmp.path().join("DeskZero");
        let docs = sf.join("Documents");
        fs::create_dir_all(&docs).unwrap();
        let existing = docs.join("report.pdf");
        fs::write(&existing, b"OLD").unwrap();
        let incoming = tmp.path().join("report.pdf");
        fs::write(&incoming, b"NEW").unwrap();

        let settings = Settings {
            conflict_policy: crate::types::ConflictPolicy::Replace,
            ..settings_with_super(&sf)
        };
        let plan = plan_inputs(
            std::slice::from_ref(&incoming),
            &[],
            &settings,
            PlanMode::OrganizeRoot,
        );
        assert!(matches!(plan[0].status, PlanStatus::Move { replace: true }));

        let mut counter = 0u64;
        let quarantine = tmp.path().join("quarantine");
        let result = execute(
            &plan,
            &tmp.path().join("history.jsonl"),
            &quarantine,
            &mut counter,
            AskResolution::Skip,
        )
        .unwrap();

        assert_eq!(fs::read(&existing).unwrap(), b"NEW");
        assert!(!incoming.exists());
        // The old content survives in quarantine.
        let stashed: Vec<_> = fs::read_dir(&quarantine).unwrap().flatten().collect();
        assert_eq!(stashed.len(), 1);
        assert_eq!(fs::read(stashed[0].path()).unwrap(), b"OLD");
        assert!(result.entry.failed.is_empty());
    }

    #[test]
    fn unresolved_asks_are_skipped_not_moved() {
        let tmp = tempfile::tempdir().unwrap();
        let sf = tmp.path().join("DeskZero");
        let docs = sf.join("Documents");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("a.pdf"), b"old").unwrap();
        let incoming = tmp.path().join("a.pdf");
        fs::write(&incoming, b"new").unwrap();

        let settings = Settings {
            conflict_policy: crate::types::ConflictPolicy::Ask,
            ..settings_with_super(&sf)
        };
        let plan = plan_inputs(
            std::slice::from_ref(&incoming),
            &[],
            &settings,
            PlanMode::OrganizeRoot,
        );
        let mut counter = 0u64;
        let result = execute(
            &plan,
            &tmp.path().join("history.jsonl"),
            &tmp.path().join("q"),
            &mut counter,
            AskResolution::Skip,
        )
        .unwrap();

        assert!(incoming.exists(), "asked file must stay put");
        assert_eq!(result.skipped.len(), 1);
        assert!(result.entry.items.is_empty());
    }

    fn planned(src: &Path, dst: &Path, replace: bool) -> PlannedOp {
        PlannedOp {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            status: PlanStatus::Move { replace },
            rule_id: None,
            rule_name: None,
            size_bytes: 1,
        }
    }

    #[test]
    fn a_file_that_appeared_after_planning_is_not_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        let dst = tmp.path().join("b.txt");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"mine").unwrap();
        let err = move_one(&planned(&src, &dst, false), false, tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dst).unwrap(), b"mine");
        assert_eq!(fs::read(&src).unwrap(), b"new");
    }

    #[test]
    fn undo_does_not_replace_a_newer_file_with_the_same_name() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("report.pdf");
        let dst = tmp.path().join("Documents").join("report.pdf");
        let hist = tmp.path().join("history.jsonl");
        let quarantine = tmp.path().join("q");
        fs::write(&src, b"old").unwrap();
        let mut counter = 0u64;
        let done = execute(
            &[planned(&src, &dst, false)],
            &hist,
            &quarantine,
            &mut counter,
            AskResolution::Skip,
        )
        .unwrap();
        fs::write(&src, b"downloaded again").unwrap();

        let undone = undo(&done.entry, &hist, &mut counter).unwrap();
        assert_eq!(undone.failed.len(), 1);
        assert!(undone.items.is_empty());
        assert_eq!(fs::read(&src).unwrap(), b"downloaded again");
        assert_eq!(fs::read(&dst).unwrap(), b"old");
    }

    #[test]
    fn replacing_twice_keeps_both_old_files() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        let dst = tmp.path().join("b.txt");
        let quarantine = tmp.path().join("q");
        fs::write(&dst, b"one").unwrap();
        for text in ["two", "three"] {
            fs::write(&src, text).unwrap();
            move_one(&planned(&src, &dst, true), true, &quarantine).unwrap();
        }
        let mut kept: Vec<String> = fs::read_dir(&quarantine)
            .unwrap()
            .flatten()
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        kept.sort();
        assert_eq!(kept, ["one", "two"]);
        assert_eq!(fs::read(&dst).unwrap(), b"three");
    }

    #[test]
    fn a_failed_replace_puts_the_old_file_back_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("gone.txt");
        let dst = tmp.path().join("b.txt");
        fs::write(&dst, b"mine").unwrap();
        let start = std::time::Instant::now();
        assert!(move_one(&planned(&gone, &dst, true), true, &tmp.path().join("q")).is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"mine");
        assert!(start.elapsed() < Duration::from_millis(250), "no waiting");
    }

    #[test]
    fn a_move_to_another_drive_keeps_the_date() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        let dst = tmp.path().join("b.txt");
        fs::write(&src, b"x").unwrap();
        let then = std::time::SystemTime::now() - Duration::from_secs(86_400);
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(then)
            .unwrap();
        let before = fs::metadata(&src).unwrap().modified().unwrap();
        copy_remove(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), before);
    }
}
