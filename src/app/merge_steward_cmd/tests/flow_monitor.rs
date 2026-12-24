use std::cell::RefCell;
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;

use super::super::landing_alarms::{self, Lead};
use crate::flow_monitor::landing::{Facts, PrFacts};
use crate::flow_monitor::{self, Ledger, PassResult};
use crate::relay::config::HostRoute;
use crate::relay::transport::{CmuxResult, CmuxRunner};

const REPO: &str = "owner/repo";
const LEAD: &str = "surface:101";

struct RelayRunner {
    delivered: bool,
    sends: RefCell<Vec<String>>,
}

impl RelayRunner {
    fn new(delivered: bool) -> Self {
        Self {
            delivered,
            sends: RefCell::default(),
        }
    }
}

impl CmuxRunner for RelayRunner {
    fn run(
        &self,
        route: &HostRoute,
        args: &[String],
        stdin: Option<&str>,
        _deadline: Option<Instant>,
    ) -> CmuxResult {
        assert_eq!(route.name, "test-host");
        assert!(args.iter().any(|arg| arg == LEAD), "{args:?}");
        let output = if let Some(text) = stdin {
            self.sends.borrow_mut().push(text.to_owned());
            "message"
        } else {
            assert!(args.iter().any(|arg| arg == "read-screen"), "{args:?}");
            "screen"
        };
        CmuxResult {
            ok: stdin.is_none() || self.delivered,
            deadline_before_launch: false,
            failed_before_launch: false,
            output: output.to_owned(),
        }
    }
}

fn config() -> toml::Table {
    toml::from_str(
        r#"
[relay]
enabled = true
mode = "send"
host_name = "test-host"
sockets = [""]
[relay.hosts.test-host]
[relay.repo."owner/repo"]
lead = "test-host/surface:101"
"#,
    )
    .expect("relay config")
}

fn persist_flow_monitor(
    state: &Path,
    config: &toml::Table,
    result: PassResult,
    runner: &RelayRunner,
) -> Result<(), String> {
    let relay = crate::relay::config::parse(config).expect("relay config");
    let now = result.alerts[0].at;
    let lead = Lead::new(Some(&relay), runner, None);
    landing_alarms::persist_flow_monitor(state, result, now, lead)
}

fn at(minutes: i64) -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + TimeDelta::minutes(minutes)
}

fn observe(config: &toml::Table, ledger: Ledger, minutes: i64) -> PassResult {
    let landing = Facts {
        base: "main".to_owned(),
        base_sha: Some("base".to_owned()),
        merge_queue: true,
        prs: vec![
            PrFacts {
                number: 1,
                head: "head1".to_owned(),
                queued: minutes == 0,
                ..PrFacts::default()
            },
            PrFacts {
                number: 2,
                head: "head2".to_owned(),
                queued: true,
                draft: minutes >= 90,
                ..PrFacts::default()
            },
        ],
    };
    flow_monitor::run_pass(
        config,
        &[REPO.to_owned()],
        &json!([{"repo": REPO, "prs": [], "landing": landing}]),
        ledger,
        at(minutes),
        &|_, _| "lead".to_owned(),
    )
}

fn landing_alarms(config: &toml::Table) -> PassResult {
    let queued = observe(config, Ledger::default(), 0);
    let first_missing = observe(config, queued.ledger, 85);
    observe(config, first_missing.ledger, 90)
}

fn load(state: &Path) -> Ledger {
    flow_monitor::load(&state.join("flow-monitor.json")).expect("load ledger")
}

#[test]
fn landing_alerts_route_all_key_formats_to_the_repository_lead() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let runner = RelayRunner::new(true);
    persist_flow_monitor(state.path(), &config, landing_alarms(&config), &runner)
        .expect("persist alarms");

    let sends = runner.sends.borrow();
    assert_eq!(sends.len(), 3, "{sends:?}");
    for name in [
        "draft_in_merge_queue",
        "left_queue_without_merging",
        "queued_work_not_merging",
    ] {
        assert!(
            sends
                .iter()
                .any(|message| message.starts_with(&format!("flow alert {name}:"))),
            "{name}: {sends:?}"
        );
    }
}

#[test]
fn landing_alerts_record_success_and_retry_failed_delivery_after_reload() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let failed = RelayRunner::new(false);
    persist_flow_monitor(state.path(), &config, landing_alarms(&config), &failed)
        .expect("persist failed delivery");
    // A lead that did not take one message is not tried again in the same pass.
    assert_eq!(failed.sends.borrow().len(), 1);

    let ledger = load(state.path());
    assert_eq!(ledger.conditions.len(), 3);
    assert!(ledger.conditions.values().all(|c| c.alerted_at.is_none()));
    let retry = observe(&config, ledger, 95);
    assert_eq!(retry.alerts.len(), 3);

    let succeeded = RelayRunner::new(true);
    persist_flow_monitor(state.path(), &config, retry, &succeeded).expect("persist delivery");
    assert_eq!(succeeded.sends.borrow().len(), 3);
    let ledger = load(state.path());
    assert_eq!(ledger.conditions.len(), 3);
    assert!(
        ledger
            .conditions
            .values()
            .all(|c| c.alerted_at == Some(at(95)))
    );
    assert!(observe(&config, ledger, 100).alerts.is_empty());
}
