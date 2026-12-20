package org.bitcoinppl.cove

import androidx.annotation.StringRes
import org.bitcoinppl.cove_core.UnsignedPaymentMode
import org.bitcoinppl.cove_core.WalletManagerException

/** A direct payment rejection can outlive the confirmation that submitted it */
internal enum class PaymentFailure(
    @StringRes val current: Int,
    @StringRes val earlier: Int,
) {
    RECORDED(R.string.send_blocked_payjoin_recorded, R.string.send_earlier_recorded),
    UNRESOLVED(R.string.send_blocked_payjoin_unresolved, R.string.send_earlier_unresolved),
    INPUTS_SPENT(R.string.send_blocked_payjoin_inputs_spent, R.string.send_earlier_inputs_spent),
    RECOVERY_NOT_SAVED(R.string.send_recovery_not_saved, R.string.send_earlier_recovery_not_saved),
    SEND_FAILED(R.string.wallet_send_failed_to_send_transaction, R.string.send_earlier_failed),
}

internal fun Exception.paymentFailure(mode: UnsignedPaymentMode? = null): PaymentFailure =
    when {
        this is WalletManagerException.PayjoinRecorded -> PaymentFailure.RECORDED
        this is WalletManagerException.PayjoinUnresolved -> PaymentFailure.UNRESOLVED
        this is WalletManagerException.PayjoinInputsSpent -> PaymentFailure.INPUTS_SPENT
        mode is UnsignedPaymentMode.Payjoin && this is WalletManagerException.PayjoinSessionException ->
            PaymentFailure.RECOVERY_NOT_SAVED

        else -> PaymentFailure.SEND_FAILED
    }
