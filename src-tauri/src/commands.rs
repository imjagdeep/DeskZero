//! Tauri commands: thin adapters over sf-engine. Anything that walks the
//! disk or needs the app state runs on a blocking thread: a big organize
//! holds that lock for a while, and the window must not freeze meanwhile.

use crate::organizer::{self, RunSummary, Status};
use crate::state::{AppState, Attention, Inner};
use serde::Serialize;
use sf_engine::history::FailedItem;
use sf_engine::types::{PlanMode, PlannedOp, Rule, Settings};
use sf_engine::{HistoryEntry, HistoryKind};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_opener::OpenerExt;

type CmdResult<T> = Result<T, String>;

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> CmdResult<T> + Send + 'static,
) -> CmdResult<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("background task failed: {e}"))?
}

/// `blocking` for work on the app state.
async fn with_state<T: Send + 'static>(
    app: &AppHandle,
    f: impl FnOnce(&mut Inner) -> CmdResult<T> + Send + 'static,
) -> CmdResult<T> {
    let app = app.clone();
    blocking(move || {
        let state = app.state::<AppState>();
        let mut g = state.lock();
        f(&mut g)
    })
    .await
}

// ---------- config ----------

#[derive(Serialize)]
pub struct ConfigDto {
    settings: Settings,
    rules: Vec<Rule>,
    data_dir: PathBuf,
    suggested_organize_root: Option<PathBuf>,
}

#[tauri::command]
pub async fn get_config(app: AppHandle) -> CmdResult<ConfigDto> {
    let suggested_organize_root = app.path().home_dir().ok().map(|h| h.join("DeskZero"));
    with_state(&app, move |g| {
        Ok(ConfigDto {
            settings: g.cfg.settings.clone(),
            rules: g.cfg.rules.clone(),
            data_dir: g.cfg.data_dir.clone(),
            suggested_organize_root,
        })
    })
    .await
}

#[tauri::command]
pub async fn save_settings(app: AppHandle, settings: Settings) -> CmdResult<()> {
    blocking(move || apply_settings(&app, settings)).await
}

fn apply_settings(app: &AppHandle, settings: Settings) -> CmdResult<()> {
    let state = app.state::<AppState>();
    validate_settings(&settings)?;
    if let Some(sf) = &settings.organize_root {
        std::fs::create_dir_all(sf).map_err(|e| format!("cannot create {}: {e}", sf.display()))?;
    }
    apply_autostart(app, settings.start_with_system)?;
    let (menu_was, roots_were, keys_were) = {
        let g = state.lock();
        (
            g.cfg.settings.context_menu,
            g.cfg.settings.search_roots.clone(),
            (
                g.cfg.settings.search_shortcut.clone(),
                g.cfg.settings.organize_shortcut.clone(),
            ),
        )
    };
    apply_shortcuts(app, &keys_were, &settings)?;
    if menu_was != settings.context_menu {
        crate::shell::set_context_menu(settings.context_menu)?;
    }
    let roots_changed = roots_were != settings.search_roots;
    {
        let mut g = state.lock();
        g.cfg.settings = settings;
        g.cfg
            .save_settings()
            .map_err(|e| format!("could not save settings: {e}"))?;
        organizer::scan_organize_root(&mut g);
    }
    organizer::restart_watcher(app);
    if roots_changed {
        crate::finder::rebuild(app);
    }
    let _ = app.emit("pending-changed", ());
    Ok(())
}

/// Re-register a shortcut the user changed (refused if the keys are taken
/// or not a usable combination; the old one then stays).
fn apply_shortcuts(
    app: &AppHandle,
    before: &(Option<String>, Option<String>),
    s: &Settings,
) -> CmdResult<()> {
    use crate::keys::{self, Action};
    let k = app.state::<keys::Keys>();
    if before.0 != s.search_shortcut {
        let sc = keys::parse(s.search_shortcut.as_deref(), keys::DEFAULT_SEARCH)?;
        keys::set(app, &k, Action::Search, sc)?;
    }
    if before.1 != s.organize_shortcut {
        let sc = keys::parse(s.organize_shortcut.as_deref(), keys::DEFAULT_ORGANIZE)?;
        keys::set(app, &k, Action::Organize, sc)?;
    }
    Ok(())
}

/// Register or remove the login item to match the setting.
fn apply_autostart(app: &AppHandle, wanted: bool) -> CmdResult<()> {
    let launcher = app.autolaunch();
    let current = launcher.is_enabled().unwrap_or(false);
    if wanted == current {
        return Ok(());
    }
    let result = if wanted {
        launcher.enable()
    } else {
        launcher.disable()
    };
    result.map_err(|e| format!("could not change start with system: {e}"))
}

