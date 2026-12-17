#!/usr/bin/python3
"""Finite, synthetic helper. A nonempty schedule blocks regardless of real wall time.

Every method in `known` is audited under its own name and has an explicit branch below: one that
answers, or the refusal of an older helper.
"""
import json
import os
from pathlib import Path
import sys

# The fixture app runs this text from its own signed image (`python3 -I -c`), so there is no script
# path: the root is the parent of the state directory the app names beside its bundle.
if len(sys.argv) != 3 or sys.argv[1] != "--state-dir":
    sys.exit("Invalid Queue fixture arguments")
root = Path(sys.argv[2]).parent
if (not Path(sys.argv[2]).is_absolute() or Path(sys.argv[2]) != root / "state"
        or not (root / "sSync UI Fixture.app").is_dir() or (root / "sSync UI Fixture.app").is_symlink()):
    sys.exit("Invalid Queue fixture state path")
allow_run = Path(os.environ["SSYNC_QUEUE_ALLOW_RUN"])
if not allow_run.is_absolute() or not allow_run.name.startswith("ssync-queue-allow-run-"):
    sys.exit("Invalid Queue fixture gate")
state = "unlocked"
windows = []
job = dict(id=1, state="queued", parent_id="0" * 32,
           name="synthetic-source.txt", size=1, bytes_done=0)
known = {"status", "lock", "set_transfer_policy", "set_network_class", "transfer_policy_block",
         "transfer_list", "transfer_run_queue", "list_children", "list_pins", "shutdown",
         "storage_stats", "storage_features", "checkpoint_trust", "gc_declare_pending", "gc_capabilities",
         "set_active_folder"}


def refuse(request):
    """The answer of an older helper to a request it does not implement."""
    print(json.dumps(dict(id=request["id"], ok=False,
                          error=dict(code="invalid_argument", message="Unsupported Queue fixture request"))), flush=True)


with (root / "requests.ndjson").open("x", buffering=1) as log:
    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        params = request.get("params", {})
        result = {"ok": True}
        schedule = []
        if method == "set_transfer_policy":
            schedule = [{key: window[key] for key in ("start_minute", "end_minute") if type(window[key]) is int}
                        for window in params["windows"]]
        log.write(json.dumps({"method": method if method in known else "<unexpected>", "windows": schedule},
                             separators=(",", ":")) + "\n")
        if method == "status":
            result = dict(vault_state=state, mounted=False, head_seq=0, pending_uploads=0, syncing=False)
        elif method == "lock":
            state = "locked"
            result = {"locked": True}
        elif method == "set_transfer_policy":
            windows = schedule
        elif method == "set_network_class" and params == {"network": "unknown"}:
            pass
        elif method in {"list_children", "list_pins"}:
            result = {"items": [], "total": 0}
        elif method == "set_active_folder" and params == {"folder_id": "0" * 32}:
            result = {"folder_id": "0" * 32}
        elif method == "storage_stats":
            result = dict(pinned_bytes=0, cache_bytes=0, thumb_bytes=0, index_bytes=0)
        elif method == "storage_features":
            result = {"supported": False}
        elif method == "checkpoint_trust":
            result = {"trusted": False}
        elif method == "gc_declare_pending":
            result = {"pending": None}
        elif method == "gc_capabilities":
            # An older helper's refusal: the app then fails closed and keeps Declare and the stale-head
            # discard disabled, which is all this fixture needs to model.
            refuse(request)
            continue
        elif method == "transfer_policy_block":
            block = "schedule" if windows else (None if allow_run.exists() else "network")
            result = {"block": block}
        elif method == "transfer_list":
            result = {"jobs": [job]}
        elif method == "transfer_run_queue":
            if windows or not allow_run.exists():
                print(json.dumps(dict(id=request["id"], ok=False,
                                      error=dict(code="policy_blocked", message="Synthetic policy"))), flush=True)
                continue
            job.update(state="done", bytes_done=1)
            result = {"jobs": [job], "done": 1}
        elif method != "shutdown":
            refuse(request)
            continue
        print(json.dumps(dict(id=request["id"], ok=True, result=result)), flush=True)
        if method == "shutdown":
            break
