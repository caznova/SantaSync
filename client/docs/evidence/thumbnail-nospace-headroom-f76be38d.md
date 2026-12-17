# Thumbnail Budget / Cache Reserve Audit & Constrained-Headroom Evidence

- **Client base commit**: `f76be38d`
- **Worktree / branch**: `/Users/acaz/projects/sSync-client/.worktrees/task_nospace` (`task/nospace-client`)
- **Production thumbnail path change**: **None required** (all documented budget/reserve requirements are met; existing reserve and safety assertions remain intact).

## 1. Documented Policy vs `blobs.rs:1042` and `blobs.rs:1127`

### Documented policy (`docs/CLIENT_API.md`, `crates/ssync-core/src/{blobs,focus,space}.rs`)
- `set_space_reserve` (`docs/CLIENT_API.md:164-170`): downloads that would leave the cache filesystem with less free space than `reserve` (accounting for concurrent `in_flight` claims) return `NoSpace`. Already-local blobs are never refused. A blob whose size the index does not record (unknown thumbnail on single-blob fetch) claims `THUMB_STORED` (`MAX_THUMB_BYTES + ENVELOPE_OVERHEAD` = 1 MiB + 41 B; asserted by `space::tests::unknown_thumbnail_reserves_full_envelope_after_each_unlock`). The core never evicts automatically.
- Low-space recovery (`docs/CLIENT_API.md:578-583`): on `NoSpace`, the host calls `evict_cache` and retries; if space is still insufficient, it stops downloading.
- `thumbnail_step_budgeted` (`docs/CLIENT_API.md:723-736`, `crates/ssync-core/src/blobs.rs:1067-1077`): sizes each dispatch window by the largest authenticated thumbnail ciphertext seen this session (`thumb_seen`, initially `THUMB_STORED`) plus its 37-byte batch frame header, bounded by `max_bytes`, 256 IDs, 32 MiB reply cap, and cache headroom above `in_flight + reserve` (clamped to at least 1 file). Cache publication requires space for the actual accepted ciphertext.

### Observed code behavior
- **`crates/ssync-core/src/blobs.rs:1037-1056`** (`prefetch_parts`):
  1. Verifies each batch item (`len <= stored_len`, BLAKE3 blob ID, AEAD open). Protocol-oversize or corrupt items (`len > THUMB_STORED`, bad digest, bad AEAD) are skipped before `actual`, `largest_thumb`, and `verified`.
  2. Records `g.focus.fetch_batch = Some(true)` and `g.focus.observe(largest_thumb)` **before** line 1042.
  3. Calls `claim.resize(&cache, actual)?` at **line 1042** before the `disk.publish(...)` loop. If `actual` exceeds available space above `in_flight + reserve`, it returns `Err(SsyncError::NoSpace)` atomically: zero blobs from the batch are published, zero corrupt/partial files are written, `claim` drops and releases `in_flight`, and `g.focus.thumbnails` retains all pending IDs.
- **`crates/ssync-core/src/blobs.rs:1127-1142`** (`Window::Bytes(budget)`):
  - Computes `unit = g.focus.thumb_unit()` and `headroom = space::headroom(&self.space, cache)`.
  - Calls `focus::window(budget, headroom, unit, g.focus.fetch_batch)` which takes `fits(window_bytes(budget), unit + 37).min(fits(headroom, unit)).max(1).min(ids)`.

## 2. Documented Atomic `NoSpace` Refusal vs Starvation

1. **Mixed fit + valid large thumbnails when `headroom >= THUMB_STORED` (no starvation)**:
   - After an initial small-preview warm-up (`thumb_seen ≈ 1 KiB`), a mixed batch `[small_1, large_1 (700 KiB), large_2 (700 KiB), small_2]` overshoots constrained headroom (~1.25 MiB) and fails atomically at `blobs.rs:1042` with `Err(SsyncError::NoSpace)` and 0 published bytes.
   - Because `blobs.rs:1040` observed `largest_thumb` (~700 KiB) prior to `claim.resize`, the very next `thumbnail_step_budgeted` call contracts `width` to `1` at `blobs.rs:1127-1138`. `small_1` (and `large_1`) immediately progress without eviction or retry loop. When remaining headroom drops below `THUMB_STORED`, `NoSpace` is returned until the host runs `evict_cache`, after which `large_2` and `small_2` drain cleanly.
2. **Constrained headroom below `THUMB_STORED` (documented atomic `NoSpace` refusal, not starvation)**:
   - When `headroom < THUMB_STORED` (e.g. 400 KiB) and a mixed batch overshoots at `blobs.rs:1042`, `thumb_seen` rises to the valid large thumbnail (~700 KiB) and the next window contracts to `1`. The singleton fallback in `FileReader::blob` claims `THUMB_STORED` (1 MiB + 41 B) and returns `Err(SsyncError::NoSpace)`.
   - This is the documented reserve policy (`CLIENT_API.md:164-170`, `space::tests::unknown_thumbnail_reserves_full_envelope_after_each_unlock`), not starvation: relaxing the single-thumbnail claim would violate the unknown-size reserve safety invariant. Once headroom is restored above `THUMB_STORED`, all queued previews drain cleanly.
3. **Protocol-oversize / corrupt batch item (`> THUMB_STORED`) mixed with small previews under constrained headroom**:
   - Rejected before `actual`, `observe`, and `disk.publish`; zero corrupt entries on disk; `thumb_seen` stays at the small preview size; small previews in the same batch are published and served in the same step while the oversize item is isolated as `ThumbnailResult { bytes: None, failed: true }`.

## 3. Regression Tests & Verification

Added deterministic unit tests in `crates/ssync-core/src/space.rs` (`space::tests::constrained_thumbnails`):
- `mixed_fit_and_large_thumbnail_batch_refuses_atomically_then_contracts_and_progresses`
- `constrained_headroom_below_envelope_refuses_single_thumbnail_until_space_freed`
- `protocol_oversize_batch_item_under_constrained_headroom_leaves_no_corrupt_entry_and_serves_small_previews`

Commands executed in `/Users/acaz/projects/sSync-client/.worktrees/task_nospace`:
```sh
cargo test -p ssync-core --lib -- space::tests focus::tests
cargo test -p ssync-core --test vault -- focus_consumers
```

Results:
- `space::tests` + `focus::tests`: **9 passed, 0 failed** (including both existing reserve tests `overlapping_claims_cannot_spend_the_same_free_bytes` and `unknown_thumbnail_reserves_full_envelope_after_each_unlock`, plus all 3 new constrained-headroom tests).
- `vault` (`focus_consumers`): **21 passed, 0 failed, 2 ignored** (the 2 `SSYNC_SERVER_BIN`-gated tests).
