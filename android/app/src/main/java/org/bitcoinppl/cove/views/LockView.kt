// the lock window and the wipe failure dialogs belong to the lock screen and must show while the
// app is locked, so they use the Compose Dialog and AlertDialog rather than the lock-aware wrappers
@file:Suppress("ForbiddenImport")

package org.bitcoinppl.cove.views

import android.content.Intent
import android.provider.Settings
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.MutableTransitionState
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Fingerprint
import androidx.compose.material3.Button
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import org.bitcoinppl.cove.ui.theme.callout
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.DialogWindowProvider
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.Auth
import org.bitcoinppl.cove.BiometricPolicy
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.UnlockMode
import org.bitcoinppl.cove.WIPE_FAILURE_MESSAGE
import org.bitcoinppl.cove.WIPE_FAILURE_TITLE
import org.bitcoinppl.cove.WipePresentationState
import org.bitcoinppl.cove.findFragmentActivity
import org.bitcoinppl.cove_core.AuthType

private enum class Screen {
    BIOMETRIC,
    PIN,
}

@Composable
fun LockView(
    content: @Composable () -> Unit,
) {
    val auth = Auth
    var screen by remember { mutableStateOf(Screen.BIOMETRIC) }
    val context = LocalContext.current
    val activity = context.findFragmentActivity()
    val biometricManager = remember { BiometricManager.from(context) }
    val biometricTitle = stringResource(R.string.lock_unlock_cove)
    val biometricSubtitle = stringResource(R.string.lock_use_biometric)
    val cancelTitle = stringResource(R.string.scoped_common_cancel)

    val isBiometricAvailable = remember { BiometricPolicy.isAvailable(biometricManager) }

    // keep promptInfo cached (it's just config, doesn't go stale)
    val promptInfo =
        remember(biometricTitle, biometricSubtitle, cancelTitle) {
            BiometricPolicy.promptInfo(
                title = "Unlock Cove",
                subtitle = "Use your biometric to unlock",
                negativeButtonText = "Cancel",
            )
        }

    // track timeout job to cancel if biometric completes normally
    var biometricTimeoutJob by remember { mutableStateOf<Job?>(null) }
    val mainScope = rememberCoroutineScope()

    // trigger function creates FRESH BiometricPrompt each time (like iOS creates fresh LAContext)
    fun triggerBiometric() {
        val act = activity ?: return
        if (auth.isUsingBiometrics) return

        auth.isUsingBiometrics = true

        // cancel any existing timeout
        biometricTimeoutJob?.cancel()

        // set timeout to reset flag if biometric prompt hangs without callback
        biometricTimeoutJob =
            mainScope.launch {
                delay(30_000) // 30 second timeout
                if (auth.isUsingBiometrics) {
                    Log.w("LockView", "Biometric prompt timed out after 30s without callback")
                    auth.isUsingBiometrics = false
                }
            }

        val biometricPrompt =
            BiometricPrompt(
                act,
                ContextCompat.getMainExecutor(context),
                object : BiometricPrompt.AuthenticationCallback() {
                    override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                        super.onAuthenticationError(errorCode, errString)
                        biometricTimeoutJob?.cancel()
                        auth.isUsingBiometrics = false
                        logBiometricError(errorCode, errString)
                    }

                    override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                        super.onAuthenticationSucceeded(result)
                        biometricTimeoutJob?.cancel()
                        auth.isUsingBiometrics = false
                        auth.completeMainBiometricAuthentication()
                    }

                    override fun onAuthenticationFailed() {
                        super.onAuthenticationFailed()
                        Log.w("LockView", "Biometric authentication failed - user can retry")
                    }
                },
            )

        biometricPrompt.authenticate(promptInfo)
    }

    // set screen to biometric when locked with biometric auth
    // (don't trigger biometric here - BiometricView's LaunchedEffect does that)
    LaunchedEffect(auth.isLocked, auth.type) {
        if (auth.isLocked && (auth.type == AuthType.BIOMETRIC || auth.type == AuthType.BOTH)) {
            if (isBiometricAvailable) {
                screen = Screen.BIOMETRIC
            }
        }
    }

    // keeps the lock window up until the unlock animation finishes
    val lockTransition = remember { MutableTransitionState(auth.isLocked) }
    lockTransition.targetState = auth.isLocked

    Box(modifier = Modifier.fillMaxSize()) {
        // main content, kept composed so its state survives the lock, but cleared from the
        // semantics tree while locked: the lock window only covers this window, so accessibility
        // services could otherwise still read the screen under it and invoke its actions
        Box(
            modifier =
                if (auth.isLocked) {
                    Modifier.fillMaxSize().clearAndSetSemantics {}
                } else {
                    Modifier.fillMaxSize()
                },
        ) {
            content()
        }

        // the lock gets its own window, opened after any dialog or sheet that was up when the app
        // locked, so it covers them and a picker result held in one can still reach the PIN
        if (lockTransition.currentState || lockTransition.targetState) {
            Dialog(
                // back sends the app away instead of navigating underneath the lock
                onDismissRequest = { activity?.moveTaskToBack(true) },
                properties =
                    DialogProperties(
                        dismissOnClickOutside = false,
                        usePlatformDefaultWidth = false,
                        decorFitsSystemWindows = false,
                    ),
            ) {
                val dialogWindow = (LocalView.current.parent as? DialogWindowProvider)?.window
                SideEffect { dialogWindow?.setDimAmount(0f) }

                AnimatedVisibility(
                    visibleState = lockTransition,
                    enter = slideInVertically { it },
                    exit = slideOutVertically { it },
                ) {
                    Box(
                        modifier =
                            Modifier
                                .fillMaxSize()
                                .background(Color.Black)
                                .semantics { testTagsAsResourceId = true },
                        contentAlignment = Alignment.Center,
                    ) {
                        LockScreenContent(
                            screen = screen,
                            isBiometricAvailable = isBiometricAvailable,
                            onScreenChange = { screen = it },
                            onBiometricTap = { triggerBiometric() },
                            onResetBiometricFlag = {
                                biometricTimeoutJob?.cancel()
                                auth.isUsingBiometrics = false
                            },
                        )
                    }
                }
            }
        }

        when (val wipeState = auth.wipePresentationState) {
            is WipePresentationState.ShutdownBlocked -> {
                AlertDialog(
                    onDismissRequest = {},
                    title = { Text(WIPE_FAILURE_TITLE) },
                    text = { Text(WIPE_FAILURE_MESSAGE) },
                    confirmButton = {
                        TextButton(onClick = { auth.retryWipe(wipeState.attemptId) }) {
                            Text("Retry")
                        }
                    },
                    dismissButton = {
                        TextButton(onClick = { auth.cancelWipe(wipeState.attemptId) }) {
                            Text("Cancel")
                        }
                    },
                )
            }

            WipePresentationState.Failed -> {
                AlertDialog(
                    onDismissRequest = auth::clearWipeFailure,
                    title = { Text(WIPE_FAILURE_TITLE) },
                    text = { Text(WIPE_FAILURE_MESSAGE) },
                    confirmButton = {
                        TextButton(onClick = auth::clearWipeFailure) { Text("OK") }
                    },
                )
            }

            WipePresentationState.Idle, WipePresentationState.Running -> Unit
        }
    }
}

