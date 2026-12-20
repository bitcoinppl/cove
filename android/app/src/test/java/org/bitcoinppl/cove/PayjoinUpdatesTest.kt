package org.bitcoinppl.cove

import org.bitcoinppl.cove_core.PayjoinIntent
import org.bitcoinppl.cove_core.PayjoinStatus
import org.bitcoinppl.cove_core.PayjoinTransactionKind
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.SendRoute
import org.bitcoinppl.cove_core.UnsignedPaymentMode
import org.bitcoinppl.cove_core.types.NoHandle
import org.bitcoinppl.cove_core.types.TxId
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.UUID

class PayjoinUpdatesTest {
    private val payments = PaymentAttempts()
    private val origin = UUID.randomUUID()
    private val host = PaymentAttempts.Host(Route.Send(SendRoute.SetAmount("wallet", null)), 41)
    private val next = UUID.randomUUID()
    private val standard = UnsignedPaymentMode.Standard
    private val payjoin =
        UnsignedPaymentMode.Payjoin(
            PayjoinIntent("session", "https://example.invalid/receiver", feeContribution = null),
        )

    private fun detachedPayjoin() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.accepted(start)
        payments.reconcile(PayjoinStatus.Negotiating("session", 1uL))
        payments.taskFinished(host.taskId)
        assertFalse(payments.pendingFor(origin))
        assertTrue(payments.state is PaymentAttempts.Active)
    }

    @Test
    fun attachedEmptyBetweenReadAndResult() = checkInterruptedRead(false, false)

    @Test
    fun emptyBeforeAttachmentThenDuplicateDuringRead() = checkInterruptedRead(true, true)

    @Test
    fun duplicateEmptyDuringFreshRead() = checkInterruptedRead(false, true)

    private fun checkInterruptedRead(preAttach: Boolean, duplicate: Boolean) {
        detachedPayjoin()
        val updates = PayjoinUpdates(PaymentAttempts())
        if (preAttach) updates.update(PayjoinStatus.NoPendingRecord)
        updates.attach(payments)
        val active = requireNotNull(payments.detachedPayment)
        assertEquals("session", active.session)
        val read = updates.beginRead()
        updates.update(PayjoinStatus.NoPendingRecord)
        if (duplicate) updates.update(PayjoinStatus.NoPendingRecord)
        assertSame(active, payments.detachedPayment)
        updates.applyRead(read, PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)
        assertNull(payments.completionFor(next, "session"))
    }

    @Test
    fun preAttachReadIsNotAuthorityOnANewTarget() {
        val updates = PayjoinUpdates(PaymentAttempts())
        val before = updates.beginRead()
        updates.update(PayjoinStatus.NoPendingRecord)
        detachedPayjoin()
        val active = payments.detachedPayment
        updates.attach(payments)
        updates.applyRead(before, PayjoinStatus.NoPendingRecord)
        assertSame(active, payments.detachedPayment)
        updates.applyRead(updates.beginRead(), PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)
    }

    @Test
    fun sameSessionReplacementSurvivesUnkeyedEmptyAndOldRead() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val old = updates.beginRead()
        payments.reconcile(PayjoinStatus.NoPendingRecord, PayjoinStatus.Settling("session"))
        detachedPayjoin()
        val replacement = requireNotNull(payments.detachedPayment)
        updates.update(PayjoinStatus.NoPendingRecord)
        updates.applyRead(old, PayjoinStatus.NoPendingRecord)
        assertSame(replacement, payments.detachedPayment)
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        updates.applyRead(updates.beginRead(), PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)
    }

    @Test
    fun retainedStatusCancelsAbsenceRead() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val active = payments.detachedPayment
        val read = updates.beginRead()
        val retained = PayjoinStatus.RecoveryRequired("session")
        updates.update(retained)
        updates.applyRead(read, PayjoinStatus.NoPendingRecord)
        assertSame(retained, updates.status)
        assertSame(active, payments.detachedPayment)
    }

    @Test
    fun matchingProgressThenStopStillSettles() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        updates.update(PayjoinStatus.Settling("session"))
        val read = updates.beginRead()
        updates.update(PayjoinStatus.NoPendingRecord)
        updates.applyRead(read, PayjoinStatus.Settling("session"))
        assertNull(payments.state)
        assertSame(PayjoinStatus.NoPendingRecord, updates.status)
    }

    @Test
    fun freshReadAfterInterruptedReadUnblocks() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val first = updates.beginRead()
        updates.update(PayjoinStatus.NoPendingRecord)
        val fresh = updates.beginRead()
        updates.applyRead(first, PayjoinStatus.RecoveryRequired("session"))
        assertTrue(payments.state is PaymentAttempts.Active)
        updates.applyRead(fresh, PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)
    }

    @Test
    fun olderNonemptyResultCannotOverwriteEmptyDeltaOrSettle() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val active = requireNotNull(payments.detachedPayment)
        val staleResults = listOf(
            PayjoinStatus.Settling("session"),
            PayjoinStatus.RecoveryRequired(null),
            PayjoinStatus.Completed("session", TxId(NoHandle), PayjoinTransactionKind.FALLBACK, feePaid = null),
        )

        for (stale in staleResults) {
            val read = updates.beginRead()
            updates.update(PayjoinStatus.NoPendingRecord)
            updates.applyRead(read, stale)
            assertSame(PayjoinStatus.NoPendingRecord, updates.status)
            assertSame(active, payments.detachedPayment)
            assertNull(payments.completionFor(next, "session"))
        }
    }

    @Test
    fun unreadableOrProgressDeltaSupersedesEmptyConfirmation() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val active = requireNotNull(payments.detachedPayment)
        val empty = updates.beginRead()
        updates.update(PayjoinStatus.NoPendingRecord)
        val unreadable = PayjoinStatus.RecoveryRequired(null)
        updates.update(unreadable)
        updates.applyRead(empty, PayjoinStatus.NoPendingRecord)
        assertSame(unreadable, updates.status)
        assertSame(active, payments.detachedPayment)

        val newer = updates.beginRead()
        updates.update(PayjoinStatus.NoPendingRecord)
        val settling = PayjoinStatus.Settling("session")
        updates.update(settling)
        updates.applyRead(newer, PayjoinStatus.NoPendingRecord)
        assertSame(settling, updates.status)
        assertEquals("session", payments.detachedPayment?.session)
    }

    @Test
    fun laterAttemptCannotInheritEmptyConfirmation() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val empty = updates.beginRead()
        updates.update(PayjoinStatus.NoPendingRecord)
        payments.reconcile(PayjoinStatus.NoPendingRecord, PayjoinStatus.Settling("session"))
        detachedPayjoin()
        val replacement = requireNotNull(payments.detachedPayment)
        updates.applyRead(empty, PayjoinStatus.NoPendingRecord)
        assertSame(replacement, payments.detachedPayment)
        assertNull(payments.completionFor(next, "session"))
    }
}