/// Guards from the spec: absolute paths only, and your DeskZero and
/// watch folders must not contain one another.
fn validate_settings(s: &Settings) -> CmdResult<()> {
    let mut all: Vec<&PathBuf> = s.watch_folders.iter().map(|w| &w.path).collect();
    if let Some(sf) = &s.organize_root {
        all.push(sf);
    }
    if let Some(start) = &s.start_folder {
        if !start.is_absolute() {
            return Err(format!("{} is not a full path", start.display()));
        }
    }
    for p in &all {
        if !p.is_absolute() {
            return Err(format!("{} is not a full path", p.display()));
        }
    }
    for (i, a) in all.iter().enumerate() {
        for b in all.iter().skip(i + 1) {
            if a.starts_with(b) || b.starts_with(a) {
                return Err(format!(
                    "{} and {} overlap; folders can't be inside each other",
                    a.display(),
                    b.display()
                ));
            }
        }
    }
    Ok(())
}

/// A rule must have a name and conditions, and a relative destination must
/// stay inside your DeskZero (no `..`, no drive or root prefix).
fn validate_rule(r: &Rule) -> CmdResult<()> {
    if r.name.trim().is_empty() {
        return Err("every rule needs a name".into());
    }
    if r.conditions.is_empty() {
        return Err(format!("rule \"{}\" has no conditions", r.name));
    }
    if let sf_engine::types::Destination::Custom { path } = &r.destination {
        if path.as_os_str().is_empty() {
            return Err(format!("rule \"{}\" has no destination folder", r.name));
        }
        if !path.is_absolute() {
            let escapes = path.components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            });
            if escapes {
                return Err(format!(
                    "rule \"{}\": a relative destination must stay inside your DeskZero",
                    r.name
                ));
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn save_rules(app: AppHandle, rules: Vec<Rule>) -> CmdResult<()> {
    let mut seen = HashSet::new();
    for r in &rules {
        validate_rule(r)?;
        if !seen.insert(r.id.clone()) {
            return Err(format!("duplicate rule id {}", r.id));
        }
    }
    with_state(&app, move |g| {
        g.cfg.rules = rules;
        g.cfg
            .save_rules()
            .map_err(|e| format!("could not save rules: {e}"))
    })
    .await?;
    let _ = app.emit("pending-changed", ());
    Ok(())
}

// ---------- organize ----------

#[tauri::command]
pub async fn get_status(app: AppHandle) -> CmdResult<Status> {
    with_state(&app, |g| Ok(organizer::status(g))).await
}

/// Plan dropped paths (from anywhere) into your DeskZero. No moves.
#[tauri::command]
pub async fn plan_paths(app: AppHandle, paths: Vec<PathBuf>) -> CmdResult<Vec<PlannedOp>> {
    with_state(&app, move |g| {
        if g.cfg.settings.organize_root.is_none() {
            return Err("choose a DeskZero in Settings first".into());
        }
        Ok(sf_engine::plan_inputs(
            &paths,
            &g.cfg.rules,
            &g.cfg.settings,
            PlanMode::OrganizeRoot,
        ))
    })
    .await
}

/// Preview every loose file already in a watch folder. No moves.
#[tauri::command]
pub async fn plan_watch_folder(app: AppHandle, path: PathBuf) -> CmdResult<Vec<PlannedOp>> {
    with_state(&app, move |g| organizer::plan_watch_folder(g, &path)).await
}

#[tauri::command]
pub async fn pending_plan(app: AppHandle) -> CmdResult<Vec<PlannedOp>> {
    with_state(&app, |g| Ok(organizer::pending_plan(g))).await
}

/// Execute exactly the plan the user previewed.
#[tauri::command]
pub async fn execute_plan(app: AppHandle, plan: Vec<PlannedOp>) -> CmdResult<RunSummary> {
    let app2 = app.clone();
    let summary = blocking(move || {
        let state = app2.state::<AppState>();
        let mut g = state.lock();
        Ok(organizer::run_plan(&mut g, &plan))
    })
    .await?;
    let _ = app.emit("pending-changed", ());
    let _ = app.emit("history-changed", ());
    organizer::emit_status(&app);
    Ok(summary)
}

#[tauri::command]
pub async fn set_paused(app: AppHandle, paused: bool) -> CmdResult<()> {
    blocking(move || apply_paused(&app, |_| paused)).await
}

/// Pause or resume; `next` gets whether it's paused now.
pub fn apply_paused(app: &AppHandle, next: impl FnOnce(bool) -> bool) -> CmdResult<()> {
    {
        let state = app.state::<AppState>();
        let mut g = state.lock();
        g.cfg.settings.paused = next(g.cfg.settings.paused);
        g.cfg
            .save_settings()
            .map_err(|e| format!("could not save settings: {e}"))?;
    }
    organizer::restart_watcher(app);
    Ok(())
}

#[tauri::command]
pub async fn get_attention(app: AppHandle) -> CmdResult<Vec<Attention>> {
    with_state(&app, |g| Ok(g.attention.clone())).await
}

#[tauri::command]
pub async fn clear_attention(app: AppHandle) -> CmdResult<()> {
    blocking(move || {
        app.state::<AppState>().lock().attention.clear();
        organizer::emit_status(&app);
        Ok(())
    })
    .await
}

// ---------- history ----------

#[derive(Serialize)]
pub struct HistoryDto {
    #[serde(flatten)]
    entry: HistoryEntry,
    /// Everything in it was put back by a later undo.
    undone: bool,
}

#[tauri::command]
pub async fn get_history(app: AppHandle) -> CmdResult<Vec<HistoryDto>> {
    with_state(&app, |g| {
        let entries = sf_engine::history::read(&g.cfg.history_path());
        let undone = sf_engine::history::undone(&entries);
        Ok(entries
            .into_iter()
            .zip(undone)
            .map(|(entry, undone)| HistoryDto { entry, undone })
            .collect())
    })
    .await
}

#[tauri::command]
pub async fn undo_batch(app: AppHandle, id: String) -> CmdResult<RunSummary> {
    let app2 = app.clone();
    let summary = blocking(move || {
        let state = app2.state::<AppState>();
        let mut g = state.lock();
        let hist = g.cfg.history_path();
        let entry = sf_engine::history::read(&hist)
            .into_iter()
            .find(|e| e.id == id && e.kind != HistoryKind::Undo)
            .ok_or("that batch is no longer in the history")?;
        let mut counter = g.counter;
        let undo = match entry.kind {
            // Organizer batches also tidy the folders they emptied; the
            // browser's own moves and renames leave folders alone.
            HistoryKind::Move if entry.label.is_none() => {
                let protect = protected_folders(&g.cfg.settings);
                sf_engine::mover::undo_with_cleanup(&entry, &hist, &mut counter, &protect)
            }
            HistoryKind::Move => sf_engine::mover::undo(&entry, &hist, &mut counter),
            HistoryKind::Created | HistoryKind::Trashed => {
                let paths: Vec<PathBuf> = entry.items.iter().map(|i| i.src.clone()).collect();
                let mut items = entry.items.clone();
                let mut failed = Vec::new();
                if entry.kind == HistoryKind::Created {
                    // What the browser made goes to the Trash, so even this
                    // undo can be taken back.
                    let still: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
                    sf_engine::fileops::trash(&still)?;
                } else {
                    let back = sf_engine::fileops::restore_from_trash(&paths)?;
                    if back.is_empty() {
                        return Err("it's no longer in the Trash".into());
                    }
                    items.retain(|i| back.contains(&i.src));
                    failed = paths
                        .into_iter()
                        .filter(|p| !back.contains(p))
                        .map(|src| FailedItem {
                            src,
                            error: "no longer in the Trash".into(),
                        })
                        .collect();
                }
                counter += 1;
                let undo = HistoryEntry {
                    id: sf_engine::history::new_op_id(counter),
                    ts: chrono::Utc::now(),
                    kind: HistoryKind::Undo,
                    items,
                    quarantined: Vec::new(),
                    failed,
                    label: None,
                };
                sf_engine::history::append(&hist, &undo).map(|()| undo)
            }
            HistoryKind::Undo => return Err("an undo can't be undone".into()),
        }
        .map_err(|e| e.to_string())?;
        g.counter = counter;
        Ok(RunSummary {
            moved: undo.items.len(),
            failed: undo
                .failed
                .iter()
                .map(|f| organizer::FailedDto {
                    path: f.src.clone(),
                    error: f.error.clone(),
                })
                .collect(),
            skipped: 0,
        })
    })
    .await?;
    let _ = app.emit("history-changed", ());
    organizer::emit_status(&app);
    Ok(summary)
}

/// Record something the file browser did, so History lists it and can undo
/// it: a single rename (`move`), new folders or copies (`created`), or
/// items moved to the Trash (`trashed`).
#[tauri::command]
pub async fn record_action(
    app: AppHandle,
    kind: HistoryKind,
    label: String,
    items: Vec<sf_engine::history::HistoryItem>,
) -> CmdResult<()> {
    if kind == HistoryKind::Undo || items.is_empty() {
        return Err("nothing to record".into());
    }
    with_state(&app, move |g| {
        g.counter += 1;
        let entry = HistoryEntry {
            id: sf_engine::history::new_op_id(g.counter),
            ts: chrono::Utc::now(),
            kind,
            items,
            quarantined: Vec::new(),
            failed: Vec::new(),
            label: Some(label),
        };
        sf_engine::history::append(&g.cfg.history_path(), &entry)
            .map_err(|e| format!("couldn't record it in History: {e}"))
    })
    .await?;
    let _ = app.emit("history-changed", ());
    Ok(())
}

/// Move files and folders into `dest` from the browser, through the mover
/// so History records the batch ("Moved") and can undo it.
#[tauri::command]
pub async fn move_items(
    app: AppHandle,
    paths: Vec<PathBuf>,
    dest: PathBuf,
) -> CmdResult<RunSummary> {
    let app2 = app.clone();
    let summary = blocking(move || {
        let plan = sf_engine::fileops::plan_move(&paths, &dest);
        let state = app2.state::<AppState>();
        let mut g = state.lock();
        let quarantine = g.cfg.data_dir.join("quarantine");
        let mut counter = g.counter;
        let result = sf_engine::mover::execute_labeled(
            &plan,
            &g.cfg.history_path(),
            &quarantine,
            &mut counter,
            sf_engine::mover::AskResolution::Skip,
            Some("Moved"),
        )
        .map_err(|e| e.to_string())?;
        g.counter = counter;
        Ok(RunSummary {
            moved: result.entry.items.len(),
            failed: result
                .entry
                .failed
                .iter()
                .map(|f| organizer::FailedDto {
                    path: f.src.clone(),
                    error: f.error.clone(),
                })
                .chain(plan.iter().filter_map(|op| match &op.status {
                    sf_engine::types::PlanStatus::Skip { reason } => Some(organizer::FailedDto {
                        path: op.src.clone(),
                        error: reason.clone(),
                    }),
                    _ => None,
                }))
                .collect(),
            skipped: result.skipped.len(),
        })
    })
    .await?;
    let _ = app.emit("history-changed", ());
    Ok(summary)
}

// ---------- tools: duplicates, search, rename ----------

#[derive(Serialize)]
pub struct DupGroupDto {
    size_bytes: u64,
    sha256: String,
    files: Vec<FileDto>,
}

#[derive(Serialize)]
pub struct FileDto {
    path: PathBuf,
    size_bytes: u64,
    modified: Option<String>,
    category: Option<sf_engine::Category>,
}

fn time_str(t: Option<std::time::SystemTime>) -> Option<String> {
    t.map(|t| chrono::DateTime::<chrono::Local>::from(t).to_rfc3339())
}

#[tauri::command]
pub async fn find_duplicates(folder: PathBuf) -> CmdResult<Vec<DupGroupDto>> {
    blocking(move || {
        let groups = sf_engine::duplicates::find_duplicates(&folder).map_err(|e| e.to_string())?;
        Ok(groups
            .into_iter()
            .map(|g| DupGroupDto {
                size_bytes: g.size_bytes,
                sha256: g.sha256,
                files: g
                    .files
                    .into_iter()
                    .map(|f| FileDto {
                        path: f.path,
                        size_bytes: g.size_bytes,
                        modified: time_str(f.modified),
                        category: None,
                    })
                    .collect(),
            })
            .collect())
    })
    .await
}

#[tauri::command]
pub async fn search_files(folder: PathBuf, query: String) -> CmdResult<Vec<FileDto>> {
    blocking(move || {
        let hits = sf_engine::search::search(&folder, &query).map_err(|e| e.to_string())?;
        Ok(hits
            .into_iter()
            .take(2000)
            .map(|h| FileDto {
                path: h.path,
                size_bytes: h.size_bytes,
                modified: time_str(h.modified),
                category: Some(h.category),
            })
            .collect())
    })
    .await
}

#[derive(Serialize)]
pub struct RenameDto {
    src: PathBuf,
    dst: PathBuf,
    skipped: bool,
    reason: Option<String>,
}

/// The files among `paths`, sorted, so {counter} numbering is predictable.
fn sorted_files(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.retain(|p| p.is_file());
    paths.sort();
    paths
}

#[tauri::command]
pub async fn rename_preview(paths: Vec<PathBuf>, template: String) -> CmdResult<Vec<RenameDto>> {
    blocking(move || {
        let ops = sf_engine::renamer::plan_rename(&sorted_files(paths), &template)
            .map_err(|e| e.to_string())?;
        Ok(ops
            .into_iter()
            .map(|o| RenameDto {
                src: o.src,
                dst: o.dst,
                skipped: o.skipped,
                reason: o.reason,
            })
            .collect())
    })
    .await
}

#[tauri::command]
pub async fn rename_apply(
    app: AppHandle,
    paths: Vec<PathBuf>,
    template: String,
) -> CmdResult<RunSummary> {
    let app2 = app.clone();
    let summary = blocking(move || {
        let ops = sf_engine::renamer::plan_rename(&sorted_files(paths), &template)
            .map_err(|e| e.to_string())?;
        let (n, failed) = sf_engine::renamer::apply_rename(&ops);

        // Record the renames as a normal batch so History can undo them.
        let failed_srcs: HashSet<&PathBuf> = failed.iter().map(|(p, _)| p).collect();
        let items: Vec<sf_engine::history::HistoryItem> = ops
            .iter()
            .filter(|o| !o.skipped && o.src != o.dst && !failed_srcs.contains(&o.src))
            .map(|o| sf_engine::history::HistoryItem {
                src: o.src.clone(),
                dst: o.dst.clone(),
            })
            .collect();
        if !items.is_empty() {
            let state = app2.state::<AppState>();
            let mut g = state.lock();
            g.counter += 1;
            let entry = HistoryEntry {
                id: sf_engine::history::new_op_id(g.counter),
                ts: chrono::Utc::now(),
                kind: HistoryKind::Move,
                items,
                quarantined: Vec::new(),
                failed: Vec::new(),
                label: Some("Renamed".into()),
            };
            sf_engine::history::append(&g.cfg.history_path(), &entry)
                .map_err(|e| format!("renamed, but could not record history: {e}"))?;
        }
        Ok(RunSummary {
            moved: n,
            failed: failed
                .into_iter()
                .map(|(path, error)| organizer::FailedDto { path, error })
                .collect(),
            skipped: ops.iter().filter(|o| o.skipped).count(),
        })
    })
    .await?;
    let _ = app.emit("history-changed", ());
    Ok(summary)
}

// ---------- rules import / export ----------

#[derive(Serialize, serde::Deserialize)]
struct RulesExport {
    #[serde(default = "rules_export_version")]
    version: u32,
    rules: Vec<Rule>,
}

fn rules_export_version() -> u32 {
    1
}

#[tauri::command]
pub async fn export_rules(app: AppHandle, path: PathBuf) -> CmdResult<usize> {
    let rules = with_state(&app, |g| Ok(g.cfg.rules.clone())).await?;
    let n = rules.len();
    sf_engine::config::write_atomic(&path, &RulesExport { version: 1, rules })
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(n)
}

/// Import a rules.json. `replace` swaps the whole list; otherwise the
/// imported rules are appended (ids that already exist get a new one).
#[tauri::command]
pub async fn import_rules(app: AppHandle, path: PathBuf, replace: bool) -> CmdResult<usize> {
    let n = with_state(&app, move |g| merge_rules(g, &path, replace)).await?;
    let _ = app.emit("pending-changed", ());
    Ok(n)
}

fn merge_rules(g: &mut Inner, path: &Path, replace: bool) -> CmdResult<usize> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if meta.len() > 2_000_000 {
        return Err("that file is too big to be a rules file".into());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let parsed: RulesExport =
        // Notepad puts a byte-order mark in front.
        serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("not a DeskZero rules file: {e}"))?;
    let mut incoming = parsed.rules;
    for r in &incoming {
        validate_rule(r)?;
    }
    let n = incoming.len();
    let mut rules = if replace {
        Vec::new()
    } else {
        g.cfg.rules.clone()
    };
    let mut ids: HashSet<String> = rules.iter().map(|r| r.id.clone()).collect();
    let stamp = chrono::Utc::now().timestamp_millis();
    for (i, r) in incoming.iter_mut().enumerate() {
        if !ids.insert(r.id.clone()) {
            r.id = format!("rule_{stamp}_{i}");
            ids.insert(r.id.clone());
        }
    }
    rules.extend(incoming);
    g.cfg.rules = rules;
    g.cfg
        .save_rules()
        .map_err(|e| format!("could not save rules: {e}"))?;
    Ok(n)
}

/// Folders undo must never remove even when empty.
fn protected_folders(s: &Settings) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = s.organize_root.iter().cloned().collect();
    v.extend(s.watch_folders.iter().map(|w| w.path.clone()));
    v
}

