package org.bitcoinppl.cove.flows.SelectedWalletFlow

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.NorthEast
import androidx.compose.material.icons.filled.SouthWest
import androidx.compose.material.icons.filled.Visibility
import androidx.compose.material.icons.filled.VisibilityOff
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.rememberVectorPainter
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.tooling.preview.Preview
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.ui.theme.CoveColor
import org.bitcoinppl.cove.views.BalanceAutoSizeText
import org.bitcoinppl.cove.views.ImageButton
import org.bitcoinppl.cove.views.SideBySideOrStacked
import org.bitcoinppl.cove_core.BalancePresentation
import org.bitcoinppl.cove_core.RustWalletManager
import org.bitcoinppl.cove_core.WalletScanStatus

/**
 * Displays the wallet balance header with primary/secondary amounts and send/receive buttons
 *
 * This matches the iOS WalletBalanceHeaderView component structure
 */
@Composable
fun WalletBalanceHeaderView(
    sensitiveVisible: Boolean,
    primaryAmount: String?,
    secondaryAmount: String?,
    pendingAmount: String? = null,
    balancePresentation: BalancePresentation,
    onToggleUnit: () -> Unit,
    onToggleSensitive: () -> Unit,
    onSend: () -> Unit,
    onSendUnavailable: () -> Unit = {},
    onReceive: () -> Unit,
    isWatchOnly: Boolean = false,
    initialScanIncomplete: Boolean = false,
    balanceUnavailable: Boolean = false,
    modifier: Modifier = Modifier,
) {
    // get status bar height for edge-to-edge display
    val statusBarPadding = WindowInsets.statusBars.asPaddingValues().calculateTopPadding()

    Box(
        modifier =
            modifier
                .fillMaxWidth()
                .background(CoveColor.midnightBlue),
    ) {
        // pattern image overlay on top of blue background (like iOS .brightness(0.1))
        Image(
            painter = painterResource(id = R.drawable.image_chain_code_pattern_horizontal),
            contentDescription = null,
            contentScale = ContentScale.Crop,
            modifier =
                Modifier
                    .fillMaxWidth()
                    .matchParentSize()
                    .alpha(0.5f),
        )

        // content with padding for status bar + TopAppBar overlay (similar to iOS safeAreaInsets.top + 35)
        Column(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .padding(
                        start = 16.dp,
                        end = 16.dp,
                        top = statusBarPadding + 56.dp,
                        bottom = 48.dp,
                    ),
            verticalArrangement = Arrangement.spacedBy(24.dp),
        ) {
            BalanceWidget(
                sensitiveVisible = sensitiveVisible,
                primaryAmount = primaryAmount,
                secondaryAmount = secondaryAmount,
                pendingAmount = pendingAmount,
                balancePresentation = balancePresentation,
                onToggleUnit = onToggleUnit,
                onToggleSensitive = onToggleSensitive,
            )

            SendReceiveButtons(
                onSend = onSend,
                onSendUnavailable = onSendUnavailable,
                onReceive = onReceive,
                isWatchOnly = isWatchOnly,
                initialScanIncomplete = initialScanIncomplete,
                balanceUnavailable = balanceUnavailable,
            )
        }
    }
}

@Composable
internal fun BalanceWidget(
    sensitiveVisible: Boolean,
    primaryAmount: String?,
    secondaryAmount: String?,
    pendingAmount: String? = null,
    balancePresentation: BalancePresentation,
    onToggleUnit: () -> Unit,
    onToggleSensitive: () -> Unit,
) {
    val isHidden = !sensitiveVisible

    Column(
        // tagged apart from the balance text, which a fiat balance without prices replaces with a spinner
        modifier =
            Modifier
                .testTag("selectedWallet.balanceUnitToggle")
                .clickable { onToggleUnit() },
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        AmountDisplay(
            amount = secondaryAmount,
            isHidden = isHidden,
            textContent = { text ->
                Text(
                    text = text,
                    color = Color.White.copy(alpha = balancePresentation.secondaryOpacity.toFloat()),
                    fontSize = 13.sp,
                )
            },
            loadingContent = {
                CircularProgressIndicator(
                    modifier = Modifier.size(12.dp),
                    color = Color.White.copy(alpha = balancePresentation.secondaryOpacity.toFloat()),
                    strokeWidth = 1.5.dp,
                )
            },
        )

        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(modifier = Modifier.weight(1f)) {
                AmountDisplay(
                    amount = primaryAmount,
                    isHidden = isHidden,
                    textContent = { text ->
                        BalanceAutoSizeText(
                            text = text,
                            modifier =
                                Modifier
                                    .padding(end = 12.dp)
                                    .testTag("selectedWallet.balance"),
                            color = Color.White.copy(alpha = balancePresentation.primaryOpacity.toFloat()),
                            baseFontSize = 34.sp,
                            minimumScaleFactor = 0.5f,
                            fontWeight = FontWeight.Bold,
                        )
                    },
                    loadingContent = {
                        CircularProgressIndicator(
                            modifier = Modifier.size(28.dp),
                            color = Color.White.copy(alpha = balancePresentation.primaryOpacity.toFloat()),
                            strokeWidth = 2.dp,
                        )
                    },
                )
            }
            Icon(
                imageVector = if (isHidden) Icons.Filled.VisibilityOff else Icons.Filled.Visibility,
                contentDescription =
                    stringResource(
                        if (isHidden) {
                            R.string.wallet_send_hidden
                        } else {
                            R.string.wallet_send_visible
                        },
                    ),
                tint = Color.White,
                modifier =
                    Modifier
                        .size(24.dp)
                        .clickable { onToggleSensitive() },
            )
        }

        if (pendingAmount != null) {
            AmountDisplay(
                amount = pendingAmount,
                isHidden = isHidden,
                hiddenText = stringResource(R.string.wallet_send_hidden_pending),
                textContent = { text ->
                    Text(
                        text = text,
                        color = Color.White.copy(alpha = balancePresentation.pendingOpacity.toFloat()),
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Medium,
                    )
                },
                loadingContent = {
                    CircularProgressIndicator(
                        modifier = Modifier.size(12.dp),
                        color = Color.White.copy(alpha = balancePresentation.pendingOpacity.toFloat()),
                        strokeWidth = 1.5.dp,
                    )
                },
            )
        }
    }
}

