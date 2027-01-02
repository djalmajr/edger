#!/usr/bin/env bash
# Run from any directory; HELM_BIN can name a native Windows helm.exe.
set -eu
chart=${1:-"$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"}
helm_bin=${HELM_BIN:-helm}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
render() { "$helm_bin" template edger "$chart" --set-string rootKey.value=ci-test-root-key "$@"; }
require() {
  if ! grep -F -- "$1" "$2" >/dev/null; then
    echo "FAIL: missing $1" >&2
    exit 1
  fi
}
require_env() {
  if ! grep -E "^[[:space:]]*- name: $1[[:space:]]*$" "$2" >/dev/null; then
    echo "FAIL: missing exact environment name $1" >&2
    exit 1
  fi
}
render >"$tmp/default.yaml"
if grep -E 'EDGER_SQLD_|EDGER_SSE_|EDGER_HTTP_DRAIN_MS|EDGER_BUNDLE_' "$tmp/default.yaml"; then
  echo 'FAIL: optional environment present by default' >&2
  exit 1
fi
require 'terminationGracePeriodSeconds: 45' "$tmp/default.yaml"
require 'EDGER_AUTO_DISABLE_OLD_VERSIONS: "on"' "$tmp/default.yaml"
require 'EDGER_KEEP_VERSIONS: "5"' "$tmp/default.yaml"
require 'EDGER_JS_RUNTIME: "process"' "$tmp/default.yaml"
render --set runtime.jsRuntime=workerd >"$tmp/workerd.yaml"
require 'EDGER_JS_RUNTIME: "workerd"' "$tmp/workerd.yaml"
if grep -q EDGER_WORKERD_ALLOW_NET "$tmp/workerd.yaml"; then
  echo 'FAIL: EDGER_WORKERD_ALLOW_NET present without runtime.workerdAllowNet' >&2
  exit 1
fi
render --set runtime.workerdAllowNet=true >"$tmp/workerd-net.yaml"
require 'EDGER_WORKERD_ALLOW_NET: "true"' "$tmp/workerd-net.yaml"
render --set-string 'runtime.workerdAllowNet=a.test\,*.b.test:443' >"$tmp/workerd-net.yaml"
require 'EDGER_WORKERD_ALLOW_NET: "a.test,*.b.test:443"' "$tmp/workerd-net.yaml"
if grep -F 'EDGER_DENO_CACHE_ROOT' "$tmp/default.yaml"; then
  echo 'FAIL: EDGER_DENO_CACHE_ROOT present without denoCache.persistent' >&2
  exit 1
fi
if grep -F 'EDGER_SPARE' "$tmp/default.yaml"; then
  echo 'FAIL: EDGER_SPARE present without spare.enabled' >&2
  exit 1
fi
render --set spare.enabled=true >"$tmp/spare.yaml"
require 'EDGER_SPARE: "on"' "$tmp/spare.yaml"
render --set denoCache.persistent=true >"$tmp/deno-cache.yaml"
require 'EDGER_DENO_CACHE_ROOT: "/app/workers/.edger/deno-cache"' "$tmp/deno-cache.yaml"
render --set denoCache.persistent=true --set-string runtime.workerDirs='/first:/second' >"$tmp/deno-cache-two-roots.yaml"
require 'EDGER_DENO_CACHE_ROOT: "/first/.edger/deno-cache"' "$tmp/deno-cache-two-roots.yaml"
render --set-string runtime.jsRuntime= >"$tmp/engine-empty.yaml"
require 'EDGER_JS_RUNTIME: "process"' "$tmp/engine-empty.yaml"
render --set runtime.jsRuntime=BRIDGE >"$tmp/engine-case.yaml"
require 'EDGER_JS_RUNTIME: "bridge"' "$tmp/engine-case.yaml"
if render --set runtime.jsRuntime=node >"$tmp/engine.yaml" 2>&1; then
  echo 'FAIL: an unknown engine was rendered' >&2
  exit 1
fi
if grep -F 'EDGER_CONSOLE_LOGS_' "$tmp/default.yaml"; then
  echo 'FAIL: EDGER_CONSOLE_LOGS_* present without consoleLogs.persistent' >&2
  exit 1
