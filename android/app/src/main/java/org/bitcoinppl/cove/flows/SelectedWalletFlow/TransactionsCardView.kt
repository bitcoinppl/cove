package org.bitcoinppl.cove.flows.SelectedWalletFlow

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove_core.FiatOrBtc
import org.bitcoinppl.cove_core.Transaction
import org.bitcoinppl.cove_core.UnsignedTransaction
import org.bitcoinppl.cove_core.WalletScanProgress
import org.bitcoinppl.cove_core.WalletScanStatus

private const val SCAN_PROGRESS_BASIS_POINTS = 10_000f

private fun WalletScanStatus.progressOrNull(): WalletScanProgress? =
    when (this) {
        WalletScanStatus.Idle -> null
        is WalletScanStatus.Scanning -> v1
        is WalletScanStatus.ScanningPendingProgress -> null
    }

private fun WalletScanProgress?.fraction(): Float =
    (this?.progressBasisPoints?.toFloat() ?: 0f) / SCAN_PROGRESS_BASIS_POINTS

@Composable
private fun checkingWalletHistoryMessage(isFirstScan: Boolean): String? {
    if (!isFirstScan) return null

    return stringResource(R.string.checking_wallet_history)
}

@OptIn(ExperimentalFoundationApi::class)
fun LazyListScope.transactionItems(
    transactions: List<Transaction>,
    unsignedTransactions: List<UnsignedTransaction>,
    isScanning: Boolean,
    isFirstScan: Boolean,
    fiatOrBtc: FiatOrBtc,
    sensitiveVisible: Boolean,
    showLabels: Boolean,
    manager: WalletManager,
    app: AppManager,
    primaryText: Color,
    secondaryText: Color,
    dividerColor: Color,
) {
    val hasTransactions = transactions.isNotEmpty() || unsignedTransactions.isNotEmpty()

    // "Transactions" title
    item(key = "txn-title") {
        Text(
            text = stringResource(R.string.title_transactions),
            color = secondaryText,
            fontSize = 15.sp,
            fontWeight = FontWeight.Bold,
            modifier = Modifier.padding(horizontal = 20.dp, vertical = 8.dp),
        )
    }

    val scanProgress = manager.scanStatus.progressOrNull()
    val scanProgressFraction = scanProgress.fraction()
    val isScanProgressVisible = scanProgress != null

    if (isScanning && hasTransactions) {
        item(key = "scanning") {
            if (isScanProgressVisible) {
                TransactionsScanProgressStrip(
                    progressFraction = scanProgressFraction,
                    primaryText = primaryText,
                    secondaryText = secondaryText,
                    modifier =
                        Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 20.dp),
                )
            } else {
                TransactionsScanSpinnerStrip(
                    message = checkingWalletHistoryMessage(isFirstScan),
                    secondaryText = secondaryText,
                    modifier =
                        Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 20.dp),
                )
            }
        }
    }

    // render transactions
    if (hasTransactions) {
        // unsigned transactions first
        itemsIndexed(
            items = unsignedTransactions,
            key = { _, txn -> "unsigned-${txn.id()}" },
        ) { index, unsignedTxn ->
            Column(modifier = Modifier.padding(horizontal = 20.dp)) {
                UnsignedTransactionWidget(
                    txn = unsignedTxn,
                    index = index,
                    primaryText = primaryText,
                    secondaryText = secondaryText,
                    app = app,
                    manager = manager,
                    fiatOrBtc = fiatOrBtc,
                    sensitiveVisible = sensitiveVisible,
                )
                HorizontalDivider(color = dividerColor, thickness = 0.5.dp)
            }
        }

        // regular transactions
        itemsIndexed(
            items = transactions,
            key = { _, txn ->
                when (txn) {
                    is Transaction.Confirmed -> "confirmed-${txn.v1.id()}"
                    is Transaction.Unconfirmed -> "unconfirmed-${txn.v1.id()}"
                }
            },
        ) { index, txn ->
            Column(modifier = Modifier.padding(horizontal = 20.dp)) {
                TransactionItem(
                    txn = txn,
                    index = unsignedTransactions.size + index,
                    manager = manager,
                    app = app,
                    fiatOrBtc = fiatOrBtc,
                    showLabels = showLabels,
                    sensitiveVisible = sensitiveVisible,
                    primaryText = primaryText,
                    secondaryText = secondaryText,
                )
                HorizontalDivider(color = dividerColor, thickness = 0.5.dp)
            }
        }
    } else if (isScanning) {
        item(key = "first-scan-loading") {
            if (isScanProgressVisible) {
                EmptyWalletScanState(
                    scanProgress = scanProgress,
                    progressFraction = scanProgressFraction,
                    primaryText = primaryText,
                    secondaryText = secondaryText,
                    modifier =
                        Modifier
                            .fillMaxWidth()
                            .height(220.dp)
                            .padding(top = 56.dp),
                )
            } else {
                EmptyWalletScanSpinnerState(
                    message = checkingWalletHistoryMessage(isFirstScan),
                    primaryText = primaryText,
                    modifier =
                        Modifier
                            .fillMaxWidth()
                            .height(220.dp)
                            .padding(top = 56.dp),
                )
            }
        }
    } else {
        // empty state
        item(key = "empty-state") {
            Column(
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 20.dp)
                        .padding(top = 20.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Icon(
                    painter =
                        androidx.compose.ui.res
                            .painterResource(R.drawable.icon_currency_bitcoin),
                    contentDescription = null,
                    modifier = Modifier.size(48.dp),
                    tint = secondaryText,
                )
                Spacer(Modifier.height(8.dp))
                Text(
                    text = stringResource(R.string.no_transactions_yet),
                    color = secondaryText,
                    fontWeight = FontWeight.Medium,
                )
                Text(
                    text = stringResource(R.string.go_buy_some_bitcoin),
                    color = secondaryText.copy(alpha = 0.7f),
                    fontSize = 15.sp,
                )
            }
        }
    }

    // bottom spacing
    item(key = "txn-spacer") {
        Spacer(Modifier.height(12.dp))
    }
}

