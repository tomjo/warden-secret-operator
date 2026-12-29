#[macro_use]
extern crate log;

use std::borrow::ToOwned;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::sync::{Arc, Mutex as SyncMutex, PoisonError};

use config::Config;
use const_format::formatcp;
use futures::stream::StreamExt;
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use k8s_openapi::jiff::Timestamp;
use k8s_openapi::ByteString;
use kube::api::{DeleteParams, Patch, PatchParams, PostParams};
use kube::runtime::watcher::Config as WatcherConfig;
use kube::Resource;
use kube::ResourceExt;
use kube::{client::Client, runtime::controller::Action, runtime::Controller, Api};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};

use crate::crd::{
    get_api_version, get_kind, ApplyCondition, ConditionStatus, ConditionType, WardenSecret,
    WardenSecretStatus,
};
use crate::vault::{Item, VaultClient, VaultError};

mod backoff;
mod conversion;
mod crd;
mod logging;
mod vault;
mod webserver;

const BW_OPERATOR_ENV_PREFIX: &'static str = "BW_OPERATOR";
const ENV_CONFIG_PATH: &'static str = formatcp!("{}_CONFIG", BW_OPERATOR_ENV_PREFIX);
const ENV_NOOP_REQUEUE_DELAY: &'static str =
    formatcp!("{}_NOOP_REQUEUE_DELAY", BW_OPERATOR_ENV_PREFIX);
const DEFAULT_CONFIG_PATH: &'static str = "config/config";
const DEFAULT_NOOP_REQUEUE_DELAY: u64 = 300;

// TODO Watch secret deletion, if owner refs contains a wardensecret, recreate
// TODO refresh interval in spec (optional) -> default 5min?
// TODO config option vault sync interval
#[tokio::main]
async fn main() {
    logging::init();

    let config: Config = Config::builder()
        .add_source(config::File::with_name(
            &env::var(ENV_CONFIG_PATH).unwrap_or(DEFAULT_CONFIG_PATH.to_owned()),
        ))
        .add_source(config::Environment::with_prefix(BW_OPERATOR_ENV_PREFIX))
        .build()
        .unwrap_or_else(|err| {
            panic!(
                "Could not initialize config: {}",
                logging::describe_config_error(&err)
            )
        });

    webserver::spawn(&config);

    let vault = Mutex::new(VaultClient::new(&config));

    let kubernetes_client: Client = Client::try_default()
        .await
        .expect("Expected a valid KUBECONFIG environment variable.");

    let api: Api<WardenSecret> = Api::all(kubernetes_client.clone());
    let context: Arc<ContextData> = Arc::new(ContextData::new(kubernetes_client.clone(), vault));

    setup_periodic_vault_sync(context.clone(), Duration::from_secs(300));

    // The controller comes from the `kube_runtime` crate and manages the reconciliation process.
    // It requires the following information:
    // - `kube::Api<T>` this controller "owns". In this case, `T = WardenSecret`, as this controller owns the `WardenSecret` resource,
    // - `kube::api::ListParams` to select the `WardenSecret` resources with. Can be used for WardenSecret filtering `WardenSecret` resources before reconciliation,
    // - `reconcile` function with reconciliation logic to be called each time a resource of `WardenSecret` kind is created/updated/deleted,
    // - `on_error` function to call whenever reconciliation fails.
    Controller::new(api.clone(), WatcherConfig::default())
        .run(reconcile, on_error, context)
        .for_each(|reconciliation_result| async move {
            match reconciliation_result {
                Ok((warden_secret, _)) => debug!("Reconciled {}", warden_secret),
                Err(err) => error!("{}", logging::describe_controller_error(&err)),
            }
        })
        .await;
}

fn setup_periodic_vault_sync(context: Arc<ContextData>, period: Duration) {
    tokio::spawn(async move {
        loop {
            debug!("Syncing vault");
            let mut vault = context.vault.lock().await;
            let result = vault.sync().await;
            let delay = vault.retry_in().unwrap_or(period);
            drop(vault);
            if let Err(err) = result {
                error!(
                    "Could not sync vault, next attempt in {} s: {}",
                    delay.as_secs_f32().round(),
                    err
                );
            }
            tokio::time::sleep(delay).await;
        }
    });
}

