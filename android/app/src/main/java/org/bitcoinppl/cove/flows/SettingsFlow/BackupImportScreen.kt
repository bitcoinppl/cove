package org.bitcoinppl.cove.flows.SettingsFlow


import android.content.Context
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Key
import androidx.compose.material.icons.filled.Upload
import androidx.compose.material.icons.filled.Visibility
import androidx.compose.material.icons.filled.VisibilityOff
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import androidx.credentials.CredentialManager
import androidx.credentials.GetCredentialRequest
import androidx.credentials.GetPasswordOption
import androidx.credentials.PasswordCredential
import androidx.credentials.exceptions.GetCredentialException
import androidx.documentfile.provider.DocumentFile
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.UiText
import org.bitcoinppl.cove.backupErrorMessage
import org.bitcoinppl.cove.findActivity
import org.bitcoinppl.cove.runCatchingCancellable
import org.bitcoinppl.cove.views.lockaware.AlertDialog
import org.bitcoinppl.cove.views.rememberLockAwareLauncherForActivityResult
import org.bitcoinppl.cove_core.AppAction
import org.bitcoinppl.cove_core.BackupException
import org.bitcoinppl.cove_core.BackupImportApproval
import org.bitcoinppl.cove_core.BackupImportPreparation
import org.bitcoinppl.cove_core.BackupImportReport
import org.bitcoinppl.cove_core.BackupManager
import org.bitcoinppl.cove_core.BackupVerifyReport

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun BackupImportScreen(
    app: AppManager,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val backupManager = remember { BackupManager() }

    var fileData by remember { mutableStateOf<ByteArray?>(null) }
    var fileName by remember { mutableStateOf<String?>(null) }
    var password by remember { mutableStateOf("") }
    var isPasswordVisible by remember { mutableStateOf(false) }
    var isImporting by remember { mutableStateOf(false) }
    var isPreparing by remember { mutableStateOf(false) }
    var errorMessage by remember { mutableStateOf<UiText?>(null) }
    var infoMessage by remember { mutableStateOf<UiText?>(null) }
    var verifyReport by remember { mutableStateOf<BackupVerifyReport?>(null) }
    var isVerifying by remember { mutableStateOf(false) }
    var importReport by remember { mutableStateOf<BackupImportReport?>(null) }
    var preparation by remember { mutableStateOf<BackupImportPreparation?>(null) }
    var approval by remember { mutableStateOf<BackupImportApproval?>(null) }
    var conflictCount by remember { mutableStateOf<Int?>(null) }
    var showConfirmDialog by remember { mutableStateOf(false) }
    var showCleanupConfirmation by remember { mutableStateOf(false) }
    var inputGeneration by remember { mutableStateOf(0) }

    fun clearPreparation() {
        val oldApproval = approval
        val oldPreparation = preparation
        approval = null
        preparation = null
        conflictCount = null
        oldApproval?.close()
        oldPreparation?.close()
    }

    fun invalidateImportReview(clearVerifyReport: Boolean = true) {
        inputGeneration += 1
        isVerifying = false
        isImporting = false
        isPreparing = false
        showConfirmDialog = false
        showCleanupConfirmation = false
        if (clearVerifyReport) {
            verifyReport = null
        }
        clearPreparation()
    }

    fun updatePassword(value: String) {
        if (value == password) return

        password = value
        invalidateImportReview()
    }

    fun handleDismiss() {
        inputGeneration += 1
        isVerifying = false
        isImporting = false
        isPreparing = false
        showConfirmDialog = false
        showCleanupConfirmation = false
        verifyReport = null
        importReport = null
        clearPreparation()
        password = ""
        fileData = null
        fileName = null
        onDismiss()
    }

    DisposableEffect(Unit) {
        onDispose {
            clearPreparation()
            password = ""
            fileData = null
            backupManager.close()
        }
    }

    val isPasswordValid = backupManager.isPasswordValid(password)
    val defaultBackupFileName = stringResource(R.string.settings_backup_file_default_name)

    fun prepareImportForImport() {
        val data = fileData
        if (data == null) {
            errorMessage = UiText.resource(R.string.settings_backup_error_no_file_loaded)
            return
        }

        clearPreparation()
        val generation = inputGeneration
        val requestedPassword = password
        isImporting = true
        isPreparing = true

        scope.launch {
            var prepared: BackupImportPreparation? = null
            try {
                prepared = withContext(Dispatchers.IO) {
                    backupManager.prepareImport(data, requestedPassword)
                }

                if (generation != inputGeneration) {
                    prepared.close()
                    prepared = null
                    return@launch
                }

                val preparedImport = prepared
                val requiresApproval = withContext(Dispatchers.IO) {
                    preparedImport.requiresImportApproval()
                }
                val preparedConflictCount = withContext(Dispatchers.IO) {
                    preparedImport.markerlessConflictWalletIds().size
                }
                preparation = preparedImport
                prepared = null
                conflictCount = preparedConflictCount

                if (requiresApproval) {
                    showCleanupConfirmation = true
                    return@launch
                }

                isPreparing = false
                val report = withContext(Dispatchers.IO) {
                    backupManager.importPrepared(preparedImport, null)
                }

                if (generation != inputGeneration) return@launch

                clearPreparation()
                verifyReport = null
                importReport = report
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                if (generation == inputGeneration) {
                    clearPreparation()
                    errorMessage = loggedBackupErrorMessage("import", e)
                }
            } finally {
                prepared?.close()

                if (generation == inputGeneration) {
                    isPreparing = false
                    isImporting = false
                }
            }
        }
    }

    fun approveAndImport() {
        val prepared = preparation
        if (prepared == null) {
            invalidateImportReview(clearVerifyReport = false)
            return
        }

        val generation = inputGeneration
        showCleanupConfirmation = false
        isImporting = true

        scope.launch {
            var createdApproval: BackupImportApproval? = null
            try {
                createdApproval = withContext(Dispatchers.IO) {
                    backupManager.approveImport(prepared)
                }

                if (generation != inputGeneration) {
                    createdApproval.close()
                    return@launch
                }

                approval = createdApproval
                val report = withContext(Dispatchers.IO) {
                    backupManager.importPrepared(prepared, createdApproval)
                }

                if (generation != inputGeneration) return@launch

                clearPreparation()
                verifyReport = null
                importReport = report
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                if (generation == inputGeneration) {
                    clearPreparation()
                    errorMessage = loggedBackupErrorMessage("import", e)
                }
            } finally {
                if (generation == inputGeneration) {
                    isImporting = false
                }
            }
        }
    }

    val filePickerLauncher = rememberLockAwareLauncherForActivityResult(
        ActivityResultContracts.OpenDocument(),
    ) { uri ->
        uri?.let {
            scope.launch {
                runCatchingCancellable("BackupImport", "Failed to read file") {
                    withContext(Dispatchers.IO) {
                        val maxSize = 50_000_000
                        val docFile = DocumentFile.fromSingleUri(context, uri)
                        val fileSize = docFile?.length() ?: 0
                        if (fileSize > maxSize) {
                            throw BackupException.FileTooLarge()
                        }

                        // read with size limit to handle providers that report 0 length
                        val bytes = context.contentResolver.openInputStream(uri)?.use { stream ->
                            val buffer = java.io.ByteArrayOutputStream()
                            val chunk = ByteArray(8192)
                            var total = 0
                            var read: Int
                            while (stream.read(chunk).also { read = it } != -1) {
                                total += read
                                if (total > maxSize) throw BackupException.FileTooLarge()
                                buffer.write(chunk, 0, read)
                            }
                            buffer.toByteArray()
                        } ?: throw java.io.IOException(context.getString(R.string.settings_backup_error_read_file))

                        backupManager.validateFormat(bytes)

                        bytes to (DocumentFile.fromSingleUri(context, uri)?.name ?: defaultBackupFileName)
                    }
                }.onSuccess { (bytes, name) ->
                    invalidateImportReview()
                    fileData = bytes
                    fileName = name
                    errorMessage = null
                }.onFailure { e ->
                    invalidateImportReview()
                    fileData = null
                    fileName = null
                    errorMessage = backupErrorMessage(e)
                }
            }
        }
    }

    Scaffold(
        modifier = Modifier
            .fillMaxSize()
            .padding(WindowInsets.safeDrawing.asPaddingValues()),
        topBar = {
            SettingsTopAppBar(
                title = stringResource(R.string.settings_backup_import_title),
                onBack = ::handleDismiss,
            )
        },
    ) { paddingValues ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(paddingValues)
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            if (verifyReport != null) {
                VerifyResultContent(verifyReport!!)

                conflictCount?.takeIf { it > 0 }?.let { count ->
                    ImportConflictSummary(count)
                }

                Spacer(modifier = Modifier.size(16.dp))

                Button(
                    onClick = { showConfirmDialog = true },
                    modifier = Modifier.fillMaxWidth(),
                    enabled = !isImporting,
                ) {
                    Text(stringResource(R.string.settings_action_confirm_import))
                }

                OutlinedButton(
                    onClick = {
                        verifyReport = null
                        clearPreparation()
                    },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(stringResource(R.string.settings_action_back))
                }
            } else {
                Text(stringResource(R.string.settings_backup_file_label), style = MaterialTheme.typography.bodySmall)

                OutlinedButton(
                    onClick = { filePickerLauncher.launch(arrayOf("*/*")) },
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Icon(
                        if (fileData != null) Icons.Default.CheckCircle else Icons.Default.Upload,
                        contentDescription = null,
                        tint = if (fileData != null) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface,
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text(fileName ?: stringResource(R.string.settings_backup_file_select))
                }

                if (fileData != null) {
                    Text(
                        stringResource(R.string.settings_backup_password_label),
                        style = MaterialTheme.typography.bodySmall,
                    )

                    OutlinedTextField(
                        value = password,
                        onValueChange = ::updatePassword,
                        label = { Text(stringResource(R.string.settings_password_label)) },
                        modifier = Modifier.fillMaxWidth(),
                        visualTransformation = if (isPasswordVisible) VisualTransformation.None else PasswordVisualTransformation(),
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                        trailingIcon = {
                            IconButton(onClick = { isPasswordVisible = !isPasswordVisible }) {
                                Icon(
                                    if (isPasswordVisible) Icons.Default.VisibilityOff else Icons.Default.Visibility,
                                    contentDescription =
                                        if (isPasswordVisible) {
                                            stringResource(R.string.settings_content_description_hide_password)
                                        } else {
                                            stringResource(R.string.settings_content_description_show_password)
                                        },
                                )
                            }
                        },
                        supportingText = if (password.isNotEmpty() && !isPasswordValid) {
                            { Text(stringResource(R.string.settings_backup_password_supporting_text)) }
                        } else null,
                        isError = password.isNotEmpty() && !isPasswordValid,
                        singleLine = false,
                    )

                    OutlinedButton(
                        onClick = {
                            val activity = context.findActivity() ?: return@OutlinedButton
                            val credentialManager = CredentialManager.create(context)
                            scope.launch {
                                try {
                                    val result = credentialManager.getCredential(
                                        activity,
                                        GetCredentialRequest(listOf(GetPasswordOption())),
                                    )
                                    val credential = result.credential
                                    if (credential is PasswordCredential) {
                                        updatePassword(credential.password)
                                    }
                                } catch (e: androidx.credentials.exceptions.NoCredentialException) {
                                    infoMessage = UiText.resource(R.string.settings_backup_no_saved_passwords)
                                } catch (e: GetCredentialException) {
                                    Log.w("BackupImport", "Password retrieval failed: ${e.message}")
                                }
                            }
                        },
                        modifier = Modifier.fillMaxWidth(),
                    ) {
                        Icon(Icons.Default.Key, contentDescription = null)
                        Spacer(modifier = Modifier.width(8.dp))
                        Text(stringResource(R.string.settings_action_retrieve_from_password_manager))
                    }

                    Spacer(modifier = Modifier.size(32.dp))

                    Button(
                        onClick = {
                            val data = fileData
                            if (data == null) {
                                errorMessage = UiText.resource(R.string.settings_backup_error_no_file_loaded)
                                return@Button
                            }

                            invalidateImportReview()
                            val requestedPassword = password
                            val generation = inputGeneration
                            isVerifying = true
                            scope.launch {
                                try {
                                    val report = withContext(Dispatchers.IO) {
                                        backupManager.verifyBackup(data, requestedPassword)
                                    }

                                    if (generation != inputGeneration) {
                                        return@launch
                                    }

                                    verifyReport = report
                                } catch (e: CancellationException) {
                                    throw e
                                } catch (e: Exception) {
                                    if (generation == inputGeneration) {
                                        clearPreparation()
                                        errorMessage = loggedBackupErrorMessage("verify", e)
                                    }
                                } finally {
                                    if (generation == inputGeneration) {
                                        isVerifying = false
                                    }
                                }
                            }
                        },
                        modifier = Modifier.fillMaxWidth(),
                        enabled = isPasswordValid && !isVerifying,
                    ) {
                        Text(stringResource(R.string.settings_action_preview_backup))
                    }
                }
            }
        }
    }

    if (isVerifying) {
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black.copy(alpha = 0.5f)),
            contentAlignment = Alignment.Center,
        ) {
            Surface(
                shape = RoundedCornerShape(16.dp),
                color = MaterialTheme.colorScheme.surface,
                shadowElevation = 8.dp,
            ) {
                Column(
                    modifier = Modifier.padding(32.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    CircularProgressIndicator()
                    Text(stringResource(R.string.settings_backup_verify_preview_progress))
                }
            }
        }
    }

    if (isImporting) {
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black.copy(alpha = 0.5f)),
            contentAlignment = Alignment.Center,
        ) {
            Surface(
                shape = RoundedCornerShape(16.dp),
                color = MaterialTheme.colorScheme.surface,
                shadowElevation = 8.dp,
            ) {
                Column(
                    modifier = Modifier.padding(32.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(16.dp),
                ) {
                    CircularProgressIndicator()
                    Text(
                        if (isPreparing) {
                            stringResource(R.string.onboarding_preparing_import)
                        } else {
                            stringResource(R.string.settings_backup_import_progress)
                        },
                    )
                }
            }
        }
    }

    if (showConfirmDialog) {
        AlertDialog(
            onDismissRequest = {
                showConfirmDialog = false
                clearPreparation()
            },
            title = { Text(stringResource(R.string.settings_backup_import_confirm_title)) },
            text = {
                Text(
                    "This will import wallets and restore settings from the backup. Existing wallets with the same " +
                        "fingerprint will be skipped. Cove will check for existing wallet artifacts before writing."
                )
            },
            confirmButton = {
                TextButton(onClick = {
                    showConfirmDialog = false
                    prepareImportForImport()
                }) {
                    Text("Continue")
                }
            },
            dismissButton = {
                TextButton(onClick = {
                    showConfirmDialog = false
                    clearPreparation()
                }) {
                    Text("Cancel")
                }
            },
        )
    }

    if (showCleanupConfirmation) {
        val conflicts = conflictCount ?: 0
        AlertDialog(
            onDismissRequest = {
                showCleanupConfirmation = false
                clearPreparation()
            },
            title = { Text("Remove Existing Wallet Data?") },
            text = {
                Text(
                    if (conflicts == 1) {
                        "1 wallet has existing wallet data without a matching restore marker. Approving this import " +
                            "will permanently remove that data, including any existing keychain items. Removed " +
                            "keychain items cannot be restored."
                    } else {
                        "$conflicts wallets have existing wallet data without matching restore markers. Approving " +
                            "this import will permanently remove that data, including any existing keychain items. " +
                            "Removed keychain items cannot be restored."
                    },
                )
            },
            confirmButton = {
                TextButton(onClick = ::approveAndImport) {
                    Text("Approve and Import")
                }
            },
            dismissButton = {
                TextButton(onClick = {
                    showCleanupConfirmation = false
                    clearPreparation()
                }) {
                    Text("Cancel")
                }
            },
        )
    }

    errorMessage?.let { msg ->
        AlertDialog(
            onDismissRequest = {
                errorMessage = null
                clearPreparation()
            },
            title = { Text(stringResource(R.string.settings_backup_import_failed_title)) },
            text = { Text(msg.asString()) },
            confirmButton = {
                TextButton(onClick = {
                    errorMessage = null
                    clearPreparation()
                }) {
                    Text("Try Again")
                }
            },
        )
    }

    infoMessage?.let { msg ->
        AlertDialog(
            onDismissRequest = { infoMessage = null },
            title = { Text(stringResource(R.string.settings_title_password_manager)) },
            text = { Text(msg.asString()) },
            confirmButton = {
                TextButton(onClick = { infoMessage = null }) {
                    Text(stringResource(R.string.btn_ok))
                }
            },
        )
    }

    importReport?.let { report ->
        AlertDialog(
            onDismissRequest = {
                importReport = null
                app.dispatch(AppAction.RefreshAfterImport)
                handleDismiss()
            },
            title = { Text(stringResource(R.string.settings_backup_import_complete_title)) },
            text = { Text(formatReport(context, report)) },
            confirmButton = {
                TextButton(onClick = {
                    importReport = null
                    app.dispatch(AppAction.RefreshAfterImport)
                    handleDismiss()
                }) {
                    Text(stringResource(R.string.btn_ok))
                }
            },
        )
    }
}

