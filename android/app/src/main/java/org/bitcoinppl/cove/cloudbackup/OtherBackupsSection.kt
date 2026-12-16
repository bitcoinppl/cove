package org.bitcoinppl.cove.cloudbackup

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Key
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.ui.theme.caption
import org.bitcoinppl.cove.views.MaterialDivider
import org.bitcoinppl.cove.views.MaterialSection
import org.bitcoinppl.cove.views.MaterialSettingsItem
import org.bitcoinppl.cove.views.SectionHeader
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove_core.CloudBackupInventoryIncompleteReason
import org.bitcoinppl.cove_core.CloudBackupManagerAction
import org.bitcoinppl.cove_core.CloudBackupOtherBackupsControl
import org.bitcoinppl.cove_core.CloudBackupOtherBackupsSection
import org.bitcoinppl.cove_core.CloudBackupOtherBackupsState
import org.bitcoinppl.cove_core.CloudBackupOutcomeTarget
import org.bitcoinppl.cove_core.CloudBackupScreen
import org.bitcoinppl.cove_core.CloudBackupScreenAction
import org.bitcoinppl.cove_core.CloudBackupVerificationSource
import org.bitcoinppl.cove_core.OtherBackupsOperation


/**
 * Backup sets made with another passkey, or why Cove couldn't check for them, with the controls
 * Rust names for the section
 */
@Composable
internal fun OtherBackupsSection(
    manager: CloudBackupManager,
    screen: CloudBackupScreen,
    section: CloudBackupOtherBackupsSection,
) {
    when (val state = section.state) {
        CloudBackupOtherBackupsState.NotChecked,
        CloudBackupOtherBackupsState.Checking,
        -> Unit
        is CloudBackupOtherBackupsState.LoadFailed ->
            OtherBackupsLoadFailedSection(manager, screen, state.reason, section.controls)
        is CloudBackupOtherBackupsState.Loaded ->
            if (state.summary.namespaceCount > 0u) {
                OtherBackupsLoadedSection(
                    namespaceCount = state.summary.namespaceCount.toInt(),
                    walletCount = state.summary.walletCount.toInt(),
                    passkeySuffixes = state.summary.passkeyHints.map { it.nameSuffix },
                    operation = section.operation,
                    controls = section.controls,
                    manager = manager,
                    screen = screen,
                )
            }
    }
}

