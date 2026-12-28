//! What the user reads when the database cannot be opened: what is wrong, that
//! nothing is lost, and what to do. SQLite names the first cause it meets, so
//! the file and its folder are looked at, too.

use std::fs::OpenOptions;
use std::path::Path;

use super::{migration_backup_prefix, SqliteStore, StoreError, MIGRATIONS};
use crate::models::free_disk_bytes;

const AS_THEY_WERE: &str = "Your recordings and transcripts are as they were.";

impl SqliteStore {
    /// Why [`SqliteStore::open`] failed for `db`, in the user's words.
    pub fn why_not_opened(db: &Path, error: &StoreError) -> String {
        let folder = db.parent().unwrap_or(db);
        let why = error.to_string();
        let is_read_only = || std::fs::metadata(db).is_ok_and(|m| m.permissions().readonly());
        let (what, then) = if why.contains("is newer than this build supports") {
            (
                format!(
                    "A newer version of Diarist has changed the database in {}, and this version \
                     cannot read it.",
                    folder.display()
                ),
                newer(db),
            )
        } else if error.is_locked() {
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
            (
                format!("Diarist may not write to its folder {}.", folder.display()),
                "Allow your Windows account to change this folder (Properties, Security), or \
                 allow Diarist in Windows Security if it protects the folder, then start Diarist \
                 again."
                    .into(),
            )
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
    // The copy the newer version made before it changed anything.
    let copies = (1..=MIGRATIONS.len()).rev();
    let mut copies = copies.map(|v| format!("{}{v}", migration_backup_prefix(db)));
    let Some(copy) = copies.find(|name| db.with_file_name(name).is_file()) else {
        return again.into();
    };
    let name = db.file_name().unwrap_or_default().to_string_lossy();
    format!(
        "{again}\n\nOr go back to what you had before. What you recorded or corrected since is \
         missing then:\n1. Move {name}, {name}-wal and {name}-shm, all that are there, to another \
         folder.\n2. Copy {copy} and name the copy {name}.\n3. Start Diarist again."
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rusqlite::Connection;

    use super::super::user_version;
    use super::*;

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

    /// What the user reads when `db` cannot be opened.
    fn refused(db: &Path) -> String {
        let error = SqliteStore::open(db).err().expect("it opens");
        let text = SqliteStore::why_not_opened(db, &error);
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
            // An upgraded one may still open, and then it is not refused.
            let text = SqliteStore::open(&db)
                .err()
                .map(|e| SqliteStore::why_not_opened(&db, &e));
            set(false);
            assert!(text.is_some() || version > 5);
            if let Some(text) = text {
                has(&text, &["is read-only", "clear Read-only", AS_THEY_WERE]);
            }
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
        let error = SqliteStore::open(&db).err();
        let text = error.map(|e| SqliteStore::why_not_opened(&db, &e));
        rule(&["/remove:d", "*S-1-1-0"]);
        let text = text.expect("it opens");
        has(
            &text,
            &["may not write to its folder", "Allow your Windows"],
        );
        SqliteStore::open(&db).unwrap();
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

    #[test]
    fn another_cause_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diarist.db");
        std::fs::write(&db, "this is not a database, and it is long enough to tell").unwrap();
        has(&refused(&db), &["cannot be opened", "not a database"]);
    }
}