// ---------- tidy: conflicts, duplicates, cleanup, storage ----------

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    KeepBoth,
    Replace,
    Skip,
}

/// Apply the user's choices for "a file with this name exists" (Ask
/// policy). Keep both picks a free "name (1)" that no other op claims.
#[tauri::command]
pub fn resolve_decisions(
    mut plan: Vec<PlannedOp>,
    decisions: Vec<(PathBuf, Decision)>,
) -> CmdResult<Vec<PlannedOp>> {
    use sf_engine::types::PlanStatus;
    let mut claimed: Vec<PathBuf> = plan
        .iter()
        .filter(|o| matches!(o.status, PlanStatus::Move { .. }))
        .map(|o| o.dst.clone())
        .collect();
    for op in plan.iter_mut() {
        if op.status != PlanStatus::NeedsDecision {
            continue;
        }
        let choice = decisions
            .iter()
            .find(|(src, _)| *src == op.src)
            .map(|(_, d)| d);
        match choice {
            // Only what was there before is replaced, never a file that this
            // same batch brings in under that name.
            Some(Decision::Replace) if !claimed.contains(&op.dst) => {
                claimed.push(op.dst.clone());
                op.status = PlanStatus::Move { replace: true };
            }
            Some(Decision::Skip) | None => {
                op.status = PlanStatus::Skip {
                    reason: "skipped by you".into(),
                }
            }
            Some(Decision::KeepBoth | Decision::Replace) => {
                let free =
                    sf_engine::fsutil::free_target(&op.dst, &claimed).map_err(|e| e.to_string())?;
                claimed.push(free.clone());
                op.dst = free;
                op.status = PlanStatus::Move { replace: false };
            }
        }
    }
    Ok(plan)
}

