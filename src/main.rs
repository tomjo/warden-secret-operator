#[macro_use]
extern crate log;

use std::borrow::ToOwned;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::future::Future;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, MutexGuard, PoisonError};

use config::Config;
use const_format::formatcp;
use futures::channel::mpsc;
use futures::stream::{Stream, StreamExt};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use k8s_openapi::jiff::Timestamp;
use k8s_openapi::ByteString;
use kube::api::{DeleteParams, Patch, PatchParams, PostParams};
use kube::core::PartialObjectMeta;
use kube::runtime::controller::Error as ControllerError;
use kube::runtime::reflector::ObjectRef;
use kube::runtime::watcher::{watcher, Config as WatcherConfig, Event};
use kube::Resource;
use kube::ResourceExt;
use kube::{client::Client, runtime::controller::Action, runtime::Controller, Api};
use serde_json::{json, Value};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Mutex;
use tokio::time::Duration;

use crate::crd::{
    get_api_version, get_kind, ApplyCondition, ConditionStatus, ConditionType, WardenSecret,
    WardenSecretStatus,
};
use crate::events::Change;
use crate::pauses::Pauses;
use crate::vault::VaultClient;

mod backoff;
mod conversion;
mod crd;
#[cfg(test)]
mod e2e;
mod events;
mod logging;
mod pauses;
mod secret;
#[cfg(test)]
mod test_client;
mod vault;
mod webserver;

const BW_OPERATOR_ENV_PREFIX: &'static str = "BW_OPERATOR";
const ENV_CONFIG_PATH: &'static str = formatcp!("{}_CONFIG", BW_OPERATOR_ENV_PREFIX);
const DEFAULT_CONFIG_PATH: &'static str = "config/config";
const DEFAULT_INTERVAL: Duration = Duration::from_secs(300);
/// Protects the vault server.
const MIN_SYNC_INTERVAL: Duration = Duration::from_secs(30);