@Composable
private fun ImportConflictSummary(count: Int) {
    Card(
        colors = CardDefaults.cardColors(
            containerColor = MaterialTheme.colorScheme.errorContainer.copy(alpha = 0.45f),
        ),
    ) {
        Column(modifier = Modifier.padding(16.dp)) {
            Text(
                "Existing wallet artifacts",
                style = MaterialTheme.typography.titleSmall,
                color = MaterialTheme.colorScheme.onErrorContainer,
            )
            HorizontalDivider(modifier = Modifier.padding(vertical = 8.dp))
            Text(
                "$count wallet(s) have existing artifacts without a restore marker. " +
                    "Confirm the cleanup warning before those artifacts are removed.",
                color = MaterialTheme.colorScheme.onErrorContainer,
            )
        }
    }
}

// file loads already log through runCatchingCancellable, so only command failures use this
private fun loggedBackupErrorMessage(
    operation: String,
    error: Throwable,
): UiText {
    logUnexpectedBackupFailure(operation, error)

    return backupErrorMessage(error)
}


private fun formatReport(
    context: Context,
    report: BackupImportReport,
): String {
    val resources = context.resources
    val lines = mutableListOf<String>()
    lines.add(
        resources.getQuantityString(
            R.plurals.settings_backup_report_wallets_imported,
            report.walletsImported.toInt(),
            report.walletsImported.toInt(),
        ),
    )
    if (report.walletsSkipped > 0u) {
        lines.add(
            resources.getQuantityString(
                R.plurals.settings_backup_report_wallets_skipped,
                report.walletsSkipped.toInt(),
                report.walletsSkipped.toInt(),
                report.skippedWalletNames.joinToString(", "),
            ),
        )
    }
    if (report.walletsFailed > 0u) {
        lines.add(
            resources.getQuantityString(
                R.plurals.settings_backup_report_wallets_failed,
                report.walletsFailed.toInt(),
                report.walletsFailed.toInt(),
                report.failedWalletNames.joinToString(", "),
            ),
        )
    }
    lines.addAll(formatImportDetails(context, report))
    return lines.joinToString("\n")
}

