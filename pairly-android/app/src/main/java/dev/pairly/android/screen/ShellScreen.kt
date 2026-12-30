package dev.pairly.android.screen

import android.Manifest
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.hardware.display.DisplayManager
import android.os.Build
import android.provider.Settings
import android.util.Base64
import android.util.Log
import android.view.Display
import android.view.KeyEvent
import android.view.MotionEvent
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import dev.pairly.android.Notifications
import dev.pairly.android.Pairly
import dev.pairly.android.R
import dev.pairly.android.device.PairlyAccessibility
import dev.pairly.android.helper.HelperProtocol
import dev.pairly.android.helper.VideoSize
import dev.pairly.core.ffi.ScreenInputData
import dev.pairly.core.ffi.ScreenKeyData
import dev.pairly.core.ffi.TouchActionData
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.nio.ByteBuffer
import java.security.KeyFactory
import java.security.SecureRandom
import java.security.Signature
import java.security.spec.X509EncodedKeySpec

/**
 * Sharing the screen through the screen helper ([dev.pairly.android.helper.Helper]) when it
 * runs: no "Start recording?" prompt, and real touches and keys instead of the accessibility
 * service's gestures. Without the helper, [PhoneScreen] asks as before.
 *
 * Pairly's own notification shows while the screen is shared (Android shows its recording
 * indicator only for the prompted kind), with Stop.
 */
object ShellScreen {
    /** The PC the screen is shared with through the helper, while sharing. */
    @Volatile
    var device: String? = null
        private set

    @Volatile
    private var wire: HelperProtocol.Wire? = null

    /**
     * Share with `deviceId` through the helper; false when it isn't running and can't be
     * started (through wireless debugging, if Pairly is paired with it). Blocks a few seconds
     * when it starts the helper; `wanted` tells whether the PC still waits by then.
     */
    fun start(context: Context, deviceId: String, deviceName: String, wanted: () -> Boolean): Boolean {
        val wire = connect(context) ?: startAndConnect(context) ?: return false
        if (!wanted()) {
            wire.close()
            return true
        }
        this.wire?.close()
        this.wire = wire
        device = deviceId
        record(context, wire)
        showOngoing(context.applicationContext, deviceName)
        Thread({ forward(context.applicationContext, deviceId, wire) }, "pairly-shell-screen").start()
        return true
    }

    /** Go on as [PhoneScreen.quality] says now; false when the helper isn't recording. */
    fun change(context: Context): Boolean {
        val wire = wire ?: return false
        return runCatching { record(context, wire) }.isSuccess
    }

