package io.acaz.ssync

import android.content.Context
import android.util.Xml
import java.io.File
import java.io.FileNotFoundException
import org.xmlpull.v1.XmlPullParser

/** PrefsSettings(context) reuses Android's cached SharedPreferences; it is not a disk oracle. */
internal fun persistedPolicyMatches(context: Context, expected: TransferPolicyConfig): Boolean {
    val file = File(context.applicationInfo.dataDir, "shared_prefs/settings.xml")
    val values = mutableMapOf<String, String>()
    try {
        file.inputStream().use { input ->
            val parser = Xml.newPullParser()
            parser.setInput(input, "UTF-8")
            while (parser.next() != XmlPullParser.END_DOCUMENT) {
                if (parser.eventType != XmlPullParser.START_TAG) continue
                val name = parser.getAttributeValue(null, "name") ?: continue
                when (parser.name) {
                    "boolean" -> values[name] = parser.getAttributeValue(null, "value")
                    "string" -> values[name] = parser.nextText()
                }
            }
        }
    } catch (_: FileNotFoundException) {
        // SharedPreferences may be between renaming the old file and writing the new one.
        return false
    }
    return values["transfer_paused"] == expected.paused.toString() &&
        values["transfer_wifi_lan_only"] == expected.wifiLanOnly.toString() &&
        values["transfer_schedule_windows"] == expected.windows.joinToString(",") { "${it.startMinute}-${it.endMinute}" }
}