struct ContextData {
    client: Client,
    vault: Mutex<VaultClient>,
    /// The WardenSecrets that failed, by their uid.
    failures: SyncMutex<HashMap<String, Failure>>,
}

struct Failure {
    /// A changed spec does not have to wait.
    generation: Option<i64>,
    /// Failures in a row.
    count: u32,
    retry_at: Instant,
}

impl ContextData {
    pub fn new(client: Client, vault: Mutex<VaultClient>) -> Self {
        ContextData {
            client,
            vault,
            failures: SyncMutex::default(),
        }
    }

    /// Remembers a failure and returns how long to wait before the next attempt: `delay`, or else
    /// longer after each failure.
    fn delay_after_failure(
        &self,
        warden_secret: &WardenSecret,
        delay: Option<Duration>,
    ) -> Duration {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        let uid = warden_secret.uid().unwrap_or_default();
        let generation = warden_secret.meta().generation;
        let earlier = failures
            .get(&uid)
            .filter(|failure| failure.generation == generation)
            .map_or(0, |failure| failure.count);
        // Waiting for the vault server says nothing about the WardenSecret itself.
        let count = match delay {
            Some(_) => earlier,
            None => earlier.saturating_add(1),
        };
        let delay = delay.unwrap_or_else(|| backoff::delay(count));
        failures.insert(
            uid,
            Failure {
                generation,
                count,
                retry_at: Instant::now() + delay,
            },
        );
        delay
    }

    /// How long a WardenSecret that failed still has to wait. Its own status update also causes a
    /// reconciliation, which comes too early.
    fn remaining_delay(&self, warden_secret: &WardenSecret) -> Option<Duration> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&warden_secret.uid().unwrap_or_default())
            .filter(|failure| failure.generation == warden_secret.meta().generation)
            .map(|failure| failure.retry_at.saturating_duration_since(Instant::now()))
            .filter(|delay| !delay.is_zero())
    }

    fn forget_failures(&self, warden_secret: &WardenSecret) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&warden_secret.uid().unwrap_or_default());
    }
}

enum WardenSecretAction {
    Create,
    Update,
    Delete,
    NoOp,
}

async fn reconcile(
    warden_secret: Arc<WardenSecret>,
    context: Arc<ContextData>,
) -> Result<Action, Error> {
    let client: Client = context.client.clone();

    let namespace: String = match warden_secret.namespace() {
        None => "default".to_string(),
        Some(namespace) => namespace,
    };

    let name = warden_secret.name_any();

    let action = determine_action(&warden_secret);
    if !matches!(action, WardenSecretAction::Delete) {
        if let Some(delay) = context.remaining_delay(&warden_secret) {
            return Ok(Action::requeue(delay));
        }
    }

    return match action {
        WardenSecretAction::Create => {
            debug!("Creating WardenSecret {}/{}", namespace, name);
            let warden_secret_api: Api<WardenSecret> = Api::namespaced(client.clone(), &namespace);
            let mut status = WardenSecretStatus {
                start_time: Some(Timestamp::now().to_string()),
                conditions: vec![ApplyCondition {
                    type_: ConditionType::Ready,
                    status: ConditionStatus::Unknown,
                    last_transition: Timestamp::now().to_string(),
                    message: None,
                    reason: None,
                }],
                observed_generation: warden_secret.meta().generation,
            };
            patch_status(&warden_secret_api, &name, &status).await?;
            add_finalizer(&warden_secret_api, &name).await?;
            status = update_ready_condition(
                status,
                ApplyCondition {
                    type_: ConditionType::Ready,
                    status: ConditionStatus::True,
                    last_transition: Timestamp::now().to_string(),
                    message: None,
                    reason: None,
                },
            );
            patch_status(&warden_secret_api, &name, &status).await?;
            update_secret_with_vault_secrets(
                &warden_secret,
                &client,
                &namespace,
                &name,
                &warden_secret_api,
                status,
                context,
            )
            .await
        }
        WardenSecretAction::Update => {
            let warden_secret_api: Api<WardenSecret> = Api::namespaced(client.clone(), &namespace);
            let status = warden_secret_api
                .get_status(&name)
                .await?
                .status
                .and_then(|mut x| {
                    x.observed_generation = warden_secret.meta().generation;
                    Some(x)
                })
                .unwrap_or(WardenSecretStatus {
                    conditions: vec![ApplyCondition {
                        type_: ConditionType::Ready,
                        status: ConditionStatus::Unknown,
                        last_transition: Timestamp::now().to_string(),
                        message: None,
                        reason: None,
                    }],
                    observed_generation: warden_secret.meta().generation,
                    start_time: Some(Timestamp::now().to_string()),
                });
            update_secret_with_vault_secrets(
                &warden_secret,
                &client,
                &namespace,
                &name,
                &warden_secret_api,
                status,
                context,
            )
            .await
        }
        WardenSecretAction::Delete => {
            delete_secret(client.clone(), &name, &namespace).await?;
            delete_finalizer(client, &name, &namespace).await?;
            context.forget_failures(&warden_secret);
            Ok(Action::await_change())
        }
        WardenSecretAction::NoOp => Ok(Action::requeue(Duration::from_secs(
            env::var(ENV_NOOP_REQUEUE_DELAY)
                .map(|x| {
                    x.parse::<u64>()
                        .expect("NOOP_REQUEUE_DELAY should be u64 parseable")
                })
                .unwrap_or(DEFAULT_NOOP_REQUEUE_DELAY),
        ))),
    };
}

