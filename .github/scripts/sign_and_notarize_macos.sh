#!/usr/bin/env bash
set -euo pipefail

DEVELOPER_ID_G2_CA_URL="https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer"
DEVELOPER_ID_G2_CA_SHA256="f16cd3c54c7f83cea4bf1a3e6a0819c8aaa8e4a1528fd144715f350643d2df3a"

TMP_DIR=""
KEYCHAIN_PATH=""

main() {
  [ $# -eq 1 ] || { echo "Usage: $0 <binary>" >&2; exit 1; }
  sign_and_notarize "$1"
}

sign_and_notarize() {
  local binary="$1"
  [ -f "$binary" ] || { echo "Binary not found: $binary" >&2; exit 1; }

  require_env APPLE_CERTIFICATE_BASE64
  require_env APPLE_CERTIFICATE_PASSWORD
  require_env APPLE_API_KEY_BASE64
  require_env APPLE_API_KEY_ID
  require_env APPLE_API_ISSUER_ID

  TMP_DIR="$(mktemp -d "${RUNNER_TEMP:-/tmp}/dprint-macos-sign.XXXXXX")"
  KEYCHAIN_PATH="$TMP_DIR/dprint-signing.keychain-db"
  trap cleanup EXIT

  local cert_path="$TMP_DIR/developer_id.p12"
  local ca_path="$TMP_DIR/DeveloperIDG2CA.cer"
  local api_key_path="$TMP_DIR/AuthKey.p8"
  local notarize_zip="$TMP_DIR/notarize.zip"
  local keychain_password
  keychain_password="$(openssl rand -base64 32)"

  printf '%s' "$APPLE_CERTIFICATE_BASE64" | tr -d '\r\n' | base64 -d > "$cert_path"
  printf '%s' "$APPLE_API_KEY_BASE64" | tr -d '\r\n' | base64 -d > "$api_key_path"

  # GitHub macOS runners can omit the G2 Developer ID intermediate CA, which
  # prevents codesign from building a trusted chain for Developer ID certs
  curl -fsSL --retry 3 "$DEVELOPER_ID_G2_CA_URL" -o "$ca_path"
  local actual_ca_sha256
  actual_ca_sha256="$(shasum -a 256 "$ca_path" | awk '{print $1}')"
  if [ "$actual_ca_sha256" != "$DEVELOPER_ID_G2_CA_SHA256" ]; then
    echo "Unexpected DeveloperIDG2CA.cer SHA-256: $actual_ca_sha256" >&2
    exit 1
  fi

  security create-keychain -p "$keychain_password" "$KEYCHAIN_PATH"
  security set-keychain-settings -lut 21600 "$KEYCHAIN_PATH"
  security unlock-keychain -p "$keychain_password" "$KEYCHAIN_PATH"

  echo "Importing Developer ID certificate into temporary keychain..."
  security import "$cert_path" \
    -P "$APPLE_CERTIFICATE_PASSWORD" \
    -A -t cert -f pkcs12 \
    -k "$KEYCHAIN_PATH"

  # SecPKCS12Import may already add DeveloperIDG2CA.cer to the temporary
  # keychain if the system trust store already has it; ignore only duplicates
  local ca_import_out
  if ! ca_import_out="$(security import "$ca_path" -k "$KEYCHAIN_PATH" 2>&1)"; then
    if [[ "$ca_import_out" != *"already exists in the keychain"* ]]; then
      echo "$ca_import_out" >&2
      exit 1
    fi
  fi
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" "$KEYCHAIN_PATH" >/dev/null

  local existing_keychains=()
  local line
  while IFS= read -r line; do
    line="${line#"${line%%[![:space:]]*}"}"
    line="${line%\"}"
    line="${line#\"}"
    [ -n "$line" ] && existing_keychains+=("$line")
  done < <(security list-keychains -d user)
  security list-keychains -d user -s "$KEYCHAIN_PATH" ${existing_keychains[@]+"${existing_keychains[@]}"}

  local identity_line signing_identity
  identity_line="$(security find-identity -v -p codesigning "$KEYCHAIN_PATH" | grep 'Developer ID Application:' | head -n 1 || true)"
  if [ -z "$identity_line" ]; then
    echo "No valid 'Developer ID Application' identity found in temporary keychain." >&2
    security find-identity -v -p codesigning "$KEYCHAIN_PATH" >&2 || true
    exit 1
  fi
  echo "Using signing identity: $identity_line"
  signing_identity="$(printf '%s\n' "$identity_line" | awk '{print $2}')"

  codesign --force --options runtime --timestamp \
    --keychain "$KEYCHAIN_PATH" \
    --sign "$signing_identity" \
    --verbose=2 \
    "$binary"

  codesign --verify --strict --verbose=2 "$binary"
  codesign --display --verbose=2 "$binary"

  zip -j "$notarize_zip" "$binary"

  echo "Submitting $notarize_zip for Apple notarization..."
  local api_key_id api_issuer_id
  api_key_id="$(printf '%s' "$APPLE_API_KEY_ID" | tr -d '[:space:]')"
  api_issuer_id="$(printf '%s' "$APPLE_API_ISSUER_ID" | tr -d '[:space:]')"

  local notary_output notary_status notary_id
  notary_output="$(xcrun notarytool submit "$notarize_zip" \
    --key "$api_key_path" \
    --key-id "$api_key_id" \
    --issuer "$api_issuer_id" \
    --wait \
    --output-format json)"
  echo "$notary_output"

  # notarytool exits 0 even when Apple rejects the submission as Invalid
  notary_status="$(printf '%s' "$notary_output" | jq -r '.status // empty')"
  notary_id="$(printf '%s' "$notary_output" | jq -r '.id // empty')"
  if [ "$notary_status" != "Accepted" ]; then
    echo "::error::macOS notarization failed with status '${notary_status:-unknown}' (id: ${notary_id:-unknown})" >&2
    if [ -n "$notary_id" ]; then
      xcrun notarytool log "$notary_id" \
        --key "$api_key_path" \
        --key-id "$api_key_id" \
        --issuer "$api_issuer_id" || true
    fi
    exit 1
  fi
}

require_env() {
  local name="$1"
  if [ -z "${!name:-}" ]; then
    echo "::error::Missing required environment variable: $name" >&2
    exit 1
  fi
}

cleanup() {
  if [ -n "$KEYCHAIN_PATH" ]; then
    security delete-keychain "$KEYCHAIN_PATH" 2>/dev/null || true
  fi
  if [ -n "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}

main "$@"
