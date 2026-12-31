# warden-secret-operator

warden-secret-operator is a Kubernetes Operator written in Rust using [kube-rs](https://kube.rs) to provision Kubernetes Secret resources sourced from a [Bitwarden](https://bitwarden.com)/[Vaultwarden vault](https://github.com/dani-garcia/vaultwarden).

## Motivation / Disclaimer

This was written to scratch my own urge, using Vaultwarden as a source for secrets in my homelab Kubernetes environment.
As well as getting my hands dirty with Rust for the *first time*. 
This means the code is probably far from idiomatic, efficient or sane; please suggest improvements!

## Getting started

### Prerequisites

A Bitwarden or Vaultwarden account that logs in with an email address and master password. Two-step login is not
supported. Only Vaultwarden is tested. bitwarden.com may ask for a code by email when a new device logs in, which the
operator cannot answer; it is a new device after every start.

The Bitwarden CLI is not needed: the operator uses [rbw](https://github.com/rylos/rbw) as a library.

See [UPGRADING.md](UPGRADING.md) when you already use an older version.

### Configuration

Configuration can be applied using a `configuration file`  or via `environment variables`.

#### Configuration file

Supports any format https://crates.io/crates/config supports (as of writing: **JSON, TOML, YAML, INI, RON, JSON5**)

It should be named `config` appended with one of the supported extensions (e.g. **config.toml**)

It should be placed in `config/`, this default path is overrideable with the environment variable `BW_OPERATOR_CONFIG`.

The file is optional: without one, the operator uses only environment variables. If `BW_OPERATOR_CONFIG` is set, the file must exist.
Set at least `url`, `user` and `pass`, because without `url` the operator uses the Bitwarden cloud.

##### Example
```toml
url = "https://bitwarden.example.com"
organization = "my-bitwarden-organization-uuid"
```

#### Environment variables

All configuration environment variables are prefixed with `BW_OPERATOR_`. Followed by the name of the configuration key,
where the key is in uppercase and words are separated by underscores.

#### Options

* **bw_path** - no longer used and ignored
* **url** - url to bitwarden/vaultwarden instance | **Default:** `https://vault.bitwarden.com`
* **organization** - bitwarden organization uuid
* **user** - bitwarden user
* **pass** - bitwarden password
* **sync_interval** - seconds between two syncs of the vault, at least `30` | **Default:** `300`
* **noop_requeue_delay** - seconds until a Secret is checked again when no sync comes earlier. Such a check uses the vault as of the last sync | **Default:** `300`
* **webserver_ip** - IP for the webserver to listen on (currently only serves the conversion webhook) | **Default:** `0.0.0.0`
* **webserver_port** - Port for the webserver | **Default:** `8080`
* **webserver_tls** - enables TLS for the webserver | **Default:** `false`
* **tls_cert_path** - path to the certificate used when TLS is enabled | **Default:** `/certs/tls.crt`
* **tls_key_path** - path to the certificate key used when TLS is enabled | **Default:** `/certs/tls.key`

#### When something fails

If the vault server cannot be reached or refuses the login, the operator tries again after 5 seconds.
That time doubles after each failure, up to 5 minutes. This also applies when the server is not up yet at startup.
A WardenSecret with a problem of its own, such as an item that does not exist, is retried in the same way.
Existing Secrets stay as they are, and the status of a WardenSecret that could not be processed shows the reason.

#### Logging

`RUST_LOG` sets the log level, for example `debug`, or `warden_secret_operator=trace` for the operator alone.
The default is `info`. Libraries never log below `info`, because they can then log contents of requests and responses.

Secret values, passwords and tokens are not logged and are not put in the status.

`unexpected response from the Kubernetes API` means that the operator could not read an answer. The answer itself is
not logged, because it can contain a Secret. If the message keeps coming back:

* `not valid JSON`: something else answers instead of Kubernetes, usually a proxy or load balancer.
* `JSON with unexpected content`: check that the installed CRD belongs to this version of the operator.

`kubectl get --raw /apis/tomjo.net/v2/wardensecrets` shows such an answer, without secret values.
Use the API address that the operator uses.

### Usage

Create a WardenSecret resource that references your secret but does not contain it, 
this means it is safe to commit to source control.

The type in the WardenSecret spec will be used as the type for the Kubernetes Secret resource. 
Labels and annotations will also appear on the created secret.

The item field in the spec references the secret in the vault, 
it should be in the format `[collection]/secret` where collection is optional.
Without a collection the slash stays: `/secret`.
The names of the collection and the secret must match exactly and cannot contain a `/` themselves, also not for nested collections.
There must be exactly one match, otherwise the status shows an error.

All associated fields and attachment of the vault secret will be mapped to the kubernetes secret.
A field without a value becomes an empty value. Linked fields are not supported and give an error.
Together, the fields and attachments of an item can be at most 1 MiB, because more does not fit in a Secret.

The operator syncs the vault every 5 minutes (see `sync_interval`) and then compares each Secret with its item.
It writes only what differs, so a change in the vault reaches the Secret, and a value that was edited by hand is restored.
A Secret that was edited or deleted is restored within seconds, with the vault as of the last sync. Labels and annotations are only set when the Secret is created.
A field or attachment that is removed from the vault is also removed from the Secret, but only if the operator wrote it.
A key that you added yourself with the same value as in the vault counts as yours, until the operator has to change it.
It keeps the names of those keys in the annotation `wardensecrets.tomjo.net/keys` on the Secret.
Keys that you added yourself stay, and so do keys written by v0.3.1 or earlier that are no longer in the vault. The log names them when the Secret is updated.
Each time the operator creates or changes a Secret, it creates an event on the WardenSecret with the names of the changed keys, never their values.
`kubectl describe wardensecret <name>` shows it, by default for an hour. Changes that you make to a Secret yourself have no event, only their restoration.
A problem also gives an event when it starts or changes, `FetchFailed` or `WriteFailed`, and `Recovered` when it is over. New attempts with the same result do not.
`status.lastUpdated` of the WardenSecret is the time of the last such change. A check that changes nothing leaves it as it is.
An item without any fields and attachments gives an error, and the Secret stays as it is.
Kubernetes does not allow changing the type of an existing Secret: delete the Secret after changing the type, and the operator creates it again.

The operator does not restart pods. A pod sees new values in a mounted volume after a while,
but environment variables and `subPath` mounts only change when the pod is restarted.

Vaultwarden itself decides from which address attachments are downloaded: its `DOMAIN` setting, if that is set.
The operator must be able to reach that address, also when `url` is an address inside the cluster.

```yaml
apiVersion: tomjo.net/v2
kind: WardenSecret
metadata:
  name: example
spec:
  item: my-collection/my-secret
  type: Opaque
```

### Tests

`cargo test` runs the fast tests. `cargo test -- --include-ignored --skip end_to_end` also runs the tests that start a
throwaway Vaultwarden, which needs Docker.

`.github/e2e-test.sh IMAGE` tests an image in a throwaway Kubernetes cluster, with the files from `deploy/`. It also
needs [kind](https://kind.sigs.k8s.io) and `kubectl`, and does not use your own kubectl configuration.
If the cluster does not start while others are running, `fs.inotify.max_user_instances` is probably too low.

### Building the image

The Dockerfile builds the operator itself, so only Docker with Buildx is needed:

```shell
docker buildx build --platform linux/arm64 --load -t warden-secret-operator .
```

Use `linux/amd64` for a PC or server and `linux/arm64` for example for a Raspberry Pi with a 64-bit system.
Either can be built on the other. Running an image of another architecture needs QEMU, building it does not.

`.github/smoke-test.sh IMAGE ARCH` starts an image and checks that the operator in it works, without a cluster or vault.
It needs `curl` and `jq`:

```shell
.github/smoke-test.sh warden-secret-operator arm64
```

### Verifying the published image

The image of a release is signed with [cosign](https://github.com/sigstore/cosign) by the release workflow, starting
with the release after v0.3.1. To check release `v0.4.0` with cosign 3:

```shell
cosign verify ghcr.io/tomjo/warden-secret-operator:v0.4.0 \
  --certificate-identity https://github.com/tomjo/warden-secret-operator/.github/workflows/release.yaml@refs/tags/v0.4.0 \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```
