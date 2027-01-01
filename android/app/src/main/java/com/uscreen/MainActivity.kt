package com.uscreen

import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.view.SurfaceView
import android.view.View
import android.view.WindowInsetsController
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.animation.*
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import kotlinx.coroutines.delay
import kotlin.math.roundToInt

class MainActivity : ComponentActivity() {
    /// Mirrors the host's mode so the UI can say what is going on.
    private var penOnlyMode by mutableStateOf(false)
    private var updateAvailable by mutableStateOf<String?>(null)
    private var updateChecked = false
    private var showThanks by mutableStateOf(false)
    private var videoReceiver: VideoReceiver? = null
    private var touchCapture: TouchCapture? = null
    private val audioReceiver = AudioReceiver()
    /// What the host last said. Kept, because the control channel also connects
    /// in the background and then says nothing new when we come to the front.
    private var audioAvailable = false
    private var inFront = false
    private var activeSurfaceView: SurfaceView? = null
    private var pendingAreaReport: Runnable? = null
    private lateinit var prefs: Prefs

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        // Keep screen on while streaming
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

        requestHighestRefreshRate()

        // The volume keys are for the computer's sound, also while it is silent.
        volumeControlStream = android.media.AudioManager.STREAM_MUSIC

        prefs = Prefs(this)
        applyOrientation()
        applyCutoutMode()
        videoReceiver = VideoReceiver()
        touchCapture = TouchCapture().also {
            it.setTouchEnabled(prefs.touchEnabled)
            it.setTouchpadMode(prefs.touchpadMode)
            it.setTouchpadSpeed(prefs.touchpadSpeed)
        }
        applyToken(intent, restart = false)

        // Close the host's latency measurement loop: every acknowledged frame
        // lets the host time capture→display on its own clock.
        videoReceiver?.onFrameRendered = { seq, decodeUs ->
            touchCapture?.sendRendered(seq, decodeUs)
            // First frame ever on screen: say thanks once, then never again.
            if (!prefs.thankedOnce) {
                prefs.thankedOnce = true
                runOnUiThread { showThanks = true }
            }
        }
        videoReceiver?.streamFps = prefs.fps
        // The computer's own fps and bitrate, sent on connect and whenever they
        // change there. The settings sheet shows these, and nothing is sent
        // back until the user presses Apply: the tablet used to re-send its
        // remembered copy on every connect and overwrite config.toml (#37).
        touchCapture?.onSettingsKnown = { fps, kbps ->
            prefs.fps = fps
            prefs.bitrateKbps = kbps
            videoReceiver?.streamFps = fps
        }
        touchCapture?.onCodecKnown = { codec ->
            val mime = if (codec == "hevc") VideoReceiver.MIME_TYPE_HEVC
                       else VideoReceiver.MIME_TYPE
            val vr = videoReceiver
            if (vr != null && vr.mimeType != mime) {
                runOnUiThread {
                    // The decoder is built once per streaming session, so a
                    // codec change has to restart it. This normally fires
                    // before the first frame and costs nothing; it only
                    // restarts anything if the host switched codec while
                    // connected.
                    Log.i("UScreen", "Host is sending $codec — rebuilding the decoder")
                    val wasRunning = !penOnlyMode
                    if (wasRunning) vr.stop()
                    vr.mimeType = mime
                    if (wasRunning) vr.start()
                }
            }
        }
        touchCapture?.onAudioKnown = { available ->
            runOnUiThread {
                audioAvailable = available
                updateAudio()
            }
        }
        touchCapture?.onModeKnown = { penOnly ->
            runOnUiThread {
                penOnlyMode = penOnly
                if (penOnly) videoReceiver?.stop() else videoReceiver?.start()
            }
        }

        // Keep full-panel dimensions as a decoder hint; when avoidCutout is on,
        // wait until the padded SurfaceView settles before reporting to the host.
        reportDisplayArea(sendToHost = !prefs.avoidCutout)

        setContent {
            UScreenTheme {
                UScreenMain(
                    penOnly = penOnlyMode,
                    updateAvailable = updateAvailable,
                    showThanks = showThanks,
                    onDismissThanks = { showThanks = false },
                    videoReceiver = videoReceiver,
                    touchCapture = touchCapture,
                    prefs = prefs,
                    onSurfaceReady = { surfaceView ->
                        activeSurfaceView = surfaceView
                        videoReceiver?.setSurface(surfaceView)
                        touchCapture?.setSurfaceView(surfaceView)
                        if (prefs.avoidCutout) {
                            scheduleDisplayAreaReport(surfaceView.width, surfaceView.height)
                        } else {
                            reportDisplayArea(surfaceView.width, surfaceView.height, sendToHost = true)
                        }
                    },
                    onSurfaceDestroyed = {
                        activeSurfaceView = null
                        videoReceiver?.onSurfaceDestroyed()
                    },
                    onOrientationChange = { choice ->
                        prefs.orientation = choice
                        applyOrientation()
                    },
                    onAvoidCutoutChange = { avoid ->
                        prefs.avoidCutout = avoid
                        pendingAreaReport?.let { window.decorView.removeCallbacks(it) }
                        pendingAreaReport = null
                        applyCutoutMode()
                        if (!avoid) {
                            reportDisplayArea(sendToHost = true)
                        } else {
                            activeSurfaceView?.let { sv ->
                                scheduleDisplayAreaReport(sv.width, sv.height)
                            }
                        }
                    }
                )
            }
        }

