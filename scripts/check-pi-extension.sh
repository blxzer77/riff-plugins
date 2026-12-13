#!/usr/bin/env bash
# Type-checks pi/extensions/riff-web.ts against an installed pi.
#
# The extension imports pi's own types and `typebox`; both ship inside the pi
# package, and there is no npm dependency of our own, so this checks against
# whatever pi is installed rather than a pinned copy. That is the point: the
# types are the contract the extension must match.
#
# Usage: scripts/check-pi-extension.sh [path-to-pi-package]
#   Default: the global npm install under the active node's lib/node_modules.
#   Exits 0 with a note when no pi install is found (CI without node+pi).
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
pi_pkg=${1:-}

if [[ -z "$pi_pkg" ]]; then
  pi_bin=$(command -v pi 2>/dev/null || true)
  pi_real=$([[ -n "$pi_bin" ]] && readlink -f "$pi_bin" 2>/dev/null || true)
  pi_managed_base=$([[ -n "$pi_real" ]] && dirname "$(dirname "$pi_real")" || true)
  candidates=(
    "$(dirname "$(command -v node 2>/dev/null || echo /nonexistent)")/../lib/node_modules/@earendil-works/pi-coding-agent"
    "$HOME/.nvm/versions/node/"*/lib/node_modules/@earendil-works/pi-coding-agent
  )
  for base in "$pi_managed_base" "$HOME/.local/share/pi-coding-agent"; do
    if [[ -n "$base" && -f "$base/install/current-version" ]]; then
      ver=$(tr -d '[:space:]' < "$base/install/current-version")
      candidates+=("$base/install/releases/$ver/node_modules/@earendil-works/pi-coding-agent")
    fi
  done
  for candidate in "${candidates[@]}"; do
    if [[ -d "$candidate" ]]; then
      pi_pkg=$candidate
      break
    fi
  done
fi

if [[ -z "$pi_pkg" || ! -d "$pi_pkg" ]]; then
  echo "skip: no installed pi package found (scripts/check-pi-extension.sh <path> to point at one)"
  exit 0
fi

if [[ ! -f "$pi_pkg/dist/index.d.ts" ]]; then
  echo "skip: $pi_pkg lacks dist/index.d.ts" >&2
  exit 0
fi

# pi 1.5.x nests typebox under pi-coding-agent/node_modules/; pi 1.6.x hoists it
# to the sibling node_modules/ directory.
typebox_dts=""
for candidate in \
  "$pi_pkg/node_modules/typebox/build/index.d.mts" \
  "$pi_pkg/../../typebox/build/index.d.mts"; do
  if [[ -f "$candidate" ]]; then
    typebox_dts=$candidate
    break
  fi
done
if [[ -z "$typebox_dts" ]]; then
  echo "skip: $pi_pkg lacks typebox/build/index.d.mts (nested or hoisted)" >&2
  exit 0
fi

mkdir -p "$repo/target/test-tmp"
work=$(mktemp -d "$repo/target/test-tmp/pi-tscheck.XXXXXX")
trap 'rm -rf "$work"' EXIT

cat > "$work/tsconfig.json" <<EOF
{
  "compilerOptions": {
    "strict": true,
    "noEmit": true,
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "skipLibCheck": true,
    "types": [],
    "baseUrl": ".",
    "paths": {
      "@earendil-works/pi-coding-agent": ["$pi_pkg/dist/index.d.ts"],
      "typebox": ["$typebox_dts"]
    }
  },
  "files": ["$repo/pi/extensions/riff-web.ts", "$repo/pi/extensions/riff-verify.ts"]
}
EOF

cd "$work"
npx --yes -p typescript@5 tsc -p tsconfig.json
echo "ok: pi/extensions/{riff-web,riff-verify}.ts type-check against $(node -p "require('$pi_pkg/package.json').version" 2>/dev/null || echo pi)"
