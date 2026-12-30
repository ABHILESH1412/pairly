package dev.pairly.android.helper

import android.annotation.SuppressLint
import android.content.AttributionSource
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.ContextWrapper
import android.graphics.Rect
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.MediaRecorder
import android.os.Build
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.Base64
import android.view.InputDevice
import android.view.InputEvent
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import androidx.annotation.RequiresApi
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.nio.ByteBuffer
import java.security.KeyPair
import java.security.KeyPairGenerator
import java.security.Signature
import java.util.concurrent.Executors
import kotlin.math.hypot
import kotlin.system.exitProcess

/**
 * The screen helper. It runs as Android's "shell" user, started over adb like scrcpy's server:
 *
 *     CLASSPATH=<Pairly's APK> app_process / dev.pairly.android.helper.Helper --uid <Pairly's uids> --apk <Pairly's APK>
 *
 * (one uid per phone profile Pairly is installed in, comma-separated; the APK's path only tells
 * whoever starts helpers whether the running one is from the installed Pairly)
 *
 * As the shell user it may record the screen without the "Start recording?" prompt and inject
 * real touches and keys (no accessibility service). It keeps running until the phone restarts
 * and serves only the Pairly app: it listens on 127.0.0.1 and closes any connection another
 * app opened (each connection's owner is in /proc/net/tcp). It proves to the app in turn that it
 * is the shell user's (see [HelperProtocol.KEY_SETTING]).
 *
 * Runs outside any app: no Context, only system calls (some hidden, reached by reflection).
 */
object Helper {
    private const val TAG = "pairly-helper"

    @JvmStatic
    fun main(args: Array<String>) {
        val uids = args.indexOf("--uid").takeIf { it >= 0 }
            ?.let { args.getOrNull(it + 1) }
            ?.split(',')
            ?.mapNotNull { it.trim().toIntOrNull() }
            .orEmpty()
        if (uids.isEmpty()) {
            System.err.println("usage: Helper --uid <Pairly's app uids, comma-separated>")
            exitProcess(2)
        }
        // Some system services expect the process to have a main looper.
        runCatching { Looper.prepareMainLooper() }
        // Here, on the main looper's thread: making it on another thread fails.
        ShellContext.init()
        val server = try {
            ServerSocket(HelperProtocol.PORT, 1, InetAddress.getLoopbackAddress())
        } catch (e: Exception) {
            System.err.println("$TAG: not starting, port taken (already running?): $e")
            return
        }
        val key = KeyPairGenerator.getInstance("EC").apply { initialize(256) }.generateKeyPair()
        publish(key)
        println("$TAG: serving uids $uids on ${HelperProtocol.PORT}")
        var current: Session? = null
        while (true) {
            val socket = runCatching { server.accept() }.getOrNull() ?: continue
            val owners = ownerUids(socket)
            if (owners.isEmpty() || !uids.containsAll(owners)) {
                runCatching { socket.close() }
                continue
            }
            // One app session at a time: a new connection replaces the old one.
            current?.close()
            current = Session(socket, key).also { s -> Thread({ s.run() }, "pairly-session").start() }
        }
    }

    /** Let the app check that this is the real helper (see [HelperProtocol.KEY_SETTING]). */
    private fun publish(key: KeyPair) {
        val public = Base64.encodeToString(key.public.encoded, Base64.NO_WRAP)
        val done = runCatching {
            ProcessBuilder("settings", "put", "global", HelperProtocol.KEY_SETTING, public).start().waitFor() == 0
        }
        if (done.getOrDefault(false) != true) System.err.println("$TAG: couldn't publish the helper's key: $done")
    }

    /**
     * The uids of every connection to the helper from `socket`'s port (its other end, in
     * /proc/net/tcp). All of them, not the first: another app can use the same port from
     * another loopback address (127.0.0.2), and mustn't pass for Pairly while Pairly's
     * connected.
     */
    private fun ownerUids(socket: Socket): Set<Int> {
        val theirPort = socket.port
        val uids = mutableSetOf<Int>()
        for (table in listOf("/proc/net/tcp6", "/proc/net/tcp")) {
            val lines = runCatching { File(table).readLines() }.getOrNull() ?: continue
            for (line in lines.drop(1)) {
                val f = line.trim().split(Regex("\\s+"))
                if (f.size < 8) continue
                val local = f[1].substringAfterLast(':').toIntOrNull(16)
                val remote = f[2].substringAfterLast(':').toIntOrNull(16)
                if (local == theirPort && remote == HelperProtocol.PORT) uids += f[7].toIntOrNull() ?: -1
            }
        }
        return uids
    }
}

