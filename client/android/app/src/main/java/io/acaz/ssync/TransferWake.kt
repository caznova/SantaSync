package io.acaz.ssync

/** Daily transfer windows are UTC minutes since midnight in the integrated contract (CLIENT_API §7.2). */
internal fun inWindow(w: TimeWindowConfig, utcMinute: Long): Boolean {
    val start = w.startMinute.toLong()
    val end = w.endMinute.toLong()
    return if (start < end) utcMinute >= start && utcMinute < end else utcMinute >= start || utcMinute < end
}

internal fun utcMinute(nowMs: Long): Long = (nowMs / 60_000L) % 1440L

/**
 * Milliseconds from [nowMs] until the first minute boundary inside one of the policy's windows:
 * 0 when transfers are allowed now (no windows, or the current minute is inside one). Used for
 * the time-window wake: WorkManager becomes eligible when the block lifts.
 */
internal fun nextWindowStartMs(policy: TransferPolicyConfig, nowMs: Long): Long {
    if (policy.windows.isEmpty()) return 0L
    val nowMinute = utcMinute(nowMs)
    if (policy.windows.any { inWindow(it, nowMinute) }) return 0L
    val todayUtc = nowMs - nowMs % DAY_MS
    val minuteStart = nowMs - nowMs % 60_000L
    var best = Long.MAX_VALUE
    for (w in policy.windows) {
        for (day in 0L..1L) {
            val start = todayUtc + day * DAY_MS + w.startMinute.toLong() * 60_000L
            if (start >= minuteStart && inWindow(w, utcMinute(start))) best = minOf(best, start)
        }
    }
    return (best - nowMs).coerceAtLeast(0L)
}

/** `HH:MM` in UTC for a minute since midnight. */
internal fun utcClock(minute: UShort): String = "%02d:%02d".format(minute.toInt() / 60, minute.toInt() % 60)

/** Parses `H:MM` or `HH:MM` (UTC) into minutes since midnight, or null. `24:00` is the end of the day. */
internal fun parseUtcClock(text: String): UShort? {
    val m = Regex("^(\\d{1,2}):(\\d{2})$").matchEntire(text.trim()) ?: return null
    val h = m.groupValues[1].toInt()
    val min = m.groupValues[2].toInt()
    if (h > 24 || min > 59 || h * 60 + min > 1440) return null
    return (h * 60 + min).toUShort()
}

/** Core validation (`TransferPolicy::validate`): 0 <= start < 1440, 0 < end <= 1440, start != end. */
internal fun windowProblem(start: UShort, end: UShort): Boolean = start >= 1440u || end > 1440u || end == 0u.toUShort() || start == end

private const val DAY_MS = 86_400_000L
