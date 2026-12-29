package org.bitcoinppl.cove

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.view.View
import android.view.WindowManager
import android.widget.Toast
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.fragment.app.FragmentActivity
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.cloudbackup.ForegroundUiBridge
import org.bitcoinppl.cove.cloudbackup.clearCloudBackupDriveAccountBinding
import org.bitcoinppl.cove.nfc.TapCardNfcManager
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove.views.lockaware.AppLockScope
import org.bitcoinppl.cove.views.lockaware.Dialog
import org.bitcoinppl.cove_core.AfterPinAction
import org.bitcoinppl.cove_core.AlertDisplayType
import org.bitcoinppl.cove_core.AppAction
import org.bitcoinppl.cove_core.AppAlertState
import org.bitcoinppl.cove_core.AppInitException
import org.bitcoinppl.cove_core.BootstrapStep
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreInconclusiveReason
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreProvider
import org.bitcoinppl.cove_core.CatastrophicCloudRestoreResult
import org.bitcoinppl.cove_core.CatastrophicRecoveryException
import org.bitcoinppl.cove_core.ColdWalletRoute
import org.bitcoinppl.cove_core.HotWalletRoute
import org.bitcoinppl.cove_core.ImportType
import org.bitcoinppl.cove_core.NewWalletRoute
import org.bitcoinppl.cove_core.NumberOfBip39Words
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.RouteFactory
import org.bitcoinppl.cove_core.SettingsRoute
import org.bitcoinppl.cove_core.TapSignerRoute
import org.bitcoinppl.cove_core.Wallet
import org.bitcoinppl.cove_core.WalletType
import org.bitcoinppl.cove_core.bootstrapProgress
import org.bitcoinppl.cove_core.checkCatastrophicCloudRestoreBackup
import org.bitcoinppl.cove_core.resetBootstrapForRestore
import org.bitcoinppl.cove_core.resetLocalDataForCatastrophicRecovery
import org.bitcoinppl.cove_core.resetLocalDataForCloudRestore

