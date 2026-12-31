//! `shipyard job`, run as real processes: the failures a waiter has missed
//! must each end the wait and be visible.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

struct Sandbox(tempfile::TempDir);

impl Sandbox {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("temp"))
    }

    fn command(&self) -> Command {
        let mut command = self.isolated(env!("CARGO_BIN_EXE_shipyard"));
        command.args(["--mode", "isolated", "job"]);
        command
    }

    fn isolated(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env("HOME", self.0.path())
            .env("SHIPYARD_TEST_HOME", self.0.path())
            .env_remove("CMUX_SURFACE_ID");
        command
    }

    fn job(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("run shipyard")
    }

    fn start(&self, name: &str, script: &str) {
        self.start_with(name, &[], script);
    }

    fn start_with(&self, name: &str, options: &[&str], script: &str) {
        let mut command = self.command();
        command.args(["start", name]).args(options);
        command.args(["--", "/bin/sh", "-c", script]);
        let out = command.env("PATH", self.0.path()).output().expect("start");
        assert!(out.status.success(), "{out:?}");
    }

    fn wait(&self, args: &[&str]) -> (i32, String) {
        let out = self
            .command()
            .arg("wait")
            .args(args)
            .output()
            .expect("wait");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.code().expect("code"), text)
    }

    /// Wait for one job, check the exit code, and return what was printed.
    fn ends(&self, name: &str, code: i32) -> String {
        let (got, text) = self.wait(&[name, "--timeout", "40"]);
        assert_eq!(got, code, "{text}");
        text
    }

    /// The `status --json` row of one job; null before it exists.
    fn row(&self, name: &str) -> Value {
        let out = self.job(&["status", "--json"]);
        let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_default();
        let row = rows.into_iter().find(|row| row["name"] == name);
        row.unwrap_or_default()
    }

    /// One delivery row of a job, once it is written.
    fn told(&self, name: &str, index: usize) -> Value {
        until("delivery is recorded", || {
            self.row(name)["told"][index].is_object()
        });
        self.row(name)["told"][index].clone()
    }

    fn pid(&self, name: &str, which: &str) -> i32 {
        let pid = self.row(name)[which].as_i64().expect("pid");
        i32::try_from(pid).expect("pid")
    }
}