async fn update_secret_with_vault_secrets(
    warden_secret: &Arc<WardenSecret>,
    client: &Client,
    namespace: &String,
    name: &String,
    warden_secret_api: &Api<WardenSecret>,
    status: WardenSecretStatus,
    context: Arc<ContextData>,
) -> Result<Action, Error> {
    let mut vault = context.vault.lock().await;
    let item = vault.fetch_item(&warden_secret.spec.item).await;
    let vault_retry_in = vault.retry_in();
    drop(vault);
    match item {
        Ok(Item {
            fields: string_secrets,
            attachments: secrets,
        }) => {
            let secret_api: Api<Secret> = Api::namespaced(client.clone(), &namespace);

            let owner_ref = create_owner_ref_for(&warden_secret)?;

            let labels: BTreeMap<String, String> = warden_secret
                .metadata
                .labels
                .clone()
                .unwrap_or(BTreeMap::new());
            let annotations: BTreeMap<String, String> = warden_secret
                .metadata
                .annotations
                .clone()
                .unwrap_or(BTreeMap::new());

            let existing_secret = secret_api.get_opt(&name).await?;
            if existing_secret.is_some() {
                let secret = existing_secret.unwrap();
                let mut owner_references: Vec<OwnerReference> =
                    secret.metadata.owner_references.unwrap_or(vec![]);
                add_or_update_owner_ref(&mut owner_references, owner_ref);
                merge_secret(
                    secret_api,
                    owner_references,
                    &name,
                    &warden_secret.spec.type_,
                    string_secrets,
                    secrets,
                    labels,
                    annotations,
                )
                .await?;
                info!("Updated Secret {}/{}", namespace, name);
            } else {
                create_secret(
                    secret_api,
                    owner_ref,
                    &name,
                    &namespace,
                    &warden_secret.spec.type_,
                    string_secrets,
                    secrets,
                    labels,
                    annotations,
                )
                .await?;
                info!("Created Secret {}/{}", namespace, name);
            }
            update_status(&warden_secret_api, &name, status, None).await?;
            context.forget_failures(warden_secret);
            Ok(Action::requeue(Duration::from_secs(10)))
        }
        Err(err) => {
            error(&warden_secret_api, &namespace, &name, status, err).await?;
            Ok(Action::requeue(
                context.delay_after_failure(warden_secret, vault_retry_in),
            ))
        }
    }
}

