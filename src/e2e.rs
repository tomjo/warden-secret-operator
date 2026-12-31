//! Runs the image of the operator in a real cluster, with the files from `deploy/` and a throwaway
//! Vaultwarden. Start it with `.github/e2e-test.sh IMAGE`, which creates the cluster.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use k8s_openapi::ByteString;
use rbw::api::KdfType;
use serde_json::{json, Value};

use crate::vault::tests::vaultwarden::{NewItem, Vaultwarden, PASSWORD, USER};

const NAMESPACE: &str = "warden-secret-operator";
const OPERATOR: &str = "deployment/warden-secret-operator";

/// Runs kubectl in the cluster of the test. It never uses the default configuration, because that
/// can be of a real cluster.
fn try_kubectl(args: &[&str], input: &str) -> Result<String, String> {
    let kubeconfig = std::env::var("E2E_KUBECONFIG").expect("Start .github/e2e-test.sh instead");
    let mut child = Command::new("kubectl")
        .args(["--kubeconfig", &kubeconfig])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    match output.status.success() {
        true => Ok(String::from_utf8(output.stdout).unwrap()),
        false => Err(String::from_utf8(output.stderr).unwrap()),
    }
}

fn kubectl(args: &[&str]) -> String {
    try_kubectl(args, "").unwrap_or_else(|err| panic!("kubectl {args:?}: {err}"))
}

fn try_apply(object: &Value) -> Result<String, String> {
    try_kubectl(&["apply", "--filename=-"], &object.to_string())
}

fn apply(object: &Value) {
    try_apply(object).unwrap_or_else(|err| panic!("{object}: {err}"));
}

fn get(resource: &str, name: &str) -> Option<Value> {
    let object = try_kubectl(&["get", resource, name, "--output=json"], "").ok()?;
    Some(serde_json::from_str(&object).unwrap())
}

/// The content of a Secret, as text.
fn secret(name: &str) -> Value {
    let secret = get("secret", name).unwrap_or_default();
    let mut data = secret["data"].clone();
    for value in data
        .as_object_mut()
        .into_iter()
        .flat_map(|o| o.values_mut())
    {
        let bytes: ByteString = serde_json::from_value(value.clone()).unwrap();
        *value = json!(String::from_utf8_lossy(&bytes.0));
    }
    data
}

/// The status and the reason of the `Ready` condition.
fn ready(name: &str) -> (String, String) {
    let object = get("wardensecrets.v2.tomjo.net", name).unwrap_or_default();
    let condition = &object["status"]["conditions"][0];
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    (text(&condition["status"]), text(&condition["reason"]))
}

/// The reasons and texts of the events of a WardenSecret.
fn events(name: &str) -> Vec<(String, String)> {
    let selector =
        format!("--field-selector=involvedObject.kind=WardenSecret,involvedObject.name={name}");
    let events = kubectl(&["get", "events", &selector, "--output=json"]);
    let events: Value = serde_json::from_str(&events).unwrap();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let events = events["items"].as_array().unwrap().iter();
    events
        .map(|event| (text(&event["reason"]), text(&event["message"])))
        .collect()
}

async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "not true: {what}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    println!("{what}: after {:.1} s", start.elapsed().as_secs_f32());
}

fn warden_secret(version: &str, name: &str, item: &str) -> Value {
    json!({
        "apiVersion": format!("tomjo.net/{version}"),
        "kind": "WardenSecret",
        "metadata": {"name": name, "namespace": "default", "labels": {"app": name}},
        "spec": {"type": "Opaque", "item": item},
    })
}

/// Installs the CRD, with the old version `v1` that needs the conversion webhook.
fn install_crd(certificate: &str) {
    let file = "deploy/crd/wardensecrets.tomjo.net.yaml";
    let crd = kubectl(&[
        "create",
        "--dry-run=client",
        "--output=json",
        "--filename",
        file,
    ]);
    let mut crd: Value = serde_json::from_str(&crd).unwrap();
    let any = json!({"type": "object", "x-kubernetes-preserve-unknown-fields": true});
    let versions = crd["spec"]["versions"].as_array_mut().unwrap();
    versions.push(json!({
        "name": "v1",
        "served": true,
        "storage": false,
        "subresources": {"status": {}},
        "schema": {"openAPIV3Schema": any},
    }));
    crd["spec"]["conversion"] = json!({
        "strategy": "Webhook",
        "webhook": {
            "conversionReviewVersions": ["v1"],
            "clientConfig": {
                "caBundle": ByteString(certificate.as_bytes().to_vec()),
                "service": {
                    "namespace": NAMESPACE,
                    "name": "warden-secret-operator",
                    "path": "/crdconvert",
                    "port": 8080,
                },
            },
        },
    });
    apply(&crd);
    kubectl(&[
        "wait",
        "--for=condition=Established",
        "crd/wardensecrets.tomjo.net",
    ]);
}

