package org.bitcoinppl.cove.flows.SettingsFlow

import org.bitcoinppl.cove_core.NewPinException
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.compose.foundation.layout.Column
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Fingerprint
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.LockOpen
import androidx.compose.material.icons.filled.TheaterComedy
import androidx.compose.material.icons.filled.Warning
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext

import androidx.compose.ui.res.stringResource
import androidx.core.content.ContextCompat
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.BiometricPolicy
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.findFragmentActivity
import org.bitcoinppl.cove.localizedMessage
import org.bitcoinppl.cove.views.MaterialDivider
import org.bitcoinppl.cove.views.MaterialSection
import org.bitcoinppl.cove.views.MaterialSettingsItem
import org.bitcoinppl.cove.views.SectionHeader
import org.bitcoinppl.cove_core.AuthManagerAction
import org.bitcoinppl.cove_core.AuthManagerException
import org.bitcoinppl.cove_core.AuthType
import org.bitcoinppl.cove_core.PinUpdateFailure
import org.bitcoinppl.cove_core.SecurityAlertState
import org.bitcoinppl.cove_core.SecuritySettingsAction
import org.bitcoinppl.cove_core.SecuritySettingsResult
import org.bitcoinppl.cove_core.SecuritySheetState
import org.bitcoinppl.cove.displayMessage