// TODO refresh interval in spec (optional) -> default 5min?
#[tokio::main]
async fn main() {
    logging::init();
    let stop_signal = stop_signal();

    let config: Config = Config::builder()
        .add_source(config_file(
            env::var(ENV_CONFIG_PATH).ok(),
            DEFAULT_CONFIG_PATH,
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

    let sync_interval = sync_interval(&config);
    let check_interval = interval(&config, "noop_requeue_delay").max(Duration::from_secs(1));
    let vault = Mutex::new(VaultClient::new(&config));

    let kubernetes_client: Client = Client::try_default()
        .await
        .expect("Expected a valid KUBECONFIG environment variable.");

    let api: Api<WardenSecret> = Api::all(kubernetes_client.clone());
    let context: Arc<ContextData> = Arc::new(ContextData::new(
        kubernetes_client.clone(),
        vault,
        check_interval,
    ));

    let (synced, vault_syncs) = mpsc::channel(1);
    setup_periodic_vault_sync(context.clone(), sync_interval, synced);

    // The controller comes from the `kube_runtime` crate and manages the reconciliation process.
    // It requires the following information:
    // - `kube::Api<T>` this controller "owns". In this case, `T = WardenSecret`, as this controller owns the `WardenSecret` resource,
    // - `kube::api::ListParams` to select the `WardenSecret` resources with. Can be used for WardenSecret filtering `WardenSecret` resources before reconciliation,
    // - `reconcile` function with reconciliation logic to be called each time a resource of `WardenSecret` kind is created/updated/deleted,
    // - `on_error` function to call whenever reconciliation fails.
    let changed_secrets = changed_secrets(kubernetes_client, context.clone());
    let controller = Controller::new(api.clone(), WatcherConfig::default())
        .reconcile_on(changed_secrets)
        .reconcile_all_on(vault_syncs)
        .run(reconcile, on_error, context)
        .for_each(|reconciliation_result| async move {
            match reconciliation_result {
                Ok((warden_secret, _)) => debug!("Reconciled {}", warden_secret),
                // The Secret was deleted together with its WardenSecret.
                Err(ControllerError::ObjectNotFound(object)) => debug!("{} is gone", object),
                Err(err) => error!("{}", logging::describe_controller_error(&err)),
            }
        });
    tokio::select! {
        () = controller => {}
        () = stop_signal => {
            info!("Stopping");
            // Work that is not finished is done again at the next start. Returning would first wait
            // for running downloads.
            std::process::exit(0);
        }
    }
}

/// Completes when Kubernetes stops the pod, or at Ctrl+C. The operator is the first process in the
/// container, and Linux ignores these signals for that one if nothing handles them.
fn stop_signal() -> impl Future<Output = ()> {
    let [mut terminate, mut interrupt] = [SignalKind::terminate(), SignalKind::interrupt()]
        .map(|kind| signal(kind).expect("Could not listen for the signal to stop."));
    async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
}

/// The WardenSecrets of which the Secret changes or disappears.
///
/// `Controller::owns` could do this too, but then a missing permission to watch Secrets would also
/// delay the events of the WardenSecrets.
fn changed_secrets(
    client: Client,
    context: Arc<ContextData>,
) -> impl Stream<Item = ObjectRef<WardenSecret>> {
    // This type asks only for the metadata, so the values of the Secrets are not transferred.
    let secrets: Api<PartialObjectMeta<Secret>> = Api::all(client);
    let mut last_error = None;
    let mut failures = 0;
    watcher(secrets, WatcherConfig::default())
        .filter_map(move |event| {
            let mut delay = Duration::ZERO;
            match &event {
                Err(err) => {
                    let error = logging::describe_watch_error(err);
                    if last_error.as_ref() != Some(&error) {
                        error!("Could not watch Secrets, so changes are only noticed at the next check: {error}");
                    }
                    last_error = Some(error);
                    failures += 1;
                    delay = backoff::delay(failures);
                }
                // Every attempt starts with this, also if it then fails.
                Ok(Event::Init) => {}
                Ok(_) => {
                    last_error = None;
                    failures = 0;
                }
            }
            let owner = match event {
                Ok(Event::Apply(secret)) => owner_of(&secret.metadata),
                Ok(Event::Delete(secret)) => owner_of(&secret.metadata).inspect(|(uid, _)| {
                    // Whatever was wrong with the Secret, it can be created again now.
                    context.pauses.shorten(uid);
                }),
                // At the start everything is checked anyway.
                _ => None,
            };
            async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                owner.map(|(_, warden_secret)| warden_secret)
            }
        })
}

/// The uid of the WardenSecret that a Secret belongs to, and where to find it. The Secret can have
/// more owners, but the operator manages the one with the same name.
fn owner_of(secret: &ObjectMeta) -> Option<(String, ObjectRef<WardenSecret>)> {
    let owner = secret.owner_references.iter().flatten().find(|owner| {
        owner.kind == get_kind()
            && owner.api_version.starts_with("tomjo.net/")
            && Some(&owner.name) == secret.name.as_ref()
    })?;
    let warden_secret = ObjectRef::new(&owner.name).within(secret.namespace.as_deref()?);
    Some((owner.uid.clone(), warden_secret))
}

/// The file at the default path is optional. One that is there but cannot be read stays an error:
/// ignoring it could send the password to the default server.
fn config_file(path: Option<String>, default: &str) -> impl config::Source {
    let required = path.is_some() || may_exist(Path::new(default));
    if !required {
        info!("There is no configuration file, using only environment variables");
    }
    config::File::with_name(path.as_deref().unwrap_or(default)).required(required)
}

/// Whether there is a file with this name and any extension, or no way to know.
fn may_exist(path: &Path) -> bool {
    let Some(directory) = path.parent() else {
        return true;
    };
    match std::fs::read_dir(directory) {
        Ok(mut files) => files.any(|file| {
            file.map_or(true, |file| {
                Path::new(&file.file_name()).file_stem() == path.file_name()
            })
        }),
        // Also not found if the directory is a link to nothing, but then a file was intended.
        Err(err) => err.kind() != ErrorKind::NotFound || directory.is_symlink(),
    }
}

/// Reads a setting in whole seconds.
fn interval(config: &Config, name: &str) -> Duration {
    match config.get::<Option<u64>>(name) {
        Ok(seconds) => seconds.map_or(DEFAULT_INTERVAL, Duration::from_secs),
        Err(config::ConfigError::NotFound(_)) => DEFAULT_INTERVAL,
        Err(_) => panic!("{name} must be a whole number of seconds."),
    }
}

fn sync_interval(config: &Config) -> Duration {
    let interval = interval(config, "sync_interval");
    if interval < MIN_SYNC_INTERVAL {
        warn!(
            "sync_interval is {} s, using the minimum of {} s",
            interval.as_secs(),
            MIN_SYNC_INTERVAL.as_secs()
        );
    }
    interval.max(MIN_SYNC_INTERVAL)
}

/// Sends a message after each successful sync, to compare all Secrets with the new vault.
fn setup_periodic_vault_sync(
    context: Arc<ContextData>,
    period: Duration,
    mut synced: mpsc::Sender<()>,
) {
    tokio::spawn(async move {
        loop {
            debug!("Syncing vault");
            let mut vault = context.vault.lock().await;
            let result = vault.sync().await;
            let delay = vault.retry_in().unwrap_or(period);
            drop(vault);
            match result {
                Ok(()) => {
                    // If this fails, an earlier message is still waiting, which is enough.
                    let _ = synced.try_send(());
                }
                Err(err) => error!(
                    "Could not sync vault, next attempt in {} s: {}",
                    delay.as_secs_f32().round(),
                    err
                ),
            }
            tokio::time::sleep(delay).await;
        }
    });
}

struct ContextData {
    client: Client,
    vault: Mutex<VaultClient>,
    /// How long until a Secret is checked again.
    check_interval: Duration,
    pauses: Pauses,
    unsaved_updates: UnsavedUpdates,
}

impl ContextData {
    pub fn new(client: Client, vault: Mutex<VaultClient>, check_interval: Duration) -> Self {
        ContextData {
            client,
            vault,
            check_interval,
            pauses: Pauses::default(),
            unsaved_updates: UnsavedUpdates::default(),
        }
    }
}

/// When a Secret was written, by the uid of its WardenSecret, until that is in the status. Without this,
/// the time would be lost if the status cannot be written: the next check finds nothing to change.
#[derive(Default)]
struct UnsavedUpdates(std::sync::Mutex<HashMap<String, String>>);

impl UnsavedUpdates {
    fn add(&self, warden_secret: &WardenSecret) {
        let uid = warden_secret.uid().unwrap_or_default();
        self.lock().insert(uid, Timestamp::now().to_string());
    }

    fn get(&self, warden_secret: &WardenSecret) -> Option<String> {
        let uid = warden_secret.uid().unwrap_or_default();
        self.lock().get(&uid).cloned()
    }

    fn remove(&self, warden_secret: &WardenSecret) {
        self.lock().remove(&warden_secret.uid().unwrap_or_default());
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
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

    if warden_secret.meta().deletion_timestamp.is_some() {
        delete_secret(client.clone(), &name, &namespace).await?;
        delete_finalizer(client, &name, &namespace).await?;
        context
            .pauses
            .remove(&warden_secret.uid().unwrap_or_default());
        context.unsaved_updates.remove(&warden_secret);
        return Ok(Action::await_change());
    }
    if let Some(delay) = context.pauses.remaining(&warden_secret) {
        return Ok(Action::requeue(delay));
    }

    let warden_secret_api: Api<WardenSecret> = Api::namespaced(client.clone(), &namespace);
    let mut status = warden_secret.status.clone();
    if warden_secret.finalizers().is_empty() {
        debug!("Creating WardenSecret {}/{}", namespace, name);
        let new_status = WardenSecretStatus {
            start_time: Some(Timestamp::now().to_string()),
            conditions: vec![ApplyCondition {
                type_: ConditionType::Ready,
                status: ConditionStatus::Unknown,
                last_transition: Timestamp::now().to_string(),
                message: None,
                reason: None,
            }],
            observed_generation: warden_secret.meta().generation,
            last_updated: None,
        };
        patch_status(&warden_secret_api, &name, &new_status).await?;
        add_finalizer(&warden_secret_api, &name).await?;
        status = Some(new_status);
    }

    let mut vault = context.vault.lock().await;
    let item = vault.fetch_item(&warden_secret.spec.item).await;
    let vault_retry_in = vault.retry_in();
    drop(vault);
    let item = match item {
        Ok(item) => item,
        Err(err) => {
            error!(
                "Could not fetch the vault item for WardenSecret {}/{}: {}",
                namespace, name, err
            );
            let problem = Some((events::FETCH_PROBLEM, err.to_string()));
            update_status(
                &warden_secret_api,
                &warden_secret,
                status,
                &context.unsaved_updates,
                problem,
            )
            .await?;
            let delay = context.pauses.after_failure(&warden_secret, vault_retry_in);
            return Ok(Action::requeue(delay));
        }
    };

    let data = secret::data_of(item);
    match write_secret(client.clone(), &warden_secret, &namespace, &name, &data).await {
        Ok(Some(change)) => {
            context.unsaved_updates.add(&warden_secret);
            events::publish(client, &warden_secret, change).await;
        }
        Ok(None) => {}
        Err(err) => {
            let problem = Some((events::WRITE_PROBLEM, err.to_string()));
            if let Err(err) = update_status(
                &warden_secret_api,
                &warden_secret,
                status,
                &context.unsaved_updates,
                problem,
            )
            .await
            {
                error!(
                    "Could not update the status of WardenSecret {}/{}: {}",
                    namespace, name, err
                );
            }
            return Err(err);
        }
    }
    update_status(
        &warden_secret_api,
        &warden_secret,
        status,
        &context.unsaved_updates,
        None,
    )
    .await?;
    context.pauses.after_success(&warden_secret);
    Ok(Action::requeue(context.check_interval))
}

/// Creates the Secret, or changes what differs from the item. Starts again if someone else changes
/// the Secret at the same time. Returns what changed, or nothing if the Secret was already right.
async fn write_secret(
    client: Client,
    warden_secret: &Arc<WardenSecret>,
    namespace: &str,
    name: &str,
    data: &BTreeMap<String, ByteString>,
) -> Result<Option<Change>, Error> {
    for _ in 0..2 {
        match try_write_secret(client.clone(), warden_secret, namespace, name, data).await {
            // It was changed or created (409), or deleted (404).
            Err(Error::WriteSecretError(kube::Error::Api(status)))
                if [404, 409].contains(&status.code) =>
            {
                debug!("Secret {}/{} was changed meanwhile", namespace, name);
            }
            result => return result,
        }
    }
    try_write_secret(client, warden_secret, namespace, name, data).await
}

async fn try_write_secret(
    client: Client,
    warden_secret: &Arc<WardenSecret>,
    namespace: &str,
    name: &str,
    data: &BTreeMap<String, ByteString>,
) -> Result<Option<Change>, Error> {
    let secret_api: Api<Secret> = Api::namespaced(client, namespace);
    let owner_ref = create_owner_ref_for(warden_secret)?;
    let type_ = &warden_secret.spec.type_;

    let Some(existing) = secret_api.get_opt(name).await? else {
        let mut annotations = warden_secret.annotations().clone();
        annotations.insert(
            secret::KEYS_ANNOTATION.to_owned(),
            secret::key_names(data.keys()),
        );
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(name.to_owned()),
                namespace: Some(namespace.to_owned()),
                labels: warden_secret.metadata.labels.clone(),
                annotations: Some(annotations),
                owner_references: Some(vec![owner_ref]),
                ..ObjectMeta::default()
            },
            data: Some(data.clone()),
            type_: Some(type_.to_owned()),
            ..Secret::default()
        };
        secret_api
            .create(&PostParams::default(), &secret)
            .await
            .map_err(Error::WriteSecretError)?;
        info!("Created Secret {}/{}", namespace, name);
        return Ok(Some(Change::created(data.keys())));
    };
    if let Some(changes) = secret::changes(&existing, type_, data, &owner_ref) {
        secret_api
            .patch(name, &PatchParams::default(), &Patch::Merge(&changes))
            .await
            .map_err(Error::WriteSecretError)?;
        let (removed, unknown) = secret::extra_keys(&existing, data);
        info!("Updated Secret {}/{}", namespace, name);
        if !removed.is_empty() {
            info!(
                "Removed keys that are no longer in the vault from Secret {}/{}: {}",
                namespace,
                name,
                removed.join(", ")
            );
        }
        if !unknown.is_empty() {
            info!(
                "Kept keys in Secret {}/{} that are not in the vault and not known to be from the operator: {}",
                namespace,
                name,
                unknown.join(", ")
            );
        }
        return Ok(Some(Change::updated(&changes)));
    }
    Ok(None)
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
    // Not a server-side apply: Kubernetes refuses that if the installed CRD is older and does not have
    // every field. Here it ignores those fields.
    let patch: Patch<&Value> = Patch::Merge(&status_json);
    let pp = PatchParams::default();
    let o = warden_secret_api.patch_status(name, &pp, &patch).await?;
    Ok(o)
}

