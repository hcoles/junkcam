package com.example.junkcam

import android.graphics.Rect
import android.hardware.camera2.params.Face
import kotlin.math.abs
import kotlin.math.exp
import kotlin.math.max
import kotlin.math.min

/**
 * Keeps the largest detected face framed by moving a sensor crop region, smoothly and with a dead zone
 * so small head movements don't make the picture drift. All coordinates are in sensor active-array pixels.
 * Not thread-safe: call from the camera handler thread only.
 */
class AutoFrame(active: Rect, aspect: Double) {
    /** The widest region with the stream's aspect ratio, centred in the active array: the "no crop" frame. */
    private val full: Rect
    private var cx: Double
    private var cy: Double
    private var zoom = 1.0
    private var targetCx: Double
    private var targetCy: Double
    private var targetZoom = 1.0
    private var lastFaceMs = 0L
    private var lastUpdateMs = 0L
    private var lastAppliedCx = 0.0
    private var lastAppliedCy = 0.0
    private var lastAppliedZoom = 1.0

    init {
        var w = active.width().toDouble()
        var h = w / aspect
        if (h > active.height()) { h = active.height().toDouble(); w = h * aspect }
        val l = active.centerX() - w / 2
        val t = active.centerY() - h / 2
        full = Rect(l.toInt(), t.toInt(), (l + w).toInt(), (t + h).toInt())
        cx = full.exactCenterX().toDouble(); cy = full.exactCenterY().toDouble()
        targetCx = cx; targetCy = cy
        lastAppliedCx = cx; lastAppliedCy = cy
    }

    /**
     * Feeds one frame's faces (may be empty or null). [minZoom] is the user's zoom, the widest we ever go.
     * Returns true when the crop moved enough that the capture request should be rebuilt.
     */
    fun update(faces: Array<Face>?, nowMs: Long, minZoom: Float): Boolean {
        val dt = if (lastUpdateMs == 0L) 0.033 else ((nowMs - lastUpdateMs) / 1000.0).coerceIn(0.0, 0.5)
        lastUpdateMs = nowMs
        val lo = max(1.0, minZoom.toDouble())
        val face = faces?.filter { it.score >= MIN_SCORE }?.maxByOrNull { it.bounds.width() * it.bounds.height() }
        if (face != null) {
            lastFaceMs = nowMs
            val b = face.bounds
            // Face about a third of the frame height, sitting slightly above centre.
            val wantH = b.height() * FACE_TO_FRAME
            val z = (full.height() / wantH).coerceIn(lo, max(lo, MAX_ZOOM))
            val fw = full.width() / z; val fh = full.height() / z
            // Ignore small changes (dead zone): only retarget when the face is near the edge of the framing.
            val offX = abs(b.exactCenterX() - cx) / fw
            val offY = abs(b.exactCenterY() - cy) / fh
            val sizeChange = abs(z - targetZoom) / targetZoom
            if (offX > DEAD_ZONE || offY > DEAD_ZONE || sizeChange > SIZE_DEAD_ZONE) {
                targetCx = b.exactCenterX().toDouble()
                targetCy = b.exactCenterY() + fh * 0.08
                targetZoom = z
            }
        } else if (nowMs - lastFaceMs > LOST_MS) {
            // No face for a while: ease back to the plain frame at the user's zoom.
            targetCx = full.exactCenterX().toDouble(); targetCy = full.exactCenterY().toDouble(); targetZoom = lo
        }
        val a = 1 - exp(-dt / TAU_S)
        cx += (targetCx - cx) * a
        cy += (targetCy - cy) * a
        zoom += (targetZoom - zoom) * a
        zoom = zoom.coerceAtLeast(lo)
        val moved = abs(cx - lastAppliedCx) / full.width() > APPLY_STEP ||
            abs(cy - lastAppliedCy) / full.height() > APPLY_STEP ||
            abs(zoom - lastAppliedZoom) / lastAppliedZoom > APPLY_STEP
        if (moved) { lastAppliedCx = cx; lastAppliedCy = cy; lastAppliedZoom = zoom }
        return moved
    }

    /** Current crop, always inside the full frame. */
    fun region(): Rect {
        val w = full.width() / zoom; val h = full.height() / zoom
        val l = (cx - w / 2).coerceIn(full.left.toDouble(), full.right - w)
        val t = (cy - h / 2).coerceIn(full.top.toDouble(), full.bottom - h)
        return Rect(l.toInt(), t.toInt(), (l + w).toInt(), (t + h).toInt())
    }

    /** Snaps back to the plain frame (e.g. when auto-framing is switched off). */
    fun reset() {
        cx = full.exactCenterX().toDouble(); cy = full.exactCenterY().toDouble(); zoom = 1.0
        targetCx = cx; targetCy = cy; targetZoom = 1.0
        lastAppliedCx = cx; lastAppliedCy = cy; lastAppliedZoom = 1.0
        lastFaceMs = 0L
    }

    private companion object {
        const val MIN_SCORE = 50
        const val FACE_TO_FRAME = 3.2
        const val MAX_ZOOM = 2.4
        const val DEAD_ZONE = 0.12
        const val SIZE_DEAD_ZONE = 0.15
        const val LOST_MS = 3000L
        const val TAU_S = 0.8
        const val APPLY_STEP = 0.004
    }
}
