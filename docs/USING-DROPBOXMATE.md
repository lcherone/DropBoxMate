# Use DropBoxMate

[Back to the overview](../README.md)

In DropBoxMate, **Help → DropBoxMate User Guide** opens the guide for the installed version in your browser.

- **Set up** · [Connect Dropbox](#connect-dropbox) · [Pick a policy](#pick-a-policy) · [Choose backup deletion rules](#choose-how-backups-handle-deletions)
- **Manage files** · [Use Finder](#use-dropboxmate-from-finder) · [Configure background work](#configure-background-work) · [Check a source](#check-a-source-and-create-a-compressed-backup) · [Change the storage mode](#change-the-storage-mode) · [Stop managing an item](#stop-managing-an-item)
- **Restore and troubleshoot** · [Restore a local copy](#restore-a-local-copy) · [Resolve a sync conflict](#resolve-a-two-way-sync-conflict) · [Recover on another Mac](#recover-on-another-mac) · [Review Cleanup](#review-and-clean-up-storage) · [Inspect a problem](#inspect-a-problem)

## Connect Dropbox

Open **Managed Storage**. If DropBoxMate finds a Dropbox folder, select **Use Detected Folder** or pick a different account with **Choose Folder…**. If no folder is detected, select **Choose Dropbox Folder…** and pick your existing local Dropbox folder. You can also connect from **Settings → Storage**.

If both a personal account and a team account are connected, check Dropbox’s Sync preferences for the correct folder. [Find your Dropbox folder](https://help.dropbox.com/installs/locate-dropbox-folder).

The default managed directory is `Dropbox/DropBoxMate`. It contains managed copies, archives, Recovery files and the portable configuration. The Dropbox desktop app handles uploads and downloads.

If DropBoxMate reports **Dropbox folder unavailable**, open **Storage Settings** to check the configured path. Reconnect the folder at that path to resume storage operations. Managed items and Activity remain available for review while the folder is offline. You can choose a different folder when this Mac has no managed items.

## Pick a policy

Open **Managed Storage** and use **Choose File or Folder…** or **Enter Path…**. Both options move under **Add Item** after you add your first item. You can also drop a file or folder onto the page.

Choose a source outside Dropbox to see the **Backup**, **Two-way Sync**, **Linked Storage** and **Cloud Archive** cards. Choose a file or folder already inside Dropbox to set up a **Dropbox Reference**. [View the policy chooser](assets/screenshots/backup-policy.webp).

Use **Review Policy** to check the destination and what DropBoxMate will do. For **Backup**, **Two-way Sync** and **Cloud Archive**, choose **Add and Check Source**. When the check passes, select **Queue Operation** in **Review Storage Operation** to approve the first run. Automatic schedules wait for first-run approval. If you close the review, select the item later and choose **Run Now**. For **Linked Storage** and **Dropbox Reference**, **Confirm and Queue** registers the item and queues the first operation. Open **Activity** to check progress or inspect file transfers.

If setup confirms the item was registered and asks you to check **Activity**, look for its first operation there. If no operation was queued, select the item in **Managed Storage** and choose **Run Now**.

- **Backup** copies local changes into Dropbox. [Choose what happens after you delete a local file](#choose-how-backups-handle-deletions).
- **Two-way Sync** reconciles changes from either location. Deleting a tracked file in one location also removes the unchanged file in the other and saves a copy in Recovery. When both versions change independently, [review the conflict](#resolve-a-two-way-sync-conflict) and choose what to keep.
- **Linked Storage** verifies a managed copy, then links the original path to it. Clear any exclusion patterns under **Scheduling and file rules** so the managed copy includes every file. The app keeps a hidden sibling called `.dropboxmate-original-<item-id>` for recovery. **Release Retained Original** compares that copy with Dropbox before releasing it. **Restore Ordinary Files** replaces the link with ordinary local files and preserves the Dropbox copy.
- **Cloud Archive** verifies the copy in the local Dropbox folder. After Dropbox shows the upload is complete, select the item and choose **More → Confirm Upload and Release…**. Review the paths, select **Dropbox shows the upload is complete**, then choose **Release Original**. Archive policies with exclusions keep the original and skip the release reminder. After release, **Verify** and **Restore To…** remain available, and automatic runs wait for the local source to reappear. Use the Dropbox controls in Finder to make the archive online-only if desired.
- **Dropbox Reference** registers an existing Dropbox location. Use **Restore To** to write a verified local copy at a new path.

Cloud Archive release requires the same files and folders in both locations. Review any earlier files that the archive preserved after local deletion. Both archive release and linked-original release stop if DropBoxMate detects changes during verification. Check the operation in **Activity** and review the retained original and Dropbox copy before retrying.

Unsupported links inside a source and files macOS reports as dataless can stop an operation. Use the error in **Activity** to identify the affected path. Logical sizes describe content. The estimated duplicate size counts known copies for backup and sync and can differ from allocated space. The displayed Backup size and file count update after a full run, which you can start with **Run Now** after continuous updates.

## Choose how backups handle deletions

When setting up a **Backup**, open **Scheduling and file rules** and choose a **Deleted files** policy. For an existing backup, select the item in **Managed Storage** and choose **More → Edit Policy…**. Use **Settings → Backup Defaults** to set the starting policy for new backups.

| Policy | What DropBoxMate does when it detects a deleted source file |
| :-- | :-- |
| **Preserve Dropbox copies** | Keeps the file in the Dropbox backup. |
| **Move to Recovery** | Saves the file in Recovery and removes it from the Dropbox backup. |
| **Retain, then move to Recovery** | Keeps the file in the Dropbox backup for the chosen **Retention period**, measured from the backup that first detects the deletion. Once the period expires, DropBoxMate moves the file to Recovery. |
| **Mirror deletions** | Removes the file from the Dropbox backup without creating a Recovery copy for that deletion. |

These rules apply to files previously copied from a source folder. If the entire source is unavailable, the backup reports a failure and keeps the Dropbox copy. Continuous backups check for expired deletions even when the source has no new changes. Other schedules check expiry the next time a backup runs. Find files moved to Recovery through **More → Browse Recovery…**. [Restore guide](#restore-a-local-copy).

## Resolve a Two-way Sync conflict

In **Managed Storage**, select the item marked **Conflict**. Find the affected path in the item details and open **Resolve**.

- For conflicting files, **Use Local** or **Use Dropbox** keeps the chosen version at the original path in both locations. When both files exist, **Keep Both** syncs the local version at the original path and leaves the recorded Dropbox version in Recovery. Use **More → Browse Recovery…** to find it.
- For conflicts involving a folder, first make the affected path match in your original location and the Dropbox copy. Copy or merge the files you want to keep, then choose **Resolve → Resolved Manually** if the conflict is still listed. DropBoxMate checks the files and folders covered by the item’s rules before clearing the conflict.

Review the operation, then choose **Queue Operation** and check the result in **Activity**. If manual resolution fails because the two locations still differ, finish matching them, then open the failed operation and choose **Retry Job**.

## Use DropBoxMate from Finder

Right-click one file or folder and choose **Add or Edit in DropBoxMate**. Finder may list it directly in the context menu or under **Services**. A new item opens the policy setup. A registered source or its Dropbox copy opens the existing policy.

Choose **Run in DropBoxMate** for a registered item. DropBoxMate opens the same review as **Run Now** in the app, including a source check where applicable.

Open DropBoxMate from Applications once so macOS can discover the services. If the commands are hidden, enable them under **System Settings → Keyboard → Keyboard Shortcuts → Services**.

## Configure background work

**Settings → Processing** controls concurrency, per-worker speed, the disk space reserve and battery behaviour. Two workers process independent jobs by default, with a choice of one to four. Jobs for a single item run in order, and storage-changing transitions run exclusively. Pause or cancel at a safe checkpoint.

<details>
<summary>See the Processing settings</summary>

![Processing settings showing concurrent jobs, speed per worker, free-space reserve and the option to pause on battery](assets/screenshots/processing-settings.webp)

</details>

Pending preference edits stay in the current window while you switch pages. Choose **Save Preferences** to apply them or **Revert** to restore the saved values.

Use **Backup Defaults** for retention and exclusions, and individual item policies for scheduling. Continuous backup coalesces filesystem changes, checks affected files, and rescans after structural changes, missed events or wake. The service can continue after the main window closes. **Settings → Background Service** shows whether login startup is on. Turning it off leaves the current service running. If it needs repair after you move the app, choose **Repair Login Startup** to register the current copy. The menu bar companion provides quick actions and can start at login.

Choose **Run Ready Items** from the menu bar to queue active items that have completed their first-run review. DropBoxMate skips released Cloud Archives.

Choose **Notification Permission…** from the DropBoxMate menu bar icon to check or request macOS permission. The command is **Enable Notifications…** in version 0.4.1. Use **Settings → Notifications → Send operation notifications** in DropBoxMate to control operation alerts.

When an item already has work in progress or queued, **Save Changes** adds the edit to Activity as a **Policy Change**. The edit applies after the earlier work for that item and before its later jobs. You can cancel a queued edit in Activity.

Activity explains when processing is paused. Use **Resume Queue** to release a manual pause. If processing is paused on battery, connect the Mac to power.

Press **Command–F** in Managed Storage or Activity to jump to the search field.

## Restore a local copy

1. In **Managed Storage**, select an item with a Dropbox copy and choose **Restore To…**.
2. Select **Choose Folder…** and pick a folder outside Dropbox. DropBoxMate fills in a destination using the original name. You can edit it or enter a full path, such as `/Users/yourname/Documents/Project Restored`. Select **Continue** once the destination is a new path. If a message appears below the field, edit the path and try again.
3. Check the Dropbox source and local destination in **Review Storage Operation**, then choose **Queue Operation**.
4. Open **Activity** and wait for the restore to show **Completed**. **Open Details** shows the target path and any error. If Dropbox reports a file as online-only, make it available locally in Finder before choosing **Retry Job**.

DropBoxMate verifies the restored files against Dropbox before placing them at the destination. To replace a Linked Storage item’s symbolic link with ordinary local files at the original path, use **More → Restore Ordinary Files…**. The item then uses a suspended **Backup** policy.

**Restore To…** uses the current Dropbox copy. For a previous copy of a changed or deleted file, select its managed item and choose **More → Browse Recovery…**. Search the scanned versions by filename and check the result count next to **Refresh**. Choose **Name** or **Saved** to change the sort order. Double-click a version or select it and choose **Show in Finder**. Copy the version from Finder to a new local path.

If the scan is incomplete or the version you need is missing, use **Open Recovery Folder** to check the full history in Finder. If Dropbox reports a folder is online-only, make it available offline and choose **Refresh**.

## Change the storage mode

In **Managed Storage**, select an item that uses Backup, Two-way Sync, Linked Storage or Cloud Archive. Choose the new mode from **More → Change Storage Mode**.

Check **Local source** and **Dropbox** in **Review Storage Operation**. Changing to or from Cloud Archive uses a different Dropbox location. Before updating the original path, DropBoxMate checks whether another item uses the new location and whether a file or folder is already there in place of the expected one. Choose **Queue Operation** and check the result in **Activity**.

## Stop managing an item

In **Managed Storage**, choose **More → Suspend** to pause an item's automatic schedule and keep its policy. Choose **More → Activate** to resume it.

To remove the policy, choose **More → Unmanage** and review what should happen at the original path.

- **Keep Current Files…** leaves the local and Dropbox content in place. For Linked Storage, the original path remains a link to Dropbox.
- **Restore Original and Unmanage…** keeps the Dropbox copy and writes verified current Dropbox content at the original path. For Linked Storage, this replaces the link with ordinary files. For other policies, the path must be free.
- **Remove Link and Unmanage…** removes the Linked Storage link from the original path. It keeps the Dropbox copy and any hidden retained original.

Choose **Queue Operation** and check the result in **Activity**. If the local path changed but DropBoxMate couldn’t save the registration change in Dropbox, the item shows **Unmanage needs a retry**. Restore access to the configured Dropbox folder, choose **Open Unmanage in Activity**, then choose **Retry Job**.

## Recover on another Mac

1. Under **Settings → Storage**, connect the local folder for the same Dropbox account. If you used a custom managed directory on the previous Mac, choose **Change Managed Directory…** and enter that same Dropbox-relative path before importing.
2. Open **Review Dropbox Configuration…** under **Settings → Machine Recovery** if needed. Check the listed definitions and choose **Import Suspended**.
3. In **Map Items on This Mac**, select an item and enter the full path where this Mac should use its files. Choose **Save Mapping** to record the path and keep the item suspended. Look for **Mapping saved. The item is suspended.** below the actions.
4. To restore a working copy at the mapped location, leave the saved path in **Local path** and make sure the destination is unused. Choose **Review Restore…**, then **Queue Verified Restore**. Choose **Done** and wait for **Completed** in **Activity**.
5. Check the path and files before choosing **More → Activate** in **Managed Storage**. If you restored to a different working path, choose **More → Map Local Path…** to update the mapping first.

A **Dropbox Reference** uses its existing Dropbox location. Activate it directly in **Managed Storage**, and use **Restore To…** if you need a separate local copy.

Use **Export Configuration File…** to save a standalone copy of the policy definitions. To import that file, connect a Dropbox managed directory with no portable configuration, then choose **Import File…** before registering items on this Mac. If the directory already has a configuration, choose **Review Dropbox Configuration…**. To restore files, use the Dropbox managed directory that holds the corresponding copies.

Portable revisions use immutable snapshots. Compatible branches merge when Dropbox delivers both versions. Conflicting edits and overlapping paths require review. Definitions added or changed by recovery remain suspended until you activate them. When DropBoxMate can compare revisions of the same Dropbox configuration, an edited item uses this Mac’s saved mapping if its storage mode, original source and Dropbox destination match the previous definition.

## Check a source and create a compressed backup

In **Managed Storage**, select a backup, sync or archive item and choose **Check Source**. **Run Now** checks the source before asking you to queue a regular run. A source check reads file metadata and reports unsupported entries it can identify, including symbolic links and offline files.

Choose **Review Issues…** to see each path and why it was flagged. Use **Exclude → This Entry…** or choose an enclosing folder from **Exclude**, then select **Add to Exclusions** to save the rule and check the source again. In **Edit Policy → Scheduling and file rules**, use comma-separated glob patterns. Enter `node_modules` to skip that root folder and its contents, or `**/node_modules` to skip dependency folders at any depth.

If the source issues are symbolic links you want to keep, choose **Create Compressed Backup…** in the review. The one-off `.tar.gz` snapshot preserves link paths and targets as link metadata, honors existing exclusions and goes into a separate Dropbox folder. Make offline files available or exclude unsupported entries before creating the snapshot. The configured free-space reserve applies to the temporary archive and the verified Dropbox copy. In **Activity**, open the completed job and use **Show Archive in Finder** to locate the snapshot. Extract it with a tar-compatible tool to restore it.

## Review and clean up storage

Open **Settings → Cleanup** and choose **Scan Cleanup**. The scan leaves your files in place. Each result explains what the group contains and shows its count and estimated space on this Mac. An entry can be a file or a folder.

Exact-path review and search were added after version 0.4.1. If you installed that release, follow its [Cleanup instructions](https://github.com/lcherone/DropBoxMate/blob/v0.4.1/docs/USING-DROPBOXMATE.md#review-and-clean-up-storage).

![Cleanup settings showing selectable copies, the count kept in Recovery, and the selected entries’ estimated local size](assets/screenshots/cleanup-review.webp)

- **Excluded files in Dropbox backups** are backup copies that now match an exclusion, such as `target` or `dist`. Cleanup leaves source files in place. If a source file is missing, its backup may be the only copy.
- **Recovery copies matching exclusions** are previous versions whose recorded source now matches an exclusion. Moving them to Trash removes those versions from Recovery.
- **Recovery copies without a source record** are versions this Mac cannot match to an original path. They may include older copies or copies made on another Mac, and some may be the only remaining version.
Expand **entries kept in Recovery** to see the groups Cleanup keeps. **Other Recovery history** contains previous versions whose recorded source does not match an exclusion. **Protected Recovery copies** are versions used by unresolved conflicts or covered by a registered Dropbox Reference, including suspended references. Older background services show **Recovery copies used by conflicts** and protect the conflict versions.

Choose **Review…** beside a selectable group to see the paths recorded by the scan. Enter part of a path and choose **Search** to filter the list. Choose **Load More** when the footer shows additional entries. Search matches letter case and recognises equivalent Unicode forms of the same accented letter. The checkbox on the Cleanup page selects the whole group. If an entry could be your only copy, use its reviewed path to find it in Finder and copy it to a safe location before cleaning up. DropBoxMate preselects groups that match current exclusions. Review the checkboxes and the combined local size estimate, then choose **Move Selected to Trash…** to confirm.

Before moving each batch, DropBoxMate checks entries against the preview and current policies. The check includes file and folder metadata inside selected folders. DropBoxMate skips an entry if it detects a change, cannot check the entry completely or finds the cleanup rule no longer applies. Some recently changed entries need a fresh scan before Cleanup can verify them. Choose **Stop Cleanup** during a run to stop moving further entries. After the run, choose **Scan Cleanup** to review what remains. Dropbox can sync removals to other Macs. Emptying the Trash may free space on this Mac. The amount freed can differ from the estimate.

The scan reports how many backup folders it skipped because their managed paths contain symbolic links. DropBoxMate continues checking the other backups.

When operations are idle, scan Cleanup, open **Database Maintenance…**, then choose **Compact Database**. It reclaims unused space in the local database while keeping job history and backup state.

## Inspect a problem

To check a Two-way Sync item, select it in **Managed Storage** and choose **Verify**. Verification succeeds when the files and folders covered by the policy match in both locations. Check the result in **Activity**.

In **Activity**, find pending work alongside recent operations. Search by item, operation or current storage policy, filter by status, or select a column heading to sort. Select an operation and choose **Open Details** to see timings, progress, errors and recorded transfers. **Copy Debug Report** copies the selected operation’s diagnostics as plain text. Review the report before sharing it. Use **Activity** for a specific operation and **Settings → Diagnostics** for the service version, local state and device identifier. If an archive or restore cannot read an online-only file, make the relevant file available locally in Dropbox and retry from Activity.
