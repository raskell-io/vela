#!/usr/bin/env bash
set -euo pipefail

# Vela installer — downloads the latest release binary for your platform.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/raskell-io/vela/main/install.sh | bash
#
#   # Or specify a version and install directory:
#   curl -fsSL https://raw.githubusercontent.com/raskell-io/vela/main/install.sh | bash -s -- --version v0.1.0 --to /usr/local/bin
#
# The binary is checked against the release's checksums.txt and, when cosign is installed, against its Sigstore
# signature from the release workflow. VELA_REQUIRE_SIGNATURE=1 makes the signature check mandatory.

REPO="raskell-io/vela"
INSTALL_DIR="/usr/local/bin"
VERSION=""
TMPFILE=""
SIGNER_IDENTITY_REGEXP="^https://github\\.com/${REPO}/\\.github/workflows/release\\.yml@refs/tags/"
SIGNER_ISSUER="https://token.actions.githubusercontent.com"

while [[ $# -gt 0 ]]; do
    case $1 in
        --version) VERSION="$2"; shift 2 ;;
        --to)      INSTALL_DIR="$2"; shift 2 ;;
        -h|--help)
            echo "Usage: install.sh [--version VERSION] [--to INSTALL_DIR]"
            echo ""
            echo "Options:"
            echo "  --version VERSION   Install a specific version (e.g. v0.1.0)"
            echo "  --to DIR            Install directory (default: /usr/local/bin)"
            exit 0
            ;;
        *) echo "Unknown option: $1"; exit 1 ;;
    esac
done

detect_platform() {
    local os arch

    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux)  os="linux" ;;
        Darwin) os="darwin" ;;
        *)      echo "Unsupported OS: $os"; exit 1 ;;
    esac

    case "$arch" in
        x86_64|amd64)  arch="amd64" ;;
        aarch64|arm64) arch="arm64" ;;
        *)             echo "Unsupported architecture: $arch"; exit 1 ;;
    esac

    echo "vela-${os}-${arch}"
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

# Compare the download with the release's checksums.txt. This catches a broken download; it does not show who
# published the file, because whoever can replace a release asset can replace checksums.txt too.
verify_checksum() {
    local file="$1" artifact="$2" base="$3" sums expected actual
    sums="$(curl -fsSL "${base}/checksums.txt" 2>/dev/null || true)"
    expected="$(printf '%s\n' "$sums" | awk -v a="$artifact" '$2 == a {print $1}')"
    if [[ -z "$expected" ]]; then
        echo "Warning: no checksum for ${artifact} in checksums.txt, skipping the checksum check"
        return 0
    fi
    actual="$(sha256_of "$file")"
    if [[ -z "$actual" ]]; then
        echo "Warning: no sha256sum or shasum found, skipping the checksum check"
        return 0
    fi
    if [[ "$expected" != "$actual" ]]; then
        echo "Error: checksum mismatch for ${artifact}."
        exit 1
    fi
    echo "Checksum OK"
}

# Check the Sigstore signature that the release workflow attaches to each binary (from v0.6.1 on). A valid signature
# shows the binary was built and signed by .github/workflows/release.yml in this repository at a release tag.
verify_signature() {
    local file="$1" url="$2"
    if ! command -v cosign >/dev/null 2>&1; then
        if [[ "${VELA_REQUIRE_SIGNATURE:-0}" == "1" ]]; then
            echo "Error: cosign is required to verify the signature (VELA_REQUIRE_SIGNATURE=1) but was not found."
            exit 1
        fi
        echo "cosign not found; skipping the signature check (install cosign to verify releases)"
        return 0
    fi
    if ! curl -fsSL -o "${file}.bundle" "${url}.bundle" 2>/dev/null; then
        rm -f "${file}.bundle"
        if [[ "${VELA_REQUIRE_SIGNATURE:-0}" == "1" ]]; then
            echo "Error: no signature bundle for this release (VELA_REQUIRE_SIGNATURE=1)."
            exit 1
        fi
        echo "Warning: this release has no signature bundle (releases before signing began), skipping"
        return 0
    fi
    if ! cosign verify-blob --bundle "${file}.bundle" \
        --certificate-identity-regexp "$SIGNER_IDENTITY_REGEXP" \
        --certificate-oidc-issuer "$SIGNER_ISSUER" \
        "$file" >/dev/null 2>&1; then
        rm -f "${file}.bundle"
        echo "Error: signature verification failed. The binary was not signed by the ${REPO} release workflow."
        exit 1
    fi
    rm -f "${file}.bundle"
    echo "Signature OK (signed by the ${REPO} release workflow)"
}

get_latest_version() {
    curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
        | grep '"tag_name"' \
        | sed -E 's/.*"([^"]+)".*/\1/'
}

main() {
    local artifact version url

    artifact="$(detect_platform)"
    echo "Platform: ${artifact}"

    if [[ -z "$VERSION" ]]; then
        echo "Fetching latest version..."
        version="$(get_latest_version)"
    else
        version="$VERSION"
    fi

    if [[ -z "$version" ]]; then
        echo "Error: could not determine latest version."
        echo "Check https://github.com/${REPO}/releases"
        exit 1
    fi

    echo "Version:  ${version}"

    url="https://github.com/${REPO}/releases/download/${version}/${artifact}"
    echo "Downloading ${url}..."

    TMPFILE="$(mktemp)"
    trap 'rm -f "$TMPFILE" "$TMPFILE.bundle"' EXIT

    if ! curl -fSL --progress-bar -o "$TMPFILE" "$url"; then
        echo ""
        echo "Error: download failed."
        echo "Check that the release exists: https://github.com/${REPO}/releases/tag/${version}"
        exit 1
    fi

    verify_checksum "$TMPFILE" "$artifact" "https://github.com/${REPO}/releases/download/${version}"
    verify_signature "$TMPFILE" "$url"

    chmod +x "$TMPFILE"

    if [[ -w "$INSTALL_DIR" ]]; then
        mv "$TMPFILE" "${INSTALL_DIR}/vela"
    else
        echo "Installing to ${INSTALL_DIR} (requires sudo)..."
        sudo mv "$TMPFILE" "${INSTALL_DIR}/vela"
    fi

    echo ""
    echo "Installed vela ${version} to ${INSTALL_DIR}/vela"
    echo ""
    echo "  Server:  vela serve"
    echo "  Client:  vela init && vela deploy"
    echo ""
}

main
