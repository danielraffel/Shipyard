//! Whether a relay from before the waits moved still runs on this host. It
//! can hold waits it read before the move and send for them, and its stall
//! checks see no agents, so the daemon sends nothing until it is gone.

use std::fs::File;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// What a relay writes into the lock file it holds. An older one leaves it as
/// it was: empty, or with the pid of a relay that has ended.
#[derive(Deserialize, Serialize)]
struct Stamp {
    pid: u32,
}

pub(crate) fn stamp(mut lock: &File) -> std::io::Result<()> {
    let stamp = serde_json::to_vec(&Stamp {
        pid: std::process::id(),
    })?;
    lock.set_len(0)?;
    lock.seek(SeekFrom::Start(0))?;
    lock.write_all(&stamp)
}

/// Why nothing may be sent, when an older relay runs.
pub(super) fn running(state_dir: &Path) -> Option<String> {
    let path = state_dir.join("relay/relay.lock");
    let lock = File::open(&path).ok()?;
    if fs2::FileExt::try_lock_shared(&lock).is_ok() {
        let _ = fs2::FileExt::unlock(&lock);
        return None;
    }
    drop(lock);
    let stamp = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Stamp>(&bytes).ok());
    if stamp.is_some_and(|stamp| alive(stamp.pid)) {
        return None;
    }
    let pid = holder(&path).map_or_else(
        || format!("whose pid `lsof {}` shows", path.display()),
        |pid| format!("pid {pid}"),
    );
    Some(format!(
        "an older Shipyard relay, {pid}, still runs on this host and has to be restarted"
    ))
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
    i32::try_from(pid).is_ok_and(|pid| kill(Pid::from_raw(pid), None) != Err(Errno::ESRCH))
}

/// There is no daemon on this platform.
#[cfg(not(unix))]
const fn alive(_pid: u32) -> bool {
    true
}

fn holder(path: &Path) -> Option<u32> {
    let system = Path::new("/usr/sbin/lsof");
    let mut lsof = Command::new(if system.exists() {
        system
    } else {
        Path::new("lsof")
    });
    lsof.arg("-FpR").arg(path);
    let deadline = Instant::now() + Duration::from_secs(10);
    let found = crate::process::run_output_until(&mut lsof, deadline, "lsof relay.lock").ok()?;
    first_holder(&String::from_utf8_lossy(&found.stdout))
}

/// The first process in `lsof -FpR` output whose parent does not have the file open too. A
/// child that a holder just started has the same open files until it runs its own program.
fn first_holder(listed: &str) -> Option<u32> {
    let mut found: Vec<(u32, Option<u32>)> = Vec::new();
    for line in listed.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            found.push((pid.parse().ok()?, None));
        } else if let (Some(parent), Some(last)) = (line.strip_prefix('R'), found.last_mut()) {
            last.1 = parent.parse().ok();
        }
    }
    let pids: Vec<u32> = found.iter().map(|(pid, _)| *pid).collect();
    let own = |(_, parent): &&(u32, Option<u32>)| parent.is_none_or(|it| !pids.contains(&it));
    found.iter().find(own).map(|(pid, _)| *pid)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Process numbers start again from the bottom, so a child can be listed before its parent.
    #[test]
    fn a_child_that_has_the_lock_open_is_not_the_holder() {
        assert_eq!(
            first_holder("p1210\nR9000\nf3\np9000\nR1\nf3\n"),
            Some(9000)
        );
        assert_eq!(
            first_holder("p9000\nR1\nf3\np9001\nR9000\nf3\n"),
            Some(9000)
        );
        assert_eq!(first_holder("p9000\nf3\n"), Some(9000), "no parent shown");
        assert_eq!(first_holder(""), None);
    }

    /// The real `lsof`, while a child has the lock file open as well.
    #[test]
    fn the_holder_is_found_while_its_child_has_the_file_open() {
        let dir = tempfile::tempdir().expect("temp");
        let path = dir.path().join("relay.lock");
        let lock = File::create(&path).expect("lock");
        let mut child = Command::new("sleep")
            .arg("60")
            .stdin(lock.try_clone().expect("clone"))
            .spawn()
            .expect("spawn");
        let found = holder(&path);
        child.kill().expect("stop");
        child.wait().expect("ended");
        assert_eq!(found, Some(std::process::id()));
    }

    /// This process holds the lock through another handle, as a relay would.
    #[test]
    fn only_a_relay_that_did_not_stamp_its_lock_is_an_older_one() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(running(dir.path()), None, "never ran");
        std::fs::create_dir(dir.path().join("relay")).expect("dir");
        let lock = File::create(dir.path().join("relay/relay.lock")).expect("lock");
        assert_eq!(running(dir.path()), None, "not running");
        let lock = crate::file_lock::LockedFile::new({
            fs2::FileExt::try_lock_exclusive(&lock).expect("held");
            lock
        });
        let mut ended = Command::new("true").spawn().expect("spawn");
        ended.wait().expect("ended");
        // Never stamped, or stamped by a relay that has ended since.
        for left in [String::new(), format!(r#"{{"pid":{}}}"#, ended.id())] {
            std::fs::write(dir.path().join("relay/relay.lock"), left).expect("write");
            let why = running(dir.path()).expect("older");
            assert!(
                why.contains(&format!(", pid {},", std::process::id())),
                "{why}"
            );
        }
        stamp(&lock).expect("stamped");
        assert_eq!(running(dir.path()), None, "this version");
    }
}
