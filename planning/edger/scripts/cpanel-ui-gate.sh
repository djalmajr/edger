#!/usr/bin/env bash
set -euo pipefail

# Git Bash (MSYS) rewrites arguments that start with "/" into Windows paths and
# hands native tools (rg.exe) POSIX-style "/c/..." paths they cannot resolve.
# Both settings are harmless outside MSYS.
export MSYS_NO_PATHCONV=1
export MSYS2_ARG_CONV_EXCL='*'

if ! command -v rg >/dev/null 2>&1; then
  echo "cpanel-ui-gate: ripgrep (rg) is required but was not found in PATH" >&2
  exit 2
fi

# `pwd -W` (MSYS only) prints the native "C:/..." form; elsewhere plain `pwd`.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && { pwd -W 2>/dev/null || pwd; })"
APP="$ROOT/workers/core/cpanel"
SOURCE="$APP/src"
DIST="$APP/dist"

require() {
  local pattern="$1"
  local path="$2"
  rg -q -- "$pattern" "$path" || { echo "missing $pattern in ${path#$ROOT/}" >&2; exit 1; }
}

reject() {
  local pattern="$1"
  local path="$2"
  if rg -q -- "$pattern" "$path"; then
    echo "forbidden $pattern in ${path#$ROOT/}" >&2
    exit 1
  fi
}

require 'react' "$APP/package.json"
require 'vite build --watch' "$APP/package.json"
require 'unplugin-icons/vite' "$APP/vite.config.ts"
require 'base: "\./"' "$APP/vite.config.ts"
require '@edger/ui/components/ui/sidebar' "$SOURCE/main.tsx"
require '@edger/ui/components/ui/chart' "$SOURCE/main.tsx"
require '@edger/ui/components/ui/select' "$SOURCE/main.tsx"
require '@edger/ui/icons/lucide' "$SOURCE/main.tsx"
require 'createRouter' "$SOURCE/main.tsx"
require 'QueryClientProvider' "$SOURCE/main.tsx"
require 'sessionStorage.setItem' "$SOURCE/main.tsx"
require '/api/admin/observability/events' "$SOURCE/main.tsx"
require '/api/admin/observability/series' "$SOURCE/main.tsx"
require '/files/download' "$SOURCE/main.tsx"
# The tables paginate through the shared Data Table (EDG-225, EDG-221): the
# seam is the only place the console knows the table, and the page text comes
# from the dictionary.
require '@edger/ui/components/data-table/data-table' "$SOURCE/components/data-table.tsx"
require 'rowsPerPage: t\("grid.rowsPerPage"\)' "$SOURCE/components/data-table.tsx"
require '"grid.rowsPerPage"' "$SOURCE/lib/i18n.tsx"
require 'PageActionsContext' "$SOURCE/main.tsx"
require 'createPortal' "$SOURCE/main.tsx"
require 'ref=\{setPageActionsElement\}' "$SOURCE/main.tsx"
require 'data-slot="header-preferences"' "$SOURCE/main.tsx"
require 'data-slot="page-actions"' "$SOURCE/main.tsx"
require 'LanguageMenu' "$SOURCE/main.tsx"
require 'ThemeMenu' "$SOURCE/main.tsx"
require 'AccountMenu' "$SOURCE/main.tsx"
require 'I18nProvider' "$SOURCE/main.tsx"
require 'edger\.cpanel\.locale' "$SOURCE/lib/i18n.tsx"
reject 'SidebarFooter' "$SOURCE/main.tsx"
require 't\("overview.requestsFiveMinutes"\)' "$SOURCE/components/overview.tsx"
require '"overview.requestsFiveMinutes"' "$SOURCE/lib/i18n.tsx"
require 't\("overview.needsAttention"\)' "$SOURCE/components/overview.tsx"
require '"overview.needsAttention"' "$SOURCE/lib/i18n.tsx"
require 'ChevronRightIcon' "$SOURCE/components/overview.tsx"
require 't\("overview.workersAtGlance"\)' "$SOURCE/components/overview.tsx"
require '"overview.workersAtGlance"' "$SOURCE/lib/i18n.tsx"
require '/api/admin/observability/events\?limit=5' "$SOURCE/components/overview.tsx"
require 'apiDownload' "$SOURCE/lib/api.ts"
reject '(Open Observability|Updated |Live · 5 seconds|worker versions in the metrics snapshot)' "$SOURCE/components/overview.tsx"
# API keys screen: management endpoints, permission gating and the one-time
# secret panel must stay wired.
require '/api/admin/keys' "$SOURCE/components/api-keys.tsx"
require 'canManageKeys' "$SOURCE/main.tsx"
require 'keys:manage' "$SOURCE/lib/api.ts"
require 'PERMISSION_CATALOG' "$SOURCE/lib/api.ts"
require 'keys\.reveal\.description' "$SOURCE/components/api-keys.tsx"
require 'will never be shown' "$SOURCE/lib/i18n.tsx"
# The Settings screen of one app (EDG-221): the tab mounts it whatever the
# routing flags say, the tasks card reads the running scheduler, the schedule
# words are a pure function, and every card text comes from the dictionary.
require 'components/app-settings' "$SOURCE/main.tsx"
require '/api/admin/cron/jobs' "$SOURCE/lib/api.ts"
require 'scheduleInWords' "$SOURCE/components/app-settings.tsx"
require '"appSettings.tasksTitle"' "$SOURCE/lib/i18n.tsx"
require '"appSettings.dangerTitle"' "$SOURCE/lib/i18n.tsx"
reject '(lucide-react|iconify-icon|htm/preact|NativeSelect)' "$SOURCE"

(cd "$ROOT/workers" && bun run --filter '@edger/cpanel' build)
# Fingerprinted since 0.2.3: assets/<name>-<hash>.<ext> — the runtime pins
# these as immutable while the HTML shell stays no-cache.
require 'src="\./assets/index-[A-Za-z0-9_-]*\.js"' "$DIST/index.html"
require 'href="\./assets/index-[A-Za-z0-9_-]*\.css"' "$DIST/index.html"
# The font is fingerprinted under assets/ too — and this check must FAIL
# LOUDLY: a bare `test -s` under set -e died silently and hid the cause.
ls "$DIST"/assets/noto-sans-latin-wght-normal-*.woff2 >/dev/null 2>&1 \
  || { echo "missing fingerprinted noto-sans woff2 in dist/assets" >&2; exit 1; }

echo "cpanel-ui-gate ok"
