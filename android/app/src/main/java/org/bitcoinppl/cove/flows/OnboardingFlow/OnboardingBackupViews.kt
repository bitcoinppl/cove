package org.bitcoinppl.cove.flows.OnboardingFlow

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CloudDownload
import androidx.compose.material.icons.filled.Description
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.Wallet
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay

import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.cloudbackup.CloudBackupManager
import org.bitcoinppl.cove.cloudbackup.CloudBackupPendingEnableRecoveryContent
import org.bitcoinppl.cove_core.OnboardingBranch

@Composable
internal fun OnboardingCreatingWalletView(
    onContinue: () -> Unit,
) {
    var didAdvance by remember { mutableStateOf(false) }

    OnboardingBackground {
        Column(
            modifier =
                Modifier
                    .fillMaxSize()
                    .padding(horizontal = 28.dp, vertical = 18.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            OnboardingStatusHero(
                icon = Icons.Default.Wallet,
                pulse = true,
            )

            Spacer(modifier = Modifier.size(40.dp))

            Text(
                text = stringResource(R.string.onboarding_creating_wallet_title),
                color = Color.White,
                style = MaterialTheme.typography.headlineSmall,
                fontWeight = FontWeight.SemiBold,
                textAlign = TextAlign.Center,
            )

            Spacer(modifier = Modifier.size(12.dp))

            Text(
                text = stringResource(R.string.onboarding_creating_wallet_subtitle),
                color = OnboardingTextSecondary,
                style = MaterialTheme.typography.bodyMedium,
                textAlign = TextAlign.Center,
            )

            Spacer(modifier = Modifier.size(16.dp))

            CircularProgressIndicator(color = Color.White)
        }
    }

    LaunchedEffect(Unit) {
        if (didAdvance) return@LaunchedEffect
        delay(900)
        if (didAdvance) return@LaunchedEffect
        didAdvance = true
        onContinue()
    }
}

@Composable
internal fun OnboardingBackupWalletView(
    branch: OnboardingBranch?,
    secretWordsSaved: Boolean,
    cloudBackupEnabled: Boolean,
    wordCount: Int,
    onShowWords: () -> Unit,
    onEnableCloudBackup: () -> Unit,
    onContinue: () -> Unit,
) {
    val title =
        if (branch == OnboardingBranch.EXCHANGE) {
            stringResource(R.string.onboarding_backup_wallet_before_funding)
        } else {
            stringResource(R.string.onboarding_backup_wallet_title)
        }
    val subtitle =
        if (branch == OnboardingBranch.EXCHANGE) {
            stringResource(R.string.onboarding_backup_wallet_before_funding_subtitle)
        } else {
            stringResource(R.string.onboarding_backup_wallet_subtitle)
        }

    OnboardingPromptScreen(
        icon = Icons.Default.Lock,
        title = title,
        subtitle = subtitle,
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
            OnboardingStatusCard(
                title = stringResource(R.string.onboarding_save_recovery_words),
                subtitle = stringResource(R.string.onboarding_recovery_words_offline_subtitle, wordCount),
                actionTitle =
                    if (secretWordsSaved) {
                        stringResource(R.string.onboarding_saved)
                    } else {
                        stringResource(R.string.onboarding_show_words)
                    },
                icon = Icons.Default.Description,
                isComplete = secretWordsSaved,
                onClick = onShowWords,
                modifier = Modifier.testTag("onboarding.secretWords"),
            )
            OnboardingStatusCard(
                title = stringResource(R.string.onboarding_enable_cloud_backup),
                subtitle = stringResource(R.string.onboarding_cloud_backup_subtitle),
                actionTitle =
                    if (cloudBackupEnabled) {
                        stringResource(R.string.onboarding_enabled)
                    } else {
                        stringResource(R.string.onboarding_enable)
                    },
                icon = Icons.Default.CloudDownload,
                isComplete = cloudBackupEnabled,
                onClick = onEnableCloudBackup,
                modifier = Modifier.testTag("onboarding.cloudBackup.prompt"),
            )
        }

        Spacer(modifier = Modifier.size(16.dp))

        OnboardingPrimaryButton(
            text = stringResource(R.string.settings_action_continue),
            onClick = onContinue,
            modifier = Modifier.testTag("onboarding.continue"),
            enabled = secretWordsSaved || cloudBackupEnabled,
        )
    }
}

@Composable
internal fun ReportOnboardingCloudBackupEnabled(
    backupManager: CloudBackupManager,
    onEnabled: () -> Unit,
) {
    var didReportEnabled by remember { mutableStateOf(false) }

    LaunchedEffect(backupManager.enableCompletion?.id, backupManager.screen.body) {
        if (didReportEnabled) return@LaunchedEffect

        val completion = backupManager.enableCompletion
        if (completion != null && isOnboardingCloudBackupEnableCompletion(completion.item)) {
            backupManager.consumeEnableCompletion(completion)
            didReportEnabled = true
            onEnabled()
            return@LaunchedEffect
        }

        val readiness = backupManager.onboardingEnableCompletionReadiness()
        if (
            didReportEnabled ||
            !shouldCompleteOnboardingCloudBackupFromPersistedState(readiness)
        ) {
            return@LaunchedEffect
        }

        didReportEnabled = true
        onEnabled()
    }
}

@Composable
internal fun OnboardingCloudBackupPresentationContent(
    presentation: OnboardingCloudBackupStepPresentation,
    branch: OnboardingBranch?,
    actions: OnboardingCloudBackupStepActions,
) {
    when (presentation) {
        is OnboardingCloudBackupStepPresentation.PendingEnableRecovery -> {
            CloudBackupPendingEnableRecoveryContent(
                recovery = presentation.recovery,
                cleanup = presentation.cleanup,
                onConfirmCleanup = {
                    routeOnboardingCloudBackupRecoveryIntent(
                        OnboardingCloudBackupRecoveryIntent.REMOVE_INCOMPLETE_SETUP,
                        dispatch = actions.dispatch,
                        onSkip = actions.onSkip,
                    )
                },
                onCancel = {
                    routeOnboardingCloudBackupRecoveryIntent(
                        OnboardingCloudBackupRecoveryIntent.SKIP,
                        dispatch = actions.dispatch,
                        onSkip = actions.onSkip,
                    )
                },
            )
        }

        OnboardingCloudBackupStepPresentation.Enable -> {
            OnboardingCloudBackupEnableContent(
                branch = branch,
                onEnable = actions.onEnable,
                onSkip = actions.onSkip,
            )
        }
    }
}

