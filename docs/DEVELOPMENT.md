# Build and develop DropBoxMate

[Back to the overview](../README.md)

See the [improvement backlog](IMPROVEMENT-BACKLOG.md) for current priorities, ownership and verification criteria.

## Package a local build

Use a Mac with Rust and the macOS command-line tools installed. DropBoxMate targets macOS 13 or later. The script builds for the architecture of the build Mac, signs the app and creates a verified installer.

```sh
scripts/package.sh
```

Open `dist/DropBoxMate.dmg` and drag DropBoxMate onto the Applications shortcut in the mounted image. For a local app bundle without the disk image, use `scripts/package.sh --app-only`. The default signature is ad hoc. A failed build or verification keeps the previous package in `dist/`.

Set `CARGO_TARGET_DIR` to reuse a Rust build directory. The app bundle and disk image still go in this checkout’s `dist/` directory. Packaging builds the Rust helpers and Swift app for the same Mac architecture.

For external distribution, set `DROPBOXMATE_SIGNING_IDENTITY` to a Developer ID identity. Set `DROPBOXMATE_NOTARY_PROFILE` when you intend to submit the release to Apple. GitHub Releases hosts the macOS disk image. This repository has no license file.

## Publish a release

GitHub Actions runs Rust tests, builds the Apple silicon disk image and exercises the packaged service against a temporary local Dropbox fixture on pull requests and pushes to `main`. The fixture does not require a Dropbox account.

To ship a version, update `Cargo.toml`, `Cargo.lock` and the app version and build number in `scripts/Info.plist`. Once those changes are on `main`, push a matching tag from that commit. For example, for version 0.3.1:

```sh
git tag v0.3.1
git push origin v0.3.1
```

After the checks pass, GitHub Actions publishes the release with generated notes and attaches `DropBoxMate-0.3.1-macos-arm64.dmg`. If you publish a GitHub release yourself, the workflow adds the installer to that release after the same checks. If immutable releases are enabled, use the tag workflow so the installer is attached before publication. The automated build uses ad hoc signing and has no Apple notarisation.

## Architecture

SwiftUI provides the desktop interface, with a separate native menu bar companion. The Rust service performs filesystem operations and keeps job history in SQLite under `~/Library/Application Support/DropBoxMate`. Portable configuration and revision history are stored under the managed Dropbox directory. Dropbox’s desktop client handles transfers to and from Dropbox.

- [Desktop interface](../platform/Desktop.swift)
- [Storage engine](../src/engine.rs)
- [Local service](../src/bin/service.rs)
- [Packaging script](../scripts/package.sh)

## Test and diagnose

Run the unit tests and the same packaged-service fixture used by GitHub Actions. The fixture requires Python 3.9 or later and uses a temporary directory in place of Dropbox and separate local databases.

```sh
cargo test --locked
scripts/package.sh --app-only
(
    set -eu
    fixture=$(mktemp -d /private/tmp/dbm-test.XXXXXX)
    trap 'rm -rf "$fixture"' EXIT
    mkdir -p "$fixture/Dropbox/DropBoxMate"
    python3 -B tests/real_dropbox.py --local-fixture dist/DropBoxMate.app "$fixture/Dropbox"
)
```

For desktop testing, launch the app with separate operational state and a sample project. The terminal prints the folders to use. In **Settings → Storage**, choose the temporary Dropbox folder with **Choose Dropbox Folder…**. In **Managed Storage**, add the sample project. Quit DropBoxMate with **Command–Q** to stop the fixture service and remove the temporary files.

```sh
(
    set -eu
    fixture=$(mktemp -d /private/tmp/dbm-ui.XXXXXX)
    mkdir -p "$fixture/Dropbox" "$fixture/Project"
    printf 'DropBoxMate sample file\n' > "$fixture/Project/example.txt"
    export DROPBOXMATE_STATE_DIR="$fixture/state"
    bin="$PWD/dist/DropBoxMate.app/Contents/MacOS"
    "$bin/dropboxmate-service" &
    service_pid=$!
    trap 'kill "$service_pid" 2>/dev/null || true
          wait "$service_pid" 2>/dev/null || true
          rm -rf "$fixture"' EXIT
    printf 'Dropbox folder: %s\nSource folder: %s\n' "$fixture/Dropbox" "$fixture/Project"
    "$bin/DropBoxMate"
)
```

Enable login startup in **Settings → Background Service**, or use the scripts from this checkout after installing the app:

```sh
scripts/login-agent.sh enable /Applications/DropBoxMate.app
scripts/login-agent.sh status
scripts/login-agent.sh disable
```

The bundled command-line client accepts `status`, `list`, `jobs` or a JavaScript Object Notation (JSON) request as its first argument. Run `dropboxmate-cli --help` to see the usage line. You can also pipe one JSON request to standard input. The encoded request and its terminating newline can total up to 1 MiB. Set `DROPBOXMATE_STATE_DIR` on both the client and service to isolate a development instance.

When documenting an issue or preparing a change, include the operation, expected result and macOS version. Use temporary sources and remove private paths or filenames from examples. For an issue with a file transfer, check **Activity** before retrying.

## Product artwork

The [brand assets](assets/branding/) include an editable banner, the folder-and-drive mark, and wordmarks for light and dark backgrounds. The desktop sidebar and bundled macOS icon use `BrandMark` in [Design.swift](../platform/Design.swift).

The [social preview](assets/branding/social-preview.png) is a 1280 × 640 image for GitHub. Edit its [vector source](assets/branding/social-preview.svg) and export at the same size. Upload the image in the repository’s social preview settings.

The screenshots and walkthrough were captured from the running app with synthetic projects, using the same interface code as the local build.
