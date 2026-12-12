#!/usr/bin/env python3
"""Exercise the installed service against an isolated namespace in a Dropbox directory."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tarfile
import tempfile
import time
import uuid


def main():
    """Run storage, recovery, watcher, scheduling and job scenarios."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("dropbox", type=Path)
    parser.add_argument("--local-fixture", action="store_true",
                        help="Skip Dropbox discovery when using a synthetic local directory.")
    args = parser.parse_args()
    bins = args.app.resolve() / "Contents/MacOS"
    dropbox = args.dropbox.resolve(strict=True)
    assert (dropbox / "DropBoxMate").is_dir()
    namespace = Path("DropBoxMate") / f".integration-{uuid.uuid4()}"
    root = dropbox / namespace
    root.mkdir()
    processes = []
    try:
        with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="dbm-") as temp:
            local = Path(temp)
            state_a = local / "a"
            state_b = local / "b"

            def call(state, command, ok=True, **kwargs):
                """Send one request and assert its expected exit status."""
                env = {**os.environ, "DROPBOXMATE_STATE_DIR": str(state)}
                request = json.dumps({"command": command, **kwargs})
                result = subprocess.run([bins / "dropboxmate-cli", request], env=env, text=True, capture_output=True)
                assert (result.returncode == 0) == ok, (request, result.stderr, result.stdout)
                return json.loads(result.stdout) if ok else result.stderr

            def start(state):
                """Start a packaged service process and wait for its socket."""
                env = {**os.environ, "DROPBOXMATE_STATE_DIR": str(state)}
                process = subprocess.Popen([bins / "dropboxmate-service"], env=env)
                processes.append(process)
                for _ in range(100):
                    assert process.poll() is None
                    ready = subprocess.run([bins / "dropboxmate-cli", "status"], env=env, capture_output=True)
                    if ready.returncode == 0:
                        break
                    time.sleep(.05)
                else:
                    raise AssertionError("Service did not become ready")
                return process

            def wait(predicate, description, interval=.1):
                """Wait for a bounded asynchronous condition."""
                deadline = time.monotonic() + 60
                while time.monotonic() < deadline:
                    if value := predicate():
                        return value
                    time.sleep(interval)
                raise AssertionError(description)

            def configure(state):
                """Select the existing Dropbox directory and the test namespace."""
                return call(state, "configure", dropbox=str(dropbox), namespace=str(namespace))

            def add(name, mode, source=None, destination=None, deletion="preserve", schedule=None,
                    exclusions=(), retention_seconds=None, review_first=None):
                """Register a fixture item using the normal client protocol."""
                item = dict(id=str(uuid.uuid4()), name=name, source=str(source) if source else None,
                            destination=str(destination or name), mode=mode, deletion=deletion,
                            schedule=schedule or {"kind": "manual"}, exclusions=list(exclusions), retention_seconds=retention_seconds)
                options = {"review_first": review_first} if review_first is not None else {}
                call(state_a, "add", item=item, **options)
                return item["id"]

            def job(id_, kind="reconcile", outcome="completed", **fields):
                """Plan, queue and await a durable job."""
                action = {"kind": kind, **fields}
                assert call(state_a, "plan", id=id_, action=action)["effects"]
                number = call(state_a, "queue", id=id_, action=action, first_run_confirmed=(kind == "reconcile"))
                return finished_job(number, outcome)

            def finished_job(number, outcome):
                """Read the terminal result of an existing job."""
                row = wait(lambda: next((row for row in call(state_a, "jobs") if row["id"] == number
                                        and row["state"] in ("completed", "failed", "cancelled", "recovery_required")),
                                        None), f"job {number}")
                assert row["state"] == outcome, row
                return row

            def directory(name):
                """Make an isolated local source directory."""
                path = local / name
                path.mkdir()
                return path

            def put(path, content):
                """Write a synthetic fixture."""
                path.write_text(content, encoding="utf-8")

            first = start(state_a)
            assert call(state_a, "status")["first_run_review"] is True
            if not args.local_fixture:
                assert Path(call(state_a, "status")["discovered"]).samefile(dropbox)
            assert configure(state_a)["portable_configuration"] is False
            backup = directory("backup")
            put(backup / "résumé.txt", "first")
            put(backup / ".hidden", "hidden")
            put(backup / "ignored.tmp", "omit")
            (backup / "empty").mkdir()
            identifier = add("backup", "backup", backup, exclusions=["*.tmp"])
            assert call(state_a, "recovery_folder", id=identifier) is None
            first_job = job(identifier)
            assert call(state_a, "job_details", job=first_job["id"])
            destination = root / "Managed/backup"
            assert (destination / "résumé.txt").read_text() == "first"
            assert (destination / ".hidden").read_text() == "hidden"
            assert (destination / "empty").is_dir()
            assert not (destination / "ignored.tmp").exists()
            put(backup / "résumé.txt", "second")
            job(identifier)
            assert (destination / "résumé.txt").read_text() == "second"
            recovery_folder = Path(call(state_a, "recovery_folder", id=identifier))
            assert recovery_folder == root / "Recovery" / identifier
            assert next(recovery_folder.glob("*/résumé.txt")).read_text() == "first"
            (backup / "résumé.txt").unlink()
            job(identifier)
            assert (destination / "résumé.txt").exists()
            job(identifier, "verify")
            existing = local / "restore"
            job(identifier, "restore", target=str(existing))
            job(identifier, "restore", "failed", target=str(existing))
            assert (existing / "résumé.txt").read_text() == "second"
            assert "overlap" in call(state_a, "add", ok=False, item=dict(id=str(uuid.uuid4()), name="nested",
                source=str(backup / "subfolder"), mode="backup", destination="nested")).lower()
            for policy in ("recover", "mirror"):
                source = directory(policy)
                put(source / "deleted", "fixture")
                id_ = add(policy, "backup", source, deletion=policy)
                job(id_)
                (source / "deleted").unlink()
                job(id_)
                assert not (root / "Managed" / policy / "deleted").exists()
                assert (root / "Recovery" / id_).exists() == (policy == "recover")
                source.rename(local / f"missing-{policy}")
                job(id_, outcome="failed")
            retained = directory("retained")
            put(retained / "deleted", "retained")
            id_retained = add("retained", "backup", retained, deletion="retain", retention_seconds=2)
            job(id_retained)
            (retained / "deleted").unlink()
            job(id_retained)
            retained_copy = root / "Managed/retained/deleted"
            assert retained_copy.exists()
            put(retained / "deleted", "retained")
            job(id_retained, "incremental", paths=["deleted"])
            (retained / "deleted").unlink()
            time.sleep(2)
            job(id_retained)
            assert retained_copy.exists(), "a second deletion must start a new retention period"
            time.sleep(2)
            job(id_retained)
            assert not retained_copy.exists()
            assert next((root / "Recovery" / id_retained).glob("*/deleted")).read_text() == "retained"
            print("PASS backup, exclusions, versions, timed retention, deletion policies, restore and unavailable source", flush=True)

            for previous_kind in ("file", "folder"):
                name = f"backup-shape-{previous_kind}"
                source = directory(name)
                shape = source / "shape"
                previous = Path("shape")
                incoming = Path("shape/child")
                if previous_kind == "folder":
                    shape.mkdir()
                    previous, incoming = incoming, previous
                put(source / previous, "prior Dropbox bytes")
                put(source / "a-sibling", "prior sibling")
                item_id = add(name, "backup", source)
                job(item_id)
                (source / previous).unlink()
                if previous_kind == "folder":
                    shape.rmdir()
                else:
                    shape.mkdir()
                put(source / incoming, "new source bytes")
                put(source / "a-sibling", "new sibling")
                managed = root / "Managed" / name
                # Sort the sibling first so an incremental check sees it before the collision.
                actions = ("reconcile", "incremental", "reconcile")
                for action in actions:
                    options = {"paths": ["a-sibling", str(incoming)]} if action == "incremental" else {}
                    failure = job(item_id, action, "failed", **options)["error"]
                    assert f"Dropbox destination at {managed / 'shape'}" in failure
                    assert "outside managed storage" in failure
                    assert (managed / previous).read_text() == "prior Dropbox bytes"
                    assert (managed / "a-sibling").read_text() == "prior sibling"
                    assert call(state_a, "recovery_folder", id=item_id) is None
                saved = (managed / "shape").rename(local / f"{name}-saved")
                saved_entry = saved / "child" if previous_kind == "folder" else saved
                job(item_id)
                assert saved_entry.read_text() == "prior Dropbox bytes"
                assert (managed / incoming).read_text() == "new source bytes"
            print("PASS backup file and folder collisions preserve both copies and unrelated files", flush=True)

            clean_source = directory("cleanup")
            (clean_source / "target/nested").mkdir(parents=True)
            put(clean_source / "target/nested/build-output", "old")
            clean_id = add("cleanup", "backup", clean_source)
            job(clean_id)
            put(clean_source / "target/nested/build-output", "new")
            job(clean_id)
            clean_dest = root / "Managed/cleanup/target"
            legacy = root / "Recovery" / clean_id / str(uuid.uuid4())
            (legacy / "nested").mkdir(parents=True)
            put(legacy / "nested/untracked", "preserve until reviewed")
            item = next(row["item"] for row in call(state_a, "list") if row["item"]["id"] == clean_id)
            item["exclusions"] = ["target"]
            call(state_a, "update_item", item=item)
            report = call(state_a, "scan_cleanup", include_excluded=True)
            candidates = {Path(row["path"]): row for row in report["versions"] if row["item"] == "cleanup"}
            assert candidates[legacy]["source"] is None
            assert candidates[clean_dest]["managed_backup"]
            assert any(row["source"] == "target/nested/build-output" and row["excluded"] for row in candidates.values())
            assert not any(row.get("managed_backup") for row in call(state_a, "scan_cleanup", include_excluded=False)["versions"])
            row = candidates[clean_dest]
            assert call(state_a, "review_cleanup_version", path=row["path"], identity=row["identity"]) == row["path"]
            call(state_a, "review_cleanup_version", ok=False, path=row["path"], identity="stale")
            call(state_a, "review_cleanup_version", ok=False, path=str(clean_dest.parent), identity=row["identity"])
            for _ in range(130):
                (legacy.parent / str(uuid.uuid4())).mkdir()
            plan = call(state_a, "plan_cleanup")
            assert plan["preview_available"]
            assert plan["preview_search_available"]
            assert plan["groups"]["untracked"]["count"] == 131
            assert plan["groups"]["excluded_backup"]["count"] == 1
            assert plan["groups"]["excluded_recovery"]["count"] == 1
            late = legacy.parent / str(uuid.uuid4())
            late.mkdir()
            preview = call(state_a, "cleanup_preview", token=plan["token"],
                           category="excluded_backup", after=0)
            assert preview["paths"] == [str(clean_dest)] and preview["done"]
            earlier = next(str(path) for path, entry in candidates.items()
                           if entry["source"] == "target/nested/build-output")
            preview = call(state_a, "cleanup_preview", token=plan["token"],
                           category="excluded_recovery", after=0)
            assert preview["paths"] == [earlier] and preview["done"]
            previewed = []
            cursor = 0
            for count in (64, 64, 3):
                page = call(state_a, "cleanup_preview", token=plan["token"],
                            category="untracked", after=cursor)
                assert len(page["paths"]) == count and page["next"] > cursor
                assert page["done"] == (count == 3)
                previewed.extend(page["paths"])
                cursor = page["next"]
            assert len(set(previewed)) == 131 and str(legacy) in previewed
            assert str(late) not in previewed and str(clean_dest) not in previewed and earlier not in previewed
            filtered = call(state_a, "cleanup_preview", token=plan["token"], category="untracked",
                            after=0, query="/Recovery/")
            assert filtered["paths"] == previewed[:64] and filtered["total"] == 131 and not filtered["done"]
            continuation = call(state_a, "cleanup_preview", token=plan["token"], category="untracked",
                                after=filtered["next"], query="/Recovery/")
            assert continuation["paths"] == previewed[64:128] and "total" not in continuation
            other_case = call(state_a, "cleanup_preview", token=plan["token"], category="untracked",
                              after=0, query="/RECOVERY/")
            assert other_case == {"paths": [], "next": 0, "done": True, "total": 0}
            assert "Choose a cleanup category" in call(
                state_a, "cleanup_preview", ok=False, token=plan["token"], category="history", after=0)
            excluded_groups = ["excluded_backup", "excluded_recovery"]
            excluded = call(state_a, "cleanup_batch", token=plan["token"], categories=excluded_groups, after=0)
            assert excluded["done"] and excluded["skipped"] == 0 and len(excluded["paths"]) == 2
            assert str(clean_dest) in excluded["paths"] and str(legacy) not in excluded["paths"]
            put(clean_dest / "nested/build-output", "edit")
            put(legacy / "nested/added", "added after scanning")
            preview = call(state_a, "cleanup_preview", token=plan["token"],
                           category="excluded_backup", after=0)
            assert preview["paths"] == [str(clean_dest)], "preview must remain the scan's exact list"
            assert "changed" in call(state_a, "review_cleanup_version", ok=False,
                                     path=row["path"], identity=row["identity"])
            edited = call(state_a, "cleanup_batch", token=plan["token"], categories=excluded_groups, after=0)
            assert edited["done"] and edited["skipped"] == 1 and len(edited["paths"]) == 1
            assert str(clean_dest) not in edited["paths"]
            first_batch = call(state_a, "cleanup_batch", token=plan["token"], categories=["untracked"], after=0)
            second_batch = call(state_a, "cleanup_batch", token=plan["token"],
                                categories=["untracked"], after=first_batch["next"])
            assert not first_batch["done"] and len(first_batch["paths"]) + first_batch["skipped"] == 128
            assert second_batch["done"] and len(second_batch["paths"]) + second_batch["skipped"] == 3
            assert first_batch["skipped"] + second_batch["skipped"] == 1
            assert not set(first_batch["paths"]).intersection(second_batch["paths"])
            assert str(late) not in first_batch["paths"] + second_batch["paths"]
            assert str(legacy) not in first_batch["paths"] + second_batch["paths"]
            call(state_a, "cleanup_batch", ok=False, token="stale", categories=excluded_groups, after=0)
            report = call(state_a, "scan_cleanup", include_excluded=True)
            row = next(row for row in report["versions"] if row["path"] == str(clean_dest))
            old_token = plan["token"]
            plan = call(state_a, "plan_cleanup")
            assert "Scan Cleanup again before reviewing items" in call(
                state_a, "cleanup_preview", ok=False, token=old_token, category="untracked", after=0)
            item["exclusions"] = []
            call(state_a, "update_item", item=item)
            assert "exclusion" in call(state_a, "review_cleanup_version", ok=False, path=row["path"], identity=row["identity"])
            changed = call(state_a, "cleanup_batch", token=plan["token"], categories=excluded_groups, after=0)
            assert changed["paths"] == [] and changed["skipped"] == 2

            assert legacy.is_dir() and clean_dest.is_dir()
            if args.local_fixture:
                item["exclusions"] = ["target"]
                call(state_a, "update_item", item=item)
                linked_source = directory("cleanup-linked-destination")
                (linked_source / "target").mkdir()
                put(linked_source / "target/only", "must stay outside the managed root")
                linked_id = add("cleanup-linked-destination", "backup", linked_source)
                job(linked_id)
                linked_item = next(row["item"] for row in call(state_a, "list") if row["item"]["id"] == linked_id)
                linked_item["exclusions"] = ["target"]
                call(state_a, "update_item", item=linked_item)
                planned = call(state_a, "plan_cleanup")
                assert planned["groups"]["excluded_backup"]["count"] == 2
                managed = root / "Managed"
                linked = managed / "cleanup-linked-destination"
                parked = local / "parked-cleanup-copy"
                linked.rename(parked)
                linked.symlink_to(parked, target_is_directory=True)
                batch = call(state_a, "cleanup_batch", token=planned["token"], categories=["excluded_backup"], after=0)
                assert batch["paths"] == [str(clean_dest)] and batch["skipped"] == batch["skipped_backups"] == 1
                after_link = call(state_a, "plan_cleanup")
                assert after_link["groups"]["excluded_backup"]["count"] == after_link["skipped_backups"] == 1
                preview = call(state_a, "cleanup_preview", token=after_link["token"],
                               category="excluded_backup", after=0)
                assert preview["paths"] == [str(clean_dest)]
                assert (parked / "target/only").read_text() == "must stay outside the managed root"
                moved_managed = managed.with_name("moved-managed")
                managed.rename(moved_managed)
                try:
                    managed.symlink_to(moved_managed, target_is_directory=True)
                    assert "Symbolic link" in call(state_a, "plan_cleanup", ok=False)
                    assert "Symbolic link" in call(
                        state_a, "cleanup_batch", ok=False, token=after_link["token"],
                        categories=["excluded_backup"], after=0)
                finally:
                    if managed.is_symlink():
                        managed.unlink()
                    moved_managed.rename(managed)
                    linked.unlink()
                    parked.rename(linked)
            assert call(state_a, "compact_database")["unused_bytes"] == 0
            assert call(state_a, "job_details", job=first_job["id"])
            print("PASS cleanup inventory, legacy copies, excluded backup validation and database compaction", flush=True)

            reference_history = root / "Recovery" / str(uuid.uuid4())
            referenced_version = reference_history / str(uuid.uuid4())
            other_version = reference_history / str(uuid.uuid4())
            for version in (referenced_version, other_version):
                version.mkdir(parents=True)
                put(version / "document", "Recovery reference fixture")
            initial_versions = {Path(row["path"]): row for row in
                                call(state_a, "scan_cleanup", include_excluded=True)["versions"]}
            assert not initial_versions[referenced_version]["protected"]
            plan = call(state_a, "plan_cleanup")
            assert plan["reference_protection"]
            reference_path = referenced_version / "document"
            id_recovery_reference = add("recovery-reference", "reference", destination=reference_path.relative_to(dropbox))
            call(state_a, "enable", id=id_recovery_reference, enabled=False)
            assert "Dropbox Reference" in call(state_a, "review_cleanup_version", ok=False,
                path=str(referenced_version), identity=initial_versions[referenced_version]["identity"])
            after, eligible = 0, set()
            while True:
                batch = call(state_a, "cleanup_batch", token=plan["token"], categories=["untracked"], after=after)
                eligible.update(map(Path, batch["paths"]))
                if batch["done"]:
                    break
                after = batch["next"]
            assert other_version in eligible and referenced_version not in eligible
            protections = {Path(row["path"]): row.get("protected", False) for row in
                           call(state_a, "scan_cleanup", include_excluded=True)["versions"]}
            assert protections[referenced_version] and not protections[other_version]
            call(state_a, "remove", id=id_recovery_reference)
            id_recovery_reference = add("recovery-history", "reference", destination=reference_history.relative_to(dropbox))
            protections = {Path(row["path"]): row.get("protected", False) for row in
                           call(state_a, "scan_cleanup", include_excluded=True)["versions"]}
            assert protections[referenced_version] and protections[other_version]
            for version in (referenced_version, other_version):
                assert (version / "document").read_text() == "Recovery reference fixture"
            call(state_a, "remove", id=id_recovery_reference)
            shutil.rmtree(reference_history)
            print("PASS Cleanup protection for suspended, new and ancestor Dropbox References", flush=True)

            project = directory("project")
            put(project / ".ignore.tmp", "excluded")
            (project / ".build").mkdir()
            put(project / ".build" / "binary", "build output")
            (project / ".build" / "release[old]").symlink_to("binary")
            put(project / ".build" / "releaseo", "similarly named regular file")
            put(project / "@source", "ordinary source")
            (project / "empty").mkdir()
            outside = local / "external.txt"
            put(outside, "outside the managed directory")
            (project / "external").symlink_to(outside)
            project_id = add("project", "backup", project, exclusions=["*.tmp"])
            assert "Unsupported file" in job(project_id, outcome="failed")["error"]
            check = job(project_id, "preflight")
            assert check["result"]["count"] == 2
            assert check["result"]["archive_blockers"] == 0
            assert {entry["path"] for entry in check["result"]["issues"]} == {".build/release[old]", "external"}
            compressed = Path(job(project_id, "compressed_backup")["result"]["archive"])
            assert compressed.is_relative_to(root) and compressed.name.endswith(".tar.gz")
            assert not (root / "Managed/project").exists()
            with tarfile.open(compressed, "r:gz") as archive:
                assert archive.getmember("./project/external").issym()
                assert archive.getmember("./project/external").linkname == str(outside)
                assert archive.getmember("./project/.build/release[old]").linkname == "binary"
                assert archive.getmember("./project/empty").isdir()
                assert archive.extractfile("./project/@source").read() == b"ordinary source"
                assert not any(name.endswith(".tmp") for name in archive.getnames())
            os.mkfifo(project / "fifo")
            check = job(project_id, "preflight")
            assert check["result"]["archive_blockers"] == 1
            assert "Unsupported file type" in job(project_id, "compressed_backup", "failed")["error"]
            assert list(compressed.parent.glob("*.tar.gz")) == [compressed]
            for path in (".build/release[old]", "external", "fifo"):
                call(state_a, "exclude_path", id=project_id, scan=check["id"], path=path)
            assert job(project_id, "preflight")["result"]["count"] == 0
            job(project_id)
            assert (root / "Managed/project/.build/releaseo").read_text() == "similarly named regular file"
            assert not (root / "Managed/project/.build/release[old]").exists()
            assert (project / "external").is_symlink()
            print("PASS source checks, exact exclusions, compressed backups and preserved symbolic links", flush=True)

            workspace = directory("workspace")
            for folder in (workspace / "node_modules", workspace / "packages/demo/node_modules"):
                dependency_bins = folder / ".bin"
                dependency_bins.mkdir(parents=True)
                put(folder / "payload", "dependency")
                (dependency_bins / "first").symlink_to("../payload")
                (dependency_bins / "second").symlink_to("../payload")
            put(workspace / "node_modules-notes", "include similarly named source")
            workspace_id = add("workspace", "backup", workspace)
            workspace_check = job(workspace_id, "preflight")
            assert workspace_check["result"]["count"] == 4
            scan = workspace_check["id"]
            call(state_a, "exclude_path", ok=False, id=workspace_id, scan=scan,
                 path="node_modules/.bin/first", folder="node_modules-notes")
            updated = call(state_a, "exclude_path", id=workspace_id, scan=scan,
                           path="node_modules/.bin/first", folder="node_modules")["item"]
            assert updated["exclusions"] == ["node_modules"]
            assert job(workspace_id, "preflight")["result"]["count"] == 2
            updated["exclusions"] = ["**/node_modules"]
            call(state_a, "update_item", item=updated)
            assert job(workspace_id, "preflight")["result"]["count"] == 0
            job(workspace_id)
            workspace_remote = root / "Managed/workspace"
            assert (workspace_remote / "node_modules-notes").read_text() == "include similarly named source"
            assert not (workspace_remote / "node_modules").exists()
            assert not (workspace_remote / "packages/demo/node_modules").exists()
            print("PASS folder exclusions and dependency globs at multiple depths", flush=True)

            sync = directory("sync")
            put(sync / "shared", "initial")
            id_sync = add("sync", "sync", sync, exclusions=["shape/excluded-link"])
            job(id_sync)
            sync_remote = root / "Managed/sync/shared"
            job(id_sync, "verify")
            put(sync_remote.with_name("dropbox-only"), "extra Dropbox copy")
            assert "Verification found differences" in job(id_sync, "verify", "failed")["error"]
            sync_remote.with_name("dropbox-only").unlink()
            sync_remote.with_name("empty").mkdir()
            job(id_sync, "verify", "failed")
            sync_remote.with_name("empty").rmdir()
            missing_sync = sync.rename(local / "missing-sync-source")
            assert "Could not verify the local source" in job(id_sync, "verify", "failed")["error"]
            missing_sync.rename(sync)
            job(id_sync, "verify")
            put(sync_remote, "cloud edit")
            job(id_sync)
            assert (sync / "shared").read_text() == "cloud edit"
            for choice in ("local", "dropbox", "both", "manual"):
                put(sync / "shared", f"local-{choice}")
                put(sync_remote, f"dropbox-{choice}")
                job(id_sync)
                conflict, = call(state_a, "conflicts", id=id_sync)
                assert Path(conflict["versions"]["preserved"]).read_text() == f"dropbox-{choice}"
                if choice == "local":
                    snapshot = call(state_a, "dashboard", selected=id_sync)
                    assert snapshot["status"]["dashboard_snapshot"]
                    assert snapshot["status"]["environment"] == call(state_a, "status")["environment"]
                    assert snapshot["items"] == call(state_a, "list")
                    assert snapshot["jobs"] == call(state_a, "jobs")
                    assert snapshot["conflicts"] == [conflict]
                    assert call(state_a, "dashboard")["conflicts"] == []
                if choice == "manual":
                    job(id_sync, "resolve", "failed", path="shared", choice=choice)
                    put(sync / "shared", "manually reconciled")
                    put(sync_remote, "manually reconciled")
                job(id_sync, "resolve", path="shared", choice=choice)
                assert (sync / "shared").read_text() == sync_remote.read_text()
                assert not call(state_a, "conflicts", id=id_sync)

            local_shape = sync / "shape"
            remote_shape = sync_remote.with_name("shape")
            put(local_shape, "original file")
            job(id_sync)
            local_shape.unlink()
            local_shape.mkdir()
            put(local_shape / "nested", "local child")
            remote_shape.unlink()
            job(id_sync)
            conflict, = call(state_a, "conflicts", id=id_sync)
            assert conflict["path"] == "shape" and conflict["versions"]["local"] == "directory"
            assert not remote_shape.exists()
            assert (Path(conflict["versions"]["preserved"]) / "nested").read_text() == "local child"
            for choice in ("local", "dropbox", "both"):
                action = {"kind": "resolve", "path": "shape", "choice": choice}
                assert "Resolved Manually" in call(state_a, "plan", ok=False, id=id_sync, action=action)
            action = {"kind": "resolve", "path": "shape", "choice": "dropbox"}
            queued = call(state_a, "queue", id=id_sync, action=action)
            assert "Resolved Manually" in finished_job(queued, "failed")["error"]
            assert (local_shape / "nested").read_text() == "local child"
            assert not remote_shape.exists()

            remote_shape.mkdir()
            put(remote_shape / "nested", "remote child")
            (local_shape / "excluded-link").symlink_to(sync / "shared")
            job(id_sync)
            assert call(state_a, "conflicts", id=id_sync) == [conflict]
            assert (local_shape / "nested").read_text() == "local child"
            assert (remote_shape / "nested").read_text() == "remote child"
            failed = job(id_sync, "resolve", "failed", path="shape", choice="manual")
            assert "match in both locations" in failed["error"]
            assert call(state_a, "conflicts", id=id_sync) == [conflict]
            put(remote_shape / "nested", "local child")
            call(state_a, "retry", job=failed["id"])
            finished_job(failed["id"], "completed")
            assert not call(state_a, "conflicts", id=id_sync)
            put(local_shape / "nested", "after resolution")
            job(id_sync)
            assert (remote_shape / "nested").read_text() == "after resolution"
            assert (local_shape / "excluded-link").is_symlink()
            assert not (remote_shape / "excluded-link").is_symlink()

            for name, manual in (("stale-shape", True), ("removed-shape", False)):
                local_parent = sync / name
                remote_parent = sync_remote.with_name(name)
                local_parent.mkdir()
                put(local_parent / "included", "shared child")
                job(id_sync)
                put(local_parent / "conflict", "local child")
                put(remote_parent / "conflict", "Dropbox child")
                job(id_sync)
                recorded, = call(state_a, "conflicts", id=id_sync)
                assert recorded["path"] == f"{name}/conflict"
                preserved = Path(recorded["versions"]["preserved"])
                if manual:
                    excluded = f"{name}/later-excluded"
                    put(sync / excluded, "local excluded conflict")
                    put(sync_remote.parent / excluded, "Dropbox excluded conflict")
                    job(id_sync)
                    excluded_record = next(conflict for conflict in call(state_a, "conflicts", id=id_sync)
                                           if conflict["path"] == excluded)
                    original_policy = next(row["item"] for row in call(state_a, "list")
                                           if row["item"]["id"] == id_sync)
                    updated = dict(original_policy, exclusions=[*original_policy["exclusions"], excluded])
                    call(state_a, "update_item", item=updated)
                    job(id_sync)
                    assert excluded_record in call(state_a, "conflicts", id=id_sync)
                    manual_child = {"kind": "resolve", "path": excluded, "choice": "manual"}
                    assert "Remove the exclusion" in call(state_a, "plan", ok=False,
                                                          id=id_sync, action=manual_child)
                    excluded_job = call(state_a, "queue", id=id_sync, action=manual_child)
                    assert "Remove the exclusion" in finished_job(excluded_job, "failed")["error"]
                    assert (sync / excluded).read_text() == "local excluded conflict"
                    assert (sync_remote.parent / excluded).read_text() == "Dropbox excluded conflict"

                shutil.rmtree(local_parent)
                if manual:
                    put(local_parent, "matching replacement")
                    sibling = f"{name}-sibling"
                    put(sync / sibling, "local sibling")
                    put(sync_remote.with_name(sibling), "Dropbox sibling")
                    job(id_sync)
                    assert {conflict["path"] for conflict in call(state_a, "conflicts", id=id_sync)} == {
                        name, f"{name}/conflict", sibling, excluded,
                    }
                    shutil.rmtree(remote_parent)
                    put(remote_parent, "matching replacement")
                    job(id_sync, "resolve", path=name, choice="manual")
                    assert {conflict["path"] for conflict in call(state_a, "conflicts", id=id_sync)} == {
                        sibling, excluded,
                    }
                    put(sync_remote.with_name(sibling), "local sibling")
                    job(id_sync)
                    assert call(state_a, "conflicts", id=id_sync) == [excluded_record]
                    call(state_a, "update_item", item=original_policy)
                else:
                    shutil.rmtree(remote_parent)
                job(id_sync)
                assert not call(state_a, "conflicts", id=id_sync)
                assert preserved.read_text() == "Dropbox child"
                if manual:
                    assert Path(excluded_record["versions"]["preserved"]).read_text() == "Dropbox excluded conflict"

            sync_remote.unlink()
            (sync / "dir").mkdir()
            put(sync / "dir/nested", "nested")
            job(id_sync)
            assert (root / "Managed/sync/dir/nested").exists()
            shutil.rmtree(sync / "dir")
            job(id_sync)
            assert not (root / "Managed/sync/dir").exists()
            assert not (sync / "shared").exists()
            job(id_sync, "transition", mode="backup")
            print("PASS two-way sync, file and folder conflicts, recoverable deletion and transition", flush=True)

            link = directory("link")
            put(link / "image", "image")
            id_link = add("link", "linked", link)
            job(id_link)
            assert link.is_symlink() and (link / "image").read_text() == "image"
            link.unlink()
            job(id_link)
            assert link.is_symlink()
            retained_link = link.with_name(f".dropboxmate-original-{id_link}")
            assert retained_link.exists()
            job(id_link, "release_linked_original")
            assert not retained_link.exists()
            job(id_link, "unlink")
            assert link.is_dir() and not link.is_symlink()
            assert (link / "image").read_text() == "image"
            assert (root / "Managed/link/image").read_text() == "image"
            link_remove = directory("link-remove")
            put(link_remove / "file", "keep Dropbox copy")
            remove_identifier = add("link-remove", "linked", link_remove)
            job(remove_identifier)
            job(remove_identifier, "unmanage", remove_link=True, restore_original=False)
            assert not os.path.lexists(link_remove) and (root / "Managed/link-remove/file").exists()
            print("PASS linked storage, retained-copy release, link removal and verified reversal", flush=True)

            linked_transition = directory("linked-transition")
            put(linked_transition / "file", "linked original")
            linked_transition_id = add("linked-transition", "linked", linked_transition, destination="transition")
            job(linked_transition_id)
            linked_target = root / "Managed/transition"
            archive_transition = directory("archive-transition")
            put(archive_transition / "file", "archived original")
            archive_transition_id = add("archive-transition", "archive", archive_transition, destination="transition")
            job(archive_transition_id)
            archive_target = root / "Archives/transition"

            def rejected_transition(identifier, mode, overlapping_item):
                """Check both the preview and a queued request without a preview."""
                action = {"kind": "transition", "mode": mode}
                message = f"Overlaps managed item {overlapping_item}"
                assert message in call(state_a, "plan", ok=False, id=identifier, action=action)
                queued = call(state_a, "queue", id=identifier, action=action)
                assert message in finished_job(queued, "failed")["error"]

            rejected_transition(linked_transition_id, "archive", "archive-transition")
            assert linked_transition.readlink() == linked_target
            job(linked_transition_id)
            job(archive_transition_id, "commit_archive", cloud_confirmed=True)
            rejected_transition(archive_transition_id, "backup", "linked-transition")
            assert not archive_transition.exists()
            assert (linked_target / "file").read_text() == "linked original"
            assert (archive_target / "file").read_text() == "archived original"
            modes = {row["item"]["id"]: row["item"]["mode"] for row in call(state_a, "list")}
            assert modes[linked_transition_id] == "linked"
            assert modes[archive_transition_id] == "archive"

            new_linked = directory("new-transition")
            put(new_linked / "file", "transition bytes")
            new_linked_id = add("new-transition", "linked", new_linked, deletion="mirror")
            job(new_linked_id)
            new_archive = root / "Archives/new-transition"
            action = {"kind": "transition", "mode": "archive"}
            plan = call(state_a, "plan", id=new_linked_id, action=action)
            assert Path(plan["destination"]) == new_archive
            put(new_archive, "unregistered Dropbox file")
            message = f"{new_archive} contains a file where the source contains a folder"
            assert message in call(state_a, "plan", ok=False, id=new_linked_id, action=action)
            queued = call(state_a, "queue", id=new_linked_id, action=action)
            assert message in finished_job(queued, "failed")["error"]
            assert new_linked.readlink() == root / "Managed/new-transition"
            saved_occupant = new_archive.rename(local / "saved-transition-occupant")
            assert saved_occupant.read_text() == "unregistered Dropbox file"
            new_archive.mkdir()
            occupied_child = new_archive / "file"
            occupied_child.mkdir()
            put(occupied_child / "nested", "unregistered Dropbox folder contents")
            put(new_archive / "earlier", "untracked archive bytes")
            failed = job(new_linked_id, "transition", "failed", mode="archive")
            assert f"Dropbox destination at {occupied_child}" in failed["error"]
            assert call(state_a, "job_details", job=failed["id"]) == []
            assert new_linked.readlink() == root / "Managed/new-transition"
            assert (occupied_child / "nested").read_text() == "unregistered Dropbox folder contents"
            assert (new_linked / "file").read_text() == "transition bytes"
            assert not list(local.glob(f".dropboxmate-unlink-{new_linked_id}-*"))
            saved_folder = occupied_child.rename(local / "saved-transition-folder")
            put(occupied_child, "earlier archive copy")
            result = job(new_linked_id, "transition", mode="archive")
            archive_row = next(row for row in call(state_a, "list") if row["item"]["id"] == new_linked_id)
            assert archive_row["status"]["local_verified"] == archive_row["last_run"]
            assert archive_row["status"]["cloud_confirmed"] is None
            assert not new_linked.is_symlink()
            assert (new_linked / "file").read_text() == "transition bytes"
            assert (root / "Managed/new-transition/file").read_text() == "transition bytes"
            assert (new_archive / "file").read_text() == "transition bytes"
            assert (new_archive / "earlier").read_text() == "untracked archive bytes"
            assert (saved_folder / "nested").read_text() == "unregistered Dropbox folder contents"
            history = call(state_a, "recovery_folder", id=new_linked_id)
            assert next(Path(history).glob("*/file")).read_text() == "earlier archive copy"
            transfers = call(state_a, "job_details", job=result["id"])
            assert any(Path(row["path"]) == new_linked / "file" for row in transfers)
            assert not any(".dropboxmate-unlink-" in row["path"] for row in transfers)
            plan = call(state_a, "plan", id=new_linked_id, action={"kind": "transition", "mode": "backup"})
            assert Path(plan["destination"]) == root / "Managed/new-transition"
            job(new_linked_id, "transition", mode="backup")
            assert (new_linked / "file").read_text() == "transition bytes"
            assert (root / "Managed/new-transition/file").read_text() == "transition bytes"
            assert (new_archive / "file").read_text() == "transition bytes"
            job(new_linked_id, "transition", mode="archive")
            saved_source = new_linked.rename(local / "saved-transition-source")
            new_linked.symlink_to(root / "Managed/new-transition", target_is_directory=True)
            job(new_linked_id, "transition", mode="linked")
            assert new_linked.readlink() == root / "Managed/new-transition"
            assert (saved_source / "file").read_text() == "transition bytes"
            print("PASS transition rejects registered overlaps and incompatible destinations before changing sources", flush=True)

            archive = directory("archive")
            put(archive / "record", "archive")
            id_archive = add("archive", "archive", archive)
            job(id_archive)
            assert archive.exists()
            job(id_archive, "commit_archive", "failed", cloud_confirmed=False)
            put(archive / "record", "changed")
            job(id_archive, "commit_archive", "failed", cloud_confirmed=True)
            assert (archive / "record").read_text() == "changed"
            job(id_archive)
            job(id_archive, "commit_archive", cloud_confirmed=True)
            assert not archive.exists()
            job(id_archive, "commit_archive", cloud_confirmed=True)
            assert not archive.exists()
            plan = call(state_a, "plan", id=id_archive, action={"kind": "transition", "mode": "backup"})
            assert Path(plan["destination"]) == root / "Managed/archive"
            job(id_archive, "transition", mode="backup")
            assert (archive / "record").read_text() == "changed"
            backup_status = next(row["status"] for row in call(state_a, "list") if row["item"]["id"] == id_archive)
            assert backup_status["local_verified"] is None and backup_status["cloud_confirmed"] is None
            partial = directory("partial-archive")
            put(partial / "included", "archived bytes")
            put(partial / "omitted", "local-only bytes")
            partial_id = add("partial-archive", "archive", partial, exclusions=["omitted"])
            job(partial_id)
            release = {"kind": "commit_archive", "cloud_confirmed": True}
            preview_error = call(state_a, "plan", ok=False, id=partial_id, action=release)
            assert "Archive contains exclusions" in preview_error and "run the archive again" in preview_error
            queued_release = call(state_a, "queue", id=partial_id, action=release)
            rejected = finished_job(queued_release, "failed")
            assert "Archive contains exclusions" in rejected["error"]
            assert (partial / "omitted").read_text() == "local-only bytes"
            partial_copy = root / "Archives/partial-archive"
            assert (partial_copy / "included").read_text() == "archived bytes"
            assert not (partial_copy / "omitted").exists()

            retained_archive = directory("archive-with-retained-files")
            put(retained_archive / "current", "current source")
            put(retained_archive / "earlier", "preserved archive entry")
            retained_archive_id = add("archive-with-retained-files", "archive", retained_archive)
            job(retained_archive_id)
            (retained_archive / "earlier").unlink()
            job(retained_archive_id)
            job(retained_archive_id, "verify")
            refused = job(retained_archive_id, "commit_archive", "failed", cloud_confirmed=True)
            assert "additional files or folders" in refused["error"]
            assert (retained_archive / "current").read_text() == "current source"
            retained_copy = root / "Archives/archive-with-retained-files"
            assert (retained_copy / "earlier").read_text() == "preserved archive entry"

            reference_path = root / "reference.txt"
            put(reference_path, "Dropbox only")
            id_ref = add("reference", "reference", destination=namespace / "reference.txt")
            job(id_ref)
            job(id_ref, "restore", target=str(local / "reference-copy"))
            assert (local / "reference-copy").read_text() == "Dropbox only"
            second_reference = root / "second-reference.txt"
            remap = dict(kind="remap_reference", destination=str(namespace / second_reference.name))
            assert "Choose an existing Dropbox location" in call(state_a, "plan", ok=False, id=id_ref, action=remap)
            occupied = dict(remap, destination=str(namespace / "Managed/backup"))
            assert "Overlaps managed item backup" in call(state_a, "plan", ok=False, id=id_ref, action=occupied)
            put(second_reference, "remapped")
            review = call(state_a, "plan", id=id_ref, action=remap)
            assert Path(review["destination"]) == reference_path
            assert Path(review["reference_target"]) == second_reference
            second_reference.unlink()
            stale = call(state_a, "queue", id=id_ref, action=remap)
            assert "Choose an existing Dropbox location" in finished_job(stale, "failed")["error"]
            assert reference_path.read_text() == "Dropbox only"
            reference = next(row["item"] for row in call(state_a, "list") if row["item"]["id"] == id_ref)
            assert Path(reference["destination"]) == namespace / reference_path.name
            put(second_reference, "remapped")
            job(id_ref, "remap_reference", destination=remap["destination"])
            converted = local / "converted-reference.txt"
            job(id_ref, "convert_reference", mode="backup", target=str(converted), destination="converted-reference.txt")
            assert converted.read_text() == "remapped"
            assert (root / "Managed/converted-reference.txt").read_text() == "remapped"
            call(state_a, "remove", id=id_ref)
            assert reference_path.read_text() == "Dropbox only"
            assert second_reference.read_text() == "remapped"
            ref_archive = add("reference-archive", "reference", destination=namespace / reference_path.name)
            archive_source = local / "archive-from-reference.txt"
            job(ref_archive, "convert_reference", mode="archive", target=str(archive_source),
                destination=archive_source.name)
            archive_row = next(row for row in call(state_a, "list") if row["item"]["id"] == ref_archive)
            assert archive_row["status"]["local_verified"] == archive_row["last_run"]
            assert archive_row["status"]["cloud_confirmed"] is None
            assert archive_source.read_text() == reference_path.read_text() == "Dropbox only"
            print("PASS cloud-confirmation guard, archive recovery, reference and unmanage", flush=True)

            if os.geteuid() != 0:
                def unmanage_attempt(number, attempts):
                    """Wait for a specific Unmanage attempt to finish."""
                    return wait(lambda: next((row for row in call(state_a, "jobs")
                                              if row["id"] == number and row["attempts"] == attempts
                                              and row["state"] in ("completed", "failed")), None),
                                f"Unmanage attempt {attempts} did not finish")

                for mode, remove_link in (("linked", True), ("linked", False), ("archive", False)):
                    name = f"unmanage-{mode}-{'remove-link' if remove_link else 'restore'}"
                    local_path = directory(name)
                    put(local_path / "file", "verified copy")
                    item_id = add(name, mode, local_path)
                    job(item_id)
                    if mode == "archive":
                        job(item_id, "commit_archive", cloud_confirmed=True)
                    copy = root / ("Archives" if mode == "archive" else "Managed") / name / "file"
                    retained = local_path.with_name(f".dropboxmate-original-{item_id}")
                    devices = root / ".dropboxmate/devices"
                    if remove_link:
                        call(state_a, "pause", paused=True)
                        collision = call(state_a, "queue", id=item_id,
                                         action={"kind": "unmanage", "remove_link": True, "restore_original": False})
                        holding = local_path.with_name(f".dropboxmate-unmanage-{item_id}-{collision}")
                        put(holding, "unrelated entry")
                        call(state_a, "pause", paused=False)
                        rejected = unmanage_attempt(collision, 1)
                        assert rejected["state"] == "failed" and "File exists" in rejected["error"]
                        assert local_path.is_symlink() and holding.read_text() == "unrelated entry"
                        item_row = next(row for row in call(state_a, "list") if row["item"]["id"] == item_id)
                        assert item_row["status"]["pending_unmanage_job"] is None
                        job(item_id, "verify")
                        setting = next(row["item"] for row in call(state_a, "list")
                                       if row["item"]["id"] == item_id)
                        earlier_policy = job(item_id, "update_policy", "failed",
                                             item=dict(setting, destination="incorrect"))["id"]
                    previous = call(state_a, "inspect_configuration")
                    devices.chmod(0o500)
                    try:
                        failed = job(item_id, "unmanage", "failed",
                                     remove_link=remove_link, restore_original=not remove_link)
                        assert "Retry Unmanage" in failed["error"] and "Permission denied" in failed["error"]
                    finally:
                        devices.chmod(0o700)
                    assert call(state_a, "inspect_configuration") == previous
                    if remove_link:
                        head_path = root / ".dropboxmate/manifest.json"
                        history = root / ".dropboxmate/history"
                        delayed = history / f'{previous["revision"]}.json'
                        saved_history = delayed.rename(local / "delayed-unmanage-revision.json")
                        call(state_a, "recover_configuration", revision=previous["revision"], keep_local=False)
                        revised = dict(previous, revision=str(uuid.uuid4()), parents=[previous["revision"]])
                        put(history / f'{revised["revision"]}.json', json.dumps(revised))
                        put(history / f'{revised["revision"]}_{previous["revision"]}.revision', "null")
                        put(head_path, json.dumps(revised))
                        blocked = call(state_a, "recover_configuration", ok=False,
                                       revision=revised["revision"], keep_local=False)
                        assert "pending Unmanage operation" in blocked
                        assert call(state_a, "status")["portable_revision"] == previous["revision"]
                        saved_history.rename(delayed)
                        call(state_a, "recover_configuration", revision=revised["revision"], keep_local=True)
                        history_time = failed["queued"] + 1
                        with closing(sqlite3.connect(state_a / "local.sqlite3")) as db:
                            db.executemany(
                                "INSERT INTO jobs(item,action,state,queued,attempts) VALUES (?,?,?,?,?)",
                                [("unmanage-history-fixture", '{"kind":"verify"}', "completed", history_time, 1)] * 251,
                            )
                            db.commit()
                    dashboard = call(state_a, "dashboard")
                    item_row = next(row for row in dashboard["items"] if row["item"]["id"] == item_id)
                    assert item_row["status"]["pending_unmanage_job"] == failed["id"]
                    assert sum(row["id"] == failed["id"] for row in dashboard["jobs"]) == 1
                    before = {row["id"] for row in call(state_a, "jobs") if row["item"] == item_id}
                    for command in ("plan", "queue"):
                        blocked = call(state_a, command, ok=False, id=item_id, action={"kind": "verify"})
                        assert "Retry Unmanage in Activity" in blocked
                    assert "Retry Unmanage in Activity" in call(state_a, "enable", ok=False, id=item_id, enabled=False)
                    assert "Retry Unmanage in Activity" in call(state_a, "remove", ok=False, id=item_id)
                    assert {row["id"] for row in call(state_a, "jobs") if row["item"] == item_id} == before
                    if remove_link:
                        assert not os.path.lexists(local_path)
                    else:
                        assert local_path.is_dir() and not local_path.is_symlink()
                        assert (local_path / "file").read_text() == "verified copy"
                        put(local_path / "file", "edited after restoration")
                    first.terminate()
                    first.wait(timeout=5)
                    first = start(state_a)
                    if remove_link:
                        wait(lambda: int(time.time()) > history_time, "retry must be newer than fixture history")
                        call(state_a, "retry", job=earlier_policy)
                    call(state_a, "retry", job=failed["id"])
                    finished = unmanage_attempt(failed["id"], 2)
                    assert finished["state"] == "completed", finished
                    assert not any(row["item"]["id"] == item_id for row in call(state_a, "list"))
                    assert copy.read_text() == "verified copy"
                    if mode == "linked":
                        assert (retained / "file").read_text() == "verified copy"
                    if remove_link:
                        assert not os.path.lexists(local_path)
                        assert holding.read_text() == "unrelated entry"
                        assert next(row for row in call(state_a, "jobs")
                                    if row["id"] == earlier_policy)["state"] == "cancelled"
                        assert finished["queued"] > history_time
                        with closing(sqlite3.connect(state_a / "local.sqlite3")) as db:
                            assert not db.execute("SELECT job FROM unmanage_path WHERE item=?", (item_id,)).fetchone()
                            db.execute("DELETE FROM jobs WHERE item=?", ("unmanage-history-fixture",))
                            db.commit()
                    else:
                        assert (local_path / "file").read_text() == "edited after restoration"
                print("PASS durable Unmanage retry after configuration publication fails", flush=True)

            paced = []
            for number in range(2):
                source = directory(f"paced-{number}")
                (source / "payload").write_bytes(b"x" * (4 * 1024 * 1024))
                paced.append(add(f"paced-{number}", "backup", source))
            preferences = call(state_a, "status")["preferences"]
            assert preferences["concurrent_jobs"] == 2
            call(state_a, "preferences", value=dict(preferences, transfer_mib_per_second=1))
            paced_jobs = [call(state_a, "queue", id=id_, action={"kind":"reconcile"}) for id_ in paced]
            def paced_running():
                """Check for concurrent execution and report early job failures."""
                rows = [row for row in call(state_a, "jobs") if row["id"] in paced_jobs]
                assert all(row["state"] not in ("failed", "recovery_required") for row in rows), rows
                return len(rows) == len(paced_jobs) and all(row["state"] == "running" for row in rows)

            wait(paced_running, "independent transfers never ran in parallel")
            call(state_a, "pause", paused=True)
            wait(lambda: all(any(row["id"] == id_ and row["state"] == "paused" for row in call(state_a, "jobs"))
                             for id_ in paced_jobs), "active transfers did not pause")
            # Jobs hold snapshots of their own items, while unrelated edits can be published.
            items = {row["item"]["id"]: row["item"] for row in call(state_a, "list")}
            edited = dict(items[identifier], name="Updated while other backups are paused")
            assert call(state_a, "update_item", item=edited)["item"] == edited
            assert not call(state_a, "enable", id=identifier, enabled=False)["enabled"]
            assert call(state_a, "enable", id=identifier, enabled=True)["enabled"]
            added = directory("added-during-backup")
            added_id = add("added-during-backup", "backup", added)
            manifest = call(state_a, "inspect_configuration")
            assert any(item["id"] == added_id for item in manifest["items"])
            assert next(item for item in manifest["items"] if item["id"] == identifier) == edited
            later_policy = dict(items[paced[1]], name="First queued edit")
            deferred = call(state_a, "update_item", item=later_policy)
            assert deferred["queued"] is True
            final_policy = dict(later_policy, name="Second queued edit")
            deferred_second = call(state_a, "update_item", item=final_policy)
            assert deferred_second["queued"] is True
            followup = call(state_a, "queue", id=paced[1], action={"kind":"reconcile"})
            queued = {row["id"]: row for row in call(state_a, "jobs")}
            for job_id in (deferred["job"], deferred_second["job"], followup):
                assert queued[job_id]["state"] == "queued"
            assert next(row["item"] for row in call(state_a, "list") if row["item"]["id"] == paced[1]) == items[paced[1]]
            assert "shared configuration" in call(state_a, "import", ok=False)
            call(state_a, "cancel", job=paced_jobs[0])
            wait(lambda: any(row["id"] == paced_jobs[0] and row["state"] == "cancelled" for row in call(state_a, "jobs")),
                 "paused transfer did not cancel")
            call(state_a, "pause", paused=False)
            wait(lambda: any(row["id"] == paced_jobs[1] and row["state"] == "completed" for row in call(state_a, "jobs")),
                 "paused transfer did not resume")
            for job_id in (deferred["job"], deferred_second["job"], followup):
                completed = wait(lambda: next((row for row in call(state_a, "jobs") if row["id"] == job_id
                                               and row["state"] in ("completed", "failed")), None), f"queued job {job_id}")
                assert completed["state"] == "completed", completed
            assert next(item for item in call(state_a, "inspect_configuration")["items"]
                        if item["id"] == paced[1]) == final_policy
            call(state_a, "preferences", value={"minimum_free_mib": 1_000_000_000})
            payload = directory("reserve")
            put(payload / "file", "reserve")
            reserve = add("reserve", "backup", payload)
            assert "reserve" in job(reserve, outcome="failed")["error"]
            compression = job(reserve, kind="compressed_backup", outcome="failed")
            assert "temporary disk space" in compression["error"]
            assert not list(state_a.glob("compressed-*"))
            call(state_a, "preferences", value={})
            job(reserve)
            assert (root / "Managed/reserve/file").read_text() == "reserve"
            print("PASS parallel operations, independent and queued policy edits, cancellation, pacing and disk reserve", flush=True)

            volume = directory("volume")
            for number in range(512):
                child = volume / f"group-{number // 32}"
                child.mkdir(exist_ok=True)
                put(child / f"file-{number}", f"entry {number}")
            with (volume / "sparse").open("wb") as sparse:
                sparse.seek(256 * 1024 * 1024 - 1)
                sparse.write(b"!")
            put(volume / "hard-link-original", "hard link")
            os.link(volume / "hard-link-original", volume / "hard-link-sibling")
            subprocess.run(["/usr/bin/xattr", "-w", "local.dropboxmate.test", "extended attribute", volume / "hard-link-original"], check=True)
            volume_id = add("volume", "backup", volume)
            volume_job = job(volume_id)
            volume_copy = root / "Managed/volume"
            assert len(list(volume_copy.glob("group-*/*"))) == 512
            assert (volume_copy / "sparse").stat().st_size == 256 * 1024 * 1024
            assert (volume_copy / "sparse").stat().st_blocks * 512 < 4 * 1024 * 1024
            assert subprocess.check_output(["/usr/bin/xattr", "-p", "local.dropboxmate.test", volume_copy / "hard-link-original"]).strip() == b"extended attribute"
            assert (volume_copy / "hard-link-original").stat().st_ino == (volume_copy / "hard-link-sibling").stat().st_ino
            assert volume_job["total_bytes"] >= 256 * 1024 * 1024
            late_file = volume / "group-15/file-511"
            put(late_file, "new late entry")
            changed_volume = job(volume_id)
            assert call(state_a, "job_details", job=changed_volume["id"]) == [
                {"path": str(late_file), "bytes": len("new late entry")}
            ]
            volume_record = next(row for row in call(state_a, "list") if row["item"]["id"] == volume_id)
            definition = volume_record["item"]
            definition["name"] = "Volume policy edited"
            definition["notifications"] = False
            assert call(state_a, "update_item", item=definition)["item"]["name"] == "Volume policy edited"
            print("PASS 512-file tree, 256 MiB sparse file, hard links, extended attributes and policy edits", flush=True)

            watch_volume = directory("watch-volume")
            watch = watch_volume / "watché"
            watch.mkdir()
            alternate_watch = watch_volume / "watche\u0301"
            registered_watch = alternate_watch if alternate_watch.exists() else watch
            put(watch / "first", "watch")
            watch_id = str(uuid.uuid4())
            watch_item = dict(id=watch_id, name="watch", source=str(registered_watch), destination="watch",
                              mode="backup", schedule={"kind": "continuous"})
            if args.local_fixture:
                previous = call(state_a, "inspect_configuration")
                devices = root / ".dropboxmate/devices"
                saved_devices = devices.with_name("fixture-saved-devices")
                devices.rename(saved_devices)
                devices.touch()
                try:
                    call(state_a, "add", item=watch_item, review_first=False, ok=False)
                    assert not any(row["item"]["id"] == watch_id for row in call(state_a, "list"))
                    assert not any(row["item"] == watch_id for row in call(state_a, "jobs"))
                    assert call(state_a, "inspect_configuration") == previous
                    assert not call(state_a, "status")["configuration_changed"]
                finally:
                    devices.unlink()
                    saved_devices.rename(devices)
            call(state_a, "add", item=watch_item, review_first=False)
            wait(lambda: any(row["item"] == watch_id and row["state"] == "completed" for row in call(state_a, "jobs")),
                 "continuous registration did not copy the existing source")
            assert (root / "Managed/watch/first").read_text() == "watch"
            put(watch / "first", "edited after the first copy")
            wait(lambda: (root / "Managed/watch/first").read_text() == "edited after the first copy",
                 "continuous registration missed an immediate source edit")
            wait(lambda: not any(row["item"] == watch_id and row["state"] in ("queued", "running")
                                 for row in call(state_a, "jobs")), "watch change did not settle")
            assert not call(state_a, "enable", id=watch_id, enabled=False)["enabled"]
            time.sleep(2.5)
            put(watch / "while-suspended", "catch up on activation")
            call(state_a, "pause", paused=True)
            assert call(state_a, "enable", id=watch_id, enabled=True)["enabled"]
            assert call(state_a, "enable", id=watch_id, enabled=True)["enabled"]
            activation = [row for row in call(state_a, "jobs") if row["item"] == watch_id and row["state"] == "queued"]
            assert len(activation) == 1 and activation[0]["action"]["kind"] == "reconcile"
            call(state_a, "pause", paused=False)
            wait(lambda: (root / "Managed/watch/while-suspended").is_file(), "continuous activation did not catch up")
            time.sleep(3)
            put(watch / "change", "watcher")
            wait(lambda: (root / "Managed/watch/change").exists(), "filesystem watcher did not copy")
            put(watch / "change", "incremental watcher")
            wait(lambda: (root / "Managed/watch/change").read_text() == "incremental watcher",
                 "watcher did not reconcile the modified file")
            assert any(row["item"] == watch_id and row["action"]["kind"] == "incremental"
                       for row in call(state_a, "jobs"))
            detached_volume = local / "detached-watch-volume"
            watch_volume.rename(detached_volume)
            time.sleep(3)
            put(detached_volume / watch.name / "change", "edited while volume was absent")
            detached_volume.rename(watch_volume)
            wait(lambda: (root / "Managed/watch/change").read_text() == "edited while volume was absent",
                 "restored continuous watch did not catch up")
            temporary_dropbox = directory("temporary-provider")
            provider_volume = directory("provider-volume")
            provider_source = provider_volume / "provider-watch"
            provider_source.mkdir()
            put(provider_source / "file", "before provider outage")
            provider_state = local / "provider"
            provider_service = start(provider_state)
            call(provider_state, "configure", dropbox=str(temporary_dropbox), namespace="DropBoxMate")
            provider_id = str(uuid.uuid4())
            call(provider_state, "add", review_first=False, item=dict(
                id=provider_id, name="Provider Watch", source=str(provider_source),
                destination="provider-watch", mode="backup", schedule={"kind": "continuous"},
            ))
            provider_copy = temporary_dropbox / "DropBoxMate/Managed/provider-watch/file"
            wait(provider_copy.is_file, "continuous provider test did not begin")
            provider_destination = provider_copy.parent
            saved_destination = local / "saved-destination"
            unrelated_destination = directory("unrelated-destination")
            put(unrelated_destination / "file", "unrelated bytes")
            provider_destination.rename(saved_destination)
            provider_destination.symlink_to(unrelated_destination)
            try:
                time.sleep(3)
                put(provider_source / "file", "edited while destination was invalid")
                time.sleep(3)
                assert (saved_destination / "file").read_text() == "before provider outage"
            finally:
                provider_destination.unlink()
                saved_destination.rename(provider_destination)
            wait(lambda: provider_copy.read_text() == "edited while destination was invalid",
                 "restored managed destination did not catch up")
            assert (unrelated_destination / "file").read_text() == "unrelated bytes"
            detached_provider = local / "detached-provider"
            temporary_dropbox.rename(detached_provider)
            try:
                time.sleep(3)
                put(provider_source / "file", "edited while Dropbox was absent")
                time.sleep(1)
            finally:
                detached_provider.rename(temporary_dropbox)
            wait(lambda: provider_copy.read_text() == "edited while Dropbox was absent",
                 "restored Dropbox directory did not catch up")
            refresh = call(provider_state, "queue", id=provider_id, action={"kind": "reconcile"})
            wait(lambda: any(row["id"] == refresh and row["state"] == "completed"
                             for row in call(provider_state, "jobs")), "provider watch refresh did not finish")
            temporary_dropbox.rename(detached_provider)
            try:
                put(provider_source / "file", "edited during a brief Dropbox move")
                time.sleep(1.1)
            finally:
                detached_provider.rename(temporary_dropbox)
            wait(lambda: provider_copy.read_text() == "edited during a brief Dropbox move",
                 "Backup missed an edit while Dropbox briefly moved away")

            provider_service.terminate()
            provider_service.wait(timeout=5)
            temporary_dropbox.rename(detached_provider)
            try:
                put(provider_source / "file", "edited before Dropbox was ready at startup")
                provider_service = start(provider_state)
                wait(lambda: any(row["item"] == provider_id and row["id"] > refresh
                                 and row["state"] == "failed" and "Dropbox directory is unavailable" in row["error"]
                                 for row in call(provider_state, "jobs")), "startup Backup did not see the absent provider")
            finally:
                detached_provider.rename(temporary_dropbox)
            wait(lambda: provider_copy.read_text() == "edited before Dropbox was ready at startup",
                 "Backup never caught up after an unavailable Dropbox startup")
            latest_job = max(row["id"] for row in call(provider_state, "jobs"))
            provider_service.terminate()
            provider_service.wait(timeout=5)
            detached_source_volume = provider_volume.rename(local / "detached-provider-volume")
            try:
                put(detached_source_volume / "provider-watch/file", "edited before the source volume returned")
                provider_service = start(provider_state)
                wait(lambda: any(row["item"] == provider_id and row["id"] > latest_job and row["state"] == "failed"
                                 for row in call(provider_state, "jobs")), "startup Backup did not see the absent source")
                time.sleep(2.5)
            finally:
                detached_source_volume.rename(provider_volume)
            wait(lambda: provider_copy.read_text() == "edited before the source volume returned",
                 "Backup never caught up after its source volume returned")
            swap_source = directory("swap-sync-source")
            put(swap_source / "file", "before replacement")
            call(provider_state, "add", review_first=False, item=dict(
                id=str(uuid.uuid4()), name="Swap Sync", source=str(swap_source),
                destination="swap-sync", mode="sync", schedule={"kind": "continuous"},
            ))
            swap_relative = Path("DropBoxMate/Managed/swap-sync/file")
            swap_copy = temporary_dropbox / swap_relative
            wait(swap_copy.is_file, "continuous sync did not begin")
            time.sleep(2.5)
            replacement_provider = local / "replacement-provider"
            shutil.copytree(temporary_dropbox, replacement_provider)
            put(replacement_provider / swap_relative, "edited before quick replacement")
            temporary_dropbox.rename(detached_provider)
            replacement_provider.rename(temporary_dropbox)
            wait(lambda: (swap_source / "file").read_text() == "edited before quick replacement",
                 "quickly replaced Dropbox directory did not catch up")
            put(swap_copy, "edited after quick replacement")
            wait(lambda: (swap_source / "file").read_text() == "edited after quick replacement",
                 "replaced Dropbox directory did not retain its watch")
            same_provider = local / "same-provider-away"
            previous_inode = swap_copy.parent.stat().st_ino
            temporary_dropbox.rename(same_provider)
            try:
                put(same_provider / swap_relative, "edited while the same Dropbox tree was detached")
            finally:
                same_provider.rename(temporary_dropbox)
            assert swap_copy.parent.stat().st_ino == previous_inode
            wait(lambda: (swap_source / "file").read_text() == "edited while the same Dropbox tree was detached",
                 "same-inode Dropbox directory did not catch up")
            put(swap_copy, "edited after reattaching the same Dropbox tree")
            wait(lambda: (swap_source / "file").read_text() == "edited after reattaching the same Dropbox tree",
                 "same-inode Dropbox directory did not retain its watch")
            provider_service.terminate()
            provider_service.wait(timeout=5)
            legacy_source = directory("legacy-continuous")
            put(legacy_source / "existing", "older client")
            legacy_id = add("legacy-continuous", "backup", legacy_source, schedule={"kind": "continuous"})
            assert not any(row["item"] == legacy_id for row in call(state_a, "jobs"))
            job(legacy_id, "preflight")
            assert not (root / "Managed/legacy-continuous").exists()
            legacy_job = call(state_a, "queue", id=legacy_id, action={"kind": "reconcile"})
            wait(lambda: any(row["id"] == legacy_job and row["state"] == "completed" for row in call(state_a, "jobs")),
                 "continuous item registered by an older client did not run after review")
            assert (root / "Managed/legacy-continuous/existing").read_text() == "older client"
            quiet_source = directory("quiet-retention")
            put(quiet_source / "deleted", "continuous retention")
            quiet_id = add("quiet-retention", "backup", quiet_source, deletion="retain",
                           retention_seconds=5, schedule={"kind": "continuous"}, review_first=False)
            initial = wait(lambda: next((row["id"] for row in call(state_a, "jobs")
                                        if row["item"] == quiet_id and row["state"] == "completed"), None),
                           "continuous retention backup did not start")
            quiet_copy = root / "Managed/quiet-retention/deleted"
            time.sleep(3)
            (quiet_source / "deleted").unlink()
            wait(lambda: any(row["id"] > initial and row["item"] == quiet_id and row["state"] == "completed"
                             for row in call(state_a, "jobs")), "continuous backup did not observe the deletion")
            assert quiet_copy.is_file()
            wait(lambda: not quiet_copy.exists(), "quiet continuous backup did not expire the retained copy")
            assert next((root / "Recovery" / quiet_id).glob("*/deleted")).read_text() == "continuous retention"
            pending = directory("first-review")
            put(pending / "original", "initial source")
            mapped = directory("first-review-mapped")
            put(mapped / "file", "reviewed source")
            pending_id = add("first-review", "backup", pending, schedule={"kind": "continuous"}, review_first=True)
            checked = job(pending_id, "preflight")
            assert checked["result"]["count"] == 0
            saved = next(row for row in call(state_a, "list") if row["item"]["id"] == pending_id)
            assert saved["awaiting_review"]
            assert call(state_a, "update_item", item=dict(saved["item"], name="Awaiting first approval"))["awaiting_review"]
            assert call(state_a, "enable", id=pending_id, enabled=False)["awaiting_review"]
            assert call(state_a, "enable", id=pending_id, enabled=True, source_override=str(mapped))["awaiting_review"]
            put(mapped / "after-check", "also needs first approval")
            periodic = directory("periodic")
            put(periodic / "file", "timer")
            add("periodic", "backup", periodic, schedule={"kind": "interval", "seconds": 2, "catch_up": True})
            wait(lambda: (root / "Managed/periodic/file").exists(), "scheduled backup did not run")
            startup = directory("startup")
            put(startup / "file", "startup")
            add("startup", "backup", startup, schedule={"kind": "startup"})
            call(state_a, "pause", paused=True)
            action = {"kind": "verify"}
            cancelled = call(state_a, "queue", id=identifier, action=action)
            call(state_a, "cancel", job=cancelled)
            call(state_a, "retry", job=cancelled)
            first.terminate()
            first.wait(timeout=5)
            with closing(sqlite3.connect(state_a / "local.sqlite3")) as db:
                db.execute("UPDATE jobs SET state='running' WHERE id=?", (cancelled,))
                db.commit()
            start(state_a)
            assert next(row for row in call(state_a, "jobs") if row["id"] == cancelled)["state"] == "recovery_required"
            assert [row["action"]["kind"] for row in call(state_a, "jobs") if row["item"] == pending_id] == ["preflight"]
            assert not (root / "Managed/first-review").exists()
            first_run = {"kind": "reconcile"}
            assert "Run Now" in call(state_a, "queue", id=pending_id, action=first_run, ok=False)
            first_review = call(state_a, "queue", id=pending_id, action=first_run, first_run_confirmed=True)
            call(state_a, "cancel", job=first_review)
            assert next(row for row in call(state_a, "list") if row["item"]["id"] == pending_id)["awaiting_review"]
            call(state_a, "retry", job=cancelled)
            call(state_a, "pause", paused=False)
            wait(lambda: (root / "Managed/startup/file").exists(), "startup backup did not run")
            wait(lambda: next(row for row in call(state_a, "jobs") if row["id"] == cancelled)["state"] == "completed", "retried job did not complete")
            job(pending_id)
            assert (root / "Managed/first-review/file").read_text() == "reviewed source"
            assert (root / "Managed/first-review/after-check").read_text() == "also needs first approval"
            assert not next(row for row in call(state_a, "list") if row["item"]["id"] == pending_id)["awaiting_review"]
            print("PASS continuous registration, activation, first approval and retention, interval and startup schedules, pause and crash recovery", flush=True)

            start(state_b)
            assert configure(state_b)["portable_configuration"]
            reviewed = call(state_b, "inspect_configuration")
            call(state_b, "recover_configuration", ok=False, revision=str(uuid.uuid4()), keep_local=False)
            imported = call(state_b, "recover_configuration", revision=reviewed["revision"], keep_local=False)
            assert imported and all(not row["enabled"] for row in imported)
            assert not call(state_b, "jobs")
            call(state_b, "queue", ok=False, id=identifier, action={"kind": "reconcile"})
            mapped_backup = directory("second-mac-backup")
            call(state_b, "enable", id=identifier, enabled=True, source_override=str(mapped_backup))
            call(state_b, "export")
            assert call(state_a, "status")["configuration_changed"]
            assert "configuration changed" in call(state_a, "export", ok=False).lower()
            reviewed = call(state_a, "inspect_configuration")
            rows = call(state_a, "recover_configuration", revision=reviewed["revision"], keep_local=True)
            assert any(row["enabled"] for row in rows)
            call(state_a, "pause", paused=True)

            def publish_sibling(head, base, changes):
                """Write an immutable fixture revision as another Dropbox device would."""
                sibling = dict(head, revision=str(uuid.uuid4()), parents=[base["revision"]], items=changes)
                history = root / ".dropboxmate/history"
                (history / f'{sibling["revision"]}.json').write_text(json.dumps(sibling))
                edge = sibling["revision"] + "_" + base["revision"] + ".revision"
                (history / edge).write_text("null")
                return sibling

            baseline = call(state_a, "inspect_configuration")
            call(state_a, "update_item", item=dict(next(item for item in baseline["items"] if item["id"] == identifier),
                                                   name="Head backup edit"))
            head = call(state_a, "inspect_configuration")
            call(state_b, "recover_configuration", revision=head["revision"], keep_local=False)
            mapped_row = next(row for row in call(state_b, "list") if row["item"]["id"] == identifier)
            assert not mapped_row["enabled"] and mapped_row["source_override"] == str(mapped_backup)
            mapped_archive = directory("second-mac-archive")
            call(state_b, "enable", id=id_archive, enabled=False, source_override=str(mapped_archive))
            sibling_items = [dict(item, name="Sibling archive edit") if item["id"] == id_archive else item
                             for item in baseline["items"]]
            sibling = publish_sibling(head, baseline, sibling_items)
            wait(lambda: not call(state_a, "status")["divergent_revisions"], "compatible Dropbox branches did not merge")
            merged = call(state_a, "inspect_configuration")
            names = {item["id"]: item["name"] for item in merged["items"]}
            assert names[identifier] == "Head backup edit" and names[id_archive] == "Sibling archive edit"
            assert set(merged["parents"]) == {head["revision"], sibling["revision"]}
            # Either service can publish the merged head before the other has adopted it.
            for state, device in ((state_a, "first"), (state_b, "second")):
                wait(lambda: call(state, "status")["portable_revision"] == merged["revision"],
                     f"{device} device did not adopt the reconciled revision")
            rows = {row["item"]["id"]: row for row in call(state_a, "list")}
            assert rows[identifier]["enabled"] and not rows[id_archive]["enabled"]
            second_rows = {row["item"]["id"]: row for row in call(state_b, "list")}
            assert not second_rows[id_archive]["enabled"]
            assert second_rows[id_archive]["source_override"] == str(mapped_archive)

            call(state_a, "update_item", item=dict(next(item for item in merged["items"] if item["id"] == identifier),
                                                   name="Conflicting head edit"))
            head = call(state_a, "inspect_configuration")
            sibling_items = [dict(item, name="Conflicting sibling edit") if item["id"] == identifier else item
                             for item in merged["items"]]
            sibling = publish_sibling(head, merged, sibling_items)
            time.sleep(5.2)
            assert call(state_a, "status")["divergent_revisions"] == [sibling["revision"]]
            assert call(state_a, "inspect_configuration", revision=sibling["revision"])["items"] == sibling["items"]
            call(state_a, "export", ok=False)
            call(state_a, "recover_configuration", revision=head["revision"], keep_local=True)
            assert not call(state_a, "status")["divergent_revisions"]
            print("PASS automatic merges for independent edits and review for incompatible edits", flush=True)
            exported = local / "snapshot.json"
            call(state_a, "export_configuration", file=str(exported))
            call(state_a, "export_configuration", ok=False, file=str(exported))
            snapshot = call(state_b, "inspect_configuration", file=str(exported))
            assert snapshot["items"]
            previous_namespace = namespace
            file_namespace = root / ".file-recovery"
            file_namespace.mkdir()
            state_c = local / "c"
            start(state_c)
            call(state_c, "configure", dropbox=str(dropbox), namespace=str(previous_namespace / file_namespace.name))
            from_file = call(state_c, "recover_configuration", file=str(exported), revision=snapshot["revision"], keep_local=False)
            assert len(from_file) == len(snapshot["items"]) and all(not row["enabled"] for row in from_file)
            assert len(list((root / ".dropboxmate/devices").glob("*.json"))) == 2
            assert not list(root.rglob("*.sqlite3"))

            reviewed = call(state_b, "inspect_configuration")
            before = {row["item"]["id"]: row for row in call(state_b, "recover_configuration",
                      revision=reviewed["revision"], keep_local=False)}
            assert before[identifier]["source_override"] == str(mapped_backup)
            assert before[id_archive]["source_override"] == str(mapped_archive)
            new_source = directory("other-portable-source")
            changed_items = []
            for item in reviewed["items"]:
                if item["id"] == identifier:
                    item = dict(item, source=str(new_source))
                elif item["id"] == id_archive:
                    item = dict(item, destination="different-portable-destination")
                changed_items.append(item)
            amended = publish_sibling(reviewed, reviewed, changed_items)
            (root / ".dropboxmate/manifest.json").write_text(json.dumps(amended))
            recovered = {row["item"]["id"]: row for row in call(state_b, "recover_configuration",
                         revision=amended["revision"], keep_local=False)}
            assert recovered[identifier]["item"]["source"] == str(new_source)
            assert recovered[id_archive]["item"]["destination"] == "different-portable-destination"
            for item_id in (identifier, id_archive):
                assert recovered[item_id]["source_override"] is None and not recovered[item_id]["enabled"]

            call(state_b, "enable", id=identifier, enabled=True, source_override=str(mapped_backup))
            (root / ".dropboxmate/history" / f'{amended["revision"]}.json').rename(local / "delayed-revision.json")
            repeated = {row["item"]["id"]: row for row in call(state_b, "recover_configuration",
                        revision=amended["revision"], keep_local=False)}
            assert repeated[identifier]["enabled"] and repeated[identifier]["source_override"] == str(mapped_backup)
            unproven = publish_sibling(amended, amended, amended["items"])
            (root / ".dropboxmate/manifest.json").write_text(json.dumps(unproven))
            recovered = {row["item"]["id"]: row for row in call(state_b, "recover_configuration",
                         revision=unproven["revision"], keep_local=False)}
            assert not recovered[identifier]["enabled"] and recovered[identifier]["source_override"] is None
            print("PASS second-device recovery, suspended defaults, revision conflict and local-only database", flush=True)
    finally:
        for process in reversed(processes):
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
