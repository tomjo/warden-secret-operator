#!/usr/bin/env bash
# Tests an image in a new Kubernetes cluster in Docker, which is removed afterwards.
# Usage: .github/e2e-test.sh IMAGE, for example: .github/e2e-test.sh warden-secret-operator
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: $0 IMAGE" >&2
  exit 2
fi
export E2E_IMAGE="$1"
# The version of the clusters that the operator is used in, from the release notes of kind
node="kindest/node:v1.36.4@sha256:099e049362a1526b2db71494e1947aae99bd16290d7c895f2b7ea312e3cbfaed"
cluster="warden-secret-operator-e2e-$$"
directory="$(mktemp -d)"
# Not the default file, because the cluster in that one can be a real one.
export E2E_KUBECONFIG="$directory/kubeconfig"
cd "$(dirname "$0")/.."

cleanup() {
  status=$?
  if [[ $status -ne 0 && -s "$E2E_KUBECONFIG" ]]; then
    kubectl --kubeconfig "$E2E_KUBECONFIG" --namespace warden-secret-operator \
      logs deployment/warden-secret-operator --tail 100 >&2 || true
  fi
  kind delete cluster --name "$cluster" --kubeconfig "$E2E_KUBECONFIG"
  rm -rf "$directory"
}
trap cleanup EXIT

kind create cluster --name "$cluster" --image "$node" --kubeconfig "$E2E_KUBECONFIG" --wait 120s
# An archive with a tag, because kind cannot load every image directly from Docker.
docker save "$E2E_IMAGE" --output "$directory/image.tar"
kind load image-archive "$directory/image.tar" --name "$cluster"
cargo test --locked end_to_end -- --ignored --nocapture
