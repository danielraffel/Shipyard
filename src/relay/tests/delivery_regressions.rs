use super::*;

fn fork_marker_harness() -> Harness {
    let pr = Pr::open(7);
    let mut h = Harness::new(std::slice::from_ref(&pr), FakeCmux::default());
    h.config.sockets = vec![String::new()];
    h.gh.open_bodies
        .borrow_mut()
        .insert(7, owner_registry::render_marker(&owner(7, "m5", "FORK")));
    h.pass(0, Mode::Send);
    let mut red_pr = pr;
    red_pr.checks = red();
    h.gh.set(red_pr);
    // The steward authorized the unowned fallback; a fork marker is no owner.
    let mut authorized = overdue_event(HEAD_A, 1);
    if let RelayEvent::Overdue { fallback, .. } = &mut authorized {
        *fallback = true;
    }
    h.overdue.insert(7, vec![authorized]);
    h
}

fn pass_with_fork(h: &mut Harness, runner: &dyn CmuxRunner, minute: i64) {
    let repos = vec![REPO.to_owned()];
    let gh = |args: &[String]| {
        let answer = h.gh.run(args)?;
        let mut value: Value = serde_json::from_str(&answer).unwrap();
        if let Some(node) = value.pointer_mut("/data/repository/pr7") {
            node["headRepository"] = json!({"nameWithOwner": "external/fork"});
        }
        Ok(value.to_string())
    };
    let steward = |_: &str| BTreeMap::new();
    let overdue = |_: &str| OverdueNotices {
        events: h.overdue.clone(),
        ..OverdueNotices::default()
    };
    let report = run_pass(
        &PassInput {
            config: &h.config,
            repos: &repos,
            local_host: "m3",
            mode: Mode::Send,
            state_dir: h.temp.path(),
            now: at(minute),
            gh: &gh,
            runner,
            steward: &steward,
            steward_overdue: &overdue,
            persist: None,
            ready: None,
        },
        &mut h.state,
    );
    assert!(report.repos[0].errors.is_empty(), "{report:?}");
    h.log.extend(report.log);
}

#[derive(Default)]
struct AppearingRoute {
    probes: RefCell<usize>,
    messages: RefCell<Vec<String>>,
}

impl CmuxRunner for AppearingRoute {
    fn run(
        &self,
        _: &HostRoute,
        args: &[String],
        stdin: Option<&str>,
        _: Option<std::time::Instant>,
    ) -> CmuxResult {
        let ok = if let Some(message) = stdin {
            self.messages.borrow_mut().push(message.to_owned());
            true
        } else {
            assert!(args.iter().any(|arg| arg == "read-screen"));
            let mut probes = self.probes.borrow_mut();
            *probes += 1;
            *probes > 1
        };
        CmuxResult {
            ok,
            deadline_before_launch: false,
            failed_before_launch: false,
            output: String::new(),
        }
    }
}

#[test]
fn mixed_notice_never_uses_a_fork_marker_when_its_route_appears_after_the_first_probe() {
    let mut h = fork_marker_harness();
    let runner = AppearingRoute::default();
    pass_with_fork(&mut h, &runner, 1);
    assert!(
        runner
            .messages
            .borrow()
            .iter()
            .all(|body| !body.contains("overdue:")),
        "the fork marker is never authorized to receive a dwell event"
    );
    assert_eq!(h.gh.comments.borrow().len(), 1);
    let comments = h.gh.comments.borrow();
    assert!(comments[0].contains("overdue:"));
    assert!(comments[0].contains("macos"));
    drop(comments);

    // The script really does start answering after that first probe.
    assert!(
        transport::resolve(
            &runner,
            &h.config,
            "m3",
            &address("m5", "FORK"),
            &mut transport::Routes::new(),
        )
        .is_some()
    );
    h.state = serde_json::from_value(serde_json::to_value(&h.state).unwrap()).unwrap();
    pass_with_fork(&mut h, &runner, 20);
    assert_eq!(
        h.gh.comments.borrow().len(),
        1,
        "restart cannot replay the comment"
    );
    assert!(runner.messages.borrow().is_empty());
}

