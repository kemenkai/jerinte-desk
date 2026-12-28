package com.carriez.flutter_hbb

import android.accessibilityservice.AccessibilityService
import android.app.Activity
import android.content.Intent
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.accessibility.AccessibilityEvent
import androidx.annotation.RequiresApi
import io.flutter.embedding.android.FlutterActivity
import io.flutter.plugin.common.BinaryMessenger
import io.flutter.plugin.common.MethodChannel

/**
 * Takes over a mouse and keyboard attached to this device while a remote session asks for it.
 *
 * The mouse goes through Android's pointer capture: the local pointer disappears and the mouse
 * reports how far it moved, with no screen edge to stop at. Keys the system would act on itself
 * (Alt+Tab, the Meta key) reach the session through [KeyCaptureService], if the user enabled it.
 */
class InputCapture(private val activity: Activity, messenger: BinaryMessenger) {
    private val channel = MethodChannel(messenger, CHANNEL)
    private var wanted = false
    private var captured = false
    private val handler = Handler(Looper.getMainLooper())
    private val captureTimeout = Runnable { checkCapture() }

    /** Keys whose down came through [KeyCaptureService]; their up must come the same way. */
    private val heldKeys = LinkedHashMap<Int, KeyEvent>()

    init {
        channel.setMethodCallHandler { call, result ->
            when (call.method) {
                "set_enabled" -> result.success(setEnabled(call.arguments == true))
                "key_service_enabled" -> result.success(KeyCaptureService.connected)
                else -> result.notImplemented()
            }
        }
        current = this
    }

    fun dispose() {
        setEnabled(false)
        channel.setMethodCallHandler(null)
        if (current === this) current = null
    }

