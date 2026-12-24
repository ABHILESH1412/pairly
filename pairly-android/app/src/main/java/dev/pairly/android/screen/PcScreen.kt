package dev.pairly.android.screen

import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import android.view.TextureView
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Keyboard
import androidx.compose.material.icons.outlined.KeyboardCommandKey
import androidx.compose.material.icons.outlined.ScreenRotation
import androidx.compose.material.icons.outlined.ZoomInMap
import androidx.compose.material.icons.outlined.ZoomOutMap
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import dev.pairly.android.Pairly
import dev.pairly.android.R
import dev.pairly.android.ui.KeyCatcher
import dev.pairly.android.ui.PcArrowKeys
import dev.pairly.android.ui.PcKey
import dev.pairly.android.ui.PcKeys
import dev.pairly.android.ui.PcModifierKeys
import dev.pairly.android.ui.PcOtherKeys
import dev.pairly.android.ui.PcRepeatKey
import dev.pairly.android.ui.rememberPcKeys
import dev.pairly.android.ui.theme.PairlyTheme
import dev.pairly.core.ffi.KeyData
import dev.pairly.core.ffi.PointData
import dev.pairly.core.ffi.ScreenInputData
import dev.pairly.core.ffi.SwipeDirectionData

/** The PC's stream reaching the phone (from the core, on its own threads). */
object PcScreenSession {
    sealed interface Event {
        data class Started(val width: Int, val height: Int) : Event
        class Frame(val data: ByteArray, val key: Boolean) : Event
        data class Stopped(val reason: String) : Event
        class Audio(val rate: Int, val channels: Int, val data: ByteArray) : Event
    }

    @Volatile
    private var watching: Pair<String, (Event) -> Unit>? = null

    fun watch(device: String, listener: (Event) -> Unit) {
        watching = device to listener
    }

    fun unwatch() {
        watching = null
    }

    fun deliver(device: String, event: Event) {
        val (who, listener) = watching ?: return
        if (who == device) listener(event)
    }
}

/**
 * The PC's screen, full screen, controlled by touch: tap to click, hold for a right click, drag
 * to drag, two fingers to scroll, pinch to zoom, three fingers to switch desktop, and buttons to
 * turn the view, zoom and type, with the keys a phone's keyboard doesn't have in a row below.
 */
class PcScreenActivity : ComponentActivity() {
    private lateinit var device: String

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        device = intent.getStringExtra(EXTRA_DEVICE) ?: run { finish(); return }
        val name = intent.getStringExtra(EXTRA_NAME).orEmpty()
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
        window.decorView.keepScreenOn = true
        setContent { PairlyTheme { PcScreen(device, name, ::rotate) } }
        if (savedInstanceState == null) Pairly.screenRequest(device, true)
    }

    /** Turn the view between landscape and portrait, whichever way the phone is held. */
    private fun rotate() {
        requestedOrientation = if (resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE) {
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
        } else {
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        }
    }

    override fun onDestroy() {
        PcScreenSession.unwatch()
        if (isFinishing) Pairly.screenRequest(device, false)
        super.onDestroy()
    }

    companion object {
        private const val EXTRA_DEVICE = "device"
        private const val EXTRA_NAME = "name"

        fun open(context: Context, device: String, name: String) {
            context.startActivity(
                Intent(context, PcScreenActivity::class.java)
                    .putExtra(EXTRA_DEVICE, device)
                    .putExtra(EXTRA_NAME, name),
            )
        }
    }
}

/** The PC's sound, played as it comes (never waiting: late sound is dropped, not queued). */
private class Speaker {
    private var track: android.media.AudioTrack? = null
    private var format: Pair<Int, Int>? = null