/** One connection from the app: commands in, video out. */
private class Session(socket: Socket, private val key: KeyPair) {
    private val wire = HelperProtocol.Wire(socket)
    private var recorder: Recorder? = null
    private var sound: Sound? = null
    private val input = Executors.newSingleThreadExecutor()

    fun run() {
        try {
            wire.send(HelperProtocol.HELLO, ByteBuffer.allocate(4).putInt(HelperProtocol.VERSION).array())
            while (true) {
                val (kind, body) = wire.read() ?: break
                val b = ByteBuffer.wrap(body)
                when (kind) {
                    HelperProtocol.PROVE -> wire.send(HelperProtocol.PROOF, prove(body))
                    HelperProtocol.START -> {
                        recorder?.finish()
                        // A phone asleep would only show black.
                        input.execute { Input.wake() }
                        recorder = Recorder(wire, b.int, b.int, b.int).also { it.start() }
                        // (The sound just goes on when only the video changes.)
                        sound = sound ?: Sound(wire).also { it.start() }
                    }
                    HelperProtocol.STOP -> stopRecording()
                    HelperProtocol.QUIT -> {
                        close()
                        exitProcess(0)
                    }
                    HelperProtocol.KEY_FRAME -> recorder?.keyFrame()
                    HelperProtocol.BIT_RATE -> recorder?.setBitRate(b.int)
                    HelperProtocol.TAP -> { val (x, y) = b.float to b.float; input.execute { Input.stroke(listOf(x to y), 40) } }
                    HelperProtocol.LONG_PRESS -> { val (x, y) = b.float to b.float; input.execute { Input.stroke(listOf(x to y), 650) } }
                    HelperProtocol.SWIPE -> {
                        val duration = b.int.toLong()
                        val points = List(b.short.toInt()) { b.float to b.float }
                        if (points.size >= 2) input.execute { Input.stroke(points, duration) }
                    }
                    HelperProtocol.KEY -> { val code = b.int; val meta = b.int; input.execute { Input.key(code, meta) } }
                    HelperProtocol.TEXT -> { val text = String(body, Charsets.UTF_8); input.execute { Input.text(text) } }
                    HelperProtocol.PASTE -> { val text = String(body, Charsets.UTF_8); input.execute { Input.paste(text) } }
                    HelperProtocol.TOUCH -> {
                        val action = b.get().toInt()
                        val (x, y) = b.float to b.float
                        input.execute { Input.finger(action, x, y) }
                    }
                    HelperProtocol.SCROLL -> {
                        val (x, y) = b.float to b.float
                        val (dx, dy) = b.float to b.float
                        input.execute { Input.scroll(x, y, dx, dy) }
                    }
                }
            }
        } catch (e: Exception) {
            System.err.println("pairly-helper: session ended: $e")
        } finally {
            close()
        }
    }

    private fun prove(random: ByteArray): ByteArray = Signature.getInstance(HelperProtocol.SIGNATURE).run {
        initSign(key.private)
        update(HelperProtocol.PROOF_CONTEXT)
        update(random)
        sign()
    }

    private fun stopRecording() {
        recorder?.finish()
        recorder = null
        sound?.finish()
        sound = null
    }

    fun close() {
        stopRecording()
        // Whatever the viewer still held down is let go.
        runCatching { input.execute { Input.release() } }
        input.shutdown()
        wire.close()
    }
}

/**
 * A Context for system calls that want one, as the shell ("com.android.shell"): this process
 * has no app of its own.
 */
private object ShellContext {
    private const val PACKAGE = "com.android.shell"
    private const val SHELL_UID = 2000

    /** Null when it couldn't be made (no sound then). */
    @Volatile
    var context: Context? = null
        private set

