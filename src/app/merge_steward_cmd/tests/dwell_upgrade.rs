use super::*;

fn forget_entry_base(temp: &tempfile::TempDir) {
    let path = temp.path().join("ledger.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        value["dwell"]["owner/repo@main"]["entries"]["20"]
            .as_object_mut()
            .unwrap()
            .remove("base_ref"),
        Some(json!("branch-7"))
    );
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn preserves_legacy_stack_page(send_failure: Option<bool>, listing_outage: bool) {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.dwell_policy.act = ActMode::Off;
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    let read = |_| {
        let mut live = unowned_live_pr();
        live["base"]["ref"] = json!("branch-7");
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let config = lead_config("send");
    let runner = PageRunner {
        fail_send: send_failure.unwrap_or(false),
        ..PageRunner::default()
    };
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    pass.run_with_page(&mut established(), &acts, &page);

    pass.now += chrono::Duration::minutes(81);
    pass.deadline = send_failure.is_none().then(Instant::now);
    let first = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(first.overdue[0].level, pass.dwell_policy.max_level);
    let initial_pages = if send_failure.is_none() {
        &first.pending_lead_pages
    } else {
        &first.attempted_lead_pages
    };
    assert_eq!(initial_pages.len(), 1);
    assert_eq!(
        initial_pages.iter().next().unwrap().base_ref.as_deref(),
        Some("branch-7")
    );
    forget_entry_base(&temp);

    if listing_outage {
        pass.listing = None;
        pass.now += chrono::Duration::minutes(1);
        let mut interrupted = reload_dwell_ledger(&temp);
        pass.run_with_page(&mut interrupted, &acts, &page);
        let state = &interrupted.dwell["owner/repo@main"];
        assert!(state.entries[&20].base_ref.is_none());
        assert_eq!(state.pending_lead_pages, first.pending_lead_pages);
        assert_eq!(state.attempted_lead_pages, first.attempted_lead_pages);
        assert_eq!(
            runner.messages.borrow().len(),
            usize::from(send_failure.is_some())
        );
        pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    }

    pass.now += chrono::Duration::minutes(1);
    let mut upgraded = reload_dwell_ledger(&temp);
    let preserved = pass.run_with_page(&mut upgraded, &acts, &page);
    assert_eq!(
        upgraded.dwell["owner/repo@main"].entries[&20].entered_at, first.overdue[0].entered_at,
        "entry upgrade must preserve the original dwell identity"
    );
    assert_eq!(preserved.escalations_new, 0);
    assert_eq!(preserved.overdue[0].level, pass.dwell_policy.max_level);
    assert_eq!(
        upgraded.dwell["owner/repo@main"].entries[&20]
            .base_ref
            .as_deref(),
        Some("branch-7")
    );
    assert_eq!(preserved.pending_lead_pages, first.pending_lead_pages);
    assert_eq!(preserved.attempted_lead_pages, first.attempted_lead_pages);

    pass.deadline = None;
    pass.now += chrono::Duration::minutes(81);
    let completed = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(completed.overdue[0].entered_at, first.overdue[0].entered_at);
    assert_eq!(completed.escalations_new, 0);
    assert!(completed.pending_lead_pages.is_empty());
    pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(runner.messages.borrow().len(), 1);
    assert_eq!(dwell_feed(&temp).len(), 1);
}

#[test]
fn legacy_stack_entry_keeps_pending_page_at_max_level() {
    preserves_legacy_stack_page(None, false);
}

#[test]
fn legacy_stack_entry_keeps_attempt_fence_at_max_level() {
    for fail_send in [false, true] {
        preserves_legacy_stack_page(Some(fail_send), false);
    }
}

#[test]
fn legacy_stack_pending_page_survives_upgrade_listing_outage() {
    preserves_legacy_stack_page(None, true);
}

#[test]
fn legacy_stack_attempt_fence_survives_upgrade_listing_outage() {
    for fail_send in [false, true] {
        preserves_legacy_stack_page(Some(fail_send), true);
    }
}

#[test]
fn legacy_stack_entry_still_resets_on_a_different_page_base() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.dwell_policy.act = ActMode::Off;
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    let acts = FakeActs::default();
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    pass.run_with_page(&mut established(), &acts, &page);
    pass.now += chrono::Duration::minutes(81);
    pass.deadline = Some(Instant::now());
    let first = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(first.overdue[0].level, pass.dwell_policy.max_level);
    assert_eq!(first.pending_lead_pages.len(), 1);
    forget_entry_base(&temp);

    pass.now += chrono::Duration::minutes(1);
    pass.listing = Some(vec![stacked(20, "branch-8", 8)]);
    let mut upgraded = reload_dwell_ledger(&temp);
    let reset = pass.run_with_page(&mut upgraded, &acts, &page);
    assert!(reset.overdue.is_empty());
    assert!(
        upgraded.dwell["owner/repo@main"]
            .pending_lead_pages
            .is_empty()
    );
    let entry = &upgraded.dwell["owner/repo@main"].entries[&20];
    assert_eq!(entry.base_ref.as_deref(), Some("branch-8"));
    assert_eq!(entry.entered_at, pass.now);
    assert_eq!(entry.escalated_level, 0);
}

#[test]
fn legacy_stack_entry_without_pages_keeps_its_dwell_identity() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.dwell_policy.act = ActMode::Off;
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    let acts = FakeActs::default();
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    pass.run_with_page(&mut established(), &acts, &page);
    pass.now += chrono::Duration::minutes(81);
    pass.deadline = Some(Instant::now());
    let first = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(first.overdue[0].level, pass.dwell_policy.max_level);
    forget_entry_base(&temp);
    let path = temp.path().join("ledger.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let state = &mut value["dwell"]["owner/repo@main"];
    for pages in [
        "pending_lead_pages",
        "attempted_lead_pages",
        "owner_relay_pages",
    ] {
        if state.get(pages).is_some() {
            state[pages] = json!([]);
        }
    }
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let feed_rows = dwell_feed(&temp).len();

    pass.now += chrono::Duration::minutes(1);
    let mut upgraded = reload_dwell_ledger(&temp);
    let kept = pass.run_with_page(&mut upgraded, &acts, &page);
    let entry = &upgraded.dwell["owner/repo@main"].entries[&20];
    assert_eq!(
        entry.entered_at, first.overdue[0].entered_at,
        "a legacy entry with no pages must keep its dwell age"
    );
    assert_eq!(entry.base_ref.as_deref(), Some("branch-7"));
    assert_eq!(kept.escalations_new, 0);
    assert_eq!(dwell_feed(&temp).len(), feed_rows);
}

#[test]
fn stacked_page_keeps_its_base_on_the_first_max_level_tick_without_a_listing() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.dwell_policy.act = ActMode::Off;
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    let read = |_| {
        let mut live = unowned_live_pr();
        live["base"]["ref"] = json!("branch-7");
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    pass.run_with_page(&mut established(), &acts, &page);

    // The first tick that reaches the maximum level has no open-PR listing.
    pass.listing = None;
    pass.now += chrono::Duration::minutes(81);
    let first = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(first.overdue[0].level, pass.dwell_policy.max_level);
    assert_eq!(
        first.overdue[0].base_ref.as_deref(),
        Some("branch-7"),
        "the overdue row dropped the tracked base"
    );
    let pages: Vec<_> = first
        .pending_lead_pages
        .iter()
        .chain(&first.attempted_lead_pages)
        .collect();
    assert_eq!(pages.len(), 1, "{pages:?}");
    assert_eq!(pages[0].base_ref.as_deref(), Some("branch-7"));

    // The listing returns: the page is still current and is delivered.
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    pass.now += chrono::Duration::minutes(1);
    pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(runner.messages.borrow().len(), 1);
}

#[test]
fn legacy_stack_entry_defers_its_first_max_level_page_until_a_base_is_known() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.dwell_policy.act = ActMode::Off;
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    let read = |_| {
        let mut live = unowned_live_pr();
        live["base"]["ref"] = json!("branch-7");
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    pass.run_with_page(&mut established(), &acts, &page);
    // The entry comes from an older ledger: it records no base.
    forget_entry_base(&temp);

    // The first maximum-level tick has no listing and no recorded base.
    pass.listing = None;
    pass.now += chrono::Duration::minutes(81);
    let mut ledger = reload_dwell_ledger(&temp);
    let outage = pass.run_with_page(&mut ledger, &acts, &page);
    assert_eq!(outage.escalations_new, 0);
    let entry = &ledger.dwell["owner/repo@main"].entries[&20];
    assert_eq!(entry.escalated_level, 0, "the level was marked emitted");
    assert!(runner.messages.borrow().is_empty());

    // The listing returns: the page is queued against the observed base.
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    pass.now += chrono::Duration::minutes(1);
    pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(runner.messages.borrow().len(), 1);
}

#[test]
fn base_less_stack_entry_does_not_hold_an_escalation_slot_during_a_listing_outage() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.dwell_policy.act = ActMode::Off;
    pass.dwell_policy.max_escalations_per_pass = 1;
    pass.listing = Some(vec![stacked(20, "branch-7", 7), stacked(22, "branch-7", 7)]);
    let read = |_| {
        let mut live = unowned_live_pr();
        live["base"]["ref"] = json!("branch-7");
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    pass.run_with_page(&mut established(), &acts, &page);
    // #20 comes from an older ledger and records no base; #22 does.
    forget_entry_base(&temp);

    pass.listing = None;
    pass.now += chrono::Duration::minutes(81);
    let mut ledger = reload_dwell_ledger(&temp);
    let outage = pass.run_with_page(&mut ledger, &acts, &page);
    let entries = &ledger.dwell["owner/repo@main"].entries;
    assert_eq!(
        entries[&20].escalated_level, 0,
        "the base-less row escalated"
    );
    assert!(
        entries[&22].escalated_level > 0,
        "the base-less row kept the slot from #22"
    );
    assert_eq!(outage.escalations_new, 1);
    let row = outage.overdue.iter().find(|row| row.pr == 20).unwrap();
    assert!(row.escalation_deferred);
}