    /** Tell the helper to record as the PC wants it (if it does already: to start over). */
    private fun record(context: Context, wire: HelperProtocol.Wire) {
        val quality = PhoneScreen.quality
        val screen = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY).mode
        val longest = VideoSize.longest(screen.physicalWidth, screen.physicalHeight, quality.shortSide.toInt())
        wire.send(
            HelperProtocol.START,
            ByteBuffer.allocate(12).putInt(longest).putInt(quality.bitsPerSecond.toInt()).putInt(quality.fps.toInt()).array(),
        )
        Log.i(PhoneScreen.TAG, "sharing the screen through the helper, its longer side at most $longest: $quality")
    }

    /** The helper's video to the PC, until either side stops. */
    private fun forward(context: Context, deviceId: String, wire: HelperProtocol.Wire) {
        var reason = context.getString(R.string.screen_stopped_phone)
        while (true) {
            val (kind, body) = wire.read() ?: break
            when (kind) {
                HelperProtocol.STARTED -> {
                    val b = ByteBuffer.wrap(body)
                    Pairly.screenStarted(deviceId, b.int, b.int, live = true)
                }
                HelperProtocol.FRAME -> if (body.isNotEmpty()) {
                    val flags = body[0].toInt()
                    val feedback = Pairly.screenFrame(deviceId, body.copyOfRange(1, body.size), flags and 1 != 0, flags and 2 != 0)
                    runCatching {
                        feedback?.bitsPerSecond?.let {
                            wire.send(HelperProtocol.BIT_RATE, ByteBuffer.allocate(4).putInt(it.toInt()).array())
                        }
                        if (feedback?.keyFrame == true) wire.send(HelperProtocol.KEY_FRAME)
                    }
                }
                HelperProtocol.AUDIO -> if (body.size > 5) {
                    val b = ByteBuffer.wrap(body)
                    Pairly.screenAudio(deviceId, b.int, b.get().toInt(), body.copyOfRange(5, body.size))
                }
                HelperProtocol.STOPPED -> {
                    reason = String(body, Charsets.UTF_8)
                    break
                }
            }
        }
        // Only if this is still the current session (a newer one may have replaced it).
        if (this.wire === wire) end(context, reason)
    }

    /** Stop sharing (from the PC or the notification). */
    fun stop(context: Context) {
        runCatching { wire?.send(HelperProtocol.STOP) }
        end(context, context.getString(R.string.screen_stopped_phone))
    }

    @Synchronized
    private fun end(context: Context, reason: String) {
        val target = device ?: return
        device = null
        wire?.close()
        wire = null
        NotificationManagerCompat.from(context).cancel(ONGOING_ID)
        Pairly.screenStopped(target, reason)
    }

    /** The PC's input, performed by the helper. False when it can't (the caller falls back). */
    fun input(input: ScreenInputData): Boolean {
        val wire = wire ?: return false
        fun xy(kind: Int, x: Float, y: Float) = wire.send(kind, ByteBuffer.allocate(8).putFloat(x).putFloat(y).array())
        runCatching {
            when (input) {
                is ScreenInputData.Tap -> xy(HelperProtocol.TAP, input.x, input.y)
                is ScreenInputData.LongPress -> xy(HelperProtocol.LONG_PRESS, input.x, input.y)
                is ScreenInputData.Swipe -> swipe(wire, input.points.map { it.x to it.y }, input.durationMs.toInt())
                // Scrolling: a quick swipe through the middle of the screen.
                is ScreenInputData.Scroll -> swipe(
                    wire,
                    listOf(0.5f to 0.5f, (0.5f + input.dx).coerceIn(0f, 1f) to (0.5f + input.dy).coerceIn(0f, 1f)),
                    SCROLL_MS,
                )
                is ScreenInputData.Key -> key(wire, keyCode(input.key), 0)
                is ScreenInputData.Touch -> wire.send(
                    HelperProtocol.TOUCH,
                    ByteBuffer.allocate(9).put(motionAction(input.action).toByte()).putFloat(input.x).putFloat(input.y).array(),
                )
                is ScreenInputData.ScrollAt -> wire.send(
                    HelperProtocol.SCROLL,
                    ByteBuffer.allocate(16).putFloat(input.x).putFloat(input.y).putFloat(input.dx).putFloat(input.dy).array(),
                )
                is ScreenInputData.Combo -> combo(wire, input)
                is ScreenInputData.Gesture -> {} // only for a PC's screen
                is ScreenInputData.Text -> {
                    // Key presses type only what a keyboard has. Anything else (other scripts,
                    // emoji) and pasted text (whose line breaks mustn't press Enter) goes into
                    // the focused field through the accessibility service, else the clipboard.
                    val text = input.text
                    val paste = { runCatching { wire.send(HelperProtocol.PASTE, text.toByteArray(Charsets.UTF_8)) }; Unit }
                    val service = PairlyAccessibility.instance
                    when {
                        text.length <= MAX_TYPED && text.all { it.code in 32..126 } ->
                            wire.send(HelperProtocol.TEXT, text.toByteArray(Charsets.UTF_8))
                        service != null -> service.insertText(text, otherwise = paste)
                        else -> paste()
                    }
                }
            }
        }.onFailure { Log.w(PhoneScreen.TAG, "helper input failed", it) }
        return true
    }

    private fun key(wire: HelperProtocol.Wire, code: Int, meta: Int) =
        wire.send(HelperProtocol.KEY, ByteBuffer.allocate(8).putInt(code).putInt(meta).array())

    /** A shortcut: Ctrl+C, Alt+Tab, Shift+Tab, F5… */
    private fun combo(wire: HelperProtocol.Wire, input: ScreenInputData.Combo) {
        val code = input.key?.let(::specialKeyCode) ?: input.text?.singleOrNull()?.let(::characterKeyCode) ?: return
        var meta = 0
        if (input.ctrl) meta = meta or KeyEvent.META_CTRL_ON or KeyEvent.META_CTRL_LEFT_ON
        if (input.alt) meta = meta or KeyEvent.META_ALT_ON or KeyEvent.META_ALT_LEFT_ON
        if (input.shift) meta = meta or KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON
        if (input.meta) meta = meta or KeyEvent.META_META_ON or KeyEvent.META_META_LEFT_ON
        key(wire, code, meta)
    }

    private fun specialKeyCode(name: String): Int? = when (name) {
        "enter" -> KeyEvent.KEYCODE_ENTER
        "backspace" -> KeyEvent.KEYCODE_DEL
        "delete" -> KeyEvent.KEYCODE_FORWARD_DEL
        "tab" -> KeyEvent.KEYCODE_TAB
        "escape" -> KeyEvent.KEYCODE_ESCAPE
        "left" -> KeyEvent.KEYCODE_DPAD_LEFT
        "right" -> KeyEvent.KEYCODE_DPAD_RIGHT
        "up" -> KeyEvent.KEYCODE_DPAD_UP
        "down" -> KeyEvent.KEYCODE_DPAD_DOWN
        "home" -> KeyEvent.KEYCODE_MOVE_HOME
        "end" -> KeyEvent.KEYCODE_MOVE_END
        "page_up" -> KeyEvent.KEYCODE_PAGE_UP
        "page_down" -> KeyEvent.KEYCODE_PAGE_DOWN
        "space" -> KeyEvent.KEYCODE_SPACE
        "volume_up" -> KeyEvent.KEYCODE_VOLUME_UP
        "volume_down" -> KeyEvent.KEYCODE_VOLUME_DOWN
        "mute" -> KeyEvent.KEYCODE_VOLUME_MUTE
        else -> name.removePrefix("f").toIntOrNull()?.takeIf { it in 1..12 }?.let { KeyEvent.KEYCODE_F1 + it - 1 }
    }

    /** The key a shortcut's character is on. */
    private fun characterKeyCode(c: Char): Int? = when (c) {
        in 'a'..'z' -> KeyEvent.KEYCODE_A + (c - 'a')
        in 'A'..'Z' -> KeyEvent.KEYCODE_A + (c - 'A')
        in '0'..'9' -> KeyEvent.KEYCODE_0 + (c - '0')
        '-' -> KeyEvent.KEYCODE_MINUS
        '=' -> KeyEvent.KEYCODE_EQUALS
        '+' -> KeyEvent.KEYCODE_PLUS
        ',' -> KeyEvent.KEYCODE_COMMA
        '.' -> KeyEvent.KEYCODE_PERIOD
        '/' -> KeyEvent.KEYCODE_SLASH
        ' ' -> KeyEvent.KEYCODE_SPACE
        else -> null
    }

    private fun motionAction(action: TouchActionData): Int = when (action) {
        TouchActionData.DOWN -> MotionEvent.ACTION_DOWN
        TouchActionData.MOVE -> MotionEvent.ACTION_MOVE
        TouchActionData.UP -> MotionEvent.ACTION_UP
        TouchActionData.CANCEL -> MotionEvent.ACTION_CANCEL
    }

    private fun swipe(wire: HelperProtocol.Wire, points: List<Pair<Float, Float>>, durationMs: Int) {
        val b = ByteBuffer.allocate(6 + points.size * 8).putInt(durationMs).putShort(points.size.toShort())
        points.forEach { (x, y) -> b.putFloat(x).putFloat(y) }
        wire.send(HelperProtocol.SWIPE, b.array())
    }

    private fun keyCode(key: ScreenKeyData): Int = when (key) {
        ScreenKeyData.BACK -> KeyEvent.KEYCODE_BACK
        ScreenKeyData.HOME -> KeyEvent.KEYCODE_HOME
        ScreenKeyData.RECENTS -> KeyEvent.KEYCODE_APP_SWITCH
        ScreenKeyData.ENTER -> KeyEvent.KEYCODE_ENTER
        ScreenKeyData.BACKSPACE -> KeyEvent.KEYCODE_DEL
        ScreenKeyData.DELETE -> KeyEvent.KEYCODE_FORWARD_DEL
        ScreenKeyData.LEFT -> KeyEvent.KEYCODE_DPAD_LEFT
        ScreenKeyData.RIGHT -> KeyEvent.KEYCODE_DPAD_RIGHT
        ScreenKeyData.UP -> KeyEvent.KEYCODE_DPAD_UP
        ScreenKeyData.DOWN -> KeyEvent.KEYCODE_DPAD_DOWN
    }

    /** Start the helper through wireless debugging and wait for it to listen. */
    private fun startAndConnect(context: Context): HelperProtocol.Wire? {
        if (!WirelessDebugging.startHelper(context)) return null
        repeat(40) {
            connect(context)?.let { return it }
            Thread.sleep(200)
        }
        return null
    }

    /** The helper, if it runs, speaks our version and is really the shell user's. */
    private fun connect(context: Context): HelperProtocol.Wire? = runCatching {
        val socket = Socket()
        socket.connect(InetSocketAddress(InetAddress.getLoopbackAddress(), HelperProtocol.PORT), 300)
        socket.soTimeout = 2_000
        val wire = HelperProtocol.Wire(socket)
        val (kind, body) = wire.read() ?: return@runCatching null
        if (kind != HelperProtocol.HELLO || ByteBuffer.wrap(body).int != HelperProtocol.VERSION) {
            // From another Pairly: ask it to quit, so the next start runs this one's helper.
            Log.w(PhoneScreen.TAG, "the screen helper is from another Pairly version: not using it")
            runCatching { wire.send(HelperProtocol.QUIT) }
            wire.close()
            return@runCatching null
        }
        if (!proven(context, wire)) {
            Log.w(PhoneScreen.TAG, "what listens on the screen helper's port isn't the helper: not using it")
            wire.close()
            return@runCatching null
        }
        socket.soTimeout = 0
        wire
    }.getOrNull()

    /**
     * Whether the other end holds the key only the shell user could have published (see
     * [HelperProtocol.KEY_SETTING]): another app listening there would get what the PC types.
     */
    private fun proven(context: Context, wire: HelperProtocol.Wire): Boolean = runCatching {
        val public = Settings.Global.getString(context.contentResolver, HelperProtocol.KEY_SETTING) ?: return false
        val random = ByteArray(32).also(SecureRandom()::nextBytes)
        wire.send(HelperProtocol.PROVE, random)
        val (kind, signature) = wire.read() ?: return false
        kind == HelperProtocol.PROOF && Signature.getInstance(HelperProtocol.SIGNATURE).run {
            initVerify(KeyFactory.getInstance("EC").generatePublic(X509EncodedKeySpec(Base64.decode(public, Base64.DEFAULT))))
            update(HelperProtocol.PROOF_CONTEXT)
            update(random)
            verify(signature)
        }
    }.getOrDefault(false)

    private fun showOngoing(context: Context, name: String) {
        val stop = PendingIntent.getBroadcast(
            context,
            0,
            Intent(context, StopReceiver::class.java),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = NotificationCompat.Builder(context, Notifications.CHANNEL_SCREEN)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(context.getString(R.string.screen_sharing_title, name))
            .setContentText(context.getString(R.string.screen_sharing_body))
            .setOngoing(true)
            .addAction(0, context.getString(R.string.screen_stop), stop)
            .build()
        val allowed = Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
        if (allowed) NotificationManagerCompat.from(context).notify(ONGOING_ID, notification)
    }

    /** The notification's Stop. */
    class StopReceiver : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) = stop(context)
    }

    private const val ONGOING_ID = 46
    private const val SCROLL_MS = 250
    /** Longer text is pasted rather than typed. */
    private const val MAX_TYPED = 64
}
