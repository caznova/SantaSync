package io.acaz.ssync

import java.text.DateFormat
import java.util.Date
import java.util.Locale

fun formatBytes(bytes: Long): String {
    val units = arrayOf("B", "KB", "MB", "GB", "TB")
    var v = bytes.toDouble().coerceAtLeast(0.0)
    var i = 0
    while (v >= 1024 && i < units.size - 1) { v /= 1024; i++ }
    return if (i == 0) "${v.toLong()} ${units[0]}" else String.format(Locale.getDefault(), "%.1f %s", v, units[i])
}

fun formatDate(ms: Long): String =
    if (ms <= 0) "" else DateFormat.getDateInstance(DateFormat.MEDIUM).format(Date(ms))

fun formatDateTime(ms: Long): String =
    if (ms <= 0) "" else DateFormat.getDateTimeInstance(DateFormat.MEDIUM, DateFormat.SHORT).format(Date(ms))

fun percent(done: Long, total: Long): Int = if (total <= 0) 100 else ((done * 100) / total).toInt().coerceIn(0, 100)

fun formatDuration(ms: Long): String {
    val total = (ms / 1000).coerceAtLeast(0)
    val h = total / 3600; val m = (total % 3600) / 60; val sec = total % 60
    return if (h > 0) String.format(Locale.ROOT, "%d:%02d:%02d", h, m, sec) else String.format(Locale.ROOT, "%d:%02d", m, sec)
}

/** "12.3 MB/s" style speed. */
fun formatSpeed(bps: Long): String = formatBytes(bps) + "/s"

fun formatEta(seconds: Long): String = if (seconds <= 0) "" else formatDuration(seconds * 1000)
