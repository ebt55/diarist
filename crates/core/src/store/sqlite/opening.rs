//! What the user reads when the database cannot be opened: what is wrong, that
//! nothing is lost, and what to do. SQLite names the first cause it meets, so
//! the file and its folder are looked at, too.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;

use rusqlite::Connection;

use super::{
    migration_backup_prefix, sqlite_path, SqliteStore, StoreError, StoreResult, MIGRATIONS,
};
use crate::models::free_disk_bytes;

const AS_THEY_WERE: &str = "Your recordings and transcripts are as they were.";
/// `ERROR_SHARING_VIOLATION`.
const HELD: Option<i32> = Some(32);

impl SqliteStore {
    /// The store, or an error if its database can only be read. SQLite opens such
    /// a file all the same: to list and export that is enough, but not to record,
    /// where each change would fail on its own.
    pub fn writable(self) -> StoreResult<Self> {
        let is_read_only = self.lock()?.is_readonly(rusqlite::MAIN_DB)?;
        if is_read_only {
            return Err(StoreError::Backend("the database is read-only".into()));
        }
        Ok(self)
    }

    /// Why nothing could be made in the data folder `root`, in the user's words.
    pub fn why_not_reached(root: &Path, error: &std::io::Error) -> String {
        let drive = root.ancestors().last().unwrap_or(root);
        if error.kind() == ErrorKind::PermissionDenied {
            let (what, then) = not_allowed("folder", root);
            format!("{what} {AS_THEY_WERE}\n\n{then}")
        } else if error.kind() == ErrorKind::NotFound || !drive.exists() {
            format!(
                "Diarist cannot reach its data folder {}. If it is on another drive, connect the \
                 drive, then start Diarist again.",
                root.display()
            )
        } else {
            format!(
                "Diarist cannot create its folders in {} ({error}).",
                root.display()
            )
        }
    }

    /// Why [`SqliteStore::open`] failed for `db`, or [`SqliteStore::writable`],
    /// in the user's words.
    pub fn why_not_opened(db: &Path, error: &StoreError) -> String {
        let folder = db.parent().unwrap_or(db);
        let why = error.to_string();
        if ["not a database", "malformed"]
            .iter()
            .any(|s| why.contains(s))
        {
            return format!(
                "The database {} is damaged. The recordings in {} have not been touched.\n\n{}",
                db.display(),
                folder.join("audio").display(),
                damaged(db)
            );
        }
        let is_read_only = || std::fs::metadata(db).is_ok_and(|m| m.permissions().readonly());
        // One that another program shares with nobody, or only to read.
        let refused = OpenOptions::new().read(true).write(true).open(db).err();
        let is_held = refused.as_ref().is_some_and(|e| e.raw_os_error() == HELD);
        let is_denied = refused.is_some_and(|e| e.kind() == ErrorKind::PermissionDenied);
        let (what, then) = if why.contains("is newer than this build supports") {
            (
                format!(
                    "A newer version of Diarist has changed the database in {}, and this version \
                     cannot read it.",
                    folder.display()
                ),
                newer(db),
            )
        } else if error.is_locked() || is_held {
            (
                format!("Another program is using the database {}.", db.display()),
                "Close that program (a backup or sync program, for example, or Diarist's \
                 command line), then start Diarist again."
                    .into(),
            )
        } else if is_read_only() {
            (
                format!("The database {} is read-only.", db.display()),
                "Open its Properties in File Explorer, clear Read-only, then start Diarist again."
                    .into(),
            )
        } else if !takes_files(folder) {
            not_allowed("folder", folder)
        } else if is_denied {
            not_allowed("file", db)
        } else if why.contains("is full") || has_no_room(db, folder) {
            (
                format!("The drive with the folder {} is full.", folder.display()),
                format!(
                    "Free at least {} MB, then start Diarist again. A new version first makes a \
                     copy of the database.",
                    room_for(db) >> 20
                ),
            )
        } else {
            (
                format!("The database {} cannot be opened ({why}).", db.display()),
                "Restart the PC, then start Diarist again.".into(),
            )
        };
        format!("{what} {AS_THEY_WERE}\n\n{then}")
    }
}

/// What is wrong, and what to do, if Windows does not let Diarist write to `at`,
/// its `what`.
fn not_allowed(what: &str, at: &Path) -> (String, String) {
    (
        format!("Diarist may not write to its {what} {}.", at.display()),
        format!(
            "Allow your Windows account to change this {what} (Properties, Security), or allow \
             Diarist in Windows Security if it protects the folder, then start Diarist again."
        ),
    )
}

