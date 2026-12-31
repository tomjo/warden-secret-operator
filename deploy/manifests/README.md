# Manifests

This directory contains the manifests for a basic deployment of the application. 

`bitwarden-operator.rbac.yaml` contains the permissions that the operator needs. Change the namespace in it to the one
of the operator. Without `list` and `watch` on Secrets the operator still works, but logs an error and
restores a deleted or edited Secret only at the next check. Without `create` on events it logs a warning for each
change of a Secret and each new problem, instead of creating an event.

You will need to supply your own secret named warden-secret-operator containing following keys:
- `BW_OPERATOR_USER`: Bitwarden user
- `BW_OPERATOR_PASS`: Bitwarden password

Add the following keys to the configmap in this directory, or mount a configuration file as `/config/config.toml`:
- `BW_OPERATOR_URL`: URL of your Bitwarden instance. Without it the operator uses https://vault.bitwarden.com
- `BW_OPERATOR_ORGANIZATION`: UUID of your Bitwarden organization (optional)
