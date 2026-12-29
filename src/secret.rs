//! Compares a Secret with what it should contain.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use k8s_openapi::ByteString;
use kube::ResourceExt;
use serde_json::{json, Value};

use crate::vault::Item;

/// The names of the keys that the operator wrote, as a JSON list. Only those are ever removed.
pub const KEYS_ANNOTATION: &str = "wardensecrets.tomjo.net/keys";

/// The value of the annotation for these keys.
pub fn key_names<'a>(names: impl Iterator<Item = &'a String>) -> String {
    json!(names.collect::<Vec<_>>()).to_string()
}

/// The names in the annotation, if there is a valid one.
fn written_keys(secret: &Secret) -> Option<Vec<String>> {
    serde_json::from_str(secret.annotations().get(KEYS_ANNOTATION)?).ok()
}

/// The keys in the Secret that the item does not have: first the ones that the operator wrote
/// earlier, then the ones that it did not write, or not that it knows of.
pub fn extra_keys<'a>(
    secret: &'a Secret,
    data: &BTreeMap<String, ByteString>,
) -> (Vec<&'a str>, Vec<&'a str>) {
    let written = written_keys(secret).unwrap_or_default();
    secret
        .data
        .iter()
        .flatten()
        .map(|(name, _)| name.as_str())
        .filter(|name| !data.contains_key(*name))
        .partition(|name| written.iter().any(|written| written == name))
}

/// The keys of the Secret. A field wins from an attachment with the same name.
pub fn data_of(item: Item) -> BTreeMap<String, ByteString> {
    let fields = item
        .fields
        .into_iter()
        .map(|(name, value)| (name, ByteString(value.into_bytes())));
    let mut data = item.attachments;
    data.extend(fields);
    data
}