/// `kill -<signal> <pid>`; signal 0 only asks whether it is there.
fn kill(pid: i32, signal: &str) -> bool {
    let kill = Command::new("/bin/kill")
        .args([signal, "--", &pid.to_string()])
        .output()
        .expect("kill");
    kill.status.success()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn every_way_of_ending_ends_the_wait_with_its_own_code() {
    let sandbox = Sandbox::new();
    sandbox.start("ok", "echo hello");
    let text = sandbox.ends("ok", 0);
    assert!(text.contains("rc=0") && text.contains("hello"), "{text}");

    sandbox.start("bad", "echo 'HTTP 408: upload timed out' >&2; exit 7");
    let text = sandbox.ends("bad", 4);
    assert!(text.contains("rc=7") && text.contains("HTTP 408"), "{text}");
    assert_eq!(sandbox.row("bad")["state"], "failed");
    let out = sandbox.job(&["start", "none", "--", "/no/such/program"]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let text = sandbox.ends("none", 4);
    assert!(text.contains("rc=127 (not started"), "{text}");

    sandbox.start("killed", "exec /bin/sleep 60");
    kill(sandbox.pid("killed", "child_pid"), "-TERM");
    let text = sandbox.ends("killed", 4);
    assert!(text.contains("rc=143 (signal 15)"), "{text}");
}

#[test]
fn the_deadline_ends_the_whole_process_group() {
    let sandbox = Sandbox::new();
    let marker = sandbox.0.path().join("grandchild");
    // The grandchild ignores TERM and outlives the shell that does not.
    let script = format!(
        "(trap '' TERM; exec /bin/sleep 60) & echo $! > {}; wait",
        marker.display()
    );
    sandbox.start_with("late", &["--deadline", "3"], &script);
    let text = sandbox.ends("late", 4);
    assert!(text.contains("rc=124 (deadline 3s)"), "{text}");
    let grandchild = std::fs::read_to_string(&marker).expect("pid");
    let grandchild: i32 = grandchild.trim().parse().expect("pid");
    until("the grandchild dies", || !kill(grandchild, "-0"));
}

#[test]
fn a_vanished_supervisor_ends_the_wait_and_guards_its_orphan() {
    let sandbox = Sandbox::new();
    sandbox.start("lost", "exec /bin/sleep 60");
    let child = sandbox.pid("lost", "child_pid");
    kill(sandbox.pid("lost", "supervisor_pid"), "-KILL");
    let text = sandbox.ends("lost", 4);
    assert!(
        text.contains("vanished") && text.contains(&child.to_string()),
        "{text}"
    );
    let again = sandbox.job(&["start", "lost", "--", "/bin/echo"]);
    assert_eq!(again.status.code(), Some(5), "{again:?}");
    kill(child, "-KILL");
    until("the orphan is reaped", || !kill(child, "-0"));
    sandbox.start("lost", "true");
    sandbox.ends("lost", 0);
}

#[test]
fn a_timeout_is_never_success_and_one_of_two_is_not_all() {
    let sandbox = Sandbox::new();
    sandbox.start("slow", "exec /bin/sleep 60");
    let (code, text) = sandbox.wait(&["slow", "--timeout", "1"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("timeout"), "{text}");
    let (code, text) = sandbox.wait(&["slow", "--timeout", "1", "--json"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(r#""state":"timeout""#), "{text}");
    let out = sandbox.job(&["start", "j", "--json", "--", "/usr/bin/true"]);
    let line: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(line["name"], "j", "{out:?}");
    sandbox.start("done", "true");
    sandbox.ends("done", 0);
    let (code, text) = sandbox.wait(&["slow", "done", "--timeout", "1"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("still running: slow"), "{text}");
    assert!(!text.contains("done"), "{text}");
    let (code, text) = sandbox.wait(&["slow", "done", "--any", "--timeout", "30"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.starts_with("done: ended rc=0"), "{text}");
    sandbox.start("quick", "exit 3");
    let (code, text) = sandbox.wait(&["slow", "quick", "--timeout", "30"]);
    assert_eq!(code, 4, "{text}");
    assert!(text.starts_with("quick: ended rc=3"), "{text}");
    assert_eq!(sandbox.wait(&["never-started"]).0, 5);
    kill(sandbox.pid("slow", "child_pid"), "-KILL");
}

#[test]
fn only_one_of_two_starts_of_a_name_wins() {
    let sandbox = Sandbox::new();
    let spawn = || {
        sandbox
            .command()
            .args(["start", "twin", "--", "/bin/sleep", "60"])
            .spawn()
            .expect("spawn")
    };
    let (mut first, mut second) = (spawn(), spawn());
    let mut codes = [first.wait(), second.wait()].map(|s| s.expect("wait").code());
    codes.sort_unstable(); // either one may win
    assert_eq!(codes, [Some(0), Some(5)]);
    assert_eq!(sandbox.row("twin")["state"], "running");
    kill(sandbox.pid("twin", "child_pid"), "-KILL");
}

#[test]
fn the_job_outlives_the_callers_shell_and_its_process_group() {
    use std::os::unix::process::CommandExt;
    let sandbox = Sandbox::new();
    let go = sandbox.0.path().join("go");
    let script = format!(
        "{} --mode isolated job start orphan -- /bin/sh -c 'i=0; while [ ! -e {} ] && [ $i -lt 600 ]; do /bin/sleep 0.1; i=$((i+1)); done; [ -e {} ]' && /bin/sleep 60",
        env!("CARGO_BIN_EXE_shipyard"),
        go.display(),
        go.display()
    );
    let mut shell = sandbox
        .isolated("/bin/sh")
        .args(["-c", &script])
        .process_group(0)
        .spawn()
        .expect("shell");
    until("the job starts", || {
        sandbox.row("orphan")["state"] == "running"
    });
    // What a closing terminal does: the shell's whole group gets SIGHUP.
    kill(-i32::try_from(shell.id()).expect("pid"), "-HUP");
    shell.wait().expect("shell ends");
    std::fs::write(&go, "").expect("release");
    sandbox.ends("orphan", 0);
}

#[test]
fn tell_sends_a_short_message_and_a_refused_one_leaves_the_result() {
    let sandbox = Sandbox::new();
    let bad = sandbox.job(&["start", "t", "--tell", "elsewhere/surface:1", "--", "true"]);
    assert_eq!(bad.status.code(), Some(5), "{bad:?}");
    // A stand-in cmux: it has surface:1 and refuses messages to surface:2.
    let sent = sandbox.0.path().join("sent");
    let cmux = sandbox.0.path().join("cmux");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *message*surface:2*) exit 1;; *message*) /bin/cat >> {};; esac\n",
        sent.display()
    );
    std::fs::write(&cmux, script).expect("cmux");
    std::fs::set_permissions(&cmux, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let targets = ["--tell", "surface:1", "--tell", "surface:2"];
    sandbox.start_with("t", &targets, "echo token=hunter2; exit 3");
    sandbox.ends("t", 4);
    sandbox.told("t", 1);
    let row = sandbox.row("t");
    assert_eq!(
        (&row["state"], &row["end"]["rc"]),
        (&"failed".into(), &3.into())
    );
    assert_eq!(row["told"][0]["sent"], true, "{row}");
    assert_eq!(row["told"][1]["sent"], false, "{row}");
    let text = std::fs::read_to_string(&sent).expect("sent");
    assert!(text.contains("FAILED (rc=3, exited)"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");

    // A bare [relay] table (shadow mode) still sends; the off switch does not. A
    // config that no longer reads when the job ends is a failed delivery too.
    let dir = sandbox.0.path().join("relay");
    let config = dir.join("config.toml");
    let tell = [
        "--tell",
        "surface:1",
        "--global-dir",
        dir.to_str().expect("dir"),
    ];
    std::fs::create_dir_all(&dir).expect("config dir");
    std::fs::write(&config, "[relay]\n").expect("config");
    sandbox.start_with("s", &tell, "exit 0");
    assert_eq!(sandbox.told("s", 0)["sent"], true);
    std::fs::write(&config, "[relay]\nenabled = false\n").expect("config");
    sandbox.start_with("o", &tell, "exit 0");
    let row = sandbox.told("o", 0);
    assert_eq!(row["sent"], false, "{row}");
    assert!(row["detail"].to_string().contains("enabled"), "{row}");
    let text = std::fs::read_to_string(&sent).expect("sent");
    std::fs::remove_file(&config).expect("remove");
    let spoil = format!("echo 'not toml' > '{}'", config.display());
    sandbox.start_with("c", &tell, &spoil);
    let row = sandbox.told("c", 0);
    assert_eq!(row["sent"], false, "{row}");
    assert!(row["detail"].to_string().contains("config error"), "{row}");
    assert_eq!(std::fs::read_to_string(&sent).expect("sent"), text);
}
