//! Deliberate cancels through the steward: the census reads the marker.
use crate::app::merge_steward_cmd::observation::parse_rest_status;
use crate::deliberate_cancel::{Marker, WRITER, context, holds, markers};

const UNTIL: &str = "2026-12-25T10:00:00Z";

fn marker(active: bool) -> Marker {
    Marker {
        active,
        until: UNTIL.parse().expect("time"),
        attempt: 2,
        owner: "lead".to_owned(),
        reason: "the release needs a Mac".to_owned(),
    }
}

fn status(run_id: u64, login: &str, description: &str) -> crate::merge_steward::StewardCheck {
    parse_rest_status(&serde_json::json!({
        "id": run_id, "context": context(run_id), "state": "success",
        "created_at": "2026-12-25T04:00:00Z", "updated_at": "2026-12-25T04:00:00Z",
        "target_url": format!("https://github.com/owner/repo/actions/runs/{run_id}"),
        "creator": {"login": login, "id": 9}, "description": description,
    }))
    .expect("status")
}

#[test]
fn a_status_someone_else_wrote_is_not_a_marker() {
    let text = marker(true).render();
    for (login, counts) in [
        (WRITER, true),
        ("octocat", false),
        ("github-actions[bot]", false),
    ] {
        let found = markers(&[status(5, login, &text)]);
        assert_eq!(holds(&found, Some(5)), counts, "{login}");
    }
}
