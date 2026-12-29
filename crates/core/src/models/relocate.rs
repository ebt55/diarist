//! Moving the data root (Settings, "Move data folder"; `docs/01`, "Install
//! layout").
//!
//! 1. [`plan_move`] checks the destination (an empty or new folder, not
//!    inside the current root or around it, with room for everything) and
//!    measures what will be copied.
//! 2. [`copy_data`] copies the database through a caller-supplied backup
//!    (the SQLite backup API: the database is open), then `audio\`,
//!    `engine\`, `models\` and `manifests\` file by file, checking every
//!    file's size after the copy and flushing it to the disk: a folder that
//!    refuses that is refused. `logs\`, the window state and the
//!    database's pre-upgrade copies (`diarist.db.bak-<version>`) are copied as
//!    they are (the log grows while copying). Links (junctions) are recreated as
//!    links, never followed. Then a [`MOVE_MARKER`] in the new root, which
//!    reaches the disk after all it speaks of, records the old root and what
//!    was copied.
//! 3. The caller points `HKCU\Software\Diarist\DataRoot` at the new root
//!    ([`super::paths::set_registry_root`], flushed, too) and restarts the app.
//! 4. At the next launch, from the new root, [`finish_pending_move`] deletes
//!    exactly the copied items from the old root (plus the WebView profile
//!    and window state, which are recreated, and a pre-upgrade copy the new
//!    root holds whole), and the old root itself when
//!    that leaves it empty. Nothing else in the old folder is touched, and
//!    nothing at all if its database was used after the move.
//!
//! The old copy is deleted after the restart, not before, because the
//! running app still holds the old database and log files open. If the power
//! goes before the registry has the new root, the old one is as it was and the
//! new folder holds a copy that nobody uses; after that, the new one is whole.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use super::paths::free_disk_bytes;
use crate::audio::flac::sync_dir;
use crate::error::{CoreError, Result};
use crate::export::write_file;

/// Marker in the new root naming the old one (deleted after the cleanup).
pub const MOVE_MARKER: &str = "moved-from.json";
/// The database file name under the data root.
pub const DB_FILE: &str = "diarist.db";
/// Folders copied to the new root and verified, in order.
pub const MOVED_DIRS: &[&str] = &["audio", "engine", "models", "manifests"];
/// Copied as they are (they change while the app runs) and removed from
/// the old root after the move; so are the database's pre-upgrade copies
/// (`diarist.db.bak-<version>`, [`best_effort_items`]).
pub const BEST_EFFORT: &[&str] = &["logs", ".window-state.json"];
/// Removed from the old root after the move but not copied: the WebView
/// profile is recreated in the new root.
const RECREATED: &[&str] = &["EBWebView"];
/// How long after the marker the app that copied may still write to the old
/// database: it closes it when it restarts, a second later.
const CLOSES_WITHIN_MS: i64 = 10 * 60_000;
/// Head room kept free on the destination volume.
const SPACE_MARGIN: u64 = 64 << 20;

fn err(msg: impl Into<String>) -> CoreError {
    CoreError::Models(msg.into())
}

/// Tells the tests what is about to happen on the disk; there it can fail.
#[cfg(not(test))]
fn step(_what: &'static str, _path: &Path) -> std::io::Result<()> {
    Ok(())
}
#[cfg(test)]
use tests::step;

/// Name prefix of the copies `SqliteStore` makes of the database before a
/// schema upgrade (`diarist.db.bak-<version>`).
fn backup_prefix() -> String {
    format!("{DB_FILE}.bak-")
}

/// The best-effort items of `root`: [`BEST_EFFORT`] and the pre-upgrade
/// database copies found there (whole files only, not a `.tmp` being
/// written).
pub fn best_effort_items(root: &Path) -> Vec<String> {
    let prefix = backup_prefix();
    let mut backups: Vec<String> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| n.starts_with(&prefix) && !n.ends_with(".tmp"))
        .collect();
    backups.sort();
    BEST_EFFORT
        .iter()
        .map(|s| (*s).to_owned())
        .chain(backups)
        .collect()
}

/// What [`copy_data`] will copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovePlan {
    pub from: PathBuf,
    pub to: PathBuf,
    /// The database file name under `from`: [`DB_FILE`], or the old name
    /// when a pre-rename data root is moved in ([`super::legacy`]). It is
    /// always written to `to` as [`DB_FILE`].
    pub db_file: String,
    /// Files (the database counts as one).
    pub files: u64,
    pub bytes: u64,
    /// Free bytes on the destination volume, when known.
    pub free_bytes: Option<u64>,
}

/// What [`copy_data`] copied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveReport {
    pub files: u64,
    pub bytes: u64,
    /// Links recreated (junctions in development setups).
    pub links: u64,
}

