//! Log setup, and error descriptions that never contain secret values.

use std::env;

use config::ConfigError;
use kube::runtime::{controller, watcher};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Starts logging. The levels come from `RUST_LOG`, by default `info`.
pub fn init() {
    let rust_log = env::var("RUST_LOG").unwrap_or_default();
    let requested = requested_levels(&rust_log);
    tracing_subscriber::registry()
        .with(requested.clone().unwrap_or(default_levels()))
        .with(allowed_levels())
        .with(tracing_subscriber::fmt::layer())
        .init();
    if requested.is_none() {
        warn!("RUST_LOG is not valid, using level info");
    }
}

fn default_levels() -> Targets {
    Targets::new().with_default(LevelFilter::INFO)
}

/// The levels in `RUST_LOG`, or `None` if it is not valid.
fn requested_levels(rust_log: &str) -> Option<Targets> {
    if rust_log.trim().is_empty() {
        return Some(default_levels());
    }
    rust_log.parse().ok()
}

/// Limits that `RUST_LOG` cannot raise: below `info`, libraries log things such as response bodies
/// and headers. The kube client also does that in warnings, and rbw in warnings and errors.
fn allowed_levels() -> Targets {
    Targets::new()
        .with_default(LevelFilter::INFO)
        .with_target(env!("CARGO_CRATE_NAME"), LevelFilter::TRACE)
        .with_target("kube_client::client", LevelFilter::ERROR)
        .with_target("kube_client::client::tls", LevelFilter::INFO)
        .with_target("rbw", LevelFilter::OFF)
}

/// Describes a config error without quoting the file or a value, because that can be the password.
pub fn describe_config_error(err: &ConfigError) -> String {
    match err {
        ConfigError::FileParse { uri, .. } => format!(
            "{} is not a valid configuration file",
            uri.as_deref().unwrap_or("the configuration file")
        ),
        // The value follows this text.
        ConfigError::Message(message) => match message.split_once(" contains non-Unicode data") {
            Some((variable, _)) => format!("{variable} is not valid UTF-8"),
            None => "invalid configuration".to_owned(),
        },
        ConfigError::Type { expected, key, .. } => format!(
            "invalid type for {}, expected {expected}",
            key.as_deref().unwrap_or("a setting")
        ),
        ConfigError::At { error, key, .. } => format!(
            "{} for {}",
            describe_config_error(error),
            key.as_deref().unwrap_or("a setting")
        ),
        err => err.to_string(),
    }
}

/// Describes a Kubernetes error. Messages that can quote the object that was sent or received are
/// left out.
pub fn describe_kube_error(err: &kube::Error) -> String {
    match err {
        kube::Error::Api(status) if matches!(status.code, 400 | 422) => {
            format!("Kubernetes API error {} {}", status.code, status.reason)
        }
        kube::Error::Api(status) => format!(
            "Kubernetes API error {} {}: {}",
            status.code, status.reason, status.message
        ),
        kube::Error::SerdeError(err) => format!(
            "unexpected response from the Kubernetes API: {}",
            describe_json_error(err)
        ),
        kube::Error::Service(_) | kube::Error::HyperError(_) | kube::Error::ReadEvents(_) => {
            format!("connection to the Kubernetes API failed: {}", causes(err))
        }
        err => err.to_string(),
    }
}

/// Describes an error of creating, changing or deleting a Secret. The message of the API is always
/// left out, because an admission webhook or policy writes it and can quote a value.
pub fn describe_secret_write_error(err: &kube::Error) -> String {
    match err {
        kube::Error::Api(status) => {
            format!("Kubernetes API error {} {}", status.code, status.reason)
        }
        err => describe_kube_error(err),
    }
}

/// Describes why JSON could not be read, without quoting it.
pub fn describe_json_error(err: &serde_json::Error) -> String {
    format!(
        "{} at line {}, column {}",
        if err.is_data() {
            "JSON with unexpected content"
        } else {
            "not valid JSON"
        },
        err.line(),
        err.column()
    )
}

/// The causes of an error, such as "connection refused", without the error itself. Causes that the
/// text already contains are not repeated.
pub fn causes(err: &dyn std::error::Error) -> String {
    let mut text = String::new();
    let mut cause = err.source();
    while let Some(err) = cause {
        let message = err.to_string();
        if text.is_empty() {
            text = message;
        } else if !text.contains(&message) {
            text = format!("{text}: {message}");
        }
        cause = err.source();
    }
    text
}

/// Describes an error of the controller.
pub fn describe_controller_error(err: &controller::Error<crate::Error, watcher::Error>) -> String {
    match err {
        controller::Error::ReconcilerFailed(err, object) => {
            format!("Could not reconcile {}: {}", object, err)
        }
        controller::Error::QueueError(err) => {
            format!("Could not watch resources: {}", describe_watch_error(err))
        }
        err => err.to_string(),
    }
}

