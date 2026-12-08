package com.example.junkcam

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.WindowManager
import android.widget.Button
import android.text.InputType
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView

/** Start/stop only: every stream setting is chosen in the Linux receiver. */
class MainActivity : Activity() {
    private lateinit var startButton: Button
    private lateinit var statusView: TextView
    private lateinit var ipView: TextView
    private var keepOn = true
    private var screenOffWhileStreaming = true

    private val ui = Handler(Looper.getMainLooper())
    private val poll = object : Runnable {
        override fun run() {
            statusView.text = StreamService.status
            ipView.text = "This phone: " + (localAddresses().ifEmpty { listOf("no network") }.joinToString(", "))
            setKeepScreenOn(!(StreamService.connected && screenOffWhileStreaming))
            startButton.text = if (StreamService.running) "Stop streaming" else "Start streaming"
            ui.postDelayed(this, 500)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(40, 40, 40, 40) }
        root.addView(TextView(this).apply { text = "Junk Cam"; textSize = 26f })
        root.addView(TextView(this).apply {
            text = "Connect USB (debugging enabled), run the Linux receiver, then press Start. " +
                "To use Wi-Fi instead, run the receiver with --bind 0.0.0.0 and enter this computer's address below. " +
                "Camera, resolution, bitrate and other settings are chosen in the Linux app."
        })
        startButton = Button(this).apply { setOnClickListener { toggle() } }
        statusView = TextView(this).apply { setTextColor(Color.DKGRAY); gravity = Gravity.CENTER; setPadding(0, 32, 0, 0) }
        ipView = TextView(this).apply { setPadding(0, 16, 0, 0) }
        val prefs = getSharedPreferences("junkcam", MODE_PRIVATE)
        screenOffWhileStreaming = prefs.getBoolean("screen_off", true)
        val screenOffBox = CheckBox(this).apply {
            text = "Turn screen off while streaming (disable if the stream stops when the screen sleeps)"
            isChecked = screenOffWhileStreaming
            setOnCheckedChangeListener { _, on ->
                screenOffWhileStreaming = on
                prefs.edit().putBoolean("screen_off", on).apply()
            }
        }
        val hostBox = EditText(this).apply {
            hint = "Computer address, e.g. 192.168.1.20:5556 (empty = USB)"
            inputType = InputType.TYPE_TEXT_VARIATION_URI
            setSingleLine()
            setText(prefs.getString("host", ""))
            // Saved as typed; the service reads it each time it (re)connects.
            addTextChangedListener(object : android.text.TextWatcher {
                override fun afterTextChanged(e: android.text.Editable?) {
                    prefs.edit().putString("host", e.toString().trim()).apply()
                    error = if (StreamService.parseHost(e.toString(), 5556) == null) "Use an address like 192.168.1.20 or 192.168.1.20:5556 (no http://)" else null
                }
                override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) {}
                override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) {}
            })
        }
        root.addView(hostBox); root.addView(ipView); root.addView(screenOffBox); root.addView(startButton); root.addView(statusView)
        setContentView(root)
        if (savedInstanceState == null && !StreamService.running) toggle()
    }

    private fun localAddresses(): List<String> = try {
        java.net.NetworkInterface.getNetworkInterfaces().toList()
            .filter { it.isUp && !it.isLoopback }
            .flatMap { n -> n.inetAddresses.toList().filterIsInstance<java.net.Inet4Address>().map { "${it.hostAddress} (${n.name})" } }
    } catch (e: Exception) { emptyList() }

    /** Once streaming, let the screen time out normally; the foreground service and wake lock keep streaming. */
    private fun setKeepScreenOn(on: Boolean) {
        if (on == keepOn) return
        keepOn = on
        if (on) window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        else window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
    }

    override fun onResume() { super.onResume(); ui.post(poll) }
    override fun onPause() { super.onPause(); ui.removeCallbacks(poll) }

    private fun toggle() {
        if (StreamService.running) {
            startService(Intent(this, StreamService::class.java).setAction(StreamService.ACTION_STOP))
            return
        }
        val perms = mutableListOf(Manifest.permission.CAMERA, Manifest.permission.RECORD_AUDIO)
        if (Build.VERSION.SDK_INT >= 33) perms.add(Manifest.permission.POST_NOTIFICATIONS)
        // Before Android 6 permissions are granted at install time.
        val missing = if (Build.VERSION.SDK_INT < 23) emptyList()
            else perms.filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (missing.isNotEmpty()) {
            if (Build.VERSION.SDK_INT >= 23) requestPermissions(missing.toTypedArray(), 1)
            return
        }
        start()
    }

    override fun onRequestPermissionsResult(code: Int, perms: Array<out String>, results: IntArray) {
        val cameraOk = perms.indices.none { perms[it] == Manifest.permission.CAMERA && results[it] != PackageManager.PERMISSION_GRANTED }
        val micOk = perms.indices.none { perms[it] == Manifest.permission.RECORD_AUDIO && results[it] != PackageManager.PERMISSION_GRANTED }
        if (cameraOk && micOk) start() else statusView.text = "Camera and microphone permissions are required"
    }

    private fun start() {
        StreamService.status = "Starting..."
        StreamService.running = true
        val intent = Intent(this, StreamService::class.java)
        if (Build.VERSION.SDK_INT >= 26) startForegroundService(intent) else startService(intent)
    }
}
