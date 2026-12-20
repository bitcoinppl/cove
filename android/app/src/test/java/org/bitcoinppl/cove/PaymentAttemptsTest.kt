package org.bitcoinppl.cove

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.launch
import org.bitcoinppl.cove_core.PayjoinIntent
import org.bitcoinppl.cove_core.PayjoinStatus
import org.bitcoinppl.cove_core.PayjoinTransactionKind
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.SendFlowErrorAlert
import org.bitcoinppl.cove_core.SendRoute
import org.bitcoinppl.cove_core.UnsignedPaymentMode
import org.bitcoinppl.cove_core.WalletManagerException
import org.bitcoinppl.cove_core.types.NoHandle
import org.bitcoinppl.cove_core.types.TxId
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.UUID

class PaymentAttemptsTest {
    @Test
    fun onlyFreshAbsenceRetiresAnAcceptedDetachedPayment() {
        val updates = PayjoinUpdates(PaymentAttempts())
        val bootstrap = updates.beginRead()
        detachedPayjoin()
        updates.attach(payments)
        val fresh = updates.beginRead()
        updates.applyRead(bootstrap, PayjoinStatus.NoPendingRecord)
        assertTrue(payments.state is PaymentAttempts.Active)
        updates.applyRead(fresh, PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)
        assertNull(payments.completionFor(next, "session"))
        val retry = PaymentAttempts.Initiating(next, standard)
        assertSame(retry, payments.begin(retry, host))
    }

