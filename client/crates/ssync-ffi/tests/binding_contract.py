"""Exercise the generated UniFFI API and error lifting (host; see scripts/README.md)."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from ssync_ffi import (
    ByteSource, CancelToken, ConflictKind, ConflictPolicy, GcInspection, GcMode, ManagedConfirm,
    ManagedPreview, ManagedReconciled, ManagedStageOutcome, ManagedSweepOutcome, ManagedVault,
    ExportKind, NodeKind, PasswordAuth, SortKey, SsyncError, TransferProgress, UploadCandidate,
    UploadRequest, UploadStatus, Vault, NetworkClass, PolicyBlock, TimeWindow, TransferPolicy,
    TransferKind, TransferRunOptions, TransferSources, TransferState, UploadBusyPolicy,
)

ROOT = "0" * 32

class Source(ByteSource):
    def __init__(self, payload):
        self.payload = payload

    def len(self):
        return len(self.payload)

    def read(self, offset, length):
        return self.payload[offset:offset + length]

class Progress(TransferProgress):
    def __init__(self):
        self.events = []

    def on_progress(self, done, total):
        self.events.append((done, total))


class Sources(TransferSources):
    def __init__(self, jobs):
        self.jobs = jobs

    def open(self, job):
        return Source(self.jobs[job])

class BindingContract(unittest.TestCase):
    def test_durable_transfer_contract(self):
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"], "--empty"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token = [peer.stdout.readline().strip() for _ in range(2)]
                with tempfile.TemporaryDirectory() as root:
                    v = Vault.open(str(Path(root, "data")), str(Path(root, "cache")))
                    v.create_vault(url, token, "queue", "password")
                    req = UploadRequest(parent_id=ROOT, name="queued.txt", mime="text/plain",
                                        size=3, mtime_ms=0, taken_at_ms=0, width=0, height=0,
                                        duration_ms=0, thumb=None, conflict_policy=ConflictPolicy.SKIP)
                    job = v.transfer_enqueue(req)
                    v.transfer_cancel(job)
                    v.lock()
                    with self.assertRaises(SsyncError.Locked):
                        v.transfer_list(0, 10)
                    v.unlock_with_password("password")
                    row, = v.transfer_list(0, 10)
                    self.assertEqual((row.id, row.kind, row.state),
                                     (job, TransferKind.UPLOAD, TransferState.CANCELLED))
                    v.transfer_resume(job)
                    progress = Progress()
                    defer = TransferRunOptions(upload_busy=UploadBusyPolicy.DEFER)
                    cancelled = CancelToken()
                    cancelled.cancel()
                    with self.assertRaises(SsyncError.Cancelled):
                        v.transfer_run_with_options(job, Source(b"abc"), progress, cancelled, defer)
                    self.assertEqual(v.transfer_run_queue_with_options(
                        1, Sources({job: b"abc"}), progress, CancelToken(), defer), 1)
                    row, = v.transfer_list(0, 10)
                    self.assertEqual((row.state, row.bytes_done), (TransferState.DONE, 3))
                    self.assertEqual(progress.events[-1], (3, 3))
                    self.assertEqual(v.read_file_range(row.node_id, 0, 3), b"abc")
                    out = Path(root, "exported.txt")
                    v.export_file_parallel(row.node_id, str(out))
                    self.assertEqual(out.read_bytes(), b"abc")
                    v.transfer_remove(job)
                    self.assertEqual(v.transfer_list(0, 10), [])
            finally:
                peer.stdin.close()
                peer.wait(timeout=10)

    def test_durable_export_contract(self):
        # M3: durable export jobs through the generated bindings (CLIENT_API §7.1).
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"], "--empty"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token = [peer.stdout.readline().strip() for _ in range(2)]
                with tempfile.TemporaryDirectory() as root:
                    v = Vault.open(str(Path(root, "data")), str(Path(root, "cache")))
                    v.create_vault(url, token, "queue", "password")
                    req = UploadRequest(parent_id=ROOT, name="queued.txt", mime="text/plain",
                                        size=3, mtime_ms=0, taken_at_ms=0, width=0, height=0,
                                        duration_ms=0, thumb=None, conflict_policy=ConflictPolicy.SKIP)
                    upload = v.transfer_enqueue(req)
                    self.assertEqual(v.transfer_run_queue(1, Sources({upload: b"abc"}), Progress(),
                                                          CancelToken()), 1)
                    node, = [r.node_id for r in v.transfer_list(0, 10)]
                    out = Path(root, "out")
                    out.mkdir()
                    self.assertEqual(v.export_list(0, 10), [])
                    with self.assertRaises(SsyncError.InvalidArgument):
                        v.export_enqueue_file(ROOT, str(out), None)
                    with self.assertRaises(SsyncError.InvalidArgument):
                        v.export_enqueue_file(node, str(Path(root, "data")), None)
                    file_job = v.export_enqueue_file(node, str(out), None)
                    tree_job = v.export_enqueue_tree(ROOT, str(out), "tree")
                    rows = v.export_list(0, 10)
                    self.assertEqual([r.id for r in rows], [tree_job, file_job])
                    self.assertEqual((rows[1].kind, rows[1].state, rows[1].name, rows[1].feeding),
                                     (ExportKind.FILE, TransferState.QUEUED, "queued.txt", False))
                    self.assertEqual((rows[0].kind, rows[0].name, rows[0].feeding),
                                     (ExportKind.TREE, "tree", True))
                    progress = Progress()
                    v.lock()
                    with self.assertRaises(SsyncError.Locked):
                        v.export_run_queue(1, progress, CancelToken())
                    v.unlock_with_password("password")
                    self.assertEqual(v.export_run_queue(10, progress, CancelToken()), 2)
                    self.assertEqual((out / "queued.txt").read_bytes(), b"abc")
                    self.assertEqual((out / "tree" / "queued.txt").read_bytes(), b"abc")
                    rows = v.export_list(0, 10)
                    self.assertEqual([(r.state, r.error) for r in rows],
                                     [(TransferState.DONE, None), (TransferState.DONE, None)])
                    self.assertEqual((rows[0].feeding, rows[0].files_total, rows[0].files_done,
                                      rows[0].bytes_total, rows[0].bytes_done), (False, 1, 1, 3, 3))
                    self.assertEqual(progress.events[-1], (3, 3))
                    # A second export of the same file lands under its alternate name.
                    again = v.export_enqueue_file(node, str(out), None)
                    self.assertEqual(v.export_run_queue(1, Progress(), CancelToken()), 1)
                    self.assertEqual(sorted(p.name for p in out.iterdir()),
                                     ["queued.txt", "queued.txt [" + node[:8] + "]", "tree"])
                    for job in (file_job, tree_job, again):
                        v.export_remove(job)
                    self.assertEqual(v.export_list(0, 10), [])
                    with self.assertRaises(SsyncError.NotFound):
                        v.export_remove(file_job)
                    self.assertEqual((out / "queued.txt").read_bytes(), b"abc")
            finally:
                peer.stdin.close()
                peer.wait(timeout=10)

    def test_focus_lease_and_thumbnail_record(self):
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"]], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token, password, _ = [peer.stdout.readline().strip() for _ in range(4)]
                with tempfile.TemporaryDirectory() as root:
                    v = Vault.open(str(Path(root, "data")), str(Path(root, "cache")))
                    v.configure(url, token, "focus")
                    v.unlock_with_password(password)
                    v.sync_now()
                    children = lambda parent: v.list_children(parent, SortKey.NAME, False, 0, 10)
                    outside, = (n for n in children(ROOT) if n.kind == NodeKind.FILE)
                    folder, = (n for n in children(ROOT) if n.kind == NodeKind.DIR)
                    album, = children(folder.id)
                    photo, = (n for n in children(album.id) if n.has_thumb)
                    unillustrated, = (n for n in children(album.id) if not n.has_thumb)
                    owner = v.begin_focus()
                    demand = [photo.id, unillustrated.id]
                    self.assertTrue(v.replace_focus(owner, 1, album.id, demand))
                    self.assertFalse(v.replace_focus(owner, 1, ROOT, []))
                    self.assertEqual(v.active_folder(), album.id)
                    self.assertTrue(v.pin_foreground(album.id))
                    self.assertFalse(v.pin_foreground(outside.id))
                    thumbnail, absent = v.thumbnail_step(owner)
                    self.assertEqual((thumbnail.id, thumbnail.revision, thumbnail.failed),
                                     (photo.id, 1, False))
                    self.assertTrue(thumbnail.bytes.startswith(bytes([255, 216])))
                    self.assertEqual(thumbnail.bytes, v.thumbnail(photo.id))
                    self.assertEqual((absent.id, absent.revision, absent.bytes, absent.failed),
                                     (unillustrated.id, 1, None, False))
                    replacement = v.begin_focus()
                    self.assertFalse(v.release_focus(owner))
                    with self.assertRaises(SsyncError.Cancelled):
                        v.thumbnail_step(owner)
                    with self.assertRaises(SsyncError.Cancelled):
                        v.thumbnail_step_budgeted(owner, 1 << 20)
                    self.assertTrue(v.replace_focus(replacement, 1, ROOT, []))
                    self.assertTrue(v.release_focus(replacement))
                    self.assertIsNone(v.active_folder())
            finally:
                peer.stdin.close()
                peer.wait(timeout=10)

    def test_focus_and_policy_contract(self):
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"], "--empty"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token = [peer.stdout.readline().strip() for _ in range(2)]
                with tempfile.TemporaryDirectory() as root:
                    v = Vault.open(str(Path(root, "data")), str(Path(root, "cache")))
                    v.create_vault(url, token, "policy", "password")
                    v.set_active_folder(ROOT)
                    self.assertEqual(v.active_folder(), ROOT)
                    with self.assertRaises(SsyncError.InvalidArgument):
                        v.set_active_folder("A" * 32)
                    v.set_transfer_policy(TransferPolicy(paused=False, wifi_lan_only=True,
                                                        windows=[TimeWindow(start_minute=0, end_minute=1440)]))
                    self.assertEqual(v.transfer_policy_block(), PolicyBlock.NETWORK)
                    req = UploadRequest(parent_id=ROOT, name="blocked", mime="text/plain",
                                        size=3, mtime_ms=0, taken_at_ms=0, width=0, height=0,
                                        duration_ms=0, thumb=None, conflict_policy=ConflictPolicy.SKIP)
                    with self.assertRaises(SsyncError.PolicyBlocked):
                        v.upload_stream(req, Source(b"abc"), Progress(), CancelToken())
                    v.set_network_class(NetworkClass.LAN)
                    self.assertIsNone(v.transfer_policy_block())
                    result = v.upload_stream(req, Source(b"abc"), Progress(), CancelToken())
                    self.assertEqual(result.status, UploadStatus.UPLOADED)
                    v.set_active_folder(None)
                    self.assertIsNone(v.active_folder())
                    v.lock()
                    with self.assertRaises(SsyncError.Locked):
                        v.set_network_class(NetworkClass.WIFI)
                    v.unlock_with_password("password")
                    self.assertIsNone(v.active_folder())
                    self.assertIsNone(v.transfer_policy_block())
            finally:
                peer.stdin.close()
                peer.wait(timeout=10)

    @unittest.skipUnless(hasattr(os, "fork"), "requires Unix fork")
    def test_fork_child_discard_does_not_release_parent_lease(self):
        with tempfile.TemporaryDirectory() as root:
            data, cache = str(Path(root, "data")), str(Path(root, "cache"))
            vault = Vault.open(data, cache)
            pid = os.fork()
            if pid == 0:
                # Single-threaded fixture; no database connection or transport
                # inherited. Exercise the binding's actual final object drop.
                del vault
                os._exit(0)
            _, status = os.waitpid(pid, 0)
            self.assertEqual(os.waitstatus_to_exitcode(status), 0)
            with self.assertRaises(SsyncError.Io):
                Vault.open(data, cache)
            del vault
            Vault.open(data, cache)

    def test_write_contract(self):
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"], "--empty"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token = [peer.stdout.readline().strip() for _ in range(2)]
                self.assertTrue(token, "empty fixture did not start")
                with tempfile.TemporaryDirectory() as root:
                    v = Vault.open(str(Path(root, "data")), str(Path(root, "cache")))
                    key = v.create_vault(url, token, "fixture", "initial")
                    with self.assertRaises(SsyncError.AlreadyInitialized):
                        v.create_vault(url, token, "again", "different")
                    v.set_transfer_limits(0, 0)
                    folder = v.create_folder(ROOT, "album")
                    req = UploadRequest(parent_id=folder.id, name="a.txt", mime="text/plain",
                                        size=3, mtime_ms=23, taken_at_ms=0, width=0, height=0,
                                        duration_ms=0, thumb=None, conflict_policy=ConflictPolicy.SKIP)
                    source, progress, cancel = Source(b"abc"), Progress(), CancelToken()
                    result = v.upload_stream(req, source, progress, cancel)
                    self.assertEqual(result.status, UploadStatus.UPLOADED)
                    self.assertEqual(progress.events, [(0, 3), (3, 3)])
                    node = result.node
                    self.assertEqual(v.read_file_range(node.id, 1, 2), b"bc")
                    self.assertEqual(v.resolve_dir_path("/album"), folder.id)
                    self.assertTrue(v.is_descendant(folder.id, node.id))
                    snapshot = v.node_source(node.id)
                    self.assertEqual(snapshot.seq, 2)
                    self.assertEqual(snapshot.file.size, 3)
                    self.assertEqual(snapshot.file.media.mime, "text/plain")
                    self.assertFalse(hasattr(snapshot.file, "file_key"))
                    self.assertEqual(v.lookup_exact_children(folder.id, "a.txt")[0].id, node.id)
                    candidate = UploadCandidate(relative_path="album/a.txt", kind=NodeKind.FILE,
                                                size=3, mtime_ms=23, content_hash=None)
                    hit, = v.check_upload_conflicts(ROOT, [candidate])
                    self.assertEqual((hit.index, hit.conflict_kind, hit.likely_identical),
                                     (0, ConflictKind.SAME_NAME, True))
                    self.assertEqual(v.upload_stream(req, source, progress, cancel).status,
                                     UploadStatus.SKIPPED)
                    req.conflict_policy = ConflictPolicy.KEEP_BOTH
                    copy = v.upload_stream(req, source, progress, cancel)
                    self.assertEqual((copy.status, copy.node.name), (UploadStatus.KEPT_BOTH, "a (2).txt"))
                    req.conflict_policy = ConflictPolicy.OVERWRITE
                    self.assertEqual(v.upload_stream(req, Source(b"new"), progress, cancel).node.id, node.id)
                    cancel.cancel()
                    with self.assertRaises(SsyncError.Cancelled):
                        v.upload_stream(req, source, progress, cancel)
                    with self.assertRaises(SsyncError.Conflict):
                        v.create_folder(folder.id, "a.txt")
                    private_name = "binding-private-writer-filename"
                    self.assertEqual(v.rename_node(node.id, private_name).name, private_name)
                    self.assertEqual(v.move_nodes([node.id], ROOT)[0].parent_id, ROOT)
                    self.assertEqual(v.delete_nodes([folder.id]), 1)
                    stats = v.server_stats()
                    self.assertEqual(stats.log_head, 7)
                    self.assertEqual(stats.blob_count, 3)
                    self.assertGreater(stats.log_bytes, 0)
                    v.change_password(PasswordAuth.RECOVERY_KEY(key), "changed")
                    v.lock()
                    allowed = {"header", ".ssync-vault.lock", "store.db", "store.db-wal",
                               "store.db-shm", "store.db-journal"}
                    self.assertFalse({p.name for p in Path(root, "data").iterdir()} - allowed)
                    for path in Path(root).rglob("*"):
                        if path.is_file():
                            data = path.read_bytes()
                            self.assertNotIn(private_name.encode(), data)
                            self.assertNotIn(key.encode(), data)
                    with self.assertRaises(SsyncError.WrongPassword):
                        v.unlock_with_password("initial")
                    v.unlock_with_password("changed")
                    self.assertEqual(v.read_file_range(node.id, 0, 3), b"new")
            finally:
                peer.stdin.close()

    def test_reader_and_header_errors(self):
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"]], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token, password, source = [peer.stdout.readline().strip() for _ in range(4)]
                self.assertTrue(source, "fixture did not start")
                with tempfile.TemporaryDirectory() as root:
                    data = Path(root, "data")
                    v = Vault.open(str(data), str(Path(root, "cache")))
                    v.configure(url, token, "ffi")
                    v.unlock_with_password(password)
                    v.sync_now()
                    # A plain v1 fixture offers neither storage extension.
                    self.assertIsNone(v.storage_features())
                    node, = v.search("cache-only", 0, 1)
                    v.set_space_reserve((1 << 64) - 1)
                    with self.assertRaises(SsyncError.NoSpace):
                        v.read_file(node.id, 0, 1)
                    v.set_space_reserve(0)
                    v.set_pinned(node.id, True)
                    self.assertEqual(v.pin_count(), 1)
                    self.assertEqual(v.list_pins(0, 1)[0].node.id, node.id)
                    self.assertEqual(v.list_pins((1 << 32) - 1, 1), [])
                    with self.assertRaises(SsyncError.InvalidArgument):
                        v.list_pins(0, 1001)
                    r = v.open_file(node.id)
                    expected = Path(source, node.name).read_bytes()
                    self.assertEqual(r.size(), len(expected))
                    self.assertEqual(r.read(1, 3), expected[1:4])
                    self.assertEqual(r.read_next(1), expected[:1])
                    self.assertEqual(r.read_next(1 << 20), expected[1:])
                    self.assertEqual(r.read_next(1), b"")
                    with self.assertRaises(SsyncError.InvalidArgument):
                        r.read(0, (16 << 20) + 1)
                    session_key = v.export_session_key()
                    v.lock()
                    with self.assertRaises(SsyncError.Locked):
                        r.size()
                    v.unlock_with_session_key(session_key)
                    fresh = v.open_file(node.id)
                    self.assertEqual(fresh.size(), len(expected))
                    self.assertEqual(fresh.read_next(1), expected[:1])
                    for stale_call in (r.size, lambda: r.read(0, 1), lambda: r.read_next(1)):
                        with self.assertRaises(SsyncError.Locked):
                            stale_call()
                    v.lock()
                    with self.assertRaises(SsyncError.WrongPassword):
                        v.unlock_with_password("wrong")
                    header = data / "header"
                    parsed = json.loads(header.read_bytes())
                    parsed["check"] = "00" * 32
                    header.write_text(json.dumps(parsed))
                    with self.assertRaises(SsyncError.Corrupt):
                        v.unlock_with_password(password)
            finally:
                peer.stdin.close()

    def test_storage_extension_endpoints(self):
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"], "--storage"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token, password, source = [peer.stdout.readline().strip() for _ in range(4)]
                self.assertTrue(source, "storage fixture did not start")
                with tempfile.TemporaryDirectory() as root:
                    publisher = Vault.open(str(Path(root, "pub", "data")), str(Path(root, "pub", "cache")))
                    publisher.configure(url, token, "publisher")
                    publisher.unlock_with_password(password)
                    publisher.sync_now()
                    features = publisher.storage_features()
                    self.assertIsNotNone(features)
                    self.assertTrue(features.checkpoint)
                    self.assertEqual(features.gc, GcMode.PLAN)
                    self.assertEqual(features.max_checkpoint_bytes, 16 * 1024 * 1024)

                    head = publisher.server_stats().log_head
                    outcome = publisher.publish_checkpoint()
                    self.assertEqual(outcome.seq, head)
                    self.assertTrue(outcome.etag, "publication must carry the slot ETag")

                    # A second device bootstraps from the publication.
                    reader = Vault.open(str(Path(root, "read", "data")), str(Path(root, "read", "cache")))
                    reader.configure(url, token, "reader")
                    reader.unlock_with_password(password)
                    result = reader.sync_now()
                    self.assertEqual(result.head_seq, head)
                    self.assertEqual(result.rejected_records, 0)
                    names = sorted(n.name for n in reader.list_children(ROOT, SortKey.NAME, False, 0, 100))
                    self.assertTrue(names, "bootstrapped catalog must not be empty")
                    again = reader.publish_checkpoint()
                    self.assertEqual(again.seq, head)

                    # GC: the local preview counts referenced blobs only; the
                    # declared report stays plan-only and never sweepable.
                    preview = publisher.gc_live_preview()
                    self.assertGreaterEqual(preview.live_ids, 1)
                    report = publisher.gc_declare()
                    self.assertIsInstance(report, GcInspection.DONE)
                    done = report[0]
                    self.assertEqual(done.status.sweepable, False)
                    self.assertEqual(done.status.reason, "legacy_v1")
                    self.assertEqual(done.declared_ids, preview.live_ids)
                    self.assertGreaterEqual(done.candidate_count, 0)
            finally:
                peer.stdin.close()


    def test_managed_store_contract(self):
        """Managed store (wire contract §11) through the binding: stage, exact
        confirmation, the look-only preview, local-only cancel, and the
        pending journal reconciled across a restart."""
        with subprocess.Popen([os.environ["SSYNC_FIXTURE"], "--managed"], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as peer:
            try:
                url, token = [peer.stdout.readline().strip() for _ in range(2)]
                self.assertTrue(token, "managed fixture did not start")
                with tempfile.TemporaryDirectory() as root:
                    data = str(Path(root, "data"))
                    m = ManagedVault.open(data, url, token)

                    # Staging streams through the ByteSource and journals the intent.
                    outcome = m.stage(Source(b"binding-managed-value"), CancelToken())
                    self.assertIsInstance(outcome, ManagedStageOutcome.STAGED)
                    value = outcome[0]
                    self.assertEqual(value.length, len(b"binding-managed-value"))
                    self.assertRegex(value.reservation_id, "^[0-9a-f]{64}$")
                    self.assertRegex(value.target, "^[0-9a-f]{64}$")
                    pending = m.list_pending()
                    self.assertEqual(len(pending), 1)
                    self.assertEqual(pending[0].reservation_id, value.reservation_id)
                    self.assertEqual(pending[0].state, "staged")

                    # The exact confirmation repeats the pending identity; a
                    # mismatched length is refused locally with nothing sent.
                    with self.assertRaises(SsyncError.InvalidArgument):
                        m.confirm(value.reservation_id, value.target, value.length + 1, CancelToken())
                    exact = m.confirm(value.reservation_id, value.target, value.length, CancelToken())
                    self.assertIsInstance(exact, ManagedConfirm.CONFIRMED)
                    self.assertEqual(exact[0].generation, 3)  # reserve 1, stage 2, admit 3
                    self.assertEqual(m.list_pending(), [])
                    with self.assertRaises(SsyncError.NotFound):
                        m.confirm(value.reservation_id, value.target, value.length, CancelToken())

                    # The preview seals and reclaims nothing; nothing is eligible here.
                    preview = m.preview()
                    self.assertIsInstance(preview, ManagedPreview.DONE)
                    self.assertEqual(preview[0].entries, [])

                    # The sweep confirmation is its own action over the sealed
                    # preview: the reclaim of the (empty) manifest executes
                    # once, settles its journaled identity, and never admits.
                    swept = m.sweep_confirm(preview[0].manifest, CancelToken())
                    self.assertIsInstance(swept, ManagedSweepOutcome.DONE)
                    self.assertEqual(swept[0].manifest, preview[0].manifest)
                    self.assertRegex(swept[0].request, "^[0-9a-f]{64}$")
                    self.assertEqual(swept[0].entries, [])
                    self.assertEqual(m.list_sweep_pending(), [])
                    # A different request id against the committed receipt is
                    # a durable Executed fact, settled without a receipt.
                    again = m.sweep_confirm(preview[0].manifest, CancelToken())
                    self.assertIsInstance(again, ManagedSweepOutcome.EXECUTED)
                    self.assertEqual(m.list_sweep_pending(), [])
                    with self.assertRaises(SsyncError.NotFound):
                        m.sweep_cancel(preview[0].manifest)
                    # A definite typed absence settles; a malformed id is
                    # refused locally without sending.
                    absent = m.sweep_confirm("b" * 64, CancelToken())
                    self.assertIsInstance(absent, ManagedSweepOutcome.ABSENT)
                    self.assertEqual(m.list_sweep_pending(), [])
                    with self.assertRaises(SsyncError.InvalidArgument):
                        m.sweep_confirm("short", CancelToken())

                    # Cancel drops the pending row and sends nothing.
                    staged = m.stage(Source(b"binding-cancelled-value"), CancelToken())[0]
                    forgotten = m.cancel(staged.reservation_id)
                    self.assertEqual(forgotten.reservation_id, staged.reservation_id)
                    self.assertEqual(forgotten.target, staged.target)
                    self.assertEqual(m.list_pending(), [])
                    with self.assertRaises(SsyncError.NotFound):
                        m.cancel(staged.reservation_id)

                    # A value staged but not confirmed survives the restart and
                    # reconciles as resumable; then it confirms exactly.
                    kept = m.stage(Source(b"binding-kept-across-restart"), CancelToken())[0]
                    del m
                    reopened = ManagedVault.open(data, url, token)
                    report = reopened.reconcile()
                    self.assertEqual(len(report), 1)
                    self.assertEqual(report[0].pending.reservation_id, kept.reservation_id)
                    self.assertEqual(report[0].pending.state, "staged")
                    self.assertEqual(report[0].pending.generation, 2)
                    self.assertEqual(report[0].outcome, ManagedReconciled.RESUMABLE)
                    self.assertEqual(reopened.list_sweep_pending(), [])
                    confirmed = reopened.confirm(kept.reservation_id, kept.target, kept.length, CancelToken())
                    self.assertIsInstance(confirmed, ManagedConfirm.CONFIRMED)
                    self.assertEqual(confirmed[0].generation, 3)
                    self.assertEqual(reopened.list_pending(), [])
            finally:
                peer.stdin.close()

if __name__ == "__main__":
    unittest.main()
