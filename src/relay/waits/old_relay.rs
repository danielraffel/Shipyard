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
        || format!("`lsof {}` shows its pid", path.display()),
        |pid| format!("pid {pid}"),
    );
    Some(format!(
        "an older Shipyard relay is still running on this host ({pid}): stop it and start the \
         installed one"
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
    lsof.arg("-t").arg(path);
    let deadline = Instant::now() + Duration::from_secs(10);
    let found = crate::process::run_output_until(&mut lsof, deadline, "lsof relay.lock").ok()?;
    String::from_utf8_lossy(&found.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
                why.contains(&format!("(pid {})", std::process::id())),
                "{why}"
            );
        }
        stamp(&lock).expect("stamped");
        assert_eq!(running(dir.path()), None, "this version");
    }
}
