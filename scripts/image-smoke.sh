#!/usr/bin/env bash
# Starts a container image of EdgeR with each JS engine, in the conditions of the
# chart (read-only root, no capability, uid 10001), and visits one app on it, by
# its host and as a visitor who uses HTTPS.
# Usage: scripts/image-smoke.sh <image>
set -euo pipefail
image=${1:?usage: scripts/image-smoke.sh <image>}
work=$(mktemp -d)
name="edger-smoke-$$"
cleanup() {
  docker rm --force --volumes "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

mkdir -p "$work/process/hello" "$work/workerd/hello"
printf 'name: hello\nversion: 1.0.0\nhosts: [hello.test]\n' | tee "$work/process/hello/manifest.yaml" >"$work/workerd/hello/manifest.yaml"
printf 'export default { fetch: (request) => new Response("hello from process " + request.url) };\n' >"$work/process/hello/index.js"
printf 'export default { fetch: (request) => new Response("hello from workerd " + request.url) };\n' >"$work/workerd/hello/worker.js"
printf '{ "main": "worker.js", "compatibility_date": "2026-12-01", "no_bundle": true }\n' >"$work/workerd/hello/wrangler.json"
chmod -R a+rX "$work"

for engine in process workerd; do
  docker create --name "$name" --read-only --cap-drop ALL --security-opt no-new-privileges \
    --tmpfs /tmp:mode=1777 --publish 127.0.0.1::3000 \
    --env EDGER_JS_RUNTIME="$engine" --env ROOT_API_KEY=image-smoke --env EDGER_BIND=0.0.0.0 "$image" >/dev/null
  # Into the volume of the image, which belongs to its user.
  tar --create --directory "$work/$engine" --owner 10001 --group 10001 hello |
    docker cp --archive - "$name:/app/workers" >/dev/null
  docker start "$name" >/dev/null
  # Without a port the container already ended, and the visit below says so.
  port=$(docker port "$name" 3000/tcp 2>/dev/null | head -1 | sed 's/.*://' || true)
  answer=
  expected="hello from $engine https://hello.test/"
  for _ in $(seq 120); do
    answer=$(curl --silent --max-time 10 --header 'Host: hello.test' --header 'X-Forwarded-Proto: https' \
      "http://127.0.0.1:${port:-1}/" || true)
    [ "$answer" = "$expected" ] && break
    [ "$(docker inspect --format '{{.State.Running}}' "$name")" = true ] || break
    sleep 0.5
  done
  if [ "$answer" != "$expected" ]; then
    echo "FAIL: $engine answered: ${answer:-nothing}" >&2
    docker logs "$name" 2>&1 | tail -40 >&2
    exit 1
  fi
  if ! docker exec "$name" sh -c 'edger admin workers list' >/dev/null 2>&1; then
    echo "FAIL: $engine edger admin workers list" >&2
    docker logs "$name" 2>&1 | tail -40 >&2
    exit 1
  fi
  if docker logs "$name" 2>&1 | grep -F 'EDGER_JS_RUNTIME' >&2; then
    echo "FAIL: $engine is not a known engine for this image" >&2
    exit 1
  fi
  echo "ok $engine"
  docker rm --force --volumes "$name" >/dev/null
done
