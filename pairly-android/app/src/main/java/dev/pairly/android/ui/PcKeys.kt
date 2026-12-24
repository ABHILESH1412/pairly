package dev.pairly.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.input.pointer.PointerEventTimeoutCancellationException
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import dev.pairly.android.Pairly
import dev.pairly.core.ffi.KeyData
import dev.pairly.core.ffi.ModifiersData
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

private val NOTHING_HELD = ModifiersData(ctrl = false, alt = false, shift = false, logo = false)

/** Held keys repeat like a keyboard's: after this, then every [REPEAT_MS]. */
private const val REPEAT_DELAY_MS = 400L
private const val REPEAT_MS = 60L

/**
 * A PC's keyboard on the phone: Ctrl, Alt, Shift and Super stay held for the next key, whether
 * it's one of the buttons or typed on the phone's keyboard (Super, then "e": Super+E).
 */
class PcKeys(private val device: String) {
    var held by mutableStateOf(NOTHING_HELD)
        private set

    /** What is held, for one key: let go after it. */
    fun take(): ModifiersData = held.also { held = NOTHING_HELD }

    fun key(key: KeyData, with: ModifiersData = take()) = Pairly.inputKey(device, null, key, with)

    fun text(text: String) {
        val with = take()
        // The phone's keyboard may start with a capital: that isn't Super+Shift+E.
        val shortcut = with.ctrl || with.alt || with.logo
        Pairly.inputKey(device, if (shortcut) text.lowercase() else text, null, with)
    }

    fun ctrl() { held = held.copy(ctrl = !held.ctrl) }
    fun alt() { held = held.copy(alt = !held.alt) }
    fun shift() { held = held.copy(shift = !held.shift) }

    /** Super: held for the next key; pressed again, it's Super on its own (the Start menu). */
    fun logo() {
        if (held.logo) Pairly.inputKey(device, null, null, take()) else held = held.copy(logo = true)
    }
}

@Composable
fun rememberPcKeys(device: String): PcKeys = remember(device) { PcKeys(device) }

/**
 * A key in a row that may scroll: sent when let go (so scrolling the row presses nothing). With
 * [onRepeat], holding it repeats instead: that gets what [onPress] returned.
 */
@Composable
fun <T> PcKey(
    label: String,
    modifier: Modifier = Modifier,
    on: Boolean = false,
    onRepeat: ((T) -> Unit)? = null,
    onPress: () -> T,
) {
    val scope = rememberCoroutineScope()
    val press by rememberUpdatedState(onPress)
    val again by rememberUpdatedState(onRepeat)
    val colors = MaterialTheme.colorScheme
    Box(
        modifier
            .defaultMinSize(minWidth = 44.dp, minHeight = 40.dp)
            .clip(RoundedCornerShape(10.dp))
            .background(if (on) colors.primary else colors.secondaryContainer.copy(alpha = 0.85f))
            .semantics {
                role = Role.Button
                selected = on
                onClick { press(); true }
            }
            .pointerInput(Unit) {
                awaitEachGesture {
                    awaitFirstDown()
                    val repeat = again
                    if (repeat == null) {
                        waitForUpOrCancellation()?.let { it.consume(); press() }
                        return@awaitEachGesture
                    }
                    try {
                        withTimeout(REPEAT_DELAY_MS) { waitForUpOrCancellation() }?.let { it.consume(); press() }
                    } catch (_: PointerEventTimeoutCancellationException) {
                        val job = scope.launch {
                            val with = press()
                            while (true) {
                                delay(REPEAT_MS)
                                repeat(with)
                            }
                        }
                        try {
                            do {
                                val event = awaitPointerEvent()
                                event.changes.forEach { it.consume() }
                            } while (event.changes.any { it.pressed })
                        } finally {
                            job.cancel()
                        }
                    }
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        Text(
            label,
            modifier = Modifier.padding(horizontal = 10.dp),
            style = MaterialTheme.typography.labelLarge,
            color = if (on) colors.onPrimary else colors.onSecondaryContainer,
            maxLines = 1,
        )
    }
}

/** Ctrl, Alt, Shift and Super. */
@Composable
fun PcModifierKeys(keys: PcKeys) {
    PcKey("Super", on = keys.held.logo) { keys.logo() }
    PcKey("Ctrl", on = keys.held.ctrl) { keys.ctrl() }
    PcKey("Alt", on = keys.held.alt) { keys.alt() }
    PcKey("Shift", on = keys.held.shift) { keys.shift() }
}

/** A key that repeats while held, with the modifiers held when it was pressed. */
@Composable
fun PcRepeatKey(keys: PcKeys, label: String, key: KeyData, modifier: Modifier = Modifier) {
    PcKey(label, modifier, onRepeat = { keys.key(key, it) }) { keys.take().also { keys.key(key, it) } }
}

@Composable
fun PcArrowKeys(keys: PcKeys) {
    PcRepeatKey(keys, "←", KeyData.Left)
    PcRepeatKey(keys, "↑", KeyData.Up)
    PcRepeatKey(keys, "↓", KeyData.Down)
    PcRepeatKey(keys, "→", KeyData.Right)
}

/** The keys used less: around the text, and F1 to F12. */
@Composable
fun PcOtherKeys(keys: PcKeys) {
    PcRepeatKey(keys, "Del", KeyData.Delete)
    PcKey("Home") { keys.key(KeyData.Home) }
    PcKey("End") { keys.key(KeyData.End) }
    PcRepeatKey(keys, "PgUp", KeyData.PageUp)
    PcRepeatKey(keys, "PgDn", KeyData.PageDown)
    for (n in 1..12) PcKey("F$n") { keys.key(KeyData.Function(n.toUByte())) }
}
