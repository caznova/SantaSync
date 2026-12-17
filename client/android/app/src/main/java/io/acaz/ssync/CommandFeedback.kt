package io.acaz.ssync

import kotlin.coroutines.AbstractCoroutineContextElement
import kotlin.coroutines.CoroutineContext
import kotlin.coroutines.coroutineContext
import kotlinx.coroutines.flow.update

internal enum class WindowAction { Connect, Unlock, Forget, Refresh, Pin, Cache, Reserve, Acknowledge, Mutate, Transfer, Security, Maintenance }
internal data class CommandNotice(val action: WindowAction, val message: Int)

/** Only submitted commands carry this context. Page loads and navigation remain screen-owned. */
internal class CommandFeedback(val owner: Installation, val action: WindowAction) : AbstractCoroutineContextElement(Key) {
    companion object Key : CoroutineContext.Key<CommandFeedback>
}

internal suspend fun publishCommandMessage(message: Int): Boolean {
    val feedback = coroutineContext[CommandFeedback] ?: return false
    feedback.owner.publish {
        feedback.owner.commandNotices.update { it + CommandNotice(feedback.action, message) }
    }
    return true
}

/** Don't also render the error in the (possibly already disposed) submitting page. */
internal suspend fun SsyncError.forPage(): SsyncError? = if (publishCommandMessage(messageId())) null else this
