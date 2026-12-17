package io.acaz.ssync

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Bounded source-folder traversal over a synthetic provider: empty, wide, cancellation and
 * provider-error folders, all without silent loss. Every listing round trip and row is counted,
 * so the measurements pin exactly one projected query per directory and one row of lookahead.
 *
 * These drive [SourceTreeWalk] directly with a counting [ChildSource]; on Android the same walk
 * runs over [SafChildSource] and one projected DocumentsContract child cursor per directory.
 */
class SourceTreeWalkTest {

    /** Rows are generated per pull, so a wide folder is never materialized by the fake itself. */
    private class FakeSource : ChildSource {
        class Dir(val count: Int, val rowsBeforeThrow: Int? = null, val row: (Int) -> ChildRow)

        var queries = 0
        var rowsRead = 0
        var openListings = 0
            private set
        var peakOpenListings = 0
            private set
        var closedListings = 0
            private set
        private val dirs = HashMap<String, Dir>()
        val unlistable = HashSet<String>()

        fun dir(id: String, vararg rows: ChildRow) { dirs[id] = Dir(rows.size, null) { rows[it] } }
        fun wide(id: String, count: Int, row: (Int) -> ChildRow) { dirs[id] = Dir(count, null, row) }
        fun dying(id: String, count: Int, rowsBeforeThrow: Int, row: (Int) -> ChildRow) {
            dirs[id] = Dir(count, rowsBeforeThrow, row)
        }

        override fun listChildren(parentDocumentId: String): ChildListing? {
            queries++
            if (parentDocumentId in unlistable) return null
            return dirs[parentDocumentId]?.let { FakeListing(it) }
        }

        private inner class FakeListing(private val dir: Dir) : ChildListing {
            private var i = 0
            private var closed = false

            init {
                openListings++
                if (openListings > peakOpenListings) peakOpenListings = openListings
            }

            override fun next(): ChildRow? {
                check(!closed) { "listing is closed" }
                if (dir.rowsBeforeThrow != null && i >= dir.rowsBeforeThrow) throw RuntimeException("provider died mid-listing")
                if (i >= dir.count) return null
                rowsRead++
                return dir.row(i++)
            }

            override fun close() {
                if (closed) return
                closed = true
                openListings--
                closedListings++
            }
        }
    }

    private fun fileRow(id: String, name: String = id, size: ULong? = 1024uL, modified: Long? = 1L) =
        ChildRow(id, name, "application/octet-stream", size, modified)

    private fun dirRow(id: String, name: String = id) = ChildRow(id, name, SOURCE_MIME_TYPE_DIR, null, null)

    private fun walk(
        source: FakeSource,
        rootId: String = "root",
        rootName: String? = "Photos",
        bounds: SourceTreeWalk.Bounds = SourceTreeWalk.Bounds(),
        cancelled: () -> Boolean = { false },
    ) = SourceTreeWalk(
        source = source,
        rootDocumentId = rootId,
        rootName = rootName,
        bounds = bounds,
        cancelled = cancelled,
        describe = { _, relativePath -> relativePath },
    )

    private fun SourceTreeWalk<String>.drain(): List<String> {
        val out = ArrayList<String>()
        while (hasNext()) out.add(next())
        return out
    }

    // -- empty --

    @Test fun emptyFolderYieldsNothingAfterOneListing() {
        val source = FakeSource().apply { dir("root") }
        val walked = walk(source)
        assertEquals(emptyList<String>(), walked.drain())
        assertEquals("exactly one listing round trip for one directory", 1, source.queries)
        assertEquals("the empty listing is closed at exhaustion", 0, source.openListings)
        walked.close()
    }

    @Test fun emptySubfoldersProduceNoEntriesAndCloseEveryListing() {
        val source = FakeSource().apply {
            dir("root", dirRow("a"), dirRow("b"))
            dir("a")
            dir("b")
        }
        val walked = walk(source)
        assertEquals(emptyList<String>(), walked.drain())
        assertEquals("one listing per directory, none per child", 3, source.queries)
        assertEquals(3, source.closedListings)
        assertEquals(0, source.openListings)
    }

    // -- wide --

    @Test fun wideFolderStreamsEveryRowFromOneQuery() {
        val source = FakeSource()
        source.wide("root", 100_000) { i -> fileRow("f$i", "file%06d.bin".format(i)) }
        val walked = walk(source, rootName = "")
        val started = System.nanoTime()
        val paths = walked.drain()
        val elapsedMs = (System.nanoTime() - started) / 1_000_000
        println("walk 100000 wide rows: ${source.queries} query, ${source.rowsRead} rows read, " +
            "peak ${source.peakOpenListings} open listing, $elapsedMs ms")
        assertEquals(100_000, paths.size)
        assertEquals("every row exactly once, none lost or duplicated", 100_000, paths.toSet().size)
        assertEquals("file000000.bin", paths.first())
        assertEquals("file099999.bin", paths.last())
        assertEquals("one projected query per directory, none per child", 1, source.queries)
        assertEquals(100_000, source.rowsRead)
        assertEquals("one open listing at a time for a flat folder", 1, source.peakOpenListings)
        assertEquals(0, source.openListings)
        walked.close()
    }

