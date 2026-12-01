#!/bin/sh
# One-line AgentGenome installer for macOS (Apple Silicon & Intel) and Linux (x86_64).
# Downloads the prebuilt release binary, verifies SHA256, installs to ~/.local/bin,
# and registers `/agentgenome` into your detected AI CLIs (Claude Code, Qoder, Codex, Pi).

set -eu

REPO="GinkoAstra/AgentGenome"
INSTALL_DIR="${AGENTGENOME_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${AGENTGENOME_VERSION:-latest}"

say() { printf 'agentgenome-install: %s\n' "$*"; }
err() { printf 'agentgenome-install: error: %s\n' "$*" >&2; exit 1; }

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "required command '$1' not found"
}

need_cmd curl
need_cmd tar
need_cmd uname

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"

case "$OS_RAW" in
  Linux)  OS="linux" ;;
  Darwin) OS="macos" ;;
  *)      err "unsupported operating system: $OS_RAW (supported: Linux, macOS)" ;;
esac

case "$ARCH_RAW" in
  x86_64|amd64)  ARCH="x86_64" ;;
  arm64|aarch64) ARCH="arm64" ;;
  *)             err "unsupported CPU architecture: $ARCH_RAW" ;;
esac

if [ "$OS" = "linux" ] && [ "$ARCH" != "x86_64" ]; then
  err "prebuilt Linux binary currently targets x86_64 (build from source with cargo for $ARCH)"
fi

ARCHIVE="agentgenome-${OS}-${ARCH}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMP_DIR="$(mktemp -d 2>/dev/null || mktemp -d -t agentgenome)"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

say "downloading ${ARCHIVE} (${VERSION})..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}" || \
  err "failed to download ${BASE_URL}/${ARCHIVE} (check GitHub Releases)"
curl -fsSL "${BASE_URL}/SHA256SUMS" -o "${TMP_DIR}/SHA256SUMS" || \
  err "failed to download ${BASE_URL}/SHA256SUMS"

EXPECTED_HASH="$(awk -v f="$ARCHIVE" '$2 == f || $2 == "*"f { print $1; exit }' "${TMP_DIR}/SHA256SUMS")"
[ -n "$EXPECTED_HASH" ] || err "entry for ${ARCHIVE} missing from SHA256SUMS"

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL_HASH="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{ print $1 }')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL_HASH="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{ print $1 }')"
else
  err "neither sha256sum nor shasum found to verify download integrity"
fi

[ "$EXPECTED_HASH" = "$ACTUAL_HASH" ] || \
  err "SHA256 mismatch for ${ARCHIVE} (expected ${EXPECTED_HASH}, got ${ACTUAL_HASH})"

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"
mkdir -p "$INSTALL_DIR"
cp "${TMP_DIR}/agentgenome" "${INSTALL_DIR}/agentgenome"
chmod +x "${INSTALL_DIR}/agentgenome"

say "installed binary to ${INSTALL_DIR}/agentgenome"
"${INSTALL_DIR}/agentgenome" install "$@"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    printf '\nNote: add %s to your PATH if you also want to invoke `agentgenome` directly:\n' "$INSTALL_DIR"
    printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
    ;;
esac
