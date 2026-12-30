package dev.pairly.android.helper

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Bundle

/** How big the video of this phone's screen is. */
object VideoSize {
    /** The longer side that goes with [shortSide] on a display of [width]×[height]. */
    fun longest(width: Int, height: Int, shortSide: Int): Int {
        val short = minOf(width, height)
        // Rounded up: the shorter side mustn't end up below what was asked for.
        return (shortSide * maxOf(width, height) + short - 1) / short
    }

    /**
     * A display of [width]×[height], shrunk (never enlarged) until its longer side is at most
     * [longest], or further if [encoder] can't do that. Both sides a multiple of 8, as H.264
     * prefers.
     */
    fun fit(width: Int, height: Int, longest: Int, encoder: MediaCodec): Pair<Int, Int> {
        val video = runCatching {
            encoder.codecInfo.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).videoCapabilities
        }.getOrNull()
        val long = maxOf(width, height)
        var side = minOf(longest, long)
        while (true) {
            val w = width * side / long / 8 * 8
            val h = height * side / long / 8 * 8
            if (side <= SMALLEST || video?.isSizeSupported(w, h) != false) return w to h
            side -= 16
        }
    }

    private const val SMALLEST = 640
}

/** Ask a running encoder for a key frame now. */
fun MediaCodec.makeKeyFrame() = tell(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)

/** The same video goes on with this many bits a second. */
fun MediaCodec.setBitRate(bits: Int) = tell(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, bits)

/** (One that's being stopped can't be told anything, and needn't be.) */
private fun MediaCodec.tell(parameter: String, value: Int) {
    runCatching { setParameters(Bundle().apply { putInt(parameter, value) }) }
}
