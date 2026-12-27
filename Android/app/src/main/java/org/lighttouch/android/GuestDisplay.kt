package org.lighttouch.android

import android.content.Context
import android.os.RemoteException
import android.os.Bundle
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect

private const val TAG = "LightTouchInput"

/** Intersect the last outside sample and the first inside sample, including diagonal corner entries. */
internal fun Rect.entryPoint(outside: Offset, inside: Offset): Offset {
    val delta = outside - inside
    val tx = when {
        outside.x < left -> (left - inside.x) / delta.x
        outside.x > right -> (right - inside.x) / delta.x
        else -> 1f
    }
    val ty = when {
        outside.y < top -> (top - inside.y) / delta.y
        outside.y > bottom -> (bottom - inside.y) / delta.y
        else -> 1f
    }
    return inside + delta * minOf(tx, ty)
}

/** Pointer IDs survive crossing and index changes. Pixel mapping belongs to native domain. */
class GuestDisplay(context: Context, private val onError: (String) -> Unit = {}, private val isActiveOwner: () -> Boolean = { true }, private val ownerTicket: () -> Long = { 1L }, private val engine: () -> IEngine?) : SurfaceView(context), SurfaceHolder.Callback {
    // A newly created view cannot continue contacts owned by the previous Surface.
    private var rejectedGesture = true
    private var borderPoint: Offset? = null
    private val screenOrigin = IntArray(2)
    private val lease = WorkerDisplayLease()
    private var leasedWorker: IEngine? = null
    private var surfaceWidth = 0
    private var surfaceHeight = 0
    private var forwardedBatches = 0L
    private var rejectedBatches = 0L
    private var cancellationRequests = 0L
    private var suppressedContinuations = 0L
    private var inputGeneration = 0L
    private var expectedCancellationBatches = 0L
    private val contactIds = mutableSetOf<Int>()
    /** Main-thread observations of Android admission, never guest delivery proof. */
    internal fun inputObservations(): Bundle = Bundle().apply {
        putLong("forwardedBatches", forwardedBatches)
        putLong("rejectedBatches", rejectedBatches)
        putLong("cancellationRequests", cancellationRequests)
        putLong("suppressedContinuations", suppressedContinuations)
        putLong("inputGeneration", inputGeneration)
        putLong("expectedCancellationBatches", expectedCancellationBatches)
        putIntArray("androidContactIds", contactIds.toIntArray().sortedArray())
        putBoolean("awaitingNewDown", rejectedGesture)
    }
    init {
        contentDescription = "Guest display"
        holder.addCallback(this)
        isFocusable = true
    }
    private fun ownedWorker(): Pair<IEngine, Long>? {
        val worker = leasedWorker ?: return null
        val current = engine() ?: return null
        val token = lease.forWorker(current.asBinder())
        if (token == 0L || current.asBinder() !== worker.asBinder()) return null
        return worker to token
    }
    private fun dropLocalGesture() { rejectedGesture = true; borderPoint = null; contactIds.clear(); inputGeneration = 0L }
    private fun cancelGesture(releaseWorkerInput: Boolean = true) {
        dropLocalGesture()
        if (releaseWorkerInput) ownedWorker()?.let { (worker, token) ->
            try { cancellationRequests++; worker.cancelDisplayInput(token) } catch (_: RemoteException) { lease.clear() }
        }
    }
    /** Only an explicit current foreground/focused owner can acquire a lease. */
    internal fun attachActiveSurface() {
        if (!isActiveOwner() || !hasWindowFocus()) return
        val worker = engine() ?: return
        try {
            val ticket = ownerTicket()
            var token = lease.forOwner(worker.asBinder(), ticket)
            if (token == 0L) {
                // Only a genuine UI authority epoch/new worker may reset this
                // binding. A callback with the same epoch never remints a lease.
                releaseOwnedSurface()
                dropLocalGesture()
                token = worker.claimDisplay()
                if (token <= 0) { onError("Guest display ownership was not admitted"); return }
                leasedWorker = worker; lease.bind(worker.asBinder(), token, ticket)
            }
            if (!holder.surface.isValid) return // Authority survives Surface loss.
            val error = worker.attachDisplay(token, holder.surface)
            if (error.isNotEmpty()) { dropLocalGesture(); onError(error) }
        } catch (failure: RemoteException) {
            dropLocalGesture(); lease.clear(); onError("Guest worker unavailable; display was detached")
        }
    }
    private fun releaseOwnedSurface() {
        dropLocalGesture()
        ownedWorker()?.let { (worker, token) -> try { worker.releaseDisplay(token) } catch (_: RemoteException) { } }
        leasedWorker = null; lease.clear()
    }
    /** A late old Activity stop cannot pause the new native owner. */
    internal fun backgroundOwnedDisplay() {
        dropLocalGesture()
        ownedWorker()?.let { (worker, token) -> try { worker.backgroundDisplay(token) } catch (_: RemoteException) { } }
        releaseOwnedSurface()
    }
    internal fun retireDisplay() = releaseOwnedSurface()
    internal fun cancelOwnedGesture() = cancelGesture()
    override fun surfaceCreated(holder: SurfaceHolder) { attachActiveSurface() }
    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        if (surfaceWidth > 0 && surfaceHeight > 0 && (surfaceWidth != width || surfaceHeight != height))
            cancelGesture(releaseWorkerInput = contactIds.isNotEmpty())
        surfaceWidth = width; surfaceHeight = height
        // A callback never claims for a retired Activity/View.
        attachActiveSurface()
    }
    override fun surfaceDestroyed(holder: SurfaceHolder) {
        dropLocalGesture()
        ownedWorker()?.let { (worker, token) -> try { worker.detachDisplay(token) } catch (_: RemoteException) { } }
        // Keep the captured authority so a following onStop can still pause.
    }
    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (!hasWindowFocus) cancelGesture() else attachActiveSurface()
    }
    /** A border down belongs to the background until the finger crosses the displayed glass. */
    internal fun onBorderTouch(event: MotionEvent): Boolean {
        getLocationOnScreen(screenOrigin)
        val point = Offset(event.rawX - screenOrigin[0], event.rawY - screenOrigin[1])
        val bounds = Rect(0f, 0f, width.toFloat(), height.toFloat())
        if (event.actionMasked == MotionEvent.ACTION_DOWN) {
            if (!rejectedGesture || point in bounds || bounds.isEmpty || !isActiveOwner()) return false
            borderPoint = point
            return true
        }
        // A replacement view or a cancelled gesture must not accept the old stream.
        val previous = borderPoint ?: return false
        val entering = rejectedGesture
        if (entering) {
            if (event.pointerCount != 1 || (event.actionMasked != MotionEvent.ACTION_MOVE && event.actionMasked != MotionEvent.ACTION_UP)) {
                borderPoint = null
                return true
            }
            if (point !in bounds) {
                borderPoint = if (event.actionMasked == MotionEvent.ACTION_MOVE) point else null
                return true
            }
        }

        // Keep pointer IDs, source time and subsequent multi-touch on the normal admission path.
        val local = MotionEvent.obtainNoHistory(event)
        try {
            if (entering) {
                val edge = bounds.entryPoint(previous, point)
                local.action = MotionEvent.ACTION_DOWN
                local.setLocation(edge.x, edge.y)
                onTouchEvent(local)
                if (rejectedGesture) return true
                local.action = event.action
            }
            local.setLocation(point.x, point.y)
            return onTouchEvent(local)
        } finally { local.recycle() }
    }
    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (!isActiveOwner() || ownedWorker() == null) {
            if (event.actionMasked == MotionEvent.ACTION_DOWN) android.util.Log.w(TAG, "touch dropped: owner=${isActiveOwner()} worker=${ownedWorker() != null}")
            dropLocalGesture(); suppressedContinuations++; return true
        }
        if (event.actionMasked == MotionEvent.ACTION_CANCEL) { cancelGesture(); return true }
        if (event.actionMasked == MotionEvent.ACTION_DOWN) {
            val (worker, token) = ownedWorker() ?: return true
            inputGeneration = try { worker.displayInputGeneration(token) } catch (_: RemoteException) { 0L }
            if (inputGeneration <= 0L) { android.util.Log.w(TAG, "touch dropped: no input generation"); dropLocalGesture(); suppressedContinuations++; return true }
            rejectedGesture = false
        }
        if (rejectedGesture) { suppressedContinuations++; return true }
        if (event.pointerCount > 8) { cancelGesture(); return true }
        if (event.actionMasked !in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN, MotionEvent.ACTION_MOVE,
                MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP)) return true
        val ids = IntArray(event.pointerCount)
        val phases = IntArray(event.pointerCount) { 1 }
        val xy = FloatArray(event.pointerCount * 2)
        for (index in 0 until event.pointerCount) {
            ids[index] = event.getPointerId(index)
            xy[index * 2] = event.getX(index)
            xy[index * 2 + 1] = event.getY(index)
        }
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> phases[event.actionIndex] = 0
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> phases[event.actionIndex] = 2
        }
        ownedWorker()?.let { (worker, token) ->
            // Preserve the source time; the dedicated worker orders millisecond ties
            // across Views without hiding a genuinely backwards input timestamp.
            val admission = try { worker.touchDisplay(token, inputGeneration, event.eventTime * 1_000_000, ids, phases, xy, width, height, display?.rotation?.times(90) ?: 0) }
                catch (_: RemoteException) { "Guest worker unavailable; input was cancelled" }
            forwardedBatches++
            if (DisplayInputAdmission.isCancellation(admission)) { android.util.Log.i(TAG, "gesture cancelled: $admission"); expectedCancellationBatches++; dropLocalGesture() }
            else if (admission.isNotEmpty()) { android.util.Log.w(TAG, "touch rejected: $admission"); rejectedBatches++; dropLocalGesture(); onError(admission) }
            else {
                for (index in ids.indices) {
                    if (phases[index] == 2) contactIds.remove(ids[index]) else contactIds.add(ids[index])
                }
            }
        }
        if (event.actionMasked == MotionEvent.ACTION_UP) { borderPoint = null; rejectedGesture = true; performClick() }
        return true
    }
    override fun performClick(): Boolean { super.performClick(); return true }
}
