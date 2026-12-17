package io.acaz.ssync

import android.view.inputmethod.EditorInfo
import androidx.compose.runtime.Composable
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.platform.InterceptPlatformTextInput
import androidx.compose.ui.platform.PlatformTextInputMethodRequest

/** Apply to all editors, including search and the server URI, without changing their keyboard layout. */
@OptIn(ExperimentalComposeUiApi::class)
@Composable
fun PrivateInput(content: @Composable () -> Unit) {
    InterceptPlatformTextInput(interceptor = { original, next ->
        next.startInputMethod(PlatformTextInputMethodRequest { info ->
            original.createInputConnection(info).also {
                info.imeOptions = info.imeOptions or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            }
        })
    }, content = content)
}