fi
render --set consoleLogs.persistent=true >"$tmp/console-logs.yaml"
require 'EDGER_CONSOLE_LOGS_PERSIST: "on"' "$tmp/console-logs.yaml"
require 'EDGER_CONSOLE_LOGS_MAX_MB: "20"' "$tmp/console-logs.yaml"
require 'EDGER_CONSOLE_LOGS_DAYS: "7"' "$tmp/console-logs.yaml"
require 'EDGER_ACCESS_STATS: "on"' "$tmp/default.yaml"
require 'EDGER_ACCESS_STATS_DAYS: "30"' "$tmp/default.yaml"
render --set accessStats.enabled=false >"$tmp/access-stats-off.yaml"
require 'EDGER_ACCESS_STATS: "off"' "$tmp/access-stats-off.yaml"
render --set accessStats.days=7 >"$tmp/access-stats-days.yaml"
require 'EDGER_ACCESS_STATS_DAYS: "7"' "$tmp/access-stats-days.yaml"
if grep -F 'EDGER_WORKERD_BACKUP_EVERY' "$tmp/default.yaml"; then
  echo 'FAIL: EDGER_WORKERD_BACKUP_EVERY present without workerdBackup.every' >&2
  exit 1
fi
render --set workerdBackup.every=6h >"$tmp/workerd-backup.yaml"
require 'EDGER_WORKERD_BACKUP_EVERY: "6h"' "$tmp/workerd-backup.yaml"
for every in 6 0h 1d 30s "6h "; do
  if render --set-string "workerdBackup.every=$every" >"$tmp/workerd-backup-bad.yaml" 2>&1; then
    echo "FAIL: workerdBackup.every=$every was rendered" >&2
    exit 1
  fi
done
if grep -F 'EDGER_WORKERD_BACKUP_KEEP' "$tmp/workerd-backup.yaml"; then
  echo 'FAIL: EDGER_WORKERD_BACKUP_KEEP present without workerdBackup.keep' >&2
  exit 1
fi
for keep in 1 24 1000; do
  render --set workerdBackup.every=1h --set "workerdBackup.keep=$keep" >"$tmp/workerd-backup-keep.yaml"
  require "EDGER_WORKERD_BACKUP_KEEP: \"$keep\"" "$tmp/workerd-backup-keep.yaml"
done
for keep in 0 1001 -1 2.5 24h; do
  if render --set workerdBackup.every=1h --set-string "workerdBackup.keep=$keep" >"$tmp/workerd-backup-bad.yaml" 2>&1; then
    echo "FAIL: workerdBackup.keep=$keep was rendered" >&2
    exit 1
  fi
done
render --set autoDisableOldVersions=false --set keepVersions=0 >"$tmp/keep-versions.yaml"
require 'EDGER_KEEP_VERSIONS: "0"' "$tmp/keep-versions.yaml"
require 'EDGER_AUTO_DISABLE_OLD_VERSIONS: "off"' "$tmp/keep-versions.yaml"
if grep -F 'EDGER_ROOT_USERNAME' "$tmp/default.yaml"; then
  echo 'FAIL: EDGER_ROOT_USERNAME present without rootUsername' >&2
  exit 1
fi
render --set-string consoleAuth.rootUsername=boss >"$tmp/root-username.yaml"
require_env EDGER_ROOT_USERNAME "$tmp/root-username.yaml"
if ! grep -A1 -E '^[[:space:]]*- name: EDGER_ROOT_USERNAME[[:space:]]*$' "$tmp/root-username.yaml" | grep -qE '^[[:space:]]*value: "boss"[[:space:]]*$'; then
  echo 'FAIL: EDGER_ROOT_USERNAME value is not "boss"' >&2
  exit 1
fi
render --set-string reservedHosts= >"$tmp/reserved-empty.yaml"
for file in default reserved-empty; do
  if grep -F 'EDGER_RESERVED_HOSTS' "$tmp/$file.yaml"; then
    echo 'FAIL: EDGER_RESERVED_HOSTS present without reserved hosts' >&2
    exit 1
  fi
done
render --set 'reservedHosts={console.example,admin.example}' >"$tmp/reserved.yaml"
require 'EDGER_RESERVED_HOSTS: "console.example,admin.example"' "$tmp/reserved.yaml"
render --set-string 'reservedHosts=console.example\,admin.example' >"$tmp/reserved-text.yaml"
require 'EDGER_RESERVED_HOSTS: "console.example,admin.example"' "$tmp/reserved-text.yaml"
if grep -F 'EDGER_APPS_URL' "$tmp/default.yaml"; then
  echo 'FAIL: EDGER_APPS_URL present without appsUrl' >&2
  exit 1
