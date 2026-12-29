use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};

use axum_server::tls_rustls::RustlsConfig;
use config::Config;

use crate::conversion;

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_TLS_CERT_PATH: &str = "/certs/tls.crt";
const DEFAULT_TLS_KEY_PATH: &str = "/certs/tls.key";

#[derive(Debug, PartialEq)]
struct Settings {
    address: SocketAddr,
    tls: Option<TlsPaths>,
}

#[derive(Debug, PartialEq)]
struct TlsPaths {
    cert: String,
    key: String,
}

impl Settings {
    fn from_config(config: &Config) -> Self {
        let ip: Ipv4Addr = config
            .get_string("webserver_ip")
            .unwrap_or("0.0.0.0".to_owned())
            .parse()
            .expect("webserver_ip should be an IPv4 address");
        let port = config
            .get_int("webserver_port")
            .map_or(DEFAULT_PORT, |port| port as u16);
        let tls = config
            .get_bool("webserver_tls")
            .unwrap_or(false)
            .then(|| TlsPaths {
                cert: config
                    .get_string("tls_cert_path")
                    .unwrap_or(DEFAULT_TLS_CERT_PATH.to_owned()),
                key: config
                    .get_string("tls_key_path")
                    .unwrap_or(DEFAULT_TLS_KEY_PATH.to_owned()),
            });
        Settings {
            address: SocketAddr::from((ip, port)),
            tls,
        }
    }
}

/// Starts the web server in the background. If it cannot start, that is logged and the operator
/// keeps running.
pub fn spawn(config: &Config) {
    let settings = Settings::from_config(config);
    tokio::spawn(async move {
        if let Err(err) = run(&settings).await {
            error!("Webserver on {} stopped: {}", settings.address, err);
        }
    });
}

async fn run(settings: &Settings) -> io::Result<()> {
    let listener = TcpListener::bind(settings.address)?;
    serve(listener, settings.tls.as_ref()).await
}

async fn serve(listener: TcpListener, tls: Option<&TlsPaths>) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let service = conversion::router().into_make_service();
    match tls {
        Some(paths) => {
            let tls = RustlsConfig::from_pem_file(&paths.cert, &paths.key).await?;
            info!("Listening on https://{}", address);
            axum_server::from_tcp_rustls(listener, tls)?
                .serve(service)
                .await
        }
        None => {
            info!("Listening on http://{}", address);
            axum_server::from_tcp(listener)?.serve(service).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;
    use std::path::Path;

    fn settings(values: &[(&str, &str)]) -> Settings {
        let builder = values
            .iter()
            .fold(Config::builder(), |builder, (key, value)| {
                builder.set_override(*key, *value).unwrap()
            });
        Settings::from_config(&builder.build().unwrap())
    }

    fn local_listener() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    fn paths(dir: &Path) -> TlsPaths {
        let path = |name| dir.join(name).to_str().unwrap().to_owned();
        TlsPaths {
            cert: path("tls.crt"),
            key: path("tls.key"),
        }
    }

    async fn post_conversion(client: &reqwest::Client, url: &str) -> Value {
        let body = json!({
            "apiVersion": "apiextensions.k8s.io/v1",
            "kind": "ConversionReview",
            "request": {"uid": "u1", "desiredAPIVersion": "tomjo.net/v1", "objects": []},
        });
        let response = client.post(url).json(&body).send().await.unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    #[test]
    fn default_settings() {
        assert_eq!(
            settings(&[]),
            Settings {
                address: "0.0.0.0:8080".parse().unwrap(),
                tls: None,
            }
        );
        assert_eq!(
            settings(&[("webserver_tls", "true")]).tls,
            Some(TlsPaths {
                cert: "/certs/tls.crt".to_owned(),
                key: "/certs/tls.key".to_owned(),
            })
        );
    }

    #[test]
    fn configured_settings() {
        // Values from environment variables are always strings.
        assert_eq!(
            settings(&[
                ("webserver_ip", "127.0.0.1"),
                ("webserver_port", "9443"),
                ("webserver_tls", "true"),
                ("tls_cert_path", "/a.crt"),
                ("tls_key_path", "/a.key"),
            ]),
            Settings {
                address: "127.0.0.1:9443".parse().unwrap(),
                tls: Some(TlsPaths {
                    cert: "/a.crt".to_owned(),
                    key: "/a.key".to_owned(),
                }),
            }
        );
    }

    #[tokio::test]
    async fn serves_http() {
        let (listener, address) = local_listener();
        tokio::spawn(async move { serve(listener, None).await });

        let url = format!("http://{address}/crdconvert");
        let body = post_conversion(&reqwest::Client::new(), &url).await;
        assert_eq!(body["response"]["uid"], "u1");
    }

    #[tokio::test]
    async fn serves_https_with_the_configured_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let tls = paths(dir.path());
        let generated = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        fs::write(&tls.cert, generated.cert.pem()).unwrap();
        fs::write(&tls.key, generated.signing_key.serialize_pem()).unwrap();

        let (listener, address) = local_listener();
        tokio::spawn(async move { serve(listener, Some(&tls)).await });

        // Trusts only this certificate, so another one would fail the request.
        let certificate = reqwest::Certificate::from_pem(generated.cert.pem().as_bytes()).unwrap();
        let client = reqwest::Client::builder()
            .tls_built_in_root_certs(false)
            .add_root_certificate(certificate)
            .build()
            .unwrap();
        let url = format!("https://localhost:{}/crdconvert", address.port());
        let body = post_conversion(&client, &url).await;
        assert_eq!(body["response"]["uid"], "u1");
    }

    #[tokio::test]
    async fn missing_certificate_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (listener, _) = local_listener();
        let err = serve(listener, Some(&paths(dir.path()))).await.unwrap_err();
        assert!(err.to_string().contains("tls.crt"), "{err}");
    }

    #[tokio::test]
    async fn port_in_use_is_an_error() {
        let (_listener, address) = local_listener();
        let err = run(&Settings { address, tls: None }).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }
}
