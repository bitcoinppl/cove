package org.bitcoinppl.cove

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.bitcoinppl.cove.flows.SendFlow.Common.sessionId
import org.bitcoinppl.cove_core.PayjoinSessionId
import org.bitcoinppl.cove_core.PayjoinStatus
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.UnsignedPaymentMode
import org.bitcoinppl.cove_core.types.TxId
import java.util.UUID

internal val UnsignedPaymentMode.sessionId: PayjoinSessionId?
    get() = when (this) {
        UnsignedPaymentMode.Standard -> null
        is UnsignedPaymentMode.StandardForPayjoin -> sessionId
        is UnsignedPaymentMode.Payjoin -> intent.sessionId
    }

/** One wallet-owned attempt, including its result until the user acknowledges it */
internal class PaymentAttempts {
    sealed interface State

    sealed interface Pending : State

    sealed interface Outcome : State

    // the object itself identifies this invocation, even on a retry from the same confirmation
    sealed class Starting(val confirmation: UUID) : Pending

    sealed interface EarlyProgress {
        val session: PayjoinSessionId

        class Stopped(override val session: PayjoinSessionId) : EarlyProgress
    }

    class Initiating(confirmation: UUID, val mode: UnsignedPaymentMode) : Starting(confirmation) {
        var progress: EarlyProgress? = null
            private set

        // only completion can supersede a stop for this invocation
        fun observe(next: EarlyProgress) {
            if (progress !is EarlyProgress.Stopped) progress = next
        }
    }

    class Broadcasting(confirmation: UUID) : Starting(confirmation)

    sealed class Accepted(val session: PayjoinSessionId) : Pending

    class AwaitingSession(session: PayjoinSessionId) : Accepted(session)

    class Active(session: PayjoinSessionId) : Accepted(session), EarlyProgress

    class Failed(val confirmation: UUID, val cause: PaymentFailure) : Outcome {
        @androidx.annotation.StringRes
        fun messageFor(viewer: UUID?): Int = if (viewer == confirmation) cause.current else cause.earlier
    }

    sealed interface Completion

    data object Handled : Completion

    sealed interface Sent : Outcome, Completion {
        val payjoin: PayjoinStatus.Completed? get() = null
    }

    class UnsignedSent(override val payjoin: PayjoinStatus.Completed? = null) : Sent

    class Restored(override val payjoin: PayjoinStatus.Completed) : Sent {
        val session get() = payjoin.sessionId
    }

    class SignedSent(val txId: TxId) : Sent

    // keep the result with its session for this wallet lifetime
    private val completed = mutableStateMapOf<PayjoinSessionId, Completion>()

    var state by mutableStateOf<State?>(null)
        private set

    class Host(val route: Route, val taskId: Int)

    private class Origin(val id: UUID, val host: Host)

    private var origin: Origin? = null

    fun <T : Starting> begin(start: T, host: Host): T? {
        val mode = (start as? Initiating)?.mode
        val alreadyCompleted = mode?.sessionId in completed
        if (state != null || alreadyCompleted) return null

        origin = Origin(start.confirmation, host)
        state = start
        return start
    }

    fun broadcasted(start: Broadcasting, txId: TxId) {
        if (state === start) finish(SignedSent(txId))
    }

    fun accepted(start: Initiating) {
        // a status can arrive from the wallet before the initiating call returns
        if (state !== start) return

        when (val mode = start.mode) {
            UnsignedPaymentMode.Standard, is UnsignedPaymentMode.StandardForPayjoin -> finish(UnsignedSent())
            is UnsignedPaymentMode.Payjoin -> when (val progress = start.progress) {
                null -> state = AwaitingSession(mode.intent.sessionId)
                is Active -> state = progress
                is EarlyProgress.Stopped -> finish()
            }
        }
    }

    fun rejected(start: Starting, cause: PaymentFailure) {
        if (state === start) state = Failed(start.confirmation, cause)
    }

    private val pendingSession: PayjoinSessionId?
        get() = when (val current = state) {
            is Initiating -> current.mode.sessionId
            is Accepted -> current.session
            is Broadcasting, is Failed, is Sent, null -> null
        }

    val detachedPayment: Accepted?
        get() = if (origin == null) state as? Accepted else null

    fun reconcile(status: PayjoinStatus, previous: PayjoinStatus? = null, detached: Accepted? = null) {
        val session = pendingSession
        val affected = status.affectedSession(previous, detached?.takeIf { it === detachedPayment })

        if (status is PayjoinStatus.Completed) {
            val id = status.sessionId
            if (id !in completed) {
                completed[id] = if (session == id) {
                    Handled
                } else {
                    Restored(status)
                }
            }
        }

        if (session == null || affected != session) return

        when (status) {
            is PayjoinStatus.Negotiating, is PayjoinStatus.Broadcasting, is PayjoinStatus.Settling -> {
                val starting = state as? Initiating
                if (starting != null) starting.observe(Active(session)) else state = Active(session)
            }

            is PayjoinStatus.Completed -> finish(UnsignedSent(status))

            // the initiating call can still carry the only warning for this payment
            is PayjoinStatus.NoPendingRecord, is PayjoinStatus.RecoveryRequired -> {
                val starting = state as? Initiating
                if (starting != null) starting.observe(EarlyProgress.Stopped(session)) else finish()
            }
        }
    }

    fun pendingFor(confirmation: UUID): Boolean = state is Pending && origin?.id == confirmation

    fun completionFor(confirmation: UUID, session: PayjoinSessionId? = null): Completion? {
        val own = (state as? Sent)?.takeIf { origin?.id == confirmation }
        return own ?: session?.let { completed[it] }
    }

    fun taskFinished(taskId: Int) = reconcileOrigin { it.taskId != taskId }

    // the confirmation may already be disposed under another route
    fun reconcileOrigin(contains: (Host) -> Boolean) {
        val owner = origin ?: return
        if (contains(owner.host)) return

        origin = null
        if (state is Sent) finish()
    }

    fun acknowledge(result: Outcome) {
        if (result is Restored && completed[result.session] === result) completed[result.session] = Handled
        if (state === result) finish()
    }

    private fun finish(result: Sent? = null) {
        // a detached success belongs in transaction history, never on another confirmation
        if (result == null) origin = null
        state = if (origin != null) result else null
    }
}

// a stopped session ends the spinner only after this manager observed its progress
private fun PayjoinStatus.affectedSession(
    previous: PayjoinStatus?,
    detached: PaymentAttempts.Accepted?,
): PayjoinSessionId? {
    val active = when (previous) {
        is PayjoinStatus.Negotiating, is PayjoinStatus.Broadcasting, is PayjoinStatus.Settling -> previous.sessionId
        else -> null
    }

    return when (this) {
        is PayjoinStatus.NoPendingRecord -> detached?.session ?: active
        is PayjoinStatus.RecoveryRequired -> active.takeIf { sessionId == null || sessionId == it }
        else -> sessionId
    }
}