    @Synchronized
    fun play(rate: Int, channels: Int, data: ByteArray) {
        if (format != rate to channels) {
            stop()
            format = rate to channels
            val mask = if (channels == 1) android.media.AudioFormat.CHANNEL_OUT_MONO else android.media.AudioFormat.CHANNEL_OUT_STEREO
            val min = android.media.AudioTrack.getMinBufferSize(rate, mask, android.media.AudioFormat.ENCODING_PCM_16BIT)
            track = runCatching {
                android.media.AudioTrack.Builder()
                    .setAudioAttributes(
                        android.media.AudioAttributes.Builder()
                            .setUsage(android.media.AudioAttributes.USAGE_MEDIA)
                            .setContentType(android.media.AudioAttributes.CONTENT_TYPE_MOVIE)
                            .build(),
                    )
                    .setAudioFormat(
                        android.media.AudioFormat.Builder()
                            .setEncoding(android.media.AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(rate)
                            .setChannelMask(mask)
                            .build(),
                    )
                    .setBufferSizeInBytes(maxOf(min, rate * channels * 2 / 5))
                    .setTransferMode(android.media.AudioTrack.MODE_STREAM)
                    .build()
                    .apply { play() }
            }.getOrNull()
        }
        track?.write(data, 0, data.size, android.media.AudioTrack.WRITE_NON_BLOCKING)
    }

    @Synchronized
    fun stop() {
        track?.let {
            runCatching { it.stop() }
            it.release()
        }
        track = null
        format = null
    }
}

/** Hardware H.264 decoding straight onto a surface, fed frame by frame. */
private class Decoder(surface: Surface, width: Int, height: Int) {
    private val thread = HandlerThread("pairly-decode").apply { start() }
    private val handler = Handler(thread.looper)
    private val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    private val freeInputs = ArrayDeque<Int>()
    private val frames = ArrayDeque<ByteArray>()
    private var synced = false

    init {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 2 * 1024 * 1024)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
        }
        codec.setCallback(
            object : MediaCodec.Callback() {
                override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {
                    freeInputs.addLast(index)
                    drain()
                }

                override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
                    runCatching { codec.releaseOutputBuffer(index, true) }
                }

                override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
                    Log.w(PhoneScreen.TAG, "decoder error", e)
                }

                override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {}
            },
            handler,
        )
        codec.configure(format, surface, null, 0)
        codec.start()
    }

    /** Start at a key frame; if frames pile up (a slow moment), skip to the next one. */
    fun push(data: ByteArray, key: Boolean) {
        handler.post {
            if (key && frames.size > MAX_BACKLOG) frames.clear()
            if (!synced && !key) return@post
            synced = true
            frames.addLast(data)
            drain()
        }
    }

    private fun drain() {
        while (freeInputs.isNotEmpty() && frames.isNotEmpty()) {
            val index = freeInputs.removeFirst()
            val frame = frames.removeFirst()
            runCatching {
                val buffer = codec.getInputBuffer(index) ?: return@runCatching
                buffer.clear()
                buffer.put(frame, 0, minOf(frame.size, buffer.capacity()))
                codec.queueInputBuffer(index, 0, minOf(frame.size, buffer.capacity()), System.nanoTime() / 1000, 0)
            }
        }
    }

    fun release() {
        handler.post {
            runCatching { codec.stop() }
            runCatching { codec.release() }
            thread.quitSafely()
        }
    }

    private companion object {
        const val MAX_BACKLOG = 10
    }
}

/**
 * How the PC's screen sits on the phone: fitted, then zoomed by [scale] around its centre and
 * moved by [offset] (in pixels). [area] is the whole view, [fit] the fitted video's size.
 */
private class Viewport {
    var scale by mutableFloatStateOf(1f)
    var offset by mutableStateOf(Offset.Zero)
    var area = Size.Zero
    var fit = Size.Zero

    private val center get() = Offset(area.width / 2, area.height / 2)

    /** Where a touch at [p] lands on the PC's screen, as fractions of it. */
    fun frac(p: Offset): Pair<Float, Float> {
        if (fit.width <= 0f || fit.height <= 0f) return 0f to 0f
        val q = (p - center - offset) / scale
        return ((q.x + fit.width / 2) / fit.width).coerceIn(0f, 1f) to
            ((q.y + fit.height / 2) / fit.height).coerceIn(0f, 1f)
    }

    /** The video's size on the phone now. */
    val shown get() = Size(fit.width * scale, fit.height * scale)

    /** Zoom by [factor] keeping [focus] in place, then move by [pan]. */
    fun pinch(focus: Offset, factor: Float, pan: Offset) {
        val next = (scale * factor).coerceIn(1f, MAX_ZOOM)
        val f = focus - center
        offset = f - (f - offset) * (next / scale) + pan
        scale = next
        clamp()
    }

    /** Fitted ↔ zoomed in: filling the phone's screen (or twice the size, if that's more). */
    fun toggle() {
        scale = if (scale > 1.01f || fit.width <= 0f) {
            1f
        } else {
            maxOf(area.width / fit.width, area.height / fit.height, 2f).coerceAtMost(MAX_ZOOM)
        }
        offset = Offset.Zero
        clamp()
    }

