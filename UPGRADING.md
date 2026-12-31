# Upgrading

## From v0.4.0

* Apply the new CRD from `deploy/crd`. It adds the optional field `status.lastUpdated`. With the old CRD the operator
  works, but the field is missing.
* Allow the operator to `create` `events` in the API group `events.k8s.io`, as in
  `deploy/manifests/bitwarden-operator.rbac.yaml`. Without it the operator works, but logs a warning for each change of
  a Secret and each new problem.

## From v0.3.1

The steps for v0.4.0 above also apply. Existing WardenSecrets, Secrets and settings keep working. The image no longer
contains the Bitwarden CLI, `jq` or a shell, and `bw_path` is ignored.

v0.3.1 has a security problem: it uses the `item` of a WardenSecret in a shell command, so anyone who can create a
WardenSecret can run commands in the operator. Upgrading solves this.

### Before

1. A new release moves the image tag `latest`. Clusters that must stay on v0.3.1 should use the tag `v0.3.1`:

   ```shell
   kubectl get deployments -A -o wide | grep warden-secret-operator
   ```

2. Look for items that are not written as `collection/name` or `/name`. v0.3.1 read `a/b/c` as `a/b`; now it is an
   error. No output means that there are none:

   ```shell
   kubectl get wardensecrets -A -o json | jq -r '.items[] | select(.spec.item | test("^[^/]*/[^/]+$") | not)
     | "\(.metadata.namespace)/\(.metadata.name): \(.spec.item)"'
   ```

3. Compare the permissions of the operator with `deploy/manifests/bitwarden-operator.rbac.yaml`. New are `list` and
   `watch` on Secrets. Without them the operator works, but restores a deleted or edited Secret only at the next check.

### What changes at the first start

* **Every Secret is compared with the vault.** v0.3.1 did not update Secrets after a change in the vault, so outdated
  values are replaced now, and so are values that were edited by hand. Pods get the new values when they restart.
* Every Secret gets the annotation `wardensecrets.tomjo.net/keys`.
* Keys that are not in the vault stay, also if v0.3.1 wrote them. The log names them once, after `Kept keys in Secret`.
  Remove them by hand if they are old.
* A problem is now always in the status, for example an item that does not exist, has no content or exists twice, or a
  Secret that Kubernetes refuses. The existing Secret then stays as it is.

### After

This shows the WardenSecrets that are not ready, and why. No output means that all are ready:

```shell
kubectl get wardensecrets -A -o json | jq -r '.items[]
  | (.status.conditions // [] | map(select(.type == "Ready")) | first) as $ready
  | select($ready.status != "True")
  | "\(.metadata.namespace)/\(.metadata.name): \($ready.reason // "not processed yet")"'
```

### Going back

Set the image to `v0.3.1` again. Unlike the new version it needs:

* a configuration file, for example `config/config.toml`, which can be empty
* a file system that it can write to, so no `readOnlyRootFilesystem`

It ignores the new settings and the annotation. Secrets keep their content, so values that were updated stay updated.
