package com.uscreen

import android.util.Log
import android.view.MotionEvent
import android.view.SurfaceView
import kotlin.math.atan2
import kotlin.math.cos
import kotlin.math.sin
import kotlinx.coroutines.*
import okhttp3.*
import org.json.JSONObject
import java.util.concurrent.TimeUnit

class TouchCapture {
    companion object {
        const val TAG = "UScreenTouch"
        const val WS_URL = "ws://127.0.0.1:8891"
        // MotionEvent.TOOL_TYPE_PALM is @hide, so it has to be spelled out;
        // it is 5 in AOSP (0 unknown, 1 finger, 2 stylus, 3 mouse, 4 eraser,
        // 5 palm). It was 6 here until 1.2.5, so no palm was ever filtered.
        private const val TOOL_TYPE_PALM = 5
        const val RECONNECT_DELAY_MS = 2000L
    }

    private var webSocket: WebSocket? = null
    @Volatile private var isConnected = false
    private var reconnectJob: Job? = null
    private var surfaceView: SurfaceView? = null

    /** Set from the host's greeting: it is using us as a graphics tablet for
     *  its own screen, so no video will arrive and none should be waited for. */
    @Volatile var isPenOnly = false
        private set
    var onModeKnown: ((penOnly: Boolean) -> Unit)? = null
    var onCodecKnown: ((codec: String) -> Unit)? = null
    /** The computer's fps and bitrate, on connect and whenever they change there. */
    var onSettingsKnown: ((fps: Int, bitrateKbps: Int) -> Unit)? = null

    /// Session token from the host, delivered as an intent extra when the
    /// daemon launches us over adb. Must be the first thing sent on the
    /// socket; without it the host closes the connection unanswered.
    @Volatile var token: String? = null

    /** Only unsent settings; guarded by this instance's monitor. */
    private var pendingConfig: JSONObject? = null
    @Volatile private var pendingMode: JSONObject? = null

    /** Tablet's native landscape resolution, reported to the host on connect
     *  so the virtual display can match it automatically. */
    @Volatile private var nativeWidth = 0
    @Volatile private var nativeHeight = 0

    /** Physical panel size in millimetres, so the host can build an EDID that
     *  reports the true DPI and the desktop comes up at a sane scale. */
    @Volatile private var nativeWidthMm = 0
    @Volatile private var nativeHeightMm = 0

    fun setNativeResolution(width: Int, height: Int, widthMm: Int = 0, heightMm: Int = 0) {
        synchronized(this) {
            if (nativeWidth == width && nativeHeight == height &&
                nativeWidthMm == widthMm && nativeHeightMm == heightMm) {
                return
            }
            nativeWidth = width
            nativeHeight = height
            nativeWidthMm = widthMm
            nativeHeightMm = heightMm
            val ws = webSocket
            if (isConnected && ws != null && nativeWidth > 0 && nativeHeight > 0) {
                sendResolution(ws)
            }
        }
    }

    private fun sendResolution(ws: WebSocket) {
        if (nativeWidth <= 0 || nativeHeight <= 0) return
        val res = JSONObject().apply {
            put("type", "resolution")
            put("width", nativeWidth)
            put("height", nativeHeight)
            if (nativeWidthMm > 0 && nativeHeightMm > 0) {
                put("width_mm", nativeWidthMm)
                put("height_mm", nativeHeightMm)
            }
        }
        ws.send(res.toString())
        Log.i(TAG, "Reported native resolution: ${nativeWidth}x${nativeHeight} " +
                "(${nativeWidthMm}x${nativeHeightMm} mm)")
    }

    private val client = OkHttpClient.Builder()
        .readTimeout(0, TimeUnit.SECONDS)
        .connectTimeout(5, TimeUnit.SECONDS)
        .build()

    private val scope = CoroutineScope(Dispatchers.IO + SupervisorJob())

