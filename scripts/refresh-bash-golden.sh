#!/usr/bin/env bash
# Regenerate tests/compat/bash-5.3-golden.json using real GNU Bash 5.3.
#
# Usage:
#   scripts/refresh-bash-golden.sh           # auto: WSL bash 5.3 if available, else Docker bash:5.3
#   scripts/refresh-bash-golden.sh --wsl     # force local WSL (e.g. Arch with bash 5.3)
#   scripts/refresh-bash-golden.sh --docker  # force official Docker bash:5.3 image
set -euo pipefail

mode="${1:-auto}"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"

run_wsl() {
  echo "Refreshing golden expectations via WSL ($(wsl -- bash --version | head -n1))..."
  wsl -- python3 tests/compat/record_golden.py \
    --cases third_party/brush/brush-shell/tests/cases/compat \
    --out tests/compat/bash-5.3-golden.json
}

run_docker() {
  echo "Refreshing golden expectations via Docker image bash:5.3..."
  docker run --rm -v "$repo_root:/work" -w /work bash:5.3 sh -eu -c '
    apk add --no-cache python3 py3-yaml util-linux-misc >/dev/null
    python3 tests/compat/record_golden.py \
      --cases third_party/brush/brush-shell/tests/cases/compat \
      --out tests/compat/bash-5.3-golden.json
  '
}

case "$mode" in
  --wsl)
    run_wsl
    ;;
  --docker)
    run_docker
    ;;
  auto)
    if command -v wsl >/dev/null 2>&1 && wsl -- bash --version 2>/dev/null | grep -q 'version 5\.3'; then
      run_wsl
    elif command -v docker >/dev/null 2>&1; then
      run_docker
    else
      echo "error: neither WSL with Bash 5.3 nor Docker was found" >&2
      exit 1
    fi
    ;;
  *)
    echo "Usage: $0 [auto|--wsl|--docker]" >&2
    exit 2
    ;;
esac
