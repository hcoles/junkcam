package com.example.junkcam

import android.content.Context
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.util.Range
import android.util.Size
import org.json.JSONArray
import org.json.JSONObject

/** What the phone can do: usable cameras, their stream sizes and encoder support. */
class Capabilities(private val context: Context) {
    class CamInfo(val id: String, val label: String, val sizes: List<Size>)

    /** Capture settings that trade frame rate and noise for brightness in dim light. */
    class LowLight(val fpsRange: Range<Int>?, val exposureComp: Int, val evStops: Float, val highQualityNr: Boolean) {
        fun describe() = listOfNotNull(
            if (exposureComp > 0) "+%.1f EV".format(evStops) else null,
            fpsRange?.let { "${it.lower}-${it.upper} fps" },
            if (highQualityNr) "HQ noise reduction" else null,
        ).joinToString(", ")
    }

    companion object {
        val FPS_OPTIONS = listOf(30, 60, 24, 25)

        /** Protocol name -> Camera2 CONTROL_AWB_MODE. */
        val WB_MODES = linkedMapOf(
            "auto" to CaptureRequest.CONTROL_AWB_MODE_AUTO,
            "incandescent" to CaptureRequest.CONTROL_AWB_MODE_INCANDESCENT,
            "fluorescent" to CaptureRequest.CONTROL_AWB_MODE_FLUORESCENT,
            "warm_fluorescent" to CaptureRequest.CONTROL_AWB_MODE_WARM_FLUORESCENT,
            "daylight" to CaptureRequest.CONTROL_AWB_MODE_DAYLIGHT,
            "cloudy" to CaptureRequest.CONTROL_AWB_MODE_CLOUDY_DAYLIGHT,
            "twilight" to CaptureRequest.CONTROL_AWB_MODE_TWILIGHT,
            "shade" to CaptureRequest.CONTROL_AWB_MODE_SHADE,
        )

        private fun encoderCaps(mime: String) = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            .filter { it.isEncoder && mime in it.supportedTypes }
            .map { it.getCapabilitiesForType(mime).videoCapabilities }
    }

    private fun mime(hevc: Boolean) =
        if (hevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC

    /** The encoder MediaCodec.createEncoderByType will pick for this codec. */
    private fun encoder(hevc: Boolean): MediaCodecInfo? =
        MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            .firstOrNull { it.isEncoder && mime(hevc) in it.supportedTypes }

    /** Highest bitrate in Mbit/s the encoder for this codec accepts (capped at what the app allows). */
    fun maxMbps(hevc: Boolean): Int = try {
        val bps = encoder(hevc)?.getCapabilitiesForType(mime(hevc))?.videoCapabilities?.bitrateRange?.upper
        ((bps ?: 80_000_000) / 1_000_000).coerceIn(1, 200)
    } catch (e: Exception) { 80 }

    fun vbrSupported(hevc: Boolean): Boolean = try {
        encoder(hevc)?.getCapabilitiesForType(mime(hevc))?.encoderCapabilities
            ?.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR) == true
    } catch (e: Exception) { false }

