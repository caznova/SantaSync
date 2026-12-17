# Bounded post-lock MediaProvider attribution

This is the existing picked-source filename-column decision, not a path exemption.
All exact and folded UTF-8/UTF-16 occurrences are enumerated; only exact UTF-8
`files._data` / `_display_name` TEXT fields (including supported indexes) qualify.
Main images use physical B-tree ownership, local cell payload maps, record fields,
and immutable read-only SQLite integrity/schema/row checks. Free space, BLOBs,
other columns, ambiguous records and unsupported schemas remain blocking.

Live WAL occurrences use their own committed transaction image. Frames overwritten
within that transaction or truncated at its commit cannot qualify. Earlier commits
superseded by later commits require two matching, checksummed wal-index headers
bound to the WAL salt, final checksum, page count and committed frame count, with
both `nBackfill` and `nBackfillAttempted` zero. Without SHM, the old conservative
standalone behavior remains (including rejection of candidates in main).

Only the same Device instance's successful `saf-killed` pull can supply history to
`saf-locked`. The controller retains hashes of its exact DB/WAL/SHM snapshots and
checks them before reuse. No persisted review receipt, finding ID, path or filename
can substitute for those bytes. Historical attribution requires a nonempty exact
trailing overlap through the prior valid prefix, a valid spliced checksum chain,
and replay from prior main reproducing current main byte-for-byte. Only trailing
occurrences use this historical context; live bytes never use substituted frames.
Historical candidates beyond valid committed history still block.

Existing byte/page/frame/occurrence/payload limits are unchanged. The live and
historical transaction cache shares the existing count and aggregate-memory caps;
continuity replay is separately budgeted and released before the cache is built.
The file entry points use bounded regular-file no-follow reads and detect changes
during a read. Sequential device pulls are not atomic: inconsistent snapshots
must fail closed rather than be repaired or normalized.

Tests: `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/device -p 'test_*.py' -v`.
Retained replay is offline evidence only. It does not alter raw W4 exits, old
controller dispositions, or incomplete official-run status. A fresh official
cold strict/extensions pair must follow independent review; filename-only runs do
not qualify the downstream functional gates.
