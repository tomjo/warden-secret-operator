//! Kubernetes events on a WardenSecret, which `kubectl describe` shows.

use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::{Client, Resource};
use serde_json::Value;

use crate::crd::WardenSecret;
use crate::logging;

/// Kubernetes refuses longer texts.
const MAX_NOTE_LENGTH: usize = 1024;

/// What was done with a Secret.
#[derive(Debug, PartialEq)]
pub struct Change {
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

    fn new(reason: &'static str, mut note: String) -> Self {
        if note.chars().count() > MAX_NOTE_LENGTH {
            note = note.chars().take(MAX_NOTE_LENGTH - 3).collect::<String>() + "...";
        }
        Change { reason, note }
    }
}

/// Creates an event for the change. The Secret is already written, so a failure is only logged.
pub async fn publish(client: Client, warden_secret: &WardenSecret, change: Change) {
    let reference = warden_secret.object_ref(&());
    let event = Event {
        type_: EventType::Normal,
        reason: change.reason.to_owned(),
        note: Some(change.note),
        action: "WriteSecret".to_owned(),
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
