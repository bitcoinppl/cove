package org.bitcoinppl.cove.flows.NewWalletFlow

import android.content.ClipboardManager
import android.content.Context
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.InsertDriveFile
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Menu
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CenterAlignedTopAppBar
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ListItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.tooling.preview.Preview
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.App
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.KeyTeleportIngestOutcome
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.Scanner
import org.bitcoinppl.cove.TaggedItem
import org.bitcoinppl.cove.ui.theme.CoveColor
import org.bitcoinppl.cove.ui.theme.ForceLightStatusBarIcons
import org.bitcoinppl.cove.ui.theme.title3
import org.bitcoinppl.cove.views.DotMenuView
import org.bitcoinppl.cove.views.ImageButton
import org.bitcoinppl.cove.views.SideBySideOrStacked
import org.bitcoinppl.cove.views.lockaware.DropdownMenu
import org.bitcoinppl.cove.views.lockaware.ModalBottomSheet
import org.bitcoinppl.cove.views.rememberLockAwareLauncherForActivityResult
import org.bitcoinppl.cove_core.AppAlertState
import org.bitcoinppl.cove_core.RouteFactory
import org.bitcoinppl.cove_core.Wallet
import org.bitcoinppl.cove_core.WalletException
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.displayMessage

@Preview(showBackground = true, backgroundColor = 0xFF0D1B2A)
@Composable
private fun NewWalletSelectScreenPreview() {
    val snack = remember { SnackbarHostState() }
    NewWalletSelectScreen(
        app = App,
        onBack = {},
        canGoBack = false,
        onOpenNewHotWallet = {},
        onOpenQrScan = {},
        onOpenNfcScan = {},
        snackbarHostState = snack,
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun NewWalletSelectScreen(
    app: AppManager,
    onBack: () -> Unit,
    canGoBack: Boolean,
    onOpenNewHotWallet: () -> Unit,
    onOpenQrScan: () -> Unit,
    onOpenNfcScan: () -> Unit,
    snackbarHostState: SnackbarHostState = remember { SnackbarHostState() },
) {
    var showHardwareWalletSheet by remember { mutableStateOf(false) }
    var showNfcHelpSheet by remember { mutableStateOf(false) }
    var isOverflowMenuOpen by remember { mutableStateOf(false) }
    var nfcCalled by remember { mutableStateOf(false) }
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    // function to trigger NFC scan and show help after delay (matching iOS behavior)
    fun triggerNfcScan() {
        onOpenNfcScan()
        scope.launch {
            delay(800)
            nfcCalled = true
        }
    }

    fun importWallet(content: String) {
        if (Scanner.handleKeyTeleportText(content) != KeyTeleportIngestOutcome.NOT_KEY_TELEPORT) {
            return
        }

        try {
            Wallet.newFromXpub(xpub = content.trim()).use { wallet ->
                val id = wallet.id()
                Log.d("NewWalletSelectScreen", "Imported Wallet: $id")

                app.selectWalletOrThrow(id)
                app.popRoute()
                app.alertState = TaggedItem(AppAlertState.ImportedSuccessfully)
            }
        } catch (e: WalletException.MultiFormat) {
            android.util.Log.w("NewWalletSelectScreen", "Invalid hardware wallet export: ${e.v1}")
            app.popRoute()
            app.alertState =
                TaggedItem(
                    AppAlertState.ErrorImportingHardwareWallet,
                )
        } catch (e: WalletException.WalletAlreadyExists) {
            app.popRoute()
            app.alertState = TaggedItem(AppAlertState.DuplicateWallet(e.v1))
        } catch (e: Exception) {
            Log.w("NewWalletSelectScreen", "Error importing hardware wallet: $e")
            app.popRoute()
            app.alertState =
                TaggedItem(
                    AppAlertState.ErrorImportingHardwareWallet(
                        message = e.displayMessage("Unknown error"),
                    ),
                )
        }
    }

    val filePickerLauncher =
        rememberLockAwareLauncherForActivityResult(
            contract = ActivityResultContracts.GetContent(),
        ) { uri ->
            uri?.let {
                // read file content and import wallet
                context.contentResolver.openInputStream(it)?.use { stream ->
                    val content = stream.bufferedReader().readText()
                    importWallet(content)
                }
            }
        }

    fun pasteFromClipboard(): String? {
        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        return clipboard.primaryClip
            ?.getItemAt(0)
            ?.text
            ?.toString()
    }

    // force white status bar icons for midnight blue background
    ForceLightStatusBarIcons()

    Scaffold(containerColor = CoveColor.midnightBlue, topBar = {
        CenterAlignedTopAppBar(
            colors =
                TopAppBarDefaults.centerAlignedTopAppBarColors(
                    containerColor = Color.Transparent,
                    titleContentColor = Color.White,
                    actionIconContentColor = Color.White,
                    navigationIconContentColor = Color.White,
                ),
            title = {
                Text(
                    stringResource(R.string.title_wallet_add),
                    style = MaterialTheme.typography.titleMedium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            },
            navigationIcon = {
                if (canGoBack) {
                    IconButton(onClick = onBack) {
                        Icon(
                            imageVector = Icons.AutoMirrored.Default.ArrowBack,
                            contentDescription = stringResource(R.string.new_wallet_flow_back),
                        )
                    }
                } else {
                    IconButton(onClick = onBack) {
                        Icon(
                            imageVector = Icons.Filled.Menu,
                            contentDescription = stringResource(R.string.new_wallet_flow_menu),
                        )
                    }
                }
            },
            actions = {
                IconButton(onClick = { isOverflowMenuOpen = true }) {
                    Icon(
                        imageVector = Icons.Default.MoreVert,
                        contentDescription = "More wallet options",
                    )
                }

                DropdownMenu(
                    expanded = isOverflowMenuOpen,
                    onDismissRequest = { isOverflowMenuOpen = false },
                ) {
                    DropdownMenuItem(
                        text = { Text("QR") },
                        onClick = {
                            isOverflowMenuOpen = false
                            onOpenQrScan()
                        },
                    )
                    DropdownMenuItem(
                        text = { Text("NFC") },
                        onClick = {
                            isOverflowMenuOpen = false
                            triggerNfcScan()
                        },
                    )
                    DropdownMenuItem(
                        text = { Text("KeyTeleport") },
                        onClick = {
                            isOverflowMenuOpen = false
                            app.pushRoute(RouteFactory().keyTeleportReceive())
                        },
                    )
                }
            },
        )
    }, snackbarHost = { SnackbarHost(snackbarHostState) }) { padding ->

        Box(
            modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(padding)
                        .testTag("newWalletSelect.viewport"),
        ) {
            Image(
                painter = painterResource(id = R.drawable.image_chain_code_pattern_horizontal),
                contentDescription = null,
                contentScale = ContentScale.Crop,
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .padding(top = 36.dp)
                        .heightIn(min = 0.dp, max = (0.75f * 720).dp)
                        .align(Alignment.TopCenter),
            )

            Row(
                modifier =
                    Modifier
                        .align(Alignment.BottomCenter)
                        .padding(horizontal = 20.dp, vertical = 16.dp)
                        .fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier.fillMaxWidth(),
                    verticalArrangement = Arrangement.spacedBy(28.dp),
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        DotMenuView(
                            count = 4,
                            currentIndex = 0,
                        )
                        Spacer(Modifier.weight(1f))
                    }

                    Text(
                        text = stringResource(R.string.label_wallet_add_new_wallet),
                        color = Color.White,
                        fontSize = 38.sp,
                        fontWeight = FontWeight.SemiBold,
                        lineHeight = 42.sp,
                    )

                    HorizontalDivider(
                        color = Color.White.copy(alpha = 0.35f),
                        thickness = 1.dp,
                    )

                    // at large font sizes "Hardware Wallet" beside the other choice shrinks to its
                    // smallest size and is still cut off, so the choices stack when either label
                    // doesn't fit its half
                    SideBySideOrStacked(
                        spacing = 16.dp,
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        ImageButton(
                            text = stringResource(R.string.btn_hardware_wallet),
                            leadingIcon = painterResource(R.drawable.icon_currency_bitcoin),
                            onClick = {
                                showHardwareWalletSheet = true
                            },
                            colors =
                                ButtonDefaults.buttonColors(
                                    containerColor = CoveColor.btnPrimary,
                                    contentColor = CoveColor.midnightBlue,
                                ),
                            modifier = Modifier.testTag("newWalletSelect.hardwareWallet"),
                        )

                        ImageButton(
                            text = stringResource(R.string.btn_on_this_device),
                            leadingIcon = painterResource(R.drawable.icon_phone_device),
                            onClick = onOpenNewHotWallet,
                            colors =
                                ButtonDefaults.buttonColors(
                                    containerColor = CoveColor.btnPrimary,
                                    contentColor = CoveColor.midnightBlue,
                                ),
                            modifier = Modifier.testTag("newWalletSelect.onThisDevice"),
                        )
                    }

                    // NFC Help button - appears after NFC is called (matching iOS behavior)
                    if (nfcCalled) {
                        Text(
                            text = stringResource(R.string.new_wallet_flow_nfc_help),
                            color = Color.White,
                            modifier =
                                Modifier
                                    .clickable { showNfcHelpSheet = true }
                                    .padding(vertical = 8.dp)
                                    .fillMaxWidth(),
                            textAlign = TextAlign.Center,
                        )
                    }
                }
            }
        }
    }

    // NFC Help sheet
    if (showNfcHelpSheet) {
        ModalBottomSheet(
            onDismissRequest = { showNfcHelpSheet = false },
        ) {
            NfcHelpSheet()
        }
    }

    if (showHardwareWalletSheet) {
        ModalBottomSheet(
            onDismissRequest = { showHardwareWalletSheet = false },
        ) {
            Column(
                modifier =
                    Modifier
                        .padding(horizontal = 16.dp)
                        .padding(bottom = 32.dp),
            ) {
                Text(
                    text = stringResource(R.string.new_wallet_flow_import_hardware_wallet),
                    style = MaterialTheme.typography.title3,
                    modifier = Modifier.padding(bottom = 16.dp),
                )

                // QR Code option
                ListItem(
                    headlineContent = { Text(stringResource(R.string.new_wallet_flow_qr_code)) },
                    supportingContent = { Text(stringResource(R.string.new_wallet_flow_qr_code_subtitle)) },
                    leadingContent = {
                        Icon(
                            painter = painterResource(R.drawable.icon_qr_code),
                            contentDescription = null,
                        )
                    },
                    modifier =
                        Modifier.clickable {
                            showHardwareWalletSheet = false
                            onOpenQrScan()
                        },
                )

                // File option
                ListItem(
                    headlineContent = { Text(stringResource(R.string.new_wallet_flow_file)) },
                    supportingContent = { Text(stringResource(R.string.new_wallet_flow_file_subtitle)) },
                    leadingContent = {
                        Icon(
                            imageVector = Icons.AutoMirrored.Filled.InsertDriveFile,
                            contentDescription = null,
                        )
                    },
                    modifier =
                        Modifier.clickable {
                            showHardwareWalletSheet = false
                            filePickerLauncher.launch("*/*")
                        },
                )

                // NFC option
                ListItem(
                    headlineContent = { Text(stringResource(R.string.new_wallet_flow_nfc)) },
                    supportingContent = { Text(stringResource(R.string.new_wallet_flow_nfc_subtitle)) },
                    leadingContent = {
                        Icon(
                            painter = painterResource(R.drawable.icon_contactless),
                            contentDescription = null,
                        )
                    },
                    modifier =
                        Modifier.clickable {
                            showHardwareWalletSheet = false
                            triggerNfcScan()
                        },
                )

                // Paste option
                ListItem(
                    headlineContent = { Text(stringResource(R.string.new_wallet_flow_paste)) },
                    supportingContent = { Text(stringResource(R.string.new_wallet_flow_paste_subtitle)) },
                    leadingContent = {
                        Icon(
                            imageVector = Icons.Default.ContentPaste,
                            contentDescription = null,
                        )
                    },
                    modifier =
                        Modifier.clickable {
                            showHardwareWalletSheet = false
                            pasteFromClipboard()?.let { content ->
                                importWallet(content)
                            }
                        },
                )
            }
        }
    }
}
