package org.bitcoinppl.cove

import org.bitcoinppl.cove_core.SendFlowAlertState
import org.bitcoinppl.cove_core.SendFlowException
import org.bitcoinppl.cove_core.SendFlowWarning

fun SendFlowException.localizedTitle(): UiText =
    when (this) {
        is SendFlowException.EmptyAddress,
        is SendFlowException.InvalidAddress,
        is SendFlowException.WrongNetwork,
        -> UiText.resource(R.string.send_alert_invalid_address)
        is SendFlowException.InvalidNumber,
        is SendFlowException.ZeroAmount,
        -> UiText.resource(R.string.send_alert_invalid_amount)
        is SendFlowException.InsufficientFunds,
        is SendFlowException.SpendExceedsBalance,
        is SendFlowException.AmountExceedsBalance,
        is SendFlowException.LockedOutputsSelected,
        is SendFlowException.NoBalance,
        -> UiText.resource(R.string.send_alert_insufficient_funds)
        is SendFlowException.SendBelowDustLimit -> UiText.resource(R.string.send_alert_dust_limit)
        is SendFlowException.FeeRateBelowMinimum -> UiText.resource(R.string.send_alert_fee_below_minimum)
        is SendFlowException.UnableToGetFeeRate -> UiText.resource(R.string.send_alert_unable_get_fee_rate)
        is SendFlowException.UnableToBuildTxn -> UiText.resource(R.string.send_alert_unable_build_transaction)
        is SendFlowException.UnableToGetMaxSend -> UiText.resource(R.string.send_alert_unable_get_max_send)
        is SendFlowException.UnableToSaveUnsignedTransaction ->
            UiText.resource(R.string.send_alert_unable_save_unsigned_transaction)
        is SendFlowException.WalletManager -> UiText.resource(R.string.send_alert_error)
        is SendFlowException.UnableToGetFeeDetails -> UiText.resource(R.string.send_alert_fee_details_error)
    }

// keep the mapping exhaustive so a new Rust case fails to compile until it has native copy
@Suppress("CyclomaticComplexMethod")
fun SendFlowException.localizedMessage(): UiText =
    when (this) {
        is SendFlowException.EmptyAddress -> UiText.resource(R.string.send_message_enter_address)
        is SendFlowException.InvalidNumber -> UiText.resource(R.string.send_message_valid_amount)
        is SendFlowException.ZeroAmount -> UiText.resource(R.string.send_message_zero_amount)
        is SendFlowException.NoBalance -> UiText.resource(R.string.send_message_no_balance)
        is SendFlowException.InvalidAddress -> UiText.resource(R.string.send_message_invalid_address, v1)
        is SendFlowException.WrongNetwork -> UiText.resource(
            R.string.send_message_wrong_network,
            address,
            validFor.localizedDisplayText(),
            current.localizedDisplayText(),
        )
        is SendFlowException.InsufficientFunds -> UiText.resource(R.string.send_message_insufficient_funds)
        is SendFlowException.SpendExceedsBalance ->
            UiText.resource(R.string.send_message_spend_exceeds_balance, shortfallSats.toString())
        is SendFlowException.AmountExceedsBalance ->
            UiText.resource(R.string.send_message_amount_exceeds_balance, excessSats.toString())
        is SendFlowException.LockedOutputsSelected -> UiText.resource(R.string.send_message_locked_outputs_selected)
        is SendFlowException.SendBelowDustLimit -> UiText.resource(R.string.send_message_dust_limit)
        is SendFlowException.FeeRateBelowMinimum -> UiText.resource(R.string.send_message_fee_below_minimum)
        is SendFlowException.UnableToGetFeeRate -> UiText.resource(R.string.send_message_get_fee_rate)
        is SendFlowException.WalletManager -> UiText.resource(R.string.send_message_wallet_manager)
        is SendFlowException.UnableToGetFeeDetails -> UiText.resource(R.string.send_message_fee_details)
        is SendFlowException.UnableToBuildTxn -> UiText.resource(R.string.send_message_build_transaction)
        is SendFlowException.UnableToGetMaxSend -> UiText.resource(R.string.send_message_get_max_send)
        is SendFlowException.UnableToSaveUnsignedTransaction ->
            UiText.resource(R.string.send_message_save_unsigned_transaction)
    }

fun SendFlowAlertState.localizedTitle(): UiText =
    when (this) {
        is SendFlowAlertState.Error -> v1.localizedTitle()
        is SendFlowAlertState.General -> UiText.raw(title)
        is SendFlowAlertState.UnableToLoadFees -> UiText.resource(R.string.send_alert_unable_load_fees)
        is SendFlowAlertState.FeeTooHigh -> UiText.resource(R.string.send_alert_fee_too_high)
        is SendFlowAlertState.FeeEstimateStillLoading -> UiText.resource(R.string.send_alert_fee_still_loading)
        is SendFlowAlertState.Warning -> when (v1) {
            SendFlowWarning.SmallAmount -> UiText.resource(R.string.send_alert_small_amount)
            is SendFlowWarning.HighFee -> UiText.resource(R.string.send_alert_high_fee)
            is SendFlowWarning.VeryHighFee -> UiText.resource(R.string.send_alert_very_high_fee)
        }
        is SendFlowAlertState.UnableToReadLockedCoins -> UiText.resource(R.string.send_alert_unable_read_locked_coins)
        is SendFlowAlertState.BalanceStillLoading -> UiText.resource(R.string.send_alert_balance_still_loading)
    }

fun SendFlowAlertState.localizedMessage(): UiText =
    when (this) {
        is SendFlowAlertState.Error -> v1.localizedMessage()
        is SendFlowAlertState.General -> UiText.raw(message)
        is SendFlowAlertState.UnableToLoadFees -> UiText.resource(R.string.send_message_unable_load_fees)
        is SendFlowAlertState.FeeTooHigh -> UiText.resource(R.string.send_message_fee_too_high)
        is SendFlowAlertState.FeeEstimateStillLoading -> UiText.resource(R.string.send_message_fee_still_loading)
        is SendFlowAlertState.Warning -> when (val warning = v1) {
            SendFlowWarning.SmallAmount -> UiText.resource(R.string.send_message_small_amount)
            is SendFlowWarning.HighFee -> UiText.resource(R.string.send_message_high_fee, warning.percentage)
            is SendFlowWarning.VeryHighFee -> UiText.resource(R.string.send_message_very_high_fee, warning.percentage)
        }
        is SendFlowAlertState.UnableToReadLockedCoins -> UiText.resource(R.string.send_message_unable_read_locked_coins)
        is SendFlowAlertState.BalanceStillLoading -> UiText.resource(R.string.send_message_balance_still_loading)
    }
