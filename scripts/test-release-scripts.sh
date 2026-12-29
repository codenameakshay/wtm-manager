#!/usr/bin/env bash
#
# Tests check-downloads.sh and notarize-mac.sh. Apple's tools are replaced by
# stand-ins, so this needs no certificate, no network and no Mac.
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
expect 1 "MISSING  wtm-gui-<version>-x86_64-windows.zip.sha256" "a missing checksum fails" check "${all[@]:0:4}"
expect 1 "MISSING  WTM-macOS.zip" "a similar name does not count" check "${all[@]/#WTM-macOS.zip/WTM-macOSxzip}"

# --- notarize-mac.sh ---------------------------------------------------------

mkdir "$work/bin"
cat >"$work/bin/stub" <<'EOF'
#!/usr/bin/env bash
name="$(basename "$0")"
echo "$name $*" >>"$CALLS"
case "$name $*" in
"security list-keychains -d user") echo '    "/Users/a b/login.keychain-db"' ;;
"security find-identity"*) echo "  1) ABC123 \"$IDENTITY\"" ;;
"xcrun notarytool submit"*) echo "{\"id\":\"42\",\"status\":\"$STATUS\"}" ;;
"plutil -extract "*) jq -r ".$2" ;;
"uuidgen "*) echo password ;;
esac
EOF
chmod +x "$work/bin/stub"
for tool in security codesign xcrun plutil ditto spctl uuidgen; do ln -s stub "$work/bin/$tool"; done
export CALLS="$work/calls" IDENTITY="Developer ID Application: Test (T)" STATUS=Accepted
notarize() { : >"$CALLS"; env PATH="$work/bin:$PATH" "$@" bash "$here/notarize-mac.sh" WTM.app; }
secrets=(MACOS_CERTIFICATE_P12=Y2VydA== MACOS_CERTIFICATE_PASSWORD=p NOTARY_KEY_P8=k NOTARY_KEY_ID=i NOTARY_ISSUER_ID=u)

expect 0 "keeps its ad-hoc signature" "no secrets: nothing happens" notarize
[ ! -s "$CALLS" ] || fail "no secrets, but Apple's tools ran"
expect 1 "missing: NOTARY_ISSUER_ID" "a missing secret fails" notarize "${secrets[@]:0:4}"
expect 0 "Accepted" "all secrets: signed and notarized" notarize "${secrets[@]}"
cp "$CALLS" "$work/out"
grep -q "codesign --force --deep --options runtime --timestamp .*--sign ABC123 WTM.app" "$CALLS" || fail "not signed for notarization"
grep -q "xcrun stapler staple WTM.app" "$CALLS" || fail "the ticket was not stapled"
grep -qF "security list-keychains -d user -s /Users/a b/login.keychain-db" "$CALLS" || fail "the keychain list was not restored"
expect 1 "Apple did not accept the app" "a rejected app fails" notarize "${secrets[@]}" STATUS=Invalid
expect 1 "holds no valid" "the wrong certificate type fails" notarize "${secrets[@]}" IDENTITY="Apple Development: Test"