@Composable
private fun LockScreenContent(
    screen: Screen,
    isBiometricAvailable: Boolean,
    onScreenChange: (Screen) -> Unit,
    onBiometricTap: () -> Unit,
    onResetBiometricFlag: () -> Unit,
) {
    val auth = Auth

    when {
        // biometric not available but auth type is biometric only
        auth.type == AuthType.BIOMETRIC && !isBiometricAvailable -> {
            PermissionsNeeded()
        }

        // show biometric screen
        screen == Screen.BIOMETRIC && (auth.type == AuthType.BIOMETRIC || auth.type == AuthType.BOTH) && isBiometricAvailable -> {
            BiometricView(
                showBoth = auth.type == AuthType.BOTH,
                onBiometricTap = onBiometricTap,
                onEnterPinTap = { onScreenChange(Screen.PIN) },
                onResetBiometricFlag = onResetBiometricFlag,
            )
        }

        // show PIN screen
        else -> {
            NumberPadPinView(
                title = "Enter Cove PIN",
                isPinCorrect = { pin ->
                    when (auth.handleAndReturnUnlockMode(pin)) {
                        UnlockMode.MAIN, UnlockMode.DECOY, UnlockMode.WIPE -> true
                        UnlockMode.LOCKED -> false
                    }
                },
                backAction =
                    if (auth.type == AuthType.BOTH && isBiometricAvailable) {
                        { onScreenChange(Screen.BIOMETRIC) }
                    } else {
                        null
                    },
            )
        }
    }
}