    /** Keep the video on screen: no empty edge where there is more video to see. */
    fun clamp() {
        val maxX = maxOf(0f, (fit.width * scale - area.width) / 2)
        val maxY = maxOf(0f, (fit.height * scale - area.height) / 2)
        offset = Offset(offset.x.coerceIn(-maxX, maxX), offset.y.coerceIn(-maxY, maxY))
    }

    companion object {
        const val MAX_ZOOM = 5f
    }
}

@Composable
private fun PcScreen(device: String, name: String, onRotate: () -> Unit) {
    var size by remember { mutableStateOf<Pair<Int, Int>?>(null) }
    var status by remember { mutableStateOf<String?>(null) }
    val decoderHolder = remember { arrayOfNulls<Decoder>(1) }
    val surfaceHolder = remember { arrayOfNulls<Surface>(1) }
    val viewport = remember { Viewport() }
    val waiting = stringResource(R.string.pc_screen_waiting, name)

    fun startDecoder() {
        val s = surfaceHolder[0] ?: return
        val (w, h) = size ?: return
        if (decoderHolder[0] == null) decoderHolder[0] = runCatching { Decoder(s, w, h) }.getOrNull()
    }

    fun stopDecoder() {
        decoderHolder[0]?.release()
        decoderHolder[0] = null
    }

    val sound = remember { Speaker() }
    DisposableEffect(device) {
        val main = android.os.Handler(android.os.Looper.getMainLooper())
        PcScreenSession.watch(device) { event ->
            when (event) {
                // State changes go to the main thread.
                is PcScreenSession.Event.Started -> main.post {
                    size = event.width to event.height
                    status = null
                    startDecoder()
                }
                is PcScreenSession.Event.Frame -> decoderHolder[0]?.push(event.data, event.key)
                is PcScreenSession.Event.Stopped -> main.post {
                    status = event.reason
                    stopDecoder()
                    sound.stop()
                }
                is PcScreenSession.Event.Audio -> sound.play(event.rate, event.channels, event.data)
            }
        }
        onDispose {
            PcScreenSession.unwatch()
            stopDecoder()
            sound.stop()
        }
    }

    val focus = remember { FocusRequester() }
    val keyboard = LocalSoftwareKeyboardController.current
    val keys = rememberPcKeys(device)
    var showKeys by rememberSaveable { mutableStateOf(true) }
    var keysHeight by remember { mutableIntStateOf(0) }
    val upright = LocalConfiguration.current.orientation == Configuration.ORIENTATION_PORTRAIT
    Box(Modifier.fillMaxSize().background(Color.Black)) {
        BoxWithConstraints(
            Modifier
                .fillMaxSize()
                // Upright there's room for the picture above the keyboard; on its side there isn't.
                .then(if (upright) Modifier.imePadding() else Modifier)
                .padding(bottom = with(LocalDensity.current) { (if (showKeys) keysHeight else 0).toDp() })
                .clipToBounds()
                .touchControl(device, viewport),
            contentAlignment = Alignment.Center,
        ) {
            val (w, h) = size ?: (16 to 9)
            val area = Size(constraints.maxWidth.toFloat(), constraints.maxHeight.toFloat())
            val ratio = w.toFloat() / h.toFloat()
            val fitWidth = minOf(area.width, area.height * ratio)
            val fit = Size(fitWidth, fitWidth / ratio)
            SideEffect {
                viewport.area = area
                viewport.fit = fit
                viewport.clamp() // after turning the phone
            }
            val density = LocalDensity.current
            AndroidView(
                factory = { context ->
                    TextureView(context).apply {
                        surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                            override fun onSurfaceTextureAvailable(texture: SurfaceTexture, width: Int, height: Int) {
                                surfaceHolder[0] = Surface(texture)
                                startDecoder()
                            }

                            override fun onSurfaceTextureSizeChanged(texture: SurfaceTexture, width: Int, height: Int) {}

                            override fun onSurfaceTextureDestroyed(texture: SurfaceTexture): Boolean {
                                stopDecoder()
                                surfaceHolder[0]?.release()
                                surfaceHolder[0] = null
                                return true
                            }

                            override fun onSurfaceTextureUpdated(texture: SurfaceTexture) {}
                        }
                    }
                },
                modifier = Modifier
                    .size(with(density) { fit.width.toDp() }, with(density) { fit.height.toDp() })
                    .graphicsLayer {
                        scaleX = viewport.scale
                        scaleY = viewport.scale
                        translationX = viewport.offset.x
                        translationY = viewport.offset.y
                    },
            )
            if (size == null || status != null) {
                Text(
                    status?.let { stringResource(R.string.pc_screen_ended, it) } ?: waiting,
                    color = Color.White,
                    style = MaterialTheme.typography.titleMedium,
                    modifier = Modifier.padding(32.dp),
                )
            }
        }
        // Beside the picture, not in it: touching these mustn't touch the PC too.
        Column(
            Modifier.align(Alignment.CenterEnd).padding(8.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            ScreenButton(Icons.Outlined.ScreenRotation, stringResource(R.string.pc_screen_rotate), onRotate)
            ScreenButton(
                if (viewport.scale > 1.01f) Icons.Outlined.ZoomInMap else Icons.Outlined.ZoomOutMap,
                stringResource(if (viewport.scale > 1.01f) R.string.pc_screen_fit else R.string.pc_screen_zoom),
            ) { viewport.toggle() }
            ScreenButton(Icons.Outlined.Keyboard, stringResource(R.string.remote_keyboard)) {
                focus.requestFocus()
                keyboard?.show()
            }
            ScreenButton(
                Icons.Outlined.KeyboardCommandKey,
                stringResource(if (showKeys) R.string.pc_screen_hide_keys else R.string.pc_screen_show_keys),
            ) { showKeys = !showKeys }
        }
        if (showKeys) {
            KeyBar(
                device,
                keys,
                upright,
                Modifier.align(Alignment.BottomCenter).imePadding().onSizeChanged { keysHeight = it.height },
            )
        }
        KeyCatcher(focus, onText = keys::text, onBackspace = { keys.key(KeyData.Backspace) })
    }
}

