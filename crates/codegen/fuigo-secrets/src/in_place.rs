//! Rewrite a shared credential store in place, for a writer that may not replace it.
//!
//! The login store (`auth.json`; writers: fuigo-shell's `auth::storage` and fuigo-workspace's `hub_auth`) is saved by a
//! temp file and a rename, so the file at its path is plain JSON at all times, for every version of Fuigo reading it. A
//! sandbox that grants only the store refuses that: no file can be made beside it. Only then is the store rewritten with
//! [`rewrite`], under the shared `auth.json.lock`. Every reader reads it with [`read`].
//!
//! One `write` is not atomic: a kill can stop it between pages, and an unlocked reader can see half of it. No second
//! file can be made beside the store (the sandbox grants none), so the new content is first appended to the store itself
//! as a record, `START content END`, and synced. Only then is the front overwritten and the file cut. At every point the
//! file holds the old content whole or a complete record of the new one. Neither delimiter can occur in JSON. A reader
//! that wants plain JSON (Fuigo 1.0.53 and older) fails on the store until the cut.
//!
//! On Linux the sandbox's grant is bound to the file's inode, so a rename by any other window would end the session's
//! access to the store. The session therefore holds a [`pin`] on it, and while one is held ([`unpinned`]) the other
//! writers rewrite in place too. A pin that cannot be taken or seen leaves them renaming.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

const START: u8 = 0x02;
const END: u8 = 0x03;

/// How often [`read`] re-reads a file that keeps changing under it.
const MAX_READS: usize = 100;

/// Rewrite `path` (created owner-only if missing) to hold the JSON `bytes`, keeping its inode. A kill at any point
/// leaves the old content or `bytes` for [`read`]. On a full disk, with no room for the record, the content is
/// overwritten without one: a kill inside that write can tear it.
#[allow(
    clippy::disallowed_methods,
    reason = "credential store under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
pub fn rewrite(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    let len = file.metadata()?.len();
    let (record, front) = parts(len as usize, bytes);
    if len > 0
        && let Err(e) = write_at(&mut file, len, &record)
    {
        file.set_len(len)?;
        if e.kind() != io::ErrorKind::StorageFull {
            return Err(e);
        }
    }
    write_at(&mut file, 0, &front)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()
}

/// The record appended to a store of `len` bytes, placed past the end of the new front, and that front: `bytes`, padded
/// with spaces over the old content.
fn parts(len: usize, bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut record = vec![b' '; bytes.len().saturating_sub(len)];
    record.push(START);
    record.extend_from_slice(bytes);
    record.push(END);
    let mut front = bytes.to_vec();
    front.resize(len.max(bytes.len()), b' ');
    (record, front)
}

fn write_at(file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    file.sync_data()
}

/// The content of a store written by [`rewrite`], without its lock: read until two reads agree, so a rewrite under way
/// is never seen half done.
pub fn read(path: &Path) -> io::Result<String> {
    let mut seen = std::fs::read(path)?;
    for _ in 0..MAX_READS {
        let again = std::fs::read(path)?;
        if again == seen {
            break;
        }
        seen = again;
    }
    String::from_utf8(latest(&seen).to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The last complete record, else the content before any record. A record holding a NUL (never in JSON) is a hole left
/// by power loss before its sync, so nothing before it was overwritten yet.
fn latest(mut content: &[u8]) -> &[u8] {
    while let Some(end) = content.iter().rposition(|b| *b == END)
        && let Some(start) = content[..end].iter().rposition(|b| *b == START)
    {
        let record = &content[start + 1..end];
        if !record.contains(&0) {
            return record;
        }
        content = &content[..start];
    }
    content.split(|b| *b == START).next().unwrap_or_default()
}

/// How long [`pin`] waits for a writer that is replacing the store: a session's start is never held up longer.
#[cfg(target_os = "linux")]
const PIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Pin the store at `path` (a shared `flock`) for as long as the returned file is open: writers that ask [`unpinned`]
/// keep its inode. The kernel lets go of it when the holder dies.
#[cfg(target_os = "linux")]
pub fn pin(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    let deadline = std::time::Instant::now() + PIN_TIMEOUT;
    loop {
        let file = File::open(path)?;
        match file.try_lock_shared() {
            Ok(()) => {
                // A store renamed over `path` since the open is another file: pin that one
                let (held, there) = (file.metadata()?, std::fs::metadata(path)?);
                if (held.dev(), held.ino()) == (there.dev(), there.ino()) {
                    return Ok(file);
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Nobody pins the store. Held across a rename over it, so a session starting meanwhile waits and pins the new file.
#[must_use]
pub struct Unpinned {
    _lock: Option<File>,
}

/// `None` while a sandboxed session holds a [`pin`] on the store at `path`: rewrite it in place. Only a lock that is
/// certainly held says so; a store that is missing or cannot be locked counts as unpinned.
pub fn unpinned(path: &Path) -> Option<Unpinned> {
    #[cfg(target_os = "linux")]
    if let Ok(file) = File::open(path) {
        return match file.try_lock() {
            Ok(()) => Some(Unpinned { _lock: Some(file) }),
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(std::fs::TryLockError::Error(_)) => Some(Unpinned { _lock: None }),
        };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
    Some(Unpinned { _lock: None })
}

#[cfg(test)]
#[path = "in_place_tests.rs"]
mod tests;