        // Start foreground service to prevent Samsung from killing us
        val serviceIntent = Intent(this, StreamingService::class.java)
        startForegroundService(serviceIntent)

        // Enable fullscreen AFTER setContent so DecorView exists
        window.decorView.post {
            enableImmersiveMode()
        }
    }

    /**
     * Ask for the panel's fastest mode.
     *
     * Refresh rate is a direct latency cost, not just a smoothness one: a
     * decoded frame waits for the next vsync before it is visible, so 60Hz adds
     * up to 16.7ms (~8ms on average) versus 8.3ms (~4ms) at 120Hz. Measured
     * decode+render was ~14.8ms with the panel at 60Hz.
     *
     * This can only ask. Samsung's "Motion smoothness: Standard" setting
     * (`secure refresh_rate_mode = 0`) caps the panel at 60Hz system-wide and
     * overrides any app request — switching it to Adaptive is the user's call,
     * and is worth more latency than any change on the host side.
     */
    private fun requestHighestRefreshRate() {
        try {
            @Suppress("DEPRECATION")
            val disp = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) display
                else windowManager.defaultDisplay
            val best = disp?.supportedModes?.maxByOrNull { it.refreshRate } ?: return

            // Reassigning the same LayoutParams instance can be ignored, so
            // apply the change through an explicit set.
            val lp = window.attributes
            lp.preferredDisplayModeId = best.modeId
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                lp.preferredRefreshRate = best.refreshRate
            }
            window.attributes = lp

            android.util.Log.i(
                "UScreen",
                "Requested display mode ${best.modeId} @ ${best.refreshRate}Hz " +
                    "(current ${disp.refreshRate}Hz)"
            )
        } catch (e: Exception) {
            android.util.Log.w("UScreen", "Could not request a refresh rate: ${e.message}")
        }
    }

    /**
     * Which way round the tablet is held.
     *
     * The manifest's sensorLandscape ought to flip between the two landscape
     * directions on its own, but on the reference tablet (Tab S9 Ultra, One
     * UI, auto-rotate on) it never left "camera up". So the automatic mode
     * reads the tilt sensor itself and pins the direction explicitly, which
     * the system does honour; the manual modes pin it and ignore the sensor.
     */
    private var tiltListener: android.view.OrientationEventListener? = null

    private fun applyOrientation() {
        when (prefs.orientation) {
            Prefs.ORIENTATION_CAMERA_UP -> {
                stopTiltListener()
                requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE
            }
            Prefs.ORIENTATION_CAMERA_DOWN -> {
                stopTiltListener()
                requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_REVERSE_LANDSCAPE
            }
            else -> {
                requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                startTiltListener()
            }
        }
    }

    @Suppress("DEPRECATION")
    private fun startTiltListener() {
        if (tiltListener != null) return
        // Whether the panel is naturally landscape decides how the sensor's
        // angles read; see OrientationPolicy.
        val display = windowManager.defaultDisplay
        val size = android.graphics.Point().also { display.getRealSize(it) }
        val naturalLandscape = OrientationPolicy.naturallyLandscape(size.x, size.y, display.rotation)
        tiltListener = object : android.view.OrientationEventListener(this) {
            override fun onOrientationChanged(orientation: Int) {
                val want = OrientationPolicy.landscapeForSensor(orientation, naturalLandscape) ?: return
                if (requestedOrientation != want) requestedOrientation = want
            }
        }.also { if (it.canDetectOrientation()) it.enable() else tiltListener = null }
    }

    private fun stopTiltListener() {
        tiltListener?.disable()
        tiltListener = null
    }

    private fun enableImmersiveMode() {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                window.setDecorFitsSystemWindows(false)
                window.insetsController?.let { controller ->
                    controller.hide(
                        android.view.WindowInsets.Type.statusBars() or
                        android.view.WindowInsets.Type.navigationBars()
                    )
                    controller.systemBarsBehavior =
                        WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                }
            } else {
                @Suppress("DEPRECATION")
                window.decorView.systemUiVisibility = (
                    View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                    View.SYSTEM_UI_FLAG_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                    View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                    View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION or
                    View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                )
            }
        } catch (e: Exception) {
            // Fallback: some Samsung firmwares have issues with insetsController
            android.util.Log.w("UScreen", "Immersive mode failed: ${e.message}")
        }
    }

    /**
     * Stylus hover, caught at the activity rather than on the SurfaceView.
     *
     * A hover listener on the SurfaceView does not reliably receive stylus
     * hover once Compose is in the picture — anything drawn over the surface
     * sits between the pointer and that listener. Hover is what moves the
     * cursor on the host, so without it there is no way to see where the pen
     * is pointing before it touches down, which matters most in graphics
     * tablet mode where the host's screen is all you are looking at.
     *
     * Safe to take at this level precisely because hover is not a click: it
     * cannot steal taps from the settings button the way intercepting touch
     * would.
     */
    /**
     * The daemon launches us with `am start --es token <hex>`; because the
     * activity is singleTask, a running app receives that here rather than
     * being recreated. A changed token means a new daemon run, so both
     * connections are torn down and rebuilt with it.
     */
    override fun onNewIntent(intent: android.content.Intent?) {
        super.onNewIntent(intent)
        intent?.let { applyToken(it, restart = true) }
    }

    private fun applyToken(intent: android.content.Intent, restart: Boolean) {
        val fromIntent = intent.getStringExtra("token")
        if (fromIntent != null) prefs.hostToken = fromIntent
        val token = prefs.hostToken ?: return
        val changed = touchCapture?.token != token
        touchCapture?.token = token
        videoReceiver?.token = token
        audioReceiver.token = token
        // Only rebuild live connections. If we are in the background, onStart
        // will connect with the new token anyway; reconnecting here as well
        // would leave a second socket behind.
        if (restart && changed && touchCapture?.isControlConnected() == true) {
            Log.i("UScreen", "New session token — reconnecting")
            touchCapture?.disconnect()
            touchCapture?.connect()
            if (!penOnlyMode) {
                videoReceiver?.stop()
                videoReceiver?.start()
            }
        }
    }

    private fun applyCutoutMode() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val lp = window.attributes
            lp.layoutInDisplayCutoutMode = if (prefs.avoidCutout) {
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_NEVER
            } else {
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
            }
            window.attributes = lp
        }
    }

    private fun scheduleDisplayAreaReport(surfaceW: Int, surfaceH: Int) {
        pendingAreaReport?.let { window.decorView.removeCallbacks(it) }
        val task = Runnable {
            pendingAreaReport = null
            reportDisplayArea(surfaceW, surfaceH, sendToHost = true)
        }
        pendingAreaReport = task
        window.decorView.postDelayed(task, 150L)
    }

    @Suppress("DEPRECATION")
    private fun reportDisplayArea(
        surfaceW: Int? = null,
        surfaceH: Int? = null,
        sendToHost: Boolean = true,
    ) {
        val size = android.graphics.Point().also {
            windowManager.defaultDisplay.getRealSize(it)
        }
        val targetW = if (prefs.avoidCutout && surfaceW != null && surfaceW > 0 && surfaceH != null && surfaceH > 0) {
            surfaceW
        } else {
            size.x
        }
        val targetH = if (prefs.avoidCutout && surfaceW != null && surfaceW > 0 && surfaceH != null && surfaceH > 0) {
            surfaceH
        } else {
            size.y
        }
        val dm = resources.displayMetrics
        val area = DisplayArea.forSurface(
            surfaceW = targetW,
            surfaceH = targetH,
            realW = size.x,
            realH = size.y,
            xdpi = dm.xdpi,
            ydpi = dm.ydpi,
        ) ?: return
        if (sendToHost) {
            touchCapture?.setNativeResolution(area.width, area.height, area.widthMm, area.heightMm)
        }
        videoReceiver?.formatWidth = area.width
        videoReceiver?.formatHeight = area.height
    }

    override fun onGenericMotionEvent(event: android.view.MotionEvent): Boolean {
        val sv = activeSurfaceView
        if (sv != null && sv.width > 0 && sv.height > 0) {
            val loc = IntArray(2)
            sv.getLocationInWindow(loc)
            if (touchCapture?.handleHoverEvent(
                    event, sv.width, sv.height, loc[0].toFloat(), loc[1].toFloat()
                ) == true) {
                return true
            }
        } else {
            val w = window.decorView.width
            val h = window.decorView.height
            if (w > 0 && h > 0 && touchCapture?.handleHoverEvent(event, w, h) == true) {
                return true
            }
        }
        return super.onGenericMotionEvent(event)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            enableImmersiveMode()
            // Re-assert once the window is actually attached: a request made in
            // onCreate can be dropped before the window exists.
            requestHighestRefreshRate()
        }
    }

    private fun updateAudio() {
        if (audioAvailable && inFront) audioReceiver.start() else audioReceiver.stop()
    }

    override fun onStart() {
        super.onStart()
        inFront = true
        updateAudio()
        // One check per process, when the app comes to the front. It is a
        // single small request and the answer changes about once a month.
        if (!updateChecked) {
            updateChecked = true
            val cur = try { packageManager.getPackageInfo(packageName, 0).versionName ?: "0" } catch (_: Exception) { "0" }
            Thread {
                val found = UpdateCheck.newerThan(cur)
                if (found != null) runOnUiThread { updateAvailable = found }
            }.start()
        }
        // The video receiver is started only once the host says it is actually
        // sending a display. In pen-only mode there is nothing to receive and
        // spinning up a decoder would waste power for no picture.
        touchCapture?.connect()
    }

    override fun onStop() {
        super.onStop()
        videoReceiver?.stop()
        inFront = false
        updateAudio()
        touchCapture?.disconnect()
    }

    override fun onDestroy() {
        super.onDestroy()
        pendingAreaReport?.let { window.decorView.removeCallbacks(it) }
        pendingAreaReport = null
        stopTiltListener()
        stopService(Intent(this, StreamingService::class.java))
    }
}