    /** Make it, on the main thread (an ActivityThread makes a Handler for its looper). */
    // The limits on hidden fields are for apps: this process, the shell's, isn't one.
    @SuppressLint("SoonBlockedPrivateApi")
    fun init() {
        val current = runCatching {
            Class.forName("android.app.ActivityThread").getDeclaredField("sCurrentActivityThread").apply { isAccessible = true }
        }.getOrNull()
        context = try {
            val thread = Class.forName("android.app.ActivityThread")
            val instance = thread.getDeclaredConstructor().apply { isAccessible = true }.newInstance()
            current!!.set(null, instance)
            thread.getDeclaredField("mSystemThread").apply { isAccessible = true }.setBoolean(instance, true)
            Shell(thread.getDeclaredMethod("getSystemContext").invoke(instance) as Context)
        } catch (e: Throwable) {
            // Not a half-made one for the rest of the system calls to find.
            runCatching { current?.set(null, null) }
            System.err.println("pairly-helper: no shell context: ${e.cause ?: e}")
            null
        }
    }

    private class Shell(base: Context) : ContextWrapper(base) {
        override fun getPackageName() = PACKAGE
        override fun getOpPackageName() = PACKAGE
        override fun getApplicationContext(): Context = this

        // The clipboard checks that the caller's package matches its uid: ours, not the base
        // context's ("android").
        override fun getSystemService(name: String): Any? = super.getSystemService(name)?.also { service ->
            if (name == CLIPBOARD_SERVICE) {
                runCatching {
                    service.javaClass.getDeclaredField("mContext").apply { isAccessible = true }.set(service, this)
                }
            }
        }

        @RequiresApi(Build.VERSION_CODES.S)
        override fun getAttributionSource(): AttributionSource =
            AttributionSource.Builder(SHELL_UID).setPackageName(PACKAGE).build()
    }
}

/**
 * The phone's sound, as it plays (what goes to the speaker: the phone itself goes quiet while
 * it's shared, as with scrcpy). Android 12+; silent before.
 */
private class Sound(private val wire: HelperProtocol.Wire) : Thread("pairly-sound") {
    @Volatile
    private var running = true

    fun finish() {
        running = false
        join(1_000)
    }

    // The shell user may record the phone's sound, from the system-only output source; the
    // app's own permissions don't apply here.
    @SuppressLint("MissingPermission", "WrongConstant")
    override fun run() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return
        val context = ShellContext.context ?: return
        val record = try {
            val format = AudioFormat.Builder()
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(RATE)
                .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                .build()
            val min = AudioRecord.getMinBufferSize(RATE, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_16BIT)
            AudioRecord.Builder()
                .setContext(context)
                .setAudioSource(MediaRecorder.AudioSource.REMOTE_SUBMIX)
                .setAudioFormat(format)
                .setBufferSizeInBytes(maxOf(min, PIECE * 8))
                .build()
        } catch (e: Exception) {
            System.err.println("pairly-helper: no sound: ${e.cause ?: e}")
            return
        }
        try {
            record.startRecording()
            val piece = ByteArray(PIECE)
            val head = ByteBuffer.allocate(5).putInt(RATE).put(2).array()
            while (running) {
                val n = record.read(piece, 0, PIECE)
                if (n <= 0) continue
                wire.send(HelperProtocol.AUDIO, head + piece.copyOf(n))
            }
        } catch (e: Exception) {
            System.err.println("pairly-helper: sound stopped: $e")
        } finally {
            runCatching { record.stop() }
            record.release()
        }
    }

    private companion object {
        const val RATE = 48_000
        /** 20 ms of 48 kHz 16-bit stereo. */
        const val PIECE = 3_840
    }
}

/** The main display's size now, in pixels, as it's shown (swapped when rotated). */
private object Screen {
    private val info: () -> Any = {
        val global = Class.forName("android.hardware.display.DisplayManagerGlobal")
            .getMethod("getInstance").invoke(null)!!
        global.javaClass.getMethod("getDisplayInfo", Int::class.javaPrimitiveType).invoke(global, 0)!!
    }

    fun size(): Pair<Int, Int> {
        val i = info()
        return i.javaClass.getField("logicalWidth").getInt(i) to i.javaClass.getField("logicalHeight").getInt(i)
    }

    fun layerStack(): Int = runCatching {
        val i = info()
        i.javaClass.getField("layerStack").getInt(i)
    }.getOrDefault(0)
}

/**
 * Records the main display into the hardware H.264 encoder: a mirror of it through a virtual
 * display (the shell user may make one of the real screen). Starts over when the screen
 * rotates, with the new size.
 */