fn install_operator(image: &str, vault_url: &str) {
    kubectl(&["create", "namespace", NAMESPACE]);
    let host = format!("warden-secret-operator.{NAMESPACE}.svc");
    let certificate = rcgen::generate_simple_self_signed([host]).unwrap();
    install_crd(&certificate.cert.pem());
    let object = |name: &str, content: Value| {
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": name, "namespace": NAMESPACE},
            "stringData": content,
        })
    };
    apply(&object(
        "warden-secret-operator",
        json!({
            "BW_OPERATOR_USER": USER,
            "BW_OPERATOR_PASS": PASSWORD,
            "BW_OPERATOR_URL": vault_url,
            "BW_OPERATOR_SYNC_INTERVAL": "30",
            "BW_OPERATOR_NOOP_REQUEUE_DELAY": "10",
            "BW_OPERATOR_WEBSERVER_TLS": "true",
        }),
    ));
    apply(&object(
        "certificate",
        json!({
            "tls.crt": certificate.cert.pem(),
            "tls.key": certificate.signing_key.serialize_pem(),
        }),
    ));
    let namespace = format!("--namespace={NAMESPACE}");
    kubectl(&["apply", &namespace, "--filename=deploy/manifests/"]);
    let patch = json!({"spec": {"template": {"spec": {
        "volumes": [{"name": "certificate", "secret": {"secretName": "certificate"}}],
        "containers": [{
            "name": "warden-secret-operator",
            "image": image,
            "imagePullPolicy": "Never",
            "volumeMounts": [{"name": "certificate", "mountPath": "/certs"}],
        }],
    }}}});
    kubectl(&["patch", &namespace, OPERATOR, "--patch", &patch.to_string()]);
    kubectl(&["rollout", "status", &namespace, OPERATOR, "--timeout=60s"]);
}

