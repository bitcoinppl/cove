package org.bitcoinppl.cove.flows.SettingsFlow

import android.content.Intent
import android.net.Uri
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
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
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext

import androidx.compose.ui.res.stringResource
import androidx.compose.ui.tooling.preview.Preview
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.BuildConfig
import org.bitcoinppl.cove.ui.theme.CoveTheme
import org.bitcoinppl.cove.views.MaterialDivider
import org.bitcoinppl.cove.views.MaterialSection
import org.bitcoinppl.cove.views.SectionHeader
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove_core.Database
import org.bitcoinppl.cove_core.GlobalFlagKey
import org.bitcoinppl.cove.displayMessage

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun AboutSettingsScreen(
    app: org.bitcoinppl.cove.AppManager,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val coroutineScope = rememberCoroutineScope()
    var buildTapCount by remember { mutableIntStateOf(0) }
    var showBetaDialog by remember { mutableStateOf(false) }
    var showBetaEnabledDialog by remember { mutableStateOf(false) }
    var showSendDiagnostics by remember { mutableStateOf(false) }
    var showSubmittedDiagnostics by remember { mutableStateOf(false) }
    var sendDiagnosticsSubmitting by remember { mutableStateOf(false) }
    val isInDecoyMode = Auth.isInDecoyMode()
    var submittedDiagnosticsLoadState by remember {
        mutableStateOf<SubmittedDiagnosticsLoadState>(
            SubmittedDiagnosticsLoadState.Loaded(emptyList()),
        )
    }
    var submittedDiagnosticsRefreshId by remember { mutableIntStateOf(0) }
    var submittedDiagnosticsRefreshJob by remember { mutableStateOf<Job?>(null) }
    var isBetaEnabled by remember {
        mutableStateOf(
            Database().globalFlag().getBoolConfig(GlobalFlagKey.BETA_FEATURES_ENABLED)
        )
    }
    var betaError by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(buildTapCount) {
        if (buildTapCount > 0) {
            delay(2000)
            buildTapCount = 0
        }
    }

    fun refreshSubmittedDiagnostics() {
        submittedDiagnosticsRefreshId++
        val refreshId = submittedDiagnosticsRefreshId
        submittedDiagnosticsRefreshJob?.cancel()

        if (Auth.isInDecoyMode()) {
            submittedDiagnosticsLoadState = SubmittedDiagnosticsLoadState.Loaded(emptyList())
            return
        }

        submittedDiagnosticsRefreshJob = coroutineScope.launch {
            val loadState = loadSubmittedDiagnosticsRecords()

            if (refreshId != submittedDiagnosticsRefreshId) {
                return@launch
            }

            submittedDiagnosticsLoadState =
                if (Auth.isInDecoyMode()) {
                    SubmittedDiagnosticsLoadState.Loaded(emptyList())
                } else {
                    loadState
                }
        }
    }

    LaunchedEffect(isInDecoyMode) {
        if (isInDecoyMode) {
            showSubmittedDiagnostics = false
        }

        refreshSubmittedDiagnostics()
    }

    AboutSettingsContent(
        version = BuildConfig.VERSION_NAME,
        buildNumber = BuildConfig.VERSION_CODE.toString(),
        gitCommit = app.gitShortHash,
        gitBranch = app.gitBranch,
        onBack = { app.popRoute() },
        onBuildNumberClick = {
            buildTapCount++
            if (buildTapCount >= 5) {
                buildTapCount = 0
                showBetaDialog = true
            }
        },
        onFeedbackClick = {
            val intent = Intent(Intent.ACTION_SENDTO).apply {
                data = Uri.parse("mailto:feedback@covebitcoinwallet.com")
            }
            context.startActivity(intent)
        },
        showSendDiagnostics = !isInDecoyMode,
        onSendDiagnosticsClick = {
            if (!isInDecoyMode) showSendDiagnostics = true
        },
        showSubmittedDiagnostics =
            !isInDecoyMode && submittedDiagnosticsLoadState.shouldShowAboutEntry,
        submittedDiagnosticsSummary = submittedDiagnosticsSummary(submittedDiagnosticsLoadState),
        onSubmittedDiagnosticsClick = {
            if (!isInDecoyMode && submittedDiagnosticsLoadState.shouldShowAboutEntry) {
                showSubmittedDiagnostics = true
            }
        },
        modifier = modifier,
    )

    if (showBetaDialog) {
        val currentlyEnabled = isBetaEnabled
        AlertDialog(
            onDismissRequest = { showBetaDialog = false },
            title = {
                Text(
                    if (currentlyEnabled) {
                        stringResource(R.string.settings_about_beta_disable_title)
                    } else {
                        stringResource(R.string.settings_about_beta_enable_title)
                    },
                )
            },
            text = {
                Text(
                    if (currentlyEnabled) {
                        stringResource(R.string.settings_about_beta_disable_message)
                    } else {
                        stringResource(R.string.settings_about_beta_enable_message)
                    },
                )
            },
            confirmButton = {
                TextButton(onClick = {
                    val newValue = !currentlyEnabled
                    try {
                        Database().globalFlag().set(GlobalFlagKey.BETA_FEATURES_ENABLED, newValue)
                        isBetaEnabled = newValue
                    } catch (e: Exception) {
                        betaError = "Failed to update beta features: ${e.displayMessage()}"
                    }
                    showBetaDialog = false
                    if (newValue) showBetaEnabledDialog = true
                }) {
                    Text(
                        if (currentlyEnabled) {
                            stringResource(R.string.settings_action_disable)
                        } else {
                            stringResource(R.string.settings_action_enable)
                        },
                    )
                }
            },
            dismissButton = {
                TextButton(onClick = { showBetaDialog = false }) {
                    Text(stringResource(R.string.action_cancel))
                }
            },
        )
    }

    betaError?.let { error ->
        AlertDialog(
            onDismissRequest = { betaError = null },
            title = { Text(stringResource(R.string.settings_security_generic_error_title)) },
            text = { Text(error) },
            confirmButton = {
                TextButton(onClick = { betaError = null }) {
                    Text(stringResource(R.string.btn_ok))
                }
            },
        )
    }

    if (showBetaEnabledDialog) {
        AlertDialog(
            onDismissRequest = {
                showBetaEnabledDialog = false
                app.popRoute()
            },
            title = { Text(stringResource(R.string.settings_about_beta_enabled_title)) },
            text = { Text(stringResource(R.string.settings_about_beta_enabled_message)) },
            confirmButton = {
                TextButton(onClick = {
                    showBetaEnabledDialog = false
                    app.popRoute()
                }) {
                    Text(stringResource(R.string.btn_ok))
                }
            },
        )
    }

    val dismissSendDiagnostics = {
        if (!sendDiagnosticsSubmitting) {
            showSendDiagnostics = false
            refreshSubmittedDiagnostics()
        }
    }

    if (showSendDiagnostics && !isInDecoyMode) {
        FullScreenSettingsModal(
            onDismiss = dismissSendDiagnostics,
            dismissEnabled = !sendDiagnosticsSubmitting,
        ) {
            SendDiagnosticsSheet(
                onDismiss = dismissSendDiagnostics,
                onSubmittingChange = { sendDiagnosticsSubmitting = it },
            )
        }
    }

    val dismissSubmittedDiagnostics = {
        showSubmittedDiagnostics = false
        refreshSubmittedDiagnostics()
    }

    if (showSubmittedDiagnostics && !isInDecoyMode) {
        FullScreenSettingsModal(
            onDismiss = dismissSubmittedDiagnostics,
        ) {
            SubmittedDiagnosticsScreen(
                onDismiss = dismissSubmittedDiagnostics,
                onRecordsChanged = { refreshSubmittedDiagnostics() },
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun AboutSettingsContent(
    version: String,
    buildNumber: String,
    gitCommit: String,
    gitBranch: String,
    onBack: () -> Unit,
    onBuildNumberClick: () -> Unit,
    onFeedbackClick: () -> Unit,
    showSendDiagnostics: Boolean,
    onSendDiagnosticsClick: () -> Unit,
    showSubmittedDiagnostics: Boolean,
    submittedDiagnosticsSummary: String,
    onSubmittedDiagnosticsClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Scaffold(
        modifier =
            modifier
                .fillMaxSize()
                .padding(WindowInsets.safeDrawing.asPaddingValues()),
        topBar = {
            SettingsTopAppBar(
                title = "About",
                onBack = onBack,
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
                SectionHeader(stringResource(R.string.settings_title_app_info), showDivider = false)
                MaterialSection {
                    Column {
                        AboutRow(
                            label = stringResource(R.string.settings_about_version),
                            value = version,
                        )
                        MaterialDivider()
                        AboutRow(
                            label = stringResource(R.string.settings_about_build_number),
                            value = buildNumber,
                            onClick = onBuildNumberClick,
                        )
                        MaterialDivider()
                        AboutRow(
                            label = stringResource(R.string.settings_about_git_commit),
                            value = gitCommit,
                        )
                        if (BuildConfig.DEBUG && gitBranch.isNotBlank()) {
                            MaterialDivider()
                            AboutRow(
                                label = "Git Branch",
                                value = gitBranch,
                            )
                        }
                    }
                }

                SectionHeader(stringResource(R.string.settings_title_support))
                MaterialSection {
                    Column {
                        AboutRow(
                            label = stringResource(R.string.settings_about_feedback),
                            value = "feedback@covebitcoinwallet.com",
                            valueStyle = MaterialTheme.typography.bodySmall,
                            onClick = onFeedbackClick,
                        )
                        if (showSendDiagnostics) {
                            MaterialDivider()
                            AboutRow(
                                label = "Send Diagnostics",
                                onClick = onSendDiagnosticsClick,
                            )
                        }
                        if (showSubmittedDiagnostics) {
                            MaterialDivider()
                            AboutRow(
                                label = "Submitted Diagnostics",
                                value = submittedDiagnosticsSummary,
                                valueStyle = MaterialTheme.typography.bodySmall,
                                onClick = onSubmittedDiagnosticsClick,
                            )
                        }
                    }
                }
            }
        },
    )
}

@Preview(
    name = "About Settings",
    showSystemUi = true,
    widthDp = 393,
    heightDp = 852,
)
@Composable
private fun AboutSettingsScreenPreview() {
    AboutSettingsPreviewContent()
}

@Composable
internal fun AboutSettingsPreviewContent() {
    CoveTheme(darkTheme = false, dynamicColor = false) {
        AboutSettingsContent(
            version = "1.3.0",
            buildNumber = "18",
            gitCommit = "abc1234",
            gitBranch = "fix-lock-unlock",
            onBack = { },
            onBuildNumberClick = { },
            onFeedbackClick = { },
            showSendDiagnostics = true,
            onSendDiagnosticsClick = { },
            showSubmittedDiagnostics = true,
            submittedDiagnosticsSummary = "3 reports",
            onSubmittedDiagnosticsClick = { },
        )
    }
}

private fun diagnosticsReportCountText(count: Int): String =
    if (count == 1) {
        "1 report"
    } else {
        "$count reports"
    }

private val SubmittedDiagnosticsLoadState.shouldShowAboutEntry: Boolean
    get() =
        when (this) {
            SubmittedDiagnosticsLoadState.Loading -> false
            is SubmittedDiagnosticsLoadState.Loaded -> records.isNotEmpty()
            is SubmittedDiagnosticsLoadState.Failed -> true
        }

private fun submittedDiagnosticsSummary(state: SubmittedDiagnosticsLoadState): String =
    when (state) {
        SubmittedDiagnosticsLoadState.Loading -> "Loading"
        is SubmittedDiagnosticsLoadState.Loaded -> diagnosticsReportCountText(state.records.size)
        is SubmittedDiagnosticsLoadState.Failed -> "Unavailable"
    }

@Composable
private fun AboutRow(
    label: String,
    value: String? = null,
    onClick: (() -> Unit)? = null,
    valueStyle: androidx.compose.ui.text.TextStyle = MaterialTheme.typography.bodyLarge,
) {
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .then(
                    if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier,
                )
                .padding(horizontal = 16.dp, vertical = 14.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodyLarge,
        )
        value?.let {
            Text(
                text = it,
                style = valueStyle,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}