private class Recorder(
    private val wire: HelperProtocol.Wire,
    private val maxSide: Int,
    @Volatile private var bitRate: Int,
    private val frameRate: Int,
) : Thread("pairly-recorder") {
    @Volatile
    private var running = true

    @Volatile
    private var codec: MediaCodec? = null

    fun finish() {
        running = false
        join(2_000)
    }

    fun keyFrame() {
        codec?.makeKeyFrame()
    }

    /** From now on, also when the video starts over. */
    fun setBitRate(bits: Int) {
        bitRate = bits
        codec?.setBitRate(bits)
    }

    /** Android's own encoder instead of the phone's hardware one (busy, or failed). */
    private var software = false

    override fun run() {
        while (running) {
            try {
                record()
            } catch (e: IllegalStateException) {
                // The hardware encoder can refuse while another app uses it (a video playing):
                // the software one is slower but always there.
                if (software || !running) return failed(e)
                System.err.println("pairly-helper: the hardware encoder failed ($e), using the software one")
                software = true
            } catch (e: Exception) {
                return failed(e)
            }
        }
    }

    private fun failed(e: Exception) {
        System.err.println("pairly-helper: recording failed: $e")
        runCatching { wire.send(HelperProtocol.STOPPED, "the screen recording failed: $e".toByteArray()) }
    }

    private fun encoder(): MediaCodec {
        if (!software) return MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        return runCatching { MediaCodec.createByCodecName("c2.android.avc.encoder") }
            .getOrElse { MediaCodec.createByCodecName("OMX.google.h264.encoder") }
    }

    /** Record until stopped or the screen's size changes. */
    private fun record() {
        val (dw, dh) = Screen.size()
        val encoder = encoder()
        // In software, a sharper video would crawl.
        val (w, h) = VideoSize.fit(dw, dh, if (software) minOf(maxSide, SOFTWARE_SIDE) else maxSide, encoder)
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, bitRate)
            setInteger(MediaFormat.KEY_FRAME_RATE, frameRate)
            // The display may well show 120 a second.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, frameRate.toFloat())
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
            // Each picture out as soon as it's in: this is for touching, not for watching later.
            setInteger(MediaFormat.KEY_LATENCY, 1)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            // Repeat the last picture when nothing changes, so a still screen keeps flowing.
            setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000L)
        }
        codec = encoder
        val surface: Surface
        try {
            encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            surface = encoder.createInputSurface()
            encoder.start()
        } catch (e: Exception) {
            encoder.release()
            codec = null
            throw e
        }
        val release = try {
            Mirror.create(surface, dw, dh, w, h)
        } catch (e: Exception) {
            runCatching { encoder.stop() }
            encoder.release()
            surface.release()
            codec = null
            throw e
        }
        try {
            wire.send(HelperProtocol.STARTED, ByteBuffer.allocate(8).putInt(w).putInt(h).array())
            val info = MediaCodec.BufferInfo()
            var checked = SystemClock.uptimeMillis()
            while (running) {
                val index = encoder.dequeueOutputBuffer(info, 100_000)
                if (index >= 0) {
                    val buffer = encoder.getOutputBuffer(index)
                    if (buffer != null && info.size > 0) {
                        val out = ByteArray(1 + info.size)
                        val config = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
                        val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
                        out[0] = ((if (key) 1 else 0) or (if (config) 2 else 0)).toByte()
                        buffer.position(info.offset)
                        buffer.get(out, 1, info.size)
                        wire.send(HelperProtocol.FRAME, out)
                    }
                    encoder.releaseOutputBuffer(index, false)
                }
                val now = SystemClock.uptimeMillis()
                if (now - checked > 200) {
                    checked = now
                    if (Screen.size() != dw to dh) break // rotated: start over at the new size
                }
            }
        } finally {
            runCatching { release() }
            runCatching { encoder.stop() }
            runCatching { encoder.release() }
            surface.release()
            codec = null
        }
    }

    private companion object {
        /** About 720p. */
        const val SOFTWARE_SIDE = 1600
    }
}

