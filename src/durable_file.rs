//! Replace a file so that a crash, a kill, or a power loss leaves either the
//! old contents or the new ones, complete, never a torn or empty file.
//!
//! A rename alone is atomic in the namespace but not durable: without a sync
//! the new file's data, and the rename itself, can still be in the page cache
//! when the host goes down, and the file reads back empty or old after reboot.
//! So the temporary file is synced before the rename and its directory after.

use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use serde::Serialize;

#[cfg(test)]
thread_local! {
    /// Syncs issued on this thread, so a test can prove a save was durable.
    static SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Syncs this thread has issued through this module, for tests.
#[cfg(test)]
pub(crate) fn syncs_on_this_thread() -> usize {
    SYNCS.with(std::cell::Cell::get)
}

pub(crate) fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(test)]
    SYNCS.with(|count| count.set(count.get() + 1));
    file.sync_all()
}

/// Sync the directory holding `path`, making a rename or create in it durable.
/// A no-op where std offers no directory handle that can be synced.
///
/// # Errors
///
/// When the directory cannot be opened or synced.
pub fn sync_parent_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        sync_file(&File::open(parent)?)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Return the start of an unterminated line in a log locked by its writer.
pub(crate) fn line_tail_start(file: &mut File) -> io::Result<Option<u64>> {
    let mut end = file.seek(SeekFrom::End(0))?;
    if end == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last == *b"\n" {
        return Ok(None);
    }

    let mut buffer = [0_u8; 8192];
    while end > 0 {
        let chunk_len = usize::try_from(end.min(buffer.len() as u64)).expect("bounded chunk");
        let start = end - chunk_len as u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer[..chunk_len])?;
        if let Some(index) = buffer[..chunk_len].iter().rposition(|byte| *byte == b'\n') {
            return Ok(Some(start + index as u64 + 1));
        }
        end = start;
    }
    Ok(Some(0))
}

/// Replace `path` with `bytes` durably, creating its directory if needed.
///
/// Callers that write protected state still take their writer-domain lease
/// first; this function only makes the write itself crash-safe.
///
/// # Errors
///
/// When the directory, the temporary file, the write, a sync, or the rename
/// fails. On error `path` still holds its previous contents.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has no parent directory", path.display()),
            )
        })?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    sync_file(temp.as_file())?;
    temp.persist(path).map_err(|error| error.error)?;
    sync_parent_directory(path)
}

/// [`replace`] with `value` as pretty-printed JSON, plus a trailing newline
/// when `newline` is set.
///
/// # Errors
///
/// When `value` does not serialize, or as [`replace`].
pub fn replace_json<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
    newline: bool,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if newline {
        bytes.push(b'\n');
    }
    replace(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_writes_complete_bytes_and_syncs_the_file_and_its_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("nested/dir/state.json");
        let before = syncs_on_this_thread();
        replace(&path, b"first").expect("create");
        assert_eq!(fs::read(&path).expect("read"), b"first");
        // The directory has no syncable handle off Unix.
        let expected = if cfg!(unix) { 2 } else { 1 };
        assert_eq!(
            syncs_on_this_thread() - before,
            expected,
            "the file, then its directory"
        );
        replace(&path, b"second, longer").expect("replace");
        assert_eq!(fs::read(&path).expect("read"), b"second, longer");
        let leftovers: Vec<_> = fs::read_dir(path.parent().expect("parent"))
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            leftovers,
            ["state.json"],
            "no temporary file is left behind"
        );
    }

    /// The new contents arrive by rename, never by rewriting the live file: a
    /// reader that opened the old file keeps reading complete old contents,
    /// and the path names a different inode afterwards.
    #[cfg(unix)]
    #[test]
    fn replace_renames_a_new_file_over_the_old_one() {
        use std::io::Read as _;
        use std::os::unix::fs::MetadataExt as _;
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("state.json");
        replace(&path, b"old contents").expect("create");
        let before = fs::metadata(&path).expect("stat").ino();
        let mut reader = File::open(&path).expect("open old");
        replace(&path, b"new").expect("replace");
        assert_ne!(
            fs::metadata(&path).expect("stat").ino(),
            before,
            "a new inode"
        );
        let mut seen = String::new();
        reader.read_to_string(&mut seen).expect("read old");
        assert_eq!(seen, "old contents", "an open reader is never torn");
        assert_eq!(fs::read(&path).expect("read"), b"new");
    }

    #[test]
    fn replace_json_matches_serde_pretty_bytes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("value.json");
        let value = serde_json::json!({"b": 1, "a": [true]});
        replace_json(&path, &value, false).expect("write");
        assert_eq!(
            fs::read(&path).expect("read"),
            serde_json::to_vec_pretty(&value).expect("bytes")
        );
        replace_json(&path, &value, true).expect("write");
        assert!(fs::read_to_string(&path).expect("read").ends_with("}\n"));
    }

    #[test]
    fn a_failed_replace_keeps_the_previous_contents() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("state.json");
        replace(&path, b"kept").expect("write");
        // A directory where the file should be makes the rename fail.
        let blocked = temp.path().join("blocked");
        fs::create_dir_all(blocked.join("child")).expect("dir");
        assert!(replace(&blocked, b"x").is_err());
        assert_eq!(fs::read(&path).expect("read"), b"kept");
        assert!(replace(Path::new("relative-without-parent"), b"x").is_err());
    }
}
