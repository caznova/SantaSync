package io.acaz.ssync

/** Test-only observer of event ordering. No policy values, logging, or persistence. */
internal object PolicyEditTrace {
    @Volatile var observe: ((String) -> Unit)? = null
    fun event(stage: String) { observe?.invoke(stage) }
}
