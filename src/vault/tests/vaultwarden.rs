//! A throwaway Vaultwarden in Docker with a test account, filled in the way the web vault does it.

use std::process::Command;
use std::time::Duration;

use rbw::api::KdfType;
use rbw::cipherstring::{encrypt_bytes, random_key, CipherString};
use rbw::identity::Identity;
use rbw::locked::{Keys, Password};
use reqwest::multipart::{Form, Part};
use reqwest::Method;
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};
use rsa::{Oaep, RsaPrivateKey, RsaPublicKey};
use serde_json::{json, Value};

const IMAGE: &str = "vaultwarden/server:1.37.4@sha256:efb3cde962015fcc036b2ea625242248611943b27212ebf4392841fb30fad055";
pub const USER: &str = "operator@example.test";
pub const PASSWORD: &str = "Throwaway-pass-1";

/// The container, removed when this is dropped.
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        docker(&["rm", "--force", "--volumes", &self.0]);
    }
}

impl Container {
    /// The address on this computer. Docker chooses the port, and another one after some changes.
    fn url(&self) -> String {
        format!("http://{}", docker(&["port", &self.0, "80/tcp"]))
    }
}

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker").args(args).output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "docker {args:?}: {error}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub struct Vaultwarden {
    pub url: String,
    container: Container,
    http: reqwest::Client,
    token: String,
    user_id: String,
    user_keys: Keys,
    private_key: RsaPrivateKey,
}

pub struct Organization {
    pub id: String,
    keys: Keys,
}

/// An item to create. Values of `None` are what the web vault stores for an empty field.
#[derive(Default)]
pub struct NewItem<'a> {
    pub name: &'a str,
    pub fields: Vec<(&'a str, Option<&'a str>)>,
    pub linked_field: Option<&'a str>,
    pub attachments: Vec<(&'a str, &'a [u8])>,
    /// An organization and the ids of its collections.
    pub owner: Option<(&'a Organization, Vec<&'a str>)>,
    /// Newer clients give items a key of their own.
    pub own_key: bool,
}

pub fn encrypt(text: &[u8], keys: &Keys) -> String {
    CipherString::encrypt_symmetric(keys, text)
        .unwrap()
        .to_string()
}

/// Encrypts for the owner of the private key, as is done with the keys of an organization.
pub fn encrypt_for(content: &[u8], private_key: &RsaPrivateKey) -> String {
    let encrypted = RsaPublicKey::from(private_key)
        .encrypt(
            &mut rand_08::rngs::OsRng,
            Oaep::new::<sha1::Sha1>(),
            content,
        )
        .unwrap();
    format!("4.{}", rbw::base64::encode(encrypted))
}

fn key_bytes(keys: &Keys) -> Vec<u8> {
    [keys.enc_key(), keys.mac_key()].concat()
}

fn key_pair(private_key: &RsaPrivateKey, keys: &Keys) -> Value {
    let public_key = RsaPublicKey::from(private_key).to_public_key_der().unwrap();
    json!({
        "publicKey": rbw::base64::encode(public_key.as_bytes()),
        "encryptedPrivateKey": encrypt(private_key.to_pkcs8_der().unwrap().as_bytes(), keys),
    })
}

impl Vaultwarden {
    /// Starts the server and creates the account.
    pub async fn start(kdf: KdfType) -> Self {
        let container = Container(docker(&[
            "run",
            "--detach",
            "--publish=127.0.0.1::80",
            "--env=I_REALLY_WANT_VOLATILE_STORAGE=true",
            "--env=LOGIN_RATELIMIT_MAX_BURST=1000",
            IMAGE,
        ]));
        let mut server = Vaultwarden {
            url: container.url(),
            container,
            http: reqwest::Client::new(),
            token: String::new(),
            user_id: String::new(),
            user_keys: random_key(),
            private_key: RsaPrivateKey::new(&mut rand_08::rngs::OsRng, 2048).unwrap(),
        };
        server.wait_until_ready().await;
        server.register(kdf).await;
        server
    }

    pub fn stop(&self) {
        docker(&["stop", "--time=1", &self.container.0]);
    }

    pub fn start_again(&mut self) {
        docker(&["start", &self.container.0]);
        self.url = self.container.url();
    }

    /// Connects the container to another Docker network, and returns its address there.
    pub fn join_network(&mut self, network: &str) -> String {
        docker(&["network", "connect", network, &self.container.0]);
        self.url = self.container.url();
        let format = format!("{{{{(index .NetworkSettings.Networks {network:?}).IPAddress}}}}");
        let address = docker(&["inspect", "--format", &format, &self.container.0]);
        format!("http://{address}")
    }

