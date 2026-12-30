#!/usr/bin/env bash
# Starts an image as in a cluster, but without one, and checks that the operator works.
# Usage: .github/smoke-test.sh IMAGE ARCH, for example: .github/smoke-test.sh warden-secret-operator amd64
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "Usage: $0 IMAGE ARCH" >&2
  exit 2
fi
image="$1"
arch="$2"
container=""
kubeconfig="$(mktemp)"

cleanup() {
  status=$?
  if [[ -n "$container" ]]; then
    if [[ $status -ne 0 ]]; then
      echo "Last log lines of the container:" >&2
      docker logs --tail 50 "$container" >&2 || true
    fi
    docker rm --force "$container" >/dev/null || true
  fi
  rm -f "$kubeconfig"
}
trap cleanup EXIT

fail() {
  echo "FAILED: $*" >&2
  exit 1
}

platform="$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$image")"
[[ "$platform" == "linux/$arch" ]] || fail "the image is for $platform instead of linux/$arch"

# Nothing listens on port 9 in the container, so neither a cluster nor a vault is contacted.
cat >"$kubeconfig" <<'YAML'
apiVersion: v1
kind: Config
clusters: [{name: none, cluster: {server: "https://127.0.0.1:9"}}]
users: [{name: none, user: {}}]
contexts: [{name: none, context: {cluster: none, user: none}}]
current-context: none
YAML
# The operator runs as another user.
chmod 644 "$kubeconfig"

container="$(docker create \
  --platform "linux/$arch" --pull never \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --publish 127.0.0.1::8080 \
  --volume "$kubeconfig:/kubeconfig:ro,z" --env KUBECONFIG=/kubeconfig \
  --env BW_OPERATOR_URL=http://127.0.0.1:9 \
  --env BW_OPERATOR_USER=smoke-test@example.com \
  --env BW_OPERATOR_PASS=smoke-test \
  "$image")"
docker start "$container" >/dev/null

running() {
  [[ "$(docker inspect --format '{{.State.Running}}' "$container")" == "true" ]]
}

review='{
  "apiVersion": "apiextensions.k8s.io/v1",
  "kind": "ConversionReview",
  "request": {
    "uid": "smoke-test",
    "desiredAPIVersion": "tomjo.net/v1",
    "objects": [{
      "apiVersion": "tomjo.net/v2",
      "kind": "WardenSecret",
      "metadata": {"name": "example"},
      "spec": {"type": "Opaque", "item": "apps/db"},
      "status": {"startTime": "2024-01-01T00:00:00Z", "conditions": [{"type": "Ready", "status": "True"}]}
    }]
  }
}'
answer=""
for _ in {1..30}; do
  running || fail "the container stopped with exit code $(docker inspect --format '{{.State.ExitCode}}' "$container")"
  address="$(docker port "$container" 8080/tcp)"
  answer="$(curl --silent --fail --noproxy '*' --max-time 5 --header 'Content-Type: application/json' \
    --data "$review" "http://$address/crdconvert")" && break
  sleep 1
done
[[ -n "$answer" ]] || fail "no answer from /crdconvert"
jq --exit-status '
  .response.uid == "smoke-test"
  and .response.result.status == "Success"
  and (.response.convertedObjects | length) == 1
  and (.response.convertedObjects[0]
    | .apiVersion == "tomjo.net/v1"
      and .metadata.name == "example"
      and .spec.item == "apps/db"
      and .status.start_time == "2024-01-01T00:00:00Z"
      and .status.conditions[0].status == true)
' <<<"$answer" >/dev/null || fail "wrong answer from /crdconvert: $answer"

running || fail "the container stopped after the conversion"
# After 5 seconds Docker kills the container, and the exit code is 137.
docker stop --time 5 "$container" >/dev/null
exit_code="$(docker inspect --format '{{.State.ExitCode}}' "$container")"
[[ "$exit_code" == "0" ]] || fail "exit code $exit_code instead of 0 after a request to stop"

echo "OK: $image works on linux/$arch"
