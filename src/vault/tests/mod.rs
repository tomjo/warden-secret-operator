pub mod vaultwarden;

use std::sync::atomic::{AtomicUsize, Ordering};

use rbw::api::KdfType;
use rbw::cipherstring::random_key;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use vaultwarden::{NewItem, Vaultwarden, PASSWORD, USER};

fn client(url: &str, settings: &[(&str, &str)]) -> VaultClient {
    let defaults = [("url", url), ("user", USER), ("pass", PASSWORD)];
    let config = defaults
        .iter()
        .chain(settings)
        .fold(Config::builder(), |builder, (key, value)| {
            builder.set_override(*key, *value).unwrap()
        });
    VaultClient::new(&config.build().unwrap())
}

fn fields(fields: &[(&str, &str)]) -> BTreeMap<String, String> {
    fields
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn reads_items_from_vaultwarden() {
    let server = Vaultwarden::start(KdfType::Pbkdf2).await;
    let binary: Vec<u8> = (0..70_000u32).map(|i| (i * 31 % 256) as u8).collect();
    server
        .create_item(NewItem {
            name: "personal",
            fields: vec![("password", Some("s3cr\u{e9}t\nline 2")), ("empty", None)],
            attachments: vec![("a.bin", &binary), ("b.txt", b"text")],
            ..Default::default()
        })
        .await;
    let organization = server.create_organization("one").await;
    let other = server.create_organization("two").await;
    let apps = server.create_collection(&organization, "apps").await;
    let empty = server.create_collection(&organization, "empty").await;
    server.create_collection(&other, "apps").await;
    server
        .create_item(NewItem {
            name: "shared",
            fields: vec![("key", Some("value"))],
            attachments: vec![("c.bin", &binary)],
            owner: Some((&organization, vec![&apps])),
            own_key: true,
            ..Default::default()
        })
        .await;
    server
        .create_item(NewItem {
            name: "personal",
            fields: vec![("key", Some("the one in a collection"))],
            owner: Some((&organization, vec![&empty])),
            ..Default::default()
        })
        .await;
    server
        .create_item(NewItem {
            name: "linked",
            linked_field: Some("login"),
            ..Default::default()
        })
        .await;
    let trashed = server
        .create_item(NewItem {
            name: "trashed",
            ..Default::default()
        })
        .await;
    server.trash_item(&trashed).await;

    // The organization has two collections "apps" to choose from without the setting.
    let mut all = client(&server.url, &[]);
    assert_eq!(
        all.fetch_item("apps/shared").await,
        Err(VaultError::SeveralCollections("apps".to_owned()))
    );
    let shared = Item {
        fields: fields(&[("key", "value")]),
        attachments: BTreeMap::from([("c.bin".to_owned(), ByteString(binary.clone()))]),
    };
    // Without a collection the whole vault counts, including items of organizations.
    assert_eq!(all.fetch_item("/shared").await.as_ref(), Ok(&shared));

    let mut vault = client(&server.url, &[("organization", &organization.id)]);
    vault.sync().await.unwrap();
    assert_eq!(vault.fetch_item("apps/shared").await.as_ref(), Ok(&shared));
    assert_eq!(
        vault.fetch_item("empty/personal").await.unwrap().fields,
        fields(&[("key", "the one in a collection")])
    );
    for (item, error) in [
        ("apps/personal", VaultError::ItemNotFound as fn(_) -> _),
        ("/Shared", VaultError::ItemNotFound),
        ("/share", VaultError::ItemNotFound),
        ("/trashed", VaultError::ItemNotFound),
        ("/personal", VaultError::SeveralItems),
    ] {
        assert_eq!(vault.fetch_item(item).await, Err(error(item.to_owned())));
    }
    assert_eq!(
        vault.fetch_item("nowhere/shared").await,
        Err(VaultError::CollectionNotFound("nowhere".to_owned()))
    );
    assert_eq!(
        vault.fetch_item("/linked").await,
        Err(VaultError::LinkedField("login".to_owned()))
    );

    // A session that the server no longer accepts is replaced, for the vault and for attachments.
    for vault_is_loaded in [true, false] {
        vault.sync().await.unwrap();
        vault.session.as_mut().unwrap().access_token = "expired".to_owned();
        if !vault_is_loaded {
            vault.vault = None;
        }
        assert_eq!(vault.fetch_item("apps/shared").await.as_ref(), Ok(&shared));
    }
    vault.session.as_mut().unwrap().access_token = "expired".to_owned();
    vault.sync().await.unwrap();
    assert_eq!(server.devices().await, 2, "one device per client");
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn sees_changes_and_reports_an_unreachable_vaultwarden() {
    let server = Vaultwarden::start(KdfType::Argon2id).await;
    let item = |value| NewItem {
        name: "item",
        fields: vec![("key", Some(value)), ("empty", None)],
        attachments: vec![("a.txt", b"text")],
        ..Default::default()
    };
    // The address may end with a slash.
    let mut vault = client(&format!("{}/", server.url), &[]);
    vault.sync().await.unwrap();
    let old = server.create_item(item("old")).await;
    vault.sync().await.unwrap();
    let expected = Item {
        fields: fields(&[("key", "old"), ("empty", "")]),
        attachments: BTreeMap::from([("a.txt".to_owned(), ByteString(b"text".to_vec()))]),
    };
    assert_eq!(vault.fetch_item("/item").await, Ok(expected));

    server.trash_item(&old).await;
    server.create_item(item("new")).await;
    vault.sync().await.unwrap();
    let changed = vault.fetch_item("/item").await.unwrap();
    assert_eq!(changed.fields["key"], "new");

    let mut wrong = client(&server.url, &[("pass", "wrong")]);
    assert_eq!(wrong.sync().await, Err(VaultError::WrongPassword));
    let mut wrong = client(&server.url, &[("user", "nobody@example.test")]);
    assert_eq!(wrong.sync().await, Err(VaultError::WrongPassword));

    // Keys that were replaced while the session is still valid.
    let session = vault.session.as_mut().unwrap();
    session.user_keys = random_key();
    session.protected_keys = "old".to_owned();
    vault.sync().await.unwrap();
    assert_eq!(vault.fetch_item("/item").await.as_ref(), Ok(&changed));
    // A new login does not help if the keys are still the same.
    vault.session.as_mut().unwrap().user_keys = random_key();
    assert_eq!(vault.sync().await, Err(VaultError::Decrypt));
    vault.session = None;
    vault.failure.as_mut().unwrap().retry_at = Instant::now();

    // One byte more than fits, which the encrypted size does not show.
    let too_large = vec![0; 1024 * 1024 + 1];
    for (name, content, value) in [
        ("fits", &too_large[1..], ""),
        ("too large", &too_large[..], ""),
        ("too large with field", &too_large[1..], "x"),
    ] {
        server
            .create_item(NewItem {
                name,
                fields: vec![("key", Some(value))],
                attachments: vec![("a.bin", content)],
                ..Default::default()
            })
            .await;
    }
    // An item that was just added causes a sync, but not if the last one was a moment ago.
    vault.sync().await.unwrap();
    assert_eq!(vault.retry_in(), None);
    server
        .create_item(NewItem {
            name: "added",
            ..Default::default()
        })
        .await;
    assert_eq!(
        vault.fetch_item("/added").await,
        Err(VaultError::ItemNotFound("/added".to_owned()))
    );
    vault.vault.as_mut().unwrap().synced_at -= MIN_SYNC_AGE;
    // It is there now, but has no content.
    assert_eq!(
        vault.fetch_item("/added").await,
        Err(VaultError::EmptyItem("/added".to_owned()))
    );
    let fits = vault.fetch_item("/fits").await.unwrap();
    assert_eq!(fits.attachments["a.bin"].0.len(), 1024 * 1024);
    for item in ["/too large", "/too large with field"] {
        assert_eq!(vault.fetch_item(item).await, Err(VaultError::TooLarge));
    }

    server.stop();
    let error = vault.sync().await.unwrap_err();
    assert!(matches!(error, VaultError::Unreachable(_)), "{error}");
}

/// Answers every request with the same response.
async fn fake_server(response: &'static str) -> String {
    counting_server(response).await.0
}

/// Also counts the requests.
async fn counting_server(response: &'static str) -> (String, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::Relaxed);
            let _ = stream.read(&mut [0; 4096]).await;
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (url, requests)
}

#[tokio::test]
async fn leaves_the_server_alone_after_a_failure() {
    let (url, requests) = counting_server(
        "HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    )
    .await;
    let mut vault = client(&url, &[]);
    assert_eq!(vault.retry_in(), None);
    let error = vault.sync().await.unwrap_err();
    for (attempt, seconds) in [(1, 5), (2, 10), (3, 20)] {
        for item in ["/one", "/two"] {
            assert_eq!(vault.fetch_item(item).await, Err(error.clone()));
        }
        assert_eq!(vault.sync().await, Err(error.clone()));
        assert_eq!(requests.load(Ordering::Relaxed), attempt);
        let delay = vault.retry_in().unwrap();
        assert!(delay.as_secs_f32() > seconds as f32 - 1.0, "{delay:?}");
        assert!(delay <= Duration::from_secs(seconds), "{delay:?}");

        vault.failure.as_mut().unwrap().retry_at = Instant::now();
        assert_eq!(vault.fetch_item("/one").await, Err(error.clone()));
    }
}

#[tokio::test]
async fn reports_a_proxy_error_page_without_its_content() {
    let url = fake_server(
        "HTTP/1.1 502 Bad Gateway\r\ncontent-length: 7\r\nconnection: close\r\n\r\nhunter2",
    )
    .await;
    assert_eq!(
        client(&url, &[]).sync().await.unwrap_err().to_string(),
        "unexpected response from the vault server: not valid JSON at line 1, column 1"
    );
}

#[tokio::test]
async fn unreachable_server_error_has_the_cause_but_not_the_address() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    let url = format!("http://{address}/?token=hunter2");
    let server = Arc::new(server(&url));
    let sync = request(server.sync("hunter2")).await.err().unwrap();
    let download =
        run_blocking(move || server.download_attachment("hunter2", "item", "attachment"))
            .await
            .unwrap_err();
    for error in [sync, download] {
        let text = error.to_string();
        assert!(text.contains("Connection refused"), "{text}");
        assert!(
            !text.contains("hunter2") && !text.contains(&address),
            "{text}"
        );
    }
}

#[test]
fn knows_the_addresses_of_the_bitwarden_cloud() {
    for (url, addresses) in [
        (
            "https://vault.bitwarden.com",
            [
                "https://api.bitwarden.com",
                "https://identity.bitwarden.com",
            ],
        ),
        (
            "https://vault.bitwarden.eu/",
            ["https://api.bitwarden.eu", "https://identity.bitwarden.eu"],
        ),
        (
            "http://vaultwarden.apps.svc:8080/",
            [
                "http://vaultwarden.apps.svc:8080/api",
                "http://vaultwarden.apps.svc:8080/identity",
            ],
        ),
    ] {
        let server = format!("{:?}", server(url));
        for address in addresses {
            assert!(server.contains(&format!("\"{address}\"")), "{server}");
        }
    }
}

#[tokio::test]
async fn an_invalid_item_is_an_error_without_asking_the_server() {
    assert_eq!(split_item("apps/name"), Ok((Some("apps"), "name")));
    assert_eq!(split_item("/a name"), Ok((None, "a name")));

    let mut vault = client("http://127.0.0.1:1", &[]);
    for item in ["", "/", "name", "apps/", "a/b/c", "/b/c", "a//c", "a/b/"] {
        let error = vault.fetch_item(item).await.unwrap_err();
        assert_eq!(error, VaultError::InvalidItem(item.to_owned()));
    }
}

#[test]
fn a_key_of_the_wrong_length_is_an_error() {
    let keys = random_key();
    for length in [16, 5000] {
        let wrong = vaultwarden::encrypt(&vec![1; length], &keys);
        assert_eq!(decrypt_keys(&wrong, &keys).err(), Some(VaultError::Decrypt));
    }
    let right = vaultwarden::encrypt(&[1; 64], &keys);
    assert_eq!(decrypt_keys(&right, &keys).unwrap().mac_key(), [1; 32]);
}

#[test]
fn an_organization_with_an_invalid_key_is_left_out() {
    use rsa::pkcs8::EncodePrivateKey;

    let user_keys = random_key();
    let private_key = rsa::RsaPrivateKey::new(&mut rand_08::rngs::OsRng, 2048).unwrap();
    let protected_private_key =
        vaultwarden::encrypt(private_key.to_pkcs8_der().unwrap().as_bytes(), &user_keys);
    let organizations = [
        ("good", vaultwarden::encrypt_for(&[1; 64], &private_key)),
        ("short", vaultwarden::encrypt_for(&[1; 16], &private_key)),
        ("long", vaultwarden::encrypt_for(&[1; 80], &private_key)),
        ("garbage", "4.AAAA".to_owned()),
        ("empty", String::new()),
    ];
    let organizations = organizations
        .into_iter()
        .map(|(id, keys)| (id.to_owned(), keys))
        .collect();
    let keys =
        decrypt_organization_keys(&user_keys, &protected_private_key, &organizations).unwrap();
    assert_eq!(keys.keys().collect::<Vec<_>>(), ["good"]);

    let too_long = vaultwarden::encrypt(&[1; 5000], &user_keys);
    assert_eq!(
        decrypt_organization_keys(&user_keys, &too_long, &organizations).err(),
        Some(VaultError::Decrypt)
    );
}

#[test]
fn attachments_that_do_not_fit_in_a_secret_are_an_error() {
    let attachments = |sizes: &[&str]| -> Vec<Attachment> {
        let attachment = |size: &&str| Attachment {
            id: String::new(),
            file_name: None,
            size: Some(size.to_string()),
            key: None,
        };
        sizes.iter().map(attachment).collect()
    };
    assert_eq!(check_encrypted_size(&attachments(&["1048641"])), Ok(()));
    for sizes in [&["1048642"][..], &["600000", "600000"]] {
        assert_eq!(
            check_encrypted_size(&attachments(sizes)),
            Err(VaultError::TooLarge)
        );
    }
}

#[tokio::test]
async fn a_login_refused_by_a_proxy_is_not_an_expired_session() {
    let url = fake_server(
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 27\r\nconnection: close\r\n\r\n\
         {\"kdf\":0,\"kdfIterations\":1}",
    )
    .await;
    assert_eq!(
        client(&url, &[]).sync().await,
        Err(VaultError::HttpStatus(401))
    );
}