    async fn wait_until_ready(&self) {
        for _ in 0..150 {
            if let Ok(response) = self.http.get(format!("{}/alive", self.url)).send().await {
                if response.status().is_success() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("Vaultwarden did not start");
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> Value {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.url))
            .header("accept", "application/json")
            .json(&body);
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    async fn register(&mut self, kdf: KdfType) {
        let (iterations, memory, parallelism) = match kdf {
            KdfType::Pbkdf2 => (100_000, None, None),
            KdfType::Argon2id => (2, Some(16), Some(1)),
        };
        let mut password = rbw::locked::Vec::new();
        password.extend(PASSWORD.bytes());
        let password = Password::new(password);
        let identity =
            Identity::new(USER, &password, kdf, iterations, memory, parallelism).unwrap();
        let verification = self
            .call(
                Method::POST,
                "/identity/accounts/register/send-verification-email",
                json!({"email": USER, "name": "operator", "receiveMarketingEmails": false}),
            )
            .await;
        self.call(
            Method::POST,
            "/identity/accounts/register/finish",
            json!({
                "emailVerificationToken": verification,
                "email": USER,
                "name": "operator",
                "kdf": kdf as u8,
                "kdfIterations": iterations,
                "kdfMemory": memory,
                "kdfParallelism": parallelism,
                "masterPasswordHash": rbw::base64::encode(identity.master_password_hash.hash()),
                "userSymmetricKey": encrypt(&key_bytes(&self.user_keys), &identity.keys),
                "userAsymmetricKeys": key_pair(&self.private_key, &self.user_keys),
            }),
        )
        .await;
        self.log_in(&identity).await;
    }

    async fn log_in(&mut self, identity: &Identity) {
        let api = super::super::server(&self.url);
        let hash = &identity.master_password_hash;
        let device = "00000000-0000-4000-8000-000000000001";
        let (token, _, _) = api
            .login(USER, None, device, hash, None, None)
            .await
            .unwrap();
        self.user_id = rbw::api::access_token_user_id(&token).unwrap();
        self.token = token;
    }

    pub async fn create_organization(&self, name: &str) -> Organization {
        let keys = random_key();
        let organization = self
            .call(
                Method::POST,
                "/api/organizations",
                json!({
                    "name": name,
                    "billingEmail": USER,
                    "collectionName": encrypt(b"default", &keys),
                    "key": encrypt_for(&key_bytes(&keys), &self.private_key),
                    "planType": 0,
                    "keys": key_pair(&self.private_key, &keys),
                }),
            )
            .await;
        Organization {
            id: organization["id"].as_str().unwrap().to_owned(),
            keys,
        }
    }

    pub async fn create_collection(&self, organization: &Organization, name: &str) -> String {
        let path = format!("/api/organizations/{}/collections", organization.id);
        let name = encrypt(name.as_bytes(), &organization.keys);
        let body = json!({"name": name, "groups": [], "users": [], "externalId": null});
        let collection = self.call(Method::POST, &path, body).await;
        collection["id"].as_str().unwrap().to_owned()
    }

    /// Returns the id of the item.
    pub async fn create_item(&self, item: NewItem<'_>) -> String {
        let owner_keys = match &item.owner {
            Some((organization, _)) => &organization.keys,
            None => &self.user_keys,
        };
        let own_keys = item.own_key.then(random_key);
        let keys = own_keys.as_ref().unwrap_or(owner_keys);
        let mut fields: Vec<Value> = item
            .fields
            .iter()
            .map(|(name, value)| {
                json!({
                    "type": 1,
                    "name": encrypt(name.as_bytes(), keys),
                    "value": value.map(|value| encrypt(value.as_bytes(), keys)),
                })
            })
            .collect();
        if let Some(name) = item.linked_field {
            let name = encrypt(name.as_bytes(), keys);
            fields.push(json!({"type": 3, "name": name, "value": null, "linkedId": 100}));
        }
        let cipher = json!({
            "type": 1,
            "name": encrypt(item.name.as_bytes(), keys),
            "login": {"username": null, "password": null, "uris": null, "totp": null},
            "fields": fields,
            "key": own_keys.as_ref().map(|keys| encrypt(&key_bytes(keys), owner_keys)),
            "organizationId": item.owner.as_ref().map(|(organization, _)| &organization.id),
            "encryptedFor": self.user_id,
            "favorite": false,
            "reprompt": 0,
        });
        let created = match &item.owner {
            None => self.call(Method::POST, "/api/ciphers", cipher).await,
            Some((_, collections)) => {
                let body = json!({"cipher": cipher, "collectionIds": collections});
                self.call(Method::POST, "/api/ciphers/create", body).await
            }
        };
        let id = created["id"].as_str().unwrap().to_owned();
        for (name, content) in item.attachments {
            self.attach(&id, name, content, keys).await;
        }
        id
    }

    async fn attach(&self, item_id: &str, name: &str, content: &[u8], item_keys: &Keys) {
        let keys = random_key();
        let content = encrypt_bytes(&keys, content).unwrap();
        let path = format!("/api/ciphers/{item_id}/attachment");
        let attachment = self
            .call(
                Method::POST,
                &format!("{path}/v2"),
                json!({
                    "key": encrypt(&key_bytes(&keys), item_keys),
                    "fileName": encrypt(name.as_bytes(), item_keys),
                    "fileSize": content.len(),
                }),
            )
            .await;
        // Vaultwarden changes the content if the type is missing.
        let part = Part::bytes(content)
            .file_name("blob")
            .mime_str("application/octet-stream")
            .unwrap();
        let id = attachment["attachmentId"].as_str().unwrap();
        let response = self
            .http
            .post(format!("{}{path}/{id}", self.url))
            .bearer_auth(&self.token)
            .multipart(Form::new().part("data", part))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
    }

    pub async fn trash_item(&self, id: &str) {
        let path = format!("/api/ciphers/{id}/delete");
        self.call(Method::PUT, &path, json!({})).await;
    }

    /// The number of devices that logged in, without the one of this test server.
    pub async fn devices(&self) -> usize {
        let devices = self.call(Method::GET, "/api/devices", Value::Null).await;
        devices["data"].as_array().unwrap().len() - 1
    }
}
