package org.bitcoinppl.cove

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.bitcoinppl.cove_core.PayjoinStatus

/** Keeps one manager's status reads and updates in order across wallet session attachment */
internal class PayjoinUpdates(private var attempts: PaymentAttempts) {
    private class Observation(val status: PayjoinStatus, val previous: PayjoinStatus?)

    class Read

    private sealed class Pending(val read: Read) {
        class Snapshot(read: Read, val detached: PaymentAttempts.Accepted?) : Pending(read)

        class ConfirmEmpty(read: Read, val detached: PaymentAttempts.Accepted) : Pending(read)
    }

    private var reading: Pending? = null
    private var observed by mutableStateOf<Observation?>(null)
    val status: PayjoinStatus? get() = observed?.status

    fun attach(target: PaymentAttempts) {
        attempts = target
        observed?.let { target.reconcile(it.status, it.previous) }
    }

    fun beginRead(): Read = Read().also { reading = Pending.Snapshot(it, attempts.detachedPayment) }

    fun applyRead(read: Read, snapshot: PayjoinStatus) {
        val pending = reading?.takeIf { it.read === read } ?: return
        reading = null

        when (pending) {
            is Pending.Snapshot -> {
                // a read for an older invocation must never settle its replacement
                if (pending.detached != null && attempts.detachedPayment !== pending.detached) return

                observed = Observation(snapshot, null)
                attempts.reconcile(snapshot, detached = pending.detached)
            }

            is Pending.ConfirmEmpty -> {
                // a newer delta owns the status, but a matching read can still settle its exact attempt
                if (snapshot is PayjoinStatus.NoPendingRecord && attempts.detachedPayment === pending.detached) {
                    attempts.reconcile(snapshot, detached = pending.detached)
                }
            }
        }
    }

    fun update(status: PayjoinStatus) {
        val previous = observed?.status
        val stopped = status is PayjoinStatus.NoPendingRecord || status is PayjoinStatus.RecoveryRequired
        if (previous !is PayjoinStatus.NoPendingRecord || status !is PayjoinStatus.NoPendingRecord) {
            val next = Observation(status, previous.takeIf { stopped })
            observed = next
            attempts.reconcile(next.status, next.previous)
        }

        reading = if (status is PayjoinStatus.NoPendingRecord) {
            when (val pending = reading) {
                is Pending.Snapshot -> pending.detached?.takeIf { it === attempts.detachedPayment }
                    ?.let { Pending.ConfirmEmpty(pending.read, it) }

                is Pending.ConfirmEmpty -> pending.takeIf { it.detached === attempts.detachedPayment }
                null -> null
            }
        } else {
            null
        }
    }
}