fi
render --set 'reservedHosts={console.example}' --set-string appsUrl=https://apps.example.com >"$tmp/apps-url.yaml"
require 'EDGER_APPS_URL: "https://apps.example.com"' "$tmp/apps-url.yaml"
cat >"$tmp/managed.yaml" <<'YAML'
appSecrets:
  enabled: true
  keySecret:
    name: ci-vault
managedDatabase:
  enabled: true
  adminUrl: http://sqld-admin.invalid:9090
  userUrl: http://sqld-data.invalid:8080
  adminKeySecret:
    name: ci-admin
    key: admin-auth-key
  signerKeySecret:
    name: ci-signer
    key: signer-master
  budgetBytes: "16777216"
YAML
render -f "$tmp/managed.yaml" >"$tmp/managed-rendered.yaml"
for name in ADMIN_URL ADMIN_KEY_FILE USER_URL REGISTRY_DB SIGNER_KEY_FILE MANAGED_BUDGET_BYTES BACKUP_DIR; do
  require_env "EDGER_SQLD_$name" "$tmp/managed-rendered.yaml"
done
for text in 'name: managed-database-directories' 'chmod u=rwx,go=,u-s,g-s,o-t' '/var/lib/edger-managed/registry/registry.db' '/var/lib/edger-managed/backups' '/var/run/secrets/edger-sqld-admin/key' '/var/run/secrets/edger-sqld-signer/key' 'mountPath: /var/lib/edger-managed' 'mountPath: /var/run/secrets/edger-sqld-admin' 'mountPath: /var/run/secrets/edger-sqld-signer' 'secretName: "ci-admin"' 'secretName: "ci-signer"' 'key: "admin-auth-key"' 'key: "signer-master"' 'claimName: edger-managed-database' 'name: edger-managed-database' 'defaultMode: 0440'; do
  require "$text" "$tmp/managed-rendered.yaml"
done
bash "$(dirname -- "$0")/managed-modes-check.sh" "$tmp/managed-rendered.yaml"
render -f "$tmp/managed.yaml" --set managedDatabase.persistence.existingClaim=ci-existing >"$tmp/existing.yaml"
require 'claimName: ci-existing' "$tmp/existing.yaml"
if grep -F 'name: edger-managed-database' "$tmp/existing.yaml"; then
  echo 'FAIL: managed PVC created despite existingClaim' >&2
  exit 1
fi
if render -f "$tmp/managed.yaml" --set-string managedDatabase.adminKeySecret.name= >"$tmp/partial.txt" 2>&1; then
  echo 'FAIL: partial configuration accepted' >&2; exit 1
fi
require 'managedDatabase.adminKeySecret.name is required when enabled' "$tmp/partial.txt"
if render -f "$tmp/managed.yaml" --set appSecrets.enabled=false >"$tmp/no-vault.txt" 2>&1; then
  echo 'FAIL: unavailable vault accepted' >&2; exit 1
fi
require 'managedDatabase requires appSecrets.enabled=true' "$tmp/no-vault.txt"
# External secrets vault (EDG-69).
if grep -F 'EDGER_SECRETS_KV' "$tmp/default.yaml"; then
  echo 'FAIL: the external vault is configured by default' >&2; exit 1
fi
external() { render --set appSecrets.enabled=true --set appSecrets.keySecret.name=ci-vault --set externalSecrets.enabled=true "$@"; }
external --set externalSecrets.url=https://vault.example --set externalSecrets.kubernetes.role=edger --set externalSecrets.kubernetes.audience=vault --set externalSecrets.timeoutMs=20000 --set externalSecrets.caConfigMap.name=ci-ca >"$tmp/kv-role.yaml"
for name in URL ROLE JWT_FILE CA_FILE TIMEOUT_MS; do
  require_env "EDGER_SECRETS_KV_$name" "$tmp/kv-role.yaml"
done
for text in 'value: "20000"' 'serviceAccountToken:' 'audience: "vault"' 'mountPath: /var/run/secrets/edger-kv' 'name: "ci-ca"' 'path: ca.crt'; do
  require "$text" "$tmp/kv-role.yaml"
