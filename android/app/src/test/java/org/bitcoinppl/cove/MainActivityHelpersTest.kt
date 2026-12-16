package org.bitcoinppl.cove

import android.content.Intent
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreInconclusiveReason
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreProvider
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreResult
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class MainActivityHelpersTest {
    @Test
    fun catastrophicRestoreBackupFoundHasNoFailureMessage() {
        assertNull(CatastrophicCloudRestoreResult.BackupFound.localizedFailureMessage())
    }

    @Test
    fun catastrophicRestoreAuthorizationRequiredMessageNamesProvider() {
        val message =
            CatastrophicCloudRestoreResult.Inconclusive(
                provider = CatastrophicCloudRestoreProvider.GOOGLE_DRIVE,
                reason = CatastrophicCloudRestoreInconclusiveReason.AUTHORIZATION_REQUIRED,
            ).localizedFailureMessage()

        assertEquals(
            UiText.resource(
                R.string.common_remaining_cloud_backup_authorization_required,
                UiText.resource(R.string.common_remaining_google_drive),
            ),
            message,
        )
    }

    @Test
    fun catastrophicRestoreUnreadableBackupErrorUsesLocalizedMessage() {
        val message = CatastrophicCloudRestoreResult.Unreadable.localizedFailureMessage()

        assertEquals(
            UiText.resource(R.string.common_remaining_cloud_backup_unreadable),
            message,
        )
    }

    @Test
    fun actionViewRequiresTheEnabledKeyTeleportAlias() {
        assertTrue(
            shouldAcceptExternalKeyTeleportIntent(
                action = Intent.ACTION_VIEW,
                componentClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasEnabled = true,
            ),
        )
        assertFalse(
            shouldAcceptExternalKeyTeleportIntent(
                action = Intent.ACTION_VIEW,
                componentClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasEnabled = false,
            ),
        )
        assertFalse(
            shouldAcceptExternalKeyTeleportIntent(
                action = Intent.ACTION_VIEW,
                componentClassName = MainActivity::class.java.name,
                keyTeleportAliasClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasEnabled = true,
            ),
        )
    }

    @Test
    fun actionSendRequiresTheEnabledKeyTeleportAlias() {
        assertFalse(
            shouldAcceptExternalKeyTeleportIntent(
                action = Intent.ACTION_SEND,
                componentClassName = MainActivity::class.java.name,
                keyTeleportAliasClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasEnabled = false,
            ),
        )
        assertFalse(
            shouldAcceptExternalKeyTeleportIntent(
                action = Intent.ACTION_SEND,
                componentClassName = MainActivity::class.java.name,
                keyTeleportAliasClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasEnabled = true,
            ),
        )
        assertTrue(
            shouldAcceptExternalKeyTeleportIntent(
                action = Intent.ACTION_SEND,
                componentClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasClassName = KEY_TELEPORT_ALIAS,
                keyTeleportAliasEnabled = true,
            ),
        )
    }

    @Test
    fun repeatedExternalLinkIsSkippedOnlyWhileItsFlowIsAlive() {
        assertTrue(
            shouldSkipHandledExternalIntent(
                signatureMatches = true,
                hasActiveKeyTeleportFlow = true,
            ),
        )
        assertFalse(
            shouldSkipHandledExternalIntent(
                signatureMatches = true,
                hasActiveKeyTeleportFlow = false,
            ),
        )
        assertFalse(
            shouldSkipHandledExternalIntent(
                signatureMatches = false,
                hasActiveKeyTeleportFlow = true,
            ),
        )
    }

    private companion object {
        const val KEY_TELEPORT_ALIAS = "org.bitcoinppl.cove.KeyTeleportLinkActivity"
    }
}
