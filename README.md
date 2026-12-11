<p align="center">
  <img src="docs/assets/branding/hero.svg" width="100%" alt="DropBoxMate, with a mint storage mark and a folder connected to a drive">
</p>

<h1 align="center">Keep your files where they belong.</h1>

<p align="center">
  DropBoxMate is a macOS app for backing up, syncing and archiving files through the Dropbox folder on your Mac.
  Give each project its own storage policy and review what will happen before you queue it.
</p>

<p align="center"><strong>macOS 13+ · Local build · Version 0.2.0</strong></p>

<p align="center">
  <a href="#get-started"><strong>Get started</strong></a> ·
  <a href="#choose-how-each-folder-is-managed">Explore features</a> ·
  <a href="#see-a-backup-in-action">Watch the demo</a> ·
  <a href="docs/USING-DROPBOXMATE.md">User guide</a>
</p>

![DropBoxMate Activity showing the completed Trip Photos backup and recent jobs for four other sample projects](docs/assets/screenshots/backup-activity.webp)

## Choose how each folder is managed

Project files, shared drafts and finished work often need different rules. In DropBoxMate, each item has its own policy, schedule and destination.

| Use | What happens |
| :-- | :-- |
| **Backup** | Keep working at the original location while DropBoxMate copies changes into Dropbox. |
| **Two-way sync** | Work from either location and review independently changed versions when they conflict. |
| **Linked storage** | Move work to one managed location while its original path continues to resolve. |
| **Cloud archive** | Verify a copy locally, then release the original after you confirm the Dropbox upload. |
| **Dropbox reference** | Register files already in Dropbox and restore local copies when needed. |

## See a backup in action

Choose a folder, select **Backup**, then review the destination before confirming. **Activity** shows the queued work, completed jobs and individual file transfers.

<details>
<summary>Play the backup walkthrough</summary>

![Recorded DropBoxMate walkthrough showing the Backup policy, the review screen and its completed job in Activity](docs/assets/demos/backup-walkthrough.gif)

</details>

![The Add Managed Item form showing Backup selected and a separate Dropbox destination field](docs/assets/screenshots/backup-policy.webp)

## Control the work and recover on another Mac

Set transfer limits, backup defaults and startup behaviour in **Settings**. DropBoxMate's background service can continue while the main window is closed. On a new Mac, review the portable configuration from Dropbox, import it suspended, and decide which paths and policies to activate.

![Processing settings showing the worker count, per-worker speed, free-space reserve and battery toggle](docs/assets/screenshots/processing-settings.webp)

## Get started

You’ll need macOS 13 or later, the Dropbox desktop app with an available local folder, and Rust plus the macOS command-line tools to build the disk image.

1. From this checkout, run `scripts/package.sh`.
2. Open the generated `dist/DropBoxMate.dmg`, then copy DropBoxMate to Applications.
3. In **Settings → Storage**, choose the local Dropbox folder. Add a file or folder from **Managed Storage** to try your first policy.

The packaging script creates an ad hoc signed local build. See [build and distribution](docs/DEVELOPMENT.md) for test commands and signing options.

<details>
<summary>What does “verified archive” mean?</summary>

DropBoxMate verifies the copy in the local Dropbox folder. Check upload status in Dropbox before choosing **Confirm Upload and Release**. Dropbox also handles making files online-only and downloading them again.

</details>

## Explore further

- [User guide](docs/USING-DROPBOXMATE.md) for policies, settings, restores and machine recovery
- [Build and development](docs/DEVELOPMENT.md) for packaging, architecture, tests and troubleshooting