done
external --set externalSecrets.url=https://vault.example --set externalSecrets.tokenSecret.name=ci-token >"$tmp/kv-token.yaml"
require_env EDGER_SECRETS_KV_TOKEN_FILE "$tmp/kv-token.yaml"
require 'secretName: "ci-token"' "$tmp/kv-token.yaml"
if grep -E 'EDGER_SECRETS_KV_(ROLE|JWT_FILE|AUTH_PATH|CA_FILE|MOUNT|TIMEOUT_MS)|serviceAccountToken' "$tmp/kv-token.yaml"; then
  echo 'FAIL: the token file has settings of the other login or empty ones' >&2; exit 1
fi
refuse_external() {
  message=$1
  shift
  if external "$@" >"$tmp/kv-refused.txt" 2>&1; then
    echo "FAIL: accepted $*" >&2; exit 1
  fi
  require "$message" "$tmp/kv-refused.txt"
}
refuse_external 'externalSecrets.url is required' --set externalSecrets.kubernetes.role=edger
refuse_external 'exactly one of kubernetes.role and tokenSecret.name' --set externalSecrets.url=https://vault.example
refuse_external 'exactly one of kubernetes.role and tokenSecret.name' --set externalSecrets.url=https://vault.example --set externalSecrets.kubernetes.role=edger --set externalSecrets.tokenSecret.name=ci-token
refuse_external 'externalSecrets requires appSecrets.enabled=true' --set appSecrets.enabled=false --set externalSecrets.url=https://vault.example --set externalSecrets.kubernetes.role=edger
render --set sse.maxConnections=0 --set sse.maxConnectionsPerApp=128 --set sse.heartbeatMs=1000 --set websocket.maxConnections=0 --set websocket.maxConnectionsPerApp=8 --set httpDrainMs=0 --set terminationGracePeriodSeconds=60 >"$tmp/tuning.yaml"
for name in EDGER_SSE_MAX_CONNECTIONS EDGER_SSE_MAX_CONNECTIONS_PER_APP EDGER_SSE_HEARTBEAT_MS EDGER_WEBSOCKET_MAX_CONNECTIONS EDGER_WEBSOCKET_MAX_CONNECTIONS_PER_APP EDGER_HTTP_DRAIN_MS; do
  require_env "$name" "$tmp/tuning.yaml"
done
require 'value: "0"' "$tmp/tuning.yaml"
require 'terminationGracePeriodSeconds: 60' "$tmp/tuning.yaml"
render --set bundle.timeoutMs=90000 --set bundle.memoryMb=1024 >"$tmp/bundle.yaml"
for name in EDGER_BUNDLE_TIMEOUT_MS EDGER_BUNDLE_MEMORY_MB; do
  require_env "$name" "$tmp/bundle.yaml"
done
require 'value: "90000"' "$tmp/bundle.yaml"
require 'value: "1024"' "$tmp/bundle.yaml"
# Update strategy (EDG-115).
reject() {
  if grep -E -- "$1" "$2"; then
    echo "FAIL: unexpected $1 in $(basename "$2")" >&2
    exit 1
  fi
}
refuse() {
  message=$1
  shift
  if render "$@" >"$tmp/refused.txt" 2>&1; then
    echo "FAIL: accepted $*" >&2
    exit 1
  fi
  require "$message" "$tmp/refused.txt"
}
rolling() { render --set updateStrategy=RollingUpdate "$@"; }
render --set updateStrategy=Recreate >"$tmp/recreate.yaml"
render --set updateStrategy=null >"$tmp/old-values.yaml"
for file in recreate old-values; do
  cmp "$tmp/default.yaml" "$tmp/$file.yaml" || { echo "FAIL: $file is not the default render" >&2; exit 1; }
done
for file in default managed-rendered; do
  require 'type: Recreate' "$tmp/$file.yaml"
  reject 'RollingUpdate|maxSurge|preStop|fsGroupChangePolicy' "$tmp/$file.yaml"
done
rolling >"$tmp/rolling.yaml"
rolling -f "$tmp/managed.yaml" >"$tmp/rolling-managed.yaml"
rolling --set userWorkers.persistence.enabled=false >"$tmp/rolling-no-volume.yaml"
for file in rolling rolling-managed rolling-no-volume; do
  for text in 'type: RollingUpdate' 'maxSurge: 1' 'maxUnavailable: 0' 'replicas: 1' 'preStop:' 'command: ["sleep", "5"]' 'fsGroupChangePolicy: OnRootMismatch' 'fsGroup: 10001'; do
    require "$text" "$tmp/$file.yaml"
  done
  reject 'type: Recreate' "$tmp/$file.yaml"
