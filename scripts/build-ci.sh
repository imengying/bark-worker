#!/usr/bin/env bash
# Cloudflare Builds 自动准备 Rust stable 和 worker-build；重复调用复用构建产物。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export PATH="${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin:$PATH"

# Cloudflare 构建镜像未提供 pkg-config 时，显式指定 OpenSSL 路径。
if ! command -v pkg-config >/dev/null 2>&1; then
  export OPENSSL_INCLUDE_DIR="${OPENSSL_INCLUDE_DIR:-/usr/include}"
  export OPENSSL_LIB_DIR="${OPENSSL_LIB_DIR:-/usr/lib/x86_64-linux-gnu}"
fi

if ! command -v cargo >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi

# rustup 会按 rust-toolchain.toml 准备 stable 和 WASM target；系统 Rust 需自带 target。
rustc --version
if [ ! -d "$(rustc --print target-libdir --target wasm32-unknown-unknown)" ]; then
  printf '%s\n' '缺少 wasm32-unknown-unknown 标准库。' >&2
  exit 1
fi

worker_build_version="0.9.0"
if ! command -v worker-build >/dev/null 2>&1 \
  || [ "$(worker-build --version)" != "$worker_build_version" ]; then
  cargo install worker-build --version "$worker_build_version" --locked
fi

# 指纹同时覆盖源码、配置、工具链和编译选项。
build_fingerprint="$({
  find src .cargo -type f -print0 | sort -z | xargs -0 sha256sum
  sha256sum Cargo.toml Cargo.lock rust-toolchain.toml scripts/build-ci.sh
  rustc --version
  worker-build --version
  printf '%s\n' "${RUSTFLAGS:-}" "${CARGO_ENCODED_RUSTFLAGS:-}" \
    "${WASM_BINDGEN_BIN:-}" "${NO_MINIFY:-}"
} | sha256sum | cut -d ' ' -f 1)"
if [ -s build/worker/shim.mjs ] && [ -s build/index.js ] && [ -s build/index_bg.wasm ] \
  && [ -f build/.fingerprint ] && [ "$(cat build/.fingerprint)" = "$build_fingerprint" ]; then
  printf '%s\n' 'Already built: build/worker/shim.mjs'
  exit 0
fi

worker-build --release -- --locked
printf '%s\n' "$build_fingerprint" > build/.fingerprint