class MainActivity : FragmentActivity() {
    // view-based privacy cover - updates synchronously (unlike Compose state)
    private var privacyCoverView: View? = null
    private var isBootstrapped = false
    private var launchTaskId by kotlin.properties.Delegates.notNull<Int>()
    private var pendingIntent by mutableStateOf<Intent?>(null)
    private var authorizationLauncher: ActivityResultLauncher<IntentSenderRequest>? = null
    private var isPrivacyCoverVisible by mutableStateOf(false)
    private val onboardingManagerViewModel by viewModels<OnboardingManagerViewModel>()
    private val externalKeyTeleportIntents by lazy(LazyThreadSafetyMode.NONE) {
        ExternalKeyTeleportIntentHandler(this)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!isBootstrapped) return
        // only toggle FLAG_SECURE here (invisible to user)
        // privacy cover is handled in onPause/onResume to avoid false positives from internal popups
        if (!hasFocus && Auth.isAuthEnabled) {
            window.setFlags(
                WindowManager.LayoutParams.FLAG_SECURE,
                WindowManager.LayoutParams.FLAG_SECURE,
            )
        } else if (hasFocus && !ScreenSecurity.isSensitiveScreen) {
            window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
        }
    }

    override fun onPause() {
        super.onPause()
        ForegroundUiBridge.pause(this)
        if (!isBootstrapped) return

        Auth.concealSensitiveContent()
        AppManager.getInstance().concealSensitiveKeyTeleportContent()

        // onPause represents an actual activity transition, unlike focus loss from an in-app popup
        privacyCoverView?.visibility = View.VISIBLE
        isPrivacyCoverVisible = true
        window.setFlags(
            WindowManager.LayoutParams.FLAG_SECURE,
            WindowManager.LayoutParams.FLAG_SECURE,
        )
    }

    override fun onResume() {
        super.onResume()
        authorizationLauncher?.let { ForegroundUiBridge.attach(this, it) }
        if (!isBootstrapped) return
        privacyCoverView?.visibility = View.GONE
        isPrivacyCoverVisible = false
        if (!ScreenSecurity.isSensitiveScreen) {
            window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
        }

        val app = AppManager.getInstance()
        app.cloudBackupManager.refreshCloudState()

        // refresh fees and prices in background (30-sec throttle protects against excessive requests)
        // only dispatch if async runtime is ready (initialized in LaunchedEffect)
        if (app.asyncRuntimeReady) {
            // the OS can close built-in Tor's local proxy while the app is in the background, so
            // Tor reopens before the refreshes go through it
            lifecycleScope.launch {
                TorManager.getInstance().reopenIfClosed()
                app.dispatch(AppAction.UpdateFees)
                app.dispatch(AppAction.UpdateFiatPrices)
            }
        }
    }

    override fun onDestroy() {
        if (isFinishing && !isChangingConfigurations) {
            AppManager.onTaskFinished(launchTaskId)
            ForegroundUiBridge.detach(this)
        }
        super.onDestroy()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        // the system can remove the task before onDestroy runs
        launchTaskId = taskId
        pendingIntent = initialExternalIntent(intent, savedInstanceState)
        resetLocalDataForUiTestsIfRequested()
        enableEdgeToEdge(
            statusBarStyle =
                SystemBarStyle.auto(
                    lightScrim = android.graphics.Color.TRANSPARENT,
                    darkScrim = android.graphics.Color.TRANSPARENT,
                ),
            navigationBarStyle =
                SystemBarStyle.auto(
                    lightScrim = android.graphics.Color.TRANSPARENT,
                    darkScrim = android.graphics.Color.TRANSPARENT,
                ),
        )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.isNavigationBarContrastEnforced = false
        }

        authorizationLauncher =
            registerForActivityResult(ActivityResultContracts.StartIntentSenderForResult()) { result ->
                ForegroundUiBridge.handleAuthorizationResult(result)
            }

        // initialize NFC manager with activity context
        TapCardNfcManager.getInstance().initialize(this)

        setContent {
            var bootstrapped by remember { mutableStateOf(false) }
            var bootstrapFailure by remember { mutableStateOf<BootstrapFailure?>(null) }
            var needsCatastrophicRecovery by remember { mutableStateOf(false) }
            var bootstrapAttempt by remember { mutableStateOf(0) }
            var catastrophicRecoveryAttemptId by remember { mutableStateOf(0) }
            var catastrophicCloudRestoreCheckJob by remember { mutableStateOf<Job?>(null) }
            var bdkMigrationWarning by remember { mutableStateOf<String?>(null) }
            var catastrophicCloudRestoreCheck by remember {
                mutableStateOf<CatastrophicCloudRestoreCheck>(CatastrophicCloudRestoreCheck.Idle)
            }

            fun resetCatastrophicCloudRestoreCheck() {
                catastrophicRecoveryAttemptId += 1
                catastrophicCloudRestoreCheckJob?.cancel()
                catastrophicCloudRestoreCheckJob = null
                catastrophicCloudRestoreCheck = CatastrophicCloudRestoreCheck.Idle
            }

            fun resetCatastrophicRecoveryAndRetry(reset: suspend () -> Unit) {
                resetCatastrophicCloudRestoreCheck()
                catastrophicCloudRestoreCheck = CatastrophicCloudRestoreCheck.Checking
                catastrophicCloudRestoreCheckJob = lifecycleScope.launch {
                    val failure =
                        runCatching {
                            reset()
                            resetBootstrapForRestore()
                        }.exceptionOrNull()

                    when (failure) {
                        null -> {
                            bootstrapFailure = null
                            needsCatastrophicRecovery = false
                            bootstrapAttempt += 1
                        }

                        is kotlinx.coroutines.CancellationException -> throw failure

                        is CatastrophicRecoveryException.BackupNotVerified -> {
                            catastrophicCloudRestoreCheck = CatastrophicCloudRestoreCheck.NotVerified
                        }

                        is Exception -> {
                            Log.e(TAG, "[STARTUP] catastrophic recovery failed", failure)
                            needsCatastrophicRecovery = false
                            val message = UiText.resource(R.string.common_remaining_failed_to_reset_local_data)
                            bootstrapFailure = BootstrapFailure.Fatal(message)
                        }

                        else -> throw failure
                    }
                }
            }

            fun continueBootstrapRecovery() {
                try {
                    // preserve local data and markers so bootstrap can continue recovery
                    resetBootstrapForRestore()
                    bootstrapFailure = null
                    needsCatastrophicRecovery = false
                    bootstrapAttempt += 1
                } catch (e: Exception) {
                    Log.e(TAG, "[STARTUP] continuing wallet restore recovery failed", e)
                    bootstrapFailure =
                        BootstrapFailure.Fatal(
                            UiText.resource(R.string.startup_recovery_failed),
                        )
                }
            }

            fun copyStartupDiagnostics(message: String) {
                val report = startupDiagnosticsReport(this, message)
                val clipboard = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                clipboard.setPrimaryClip(ClipData.newPlainText("Cove diagnostics", report))
                // Android 13+ shows its own clipboard confirmation chip
                if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
                    Toast.makeText(
                        this,
                        getString(R.string.common_remaining_diagnostics_copied),
                        Toast.LENGTH_SHORT,
                    ).show()
                }
            }

            fun shareStartupDiagnostics(message: String) {
                val report = startupDiagnosticsReport(this, message)
                val intent =
                    Intent(Intent.ACTION_SEND).apply {
                        type = "text/plain"
                        putExtra(Intent.EXTRA_SUBJECT, getString(R.string.common_remaining_startup_diagnostics_subject))
                        putExtra(Intent.EXTRA_TEXT, report)
                    }
                runCatching {
                    startActivity(Intent.createChooser(intent, getString(R.string.common_remaining_share_diagnostics)))
                }.onFailure { error ->
                    Log.w(TAG, "[STARTUP] failed to share diagnostics", error)
                }
            }

            fun contactStartupSupport() {
                val intent =
                    Intent(Intent.ACTION_SENDTO).apply {
                        data = Uri.parse("mailto:feedback@covebitcoinwallet.com")
                        putExtra(Intent.EXTRA_SUBJECT, "Cove startup recovery")
                    }
                runCatching { startActivity(intent) }.onFailure { error ->
                    Log.w(TAG, "[STARTUP] failed to open support email", error)
                }
            }

            fun checkCloudBackupBeforeCatastrophicReset() {
                if (!needsCatastrophicRecovery) {
                    return
                }

                catastrophicRecoveryAttemptId += 1
                val attemptId = catastrophicRecoveryAttemptId
                catastrophicCloudRestoreCheckJob?.cancel()
                catastrophicCloudRestoreCheck = CatastrophicCloudRestoreCheck.Checking
                catastrophicCloudRestoreCheckJob = lifecycleScope.launch {
                    try {
                        val result =
                            checkCatastrophicCloudRestoreBackup(
                                CatastrophicCloudRestoreProvider.GOOGLE_DRIVE,
                            )

                        if (catastrophicRecoveryAttemptId != attemptId || !needsCatastrophicRecovery) {
                            return@launch
                        }

                        catastrophicCloudRestoreCheck =
                            CatastrophicCloudRestoreCheck.Complete(result)
                    } catch (error: kotlinx.coroutines.CancellationException) {
                        throw error
                    } catch (error: Throwable) {
                        if (catastrophicRecoveryAttemptId != attemptId || !needsCatastrophicRecovery) {
                            return@launch
                        }

                        Log.w(TAG, "[STARTUP] failed to check cloud backup before catastrophic reset", error)
                        catastrophicCloudRestoreCheck =
                            CatastrophicCloudRestoreCheck.Complete(
                                CatastrophicCloudRestoreResult.Inconclusive(
                                    CatastrophicCloudRestoreProvider.GOOGLE_DRIVE,
                                    CatastrophicCloudRestoreInconclusiveReason.UNKNOWN,
                                ),
                            )
                    } finally {
                        if (catastrophicRecoveryAttemptId == attemptId) {
                            catastrophicCloudRestoreCheckJob = null
                        }
                    }
                }
            }

            if (!bootstrapped && needsCatastrophicRecovery) {
                CatastrophicRecoveryView(
                    cloudRestoreCheck = catastrophicCloudRestoreCheck,
                    onRestoreFromCloud = {
                        checkCloudBackupBeforeCatastrophicReset()
                    },
                    onConfirmRestoreFromCloud = {
                        resetCatastrophicRecoveryAndRetry {
                            resetLocalDataForCloudRestore()
                            CoveApplication.disabledRelays.clear()
                        }
                    },
                    onDismissRestoreFromCloud = {
                        resetCatastrophicCloudRestoreCheck()
                    },
                    onWipeLocalData = {
                        resetCatastrophicRecoveryAndRetry { resetLocalDataAndDriveBindingForCatastrophicRecovery() }
                    },
                    onContactSupport = {
                        val intent =
                            Intent(Intent.ACTION_SENDTO).apply {
                                data = Uri.parse("mailto:feedback@covebitcoinwallet.com")
                            }
                        runCatching { startActivity(intent) }.onFailure { error ->
                            Log.w(TAG, "[STARTUP] failed to open support email", error)
                        }
                    },
                )
                return@setContent
            }

            if (!bootstrapped) {
                if (bootstrapFailure == null) {
                    var showSpinner by remember { mutableStateOf(false) }
                    var splashStatus by remember { mutableStateOf<String?>(null) }
                    var encryptionProgress by remember { mutableStateOf<Float?>(null) }

                    SplashLoadingView(
                        showSpinner = showSpinner,
                        statusMessage = splashStatus,
                        progress = encryptionProgress,
                    )

                    LaunchedEffect(Unit) {
                        delay(SPINNER_DELAY_MS)
                        showSpinner = true
                    }

                    LaunchedEffect(bootstrapAttempt) {
                        fun completeBootstrap(warning: String? = null) {
                            splashStatus = null
                            encryptionProgress = null
                            (application as CoveApplication).onBootstrapComplete()
                            val appInstance = AppManager.getInstance()
                            appInstance.asyncRuntimeReady = true

                            // refresh persisted cloud state after bootstrap so returning users discover
                            // cloud-only and other backups before opening Cloud Backup settings
                            appInstance.cloudBackupManager.syncPersistedState()

                            runCatching {
                                appInstance.cloudBackupManager.resumePendingCloudUploadVerification()
                            }.onFailure { error ->
                                Log.w(TAG, "[STARTUP] resumePendingCloudUploadVerification failed before startup routing", error)
                            }

                            isBootstrapped = true
                            bootstrapped = true
                            bdkMigrationWarning = warning

                            // non-blocking — initData preloads caches and prices but is not
                            // required for core functionality, failures are logged but not surfaced to the user
                            this@MainActivity.lifecycleScope.launch {
                                appInstance.initData()
                                Log.d(TAG, "[STARTUP] initData completed")
                            }
                        }

                        val warning: String?

                        try {
                            warning = runBootstrapWithWatchdog(this@MainActivity) { status, progress ->
                                splashStatus = status
                                encryptionProgress = progress
                            }
                        } catch (e: BootstrapTimeoutException) {
                            val step = bootstrapProgress()

                            if (step == BootstrapStep.COMPLETE) {
                                // BDK migration retries every launch, so any lost warning will surface next time
                                Log.w(TAG, "[STARTUP] bootstrap completed despite timeout — migration warning (if any) was lost and will retry on next launch")
                                completeBootstrap()
                            } else {
                                Log.e(TAG, "[STARTUP] bootstrap timed out, last step: $step")
                                bootstrapFailure =
                                    BootstrapFailure.Fatal(
                                        UiText.resource(R.string.common_remaining_startup_timeout_error),
                                    )
                            }

                            return@LaunchedEffect
                        } catch (e: kotlinx.coroutines.CancellationException) {
                            throw e
                        } catch (e: Exception) {
                            val step = bootstrapProgress()
                            if (step == BootstrapStep.COMPLETE) {
                                Log.w(TAG, "[STARTUP] bootstrap completed despite error — treating as success", e)
                                completeBootstrap()
                            } else if (e is AppInitException.AlreadyCalled) {
                                Log.e(TAG, "[STARTUP] bootstrap already called at step: $step", e)
                            } else if (e is AppInitException.Cancelled) {
                                Log.e(TAG, "[STARTUP] bootstrap cancelled at step: $step", e)
                            } else {
                                Log.e(TAG, "[STARTUP] bootstrap failed at step: $step", e)
                            }

                            when (val failure = classifyBootstrapFailure(e)) {
                                BootstrapFailure.CatastrophicRecovery -> {
                                    resetCatastrophicCloudRestoreCheck()
                                    bootstrapFailure = null
                                    needsCatastrophicRecovery = true
                                }

                                BootstrapFailure.RecoveryRequired -> {
                                    bootstrapFailure = failure
                                }

                                is BootstrapFailure.KeychainUnavailable -> {
                                    bootstrapFailure = failure
                                }

                                is BootstrapFailure.Fatal -> {
                                    bootstrapFailure = failure
                                }
                            }
                            return@LaunchedEffect
                        }

                        completeBootstrap(warning)
                    }
                } else {
                    val failure = bootstrapFailure ?: return@setContent
                    when (failure) {
                        BootstrapFailure.CatastrophicRecovery -> {
                            // catastrophic recovery is rendered above and returns before this branch
                            SplashLoadingView(showSpinner = false)
                        }

                        BootstrapFailure.RecoveryRequired -> {
                            BootstrapRecoveryView(
                                copy = BootstrapRecoveryCopy(BootstrapFailure.RecoveryRequired.message),
                                onContinue = { continueBootstrapRecovery() },
                                onCopyDiagnostics = {
                                    copyStartupDiagnostics(BootstrapFailure.RecoveryRequired.message)
                                },
                                onShareDiagnostics = {
                                    shareStartupDiagnostics(BootstrapFailure.RecoveryRequired.message)
                                },
                                onContactSupport = { contactStartupSupport() },
                            )
                        }

                        is BootstrapFailure.KeychainUnavailable -> {
                            // the keychain failed before storage was touched, so a clean bootstrap is safe to rerun
                            BootstrapRecoveryView(
                                copy =
                                    BootstrapRecoveryCopy(
                                        message = failure.message,
                                        title = "Secure Storage Locked",
                                        actionLabel = "Try Again",
                                        footer = KEYCHAIN_UNAVAILABLE_FOOTER,
                                    ),
                                onContinue = { continueBootstrapRecovery() },
                                onCopyDiagnostics = { copyStartupDiagnostics(failure.diagnosticsMessage) },
                                onShareDiagnostics = { shareStartupDiagnostics(failure.diagnosticsMessage) },
                                onContactSupport = { contactStartupSupport() },
                            )
                        }

                        is BootstrapFailure.Fatal -> {
                            val message = failure.message.asString()
                            BootstrapErrorView(
                                errorMessage = message,
                                onCopyDiagnostics = { copyStartupDiagnostics(message) },
                                onShareDiagnostics = { shareStartupDiagnostics(message) },
                            )
                        }
                    }
                }
                return@setContent
            }

            val app = remember { AppManager.getInstance() }
            val auth = remember { AuthManager.getInstance() }

            // dialogs and sheets open windows above the lock screen, so everything shown after
            // bootstrap, including the migration warning, reads the lock from this scope
            AppLockScope(auth) {
                if (bdkMigrationWarning != null && auth.wipePresentationState != WipePresentationState.Running) {
                    AlertDialog(
                        onDismissRequest = { bdkMigrationWarning = null },
                        title = { Text(stringResource(R.string.common_remaining_encryption_migration_issue_title)) },
                        text = {
                            Text(
                                stringResource(R.string.common_remaining_encryption_migration_issue_message)
                            )
                        },
                        confirmButton = {
                            TextButton(onClick = { bdkMigrationWarning = null }) { Text("OK") }
                        },
                    )
                }

                val snackbarHostState = remember { SnackbarHostState() }
                var startupMode by remember {
                    mutableStateOf(resolveStartupMode(app.needsOnboarding))
                }
                LaunchedEffect(app.needsOnboarding) {
                    startupMode = resolveStartupMode(app.needsOnboarding)
                }

                LaunchedEffect(startupMode, pendingIntent) {
                    if (startupMode != StartupMode.READY) return@LaunchedEffect
                    val incoming = pendingIntent ?: return@LaunchedEffect
                    pendingIntent = null

                    if (!ScanManager.getInstance().handlePaymentIntent(incoming)) {
                        externalKeyTeleportIntents.handle(incoming)
                    }
                }

                val onboardingManager =
                    remember(startupMode) {
                        if (startupMode == StartupMode.ONBOARDING) {
                            onboardingManagerViewModel.manager(app)
                        } else {
                            null
                        }
                    }

                MainActivityAppShell(
                    app = app,
                    auth = auth,
                    snackbarHostState = snackbarHostState,
                    startupMode = startupMode,
                    onboardingManager = onboardingManager,
                    isPrivacyCoverVisible = isPrivacyCoverVisible,
                ) {
                    app.cloudBackupManager.syncPersistedState()
                    onboardingManagerViewModel.release()
                    startupMode = StartupMode.READY
                }
            }
        }

        // create view-based privacy cover overlay (synchronous updates, no Compose race condition)
        privacyCoverView = setupPrivacyCover()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        pendingIntent?.takeIf { it.action == Intent.ACTION_VIEW }?.let {
            outState.putParcelable(PENDING_VIEW, it.cloneFilter())
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        pendingIntent = intent
    }

    private fun resetLocalDataForUiTestsIfRequested() {
        if (!BuildConfig.DEBUG || !intent.getBooleanExtra(UI_TEST_RESET_DATA_EXTRA, false)) return

        intent.removeExtra(UI_TEST_RESET_DATA_EXTRA)

        try {
            resetLocalDataAndDriveBindingForCatastrophicRecovery()
            resetBootstrapForRestore()
        } catch (e: Exception) {
            Log.e(TAG, "failed to reset local data for UI tests", e)
        }
    }

    private fun resetLocalDataAndDriveBindingForCatastrophicRecovery() {
        resetLocalDataForCatastrophicRecovery()
        CoveApplication.disabledRelays.clear()
        clearCloudBackupDriveAccountBinding(this)
    }

    companion object {
        /** Delay before showing the loading spinner, in milliseconds.
         *  Prevents a distracting spinner flash when bootstrap completes quickly */
        const val SPINNER_DELAY_MS = 100L
        private const val UI_TEST_RESET_DATA_EXTRA = "org.bitcoinppl.cove.uitest.RESET_DATA"
        private const val TAG = "MainActivity"
    }
}

private const val PENDING_VIEW = "org.bitcoinppl.cove.pendingView"

/** Android retains the original launch intent even after Cove has handled it */
internal fun initialExternalIntent(launch: Intent, savedState: Bundle?): Intent? =
    when {
        savedState != null -> savedState.getParcelable(PENDING_VIEW, Intent::class.java)
        launch.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0 -> null
        else -> launch
    }
