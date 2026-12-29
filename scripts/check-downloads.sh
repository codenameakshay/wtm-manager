#!/usr/bin/env bash
#
# check-downloads.sh: fail when a download that the docs offer is missing.
#
# Reads the names of the available files on stdin, one per line. Collects every
# download named in the README, the website, the docs and the agent skill, and
# reports the ones that are not on the list. Every app and CLI archive also
# needs a .sha256 file.
#
# Check the live release:
#   gh release view --json assets --jq '.assets[].name' | scripts/check-downloads.sh
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
available="$(cat)"

# `<version>` in a promised name matches any version.
promised="$(
	cd "$root"
	find README.md docs skills -type f \( -name '*.md' -o -name '*.html' -o -name '*.js' -o -name '*.sh' -o -name '*.ps1' \) \
		-exec awk '1' {} + |
		sed 's/<version>/__WTM_VERSION__/g' |
		LC_ALL=C tr -cs 'A-Za-z0-9_.-' '\n' |
		sed -e 's/\.*$//' -e 's/\.sha256$//' -e 's/__WTM_VERSION__/<version>/g' |
		{ grep -xE '(WTM|wtm)-([A-Za-z0-9_.-]|<version>)+\.(zip|deb|dmg|msi|tar\.xz|sh|ps1)' || [ "$?" -eq 1 ]; } |
		sort -u
)"
if [ -z "$promised" ]; then
	echo "error: found no downloads in the docs, so there is nothing to check" >&2
	exit 1
fi

missing=0
matches() {
	local pattern
	pattern="$(sed -e 's/\./\\./g' -e 's/<version>/[0-9][0-9A-Za-z.-]*/g' <<<"$1")"
	grep -xE -- "$pattern" <<<"$available"
}

while IFS= read -r name; do
	found="$(matches "$name" || true)"
	if [ -n "$found" ]; then
		echo "ok       $name"
	else
		echo "MISSING  $name"
		missing=$((missing + 1))
	fi
	case "$name" in
	*.sh | *.ps1) ;;
	*)
		if [ -n "$found" ]; then
			all_have_sha=true
			while IFS= read -r file; do
				if ! grep -qxF -- "$file.sha256" <<<"$available"; then
					all_have_sha=false
					break
				fi
			done <<<"$found"
			if [ "$all_have_sha" = true ]; then
				echo "ok       $name.sha256"
			else
				echo "MISSING  $name.sha256"
				missing=$((missing + 1))
			fi
		elif matches "$name.sha256" >/dev/null 2>&1; then
			echo "ok       $name.sha256"
		else
			echo "MISSING  $name.sha256"
			missing=$((missing + 1))
		fi
		;;
	esac
done <<<"$promised"

if [ "$missing" -gt 0 ]; then
	echo "error: $missing promised file(s) are not in the release" >&2
	exit 1
fi