/// What [`finish_pending_move`] did with the old root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReport {
    pub from: PathBuf,
    /// Items deleted from the old root.
    pub removed: Vec<String>,
    /// Items left in place, with the reason.
    pub kept: Vec<String>,
    /// The old root folder itself was removed (it was empty afterwards).
    pub removed_root: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    from: PathBuf,
    /// Copied items: the database file and the folders that existed.
    items: Vec<String>,
    /// File count and bytes per copied folder, as copied.
    #[serde(default)]
    stats: Vec<(String, u64, u64)>,
    at_ms: i64,
    /// The database's name in the old root when it is not [`DB_FILE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    db_file: Option<String>,
}

fn is_link(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Lexically normalised absolute path (no `.`/`..`), for containment checks.
fn normalised(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn lower(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// `inner` is `outer` or below it (case-insensitive, like Windows paths).
fn is_within(inner: &Path, outer: &Path) -> bool {
    let (i, o) = (lower(&normalised(inner)), lower(&normalised(outer)));
    i == o || i.starts_with(&format!("{o}\\"))
}

/// `a` and `b` are the same folder or one holds the other.
pub(super) fn overlaps(a: &Path, b: &Path) -> bool {
    is_within(a, b) || is_within(b, a)
}

/// `a` and `b` name the same folder (case-insensitive).
pub(super) fn same_folder(a: &Path, b: &Path) -> bool {
    is_within(a, b) && is_within(b, a)
}

/// File count and bytes under `dir`, links counted as one file of size 0
/// and never followed. A missing folder is (0, 0).
pub fn tree_stats(dir: &Path) -> (u64, u64) {
    let mut files = 0;
    let mut bytes = 0;
    let Ok(rd) = fs::read_dir(dir) else {
        return (0, 0);
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            files += 1;
        } else if ft.is_dir() {
            let (f, b) = tree_stats(&e.path());
            files += f;
            bytes += b;
        } else {
            files += 1;
            bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    (files, bytes)
}

/// [`tree_stats`], or (1, 0) when `p` itself is a link.
fn item_stats(p: &Path) -> (u64, u64) {
    if is_link(p) {
        (1, 0)
    } else {
        tree_stats(p)
    }
}

/// Checks that `to` can take the data root at `from` and measures the copy.
pub fn plan_move(from: &Path, to: &Path) -> Result<MovePlan> {
    check_paths(from, to)?;
    if to.exists() && fs::read_dir(to)?.next().is_some() {
        return Err(err(format!(
            "{} is not empty; choose an empty or new folder",
            to.display()
        )));
    }
    measure(from, DB_FILE, to)
}

/// `to` is absolute, a folder (or not there yet), and neither inside `from`
/// nor around it.
pub(super) fn check_paths(from: &Path, to: &Path) -> Result<()> {
    if !to.is_absolute() {
        return Err(err(format!("{} is not an absolute path", to.display())));
    }
    if is_within(to, from) {
        return Err(err(format!(
            "{} is inside the current data folder {}; choose a folder elsewhere",
            to.display(),
            from.display()
        )));
    }
    if is_within(from, to) {
        return Err(err(format!(
            "{} contains the current data folder; choose an empty folder elsewhere",
            to.display()
        )));
    }
    if to.exists() && !to.is_dir() {
        return Err(err(format!("{} is a file, not a folder", to.display())));
    }
    Ok(())
}

/// Measures what [`copy_data`] will copy from `from` (whose database is
/// `db_file`) and checks the free space at `to`.
pub(super) fn measure(from: &Path, db_file: &str, to: &Path) -> Result<MovePlan> {
    let mut files = 1;
    let mut bytes = fs::metadata(from.join(db_file))
        .map(|m| m.len())
        .unwrap_or(0);
    for d in MOVED_DIRS {
        let (f, b) = item_stats(&from.join(d));
        files += f;
        bytes += b;
    }
    let free_bytes = free_disk_bytes(to);
    if let Some(free) = free_bytes {
        if free < bytes + SPACE_MARGIN {
            return Err(CoreError::InsufficientSpace {
                path: to.display().to_string(),
                free_mb: free >> 20,
                needed_mb: (bytes + SPACE_MARGIN) >> 20,
            });
        }
    }
    Ok(MovePlan {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        db_file: db_file.to_owned(),
        files,
        bytes,
        free_bytes,
    })
}

/// The target of a link, without the `\\?\` / `\??\` prefix.
fn link_target(p: &Path) -> Result<PathBuf> {
    let t = fs::read_link(p)?;
    let s = t.to_string_lossy();
    let s = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix(r"\??\"))
        .unwrap_or(&s);
    Ok(PathBuf::from(s))
}

/// Recreates the link `src` at `dest` (a junction for folders on Windows,
/// which needs no privileges).
fn copy_link(src: &Path, dest: &Path) -> Result<()> {
    let target = link_target(src)?;
    let is_dir = fs::metadata(src).map(|m| m.is_dir()).unwrap_or(true);
    #[cfg(windows)]
    {
        if is_dir {
            // `mklink` takes a long link path only in the `\\?\` form.
            let out = std::process::Command::new("cmd")
                .arg("/c")
                .arg("mklink")
                .arg("/J")
                .arg(crate::engine::process::path_arg(dest))
                .arg(&target)
                .output()?;
            if !out.status.success() {
                return Err(err(format!(
                    "cannot recreate the link {} -> {}: {}",
                    dest.display(),
                    target.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        } else {
            std::os::windows::fs::symlink_file(&target, dest).map_err(|e| {
                err(format!(
                    "cannot recreate the link {} -> {}: {e}",
                    dest.display(),
                    target.display()
                ))
            })?;
        }
    }
    #[cfg(unix)]
    {
        let _ = is_dir;
        std::os::unix::fs::symlink(&target, dest)?;
    }
    Ok(())
}

/// Puts a copied file on the disk. Windows writes what it copies some time
/// later, and the next launch deletes the original.
fn flush(file: &Path) -> std::io::Result<()> {
    step("flush", file)?;
    // It needs the right to write; nothing is written.
    let mut allowed = fs::metadata(file)?.permissions();
    let is_read_only = allowed.readonly();
    let mut set = |read_only: bool| {
        allowed.set_readonly(read_only);
        fs::set_permissions(file, allowed.clone())
    };
    if is_read_only {
        set(false)?;
    }
    let flushed = fs::OpenOptions::new().write(true).open(file);
    let flushed = flushed.and_then(|f| f.sync_all());
    if is_read_only {
        set(true)?;
    }
    flushed
}

/// Why a folder is refused that does not say when a file is on the disk.
fn not_flushed(file: &Path, e: std::io::Error) -> CoreError {
    err(format!(
        "nobody can tell whether {} would survive a power cut ({e}); choose a folder on another \
         drive",
        file.display()
    ))
}

/// Copies a file, checks its size and flushes it. Gives its bytes.
fn copy_file(src: &Path, dest: &Path) -> Result<u64> {
    let want = fs::metadata(src)?.len();
    let got = fs::copy(src, dest)
        .map_err(|e| err(format!("copy {} to {}: {e}", src.display(), dest.display())))?;
    let on_disk = fs::metadata(dest)?.len();
    if got != want || on_disk != want {
        return Err(err(format!(
            "{}: copied {on_disk} bytes, expected {want}",
            dest.display()
        )));
    }
    flush(dest).map_err(|e| not_flushed(dest, e))?;
    Ok(want)
}

/// Copies `src` into `dest` (created), each file with [`copy_file`]; links
/// are recreated. Adds to `report` and reports bytes through `progress`.
fn copy_tree(
    src: &Path,
    dest: &Path,
    report: &mut MoveReport,
    progress: &mut dyn FnMut(u64),
) -> Result<()> {
    fs::create_dir_all(dest)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let ft = e.file_type()?;
        let (s, d) = (e.path(), dest.join(e.file_name()));
        if ft.is_symlink() {
            copy_link(&s, &d)?;
            report.links += 1;
            report.files += 1;
        } else if ft.is_dir() {
            copy_tree(&s, &d, report, progress)?;
        } else {
            let bytes = copy_file(&s, &d)?;
            report.files += 1;
            report.bytes += bytes;
            progress(bytes);
        }
    }
    sync_dir(Some(dest));
    Ok(())
}

/// Copies the data root to `plan.to` (see the module docs). `backup_db`
/// writes a consistent copy of the open database to the given path and
/// verifies it. `progress` receives (bytes copied, bytes in the plan).
/// On error the partial copy is removed and the old root is untouched.
pub fn copy_data(
    plan: &MovePlan,
    backup_db: &dyn Fn(&Path) -> Result<()>,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<MoveReport> {
    let created = !plan.to.exists();
    // A pre-rename root moves into a root this launch already uses (logs,
    // WebView profile): what was there before stays if the copy fails.
    let existing: Vec<String> = best_effort_items(&plan.to)
        .into_iter()
        .filter(|n| plan.to.join(n).exists())
        .collect();
    let result = (|| -> Result<MoveReport> {
        fs::create_dir_all(&plan.to)?;
        let mut report = MoveReport::default();
        let mut items = Vec::new();
        let mut stats = Vec::new();
        let total = plan.bytes;
        let mut done = 0u64;
        progress(0, total);
        let db = plan.from.join(&plan.db_file);
        if db.is_file() {
            let copy = plan.to.join(DB_FILE);
            backup_db(&copy)?;
            flush(&copy).map_err(|e| not_flushed(&copy, e))?;
            let n = fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
            done += n;
            report.files += 1;
            report.bytes += n;
            items.push(plan.db_file.clone());
            progress(done, total);
        }
        for d in MOVED_DIRS {
            let src = plan.from.join(d);
            if !src.exists() && !is_link(&src) {
                continue;
            }
            let dest = plan.to.join(d);
            let before = report.clone();
            if is_link(&src) {
                copy_link(&src, &dest)?;
                report.links += 1;
                report.files += 1;
            } else {
                copy_tree(&src, &dest, &mut report, &mut |n| {
                    done += n;
                    progress(done, total);
                })?;
            }
            // Verify the folder as a whole against the source.
            let (sf, sb) = item_stats(&src);
            let (df, db) = item_stats(&dest);
            if df < sf || db < sb {
                return Err(err(format!(
                    "{d}: the copy has {df} files / {db} bytes, the original {sf} / {sb}"
                )));
            }
            stats.push((
                (*d).to_owned(),
                report.files - before.files,
                report.bytes - before.bytes,
            ));
            items.push((*d).to_owned());
        }
        for name in best_effort_items(&plan.from) {
            let src = plan.from.join(&name);
            let dest = plan.to.join(&name);
            if src.is_dir() {
                let mut ignored = MoveReport::default();
                let _ = copy_tree(&src, &dest, &mut ignored, &mut |_| {});
            } else if src.is_file() && copy_file(&src, &dest).is_err() {
                // A copy from before an upgrade stays in the old folder then.
                let _ = fs::remove_file(&dest);
            }
        }
        let marker = Marker {
            from: plan.from.clone(),
            items,
            stats,
            at_ms: super::now_ms(),
            db_file: (plan.db_file != DB_FILE).then(|| plan.db_file.clone()),
        };
        // The next launch deletes the originals because of it, so it is the last
        // to reach the disk, and it is whole or not there.
        sync_dir(plan.to.parent());
        sync_dir(Some(&plan.to));
        let path = plan.to.join(MOVE_MARKER);
        let text = serde_json::to_string_pretty(&marker).map_err(|e| err(e.to_string()))?;
        step("flush", &path)
            .and_then(|()| write_file(&path, &text))
            .map_err(|e| not_flushed(&path, e))?;
        sync_dir(Some(&plan.to));
        Ok(report)
    })();
    if result.is_err() {
        remove_copy(&plan.to, created, &existing);
    }
    result
}

/// Removes what [`copy_data`] wrote into `to` (and `to` when it created it),
/// except the `keep` items that were there before.
fn remove_copy(to: &Path, created: bool, keep: &[String]) {
    for name in [DB_FILE, "diarist.db.tmp", MOVE_MARKER] {
        let _ = fs::remove_file(to.join(name));
    }
    let items = MOVED_DIRS.iter().map(|d| (*d).to_owned());
    for d in items.chain(best_effort_items(to)) {
        if !keep.contains(&d) {
            let _ = remove_item(&to.join(&d));
        }
    }
    if created {
        let _ = fs::remove_dir(to);
    }
}

/// Runs `op` again while a file is still held open (sharing violation or
/// access denied), until `deadline`: after a move the previous instance may
/// still be exiting when the new one cleans up.
fn retry_while_held(
    deadline: &std::time::Instant,
    mut op: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    loop {
        match op() {
            Err(e)
                if matches!(e.raw_os_error(), Some(5 | 32))
                    && std::time::Instant::now() < *deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            other => return other,
        }
    }
}

/// Deletes a file, a folder tree or a link (the link only, never its target).
fn remove_item(p: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(p)?;
    if meta.file_type().is_symlink() {
        // A junction or directory symlink is removed like an empty folder.
        fs::remove_dir(p).or_else(|_| fs::remove_file(p))
    } else if meta.is_dir() {
        // `remove_dir_all` does not follow links inside the tree.
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}

/// The copy in `root` is not used after all: a launch from there never deletes
/// the folder it came from.
pub fn forget_move(root: &Path) {
    let _ = fs::remove_file(root.join(MOVE_MARKER));
}

/// Whether `root` holds a [`MOVE_MARKER`] (a move waits for its cleanup).
pub fn pending_move(root: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(root.join(MOVE_MARKER)).ok()?;
    serde_json::from_str::<Marker>(&text).ok().map(|m| m.from)
}

/// Whether the database `db` was written well after the move at `at_ms`. The
/// power went before the registry had the new root, and the user went on in the
/// old one: it has more than the copy.
fn went_on(db: &Path, at_ms: i64) -> bool {
    let written = |p: &Path| {
        let at = fs::metadata(p).and_then(|m| m.modified()).ok()?;
        Some(at.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
    };
    // What was written last can be in the log beside it only.
    let mut log = db.as_os_str().to_owned();
    log.push("-wal");
    let last = written(db).max(written(Path::new(&log)));
    last.is_some_and(|at| at > at_ms.saturating_add(CLOSES_WITHIN_MS))
}

/// After a move, at launch from the new `root`: deletes the copied items
/// from the old root (see the module docs). `None` when no move is pending.
/// A folder whose copy is smaller than the original is kept and reported, and
/// so is all of the old root if it was used after the move ([`went_on`]).
pub fn finish_pending_move(root: &Path) -> Option<CleanupReport> {
    let marker_path = root.join(MOVE_MARKER);
    let text = fs::read_to_string(&marker_path).ok()?;
    let marker: Marker = match serde_json::from_str(&text) {
        Ok(m) => m,
        Err(e) => {
            return Some(CleanupReport {
                kept: vec![format!(
                    "{MOVE_MARKER} is unreadable ({e}); nothing deleted"
                )],
                ..Default::default()
            })
        }
    };
    let old = marker.from.clone();
    // Files the exiting previous instance holds are retried for a few seconds.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut report = CleanupReport {
        from: old.clone(),
        ..Default::default()
    };
    if is_within(root, &old) || is_within(&old, root) {
        report
            .kept
            .push("the old folder overlaps the new one; nothing deleted".into());
        let _ = fs::remove_file(&marker_path);
        return Some(report);
    }
    if !old.exists() {
        let _ = fs::remove_file(&marker_path);
        return Some(report);
    }
    let old_db = marker.db_file.as_deref().unwrap_or(DB_FILE);
    if went_on(&old.join(old_db), marker.at_ms) {
        report.kept.push(format!(
            "{old_db} was used after the move, so nothing was deleted. That folder may hold \
             newer meetings. If you do not need it, you can delete it yourself"
        ));
        let _ = fs::remove_file(&marker_path);
        return Some(report);
    }
    for item in &marker.items {
        let (src, dest) = (old.join(item), root.join(item));
        if !src.exists() && !is_link(&src) {
            continue;
        }
        if item == old_db {
            if !root.join(DB_FILE).is_file() {
                report
                    .kept
                    .push(format!("{item}: missing from the new folder"));
                continue;
            }
            for name in [item.clone(), format!("{item}-wal"), format!("{item}-shm")] {
                let p = old.join(&name);
                if p.exists() {
                    let _ = step("delete", &p);
                    match retry_while_held(&deadline, || fs::remove_file(&p)) {
                        Ok(()) => report.removed.push(name),
                        Err(e) => report.kept.push(format!("{name}: {e}")),
                    }
                }
            }
            continue;
        }
        if !is_link(&src) {
            let (of, ob) = tree_stats(&src);
            let (nf, nb) = if is_link(&dest) {
                (u64::MAX, u64::MAX)
            } else {
                tree_stats(&dest)
            };
            if nf < of || nb < ob {
                report.kept.push(format!(
                    "{item}: the new copy has {nf} files / {nb} bytes, the old {of} / {ob}"
                ));
                continue;
            }
        }
        let _ = step("delete", &src);
        match retry_while_held(&deadline, || remove_item(&src)) {
            Ok(()) => report.removed.push(item.clone()),
            Err(e) => report.kept.push(format!("{item}: {e}")),
        }
    }
    let prefix = backup_prefix();
    let recreated = RECREATED.iter().map(|s| (*s).to_owned());
    for name in best_effort_items(&old).into_iter().chain(recreated) {
        let p = old.join(&name);
        if !p.exists() {
            continue;
        }
        // A pre-upgrade copy goes only when the new folder has it whole.
        if name.starts_with(&prefix) {
            let size = |p: &Path| fs::metadata(p).map(|m| m.len()).ok();
            if size(&root.join(&name)) != size(&p) {
                report
                    .kept
                    .push(format!("{name}: missing from the new folder"));
                continue;
            }
        }
        let _ = step("delete", &p);
        if retry_while_held(&deadline, || remove_item(&p)).is_ok() {
            report.removed.push(name);
        }
    }
    report.removed_root = fs::remove_dir(&old).is_ok();
    let _ = fs::remove_file(&marker_path);
    Some(report)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    thread_local! {
        /// What was about to happen, and to which file.
        static STEPS: RefCell<Vec<(&'static str, PathBuf)>> = RefCell::default();
        /// The name of a file that cannot be flushed.
        static REFUSED: RefCell<Option<&'static str>> = RefCell::default();
    }

    pub(super) fn step(what: &'static str, path: &Path) -> std::io::Result<()> {
        STEPS.with_borrow_mut(|s| s.push((what, path.to_path_buf())));
        let name = path.file_name().and_then(|n| n.to_str());
        match REFUSED.with_borrow(|r| what == "flush" && r.is_some() && *r == name) {
            true => Err(std::io::Error::from_raw_os_error(1)),
            false => Ok(()),
        }
    }

    /// Every file under `dir`, no folders.
    fn all_files(dir: &Path) -> Vec<PathBuf> {
        let mut all = Vec::new();
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            match e.file_type().unwrap().is_dir() {
                true => all.extend(all_files(&e.path())),
                false => all.push(e.path()),
            }
        }
        all
    }

    fn write(p: &Path, bytes: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    fn fake_root(root: &Path) {
        write(&root.join(DB_FILE), b"sqlite db bytes");
        write(&root.join(format!("{DB_FILE}-wal")), b"wal");
        write(&root.join("audio/01ABC/playback.flac"), &[7u8; 5000]);
        write(&root.join("audio/01ABC/words.json"), b"{}");
        write(&root.join("models/nvidia/x/y.gguf"), &[1u8; 3000]);
        write(
            &root.join("engine/nemo-speech-0.2.0/bin/nemo-speech.exe"),
            b"MZ",
        );
        write(&root.join("logs/diarist.log"), b"line\n");
        write(&root.join("EBWebView/Default/prefs"), b"x");
        write(&root.join("unrelated.txt"), b"keep me");
    }

    fn backup(from: PathBuf) -> impl Fn(&Path) -> Result<()> {
        move |dest: &Path| {
            fs::copy(from.join(DB_FILE), dest)?;
            Ok(())
        }
    }

    #[test]
    fn moves_copies_verifies_and_cleans_up_only_what_it_copied() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new place"));
        fake_root(&old);

        let plan = plan_move(&old, &new).unwrap();
        assert_eq!(plan.files, 5, "{plan:?}"); // db + flac + json + gguf + exe (logs: best effort)
        assert_eq!(plan.bytes, 15 + 5000 + 2 + 3000 + 2);
        let mut last = (0, 0);
        let report = copy_data(&plan, &backup(old.clone()), &mut |d, t| last = (d, t)).unwrap();
        assert_eq!((report.files, report.bytes), (plan.files, plan.bytes));
        assert_eq!(last, (plan.bytes, plan.bytes));
        assert_eq!(
            fs::read(new.join("audio/01ABC/playback.flac")).unwrap(),
            vec![7u8; 5000]
        );
        assert!(new.join(DB_FILE).is_file());
        assert!(!new.join("EBWebView").exists() && !new.join("unrelated.txt").exists());
        assert_eq!(pending_move(&new), Some(old.clone()));

        // Next launch from the new root.
        let r = finish_pending_move(&new).unwrap();
        assert!(r.kept.is_empty(), "{r:?}");
        for item in [
            DB_FILE,
            "diarist.db-wal",
            "audio",
            "models",
            "engine",
            "logs",
            "EBWebView",
        ] {
            assert!(r.removed.iter().any(|x| x == item), "{item}: {r:?}");
            assert!(!old.join(item).exists(), "{item}");
        }
        // Something we did not copy stays, so the old folder stays too.
        assert_eq!(fs::read(old.join("unrelated.txt")).unwrap(), b"keep me");
        assert!(!r.removed_root);
        assert!(!new.join(MOVE_MARKER).exists());
        assert!(finish_pending_move(&new).is_none());
        // The new copy is intact.
        assert_eq!(fs::read(new.join("logs/diarist.log")).unwrap(), b"line\n");
    }

    /// Windows writes what it copies some time later. After a power cut a file
    /// can have its size and nothing in it, so the old one stays until then.
    #[test]
    fn nothing_is_deleted_before_its_copy_is_on_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fake_root(&old);
        write(&old.join(format!("{DB_FILE}.bak-5")), b"old schema copy");
        write(&old.join(".window-state.json"), b"{}");
        // One that may not be written to, as some tools leave their models.
        let model = |root: &Path| root.join("models/nvidia/x/y.gguf");
        let allow_writing = |root: &Path, is_allowed: bool| {
            let mut allowed = fs::metadata(model(root)).unwrap().permissions();
            allowed.set_readonly(!is_allowed);
            fs::set_permissions(model(root), allowed).unwrap();
        };
        allow_writing(&old, false);

        let plan = plan_move(&old, &new).unwrap();
        copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
        let copy = fs::metadata(model(&new)).unwrap();
        assert!(copy.permissions().readonly());
        let copied = all_files(&new);
        assert!(copied.len() >= 9, "{copied:?}");
        STEPS.with_borrow(|steps| {
            let flushed = |p: &Path| steps.iter().position(|s| s.0 == "flush" && s.1 == p);
            // What makes the new folder count comes last.
            let last = flushed(&new.join(MOVE_MARKER)).expect("the marker is flushed");
            assert_eq!(last, steps.len() - 1, "{steps:?}");
            for file in &copied {
                assert!(flushed(file).is_some(), "{}: {steps:?}", file.display());
            }
        });

        // The next launch, which may be the first after a power cut.
        STEPS.with_borrow_mut(Vec::clear);
        allow_writing(&old, true);
        allow_writing(&new, true);
        assert!(finish_pending_move(&new).is_some());
        STEPS.with_borrow(|steps| {
            assert!(steps.len() >= 6 && steps.iter().all(|s| s.0 == "delete"));
        });
    }

    /// The power went before the registry had the new folder, and the user went on
    /// in the old one. If the new one is used after all, the marker in it is old.
    #[test]
    fn a_database_that_was_used_after_the_move_stays() {
        let dir = tempfile::tempdir().unwrap();
        for (i, (written, minutes, stays)) in [
            // The app that copied closes it when it restarts.
            (DB_FILE, 1, false),
            (DB_FILE, 60, true),
            // What was written last can be in the log beside it only.
            ("diarist.db-wal", 60, true),
        ]
        .into_iter()
        .enumerate()
        {
            let root = |name: &str| dir.path().join(format!("{name}{i}"));
            let (old, new) = (root("old"), root("new"));
            fake_root(&old);
            let plan = plan_move(&old, &new).unwrap();
            copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
            let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60 * minutes);
            let file = fs::OpenOptions::new().write(true).open(old.join(written));
            file.unwrap().set_modified(later).unwrap();
            let before = all_files(&old);
            let r = finish_pending_move(&new).unwrap();
            let about = format!("{written} {minutes}: {r:?}");
            assert_eq!(all_files(&old) == before, stays, "{about}");
            assert_eq!(r.removed.is_empty(), stays, "{about}");
            assert_eq!(r.kept.len(), usize::from(stays), "{about}");
            // The user reads that it was left, and that it can have more.
            let said = r.kept.iter().all(|k| k.contains("may hold newer meetings"));
            assert!(said, "{about}");
            // Decided once and for all.
            assert!(finish_pending_move(&new).is_none(), "{about}");
        }
    }

    /// Some network folders and virtual drives do.
    #[test]
    fn a_folder_that_refuses_a_flush_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fake_root(&old);
        for name in [DB_FILE, "playback.flac", MOVE_MARKER] {
            REFUSED.set(Some(name));
            let plan = plan_move(&old, &new).unwrap();
            let refused = copy_data(&plan, &backup(old.clone()), &mut |_, _| {});
            let why = refused.unwrap_err().to_string();
            assert!(why.contains(name) && why.contains("another drive"), "{why}");
            assert!(!new.exists(), "{name}: the copy is removed");
            assert!(old.join("audio/01ABC/playback.flac").is_file());
        }
        // Without the copy from before an upgrade the move goes on, and the old
        // one stays.
        write(&old.join(format!("{DB_FILE}.bak-5")), b"old schema copy");
        REFUSED.set(Some("diarist.db.bak-5"));
        let plan = plan_move(&old, &new).unwrap();
        copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
        REFUSED.set(None);
        let r = finish_pending_move(&new).unwrap();
        assert!(r.kept.iter().any(|k| k.contains("bak-5")), "{r:?}");
        assert!(old.join("diarist.db.bak-5").is_file());
    }

    #[test]
    fn the_pre_upgrade_database_copy_moves_with_the_data() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fake_root(&old);
        fs::remove_file(old.join("unrelated.txt")).unwrap();
        write(&old.join(format!("{DB_FILE}.bak-1")), b"old schema copy");
        write(&old.join(format!("{DB_FILE}.bak-1.tmp")), b"half");
        assert_eq!(
            best_effort_items(&old),
            ["logs", ".window-state.json", "diarist.db.bak-1"]
        );
        let plan = plan_move(&old, &new).unwrap();
        copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
        assert_eq!(
            fs::read(new.join("diarist.db.bak-1")).unwrap(),
            b"old schema copy"
        );
        assert!(!new.join("diarist.db.bak-1.tmp").exists());
        // A stray .tmp is not ours to move; without it the old folder goes.
        fs::remove_file(old.join(format!("{DB_FILE}.bak-1.tmp"))).unwrap();
        let r = finish_pending_move(&new).unwrap();
        assert!(r.removed.iter().any(|x| x == "diarist.db.bak-1"), "{r:?}");
        assert!(r.removed_root, "{r:?}");
        assert!(!old.exists());
    }

    #[test]
    fn a_pre_upgrade_copy_missing_from_the_new_folder_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fake_root(&old);
        write(&old.join(format!("{DB_FILE}.bak-1")), b"old schema copy");
        let plan = plan_move(&old, &new).unwrap();
        copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
        fs::remove_file(new.join("diarist.db.bak-1")).unwrap();
        let r = finish_pending_move(&new).unwrap();
        assert!(
            r.kept.iter().any(|k| k.starts_with("diarist.db.bak-1")),
            "{r:?}"
        );
        assert!(old.join("diarist.db.bak-1").is_file());
    }

    #[test]
    fn an_old_root_with_only_our_items_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fake_root(&old);
        fs::remove_file(old.join("unrelated.txt")).unwrap();
        let plan = plan_move(&old, &new).unwrap();
        copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
        let r = finish_pending_move(&new).unwrap();
        assert!(r.removed_root, "{r:?}");
        assert!(!old.exists());
    }

    #[test]
    fn a_shrunken_copy_keeps_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        fake_root(&old);
        let plan = plan_move(&old, &new).unwrap();
        copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
        fs::remove_file(new.join("audio/01ABC/playback.flac")).unwrap();
        let r = finish_pending_move(&new).unwrap();
        assert!(r.kept.iter().any(|k| k.starts_with("audio")), "{r:?}");
        assert!(old.join("audio/01ABC/playback.flac").is_file());
        assert!(!old.join("models").exists());
    }

    #[test]
    fn rejects_bad_destinations_and_cleans_a_failed_copy() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        fake_root(&old);
        assert!(plan_move(&old, &old).is_err());
        assert!(plan_move(&old, &old.join("audio").join("x")).is_err());
        assert!(
            plan_move(&old, dir.path()).is_err(),
            "contains the old root"
        );
        assert!(plan_move(&old, Path::new("relative")).is_err());
        let full = dir.path().join("full");
        write(&full.join("something"), b"1");
        assert!(plan_move(&old, &full).is_err());

        let new = dir.path().join("new");
        let plan = plan_move(&old, &new).unwrap();
        let failing = |_: &Path| -> Result<()> { Err(err("backup refused")) };
        assert!(copy_data(&plan, &failing, &mut |_, _| {}).is_err());
        assert!(!new.exists(), "the partial copy is removed");
        assert!(old.join(DB_FILE).is_file());
    }

    #[test]
    fn links_are_recreated_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        let shared = dir.path().join("shared-models");
        write(&shared.join("big.gguf"), &[3u8; 4000]);
        write(&old.join(DB_FILE), b"db");
        fs::create_dir_all(&old).unwrap();
        if copy_link_for_test(&shared, &old.join("models")).is_err() {
            return; // no way to create a link here
        }
        let plan = plan_move(&old, &new).unwrap();
        assert_eq!(plan.bytes, 2, "the link's target is not counted");
        let report = copy_data(&plan, &backup(old.clone()), &mut |_, _| {}).unwrap();
        assert_eq!(report.links, 1);
        assert!(is_link(&new.join("models")));
        assert_eq!(fs::read(new.join("models/big.gguf")).unwrap().len(), 4000);
        let r = finish_pending_move(&new).unwrap();
        assert!(r.removed.iter().any(|x| x == "models"), "{r:?}");
        // The link went, its target did not.
        assert!(!old.join("models").exists());
        assert!(shared.join("big.gguf").is_file());
        remove_item(&new.join("models")).unwrap();
        assert!(shared.join("big.gguf").is_file());
    }

    /// A move into a folder longer than `MAX_PATH`, with the database
    /// copied as the app does it (`move_data_root`: the store's backup, then
    /// a check that the copy opens with the same meetings) and a linked
    /// `engine` folder recreated there.
    #[cfg(windows)]
    #[test]
    fn moves_into_a_folder_longer_than_max_path() {
        use crate::store::{NewMeeting, RunStore, SqliteStore, Store};
        use crate::types::{MeetingStatus, Source};
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        let new = crate::engine::process::long_test_dir(&dir.path().join("new"), 264);
        fs::remove_dir(&new).unwrap(); // a new folder, as Move data folder makes it
        let store = SqliteStore::open(old.join(DB_FILE)).unwrap();
        store
            .create_meeting(NewMeeting {
                title: "Moved".into(),
                source: Source::File,
                source_path: None,
                language: "en".into(),
                diarize_mic: false,
                started_at: 1_700_000_000_000,
                status: MeetingStatus::Done,
            })
            .unwrap();
        write(&old.join("audio/01ABC/playback.flac"), &[7u8; 5000]);
        let shared = dir.path().join("shared-engine");
        write(&shared.join("bin/nemo-speech.exe"), b"MZ");
        if copy_link_for_test(&shared, &old.join("engine")).is_err() {
            return; // no way to create a link here
        }
        let plan = plan_move(&old, &new).unwrap();
        let backup = |dest: &Path| -> Result<()> {
            store.backup(dest)?;
            let copy = SqliteStore::open(dest)?;
            assert_eq!(copy.list_meetings()?.len(), store.list_meetings()?.len());
            Ok(())
        };
        let report = copy_data(&plan, &backup, &mut |_, _| {}).unwrap();
        assert_eq!(report.links, 1);
        let copy = SqliteStore::open(new.join(DB_FILE)).unwrap();
        assert_eq!(copy.list_meetings().unwrap()[0].title, "Moved");
        assert_eq!(
            fs::read(new.join("audio/01ABC/playback.flac"))
                .unwrap()
                .len(),
            5000
        );
        assert!(is_link(&new.join("engine")));
        assert!(new.join("engine/bin/nemo-speech.exe").is_file());
        assert!(new.join(MOVE_MARKER).is_file());
        // Remove the link itself, never what it points to.
        remove_item(&new.join("engine")).unwrap();
        assert!(shared.join("bin/nemo-speech.exe").is_file());
    }

    fn copy_link_for_test(target: &Path, link: &Path) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .arg("/c")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .output()?
                .status
                .success();
            if ok {
                Ok(())
            } else {
                Err(std::io::Error::other("mklink failed"))
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
    }
}