@Composable
internal fun SecuritySection(app: org.bitcoinppl.cove.AppManager) {
    val context = LocalContext.current
    val activity = context.findFragmentActivity()
    val auth = Auth
    val biometricManager = remember { BiometricManager.from(context) }

    val isBiometricAvailable = remember { BiometricPolicy.isAvailable(biometricManager) }

    // sheet and alert state (using Rust enums)
    var sheetState: SecuritySheetState by remember { mutableStateOf(SecuritySheetState.NONE) }
    var alertState: SecurityAlertState? by remember { mutableStateOf(null) }
    var decoyPinConfirmation: SecuritySettingsAction? by remember { mutableStateOf(null) }
    val decoyModeState = remember { SecurityDecoyModeState() }

    // computed toggle values
    val isBiometricEnabled = decoyModeState.isBiometricEnabled(auth)
    val isPinEnabled = decoyModeState.isPinEnabled(auth)
    val isWipeDataPinEnabled = decoyModeState.isWipeDataPinEnabled(auth)
    val isDecoyPinEnabled = decoyModeState.isDecoyPinEnabled(auth)

    // handle security result from Rust validation
    fun handleSecurityResult(result: SecuritySettingsResult) {
        when (result) {
            is SecuritySettingsResult.ProceedToSheet -> sheetState = result.v1
            is SecuritySettingsResult.ShowAlert -> alertState = result.v1
            is SecuritySettingsResult.DecoyPinThenLocalUpdate -> decoyPinConfirmation = result.v1
        }
    }

    // toggle handlers using Rust validation
    fun onBiometricToggle(enable: Boolean) {
        val action = SecuritySettingsAction.ToggleBiometric(enable)
        val result = auth.validateSecurityAction(action)
        handleSecurityResult(result)
    }

    fun onPinToggle(enable: Boolean) {
        val action = SecuritySettingsAction.TogglePin(enable)
        val result = auth.validateSecurityAction(action)
        handleSecurityResult(result)
    }

    fun onWipeDataPinToggle(enable: Boolean) {
        val action = SecuritySettingsAction.ToggleWipeDataPin(enable)
        val result = auth.validateSecurityAction(action)
        handleSecurityResult(result)
    }

    fun onDecoyPinToggle(enable: Boolean) {
        val action = SecuritySettingsAction.ToggleDecoyPin(enable)
        val result = auth.validateSecurityAction(action)
        handleSecurityResult(result)
    }

    // setter functions
    fun setPin(pin: String) {
        sheetState = SecuritySheetState.NONE
        if (auth.isInDecoyMode()) {
            decoyModeState.enablePin()
            return
        }

        try {
            auth.setPin(pin)
        } catch (e: AuthManagerException.PinSet) {
            val failure = when (e.v1) {
                is NewPinException.SameAsWipeDataPin -> PinUpdateFailure.SAME_AS_WIPE_DATA_PIN
                is NewPinException.SameAsDecoyPin -> PinUpdateFailure.SAME_AS_DECOY_PIN
            }
            alertState = SecurityAlertState.ExtraSetPinError(failure)
        } catch (e: AuthManagerException) {
            Log.e("SecuritySection", "PIN update failed", e)
            alertState = SecurityAlertState.ExtraSetPinError(PinUpdateFailure.UPDATE_FAILED)
        }
    }

    fun setWipeDataPin(pin: String) {
        sheetState = SecuritySheetState.NONE
        if (auth.isInDecoyMode()) {
            decoyModeState.enableWipeDataPin()
            return
        }

        try {
            auth.setWipeDataPin(pin)
        } catch (e: AuthManagerException.WipeDataRefused) {
            // a backup failed while the PIN sheet was open, so say why as the toggle does
            alertState = e.v1
        } catch (e: AuthManagerException) {
            Log.e("SecuritySection", "PIN update failed", e)
            alertState = SecurityAlertState.ExtraSetPinError(PinUpdateFailure.UPDATE_FAILED)
        }
    }

    fun setDecoyPin(pin: String) {
        sheetState = SecuritySheetState.NONE
        if (auth.isInDecoyMode()) {
            decoyModeState.enableDecoyPin()
            return
        }

        try {
            auth.setDecoyPin(pin)
        } catch (e: AuthManagerException) {
            Log.e("SecuritySection", "PIN update failed", e)
            alertState = SecurityAlertState.ExtraSetPinError(PinUpdateFailure.UPDATE_FAILED)
        }
    }

    val actionCancel = stringResource(R.string.action_cancel)
    val enableBiometricTitle = stringResource(R.string.settings_biometric_enable_title)
    val enableBiometricSubtitle = stringResource(R.string.settings_biometric_enable_subtitle)
    val disableBiometricTitle = stringResource(R.string.settings_biometric_disable_title)
    val disableBiometricSubtitle = stringResource(R.string.settings_biometric_disable_subtitle)

    val enableBiometricPromptInfo =
        remember(enableBiometricTitle, enableBiometricSubtitle, actionCancel) {
            BiometricPolicy.promptInfo(
                title = "Enable Biometric",
                subtitle = "Authenticate to enable biometric unlock",
                negativeButtonText = "Cancel",
            )
        }

    val disableBiometricPromptInfo =
        remember(disableBiometricTitle, disableBiometricSubtitle, actionCancel) {
            BiometricPolicy.promptInfo(
                title = context.getString(R.string.settings_action_disable_biometric),
                subtitle = "Authenticate to disable biometric unlock",
                negativeButtonText = "Cancel",
            )
        }

    // create fresh BiometricPrompt for enabling biometric (avoids stale closure issues)
    fun triggerEnableBiometric() {
        val act = activity ?: return
        BiometricPrompt(
            act,
            ContextCompat.getMainExecutor(context),
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    super.onAuthenticationError(errorCode, errString)
                    sheetState = SecuritySheetState.NONE
                }

                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    super.onAuthenticationSucceeded(result)
                    auth.dispatch(AuthManagerAction.EnableBiometric)
                    sheetState = SecuritySheetState.NONE
                }

                override fun onAuthenticationFailed() {
                    super.onAuthenticationFailed()
                    Log.w("SecuritySection", "Biometric authentication failed - user can retry")
                }
            },
        ).authenticate(enableBiometricPromptInfo)
    }

    // create fresh BiometricPrompt for disabling biometric (when no PIN is set)
    fun triggerDisableBiometric() {
        val act = activity ?: return
        BiometricPrompt(
            act,
            ContextCompat.getMainExecutor(context),
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    super.onAuthenticationError(errorCode, errString)
                    sheetState = SecuritySheetState.NONE
                }

                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    super.onAuthenticationSucceeded(result)
                    auth.dispatch(AuthManagerAction.DisableBiometric)
                    sheetState = SecuritySheetState.NONE
                }

                override fun onAuthenticationFailed() {
                    super.onAuthenticationFailed()
                    Log.w("SecuritySection", "Biometric authentication failed - user can retry")
                }
            },
        ).authenticate(disableBiometricPromptInfo)
    }

    // trigger biometric prompt when entering biometric states
    LaunchedEffect(sheetState) {
        when (sheetState) {
            SecuritySheetState.ENABLE_BIOMETRIC -> {
                triggerEnableBiometric()
            }
            SecuritySheetState.DISABLE_BIOMETRIC -> {
                // only use biometric prompt if no PIN is set (biometric-only auth)
                if (auth.type == AuthType.BIOMETRIC) {
                    triggerDisableBiometric()
                }
            }
            else -> {}
        }
    }

    SectionHeader(stringResource(R.string.settings_title_security))
    MaterialSection {
        Column {
            var itemCount = 0

            auth.trickPinNotice?.let { notice ->
                TrickPinNotice(notice) { auth.dispatch(AuthManagerAction.DismissTrickPinNotice) }
                MaterialDivider()
            }

            // biometric toggle
            if (isBiometricAvailable) {
                MaterialSettingsItem(
                    title = stringResource(R.string.settings_security_enable_biometric_title),
                    icon = Icons.Default.Fingerprint,
                    isSwitch = true,
                    switchCheckedState = isBiometricEnabled,
                    onCheckChanged = { enabled -> onBiometricToggle(enabled) },
                )
                itemCount++
            }

            // PIN toggle
            if (itemCount > 0) MaterialDivider()
            MaterialSettingsItem(
                title = stringResource(R.string.settings_security_enable_pin_title),
                icon = Icons.Default.Lock,
                isSwitch = true,
                switchCheckedState = isPinEnabled,
                onCheckChanged = { enabled -> onPinToggle(enabled) },
            )
            itemCount++

            // show additional PIN options when PIN is enabled
            if (isPinEnabled) {
                // change PIN
                MaterialDivider()
                MaterialSettingsItem(
                    title = stringResource(R.string.settings_security_change_pin_title),
                    icon = Icons.Default.LockOpen,
                    onClick = {
                        handleSecurityResult(auth.validateSecurityAction(SecuritySettingsAction.ChangePin))
                    },
                )
                itemCount++

                // wipe data PIN toggle
                MaterialDivider()
                MaterialSettingsItem(
                    title = stringResource(R.string.settings_security_enable_wipe_data_pin_title),
                    icon = Icons.Default.Warning,
                    isSwitch = true,
                    switchCheckedState = isWipeDataPinEnabled,
                    onCheckChanged = { enabled -> onWipeDataPinToggle(enabled) },
                )
                itemCount++

                // decoy PIN toggle
                MaterialDivider()
                MaterialSettingsItem(
                    title = stringResource(R.string.settings_security_decoy_enable_title),
                    icon = Icons.Default.TheaterComedy,
                    isSwitch = true,
                    switchCheckedState = isDecoyPinEnabled,
                    onCheckChanged = { enabled -> onDecoyPinToggle(enabled) },
                )
            }
        }
    }

    // alert dialogs
    alertState?.let { state ->
        SecurityAlertDialog(
            state = state,
            callbacks =
                SecurityAlertDialogCallbacks(
                    onDismiss = { alertState = null },
                    onConfirmSheet = { nextSheet ->
                        alertState = null
                        sheetState = nextSheet
                    },
                    onConfirmAlert = { nextAlert ->
                        alertState = nextAlert
                    },
                ),
            auth = auth,
            app = app,
        )
    }

    decoyPinConfirmation?.let { action ->
        DecoyPinConfirmationDialog(
            action = action,
            auth = auth,
            onConfirmed = { confirmed ->
                decoyPinConfirmation = null
                decoyModeState.apply(confirmed)
            },
            onDismiss = { decoyPinConfirmation = null },
        )
    }

    // full-screen sheet dialogs
    // exclude ENABLE_BIOMETRIC (handled by biometric prompt)
    // exclude DISABLE_BIOMETRIC when auth type is BIOMETRIC only (also handled by biometric prompt)
    val showSheetDialog =
        sheetState != SecuritySheetState.NONE &&
            sheetState != SecuritySheetState.ENABLE_BIOMETRIC &&
            !(sheetState == SecuritySheetState.DISABLE_BIOMETRIC && auth.type == AuthType.BIOMETRIC)

    if (showSheetDialog) {
        SecuritySheetDialog(
            state = sheetState,
            callbacks =
                SecuritySheetDialogCallbacks(
                    onDismiss = { sheetState = SecuritySheetState.NONE },
                    onNextState = { nextState -> sheetState = nextState },
                    pinCallbacks =
                        SecuritySheetPinCallbacks(
                            onSetPin = ::setPin,
                            onSetWipeDataPin = ::setWipeDataPin,
                            onSetDecoyPin = ::setDecoyPin,
                        ),
                ),
            auth = auth,
        )
    }
}
