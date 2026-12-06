//! Durable file replacement.
//!
//! State files are replaced by writing a temporary file next to them and
//! renaming it into place, so a reader (or a restart after a crash) sees
//! either the old or the new contents, never a half-written file. The
//! temporary file and the directory are synced so the rename survives a power
//! loss too.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::Serialize;

/// Replaces `path` with `contents` atomically and durably.
///
/// The temporary file is `.<name>.tmp` in the same directory, so it is on the
/// same filesystem (a rename across filesystems is not atomic) and hidden.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temporary = temporary_path(path)?;
    let mut file = File::create(&temporary)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    rename_durably(&temporary, path)
}

/// Replaces `path` with `value` as one line of JSON; see [`write_atomic`].
pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    let mut contents = serde_json::to_vec(value)?;
    contents.push(b'\n');
    write_atomic(path, &contents)
}

/// Renames a completely written (and synced) file into place, then syncs the
/// directory so the rename itself is durable.
pub fn rename_durably(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)?;
    sync_directory(parent(to)?)
}

/// Flushes a directory's entries (new, renamed or removed files) to disk.
#[cfg(unix)]
pub fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Flushes a directory's entries to disk; not possible (nor needed) here.
#[cfg(not(unix))]
pub fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn temporary_path(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other(format!("{} has no file name", path.display())))?;
    let mut temporary = std::ffi::OsString::from(".");
    temporary.push(name);
    temporary.push(".tmp");
    Ok(parent(path)?.join(temporary))
}

fn parent(path: &Path) -> io::Result<&Path> {
    match path.parent() {
        // A bare file name is relative to the current directory.
        Some(parent) if parent.as_os_str().is_empty() => Ok(Path::new(".")),
        Some(parent) => Ok(parent),
        None => Err(io::Error::other(format!(
            "{} has no parent directory",
            path.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_file_and_leaves_no_temporary_behind() {
        let directory = std::env::temp_dir().join(format!("rovapi-fs-util-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("state.json");

        write_json_atomic(&path, &[1, 2]).unwrap();
        write_json_atomic(&path, &[3]).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "[3]\n");
        assert!(!directory.join(".state.json.tmp").exists());
        fs::remove_dir_all(directory).unwrap();
    }
}
