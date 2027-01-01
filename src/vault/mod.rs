//! Reads items from the Bitwarden or Vaultwarden server with the rbw library.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use config::Config;
use k8s_openapi::ByteString;
use rbw::api::SyncData;
use rbw::cipherstring::{CipherString, decrypt_bytes};
use rbw::db::{Attachment, Collection, Entry, Field};
use rbw::identity::Identity;
use rbw::locked::{Keys, Password, PrivateKey};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use thiserror::Error;
use uuid::Uuid;

use crate::{backoff, logging};

#[cfg(test)]
pub mod tests;

const DEFAULT_URL: &str = "https://vault.bitwarden.com";
const DEFAULT_EU_URL: &str = "https://vault.bitwarden.eu";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A problem with an item causes a new sync only if the last one is at least this old.
const MIN_SYNC_AGE: Duration = Duration::from_secs(10);
/// An encryption key and a key for the checksum of 32 bytes each, plus 16 bytes of padding.
const ENCRYPTED_KEYS_LENGTH: usize = 80;
const KEYS_LENGTH: usize = 64;
/// rbw keeps a private key in a buffer of this size and panics if it does not fit.
const MAX_PRIVATE_KEY_LENGTH: usize = 4096;
/// Kubernetes refuses Secrets with more content.
const MAX_SECRET_SIZE: u64 = 1024 * 1024;
/// How much encryption can add to the size of an attachment.
const ENCRYPTION_OVERHEAD: u64 = 65;

/// The content of an item that goes into the Secret.
#[derive(Debug, Default, PartialEq)]
pub struct Item {
    pub fields: BTreeMap<String, String>,
    pub attachments: BTreeMap<String, ByteString>,
}

pub struct VaultClient {
    server: Arc<rbw::api::Client>,
    user: String,
    password: Password,
    organization: Option<String>,
    /// The server registers every new id as a device, so it stays the same while running.
    device_id: String,
    session: Option<Session>,
    vault: Option<Vault>,
    /// Set while logging in or syncing fails.
    failure: Option<Failure>,
}

struct Failure {
    error: VaultError,
    /// Failures in a row.
    count: u32,
    retry_at: Instant,
}

struct Session {
    access_token: String,
    /// The user keys as the server sent them, to notice that they were replaced.
    protected_keys: String,
    user_keys: Keys,
}

/// The vault as of the last sync. Everything in `data` is still encrypted.
struct Vault {
    data: SyncData,
    synced_at: Instant,
    organization_keys: HashMap<String, Keys>,
}

impl VaultClient {
    #[must_use]
    pub fn new(config: &Config) -> Self {
        avoid_low_memory_lock_limit();
        let url = config.get_string("url").unwrap_or(DEFAULT_URL.to_owned());
        let password = config.get_string("pass").expect("Password not configured.");
        let mut locked_password = rbw::locked::Vec::new();
        locked_password.extend(password.bytes());
        VaultClient {
            server: Arc::new(server(&url)),
            user: config
                .get_string("user")
                .expect("User not configured.")
                .trim()
                .to_owned(),
            password: Password::new(locked_password),
            organization: config.get_string("organization").ok(),
            device_id: Uuid::new_v4().to_string(),
            session: None,
            vault: None,
            failure: None,
        }
    }

    /// Gets the current vault from the server.
    pub async fn sync(&mut self) -> Result<(), VaultError> {
        self.vault = None;
        self.load_vault().await
    }

    /// How long the server is left alone after a failed login or sync. Until then every call that
    /// needs the server returns the same error.
    pub fn retry_in(&self) -> Option<Duration> {
        self.failure
            .as_ref()
            .map(|failure| failure.retry_at.saturating_duration_since(Instant::now()))
    }