@Composable
private fun AmountDisplay(
    amount: String?,
    isHidden: Boolean,
    hiddenText: String = "••••••",
    textContent: @Composable (String) -> Unit,
    loadingContent: @Composable () -> Unit,
) {
    when {
        isHidden -> textContent(hiddenText)
        amount != null -> textContent(amount)
        else -> loadingContent()
    }
}

@Composable
private fun SendReceiveButtons(
    onSend: () -> Unit,
    onSendUnavailable: () -> Unit = {},
    onReceive: () -> Unit,
    isWatchOnly: Boolean = false,
    initialScanIncomplete: Boolean = false,
    balanceUnavailable: Boolean = false,
) {
    val sendUnavailable = isWatchOnly || initialScanIncomplete || balanceUnavailable
    val receiveUnavailable = balanceUnavailable

    // at large font sizes a label beside the other would shrink or be cut off, so the buttons
    // stack when either label doesn't fit its half
    SideBySideOrStacked(spacing = 16.dp) {
        ImageButton(
            text = stringResource(R.string.btn_send),
            leadingIcon = rememberVectorPainter(Icons.Filled.NorthEast),
            onClick = if (sendUnavailable) onSendUnavailable else onSend,
            colors =
                androidx.compose.material3.ButtonDefaults.buttonColors(
                    containerColor = if (sendUnavailable) Color.Gray else CoveColor.btnPrimary,
                    contentColor = if (sendUnavailable) CoveColor.midnightBlue.copy(alpha = 0.6f) else CoveColor.midnightBlue,
                ),
        )
        ImageButton(
            text = stringResource(R.string.btn_receive),
            leadingIcon = rememberVectorPainter(Icons.Filled.SouthWest),
            onClick = onReceive,
            colors =
                androidx.compose.material3.ButtonDefaults.buttonColors(
                    containerColor = if (receiveUnavailable) Color.Gray else CoveColor.btnPrimary,
                    contentColor = if (receiveUnavailable) CoveColor.midnightBlue.copy(alpha = 0.6f) else CoveColor.midnightBlue,
                ),
            enabled = !receiveUnavailable,
        )
    }
}

@Preview(showBackground = true, backgroundColor = 0xFF0D1B2A)
@Composable
private fun WalletBalanceHeaderViewPreview() {
    WalletBalanceHeaderView(
        sensitiveVisible = true,
        primaryAmount = "1,166,369 SATS",
        secondaryAmount = "$1,351.93",
        balancePresentation = RustWalletManager.previewNewWallet().balancePresentation(WalletScanStatus.Idle),
        onToggleUnit = {},
        onToggleSensitive = {},
        onSend = {},
        onReceive = {},
    )
}

@Preview(showBackground = true, backgroundColor = 0xFF0D1B2A)
@Composable
private fun WalletBalanceHeaderViewHiddenPreview() {
    WalletBalanceHeaderView(
        sensitiveVisible = false,
        primaryAmount = "1,166,369 SATS",
        secondaryAmount = "$1,351.93",
        balancePresentation = RustWalletManager.previewNewWallet().balancePresentation(WalletScanStatus.Idle),
        onToggleUnit = {},
        onToggleSensitive = {},
        onSend = {},
        onReceive = {},
    )
}
