package org.bitcoinppl.cove.ui.theme

import androidx.compose.animation.core.CubicBezierEasing

/**
 * Material Design 3 motion tokens
 * Based on Material motion guidelines
 */
object MaterialMotion {
    // Material Design easing curves
    val emphasizedDecelerate = CubicBezierEasing(0.05f, 0.7f, 0.1f, 1.0f)
    val emphasizedAccelerate = CubicBezierEasing(0.3f, 0.0f, 0.8f, 0.15f)
}
