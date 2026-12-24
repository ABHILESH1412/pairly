package dev.pairly.android.media

import android.graphics.Bitmap
import android.graphics.BitmapFactory

/**
 * Decode a picture to about [side] pixels on its longest side (at most twice that), or null if
 * it isn't one. A small file can hold a huge picture, which decoded whole takes hundreds of
 * megabytes.
 */
fun decodePicture(data: ByteArray, side: Int): Bitmap? {
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(data, 0, data.size, bounds)
    val longest = maxOf(bounds.outWidth, bounds.outHeight)
    if (longest <= 0) return null
    var sample = 1
    while (longest / (sample * 2) >= side) sample *= 2
    return BitmapFactory.decodeByteArray(data, 0, data.size, BitmapFactory.Options().apply { inSampleSize = sample })
}
