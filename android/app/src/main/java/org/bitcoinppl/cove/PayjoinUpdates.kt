package org.bitcoinppl.cove

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.bitcoinppl.cove_core.PayjoinStatus

/** Keeps one manager's status read and updates in order across wallet session attachment */
internal class PayjoinUpdates(private var attempts: PaymentAttempts) {
    private class Observation(val status: PayjoinStatus, val previous: PayjoinStatus?)

    private var observed by mutableStateOf<Observation?>(null)
    val status: PayjoinStatus get() = observed?.status ?: PayjoinStatus.Idle

    fun attach(target: PaymentAttempts) {
        attempts = target
        observed?.let { target.reconcile(it.status, it.previous) }
    }

    fun initial(snapshot: PayjoinStatus) {
        if (observed == null) update(snapshot)
    }

    fun update(status: PayjoinStatus) {
        val previous = observed?.status
        if (previous is PayjoinStatus.Idle && status is PayjoinStatus.Idle) return

        val next = Observation(status, previous.takeIf { status is PayjoinStatus.Idle })
        observed = next
        attempts.reconcile(next.status, next.previous)
    }
}
