use super::*;

fn remembers_quarantine_attempt_after_rerun(token: &str) {
    let temp = tempfile::tempdir().unwrap();
    let mut quarantine = report(1, "review_quarantined", Some(481));
    quarantine.blocked.since_source = Some("review_quarantine");
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), None, &[])],
        vec![quarantine.clone()],
    );
    let config = lead_config("send");
    let runner = PageRunner {
        fail_send: true,
        ..PageRunner::default()
    };
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    let first = pass.run_with_page(&mut established(), &acts, &page);
    assert_eq!(runner.messages.borrow().len(), 1);
    assert!(first.overdue[0].page_undelivered.is_some());
    assert!(first.pending_lead_pages.is_empty());
    assert_eq!(first.attempted_lead_pages.len(), 1);

    pass.now += chrono::Duration::minutes(1);
    pass.observation.prs[0] = pr(1, Some("PENDING"), None, &[]);
    pass.reports[0] = report(1, token, None);
    let mut ledger = reload_dwell_ledger(&temp);
    let rerunning = pass.run_with_page(&mut ledger, &acts, &page);
    assert_eq!(
        ledger.dwell["owner/repo@main"].entries[&1].state,
        DwellState::RequiredPending
    );
    assert!(rerunning.overdue.is_empty());
    assert_eq!(rerunning.attempted_lead_pages, first.attempted_lead_pages);

    pass.now += chrono::Duration::minutes(1);
    pass.observation.prs[0] = pr(1, Some("SUCCESS"), None, &[]);
    pass.reports[0] = quarantine;
    let mut ledger = reload_dwell_ledger(&temp);
    let (returned, requeued) = pass.with_input(&page, |input| {
        let mut returned = dwell_pass::run(input, &pass.reports, &mut ledger, &acts);
        let requeued = !ledger.dwell["owner/repo@main"]
            .pending_lead_pages
            .is_empty();
        dwell_pass::deliver_pages(input, &mut ledger, &mut returned);
        (returned, requeued)
    });
    assert_eq!(returned.overdue[0].entered_at, first.overdue[0].entered_at);
    assert_eq!(returned.overdue[0].level, first.overdue[0].level);
    assert_eq!(
        runner.messages.borrow().len(),
        1,
        "quarantine send repeated"
    );
    assert!(!requeued);
    assert_eq!(returned.attempted_lead_pages, first.attempted_lead_pages);
    assert_eq!(returned.escalations_new, 0);
    assert_eq!(dwell_feed(&temp).len(), 1);
    let snapshot = json!({"repos": [{"dwell": returned}]});
    assert!(crate::relay::steward_overdue(&snapshot).events.is_empty());
}