#[tauri::command]
pub async fn plan_move_into(files: Vec<PathBuf>, dest: PathBuf) -> CmdResult<Vec<PlannedOp>> {
    blocking(move || Ok(sf_engine::tidy::plan_move_into(&files, &dest))).await
}

#[tauri::command]
pub async fn plan_old_files(
    folder: PathBuf,
    days: u32,
    dest: PathBuf,
) -> CmdResult<Vec<PlannedOp>> {
    blocking(move || {
        sf_engine::tidy::plan_old_files(&folder, days, &dest)
            .map_err(|e| format!("cannot read {}: {e}", folder.display()))
    })
    .await
}

#[tauri::command]
pub async fn storage_overview(app: AppHandle) -> CmdResult<Vec<sf_engine::tidy::FolderUsage>> {
    let root = with_state(&app, |g| Ok(g.cfg.settings.organize_root.clone())).await?;
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    blocking(move || sf_engine::tidy::storage_overview(&root).map_err(|e| e.to_string())).await
}

// ---------- file browser ----------

#[derive(Serialize)]
pub struct ItemDto {
    name: String,
    path: PathBuf,
    is_dir: bool,
    is_package: bool,
    size_bytes: u64,
    modified: Option<String>,
    category: Option<sf_engine::Category>,
    children: Option<u64>,
}

