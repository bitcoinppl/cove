package org.bitcoinppl.cove.wallet

import android.net.Uri
import androidx.activity.compose.ManagedActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.SnackbarHostState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.utils.writeExportBytes
import org.bitcoinppl.cove.views.rememberLockAwareLauncherForActivityResult
import org.bitcoinppl.cove.Log

// what a wallet file export writes
sealed class ExportType {
    data object Labels : ExportType()

    data object Transactions : ExportType()
}

class WalletExportState {
    var isExporting by mutableStateOf(false)
    var isImporting by mutableStateOf(false)
}

@Composable
fun rememberWalletExportLaunchers(
    app: AppManager,
    manager: WalletManager?,
    snackbarHostState: SnackbarHostState,
    exportState: WalletExportState,
    tag: String = "WalletExportManager",
): WalletExportLaunchers {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    // file import launcher (for labels) - accepts plain text and JSON files
    val importLabelLauncher =
        rememberLockAwareLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
            uri?.let {
                scope.launch {
                    // capture manager at coroutine start to avoid null during suspension
                    val currentManager =
                        manager ?: run {
                            snackbarHostState.showSnackbar(
                                context.getString(R.string.wallet_send_manager_not_available),
                            )
                            return@launch
                        }

                    exportState.isImporting = true
                    try {
                        val fileContents =
                            withContext(Dispatchers.IO) {
                                context.contentResolver.openInputStream(uri)?.use { input ->
                                    input.bufferedReader().use { it.readText() }
                                }
                            } ?: throw java.io.IOException(context.getString(R.string.wallet_send_unable_to_read_file))

                        // validate import was successful before showing success message
                        currentManager.labelManager().use { labelManager ->
                            labelManager.import(fileContents.trim())
                        }

                        val refreshed = AppManager.getInstance().reconcileAfterLabelImportAndWait(currentManager.id)
                        val message = if (refreshed) {
                            R.string.wallet_send_labels_imported
                        } else {
                            R.string.wallet_send_labels_imported_refresh_manual
                        }
                        snackbarHostState.showSnackbar(context.getString(message))
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        Log.e(tag, "error importing labels", e)
                        snackbarHostState.showSnackbar(
                            context.getString(R.string.common_remaining_failed_to_import_labels),
                        )
                    } finally {
                        exportState.isImporting = false
                    }
                }
            }
        }

    // one launcher per export kind, so a destination held until unlock still knows what to write
    // after the activity is recreated
    val exportLabelsLauncher =
        rememberExportFileLauncher(ExportType.Labels, manager, snackbarHostState, exportState, tag)
    val exportTransactionsLauncher =
        rememberExportFileLauncher(ExportType.Transactions, manager, snackbarHostState, exportState, tag)

    return WalletExportLaunchers(
        importLabels = { importLabelLauncher.launch(arrayOf("text/plain", "application/json", "application/x-jsonlines")) },
        exportLabels = { fileName -> exportLabelsLauncher.launch(fileName) },
        exportTransactions = { fileName -> exportTransactionsLauncher.launch(fileName) },
    )
}

@Composable
private fun rememberExportFileLauncher(
    exportType: ExportType,
    manager: WalletManager?,
    snackbarHostState: SnackbarHostState,
    exportState: WalletExportState,
    tag: String,
): ManagedActivityResultLauncher<String, Uri?> {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val (exportName, successMessage) =
        when (exportType) {
            is ExportType.Transactions ->
                context.getString(R.string.wallet_send_export_type_transactions) to
                    context.getString(R.string.wallet_send_transactions_exported)
            is ExportType.Labels ->
                context.getString(R.string.wallet_send_export_type_labels) to
                    context.getString(R.string.wallet_send_labels_exported)
        }

    return rememberLockAwareLauncherForActivityResult(
        ActivityResultContracts.CreateDocument("text/plain"),
    ) { uri ->
        if (uri == null) return@rememberLockAwareLauncherForActivityResult

        scope.launch {
            exportState.isExporting = true

            try {
                // fetch content using new async methods that handle loading popup
                val content =
                    when (exportType) {
                        is ExportType.Transactions -> manager?.exportTransactionsCsv()?.content
                        is ExportType.Labels -> manager?.exportLabelsForShare()?.content
                    }

                if (content == null) {
                    snackbarHostState.showSnackbar(
                        context.getString(R.string.wallet_send_unable_to_generate_export_data, exportName),
                    )
                    return@launch
                }

                withContext(Dispatchers.IO) {
                    writeExportBytes({ context.contentResolver.openOutputStream(uri) }, content.toByteArray())
                }

                snackbarHostState.showSnackbar(successMessage)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.e(tag, "error exporting file", e)
                snackbarHostState.showSnackbar(context.getString(R.string.wallet_send_unable_to_export, exportName))
            } finally {
                exportState.isExporting = false
            }
        }
    }
}

data class WalletExportLaunchers(
    val importLabels: () -> Unit,
    val exportLabels: (String) -> Unit,
    val exportTransactions: (String) -> Unit,
)
