package org.bitcoinppl.cove.flows.SelectedWalletFlow

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.LocalOverscrollFactory
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Menu
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.QrCode2
import androidx.compose.material.icons.filled.Warning
import androidx.compose.material3.CenterAlignedTopAppBar
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.tooling.preview.Preview
import androidx.compose.ui.tooling.preview.PreviewParameter
import androidx.compose.ui.tooling.preview.PreviewParameterProvider
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.flows.SendFlow.Common.PayjoinPendingBanner
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.flows.SendFlow.PendingSendErrorDialog
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.flows.FeeBumpFlow.FeeBumpHost
import org.bitcoinppl.cove.initialScanActive
import org.bitcoinppl.cove.initialScanIncomplete
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.ui.theme.CoveColor
import org.bitcoinppl.cove.ui.theme.ForceLightStatusBarIcons
import org.bitcoinppl.cove.views.AutoSizeText
import org.bitcoinppl.cove.views.BitcoinShieldIcon
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove.views.lockaware.DropdownMenu
import org.bitcoinppl.cove_core.FiatOrBtc
import org.bitcoinppl.cove_core.HotWalletRoute
import org.bitcoinppl.cove_core.NewWalletRoute
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.RouteFactory
import org.bitcoinppl.cove_core.SettingsRoute
import org.bitcoinppl.cove_core.Transaction
import org.bitcoinppl.cove_core.WalletErrorAlert
import org.bitcoinppl.cove_core.WalletLedgerState
import org.bitcoinppl.cove_core.WalletLoadState
import org.bitcoinppl.cove_core.WalletManagerAction
import org.bitcoinppl.cove_core.WalletManagerException
import org.bitcoinppl.cove_core.WalletScanStatus
import org.bitcoinppl.cove_core.WalletSettingsRoute
import org.bitcoinppl.cove_core.WalletType
import org.bitcoinppl.cove_core.types.WalletId
import java.util.concurrent.atomic.AtomicBoolean

@Preview(showBackground = true, backgroundColor = 0xFF0D1B2A)
@Composable
private fun SelectedWalletFunctionalPreview(
    @PreviewParameter(SelectedWalletPreviewModeProvider::class) isDarkList: Boolean,
) {
    SelectedWalletScreen(
        onBack = {},
        onSend = {},
        onReceive = {},
        onQrCode = {},
        onMore = {},
        isDarkList = isDarkList,
        manager = remember { WalletManager.previewNew() },
        app = remember { AppManager.getInstance() },
    )
}

private class SelectedWalletPreviewModeProvider : PreviewParameterProvider<Boolean> {
    override val values: Sequence<Boolean> = sequenceOf(false, true)
}

internal fun canRefreshSelectedWallet(
    loadState: WalletLoadState,
    scanStatus: WalletScanStatus,
    ledgerState: WalletLedgerState,
): Boolean =
    when {
        loadState is WalletLoadState.Loading -> false
        ledgerState.initialScanActive -> false
        else -> scanStatus == WalletScanStatus.Idle
    }

