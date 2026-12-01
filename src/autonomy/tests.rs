use super::*;

const SHIPYARD: &str = include_str!("../../.shipyard/config.toml");
const PULP: &str = include_str!("../../tests/fixtures/autonomy/pulp.toml");
const VELLUM: &str = include_str!("../../tests/fixtures/autonomy/vellum.toml");
const TARTCI: &str = include_str!("../../tests/fixtures/autonomy/tartci.toml");

fn table(raw: &str) -> toml::Table {
    raw.parse().expect("fixture parses")
}

fn fixtures() -> Vec<(&'static str, toml::Table)> {
    vec![
        ("shipyard", table(SHIPYARD)),
        ("pulp", table(PULP)),
        ("vellum", table(VELLUM)),
        ("tartci", table(TARTCI)),
        ("empty", toml::Table::new()),
    ]
}

/// `fixture` with `[autonomy] mode = <mode>` added.
fn with_mode(fixture: &toml::Table, mode: &str, epoch: i64) -> toml::Table {
    let mut table = fixture.clone();
    let mut section = toml::Table::new();
    section.insert("mode".to_owned(), toml::Value::String(mode.to_owned()));
    section.insert("epoch".to_owned(), toml::Value::Integer(epoch));
    table.insert(CONFIG_TABLE.to_owned(), toml::Value::Table(section));
    table
}

/// The steward's parse of a base config, through the expansion it runs.
fn steward_policies(table: &toml::Table, merge_queue: bool) -> Policies {
    Policies::parse(&expand(table, merge_queue), merge_queue)
}

#[test]
fn off_changes_no_policy_table_compared_with_no_autonomy_key() {
    for (name, fixture) in fixtures() {
        for merge_queue in [true, false] {
            let absent = steward_policies(&fixture, merge_queue);
            assert_eq!(
                absent,
                Policies::parse(&fixture, merge_queue),
                "{name} (queue {merge_queue}): no [autonomy] must read the config as written"
            );
            for off in [
                with_mode(&fixture, "off", 3),
                with_mode(&fixture, "typo", 3),
                with_mode(&fixture, "full", -1),
            ] {
                assert_eq!(
                    steward_policies(&off, merge_queue),
                    absent,
                    "{name} (queue {merge_queue}): {:?}",
                    off.get(CONFIG_TABLE)
                );
            }
        }
    }
}

#[test]
fn the_steward_config_read_expands_the_mode() {
    let served =
        |raw: &'static str| move |_: &[String]| -> Result<String, String> { Ok(raw.to_owned()) };
    let shadow = served("[autonomy]\nmode = \"shadow\"\n");
    let off = served("[autonomy]\nmode = \"off\"\n");
    assert_eq!(
        EjectionGuards::from_config(&shadow, "o/r", "main", true)
            .mq_stall
            .mode,
        crate::merge_steward::mq_stall::MqStallMode::Shadow
    );
    assert_eq!(
        EjectionGuards::from_config(&off, "o/r", "main", true)
            .mq_stall
            .mode,
        crate::merge_steward::mq_stall::MqStallMode::Off
    );
}

const ACTING: &[&str] = &["apply", "on", "enforce", "true"];

#[test]
fn shadow_and_ungraduated_full_never_yield_an_acting_value() {
    for (name, fixture) in fixtures() {
        for merge_queue in [true, false] {
            let off = Policies::parse(&fixture, merge_queue);
            for mode in ["shadow", "full"] {
                let resolved = resolve(
                    "o/r",
                    "main",
                    Some(&with_mode(&fixture, mode, 1)),
                    None,
                    merge_queue,
                    None,
                );
                let under = steward_policies(&with_mode(&fixture, mode, 1), merge_queue);
                for row in &resolved.rows {
                    if row.source == Source::Mode {
                        let value = row.effective.as_deref().unwrap_or_default();
                        assert!(
                            !ACTING.contains(&value),
                            "{name} {mode}: {} moved to {value}",
                            row.knob
                        );
                    }
                }
                for knob in KNOBS {
                    let Some(lever) = knob.lever else { continue };
                    let before = lever_value(lever, &off, None, merge_queue);
                    let after = lever_value(lever, &under, None, merge_queue);
                    if before != after {
                        let after = after.unwrap_or_default();
                        assert!(
                            !ACTING.contains(&after.as_str()),
                            "{name} {mode} (queue {merge_queue}): {} became {after}",
                            knob.name
                        );
                    }
                }
                // The flake class must not inherit `apply` from a preset.
                assert_eq!(
                    under.guards.flake_requeue.mode, off.guards.flake_requeue.mode,
                    "{name} {mode}"
                );
                assert_eq!(under.dwell.act, off.dwell.act, "{name} {mode}");
            }
        }
    }
}