/** The PC's keys a phone's keyboard doesn't have, and going to the desktops beside this one. */
@Composable
private fun KeyBar(device: String, keys: PcKeys, upright: Boolean, modifier: Modifier) {
    // As its touchpad does it: fingers moving left bring the next desktop.
    fun desktop(direction: SwipeDirectionData) = Pairly.screenInput(device, ScreenInputData.Gesture(3u, direction))
    val previous = stringResource(R.string.pc_screen_previous_desktop)
    val next = stringResource(R.string.pc_screen_next_desktop)
    val main = @Composable {
        PcModifierKeys(keys)
        PcKey("Tab") { keys.key(KeyData.Tab) }
        PcKey("Esc") { keys.key(KeyData.Escape) }
    }
    val rest = @Composable {
        PcArrowKeys(keys)
        PcKey(previous) { desktop(SwipeDirectionData.RIGHT) }
        PcKey(next) { desktop(SwipeDirectionData.LEFT) }
        PcRepeatKey(keys, "⌫", KeyData.Backspace)
        PcRepeatKey(keys, "⏎", KeyData.Enter)
        PcOtherKeys(keys)
    }
    Column(
        modifier.fillMaxWidth().background(Color.Black.copy(alpha = 0.6f)).padding(vertical = 4.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        val rows = if (upright) listOf(main, rest) else listOf(@Composable { main(); rest() })
        for (row in rows) {
            Row(
                Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 6.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) { row() }
        }
    }
}

/** A small see-through button over the PC's screen. */
@Composable
private fun ScreenButton(icon: ImageVector, label: String, onClick: () -> Unit) {
    FilledTonalIconButton(
        onClick = onClick,
        colors = IconButtonDefaults.filledTonalIconButtonColors(
            containerColor = MaterialTheme.colorScheme.secondaryContainer.copy(alpha = 0.6f),
        ),
        modifier = Modifier.size(44.dp),
    ) { Icon(icon, contentDescription = label) }
}

/** How a two-finger touch is read: undecided yet, pinching (zoom and move), or scrolling. */
private enum class TwoFingers { Undecided, Pinch, Scroll }

/**
 * Touch as a touch screen for the PC: tap = click, hold = right click, drag = drag (sent when
 * the finger lifts), two fingers = scroll (sent as you move), three fingers sideways = the next or
 * previous desktop. Pinching zooms the phone's view; keep the two fingers down after pinching to
 * move around.
 */
private fun Modifier.touchControl(device: String, viewport: Viewport): Modifier = pointerInput(device, viewport) {
    val slop = viewConfiguration.touchSlop
    awaitEachGesture {
        val down = awaitFirstDown(requireUnconsumed = false)
        val start = down.uptimeMillis
        val points = mutableListOf(viewport.frac(down.position))
        var travel = 0f
        var fingers = 1
        var two = TwoFingers.Undecided
        var spread = 0f
        var middle = Offset.Zero
        var scrollX = 0f
        var scrollY = 0f
        var lastScroll = start
        var lastTime = start
        var swipe = Offset.Zero // three fingers or more: how far they went
        while (true) {
            val event = awaitPointerEvent()
            val now = event.changes.first().uptimeMillis
            lastTime = now
            val pressed = event.changes.filter { it.pressed }
            if (pressed.isEmpty()) break
            if (pressed.size >= 3 || fingers >= 3) {
                if (fingers >= 3) {
                    val moved = pressed.fold(Offset.Zero) { sum, c -> sum + c.position - c.previousPosition }
                    swipe += moved / pressed.size.toFloat()
                }
                fingers = maxOf(fingers, pressed.size)
            } else if (pressed.size == 2) {
                val (a, b) = pressed
                val mid = (a.position + b.position) / 2f
                val dist = (a.position - b.position).getDistance()
                val prevMid = (a.previousPosition + b.previousPosition) / 2f
                val prevDist = (a.previousPosition - b.previousPosition).getDistance()
                if (fingers < 2) {
                    fingers = 2
                    spread = dist
                    middle = mid
                }
                if (two == TwoFingers.Undecided) {
                    two = when {
                        kotlin.math.abs(dist - spread) > slop * 2 -> TwoFingers.Pinch
                        (mid - middle).getDistance() > slop -> TwoFingers.Scroll
                        else -> TwoFingers.Undecided
                    }
                }
                when (two) {
                    TwoFingers.Pinch -> viewport.pinch(mid, if (prevDist > 0f) dist / prevDist else 1f, mid - prevMid)
                    TwoFingers.Scroll -> {
                        val shown = viewport.shown
                        scrollX += (mid.x - prevMid.x) / shown.width
                        scrollY += (mid.y - prevMid.y) / shown.height
                        if (now - lastScroll >= SCROLL_EVERY_MS && (scrollX != 0f || scrollY != 0f)) {
                            Pairly.screenInput(device, ScreenInputData.Scroll(scrollX, scrollY))
                            scrollX = 0f
                            scrollY = 0f
                            lastScroll = now
                        }
                    }
                    TwoFingers.Undecided -> {}
                }
            } else if (fingers == 1) {
                val change = pressed.first()
                val delta = change.position - change.previousPosition
                travel += kotlin.math.abs(delta.x) + kotlin.math.abs(delta.y)
                if (points.size < MAX_POINTS) points += viewport.frac(change.position)
            }
            event.changes.forEach { it.consume() }
        }
        if (fingers >= 3 && swipe.getDistance() > SWIPE_DISTANCE.toPx()) {
            val direction = when {
                kotlin.math.abs(swipe.x) >= kotlin.math.abs(swipe.y) ->
                    if (swipe.x < 0) SwipeDirectionData.LEFT else SwipeDirectionData.RIGHT
                swipe.y < 0 -> SwipeDirectionData.UP
                else -> SwipeDirectionData.DOWN
            }
            Pairly.screenInput(device, ScreenInputData.Gesture(fingers.coerceAtMost(5).toUByte(), direction))
        }
        if (fingers >= 2) return@awaitEachGesture
        val (x, y) = points.first()
        val duration = lastTime - start
        when {
            travel < slop && duration >= LONG_PRESS_MS -> Pairly.screenInput(device, ScreenInputData.LongPress(x, y))
            travel < slop -> Pairly.screenInput(device, ScreenInputData.Tap(x, y))
            else -> Pairly.screenInput(
                device,
                ScreenInputData.Swipe(points.map { PointData(it.first, it.second) }, duration.toUInt()),
            )
        }
    }
}

private const val SCROLL_EVERY_MS = 30L
private const val LONG_PRESS_MS = 500L
private const val MAX_POINTS = 120

/** Three fingers must go this far to switch desktop. */
private val SWIPE_DISTANCE = 48.dp
