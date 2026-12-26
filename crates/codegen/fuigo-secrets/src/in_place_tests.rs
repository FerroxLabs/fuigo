use super::*;
use std::path::PathBuf;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "fuigo-secrets-in-place-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    dir
}

/// A store with `len` filler bytes, one letter throughout: a mix of two stores is not `whole`.
fn store(letter: char, len: usize) -> String {
    format!("{{\"k\":\"{}\"}}", letter.to_string().repeat(len))
}

/// Every byte at which a rewrite can stop, for a shorter, equal and longer store: the old store until the record is
/// complete, the new one from then on; and a rewrite after the interrupted one leaves exactly its own content.
#[test]
fn a_rewrite_stopped_at_any_byte_leaves_the_old_or_the_new_store() {
    let dir = temp_dir("steps");
    let path = dir.join("store");
    let old = store('a', 40);
    for new in [store('b', 5), store('b', 40), store('b', 90)] {
        let (record, front) = parts(old.len(), new.as_bytes());
        let mut states = Vec::new();
        for k in 0..=record.len() {
            let expected = if k == record.len() { &new } else { &old };
            states.push(([old.as_bytes(), &record[..k]].concat(), expected));
        }
        let recorded = [old.as_bytes(), &record].concat();
        for k in 0..=front.len() {
            states.push(([&front[..k], &recorded[k..]].concat(), &new));
        }
        for (state, expected) in states {
            std::fs::write(&path, &state).unwrap();
            assert_eq!(read(&path).unwrap().trim_end(), expected);
            // The next writer is stopped too, before its record is complete: the earlier outcome still stands
            let (next, _) = parts(state.len(), b"{\"k\":\"c\"}");
            std::fs::write(&path, [&state[..], &next[..next.len() - 1]].concat()).unwrap();
            assert_eq!(read(&path).unwrap().trim_end(), expected);
            rewrite(&path, b"{}").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Power loss before the record's sync can leave a hole in it; the old store before it is intact.
#[test]
fn a_record_with_a_hole_is_ignored() {
    assert_eq!(latest(b"{}\x02{\"k\0\0\"}\x03"), b"{}");
    assert_eq!(latest(b""), b"");
}

/// Pins are shared and end with their holder; a missing store is not pinned.
#[cfg(target_os = "linux")]
#[test]
fn a_store_is_pinned_while_any_session_holds_it() {
    let dir = temp_dir("pin");
    let path = dir.join("store");
    assert!(pin(&path).is_err());
    assert!(unpinned(&path).is_some());
    std::fs::write(&path, "{}").unwrap();
    let (first, second) = (pin(&path).unwrap(), pin(&path).unwrap());
    assert!(unpinned(&path).is_none());
    drop(first);
    assert!(unpinned(&path).is_none());
    drop(second);
    assert!(unpinned(&path).is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A session that starts while a writer replaces the store pins the new file, and one that cannot get the pin gives up.
#[cfg(target_os = "linux")]
#[test]
fn a_pin_waits_for_the_writer_and_takes_the_new_store() {
    use std::os::unix::fs::MetadataExt;
    let dir = temp_dir("pin-race");
    let (path, tmp) = (dir.join("store"), dir.join("tmp"));
    std::fs::write(&path, "old").unwrap();
    let writer = unpinned(&path).unwrap();
    assert_eq!(pin(&path).unwrap_err().kind(), io::ErrorKind::TimedOut);
    let session = std::thread::spawn({
        let path = path.clone();
        move || pin(&path).unwrap().metadata().unwrap().ino()
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::write(&tmp, "new").unwrap();
    std::fs::rename(&tmp, &path).unwrap();
    drop(writer);
    let new = std::fs::metadata(&path).unwrap().ino();
    assert_eq!(session.join().unwrap(), new);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
mod kill {
    use super::*;

    const CHILD_ENV: &str = "IN_PLACE_KILL_CHILD";
    /// Many pages: a kill stops a single write of this size part way.
    const BIG: usize = 200_000;

    fn whole(content: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(content).is_ok_and(|value| {
            let filler = value["k"].as_str().unwrap_or_default().as_bytes();
            !filler.is_empty() && filler.iter().all(|b| *b == filler[0])
        })
    }

    #[test]
    #[ignore = "child process of the test below"]
    fn rewrite_forever() {
        let Some(path) = std::env::var_os(CHILD_ENV).map(PathBuf::from) else {
            return;
        };
        loop {
            rewrite(&path, store('b', BIG / 2).as_bytes()).unwrap();
            rewrite(&path, store('c', BIG).as_bytes()).unwrap();
        }
    }

    /// Real kills of a real writer, with an unlocked reader beside it: neither that reader nor whoever reads after the
    /// kill sees anything but a whole store.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test child, killed and reaped in the same round"
    )]
    fn a_killed_writer_and_a_concurrent_reader_never_leave_or_see_a_torn_store() {
        let dir = temp_dir("kill");
        let path = dir.join("store");
        let start = store('a', BIG);
        let (mut torn_reads, mut torn_kills) = (0, 0);
        for round in 0..100_u64 {
            rewrite(&path, start.as_bytes()).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "in_place::tests::kill::rewrite_forever",
                ])
                .env(CHILD_ENV, &path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            while std::fs::read(&path).unwrap() == start.as_bytes() {
                assert!(child.try_wait().unwrap().is_none(), "the writer ran");
            }
            let until =
                std::time::Instant::now() + std::time::Duration::from_micros(3000 + round * 211);
            while std::time::Instant::now() < until {
                torn_reads += usize::from(!read(&path).is_ok_and(|content| whole(&content)));
            }
            child.kill().unwrap();
            child.wait().unwrap();
            torn_kills += usize::from(!read(&path).is_ok_and(|content| whole(&content)));
        }
        assert_eq!((torn_reads, torn_kills), (0, 0), "(torn reads, torn kills)");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
