package org.bitcoinppl.cove.flows.OnboardingFlow

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.AccountBalance
import androidx.compose.material.icons.filled.AutoAwesome
import androidx.compose.material.icons.filled.CloudOff
import androidx.compose.material.icons.filled.CurrencyBitcoin
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.PhoneIphone
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material.icons.filled.WifiOff
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.ui.theme.CoveColor
import org.bitcoinppl.cove_core.OnboardingStorageSelection

@Composable
internal fun OnboardingWelcomeScreen(
    errorMessage: String?,
    onContinue: () -> Unit,
) {
    OnboardingPromptScreen(
        icon = Icons.Default.AutoAwesome,
        title = stringResource(R.string.onboarding_welcome_title),
        subtitle = stringResource(R.string.onboarding_welcome_subtitle),
    ) {
        if (errorMessage != null) {
            OnboardingInlineMessage(text = errorMessage)
            Spacer(modifier = Modifier.size(14.dp))
        }

        OnboardingPrimaryButton(
            text = stringResource(R.string.onboarding_get_started),
            onClick = onContinue,
            modifier = Modifier.testTag("onboarding.getStarted"),
        )
    }
}

@Composable
internal fun OnboardingBitcoinChoiceScreen(
    errorMessage: String?,
    onRestoreFromCoveBackup: () -> Unit,
    onNewHere: () -> Unit,
    onHasBitcoin: () -> Unit,
) {
    OnboardingPromptScreen(
        icon = Icons.Default.CurrencyBitcoin,
        title = stringResource(R.string.onboarding_bitcoin_choice_title),
        subtitle = stringResource(R.string.onboarding_bitcoin_choice_subtitle),
    ) {
        if (errorMessage != null) {
            OnboardingInlineMessage(text = errorMessage)
            Spacer(modifier = Modifier.size(14.dp))
        }

        Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
            OnboardingChoiceCard(
                title = stringResource(R.string.onboarding_new_here_title),
                subtitle = stringResource(R.string.onboarding_new_here_subtitle),
                icon = Icons.Default.AutoAwesome,
                onClick = onNewHere,
                modifier = Modifier.testTag("onboarding.bitcoinChoice.new"),
            )
            OnboardingChoiceCard(
                title = stringResource(R.string.onboarding_have_bitcoin_title),
                subtitle = stringResource(R.string.onboarding_have_bitcoin_subtitle),
                icon = Icons.Default.Download,
                onClick = onHasBitcoin,
                modifier = Modifier.testTag("onboarding.bitcoinChoice.existing"),
            )

            OnboardingCloudRestoreChoiceSection(
                onClick = onRestoreFromCoveBackup,
                dividerModifier = Modifier.testTag("onboarding.bitcoinChoice.restoreDivider"),
                cardModifier = Modifier.testTag("onboarding.bitcoinChoice.restore"),
            )
        }
    }
}

@Composable
internal fun OnboardingRestoreUnavailableScreen(
    onCheckAgain: () -> Unit,
    onContinue: () -> Unit,
    onBack: () -> Unit,
) {
    OnboardingPromptScreen(
        icon = Icons.Default.CloudOff,
        title = "Nothing visible yet",
        subtitle =
            "On a new Android device, your Cove backup may take time to become visible in Google Drive. " +
                "Make sure you're signed in to the same Google account and can use the same " +
                "passkey provider, then check again.",
        onBack = onBack,
    ) {
        OnboardingPrimaryButton(
            text = "Check Again",
            onClick = onCheckAgain,
        )

        Spacer(modifier = Modifier.size(14.dp))

        OnboardingSecondaryButton(
            text = "Continue Setup",
            onClick = onContinue,
        )
    }
}

@Composable
internal fun OnboardingRestoreOfflineScreen(
    onContinue: () -> Unit,
    onBack: () -> Unit,
) {
    OnboardingPromptScreen(
        icon = Icons.Default.WifiOff,
        title = stringResource(R.string.onboarding_offline_title),
        subtitle = stringResource(R.string.onboarding_offline_subtitle),
        onBack = onBack,
    ) {
        OnboardingPrimaryButton(
            text = stringResource(R.string.onboarding_continue_without_cloud_restore),
            onClick = onContinue,
        )
    }
}

@Composable
internal fun OnboardingStorageChoiceScreen(
    errorMessage: String?,
    onRestoreFromCoveBackup: () -> Unit,
    onSelectStorage: (OnboardingStorageSelection) -> Unit,
    onBack: () -> Unit,
) {
    OnboardingPromptScreen(
        icon = Icons.Default.Storage,
        title = stringResource(R.string.onboarding_storage_title),
        subtitle = stringResource(R.string.onboarding_storage_subtitle),
        onBack = onBack,
    ) {
        if (errorMessage != null) {
            OnboardingInlineMessage(text = errorMessage)
            Spacer(modifier = Modifier.size(14.dp))
        }

        Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
            OnboardingChoiceCard(
                title = stringResource(R.string.onboarding_storage_exchange_title),
                subtitle = stringResource(R.string.onboarding_storage_exchange_subtitle),
                icon = Icons.Default.AccountBalance,
                onClick = { onSelectStorage(OnboardingStorageSelection.EXCHANGE) },
                modifier = Modifier.testTag("onboarding.storage.exchange"),
            )
            OnboardingChoiceCard(
                title = stringResource(R.string.onboarding_storage_hardware_title),
                subtitle = stringResource(R.string.onboarding_storage_hardware_subtitle),
                icon = Icons.Default.Security,
                onClick = { onSelectStorage(OnboardingStorageSelection.HARDWARE_WALLET) },
                modifier = Modifier.testTag("onboarding.storage.hardware"),
            )
            OnboardingChoiceCard(
                title = stringResource(R.string.onboarding_storage_software_title),
                subtitle = stringResource(R.string.onboarding_storage_software_subtitle),
                icon = Icons.Default.PhoneIphone,
                onClick = { onSelectStorage(OnboardingStorageSelection.SOFTWARE_WALLET) },
                modifier = Modifier.testTag("onboarding.storage.software"),
            )
            OnboardingCloudRestoreChoiceSection(
                onClick = onRestoreFromCoveBackup,
                showDivider = false,
                title = stringResource(R.string.onboarding_storage_restore_title),
                subtitle = stringResource(R.string.onboarding_storage_restore_subtitle),
                cardModifier = Modifier.testTag("onboarding.storage.restore"),
            )
        }
    }
}

@Composable
private fun OnboardingCloudRestoreChoiceSection(
    onClick: () -> Unit,
    dividerModifier: Modifier = Modifier,
    cardModifier: Modifier = Modifier,
    showDivider: Boolean = true,
    title: String? = null,
    subtitle: String? = null,
) {
    Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
        if (showDivider) {
            OnboardingChoiceDivider(modifier = dividerModifier)
        }

        OnboardingCloudRestoreChoiceCard(
            onClick = onClick,
            modifier = cardModifier,
            title = title,
            subtitle = subtitle,
        )
    }
}

@Composable
private fun OnboardingChoiceDivider(modifier: Modifier = Modifier) {
    Box(
        modifier =
            modifier
                .fillMaxWidth()
                .height(1.dp)
                .background(CoveColor.coveLightGray.copy(alpha = 0.16f)),
    )
}
