package org.bitcoinppl.cove.cloudbackup

import androidx.annotation.StringRes
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.automirrored.filled.Label
import androidx.compose.material.icons.filled.AccountBalanceWallet
import androidx.compose.material.icons.filled.CalendarToday
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.CloudDone
import androidx.compose.material.icons.filled.CloudOff
import androidx.compose.material.icons.filled.CloudUpload
import androidx.compose.material.icons.filled.DoNotDisturbOn
import androidx.compose.material.icons.filled.PhoneAndroid
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Schedule
import androidx.compose.material.icons.filled.WarningAmber
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.UiText
import org.bitcoinppl.cove.localizedDisplayText
import org.bitcoinppl.cove.ui.theme.caption
import org.bitcoinppl.cove_core.CloudBackupOwnRecord
import org.bitcoinppl.cove_core.CloudBackupOwnRow
import org.bitcoinppl.cove_core.CloudBackupWalletItem
import org.bitcoinppl.cove_core.CloudBackupWalletStatus
import org.bitcoinppl.cove_core.WalletMode
import org.bitcoinppl.cove_core.WalletType
import org.bitcoinppl.cove_core.device.CloudSyncHealth
import org.bitcoinppl.cove_core.types.Network

/**
 * What a row says when this device no longer holds the wallet's secret, which may be recovery
 * words, an extended private key or a TapSigner backup
 */
internal const val CLOUD_BACKUP_SECRET_MISSING_LOCALLY_MESSAGE =
    "This device no longer has what it needs to restore this wallet. Cloud Backup still has a copy."

@Composable
private fun WalletRowsSection(
    title: String,
    wallets: List<CloudBackupWalletItem>,
    modifier: Modifier = Modifier,
    ownRecords: Map<String, CloudBackupOwnRecord> = emptyMap(),
    icon: ImageVector? = null,
    tint: Color? = null,
    bitcoinIcon: Boolean = false,
    onWalletClick: ((CloudBackupWalletItem) -> Unit)? = null,
    showChevron: Boolean = onWalletClick != null,
    operatingRecordId: String? = null,
) {
    CloudBackupTitledContentSection(
        title = title,
        modifier = modifier,
        icon = icon,
        tint = tint,
        bitcoinIcon = bitcoinIcon,
    ) {
        WalletRowsCard(
            wallets = wallets,
            ownRecords = ownRecords,
            onWalletClick = onWalletClick,
            showChevron = showChevron,
            operatingRecordId = operatingRecordId,
        )
    }
}

@Composable
internal fun WalletRowsCard(
    wallets: List<CloudBackupWalletItem>,
    // this device's record of each wallet by record id; a backup not on this device has none
    ownRecords: Map<String, CloudBackupOwnRecord> = emptyMap(),
    onWalletClick: ((CloudBackupWalletItem) -> Unit)? = null,
    showChevron: Boolean = onWalletClick != null,
    operatingRecordId: String? = null,
) {
    val colors = cloudBackupVisualColors()

    CloudBackupGlassCard(
        modifier =
            Modifier
                .fillMaxWidth()
                .padding(horizontal = 14.dp),
    ) {
        Column {
            wallets.forEachIndexed { index, item ->
                val isOperating = operatingRecordId == item.recordId

                WalletItemRow(
                    item = item,
                    ownRecord = ownRecords[item.recordId],
                    action =
                        onWalletClick?.let { onClick ->
                            WalletRowAction(onClick = { onClick(item) }, showChevron = showChevron)
                        },
                    isOperating = isOperating,
                )
                if (index != wallets.lastIndex) {
                    HorizontalDivider(
                        color = colors.divider,
                        modifier = Modifier.padding(horizontal = 14.dp),
                    )
                }
            }
        }
    }
}