private fun formatImportDetails(
    context: Context,
    report: BackupImportReport,
): List<String> {
    val resources = context.resources
    val lines = mutableListOf<String>()
    if (report.walletsWithLabelsImported > 0u) {
        lines.add(
            resources.getQuantityString(
                R.plurals.settings_backup_report_label_sets_imported,
                report.walletsWithLabelsImported.toInt(),
                report.walletsWithLabelsImported.toInt(),
            ),
        )
    }
    if (report.labelsFailedWalletNames.isNotEmpty()) {
        val names = report.labelsFailedWalletNames.joinToString(", ")
        if (report.labelsFailedErrors.isNotEmpty()) {
            val errors = report.labelsFailedErrors.joinToString("; ")
            lines.add(context.getString(R.string.settings_backup_warning_labels_failed_with_errors, names, errors))
        } else {
            lines.add(context.getString(R.string.settings_backup_warning_labels_failed_for, names))
        }
    }
    if (report.settingsRestored) {
        lines.add(context.getString(R.string.settings_backup_import_settings_restored))
    }
    report.settingsError?.let { error ->
        lines.add(context.getString(R.string.settings_backup_warning_settings_partial, error))
    }
    if (report.degradedWalletNames.isNotEmpty()) {
        lines.add(
            context.getString(
                R.string.settings_backup_warning_degraded_wallets,
                report.degradedWalletNames.joinToString(", "),
            ),
        )
    }
    if (report.cleanupWarnings.isNotEmpty()) {
        lines.add(
            context.getString(
                R.string.settings_backup_warning_cleanup,
                report.cleanupWarnings.joinToString(", "),
            ),
        )
    }
    return lines
}
