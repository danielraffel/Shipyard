use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

use super::*;

/// A sleeper in its own process group, killed when the test ends.
struct Sleeper(Child);

impl Sleeper {
    fn new() -> Self {
        let child = Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .spawn();
        Self(child.expect("sleep"))
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_command_that_cannot_be_published_is_stopped_not_abandoned() {
    let temp = tempfile::tempdir().expect("temp");
    let not_a_directory = temp.path().join("run");
    fs::write(&not_a_directory, "").expect("file");
    let mut sleeper = Sleeper::new();
    let (rc, reason) = watch(&mut sleeper.0, &not_a_directory, &mut Record::default());
    assert_eq!(rc, 125, "{reason}");
    assert!(sleeper.0.try_wait().expect("wait").is_some(), "still runs");
}

#[test]
fn a_supervisor_that_holds_its_run_is_not_killed() {
    let temp = tempfile::tempdir().expect("temp");
    let lock = private_file(&temp.path().join("run.lock")).expect("lock");
    lock.lock_exclusive().expect("held");
    let mut sleeper = Sleeper::new();
    let why = give_up(temp.path(), &mut sleeper.0, false);
    assert!(why.contains("still starting"), "{why}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(sleeper.0.try_wait().expect("wait").is_none(), "killed");
}

#[test]
fn a_reused_process_id_is_not_the_lost_command() {
    let temp = tempfile::tempdir().expect("temp");
    let sleeper = Sleeper::new();
    let pid = sleeper.0.id();
    let orphan = |child_start: Option<String>| {
        let record = Record {
            boot: crate::boot_identity::current(),
            child_pid: Some(pid),
            child_start,
            ..Record::default()
        };
        write_json(&temp.path().join("record.json"), &record).expect("record");
        match state(temp.path()).expect("state").1 {
            State::Vanished { orphan } => orphan,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(orphan(start_time(pid)), Some(pid));
    assert_eq!(orphan(Some("Thu Jan  1 00:00:00 1970".to_owned())), None);
}