@Composable
private fun OtherBackupsLoadFailedSection(
    manager: CloudBackupManager,
    screen: CloudBackupScreen,
    reason: CloudBackupInventoryIncompleteReason,
    controls: List<CloudBackupOtherBackupsControl>,
) {
    CloudBackupTitledContentSection(title = "Backups with Another Key") {
        Column(
            modifier = Modifier.padding(horizontal = 14.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            ErrorInlineMessage(cloudBackupOtherBackupsFailureMessage(reason))
            controls.forEach { control ->
                when (control) {
                    CloudBackupOtherBackupsControl.CHECK_AGAIN -> OtherBackupsCheckAgain(manager, screen)
                    // Rust names these only for a loaded list, whose section holds their dialogs
                    CloudBackupOtherBackupsControl.RECOVER,
                    CloudBackupOtherBackupsControl.DELETE,
                    -> Unit
                }
            }
        }
    }
}

@Composable
private fun OtherBackupsCheckAgain(
    manager: CloudBackupManager,
    screen: CloudBackupScreen,
) {
    CloudBackupActionButton(
        screen = screen,
        action = CloudBackupScreenAction.REFRESH_DETAIL,
        title = "Check Again",
        onDispatch = manager::dispatch,
        onClick = { manager.dispatch(CloudBackupManagerAction.RefreshDetail) },
    )
}

@Composable
private fun OtherBackupsLoadedSection(
    namespaceCount: Int,
    walletCount: Int,
    passkeySuffixes: List<String>,
    operation: OtherBackupsOperation,
    controls: List<CloudBackupOtherBackupsControl>,
    manager: CloudBackupManager,
    screen: CloudBackupScreen,
) {
    var showRecoverConfirmation by remember { mutableStateOf(false) }
    var showDeleteConfirmation by remember { mutableStateOf(false) }
    var showFinalDeleteConfirmation by remember { mutableStateOf(false) }
    var recoveryResult by remember { mutableStateOf<OtherBackupsRecoveryResult?>(null) }
    val isRecovering = operation is OtherBackupsOperation.Recovering
    val isDeleting = operation is OtherBackupsOperation.Deleting
    val isOperating = isRecovering || isDeleting
    val recover = screen.actions.lookup(CloudBackupScreenAction.RECOVER_OTHER_BACKUPS)
    val delete = screen.actions.lookup(CloudBackupScreenAction.DELETE_OTHER_BACKUPS)
    val blocker = LocalCloudBackupPresentationCoordinator.current

    LaunchedEffect(operation) {
        if (operation is OtherBackupsOperation.Recovered) {
            recoveryResult =
                OtherBackupsRecoveryResult(
                    walletsRestored = operation.walletsRestored.toInt(),
                    walletsFailed = operation.walletsFailed.toInt(),
                )
        }
    }

    DisposableEffect(
        blocker,
        showRecoverConfirmation,
        showDeleteConfirmation,
        showFinalDeleteConfirmation,
        recoveryResult,
        isOperating,
    ) {
        val isBlocked =
            showRecoverConfirmation ||
                showDeleteConfirmation ||
                showFinalDeleteConfirmation ||
                recoveryResult != null ||
                isOperating
        blocker?.setBlocker(CloudBackupPresentationBlocker.CLOUD_BACKUP_DETAIL_DIALOG, isBlocked)
        onDispose {
            blocker?.setBlocker(CloudBackupPresentationBlocker.CLOUD_BACKUP_DETAIL_DIALOG, false)
        }
    }

    SectionHeader("Backups with Another Key", modifier = Modifier.padding(horizontal = 16.dp))
    MaterialSection(modifier = Modifier.padding(horizontal = 16.dp)) {
        Column {
            val backupSetText =
                pluralStringResource(R.plurals.cloud_backup_backup_set_count, namespaceCount, namespaceCount)
            val walletText =
                pluralStringResource(R.plurals.cloud_backup_wallet_count, walletCount, walletCount)
            Text(
                text =
                    stringResource(
                        R.string.cloud_backup_other_summary,
                        backupSetText,
                        otherPasskeyLabel(passkeySuffixes),
                        walletText,
                    ),
                style = MaterialTheme.typography.caption,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 12.dp),
            )

            controls.forEach { control ->
                when (control) {
                    CloudBackupOtherBackupsControl.RECOVER ->
                        recover?.let { availability ->
                            MaterialDivider()
                            MaterialSettingsItem(
                                title = if (isRecovering) {
                                    stringResource(R.string.cloud_backup_other_recover_progress)
                                } else {
                                    stringResource(R.string.cloud_backup_other_recover_button)
                                },
                                subtitle = availability.subtitle(
                                    stringResource(R.string.cloud_backup_other_recover_subtitle),
                                ),
                                onClick = if (!availability.isAvailable) null else {
                                    { showRecoverConfirmation = true }
                                },
                                modifier =
                                    Modifier
                                        .cloudBackupActionEnabled(availability.isAvailable)
                                        .testTag(CloudBackupTags.action(CloudBackupScreenAction.RECOVER_OTHER_BACKUPS)),
                                leadingContent = {
                                    if (isRecovering) {
                                        CircularProgressIndicator(modifier = Modifier.width(20.dp).height(20.dp))
                                    } else {
                                        Icon(Icons.Default.Key, contentDescription = null)
                                    }
                                },
                            )
                        }

                    CloudBackupOtherBackupsControl.DELETE ->
                        delete?.let { availability ->
                            MaterialDivider()
                            MaterialSettingsItem(
                                title = if (isDeleting) {
                                    stringResource(R.string.cloud_backup_other_delete_progress)
                                } else {
                                    stringResource(R.string.cloud_backup_other_delete_button)
                                },
                                subtitle = availability.subtitle(
                                    stringResource(R.string.cloud_backup_other_delete_subtitle),
                                ),
                                onClick = if (!availability.isAvailable) null else {
                                    { showDeleteConfirmation = true }
                                },
                                titleColor = MaterialTheme.colorScheme.error,
                                modifier =
                                    Modifier
                                        .cloudBackupActionEnabled(availability.isAvailable)
                                        .testTag(CloudBackupTags.action(CloudBackupScreenAction.DELETE_OTHER_BACKUPS)),
                                leadingContent = {
                                    if (isDeleting) {
                                        CircularProgressIndicator(modifier = Modifier.width(20.dp).height(20.dp))
                                    } else {
                                        Icon(Icons.Default.Delete, contentDescription = null)
                                    }
                                },
                            )
                        }

                    CloudBackupOtherBackupsControl.CHECK_AGAIN -> OtherBackupsCheckAgain(manager, screen)
                }
            }

            if (operation is OtherBackupsOperation.Failed) {
                MaterialDivider()
                ErrorInlineMessage(
                    stringResource(R.string.cloud_backup_other_operation_failed),
                    modifier = Modifier.padding(16.dp),
                )
            }

            CloudBackupLastOutcomeNote(
                outcome = screen.lastOutcome,
                target = CloudBackupOutcomeTarget.Action(CloudBackupScreenAction.RECOVER_OTHER_BACKUPS),
                onDispatch = manager::dispatch,
            )
            CloudBackupLastOutcomeNote(
                outcome = screen.lastOutcome,
                target = CloudBackupOutcomeTarget.Action(CloudBackupScreenAction.DELETE_OTHER_BACKUPS),
                onDispatch = manager::dispatch,
            )
        }
    }

    if (showRecoverConfirmation) {
        AlertDialog(
            onDismissRequest = { showRecoverConfirmation = false },
            title = { Text(stringResource(R.string.cloud_backup_other_recover_confirm_title)) },
            text = {
                Text(stringResource(R.string.cloud_backup_other_recover_confirm_message))
            },
            confirmButton = {
                TextButton(
                    enabled = recover?.isAvailable == true,
                    modifier = Modifier.testTag(CloudBackupTags.confirm(CloudBackupScreenAction.RECOVER_OTHER_BACKUPS)),
                    onClick = {
                        showRecoverConfirmation = false
                        manager.dispatch(CloudBackupManagerAction.RecoverOtherBackups)
                    },
                ) { Text(stringResource(R.string.settings_action_try_passkey)) }
            },
            dismissButton = {
                TextButton(onClick = { showRecoverConfirmation = false }) {
                    Text(stringResource(R.string.action_cancel))
                }
            },
        )
    }

    recoveryResult?.let { result ->
        AlertDialog(
            onDismissRequest = { recoveryResult = null },
            title = { Text(stringResource(R.string.cloud_backup_other_recovered_title)) },
            text = { Text(otherBackupsRecoveryMessage(result)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        recoveryResult = null
                        manager.dispatch(
                            CloudBackupManagerAction.StartVerification(
                                CloudBackupVerificationSource.CLOUD_BACKUP_DETAIL,
                            ),
                        )
                    },
                ) { Text(stringResource(R.string.settings_action_verify_current_passkey)) }
            },
            dismissButton = {
                TextButton(onClick = { recoveryResult = null }) { Text(stringResource(R.string.btn_done)) }
            },
        )
    }

    if (showDeleteConfirmation) {
        AlertDialog(
            onDismissRequest = { showDeleteConfirmation = false },
            title = { Text("Delete Backups with Another Key?") },
            text = { Text(stringResource(R.string.cloud_backup_other_delete_confirm_message)) },
            confirmButton = {
                TextButton(
                    enabled = delete?.isAvailable == true,
                    onClick = {
                        showDeleteConfirmation = false
                        showFinalDeleteConfirmation = true
                    },
                ) { Text(stringResource(R.string.settings_action_continue)) }
            },
            dismissButton = {
                TextButton(onClick = { showDeleteConfirmation = false }) {
                    Text(stringResource(R.string.action_cancel))
                }
            },
        )
    }

    if (showFinalDeleteConfirmation) {
        AlertDialog(
            onDismissRequest = { showFinalDeleteConfirmation = false },
            title = { Text(stringResource(R.string.cloud_backup_other_final_delete_title)) },
            text = { Text(stringResource(R.string.cloud_backup_other_final_delete_message)) },
            confirmButton = {
                TextButton(
                    enabled = delete?.isAvailable == true,
                    modifier = Modifier.testTag(CloudBackupTags.confirm(CloudBackupScreenAction.DELETE_OTHER_BACKUPS)),
                    onClick = {
                        showFinalDeleteConfirmation = false
                        manager.dispatch(CloudBackupManagerAction.DeleteOtherBackups)
                    },
                ) { Text(stringResource(R.string.delete)) }
            },
            dismissButton = {
                TextButton(onClick = { showFinalDeleteConfirmation = false }) {
                    Text(stringResource(R.string.action_cancel))
                }
            },
        )
    }
}

private data class OtherBackupsRecoveryResult(
    val walletsRestored: Int,
    val walletsFailed: Int,
)

@Composable
private fun otherBackupsRecoveryMessage(result: OtherBackupsRecoveryResult): String =
    buildList {
        add(
            pluralStringResource(
                R.plurals.cloud_backup_other_recovered_wallets,
                result.walletsRestored,
                result.walletsRestored,
            ),
        )
        add(stringResource(R.string.cloud_backup_other_recovered_message_suffix))
        if (result.walletsFailed > 0) {
            add(
                pluralStringResource(
                    R.plurals.cloud_backup_other_unrecovered_wallets,
                    result.walletsFailed,
                    result.walletsFailed,
                ),
            )
        }
    }.joinToString(" ")

@Composable
private fun otherPasskeyLabel(suffixes: List<String>): String =
    when (suffixes.size) {
        0 -> stringResource(R.string.cloud_backup_other_passkey_different)
        1 -> stringResource(R.string.cloud_backup_other_passkey_named, suffixes.first())
        else -> stringResource(
            R.string.cloud_backup_other_passkeys_list,
            suffixes.joinToString(", ") { "($it)" },
        )
    }