/// Sets the `Ready` condition from the problem, a message and a reason, if there is one, and the time
/// of the last update if that is not in the status yet. Writes the status only if it changes, because
/// every write causes a reconciliation. Creates an event if a problem starts, changes or ends.
async fn update_status(
    warden_secret_api: &Api<WardenSecret>,
    warden_secret: &WardenSecret,
    current: Option<WardenSecretStatus>,
    unsaved_updates: &UnsavedUpdates,
    problem: Option<(&str, String)>,
) -> Result<(), Error> {
    let status = status_with(
        current.clone(),
        warden_secret.meta().generation,
        unsaved_updates.get(warden_secret),
        problem,
    );
    if current.as_ref() != Some(&status) {
        patch_status(warden_secret_api, &warden_secret.name_any(), &status).await?;
        if let Some(change) = Change::of_status(current.as_ref(), &status) {
            let client = warden_secret_api.clone().into_client();
            events::publish(client, warden_secret, change).await;
        }
    }
    unsaved_updates.remove(warden_secret);
    Ok(())
}

fn status_with(
    current: Option<WardenSecretStatus>,
    generation: Option<i64>,
    updated_at: Option<String>,
    problem: Option<(&str, String)>,
) -> WardenSecretStatus {
    let mut status = current.unwrap_or_else(|| WardenSecretStatus {
        conditions: vec![],
        start_time: Some(Timestamp::now().to_string()),
        observed_generation: None,
        last_updated: None,
    });
    status.observed_generation = generation;
    if updated_at.is_some() {
        status.last_updated = updated_at;
    }
    let ready = match problem {
        Some(_) => ConditionStatus::False,
        None => ConditionStatus::True,
    };
    let (message, reason) = problem.unzip();
    let mut condition = ApplyCondition {
        type_: ConditionType::Ready,
        status: ready,
        last_transition: Timestamp::now().to_string(),
        message: message.map(ToOwned::to_owned),
        reason,
    };
    let existing = status
        .conditions
        .iter_mut()
        .find(|existing| existing.type_ == ConditionType::Ready);
    match existing {
        Some(existing) => {
            if existing.status == condition.status {
                condition.last_transition = existing.last_transition.clone();
            }
            *existing = condition;
        }
        None => status.conditions.push(condition),
    }
    status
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
    Action::requeue(context.pauses.after_failure(&warden_secret, None))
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

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;
    use std::sync::Mutex as SyncMutex;

    use axum::http::StatusCode;
    use axum::routing::get;

    use super::*;

    #[test]
    fn finds_the_warden_secret_of_a_secret() {
        let secret = |api_version: &str, kind: &str| -> ObjectMeta {
            serde_json::from_value(json!({
                "name": "mine",
                "namespace": "apps",
                "ownerReferences": [
                    {"apiVersion": "v1", "kind": "Pod", "name": "mine", "uid": "0"},
                    {"apiVersion": "tomjo.net/v2", "kind": "WardenSecret", "name": "other", "uid": "1"},
                    {"apiVersion": api_version, "kind": kind, "name": "mine", "uid": "2"},
                ],
            }))
            .unwrap()
        };
        let expected = ObjectRef::new("mine").within("apps");
        for version in ["tomjo.net/v1", "tomjo.net/v2"] {
            let owner = owner_of(&secret(version, "WardenSecret"));
            assert_eq!(owner, Some(("2".to_owned(), expected.clone())));
        }
        assert_eq!(owner_of(&secret("tomjo.net/v2", "Other")), None);
        assert_eq!(owner_of(&secret("other.net/v2", "WardenSecret")), None);
        assert_eq!(owner_of(&ObjectMeta::default()), None);
    }

    #[test]
    fn only_a_missing_default_config_file_is_ignored() {
        let directory = tempfile::tempdir().unwrap();
        let default = directory.path().join("config");
        let default = default.to_str().unwrap();
        let read = |path: Option<&str>| {
            Config::builder()
                .add_source(config_file(path.map(ToOwned::to_owned), default))
                .build()
        };
        std::fs::write(directory.path().join("other.toml"), "url = 'other'").unwrap();
        assert!(read(None).unwrap().get_string("url").is_err());
        assert!(read(Some(default)).is_err());

        let file = directory.path().join("config.toml");
        std::fs::write(&file, "url = 'mine'").unwrap();
        for path in [None, Some(default)] {
            assert_eq!(read(path).unwrap().get_string("url").unwrap(), "mine");
        }
        std::fs::write(&file, "not valid").unwrap();
        assert!(read(None).is_err());
        // A link to nothing, as an example of a file that cannot be read.
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("nothing", &file).unwrap();
        assert!(read(None).is_err());

        assert!(!may_exist(&directory.path().join("missing/config")));
        std::os::unix::fs::symlink("nothing", directory.path().join("link")).unwrap();
        assert!(may_exist(&directory.path().join("link/config")));
    }

    #[test]
    fn reads_the_intervals() {
        let config = |value: &str| {
            Config::builder()
                .set_override("sync_interval", value)
                .unwrap()
                .build()
                .unwrap()
        };
        for (value, seconds) in [("30", 30), ("900", 900), ("29", 30), ("0", 30)] {
            assert_eq!(sync_interval(&config(value)).as_secs(), seconds);
        }
        assert_eq!(sync_interval(&Config::default()), DEFAULT_INTERVAL);
        assert_eq!(interval(&config("0"), "sync_interval").as_secs(), 0);
        for value in ["", "5m", "-1"] {
            let config = config(value);
            let error =
                std::panic::catch_unwind(AssertUnwindSafe(|| sync_interval(&config))).unwrap_err();
            assert_eq!(
                error.downcast_ref::<String>().unwrap(),
                "sync_interval must be a whole number of seconds."
            );
        }
    }

    /// A Kubernetes API with one Secret, which is replaced by another one just before the first
    /// write.
    async fn replaced_secret_api(patches: Arc<SyncMutex<Vec<Value>>>) -> Client {
        const PATH: &str = "/api/v1/namespaces/default/secrets/test";
        let secret = |version: &str, keys: Value| {
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {
                    "name": "test",
                    "resourceVersion": version,
                    "annotations": { secret::KEYS_ANNOTATION: keys },
                },
                "type": "Opaque",
                "data": { "a": "MQ==", "old": "Mg==" },
            })
        };
        let seen = patches.clone();
        let read = move || async move {
            let replaced = !seen.lock().unwrap().is_empty();
            let secret = match replaced {
                false => secret("1", json!(r#"["a","old"]"#)),
                true => secret("2", json!("[]")),
            };
            ([("content-type", "application/json")], secret.to_string())
        };
        let write = move |body: String| async move {
            let patch: Value = serde_json::from_str(&body).unwrap();
            let current = patch["metadata"]["resourceVersion"] == "2";
            patches.lock().unwrap().push(patch);
            let (status, answer) = match current {
                true => (StatusCode::OK, json!({"metadata": {"name": "test"}})),
                false => (
                    StatusCode::CONFLICT,
                    json!({"status": "Failure", "message": "", "reason": "Conflict", "code": 409}),
                ),
            };
            (status, answer.to_string())
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route(PATH, get(read).patch(write));
        tokio::spawn(async move { axum::serve(listener, app).await });
        Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap()
    }

    #[tokio::test]
    async fn keeps_the_keys_of_a_secret_that_was_replaced_meanwhile() {
        let patches = Arc::new(SyncMutex::new(vec![]));
        let client = replaced_secret_api(patches.clone()).await;
        let warden_secret: WardenSecret = serde_json::from_value(json!({
            "apiVersion": get_api_version(),
            "kind": get_kind(),
            "metadata": {"name": "test", "namespace": "default", "uid": "me"},
            "spec": {"type": "Opaque", "item": "/test"},
        }))
        .unwrap();
        let data = BTreeMap::from([("a".to_owned(), ByteString(b"1".to_vec()))]);
        write_secret(client, &Arc::new(warden_secret), "default", "test", &data)
            .await
            .unwrap();
        let patches = patches.lock().unwrap();
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[0]["data"], json!({ "old": null }));
        assert_eq!(patches[1].get("data"), None);
    }

    #[test]
    fn status_changes_only_when_something_differs() {
        let failed = |reason: &str| Some(("Could not fetch secret", reason.to_owned()));
        let first = status_with(None, Some(1), None, failed("one"));
        let mut earlier = first.clone();
        earlier.conditions[0].last_transition = "earlier".to_owned();
        assert_eq!(
            status_with(Some(earlier.clone()), Some(1), None, failed("one")),
            earlier
        );

        let other_reason = status_with(Some(earlier.clone()), Some(2), None, failed("two"));
        assert_eq!(other_reason.observed_generation, Some(2));
        assert_eq!(other_reason.start_time, earlier.start_time);
        let [condition] = &other_reason.conditions[..] else {
            panic!("expected one condition");
        };
        assert_eq!(condition.last_transition, "earlier");
        assert_eq!(condition.reason.as_deref(), Some("two"));

        let ready = status_with(Some(earlier), Some(2), Some("now".to_owned()), None);
        let condition = &ready.conditions[0];
        assert_eq!(condition.status, ConditionStatus::True);
        assert_ne!(condition.last_transition, "earlier");
        assert_eq!((&condition.message, &condition.reason), (&None, &None));

        // The time of the last update stays until the Secret is written again.
        assert_eq!(first.last_updated, None);
        assert_eq!(ready.last_updated.as_deref(), Some("now"));
        for problem in [None, failed("one")] {
            let later = status_with(Some(ready.clone()), Some(2), None, problem);
            assert_eq!(later.last_updated, ready.last_updated);
        }
    }

    #[tokio::test]
    async fn the_time_of_an_update_survives_a_failed_status_write() {
        const PATH: &str = "/apis/tomjo.net/v2/namespaces/default/wardensecrets/test/status";
        let object = json!({
            "apiVersion": get_api_version(),
            "kind": get_kind(),
            "metadata": {"name": "test", "namespace": "default", "uid": "me"},
            "spec": {"type": "Opaque", "item": "/test"},
        });
        let warden_secret: WardenSecret = serde_json::from_value(object.clone()).unwrap();
        let patches = Arc::new(SyncMutex::new(vec![]));
        let received = patches.clone();
        let write = move |body: String| async move {
            let mut received = received.lock().unwrap();
            received.push(serde_json::from_str::<Value>(&body).unwrap());
            match received.len() {
                1 => (
                    StatusCode::FORBIDDEN,
                    json!({"status": "Failure", "message": "", "reason": "Forbidden", "code": 403})
                        .to_string(),
                ),
                _ => (StatusCode::OK, object.to_string()),
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route(PATH, axum::routing::patch(write));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let api = Api::namespaced(client, "default");

        let unsaved = UnsavedUpdates::default();
        unsaved.add(&warden_secret);
        let written_at = unsaved.get(&warden_secret).unwrap();
        let update = || update_status(&api, &warden_secret, None, &unsaved, None);
        assert!(update().await.is_err());
        update().await.unwrap();
        assert_eq!(unsaved.get(&warden_secret), None);
        let patches = patches.lock().unwrap();
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[1]["status"]["lastUpdated"], json!(written_at));
    }
}
