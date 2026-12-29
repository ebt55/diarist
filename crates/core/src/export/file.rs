//! Writing an export to the disk.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

/// Writes `text` to `path`, whose folder is made if it is not there. An export
/// that is there already is only replaced by a whole one: a full disk costs
/// nothing. Errors name the file.
pub fn write_file(path: &Path, text: &str) -> io::Result<()> {
    replace(path, |f| io::Write::write_all(f, text.as_bytes()))
}

fn replace(path: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let named = |what: &str, at: &Path, e: io::Error| {
        io::Error::new(e.kind(), format!("cannot {what} {}: {e}", at.display()))
    };
    let dir = path.parent().unwrap_or(Path::new(""));
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir).map_err(|e| named("create", dir, e))?;
    }
    // Beside it, so that it can be renamed, and with a name of its own: the
    // one of the file can be as long as names may be.
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let new = dir.join(format!(".diarist-{}-{n}.part", std::process::id()));
    let write = || {
        let mut f = File::create_new(&new)?;
        fill(&mut f)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&new, path).map_err(|e| match e.kind() {
            // The folder is not at fault: the new file could be written there.
            io::ErrorKind::PermissionDenied if path.is_file() => {
                let why = format!("it may be read-only or open in another program ({e})");
                io::Error::new(e.kind(), why)
            }
            _ => e,
        })
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&new);
        named("write", path, e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let all = std::fs::read_dir(dir).unwrap();
        let mut names: Vec<String> = all
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_is_replaced_as_a_whole() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("new").join("folder");
        let path = dir.join("Größe – 会議.md");
        write_file(&path, "a long first text\n").unwrap();
        write_file(&path, "second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
        assert_eq!(names(&dir), ["Größe – 会議.md"]);
    }

    /// The disk is full after some of it.
    #[test]
    fn a_write_that_fails_half_way_costs_nothing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("t.md");
        let full = |f: &mut File| {
            io::Write::write_all(f, b"half of")?;
            Err(io::ErrorKind::StorageFull.into())
        };
        let e = replace(&path, full).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        assert!(e.to_string().contains(path.to_str().unwrap()), "{e}");
        assert_eq!(names(root.path()), [""; 0]);

        write_file(&path, "the first\n").unwrap();
        replace(&path, full).unwrap_err();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "the first\n");
        assert_eq!(names(root.path()), ["t.md"]);
    }

    #[test]
    fn an_error_names_the_file_or_the_folder() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        write_file(&file, "x").unwrap();
        // A folder is there, and a file is where the folder should be.
        let inside = file.join("t.md");
        for (to, named) in [(root.path(), root.path()), (&inside, &file)] {
            let e = write_file(to, "y").unwrap_err().to_string();
            assert!(e.starts_with("cannot "), "{e}");
            assert!(e.contains(named.to_str().unwrap()), "{e}");
        }
        assert_eq!(names(root.path()), ["file"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
    }

    /// The folder is not at fault, so the error says what can be.
    #[cfg(windows)]
    #[test]
    fn a_file_that_cannot_be_replaced_is_kept_and_named_as_the_reason() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("t.md");
        write_file(&path, "the first\n").unwrap();
        let refused = || {
            let e = write_file(&path, "second\n").unwrap_err().to_string();
            assert!(e.contains(path.to_str().unwrap()), "{e}");
            assert!(e.contains("read-only or open in another program"), "{e}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "the first\n");
            assert_eq!(names(root.path()), ["t.md"]);
        };
        // Others may read and write it, but not take it away.
        let open = File::options().read(true).share_mode(3).open(&path);
        refused();
        drop(open.unwrap());

        let as_it_was = std::fs::metadata(&path).unwrap().permissions();
        let mut only_read = as_it_was.clone();
        only_read.set_readonly(true);
        std::fs::set_permissions(&path, only_read).unwrap();
        refused();
        std::fs::set_permissions(&path, as_it_was).unwrap();
        write_file(&path, "second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
    }

    /// The name of a meeting can take all the room a file name has.
    #[test]
    fn a_long_name_can_be_written() {
        let root = tempfile::tempdir().unwrap();
        let name = format!("{}.md", "a".repeat(250));
        write_file(&root.path().join(&name), "x").unwrap();
        assert_eq!(names(root.path()), [name]);
    }
}
