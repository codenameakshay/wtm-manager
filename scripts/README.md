# scripts/

## `bundle-mac.sh`

Builds `wtm-gui` and packages it into `WTM.app`, the macOS application bundle
that the `wtm` CLI looks for at `/Applications/WTM.app` and
`~/Applications/WTM.app` (see `src/commands/app.rs`). Run this whenever you
need a real `.app` to install, double-click, `open -a` by name, or hand to
someone else — a bare `cargo build -p wtm-gui` only produces a binary that
doesn't show up in the Dock, Spotlight, or `open -a`.

```
scripts/bundle-mac.sh --debug --open      # fast local loop while iterating
scripts/bundle-mac.sh                     # release build → target/bundle/WTM.app
scripts/bundle-mac.sh --universal         # Apple silicon (Coffee) and Intel (GPUI) in one app
scripts/bundle-mac.sh --sign "Developer ID Application: Jane Doe (TEAMID)"
```

See `scripts/bundle-mac.sh --help` for the full flag list (output directory,
skipping the cargo build, codesigning identity). macOS only — it uses
`sips`/`iconutil`/`actool`/`codesign`, none of which exist elsewhere.

The bundle it produces is ad-hoc signed by default, which is enough to launch
locally but is not notarized and will not pass Gatekeeper on another Mac. To
distribute it, sign and notarize it with `notarize-mac.sh` (see
[Sign and notarize the Mac app](#sign-and-notarize-the-mac-app)).

## `package-linux.sh`

Builds `wtm-gui` and packages it into a self-contained Linux tarball,
`wtm-gui-<version>-<arch>-linux.tar.xz`, laid out so it can be extracted
anywhere and installed with the `install.sh` bundled inside it:

```
wtm-gui-<version>-<arch>-linux/
  bin/wtm-gui
  share/applications/dev.wtm.app.desktop
  share/icons/hicolor/<size>x<size>/apps/dev.wtm.app.png   (16 through 512)
  install.sh          # copies the above into ~/.local or /usr/local and
                       # refreshes the desktop/icon caches
  README.md           # what this is, runtime deps, how to install
```

```
scripts/package-linux.sh --debug            # fast local loop
scripts/package-linux.sh                    # release build → the tarball above
scripts/package-linux.sh --skip-build       # reuse an existing target/<profile>/wtm-gui
```

See `scripts/package-linux.sh --help` for the full flag list. **This script
builds on Linux, not on this repo's usual macOS dev machine** — gpui's Linux
backend doesn't cross-compile from a Mac, so run it on a Linux box or inside
the `wtm-linux-build` container:

```
docker run --rm -v "$PWD":/src -w /src -v wtm-target:/src/target \
  wtm-linux-build scripts/package-linux.sh
```

`--skip-build` is the only way to invoke it on macOS, and only to assemble a
tarball from a binary that was already cross-built elsewhere (e.g. copied
out of that container); the script verifies the reused binary is actually an
ELF file before packaging it, precisely to catch a stray native macOS build
sitting in `target/` instead.

The `.desktop` file and hicolor icon set it packages live under
`crates/wtm-gui/resources/linux/`, generated once from
`assets/icon-src/wtm-icon-1024.png` via `sips -Z <size>` and committed as
real files (there is no Linux box in this repo's normal dev loop to
regenerate them from, unlike the mac bundle's icon step).

### `.deb` via cargo-deb

There is no wrapper script for the `.deb` — `crates/wtm-gui/Cargo.toml`'s
`[package.metadata.deb]` section carries everything `cargo-deb` needs, so
building one is just:

```
cargo install cargo-deb   # once
cargo deb -p wtm-gui      # → target/debian/wtm-gui_<version>-1_<arch>.deb
```

`depends` combines cargo-deb's `$auto` (which resolves the binary's directly
linked libraries — `libc6`, `libxcb1`, `libxkbcommon0`,
`libxkbcommon-x11-0`, `zlib1g` — to their Debian packages by running the
equivalent of `ldd` + `dpkg -S` against the built binary) with two
hand-added packages, `libvulkan1` and `libwayland-client0`, that `$auto`
cannot see: gpui's Linux backend `dlopen`s both at startup instead of
linking them, so they leave no trace in the ELF's dynamic section for
`$auto` to find, but the app cannot open a window without `libvulkan1` and
can't run under Wayland without `libwayland-client0`.

### Runtime dependencies (both artifacts)

`libc6`, `libgcc-s1`, `zlib1g`, `libxcb1`, `libxkbcommon0`,
`libxkbcommon-x11-0`, `libvulkan1`, `libwayland-client0` — see the tarball's
bundled `README.md` or the `.deb`'s `Depends` field for the full story.
These are all present on essentially any desktop Linux install; a minimal
server/container base image is the likeliest place to be missing
`libvulkan1` or `libwayland-client0` specifically.

**Neither artifact has been run on real Linux desktop hardware yet** — only
built, installed, and inspected inside the headless `wtm-linux-build`
container (`dpkg -i`, `dpkg -c`, `desktop-file-validate`, extracting the
tarball and running `install.sh`). Treat both as unverified beyond "the
files land in the right place" until someone runs the actual app on a
Linux desktop.

## `package-windows.ps1`

The Windows counterpart. It runs `cargo build --release -p wtm-gui --locked`
(unless `-SkipBuild`), checks that the exe is an x86_64 PE file, and writes
`wtm-gui-<version>-x86_64-windows.zip` plus a `.sha256` file to `-Output`
(default `target/package-windows`). The zip holds one folder with
`wtm-gui.exe`, `LICENSE-APACHE`, `LICENSE-MIT` and `install.ps1`.

```powershell
scripts\package-windows.ps1                 # release build -> target\package-windows\
scripts\package-windows.ps1 -Configuration debug -SkipBuild
```

Run it on Windows; it does not cross-compile. `install.ps1` comes from
`scripts/windows/install.ps1`. It copies `wtm-gui.exe` to
`%LOCALAPPDATA%\Programs\wtm`, where `wtm app` looks, and adds a Start menu
shortcut. Run it with `-Uninstall` to remove both. It needs no administrator
rights, and it works in Windows PowerShell 5.1 and PowerShell 7.

The release workflow runs this script on `windows-latest` and attaches the
zip and checksum to the GitHub Release. The build is not code-signed.

## `check-downloads.sh`

Compares the downloads that the README, the website, the docs and the agent
skill name with a list of files, and fails when one is missing or has no
`.sha256`. The release workflow runs it before it publishes. To check the
release that is live now:

```
gh release view --json assets --jq '.assets[].name' | scripts/check-downloads.sh
```

`test-release-scripts.sh` tests `check-downloads.sh`, `notarize-mac.sh`,
`release-notes.sh` and (on macOS) `bundle-mac.sh`. CI runs it.

## Releasing

`release.yml` builds the CLI and the app for every platform, checks that no
promised download is missing, and only then creates the tag and the GitHub
Release together. A failed build leaves neither behind. You start it by hand.
Pushing a tag does nothing.

1. On `main`, set the new version in `Cargo.toml`, `crates/wtm-gui/Cargo.toml`
   and `Cargo.lock`, and give `CHANGELOG.md` a section with that version.
2. Build everything without publishing, and wait until the run is green:

   ```
   gh workflow run release.yml --ref main -f tag=dry-run
   ```

3. Publish. The tag must match the version, with a `v` in front:

   ```
   gh workflow run release.yml --ref main -f tag=v0.13.0
   ```

The same form is on GitHub under **Actions**, **Release**, **Run workflow**.

If a job is cancelled after a few minutes and its page says that a
configuration "is not supported", GitHub has retired that runner image. Choose
a newer one in `dist-workspace.toml` (CLI) or `release-app.yml` (app). The
Linux builds use `ubuntu-22.04`, which GitHub removes on 17 April 2027. Jobs on
it also fail on purpose on 23 and 30 March and 6 and 13 April 2027.

`release.yml` is generated. Change `dist-workspace.toml`, run `dist generate`,
and commit both.

### Sign and notarize the Mac app

With the five secrets below, `notarize-mac.sh` signs the app in every release,
sends it to Apple and attaches Apple's approval. Without them, the app ships
ad-hoc signed and people have to use **Open Anyway**. If only some are set, the
release stops.

You need a paid [Apple Developer Program](https://developer.apple.com/programs/)
membership. Add the secrets on GitHub under **Settings**, **Secrets and
variables**, **Actions**, **New repository secret**.

| Secret | Value |
| --- | --- |
| `MACOS_CERTIFICATE_P12` | A "Developer ID Application" certificate with its private key, exported as `.p12` and base64-encoded: `base64 -i certificate.p12 \| pbcopy`. Only the account holder can create one, in Xcode under **Settings**, **Accounts**, **Manage Certificates**, or at [Certificates](https://developer.apple.com/account/resources/certificates/list). Export it from Keychain Access. |
| `MACOS_CERTIFICATE_PASSWORD` | The password you chose for the `.p12` export. |
| `NOTARY_KEY_P8` | The full text of an App Store Connect API key file, `AuthKey_<id>.p8`. Create a team key with the **Developer** role in App Store Connect under **Users and Access**, [**Integrations**](https://appstoreconnect.apple.com/access/integrations/api). Apple lets you download it once. |
| `NOTARY_KEY_ID` | The key's **Key ID**, from the same page. |
| `NOTARY_ISSUER_ID` | The **Issuer ID** above the list of keys on that page. |

The dry run signs and notarizes too, so use it to test the secrets.
