package org.bitcoinppl.cove

import androidx.compose.runtime.mutableStateListOf
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.job
import org.bitcoinppl.cove_core.SendFlowErrorAlert
import org.bitcoinppl.cove_core.types.WalletId

/** Payment state that survives ordinary manager replacement within one app session */
internal class PaymentSession(parent: CoroutineScope) {
    val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext.job))
    val attempts = PaymentAttempts()
    val warnings = mutableStateListOf<TaggedItem<SendFlowErrorAlert>>()
}

/** Only installed managers can join the current session for a wallet */
internal class PaymentSessions(private val parent: CoroutineScope) {
    private val wallets = mutableMapOf<WalletId, PaymentSession>()

    fun forWallet(id: WalletId): PaymentSession = wallets.getOrPut(id) { PaymentSession(parent) }

    fun invalidate(id: WalletId) {
        wallets.remove(id)?.scope?.cancel()
    }

    fun reset() {
        wallets.values.forEach { it.scope.cancel() }
        wallets.clear()
    }
}