    @Test fun halfAMillionRowsStayLazyWithOneRowOfLookahead() {
        val source = FakeSource()
        source.wide("root", 500_000) { i -> fileRow("f$i") }
        val walked = walk(source, rootName = "")
        val started = System.nanoTime()
        var yielded = 0
        while (walked.hasNext()) {
            assertEquals("exactly one row is pulled ahead of the consumer", 1, source.rowsRead - yielded)
            assertEquals("f$yielded", walked.next())
            yielded++
        }
        val elapsedMs = (System.nanoTime() - started) / 1_000_000
        println("walk 500000 rows: ${source.queries} query, 1 row lookahead, " +
            "$elapsedMs ms (${500_000_000L / maxOf(elapsedMs, 1)} rows/s)")
        assertEquals(500_000, yielded)
        assertEquals("no row is read past the end", 500_000, source.rowsRead)
        assertEquals(0, source.openListings)
        walked.close()
    }

    @Test fun depthFirstOrderAndPathsKeepTheRootName() {
        val source = FakeSource().apply {
            dir("root", fileRow("a.txt"), dirRow("b"), fileRow("c.txt"))
            dir("b", fileRow("d.txt"), dirRow("e"))
            dir("e", fileRow("f.txt"))
        }
        val walked = walk(source, rootName = "Photos")
        assertEquals(
            listOf("Photos/a.txt", "Photos/b/d.txt", "Photos/b/e/f.txt", "Photos/c.txt"),
            walked.drain(),
        )
    }

    @Test fun aBlankRootNameYieldsPathsRelativeToTheTree() {
        val source = FakeSource().apply { dir("root", fileRow("a.txt")) }
        assertEquals(listOf("a.txt"), walk(source, rootName = null).drain())
        assertEquals(listOf("a.txt"), walk(source, rootName = "").drain())
        assertThrows(SsyncError.Io::class.java) { walk(source, rootName = "bad/name").drain() }
    }

    // -- cancellation and close --

    @Test fun cancelBeforeAnyPullOpensNothing() {
        val source = FakeSource().apply { dir("root", fileRow("a.txt")) }
        val walked = walk(source, cancelled = { true })
        assertThrows(SsyncError.Cancelled::class.java) { walked.drain() }
        assertEquals("no provider round trip before the first row", 0, source.queries)
        walked.close()
    }

    @Test fun cancelMidWalkStopsBeforeTheNextRowAndCloseReleasesTheCursor() {
        val source = FakeSource()
        source.wide("root", 10_000) { i -> fileRow("f$i") }
        val walked = walk(source, rootName = "", cancelled = { source.rowsRead >= 256 })
        val got = ArrayList<String>()
        assertThrows(SsyncError.Cancelled::class.java) { for (path in walked) got += path }
        assertEquals(256, got.size)
        assertEquals("cancellation reads no further row", 256, source.rowsRead)
        assertEquals(1, source.openListings)
        walked.close()
        assertEquals("close releases the open cursor of the dropped tail", 0, source.openListings)
        assertEquals(1, source.closedListings)
        assertEquals("the tail stays unenumerated after close", 256, source.rowsRead)
        assertThrows(IllegalStateException::class.java) { walked.hasNext() }
    }

    @Test fun pullingOneWindowThenClosingNeverTouchesTheTail() {
        val source = FakeSource()
        source.wide("root", 10_000) { i -> fileRow("f$i") }
        val walked = walk(source, rootName = "")
        repeat(256) {
            assertTrue(walked.hasNext())
            walked.next()
        }
        assertEquals("the pulled window never reads ahead", 256, source.rowsRead)
        assertTrue(walked.hasNext())
        assertEquals("only the lookahead row is read past the window", 257, source.rowsRead)
        walked.close()
        assertEquals(0, source.openListings)
        walked.close()
        assertEquals("close is idempotent", 257, source.rowsRead)
        assertThrows(IllegalStateException::class.java) { walked.next() }
    }

    @Test fun aDroppedStagedTailClosesItsCursorThroughTheWalk() {
        val source = FakeSource()
        source.wide("root", 10_000) { i -> fileRow("f$i") }
        val walked = walk(source, rootName = "")
        val admitted = ArrayList<String>()
        lateinit var admission: StagedAdmission<String>
        admission = StagedAdmission(
            window = 256,
            items = walked,
            describe = { s -> UploadCandidate(relative_path = s, size = 0uL, mtime_ms = 0L) },
            check = { emptyList() },
            decide = { ConflictChoice.Skip },
            admit = { s, _ -> admitted += s; true },
        )
        admission.stage()
        assertEquals(256, admitted.size)
        admission.cancel()
        assertTrue(admission.stage().finished)
        // The admission dropped the tail; the plan's release closes the walk and its cursor.
        walked.close()
        assertEquals(256, admitted.size)
        assertTrue("the tail is dropped unenumerated, rows read ${source.rowsRead}", source.rowsRead <= 258)
        assertEquals(0, source.openListings)
    }

    // -- provider errors, without silent loss --

