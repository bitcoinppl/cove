@file:Suppress("PackageNaming")

package org.bitcoinppl.cove.flows.SettingsFlow

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.TorManager
import org.bitcoinppl.cove.displayMessage
import org.bitcoinppl.cove.ui.theme.MaterialSpacing
import org.bitcoinppl.cove.views.MaterialSection
import org.bitcoinppl.cove.views.SectionHeader
import org.bitcoinppl.cove_core.TorManagerAction
import org.bitcoinppl.cove_core.TorManagerException
import org.bitcoinppl.cove_core.TorMode
import org.bitcoinppl.cove_core.TorStatus

/** What Check Connection last found, while the saved mode and its route stay the ones it checked */
private sealed interface TorCheckState {
    data object Idle : TorCheckState

    data object Running : TorCheckState

    data class Finished(
        val message: String,
    ) : TorCheckState
}

/** Status and Check Connection for the saved mode, or Switching while a pick is applied */
@Composable
internal fun TorStatusSection(
    manager: TorManager,
    savedMode: TorMode?,
    isSwitching: Boolean,
) {
    val scope = rememberCoroutineScope()
    val isTorText = stringResource(R.string.tor_check_is_tor)
    val notTorText = stringResource(R.string.tor_check_not_tor)

    var check by remember { mutableStateOf<TorCheckState>(TorCheckState.Idle) }
    var checkJob by remember { mutableStateOf<Job?>(null) }

    // a check describes the mode it ran under, so a new saved mode or a pick still being
    // applied drops the result and stops a check still running for the old one
    LaunchedEffect(savedMode, isSwitching) {
        checkJob?.cancel()
        checkJob = null
        check = TorCheckState.Idle
    }

    // a restart, like the one after a closed local proxy, keeps the saved mode but replaces the
    // route an earlier check went through
    val carriesTraffic = manager.status.let { it is TorStatus.Ready || it is TorStatus.UsingProxy }
    LaunchedEffect(carriesTraffic) {
        if (!carriesTraffic) {
            checkJob?.cancel()
            checkJob = null
            check = TorCheckState.Idle
        }
    }

    fun checkConnection() {
        checkJob?.cancel()
        check = TorCheckState.Running
        checkJob = scope.launch {
            check =
                try {
                    val result = manager.checkConnection()
                    TorCheckState.Finished(if (result.isTor) isTorText else notTorText)
                } catch (e: TorManagerException) {
                    TorCheckState.Finished(e.displayMessage())
                }
        }
    }

    SectionHeader(stringResource(R.string.tor_section_status))
    MaterialSection {
        Column(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .padding(MaterialSpacing.medium),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            // while a pick is being applied the status still describes the old mode
            if (isSwitching) {
                TorSwitchingRow()
            } else {
                TorStatusRow(status = manager.status, onRetry = { manager.dispatch(TorManagerAction.Restart) })
            }

            if (!isSwitching && savedMode != null && savedMode !is TorMode.Off) {
                TorCheckConnection(check = check, onCheck = ::checkConnection)
            }
        }
    }
}

@Composable
private fun TorSwitchingRow() {
    Row(
        horizontalArrangement = Arrangement.spacedBy(MaterialSpacing.small),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        CircularProgressIndicator(modifier = Modifier.size(16.dp), strokeWidth = 2.dp)

        Text(
            text = stringResource(R.string.tor_status_switching),
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.testTag("tor.status"),
        )
    }
}

@Composable
private fun TorStatusRow(
    status: TorStatus,
    onRetry: () -> Unit,
) {
    val label =
        when (status) {
            is TorStatus.Off -> stringResource(R.string.tor_status_off)
            is TorStatus.Starting -> stringResource(R.string.tor_status_starting, status.percent.toInt())
            is TorStatus.Ready -> stringResource(R.string.tor_status_ready)
            is TorStatus.Failed -> stringResource(R.string.tor_status_failed)
            is TorStatus.UsingProxy -> stringResource(R.string.tor_status_using_proxy)
        }

    Row(
        horizontalArrangement = Arrangement.spacedBy(MaterialSpacing.small),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (status is TorStatus.Starting) {
            CircularProgressIndicator(modifier = Modifier.size(16.dp), strokeWidth = 2.dp)
        }

        Text(
            text = label,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.testTag("tor.status"),
        )
    }

    if (status is TorStatus.Failed) {
        Text(
            text = status.message,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )

        OutlinedButton(onClick = onRetry, modifier = Modifier.testTag("tor.status.retry")) {
            Text(stringResource(R.string.tor_try_again))
        }
    }
}

@Composable
private fun TorCheckConnection(
    check: TorCheckState,
    onCheck: () -> Unit,
) {
    val isRunning = check is TorCheckState.Running

    OutlinedButton(
        onClick = onCheck,
        enabled = !isRunning,
        modifier = Modifier.fillMaxWidth().testTag("tor.checkConnection"),
    ) {
        if (isRunning) {
            CircularProgressIndicator(modifier = Modifier.size(16.dp), strokeWidth = 2.dp)
            Spacer(modifier = Modifier.width(MaterialSpacing.small))
        }

        Text(stringResource(R.string.tor_check_connection))
    }

    if (check is TorCheckState.Finished) {
        Text(
            text = check.message,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.testTag("tor.checkConnection.result"),
        )
    }
}
