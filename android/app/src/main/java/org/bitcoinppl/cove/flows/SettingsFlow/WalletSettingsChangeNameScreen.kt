package org.bitcoinppl.cove.flows.SettingsFlow

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Clear
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.dp
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove_core.WalletManagerAction

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun WalletSettingsChangeNameScreen(
    app: AppManager,
    manager: WalletManager,
    modifier: Modifier = Modifier,
) {
    val metadata = manager.walletMetadata
    val focusRequester = remember { FocusRequester() }
    val focusManager = LocalFocusManager.current

    // show error if metadata is not available
    if (metadata == null) {
        Box(
            modifier = modifier.fillMaxSize(),
            contentAlignment = Alignment.Center,
        ) {
            Column(horizontalAlignment = Alignment.CenterHorizontally) {
                Text(
                    text = stringResource(R.string.settings_wallet_failed_load),
                    style = MaterialTheme.typography.bodyLarge,
                    color = MaterialTheme.colorScheme.error,
                )
                TextButton(onClick = { app.popRoute() }) {
                    Text(stringResource(R.string.settings_action_go_back))
                }
            }
        }
        return
    }

    // the field owns its text for this wallet, so a saved name reconciled back mid-typing can't
    // reset it, and it opens with the cursor after the name, ready to type onto it
    var name by remember(metadata.id) {
        mutableStateOf(TextFieldValue(metadata.name, selection = TextRange(metadata.name.length)))
    }
    var isError by remember { mutableStateOf(false) }

    // auto-focus the text field when screen appears
    LaunchedEffect(Unit) {
        focusRequester.requestFocus()
    }

    Scaffold(
        modifier =
            modifier
                .fillMaxSize()
                .padding(WindowInsets.safeDrawing.asPaddingValues()),
        topBar = {
            SettingsTopAppBar(
                title = stringResource(R.string.label_wallet_name),
                onBack = { app.popRoute() },
                modifier = Modifier.height(56.dp),
            )
        },
        content = { paddingValues ->
            Column(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(paddingValues)
                        .padding(horizontal = 16.dp),
            ) {
                OutlinedTextField(
                    value = name,
                    onValueChange = { newValue ->
                        val textChanged = newValue.text != name.text
                        name = newValue
                        if (!textChanged) return@OutlinedTextField

                        val newName = newValue.text
                        isError = newName.isBlank()
                        // only dispatch if name is not blank
                        if (newName.isNotBlank()) {
                            manager.dispatch(WalletManagerAction.UpdateName(newName))
                        }
                    },
                    label = { Text(stringResource(R.string.label_wallet_name)) },
                    trailingIcon = {
                        if (name.text.isNotEmpty()) {
                            IconButton(onClick = { name = TextFieldValue("") }) {
                                Icon(
                                    imageVector = Icons.Filled.Clear,
                                    contentDescription = stringResource(R.string.settings_content_description_clear),
                                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                    },
                    isError = isError,
                    supportingText =
                        if (isError) {
                            { Text(stringResource(R.string.settings_wallet_name_empty)) }
                        } else {
                            null
                        },
                    singleLine = true,
                    keyboardOptions =
                        KeyboardOptions(
                            imeAction = ImeAction.Done,
                        ),
                    keyboardActions =
                        KeyboardActions(
                            onDone = {
                                focusManager.clearFocus()
                            },
                        ),
                    modifier =
                        Modifier
                            .fillMaxWidth()
                            .padding(vertical = 16.dp)
                            .focusRequester(focusRequester)
                            .testTag("walletSettings.changeName.field"),
                )
            }
        },
    )
}
