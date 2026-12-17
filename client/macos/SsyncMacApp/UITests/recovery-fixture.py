#!/usr/bin/python3
"""Synthetic NDJSON provider: no vault files, credentials, network, or real daemon."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import sys

CAPS = "gc_capabilities"
PENDING = "gc_declare_pending"
INSPECT = "gc_declare_inspect_mismatch_v1"
RECOVER = "gc_declare_recover_mismatch_v1"
STORAGE = dict(pinned_bytes=0, cache_bytes=0, thumb_bytes=0, index_bytes=0)
SNAPSHOT = dict(scope="fixture-scope", generation="fixture-generation",
                manifest="fixture-manifest", request_id="fixture-request", head=73)


class Provider:
    def __init__(self, root, advance_header=None):
        self.root = root
        self.advance_header = advance_header or (root / "advance-header")
        self.unlocked = True  # Only the in-memory fixture starts unlocked.
        self.pending = SNAPSHOT.copy()
        self.review = None

    def record(self):
        if self.pending is None:
            return None
        current = ("fixture-header-C" if self.advance_header.exists()
                   else "fixture-header-B")
        record = dict(self.pending, recorded_vault_etag="fixture-header-A", current_vault_etag=current)
        # Synthetic fingerprint, not a substitute for Core's keyed journal authentication.
        return dict(record, fingerprint=hashlib.sha256(json.dumps(record, sort_keys=True).encode()).hexdigest())

    def dispatch(self, method, params):
        if method == CAPS:
            return dict(version=1, fresh_declare=False, exact_discard=False,
                        cancellable_declare=False, mismatch_recovery_version=1), "ok"
        if method in (PENDING, INSPECT, RECOVER) and not self.unlocked:
            return None, "locked"
        if method == PENDING:
            return {"pending": self.pending}, "pending" if self.pending else "empty"
        if method == INSPECT:
            record = self.record()
            self.review = dict(record, confirmation=secrets.token_hex(16)) if record else None
            return {"record": self.review}, "review" if record else "empty"
        if method == RECOVER:
            review, self.review = self.review, None  # Single use, even on conflict.
            if (review is None or not isinstance(params, dict)
                    or type(params.get("head")) is not int or params != review):
                return None, "conflict"
            if self.record() != {k: v for k, v in review.items() if k != "confirmation"}:
                return None, "stale"
            self.pending = None
            return {"recovered": True}, "cleared"
        if method == "status":
            return dict(vault_state="unlocked" if self.unlocked else "locked", mounted=False,
                        head_seq=73, pending_uploads=0, syncing=False, read_only=True, storage=STORAGE), "ok"
        if method in ("list_children", "list_pins"):
            return dict(items=[], total=0), "ok"
        if method == "set_active_folder":
            return {"ok": True}, "ok"
        if method == "storage_stats":
            return STORAGE, "ok"
        if method == "storage_features":
            # No advertised server maintenance: the pending record alone exposes recovery.
            return {"supported": False}, "ok"
        if method == "server_stats":
            return dict(protocol=1, server_version="synthetic", vault_initialized=True,
                        log_head=73, blob_count=0, blob_bytes=0, log_bytes=0), "ok"
        if method == "checkpoint_trust":
            return {"trusted": False}, "ok"
        if method in ("lock", "shutdown"):
            self.unlocked = False
            self.review = None
            return {"locked": True, "ok": True}, "ok"
        return None, "unexpected"


def main():
    if len(sys.argv) != 3 or sys.argv[1] != "--state-dir" or Path(sys.argv[2]).name != "state":
        return 2
    root = Path(sys.argv[2]).parent
    if not (root / "recovery-fixture-root").is_file():
        return 2
    advance = os.environ.get("SSYNC_RECOVERY_ADVANCE_HEADER")
    provider = Provider(root, Path(advance) if advance else None)
    with (root / "recovery-audit.ndjson").open("x", buffering=1) as audit:
        for line in sys.stdin:
            try:
                req = json.loads(line)
                method = req["method"]
                result, outcome = provider.dispatch(method, req.get("params", {}))
                reply = dict(id=req["id"], ok=result is not None)
            except (ValueError, TypeError, KeyError):
                audit.write('{"method":"<invalid>","outcome":"unexpected"}\n')
                return 2
            # Never persist request/reply payloads or even unrecognized method strings.
            audit.write(json.dumps(dict(method=method if outcome != "unexpected" else "<unexpected>",
                                        outcome=outcome)) + "\n")
            if result is not None:
                reply["result"] = result
            else:
                code = {"stale": "conflict", "conflict": "conflict", "locked": "locked"}.get(
                    outcome, "invalid_argument")
                reply["error"] = dict(code=code, message="Synthetic recovery fixture refusal")
            print(json.dumps(reply), flush=True)
            if method == "shutdown":
                break
    return 0


if __name__ == "__main__":
    sys.exit(main())
