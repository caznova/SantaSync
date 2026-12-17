package io.acaz.ssync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SuggestionChip
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp

/** The default per-row choice, mirroring macOS `UploadConflictSheet`: identical files skip, others keep both. */
internal fun defaultChoice(c: UploadConflict): ConflictChoice = stagedChoice(c, null)

/**
 * Duplicate resolution before an upload starts. Each row shows local vs vault size/date,
 * a "Likely identical" badge, and Skip / Overwrite / Keep Both chips (`kind_mismatch` is locked to Skip).
 * [onContinue] receives `local_id -> choice`; [onCancelAll] drops the whole batch.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun UploadConflictDialog(
    conflicts: List<UploadConflict>,
    totalFiles: Int,
    onCancelAll: () -> Unit,
    onContinue: (Map<String, ConflictChoice>) -> Unit,
) {
    val choices = remember(conflicts) { mutableStateMapOf<String, ConflictChoice>().apply { conflicts.forEach { put(it.local_id, defaultChoice(it)) } } }
    fun setAll(choice: ConflictChoice) = conflicts.forEach {
        choices[it.local_id] = if (it.conflict_kind == "kind_mismatch") ConflictChoice.Skip else choice
    }
    AlertDialog(
        onDismissRequest = { /* an explicit decision is required */ },
        title = { Text(stringResource(R.string.conflict_title, conflicts.size)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(stringResource(R.string.conflict_message, conflicts.size, totalFiles), style = MaterialTheme.typography.bodySmall)
                FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    AssistChip(onClick = { setAll(ConflictChoice.Skip) }, label = { Text(stringResource(R.string.conflict_skip_all)) })
                    AssistChip(onClick = { setAll(ConflictChoice.Overwrite) }, label = { Text(stringResource(R.string.conflict_overwrite_all)) })
                    AssistChip(onClick = { setAll(ConflictChoice.KeepBoth) }, label = { Text(stringResource(R.string.conflict_keep_all)) })
                }
                LazyColumn(Modifier.fillMaxWidth().heightIn(max = 380.dp)) {
                    items(conflicts, key = { it.local_id }) { c -> ConflictRow(c, choices[c.local_id] ?: defaultChoice(c)) { choices[c.local_id] = it } }
                }
            }
        },
        confirmButton = { Button(onClick = { onContinue(choices.toMap()) }) { Text(stringResource(R.string.conflict_continue)) } },
        dismissButton = { TextButton(onClick = onCancelAll) { Text(stringResource(R.string.conflict_cancel_all)) } },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ConflictRow(c: UploadConflict, choice: ConflictChoice, onChoice: (ConflictChoice) -> Unit) {
    val mismatch = c.conflict_kind == "kind_mismatch"
    Column(Modifier.fillMaxWidth().padding(vertical = 6.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            Text(c.relative_path, Modifier.weight(1f), maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.titleSmall)
            if (c.likely_identical) SuggestionChip(onClick = {}, label = { Text(stringResource(R.string.conflict_identical)) })
        }
        Text(stringResource(R.string.conflict_local, formatBytes(c.local_size.toLong()), formatDate(c.local_mtime_ms)), style = MaterialTheme.typography.bodySmall)
        Text(stringResource(R.string.conflict_vault,
            if (c.existing.kind == NodeKind.Dir) stringResource(R.string.kind_folder) else formatBytes(c.existing.size.toLong()),
            formatDate(c.existing.mtime_ms)), style = MaterialTheme.typography.bodySmall)
        if (mismatch) Text(stringResource(R.string.conflict_kind_mismatch), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for ((value, label) in listOf(ConflictChoice.Skip to R.string.conflict_skip, ConflictChoice.Overwrite to R.string.conflict_overwrite,
                ConflictChoice.KeepBoth to R.string.conflict_keep_both)) {
                FilterChip(selected = choice == value, onClick = { onChoice(value) }, enabled = !mismatch || value == ConflictChoice.Skip,
                    label = { Text(stringResource(label)) })
            }
        }
        HorizontalDivider()
    }
}