    /// Finds `collection/name`, or `/name` without a collection, and decrypts its fields and
    /// attachments.
    pub async fn fetch_item(&mut self, item: &str) -> Result<Item, VaultError> {
        // Asking the server does not help here.
        split_item(item)?;
        let result = self.try_fetch_item(item).await;
        let (Err(err), Some(vault)) = (&result, &self.vault) else {
            return result;
        };
        if *err == VaultError::SessionExpired {
            self.end_session();
        } else if !err.is_outage() && vault.synced_at.elapsed() >= MIN_SYNC_AGE {
            // The item may have been added or corrected since the last sync.
            self.vault = None;
        } else {
            return result;
        }
        self.try_fetch_item(item).await
    }

    /// Makes the next attempt log in again.
    fn end_session(&mut self) {
        debug!("The vault session has expired, logging in again");
        self.session = None;
        self.vault = None;
    }

    async fn try_fetch_item(&mut self, item: &str) -> Result<Item, VaultError> {
        self.load_vault().await?;
        let (Some(session), Some(vault)) = (&self.session, &self.vault) else {
            return Err(VaultError::SessionExpired);
        };
        let entry = vault.find(item, &session.user_keys, self.organization.as_deref())?;
        if entry.fields.is_empty() && entry.attachments.is_empty() {
            return Err(VaultError::EmptyItem(item.to_owned()));
        }
        let keys = vault.entry_keys(entry, &session.user_keys)?;
        let fields = decrypt_fields(&entry.fields, &keys)?;
        check_encrypted_size(&entry.attachments)?;
        let mut size = add_size(0, fields.values().map(String::len).sum())?;
        let mut attachments = BTreeMap::new();
        for attachment in &entry.attachments {
            let name = match &attachment.file_name {
                Some(name) => decrypt_text(name, &keys)?,
                None => return Err(VaultError::Unnamed("attachment")),
            };
            let content = self
                .download(&session.access_token, entry, attachment, &keys)
                .await?;
            size = add_size(size, content.len())?;
            attachments.insert(name, ByteString(content));
        }
        Ok(Item {
            fields,
            attachments,
        })
    }

    /// Makes sure that there is a session and a vault, but leaves the server alone for a while after
    /// a failure.
    async fn load_vault(&mut self) -> Result<(), VaultError> {
        if self.session.is_some() && self.vault.is_some() {
            return Ok(());
        }
        if let Some(failure) = &self.failure
            && Instant::now() < failure.retry_at
        {
            return Err(failure.error.clone());
        }
        let mut result = self.log_in_and_sync().await;
        if result == Err(VaultError::SessionExpired) {
            self.end_session();
            result = self.log_in_and_sync().await;
        }
        self.failure = result.as_ref().err().map(|error| {
            let count = self.failure.as_ref().map_or(0, |failure| failure.count) + 1;
            Failure {
                error: error.clone(),
                count,
                retry_at: Instant::now() + backoff::delay(count),
            }
        });
        result
    }

    /// Logs in and syncs, as far as that is not already done.
    async fn log_in_and_sync(&mut self) -> Result<(), VaultError> {
        if self.session.is_none() {
            self.session = Some(self.login().await?);
            self.vault = None;
        }
        if let (Some(session), None) = (&self.session, &self.vault) {
            let data = request(self.server.sync(&session.access_token)).await?;
            let organization_keys = decrypt_organization_keys(
                &session.user_keys,
                &data.protected_private_key,
                &data.protected_org_keys,
            )
            .map_err(|err| {
                if data.protected_key == session.protected_keys {
                    err
                } else {
                    // The keys of the account were replaced, only a new login gives the new ones.
                    VaultError::SessionExpired
                }
            })?;
            self.vault = Some(Vault {
                data,
                synced_at: Instant::now(),
                organization_keys,
            });
        }
        Ok(())
    }

    async fn login(&self) -> Result<Session, VaultError> {
        let (kdf, iterations, memory, parallelism) =
            request(self.server.prelogin(&self.user)).await?;
        let (user, password) = (self.user.clone(), self.password.clone());
        // This takes long on purpose, up to seconds on a small computer.
        let identity = run_blocking(move || {
            Identity::new(&user, &password, kdf, iterations, memory, parallelism)
        })
        .await?;
        let (access_token, _, protected_keys) = request(self.server.login(
            &self.user,
            None,
            &self.device_id,
            &identity.master_password_hash,
            None,
            None,
        ))
        .await
        .map_err(|err| match err {
            // There is no session yet, so this is for example a proxy that wants a password.
            VaultError::SessionExpired => VaultError::HttpStatus(401),
            err => err,
        })?;
        Ok(Session {
            access_token,
            user_keys: decrypt_keys(&protected_keys, &identity.keys)?,
            protected_keys,
        })
    }