#[tauri::command]
pub async fn list_folder(path: PathBuf, show_hidden: bool) -> CmdResult<Vec<ItemDto>> {
    blocking(move || {
        let items = sf_engine::browse::list_dir(&path, show_hidden)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        Ok(items
            .into_iter()
            .map(|i| ItemDto {
                name: i.name,
                path: i.path,
                is_dir: i.is_dir,
                is_package: i.is_package,
                size_bytes: i.size_bytes,
                modified: time_str(i.modified),
                category: i.category,
                children: i.children,
            })
            .collect())
    })
    .await
}

/// Total size of each folder, for the folder tiles. Asked for after the
/// listing is on screen, since big folders take a while to walk.
#[tauri::command]
pub async fn folder_sizes(paths: Vec<PathBuf>) -> CmdResult<Vec<(PathBuf, u64)>> {
    blocking(move || {
        Ok(paths
            .into_iter()
            .take(200)
            .map(|p| {
                let (bytes, _) = sf_engine::tidy::folder_size(&p);
                (p, bytes)
            })
            .collect())
    })
    .await
}

#[tauri::command]
pub fn places() -> Vec<sf_engine::browse::Place> {
    sf_engine::browse::places()
}

#[tauri::command]
pub async fn rename_item(path: PathBuf, new_name: String) -> CmdResult<PathBuf> {
    blocking(move || sf_engine::fileops::rename(&path, &new_name).map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn new_folder(dir: PathBuf, name: String) -> CmdResult<PathBuf> {
    blocking(move || sf_engine::fileops::new_folder(&dir, &name).map_err(|e| e.to_string())).await
}

#[tauri::command]
pub async fn copy_items(
    paths: Vec<PathBuf>,
    dest: PathBuf,
) -> CmdResult<sf_engine::fileops::Outcome> {
    blocking(move || Ok(sf_engine::fileops::copy_into(&paths, &dest))).await
}

#[tauri::command]
pub async fn trash_items(paths: Vec<PathBuf>) -> CmdResult<sf_engine::fileops::Outcome> {
    blocking(move || Ok(sf_engine::fileops::trash_each(&paths))).await
}

/// Picture previews already made, keyed by path, size and modified time (so
/// an edited picture gets a new one).
type ThumbKey = (PathBuf, u64, Option<std::time::SystemTime>);

#[derive(Default)]
pub struct ThumbCache(std::sync::Mutex<std::collections::HashMap<ThumbKey, Option<String>>>);

/// Previews for picture files as data URLs; paths without one are left out.
#[tauri::command]
pub async fn thumbnails(
    app: AppHandle,
    paths: Vec<PathBuf>,
) -> CmdResult<std::collections::HashMap<PathBuf, String>> {
    use base64::Engine;
    blocking(move || {
        let cache = app.state::<ThumbCache>();
        let mut out = std::collections::HashMap::new();
        for path in paths.into_iter().take(48) {
            let Ok(md) = std::fs::metadata(&path) else {
                continue;
            };
            let key = (path.clone(), md.len(), md.modified().ok());
            let cached = cache.0.lock().ok().and_then(|c| c.get(&key).cloned());
            let url = match cached {
                Some(url) => url,
                None => {
                    let url = sf_engine::thumbs::thumbnail(&path, 256).ok().flatten().map(
                        |(mime, bytes)| {
                            format!(
                                "data:{mime};base64,{}",
                                base64::engine::general_purpose::STANDARD.encode(bytes)
                            )
                        },
                    );
                    if let Ok(mut c) = cache.0.lock() {
                        // Previews are ~20 KB each; keep the cache bounded.
                        if c.len() > 2000 {
                            c.clear();
                        }
                        c.insert(key, url.clone());
                    }
                    url
                }
            };
            if let Some(url) = url {
                out.insert(path, url);
            }
        }
        Ok(out)
    })
    .await
}

#[tauri::command]
pub async fn drives() -> CmdResult<Vec<crate::drives::Drive>> {
    blocking(|| Ok(crate::drives::list())).await
}

/// (total, free) bytes on the drive holding `path`.
#[tauri::command]
pub async fn disk_space(path: PathBuf) -> CmdResult<Option<(u64, u64)>> {
    blocking(move || Ok(crate::drives::space(&path))).await
}

/// Undo of "Move to Trash" (Windows and Linux; macOS says to use Finder).
#[tauri::command]
pub async fn restore_from_trash(paths: Vec<PathBuf>) -> CmdResult<usize> {
    blocking(move || sf_engine::fileops::restore_from_trash(&paths).map(|back| back.len())).await
}

/// Undo of "New folder": only while it's still empty.
#[tauri::command]
pub async fn remove_empty_folder(path: PathBuf) -> CmdResult<()> {
    blocking(move || {
        sf_engine::fileops::remove_empty_folder(&path)
            .map_err(|_| format!("{} isn't empty any more", path.display()))
    })
    .await
}

#[tauri::command]
pub async fn cleanup_suggestions(
    dir: PathBuf,
    options: sf_engine::cleanup::Options,
) -> CmdResult<Vec<sf_engine::cleanup::Group>> {
    blocking(move || sf_engine::cleanup::suggest(&dir, options).map_err(|e| e.to_string())).await
}

/// A large picture for the Space-bar preview, as a data URL.
#[tauri::command]
pub async fn preview_image(path: PathBuf) -> CmdResult<Option<String>> {
    use base64::Engine;
    blocking(move || {
        let made = sf_engine::thumbs::thumbnail(&path, 1600).map_err(|e| e.to_string())?;
        Ok(made.map(|(mime, bytes)| {
            format!(
                "data:{mime};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        }))
    })
    .await
}

/// The start of a text file for the preview; None for binary files.
#[tauri::command]
pub async fn preview_text(path: PathBuf) -> CmdResult<Option<String>> {
    blocking(move || sf_engine::fileops::text_preview(&path, 200_000).map_err(|e| e.to_string()))
        .await
}

/// macOS: the system's own Quick Look window. Other systems use DeskZero's
/// preview, so this says false there.
#[tauri::command]
pub fn quick_look(path: PathBuf) -> CmdResult<bool> {
    if cfg!(target_os = "macos") {
        std::process::Command::new("qlmanage")
            .arg("-p")
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("Quick Look didn't open: {e}"))?;
        return Ok(true);
    }
    Ok(false)
}

/// The system clipboard for files, kept open for the app's lifetime: on
/// Linux the copied files stay pasteable only while their owner is alive.
#[derive(Default)]
pub struct FileClipboard(std::sync::Mutex<Option<arboard::Clipboard>>);

impl FileClipboard {
    fn with<T>(&self, f: impl FnOnce(&mut arboard::Clipboard) -> CmdResult<T>) -> CmdResult<T> {
        let mut guard = self.0.lock().map_err(|_| "clipboard is busy".to_string())?;
        if guard.is_none() {
            *guard = Some(arboard::Clipboard::new().map_err(|e| format!("no clipboard: {e}"))?);
        }
        match guard.as_mut() {
            Some(cb) => f(cb),
            None => Err("no clipboard".into()),
        }
    }
}

/// Put files on the system clipboard, so Explorer / Finder can paste them.
#[tauri::command]
pub fn clipboard_set_files(clip: State<'_, FileClipboard>, paths: Vec<PathBuf>) -> CmdResult<()> {
    clip.with(|cb| {
        cb.set()
            .file_list(&paths)
            .map_err(|e| format!("couldn't copy to the clipboard: {e}"))
    })
}

/// Files on the system clipboard (copied in Explorer / Finder); empty when
/// it holds something else.
#[tauri::command]
pub fn clipboard_get_files(clip: State<'_, FileClipboard>) -> CmdResult<Vec<PathBuf>> {
    clip.with(|cb| Ok(cb.get().file_list().unwrap_or_default()))
}

// ---------- universal search ----------

#[tauri::command]
pub fn universal_search(
    finder: State<'_, crate::finder::Finder>,
    query: String,
) -> Vec<sf_engine::search_index::Entry> {
    finder.query(&query, 12)
}

/// System icons for search results, as data URLs keyed by path. A plain
/// (non-async) command runs on the main thread, which the icon APIs want.
#[tauri::command]
pub fn search_icons(
    cache: State<'_, crate::icons::IconCache>,
    items: Vec<(String, String)>,
) -> std::collections::HashMap<String, String> {
    cache.get(&items[..items.len().min(24)])
}

#[tauri::command]
pub fn search_info(app: AppHandle) -> crate::finder::FinderInfo {
    crate::finder::info(&app)
}

#[tauri::command]
pub fn rebuild_search(app: AppHandle) {
    crate::finder::rebuild(&app);
}

#[tauri::command]
pub fn launch(app: AppHandle, path: PathBuf) -> CmdResult<()> {
    let store_app = path
        .to_string_lossy()
        .starts_with(crate::finder::SHELL_APPS);
    if !store_app && !path.exists() {
        return Err(format!("{} no longer exists", path.display()));
    }
    crate::shell::launch(&app, &path)
}

// ---------- shell ----------

#[tauri::command]
pub fn platform() -> &'static str {
    std::env::consts::OS
}

/// Paths passed with `--organize` before the window was ready.
#[tauri::command]
pub async fn take_startup_paths(app: AppHandle) -> CmdResult<Vec<PathBuf>> {
    with_state(&app, |g| Ok(std::mem::take(&mut g.startup_paths))).await
}

#[tauri::command]
pub fn open_folder(app: AppHandle, path: PathBuf) -> CmdResult<()> {
    if !path.is_dir() {
        return Err(format!("{} is not a folder", path.display()));
    }
    app.opener()
        .open_path(path.to_string_lossy(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn reveal_file(app: AppHandle, path: PathBuf) -> CmdResult<()> {
    app.opener()
        .reveal_item_in_dir(&path)
        .map_err(|e| e.to_string())
}

/// Open one of a few fixed web pages (developer profile, sister tools).
/// Ids only, so the page can't be made to open arbitrary URLs.
#[tauri::command]
pub fn open_link(app: AppHandle, id: String) -> CmdResult<()> {
    let url = match id.as_str() {
        "developer" => "https://github.com/imjagdeep",
        "site" => "https://jaggi.cc/tools/#deskzero",
        "repo" => "https://github.com/imjagdeep/DeskZero",
        "issues" => "https://github.com/imjagdeep/DeskZero/issues",
        "releases" => "https://github.com/imjagdeep/DeskZero/releases/latest",
        "deskzero" => "https://github.com/imjagdeep/DeskZero/releases/latest",
        "deskmedic" => "https://github.com/imjagdeep/DeskMedic/releases/latest",
        "deskfolio" => "https://github.com/imjagdeep/DeskFolio/releases/latest",
        "deskshot" => "https://github.com/imjagdeep/DeskShot/releases/latest",
        _ => return Err(format!("unknown link {id}")),
    };
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| e.to_string())
}

/// The other DeskLab tools and whether each is installed here.
#[tauri::command]
pub fn desklab_tools() -> Vec<crate::desklab::LabTool> {
    crate::desklab::list("deskzero")
}

/// Start another DeskLab tool, optionally handing it one file.
#[tauri::command]
pub fn open_tool(id: String, file: Option<PathBuf>) -> CmdResult<()> {
    crate::desklab::open(&id, file.as_deref())
}

/// A downloaded update is ready: tell someone who only has the tray icon.
#[tauri::command]
pub fn notify_update(app: AppHandle, version: String) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app
        .notification()
        .builder()
        .title(format!("DeskZero {version} is ready"))
        .body("Open DeskZero and choose Restart to update. It takes a few seconds.")
        .show()
    {
        tracing::warn!("notification failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sf_engine::types::PlanStatus;

    #[test]
    fn replacing_twice_under_one_name_keeps_both_new_files() {
        let tmp = std::env::temp_dir().join("deskzero-no-such-folder");
        let ask = |dir: &str| PlannedOp {
            src: tmp.join(dir).join("a.pdf"),
            dst: tmp.join("Documents").join("a.pdf"),
            status: PlanStatus::NeedsDecision,
            rule_id: None,
            rule_name: None,
            size_bytes: 1,
        };
        let plan = vec![ask("one"), ask("two")];
        let choices = plan
            .iter()
            .map(|o| (o.src.clone(), Decision::Replace))
            .collect();
        let done = resolve_decisions(plan, choices).unwrap();
        assert_eq!(done[0].status, PlanStatus::Move { replace: true });
        assert_eq!(done[1].status, PlanStatus::Move { replace: false });
        assert!(done[1].dst.ends_with("a (1).pdf"));
    }
}
