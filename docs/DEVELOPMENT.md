# Build and develop DropBoxMate

[Back to the overview](../README.md)

## Package a local build

Use a Mac with Rust and the macOS command-line tools installed. DropBoxMate targets macOS 13 or later. The script builds for the architecture of the build Mac, signs the app and creates a verified installer.

```sh
scripts/package.sh
```

Open `dist/DropBoxMate.dmg` and drag the app to Applications. For a local app bundle without the disk image, use `scripts/package.sh --app-only`. The default signature is ad hoc.

For external distribution, set `DROPBOXMATE_SIGNING_IDENTITY` to a Developer ID identity. Set `DROPBOXMATE_NOTARY_PROFILE` when you intend to submit the release to Apple. GitHub Releases hosts the macOS disk image. This repository has no license file.

## Architecture

SwiftUI provides the desktop interface, with a separate native menu bar companion. The Rust service performs filesystem operations and keeps job history in SQLite under `~/Library/Application Support/DropBoxMate`. Portable configuration and revision history are stored under the managed Dropbox directory. Dropbox’s desktop client handles transfers to and from Dropbox.

- [Desktop interface](../platform/Desktop.swift)
- [Storage engine](../src/engine.rs)
- [Local service](../src/bin/service.rs)
- [Packaging script](../scripts/package.sh)

## Test and diagnose

```sh
cargo test --locked
python3 -B tests/real_dropbox.py dist/DropBoxMate.app "$HOME/Library/CloudStorage/Dropbox"
```

The integration test expects an existing `Dropbox/DropBoxMate` directory. It uses synthetic input, a uniquely named fixture directory, and temporary local databases. On completion it removes its fixtures.

Enable login startup in **Settings → Background Service**, or use the scripts from this checkout after installing the app:

```sh
scripts/login-agent.sh enable /Applications/DropBoxMate.app
scripts/login-agent.sh status
scripts/login-agent.sh disable
```

The bundled command-line client accepts `status`, `list`, `jobs` or one JavaScript Object Notation (JSON) request. Set `DROPBOXMATE_STATE_DIR` on both the client and service to isolate a development instance.

When documenting an issue or preparing a change, include the operation, expected result and macOS version. Use temporary sources and remove private paths or filenames from examples. For an issue with a file transfer, check **Activity** before retrying.

## Product artwork

The [brand assets](assets/branding/) include an editable hero, a storage mark, and wordmarks for light and dark backgrounds. The [social preview](assets/branding/social-preview.png) is sized at 1280 × 640 for repository sharing. Upload it in the repository’s GitHub social preview settings to update the image shown when someone shares the repository.

The screenshots and walkthrough were captured from the running app with synthetic projects, using the same interface code as the local build.