    async fn download(
        &self,
        access_token: &str,
        entry: &Entry,
        attachment: &Attachment,
        keys: &Keys,
    ) -> Result<Vec<u8>, VaultError> {
        let server = self.server.clone();
        let access_token = access_token.to_owned();
        let (entry_id, attachment_id) = (entry.id.clone(), attachment.id.clone());
        let (protected_keys, content) = run_blocking(move || {
            server.download_attachment(&access_token, &entry_id, &attachment_id)
        })
        .await?;
        let content = match protected_keys.as_ref().or(attachment.key.as_ref()) {
            Some(protected_keys) => decrypt_bytes(&decrypt_keys(protected_keys, keys)?, &content),
            None => decrypt_bytes(keys, &content),
        };
        Ok(content?)
    }
}

impl Vault {
    fn find(
        &self,
        item: &str,
        user_keys: &Keys,
        organization: Option<&str>,
    ) -> Result<&Entry, VaultError> {
        let (collection, name) = split_item(item)?;
        let collection_id = match collection {
            Some(collection) => Some(&self.find_collection(collection, organization)?.id),
            None => None,
        };
        let mut entries = self
            .data
            .entries
            .iter()
            .filter(|entry| collection_id.is_none_or(|id| entry.collection_ids.contains(id)))
            .filter(|entry| {
                self.entry_keys(entry, user_keys)
                    .and_then(|keys| decrypt_text(&entry.name, &keys))
                    .is_ok_and(|entry_name| entry_name == name)
            });
        match (entries.next(), entries.next()) {
            (Some(entry), None) => Ok(entry),
            (None, _) => Err(VaultError::ItemNotFound(item.to_owned())),
            _ => Err(VaultError::SeveralItems(item.to_owned())),
        }
    }

    fn find_collection(
        &self,
        name: &str,
        organization: Option<&str>,
    ) -> Result<&Collection, VaultError> {
        let mut collections = self
            .data
            .collections
            .iter()
            .filter(|collection| organization.is_none_or(|id| collection.org_id == id))
            .filter(|collection| {
                self.organization_keys
                    .get(&collection.org_id)
                    .is_some_and(|keys| {
                        decrypt_text(&collection.name, keys).is_ok_and(|text| text == name)
                    })
            });
        match (collections.next(), collections.next()) {
            (Some(collection), None) => Ok(collection),
            (None, _) => Err(VaultError::CollectionNotFound(name.to_owned())),
            _ => Err(VaultError::SeveralCollections(name.to_owned())),
        }
    }

    /// The keys for the content of an item: its own if it has them, otherwise those of the
    /// organization or the user.
    fn entry_keys(&self, entry: &Entry, user_keys: &Keys) -> Result<Keys, VaultError> {
        let owner_keys = match &entry.org_id {
            Some(id) => self.organization_keys.get(id).ok_or(VaultError::Decrypt)?,
            None => user_keys,
        };
        match &entry.key {
            Some(protected_keys) => decrypt_keys(protected_keys, owner_keys),
            None => Ok(owner_keys.clone()),
        }
    }
}

/// The collection, if there is one, and the name of the item.
fn split_item(item: &str) -> Result<(Option<&str>, &str), VaultError> {
    match item.split_once('/') {
        Some((collection, name)) if !name.is_empty() && !name.contains('/') => {
            Ok((Some(collection).filter(|name| !name.is_empty()), name))
        }
        _ => Err(VaultError::InvalidItem(item.to_owned())),
    }
}

