<p align="center">
  <img src="docs/assets/branding/hero.svg" width="100%" alt="DropBoxMate, with a mint storage mark and a folder connected to a drive">
</p>

<h1 align="center">Give every folder a plan.</h1>

<p align="center">
  Keep active projects where you work, send a backup to Dropbox, and archive finished work when you need the space. DropBoxMate gives each folder its own rules, right from your Mac.
</p>

<p align="center"><strong>macOS 13 or later · Apple silicon download · Uses the Dropbox desktop app</strong></p>

<p align="center">
  <a href="https://github.com/lcherone/DropBoxMate/releases/latest"><strong>Download for Mac</strong></a> ·
  <a href="#choose-how-each-folder-is-managed">Explore features</a> ·
  <a href="#watch-a-backup">Watch a backup</a> ·
  <a href="docs/USING-DROPBOXMATE.md">User guide</a>
</p>

![DropBoxMate Activity showing a searchable table of recent operations for sample projects](docs/assets/screenshots/backup-activity.webp)

## Choose how each folder is managed

| Policy | When to use it |
| :-- | :-- |
| **Backup** | Keep working from the original folder while DropBoxMate copies updates to Dropbox. Choose how backups handle deleted files. |
| **Two-way sync** | Work from either location. When copies change independently, review the conflict and decide what to keep. |
| **Linked storage** | Move files into managed storage while keeping their original path usable. |
| **Cloud archive** | File away finished work and reclaim local space after confirming Dropbox has uploaded the verified copy. |
| **Dropbox reference** | Register something already in Dropbox so you can restore a verified local copy when you need it. |

## Back up the work that matters

Run on demand, on a schedule or continuously. Continuous backups batch filesystem changes, so active projects can stay backed up as you work. Use exclusion patterns for build output, caches or dependency folders.

**Check Source** spots symbolic links and offline files before you commit to a regular run. Choose **Review Issues…** to see the affected paths, exclude an entry or folder, and check again. If the links belong in your backup, create a one-off compressed snapshot that preserves them.

![Source issue review showing a symbolic link, an Exclude menu and the option to create a compressed backup](docs/assets/screenshots/source-check.webp)

## See what ran and what changed

Search, filter and sort recent operations in **Activity**. Open a job to see its progress, timing, errors and recorded file transfers. Copy its debug report when you need to share what went wrong.

The background service can keep working after you close the window. Use the menu bar or **Settings** to manage the queue, and set limits for transfer speed, free space and battery use. On another Mac, preview your portable configuration, import it suspended, then choose which policies to activate.

![Processing settings showing worker count, per-worker speed, free-space reserve and battery controls](docs/assets/screenshots/processing-settings.webp)

## Watch a backup

Pick a folder and choose **Backup**. Select **Review Policy**, then **Add and Check Source**. When the check passes, choose **Queue Operation** and look for **Completed** in **Activity**.

<details>
<summary>Play the backup walkthrough</summary>

![DropBoxMate showing Backup selection, both confirmations and the completed backup in Activity](docs/assets/demos/backup-walkthrough.gif)

</details>

## Install on your Mac

1. Download the Apple silicon disk image from the [latest release](https://github.com/lcherone/DropBoxMate/releases/latest). Open it and drag DropBoxMate to **Applications**.
2. With the Dropbox desktop app set up, open DropBoxMate and select your local Dropbox folder under **Settings → Storage**.
3. Open **Managed Storage**, add a file or folder, and review your first policy.

The download is ad hoc signed and has no Apple notarisation. If macOS blocks the first launch, follow the **Open Anyway** steps in Apple's guide after verifying the download source. Intel Mac users can [build from source](docs/DEVELOPMENT.md). [Apple’s guide to opening an app from an unidentified developer](https://support.apple.com/en-us/102445).

<details>
<summary>How does archive verification work?</summary>

DropBoxMate verifies the copy in the local Dropbox folder. Check the upload status in Dropbox before choosing **Confirm Upload and Release**. The Dropbox desktop app handles uploads, online-only files and downloading them again.

</details>

## Learn more

- [User guide](docs/USING-DROPBOXMATE.md) for policies, file rules, restores and machine recovery
- [Build and development](docs/DEVELOPMENT.md) for packaging, architecture and tests
- [GitHub issues](https://github.com/lcherone/DropBoxMate/issues) for bugs and feature requests
