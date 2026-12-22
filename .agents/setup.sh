#!/usr/bin/env bash
# flashasr 仓库级开发环境初始化脚本（非交互、幂等）。
# 注意：本脚本不会下载或部署任何运行所需模型文件（models/）。
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

# 1. 配置仓库自带的隐私/密钥检测 Git Hooks（每个 clone 一次）
if [ -d "$REPO_ROOT/.git" ]; then
  git -C "$REPO_ROOT" config core.hooksPath scripts/git-hooks
fi

# 2. Linux 系统开发库、sherpa-onnx 共享库与 CTranslate2 源码预拉取（不含模型）
if [ "$(uname -s)" = "Linux" ]; then
  # 去掉 Ubuntu 默认 ~/.bashrc 的非交互提前返回，确保后续导出的环境变量在非交互 shell 中生效
  touch "$HOME/.bashrc"
  sed -i '/case \$- in/,/esac/d' "$HOME/.bashrc" 2>/dev/null || true

  # 仅在缺包时调用 apt-get，保证重复执行快速且幂等
  if command -v apt-get >/dev/null 2>&1 && command -v dpkg >/dev/null 2>&1; then
    APT_PKGS=(
      build-essential
      pkg-config
      libssl-dev
      cmake
      clang
      curl
      tar
      bzip2
      git
      openssl
      libwebkit2gtk-4.1-dev
      libgtk-3-dev
      libayatana-appindicator3-dev
      librsvg2-dev
      libxdo-dev
      patchelf
    )
    MISSING_PKGS=()
    for pkg in "${APT_PKGS[@]}"; do
      if ! dpkg -s "$pkg" >/dev/null 2>&1; then
        MISSING_PKGS+=("$pkg")
      fi
    done
    if [ "${#MISSING_PKGS[@]}" -gt 0 ]; then
      if [ "$(id -u)" -eq 0 ]; then
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${MISSING_PKGS[@]}"
      else
        sudo apt-get update -qq
        sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${MISSING_PKGS[@]}"
      fi
    fi
  fi

  # 下载 Linux x64 版 sherpa-onnx v1.13.8 预编译共享库（仅运行时库，不含任何模型）
  if [ "$(uname -m)" = "x86_64" ]; then
    SHERPA_VER="1.13.8"
    SHERPA_ROOT="${HOME}/.local/share/sherpa-onnx"
    SHERPA_DIR="${SHERPA_ROOT}/sherpa-onnx-v${SHERPA_VER}-linux-x64-shared"
    SHERPA_URL="https://github.com/k2-fsa/sherpa-onnx/releases/download/v${SHERPA_VER}/sherpa-onnx-v${SHERPA_VER}-linux-x64-shared-lib.tar.bz2"
    if [ ! -f "${SHERPA_DIR}/lib/libsherpa-onnx-c-api.so" ]; then
      mkdir -p "$SHERPA_ROOT"
      tmp_tar="$(mktemp "${SHERPA_ROOT}/sherpa-onnx.XXXXXX.tar.bz2")"
      trap 'rm -f "$tmp_tar"' EXIT
      curl -fsSL -o "$tmp_tar" "$SHERPA_URL"
      tar -xjf "$tmp_tar" -C "$SHERPA_ROOT"
      rm -f "$tmp_tar"
      trap - EXIT
      if [ -d "${SHERPA_ROOT}/sherpa-onnx-v${SHERPA_VER}-linux-x64-shared-lib" ] && [ ! -d "$SHERPA_DIR" ]; then
        mv "${SHERPA_ROOT}/sherpa-onnx-v${SHERPA_VER}-linux-x64-shared-lib" "$SHERPA_DIR"
      fi
    fi

    # 幂等写入 ~/.bashrc，覆盖 .cargo/config.toml 中默认的 Windows 路径（未设 force = true）
    EXPORT_SHERPA="export SHERPA_ONNX_LIB_DIR=\"${SHERPA_DIR}/lib\""
    EXPORT_LD="export LD_LIBRARY_PATH=\"${SHERPA_DIR}/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}\""
    grep -qxF "$EXPORT_SHERPA" "$HOME/.bashrc" || echo "$EXPORT_SHERPA" >> "$HOME/.bashrc"
    grep -qxF "$EXPORT_LD" "$HOME/.bashrc" || echo "$EXPORT_LD" >> "$HOME/.bashrc"
  fi

  # 预拉取 OpenNMT/CTranslate2 v4.6.0 源码及子模块，避免 ctranslate2-sys 构建期 ureq+webpki-roots
  # 在部分代理/自定义 CA 环境下校验证书失败；同时兼容 Cargo 1.100+ 的 target/debug/build/ 目录层级
  CT2_VER="4.6.0"
  CT2_DIR="${REPO_ROOT}/target/debug/build/CTranslate2-${CT2_VER}"
  if [ ! -f "${CT2_DIR}/submodules_downloaded" ]; then
    rm -rf "$CT2_DIR"
    mkdir -p "$(dirname "$CT2_DIR")"
    git clone --branch "v${CT2_VER}" --depth 1 https://github.com/OpenNMT/CTranslate2.git "$CT2_DIR"
    git -C "$CT2_DIR" submodule update --init --recursive --depth 1
    touch "${CT2_DIR}/submodules_downloaded"
  fi
  mkdir -p "${REPO_ROOT}/target/debug"
  if [ ! -e "${REPO_ROOT}/target/debug/CTranslate2-${CT2_VER}" ] || [ -L "${REPO_ROOT}/target/debug/CTranslate2-${CT2_VER}" ]; then
    ln -sfn "build/CTranslate2-${CT2_VER}" "${REPO_ROOT}/target/debug/CTranslate2-${CT2_VER}"
  fi
fi

# 3. 安装前端 ui/ 依赖（按 package-lock.json 校验和保持幂等）
if [ -f "$REPO_ROOT/ui/package-lock.json" ] && command -v npm >/dev/null 2>&1; then
  LOCK_SHA=""
  if command -v sha256sum >/dev/null 2>&1; then
    LOCK_SHA="$(sha256sum "$REPO_ROOT/ui/package-lock.json" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    LOCK_SHA="$(shasum -a 256 "$REPO_ROOT/ui/package-lock.json" | awk '{print $1}')"
  fi
  STAMP="$REPO_ROOT/ui/node_modules/.flashasr-lock-sha"
  if [ -z "$LOCK_SHA" ] || [ ! -d "$REPO_ROOT/ui/node_modules" ] || [ ! -f "$STAMP" ] || [ "$(cat "$STAMP")" != "$LOCK_SHA" ]; then
    (cd "$REPO_ROOT/ui" && npm ci --no-audit --no-fund)
    if [ -n "$LOCK_SHA" ]; then
      echo "$LOCK_SHA" > "$STAMP"
    fi
  fi
fi

echo "flashasr environment setup complete (no models downloaded)."
