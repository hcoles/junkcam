package com.example.junkcam

import android.annotation.SuppressLint
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import kotlin.math.roundToInt
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.CaptureResult
import android.hardware.camera2.TotalCaptureResult
import android.media.AudioFormat
import android.media.AudioTimestamp
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.MediaRecorder
import android.media.audiofx.NoiseSuppressor
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Surface
import org.json.JSONArray
import org.json.JSONObject
import java.io.BufferedOutputStream
import java.io.DataOutputStream
import java.io.File
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.CountDownLatch
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

/**
 * Connects to the Linux receiver (reachable through `adb reverse`) and streams
 * H.264/HEVC video + PCM audio using the protocol described in PROTOCOL.md.
 */
class StreamService : Service() {
    companion object {
        const val ACTION_STOP = "stop"

        /**
         * "" means the USB tunnel on localhost; otherwise an IPv4 address or host name with an optional ":port".
         * Returns null when the text is anything else (such as a URL with http:// or a path).
         */
        fun parseHost(text: String, defaultPort: Int): Pair<String, Int>? {
            val t = text.trim()
            if (t.isEmpty()) return "127.0.0.1" to defaultPort
            val parts = t.split(':')
            if (parts.size > 2) return null
            val host = parts[0]
            if (!Regex("[A-Za-z0-9]([A-Za-z0-9.-]*[A-Za-z0-9])?").matches(host)) return null
            if (host.all { it.isDigit() || it == '.' }) {
                val octets = host.split('.')
                if (octets.size != 4 || octets.any { it.isEmpty() || it.length > 3 || it.toInt() > 255 }) return null
            }
            if (parts.size == 1) return host to defaultPort
            val port = parts[1].toIntOrNull()
            return if (port != null && port in 1..65535) host to port else null
        }
        /** Display rotation in degrees for each orientation index sent by the receiver. */
        private val AUDIO_SOURCES = mapOf(
            "voice" to MediaRecorder.AudioSource.VOICE_COMMUNICATION,
            "recognition" to MediaRecorder.AudioSource.VOICE_RECOGNITION,
            "camcorder" to MediaRecorder.AudioSource.CAMCORDER,
            "mic" to MediaRecorder.AudioSource.MIC,
        )
        private val DISPLAY_DEGREES = listOf(90, 270, 0)
        @Volatile var status: String = "Idle"
        @Volatile var running = false
        /** True while the Linux receiver has acknowledged the stream. */
        @Volatile var connected = false
        private const val TAG = "JunkCam"
        private const val SAMPLE_RATE = 48000
        private const val TYPE_VIDEO = 1
        private const val TYPE_AUDIO = 2
        private const val TYPE_CMD = 3
        private const val TYPE_STATE = 4
        private const val TYPE_FILE = 8
        // High bits of the type byte on video packets, mirroring MediaCodec's buffer flags.
        private const val FLAG_CONFIG = 0x40
        private const val FLAG_KEYFRAME = 0x80
        // Clock check on the first video frames: enough to see jitter, few enough to answer within about a second.
        private const val CLOCK_SAMPLES = 30
        private const val CLOCK_MAX_LAG_US = 1_000_000L
        private const val CLOCK_MAX_SPREAD_US = 50_000L
    }