private val Accent = Color(0xFF6C63FF)
private val AccentSoft = Color(0xFF8B85FF)
private val Ok = Color(0xFF4CAF50)
private val Warn = Color(0xFFFF9800)

@Composable
fun UScreenTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = darkColorScheme(
            primary = Accent,
            secondary = Color(0xFF03DAC6),
            background = Color(0xFF0A0A0A),
            surface = Color(0xFF16161F),
            surfaceVariant = Color(0xFF20202C),
        )
    ) {
        content()
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun UScreenMain(
    onSurfaceReady: (SurfaceView) -> Unit,
    penOnly: Boolean = false,
    updateAvailable: String? = null,
    showThanks: Boolean = false,
    onDismissThanks: () -> Unit = {},
    onSurfaceDestroyed: () -> Unit = {},
    videoReceiver: VideoReceiver? = null,
    touchCapture: TouchCapture? = null,
    onOrientationChange: (Int) -> Unit = {},
    onAvoidCutoutChange: (Boolean) -> Unit = {},
    prefs: Prefs? = null,
) {
    var isConnected by remember { mutableStateOf(false) }
    var fps by remember { mutableStateOf(0f) }
    var mbps by remember { mutableStateOf(0f) }
    var showOverlay by remember { mutableStateOf(true) }
    var showSettings by remember { mutableStateOf(false) }
    var showStats by remember { mutableStateOf(prefs?.showStats ?: false) }
    var touchOn by remember { mutableStateOf(prefs?.touchEnabled ?: true) }
    var touchpadOn by remember { mutableStateOf(prefs?.touchpadMode ?: false) }
    var touchpadSpeedPct by remember { mutableStateOf(prefs?.touchpadSpeed ?: 100) }
    var blankInPenMode by remember { mutableStateOf(prefs?.blankPenOnly ?: true) }
    var orientationChoice by remember { mutableStateOf(prefs?.orientation ?: Prefs.ORIENTATION_AUTO) }
    var avoidCutout by remember { mutableStateOf(prefs?.avoidCutout ?: false) }

    val context = LocalContext.current

    LaunchedEffect(videoReceiver) {
        videoReceiver?.onConnected = {
            (context as? ComponentActivity)?.runOnUiThread { isConnected = true }
        }
        videoReceiver?.onDisconnected = {
            (context as? ComponentActivity)?.runOnUiThread { isConnected = false }
        }
    }

    // Auto-hide overlay shortly after connection
    LaunchedEffect(isConnected) {
        if (isConnected) {
            delay(3000)
            showOverlay = false
        } else {
            showOverlay = true
        }
    }

    LaunchedEffect(isConnected, showStats) {
        while (isConnected) {
            delay(1000)
            fps = videoReceiver?.getFps() ?: 0f
            mbps = videoReceiver?.getMbps() ?: 0f
        }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black)
    ) {
        Box(
            modifier = Modifier
                .fillMaxSize()
                .then(if (avoidCutout) Modifier.displayCutoutPadding() else Modifier)
        ) {
        // Video surface — fills entire safe area
        AndroidView(
            factory = { ctx ->
                SurfaceView(ctx).apply {
                    holder.setFormat(android.graphics.PixelFormat.OPAQUE)
                    holder.addCallback(
                        object : android.view.SurfaceHolder.Callback {
                            override fun surfaceCreated(holder: android.view.SurfaceHolder) {
                                onSurfaceReady(this@apply)
                            }
                            override fun surfaceChanged(
                                holder: android.view.SurfaceHolder,
                                format: Int, width: Int, height: Int
                            ) {
                                onSurfaceReady(this@apply)
                            }
                            override fun surfaceDestroyed(holder: android.view.SurfaceHolder) {
                                onSurfaceDestroyed()
                            }
                        }
                    )
                }
            },
            modifier = Modifier.fillMaxSize()
        )

        // Pen-only: there is no picture coming, so say so instead of leaving
        // the user staring at a "waiting for the host" spinner forever.
        AnimatedVisibility(
            visible = penOnly,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier.fillMaxSize()
        ) {
            PenOnlyScreen(blankAfterSeconds = if (blankInPenMode) 8 else 0)
        }

        // Connection screen
        AnimatedVisibility(
            visible = !isConnected && !penOnly,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier.fillMaxSize()
        ) {
            ConnectionScreen()
        }

        // Stats chip (top-left, only while streaming)
        if (isConnected && showStats) {
            Surface(
                color = Color(0x99000000),
                shape = RoundedCornerShape(8.dp),
                modifier = Modifier
                    .align(Alignment.TopStart)
                    .padding(12.dp)
            ) {
                var pauseReport by remember { mutableStateOf<String?>(null) }
                Column(modifier = Modifier.widthIn(max = 320.dp).padding(horizontal = 10.dp)) {
                    Text("%.0f fps   %.1f Mbps".format(fps, mbps), color = Color.White, fontSize = 12.sp)
                    TextButton(onClick = {
                        val id = System.currentTimeMillis()
                        val tablet = videoReceiver?.markPause(id) ?: return@TextButton
                        val host = if (touchCapture?.sendMarkPause(id) == true) "Host marker queued"
                                   else "Host marker unavailable"
                        pauseReport = "Pause $id · $host\n$tablet"
                    }) { Text("Mark a pause") }
                    pauseReport?.let { report ->
                        Text(report, fontSize = 12.sp, color = Color.White)
                        TextButton(onClick = { pauseReport = null }) { Text("Dismiss") }
                    }
                }
            }
        }

        // Subtle settings handle (top-right). Sits above the video surface, so
        // taps here are NOT forwarded to the Linux host.
        Box(
            modifier = Modifier
                .align(Alignment.TopEnd)
                .padding(10.dp)
                .size(38.dp)
                // Dimmer still while the screen is blanked: it is the one thing
                // left lit on an OLED panel.
                .alpha(if (penOnly && blankInPenMode) 0.18f else if (isConnected) 0.35f else 0.9f)
                .clip(CircleShape)
                .background(Color(0xAA20202C))
                .clickable { showSettings = true },
            contentAlignment = Alignment.Center
        ) {
            Text("⚙", fontSize = 18.sp, color = Color.White)
        }

        // One-time note after the first successful picture. Dismissable, never
        // repeated: the point is one honest ask, not a nag.
        if (showThanks) {
            Box(
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(24.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(Color(0xE620202C))
                    .padding(16.dp)
            ) {
                Column {
                    Text("UScreen is working.", fontSize = 15.sp, color = Color.White, fontWeight = FontWeight.Bold)
                    Text(
                        "If it replaced a second monitor for you, a star on GitHub or a compatibility " +
                            "report helps other Linux users find it. This note appears only once.",
                        fontSize = 12.sp, color = Color(0xFFB0B0C0)
                    )
                    Row(modifier = Modifier.padding(top = 10.dp)) {
                        Text("Open GitHub", fontSize = 13.sp, color = Accent,
                            modifier = Modifier.clickable {
                                context.startActivity(android.content.Intent(android.content.Intent.ACTION_VIEW,
                                    android.net.Uri.parse("https://github.com/majmichu1/UScreen")))
                                onDismissThanks()
                            }.padding(end = 20.dp))
                        Text("Dismiss", fontSize = 13.sp, color = Color(0xFF9A9AB0),
                            modifier = Modifier.clickable { onDismissThanks() })
                    }
                }
            }
        }

        // "Update available" pill under the settings handle. Small, and gone
        // the moment there is nothing to say.
        if (updateAvailable != null) {
            Box(
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .padding(top = 56.dp, end = 10.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(Color(0xCC20202C))
                    .clickable {
                        context.startActivity(
                            android.content.Intent(
                                android.content.Intent.ACTION_VIEW,
                                android.net.Uri.parse(UpdateCheck.RELEASES_PAGE)
                            )
                        )
                    }
                    .padding(horizontal = 10.dp, vertical = 6.dp)
            ) {
                Text("Update $updateAvailable available", fontSize = 12.sp, color = Color.White)
            }
        }

        if (showSettings) {
            SettingsSheet(
                prefs = prefs,
                updateAvailable = updateAvailable,
                onOpenUpdate = {
                    context.startActivity(
                        android.content.Intent(
                            android.content.Intent.ACTION_VIEW,
                            android.net.Uri.parse(UpdateCheck.RELEASES_PAGE)
                        )
                    )
                },
                penOnly = penOnly,
                onPenOnlyChange = { wantPenOnly ->
                    // Fire and forget: the host answers with the mode it
                    // actually switched to, and that answer is what moves the
                    // UI. Flipping it here as well would show the new mode
                    // even when the host never got the message.
                    touchCapture?.sendMode(wantPenOnly)
                    showSettings = false
                },
                showStats = showStats,
                onShowStatsChange = {
                    showStats = it
                    prefs?.showStats = it
                },
                blankPenOnly = blankInPenMode,
                onBlankPenOnlyChange = {
                    blankInPenMode = it
                    prefs?.blankPenOnly = it
                },
                touchEnabled = touchOn,
                touchpadMode = touchpadOn,
                touchpadSpeed = touchpadSpeedPct,
                onTouchpadSpeedChange = {
                    touchpadSpeedPct = it
                    prefs?.touchpadSpeed = it
                    touchCapture?.setTouchpadSpeed(it)
                },
                onTouchpadModeChange = {
                    touchpadOn = it
                    prefs?.touchpadMode = it
                    touchCapture?.setTouchpadMode(it)
                },
                onTouchEnabledChange = {
                    touchOn = it
                    prefs?.touchEnabled = it
                    touchCapture?.setTouchEnabled(it)
                },
                orientation = orientationChoice,
                onOrientationChange = {
                    orientationChoice = it
                    onOrientationChange(it)
                },
                avoidCutout = avoidCutout,
                onAvoidCutoutChange = {
                    avoidCutout = it
                    onAvoidCutoutChange(it)
                },
                onApply = { bitrateKbps, newFps ->
                    prefs?.bitrateKbps = bitrateKbps
                    prefs?.fps = newFps
                    // The one moment the tablet speaks: the user chose these.
                    touchCapture?.sendConfig(bitrateKbps, newFps)
                },
                onDismiss = { showSettings = false }
            )
        }
        }
    }
}

@Composable
private fun PenOnlyScreen(blankAfterSeconds: Int) {
    // After the explanation has been read the screen goes fully black: on an
    // OLED panel black pixels are off, and the explanation would otherwise sit
    // on screen for as long as the pen is in use.
    var blank by remember { mutableStateOf(false) }
    LaunchedEffect(blankAfterSeconds) {
        blank = false
        if (blankAfterSeconds > 0) {
            kotlinx.coroutines.delay(blankAfterSeconds * 1000L)
            blank = true
        }
    }
    if (blank) {
        Box(modifier = Modifier.fillMaxSize().background(Color.Black))
        return
    }
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(
                Brush.verticalGradient(
                    listOf(Color(0xFF0D0D14), Color(0xFF141B2A), Color(0xFF0D0D14))
                )
            ),
        contentAlignment = Alignment.Center
    ) {
        Column(horizontalAlignment = Alignment.CenterHorizontally) {
            Text("Graphics tablet", fontSize = 34.sp, fontWeight = FontWeight.Bold,
                color = Color.White)
            Spacer(Modifier.height(10.dp))
            Text(
                "Draw here — it goes to the screen on your computer.",
                fontSize = 15.sp, color = AccentSoft, textAlign = TextAlign.Center
            )
            Spacer(Modifier.height(28.dp))
            Text(
                "Nothing is streamed to this screen in this mode, so there is no\n" +
                    "display latency at all. Pressure, tilt and the eraser all work.",
                fontSize = 13.sp, lineHeight = 22.sp, color = Color(0xFF9A9AAE),
                textAlign = TextAlign.Center
            )
            if (blankAfterSeconds > 0) {
                Spacer(Modifier.height(18.dp))
                Text(
                    "The screen goes black in a few seconds to spare OLED panels. " +
                        "Settings are behind the faint ⚙ in the corner.",
                    fontSize = 12.sp, color = Color(0xFF6A6A7E), textAlign = TextAlign.Center
                )
            }
        }
    }
}

@Composable
private fun ConnectionScreen() {
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(
                Brush.verticalGradient(
                    listOf(Color(0xFF0D0D14), Color(0xFF14142A), Color(0xFF0D0D14))
                )
            ),
        contentAlignment = Alignment.Center
    ) {
        Column(horizontalAlignment = Alignment.CenterHorizontally) {
            Text(
                text = "UScreen",
                fontSize = 42.sp,
                fontWeight = FontWeight.Bold,
                color = Color.White
            )
            Text(
                text = "USB second display",
                fontSize = 15.sp,
                color = AccentSoft
            )
            Spacer(modifier = Modifier.height(36.dp))
            CircularProgressIndicator(
                color = Accent,
                strokeWidth = 3.dp,
                modifier = Modifier.size(40.dp)
            )
            Spacer(modifier = Modifier.height(36.dp))
            Card(
                shape = RoundedCornerShape(16.dp),
                colors = CardDefaults.cardColors(containerColor = Color(0x8C1A1A2A))
            ) {
                Column(
                    modifier = Modifier.padding(horizontal = 28.dp, vertical = 20.dp),
                    horizontalAlignment = Alignment.CenterHorizontally
                ) {
                    Text(
                        text = "Waiting for the host…",
                        fontSize = 16.sp,
                        color = Warn,
                        fontWeight = FontWeight.Medium
                    )
                    Spacer(modifier = Modifier.height(10.dp))
                    Text(
                        text = "1. Connect the USB cable\n" +
                            "2. Allow USB debugging if asked\n" +
                            "3. Make sure uscreen is running on your PC",
                        fontSize = 13.sp,
                        lineHeight = 22.sp,
                        color = Color(0xFF9A9AAE),
                        textAlign = TextAlign.Start
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SettingsSheet(
    prefs: Prefs?,
    updateAvailable: String?,
    onOpenUpdate: () -> Unit,
    penOnly: Boolean,
    onPenOnlyChange: (Boolean) -> Unit,
    showStats: Boolean,
    onShowStatsChange: (Boolean) -> Unit,
    blankPenOnly: Boolean,
    onBlankPenOnlyChange: (Boolean) -> Unit,
    touchEnabled: Boolean,
    touchpadMode: Boolean,
    touchpadSpeed: Int,
    onTouchpadSpeedChange: (Int) -> Unit,
    onTouchpadModeChange: (Boolean) -> Unit,
    onTouchEnabledChange: (Boolean) -> Unit,
    orientation: Int,
    onOrientationChange: (Int) -> Unit,
    avoidCutout: Boolean,
    onAvoidCutoutChange: (Boolean) -> Unit,
    onApply: (bitrateKbps: Int, fps: Int) -> Unit,
    onDismiss: () -> Unit,
) {
    var bitrateMbps by remember {
        mutableStateOf((prefs?.bitrateKbps ?: Prefs.DEFAULT_BITRATE_KBPS) / 1000f)
    }
    var fpsChoice by remember { mutableStateOf(prefs?.fps ?: Prefs.DEFAULT_FPS) }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        containerColor = Color(0xFF16161F)
    ) {
        // Scrolls: on a landscape phone or a 600 px tablet the sheet is taller
        // than the screen, and everything below the first few settings was
        // unreachable (#27).
        Column(
            modifier = Modifier
                .verticalScroll(androidx.compose.foundation.rememberScrollState())
                .padding(horizontal = 24.dp, vertical = 8.dp)
        ) {
            Text(
                "Settings",
                fontSize = 20.sp,
                fontWeight = FontWeight.Bold,
                color = Color.White
            )
            Spacer(Modifier.height(20.dp))

            if (updateAvailable != null) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(10.dp))
                        .background(Color(0x3350507A))
                        .clickable { onOpenUpdate() }
                        .padding(12.dp)
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("Update available: $updateAvailable", fontSize = 14.sp, color = Color.White)
                        Text(
                            "Tap to open the release page. Update the desktop side too — they ship together.",
                            fontSize = 11.sp,
                            color = Color(0xFF9A9AB0)
                        )
                    }
                }
                Spacer(Modifier.height(16.dp))
            }

            // What the tablet is for, right now. Everything below only applies
            // when it is a screen, so the stream controls fold away when it
            // isn't.
            Row(
                verticalAlignment = Alignment.CenterVertically,
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("Graphics tablet", fontSize = 14.sp, color = Color(0xFFB0B0C0))
                    Text(
                        "Draw on the computer's own screen with the pen, " +
                            "instead of showing a second screen here",
                        fontSize = 11.sp,
                        color = Color(0xFF6A6A7E)
                    )
                }
                Spacer(Modifier.width(12.dp))
                Switch(
                    checked = penOnly,
                    onCheckedChange = onPenOnlyChange,
                    colors = SwitchDefaults.colors(checkedTrackColor = Accent)
                )
            }
            Spacer(Modifier.height(20.dp))

            // Which way round the tablet is held. Applies at once, in both
            // modes, and needs no Apply: it is the tablet's own business, the
            // host never sees it. Automatic uses the tilt sensor directly;
            // with it off, the two pinned directions appear.
            Row(
                verticalAlignment = Alignment.CenterVertically,
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("Rotate automatically", fontSize = 14.sp, color = Color(0xFFB0B0C0))
                    Text(
                        "Follow the tilt sensor between the two landscape directions",
                        fontSize = 11.sp,
                        color = Color(0xFF6A6A7E)
                    )
                }
                Spacer(Modifier.width(12.dp))
                Switch(
                    checked = orientation == Prefs.ORIENTATION_AUTO,
                    onCheckedChange = { auto ->
                        onOrientationChange(
                            if (auto) Prefs.ORIENTATION_AUTO else Prefs.ORIENTATION_CAMERA_DOWN
                        )
                    },
                    colors = SwitchDefaults.colors(checkedTrackColor = Accent)
                )
            }
            if (orientation != Prefs.ORIENTATION_AUTO) {
                Spacer(Modifier.height(8.dp))
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    listOf(
                        Prefs.ORIENTATION_CAMERA_UP to "Camera up",
                        Prefs.ORIENTATION_CAMERA_DOWN to "Camera down",
                    ).forEach { (value, label) ->
                        FilterChip(
                            selected = orientation == value,
                            onClick = { onOrientationChange(value) },
                            label = { Text(label) },
                            colors = FilterChipDefaults.filterChipColors(
                                selectedContainerColor = Accent,
                                selectedLabelColor = Color.White
                            )
                        )
                    }
                }
                Text(
                    "Camera down is the usual way to hold it for drawing.",
                    fontSize = 11.sp,
                    color = Color(0xFF6A6A7E)
                )
            }
            Spacer(Modifier.height(20.dp))

            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    modifier = Modifier
                        .fillMaxWidth()
                        .toggleable(
                            value = avoidCutout,
                            role = Role.Switch,
                            onValueChange = onAvoidCutoutChange
                        )
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("Avoid display cutout", fontSize = 14.sp, color = Color(0xFFB0B0C0))
                        Text(
                            "Keep the screen out of the notch or camera hole and size the " +
                                "virtual monitor to fit",
                            fontSize = 11.sp,
                            color = Color(0xFF6A6A7E)
                        )
                    }
                    Spacer(Modifier.width(12.dp))
                    Switch(
                        checked = avoidCutout,
                        onCheckedChange = null,
                        colors = SwitchDefaults.colors(checkedTrackColor = Accent)
                    )
                }
                Spacer(Modifier.height(20.dp))
            }

            if (!penOnly) {
            Text(
                "Bitrate: ${bitrateMbps.roundToInt()} Mbps",
                fontSize = 14.sp,
                color = Color(0xFFB0B0C0)
            )
            Slider(
                value = bitrateMbps,
                onValueChange = { bitrateMbps = it },
                valueRange = (Prefs.MIN_BITRATE_KBPS / 1000).toFloat()..
                        (Prefs.MAX_BITRATE_KBPS / 1000).toFloat(),
                steps = 10,
                colors = SliderDefaults.colors(thumbColor = Accent, activeTrackColor = Accent)
            )
            Text(
                "20 Mbps is plenty for text and UI. Going higher does not look sharper once " +
                    "the USB link is saturated — it only adds delay.",
                fontSize = 11.sp,
                color = Color(0xFF6A6A7E)
            )
            Spacer(Modifier.height(20.dp))

            Text("Frame rate", fontSize = 14.sp, color = Color(0xFFB0B0C0))
            Spacer(Modifier.height(8.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                // 120 is not offered: the generated EDID caps the virtual mode
                // at 90 Hz, so anything above would be duplicate frames.
                listOf(30, 60, 90).forEach { f ->
                    FilterChip(
                        selected = fpsChoice == f,
                        onClick = { fpsChoice = f },
                        label = { Text("$f fps") },
                        colors = FilterChipDefaults.filterChipColors(
                            selectedContainerColor = Accent,
                            selectedLabelColor = Color.White
                        )
                    )
                }
            }
            Spacer(Modifier.height(20.dp))
            }

            Row(
                verticalAlignment = Alignment.CenterVertically,
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("Show stats overlay", fontSize = 14.sp, color = Color(0xFFB0B0C0))
                    Text(
                        "FPS and bandwidth in the corner",
                        fontSize = 11.sp,
                        color = Color(0xFF6A6A7E)
                    )
                }
                Switch(
                    checked = showStats,
                    onCheckedChange = onShowStatsChange,
                    colors = SwitchDefaults.colors(checkedTrackColor = Accent)
                )
            }
            Spacer(Modifier.height(20.dp))

            // OLED care for graphics-tablet mode. Applies at once.
            Row(
                verticalAlignment = Alignment.CenterVertically,
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("Black screen in graphics tablet mode", fontSize = 14.sp, color = Color(0xFFB0B0C0))
                    Text(
                        "Nothing is streamed there, so the screen goes black a few seconds after " +
                            "it starts instead of showing the same text for hours",
                        fontSize = 11.sp,
                        color = Color(0xFF6A6A7E)
                    )
                }
                Spacer(Modifier.width(12.dp))
                Switch(
                    checked = blankPenOnly,
                    onCheckedChange = onBlankPenOnlyChange,
                    colors = SwitchDefaults.colors(checkedTrackColor = Accent)
                )
            }
            Spacer(Modifier.height(20.dp))

            // Fingers or pen only. Applies at once; the host never sees it.
            Row(
                verticalAlignment = Alignment.CenterVertically,
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("Touch input", fontSize = 14.sp, color = Color(0xFFB0B0C0))
                    Text(
                        "Off sends only the pen, which keeps a resting hand from doing anything",
                        fontSize = 11.sp,
                        color = Color(0xFF6A6A7E)
                    )
                }
                Spacer(Modifier.width(12.dp))
                Switch(
                    checked = touchEnabled,
                    onCheckedChange = onTouchEnabledChange,
                    colors = SwitchDefaults.colors(checkedTrackColor = Accent)
                )
            }
            Spacer(Modifier.height(20.dp))

            // Fingers as a laptop touchpad. Applies at once, like touch input.
            Row(
                verticalAlignment = Alignment.CenterVertically,
                modifier = Modifier.fillMaxWidth()
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text("Touchpad mode", fontSize = 14.sp, color = Color(0xFFB0B0C0))
                    Text(
                        "Fingers move the pointer like a laptop touchpad: tap to click, two fingers to scroll or right-click. The pen is unchanged. Turn on Graphics tablet as well to use the whole tablet as a touchpad with a dark screen",
                        fontSize = 11.sp,
                        color = Color(0xFF6A6A7E)
                    )
                }
                Spacer(Modifier.width(12.dp))
                Switch(
                    checked = touchpadMode,
                    onCheckedChange = onTouchpadModeChange,
                    enabled = touchEnabled,
                    colors = SwitchDefaults.colors(checkedTrackColor = Accent)
                )
            }
            if (touchpadMode) {
                Spacer(Modifier.height(8.dp))
                Text(
                    "Touchpad speed: $touchpadSpeed%",
                    fontSize = 14.sp,
                    color = Color(0xFFB0B0C0)
                )
                Slider(
                    value = touchpadSpeed.toFloat(),
                    onValueChange = { onTouchpadSpeedChange((it / 5f).roundToInt() * 5) },
                    valueRange = 25f..300f,
                    colors = SliderDefaults.colors(thumbColor = Accent, activeTrackColor = Accent)
                )
            }
            Spacer(Modifier.height(24.dp))

            if (!penOnly) {
                Button(
                    onClick = {
                        onApply((bitrateMbps * 1000).roundToInt(), fpsChoice)
                        onDismiss()
                    },
                    modifier = Modifier.fillMaxWidth(),
                    colors = ButtonDefaults.buttonColors(containerColor = Accent)
                ) {
                    Text("Apply", fontSize = 16.sp, modifier = Modifier.padding(vertical = 4.dp))
                }
                Spacer(Modifier.height(8.dp))
                Text(
                    "Applying restarts the stream for a moment.",
                    fontSize = 11.sp,
                    color = Color(0xFF6A6A7E),
                    textAlign = TextAlign.Center,
                    modifier = Modifier.fillMaxWidth()
                )
            }
            Spacer(Modifier.height(24.dp))
        }
    }
}
