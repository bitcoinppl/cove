package org.bitcoinppl.cove.flows.settings

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.UiText
import androidx.compose.ui.res.stringResource
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.flows.SettingsFlow.SettingsTopAppBar
import org.bitcoinppl.cove.ui.theme.MaterialSpacing
import org.bitcoinppl.cove.views.AutoSizeText
import org.bitcoinppl.cove.views.MainCredentialVerificationDialog
import org.bitcoinppl.cove_core.CloudBackupWalletRecovery
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.SecretExportAccess
import org.bitcoinppl.cove_core.ShutdownAttemptId
import org.bitcoinppl.cove_core.WalletLifecycleFailure
import org.bitcoinppl.cove_core.WalletManagerException
import org.bitcoinppl.cove_core.WalletType
import org.bitcoinppl.cove.displayMessage

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun WalletSettingsScreen(
    app: AppManager,
    manager: WalletManager,
    modifier: Modifier = Modifier,
) {
    val metadata = manager.walletMetadata
    val auth = remember { Auth }
    val lifecycleOwner = LocalLifecycleOwner.current
    var deletionDialog by remember { mutableStateOf<WalletDeletionDialog?>(null) }
    var xprvExportDialog by remember { mutableStateOf<XprvExportDialog?>(null) }
    var xprvCredentialRequest by remember { mutableStateOf<XprvCredentialRequest?>(null) }
    var revealedXprv by remember { mutableStateOf<String?>(null) }
    var accountNumber by remember { mutableStateOf<UInt?>(null) }
    val scope = rememberCoroutineScope()
    // only a confirmed cloud copy can bring the wallet back; Cloud Backup being on is not enough,
    // since a first upload that never confirmed leaves nothing to recover
    val isBackedUpByCloudBackup =
        metadata?.id?.let(app.cloudBackupManager.recovery::wallet) == CloudBackupWalletRecovery.CONFIRMED
    val finalDeleteWarning =
        if (isBackedUpByCloudBackup) {
            WalletDeletionFinalWarning(
                message = UiText.resource(R.string.wallet_delete_confirm_cloud),
                buttonTitle = UiText.resource(R.string.delete),
            )
        } else {
            WalletDeletionFinalWarning(
                message = UiText.resource(R.string.wallet_delete_confirm_no_backup),
                buttonTitle = UiText.resource(R.string.action_delete_forever),
            )
        }

    val deleteFailed = stringResource(R.string.settings_wallet_delete_error_fallback)

    fun deleteWallet(call: WalletDeletionCall) {
        val deletion =
            when (call) {
                WalletDeletionCall.Initial -> app.deleteWalletInOwnerScope(manager)
                is WalletDeletionCall.Retry ->
                    app.retryDeleteWalletInOwnerScope(manager, call.attemptId)
            }

        scope.launch {
            try {
                deletion.await().getOrThrow()
                app.popRoute()
            } catch (e: kotlinx.coroutines.CancellationException) {
                throw e
            } catch (e: Exception) {
                val lifecycle = (e as? WalletManagerException.WalletLifecycle)?.v1
                deletionDialog = if (lifecycle is WalletLifecycleFailure.ShutdownBlocked) {
                    WalletDeletionDialog.ShutdownBlocked(lifecycle.attemptId)
                } else {
                    WalletDeletionDialog.Error(deleteFailed)
                }

                Log.e("WalletSettingsScreen", "failed to delete wallet", e)
            }
        }
    }

    // validate metadata on appear and disappear
    LaunchedEffect(manager) {
        try {
            try {
                manager.validateMetadata()
            } catch (e: kotlinx.coroutines.CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.e("WalletSettingsScreen", "failed to validate wallet metadata", e)
            }
            accountNumber = manager.nonDefaultAccountNumber()
            awaitCancellation()
        } finally {
            withContext(NonCancellable) {
                try {
                    manager.validateMetadata()
                } catch (e: Exception) {
                    Log.e("WalletSettingsScreen", "failed to validate wallet metadata", e)
                }
            }
        }
    }

    DisposableEffect(Unit) {
        onDispose {
            xprvCredentialRequest = null
            revealedXprv = null
        }
    }

    DisposableEffect(lifecycleOwner) {
        val observer =
            LifecycleEventObserver { _, event ->
                if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_STOP) {
                    xprvCredentialRequest = null
                    revealedXprv = null
                    if (xprvExportDialog == XprvExportDialog.Options) {
                        xprvExportDialog = null
                    }
                }
            }
        lifecycleOwner.lifecycle.addObserver(observer)

        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
        }
    }

    // show error if metadata is not available
    if (metadata == null) {
        Box(
            modifier = modifier.fillMaxSize(),
            contentAlignment = Alignment.Center,
        ) {
            Column(horizontalAlignment = Alignment.CenterHorizontally) {
                Text(
                    text = "Failed to load wallet settings",
                    style = MaterialTheme.typography.bodyLarge,
                    color = MaterialTheme.colorScheme.error,
                )
                androidx.compose.foundation.layout
                    .Spacer(modifier = Modifier.height(MaterialSpacing.medium))
                TextButton(onClick = { app.popRoute() }) {
                    Text("Go Back")
                }
            }
        }
        return
    }

    val sensitiveAction =
        when {
            metadata.walletType != WalletType.HOT -> null
            manager.hasRecoveryWords() -> WalletSettingsSensitiveAction.VIEW_RECOVERY_WORDS
            manager.hasXprvSecret() && !auth.isInDecoyMode() ->
                WalletSettingsSensitiveAction.EXPORT_PRIVATE_KEY

            else -> null
        }

    fun performXprvExport(action: XprvExportAction) {
        when (action) {
            XprvExportAction.REVEAL -> {
                try {
                    revealedXprv = manager.exposeXprv()
                } catch (e: Exception) {
                    xprvExportDialog =
                        XprvExportDialog.Error(
                            e.displayMessage("Unable to reveal the private key."),
                        )
                    Log.e("WalletSettingsScreen", "failed to reveal private key", e)
                }
            }

            XprvExportAction.KEY_TELEPORT -> {
                if (!app.startKeyTeleportSend(metadata.id)) {
                    xprvExportDialog =
                        XprvExportDialog.Error(
                            "Finish the active KeyTeleport session before starting another transfer.",
                        )
                }
            }
        }
    }

    fun startXprvExport(action: XprvExportAction) {
        xprvExportDialog = null

        // without an app lock the unlocked session is trusted, so there is no credential to verify;
        // rust fails closed, so an unreadable lock setting still asks
        when (val access = auth.secretExportAccess()) {
            SecretExportAccess.Trusted -> performXprvExport(action)
            is SecretExportAccess.MainCredential ->
                xprvCredentialRequest = XprvCredentialRequest(action, access.lockType)
        }
    }

    LaunchedEffect(auth.sensitiveContentGeneration) {
        xprvCredentialRequest = null
        revealedXprv = null
        if (xprvExportDialog == XprvExportDialog.Options) {
            xprvExportDialog = null
        }
    }

    Scaffold(
        modifier =
            modifier
                .fillMaxSize()
                .padding(WindowInsets.safeDrawing.asPaddingValues()),
        topBar = @Composable {
            SettingsTopAppBar(
                onBack = { app.popRoute() },
                title = {
                    AutoSizeText(
                        text = metadata.name,
                        maxFontSize = 17.sp,
                        minimumScaleFactor = 0.75f,
                        textAlign = TextAlign.Start,
                        modifier = Modifier.fillMaxWidth(),
                    )
                },
            )
        },
        content = { paddingValues ->
            Column(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .verticalScroll(rememberScrollState())
                        .padding(paddingValues),
            ) {
                WalletSettingsInformationSection(
                    manager = manager,
                    metadata = metadata,
                    accountNumber = accountNumber,
                )
                WalletSettingsPreferencesSection(
                    app = app,
                    manager = manager,
                    metadata = metadata,
                )
                WalletSettingsDangerSection(
                    sensitiveAction = sensitiveAction,
                    onSensitiveAction = { action ->
                        when (action) {
                            WalletSettingsSensitiveAction.VIEW_RECOVERY_WORDS ->
                                app.pushRoute(Route.SecretWords(metadata.id))

                            WalletSettingsSensitiveAction.EXPORT_PRIVATE_KEY ->
                                xprvExportDialog = XprvExportDialog.Warning
                        }
                    },
                    onDeleteClick = {
                        deletionDialog =
                            WalletDeletionDialog.Confirmation(
                                WalletDeletionFlow.start(
                                    walletName = metadata.name,
                                    firstMessage = manager.deletionWarningMessage(),
                                    requiredConfirmations = manager.requiredDeletionConfirmations(),
                                ),
                            )
                    },
                )
            }
        },
    )

    WalletSettingsXprvExportDialog(
        dialog = xprvExportDialog,
        onDismiss = { xprvExportDialog = null },
        onContinue = { xprvExportDialog = XprvExportDialog.Options },
        onExport = ::startXprvExport,
    )

    xprvCredentialRequest?.let { request ->
        MainCredentialVerificationDialog(
            lockType = request.lockType,
            onVerified = {
                // a pause can cancel the request before the dialog leaves, so a credential that
                // arrives after that finishes nothing
                if (xprvCredentialRequest === request) {
                    xprvCredentialRequest = null
                    performXprvExport(request.action)
                }
            },
            onCancel = { xprvCredentialRequest = null },
        )
    }

    revealedXprv?.let { xprv ->
        XprvRevealDialog(
            xprv = xprv,
            onDismiss = { revealedXprv = null },
        )
    }

    WalletSettingsDeleteDialog(
        dialog = deletionDialog,
        finalWarning = finalDeleteWarning,
        onDismiss = { deletionDialog = null },
        onConfirm = { flow ->
            val next = flow.advance()
            if (next == null) {
                deletionDialog = null
                deleteWallet(WalletDeletionCall.Initial)
            } else {
                deletionDialog = WalletDeletionDialog.Confirmation(next)
            }
        },
        shutdownBlocked =
            WalletDeletionShutdownBlockedActions(
                onRetry = { attemptId ->
                    deletionDialog = null
                    deleteWallet(WalletDeletionCall.Retry(attemptId))
                },
                onCancel = { attemptId ->
                    app.cancelWalletDeletionAttempt(attemptId)
                    deletionDialog = null
                },
            ),
    )
}

private sealed interface WalletDeletionCall {
    data object Initial : WalletDeletionCall
    data class Retry(val attemptId: ShutdownAttemptId) : WalletDeletionCall
}