    private val wsListener = object : WebSocketListener() {
        override fun onOpen(webSocket: WebSocket, response: Response) {
            synchronized(this@TouchCapture) {
                isConnected = true
                Log.i(TAG, "Connected")
                // Authenticate before anything else. If we have no token yet the
                // host will drop us and relaunch the app with one, and the
                // reconnect logic takes it from there.
                token?.let { t ->
                    webSocket.send(JSONObject().apply {
                        put("type", "auth")
                        put("token", t)
                    }.toString())
                } ?: Log.w(TAG, "No session token yet — the host will send one")
                sendResolution(webSocket)
                sendPendingConfig(webSocket)
                pendingMode?.let {
                    webSocket.send(it.toString())
                    pendingMode = null
                }
            }
        }

        override fun onMessage(webSocket: WebSocket, text: String) {
            // The host greets with its mode; everything else it might say is
            // ignored, this channel is otherwise ours to talk on.
            try {
                val o = JSONObject(text)
                if (o.has("codec")) {
                    onCodecKnown?.invoke(o.getString("codec"))
                }
                if (o.has("fps") && o.has("bitrate_kbps")) {
                    onSettingsKnown?.invoke(o.getInt("fps"), o.getInt("bitrate_kbps"))
                }
                if (o.has("pen_only")) {
                    val pen = o.getBoolean("pen_only")
                    if (pen != isPenOnly) {
                        isPenOnly = pen
                        Log.i(TAG, "Host mode: ${if (pen) "pen-only" else "display"}")
                    }
                    onModeKnown?.invoke(pen)
                }
            } catch (_: Exception) {}
        }

        override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
            webSocket.close(1000, null)
        }