#[tokio::test]
#[ignore = "needs a cluster, start .github/e2e-test.sh"]
async fn end_to_end() {
    let image = std::env::var("E2E_IMAGE").expect("Start .github/e2e-test.sh instead");
    let mut vault = Vaultwarden::start(KdfType::Argon2id).await;
    let organization = vault.create_organization("organization").await;
    let collection = vault.create_collection(&organization, "apps").await;
    let item = |fields: &[&'static str], value, attachments| NewItem {
        name: "database",
        fields: fields.iter().map(|name| (*name, Some(value))).collect(),
        attachments,
        owner: Some((&organization, vec![&collection])),
        own_key: true,
        ..Default::default()
    };
    let first = item(
        &["password", "old"],
        "s3cret-1",
        vec![("ca.pem", b"s3cret-file")],
    );
    let first = vault.create_item(first).await;
    install_operator(&image, &vault.join_network("kind"));

    // Also through the old version, for which Kubernetes calls the conversion webhook.
    apply(&warden_secret("v2", "new", "apps/database"));
    // A Service sends traffic to a new pod only a moment after the pod is ready.
    let converted = warden_secret("v1", "converted", "/database");
    wait_until("the webhook can be reached", || {
        try_apply(&converted).is_ok()
    })
    .await;
    apply(&warden_secret("v2", "missing", "apps/nothing"));
    let expected = json!({"password": "s3cret-1", "old": "s3cret-1", "ca.pem": "s3cret-file"});
    for name in ["new", "converted"] {
        wait_until(&format!("Secret {name} is created"), || {
            secret(name) == expected
        })
        .await;
        wait_until(&format!("{name} is ready"), || ready(name).0 == "True").await;
    }
    let old_version = get("wardensecrets.v1.tomjo.net", "converted").unwrap();
    assert_eq!(old_version["status"]["conditions"][0]["status"], true);
    assert_eq!(
        get("secret", "new").unwrap()["metadata"]["labels"]["app"],
        "new"
    );
    wait_until("the missing item is reported", || {
        ready("missing").1.contains("not found")
    })
    .await;
    assert_eq!(get("secret", "missing"), None);

    let by_hand = r#"{"stringData": {"password": "edited", "mine": "by hand"}}"#;
    kubectl(&["patch", "secret", "new", "--patch", by_hand]);
    wait_until("the edited value is restored", || {
        secret("new")["password"] == "s3cret-1"
    })
    .await;
    kubectl(&["delete", "secret", "converted"]);
    wait_until("the deleted Secret is restored", || {
        secret("converted") == expected
    })
    .await;

    vault.trash_item(&first).await;
    vault
        .create_item(item(&["password", "extra"], "s3cret-2", vec![]))
        .await;
    let changed = json!({"password": "s3cret-2", "extra": "s3cret-2"});
    wait_until("the change in the vault arrives", || {
        secret("converted") == changed
    })
    .await;
    let with_mine = json!({"password": "s3cret-2", "extra": "s3cret-2", "mine": "by hand"});
    wait_until("the key added by hand stays", || secret("new") == with_mine).await;
    let expected_events = [
        (
            "SecretCreated",
            "Created Secret, keys: ca.pem, old, password",
        ),
        ("SecretUpdated", "Updated Secret, changed keys: password"),
        (
            "SecretUpdated",
            "Updated Secret, changed keys: extra, password, removed keys: ca.pem, old",
        ),
    ]
    .map(|(reason, note)| (reason.to_owned(), note.to_owned()));
    wait_until("each change has its own event", || {
        let events = events("new");
        events.len() == 3 && expected_events.iter().all(|event| events.contains(event))
    })
    .await;

    // The permission for events is the last one in the file.
    let without_events = r#"[{"op": "remove", "path": "/rules/4"}]"#;
    let role = "clusterrole/warden-secret-operator";
    kubectl(&["patch", role, "--type=json", "--patch", without_events]);
    let user = format!("--as=system:serviceaccount:{NAMESPACE}:warden-secret-operator");
    wait_until("events are not allowed", || {
        let verb = ["auth", "can-i", "create", "events.events.k8s.io", &user];
        try_kubectl(&verb, "").is_err()
    })
    .await;
    kubectl(&["delete", "secret", "converted"]);
    wait_until("the Secret is restored without an event", || {
        secret("converted") == changed && ready("converted").0 == "True"
    })
    .await;

    let last_updated = || {
        let object = get("wardensecrets.v2.tomjo.net", "new").unwrap_or_default();
        object["status"]["lastUpdated"].clone()
    };
    let updated_at = last_updated();
    assert!(updated_at.is_string(), "{updated_at}");
    kubectl(&[
        "apply",
        "--filename=deploy/manifests/bitwarden-operator.rbac.yaml",
    ]);
    wait_until("events are allowed again", || {
        let verb = ["auth", "can-i", "create", "events.events.k8s.io", &user];
        try_kubectl(&verb, "").is_ok()
    })
    .await;
    // Kubernetes does not allow another type for an existing Secret.
    for (type_, expected) in [("other", "False"), ("Opaque", "True")] {
        let patch = json!({"spec": {"type": type_}}).to_string();
        let resource = "wardensecrets.v2.tomjo.net";
        kubectl(&[
            "patch",
            resource,
            "converted",
            "--type=merge",
            "--patch",
            &patch,
        ]);
        wait_until(&format!("type {type_} gives {expected}"), || {
            ready("converted").0 == expected
        })
        .await;
    }

    // One event for each problem, also after several attempts.
    let count = |name: &str, reason: &str, note: &str| {
        let events = events(name).into_iter();
        events
            .filter(|event| event.0 == reason && event.1.contains(note))
            .count()
    };
    assert_eq!(count("missing", "FetchFailed", ""), 1);
    // The operator creates an event just after it writes the status.
    wait_until("the refused type and its end have an event", || {
        ["WriteFailed", "Recovered"].map(|reason| count("converted", reason, "")) == [1, 1]
    })
    .await;

    vault.stop();
    wait_until("the outage is reported", || {
        ready("new").1.contains("could not reach")
    })
    .await;
    assert_eq!(secret("new"), with_mine);
    vault.start_again();
    wait_until("the operator recovers", || ready("new").0 == "True").await;
    assert_eq!(last_updated(), updated_at);
    wait_until("the end of the outage has an event", || {
        count("new", "Recovered", "") == 1
    })
    .await;
    // More than one if the network gives another error later.
    assert!(count("new", "FetchFailed", "could not reach") >= 1);
    assert_eq!(secret("new"), with_mine);

    let namespace = format!("--namespace={NAMESPACE}");
    let log = kubectl(&["logs", &namespace, OPERATOR, "--tail=-1"]);
    assert!(log.contains("Updated Secret default/new"), "{log}");
    assert!(
        log.contains("Could not create an event for WardenSecret default/converted"),
        "{log}"
    );
    for value in ["s3cret", "by hand", "edited", PASSWORD, "eyJ"] {
        assert!(!log.contains(value), "{value} is in the log");
    }
    let pods = kubectl(&["get", "pods", &namespace, "--output=json"]);
    let pods: Value = serde_json::from_str(&pods).unwrap();
    let restarts = &pods["items"][0]["status"]["containerStatuses"][0]["restartCount"];
    assert_eq!(restarts, 0, "{log}");

    kubectl(&[
        "delete",
        "wardensecrets.v2.tomjo.net",
        "--all",
        "--timeout=30s",
    ]);
    for name in ["new", "converted"] {
        assert_eq!(get("secret", name), None);
    }
}