    /**
     * Zoom ratio range of [camId] (below 1 switches to the ultrawide lens on logical multi-camera
     * phones, above it to the telephoto), or null when it can't zoom. Before Android 11 this is the
     * digital zoom range (1 up to the sensor's maximum), applied through the crop region.
     */
    fun zoomRange(camId: String): ClosedFloatingPointRange<Float>? = try {
        val ch = (context.getSystemService(Context.CAMERA_SERVICE) as CameraManager).getCameraCharacteristics(camId)
        if (Build.VERSION.SDK_INT < 30) {
            ch.get(CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM)
                ?.takeIf { it > 1f && ch.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE) != null }
                ?.let { 1f..it }
        } else {
            ch.get(CameraCharacteristics.CONTROL_ZOOM_RATIO_RANGE)
                ?.takeIf { it.upper > it.lower }?.let { it.lower..it.upper }
        }
    } catch (e: Exception) { null }

    /** Sensor active-array rectangle of [camId], the coordinate space of crop regions and face rectangles. */
    fun activeArray(camId: String): android.graphics.Rect? = try {
        (context.getSystemService(Context.CAMERA_SERVICE) as CameraManager).getCameraCharacteristics(camId)
            .get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE)
    } catch (e: Exception) { null }

    /** True when [camId] has a flash unit that can be used as a torch. */
    fun torchOk(camId: String): Boolean = try {
        (context.getSystemService(Context.CAMERA_SERVICE) as CameraManager).getCameraCharacteristics(camId)
            .get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
    } catch (e: Exception) { false }

    /** True when [camId] reports faces from its own hardware (needed for auto-framing). */
    fun faceDetectOk(camId: String): Boolean = try {
        val ch = (context.getSystemService(Context.CAMERA_SERVICE) as CameraManager).getCameraCharacteristics(camId)
        (ch.get(CameraCharacteristics.STATISTICS_INFO_MAX_FACE_COUNT) ?: 0) > 0 &&
            ch.get(CameraCharacteristics.STATISTICS_INFO_AVAILABLE_FACE_DETECT_MODES)
                ?.contains(CaptureRequest.STATISTICS_FACE_DETECT_MODE_SIMPLE) == true &&
            activeArray(camId) != null
    } catch (e: Exception) { false }

    /** Low-light capture settings for [camId] at [fps], or null when the camera offers no way to brighten the image. */
    fun lowLight(camId: String, fps: Int): LowLight? = try {
        val ch = (context.getSystemService(Context.CAMERA_SERVICE) as CameraManager).getCameraCharacteristics(camId)
        // Slowest frame-rate range that still tops out at the requested fps, but never below 10 fps.
        val range = ch.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?.filter { it.upper == fps && it.lower in 10 until fps }?.minByOrNull { it.lower }
        val step = ch.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_STEP)?.toFloat() ?: 0f
        val bounds = ch.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE)
        // Up to +2 EV (a clearly visible lift), limited to what the camera supports.
        val comp = if (step > 0f && bounds != null) minOf(Math.round(2f / step), bounds.upper) else 0
        val nr = ch.get(CameraCharacteristics.NOISE_REDUCTION_AVAILABLE_NOISE_REDUCTION_MODES)
            ?.contains(CaptureRequest.NOISE_REDUCTION_MODE_HIGH_QUALITY) == true
        if (range == null && comp <= 0) null else LowLight(range, comp.coerceAtLeast(0), comp.coerceAtLeast(0) * step, nr)
    } catch (e: Exception) { null }

    /** Exposure, ISO/shutter and white-balance options a camera really offers; null parts are unsupported. */
    class ImageControls(
        val evRange: ClosedFloatingPointRange<Float>?, val evStep: Float,
        val isoRange: IntRange?, val shutterUs: LongRange?,
        /** Protocol names (see [WB_MODES]) of the supported white-balance presets, excluding auto. */
        val wbModes: List<String>,
    ) {
        val manualOk get() = isoRange != null && shutterUs != null
    }

    /** Image controls of [camId] when running at [fps] (the shutter can't be longer than a frame), or null if the camera has none. */
    fun imageControls(camId: String, fps: Int): ImageControls? = try {
        val ch = (context.getSystemService(Context.CAMERA_SERVICE) as CameraManager).getCameraCharacteristics(camId)
        val step = ch.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_STEP)?.toFloat() ?: 0f
        val bounds = ch.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE)
        val ev = if (step > 0f && bounds != null && bounds.upper > bounds.lower) bounds.lower * step..bounds.upper * step else null
        val manual = ch.get(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES)
            ?.contains(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_MANUAL_SENSOR) == true &&
            ch.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_MODES)?.contains(CaptureRequest.CONTROL_AE_MODE_OFF) == true
        val iso = ch.get(CameraCharacteristics.SENSOR_INFO_SENSITIVITY_RANGE)?.takeIf { manual && it.upper > it.lower }
        val frameUs = 1_000_000L / fps
        val shutter = ch.get(CameraCharacteristics.SENSOR_INFO_EXPOSURE_TIME_RANGE)
            ?.let { (it.lower / 1000).coerceAtLeast(1)..minOf(it.upper / 1000, frameUs) }
            ?.takeIf { manual && it.last > it.first }
        val modes = ch.get(CameraCharacteristics.CONTROL_AWB_AVAILABLE_MODES)?.toList().orEmpty()
        val wb = WB_MODES.filter { (_, mode) -> mode in modes }.keys.filter { it != "auto" }
        if (ev == null && iso == null && wb.isEmpty()) null
        else ImageControls(ev, step, iso?.let { it.lower..it.upper }, shutter, wb)
    } catch (e: Exception) { null }

    /** Highest-quality AVC profile with its top level (High, else null for the encoder default). */
    fun avcHigh(): Pair<Int, Int>? = try {
        encoder(false)?.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)?.profileLevels
            ?.filter { it.profile == MediaCodecInfo.CodecProfileLevel.AVCProfileHigh }
            ?.maxByOrNull { it.level }?.let { it.profile to it.level }
    } catch (e: Exception) { null }

    /** Upper end of the encoder's complexity (quality vs speed) range, if it has one. */
    fun maxComplexity(hevc: Boolean): Int? = try {
        encoder(hevc)?.getCapabilitiesForType(mime(hevc))?.encoderCapabilities?.complexityRange?.upper
    } catch (e: Exception) { null }

    private val hevcCaps = encoderCaps(MediaFormat.MIMETYPE_VIDEO_HEVC)
    private val avcCaps = encoderCaps(MediaFormat.MIMETYPE_VIDEO_AVC)
    val hevcAvailable = hevcCaps.isNotEmpty()
    val cams: List<CamInfo> = loadCameras(context)

    private fun loadCameras(context: Context): List<CamInfo> {
        val cm = context.getSystemService(Context.CAMERA_SERVICE) as CameraManager
        val encoderCaps = avcCaps + hevcCaps
        val result = ArrayList<CamInfo>()
        for (id in cm.cameraIdList) {
            val ch = cm.getCameraCharacteristics(id)
            val map = ch.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP) ?: continue
            val facing = when (ch.get(CameraCharacteristics.LENS_FACING)) {
                CameraCharacteristics.LENS_FACING_FRONT -> "Front"
                CameraCharacteristics.LENS_FACING_BACK -> "Back"
                else -> "External"
            }
            val raw = map.getOutputSizes(android.media.MediaRecorder::class.java)
                ?: map.getOutputSizes(android.graphics.SurfaceTexture::class.java) ?: continue
            val sizes = raw.filter { s ->
                s.width >= 640 && s.width >= s.height &&
                    encoderCaps.any { it.isSizeSupported(s.width, s.height) }
            }.sortedByDescending { it.width * it.height }
            if (sizes.isNotEmpty()) result.add(CamInfo(id, "$facing (id $id)", sizes))
        }
        return result
    }

    fun cam(id: String): CamInfo? = cams.firstOrNull { it.id == id }

    /** Sizes of [camId] that the encoder for the chosen codec can handle. */
    fun sizes(camId: String, hevc: Boolean): List<Size> {
        val caps = if (hevc) hevcCaps else avcCaps
        return cam(camId)?.sizes.orEmpty().filter { s -> caps.any { it.isSizeSupported(s.width, s.height) } }
    }

    /** Default camera: the first back camera, else the first usable one. */
    fun defaultCamera(): String? =
        (cams.firstOrNull { it.label.startsWith("Back") } ?: cams.firstOrNull())?.id

    /** Default size: 1080p when available, otherwise the largest. */
    fun defaultSize(camId: String, hevc: Boolean): Size? {
        val sizes = sizes(camId, hevc)
        return sizes.firstOrNull { it.width == 1920 && it.height == 1080 } ?: sizes.firstOrNull()
    }

    fun configsJson(camId: String, hevc: Boolean): JSONArray {
        val arr = JSONArray()
        for (size in sizes(camId, hevc)) for (fps in FPS_OPTIONS) {
            arr.put(JSONObject().put("width", size.width).put("height", size.height).put("fps", fps))
        }
        return arr
    }

    fun camerasJson(): JSONArray {
        val arr = JSONArray()
        for (c in cams) arr.put(JSONObject().put("id", c.id).put("label", c.label))
        return arr
    }
}