#[test]
fn full_behaves_like_shadow_while_nothing_is_graduated() {
    assert!(GRADUATED.is_empty());
    for (name, fixture) in fixtures() {
        for merge_queue in [true, false] {
            assert_eq!(
                steward_policies(&with_mode(&fixture, "full", 2), merge_queue),
                steward_policies(&with_mode(&fixture, "shadow", 2), merge_queue),
                "{name} (queue {merge_queue})"
            );
        }
    }
}

#[test]
fn shadow_turns_on_recording_for_a_knob_left_unset() {
    let shadow = with_mode(&table(TARTCI), "shadow", 1);
    let policies = steward_policies(&shadow, true);
    assert_eq!(
        policies.guards.mq_stall.mode,
        crate::merge_steward::mq_stall::MqStallMode::Shadow
    );
    let row = resolve("o/r", "main", Some(&shadow), None, true, None)
        .rows
        .into_iter()
        .find(|row| row.knob == "mq_stall_recover")
        .expect("row");
    assert_eq!(row.source, Source::Mode);
    assert_eq!(row.effective.as_deref(), Some("shadow"));
}

#[test]
fn an_explicit_key_beats_the_mode() {
    let mut explicit = with_mode(&table(TARTCI), "shadow", 1);
    explicit
        .get_mut("auto_merge")
        .and_then(toml::Value::as_table_mut)
        .expect("auto_merge")
        .insert(
            "mq_stall_recover".to_owned(),
            toml::Value::String("off".to_owned()),
        );
    assert_eq!(
        steward_policies(&explicit, true).guards.mq_stall.mode,
        crate::merge_steward::mq_stall::MqStallMode::Off
    );
    let row = resolve("o/r", "main", Some(&explicit), None, true, None)
        .rows
        .into_iter()
        .find(|row| row.knob == "mq_stall_recover")
        .expect("row");
    assert_eq!(row.source, Source::Explicit);
    assert_eq!(row.explicit.as_deref(), Some("off"));
    assert_eq!(row.mode.as_deref(), Some("shadow"));
    assert_eq!(row.effective.as_deref(), Some("off"));
}

#[test]
fn pulp_explicit_flake_apply_is_reported_as_explicit() {
    let resolved = resolve(
        "Generous-Corp/pulp",
        "main",
        Some(&with_mode(&table(PULP), "shadow", 1)),
        None,
        true,
        None,
    );
    let flake = resolved
        .rows
        .iter()
        .find(|row| row.knob == "flake_requeue")
        .expect("row");
    assert_eq!(flake.source, Source::Explicit);
    assert_eq!(flake.effective.as_deref(), Some("apply"));
}

/// Every leaf path whose value differs between `before` and `after`.
fn changed_paths(before: &toml::Table, after: &toml::Table, prefix: &str, out: &mut Vec<String>) {
    for (key, value) in after {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match (before.get(key), value) {
            (Some(toml::Value::Table(old)), toml::Value::Table(new)) => {
                changed_paths(old, new, &path, out);
            }
            (None, toml::Value::Table(new)) => changed_paths(&toml::Table::new(), new, &path, out),
            (Some(old), new) if old == new => {}
            _ => out.push(path),
        }
    }
}

/// Keys the mode must never set, whatever it graduates.
fn forbidden(path: &str) -> bool {
    const AUTO_MERGE_NEVER: &[&str] = &[
        "auto_merge.unstable_advisory_checks",
        "auto_merge.reviewer_signers",
        "auto_merge.reviewer_stamp_sessions",
        "auto_merge.human_reviewers",
        "auto_merge.reviewer_logins",
        "auto_merge.arm_requires_head_approval",
        "auto_merge.fleet_review_required",
        "auto_merge.adopt_bot_authors",
    ];
    AUTO_MERGE_NEVER.contains(&path)
        || path.starts_with("auto_merge.carry_excluded_paths")
        || path == "governance"
        || path.starts_with("governance.")
        || path.starts_with("branch_protection")
        || crate::config::MACHINE_ONLY_KEYS.contains(&path)
        || path.to_ascii_uppercase().contains("GHAPP_ALLOW")
}

#[test]
fn the_mode_never_sets_a_forbidden_key_even_with_everything_graduated() {
    let everything: Vec<&str> = KNOBS.iter().map(|knob| knob.name).collect();
    for (name, fixture) in fixtures() {
        for merge_queue in [true, false] {
            for mode in [Mode::Shadow, Mode::Full] {
                let expanded = expand_at(&fixture, merge_queue, mode, &everything);
                let mut changed = Vec::new();
                changed_paths(&fixture, &expanded, "", &mut changed);
                for path in &changed {
                    assert!(!forbidden(path), "{name} {mode:?} set {path}");
                    assert!(
                        KNOBS.iter().any(|knob| knob.preset.is_some()
                            && knob.lever.and_then(Lever::path).map(|p| p.join("."))
                                == Some(path.clone())),
                        "{name} {mode:?} set {path}, which no preset names"
                    );
                }
            }
        }
    }
    // The presets themselves, whatever a fixture holds.
    for knob in KNOBS.iter().filter(|knob| knob.preset.is_some()) {
        let path = knob
            .lever
            .and_then(Lever::path)
            .expect("a preset names a key");
        assert!(!forbidden(&path.join(".")), "{}", knob.name);
    }
}

