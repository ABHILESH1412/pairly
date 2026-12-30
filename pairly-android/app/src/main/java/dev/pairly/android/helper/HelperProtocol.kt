package dev.pairly.android.helper

import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.IOException
import java.net.Socket

/**
 * How the Pairly app and the screen helper ([Helper]) talk: TCP on the phone's own
 * 127.0.0.1, each message `[kind u8][length u32 BE][payload]`.
 */
object HelperProtocol {
    /** Bumped when the messages change: the app ignores a helper that speaks another one. */
    const val VERSION = 3
    const val PORT = 47188
    /**
     * Settings.Global: the running helper's public key. Any app could listen on [PORT] and be
     * sent what the PC types; only the shell user (and the system) can write this setting, so a
     * signature made with its key ([PROOF]) comes from the real helper.
     */
    const val KEY_SETTING = "pairly_screen_helper"
    const val SIGNATURE = "SHA256withECDSA"
    /** What the helper signs: this, then the app's random bytes. */
    val PROOF_CONTEXT = "pairly screen helper v1".toByteArray()
    private const val MAX_MESSAGE = 4 * 1024 * 1024

    // Helper → app.
    /** `[version u32]`, right after connecting. */
    const val HELLO = 1
    /** `[width u32][height u32]`: the video begins (again after the screen rotates or another [START]). */
    const val STARTED = 2
    /** `[flags u8: 1 key frame, 2 codec setup][H.264]`. */
    const val FRAME = 3
    /** `[reason UTF-8]`. */
    const val STOPPED = 4
    /** `[rate u32][channels u8][16-bit little-endian samples]`: the phone's sound. */
    const val AUDIO = 5
    /** `[signature]`, answering [PROVE]. */
    const val PROOF = 6

    // App → helper.
    /**
     * `[longest side u32][bits per second u32][frames per second u32]`. Again while recording:
     * the video starts over like that (with [STARTED]).
     */
    const val START = 10
    const val STOP = 11
    /** The link fell behind: send a key frame now. */
    const val KEY_FRAME = 12
    /** Exit (a newer Pairly found this helper outdated). */
    const val QUIT = 13
    /** `[random bytes]`: prove you're the real helper (see [KEY_SETTING]). */
    const val PROVE = 14
    /**
     * `[bits per second u32]`: the same video goes on with that many. (A helper from 1.1.3,
     * still running after an update, ignores this.)
     */
    const val BIT_RATE = 15
    /** `[x f32][y f32]`, fractions of the screen. */
    const val TAP = 20
    const val LONG_PRESS = 21
    /** `[duration ms u32][count u16][x f32][y f32]…`. */
    const val SWIPE = 22
    /** `[Android key code u32][Android meta state u32]`. */
    const val KEY = 23
    /** `[UTF-8]`: typed as key presses (only what a keyboard has). */
    const val TEXT = 24
    /** `[MotionEvent action u8][x f32][y f32]`: one finger, as it moves. */
    const val TOUCH = 25
    /** `[x f32][y f32][right f32][down f32]`: mouse wheel steps with the pointer at x, y. */
    const val SCROLL = 26
    /** `[UTF-8]`: put on the clipboard and pasted (any script, any length). */
    const val PASTE = 27

    /** One end of the connection: sends from any thread, reads from one. */
    class Wire(private val socket: Socket) {
        private val input = DataInputStream(socket.getInputStream().buffered())
        private val output = DataOutputStream(socket.getOutputStream().buffered())

        @Synchronized
        fun send(kind: Int, payload: ByteArray = ByteArray(0)) {
            output.writeByte(kind)
            output.writeInt(payload.size)
            output.write(payload)
            output.flush()
        }

        /** The next message, or null when the other end closed. */
        fun read(): Pair<Int, ByteArray>? = try {
            val kind = input.readUnsignedByte()
            val length = input.readInt()
            if (length !in 0..MAX_MESSAGE) throw IOException("message too large")
            kind to ByteArray(length).also { input.readFully(it) }
        } catch (_: IOException) {
            null
        }

        fun close() = runCatching { socket.close() }
    }
}
