//! Compares a Secret with what it should contain.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use k8s_openapi::ByteString;
use serde_json::{json, Value};

use crate::vault::Item;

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

/// A merge patch with only what differs, or nothing if the Secret is as it should be. Other keys in
/// the Secret and other owners stay.
pub fn changes(
    secret: &Secret,
    type_: &str,
    data: &BTreeMap<String, ByteString>,
    owner: &OwnerReference,
) -> Option<Value> {
    let mut patch = json!({});

    let current_data = secret.data.as_ref();
    let changed_data: BTreeMap<_, _> = data
        .iter()
        .filter(|(name, value)| current_data.and_then(|data| data.get(*name)) != Some(*value))
        .collect();
    if !changed_data.is_empty() {
        patch["data"] = json!(changed_data);
    }

    let mut owners = secret.metadata.owner_references.clone().unwrap_or_default();
    match owners.iter_mut().find(|current| current.uid == owner.uid) {
        Some(current) => *current = owner.clone(),
        None => owners.push(owner.clone()),
    }
    if secret.metadata.owner_references.as_ref() != Some(&owners) {
        patch["metadata"] = json!({ "ownerReferences": owners });
    }

    // Kubernetes makes this of an empty type.
    let type_ = if type_.is_empty() { "Opaque" } else { type_ };
    if secret.type_.as_deref() != Some(type_) {
        patch["type"] = json!(type_);
    }

    (patch != json!({})).then_some(patch)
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

    fn secret() -> Secret {
        let mut secret = Secret {
            data: Some(data(&[("a", "1"), ("b", "2"), ("by hand", "3")])),
            type_: Some("Opaque".to_owned()),
            ..Default::default()
        };
        secret.metadata.owner_references = Some(vec![owner("other"), owner("me")]);
        secret
    }

    #[test]
    fn an_equal_secret_has_no_changes() {
        let wanted = data(&[("a", "1"), ("b", "2")]);
        for type_ in ["Opaque", ""] {
            assert_eq!(changes(&secret(), type_, &wanted, &owner("me")), None);
        }
    }

    #[test]
    fn only_differences_are_written() {
        let wanted = data(&[("a", "1"), ("b", "new"), ("c", "")]);
        assert_eq!(
            changes(&secret(), "Opaque", &wanted, &owner("me")),
            Some(json!({ "data": { "b": "bmV3", "c": "" } }))
        );
        assert_eq!(
            changes(&secret(), "other", &data(&[]), &owner("me")),
            Some(json!({ "type": "other" }))
        );
    }

    #[test]
    fn an_owner_is_added_to_the_others() {
        let patch = changes(&secret(), "Opaque", &data(&[]), &owner("new")).unwrap();
        let owners: Vec<_> = patch["metadata"]["ownerReferences"]
            .as_array()
            .unwrap()
            .iter()
            .map(|owner| owner["uid"].as_str().unwrap())
            .collect();
        assert_eq!(owners, ["other", "me", "new"]);
        assert_eq!(patch.as_object().unwrap().len(), 1);

        let empty = changes(
            &Secret::default(),
            "Opaque",
            &data(&[("a", "1")]),
            &owner("me"),
        );
        assert_eq!(empty.unwrap().as_object().unwrap().len(), 3);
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
