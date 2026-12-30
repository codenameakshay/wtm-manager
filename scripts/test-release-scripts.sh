#!/usr/bin/env bash
#
# Tests check-downloads.sh, notarize-mac.sh, release-notes.sh and (on macOS)
# bundle-mac.sh. Apple's signing tools are replaced by stand-ins, so this needs
# no certificate, no network and no Mac.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail() {
	echo "FAIL: $1" >&2
	cat "$work/out" >&2
	exit 1
}
# expect <0|1> <text> <what> <command...>: checks the exit code and the output.
expect() {
	local code=0 want=$1 text=$2 what=$3
	shift 3
	"$@" >"$work/out" 2>&1 || code=$?
	[ "$code" -eq "$want" ] || fail "$what: exit $code, want $want"
	grep -qF -- "$text" "$work/out" || fail "$what: no \"$text\" in the output"
	echo "ok: $what"
}

# --- check-downloads.sh ------------------------------------------------------

mkdir -p "$work/repo/scripts" "$work/repo/docs" "$work/repo/skills"
cp "$here/check-downloads.sh" "$work/repo/scripts/"
cat >"$work/repo/README.md" <<'EOF'
Get [the app](https://example.com/latest/download/WTM-macOS.zip) or
`wtm-gui-<version>-x86_64-windows.zip`. `WTM-linux-<arch>.deb` is a pattern.
EOF
echo '<a href="https://example.com/latest/download/wtm-installer.sh">' >"$work/repo/docs/index.html"
check() { printf '%s\n' "$@" | bash "$work/repo/scripts/check-downloads.sh"; }

all=(WTM-macOS.zip WTM-macOS.zip.sha256 wtm-installer.sh
	wtm-gui-1.2.3-x86_64-windows.zip wtm-gui-1.2.3-x86_64-windows.zip.sha256)
expect 0 "ok       wtm-installer.sh" "a complete release passes" check "${all[@]}"
expect 1 "MISSING  wtm-installer.sh" "a missing website file fails" check "${all[@]/wtm-installer.sh/x}"
expect 1 "MISSING  wtm-gui-1.2.3-x86_64-windows.zip.sha256" "a missing checksum fails" check "${all[@]:0:4}"
expect 1 "MISSING  wtm-gui-1.2.3-x86_64-windows.zip.sha256" "a checksum for another version does not count" \
	check "${all[@]/wtm-gui-1.2.3-x86_64-windows.zip.sha256/wtm-gui-0.9.0-x86_64-windows.zip.sha256}"
expect 1 "MISSING  wtm-gui-<version>-x86_64-windows.zip" "a missing Windows app fails" check "${all[@]:0:3}"
expect 1 "MISSING  WTM-macOS.zip" "a similar name does not count" check "${all[@]/#WTM-macOS.zip/WTM-macOSxzip}"

mkdir -p "$work/empty/scripts" "$work/empty/docs" "$work/empty/skills"
cp "$here/check-downloads.sh" "$work/empty/scripts/"
echo "no downloads here" >"$work/empty/README.md"
check_empty() { printf '%s\n' WTM-macOS.zip | bash "$work/empty/scripts/check-downloads.sh"; }
expect 1 "found no downloads in the docs" "docs with no downloads print an error" check_empty

# --- notarize-mac.sh ---------------------------------------------------------

mkdir "$work/bin" "$work/notary-tmp"
cat >"$work/bin/stub" <<'EOF'
#!/usr/bin/env bash
name="$(basename "$0")"
echo "$name $*" >>"$CALLS"
case "$name $*" in
"security list-keychains -d user")
	if [ "${FAIL_LIST:-0}" -eq 1 ]; then
		echo "security: keychain list failed" >&2
		exit 1
	fi
	printf '%s' "${KEYCHAIN_LIST-    \"/Users/a b/login.keychain-db\"$'\n'}"
	;;
"security list-keychains -d user -s"*)
	if [ "${FAIL_RESTORE:-0}" -eq 1 ]; then
		case "$*" in
		*signing.keychain-db*) ;;
		*) exit 1 ;;
		esac
	fi
	;;
"security find-identity"*) echo "  1) ABC123 \"$IDENTITY\"" ;;
"xcrun notarytool submit"*)
	if [ -n "${SUBMIT_OUT:-}" ]; then
		printf '%s\n' "$SUBMIT_OUT"
	else
		echo "{\"id\":\"42\",\"status\":\"$STATUS\"}"
	fi
	;;
"plutil -extract "*)
	val="$(jq -er ".$2" 2>/dev/null)" || exit 1
	printf '%s\n' "$val"
	;;
"uuidgen "*) echo password ;;
esac
EOF
chmod +x "$work/bin/stub"
for tool in security codesign xcrun plutil ditto spctl uuidgen; do ln -s stub "$work/bin/$tool"; done
export CALLS="$work/calls" IDENTITY="Developer ID Application: Test (T)" STATUS=Accepted
notarize() {
	: >"$CALLS"
	env PATH="$work/bin:$PATH" TMPDIR="$work/notary-tmp" "$@" bash "$here/notarize-mac.sh" WTM.app
}
assert_notary_tmp_clean() {
	[ -z "$(ls -A "$work/notary-tmp")" ] || {
		ls -la "$work/notary-tmp" >"$work/out"
		fail "$1: temporary secret files were left behind"
	}
}
secrets=(MACOS_CERTIFICATE_P12=Y2VydA== MACOS_CERTIFICATE_PASSWORD=p NOTARY_KEY_P8=k NOTARY_KEY_ID=i NOTARY_ISSUER_ID=u)

