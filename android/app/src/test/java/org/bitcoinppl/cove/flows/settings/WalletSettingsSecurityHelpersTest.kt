package org.bitcoinppl.cove.flows.settings

import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.UiText
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class WalletSettingsSecurityHelpersTest {
    @Test
    fun deletionFlowStopsAfterTheRequiredConfirmationCount() {
        assertNull(deletionFlow(requiredConfirmations = 1u).advance())

        val second = deletionFlow(requiredConfirmations = 2u).advance()
        assertEquals(UiText.resource(R.string.settings_wallet_delete_second_title), second?.title)
        assertNull(second?.advance())

        val third = deletionFlow(requiredConfirmations = 3u).advance()?.advance()
        assertEquals(UiText.resource(R.string.settings_wallet_delete_final_warning_title), third?.title)
        assertNull(third?.advance())
    }

    private fun deletionFlow(requiredConfirmations: UByte): WalletDeletionFlow =
        WalletDeletionFlow.start(
            walletName = "Test Wallet",
            firstMessage = UiText.resource(R.string.wallet_delete_warning_save_extended_private_key),
            requiredConfirmations = requiredConfirmations,
        )
}