#[test]
fn the_mode_never_overwrites_a_parent_that_is_not_a_table() {
    let raw = table("auto_merge = \"oops\"\n[autonomy]\nmode = \"shadow\"\n");
    let expanded = expand(&raw, true);
    assert_eq!(expanded.get("auto_merge"), raw.get("auto_merge"));
}

#[test]
fn the_base_key_parses_strictly() {
    assert_eq!(BaseKey::from_table(&toml::Table::new()), BaseKey::default());
    let key = BaseKey::from_table(&table("[autonomy]\nmode = \"full\"\nepoch = 4\n"));
    assert_eq!((key.mode, key.epoch, key.error), (Mode::Full, 4, None));
    for malformed in [
        "autonomy = \"full\"\n",
        "[autonomy]\nmode = \"yolo\"\n",
        "[autonomy]\nmode = 1\n",
        "[autonomy]\nmode = \"full\"\nepoch = -1\n",
        "[autonomy]\nmode = \"full\"\nepoch = \"3\"\n",
    ] {
        let key = BaseKey::from_table(&table(malformed));
        assert_eq!(key.mode, Mode::Off, "{malformed}");
        assert!(key.error.is_some(), "{malformed}");
    }
}

#[test]
fn the_knob_table_is_consistent() {
    let mut levers = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    for knob in KNOBS {
        assert!(names.insert(knob.name), "duplicate {}", knob.name);
        if let Some(lever) = knob.lever {
            assert_ne!(knob.reach, Reach::Outside, "{}", knob.name);
            assert_eq!(
                lever.path().is_some(),
                knob.reach == Reach::BaseConfig,
                "{}",
                knob.name
            );
            assert!(!levers.contains(&lever), "{lever:?} listed twice");
            levers.push(lever);
        }
        if knob.preset.is_some() {
            assert_eq!(knob.group, Group::Autonomous, "{}", knob.name);
            assert!(
                knob.lever.and_then(Lever::path).is_some(),
                "{} has a preset but no base key",
                knob.name
            );
        }
    }
    for name in GRADUATED {
        assert!(names.contains(name), "graduated {name} is not a knob");
    }
}

/// The groups a restriction must sit in: a hold or guard is never an act a
/// clamp may lower.
#[test]
fn restrictions_are_safety_and_landing_holds_are_not_acts() {
    let group = |name: &str| {
        KNOBS
            .iter()
            .find(|knob| knob.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
            .group
    };
    for restriction in [
        "merge_group_hold",
        "red_everywhere",
        "generated_path_batch_guard",
        "red_check_outranks_pending",
        "infra_only_same_head_retry",
        "unapproved_dequeue",
        "unapproved_admission_sweep",
    ] {
        assert_eq!(group(restriction), Group::Safety, "{restriction}");
    }
    for landing in ["solo_entry", "auto_jump", "steward_apply", "arm_unqueued"] {
        assert_eq!(group(landing), Group::Landing, "{landing}");
    }
    for signal in ["repair_unstable_reds", "notify_fix_pr", "wake_owner"] {
        assert_eq!(group(signal), Group::Signal, "{signal}");
    }
}

#[test]
fn a_resolution_lists_every_autonomous_lever_and_round_trips() {
    let resolved = resolve(
        "o/r",
        "main",
        Some(&table(SHIPYARD)),
        None,
        false,
        Some(&StewardFlags {
            infra_rerun: "enforce".to_owned(),
            max_transient_reruns: 1,
            preempt_capacity: true,
            coalesce: true,
            ..StewardFlags::default()
        }),
    );
    let levers = KNOBS.iter().filter(|knob| knob.lever.is_some()).count();
    assert_eq!(resolved.rows.len(), levers);
    assert!(resolved.rows.iter().any(|row| row.group == "A"));
    let repair = resolved
        .rows
        .iter()
        .find(|row| row.knob == "repair_unstable_reds")
        .expect("row");
    assert_eq!(repair.source, Source::Explicit);
    assert_eq!(repair.effective.as_deref(), Some("true"));
    let infra = resolved
        .rows
        .iter()
        .find(|row| row.knob == "infra_rerun")
        .expect("row");
    assert_eq!(infra.source, Source::Host);
    assert_eq!(infra.effective.as_deref(), Some("enforce"));
    let state = tempfile::tempdir().expect("temp");
    write_status(state.path(), &resolved, Utc::now()).expect("write");
    let read = read_status(state.path(), "O/R")
        .expect("read")
        .expect("some");
    assert_eq!(read.resolution, resolved);
    assert!(read_status(state.path(), "x/y").expect("read").is_none());
}
