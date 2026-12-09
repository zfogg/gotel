#!/usr/bin/env bash
set -euo pipefail

case "${1:-}" in
  linux)
    sudo apt-get update
    sudo apt-get install -y clang cmake ninja-build libsqlite3-dev libssl-dev pkg-config python3
    curl -fsSLo "${RUNNER_TEMP:?}/gotel-llvm.sh" https://apt.llvm.org/llvm.sh
    sudo bash "$RUNNER_TEMP/gotel-llvm.sh" 23
    ;;
  macos)
    brew install ninja openssl@3 sqlite llvm
    ;;
  *)
    echo "usage: $0 linux|macos" >&2
    exit 2
    ;;
esac

python3 -m pip install --user --break-system-packages -r c/tests/requirements-grpc.txt
