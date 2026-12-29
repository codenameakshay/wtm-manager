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

promised="$(
	cd "$root"
	find README.md docs skills -type f \( -name '*.md' -o -name '*.html' -o -name '*.js' -o -name '*.sh' -o -name '*.ps1' \) -exec cat {} + |
		{ grep -oE '\b(WTM|wtm)-([A-Za-z0-9_.-]|<version>)+\.(zip|deb|dmg|msi|tar\.xz|sh|ps1)\b' || true; } | sort -u
)"
if [ -z "$promised" ]; then
	echo "error: found no downloads in the docs, so there is nothing to check" >&2
	exit 1
fi

missing=0
need() {
	if grep -qxF -- "$1" <<<"$available"; then
		echo "ok       $1"
	else
		echo "MISSING  $1"
		missing=$((missing + 1))
	fi
}

while IFS= read -r name; do
	# `<version>` in a promised name stands for any version.
	pattern="$(sed -e 's/\./\\./g' -e 's/<version>/[0-9][0-9A-Za-z.-]*/' <<<"$name")"
	file="$(grep -xE -m1 -- "$pattern" <<<"$available" || true)"
	file="${file:-$name}"
	need "$file"
	case "$file" in
	*.sh | *.ps1) ;;
	*) need "$file.sha256" ;;
	esac
done <<<"$promised"

if [ "$missing" -gt 0 ]; then
	echo "error: $missing promised file(s) are not in the release" >&2
	exit 1
fi