/// Room for the copy, what the upgrade writes and the log.
fn room_for(db: &Path) -> u64 {
    2 * std::fs::metadata(db).map_or(0, |m| m.len()) + (64 << 20)
}

fn has_no_room(db: &Path, folder: &Path) -> bool {
    free_disk_bytes(folder).is_some_and(|free| free < room_for(db))
}

/// SQLite needs files of its own beside the database.
fn takes_files(folder: &Path) -> bool {
    let probe = folder.join("diarist.db.probe");
    let mut options = OpenOptions::new();
    let is_made = options.write(true).create(true).open(&probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    is_made
}

/// What to do with a database that a newer version has upgraded.
fn newer(db: &Path) -> String {
    let again = "Install that version again: everything is there.";
    match copies(db).next() {
        None => again.into(),
        Some(copy) => format!(
            "{again}\n\nOr go back to what you had before. What you recorded or corrected since is \
             missing then:\n{}",
            replace(db, &copy)
        ),
    }
}

/// Whether a database can be read to its end.
pub(super) fn is_whole(db: &Path) -> bool {
    let check =
        |conn: Connection| conn.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0));
    let checked = Connection::open(sqlite_path(db)).and_then(check);
    checked.is_ok_and(|answer| answer == "ok")
}

/// What to do with a database that cannot be read any more.
fn damaged(db: &Path) -> String {
    // An upgrade can be the first to meet the damage, and its copy has it, too.
    match copies(db).find(|copy| is_whole(&db.with_file_name(copy))) {
        Some(copy) => format!(
            "Go back to the copy that Diarist made before an update. What you recorded or \
             corrected since is missing then:\n{}",
            replace(db, &copy)
        ),
        None => format!(
            "There is no earlier copy beside it that can be read.\n{}\n2. If you have a backup of this folder, copy \
             the files with these names from it.\n3. Start Diarist again. Without a backup its \
             library is empty then, and you can import the recordings again.",
            put_away(db)
        ),
    }
}

/// The copies beside `db` that this version can read, made before an upgrade
/// changed anything, the newest first.
fn copies(db: &Path) -> impl Iterator<Item = String> + '_ {
    let copies = (1..=MIGRATIONS.len()).rev();
    copies
        .map(move |v| format!("{}{v}", migration_backup_prefix(db)))
        .filter(move |name| db.with_file_name(name).is_file())
}

fn name(db: &Path) -> String {
    db.file_name().unwrap_or_default().to_string_lossy().into()
}

/// The first step before another file can take the place of `db`.
fn put_away(db: &Path) -> String {
    let name = name(db);
    format!("1. Move {name}, {name}-wal and {name}-shm, all that are there, to another folder.")
}

