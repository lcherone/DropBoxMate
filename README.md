<p align="center">
  <img src="docs/assets/branding/hero.svg" width="100%" alt="DropBoxMate">
</p>

<h1 align="center">Back up, sync and archive Mac folders with Dropbox</h1>

<p align="center">
  Choose how each file or folder is managed. Keep active projects at their original paths, review sync conflicts, and reclaim space after you confirm an archive’s Dropbox upload.
</p>

<p align="center"><strong>macOS 13 or later · Apple silicon download · Uses the Dropbox desktop app</strong></p>

<p align="center">
  <a href="https://github.com/lcherone/DropBoxMate/releases/latest"><strong>Download for Mac</strong></a> ·
  <a href="#install-on-your-mac">Install</a> ·
  <a href="#choose-how-each-folder-is-managed">Compare policies</a> ·
  <a href="docs/USING-DROPBOXMATE.md">User guide</a>
</p>

![Managed Storage showing four sample projects and the actions available for a selected Backup](docs/assets/screenshots/managed-storage.webp)

## Choose how each folder is managed

| Policy | When to use it |
| :-- | :-- |
| **Backup** | Keep working from the original folder while DropBoxMate copies updates to Dropbox. Choose how backups handle deleted files. |
| **Two-way Sync** | Work from either location. Edits and deletions can sync in either direction. When copies change independently, [review the conflict](docs/USING-DROPBOXMATE.md#resolve-a-two-way-sync-conflict) and decide what to keep. |
| **Linked Storage** | Move files into managed storage while keeping their original path usable. |
| **Cloud Archive** | File away finished work and reclaim local space after confirming Dropbox has uploaded the verified copy. |
| **Dropbox Reference** | Register a file or folder already in Dropbox so you can restore a verified local copy when you need it. |

DropBoxMate works with files in your local Dropbox folder. The Dropbox desktop app uploads and downloads them.

## Install on your Mac

1. Download the Apple silicon disk image from the [latest release](https://github.com/lcherone/DropBoxMate/releases/latest). Open it and drag DropBoxMate to **Applications**.
2. With the Dropbox desktop app set up, open DropBoxMate and connect your local Dropbox folder when prompted. The connection controls are also available in **Settings → Storage**.
3. In **Managed Storage**, choose **Choose File or Folder…** and review your first policy.

The download is ad hoc signed and has no Apple notarisation. If macOS blocks the first launch, follow the [Open Anyway steps](https://support.apple.com/en-us/102445) after verifying the download source. Intel Mac users can [build from source](docs/DEVELOPMENT.md).

## Watch a backup

Pick a folder and choose **Backup**. Select **Review Policy**, then **Add and Check Source**. When the check passes, choose **Queue Operation**. Open **Activity** and check that the backup has **Completed**.

<details>
<summary>Play the backup walkthrough</summary>

![DropBoxMate choosing a Backup policy for Studio Assets, reviewing it, confirming the queue and showing the completed run in Activity](docs/assets/demos/backup-walkthrough.gif)

</details>

## Back up the work that matters

Run on demand, on a schedule or continuously. Continuous backups batch filesystem changes, so active projects can stay backed up as you work. Use exclusion patterns for build output, caches or dependency folders.

**Check Source** spots symbolic links and offline files before you commit to a regular run. Choose **Review Issues…** to see the affected paths, exclude an entry or folder, and check again. If the links belong in your backup, create a one-off compressed snapshot that preserves them.

![Source issue review showing a symbolic link, an Exclude menu and the option to create a compressed backup](docs/assets/screenshots/source-check.webp)

## See what ran and what changed

Search, filter and sort recent operations in **Activity**. Open a job to see its progress, timing, errors and recorded file transfers. Copy its debug report when you need to share what went wrong.

![DropBoxMate Activity showing completed verifications, restores and other operations for sample projects](docs/assets/screenshots/backup-activity.webp)

The background service can keep working after you close the window. Manage the queue from the menu bar or **Settings → Background Service**, and set transfer speed, free-space and battery limits under **Settings → Processing**. On another Mac, preview and import your portable configuration, then choose which suspended items to activate.

## Restore a copy or free up space

Use **Restore To…** to write a verified local copy at a new location. For an earlier version, use **More → Browse Recovery…**, search by filename and reveal the copy in Finder. [Restore guide](docs/USING-DROPBOXMATE.md#restore-a-local-copy)

Use **Settings → Cleanup** to see excluded backup copies and Recovery versions. Review the categories and their estimated local size before choosing what to move to Trash. [Cleanup guide](docs/USING-DROPBOXMATE.md#review-and-clean-up-storage)

<details>
<summary>How does archive verification work?</summary>

DropBoxMate verifies the copy in the local Dropbox folder. Check the upload status in Dropbox before choosing **Confirm Upload and Release**. The Dropbox desktop app handles uploads, online-only files and downloading them again.

</details>

## Learn more

- [User guide](docs/USING-DROPBOXMATE.md) for policies, file rules, restores and machine recovery
- [Build and development](docs/DEVELOPMENT.md) for packaging, architecture and tests
- [GitHub issues](https://github.com/lcherone/DropBoxMate/issues) for bugs and feature requests
