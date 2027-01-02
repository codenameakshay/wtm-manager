#!/usr/bin/env bash
#
# release-notes.sh <notarized: true|false>: prints the desktop app's part of
# the release text. release-notes.yml appends it to every release.
set -euo pipefail

case "${1:-}" in
true)
	macos='Signed and notarized by Apple.'
	;;
false)
	# shellcheck disable=SC2016 # the backticks are Markdown
	macos='Not notarized by Apple, so macOS blocks the first launch. Open `WTM.app` once and click **Done**. Then open **System Settings**, select **Privacy & Security**, scroll down to **Security**, and click **Open Anyway**. You do this once for each version you install.'
	;;
*)
	echo "usage: release-notes.sh true|false" >&2
	exit 1
	;;
esac

cat <<EOF

---
<!-- wtm-app-notes -->
## Desktop app

- **macOS** (\`WTM-macOS.zip\`, Apple silicon with macOS 14 or later, Intel with macOS 12 or later). $macos
- **Linux** (\`WTM-linux-x86_64\` and \`WTM-linux-aarch64\`, \`.deb\` or \`.tar.xz\`). Needs glibc 2.35 or later: Ubuntu 22.04, Debian 12, Fedora 36, or newer. On an older system, use the terminal tool. The packages are not signed. The app is built and tested in CI, but the maintainer has not run it on a Linux desktop.
- **Windows** (\`wtm-gui-<version>-x86_64-windows.zip\`). Extract it and run \`install.ps1\`. The app is not code-signed, so SmartScreen may warn. Click **More info**, then **Run anyway**.

Every download has a \`.sha256\` file next to it. To check one, run \`shasum -a 256 -c WTM-macOS.zip.sha256\` in the folder that holds both files.
EOF