/** A copy of the main display drawn into a surface, scaled to `w`×`h`. Returns its release. */
private object Mirror {
    fun create(surface: Surface, dw: Int, dh: Int, w: Int, h: Int): () -> Unit {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            // Android 14+: a hidden static DisplayManager call mirrors a display.
            runCatching {
                val display = DisplayManager::class.java.getMethod(
                    "createVirtualDisplay",
                    String::class.java,
                    Int::class.javaPrimitiveType,
                    Int::class.javaPrimitiveType,
                    Int::class.javaPrimitiveType,
                    Surface::class.java,
                ).invoke(null, "pairly", w, h, 0, surface) as VirtualDisplay
                return { display.release() }
            }.onFailure { System.err.println("pairly-helper: no mirror display ($it), trying SurfaceControl") }
        }
        // Older Android: a SurfaceControl display showing the main display's layers.
        val sc = Class.forName("android.view.SurfaceControl")
        val secure = Build.VERSION.SDK_INT < Build.VERSION_CODES.R
        val token = sc.getMethod("createDisplay", String::class.java, Boolean::class.javaPrimitiveType)
            .invoke(null, "pairly", secure) as IBinder
        sc.getMethod("openTransaction").invoke(null)
        try {
            sc.getMethod("setDisplaySurface", IBinder::class.java, Surface::class.java).invoke(null, token, surface)
            sc.getMethod(
                "setDisplayProjection",
                IBinder::class.java,
                Int::class.javaPrimitiveType,
                Rect::class.java,
                Rect::class.java,
            ).invoke(null, token, 0, Rect(0, 0, dw, dh), Rect(0, 0, w, h))
            sc.getMethod("setDisplayLayerStack", IBinder::class.java, Int::class.javaPrimitiveType)
                .invoke(null, token, Screen.layerStack())
        } finally {
            sc.getMethod("closeTransaction").invoke(null)
        }
        return { sc.getMethod("destroyDisplay", IBinder::class.java).invoke(null, token) }
    }
}