    /** The request is accepted here. Android confirms capture separately. */
    private fun setEnabled(on: Boolean): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return false
        handler.removeCallbacks(captureTimeout)
        val view = flutterView()
        if (on && view != null) {
            wanted = true
            if (activity.hasWindowFocus()) capture(view)
            return true
        }
        wanted = false
        captured = false
        releaseHeldKeys()
        view?.setOnCapturedPointerListener(null)
        view?.releasePointerCapture()
        return !on
    }

    private fun failCapture() {
        setEnabled(false)
        channel.invokeMethod("on_capture_failed", null)
    }

    private fun checkCapture() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O ||
            !wanted || captured || !activity.hasWindowFocus()) return
        // A quick off/on can leave the same window captured without a fresh callback.
        if (flutterView()?.hasPointerCapture() == true) {
            onPointerCaptureChanged(true)
        } else {
            failCapture()
        }
    }

    /** Android drops the capture with the window's focus, so it is asked for again on return. */
    fun onWindowFocusChanged(hasFocus: Boolean) {
        if (!wanted || Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        if (hasFocus) {
            if (!setEnabled(true)) failCapture()
        } else {
            handler.removeCallbacks(captureTimeout)
            captured = false
            releaseHeldKeys()
            channel.invokeMethod("on_captured", false)
        }
    }

    @RequiresApi(Build.VERSION_CODES.O)
    fun onPointerCaptureChanged(hasCapture: Boolean) {
        if (!wanted || !activity.hasWindowFocus()) {
            if (hasCapture) flutterView()?.releasePointerCapture()
            return
        }
        handler.removeCallbacks(captureTimeout)
        captured = hasCapture
        if (!hasCapture) {
            releaseHeldKeys()
            // Android can report capture loss before window focus loss, or before a new grant.
            handler.postDelayed(captureTimeout, CAPTURE_TIMEOUT_MS)
        }
        channel.invokeMethod("on_captured", hasCapture)
    }

    /**
     * Android also reports a mouse's side buttons as Back and Forward keys. While captured, the
     * button itself is sent, and the key would leave the session.
     */
    fun isMouseButtonKey(event: KeyEvent): Boolean =
        captured &&
            (event.keyCode == KeyEvent.KEYCODE_BACK || event.keyCode == KeyEvent.KEYCODE_FORWARD) &&
            (event.isFromSource(InputDevice.SOURCE_MOUSE) ||
                event.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE))

    @RequiresApi(Build.VERSION_CODES.O)
    private fun capture(view: View) {
        view.setOnCapturedPointerListener { _, event -> onCapturedPointer(event) }
        // Captured events go to the focused view only.
        view.requestFocus()
        if (captured) {
            // Dart may have switched sessions while keeping capture on this window.
            channel.invokeMethod("on_captured", true)
        } else {
            view.requestPointerCapture()
            // Unfocused or ineligible displays can silently ignore the request.
            handler.postDelayed(captureTimeout, CAPTURE_TIMEOUT_MS)
        }
    }

    private fun flutterView(): View? = activity.findViewById(FlutterActivity.FLUTTER_VIEW_ID)

    private fun onCapturedPointer(event: MotionEvent): Boolean {
        if (!captured) return false
        var dx = 0f
        var dy = 0f
        if (event.isFromSource(InputDevice.SOURCE_TOUCHPAD)) {
            // Positions are absolute here. With more fingers down it is a gesture, not a move.
            if (event.actionMasked == MotionEvent.ACTION_MOVE && event.pointerCount == 1) {
                for (i in 0 until event.historySize) {
                    dx += event.getHistoricalAxisValue(MotionEvent.AXIS_RELATIVE_X, i)
                    dy += event.getHistoricalAxisValue(MotionEvent.AXIS_RELATIVE_Y, i)
                }
                dx += event.getAxisValue(MotionEvent.AXIS_RELATIVE_X)
                dy += event.getAxisValue(MotionEvent.AXIS_RELATIVE_Y)
            }
        } else if (event.actionMasked == MotionEvent.ACTION_MOVE) {
            // A mouse's x and y are the distance moved; samples between two frames are batched.
            for (i in 0 until event.historySize) {
                dx += event.getHistoricalX(i)
                dy += event.getHistoricalY(i)
            }
            dx += event.x
            dy += event.y
        }
        val scroll = event.actionMasked == MotionEvent.ACTION_SCROLL
        channel.invokeMethod(
            "on_mouse",
            listOf(
                dx.toDouble(),
                dy.toDouble(),
                event.buttonState,
                if (scroll) event.getAxisValue(MotionEvent.AXIS_HSCROLL).toDouble() else 0.0,
                if (scroll) event.getAxisValue(MotionEvent.AXIS_VSCROLL).toDouble() else 0.0
            )
        )
        return true
    }

    /** True when the key was taken from the system and given to the session. */
    private fun onSystemKey(event: KeyEvent): Boolean {
        val held = heldKeys.containsKey(event.keyCode)
        if (event.action == KeyEvent.ACTION_UP) {
            // The up of a key pressed before the capture belongs to whoever got its down.
            if (!held) return false
            heldKeys.remove(event.keyCode)
        } else {
            if (!captured || !activity.hasWindowFocus() || event.keyCode in LOCAL_KEYS) return false
            // A repeat of a key pressed before the capture stays with that press.
            if (!held && event.repeatCount > 0) return false
            heldKeys[event.keyCode] = KeyEvent(event)
        }
        activity.dispatchKeyEvent(KeyEvent(event))
        return true
    }

    private fun releaseHeldKeys() {
        val keys = heldKeys.values.toList()
        heldKeys.clear()
        for (down in keys) {
            activity.dispatchKeyEvent(upWithoutModifiers(down, SystemClock.uptimeMillis()))
        }
    }

    companion object {
        private const val CHANNEL = "jerinte/input_capture"
        private const val CAPTURE_TIMEOUT_MS = 1000L

        private const val LOCKS =
            KeyEvent.META_CAPS_LOCK_ON or KeyEvent.META_NUM_LOCK_ON or KeyEvent.META_SCROLL_LOCK_ON

        /** Keys that stay with this device: the user must always be able to leave. */
        private val LOCAL_KEYS = setOf(
            KeyEvent.KEYCODE_HOME,
            KeyEvent.KEYCODE_BACK,
            KeyEvent.KEYCODE_POWER,
            KeyEvent.KEYCODE_SLEEP,
            KeyEvent.KEYCODE_WAKEUP,
            KeyEvent.KEYCODE_VOLUME_UP,
            KeyEvent.KEYCODE_VOLUME_DOWN,
            KeyEvent.KEYCODE_VOLUME_MUTE,
            KeyEvent.KEYCODE_BRIGHTNESS_UP,
            KeyEvent.KEYCODE_BRIGHTNESS_DOWN
        )

        private var current: InputCapture? = null

        fun onSystemKey(event: KeyEvent): Boolean = current?.onSystemKey(event) ?: false

        /**
         * The up of [event]'s key, made because the window loses the keyboard with the key held.
         * Such an up has the modifiers of the down, a modifier's own among them, and Flutter would
         * press that one again. Without the locks it would toggle them.
         */
        fun upWithoutModifiers(event: KeyEvent, eventTime: Long) = KeyEvent(
            event.downTime, eventTime, KeyEvent.ACTION_UP, event.keyCode, 0,
            event.metaState and LOCKS, event.deviceId, event.scanCode, event.flags, event.source
        )
    }
}

/**
 * Sees hardware keys before the system does. Separate from [InputService] on purpose: that one
 * lets other devices control this one, which taking over a local keyboard must not require.
 * It reads no window content and passes on every key unless a session has captured the input.
 */
class KeyCaptureService : AccessibilityService() {
    override fun onKeyEvent(event: KeyEvent): Boolean = InputCapture.onSystemKey(event)

    override fun onAccessibilityEvent(event: AccessibilityEvent) {}

    override fun onInterrupt() {}

    override fun onServiceConnected() {
        connected = true
    }

    override fun onUnbind(intent: Intent?): Boolean {
        connected = false
        return super.onUnbind(intent)
    }

    companion object {
        /** Whether the user has the service turned on. */
        @Volatile
        var connected = false
            private set
    }
}
