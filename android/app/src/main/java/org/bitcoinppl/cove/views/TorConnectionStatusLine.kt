package org.bitcoinppl.cove.views

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.ui.theme.CoveColor
import org.bitcoinppl.cove_core.TorStatus

/**
 * A one-line Tor status at the bottom of Settings and the sidebar while Tor is on, which opens
 * the Tor screen when tapped; it shows nothing while Tor is off
 */
@Composable
fun TorConnectionStatusLine(
    status: TorStatus,
    textColor: Color,
    testTag: String,
    onOpenTor: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val (title, dotColor) =
        when (status) {
            is TorStatus.Off -> return
            is TorStatus.Starting ->
                stringResource(R.string.tor_line_starting, status.percent.toInt()) to CoveColor.WarningOrange
            is TorStatus.Ready -> stringResource(R.string.tor_line_ready) to CoveColor.SuccessGreen
            is TorStatus.UsingProxy -> stringResource(R.string.tor_line_using_proxy) to CoveColor.SuccessGreen
            is TorStatus.Failed -> stringResource(R.string.tor_line_failed) to CoveColor.ErrorRed
        }

    Row(
        modifier = modifier.clickable(onClick = onOpenTor).padding(vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(modifier = Modifier.size(8.dp).background(dotColor, CircleShape))

        Text(
            text = title,
            style = MaterialTheme.typography.bodySmall,
            color = textColor,
            modifier = Modifier.testTag(testTag),
        )
    }
}