/// The steps that put `copy` in the place of `db`.
fn replace(db: &Path, copy: &str) -> String {
    format!(
        "{}\n2. Copy {copy} and name the copy {}.\n3. Start Diarist again.",
        put_away(db),
        name(db)
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rusqlite::Connection;

    use super::super::user_version;
    use super::*;
    use crate::store::Store;

    /// A database of an earlier version, or of a later one.
    fn at_version(dir: &Path, version: usize) -> PathBuf {
        let db = dir.join("diarist.db");
        let conn = Connection::open(&db).unwrap();
        let _: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        for (_, sql) in MIGRATIONS.iter().take(version) {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", version as u32)
            .unwrap();
        db
    }

    /// Opens `db` as the app does.
    fn why(db: &Path) -> Option<String> {
        let opened = SqliteStore::open(db).and_then(SqliteStore::writable);
        let error = opened.err()?;
        Some(SqliteStore::why_not_opened(db, &error))
    }

    /// What the user reads when `db` cannot be opened.
    fn refused(db: &Path) -> String {
        let text = why(db).expect("it opens");
        assert!(text.contains(AS_THEY_WERE), "{text}");
        assert!(text.contains(&db.parent().unwrap().display().to_string()));
        text
    }

    fn has(text: &str, parts: &[&str]) {
        for part in parts {
            assert!(text.contains(part), "{part:?} is not in: {text}");
        }
    }

    #[test]
    fn another_program_has_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = at_version(dir.path(), 5);
        let other = Connection::open(&db).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let text = refused(&db);
        has(&text, &["Another program is using", "Close that program"]);
        other.execute_batch("ROLLBACK").unwrap();
        assert_eq!(user_version(&other).unwrap(), 5);
        drop(other);
        SqliteStore::open(&db).unwrap();
    }

    /// A backup, for example. SQLite only says that it cannot open such a file,
    /// or opens it to read.
    #[cfg(windows)]
    #[test]
    fn another_program_shares_the_database_with_nobody() {
        use std::os::windows::fs::OpenOptionsExt;
        const TO_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        for version in [5, MIGRATIONS.len()] {
            let db = at_version(dir.path(), version);
            for shared in [0, TO_READ] {
                let mut options = OpenOptions::new();
                let other = options.read(true).share_mode(shared).open(&db).unwrap();
                has(
                    &refused(&db),
                    &["Another program is using", "Close that program"],
                );
                drop(other);
            }
            assert_eq!(why(&db), None);
            std::fs::remove_file(&db).unwrap();
        }
    }

    #[test]
    fn the_database_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        for version in [5, MIGRATIONS.len()] {
            let db = at_version(dir.path(), version);
            let set = |is_read_only: bool| {
                let mut p = std::fs::metadata(&db).unwrap().permissions();
                p.set_readonly(is_read_only);
                std::fs::set_permissions(&db, p).unwrap();
            };
            set(true);
            let text = why(&db);
            // The command line may read one that needs no upgrade.
            let read = SqliteStore::open(&db).and_then(|store| store.list_meetings());
            set(false);
            let text = text.expect("it opens");
            has(&text, &["is read-only", "clear Read-only", AS_THEY_WERE]);
            assert_eq!(read.is_ok(), version == MIGRATIONS.len());
            std::fs::remove_file(&db).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_folder_takes_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = at_version(dir.path(), 5);
        // Nobody may add a file.
        let rule = |rule: &[&str]| {
            let mut icacls = std::process::Command::new("icacls");
            let done = icacls.arg(dir.path()).args(rule).output().unwrap();
            assert!(done.status.success());
        };
        rule(&["/deny", "*S-1-1-0:(WD,AD)"]);
        let text = why(&db);
        // Nor can the app make what it needs before it opens the database.
        let made = std::fs::create_dir_all(dir.path().join("logs"));
        rule(&["/remove:d", "*S-1-1-0"]);
        // An administrator's shell may make folders there all the same (GitHub's does).
        let made = made.err();
        let denied = made.unwrap_or_else(|| std::io::ErrorKind::PermissionDenied.into());
        let at_first = SqliteStore::why_not_reached(dir.path(), &denied);
        assert_eq!(text.as_deref(), Some(at_first.as_str()));
        has(
            &at_first,
            &["may not write to its folder", "Allow your Windows"],
        );
        assert_eq!(why(&db), None);
    }

    /// The file alone can be forbidden, too.
    #[cfg(windows)]
    #[test]
    fn the_database_may_not_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let db = at_version(dir.path(), MIGRATIONS.len());
        let rule = |rule: &[&str]| {
            let mut icacls = std::process::Command::new("icacls");
            let done = icacls.arg(&db).args(rule).output().unwrap();
            assert!(done.status.success());
        };
        rule(&["/deny", "*S-1-1-0:(WD,AD)"]);
        let text = why(&db);
        rule(&["/remove:d", "*S-1-1-0"]);
        has(
            &text.expect("it opens"),
            &["may not write to its file", "Allow your Windows"],
        );
        assert_eq!(why(&db), None);
    }

    /// The upgrade is the first to meet the damage: its own copy has it, too,
    /// so the older one stays.
    #[test]
    fn the_last_good_copy_of_a_damaged_database_stays() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("diarist.db.bak-3");
        std::fs::rename(at_version(dir.path(), 3), &good).unwrap();
        let before = std::fs::read(&good).unwrap();
        let db = at_version(dir.path(), 5);
        let page: u32 = Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = 'speakers'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let mut bytes = std::fs::read(&db).unwrap();
        let end = page as usize * 4_096;
        bytes[end - 4_096..end].fill(0x5a);
        std::fs::write(&db, bytes).unwrap();
        // Twice: nobody has done anything about it yet.
        for _ in 0..2 {
            let text = why(&db).expect("it opens");
            has(&text, &["is damaged", "Copy diarist.db.bak-3 and name"]);
            assert_eq!(std::fs::read(&good).unwrap(), before);
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_drive_is_not_connected() {
        let drives = ('D'..='Z').map(|c| PathBuf::from(format!("{c}:\\")));
        let Some(drive) = drives.into_iter().find(|d| !d.exists()) else {
            return;
        };
        let root = drive.join("Diarist");
        let error = std::fs::create_dir_all(root.join("logs")).unwrap_err();
        assert_eq!(
            SqliteStore::why_not_reached(&root, &error),
            format!(
                "Diarist cannot reach its data folder {}. If it is on another drive, connect the \
                 drive, then start Diarist again.",
                root.display()
            )
        );
        // Another cause is named.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("logs"), "a file has the name").unwrap();
        let error = std::fs::create_dir_all(dir.path().join("logs")).unwrap_err();
        let text = SqliteStore::why_not_reached(dir.path(), &error);
        has(&text, &["cannot create", &error.to_string()]);
    }

    #[test]
    fn the_drive_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let db = at_version(dir.path(), 5);
        // SQLite says the same of a file that may not grow.
        let conn = Connection::open(&db).unwrap();
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        conn.pragma_update(None, "max_page_count", pages).unwrap();
        let error = conn
            .execute("CREATE TABLE more AS SELECT zeroblob(1000000)", [])
            .unwrap_err();
        let text = SqliteStore::why_not_opened(&db, &error.into());
        has(&text, &["is full", "Free at least 64 MB", AS_THEY_WERE]);
    }

    #[test]
    fn a_newer_version_has_changed_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = at_version(dir.path(), MIGRATIONS.len() + 1);
        let text = refused(&db);
        has(&text, &["A newer version", "Install that version again"]);
        assert!(!text.contains("Or go back"), "there is no copy: {text}");
        // The newest copy this version can read.
        for version in [3, 5, MIGRATIONS.len() + 1] {
            let name = format!("diarist.db.bak-{version}");
            std::fs::write(dir.path().join(name), "a copy").unwrap();
        }
        let text = refused(&db);
        has(
            &text,
            &[
                "Install that version again",
                "missing then",
                "Move diarist.db, diarist.db-wal and diarist.db-shm",
                "Copy diarist.db.bak-5 and name the copy diarist.db",
            ],
        );
    }

    /// Nothing says that all is as it was, and a restart does not help.
    #[test]
    fn the_database_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        let copy = |version: usize| dir.path().join(format!("diarist.db.bak-{version}"));
        // All of its first page is something else, or what follows the header.
        let damage = |file: &Path, from: usize| {
            let mut bytes = std::fs::read(file).unwrap();
            bytes[from..4_096].fill(0x5a);
            std::fs::write(file, bytes).unwrap();
        };
        let text = |copy: Option<&str>| {
            let text = why(&db).expect("it opens");
            let audio = dir.path().join("audio").display().to_string();
            has(&text, &["is damaged", &audio, "have not been touched"]);
            has(
                &text,
                &["Move diarist.db, diarist.db-wal and diarist.db-shm"],
            );
            for wrong in ["as they were", "Restart the PC", "Install that version"] {
                assert!(!text.contains(wrong), "{text}");
            }
            if let Some(copy) = copy {
                let step = format!("Copy {copy} and name the copy diarist.db");
                has(&text, &[&step, "missing then"]);
            }
            text
        };
        for from in [0, 100] {
            std::fs::rename(at_version(dir.path(), 3), copy(3)).unwrap();
            std::fs::rename(at_version(dir.path(), 5), copy(5)).unwrap();
            drop(SqliteStore::open(&db).unwrap());
            damage(&db, from);
            text(Some("diarist.db.bak-5"));
            // Made of a database that was damaged already.
            damage(&copy(5), from);
            text(Some("diarist.db.bak-3"));
            std::fs::remove_file(copy(3)).unwrap();
            has(&text(None), &["no earlier copy", "Without a backup"]);
            std::fs::remove_file(copy(5)).unwrap();
            std::fs::remove_file(&db).unwrap();
        }
    }

    #[test]
    fn another_cause_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let db = at_version(dir.path(), MIGRATIONS.len());
        let error = StoreError::Backend("disk I/O error".into());
        let text = SqliteStore::why_not_opened(&db, &error);
        has(&text, &["cannot be opened (storage error: disk I/O error)"]);
        has(&text, &["Restart the PC", AS_THEY_WERE]);
    }
}