fn add_or_update_owner_ref(owner_references: &mut Vec<OwnerReference>, owner_ref: OwnerReference) {
    for existing_owner_ref in &mut *owner_references {
        if existing_owner_ref.uid == owner_ref.uid {
            *existing_owner_ref = owner_ref;
            return;
        }
    }
    owner_references.push(owner_ref);
}

fn create_owner_ref_for(warden_secret: &Arc<WardenSecret>) -> Result<OwnerReference, Error> {
    let warden_secret_object_ref = warden_secret.object_ref(&());
    Ok(OwnerReference {
        api_version: warden_secret_object_ref.api_version.unwrap(),
        kind: warden_secret_object_ref.kind.unwrap(),
        name: warden_secret
            .metadata
            .name
            .clone()
            .ok_or(Error::UserInputError(
                format!(
                    "WardenSecret without name, uid: {}",
                    warden_secret.uid().unwrap()
                )
                .to_string(),
            ))?,
        uid: warden_secret.uid().unwrap(),
        block_owner_deletion: Some(true),
        controller: None,
    })
}

fn update_ready_condition(
    mut status: WardenSecretStatus,
    new_condition: ApplyCondition,
) -> WardenSecretStatus {
    if new_condition.type_ != ConditionType::Ready {
        panic!("Can only update Ready condition")
    }
    for i in 0..status.conditions.len() {
        if status.conditions[i].type_ == ConditionType::Ready {
            status.conditions[i] = new_condition;
            return status;
        }
    }
    status.conditions.push(new_condition);
    return status;
}

async fn error(
    warden_secret_api: &Api<WardenSecret>,
    namespace: &String,
    name: &String,
    status: WardenSecretStatus,
    err: VaultError,
) -> Result<(), Error> {
    error!(
        "Could not fetch the vault item for WardenSecret {}/{}: {}",
        namespace, name, err
    );
    update_status(&warden_secret_api, &name, status, Some(err)).await?;
    Ok(())
}

fn determine_action(warden_secret: &WardenSecret) -> WardenSecretAction {
    return if warden_secret.meta().deletion_timestamp.is_some() {
        WardenSecretAction::Delete
    } else if warden_secret
        .meta()
        .finalizers
        .as_ref()
        .map_or(true, |finalizers| finalizers.is_empty())
    {
        WardenSecretAction::Create
    } else if warden_secret.metadata.generation != warden_secret.get_observed_generation()
        || !warden_secret
            .status
            .as_ref()
            .is_some_and(WardenSecretStatus::is_ready)
    {
        WardenSecretAction::Update
    } else {
        WardenSecretAction::NoOp
    };
}

pub async fn add_finalizer(api: &Api<WardenSecret>, name: &str) -> Result<WardenSecret, Error> {
    let finalizer: Value = json!({
        "metadata": {
            "finalizers": ["wardensecrets.tomjo.net/finalizer.secret"]
        }
    });

    let patch: Patch<&Value> = Patch::Merge(&finalizer);
    Ok(api.patch(name, &PatchParams::default(), &patch).await?)
}

pub async fn patch_status(
    warden_secret_api: &Api<WardenSecret>,
    name: &str,
    status: &WardenSecretStatus,
) -> Result<WardenSecret, Error> {
    let status_json: Value = json!({
        "apiVersion": get_api_version(),
        "kind": get_kind(),
        "status": status
    });
    let patch: Patch<&Value> = Patch::Apply(&status_json);
    let pp = PatchParams::apply("warden-secret-operator").force();
    let o = warden_secret_api.patch_status(name, &pp, &patch).await?;
    Ok(o)
}

