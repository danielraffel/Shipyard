//! Bind pre-base relay records to the steward's current notice once on upgrade.

use super::RelayEvent;
use super::pass::Tracked;

pub(super) fn reconcile_overdue(tracked: &mut Tracked, current: &[RelayEvent]) {
    for notice in current {
        let RelayEvent::Overdue {
            state,
            head,
            base_head,
            base_ref,
            level,
            ..
        } = notice
        else {
            continue;
        };
        let incident_head = base_head.as_ref().unwrap_or(head);
        let prefix = format!("{}#{}:overdue:{incident_head}", tracked.repo, tracked.pr);
        let legacy = format!("{prefix}:{state}:{level}");
        let baseless = format!("{prefix}::{state}:{level}");
        let exact = notice.key(&tracked.repo, tracked.pr);
        // Remove the wildcard identity after binding it. Retargeting to a
        // different base must not inherit an old delivery's suppression.
        let sent = tracked.sent.remove(&legacy) | tracked.sent.remove(&baseless);
        if sent {
            tracked.sent.insert(exact.clone());
        }
        for awaiting in &mut tracked.awaiting {
            for key in &mut awaiting.keys {
                if *key == legacy || *key == baseless {
                    key.clone_from(&exact);
                }
            }
        }
        for pending in &mut tracked.pending {
            if base_ref.is_some()
                && let RelayEvent::Overdue { base_ref: None, .. } = pending
                && pending.key(&tracked.repo, tracked.pr) == baseless
            {
                pending.clone_from(notice);
            }
        }
    }
    // Old queues can already contain both schemas after an interrupted upgrade.
    let mut queued = std::collections::BTreeSet::new();
    tracked.pending.retain(|event| {
        !matches!(event, RelayEvent::Overdue { .. })
            || (!tracked.sent.contains(&event.key(&tracked.repo, tracked.pr))
                && queued.insert(event.key(&tracked.repo, tracked.pr)))
    });
}
