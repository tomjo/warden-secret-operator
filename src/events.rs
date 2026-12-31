//! Kubernetes events on a WardenSecret, which `kubectl describe` shows.

use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::{Client, Resource};
use serde_json::Value;

use crate::crd::{
    ApplyCondition, ConditionStatus, ConditionType, WardenSecret, WardenSecretStatus,
};
use crate::logging;

/// Kubernetes refuses longer texts.
const MAX_NOTE_LENGTH: usize = 1024;

/// The message in the status if the item could not be read. The reason has the details.
pub const FETCH_PROBLEM: &str = "Could not fetch secret";
/// The message in the status if the Secret could not be written.
pub const WRITE_PROBLEM: &str = "Could not write secret";

/// A change of a Secret, or of whether a WardenSecret works.
#[derive(Debug, PartialEq)]
pub struct Change {
    type_: EventType,
    reason: &'static str,
    note: String,
}

impl Change {
    pub fn created<'a>(keys: impl Iterator<Item = &'a String>) -> Self {
        let names: Vec<_> = keys.map(String::as_str).collect();
        Self::new(
            "SecretCreated",
            format!("Created Secret, keys: {}", names.join(", ")),
        )
    }

    /// Describes a merge patch of a Secret, with the names of the keys but never their values.
    pub fn updated(patch: &Value) -> Self {
        let (removed, changed): (Vec<_>, Vec<_>) = patch["data"]
            .as_object()
            .into_iter()
            .flatten()
            .partition(|(_, value)| value.is_null());
        let mut note = "Updated Secret".to_owned();
        for (what, keys) in [("changed", changed), ("removed", removed)] {
            if !keys.is_empty() {
                let names: Vec<_> = keys.into_iter().map(|(name, _)| name.as_str()).collect();
                note += &format!(", {what} keys: {}", names.join(", "));
            }
        }
        if patch["data"].is_null() {
            note += ", only its metadata or type";
        }
        Self::new("SecretUpdated", note)
    }

    /// A problem that is new or different, or the end of one. Nothing for another attempt with the
    /// same result.
    pub fn of_status(
        before: Option<&WardenSecretStatus>,
        after: &WardenSecretStatus,
    ) -> Option<Self> {
        let before = before.and_then(ready_condition);
        let after = ready_condition(after)?;
        let had_problem = before.is_some_and(|before| before.status == ConditionStatus::False);
        if after.status != ConditionStatus::False {
            return had_problem.then(|| Self::new("Recovered", "Ready again".to_owned()));
        }
        let same = before.is_some_and(|before| {
            had_problem && (&before.message, &before.reason) == (&after.message, &after.reason)
        });
        if same {
            return None;
        }
        let reason = match after.message.as_deref() {
            Some(WRITE_PROBLEM) => "WriteFailed",
            _ => "FetchFailed",
        };
        Some(Change {
            type_: EventType::Warning,
            ..Self::new(reason, after.reason.clone().unwrap_or_default())
        })
    }

    fn new(reason: &'static str, mut note: String) -> Self {
        if note.chars().count() > MAX_NOTE_LENGTH {
            note = note.chars().take(MAX_NOTE_LENGTH - 3).collect::<String>() + "...";
        }
        Change {
            type_: EventType::Normal,
            reason,
            note,
        }
    }
}

fn ready_condition(status: &WardenSecretStatus) -> Option<&ApplyCondition> {
    let mut conditions = status.conditions.iter();
    conditions.find(|condition| condition.type_ == ConditionType::Ready)
}

/// Creates an event for the change. That already happened, so a failure is only logged.
pub async fn publish(client: Client, warden_secret: &WardenSecret, change: Change) {
    let reference = warden_secret.object_ref(&());
    let event = Event {
        type_: change.type_,
        reason: change.reason.to_owned(),
        note: Some(change.note),
        action: "Reconcile".to_owned(),
        secondary: None,
    };
    // A new recorder each time: a shared one adds later events to an earlier one, with the old note.
    let recorder = Recorder::new(client, Reporter::from("warden-secret-operator"));
    if let Err(err) = recorder.publish(&event, &reference).await {
        warn!(
            "Could not create an event for WardenSecret {}/{}: {}",
            reference.namespace.unwrap_or_default(),
            reference.name.unwrap_or_default(),
            logging::describe_kube_error(&err)
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn names_the_keys_but_not_the_values() {
        let note = |patch: Value| Change::updated(&patch).note;
        assert_eq!(
            note(json!({"data": {"a": "c2VjcmV0", "b": null, "c": "c2VjcmV0"}})),
            "Updated Secret, changed keys: a, c, removed keys: b"
        );
        assert_eq!(
            note(json!({"data": {"b": null}})),
            "Updated Secret, removed keys: b"
        );
        assert_eq!(
            note(json!({"metadata": {"annotations": {"a": "b"}}})),
            "Updated Secret, only its metadata or type"
        );
        let keys = ["a".to_owned(), "b".to_owned()];
        assert_eq!(
            Change::created(keys.iter()).note,
            "Created Secret, keys: a, b"
        );
    }

    #[test]
    fn reports_a_problem_once_and_its_end() {
        let status = |ready: &str, message: Option<&str>, reason: Option<&str>| {
            let condition = json!({
                "type": "Ready", "status": ready, "message": message, "reason": reason,
                "lastTransitionTime": "2026-01-01T00:00:00Z",
            });
            serde_json::from_value::<WardenSecretStatus>(json!({"conditions": [condition]}))
                .unwrap()
        };
        let change = |before: Option<&WardenSecretStatus>, after| {
            Change::of_status(before, after).map(|change| {
                (
                    change.type_ == EventType::Warning,
                    change.reason,
                    change.note,
                )
            })
        };
        let starting = status("Unknown", None, None);
        let ready = status("True", None, None);
        let missing = status("False", Some(FETCH_PROBLEM), Some("not found"));
        let outage = status("False", Some(FETCH_PROBLEM), Some("no answer"));
        let refused = status("False", Some(WRITE_PROBLEM), Some("refused"));

        for (before, after) in [
            (None, &ready),
            (Some(&starting), &ready),
            (Some(&ready), &ready),
            (Some(&missing), &missing),
        ] {
            assert_eq!(change(before, after), None);
        }
        for (before, after, reason, note) in [
            (None, &missing, "FetchFailed", "not found"),
            (Some(&starting), &missing, "FetchFailed", "not found"),
            (Some(&ready), &outage, "FetchFailed", "no answer"),
            (Some(&outage), &missing, "FetchFailed", "not found"),
            (Some(&ready), &refused, "WriteFailed", "refused"),
        ] {
            assert_eq!(change(before, after), Some((true, reason, note.to_owned())));
        }
        assert_eq!(
            change(Some(&refused), &ready),
            Some((false, "Recovered", "Ready again".to_owned()))
        );
    }

    #[test]
    fn shortens_a_note_that_is_too_long() {
        let key = "k".repeat(2000);
        for change in [
            Change::created([&key].into_iter()),
            Change::updated(&json!({"data": {&key: "MQ=="}})),
        ] {
            assert_eq!(change.note.len(), MAX_NOTE_LENGTH);
            assert!(change.note.ends_with("k..."));
        }
    }
}
