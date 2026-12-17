package io.acaz.ssync

import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.runTest
import org.junit.Assert.*
import org.junit.Test

class ViewerSwipeCancellationReviewTest {
    @Test fun returningFromTheEdgeEndsCancelledNeighbourSearch() = runTest {
        val base = fake()
        val template = base.child(ROOT_ID, "readme.txt")
        val photos = (0..4).map { template.copy(id = it.toString(16).padStart(32, '0'), mime = "image/jpeg") }
        val selected = photos[2]
        var edgeJob: Job? = null
        val vault = object : SsyncVault by base {
            override fun get_node(id: String) = photos.single { it.id == id }
            override fun list_children(parent_id: String, sort: SortKey, descending: Boolean, offset: UInt, limit: UInt): List<Node> {
                edgeJob?.cancel() // settledPage changed while the real listing call was on IO
                return photos.drop(offset.toInt()).take(limit.toInt())
            }
        }
        val viewer = ViewerViewModel(vault, selected.id, io = StandardTestDispatcher(testScheduler))
        viewer.load(2)
        assertEquals(photos, viewer.ui.value.items)
        assertFalse(viewer.ui.value.settling)
        val job = launch(start = CoroutineStart.LAZY) { viewer.near(photos.first().id) }
        edgeJob = job
        job.start(); job.join(); edgeJob = null
        viewer.near(selected.id) // new settledPage effect, like a swipe back to the middle
        assertFalse("viewer still says it is looking for neighbours with no search running", viewer.ui.value.settling)
    }
}