#[test]
fn ordinary_send_failure_and_unroutable_dwell_share_the_same_comment() {
    let mut h = fork_marker_harness();
    let mut runner = FakeCmux::with(&[("m5", "", "FORK")]);
    runner.refuse_send = true;
    pass_with_fork(&mut h, &runner, 1);
    let sends = runner.sends();
    assert_eq!(
        sends.len(),
        1,
        "ordinary route probes successfully then fails to send"
    );
    assert!(!sends[0].2.as_ref().unwrap().contains("overdue:"));
    let comments = h.gh.comments.borrow();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("macos"));
    assert!(
        comments[0].contains("overdue:"),
        "both fallback batches use the comment slot"
    );
    drop(comments);
    let delivery = h
        .deliveries()
        .into_iter()
        .find(|row| row["tier"] == "comment")
        .unwrap();
    assert_eq!(delivery["events"].as_array().unwrap().len(), 2);
    assert!(
        h.state
            .prs
            .values()
            .all(|tracked| tracked.pending.is_empty())
    );
    h.state = serde_json::from_value(serde_json::to_value(&h.state).unwrap()).unwrap();
    pass_with_fork(&mut h, &runner, 20);
    assert_eq!(h.gh.comments.borrow().len(), 1);
    assert_eq!(runner.sends().len(), 1);
}

#[test]
fn contended_mixed_delivery_defers_only_its_pr_and_recovers_after_unlock() {
    let first = Pr::open(7);
    let second = Pr::open(8);
    let mut h = Harness::new(
        &[first.clone(), second.clone()],
        FakeCmux::with(&[("m5", "/tmp/cmux-nightly.sock", "S8")]),
    );
    h.own(&owner(7, "m5", "S7"));
    h.own(&owner(8, "m5", "S8"));
    h.pass(0, Mode::Send);
    let root = h.temp.path().join("relay/dwell-delivery");
    std::fs::create_dir_all(&root).unwrap();
    let slug = format!("{:x}", Sha256::digest(REPO.to_ascii_lowercase()));
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(format!("{slug}.lock")))
        .unwrap();
    lock.lock_exclusive().unwrap();
    for mut pr in [first, second] {
        pr.checks = red();
        h.gh.set(pr);
    }
    h.overdue.insert(7, vec![overdue_event(HEAD_A, 1)]);
    let report = h.pass(20, Mode::Send);
    assert!(
        report.repos[0]
            .errors
            .iter()
            .any(|error| error.contains("dwell delivery lock"))
    );
    assert!(
        h.deliveries()
            .iter()
            .any(|row| row["pr"] == 8 && row["delivered"] == true)
    );
    assert_eq!(h.state.prs[&format!("{REPO}#7")].pending.len(), 2);
    assert!(h.gh.comments.borrow().is_empty());
    drop(lock);
    h.state = serde_json::from_value(serde_json::to_value(&h.state).unwrap()).unwrap();
    let report = h.pass(21, Mode::Send);
    assert!(report.repos[0].errors.is_empty());
    assert_eq!(h.gh.comments.borrow().len(), 1);
    assert!(h.gh.comments.borrow()[0].contains("overdue:"));
    assert!(h.gh.comments.borrow()[0].contains("macos"));
    assert_eq!(
        h.cmux.sends().len(),
        1,
        "later PR is not resent after recovery"
    );
}