/// rbw locks every key in memory, and panics if a lock fails after an earlier one worked. That can
/// happen with a low limit, so in that case nothing is locked.
fn avoid_low_memory_lock_limit() {
    const ENOUGH: u64 = 1024 * 1024;
    let limit = getrlimit(Resource::Memlock);
    if limit.current.is_some_and(|current| current < ENOUGH) {
        let none = Rlimit {
            current: Some(0),
            maximum: limit.maximum,
        };
        if let Err(err) = setrlimit(Resource::Memlock, none) {
            warn!("Could not change the limit for locked memory: {err}");
        }
    }
}

fn server(url: &str) -> rbw::api::Client {
    let mut config = rbw::config::Config::new();
    // The Bitwarden cloud has separate addresses for its API, which rbw knows.
    config.base_url = match url.trim_end_matches('/') {
        DEFAULT_URL => None,
        DEFAULT_EU_URL => Some("https://api.bitwarden.eu".to_owned()),
        url => Some(url.to_owned()),
    };
    rbw::api::Client::new(
        &config.base_url(),
        &config.identity_url(),
        &config.ui_url(),
        None,
    )
}

/// rbw sets no time limit itself.
async fn request<T>(request: impl Future<Output = rbw::error::Result<T>>) -> Result<T, VaultError> {
    match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(VaultError::Unreachable("no answer in time".to_owned())),
    }
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> rbw::error::Result<T> + Send + 'static,
) -> Result<T, VaultError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(VaultError::Internal),
    }
}

/// Checks the length first, because rbw panics on keys that are too short or too long.
fn decrypt_keys(protected_keys: &str, keys: &Keys) -> Result<Keys, VaultError> {
    let protected_keys = CipherString::new(protected_keys)?;
    match &protected_keys {
        CipherString::Symmetric { ciphertext, .. } if ciphertext.len() == ENCRYPTED_KEYS_LENGTH => {
            Ok(Keys::new(protected_keys.decrypt_locked_symmetric(keys)?))
        }
        _ => Err(VaultError::Decrypt),
    }
}

/// The keys of the organizations by their id. An organization with an invalid key is left out: any
/// user can add this account to one, and that must not affect the rest of the vault.
fn decrypt_organization_keys(
    user_keys: &Keys,
    protected_private_key: &str,
    protected_keys: &HashMap<String, String>,
) -> Result<HashMap<String, Keys>, VaultError> {
    let private_key = CipherString::new(protected_private_key)?;
    match &private_key {
        CipherString::Symmetric { ciphertext, .. }
            if ciphertext.len() <= MAX_PRIVATE_KEY_LENGTH => {}
        _ => return Err(VaultError::Decrypt),
    }
    let private_key = PrivateKey::new(private_key.decrypt_locked_symmetric(user_keys)?);
    let mut organization_keys = HashMap::new();
    for (id, protected_keys) in protected_keys {
        let keys = CipherString::new(protected_keys)
            .and_then(|keys| keys.decrypt_locked_asymmetric(&private_key));
        match keys {
            Ok(keys) if keys.data().len() == KEYS_LENGTH => {
                organization_keys.insert(id.clone(), Keys::new(keys));
            }
            _ => warn!("Ignoring vault organization {id}: its key is not valid"),
        }
    }
    Ok(organization_keys)
}

/// Avoids downloading attachments that are certainly too large. The exact size is only known after
/// decryption.
fn check_encrypted_size(attachments: &[Attachment]) -> Result<(), VaultError> {
    let size = attachments
        .iter()
        .filter_map(|attachment| attachment.size.as_ref()?.parse::<u64>().ok())
        .map(|size| size.saturating_sub(ENCRYPTION_OVERHEAD))
        .fold(0, u64::saturating_add);
    if size > MAX_SECRET_SIZE {
        return Err(VaultError::TooLarge);
    }
    Ok(())
}

/// Adds to the size of the content of a Secret, up to what Kubernetes accepts.
fn add_size(size: u64, added: usize) -> Result<u64, VaultError> {
    let size = size.saturating_add(added as u64);
    if size > MAX_SECRET_SIZE {
        return Err(VaultError::TooLarge);
    }
    Ok(size)
}

