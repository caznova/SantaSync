package io.acaz.ssync

/** An allowlist, not format detection for arbitrary decoders. Never invoke a codec to probe a
 * container whose demux/animation allocation is unknown. See android/README.md for the budget. */
internal object ImageBudget {
    const val ENCODED_LIMIT = 8 * 1024 * 1024
    private const val LIMIT = 64L * 1024 * 1024
    data class Frame(val width: Int, val height: Int)

    fun plan(b: ByteArray): Frame? {
        if (b.size !in 12..ENCODED_LIMIT) return null
        fun u(i: Int) = b[i].toInt() and 255
        fun be16(i: Int) = u(i) * 256 + u(i + 1)
        fun u32(i: Int) = (be16(i).toLong() shl 16) + be16(i + 2)
        fun le(i: Int, n: Int) = (0 until n).fold(0L) { a, j -> a or (u(i+j).toLong() shl (8*j)) }
        fun tag(i: Int, s: String) = i >= 0 && i + s.length <= b.size && s.indices.all { u(i+it) == s[it].code }
        fun frame(w: Long, h: Long, unit: Int): Frame? {
            if (w !in 1..65535L || h !in 1..65535L) return null
            val pixels = ((w+31)/32*32) * ((h+31)/32*32)
            return if (4L*MIB + 3L*b.size + pixels*unit <= LIMIT) Frame(w.toInt(), h.toInt()) else null
        }
        if (be16(0) == 0xffd8) {
            var i = 2
            while (i+4 <= b.size && u(i++) == 255) {
                while (i < b.size && u(i) == 255) i++
                if (i+3 > b.size) return null
                val marker = u(i++); val n = be16(i)
                if (n < 2 || i+n > b.size) return null
                when (marker) {
                    0xc0, 0xc2 -> {
                        if (n < 8 || u(i+2) != 8 || u(i+7) !in listOf(1,3,4) || n != 8+3*u(i+7)) return null
                        return frame(be16(i+5).toLong(), be16(i+3).toLong(), if (marker == 0xc0) 16 else 32)
                    }
                    in 0xe0..0xef, 0xfe, 0xdb, 0xc4, 0xdd -> i += n
                    else -> return null
                }
            }
        }
        if (tag(0, "\u0089PNG\r\n\u001a\n") && b.size >= 33 && u32(8) == 13L && tag(12,"IHDR")) {
            val f = frame(u32(16),u32(20),24) ?: return null
            var i = 33
            while (i + 12 <= b.size) {
                val n = u32(i)
                if (n > b.size-i-12) return null
                when {
                    tag(i+4,"IEND") -> return if (n == 0L && i+12 == b.size) f else null
                    listOf("IDAT","PLTE","tRNS","gAMA","sRGB","cHRM","pHYs","bKGD","tIME").none { tag(i+4,it) } -> return null
                }
                i += n.toInt()+12
            }
        }
        if (tag(0,"RIFF") && tag(8,"WEBP") && le(4,4) == b.size-8L) {
            // Only the simple (single VP8/VP8L chunk) static profile. Extended WebP may
            // carry animation or multiple canvases; do not estimate it from the VP8X dimensions.
            if (b.size < 25 || 20L + ((le(16,4)+1)/2)*2 != b.size.toLong()) return null
            if (tag(12,"VP8 ") && b.size >= 30 && tag(23,"\u009d\u0001\u002a"))
                return frame(le(26,2) and 0x3fff, le(28,2) and 0x3fff,32)
            if (tag(12,"VP8L") && u(20) == 0x2f) {
                val wh = le(21,4)
                if (wh ushr 29 != 0L) return null
                return frame(1 + (wh and 0x3fff), 1 + ((wh ushr 14) and 0x3fff),32)
            }
        }
        return null
    }
}

internal class PreviewOnly : Exception()