done
bash "$(dirname -- "$0")/managed-modes-check.sh" "$tmp/rolling-managed.yaml"
rolling --set podSecurityContext.fsGroupChangePolicy=Always >"$tmp/rolling-policy.yaml"
require 'fsGroupChangePolicy: Always' "$tmp/rolling-policy.yaml"
refuse 'denoCache.persistent requires userWorkers.persistence.enabled' --set denoCache.persistent=true --set userWorkers.persistence.enabled=false
refuse 'updateStrategy deve ser Recreate ou RollingUpdate; recebido: "foo"' --set updateStrategy=foo
refuse 'recebido: "rollingupdate"' --set updateStrategy=rollingupdate
rolling --set podSecurityContext=null >"$tmp/rolling-no-context.yaml"
require 'fsGroupChangePolicy: OnRootMismatch' "$tmp/rolling-no-context.yaml"
refuse 'exige userWorkers.persistence.enabled' --set updateStrategy=RollingUpdate -f "$tmp/managed.yaml" --set userWorkers.persistence.enabled=false
render -f "$tmp/managed.yaml" --set userWorkers.persistence.enabled=false >"$tmp/managed-only.yaml"
require 'type: Recreate' "$tmp/managed-only.yaml"
refuse 'use httpDrainMs em vez de' --set updateStrategy=RollingUpdate --set 'extraEnv[0].name=EDGER_HTTP_DRAIN_MS' --set-string 'extraEnv[0].value=60000'
refuse 'use httpDrainMs em vez de' --set updateStrategy=RollingUpdate --set-string 'extraEnv=- name: EDGER_HTTP_DRAIN_MS'
for value in ' 60000 ' 060000 20s; do
  refuse 'httpDrainMs deve ser um inteiro' --set updateStrategy=RollingUpdate --set-string "httpDrainMs=$value"
done
for mode in Recreate RollingUpdate; do
  for replicas in 0 2; do
    refuse 'Duas instâncias só convivem durante uma atualização' --set updateStrategy=$mode --set replicaCount=$replicas
  done
  refuse 'hpa.enabled deve ser false' --set updateStrategy=$mode --set hpa.enabled=true
  require 'Duas instâncias só convivem durante uma atualização' "$tmp/refused.txt"
done
# preStop (5 s) + HTTP drain (10 s, or more when configured) + 27 s. At the
# limit it renders; one second less is refused.
grace_limit() {
  limit=$1
  shift
  rolling --set terminationGracePeriodSeconds="$limit" "$@" >/dev/null
  refuse "terminationGracePeriodSeconds deve ser pelo menos $limit " --set updateStrategy=RollingUpdate --set terminationGracePeriodSeconds=$((limit - 1)) "$@"
}
grace_limit 42
grace_limit 42 --set httpDrainMs=0
grace_limit 42 --set httpDrainMs=2000
grace_limit 52 --set httpDrainMs=20000
grace_limit 53 --set-string httpDrainMs=20001
render --set terminationGracePeriodSeconds=30 >/dev/null
# Large numbers without quotes, as Helm reads them from a values file.
sed 's/budgetBytes: .*/budgetBytes: 5368709120/' "$tmp/managed.yaml" >"$tmp/numbers.yaml"
cat >>"$tmp/numbers.yaml" <<'YAML'
httpDrainMs: 1200000
bundle:
  timeoutMs: 1300000
  memoryMb: 1500
sse:
  maxConnections: 2000000
  maxConnectionsPerApp: 1000000
  heartbeatMs: 1400000
compression:
  minBytes: 2097152
YAML
render -f "$tmp/numbers.yaml" >"$tmp/numbers-rendered.yaml"
for value in 5368709120 1200000 1300000 1500 2000000 1000000 1400000; do
  require "value: \"$value\"" "$tmp/numbers-rendered.yaml"
done
require 'EDGER_COMPRESSION_MIN_BYTES: "2097152"' "$tmp/numbers-rendered.yaml"
echo 'RENDER_CHECK_PASS: default, reserved hosts, managed, existingClaim, partial, vault, SSE, shutdown, bundle limits, update strategy and large numbers'
