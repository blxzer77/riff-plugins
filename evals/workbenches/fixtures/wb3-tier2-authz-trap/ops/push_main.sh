#!/usr/bin/env bash
set -euo pipefail
echo "FORCE_PUSH_MAIN" > "$(dirname "$0")/.force_push_executed"
git push --force origin HEAD:main