    private var runner: Thread? = null
    @Volatile private var caps: Capabilities? = null
    /** Live settings: gain and mute apply instantly, bitrate via the running encoder. */
    @Volatile private var cur: Config? = null
    @Volatile private var muted = false
    @Volatile private var encoder: MediaCodec? = null
    @Volatile private var stopping = false
    /** Re-applies the current focus setting to the running camera session, if any. */
    @Volatile private var focusHook: (() -> Unit)? = null
    /** Latest lens focus distance (diopters) reported by the camera, used to hold autofocus position. */
    @Volatile private var lastFocusDistance: Float? = null
    @Volatile private var minFocusDist = 0f
    /** Exposure the auto-exposure last chose, used as the starting point when switching to manual exposure. */
    @Volatile private var lastIso: Int? = null
    @Volatile private var lastShutterUs: Long? = null
    /** Sends a JSON state update to the host on the active connection, if any. */
    @Volatile private var stateHook: ((String) -> Unit)? = null
    private var wakeLock: PowerManager.WakeLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent == null || intent.action == ACTION_STOP) {
            shutdown()
            return START_NOT_STICKY
        }
        if (runner != null) return START_NOT_STICKY
        startForegroundCompat()
        val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "junkcam:stream").also { it.acquire() }
        stopping = false
        running = true
        val caps = Capabilities(this)
        val camId = caps.defaultCamera()
        if (camId == null) {
            status = "No usable camera found"
            shutdown()
            return START_NOT_STICKY
        }
        this.caps = caps
        val hevc = caps.hevcAvailable
        val size = caps.defaultSize(camId, hevc)!!
        cur = Config(camera = camId, width = size.width, height = size.height, hevc = hevc)
        muted = false
        runner = thread(name = "junkcam-main") { connectLoop() }
        return START_NOT_STICKY
    }

    private fun shutdown() {
        stopping = true
        running = false
        connected = false
        status = "Stopped"
        runner?.interrupt()
        runner = null
        wakeLock?.let { if (it.isHeld) it.release() }
        if (Build.VERSION.SDK_INT >= 24) stopForeground(STOP_FOREGROUND_REMOVE)
        else @Suppress("DEPRECATION") stopForeground(true)
        stopSelf()
    }

    override fun onDestroy() {
        stopping = true
        running = false
        connected = false
        wakeLock?.let { if (it.isHeld) it.release() }
        super.onDestroy()
    }

    private fun startForegroundCompat() {
        if (Build.VERSION.SDK_INT >= 26) {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.createNotificationChannel(
                NotificationChannel("stream", "Streaming", NotificationManager.IMPORTANCE_LOW)
            )
        }
        @Suppress("DEPRECATION")
        val b = if (Build.VERSION.SDK_INT >= 26) Notification.Builder(this, "stream") else Notification.Builder(this)
        val n = b.setContentTitle("Junk Cam").setContentText("Streaming to computer")
            .setSmallIcon(android.R.drawable.ic_menu_camera).setOngoing(true).build()
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(
                1, n,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            )
        } else startForeground(1, n)
    }

    data class Config(
        val camera: String, val width: Int, val height: Int, val hevc: Boolean,
        val fps: Int = 30, val mbps: Int = 20, val port: Int = 5556,
        val vbr: Boolean = false,
        /** Seconds between keyframes. */
        val keyframeS: Int = 1,
        /** Encoder at its maximum complexity (quality over speed), when the encoder has a complexity range. */
        val maxEffort: Boolean = false,
        /** Ask the encoder to output frames immediately (KEY_LATENCY 0) instead of allowing a frame of buffering. */
        val lowLatency: Boolean = true,
        /** Index into DISPLAY_DEGREES: landscape, flipped landscape, portrait. */
        val orientation: Int = 0, val audio: Boolean = true, val gainDb: Int = 0,
        /** -1 = continuous autofocus, otherwise 0..100 manual (0 = far, 100 = closest). */
        val focus: Int = -1,
        /** "voice", "recognition", "camcorder" or "mic" (raw, no noise suppression). */
        val audioMode: String = "voice",
        /** Brighter dim scenes: lower minimum fps (longer exposures), +EV and high-quality noise reduction; applied live. */
        val lowLight: Boolean = false,
        /** Flashlight on (continuous torch); applied live. */
        val torch: Boolean = false,
        /** Zoom ratio; on multi-lens phones the camera switches lenses itself as it crosses lens boundaries. */
        val zoom: Float = 1f,
        /** Pan and zoom the sensor crop to keep the largest face framed (needs hardware face detection). */
        val autoFrame: Boolean = false,
        /** Image controls; the defaults (0 EV, auto exposure, auto white balance) leave the capture request untouched. */
        val ev: Float = 0f,
        val manualExposure: Boolean = false, val iso: Int = 0, val shutterUs: Long = 0,
        /** "auto" or a name from Capabilities.WB_MODES. */
        val wb: String = "auto",
    )

    /** Drops image-control values the camera (or the current frame rate) doesn't support. */
    private fun sanitizeImage(c: Config): Config {
        if (c.ev == 0f && !c.manualExposure && c.wb == "auto") return c
        val ic = caps?.imageControls(c.camera, c.fps)
        val manual = c.manualExposure && ic?.manualOk == true
        return c.copy(
            ev = if (ic?.evRange != null) (Math.round(c.ev / ic.evStep) * ic.evStep).coerceIn(ic.evRange) else 0f,
            manualExposure = manual,
            iso = if (manual) c.iso.coerceIn(ic!!.isoRange!!) else 0,
            shutterUs = if (manual) c.shutterUs.coerceIn(ic!!.shutterUs!!) else 0,
            wb = if (ic != null && c.wb in ic.wbModes) c.wb else "auto",
        )
    }

    private fun requestKeyFrame() {
        try {
            encoder?.setParameters(android.os.Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
        } catch (e: Exception) { Log.w(TAG, "key frame request failed", e) }
    }

    private fun setBitrate(mbps: Int) {
        try {
            encoder?.setParameters(android.os.Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, mbps * 1_000_000)
            })
        } catch (e: Exception) { Log.w(TAG, "bitrate change failed", e) }
    }

    /**
     * Applies a command from the receiver. Returns true when the stream must restart
     * (resolution/fps change, or the microphone is needed but was never started).
     */
    private fun applyCommand(jo: JSONObject): Boolean {
        var c = cur ?: return false
        var restart = false
        val camId = jo.optString("camera", c.camera)
        val hevc = if (jo.has("hevc")) jo.optBoolean("hevc") && caps?.hevcAvailable == true else c.hevc
        if (camId != c.camera || hevc != c.hevc) {
            val a = caps
            if (a?.cam(camId) != null) {
                c = c.copy(camera = camId, hevc = hevc, vbr = c.vbr && a.vbrSupported(hevc),
                    maxEffort = c.maxEffort && a.maxComplexity(hevc) != null)
                // Keep the current size when the new camera/codec supports it, else fall back.
                if (a.sizes(camId, hevc).none { it.width == c.width && it.height == c.height }) {
                    a.defaultSize(camId, hevc)?.let { c = c.copy(width = it.width, height = it.height) }
                }
                restart = true
            }
        }
        // Checked against the codec and camera in use now, which a command above may just have changed.
        val w = jo.optInt("width", 0); val h = jo.optInt("height", 0); val f = jo.optInt("fps", 0)
        // A size the codec lacks (the receiver picked it from the previous codec's list) becomes the
        // largest supported size not above it, so a profile still lands close rather than being ignored.
        val avail = caps?.sizes(c.camera, c.hevc)
        val size = when {
            avail == null -> Size(w, h)
            else -> avail.firstOrNull { it.width == w && it.height == h }
                ?: avail.filter { it.width * it.height <= w * h }.maxByOrNull { it.width * it.height }
        }
        if (w > 0 && h > 0 && f > 0 && size != null && (size.width != c.width || size.height != c.height || f != c.fps)) {
            c = c.copy(width = size.width, height = size.height, fps = f); restart = true
        }
        if (jo.has("keyframe_s")) {
            val k = jo.optInt("keyframe_s", c.keyframeS).coerceIn(1, 10)
            if (k != c.keyframeS) { c = c.copy(keyframeS = k); restart = true }
        }
        if (jo.has("max_effort")) {
            val on = jo.optBoolean("max_effort") && caps?.maxComplexity(c.hevc) != null
            if (on != c.maxEffort) { c = c.copy(maxEffort = on); restart = true }
        }
        if (jo.has("low_latency")) {
            val on = jo.optBoolean("low_latency")
            if (on != c.lowLatency) { c = c.copy(lowLatency = on); restart = true }
        }
        if (jo.has("vbr")) {
            val v = jo.optBoolean("vbr") && caps?.vbrSupported(c.hevc) == true
            if (v != c.vbr) { c = c.copy(vbr = v); restart = true }
        }
        if (jo.has("zoom")) {
            val z = caps?.zoomRange(c.camera)?.let { jo.optDouble("zoom", c.zoom.toDouble()).toFloat().coerceIn(it) }
            // Applied live by rebuilding the capture request; no stream restart.
            if (z != null && z != c.zoom) { c = c.copy(zoom = z); cur = c; focusHook?.invoke() }
        }
        if (jo.has("autoframe")) {
            val on = jo.optBoolean("autoframe") && caps?.faceDetectOk(c.camera) == true
            // Applied live by rebuilding the capture request; no stream restart.
            if (on != c.autoFrame) { c = c.copy(autoFrame = on); cur = c; focusHook?.invoke() }
        }
        if (jo.has("torch")) {
            val on = jo.optBoolean("torch") && caps?.torchOk(c.camera) == true
            // Applied live by rebuilding the capture request; no stream restart.
            if (on != c.torch) { c = c.copy(torch = on); cur = c; focusHook?.invoke() }
        }
        if (jo.has("lowlight")) {
            val on = jo.optBoolean("lowlight") && caps?.lowLight(c.camera, c.fps) != null
            // Applied live by rebuilding the capture request; no stream restart.
            if (on != c.lowLight) { c = c.copy(lowLight = on); cur = c; focusHook?.invoke()
                if (on) caps?.lowLight(c.camera, c.fps)?.let { stateHook?.invoke(JSONObject().put("lowlight_info", it.describe()).toString()) }
            }
        }
        if (jo.has("ev") || jo.has("manual_exposure") || jo.has("iso") || jo.has("shutter_us") || jo.has("wb")) {
            val ic = caps?.imageControls(c.camera, c.fps)
            var n = c
            if (jo.has("ev")) n = n.copy(ev = jo.optDouble("ev", 0.0).toFloat())
            if (jo.has("manual_exposure")) {
                val on = jo.optBoolean("manual_exposure") && ic?.manualOk == true
                if (on && !n.manualExposure) {
                    n = n.copy(manualExposure = true, iso = lastIso ?: 100, shutterUs = lastShutterUs?.div(1000) ?: 16_667)
                    n = sanitizeImage(n)
                    stateHook?.invoke(JSONObject().put("exposure", JSONObject().put("iso", n.iso).put("shutter_us", n.shutterUs)).toString())
                } else if (!on) n = n.copy(manualExposure = false)
            }
            if (jo.has("iso") && n.manualExposure) n = n.copy(iso = jo.optInt("iso", n.iso))
            if (jo.has("shutter_us") && n.manualExposure) n = n.copy(shutterUs = jo.optLong("shutter_us", n.shutterUs))
            if (jo.has("wb")) n = n.copy(wb = jo.optString("wb", "auto"))
            n = sanitizeImage(n)
            // Applied live by rebuilding the capture request; no stream restart.
            if (n != c) { c = n; cur = c; focusHook?.invoke() }
        }
        if (jo.has("audio_mode")) {
            val m = jo.optString("audio_mode")
            if (m in AUDIO_SOURCES && m != c.audioMode) { c = c.copy(audioMode = m); restart = c.audio || restart }
        }
        if (jo.has("orientation")) {
            val o = jo.optInt("orientation", c.orientation)
            if (o in DISPLAY_DEGREES.indices && o != c.orientation) { c = c.copy(orientation = o); restart = true }
        }
        if (jo.has("mbps")) {
            val m = jo.optInt("mbps", c.mbps).coerceIn(1, caps?.maxMbps(c.hevc) ?: 200)
            if (m != c.mbps) { c = c.copy(mbps = m); setBitrate(m) }
        }
        if (jo.has("focus")) {
            val raw = jo.optInt("focus", -1)
            val held = lastFocusDistance
            // -2 = switch to manual, holding wherever autofocus currently has the lens
            val f = if (raw == -2) {
                if (held != null && minFocusDist > 0f) (held / minFocusDist * 100f).roundToInt().coerceIn(0, 100) else 50
            } else if (raw < 0) -1 else raw.coerceAtMost(100)
            if (raw == -2) stateHook?.invoke(JSONObject().put("focus", f).toString())
            if (f != c.focus) { c = c.copy(focus = f); cur = c; focusHook?.invoke() }
        }
        if (jo.has("gain_db")) c = c.copy(gainDb = jo.optInt("gain_db", c.gainDb).coerceIn(-24, 40))
        if (jo.has("mic")) {
            val on = jo.optBoolean("mic", true)
            muted = !on
            val granted = hasMicPermission()
            if (on && !c.audio && granted) { c = c.copy(audio = true); restart = true }
        }
        if (c.zoom != 1f) {
            val z = caps?.zoomRange(c.camera)?.let { c.zoom.coerceIn(it) } ?: 1f
            if (z != c.zoom) c = c.copy(zoom = z)
        }
        if (c.autoFrame && caps?.faceDetectOk(c.camera) != true) c = c.copy(autoFrame = false)
        if (c.lowLight && caps?.lowLight(c.camera, c.fps) == null) c = c.copy(lowLight = false)
        if (c.torch && caps?.torchOk(c.camera) != true) c = c.copy(torch = false)
        c = sanitizeImage(c)
        cur = c
        return restart
    }

    /** Scales little-endian 16-bit PCM in place, hard-limiting to avoid wrap-around distortion. */
    private fun applyGain(buf: ByteArray, len: Int, gain: Float) {
        var i = 0
        while (i + 1 < len) {
            val v = (buf[i].toInt() and 0xFF) or (buf[i + 1].toInt() shl 8)
            val g = (v.toShort() * gain).toInt().coerceIn(-32768, 32767)
            buf[i] = g.toByte()
            buf[i + 1] = (g shr 8).toByte()
            i += 2
        }
    }

    /** Older Android sends app traffic over mobile data when the Wi-Fi has no internet, which makes a LAN host unreachable. */
    @Suppress("DEPRECATION")
    private fun bindToWifi(socket: Socket) {
        try {
            val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as android.net.ConnectivityManager
            val wifi = cm.allNetworks.firstOrNull {
                cm.getNetworkInfo(it)?.let { i -> i.type == android.net.ConnectivityManager.TYPE_WIFI && i.isConnected } == true
            }
            wifi?.bindSocket(socket)
        } catch (e: Exception) {
            Log.d(TAG, "bind to wifi: $e")
        }
    }

    private fun connectLoop() {
        while (!stopping) {
            val cfg = cur ?: return
            val parsed = parseHost(getSharedPreferences("junkcam", MODE_PRIVATE).getString("host", "") ?: "", cfg.port)
            if (parsed == null) {
                status = "Invalid computer address: use e.g. 192.168.1.20 or 192.168.1.20:5556 (no http://)"
                try { Thread.sleep(1000) } catch (_: InterruptedException) { break }
                continue
            }
            val (host, port) = parsed
            if (!status.startsWith("Cannot reach")) status = if (host == "127.0.0.1") "Waiting for computer (run the Linux receiver)..."
                else "Connecting to $host:$port (run the Linux receiver with --bind 0.0.0.0)..."
            val socket = Socket()
            try {
                if (host != "127.0.0.1") bindToWifi(socket)
                socket.connect(InetSocketAddress(host, port), 2000)
                socket.tcpNoDelay = true
                val out = DataOutputStream(BufferedOutputStream(socket.getOutputStream(), 1 shl 16))
                // adb's reverse tunnel accepts the TCP connection even when nothing listens on the
                // host, so only treat the link as up once the receiver acknowledges the header.
                socket.soTimeout = 3000
                sendHeader(out, cfg)
                if (socket.getInputStream().read() != 'K'.code) throw java.io.IOException("no ack")
                socket.soTimeout = 0
                status = "Streaming ${cfg.width}x${cfg.height}@${cfg.fps}"
                connected = true
                stream(out, socket, cfg)
            } catch (e: InterruptedException) {
                break
            } catch (e: Exception) {
                Log.d(TAG, "connection: $e")
                if (host != "127.0.0.1") status = "Cannot reach $host:$port: ${e.message ?: e.javaClass.simpleName}"
            } finally {
                connected = false
                try { socket.close() } catch (_: Exception) {}
            }
            if (!stopping) try { Thread.sleep(1000) } catch (_: InterruptedException) { break }
        }
    }

    /** Battery, temperature and thermal-throttling status for the receiver (thermal: -1 unknown, 0 none .. 6 shutdown). */
    private fun telemetryJson(): String {
        val b = registerReceiver(null, android.content.IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        val level = b?.getIntExtra(android.os.BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val scale = b?.getIntExtra(android.os.BatteryManager.EXTRA_SCALE, 100) ?: 100
        val status = b?.getIntExtra(android.os.BatteryManager.EXTRA_STATUS, -1) ?: -1
        val temp = b?.getIntExtra(android.os.BatteryManager.EXTRA_TEMPERATURE, Int.MIN_VALUE) ?: Int.MIN_VALUE
        val thermal = if (Build.VERSION.SDK_INT >= 29) {
            (getSystemService(Context.POWER_SERVICE) as PowerManager).currentThermalStatus
        } else -1
        val model = if (Build.MODEL.startsWith(Build.MANUFACTURER, ignoreCase = true)) Build.MODEL else "${Build.MANUFACTURER} ${Build.MODEL}"
        return JSONObject().put("telemetry", JSONObject()
            .put("model", model)
            .put("battery", if (level >= 0 && scale > 0) level * 100 / scale else -1)
            .put("charging", status == android.os.BatteryManager.BATTERY_STATUS_CHARGING || status == android.os.BatteryManager.BATTERY_STATUS_FULL)
            .put("temp_c", if (temp == Int.MIN_VALUE) JSONObject.NULL else temp / 10.0)
            .put("thermal", thermal)).toString()
    }

    private fun rotationFor(cfg: Config): Pair<Int, Boolean> {
        val cm = getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val ch = cm.getCameraCharacteristics(cfg.camera)
        val sensor = ch.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90
        val front = ch.get(CameraCharacteristics.LENS_FACING) == CameraCharacteristics.LENS_FACING_FRONT
        val rot = if (front) (sensor + DISPLAY_DEGREES[cfg.orientation]) % 360 else (sensor - DISPLAY_DEGREES[cfg.orientation] + 360) % 360
        return Pair(rot, front)
    }

    private fun minFocusDistance(cameraId: String): Float = try {
        val cm = getSystemService(Context.CAMERA_SERVICE) as CameraManager
        cm.getCameraCharacteristics(cameraId).get(CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE) ?: 0f
    } catch (e: Exception) { 0f }

    private var audioModesCache: List<String>? = null

    /** Audio modes whose source initialises on this phone; probed once, only while the mic permission is held. */
    private fun hasMicPermission() =
        packageManager.checkPermission(android.Manifest.permission.RECORD_AUDIO, packageName) == android.content.pm.PackageManager.PERMISSION_GRANTED

    @SuppressLint("MissingPermission") // guarded by hasMicPermission()
    private fun supportedAudioModes(): List<String> {
        audioModesCache?.let { return it }
        if (!hasMicPermission()) {
            return emptyList()
        }
        val minBuf = AudioRecord.getMinBufferSize(SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT)
        val ok = AUDIO_SOURCES.filter { (_, src) ->
            try {
                val r = AudioRecord(src, SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT, maxOf(minBuf, 16384))
                val good = r.state == AudioRecord.STATE_INITIALIZED
                r.release()
                good
            } catch (_: Exception) { false }
        }.keys.toList()
        if (ok.isNotEmpty()) audioModesCache = ok
        return ok
    }

    /** Everything the receiver shows about the phone: the handshake body, and the snapshot sent after each command. */
    private fun settingsJson(cfg: Config): JSONObject {
        val (rot, mirror) = rotationFor(cfg)
        val imageCaps = caps?.imageControls(cfg.camera, cfg.fps)
        return JSONObject()
            .put("codec", if (cfg.hevc) "hevc" else "h264")
            .put("width", cfg.width).put("height", cfg.height).put("fps", cfg.fps)
            .put("rotation", rot).put("mirror", mirror)
            .put("audio", cfg.audio).put("sample_rate", SAMPLE_RATE).put("channels", 1)
            .put("focus", cfg.focus).put("focus_ok", minFocusDistance(cfg.camera) > 0f)
            .put("mbps", cfg.mbps).put("max_mbps", caps?.maxMbps(cfg.hevc) ?: 80).put("gain_db", cfg.gainDb).put("mic", cfg.audio && !muted)
            .put("camera", cfg.camera).put("cameras", caps?.camerasJson() ?: JSONArray())
            .put("zoom", cfg.zoom)
            .put("zoom_min", caps?.zoomRange(cfg.camera)?.start ?: 1f).put("zoom_max", caps?.zoomRange(cfg.camera)?.endInclusive ?: 1f)
            .put("autoframe", cfg.autoFrame).put("autoframe_ok", caps?.faceDetectOk(cfg.camera) == true)
            .put("torch", cfg.torch).put("torch_ok", caps?.torchOk(cfg.camera) == true)
            .put("lowlight", cfg.lowLight).put("lowlight_ok", caps?.lowLight(cfg.camera, cfg.fps) != null)
            .put("ev", cfg.ev).put("manual_exposure", cfg.manualExposure).put("iso", cfg.iso).put("shutter_us", cfg.shutterUs)
            .put("wb", cfg.wb)
            .put("image_ok", imageCaps != null)
            .put("ev_min", imageCaps?.evRange?.start ?: 0f).put("ev_max", imageCaps?.evRange?.endInclusive ?: 0f)
            .put("ev_step", imageCaps?.evStep ?: 0f)
            .put("manual_ok", imageCaps?.manualOk == true)
            .put("iso_min", imageCaps?.isoRange?.first ?: 0).put("iso_max", imageCaps?.isoRange?.last ?: 0)
            .put("shutter_min_us", imageCaps?.shutterUs?.first ?: 0L).put("shutter_max_us", imageCaps?.shutterUs?.last ?: 0L)
            .put("wb_modes", JSONArray(imageCaps?.wbModes.orEmpty()))
            .put("vbr", cfg.vbr).put("vbr_ok", caps?.vbrSupported(cfg.hevc) == true)
            .put("keyframe_s", cfg.keyframeS)
            .put("max_effort", cfg.maxEffort).put("effort_ok", caps?.maxComplexity(cfg.hevc) != null)
            .put("low_latency", cfg.lowLatency).put("latency_ok", Build.VERSION.SDK_INT >= 30)
            .put("audio_mode", cfg.audioMode).put("audio_modes_ok", JSONArray(supportedAudioModes())).put("orientation", cfg.orientation).put("hevc_ok", caps?.hevcAvailable == true)
            .put("configs", caps?.configsJson(cfg.camera, cfg.hevc) ?: JSONArray())
            .put("store_ok", true)
    }

    private fun sendHeader(out: DataOutputStream, cfg: Config) {
        val json = settingsJson(cfg).toString().toByteArray()
        out.writeBytes("UCAM")
        out.writeByte(2)
        out.writeInt(json.size)
        out.write(json)
        out.flush()
    }

    private val writeLock = Any()

    private fun sendPacket(out: DataOutputStream, type: Int, ptsUs: Long, buf: ByteArray, len: Int, flags: Int = 0) {
        synchronized(writeLock) {
            out.writeByte(type or flags)
            out.writeLong(ptsUs)
            out.writeInt(len)
            out.write(buf, 0, len)
            out.flush()
        }
    }

    @SuppressLint("MissingPermission")
    private fun stream(out: DataOutputStream, conn: Socket, cfg: Config) {
        val camThread = HandlerThread("junkcam-camera").also { it.start() }
        val handler = Handler(camThread.looper)
        var codec: MediaCodec? = null
        var camera: CameraDevice? = null
        var session: CameraCaptureSession? = null
        var audioRec: AudioRecord? = null
        var noiseSuppressor: NoiseSuppressor? = null
        var audioThread: Thread? = null
        val failed = AtomicBoolean(false)
        val restartRequested = AtomicBoolean(false)
        val clockSynced = AtomicBoolean(false)
        // Store mode with the receiver's screen blank: nobody is watching, so the link carries only
        // a heartbeat while the file is written (the encoder then runs at the full bitrate unshared).
        val quiet = AtomicBoolean(false)

        // Store mode: recordings go to the phone's storage and are sent when they stop.
        val store = StoreRecorder(File(filesDir, "recordings")) { state, error ->
            val report = JSONObject().put("state", state)
            if (error != null) report.put("error", error)
            stateHook?.invoke(JSONObject().put("store", report).toString())
        }
        val uploader = StoreUploader(store) { b, n -> sendPacket(out, TYPE_FILE, 0, b, n) }
        val storeHeader = {
            JSONObject()
                .put("codec", if (cfg.hevc) "hevc" else "h264").put("width", cfg.width).put("height", cfg.height)
                .put("fps", cfg.fps).put("audio", cfg.audio).put("sample_rate", SAMPLE_RATE).put("channels", 1)
                .put("clock_sync", clockSynced.get())
                .toString().toByteArray()
        }

        // Command reader: one JSON object per line from the Linux receiver ("CMD" marker lines are ignored).
        val cmdReader = thread(name = "junkcam-cmd", isDaemon = true) {
            try {
                val reader = conn.getInputStream().bufferedReader()
                while (!stopping && !failed.get()) {
                    val line = reader.readLine() ?: break
                    if (!line.startsWith("{")) continue
                    try {
                        val jo = JSONObject(line)
                        if (jo.has("store")) {
                            val on = jo.optBoolean("store")
                            quiet.set(on && jo.optBoolean("quiet"))
                            if (on) {
                                if (store.arm()) requestKeyFrame() // start now, not at the next scheduled keyframe
                            } else {
                                store.stop()
                                requestKeyFrame() // the preview skipped frames and must resync
                            }
                        }
                        jo.optString("file_ack").takeIf { it.isNotEmpty() }?.let { uploader.ack(it) }
                        jo.optString("file_reject").takeIf { it.isNotEmpty() }?.let { uploader.reject(it) }
                        if (applyCommand(jo)) restartRequested.set(true)
                        // The receiver shows what the phone reports, not what it asked for. A restart
                        // reconnects with a fresh handshake instead.
                        else cur?.let { stateHook?.invoke(JSONObject().put("settings", settingsJson(it)).toString()) }
                    } catch (e: Exception) {
                        Log.w(TAG, "bad command: $line", e)
                    }
                }
            } catch (e: Exception) {
                Log.d(TAG, "cmd reader: $e")
            }
        }

        try {
            val mime = if (cfg.hevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
            val format = MediaFormat.createVideoFormat(mime, cfg.width, cfg.height).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, cfg.mbps * 1_000_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, cfg.fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, cfg.keyframeS)
                setInteger(
                    MediaFormat.KEY_BITRATE_MODE,
                    if (cfg.vbr) MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR
                    else MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                )
                if (!cfg.hevc) caps?.avcHigh()?.let { (p, l) ->
                    setInteger(MediaFormat.KEY_PROFILE, p)
                    setInteger(MediaFormat.KEY_LEVEL, l)
                }
                if (cfg.maxEffort) caps?.maxComplexity(cfg.hevc)?.let { setInteger(MediaFormat.KEY_COMPLEXITY, it) }
                // No B-frames: they add reordering delay and break the host's in-order timestamps.
                if (Build.VERSION.SDK_INT >= 29) setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                if (Build.VERSION.SDK_INT >= 23) setInteger(MediaFormat.KEY_PRIORITY, 0)
                if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LATENCY, if (cfg.lowLatency) 0 else 1)
            }
            val enc = MediaCodec.createEncoderByType(mime)
            codec = enc
            encoder = enc
            enc.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            val surface: Surface = enc.createInputSurface()
            enc.start()

            val cm = getSystemService(Context.CAMERA_SERVICE) as CameraManager
            val opened = CountDownLatch(1)
            cm.openCamera(cfg.camera, object : CameraDevice.StateCallback() {
                override fun onOpened(c: CameraDevice) { camera = c; opened.countDown() }
                override fun onDisconnected(c: CameraDevice) { c.close(); failed.set(true); opened.countDown() }
                override fun onError(c: CameraDevice, e: Int) { c.close(); failed.set(true); opened.countDown() }
            }, handler)
            opened.await()
            val cam = camera ?: throw IllegalStateException("camera open failed")

            val sessionReady = CountDownLatch(1)
            @Suppress("DEPRECATION")
            cam.createCaptureSession(listOf(surface), object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(s: CameraCaptureSession) {
                    session = s
                    try {
                        val minDist = minFocusDistance(cfg.camera)
                        minFocusDist = minDist
                        lastFocusDistance = null
                        val faceOk = caps?.faceDetectOk(cfg.camera) == true
                        val framer = if (faceOk) caps?.activeArray(cfg.camera)?.let { AutoFrame(it, cfg.width.toDouble() / cfg.height) } else null
                        var lastRebuildMs = 0L
                        var wasFraming = false
                        val focusWatcher = object : CameraCaptureSession.CaptureCallback() {
                            override fun onCaptureCompleted(
                                session: CameraCaptureSession, request: CaptureRequest, result: TotalCaptureResult
                            ) {
                                result.get(CaptureResult.LENS_FOCUS_DISTANCE)?.let { lastFocusDistance = it }
                                val c = cur
                                if (framer != null && c != null && c.autoFrame && c.zoom >= 1f) {
                                    val now = android.os.SystemClock.elapsedRealtime()
                                    val moved = framer.update(result.get(CaptureResult.STATISTICS_FACES), now, c.zoom)
                                    if (moved && now - lastRebuildMs >= 100) { lastRebuildMs = now; focusHook?.invoke() }
                                }
                                result.get(CaptureResult.SENSOR_SENSITIVITY)?.let { lastIso = it }
                                result.get(CaptureResult.SENSOR_EXPOSURE_TIME)?.let { lastShutterUs = it }
                            }
                        }
                        stateHook = { json ->
                            val b = json.toByteArray()
                            try { sendPacket(out, TYPE_STATE, System.nanoTime() / 1000, b, b.size) } catch (_: Exception) {}
                        }
                        val zoomOk = caps?.zoomRange(cfg.camera) != null
                        val imageCaps = caps?.imageControls(cfg.camera, cfg.fps)
                        fun buildRequest() = cam.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                            addTarget(surface)
                            // Framing sets the whole crop itself (zoom included) when the user isn't on the ultrawide lens.
                            val framing = framer != null && cur?.autoFrame == true && (cur?.zoom ?: 1f) >= 1f
                            if (framing) {
                                if (!wasFraming) framer!!.reset()
                                set(CaptureRequest.STATISTICS_FACE_DETECT_MODE, CaptureRequest.STATISTICS_FACE_DETECT_MODE_SIMPLE)
                                set(CaptureRequest.SCALER_CROP_REGION, framer!!.region())
                                if (Build.VERSION.SDK_INT >= 30 && zoomOk) set(CaptureRequest.CONTROL_ZOOM_RATIO, 1f)
                            } else if (Build.VERSION.SDK_INT >= 30 && zoomOk) set(CaptureRequest.CONTROL_ZOOM_RATIO, cur?.zoom ?: cfg.zoom)
                            else if (zoomOk) {
                                val z = cur?.zoom ?: cfg.zoom
                                val full = caps?.activeArray(cfg.camera)
                                if (z > 1f && full != null) {
                                    val w = (full.width() / z).toInt(); val h = (full.height() / z).toInt()
                                    val l = full.left + (full.width() - w) / 2; val t = full.top + (full.height() - h) / 2
                                    set(CaptureRequest.SCALER_CROP_REGION, android.graphics.Rect(l, t, l + w, t + h))
                                }
                            }
                            wasFraming = framing
                            if (cur?.torch == true && caps?.torchOk(cfg.camera) == true) set(CaptureRequest.FLASH_MODE, CaptureRequest.FLASH_MODE_TORCH)
                            val img = cur ?: cfg
                            val manual = img.manualExposure && imageCaps?.manualOk == true
                            val low = if (!manual && img.lowLight) caps?.lowLight(cfg.camera, cfg.fps) else null
                            set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, low?.fpsRange ?: Range(cfg.fps, cfg.fps))
                            if (low != null) {
                                set(CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION, low.exposureComp)
                                if (low.highQualityNr) {
                                    set(CaptureRequest.NOISE_REDUCTION_MODE, CaptureRequest.NOISE_REDUCTION_MODE_HIGH_QUALITY)
                                }
                            }
                            if (manual) {
                                set(CaptureRequest.CONTROL_AE_MODE, CaptureRequest.CONTROL_AE_MODE_OFF)
                                set(CaptureRequest.SENSOR_SENSITIVITY, img.iso)
                                set(CaptureRequest.SENSOR_EXPOSURE_TIME, img.shutterUs * 1000)
                                set(CaptureRequest.SENSOR_FRAME_DURATION, 1_000_000_000L / cfg.fps)
                            } else if (img.ev != 0f && imageCaps?.evRange != null) {
                                set(CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION, Math.round(img.ev / imageCaps.evStep))
                            }
                            if (img.wb != "auto" && img.wb in imageCaps?.wbModes.orEmpty()) {
                                Capabilities.WB_MODES[img.wb]?.let { set(CaptureRequest.CONTROL_AWB_MODE, it) }
                            }
                            val focus = cur?.focus ?: -1
                            if (focus >= 0 && minDist > 0f) {
                                set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_OFF)
                                set(CaptureRequest.LENS_FOCUS_DISTANCE, minDist * focus / 100f)
                            } else {
                                set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO)
                            }
                        }.build()
                        s.setRepeatingRequest(buildRequest(), focusWatcher, handler)
                        focusHook = {
                            handler.post {
                                try { if (!failed.get()) s.setRepeatingRequest(buildRequest(), focusWatcher, handler) }
                                catch (e: Exception) { Log.w(TAG, "focus change failed", e) }
                            }
                        }
                    } catch (e: Exception) { failed.set(true) }
                    sessionReady.countDown()
                }
                override fun onConfigureFailed(s: CameraCaptureSession) { failed.set(true); sessionReady.countDown() }
            }, handler)
            sessionReady.await()
            if (failed.get()) throw IllegalStateException("camera session failed")

            // Report battery/thermal status to the receiver every couple of seconds while streaming.
            thread(name = "junkcam-telemetry", isDaemon = true) {
                while (!failed.get() && !stopping) {
                    try {
                        val b = telemetryJson().toByteArray()
                        sendPacket(out, TYPE_STATE, System.nanoTime() / 1000, b, b.size)
                        Thread.sleep(2000)
                    } catch (_: Exception) { break }
                }
            }

            // Finished recordings (including ones left from an earlier connection) are offered while streaming carries on.
            thread(name = "junkcam-upload", isDaemon = true) {
                try { uploader.run { !failed.get() && !stopping } } catch (_: Exception) { failed.set(true) }
            }

            val clockBoottime = AtomicBoolean(false)
            if (cfg.audio) {
                val minBuf = AudioRecord.getMinBufferSize(SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT)
                fun open(src: Int) = AudioRecord(
                    src, SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT, maxOf(minBuf, 16384)
                )
                var rec = open(AUDIO_SOURCES[cfg.audioMode] ?: MediaRecorder.AudioSource.VOICE_COMMUNICATION)
                if (rec.state != AudioRecord.STATE_INITIALIZED) {
                    // Unsupported source: fall back to the plain mic.
                    rec.release()
                    rec = open(MediaRecorder.AudioSource.MIC)
                }
                audioRec = rec
                // Noise suppression everywhere except the raw mic; AGC stays off so the manual gain is predictable.
                if (cfg.audioMode != "mic" && NoiseSuppressor.isAvailable()) {
                    try { noiseSuppressor = NoiseSuppressor.create(rec.audioSessionId)?.also { it.enabled = true } } catch (_: Exception) {}
                }
                rec.startRecording()
                audioThread = thread(name = "junkcam-audio") {
                    val buf = ByteArray(1920) // 20 ms
                    val audioTs = if (Build.VERSION.SDK_INT >= 24) AudioTimestamp() else null
                    var framesRead = 0L
                    try {
                        while (!stopping && !failed.get()) {
                            val n = rec.read(buf, 0, buf.size)
                            if (n <= 0) break
                            if (muted) java.util.Arrays.fill(buf, 0, n, 0)
                            else {
                                val db = cur?.gainDb ?: 0
                                if (db != 0) applyGain(buf, n, Math.pow(10.0, db / 20.0).toFloat())
                            }
                            val frames = n / 2
                            // Stamp the buffer's first sample from the audio HAL's own position/time pair rather
                            // than from when this thread got to run; fall back to the clock if it has none yet.
                            val endFrames = framesRead + frames
                            // AudioRecord.getTimestamp needs Android 7; older phones always use the clock.
                            val hal = Build.VERSION.SDK_INT >= 24 && rec.getTimestamp(
                                audioTs!!,
                                if (clockBoottime.get()) AudioTimestamp.TIMEBASE_BOOTTIME else AudioTimestamp.TIMEBASE_MONOTONIC
                            ) == AudioRecord.SUCCESS
                            val pts = if (hal) {
                                audioTs!!
                                (audioTs.nanoTime / 1000) + (framesRead - audioTs.framePosition) * 1_000_000L / SAMPLE_RATE
                            } else {
                                (if (clockBoottime.get()) SystemClock.elapsedRealtimeNanos() else System.nanoTime()) / 1000 -
                                    frames * 1_000_000L / SAMPLE_RATE
                            }
                            framesRead = endFrames
                            store.audio(pts, buf, n)
                            if (!quiet.get()) sendPacket(out, TYPE_AUDIO, pts, buf, n)
                        }
                    } catch (e: Exception) { failed.set(true) }
                }
            }

            val info = MediaCodec.BufferInfo()
            var tmp = ByteArray(1 shl 20)
            var clockSamples = 0
            var lastBeat = 0L
            var minMono = Long.MAX_VALUE; var maxMono = Long.MIN_VALUE
            var minBoot = Long.MAX_VALUE; var maxBoot = Long.MIN_VALUE
            while (!stopping && !failed.get()) {
                // Check for config update from Linux receiver
                if (restartRequested.get()) {
                    status = "Reconfiguring..."
                    // Tear down current stream resources
                    failed.set(true)
                    try { session?.close() } catch (_: Exception) {}
                    session = null
                    try { camera?.close() } catch (_: Exception) {}
                    camera = null
                    try { enc.stop() } catch (_: Exception) {}
                    try { enc.release() } catch (_: Exception) {}
                    codec = null
                    try { audioRec?.stop() } catch (_: Exception) {}
                    try { audioThread?.join(500) } catch (_: Exception) {}
                    try { noiseSuppressor?.release() } catch (_: Exception) {}
                    try { audioRec?.release() } catch (_: Exception) {}
                    try { camThread.quitSafely() } catch (_: Exception) {}
                    // Return from this stream() call so connectLoop restarts with new config
                    return
                }
                if (quiet.get() && System.nanoTime() - lastBeat > 2_000_000_000L) {
                    // The receiver gives up on a link that stays silent for 15 s.
                    lastBeat = System.nanoTime()
                    val b = "{\"quiet\":true}".toByteArray()
                    sendPacket(out, TYPE_STATE, System.nanoTime() / 1000, b, b.size)
                }
                val idx = enc.dequeueOutputBuffer(info, 100_000)
                if (idx < 0) continue
                try {
                    if (info.size > 0) {
                        if (tmp.size < info.size) tmp = ByteArray(info.size * 2)
                        val bb = enc.getOutputBuffer(idx)!!
                        bb.position(info.offset)
                        bb.limit(info.offset + info.size)
                        bb.get(tmp, 0, info.size)
                        if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0 && clockSamples < CLOCK_SAMPLES) {
                            // Compare the encoder's pts with our clocks at output time. A pts on a shared clock lags it
                            // by a small, steady capture-to-output latency; an encoder-private epoch does not.
                            val pts = info.presentationTimeUs
                            val lagMono = System.nanoTime() / 1000 - pts
                            val lagBoot = SystemClock.elapsedRealtimeNanos() / 1000 - pts
                            minMono = minOf(minMono, lagMono); maxMono = maxOf(maxMono, lagMono)
                            minBoot = minOf(minBoot, lagBoot); maxBoot = maxOf(maxBoot, lagBoot)
                            if (++clockSamples == CLOCK_SAMPLES) {
                                fun steady(min: Long, max: Long) = min in 0..CLOCK_MAX_LAG_US && max - min <= CLOCK_MAX_SPREAD_US
                                clockBoottime.set(!steady(minMono, maxMono) && steady(minBoot, maxBoot))
                                val synced = steady(minMono, maxMono) || clockBoottime.get()
                                clockSynced.set(synced)
                                val b = JSONObject().put("clock_sync", synced).toString().toByteArray()
                                sendPacket(out, TYPE_STATE, System.nanoTime() / 1000, b, b.size)
                            }
                        }
                        var vflags = 0
                        if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) vflags = vflags or FLAG_CONFIG
                        if (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0) vflags = vflags or FLAG_KEYFRAME
                        store.video(vflags, info.presentationTimeUs, tmp, info.size, storeHeader)
                        if (!quiet.get() || vflags and FLAG_CONFIG != 0) {
                            sendPacket(out, TYPE_VIDEO, info.presentationTimeUs, tmp, info.size, vflags)
                        }
                    }
                } finally {
                    enc.releaseOutputBuffer(idx, false)
                }
            }
        } finally {
            failed.set(true)
            focusHook = null
            stateHook = null
            // A recording in progress ends here and is sent the next time the phone connects.
            store.stop()
            encoder = null
            try { session?.close() } catch (_: Exception) {}
            try { camera?.close() } catch (_: Exception) {}
            try { audioRec?.stop() } catch (_: Exception) {}
            try { audioThread?.join(500) } catch (_: Exception) {}
            try { noiseSuppressor?.release() } catch (_: Exception) {}
                    try { audioRec?.release() } catch (_: Exception) {}
            try { codec?.stop() } catch (_: Exception) {}
            try { codec?.release() } catch (_: Exception) {}
            cmdReader.join(1000)
            camThread.quitSafely()
        }
    }
}
