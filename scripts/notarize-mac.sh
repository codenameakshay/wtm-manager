#!/usr/bin/env bash
#
# notarize-mac.sh <WTM.app>: sign the bundle with a Developer ID, have Apple
# notarize it, and staple the ticket to it.
#
# Reads the credentials from the environment. scripts/README.md says where each
# one comes from. When none is set, the bundle keeps its ad-hoc signature and
# the script succeeds. When only some are set, it fails: a release must not
# claim to be notarized and then ship an unsigned app.
set -euo pipefail

app="${1:?usage: notarize-mac.sh <path to WTM.app>}"

missing=()
present=0
for name in MACOS_CERTIFICATE_P12 MACOS_CERTIFICATE_PASSWORD NOTARY_KEY_P8 NOTARY_KEY_ID NOTARY_ISSUER_ID; do
	if [ -n "${!name:-}" ]; then
		present=$((present + 1))
	else
		missing+=("$name")
	fi
done
if [ "$present" -eq 0 ]; then
	echo "==> no signing secrets set; $app keeps its ad-hoc signature"
	exit 0
fi
if [ "${#missing[@]}" -gt 0 ]; then
	echo "error: these signing secrets are missing: ${missing[*]}" >&2
	echo "       set all five, or none to ship an ad-hoc signed app" >&2
	exit 1
fi

work="$(mktemp -d)"
keychain="$work/signing.keychain-db"
keychains=()
keychains_modified=false
cleanup() {
	if [ "$keychains_modified" = true ]; then
		security list-keychains -d user -s ${keychains[@]+"${keychains[@]}"} || true
	fi
	security delete-keychain "$keychain" 2>/dev/null || true
	rm -rf "$work"
}
trap cleanup EXIT

existing_keychains="$(security list-keychains -d user)"
while IFS= read -r line; do
	case "$line" in
	*\"*\"*)
		line="${line#*\"}"
		keychains+=("${line%\"*}")
		;;
	esac
done <<<"$existing_keychains"

echo "==> importing the certificate into a temporary keychain"
keychain_password="$(uuidgen)"
base64 --decode <<<"$MACOS_CERTIFICATE_P12" >"$work/certificate.p12"
printf '%s\n' "$NOTARY_KEY_P8" >"$work/notary.p8"
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$work/certificate.p12" -k "$keychain" -P "$MACOS_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple: -s -k "$keychain_password" "$keychain" >/dev/null
keychains_modified=true
security list-keychains -d user -s "$keychain" ${keychains[@]+"${keychains[@]}"}

identity="$(security find-identity -v -p codesigning "$keychain" | awk '/Developer ID Application/ { print $2; exit }')"
if [ -z "$identity" ]; then
	echo "error: MACOS_CERTIFICATE_P12 holds no valid \"Developer ID Application\" certificate" >&2
	exit 1
fi

echo "==> signing $app"
codesign --force --deep --options runtime --timestamp --keychain "$keychain" --sign "$identity" "$app"
codesign --verify --deep --strict "$app"

echo "==> waiting for Apple to notarize it (usually a few minutes)"
ditto -c -k --keepParent "$app" "$work/app.zip"
credentials=(--key "$work/notary.p8" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID")
# notarytool can exit 0 for a rejected app, so read the status.
result="$(xcrun notarytool submit "$work/app.zip" "${credentials[@]}" --wait --timeout 30m --output-format json)"
echo "$result"
status="$(plutil -extract status raw -o - - <<<"$result" 2>/dev/null || true)"
if [ "$status" != Accepted ]; then
	submission_id="$(plutil -extract id raw -o - - <<<"$result" 2>/dev/null || true)"
	if [ -n "$submission_id" ]; then
		xcrun notarytool log "$submission_id" "${credentials[@]}" >&2 || true
	fi
	echo "error: Apple did not accept the app" >&2
	exit 1
fi

xcrun stapler staple "$app"
spctl --assess --type execute --verbose=2 "$app"