fn routes_deferred_quarantine_after_rerun(token: &str) {
    let temp = tempfile::tempdir().unwrap();
    let mut quarantine = report(1, "review_quarantined", Some(959));
    quarantine.blocked.since_source = Some("review_quarantine");
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), None, &[])],
        vec![quarantine.clone()],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    pass.deadline = Some(Instant::now());
    let first = pass.run_with_page(&mut established(), &acts, &page);
    assert_eq!(first.pending_lead_pages.iter().next().unwrap().level, 3);

    pass.deadline = None;
    pass.now += chrono::Duration::minutes(1);
    pass.observation.prs[0] = pr(1, Some("PENDING"), None, &[]);
    pass.reports[0] = report(1, token, None);
    let rerunning = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert!(rerunning.overdue.is_empty());
    assert!(runner.calls.borrow().is_empty());

    pass.now += chrono::Duration::minutes(1);
    pass.observation.prs[0] = pr(1, Some("SUCCESS"), None, &[]);
    pass.reports[0] = quarantine;
    let returned = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(returned.overdue[0].level, 4);
    assert_eq!(returned.escalations_new, 1);
    assert!(returned.pending_lead_pages.is_empty());
    let messages = runner.messages.borrow();
    assert_eq!(messages.len(), 2);
    assert!(messages[0].contains("level=3"));
    assert!(messages[1].contains("level=4"));
    assert_eq!(
        dwell_feed(&temp)
            .iter()
            .map(|row| row["level"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [3, 4]
    );
}

#[test]
fn dwell_lead_remembers_an_attempt_when_the_same_quarantine_returns() {
    remembers_quarantine_attempt_after_rerun("required_pending");
}

#[test]
fn dwell_lead_routes_deferred_quarantine_levels_after_a_required_check_rerun() {
    routes_deferred_quarantine_after_rerun("required_pending");
}

#[test]
fn capacity_queued_preserves_quarantine_attempt_fence() {
    remembers_quarantine_attempt_after_rerun("capacity_queued");
}

#[test]
fn capacity_queued_preserves_deferred_quarantine_pages() {
    routes_deferred_quarantine_after_rerun("capacity_queued");
}

#[test]
fn same_head_stack_retargets_retire_pending_pages_at_max_level() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.dwell_policy.act = ActMode::Off;
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    let live_base = RefCell::new("branch-7");
    let read = |_| {
        let mut live = unowned_live_pr();
        live["base"]["ref"] = json!(*live_base.borrow());
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    pass.run_with_page(&mut established(), &acts, &page);

    for (base, parent) in [("branch-8", 8), ("branch-9", 9)] {
        pass.now += chrono::Duration::minutes(81);
        pass.deadline = Some(Instant::now());
        let previous = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
        assert_eq!(previous.overdue[0].level, pass.dwell_policy.max_level);
        assert_eq!(previous.pending_lead_pages.len(), 1);
        assert_eq!(
            previous
                .pending_lead_pages
                .iter()
                .next()
                .unwrap()
                .base_ref
                .as_deref(),
            Some(*live_base.borrow())
        );

        pass.now += chrono::Duration::minutes(1);
        pass.deadline = None;
        pass.listing = Some(vec![stacked(20, base, parent)]);
        *live_base.borrow_mut() = base;
        let mut ledger = reload_dwell_ledger(&temp);
        let retargeted = pass.run_with_page(&mut ledger, &acts, &page);
        assert!(
            retargeted.overdue.is_empty(),
            "new base starts its own dwell"
        );
        assert!(
            ledger.dwell["owner/repo@main"]
                .pending_lead_pages
                .is_empty()
        );
        assert_eq!(
            ledger.dwell["owner/repo@main"].entries[&20].escalated_level,
            0
        );
    }

    pass.now += chrono::Duration::minutes(81);
    let delivered = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(delivered.overdue[0].base_ref.as_deref(), Some("branch-9"));
    assert_eq!(delivered.overdue[0].level, pass.dwell_policy.max_level);
    assert!(delivered.overdue[0].page_delivered.is_some());
    assert!(delivered.pending_lead_pages.is_empty());
    pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(runner.messages.borrow().len(), 1);
}

#[test]
fn owner_registration_preserves_feed_route_after_direct_page_attempt() {
    for fail_send in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "merge_state:DIRTY", Some(120))],
        );
        let config = lead_config("send");
        let runner = PageRunner {
            fail_send,
            ..PageRunner::default()
        };
        let page = lead_pager(&config, &runner);
        let acts = FakeActs::default();
        let initial = pass.run_with_page(&mut established(), &acts, &page);
        assert_eq!(initial.attempted_lead_pages.len(), 1);
        let original_feed = dwell_feed(&temp);
        assert_eq!(original_feed[0]["owner"]["route"], "feed");

        let record = crate::owner_registry::OwnerRecord {
            schema: 1,
            pr: 1,
            repo: "owner/repo".to_owned(),
            host: "m5".to_owned(),
            client: crate::owner_registry::Client::Codex,
            cmux_socket: None,
            surface: Some("surface:owner".to_owned()),
            agent: None,
            session: None,
            registered_at: pass.now,
            source: crate::owner_registry::Source::Ship,
            released: false,
        };
        crate::owner_registry::save(&temp.path().join("state"), &record).unwrap();
        pass.now += chrono::Duration::minutes(1);
        let later = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
        assert_eq!(later.overdue[0].owner.route, "relay");
        assert_eq!(runner.messages.borrow().len(), 1);
        assert_eq!(
            dwell_feed(&temp),
            original_feed,
            "attempted route was relabeled"
        );
    }
}