        override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
            isConnected = false
            scheduleReconnect()
        }

        override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
            isConnected = false
            Log.w(TAG, "Connection failed: ${t.message}")
            scheduleReconnect()
        }
    }

    // The surface only forwards touches to the host; there is no click to perform.
    @android.annotation.SuppressLint("ClickableViewAccessibility")
    fun setSurfaceView(sv: SurfaceView) {
        surfaceView = sv

        sv.setOnTouchListener { view, event ->
            handleMotionEvent(event, view.width, view.height)
            true
        }

        // S-Pen hover: pen near screen moves cursor without clicking.
        // Without this, the first touch always snaps the cursor to the pen
        // position and fires a click simultaneously (jarring).
        sv.setOnHoverListener { view, event ->
            if (!isConnected) return@setOnHoverListener false
            val vw = view.width.coerceAtLeast(1).toFloat()
            val vh = view.height.coerceAtLeast(1).toFloat()
            when (event.actionMasked) {
                MotionEvent.ACTION_HOVER_ENTER,
                MotionEvent.ACTION_HOVER_MOVE -> {
                    if (isPenLike(event, 0)) {
                        notePenActivity(vw, vh)
                        sendPenEvent(event, 0, 3, vw, vh)
                    }
                }
                MotionEvent.ACTION_HOVER_EXIT -> {
                    if (isPenLike(event, 0)) sendPenProximityExit()
                }
            }
            true
        }
    }

    fun connect() {
        penButtonDown = false
        // Idempotent: a second connect() must not leave the first socket
        // alive with its listener still flipping isConnected. onStart and a
        // token delivered through onNewIntent can both call this.
        if (isConnected) return
        // A reconnect already scheduled by onClosed would open a second
        // socket next to this one; this call supersedes it.
        reconnectJob?.cancel()
        webSocket?.cancel()
        webSocket = null
        connectWebSocket()
    }

    private fun connectWebSocket() {
        webSocket?.cancel()
        val request = Request.Builder()
            .url(WS_URL)
            .build()
        webSocket = client.newWebSocket(request, wsListener)
    }

    private fun scheduleReconnect() {
        reconnectJob?.cancel()
        reconnectJob = scope.launch {
            delay(RECONNECT_DELAY_MS)
            if (!isConnected) {
                connectWebSocket()
            }
        }
    }

    /**
     * Forward stylus hover so the host's cursor follows the pen before it
     * touches down. Returns true only for pen hover, so nothing else the
     * activity might want to do with generic motion events is disturbed.
     */
    fun handleHoverEvent(
        event: MotionEvent,
        width: Int,
        height: Int,
        offsetX: Float = 0f,
        offsetY: Float = 0f,
    ): Boolean {
        if (!isConnected) return false
        val vw = width.coerceAtLeast(1).toFloat()
        val vh = height.coerceAtLeast(1).toFloat()
        return when (event.actionMasked) {
            MotionEvent.ACTION_HOVER_ENTER,
            MotionEvent.ACTION_HOVER_MOVE -> {
                if (!isPenLike(event, 0)) return false
                sendPenEvent(event, 0, 3, vw, vh, offsetX, offsetY)
                true
            }
            MotionEvent.ACTION_HOVER_EXIT -> {
                if (!isPenLike(event, 0)) return false
                sendPenProximityExit()
                true
            }
            MotionEvent.ACTION_BUTTON_PRESS,
            MotionEvent.ACTION_BUTTON_RELEASE -> {
                if (!isPenLike(event, 0)) return false
                syncPenButton(event)
                true
            }
            else -> false
        }
    }

    fun handleMotionEvent(event: MotionEvent, width: Int, height: Int): Boolean {
        if (!isConnected) return false

        val vw = width.coerceAtLeast(1).toFloat()
        val vh = height.coerceAtLeast(1).toFloat()

        val pointerCount = event.pointerCount
        val actionIndex = event.actionIndex
        val maskedAction = event.actionMasked

        when (maskedAction) {
            MotionEvent.ACTION_DOWN,
            MotionEvent.ACTION_POINTER_DOWN -> {
                // Drop palm contacts — Samsung sends TOOL_TYPE_PALM for
                // unintentional palm-rest touches; forwarding them causes
                // phantom scrolling on the Linux side.
                if (isPalm(event, actionIndex)) {
                    return true
                }
                if (isPenLike(event, actionIndex)) {
                    notePenActivity(vw, vh)
                    sendPenEvent(event, actionIndex, 0, vw, vh)
                } else {
                    if (penIsActive() || !touchEnabled) return true
                    if (touchpadMode) {
                        pad.down(event.getPointerId(actionIndex),
                            event.getX(actionIndex), event.getY(actionIndex), event.eventTime)
                        return true
                    }
                    val slot = slotOf(event, actionIndex)
                    downSlots.add(slot)
                    sendTouch(event.getX(actionIndex) / vw,
                        event.getY(actionIndex) / vh,
                        event.getPressure(actionIndex).toDouble(),
                        0, slot)
                }
            }

            MotionEvent.ACTION_MOVE -> {
                for (i in 0 until pointerCount) {
                    if (isPalm(event, i)) {
                        // A finger that Android reclassifies as a palm mid-
                        // gesture never gets an UP we would forward, so lift
                        // it now or the Linux side keeps that slot pressed.
                        val slot = slotOf(event, i)
                        if (downSlots.remove(slot)) {
                            sendTouch(event.getX(i) / vw, event.getY(i) / vh, 0.0, 1, slot)
                        }
                        continue
                    }
                    if (isPenLike(event, i)) {
                        notePenActivity(vw, vh)
                        // Android batches several samples between frames.
                        // Forward the historical points too, otherwise fast
                        // pen strokes look jagged in GIMP.
                        val hist = event.historySize
                        for (h in 0 until hist) {
                            val hx = event.getHistoricalX(i, h) / vw
                            val hy = event.getHistoricalY(i, h) / vh
                            val hp = event.getHistoricalPressure(i, h).toDouble()
                            val (htx, hty) = decomposeTilt(
                                getHistoricalAxis(event, MotionEvent.AXIS_TILT, i, h),
                                getHistoricalAxis(event, MotionEvent.AXIS_ORIENTATION, i, h))
                            emitPen(hx.toDouble(), hy.toDouble(), hp, htx, hty,
                                isEraser(event, i), 2)
                        }
                        sendPenEvent(event, i, 2, vw, vh)
                    } else {
                        if (penIsActive() || !touchEnabled) continue
                        if (touchpadMode) {
                            pad.move(event.getPointerId(i), event.getX(i), event.getY(i))
                            continue
                        }
                        sendTouch(event.getX(i) / vw,
                            event.getY(i) / vh,
                            event.getPressure(i).toDouble(),
                            2, slotOf(event, i))
                    }
                }
            }

            // S-Pen side button. Fired as a discrete event while hovering or
            // drawing; forwarded as the stylus button (right-click in GIMP).
            MotionEvent.ACTION_BUTTON_PRESS -> {
                if (isPenLike(event, event.actionIndex)) syncPenButton(event)
            }
            MotionEvent.ACTION_BUTTON_RELEASE -> {
                if (isPenLike(event, event.actionIndex)) syncPenButton(event)
            }

            MotionEvent.ACTION_UP,
            MotionEvent.ACTION_POINTER_UP -> {
                if (isPenLike(event, actionIndex)) {
                    notePenActivity(vw, vh)
                    sendPenEvent(event, actionIndex, 1, vw, vh)
                } else {
                    if (touchpadMode) {
                        pad.up(event.getPointerId(actionIndex), event.eventTime)
                        return true
                    }
                    // Not filtered on palm: whatever the contact is called
                    // now, if we sent its DOWN we owe the host its UP.
                    val slot = slotOf(event, actionIndex)
                    if (downSlots.remove(slot)) {
                        sendTouch(event.getX(actionIndex) / vw,
                            event.getY(actionIndex) / vh,
                            0.0, 1, slot)
                    }
                }
            }

            MotionEvent.ACTION_CANCEL -> {
                if (touchpadMode) {
                    pad.cancel()
                    return true
                }
                for (i in 0 until pointerCount) {
                    if (isPalm(event, i)) continue
                    if (isPenLike(event, i)) {
                        notePenActivity(vw, vh)
                        sendPenEvent(event, i, 1, vw, vh)
                    } else {
                        val slot = slotOf(event, i)
                        if (downSlots.remove(slot)) {
                            sendTouch(event.getX(i) / vw,
                                event.getY(i) / vh,
                                0.0, 1, slot)
                        }
                    }
                }
            }
        }
        return true
    }

    /**
     * Multitouch slot for a pointer, derived from its stable pointer *id*.
     *
     * The pointer *index* must not be used here: Android repacks indices
     * whenever a finger lifts, so with two fingers down, lifting the first
     * renumbers the second from index 1 to index 0. The host would then see
     * slot 1 released while slot 0 keeps moving under a different finger, and
     * pinch and two-finger scroll come apart. The pointer id stays with the
     * finger for the whole gesture.
     *
     * Clamped to the 10 slots the uinput touchscreen declares.
     */
    private fun slotOf(event: MotionEvent, index: Int): Int {
        return try {
            event.getPointerId(index).coerceIn(0, 9)
        } catch (_: Exception) {
            index.coerceIn(0, 9)
        }
    }

    /** Stylus or its eraser end — both drive the pen/tablet device. */
    private fun isPenLike(event: MotionEvent, index: Int): Boolean {
        return try {
            val t = event.getToolType(index)
            t == MotionEvent.TOOL_TYPE_STYLUS || t == MotionEvent.TOOL_TYPE_ERASER
        } catch (_: Exception) {
            false
        }
    }

    private fun isEraser(event: MotionEvent, index: Int): Boolean {
        return try {
            event.getToolType(index) == MotionEvent.TOOL_TYPE_ERASER
        } catch (_: Exception) {
            false
        }
    }

    private fun getAxis(event: MotionEvent, axis: Int, index: Int): Double {
        return try {
            event.getAxisValue(axis, index).toDouble()
        } catch (_: Exception) {
            0.0
        }
    }

    private fun getHistoricalAxis(event: MotionEvent, axis: Int, index: Int, hist: Int): Double {
        return try {
            event.getHistoricalAxisValue(axis, index, hist).toDouble()
        } catch (_: Exception) {
            0.0
        }
    }

    /**
     * Decompose Android's stylus tilt into X/Y tilt angles, **in degrees**.
     *
     * Android exposes AXIS_TILT as the angle from the screen normal (0 =
     * perpendicular, π/2 = flat) and AXIS_ORIENTATION as the azimuth of the
     * tilt around that normal (0..2π). A Wacom-style ABS_TILT_X/Y device wants
     * the signed X and Y tilt *angles*, which are the arctangents of the tilt
     * vector's components projected onto the surface — not the components
     * themselves.
     *
     * The previous version returned the raw projections `sin(tilt)·cos(orient)`
     * (a dimensionless value in [-1,1]) and the host multiplied them by
     * 180/π as if they were radians. A pen laid flat at 90° came out as 57°,
     * and everything in between was wrong non-linearly.
     */
    private fun decomposeTilt(tiltRad: Double, orientationRad: Double): Pair<Double, Double> {
        val sinTilt = sin(tiltRad)
        val cosTilt = cos(tiltRad)
        // Android's AXIS_ORIENTATION is measured clockwise from the top of the
        // screen: 0 points up, +pi/2 points right. So the direction the pen
        // leans, in screen coordinates with y downwards, is
        // (sin(orientation), -cos(orientation)).
        //
        // libinput wants tilt_x positive towards the right edge and tilt_y
        // positive towards the user, which is the bottom edge — hence the
        // minus on the y component. These two were the other way round until
        // 1.2.2, so a pen leaning right reported as leaning down; reported by
        // a Lenovo Tab Pen Plus user in issue #11.
        val tx = atan2(sinTilt * sin(orientationRad), cosTilt)
        val ty = atan2(-sinTilt * cos(orientationRad), cosTilt)
        return Math.toDegrees(tx) to Math.toDegrees(ty)
    }

    private fun sendPenEvent(event: MotionEvent, index: Int, action: Int,
                              vw: Float, vh: Float,
                              offsetX: Float = 0f, offsetY: Float = 0f) {
        val x = ((event.getX(index) - offsetX) / vw).coerceIn(0f, 1f)
        val y = ((event.getY(index) - offsetY) / vh).coerceIn(0f, 1f)
        val pressure = event.getPressure(index).toDouble()
        val (tiltX, tiltY) = decomposeTilt(
            getAxis(event, MotionEvent.AXIS_TILT, index),
            getAxis(event, MotionEvent.AXIS_ORIENTATION, index))
        emitPen(x.toDouble(), y.toDouble(), pressure, tiltX, tiltY,
            isEraser(event, index), action)
        syncPenButton(event)
    }

    /** The S Pen side button as the host last heard it. */
    private var penButtonDown = false

    /**
     * Send the side button whenever its state differs from what the host
     * knows, read from the event's own button state. Android reports a press
     * as a separate ACTION_BUTTON_PRESS only some of the time, and never
     * through the touch listener while the pen hovers — which is when the
     * button is used to pan or right-click — so waiting for that action left
     * the button dead for anyone who presses it before touching down
     * (#23, #25).
     */
    private fun syncPenButton(event: MotionEvent) {
        // Some Samsung builds report the S Pen button as a secondary mouse
        // button instead of the stylus one.
        val down = (event.buttonState and
            (MotionEvent.BUTTON_STYLUS_PRIMARY or MotionEvent.BUTTON_SECONDARY)) != 0
        if (down != penButtonDown) {
            penButtonDown = down
            sendPenButton(down)
        }
    }

    private fun emitPen(x: Double, y: Double, pressure: Double,
                        tiltX: Double, tiltY: Double, eraser: Boolean, action: Int) {
        val msg = JSONObject().apply {
            put("type", "pen")
            put("x", x)
            put("y", y)
            put("pressure", pressure.coerceIn(0.0, 1.0))
            put("tilt_x", tiltX)
            put("tilt_y", tiltY)
            put("eraser", eraser)
            put("action", action)
        }
        webSocket?.send(msg.toString())
    }

    private fun sendPenButton(down: Boolean) {
        val msg = JSONObject().apply {
            put("type", "pen")
            put("x", 0.0)
            put("y", 0.0)
            put("pressure", 0.0)
            put("tilt_x", 0.0)
            put("tilt_y", 0.0)
            put("eraser", false)
            // 5 = stylus button down, 6 = stylus button up
            put("action", if (down) 5 else 6)
        }
        webSocket?.send(msg.toString())
    }

    private fun sendPenProximityExit() {
        // A button still held when the pen leaves would stay pressed on the
        // host until the next press.
        if (penButtonDown) {
            penButtonDown = false
            sendPenButton(false)
        }
        val msg = JSONObject().apply {
            put("type", "pen")
            put("x", 0.0)
            put("y", 0.0)
            put("pressure", 0.0)
            put("tilt_x", 0.0)
            put("tilt_y", 0.0)
            put("eraser", false)
            put("action", 4) // HOVER_EXIT / pen left proximity
        }
        webSocket?.send(msg.toString())
    }

    private fun sendTouch(x: Float, y: Float, pressure: Double,
                          action: Int, slot: Int) {
        val msg = JSONObject().apply {
            put("type", "touch")
            put("x", x.toDouble())
            put("y", y.toDouble())
            put("pressure", pressure.coerceIn(0.0, 1.0))
            put("action", action)
            put("slot", slot)
        }
        webSocket?.send(msg.toString())
    }

    /**
     * Push encoder settings to the host. The host live-restarts ffmpeg with
     * the new parameters and persists them in its config file. Offline or
     * rejected changes wait for a connection; accepted sends are not replayed.
     */
    @Synchronized
    fun sendConfig(bitrateKbps: Int, fps: Int) {
        val msg = JSONObject().apply {
            put("type", "config")
            put("bitrate", bitrateKbps)
            put("fps", fps)
        }
        pendingConfig = msg
        if (isConnected) {
            webSocket?.let { sendPendingConfig(it) }
        }
    }

    @Synchronized
    private fun sendPendingConfig(socket: WebSocket) {
        val msg = pendingConfig ?: return
        if (socket.send(msg.toString())) {
            pendingConfig = null
            Log.i(TAG, "Sent config: $msg")
        }
    }

    fun sendMarkPause(id: Long): Boolean {
        if (!isConnected) return false
        return webSocket?.send(JSONObject().put("type", "mark_pause").put("id", id).toString()) == true
    }

    /**
     * Tell the host that frame [seq] is on screen. The host started the clock
     * when it emitted that frame, so the round trip it computes is the time
     * to receive this acknowledgement without either side needing a shared time base.
     */
    fun sendRendered(seq: Int, decodeUs: Int) {
        if (!isConnected) return
        val msg = JSONObject().apply {
            put("type", "rendered")
            // Sent unsigned: the host's counter is a u32 and Kotlin's Int is
            // signed, so it wraps negative after ~2^31 frames (~1 year at
            // 60 fps, but free to get right).
            put("seq", seq.toLong() and 0xFFFFFFFFL)
            // Legacy field: time spent on the tablet through callback delivery.
            if (decodeUs >= 0) put("decode_us", decodeUs)
        }
        webSocket?.send(msg.toString())
    }

    /**
     * Ask the host to switch between being a second screen and being a
     * graphics tablet. The host applies it and answers with its new mode, so
     * the UI follows [onModeKnown] rather than assuming this succeeded.
     */
    fun sendMode(penOnly: Boolean) {
        val msg = JSONObject().apply {
            put("type", "mode")
            put("pen_only", penOnly)
        }
        if (isConnected) {
            webSocket?.send(msg.toString())
            Log.i(TAG, "Requested mode: ${if (penOnly) "pen-only" else "display"}")
        } else {
            // Held rather than replayed forever: the host is the source of
            // truth for the mode, and re-asserting a stale choice on every
            // reconnect would fight whatever it was set to in the meantime.
            pendingMode = msg
        }
    }

    /**
     * MotionEvent.TOOL_TYPE_PALM exists from API 29. The value is stable
     * (6) and older devices simply never report it, so comparing against the
     * number is correct everywhere; the annotation only tells lint that the
     * comparison is deliberate.
     */
    @android.annotation.SuppressLint("WrongConstant")
    /** Slots whose DOWN went to the host and whose UP therefore must too. */
    private val downSlots = HashSet<Int>()

    /**
     * When the pen was last seen, hovering or drawing.
     *
     * Filtering on TOOL_TYPE_PALM alone is not enough: a hand resting on the
     * glass while drawing arrives as an ordinary finger on this tablet, and
     * the desktop happily scrolled and clicked with it. While the pen is in
     * play the fingers are the hand holding it, so they are dropped — which
     * is what every drawing tablet does.
     */
    @Volatile private var lastPenNanos = 0L
    private val PEN_OWNS_SCREEN_NS = 500_000_000L

    private fun penIsActive(): Boolean =
        lastPenNanos != 0L && System.nanoTime() - lastPenNanos < PEN_OWNS_SCREEN_NS

    /** The pen took over: anything a finger left pressed has to be lifted. */
    private fun notePenActivity(vw: Float, vh: Float) {
        lastPenNanos = System.nanoTime()
        liftTouches()
    }

    /**
     * Touchpad mode: fingers move the computer's pointer like a laptop
     * touchpad instead of touching the screen where they land. The pen is
     * not affected.
     */
    @Volatile var touchpadMode = false
        private set

    private val pad = TouchpadGestures(object : TouchpadGestures.Output {
        override fun move(dx: Float, dy: Float) = sendRel("rel", dx, dy)
        override fun scroll(dx: Float, dy: Float) = sendRel("scroll", dx, dy)
        override fun button(button: Int, down: Boolean) {
            webSocket?.send(JSONObject().apply {
                put("type", "button")
                put("button", button)
                put("down", down)
            }.toString())
        }
    })

    /** Pointer speed in percent of the default; 100 keeps the original feel. */
    fun setTouchpadSpeed(percent: Int) {
        pad.gain = TouchpadGestures.DEFAULT_GAIN * percent.coerceIn(25, 300) / 100f
    }

    fun setTouchpadMode(on: Boolean) {
        if (touchpadMode == on) return
        touchpadMode = on
        // Whatever the old mode left pressed has to be let go of.
        liftTouches()
        pad.cancel()
    }

    private fun sendRel(type: String, dx: Float, dy: Float) {
        webSocket?.send(JSONObject().apply {
            put("type", type)
            put("dx", dx.toDouble())
            put("dy", dy.toDouble())
        }.toString())
    }

    /** Release every finger the host still thinks is pressed. */
    private fun liftTouches() {
        if (downSlots.isNotEmpty()) {
            for (slot in downSlots.toList()) sendTouch(0f, 0f, 0.0, 1, slot)
            downSlots.clear()
        }
    }

    /**
     * Fingers are only sent while this is on; the pen always is. Turning it
     * off lifts whatever was pressed so nothing stays stuck on the host.
     */
    @Volatile var touchEnabled = true
        private set

    fun setTouchEnabled(on: Boolean) {
        touchEnabled = on
        if (!on) liftTouches()
    }

    // Lint only knows the public tool types; PALM is hidden but real.
    @Suppress("WrongConstant")
    private fun isPalm(event: MotionEvent, index: Int): Boolean =
        event.getToolType(index) == TOOL_TYPE_PALM

    fun isControlConnected(): Boolean = isConnected

    fun disconnect() {
        reconnectJob?.cancel()
        webSocket?.close(1000, "Client closing")
        webSocket = null
        isConnected = false
    }
}
