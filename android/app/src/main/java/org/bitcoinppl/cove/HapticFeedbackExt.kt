package org.bitcoinppl.cove

import android.content.Context
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import org.bitcoinppl.cove_core.HapticFeedback

fun HapticFeedback.trigger(context: Context) {
    when (this) {
        HapticFeedback.PROGRESS -> triggerLightVibration(context)
        HapticFeedback.SUCCESS -> triggerSuccessVibration(context)
        HapticFeedback.NONE -> { /* no-op */ }
    }
}

private fun triggerLightVibration(context: Context) {
    try {
        getVibrator(context)?.vibrate(VibrationEffect.createOneShot(50, VibrationEffect.DEFAULT_AMPLITUDE))
    } catch (e: Exception) {
        Log.w("HapticFeedback", "Failed to trigger light vibration", e)
    }
}

private fun triggerSuccessVibration(context: Context) {
    try {
        getVibrator(context)?.vibrate(VibrationEffect.createPredefined(VibrationEffect.EFFECT_TICK))
    } catch (e: Exception) {
        Log.w("HapticFeedback", "Failed to trigger success vibration", e)
    }
}

private fun getVibrator(context: Context): Vibrator? =
    context.getSystemService(VibratorManager::class.java)?.defaultVibrator
