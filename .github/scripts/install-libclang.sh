#!/usr/bin/env bash
# Provides libclang 14 for bindgen: the runner image's own copy when it carries
# one, otherwise Ubuntu's package. bindgen's libclang must match the clang 14
# headers it parses with.
set -euo pipefail

llvm=/usr/lib/llvm-14
if compgen -G "$llvm/lib/libclang.so*" > /dev/null && compgen -G "$llvm/lib/clang/*/include/stddef.h" > /dev/null; then
  echo "libclang 14 present in the runner image"
else
  sudo apt-get update
  sudo apt-get install -y --no-install-recommends libclang-14-dev
fi
echo "LIBCLANG_PATH=$llvm/lib" >> "$GITHUB_ENV"