    @Test
    fun readBeforeAcceptanceCannotRetireEarlyProgress() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.taskFinished(host.taskId)
        val updates = PayjoinUpdates(payments)
        updates.update(PayjoinStatus.Settling("session"))
        val early = updates.beginRead()
        payments.accepted(start)
        updates.applyRead(early, PayjoinStatus.NoPendingRecord)
        assertTrue(payments.state is PaymentAttempts.Active)
        updates.applyRead(updates.beginRead(), PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)
    }

    @Test
    fun staleAbsenceCannotRetireARetryFromTheSameConfirmation() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val stale = updates.beginRead()
        payments.reconcile(PayjoinStatus.NoPendingRecord, PayjoinStatus.Settling("session"))
        detachedPayjoin()
        val retry = payments.state
        updates.applyRead(stale, PayjoinStatus.NoPendingRecord)
        assertSame(retry, payments.state)
        assertNull(updates.status)
    }

    @Test
    fun retainedAndUnreadableRecordsKeepTheDetachedAttemptBlocked() {
        detachedPayjoin()
        val updates = PayjoinUpdates(payments)
        val pending = payments.state
        for (session in listOf("session", null)) {
            val status = PayjoinStatus.RecoveryRequired(session)
            updates.applyRead(updates.beginRead(), status)
            assertSame(status, updates.status)
            assertSame(pending, payments.state)
            assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        }

        val stale = updates.beginRead()
        val settling = PayjoinStatus.Settling("session")
        updates.update(settling)
        updates.applyRead(stale, PayjoinStatus.NoPendingRecord)
        assertSame(settling, updates.status)
        assertTrue(payments.state is PaymentAttempts.Active)
        updates.update(PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)
        assertNull(payments.completionFor(next, "session"))
    }

    @Test
    fun recoveryAfterBroadcastEndsProgressWithoutReportingSuccess() {
        val updates = PayjoinUpdates(payments)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.accepted(start)
        updates.update(PayjoinStatus.Broadcasting("session", TxId(NoHandle), PayjoinTransactionKind.FALLBACK))
        assertTrue(payments.state is PaymentAttempts.Active)
        updates.update(PayjoinStatus.RecoveryRequired("session"))
        assertNull(payments.state)
        assertNull(payments.completionFor(origin, "session"))
    }

    private fun PayjoinUpdates.broadcast() {
        update(PayjoinStatus.Broadcasting("session", TxId(NoHandle), PayjoinTransactionKind.FALLBACK))
    }

    @Test
    fun retryKeepsItsOnlyWarningInEitherCallbackOrder() {
        for (rejectFirst in listOf(false, true)) {
            val updates = PayjoinUpdates(payments)
            val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
            val cause = WalletManagerException.PayjoinCurrentUnresolved().paymentFailure(payjoin)
            updates.broadcast()
            if (rejectFirst) payments.rejected(start, cause)
            updates.update(PayjoinStatus.RecoveryRequired("session"))
            if (!rejectFirst) payments.rejected(start, cause)

            val failed = payments.state as PaymentAttempts.Failed
            assertEquals(PaymentFailure.CURRENT_UNRESOLVED, failed.cause)
            assertEquals(R.string.send_payjoin_unresolved, failed.messageFor(origin))
            assertNull(payments.completionFor(origin, "session"))
            assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))

            payments.acknowledge(failed)
            payments.rejected(start, cause)
            assertNull(payments.state)
        }
    }

    @Test
    fun earlyStopKeepsOwnershipUntilAcceptanceAndCannotClearTheNextCall() {
        val updates = PayjoinUpdates(payments)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        updates.broadcast()
        updates.update(PayjoinStatus.NoPendingRecord)
        assertSame(start, payments.state)
        assertTrue(payments.pendingFor(origin))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        assertNull(payments.begin(PaymentAttempts.Broadcasting(origin), host))

        payments.accepted(start)
        assertNull(payments.state)
        assertNull(payments.completionFor(origin, "session"))

        val retry = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.rejected(start, warning)
        payments.accepted(start)
        assertSame(retry, payments.state)
    }

    @Test
    fun stoppedInitiationCannotRestartFromLateProgress() {
        val updates = PayjoinUpdates(payments)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        updates.broadcast()
        updates.update(PayjoinStatus.RecoveryRequired("session"))
        updates.update(PayjoinStatus.Settling("session"))
        updates.broadcast()
        assertSame(start, payments.state)
        payments.accepted(start)
        assertNull(payments.state)
        updates.broadcast()
        assertNull(payments.state)
        assertNull(payments.completionFor(origin, "session"))
    }

    @Test
    fun completionOvertakesEarlyStopAndBothLateCallbacks() {
        val updates = PayjoinUpdates(payments)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        updates.broadcast()
        updates.update(PayjoinStatus.RecoveryRequired("session"))
        updates.update(completionFor("session", PayjoinTransactionKind.FALLBACK))
        payments.rejected(start, warning)
        payments.accepted(start)
        val sent = payments.completionFor(origin, "session") as PaymentAttempts.UnsignedSent
        assertSame(PayjoinTransactionKind.FALLBACK, sent.payjoin?.kind)
        assertSame(sent, payments.state)
        assertSame(PaymentAttempts.Handled, payments.completionFor(next, "session"))
    }

    @Test
    fun earlyStopDoesNotReattachTheOrigin() {
        val updates = PayjoinUpdates(payments)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        updates.broadcast()
        payments.taskFinished(host.taskId)
        updates.update(PayjoinStatus.RecoveryRequired("session"))
        assertFalse(payments.pendingFor(origin))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        payments.rejected(start, PaymentFailure.CURRENT_UNRESOLVED)
        val failed = payments.state as PaymentAttempts.Failed
        assertEquals(R.string.send_earlier_unresolved, failed.messageFor(next))
        payments.acknowledge(failed)
        assertNull(payments.state)

        val retry = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        updates.broadcast()
        updates.update(PayjoinStatus.NoPendingRecord)
        payments.taskFinished(host.taskId)
        updates.update(completionFor("session", PayjoinTransactionKind.PROPOSAL))
        payments.accepted(retry)
        assertNull(payments.state)
        assertSame(PaymentAttempts.Handled, payments.completionFor(next, "session"))
    }

    @Test
    fun unrelatedStopAndInitialAbsenceDoNotRetireInitiation() {
        val updates = PayjoinUpdates(payments)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        updates.update(PayjoinStatus.NoPendingRecord)
        updates.broadcast()
        updates.update(PayjoinStatus.RecoveryRequired("other"))
        payments.accepted(start)
        assertEquals("session", (payments.state as PaymentAttempts.Active).session)
        updates.broadcast()
        updates.update(PayjoinStatus.RecoveryRequired("session"))
        assertNull(payments.state)
    }

    private val payments = PaymentAttempts()
    private val origin = UUID.randomUUID()
    private val host = PaymentAttempts.Host(Route.Send(SendRoute.SetAmount("wallet", null)), 41)
    private val next = UUID.randomUUID()
    private val standard = UnsignedPaymentMode.Standard
    private val payjoin =
        UnsignedPaymentMode.Payjoin(
            PayjoinIntent("session", "https://example.invalid/receiver", feeContribution = null),
        )
    private val warning = PaymentFailure.RECORDED

    private fun completionFor(session: String, kind: PayjoinTransactionKind) =
        PayjoinStatus.Completed(session, TxId(NoHandle), kind, feePaid = null)

    @Test
    fun switchedOffRetryKeepsTheRecoveredPaymentAndCannotSendItAgain() {
        val mode = UnsignedPaymentMode.StandardForPayjoin("session")
        val retry = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, mode), host))
        val recovered = completionFor("session", PayjoinTransactionKind.FALLBACK)
        payments.reconcile(recovered)
        payments.rejected(retry, PaymentFailure.CURRENT_UNRESOLVED)

        val sent = payments.completionFor(origin, "session") as PaymentAttempts.Sent
        assertSame(recovered, sent.payjoin)
        payments.acknowledge(sent)
        assertNull(payments.begin(PaymentAttempts.Initiating(origin, mode), host))

        val later = PaymentAttempts.Initiating(next, standard)
        assertSame(later, payments.begin(later, host))
    }

    @Test
    fun detachedSessionCannotShowSuccessOrStartAgainOnFreshVisit() {
        detachedPayjoin()
        val completed = completionFor("session", PayjoinTransactionKind.FALLBACK)
        payments.reconcile(completed)
        assertNull(payments.state)
        assertSame(PaymentAttempts.Handled, payments.completionFor(next, "session"))
        payments.reconcile(PayjoinStatus.NoPendingRecord)
        payments.reconcile(completed)
        assertSame(PaymentAttempts.Handled, payments.completionFor(next, "session"))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, payjoin), host))
        val later = PaymentAttempts.Initiating(next, standard)
        assertSame(later, payments.begin(later, host))
    }

    @Test
    fun matchingSuccessIsVisibleOnlyToItsOwnerUntilAcknowledgedOrRemoved() {
        for (acknowledge in listOf(true, false)) {
            val attempts = PaymentAttempts()
            val start = requireNotNull(attempts.begin(PaymentAttempts.Initiating(origin, payjoin), host))
            attempts.accepted(start)
            val completed = completionFor("session", PayjoinTransactionKind.FALLBACK)
            attempts.reconcile(completed)
            val sent = attempts.completionFor(origin, "session") as PaymentAttempts.UnsignedSent
            assertSame(completed, sent.payjoin)
            assertSame(PaymentAttempts.Handled, attempts.completionFor(next, "session"))

            if (acknowledge) attempts.acknowledge(sent) else attempts.taskFinished(host.taskId)

            attempts.reconcile(completed)
            assertNull(attempts.state)
            assertSame(PaymentAttempts.Handled, attempts.completionFor(origin, "session"))
            assertNull(attempts.begin(PaymentAttempts.Initiating(next, payjoin), host))
        }
    }

    @Test
    fun restoredCompletionIsSpecificToItsSessionAndCannotReplay() {
        val updates = PayjoinUpdates(payments)
        val completed = completionFor("session", PayjoinTransactionKind.PROPOSAL)
        updates.applyRead(updates.beginRead(), completed)
        assertNull(payments.completionFor(next, "other"))
        val restored = payments.completionFor(next, "session") as PaymentAttempts.Restored
        assertSame(completed, restored.payjoin)
        assertNull(payments.begin(PaymentAttempts.Initiating(next, payjoin), host))
        payments.acknowledge(restored)
        updates.update(completed)
        assertSame(PaymentAttempts.Handled, payments.completionFor(next, "session"))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, payjoin), host))
    }

    private fun detachedPayjoin() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.accepted(start)
        payments.reconcile(PayjoinStatus.Negotiating("session", 1uL))
        payments.taskFinished(host.taskId)
        assertFalse(payments.pendingFor(origin))
        assertTrue(payments.state is PaymentAttempts.Active)
    }

    @Test
    fun initialCompletionRetiresOnlyTheMatchingDetachedAttempt() {
        detachedPayjoin()
        val updates = PayjoinUpdates(PaymentAttempts())
        updates.attach(payments)
        assertTrue(payments.state is PaymentAttempts.Active)
        val completion = completionFor("session", PayjoinTransactionKind.FALLBACK)
        updates.applyRead(updates.beginRead(), completion)
        assertNull(payments.state)
        assertNull(payments.completionFor(next))
        val later = PaymentAttempts.Initiating(next, standard)
        assertSame(later, payments.begin(later, host))
    }

    @Test
    fun completionBeforeAttachmentWinsOverLateRead() {
        detachedPayjoin()
        val updates = PayjoinUpdates(PaymentAttempts())
        val read = updates.beginRead()
        val completed = completionFor("session", PayjoinTransactionKind.PROPOSAL)
        updates.update(completed)
        updates.attach(payments)
        updates.applyRead(read, PayjoinStatus.Negotiating("session", 1uL))
        assertSame(completed, updates.status)
        assertNull(payments.state)
    }

    @Test
    fun initialIdleAndUnrelatedSessionEndLeaveTheAttemptPending() {
        detachedPayjoin()
        val updates = PayjoinUpdates(PaymentAttempts())
        updates.applyRead(updates.beginRead(), PayjoinStatus.NoPendingRecord)
        updates.attach(payments)
        assertTrue(payments.state is PaymentAttempts.Active)
        updates.update(PayjoinStatus.Negotiating("other", 1uL))
        updates.update(PayjoinStatus.NoPendingRecord)
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        assertTrue(payments.state is PaymentAttempts.Active)
    }

    @Test
    fun matchingEndBeforeAttachmentSurvivesRepeatedIdle() {
        detachedPayjoin()
        val updates = PayjoinUpdates(PaymentAttempts())
        updates.update(PayjoinStatus.Negotiating("session", 1uL))
        updates.update(PayjoinStatus.NoPendingRecord)
        updates.update(PayjoinStatus.NoPendingRecord)
        updates.attach(payments)
        assertNull(payments.state)
        assertNull(payments.completionFor(next))
    }

    @Test
    fun walletSwitchKeepsPendingCallAndWarningsWithTheirWallet() {
        val sessions = PaymentSessions(CoroutineScope(Dispatchers.Unconfined))
        val sender = sessions.forWallet("sender")
        val start = requireNotNull(sender.attempts.begin(PaymentAttempts.Initiating(origin, standard), host))
        val result = CompletableDeferred<Unit>()
        sender.scope.launch {
            result.await()
            sender.attempts.rejected(start, warning)
        }
        sender.attempts.reconcileOrigin { false }
        sender.warnings.add(TaggedItem(SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT))

        val other = sessions.forWallet("other")
        assertNull(other.attempts.state)
        assertTrue(other.warnings.isEmpty())
        val returned = sessions.forWallet("sender")
        assertNull(returned.attempts.begin(PaymentAttempts.Broadcasting(next), host))
        result.complete(Unit)

        val failure = returned.attempts.state as PaymentAttempts.Failed
        assertSame(warning, failure.cause)
        assertEquals(warning.earlier, failure.messageFor(next))
        assertEquals(SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT, returned.warnings.single().item)
        assertNull(other.attempts.state)
        sessions.reset()
    }

    @Test
    fun invalidationAndResetIsolateLateResultsFromReopenedWallets() {
        val sessions = PaymentSessions(CoroutineScope(Dispatchers.Unconfined))
        val old = sessions.forWallet("sender")
        val other = sessions.forWallet("other")
        val start = requireNotNull(old.attempts.begin(PaymentAttempts.Broadcasting(origin), host))
        val pending = old.scope.launch { awaitCancellation() }
        sessions.invalidate("sender")
        assertTrue(pending.isCancelled)
        assertSame(other, sessions.forWallet("other"))

        val reopened = sessions.forWallet("sender")
        old.attempts.rejected(start, warning)
        old.warnings.add(TaggedItem(SendFlowErrorAlert.PAYJOIN_INPUTS_SPENT))
        assertNull(reopened.attempts.state)
        assertTrue(reopened.warnings.isEmpty())

        val active = reopened.scope.launch { awaitCancellation() }
        sessions.reset()
        assertTrue(active.isCancelled)
        other.warnings.add(TaggedItem(SendFlowErrorAlert.PAYJOIN_UNRESOLVED))
        assertTrue(sessions.forWallet("other").warnings.isEmpty())
        sessions.reset()
    }

    @Test
    fun signedBroadcastRetainsItsTxIdAndExcludesAllOtherAttempts() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Broadcasting(origin), host))
        val txId = TxId(NoHandle)

        assertNull(payments.begin(PaymentAttempts.Broadcasting(origin), host))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        payments.reconcile(PayjoinStatus.Negotiating("other", 1uL))
        payments.reconcile(completionFor("other", PayjoinTransactionKind.PROPOSAL))
        payments.reconcile(PayjoinStatus.NoPendingRecord)
        assertSame(start, payments.state)

        payments.broadcasted(start, txId)
        val result = payments.completionFor(origin) as PaymentAttempts.SignedSent
        assertSame(txId, result.txId)
        assertNull(payments.completionFor(next))
        payments.acknowledge(result)
        assertNull(payments.state)
    }

    @Test
    fun detachedSignedResultCannotReplaceANewerAttempt() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Broadcasting(origin), host))
        payments.taskFinished(host.taskId)
        assertNull(payments.begin(PaymentAttempts.Broadcasting(next), host))
        payments.broadcasted(start, TxId(NoHandle))
        assertNull(payments.state)

        val newer = requireNotNull(payments.begin(PaymentAttempts.Broadcasting(next), host))
        payments.rejected(start, PaymentFailure.SEND_FAILED)
        assertSame(newer, payments.state)
        payments.taskFinished(host.taskId)
        payments.rejected(newer, PaymentFailure.SEND_FAILED)
        val failure = payments.state as PaymentAttempts.Failed
        assertEquals(R.string.send_earlier_failed, failure.messageFor(origin))
        assertEquals(R.string.wallet_send_failed_to_send_transaction, failure.messageFor(next))
        assertNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
    }

    @Test
    fun setupFailureMappingIsLimitedToUnsignedPayjoin() {
        val failure = WalletManagerException.PayjoinSessionException("internal details")
        assertEquals(R.string.send_recovery_not_saved, failure.paymentFailure(payjoin).current)
        assertEquals(R.string.wallet_send_failed_to_send_transaction, failure.paymentFailure(standard).current)
        assertEquals(
            R.string.send_blocked_payjoin_recorded,
            WalletManagerException.PayjoinRecorded().paymentFailure(payjoin).current,
        )
    }

    @Test
    fun payjoinSetupRejectionBelongsOnlyToTheStartingCall() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        val recovery = PaymentFailure.RECOVERY_NOT_SAVED
        payments.rejected(start, recovery)
        val failure = payments.state as PaymentAttempts.Failed
        assertEquals(recovery, failure.cause)
        assertNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))

        payments.acknowledge(failure)
        assertNull(payments.state)
        val retry = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.rejected(start, recovery)
        assertSame(retry, payments.state)

        payments.accepted(retry)
        payments.rejected(start, recovery)
        assertTrue(payments.state is PaymentAttempts.AwaitingSession)
        payments.reconcile(PayjoinStatus.Negotiating("session", 1uL))
        payments.rejected(start, recovery)
        assertTrue(payments.state is PaymentAttempts.Active)
        assertNull(payments.begin(PaymentAttempts.Initiating(origin, standard), host))
    }

    @Test
    fun leavingDoesNotLoseTheWarningOrPermitAnUnacknowledgedRetry() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, standard), host))
        assertTrue(payments.pendingFor(origin))
        assertFalse(payments.pendingFor(next))
        payments.taskFinished(host.taskId)
        assertFalse(payments.pendingFor(origin))
        assertFalse(payments.pendingFor(next))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        payments.rejected(start, warning)
        val failure = payments.state as PaymentAttempts.Failed
        assertEquals(warning, failure.cause)
        assertEquals(R.string.send_blocked_payjoin_recorded, failure.messageFor(origin))
        assertEquals(R.string.send_earlier_recorded, failure.messageFor(next))
        assertEquals(R.string.send_earlier_recorded, failure.messageFor(null))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))

        payments.acknowledge(failure)
        assertNull(payments.state)
        val retry = requireNotNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        assertTrue(payments.pendingFor(next))
        assertFalse(payments.pendingFor(origin))
        payments.rejected(retry, warning)
        val second = payments.state as PaymentAttempts.Failed
        payments.acknowledge(failure)
        assertSame(second, payments.state)
        payments.acknowledge(second)
        assertNull(payments.state)
    }

    @Test
    fun successOnlyBelongsToTheOriginalConfirmationUntilExit() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, standard), host))
        payments.accepted(start)
        assertTrue(payments.completionFor(origin) is PaymentAttempts.Sent)
        assertNull(payments.completionFor(next))
        payments.taskFinished(host.taskId)
        assertNull(payments.state)

        val detached = requireNotNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        payments.taskFinished(host.taskId)
        payments.accepted(detached)
        assertNull(payments.state)
    }

    @Test
    fun acceptedPayjoinWaitsForMatchingCompletion() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.accepted(start)
        assertTrue(payments.state is PaymentAttempts.AwaitingSession)
        payments.reconcile(completionFor("other", PayjoinTransactionKind.PROPOSAL))
        assertNull(payments.completionFor(origin))
        payments.reconcile(PayjoinStatus.Negotiating("session", 1uL))
        assertTrue(payments.state is PaymentAttempts.Active)
        assertNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.reconcile(completionFor("session", PayjoinTransactionKind.FALLBACK))
        val sent = payments.completionFor(origin) as PaymentAttempts.UnsignedSent
        assertSame(PayjoinTransactionKind.FALLBACK, sent.payjoin?.kind)
    }

    @Test
    fun earlySessionStatusCannotBeReplacedByLateInitiationCallback() {
        val updates = PayjoinUpdates(payments)
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        updates.update(PayjoinStatus.Negotiating("session", 1uL))
        payments.accepted(start)
        assertTrue(payments.state is PaymentAttempts.Active)
        updates.update(PayjoinStatus.NoPendingRecord)
        assertNull(payments.state)

        val retry = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, payjoin), host))
        payments.rejected(start, warning)
        assertSame(retry, payments.state)
        payments.rejected(retry, warning)
        assertEquals(warning, (payments.state as PaymentAttempts.Failed).cause)
    }

    @Test
    fun coveredConfirmationDetachesOnlyWhenItsRouteLeaves() {
        val start = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, standard), host))
        payments.reconcileOrigin { it === host }
        assertTrue(payments.pendingFor(origin))
        assertFalse(payments.pendingFor(next))
        payments.reconcileOrigin { false }
        assertFalse(payments.pendingFor(origin))
        assertNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        payments.accepted(start)
        assertNull(payments.state)

        val second = requireNotNull(payments.begin(PaymentAttempts.Initiating(next, standard), host))
        payments.taskFinished(host.taskId + 1)
        payments.accepted(second)
        assertTrue(payments.completionFor(next) is PaymentAttempts.Sent)
        payments.reconcileOrigin { false }
        assertNull(payments.state)

        val third = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, standard), host))
        payments.reconcileOrigin { false }
        payments.rejected(third, warning)
        assertEquals(warning, (payments.state as PaymentAttempts.Failed).cause)
    }

    @Test
    fun finishedTaskCannotClaimSuccessOrDetachItsReplacement() {
        val replacement = PaymentAttempts.Host(host.route, 42)
        val first = requireNotNull(payments.begin(PaymentAttempts.Initiating(origin, standard), host))
        payments.reconcileOrigin { it.route === host.route }
        assertTrue(payments.pendingFor(origin))

        payments.taskFinished(host.taskId)
        assertFalse(payments.pendingFor(origin))
        assertNull(payments.begin(PaymentAttempts.Broadcasting(next), replacement))
        payments.accepted(first)
        assertNull(payments.state)

        val second = requireNotNull(payments.begin(PaymentAttempts.Broadcasting(next), replacement))
        payments.taskFinished(host.taskId)
        assertTrue(payments.pendingFor(next))
        payments.broadcasted(second, TxId(NoHandle))
        assertTrue(payments.completionFor(next) is PaymentAttempts.SignedSent)
        payments.taskFinished(replacement.taskId)
        assertNull(payments.state)
    }
}