@Composable
internal fun CloudBackupHeaderSection(
    lastSync: ULong?,
    syncHealth: CloudSyncHealth,
) {
    val colors = cloudBackupVisualColors()
    val title = cloudBackupHeaderTitle(syncHealth)

    val (icon, tint, label) =
        when (syncHealth) {
            is CloudSyncHealth.Unknown -> Triple(
                Icons.Default.CloudOff,
                colors.secondaryText,
                stringResource(R.string.cloud_backup_health_checking),
            )
            is CloudSyncHealth.AllUploaded -> Triple(
                Icons.Default.CloudDone,
                colors.success,
                stringResource(R.string.cloud_backup_health_all_confirmed),
            )
            is CloudSyncHealth.Uploading -> Triple(
                Icons.Default.CloudUpload,
                colors.cloudBlue,
                stringResource(R.string.cloud_backup_health_uploading),
            )
            is CloudSyncHealth.Failed -> Triple(
                Icons.Default.WarningAmber,
                colors.danger,
                stringResource(R.string.cloud_backup_health_failed),
            )
            is CloudSyncHealth.NoFiles -> Triple(
                Icons.Default.CloudOff,
                colors.secondaryText,
                stringResource(R.string.cloud_backup_health_no_files),
            )
            is CloudSyncHealth.AuthorizationRequired -> Triple(
                Icons.Default.WarningAmber,
                colors.danger,
                stringResource(R.string.cloud_backup_health_authorization_required),
            )
            is CloudSyncHealth.AccountUnavailable -> Triple(
                Icons.Default.WarningAmber,
                colors.danger,
                stringResource(R.string.cloud_backup_status_drive_account_unavailable),
            )
            is CloudSyncHealth.Unavailable -> Triple(
                Icons.Default.CloudOff,
                colors.secondaryText,
                stringResource(R.string.cloud_backup_health_unavailable),
            )
        }

    CloudBackupGlassCard(
        modifier =
            Modifier
                .fillMaxWidth()
                .padding(horizontal = 14.dp, vertical = 12.dp),
        fill = colors.elevatedCardFill,
        border = colors.cardBorder,
    ) {
        Row(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .padding(16.dp),
            horizontalArrangement = Arrangement.spacedBy(12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            CloudBackupIconBubble(
                icon = icon,
                fill = colors.cloudBlueFill,
                tint = colors.cloudBlue,
                size = 48.dp,
                iconSize = 28.dp,
            )

            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(7.dp),
            ) {
                Text(
                    title,
                    style = MaterialTheme.typography.bodyLarge,
                    fontWeight = FontWeight.SemiBold,
                    color = colors.primaryText,
                )

                lastSync?.let {
                    CloudBackupIconText(
                        icon = Icons.Default.Schedule,
                        text = stringResource(R.string.cloud_backup_last_synced, cloudBackupFormattedDate(it)),
                        color = colors.secondaryText,
                        iconSize = 14.dp,
                        textStyle = MaterialTheme.typography.caption,
                    )
                }

                Row(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (syncHealth == CloudSyncHealth.Uploading) {
                        CircularProgressIndicator(
                            modifier = Modifier.size(18.dp),
                            color = colors.cloudBlue,
                            strokeWidth = 2.dp,
                        )
                    } else {
                        Icon(icon, contentDescription = null, tint = tint, modifier = Modifier.size(22.dp))
                    }
                    Text(
                        label,
                        style = MaterialTheme.typography.caption,
                        color = tint,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}

@Composable
internal fun cloudBackupHeaderTitle(syncHealth: CloudSyncHealth): String =
    cloudBackupHeaderTitleText(syncHealth).asString()

internal fun cloudBackupHeaderTitleText(syncHealth: CloudSyncHealth): UiText =
    when (syncHealth) {
        CloudSyncHealth.AllUploaded -> UiText.resource(R.string.cloud_backup_header_active)
        CloudSyncHealth.Uploading -> UiText.resource(R.string.cloud_backup_header_syncing)
        CloudSyncHealth.Unknown -> UiText.resource(R.string.cloud_backup_header_checking)
        CloudSyncHealth.NoFiles,
        is CloudSyncHealth.AuthorizationRequired,
        is CloudSyncHealth.AccountUnavailable,
        CloudSyncHealth.Unavailable,
        is CloudSyncHealth.Failed,
        -> UiText.resource(R.string.cloud_backup_header_attention)
    }

@Composable
internal fun WalletSections(
    title: String,
    rows: List<CloudBackupOwnRow>,
) {
    val upToDateTitle = stringResource(R.string.cloud_backup_wallet_section_up_to_date)
    val grouped =
        rows
            .groupBy { GroupKey(it.wallet.network, it.wallet.walletMode) }
            .toSortedMap()

    Column(verticalArrangement = Arrangement.spacedBy(CloudBackupSectionTitleContentSpacing)) {
        grouped.forEach { (group, items) ->
            val groupTitle = group.localizedTitle()
            val sectionTitle =
                if (title == upToDateTitle) {
                    groupTitle
                } else {
                    stringResource(R.string.cloud_backup_wallet_group_with_status, groupTitle, title)
                }
            WalletRowsSection(
                title = sectionTitle,
                wallets = items.map { it.wallet },
                ownRecords = items.associate { it.wallet.recordId to it.record },
                icon = if (group.network == Network.BITCOIN) null else Icons.Default.AccountBalanceWallet,
                bitcoinIcon = group.network == Network.BITCOIN,
            )
        }
    }
}

private data class GroupKey(
    val network: Network?,
    val walletMode: WalletMode?,
) : Comparable<GroupKey> {
    override fun compareTo(other: GroupKey): Int =
        compareValuesBy(this, other, GroupKey::network, { it.walletMode?.ordinal ?: Int.MAX_VALUE })
}

@Composable
private fun GroupKey.localizedTitle(): String {
    val title = network?.localizedDisplayText()?.asString()
        ?: stringResource(R.string.cloud_backup_wallet_unsupported_network)

    return if (walletMode == WalletMode.DECOY) {
        stringResource(R.string.cloud_backup_wallet_group_decoy, title)
    } else {
        title
    }
}

internal fun cloudBackupWalletRowActionLabel(item: CloudBackupWalletItem): String =
    when (item.syncStatus) {
        // the wallet is already on this device, so its sheet offers only delete
        CloudBackupWalletStatus.ALREADY_ON_DEVICE ->
            "Show delete action for ${item.name}, already on this device"
        else -> "Show restore and delete actions for ${item.name}"
    }

/** What tapping a wallet row does; a row without one has no chevron */
internal data class WalletRowAction(
    val onClick: () -> Unit,
    val showChevron: Boolean = false,
)

@Composable
internal fun WalletItemRow(
    item: CloudBackupWalletItem,
    ownRecord: CloudBackupOwnRecord? = null,
    action: WalletRowAction? = null,
    isOperating: Boolean = false,
    enabled: Boolean = true,
) {
    val colors = cloudBackupVisualColors()
    val primaryMetadata =
        buildList {
            item.network?.localizedDisplayText()?.asString()?.let(::add)
            item.walletType?.localizedDisplayText()?.asString()?.let(::add)
            item.fingerprint?.let(::add)
        }.joinToString(" • ")
    val labelCount = (item.labelCount ?: 0u).toLong().coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
    val labelText = pluralStringResource(R.plurals.cloud_backup_label_count, labelCount, labelCount)
    val updatedAt = item.backupUpdatedAt?.let(::cloudBackupFormattedDate)
    val restoreFailure = item.restoreFailure
    val secretMissingLocally = ownRecord == CloudBackupOwnRecord.SECRET_MISSING_LOCALLY
    val shape = RoundedCornerShape(18.dp)

    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .heightIn(min = 48.dp)
                .clip(shape)
                .cloudBackupActionEnabled(enabled || action == null)
                .then(
                    if (action != null) {
                        Modifier.clickable(
                            enabled = enabled,
                            onClickLabel = cloudBackupWalletRowActionLabel(item),
                            role = Role.Button,
                            onClick = action.onClick,
                        )
                    } else {
                        Modifier
                    },
                )
                // matches the row identifier iOS UI tests read, so tests can tell rows apart by record
                // even when two backups share a wallet name
                .testTag(CloudBackupTags.walletRow(item.recordId))
                .semantics(mergeDescendants = true) {
                    when {
                        isOperating -> stateDescription = "Restore in progress"
                        restoreFailure != null ->
                            stateDescription = "Restore failed. ${restoreFailure.message}"
                        secretMissingLocally -> stateDescription = CLOUD_BACKUP_SECRET_MISSING_LOCALLY_MESSAGE
                    }
                }
                .padding(horizontal = 14.dp, vertical = 12.dp),
        horizontalArrangement = Arrangement.spacedBy(10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (isOperating) {
            CircularProgressIndicator(
                modifier = Modifier.size(22.dp),
                color = colors.cloudBlue,
                strokeWidth = 2.5.dp,
            )
        }

        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    item.name,
                    modifier = Modifier.weight(1f),
                    style = MaterialTheme.typography.bodyLarge,
                    fontWeight = FontWeight.SemiBold,
                    color = colors.primaryText,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
                StatusBadge(status = item.syncStatus)
                if (action?.showChevron == true) {
                    Icon(
                        Icons.AutoMirrored.Default.KeyboardArrowRight,
                        contentDescription = null,
                        tint = colors.secondaryText,
                        modifier = Modifier.size(22.dp),
                    )
                } else if (item.syncStatus == CloudBackupWalletStatus.UNSUPPORTED_VERSION) {
                    Icon(Icons.Default.WarningAmber, contentDescription = null, tint = colors.warning)
                }
            }
            CloudBackupBitcoinMetadataText(primaryMetadata)
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                CloudBackupIconText(
                    icon = Icons.AutoMirrored.Default.Label,
                    text = labelText,
                    color = colors.secondaryText,
                    maxLines = 1,
                    modifier = Modifier.widthIn(max = 70.dp),
                )
                updatedAt?.let {
                    Text("•", color = colors.secondaryText, style = MaterialTheme.typography.caption)
                    CloudBackupIconText(
                        icon = Icons.Default.CalendarToday,
                        text = it,
                        color = colors.secondaryText,
                        maxLines = 1,
                        modifier = Modifier.weight(1f),
                    )
                }
            }

            restoreFailure?.let { failure ->
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.Top,
                ) {
                    Icon(
                        Icons.Default.WarningAmber,
                        contentDescription = null,
                        tint = colors.danger,
                        modifier = Modifier.size(18.dp),
                    )
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            "Restore failed",
                            style = MaterialTheme.typography.bodySmall,
                            fontWeight = FontWeight.SemiBold,
                            color = colors.danger,
                        )
                        Text(
                            failure.message,
                            style = MaterialTheme.typography.bodySmall,
                            color = colors.primaryText,
                        )
                    }
                }
            }

            if (secretMissingLocally) {
                SecretMissingLocallyNotice()
            }
        }
    }
}