fn decrypt_text(text: &str, keys: &Keys) -> Result<String, VaultError> {
    let decrypted = CipherString::new(text)?.decrypt_symmetric(keys, None)?;
    String::from_utf8(decrypted).map_err(|_| VaultError::Decrypt)
}

fn decrypt_fields(fields: &[Field], keys: &Keys) -> Result<BTreeMap<String, String>, VaultError> {
    let mut decrypted = BTreeMap::new();
    for field in fields {
        let name = match &field.name {
            Some(name) => decrypt_text(name, keys)?,
            None => return Err(VaultError::Unnamed("field")),
        };
        if field.linked_id.is_some() {
            return Err(VaultError::LinkedField(name));
        }
        let value = match &field.value {
            Some(value) => decrypt_text(value, keys)?,
            None => String::new(),
        };
        decrypted.insert(name, value);
    }
    Ok(decrypted)
}

/// These texts end up in the log and the status, so they never contain secret values or tokens.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum VaultError {
    #[error("the vault server refused the user or password")]
    WrongPassword,
    #[error("the vault account uses two-step login, which the operator does not support")]
    TwoStepLogin,
    #[error("the vault session has expired")]
    SessionExpired,
    #[error("could not reach the vault server: {0}")]
    Unreachable(String),
    #[error("the vault server answered with HTTP status {0}")]
    HttpStatus(u16),
    #[error("unexpected response from the vault server: {0}")]
    UnexpectedResponse(String),
    #[error("could not decrypt data from the vault")]
    Decrypt,
    #[error(
        "item \"{0}\" must be written as \"collection/name\", or \"/name\" without a collection; the names themselves cannot contain a \"/\""
    )]
    InvalidItem(String),
    #[error("item \"{0}\" was not found in the vault")]
    ItemNotFound(String),
    #[error("item \"{0}\" has no fields and no attachments")]
    EmptyItem(String),
    #[error("there are several items \"{0}\" in the vault")]
    SeveralItems(String),
    #[error("collection \"{0}\" was not found in the vault")]
    CollectionNotFound(String),
    #[error("there are several collections \"{0}\" in the vault")]
    SeveralCollections(String),
    #[error("field \"{0}\" is a linked field, which the operator does not support")]
    LinkedField(String),
    #[error("the fields and attachments are larger than the 1 MiB that fits in a Secret")]
    TooLarge,
    #[error("the item has a {0} without a name")]
    Unnamed(&'static str),
    #[error("internal error while reading the vault")]
    Internal,
}

impl VaultError {
    /// Whether the server cannot answer now, so that asking again right away is no use.
    fn is_outage(&self) -> bool {
        matches!(
            self,
            VaultError::Unreachable(_) | VaultError::HttpStatus(429 | 500..)
        )
    }
}

impl From<rbw::error::Error> for VaultError {
    fn from(err: rbw::error::Error) -> Self {
        use rbw::error::Error;
        match err {
            Error::IncorrectPassword { .. } => VaultError::WrongPassword,
            Error::TwoFactorRequired { .. } => VaultError::TwoStepLogin,
            Error::RequestUnauthorized => VaultError::SessionExpired,
            Error::RequestFailed { status: 401 }
            | Error::RequestFailedWithMessage { status: 401, .. } => VaultError::SessionExpired,
            Error::RequestFailed { status } | Error::RequestFailedWithMessage { status, .. } => {
                VaultError::HttpStatus(status)
            }
            Error::Json { source } => {
                VaultError::UnexpectedResponse(logging::describe_json_error(source.inner()))
            }
            // The error itself contains the URL, and the URL of an attachment contains a token.
            Error::Reqwest { source } | Error::CreateReqwestClient { source } => {
                let causes = logging::causes(&source);
                VaultError::Unreachable(match causes.as_str() {
                    _ if source.is_timeout() => "no answer in time".to_owned(),
                    "" => "the request failed".to_owned(),
                    causes => causes.to_owned(),
                })
            }
            _ => VaultError::Decrypt,
        }
    }
}
