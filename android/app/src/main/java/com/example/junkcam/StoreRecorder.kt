package com.example.junkcam

import android.util.Log
import org.json.JSONObject
import java.io.BufferedOutputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.util.concurrent.ConcurrentHashMap
import java.util.zip.CRC32

/**
 * Store-then-send recording: writes the packets that would have been streamed (same framing as the wire,
 * see PROTOCOL.md) to a file on the phone, so a weak link cannot damage the recording. [StoreUploader]
 * sends finished files to the receiver, which acknowledges them before the phone deletes its copy.
 *
 * A file is `UREC`, a version byte, a u32 JSON length and a JSON header, then packets of
 * `u8 type, u64 pts_us, u32 length, payload`. It is written as `.part` and renamed once complete.
 */
class StoreRecorder(private val dir: File, private val report: (String, String?) -> Unit) {
    companion object {
        private const val TAG = "JunkCam"
        const val EXT = "ucrec"
        private const val MIN_FREE_BYTES = 200L shl 20
        private const val CHECK_EVERY_FRAMES = 120
    }

    private var out: DataOutputStream? = null
    private var part: File? = null
    private var armed = false
    private var config: ByteArray? = null
    private var frames = 0

    init {
        dir.mkdirs()
        // A recording cut short by a crash is still valid up to its last whole packet.
        dir.listFiles { f -> f.name.endsWith(".part") }?.forEach { it.renameTo(File(dir, it.name.removeSuffix(".part") + "." + EXT)) }
    }

    /** Begin a file at the next keyframe. False (and an error report) when the phone is nearly out of storage. */
    @Synchronized
    fun arm(): Boolean {
        if (out != null || armed) return true
        if (dir.usableSpace < MIN_FREE_BYTES) {
            report("error", "the phone is almost out of storage")
            return false
        }
        armed = true
        return true
    }

    /** Finishes the current file, or cancels one that has not started. */
    @Synchronized
    fun stop() {
        armed = false
        close()
        report("stopped", null)
    }

    @Synchronized
    private fun close() {
        val o = out ?: return
        out = null
        try { o.close() } catch (e: Exception) { Log.w(TAG, "closing recording", e) }
        part?.let { it.renameTo(File(dir, it.name.removeSuffix(".part") + "." + EXT)) }
        part = null
    }

    private fun fail(e: Exception) {
        Log.w(TAG, "recording failed", e)
        armed = false
        close()
        report("error", e.message ?: e.toString())
    }

    /** A video packet; `flags` are the stream's FLAG_CONFIG / FLAG_KEYFRAME bits. `header` is built only when a file starts. */
    @Synchronized
    fun video(flags: Int, ptsUs: Long, buf: ByteArray, len: Int, header: () -> ByteArray) {
        if (flags and 0x40 != 0) config = buf.copyOf(len)
        if (armed && flags and 0x80 != 0) {
            armed = false
            try {
                val f = File(dir, "rec_${System.currentTimeMillis()}.part")
                val o = DataOutputStream(BufferedOutputStream(FileOutputStream(f), 1 shl 18))
                part = f
                out = o
                val h = header()
                o.writeBytes("UREC")
                o.writeByte(1)
                o.writeInt(h.size)
                o.write(h)
                config?.let { write(1 or 0x40, ptsUs, it, it.size) }
                frames = 0
                report("recording", null)
            } catch (e: Exception) { fail(e); return }
        }
        if (out == null) return
        if (++frames % CHECK_EVERY_FRAMES == 0 && dir.usableSpace < MIN_FREE_BYTES / 4) {
            fail(java.io.IOException("the phone ran out of storage"))
            return
        }
        write(1 or flags, ptsUs, buf, len)
    }

    @Synchronized
    fun audio(ptsUs: Long, buf: ByteArray, len: Int) {
        if (out != null) write(2, ptsUs, buf, len)
    }

    private fun write(type: Int, ptsUs: Long, buf: ByteArray, len: Int) {
        val o = out ?: return
        try {
            o.writeByte(type)
            o.writeLong(ptsUs)
            o.writeInt(len)
            o.write(buf, 0, len)
        } catch (e: Exception) { fail(e) }
    }

    /** Finished recordings not yet delivered, oldest first. */
    fun finished(): List<File> =
        dir.listFiles { f -> f.name.endsWith("." + EXT) }?.sortedBy { it.name } ?: emptyList()

    /** A finished file by the name the receiver quotes back, never a path outside the recordings directory. */
    fun file(name: String): File? = File(dir, File(name).name).takeIf { it.name.endsWith("." + EXT) && it.exists() }
}

/**
 * Sends finished recordings to the receiver over the stream connection, a chunk at a time so video and
 * audio packets keep flowing between chunks. A file is deleted only when the receiver acknowledges it.
 * One uploader lives as long as one connection; files it has not delivered are offered again on the next.
 */
class StoreUploader(
    private val store: StoreRecorder,
    /** Sends one TYPE_FILE packet whose payload is `buf[0 until len]`. */
    private val send: (ByteArray, Int) -> Unit,
) {
    companion object {
        private const val CHUNK = 128 * 1024
        private const val MAX_ATTEMPTS = 3
    }

    private val sent = ConcurrentHashMap<String, Int>()
    private val waiting = ConcurrentHashMap.newKeySet<String>()

    fun ack(name: String) {
        waiting.remove(name)
        store.file(name)?.delete()
    }

    /** The receiver found the copy damaged: offer the file again, unless it keeps failing. */
    fun reject(name: String) { waiting.remove(name) }

    /** Runs until the connection fails; `alive` is polled between files. */
    fun run(alive: () -> Boolean) {
        while (alive()) {
            val next = store.finished().firstOrNull { it.name !in waiting && (sent[it.name] ?: 0) < MAX_ATTEMPTS }
            if (next == null) { Thread.sleep(500); continue }
            sent.merge(next.name, 1, Int::plus)
            waiting.add(next.name)
            sendFile(next)
        }
    }

    private fun sendFile(f: File) {
        val begin = JSONObject().put("name", f.name).put("size", f.length()).toString().toByteArray()
        val head = ByteArray(1 + begin.size)
        head[0] = 0
        System.arraycopy(begin, 0, head, 1, begin.size)
        send(head, head.size)
        val crc = CRC32()
        val buf = ByteArray(1 + CHUNK)
        buf[0] = 1
        FileInputStream(f).use { input ->
            while (true) {
                val n = input.read(buf, 1, CHUNK)
                if (n <= 0) break
                crc.update(buf, 1, n)
                send(buf, 1 + n)
                // Lets a waiting video packet take the write lock between chunks.
                Thread.sleep(1)
            }
        }
        val c = crc.value
        send(byteArrayOf(2, (c shr 24).toByte(), (c shr 16).toByte(), (c shr 8).toByte(), c.toByte()), 5)
    }
}
