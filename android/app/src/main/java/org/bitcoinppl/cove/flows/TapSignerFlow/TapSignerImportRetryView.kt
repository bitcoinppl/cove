package org.bitcoinppl.cove.flows.TapSignerFlow

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Warning
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.TaggedItem
import org.bitcoinppl.cove.runCatchingCancellable
import org.bitcoinppl.cove_core.AfterPinAction
import org.bitcoinppl.cove.UiText
import org.bitcoinppl.cove_core.AppAlertState
import org.bitcoinppl.cove_core.TapSignerRoute

/** Retry an opaque derive continuation returned by Rust. */
@Composable
fun TapSignerImportRetryView(
    app: AppManager,
    manager: TapSignerManager,
    tapSigner: org.bitcoinppl.cove_core.tapcard.TapSigner,
    modifier: Modifier = Modifier,
) {
    val scope = rememberCoroutineScope()
    var isSubmitting by remember { mutableStateOf(false) }

    TapSignerSheetLayout(
        testTag = "tapSignerImportRetry",
        modifier = modifier.padding(horizontal = 16.dp),
        header = {
            Row(
                modifier = Modifier.fillMaxWidth().padding(top = 20.dp),
                horizontalArrangement = Arrangement.Start,
            ) {
                TextButton(onClick = { app.sheetState = null }) {
                    Text(stringResource(R.string.scoped_common_cancel), fontWeight = FontWeight.SemiBold)
                }
            }
        },
        content = {
            Icon(
                imageVector = Icons.Default.Warning,
                contentDescription = stringResource(R.string.scoped_common_warning),
                modifier = Modifier.size(100.dp),
                tint = Color.Yellow,
            )

            Spacer(modifier = Modifier.height(20.dp))

            Text(
                text = "Import needs to continue",
                style = MaterialTheme.typography.headlineMedium,
                fontWeight = FontWeight.Bold,
            )

            Text(
                text =
                    "The card operation may have changed the card. Scan the same card again to verify its state.",
                style = MaterialTheme.typography.bodyMedium,
                textAlign = TextAlign.Center,
                modifier = Modifier.padding(top = 12.dp),
            )
        },
        action = {
            Button(
                onClick = {
                    if (isSubmitting) return@Button
                    isSubmitting = true
                    scope.launch {
                        try {
                            val nfc = manager.getOrCreateNfc(tapSigner)
                            manager.beginScan(UiText.resource(R.string.tap_signer_hold_continue_import))
                            val result = try {
                                runCatchingCancellable(
                                    "TapSignerImportRetry",
                                    "TapSigner import continuation failed",
                                ) {
                                    nfc.continueDerive(manager.operationCallbacks())
                                }
                            } finally {
                                manager.endScan()
                            }
                            val deriveInfo = result.getOrNull()
                            val error = result.exceptionOrNull()

                            when {
                                deriveInfo != null -> {
                                    manager.resetRoute(TapSignerRoute.ImportSuccess(tapSigner, deriveInfo))
                                }
                                error is TapSignerOperationRetryException -> {
                                    Log.w("TapSignerImportRetry", "Import continuation still needs a retry")
                                    manager.errorMessage =
                                        UiText.resource(R.string.tap_signer_import_needs_scan)
                                }
                                error != null && isAuthError(error) -> {
                                    app.sheetState = null
                                    app.alertState =
                                        TaggedItem(
                                            AppAlertState.TapSignerWrongPin(
                                                tapSigner,
                                                AfterPinAction.Derive,
                                            ),
                                        )
                                }
                                error != null ->
                                    manager.errorMessage = UiText.resource(R.string.tap_signer_connection_failed)
                            }
                        } finally {
                            isSubmitting = false
                        }
                    }
                },
                enabled = !isSubmitting,
                modifier = Modifier.fillMaxWidth().padding(bottom = 30.dp).testTag("tapSignerImportRetry.retry"),
            ) {
                Text(if (isSubmitting) "Working…" else "Continue Import")
            }
        },
    )
}