pub async fn update_status(
    warden_secret_api: &Api<WardenSecret>,
    name: &str,
    mut status: WardenSecretStatus,
    error: Option<VaultError>,
) -> Result<WardenSecret, Error> {
    for (pos, condition) in status.conditions.iter().enumerate() {
        if condition.type_ == ConditionType::Ready {
            let mut copy = condition.clone();
            if error.is_some() {
                copy.status = ConditionStatus::False;
                copy.message = Some("Could not fetch secret".to_string());
                copy.reason = error.map(|e| e.to_string())
            } else {
                copy.status = ConditionStatus::True;
                copy.message = None;
                copy.reason = None;
            }
            if copy.status != condition.status {
                copy.last_transition = Timestamp::now().to_string();
            }
            status.conditions[pos] = copy;
            return patch_status(warden_secret_api, name, &status).await;
        }
    }
    if error.is_some() {
        status.conditions.push(ApplyCondition {
            type_: ConditionType::Ready,
            status: ConditionStatus::False,
            last_transition: Timestamp::now().to_string(),
            message: Some("Could not fetch secret".to_string()),
            reason: error.map(|e| e.to_string()),
        });
        return patch_status(warden_secret_api, name, &status).await;
    }
    status.conditions.push(ApplyCondition {
        type_: ConditionType::Ready,
        status: ConditionStatus::True,
        last_transition: Timestamp::now().to_string(),
        message: None,
        reason: None,
    });
    return patch_status(warden_secret_api, name, &status).await;
}

pub async fn delete_finalizer(client: Client, name: &str, namespace: &str) -> Result<(), Error> {
    let api: Api<WardenSecret> = Api::namespaced(client, namespace);
    let has_resource = api.get_opt(name).await?.is_some();
    if has_resource {
        let finalizer: Value = json!({
            "metadata": {
                "finalizers": null
            }
        });

        let patch: Patch<&Value> = Patch::Merge(&finalizer);
        api.patch(name, &PatchParams::default(), &patch).await?;
    }
    Ok(())
}

pub async fn merge_secret(
    secret_api: Api<Secret>,
    owner_references: Vec<OwnerReference>,
    name: &str,
    type_: &str,
    string_secrets: BTreeMap<String, String>,
    secrets: BTreeMap<String, ByteString>,
    _labels: BTreeMap<String, String>,
    _annotations: BTreeMap<String, String>,
) -> Result<Secret, Error> {
    let patch_json: Value = json!({
        "metadata": {
            "ownerReferences": owner_references,
            // "annotations": annotations,
            // "labels" : labels,
        },
        "stringData": string_secrets,
        "data": secrets,
        "type": type_.to_owned(),
    });
    let patch: Patch<&Value> = Patch::Merge(&patch_json);
    secret_api
        .patch(name, &PatchParams::default(), &patch)
        .await
        .map_err(Error::WriteSecretError)
}

pub async fn create_secret(
    secret_api: Api<Secret>,
    owner_ref: OwnerReference,
    name: &str,
    namespace: &str,
    type_: &str,
    string_secrets: BTreeMap<String, String>,
    secrets: BTreeMap<String, ByteString>,
    labels: BTreeMap<String, String>,
    annotations: BTreeMap<String, String>,
) -> Result<Secret, Error> {
    let secret: Secret = Secret {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(namespace.to_owned()),
            labels: Some(labels.clone()),
            annotations: Some(annotations.clone()),
            owner_references: Some(vec![owner_ref]),
            ..ObjectMeta::default()
        },
        string_data: Some(string_secrets.clone()),
        data: Some(secrets.clone()),
        type_: Some(type_.to_owned()),
        ..Secret::default()
    };

    secret_api
        .create(&PostParams::default(), &secret)
        .await
        .map_err(Error::WriteSecretError)
}

pub async fn delete_secret(client: Client, name: &str, namespace: &str) -> Result<(), Error> {
    let api: Api<Secret> = Api::namespaced(client, namespace);
    let has_secret = api.get_opt(name).await?.is_some();
    if has_secret {
        api.delete(name, &DeleteParams::default())
            .await
            .map_err(Error::WriteSecretError)?;
    }
    Ok(())
}

// The error itself is logged from the results of the controller.
fn on_error(warden_secret: Arc<WardenSecret>, _error: &Error, context: Arc<ContextData>) -> Action {
    Action::requeue(context.delay_after_failure(&warden_secret, None))
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", logging::describe_kube_error(source))]
    KubeError {
        #[from]
        source: kube::Error,
    },
    #[error("Could not write the Secret: {}", logging::describe_secret_write_error(.0))]
    WriteSecretError(#[source] kube::Error),
    #[error("Invalid WardenSecret CRD: {0}")]
    UserInputError(String),
}
