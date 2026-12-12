use super::*;

fn author_fallback(pr: u64, head: &str) -> Value {
    json!({"repos": [{"dwell": {"overdue": [{
        "pr": pr, "state": "dirty", "head": head, "base_ref": "main",
        "entered_at": at(0), "level": 3, "escalated_level": 3,
        "age_minutes": 120, "limit_minutes": 30,
        "owner": {"role": "author", "route": "feed"},
        "page_state": "fallback", "act": {"disposition": "no_act"}
    }]}}]})
}

#[test]
fn unowned_fallback_without_lead_reaches_repair_lane() {
    for already_tracked in [false, true] {
        let pr = Pr::open(543);
        let mut h = unowned_harness(&pr, false);
        h.config.comment_fallback = false;
        h.config.repo.insert(
            REPO.to_owned(),
            config::RepoFallbacks {
                lead: None,
                repair_lane: Some(address("m1", "REPAIR")),
            },
        );
        h.cmux = FakeCmux::with(&[("m1", "", "REPAIR")]);
        if already_tracked {
            h.state.prs.insert(
                format!("{REPO}#543"),
                pass::Tracked {
                    repo: REPO.to_owned(),
                    pr: 543,
                    ..pass::Tracked::default()
                },
            );
            // A tracked PR need not be among the newest discovery results.
            h.gh.open_bodies.borrow_mut().clear();
        }
        h.steward_report = Some(author_fallback(543, HEAD_A));
        let report = h.pass(0, Mode::Send);
        assert!(report.repos[0].errors.is_empty(), "{report:?}");
        let sends = h.cmux.sends();
        assert_eq!(sends.len(), 1, "tracked={already_tracked}: {report:?}");
        assert!(sends[0].1.contains(&"REPAIR".to_owned()));
        assert!(sends[0].2.as_ref().unwrap().contains("overdue: dirty"));
        h.pass(30, Mode::Send);
        assert_eq!(h.cmux.sends().len(), 1);
    }
}

#[test]
fn unowned_fallback_without_lead_uses_comment_only_configuration() {
    let pr = Pr::open(543);
    let mut h = unowned_harness(&pr, false);
    h.config.comment_fallback = true;
    h.config.hosts.clear();
    // Discover directly from the notice, even outside the open-list page.
    h.gh.open_bodies.borrow_mut().clear();
    h.steward_report = Some(author_fallback(543, HEAD_B));
    h.pass(0, Mode::Send);
    assert!(
        h.gh.comments.borrow().is_empty(),
        "stale head must be ignored"
    );
    h.steward_report = Some(author_fallback(543, HEAD_A));
    let report = h.pass(1, Mode::Send);
    assert!(report.repos[0].errors.is_empty(), "{report:?}");
    assert_eq!(h.gh.comments.borrow().len(), 1, "{report:?}");
    assert!(h.gh.comments.borrow()[0].contains("overdue: dirty"));
    h.pass(30, Mode::Send);
    assert_eq!(h.gh.comments.borrow().len(), 1);
}

#[test]
fn unowned_fallback_without_lead_keeps_a_rate_limited_notice() {
    let pr = Pr::open(543);
    let mut h = unowned_harness(&pr, false);
    h.config.comment_fallback = true;
    h.state.prs.insert(
        format!("{REPO}#543"),
        pass::Tracked {
            repo: REPO.to_owned(),
            pr: 543,
            last_sent_at: Some(at(0)),
            ..pass::Tracked::default()
        },
    );
    h.steward_report = Some(author_fallback(543, HEAD_A));
    h.pass(1, Mode::Send);
    assert!(h.gh.comments.borrow().is_empty());
    assert_eq!(h.state.prs[&format!("{REPO}#543")].pending.len(), 1);
    reload(&mut h);
    h.steward_report = None;
    h.pass(15, Mode::Send);
    assert_eq!(h.gh.comments.borrow().len(), 1);
    assert!(h.gh.comments.borrow()[0].contains("overdue: dirty"));
}

