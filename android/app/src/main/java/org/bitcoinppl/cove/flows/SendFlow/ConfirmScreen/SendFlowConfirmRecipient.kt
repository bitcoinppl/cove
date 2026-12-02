@file:Suppress("PackageNaming")

package org.bitcoinppl.cove.flows.SendFlow.ConfirmScreen

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.utils.toComposeColor
import org.bitcoinppl.cove.views.AddressText
import org.bitcoinppl.cove.views.KeyValueRow
import org.bitcoinppl.cove_core.RecipientAddressCheck
import org.bitcoinppl.cove_core.TransferRecipient

/**
 * The picked wallet's card when the user sent to one of their own wallets, otherwise the bare address
 */
@Composable
internal fun SendingTo(
    address: String,
    recipient: TransferRecipient?,
    onClick: () -> Unit,
) {
    if (recipient != null) {
        TransferRecipientSummary(
            recipient = recipient,
            modifier = Modifier.clickable(onClick = onClick),
        )
    } else {
        AddressRow(address = address, onAddressClick = onClick)
    }
}

@Composable
private fun AddressRow(
    address: String,
    onAddressClick: () -> Unit,
) {
    KeyValueRow(
        modifier =
            Modifier
                .fillMaxWidth()
                .clickable(onClick = onAddressClick),
        valueWeight = 2f,
        labelContent = {
            Text(
                text = stringResource(R.string.label_address),
                modifier = Modifier.fillMaxWidth(),
                style = TextStyle(fontSize = 13.sp),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        },
        valueContent = {
            AddressText(
                address = address,
                modifier = Modifier.fillMaxWidth(),
                style = TextStyle(fontSize = 13.sp, fontWeight = FontWeight.SemiBold),
                color = MaterialTheme.colorScheme.onSurface,
                textAlign = TextAlign.Right,
                maxLines = 4,
            )
        },
    )
}

/**
 * the user's own wallet a transfer pays, with the address it handed out
 */
@Composable
private fun TransferRecipientSummary(
    recipient: TransferRecipient,
    modifier: Modifier = Modifier,
) {
    Column(
        modifier =
            modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(16.dp))
                .background(MaterialTheme.colorScheme.surfaceContainerHigh)
                .padding(16.dp)
                .testTag("sendFlowConfirm.transferRecipient"),
    ) {
        Text(
            text = stringResource(R.string.label_to_wallet),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            fontSize = 11.sp,
            fontWeight = FontWeight.SemiBold,
            letterSpacing = 0.6.sp,
        )
        Spacer(Modifier.height(10.dp))
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(
                modifier =
                    Modifier
                        .size(8.dp)
                        .clip(CircleShape)
                        .background(recipient.color.toComposeColor()),
            )
            Spacer(Modifier.width(8.dp))
            Text(
                text = recipient.name,
                color = MaterialTheme.colorScheme.onSurface,
                fontSize = 15.sp,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.testTag("sendFlowConfirm.transferRecipient.name"),
            )
        }
        Spacer(Modifier.height(10.dp))
        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
        Spacer(Modifier.height(10.dp))
        // no line limit: the card asks the user to check this address, so it shows all of it
        AddressText(
            address = recipient.address.spacedOut(),
            modifier = Modifier.fillMaxWidth(),
            style = TextStyle(fontSize = 13.sp),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )

        // cove derived a hardware wallet's address from its public key, so the device itself is
        // the one place that can confirm it
        if (recipient.addressCheck == RecipientAddressCheck.ON_DEVICE) {
            Spacer(Modifier.height(10.dp))
            Text(
                text = stringResource(R.string.label_check_address_on_device),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                fontSize = 12.sp,
                modifier = Modifier.testTag("sendFlowConfirm.transferRecipient.checkOnDevice"),
            )
        }
    }
}