#[test]
fn a_completed_transport_is_persisted_before_sending_the_other_batch() {
    let mut pr = Pr::open(7);
    let mut h = Harness::new(
        std::slice::from_ref(&pr),
        FakeCmux::with(&[("m5", "/tmp/cmux-nightly.sock", "S7")]),
    );
    h.own(&owner(7, "m5", "S7"));
    h.pass(0, Mode::Send);
    pr.checks = red();
    h.gh.set(pr);
    let saved = RefCell::new(Vec::new());
    let persist = |state: &RelayState, record: &Value| {
        assert_eq!(record["kind"], "delivery");
        saved.borrow_mut().push((
            h.cmux.sends().len(),
            state.prs[&format!("{REPO}#7")].sent.len(),
        ));
        Ok(())
    };
    let repos = vec![REPO.to_owned()];
    let gh = |args: &[String]| h.gh.run(args);
    let steward = |_: &str| BTreeMap::new();
    let overdue = |_: &str| OverdueNotices {
        events: BTreeMap::from([(7, vec![overdue_event(HEAD_A, 1)])]),
        ..OverdueNotices::default()
    };
    let report = run_pass(
        &PassInput {
            config: &h.config,
            repos: &repos,
            local_host: "m3",
            mode: Mode::Send,
            state_dir: h.temp.path(),
            now: at(1),
            gh: &gh,
            runner: &h.cmux,
            steward: &steward,
            steward_overdue: &overdue,
            persist: Some(&persist),
            ready: None,
        },
        &mut h.state,
    );
    assert!(report.repos[0].errors.is_empty(), "{report:?}");
    assert_eq!(*saved.borrow(), [(1, 1), (2, 2)]);
}

#[test]
fn fork_marker_does_not_let_a_feed_only_notice_spend_the_comment_slot() {
    let pr = Pr::open(7);
    let mut h = Harness::new(std::slice::from_ref(&pr), FakeCmux::default());
    h.config.sockets = vec![String::new()];
    h.config.comment_fallback = true;
    h.gh.open_bodies
        .borrow_mut()
        .insert(7, owner_registry::render_marker(&owner(7, "m5", "FORK")));
    // The first look tracks the fork's marker as the owner.
    pass_with_fork(&mut h, &FakeCmux::default(), 0);
    // A lower-level notice the steward routed to the feed only.
    h.overdue.insert(7, vec![overdue_event(HEAD_A, 1)]);
    pass_with_fork(&mut h, &FakeCmux::default(), 1);
    assert!(
        h.gh.comments.borrow().is_empty(),
        "a feed-only notice spent the head's one comment"
    );
    // The steward then authorizes the fallback at the same head.
    let mut authorized = overdue_event(HEAD_A, 3);
    if let RelayEvent::Overdue { fallback, .. } = &mut authorized {
        *fallback = true;
    }
    h.overdue.insert(7, vec![authorized]);
    pass_with_fork(&mut h, &FakeCmux::default(), 20);
    let comments = h.gh.comments.borrow();
    assert_eq!(comments.len(), 1, "the authorized fallback was dropped");
    assert!(comments[0].contains("overdue:"));
}

#[test]
fn surface_less_owner_does_not_let_a_feed_only_notice_spend_the_comment_slot() {
    let pr = Pr::open(7);
    let mut h = Harness::new(std::slice::from_ref(&pr), FakeCmux::default());
    h.config.sockets = vec![String::new()];
    h.config.comment_fallback = true;
    // A same-repo registration with no cmux surface: the delivery chain skips
    // its owner route, so it is no owner for the no-lead dwell filter.
    let mut surface_less = owner(7, "m5", "SURFACE");
    surface_less.surface = None;
    h.gh.open_bodies
        .borrow_mut()
        .insert(7, owner_registry::render_marker(&surface_less));
    h.pass(0, Mode::Send);
    // A lower-level notice the steward routed to the feed only.
    h.overdue.insert(7, vec![overdue_event(HEAD_A, 1)]);
    h.pass(1, Mode::Send);
    assert!(
        h.gh.comments.borrow().is_empty(),
        "a feed-only notice spent the head's one comment"
    );
    // The steward then authorizes the fallback at the same head.
    let mut authorized = overdue_event(HEAD_A, 3);
    if let RelayEvent::Overdue { fallback, .. } = &mut authorized {
        *fallback = true;
    }
    h.overdue.insert(7, vec![authorized]);
    h.pass(20, Mode::Send);
    let comments = h.gh.comments.borrow();
    assert_eq!(comments.len(), 1, "the authorized fallback was dropped");
    assert!(comments[0].contains("overdue:"));
}