#[test]
fn feed_only_notice_without_lead_preserves_comment_for_authorized_fallback() {
    for already_tracked in [false, true] {
        let pr = Pr::open(543);
        let mut h = unowned_harness(&pr, false);
        h.config.comment_fallback = true;
        if already_tracked {
            h.state.prs.insert(
                format!("{REPO}#543"),
                pass::Tracked {
                    repo: REPO.to_owned(),
                    pr: 543,
                    ..pass::Tracked::default()
                },
            );
        }
        let mut feed = author_fallback(543, HEAD_A);
        let row = feed.pointer_mut("/repos/0/dwell/overdue/0").unwrap();
        row["level"] = json!(1);
        row["escalated_level"] = json!(1);
        row["age_minutes"] = json!(30);
        row.as_object_mut().unwrap().remove("page_state");
        h.steward_report = Some(feed);
        h.pass(0, Mode::Send);
        assert!(
            h.gh.comments.borrow().is_empty(),
            "feed-only row spent the comment slot"
        );
        reload(&mut h);
        h.steward_report = Some(author_fallback(543, HEAD_A));
        h.pass(90, Mode::Send);
        assert_eq!(h.gh.comments.borrow().len(), 1);
        assert!(h.gh.comments.borrow()[0].contains("dirty for 120 min"));
        assert_eq!(h.deliveries().len(), 1);
        assert_eq!(h.deliveries()[0]["events"][0]["level"], 3);
        assert!(h.state.prs[&format!("{REPO}#543")].pending.is_empty());
    }
}

fn upgrade_harness() -> Harness {
    let mut h = Harness::new(
        &[Pr::open(7)],
        FakeCmux::with(&[("m5", "/tmp/cmux-nightly.sock", "S")]),
    );
    h.own(&owner(7, "m5", "S"));
    h.pass(0, Mode::Send);
    h
}

fn reload(h: &mut Harness) {
    h.state = serde_json::from_value(serde_json::to_value(&h.state).unwrap()).unwrap();
}

fn retarget(h: &mut Harness) {
    h.gh.set(Pr {
        base: "release",
        ..Pr::open(7)
    });
    let mut notice = overdue_event(HEAD_A, 1);
    if let RelayEvent::Overdue { base_ref, .. } = &mut notice {
        *base_ref = Some("release".to_owned());
    }
    h.overdue.insert(7, vec![notice]);
}

#[test]
fn legacy_sent_overdue_is_bound_once_to_current_base() {
    for legacy_key in [
        format!("{REPO}#7:overdue:{HEAD_A}:dirty:1"),
        format!("{REPO}#7:overdue:{HEAD_A}::dirty:1"),
    ] {
        let mut h = upgrade_harness();
        h.state
            .prs
            .get_mut(&format!("{REPO}#7"))
            .unwrap()
            .sent
            .insert(legacy_key.clone());
        reload(&mut h);
        let notice = overdue_event(HEAD_A, 1);
        h.overdue.insert(7, vec![notice.clone()]);
        h.pass(1, Mode::Send);
        assert!(
            h.cmux.sends().is_empty(),
            "a sent legacy notice was replayed"
        );
        let tracked = &h.state.prs[&format!("{REPO}#7")];
        assert!(tracked.sent.contains(&notice.key(REPO, 7)));
        assert!(!tracked.sent.contains(&legacy_key));
        reload(&mut h);
        retarget(&mut h);
        h.pass(30, Mode::Send);
        assert_eq!(h.cmux.sends().len(), 1, "new base has its own identity");
        h.pass(60, Mode::Send);
        assert_eq!(h.cmux.sends().len(), 1);
    }
}

#[test]
fn legacy_sent_overdue_survives_a_legacy_steward_snapshot() {
    let mut h = upgrade_harness();
    h.state
        .prs
        .get_mut(&format!("{REPO}#7"))
        .unwrap()
        .sent
        .insert(format!("{REPO}#7:overdue:{HEAD_A}:dirty:1"));
    h.steward_report = Some(json!({"repos": [{"dwell": {
        "pending_lead_pages": [{"number": 7, "state": "dirty", "head": HEAD_A, "level": 1}]
    }}]}));
    reload(&mut h);
    h.pass(1, Mode::Send);
    assert!(
        h.cmux.sends().is_empty(),
        "legacy snapshot replayed a sent notice"
    );
    h.steward_report = None;
    h.overdue.insert(7, vec![overdue_event(HEAD_A, 1)]);
    reload(&mut h);
    h.pass(15, Mode::Send);
    assert!(
        h.cmux.sends().is_empty(),
        "adding base metadata replayed the notice"
    );
    retarget(&mut h);
    h.pass(30, Mode::Send);
    assert_eq!(
        h.cmux.sends().len(),
        1,
        "retargeting creates a distinct notice"
    );
}