    @Test fun unlistableRootFailsInsteadOfAnEmptyFolder() {
        val source = FakeSource().apply { unlistable += "root" }
        assertThrows(SsyncError.Io::class.java) { walk(source).drain() }
        assertEquals(1, source.queries)
    }

    @Test fun unlistableSubfolderFailsInsteadOfSilentlyLosingItsFiles() {
        val source = FakeSource().apply {
            dir("root", fileRow("keep.txt"), dirRow("sub"), fileRow("also.bin"))
            unlistable += "sub"
        }
        val walked = walk(source, rootName = "")
        val e = assertThrows(SsyncError.Io::class.java) { walked.drain() }
        assertEquals("Source folder cannot be listed", e.message)
        walked.close()
        assertEquals(0, source.openListings)
    }

    @Test fun providerDeathMidListingSurfacesAfterTheDeliveredRows() {
        val source = FakeSource()
        source.dying("root", 10, rowsBeforeThrow = 3) { i -> fileRow("f$i") }
        val walked = walk(source, rootName = "")
        val got = ArrayList<String>()
        val e = assertThrows(SsyncError.Io::class.java) {
            for (path in walked) got += path
        }
        assertEquals("the delivered prefix arrives before the failure", listOf("f0", "f1", "f2"), got)
        assertTrue("the provider failure is preserved", e.cause is RuntimeException)
        walked.close()
        assertEquals("the failed listing is still released", 0, source.openListings)
    }

    @Test fun malformedRowsFailTheWalkInsteadOfSkipped() {
        val bad = listOf(
            ChildRow(null, "name.txt", "text/plain", 1uL, 1L),
            ChildRow("x", null, "text/plain", 1uL, 1L),
            ChildRow("x", "  ", "text/plain", 1uL, 1L),
            ChildRow("x", "a/b.txt", "text/plain", 1uL, 1L),
            ChildRow("x", "name.txt", null, 1uL, 1L),
        )
        for (row in bad) {
            val source = FakeSource().apply { dir("root", fileRow("ok.txt"), row, fileRow("lost.txt")) }
            val walked = walk(source, rootName = "")
            val got = ArrayList<String>()
            assertThrows(SsyncError.Io::class.java) {
                for (path in walked) got += path
            }
            assertEquals("entries before the malformed row arrive, the rest never silently do", listOf("ok.txt"), got)
            walked.close()
        }
    }

    @Test fun missingMetadataIsPerEntryNotALostEntry() {
        val source = FakeSource().apply {
            dir("root", fileRow("bare.txt", size = null, modified = null), fileRow("full.txt"))
        }
        assertEquals(listOf("bare.txt", "full.txt"), walk(source, rootName = "").drain())
    }

    // -- bounds --

    @Test fun theDocumentBoundFailsExplicitlyInsteadOfTruncating() {
        val source = FakeSource()
        source.wide("root", 1_000) { i -> fileRow("f$i") }
        val walked = walk(source, rootName = "", bounds = SourceTreeWalk.Bounds(maxDocuments = 100))
        val got = ArrayList<String>()
        val e = assertThrows(SsyncError.Io::class.java) {
            for (path in walked) got += path
        }
        assertEquals("the bound admits exactly its budget before failing", 100, got.size)
        assertEquals("Source folder holds more than 100 documents", e.message)
        walked.close()
        assertEquals("the first row past the budget trips the bound", 101, source.rowsRead)
    }

    @Test fun aChildIdCycleTripsTheDirectoryBoundNotARunawayWalk() {
        val source = FakeSource().apply {
            dir("root", dirRow(id = "root", name = "loop"))
            // "root" already resolves, so every descent re-lists the same directory.
        }
        val walked = walk(source, bounds = SourceTreeWalk.Bounds(maxDirectories = 8, maxDepth = 5))
        assertThrows(SsyncError.Io::class.java) { walked.drain() }
        assertTrue("the walk stops at the bound, queries ${source.queries}", source.queries <= 8)
        walked.close()
        assertEquals(0, source.openListings)
    }

    @Test fun theDirectoryBoundStopsAnInconsistentFanOut() {
        val source = FakeSource()
        source.dir("root", *(0 until 20).map { dirRow("d$it") }.toTypedArray())
        for (i in 0 until 20) source.dir("d$i")
        val walked = walk(source, bounds = SourceTreeWalk.Bounds(maxDirectories = 10))
        assertThrows(SsyncError.Io::class.java) { walked.drain() }
        assertTrue("no more listings than the bound allows, queries ${source.queries}", source.queries <= 10)
        walked.close()
    }

    @Test fun theDepthBoundStopsAnInconsistentNesting() {
        val source = FakeSource()
        source.dir("root", dirRow("d0"))
        for (i in 0 until 100) {
            val child = if (i == 99) arrayOf(fileRow("bottom.txt")) else arrayOf(dirRow("d${i + 1}"))
            source.dir("d$i", *child)
        }
        val walked = walk(source, rootName = "", bounds = SourceTreeWalk.Bounds(maxDepth = 8))
        assertThrows(SsyncError.Io::class.java) { walked.drain() }
        walked.close()
        assertEquals(0, source.openListings)
    }
}