/** Real touches and keys, injected the way a USB keyboard's or the touchscreen's arrive. */
private object Input {
    private val manager: Any by lazy {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            Class.forName("android.hardware.input.InputManagerGlobal").getMethod("getInstance").invoke(null)!!
        } else {
            android.hardware.input.InputManager::class.java.getMethod("getInstance").invoke(null)!!
        }
    }
    private val injectMethod by lazy {
        manager.javaClass.getMethod("injectInputEvent", InputEvent::class.java, Int::class.javaPrimitiveType)
    }

    private fun inject(event: InputEvent) {
        // 0: INJECT_INPUT_EVENT_MODE_ASYNC.
        runCatching { injectMethod.invoke(manager, event, 0) }
            .onFailure { System.err.println("pairly-helper: input failed: ${it.cause ?: it}") }
    }

    private fun motion(action: Int, down: Long, tool: Int, source: Int, coords: MotionEvent.PointerCoords) {
        val pointer = MotionEvent.PointerProperties().apply {
            id = 0
            toolType = tool
        }
        val event = MotionEvent.obtain(
            down, SystemClock.uptimeMillis(), action, 1, arrayOf(pointer), arrayOf(coords), 0, 0, 1f, 1f, 0, 0, source, 0,
        )
        inject(event)
        event.recycle()
    }

    private fun touch(action: Int, down: Long, px: Float, py: Float) {
        val coords = MotionEvent.PointerCoords().apply {
            x = px
            y = py
            pressure = if (action == MotionEvent.ACTION_UP) 0f else 1f
            size = 1f
        }
        motion(action, down, MotionEvent.TOOL_TYPE_FINGER, InputDevice.SOURCE_TOUCHSCREEN, coords)
    }

    private fun pixels(x: Float, y: Float): Pair<Float, Float> {
        val (w, h) = Screen.size()
        return x * (w - 1) to y * (h - 1)
    }

    /** When the last input came, to wake a phone that fell asleep since. */
    private var lastInput = 0L

    fun wake() {
        lastInput = SystemClock.uptimeMillis()
        press(KeyEvent.KEYCODE_WAKEUP, 0)
    }

    private fun wakeIfIdle() {
        val now = SystemClock.uptimeMillis()
        if (now - lastInput > IDLE_MS) wake() else lastInput = now
    }

    /** The viewer's finger, while it's down: when it went down, and where it is. */
    private var finger: Triple<Long, Float, Float>? = null

    /** One finger down, moving or up, as it happens. */
    fun finger(action: Int, x: Float, y: Float) {
        val (px, py) = pixels(x, y)
        when (action) {
            MotionEvent.ACTION_DOWN -> {
                release()
                wakeIfIdle()
                val now = SystemClock.uptimeMillis()
                finger = Triple(now, px, py)
                touch(action, now, px, py)
            }
            MotionEvent.ACTION_MOVE -> finger?.let { (down) ->
                lastInput = SystemClock.uptimeMillis()
                finger = Triple(down, px, py)
                touch(action, down, px, py)
            }
            MotionEvent.ACTION_UP -> finger?.let { (down) ->
                finger = null
                touch(action, down, px, py)
            }
            else -> release()
        }
    }

    /** Take back a finger still down (the viewer went away mid-drag). */
    fun release() {
        finger?.let { (down, px, py) -> touch(MotionEvent.ACTION_CANCEL, down, px, py) }
        finger = null
    }

    /** Mouse wheel steps (positive: right, down) with the pointer at `x`, `y`. */
    fun scroll(x: Float, y: Float, dx: Float, dy: Float) {
        wakeIfIdle()
        val (px, py) = pixels(x, y)
        val coords = MotionEvent.PointerCoords().apply {
            this.x = px
            this.y = py
            setAxisValue(MotionEvent.AXIS_HSCROLL, dx)
            setAxisValue(MotionEvent.AXIS_VSCROLL, -dy)
        }
        motion(MotionEvent.ACTION_SCROLL, SystemClock.uptimeMillis(), MotionEvent.TOOL_TYPE_MOUSE, InputDevice.SOURCE_MOUSE, coords)
    }

    /** A finger down on the first point, through the rest over `durationMs`, then up. */
    fun stroke(fractions: List<Pair<Float, Float>>, durationMs: Long) {
        release()
        wakeIfIdle()
        val points = fractions.map { (x, y) -> pixels(x, y) }
        val down = SystemClock.uptimeMillis()
        touch(MotionEvent.ACTION_DOWN, down, points[0].first, points[0].second)
        val lengths = points.zipWithNext { a, b -> hypot(b.first - a.first, b.second - a.second) }
        val total = lengths.sum()
        val steps = (durationMs / 10).coerceAtLeast(1)
        for (step in 1..steps) {
            Thread.sleep(durationMs / steps)
            if (total == 0f) continue
            // The point this far along the path.
            var along = total * step / steps
            var i = 0
            while (i < lengths.size - 1 && along > lengths[i]) along -= lengths[i++]
            val t = if (lengths[i] == 0f) 1f else (along / lengths[i]).coerceIn(0f, 1f)
            val (a, b) = points[i] to points[i + 1]
            touch(MotionEvent.ACTION_MOVE, down, a.first + (b.first - a.first) * t, a.second + (b.second - a.second) * t)
        }
        val last = points.last()
        touch(MotionEvent.ACTION_UP, down, last.first, last.second)
    }

    private fun press(code: Int, meta: Int) {
        val now = SystemClock.uptimeMillis()
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            inject(KeyEvent(now, now, action, code, 0, meta, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD))
        }
    }

    fun key(code: Int, meta: Int) {
        wakeIfIdle()
        press(code, meta)
    }

    /** Typed as key presses: letters, digits and the symbols on a keyboard. */
    fun text(text: String) {
        wakeIfIdle()
        val events = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD).getEvents(text.toCharArray()) ?: return
        events.forEach { inject(it) }
    }

    /** Through the clipboard (put back afterwards): what no key press can type. */
    fun paste(text: String) {
        wakeIfIdle()
        val clipboard = ShellContext.context?.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        val before = runCatching { clipboard?.primaryClip }.getOrNull()
        val copied = runCatching { clipboard!!.setPrimaryClip(ClipData.newPlainText("Pairly", text)) }
        if (copied.isFailure) {
            System.err.println("pairly-helper: can't paste: ${copied.exceptionOrNull()}")
            return
        }
        press(KeyEvent.KEYCODE_PASTE, 0)
        // The app reads the clipboard when it gets to the key: not after something else is there.
        Thread.sleep(PASTE_MS)
        if (before != null) runCatching { clipboard!!.setPrimaryClip(before) }
    }

    /** Quiet for this long: the phone may have gone to sleep. */
    private const val IDLE_MS = 5_000L
    private const val PASTE_MS = 300L
}