@Composable
private fun SecretMissingLocallyNotice() {
    val colors = cloudBackupVisualColors()

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.Top,
    ) {
        Icon(
            Icons.Default.WarningAmber,
            contentDescription = null,
            tint = colors.warning,
            modifier = Modifier.size(18.dp),
        )
        Text(
            CLOUD_BACKUP_SECRET_MISSING_LOCALLY_MESSAGE,
            style = MaterialTheme.typography.bodySmall,
            color = colors.primaryText,
        )
    }
}

@Composable
private fun StatusBadge(
    status: CloudBackupWalletStatus,
) {
    val style = StatusBadgeStyle.forStatus(status, cloudBackupVisualColors())

    Surface(
        color = style.fill,
        shape = CircleShape,
        border = BorderStroke(1.dp, style.border),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 7.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(style.icon, contentDescription = null, tint = style.color, modifier = Modifier.size(12.dp))
            Text(
                stringResource(style.label),
                style = MaterialTheme.typography.caption,
                color = style.color,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

private data class StatusBadgeStyle(
    @param:StringRes val label: Int,
    val color: Color,
    val fill: Color,
    val border: Color,
    val icon: ImageVector,
) {
    companion object {
        fun forStatus(
            status: CloudBackupWalletStatus,
            colors: CloudBackupVisualColors,
        ): StatusBadgeStyle {
            fun warning(@StringRes label: Int, icon: ImageVector = Icons.Default.WarningAmber) =
                StatusBadgeStyle(label, colors.warning, colors.warningFill, colors.warningBorder, icon)

            fun cloud(@StringRes label: Int, icon: ImageVector) =
                StatusBadgeStyle(
                    label,
                    colors.cloudBlue,
                    colors.cloudBlueFill,
                    colors.cloudBlue.copy(alpha = 0.48f),
                    icon,
                )

            return when (status) {
                CloudBackupWalletStatus.DIRTY -> warning(R.string.cloud_backup_wallet_status_dirty)
                CloudBackupWalletStatus.UPLOADING,
                CloudBackupWalletStatus.UPLOADED_PENDING_CONFIRMATION,
                -> cloud(R.string.cloud_backup_wallet_status_syncing, Icons.Default.Refresh)
                CloudBackupWalletStatus.CONFIRMED -> StatusBadgeStyle(
                    R.string.cloud_backup_wallet_status_confirmed,
                    colors.success,
                    colors.successFill,
                    colors.successBorder,
                    Icons.Default.Check,
                )
                CloudBackupWalletStatus.FAILED -> StatusBadgeStyle(
                    R.string.cloud_backup_wallet_status_failed,
                    colors.danger,
                    colors.dangerFill,
                    colors.dangerBorder,
                    Icons.Default.WarningAmber,
                )
                CloudBackupWalletStatus.DELETED_FROM_DEVICE ->
                    warning(R.string.cloud_backup_wallet_status_not_on_device, Icons.Default.DoNotDisturbOn)
                CloudBackupWalletStatus.ALREADY_ON_DEVICE ->
                    cloud(R.string.cloud_backup_wallet_status_already_on_device, Icons.Default.PhoneAndroid)
                CloudBackupWalletStatus.UNSUPPORTED_VERSION -> warning(R.string.cloud_backup_wallet_status_unsupported)
                CloudBackupWalletStatus.REMOTE_STATE_UNKNOWN -> StatusBadgeStyle(
                    R.string.cloud_backup_wallet_status_unknown,
                    colors.secondaryText,
                    colors.cardFill,
                    colors.cardBorder,
                    Icons.Default.WarningAmber,
                )
                CloudBackupWalletStatus.SECRET_MISSING_LOCALLY ->
                    warning(R.string.cloud_backup_wallet_status_missing_key)
            }
        }
    }
}