@OptIn(ExperimentalMaterial3Api::class, ExperimentalFoundationApi::class)
@Composable
fun SelectedWalletScreen(
    onBack: () -> Unit,
    canGoBack: Boolean = false,
    onSend: () -> Unit,
    onSendUnavailable: () -> Unit = {},
    onReceive: () -> Unit,
    onQrCode: () -> Unit,
    onMore: () -> Unit,
    isDarkList: Boolean,
    manager: WalletManager,
    app: AppManager,
    // Cloud Backup being on hides the words reminder, even before the wallet's first upload
    // confirms, since a reminder that flashes on a new wallet and then goes away confuses more
    // than it protects; a failed upload shows on the Cloud Backup row in Settings instead
    isCloudBackupOn: Boolean = app.cloudBackupManager.recovery.configured,
    snackbarHostState: SnackbarHostState = remember { SnackbarHostState() },
) {
    val actualWalletName = manager.walletMetadata?.name ?: stringResource(R.string.wallet_send_default_wallet_name)
    val spendableBalance = manager.balance.spendable()
    val actualSatsAmount = manager.displayAmount(spendableBalance, showUnit = true)

    val actualSatsPending =
        remember(manager.balance, manager.walletMetadata?.selectedUnit) {
            val pending = manager.balance.untrustedPending()
            manager.displayAmountPendingFmt(pending)
        }

    val fiatBalance =
        remember(manager.balance, app.prices) {
            manager.amountInFiatCached(spendableBalance)?.let { fiat ->
                manager.displayFiatAmount(fiat)
            }
        }

    val fiatBalancePending =
        remember(manager.balance, app.prices) {
            val pending = manager.balance.untrustedPending()
            manager.amountInFiatCached(pending)?.let { fiat ->
                manager.displayFiatAmountPendingFmt(fiat, withSuffix = true)
            }
        }

    val unsignedTransactions = manager.unsignedTransactions

    LaunchedEffect(manager) {
        try {
            manager.validateMetadata()
        } catch (e: kotlinx.coroutines.CancellationException) {
            throw e
        } catch (e: WalletManagerException) {
            Log.e("SelectedWalletScreen", "failed to validate wallet metadata", e)
        }
    }

    // use Material Design system colors for native Android feel
    val listBg = MaterialTheme.colorScheme.background
    val listCard = MaterialTheme.colorScheme.surface
    val primaryText = MaterialTheme.colorScheme.onSurface
    val secondaryText = MaterialTheme.colorScheme.onSurfaceVariant
    val dividerColor = MaterialTheme.colorScheme.outlineVariant

    // track scroll state with gradual fade over 1/6 of screen height
    val listState = rememberLazyListState()
    val configuration = LocalConfiguration.current
    val screenHeightPx = with(LocalDensity.current) { configuration.screenHeightDp.dp.toPx() }
    val fadeThreshold = screenHeightPx / 6f

    // calculate scroll progress (0.0 to 1.0) for gradual TopAppBar fade
    val scrollProgress =
        if (listState.firstVisibleItemIndex > 0) {
            1f
        } else {
            (listState.firstVisibleItemScrollOffset / fadeThreshold).coerceIn(0f, 1f)
        }
    val isScrolled = scrollProgress > 0f

    // pull-to-refresh state
    var isRefreshing by remember { mutableStateOf(false) }
    val isRefreshInProgress = remember { AtomicBoolean(false) }
    val scope = rememberCoroutineScope()

    // state for wallet name rename dropdown
    var showRenameMenu by remember { mutableStateOf(false) }
    val showsShieldIcon =
        manager.walletMetadata?.walletType == WalletType.COLD ||
            manager.walletMetadata?.walletType == WalletType.XPUB_ONLY
    val isWatchOnly = manager.walletMetadata?.walletType == WalletType.WATCH_ONLY

    // force white status bar icons for midnight blue background
    ForceLightStatusBarIcons()

    when (manager.errorAlert?.item) {
        WalletErrorAlert.NODE_CONNECTION_FAILED ->
            NodeConnectionFailedAlert(
                onChangeNode = {
                    manager.errorAlert = null
                    app.pushRoutes(RouteFactory().nestedSettings(SettingsRoute.Node))
                },
                onDismiss = { manager.errorAlert = null },
            )

        // android never sets NoBalance here, the send flow shows its own no-balance alert
        WalletErrorAlert.NO_BALANCE,
        null,
        -> Unit
    }

    // a resumed payment can fail after its confirmation screen is gone
    PendingSendErrorDialog(manager)

    // long press, the delayed icon and the Speed Up sheet open over the wallet
    FeeBumpHost(app = app, walletManager = manager) {
        Scaffold(
            containerColor = listBg,
            topBar = {
                CenterAlignedTopAppBar(
                    modifier =
                        Modifier.clickable {
                            scope.launch {
                                listState.animateScrollToItem(0)
                            }
                        },
                    colors =
                        TopAppBarDefaults.topAppBarColors(
                            // gradual fade from transparent to midnight blue based on scroll progress
                            containerColor = CoveColor.midnightBlue.copy(alpha = scrollProgress),
                            titleContentColor = Color.White,
                            actionIconContentColor = Color.White,
                            navigationIconContentColor = Color.White,
                        ),
                    title = {
                        Box {
                            Row(
                                modifier =
                                    Modifier
                                        .combinedClickable(
                                            onClick = {
                                                scope.launch {
                                                    listState.animateScrollToItem(0)
                                                }
                                            },
                                            onLongClick = { showRenameMenu = true },
                                        ).padding(vertical = 8.dp, horizontal = 16.dp)
                                        .testTag("selectedWallet.title"),
                                horizontalArrangement = Arrangement.Center,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                if (showsShieldIcon) {
                                    BitcoinShieldIcon(size = 13.dp, color = Color.White)
                                    Spacer(modifier = Modifier.size(8.dp))
                                }
                                AutoSizeText(
                                    text = actualWalletName,
                                    maxFontSize = 16.sp,
                                    minimumScaleFactor = 0.75f,
                                    fontWeight = FontWeight.SemiBold,
                                    color = Color.White,
                                )
                            }
                            DropdownMenu(
                                expanded = showRenameMenu,
                                onDismissRequest = { showRenameMenu = false },
                            ) {
                                DropdownMenuItem(
                                    text = { Text(stringResource(R.string.change_name)) },
                                    onClick = {
                                        showRenameMenu = false
                                        manager.walletMetadata?.id?.let { id ->
                                            app.pushRoute(
                                                Route.Settings(
                                                    SettingsRoute.Wallet(
                                                        id = id,
                                                        route = WalletSettingsRoute.CHANGE_NAME,
                                                    ),
                                                ),
                                            )
                                        }
                                    },
                                )
                            }
                        }
                    },
                    navigationIcon = {
                        if (canGoBack) {
                            IconButton(onClick = onBack) {
                                Icon(
                                    imageVector = Icons.AutoMirrored.Filled.ArrowBack,
                                    contentDescription = stringResource(R.string.wallet_send_back),
                                )
                            }
                        } else {
                            IconButton(onClick = onBack) {
                                Icon(
                                    imageVector = Icons.Filled.Menu,
                                    contentDescription = stringResource(R.string.wallet_send_menu),
                                )
                            }
                        }
                    },
                    actions = {
                        Row(horizontalArrangement = Arrangement.spacedBy(5.dp)) {
                            IconButton(
                                onClick = onQrCode,
                                modifier = Modifier.size(36.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Filled.QrCode2,
                                    contentDescription = stringResource(R.string.wallet_send_qr_code),
                                )
                            }
                            IconButton(
                                onClick = onMore,
                                modifier = Modifier.size(36.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.Filled.MoreVert,
                                    contentDescription = stringResource(R.string.wallet_send_more),
                                )
                            }
                        }
                    },
                )
            },
            snackbarHost = { SnackbarHost(snackbarHostState) },
        ) { padding ->
            // only apply bottom padding from scaffold - header handles top (status bar) internally
            Box(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(bottom = padding.calculateBottomPadding()),
            ) {
                val fiatOrBtc = manager.walletMetadata?.fiatOrBtc ?: FiatOrBtc.BTC
                val sensitiveVisible = manager.walletMetadata?.sensitiveVisible ?: true

                Column(
                    modifier = Modifier.fillMaxSize(),
                ) {
                    val (primaryAmount, secondaryAmount) =
                        when (fiatOrBtc) {
                            FiatOrBtc.FIAT -> fiatBalance to actualSatsAmount
                            FiatOrBtc.BTC -> actualSatsAmount to fiatBalance
                        }

                    val pendingAmount =
                        when (fiatOrBtc) {
                            FiatOrBtc.FIAT -> fiatBalancePending ?: actualSatsPending
                            FiatOrBtc.BTC -> actualSatsPending
                        }

                    val hasTransactions =
                        unsignedTransactions.isNotEmpty() ||
                            when (val loadState = manager.loadState) {
                                is WalletLoadState.Loading -> false
                                is WalletLoadState.Scanning -> loadState.v1.isNotEmpty()
                                is WalletLoadState.Loaded -> loadState.v1.isNotEmpty()
                            }

                    val isVerified = manager.isVerified
                    val walletId = manager.walletMetadata?.id
                    val shouldShowVerifyReminder = !isVerified && !isCloudBackupOn
                    val showLabels = manager.walletMetadata?.showLabels ?: false
                    val loadState = manager.loadState
                    val isScanStatusActive =
                        manager.scanStatus is WalletScanStatus.Scanning ||
                            manager.scanStatus is WalletScanStatus.ScanningPendingProgress ||
                            manager.ledgerState.initialScanActive
                    val transactionsAreLoading = loadState is WalletLoadState.Loading

                    // determine transaction data based on load state
                    val (transactions, isFirstScan) =
                        when (loadState) {
                            is WalletLoadState.Scanning -> {
                                val txns = loadState.v1

                                // pre-migration wallets stay first-scan until a new full scan completes
                                val firstScan = manager.ledgerState.initialScanIncomplete
                                Pair(txns, firstScan)
                            }
                            is WalletLoadState.Loaded -> Pair(loadState.v1, false)
                            is WalletLoadState.Loading -> Pair(emptyList(), true)
                        }

                    // transfer pending scroll ID to active when returning from details screen
                    LaunchedEffect(manager.pendingScrollTransactionId) {
                        manager.pendingScrollTransactionId?.let { id ->
                            manager.scrolledTransactionId = id
                            manager.pendingScrollTransactionId = null
                        }
                    }

                    // scroll to saved transaction when returning from details
                    LaunchedEffect(manager.scrolledTransactionId, hasTransactions, isScanStatusActive) {
                        val targetId = manager.scrolledTransactionId ?: return@LaunchedEffect
                        if (!hasTransactions) return@LaunchedEffect

                        // account for header items:
                        // index 0 = header
                        // index 1 = verify reminder (even if empty)
                        // index 2 = payjoin pending banner (even if empty)
                        // index 3 = txn-title
                        // index 4 = scanning indicator (if scanning and hasTransactions)
                        val baseOffset = 3 + 1 + (if (isScanStatusActive && hasTransactions) 1 else 0)

                        // find the index of the transaction with the matching ID
                        val unsignedIndex = unsignedTransactions.indexOfFirst { it.id().toString() == targetId }
                        if (unsignedIndex >= 0) {
                            listState.animateScrollToItem(baseOffset + unsignedIndex)
                            manager.scrolledTransactionId = null
                            return@LaunchedEffect
                        }

                        val txIndex =
                            transactions.indexOfFirst {
                                when (it) {
                                    is Transaction.Confirmed -> it.v1.id().toString() == targetId
                                    is Transaction.Unconfirmed -> it.v1.id().toString() == targetId
                                }
                            }
                        if (txIndex >= 0) {
                            listState.animateScrollToItem(baseOffset + unsignedTransactions.size + txIndex)
                            manager.scrolledTransactionId = null
                        }
                    }

                    val content: @Composable () -> Unit = {
                        PullToRefreshBox(
                            isRefreshing = isRefreshing,
                            onRefresh = {
                                if (canRefreshSelectedWallet(
                                        manager.loadState,
                                        manager.scanStatus,
                                        manager.ledgerState,
                                    ) &&
                                    isRefreshInProgress.compareAndSet(false, true)
                                ) {
                                    scope.launch {
                                        isRefreshing = true
                                        try {
                                            val minDelay = async { delay(1750) }
                                            manager.setScanning()
                                            manager.forceWalletScan()
                                            manager.forceUpdateHeight()
                                            manager.updateWalletBalance()
                                            manager.refreshTransactions()
                                            minDelay.await()
                                        } finally {
                                            isRefreshing = false
                                            isRefreshInProgress.set(false)
                                        }
                                    }
                                }
                            },
                            modifier = Modifier.fillMaxSize(),
                        ) {
                            LazyColumn(
                                state = listState,
                                modifier = Modifier.fillMaxSize(),
                            ) {
                                // header as first item
                                item(key = "header") {
                                    WalletBalanceHeaderView(
                                        sensitiveVisible = sensitiveVisible,
                                        primaryAmount = primaryAmount,
                                        secondaryAmount = secondaryAmount,
                                        pendingAmount = pendingAmount,
                                        balancePresentation = manager.balancePresentation,
                                        onToggleUnit = { manager.dispatch(WalletManagerAction.ToggleFiatBtcPrimarySecondary) },
                                        onToggleSensitive = { manager.dispatch(WalletManagerAction.ToggleSensitiveVisibility) },
                                        onSend = onSend,
                                        onSendUnavailable = onSendUnavailable,
                                        onReceive = onReceive,
                                        isWatchOnly = isWatchOnly,
                                        initialScanIncomplete = manager.ledgerState.initialScanIncomplete,
                                        balanceUnavailable = false,
                                    )
                                }

                                // verify reminder as second item
                                item(key = "verify-reminder") {
                                    VerifyReminder(
                                        walletId = walletId,
                                        visible = shouldShowVerifyReminder,
                                        app = app,
                                    )
                                }

                                // a payjoin payment still in progress, such as one resumed after a
                                // relaunch once its confirm screen is gone
                                item(key = "payjoin-pending") {
                                    PayjoinPendingBanner(
                                        status = manager.payjoinStatus,
                                        onSendWithoutPayjoin = { sessionId ->
                                            manager.dispatch(WalletManagerAction.CancelPayjoin(sessionId))
                                        },
                                    )
                                }

                                transactionItems(
                                    transactions = transactions,
                                    unsignedTransactions = unsignedTransactions,
                                    isScanning = isScanStatusActive || transactionsAreLoading,
                                    isFirstScan = isFirstScan,
                                    fiatOrBtc = fiatOrBtc,
                                    sensitiveVisible = sensitiveVisible,
                                    showLabels = showLabels,
                                    manager = manager,
                                    app = app,
                                    primaryText = primaryText,
                                    secondaryText = secondaryText,
                                    dividerColor = dividerColor,
                                )
                            }
                        }
                    }

                    if (hasTransactions) {
                        content()
                    } else {
                        CompositionLocalProvider(LocalOverscrollFactory provides null) {
                            content()
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun VerifyReminder(
    walletId: WalletId?,
    visible: Boolean,
    app: AppManager,
) {
    if (visible && walletId != null) {
        Box(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .clickable {
                        app.pushRoute(
                            Route.NewWallet(
                                NewWalletRoute.HotWallet(
                                    HotWalletRoute.VerifyWords(walletId),
                                ),
                            ),
                        )
                    }.background(
                        brush =
                            Brush.linearGradient(
                                colors =
                                    listOf(
                                        Color(0xFFFF9800).copy(alpha = 0.67f),
                                        Color(0xFFFFEB3B).copy(alpha = 0.96f),
                                    ),
                                start = Offset.Zero,
                                end = Offset(1000f, 1000f),
                            ),
                    ).padding(vertical = 10.dp),
            contentAlignment = Alignment.Center,
        ) {
            Row(
                horizontalArrangement = Arrangement.spacedBy(20.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(
                    imageVector = Icons.Default.Warning,
                    contentDescription = null,
                    tint = Color.Red.copy(alpha = 0.85f),
                )
                Text(
                    text = stringResource(R.string.title_wallet_backup),
                    fontWeight = FontWeight.SemiBold,
                    fontSize = 12.sp,
                    color = Color.Black.copy(alpha = 0.66f),
                )
                Icon(
                    imageVector = Icons.Default.Warning,
                    contentDescription = null,
                    tint = Color.Red.copy(alpha = 0.85f),
                )
            }
        }
    }
}

@Composable
private fun NodeConnectionFailedAlert(
    onChangeNode: () -> Unit,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.wallet_node_connection_failed)) },
        text = { Text(stringResource(R.string.wallet_change_node_prompt)) },
        confirmButton = {
            TextButton(onClick = onChangeNode) { Text(stringResource(R.string.wallet_change_node)) }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text(stringResource(R.string.action_cancel)) }
        },
    )
}