/// A merge patch with only what differs, or nothing if the Secret is as it should be. Keys that the
/// operator did not write and other owners stay. Kubernetes refuses the patch if the Secret was changed
/// or replaced in the meantime.
pub fn changes(
    secret: &Secret,
    type_: &str,
    data: &BTreeMap<String, ByteString>,
    owner: &OwnerReference,
) -> Option<Value> {
    let mut patch = json!({});

    let current_data = secret.data.as_ref();
    let (removed, _) = extra_keys(secret, data);
    // In a merge patch, `null` removes a key.
    let changed_data: BTreeMap<_, _> = data
        .iter()
        .filter(|(name, value)| current_data.and_then(|data| data.get(*name)) != Some(*value))
        .map(|(name, value)| (name.as_str(), Some(value)))
        .chain(removed.into_iter().map(|name| (name, None)))
        .collect();
    if !changed_data.is_empty() {
        patch["data"] = json!(changed_data);
    }

    // Versions up to v0.3.1 did not record their keys, but did make the WardenSecret an owner.
    let written_by_old_version = written_keys(secret).is_none()
        && secret
            .owner_references()
            .iter()
            .any(|current| current.uid == owner.uid);
    let written = written_keys(secret).unwrap_or_default();
    // A key that someone else added with the same value is not from the operator.
    let names = key_names(data.keys().filter(|name| {
        written_by_old_version || written.contains(name) || changed_data.contains_key(name.as_str())
    }));
    if secret.annotations().get(KEYS_ANNOTATION) != Some(&names) {
        patch["metadata"]["annotations"] = json!({ KEYS_ANNOTATION: names });
    }

    let mut owners = secret.metadata.owner_references.clone().unwrap_or_default();
    match owners.iter_mut().find(|current| current.uid == owner.uid) {
        Some(current) => *current = owner.clone(),
        None => owners.push(owner.clone()),
    }
    if secret.metadata.owner_references.as_ref() != Some(&owners) {
        patch["metadata"]["ownerReferences"] = json!(owners);
    }

    // Kubernetes makes this of an empty type.
    let type_ = if type_.is_empty() { "Opaque" } else { type_ };
    if secret.type_.as_deref() != Some(type_) {
        patch["type"] = json!(type_);
    }

    if patch == json!({}) {
        return None;
    }
    if let Some(version) = &secret.metadata.resource_version {
        patch["metadata"]["resourceVersion"] = json!(version);
    }
    Some(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(uid: &str) -> OwnerReference {
        OwnerReference {
            uid: uid.to_owned(),
            ..Default::default()
        }
    }

    fn data(data: &[(&str, &str)]) -> BTreeMap<String, ByteString> {
        data.iter()
            .map(|(name, value)| (name.to_string(), ByteString(value.as_bytes().to_vec())))
            .collect()
    }

    /// A Secret of which the operator wrote these keys.
    fn secret(written: &str) -> Secret {
        let mut secret = Secret {
            data: Some(data(&[("a", "1"), ("b", "2"), ("by hand", "3")])),
            type_: Some("Opaque".to_owned()),
            ..Default::default()
        };
        secret.metadata.owner_references = Some(vec![owner("other"), owner("me")]);
        secret.metadata.annotations = Some(BTreeMap::from([(
            KEYS_ANNOTATION.to_owned(),
            written.to_owned(),
        )]));
        secret
    }

    const BOTH: &str = r#"["a","b"]"#;

    #[test]
    fn an_equal_secret_has_no_changes() {
        let wanted = data(&[("a", "1"), ("b", "2")]);
        for type_ in ["Opaque", ""] {
            assert_eq!(changes(&secret(BOTH), type_, &wanted, &owner("me")), None);
        }
    }

    #[test]
    fn only_differences_are_written() {
        let wanted = data(&[("a", "1"), ("b", "new")]);
        assert_eq!(
            changes(&secret(BOTH), "Opaque", &wanted, &owner("me")),
            Some(json!({ "data": { "b": "bmV3" } }))
        );
        let wanted = data(&[("a", "1"), ("b", "2")]);
        assert_eq!(
            changes(&secret(BOTH), "other", &wanted, &owner("me")),
            Some(json!({ "type": "other" }))
        );
    }

    #[test]
    fn a_renamed_key_is_replaced() {
        let wanted = data(&[("a", "1"), ("c", "2")]);
        assert_eq!(
            changes(&secret(BOTH), "Opaque", &wanted, &owner("me")),
            Some(json!({
                "data": { "b": null, "c": "Mg==" },
                "metadata": { "annotations": { KEYS_ANNOTATION: r#"["a","c"]"# } },
            }))
        );
    }

    #[test]
    fn keys_that_the_operator_did_not_write_stay() {
        let wanted = data(&[("a", "1")]);
        assert_eq!(
            extra_keys(&secret(BOTH), &wanted),
            (vec!["b"], vec!["by hand"])
        );
        // From before the annotation, or after someone broke it.
        let mut without = secret(BOTH);
        without.metadata.annotations = None;
        for secret in [without, secret("broken")] {
            assert_eq!(extra_keys(&secret, &wanted), (vec![], vec!["b", "by hand"]));
            assert_eq!(
                changes(&secret, "Opaque", &wanted, &owner("me")),
                Some(json!({ "metadata": { "annotations": { KEYS_ANNOTATION: r#"["a"]"# } } }))
            );
        }
        // A key that is already gone needs no change of the data.
        let mut gone = secret(BOTH);
        gone.data = Some(wanted.clone());
        let patch = changes(&gone, "Opaque", &wanted, &owner("me")).unwrap();
        assert_eq!(patch.get("data"), None);
    }

    #[test]
    fn a_key_that_already_had_the_right_value_is_not_claimed() {
        let recorded = |secret: &Secret, wanted: &[(&str, &str)]| {
            changes(secret, "Opaque", &data(wanted), &owner("me"))
                .map(|patch| patch["metadata"]["annotations"][KEYS_ANNOTATION].clone())
        };
        let same = [("a", "1"), ("b", "2"), ("by hand", "3")];
        assert_eq!(recorded(&secret(BOTH), &same), None);
        let changed = [("a", "1"), ("b", "2"), ("by hand", "new")];
        let all = json!(r#"["a","b","by hand"]"#);
        assert_eq!(recorded(&secret(BOTH), &changed), Some(all.clone()));

        // Without the annotation it depends on whether the operator was here before.
        let mut without = secret(BOTH);
        without.metadata.annotations = None;
        assert_eq!(recorded(&without, &same), Some(all));
        without.metadata.owner_references = None;
        assert_eq!(recorded(&without, &same), Some(json!("[]")));
    }

    #[test]
    fn a_change_is_only_for_the_version_that_was_compared() {
        let mut secret = secret(BOTH);
        secret.metadata.resource_version = Some("7".to_owned());
        let patch = |wanted| changes(&secret, "Opaque", &data(wanted), &owner("me"));
        assert_eq!(patch(&[("a", "1"), ("b", "2")]), None);
        let patch = patch(&[("a", "1")]).unwrap();
        assert_eq!(patch["metadata"]["resourceVersion"], json!("7"));
    }

    #[test]
    fn an_owner_is_added_to_the_others() {
        let wanted = data(&[("a", "1"), ("b", "2")]);
        let patch = changes(&secret(BOTH), "Opaque", &wanted, &owner("new")).unwrap();
        let owners: Vec<_> = patch["metadata"]["ownerReferences"]
            .as_array()
            .unwrap()
            .iter()
            .map(|owner| owner["uid"].as_str().unwrap())
            .collect();
        assert_eq!(owners, ["other", "me", "new"]);
        assert_eq!(patch.as_object().unwrap().len(), 1);

        let empty = changes(&Secret::default(), "Opaque", &wanted, &owner("me")).unwrap();
        assert_eq!(empty.as_object().unwrap().len(), 3);
        assert_eq!(empty["metadata"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn a_field_wins_from_an_attachment() {
        let item = Item {
            fields: BTreeMap::from([("a".to_owned(), "field".to_owned())]),
            attachments: data(&[("a", "attachment"), ("b", "attachment")]),
        };
        assert_eq!(data_of(item), data(&[("a", "field"), ("b", "attachment")]));
    }
}