pub fn describe_watch_error(err: &watcher::Error) -> String {
    match err {
        watcher::Error::InitialListFailed(err)
        | watcher::Error::WatchStartFailed(err)
        | watcher::Error::WatchFailed(err) => describe_kube_error(err),
        err => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::{Config, Environment, File, FileFormat};
    use kube::core::response::Status;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::process::Command;
    use tracing_subscriber::filter::LevelFilter as L;

    const OWN: &str = "warden_secret_operator::bw";

    fn logs(rust_log: &str, target: &str, level: L) -> bool {
        let level = level.into_level().unwrap();
        requested_levels(rust_log)
            .unwrap()
            .would_enable(target, &level)
            && allowed_levels().would_enable(target, &level)
    }

    #[test]
    fn info_is_the_default() {
        for rust_log in ["", " ", "info"] {
            assert!(logs(rust_log, OWN, L::INFO));
            assert!(!logs(rust_log, OWN, L::DEBUG));
            assert!(logs(rust_log, "kube_runtime::controller", L::INFO));
        }
    }

    #[test]
    fn rust_log_sets_own_level() {
        assert!(logs("trace", OWN, L::TRACE));
        assert!(logs("warden_secret_operator=debug", OWN, L::DEBUG));
        assert!(!logs("error", OWN, L::WARN));
        assert!(requested_levels("warden_secret_operator=loud").is_none());
    }

    #[test]
    fn rust_log_cannot_make_libraries_log_response_bodies() {
        for rust_log in ["trace", "kube_client=trace,h2=trace,rbw=trace"] {
            assert!(!logs(rust_log, "kube_client::client", L::DEBUG));
            assert!(!logs(rust_log, "h2::codec::framed_write", L::DEBUG));
            assert!(!logs(rust_log, "rbw::api", L::ERROR));
        }
        for rust_log in ["", "trace", "kube_client=trace"] {
            assert!(!logs(rust_log, "kube_client::client", L::WARN));
            assert!(logs(rust_log, "kube_client::client::builder", L::ERROR));
            assert!(logs(rust_log, "kube_client::client::tls", L::WARN));
            assert!(logs(rust_log, "kube_client::config", L::WARN));
        }
    }

    #[test]
    fn config_errors_do_not_quote_the_file() {
        let err = Config::builder()
            .add_source(File::from_str("pass = \"hunter2", FileFormat::Toml))
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("hunter2"), "{err}");
        assert!(!describe_config_error(&err).contains("hunter2"));
    }

    #[test]
    fn config_errors_do_not_quote_environment_variables() {
        // The library offers no other way to set a value that is not UTF-8 than the real environment.
        // Changing that is unsafe while other tests run, so this test starts itself again with it.
        const NAME: &str = "BW_OPERATOR_TEST_NOT_UTF8";
        if env::var_os(NAME).is_none() {
            let test = "logging::tests::config_errors_do_not_quote_environment_variables";
            let output = Command::new(env::current_exe().unwrap())
                .args(["--exact", test])
                .env(NAME, OsString::from_vec(b"hunter2\xff".to_vec()))
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{text}"
            );
            return;
        }
        let source = Environment::with_prefix("BW_OPERATOR");
        let err = Config::builder().add_source(source).build().unwrap_err();
        assert!(err.to_string().contains("hunter2"), "{err}");
        assert_eq!(
            describe_config_error(&err),
            "env variable \"test_not_utf8\" is not valid UTF-8"
        );
    }

    #[tokio::test]
    async fn connection_errors_name_the_cause() {
        // Binding and closing gives a port on which nothing listens.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let client = kube::Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let err = client.apiserver_version().await.unwrap_err();
        let text = describe_kube_error(&err);
        assert!(text.contains("Connection refused"), "{text}");
        assert_eq!(text.matches("client error (Connect)").count(), 1, "{text}");
    }

    fn api_error(code: u16, reason: &str) -> kube::Error {
        kube::Error::Api(Box::new(
            Status::failure("about hunter2", reason).with_code(code),
        ))
    }

    #[test]
    fn kube_errors_do_not_quote_objects() {
        assert_eq!(
            describe_kube_error(&api_error(422, "Invalid")),
            "Kubernetes API error 422 Invalid"
        );
        assert_eq!(
            describe_kube_error(&api_error(403, "Forbidden")),
            "Kubernetes API error 403 Forbidden: about hunter2"
        );
        assert_eq!(
            crate::Error::WriteSecretError(api_error(403, "Forbidden")).to_string(),
            "Could not write the Secret: Kubernetes API error 403 Forbidden"
        );
        let err = serde_json::from_str::<u8>("\"hunter2\"").unwrap_err();
        assert!(err.to_string().contains("hunter2"), "{err}");
        assert_eq!(
            crate::Error::from(kube::Error::SerdeError(err)).to_string(),
            "unexpected response from the Kubernetes API: \
             JSON with unexpected content at line 1, column 9"
        );
        let err = serde_json::from_str::<u8>("<html>hunter2").unwrap_err();
        assert_eq!(
            describe_kube_error(&kube::Error::SerdeError(err)),
            "unexpected response from the Kubernetes API: not valid JSON at line 1, column 1"
        );
    }
}
