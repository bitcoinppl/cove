@file:Suppress("PackageNaming")

package org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import org.bitcoinppl.cove.R

/** The per-payment Payjoin switch, shown only for a payment the receiver can join */
@Composable
internal fun PayjoinToggleRow(
    isOn: Boolean,
    enabled: Boolean,
    onChange: (Boolean) -> Unit,
) {
    // the whole row toggles and carries the checked state, so ui tests read it from the tag
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .toggleable(value = isOn, enabled = enabled, role = Role.Switch, onValueChange = onChange)
                .testTag(SEND_CONFIRM_PAYJOIN_TOGGLE_TAG),
        horizontalArrangement = Arrangement.spacedBy(16.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = stringResource(R.string.payjoin_confirm_toggle_title),
                color = MaterialTheme.colorScheme.onSurface,
                fontSize = 13.sp,
                fontWeight = FontWeight.SemiBold,
            )
            Text(
                text = stringResource(R.string.payjoin_confirm_toggle_subtitle),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                fontSize = 12.sp,
            )
        }

        Switch(checked = isOn, onCheckedChange = null, enabled = enabled)
    }
}