expect 0 "keeps its ad-hoc signature" "no secrets: nothing happens" notarize
[ ! -s "$CALLS" ] || fail "no secrets, but Apple's tools ran"
expect 1 "missing: NOTARY_ISSUER_ID" "a missing secret fails" notarize "${secrets[@]:0:4}"
expect 0 "Accepted" "all secrets: signed and notarized" notarize "${secrets[@]}"
assert_notary_tmp_clean "all secrets"
cp "$CALLS" "$work/out"
grep -q "codesign --force --deep --options runtime --timestamp .*--sign ABC123 WTM.app" "$CALLS" || fail "not signed for notarization"
grep -q "xcrun stapler staple WTM.app" "$CALLS" || fail "the ticket was not stapled"
grep -qF "security list-keychains -d user -s /Users/a b/login.keychain-db" "$CALLS" || fail "the keychain list was not restored"
expect 1 "Apple did not accept the app" "a rejected app fails" notarize "${secrets[@]}" STATUS=Invalid
assert_notary_tmp_clean "rejected app"
expect 1 "holds no valid" "the wrong certificate type fails" notarize "${secrets[@]}" IDENTITY="Apple Development: Test"
assert_notary_tmp_clean "wrong cert"

expect 0 "Accepted" "empty keychain list works" notarize "${secrets[@]}" KEYCHAIN_LIST=""
assert_notary_tmp_clean "empty keychain list"
cp "$CALLS" "$work/out"
grep -qxF "security list-keychains -d user -s" "$CALLS" || fail "empty keychain list was not restored cleanly"

expect 1 "Apple did not accept the app" "secrets are deleted even if restoring keychains fails" \
	notarize "${secrets[@]}" STATUS=Invalid FAIL_RESTORE=1
assert_notary_tmp_clean "restore failure"

expect 1 "keychain list failed" "failing to read keychains aborts without overwriting the list" \
	notarize "${secrets[@]}" FAIL_LIST=1
assert_notary_tmp_clean "list-keychains failure"
cp "$CALLS" "$work/out"
if grep -q "security list-keychains -d user -s" "$CALLS"; then
	fail "keychain list was modified after security list-keychains failed"
fi

expect 1 "Apple did not accept the app" "malformed notarytool output fails cleanly" \
	notarize "${secrets[@]}" SUBMIT_OUT="{}"
assert_notary_tmp_clean "malformed notarytool output"
cp "$CALLS" "$work/out"
if grep -q "xcrun notarytool log" "$CALLS"; then
	fail "notarytool log ran without a submission id"
fi

# --- release-notes.sh --------------------------------------------------------

expect 0 "Signed and notarized by Apple." "release-notes.sh true" bash "$here/release-notes.sh" true
expect 0 "Not notarized by Apple" "release-notes.sh false" bash "$here/release-notes.sh" false
expect 1 "usage: release-notes.sh true|false" "release-notes.sh rejects invalid input" bash "$here/release-notes.sh" yes

# --- bundle-mac.sh (macOS only) ----------------------------------------------

if [ "$(uname -s)" = Darwin ] && command -v clang >/dev/null 2>&1; then
	mkdir -p "$work/mac-bin" "$work/mac-target/release" \
		"$work/mac-target/aarch64-apple-darwin/release" \
		"$work/mac-target/x86_64-apple-darwin/release"
	printf '#!/bin/sh\nexit 1\n' >"$work/mac-bin/actool"
	chmod +x "$work/mac-bin/actool"
	printf 'int main(void) { return 0; }\n' >"$work/main.c"
	clang -arch arm64 "$work/main.c" -o "$work/mac-target/aarch64-apple-darwin/release/wtm-gui"
	clang -arch x86_64 "$work/main.c" -o "$work/mac-target/x86_64-apple-darwin/release/wtm-gui"
	cp "$work/mac-target/aarch64-apple-darwin/release/wtm-gui" "$work/mac-target/release/wtm-gui"

	bundle_mac() {
		env PATH="$work/mac-bin:$PATH" CARGO_TARGET_DIR="$work/mac-target" bash "$here/bundle-mac.sh" "$@"
	}
	expect 0 "built $work/out-single/WTM.app" "bundle-mac.sh single-arch --skip-build" \
		bundle_mac --skip-build --output "$work/out-single"
	lipo -info "$work/out-single/WTM.app/Contents/MacOS/wtm-gui" >"$work/out" 2>&1
	grep -q "Non-fat file" "$work/out" || fail "default bundle-mac.sh should keep a non-fat binary"
	echo "ok: default bundle-mac.sh keeps a non-fat binary"

	expect 0 "built $work/out-univ/WTM.app" "bundle-mac.sh --universal --skip-build" \
		bundle_mac --universal --skip-build --output "$work/out-univ"
	lipo -info "$work/out-univ/WTM.app/Contents/MacOS/wtm-gui" >"$work/out" 2>&1
	grep -q "x86_64 arm64" "$work/out" || fail "--universal bundle-mac.sh did not produce both architectures"
	echo "ok: --universal bundle-mac.sh produces x86_64 and arm64"
fi