#[test]
fn legacy_queued_overdue_adopts_current_notice_before_dedup() {
    let mut h = upgrade_harness();
    let old: RelayEvent = serde_json::from_value(json!({
        "event": "overdue", "state": "dirty", "head": HEAD_A,
        "level": 1, "age_minutes": 45, "limit_minutes": 30
    }))
    .unwrap();
    let tracked = h.state.prs.get_mut(&format!("{REPO}#7")).unwrap();
    tracked.pending.push(old);
    tracked.last_sent_at = Some(at(0));
    reload(&mut h);
    let notice = overdue_event(HEAD_A, 1);
    h.overdue.insert(7, vec![notice.clone()]);
    h.pass(1, Mode::Send);
    assert_eq!(h.state.prs[&format!("{REPO}#7")].pending, vec![notice]);
    reload(&mut h);
    h.overdue.clear();
    h.pass(15, Mode::Send);
    assert_eq!(h.cmux.sends().len(), 1);
    assert_eq!(h.deliveries()[0]["events"].as_array().unwrap().len(), 1);
    retarget(&mut h);
    h.pass(30, Mode::Send);
    assert_eq!(h.cmux.sends().len(), 2);
}

#[test]
fn legacy_pending_only_pages_respect_the_states_escalation_role() {
    use crate::merge_steward::dwell::DwellState;
    for state in DwellState::ALL {
        let report = json!({"repos": [{"dwell": {"pending_lead_pages": [{
            "number": 7, "state": state.key(), "head": HEAD_A, "level": 1
        }]}}]});
        let notices = steward_overdue(&report);
        assert_eq!(
            notices.events.contains_key(&7),
            state.escalation_role() == "author",
            "{}",
            state.key()
        );
    }
}

#[test]
fn released_registration_does_not_spend_the_comment_slot_for_a_feed_notice() {
    let pr = Pr::open(543);
    let mut h = unowned_harness(&pr, false);
    h.config.comment_fallback = true;
    let mut released = owner(543, "m5", "S");
    released.released = true;
    h.own(&released);
    let mut feed = author_fallback(543, HEAD_A);
    let row = feed.pointer_mut("/repos/0/dwell/overdue/0").unwrap();
    row["level"] = json!(1);
    row["escalated_level"] = json!(1);
    row["age_minutes"] = json!(30);
    row.as_object_mut().unwrap().remove("page_state");
    h.steward_report = Some(feed);
    h.pass(0, Mode::Send);
    assert!(
        h.gh.comments.borrow().is_empty(),
        "a released registration let a feed-only row spend the comment slot"
    );
    reload(&mut h);
    h.steward_report = Some(author_fallback(543, HEAD_A));
    h.pass(90, Mode::Send);
    assert_eq!(h.gh.comments.borrow().len(), 1);
    assert!(h.gh.comments.borrow()[0].contains("dirty for 120 min"));
}

#[test]
fn local_registration_replaces_a_newer_cached_body_marker_owner() {
    let pr = Pr::open(5);
    let mut h = Harness::new(
        std::slice::from_ref(&pr),
        FakeCmux::with(&[("m5", "/tmp/cmux-nightly.sock", "S")]),
    );
    let mut local = owner(5, "m5", "S");
    local.registered_at = at(-10);
    h.own(&local);
    // State saved by the previous behavior: a newer body-marker owner.
    let mut cached = owner(5, "m1", "OTHER");
    cached.source = Source::BodyMarker;
    cached.registered_at = at(-5);
    h.state.prs.insert(
        format!("{REPO}#5"),
        pass::Tracked {
            repo: REPO.to_owned(),
            pr: 5,
            owner: Some(cached.clone()),
            ..pass::Tracked::default()
        },
    );
    h.gh.open_bodies
        .borrow_mut()
        .insert(5, owner_registry::render_marker(&cached));
    h.pass(0, Mode::Send);
    let tracked = &h.state.prs[&format!("{REPO}#5")];
    let current = tracked.owner.as_ref().unwrap();
    assert_eq!(current.host, "m5", "the cached marker outranked the store");
    assert_ne!(current.source, Source::BodyMarker);
}