/** Asks for biometric permissions where a biometric-only lock has no PIN to fall back to */
@Composable
internal fun PermissionsNeeded() {
    val context = LocalContext.current

    Column(
        modifier =
            Modifier
                .fillMaxWidth()
                .padding(horizontal = 50.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Text(
            text = stringResource(R.string.lock_permissions_needed),
            style = MaterialTheme.typography.callout,
            textAlign = TextAlign.Center,
            color = Color.White,
        )

        Spacer(modifier = Modifier.height(20.dp))

        Button(
            onClick = {
                val intent = Intent(Settings.ACTION_SECURITY_SETTINGS)
                context.startActivity(intent)
            },
        ) {
            Text(stringResource(R.string.lock_open_settings))
        }
    }
}

@Composable
internal fun BiometricView(
    showBoth: Boolean,
    onBiometricTap: () -> Unit,
    onEnterPinTap: () -> Unit,
    onResetBiometricFlag: () -> Unit,
) {
    val lifecycleOwner = LocalLifecycleOwner.current

    // trigger biometric when Activity is RESUMED
    // BiometricPrompt fails silently if called during onStart, before onResume
    DisposableEffect(lifecycleOwner) {
        val observer =
            LifecycleEventObserver { _, event ->
                when (event) {
                    Lifecycle.Event.ON_RESUME -> {
                        // reset stuck flag before triggering (in case previous attempt hung)
                        onResetBiometricFlag()
                        onBiometricTap()
                    }
                    Lifecycle.Event.ON_PAUSE -> {
                        // reset flag when leaving the biometric screen
                        onResetBiometricFlag()
                    }
                    else -> {}
                }
            }
        lifecycleOwner.lifecycle.addObserver(observer)

        // also trigger immediately if already resumed (fixes race condition where
        // composable enters composition after ON_RESUME event already fired)
        if (lifecycleOwner.lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) {
            onResetBiometricFlag()
            onBiometricTap()
        }

        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            onResetBiometricFlag()
        }
    }

    Column(
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        // biometric icon and text
        Surface(
            modifier =
                Modifier
                    .size(100.dp)
                    .clickable(
                        onClick = onBiometricTap,
                        indication = null,
                        interactionSource = remember { MutableInteractionSource() },
                    ),
            shape = RoundedCornerShape(10.dp),
            color = Color.White.copy(alpha = 0.1f),
        ) {
            Column(
                modifier = Modifier.fillMaxSize(),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = androidx.compose.foundation.layout.Arrangement.Center,
            ) {
                Icon(
                    imageVector = Icons.Default.Fingerprint,
                    contentDescription = stringResource(R.string.lock_biometric),
                    tint = Color.White,
                    modifier = Modifier.size(48.dp),
                )
                Spacer(modifier = Modifier.height(6.dp))
                Text(
                    text = stringResource(R.string.lock_tap_to_unlock),
                    fontSize = 11.sp,
                    color = Color.Gray,
                )
            }
        }

        // enter PIN button (only shown if auth type is BOTH)
        if (showBoth) {
            Spacer(modifier = Modifier.height(12.dp))

            Surface(
                modifier =
                    Modifier
                        .clickable(
                            onClick = onEnterPinTap,
                            indication = null,
                            interactionSource = remember { MutableInteractionSource() },
                        ),
                shape = RoundedCornerShape(10.dp),
                color = Color.White.copy(alpha = 0.1f),
            ) {
                Text(
                    text = stringResource(R.string.lock_enter_cove_pin),
                    color = Color.White,
                    modifier = Modifier.padding(horizontal = 20.dp, vertical = 10.dp),
                    fontWeight = FontWeight.Normal,
                )
            }
        }
    }
}

private val userCancelledBiometricErrors =
    setOf(
        BiometricPrompt.ERROR_USER_CANCELED,
        BiometricPrompt.ERROR_NEGATIVE_BUTTON,
        BiometricPrompt.ERROR_CANCELED,
    )

// the prompt ends for good here, so a lockout or hardware error must be visible in diagnostics
private fun logBiometricError(
    errorCode: Int,
    errString: CharSequence,
) {
    if (errorCode in userCancelledBiometricErrors) {
        Log.i("LockView", "Biometric prompt dismissed: code $errorCode")
        return
    }

    Log.w("LockView", "Biometric prompt ended with error code $errorCode: $errString")
}
