@file:Suppress("PackageNaming")

package org.bitcoinppl.cove.flows.SendFlow.Common

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Link
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlin.math.roundToLong
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.WalletManager
import org.bitcoinppl.cove.flows.CoinControlFlow.displayDate
import org.bitcoinppl.cove.flows.CoinControlFlow.displayName
import org.bitcoinppl.cove.flows.SendFlow.SendFlowManager
import org.bitcoinppl.cove.flows.CoinControlFlow.localizedDisplayName
import org.bitcoinppl.cove.ui.theme.CoveColor
import org.bitcoinppl.cove.views.AddressText
import org.bitcoinppl.cove.views.lockaware.ModalBottomSheet
import org.bitcoinppl.cove_core.SendFlowManagerAction
import org.bitcoinppl.cove_core.ffiConservativeDustLimitSats
import org.bitcoinppl.cove_core.types.Amount
import org.bitcoinppl.cove_core.types.Utxo
import org.bitcoinppl.cove_core.types.UtxoType

internal enum class PinState {
    NONE,
    SOFT,
    HARD,
}

/** Complete slider interaction state in sats */
internal data class SmartSnap(
    val pinState: PinState,
    val amount: Double,
    val previousRaw: Double,
)

/**
 * Slider pins in sats, the slider holds at max and at the soft max just below it because
 * amounts between the two would leave a dust change output
 */
internal data class SmartSnapBand(
    val softMaxSend: Double,
    val maxSend: Double,
    val step: Double,
) {
    /** Replaces all slider state from one manager amount */
    fun synchronize(amount: Double): SmartSnap =
        SmartSnap(
            pinState =
                when (amount) {
                    maxSend -> PinState.HARD
                    softMaxSend -> PinState.SOFT
                    else -> PinState.NONE
                },
            amount = amount,
            previousRaw = amount,
        )

    /** Applies the pins to one raw slider event */
    fun snap(
        state: SmartSnap,
        raw: Double,
    ): SmartSnap {
        val goingUp = raw > state.previousRaw
        val goingDown = raw < state.previousRaw
        val belowBand = raw < softMaxSend - step

        return when (state.pinState) {
            PinState.HARD ->
                when {
                    // a tap on the track lands far below the band in one event,
                    // holding the pin there would commit max instead of the tapped amount
                    belowBand -> SmartSnap(PinState.NONE, raw, raw)
                    goingDown -> SmartSnap(PinState.SOFT, softMaxSend, raw)
                    // hold at pin
                    else -> SmartSnap(PinState.HARD, maxSend, raw)
                }

            PinState.SOFT ->
                when {
                    // crossing upward -> snap to hard
                    goingUp -> SmartSnap(PinState.HARD, maxSend, raw)
                    // pulled a full step below band -> release pin
                    belowBand -> SmartSnap(PinState.NONE, raw, raw)
                    // hold at pin
                    else -> SmartSnap(PinState.SOFT, softMaxSend, raw)
                }

            PinState.NONE ->
                when {
                    raw < softMaxSend -> SmartSnap(PinState.NONE, raw, raw)
                    goingUp -> SmartSnap(PinState.HARD, maxSend, raw)
                    else -> SmartSnap(PinState.SOFT, softMaxSend, raw)
                }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun CoinControlCustomAmountSheet(
    sendFlowManager: SendFlowManager,
    walletManager: WalletManager,
    utxos: List<Utxo>,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = false)

    // slider values are always sats, the Float round trip of the Compose slider
    // would leave sub-satoshi noise on unit-relative BTC values
    var sliderState by remember { mutableStateOf(SmartSnap(PinState.HARD, 0.0, 0.0)) }
    var enteringAmount by remember { mutableStateOf<String?>(null) }
    var isEditing by remember { mutableStateOf(false) }

    // min/max calculations
    val conservativeDustLimitSats = remember { ffiConservativeDustLimitSats() }
    val minSend = conservativeDustLimitSats.toDouble()
    val step = 10.0

    val selectedFeeRate = sendFlowManager.selectedFeeRate
    val maxSend =
        remember(sendFlowManager.amount, selectedFeeRate) {
            val maxSendSats =
                sendFlowManager
                    .maxSendMinusFees()
                    ?.asSats()
                    ?.takeIf { it > conservativeDustLimitSats }
                    ?: (conservativeDustLimitSats + 1_000uL)

            maxSendSats.toDouble()
        }

    val softMaxSend =
        remember(sendFlowManager.amount, selectedFeeRate) {
            val softMaxSendSats = sendFlowManager.maxSendMinusFeesAndSmallUtxo()?.asSats() ?: conservativeDustLimitSats
            softMaxSendSats.toDouble().coerceAtLeast(minSend)
        }
    val snapBand = remember(softMaxSend, maxSend) { SmartSnapBand(softMaxSend, maxSend, step) }

    // follow the manager amount, except mid-drag where it would fight the thumb
    LaunchedEffect(sendFlowManager.amount, maxSend, softMaxSend) {
        if (isEditing) return@LaunchedEffect

        val amount = sendFlowManager.amount?.asSats()?.toDouble() ?: maxSend
        sliderState = snapBand.synchronize(amount)
    }

    fun amountFromSliderValue(value: Double): Amount = Amount.fromSat(value.roundToLong().coerceAtLeast(0L).toULong())

    fun coinControlAmountChanged(value: Double): SendFlowManagerAction =
        SendFlowManagerAction.NotifyCoinControlAmountChanged(amountFromSliderValue(value))

    // the send flow's unit, which Rust parses the typed amount in
    fun displayAmount(): String =
        amountFromSliderValue(sliderState.amount).fmtString(sendFlowManager.amountEntryMode.unit)

    fun handleSliderChange(raw: Double) {
        isEditing = true
        enteringAmount = null

        val snap = snapBand.snap(sliderState, raw)

        // update model only on real change
        if (sliderState.amount != snap.amount) {
            sendFlowManager.debouncedDispatch(coinControlAmountChanged(snap.amount), debounceDelayMs = 200)
        }

        sliderState = snap
    }

    fun finishSliderEditing() {
        val committedAmount = sendFlowManager.commitCoinControlAmount(amountFromSliderValue(sliderState.amount))
        sliderState = snapBand.synchronize(committedAmount.asSats().toDouble())
        isEditing = false
    }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        modifier = modifier,
    ) {
        Column(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp)
                    .padding(bottom = 24.dp),
        ) {
            // Header
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.Top,
            ) {
                Column(modifier = Modifier.weight(1f).padding(top = 16.dp)) {
                    Text(
                        stringResource(R.string.wallet_send_sending_utxo_details),
                        fontSize = 17.sp,
                        fontWeight = FontWeight.SemiBold,
                        color = MaterialTheme.colorScheme.onSurface,
                    )
                    Spacer(Modifier.height(4.dp))
                    Text(
                        stringResource(R.string.wallet_send_sending_utxo_details_subtitle),
                        fontSize = 12.sp,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }

                Box(
                    modifier =
                        Modifier
                            .size(32.dp)
                            .background(
                                MaterialTheme.colorScheme.onSurface.copy(alpha = 0.08f),
                                CircleShape,
                            ).clickable { onDismiss() },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Default.Close,
                        contentDescription = stringResource(R.string.wallet_send_close),
                        tint = MaterialTheme.colorScheme.onSurface.copy(alpha = 0.8f),
                        modifier = Modifier.size(16.dp),
                    )
                }
            }

            Spacer(Modifier.height(24.dp))
            HorizontalDivider(
                color = MaterialTheme.colorScheme.outlineVariant,
                thickness = 1.dp,
            )
            Spacer(Modifier.height(24.dp))

            // UTXO List
            Column(
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .weight(1f, fill = false)
                        .verticalScroll(rememberScrollState()),
            ) {
                utxos.forEachIndexed { index, utxo ->
                    UtxoDetailRow(utxo = utxo, displayAmount = walletManager.amountFmt(utxo.amount))
                    if (index < utxos.lastIndex) {
                        Spacer(Modifier.height(8.dp))
                    }
                }
            }

            Spacer(Modifier.height(24.dp))

            // Amount setter section
            Column(
                modifier = Modifier.fillMaxWidth(),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        stringResource(R.string.wallet_send_set_amount),
                        fontSize = 15.sp,
                        fontWeight = FontWeight.SemiBold,
                        color = MaterialTheme.colorScheme.onSurface,
                    )

                    Row(verticalAlignment = Alignment.CenterVertically) {
                        BasicTextField(
                            value = enteringAmount ?: displayAmount(),
                            onValueChange = { newValue ->
                                enteringAmount = newValue
                                sendFlowManager.dispatch(
                                    SendFlowManagerAction.NotifyCoinControlEnteredAmountChanged(
                                        newValue,
                                        sendFlowManager.amountEntryMode.unit,
                                    ),
                                )
                            },
                            textStyle =
                                TextStyle(
                                    fontSize = 15.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    color = MaterialTheme.colorScheme.onSurface,
                                    textAlign = TextAlign.End,
                                ),
                            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Decimal),
                            singleLine = true,
                            // the sheet is its own window, so the app root's resource id mapping doesn't reach it
                            modifier =
                                Modifier
                                    .widthIn(max = 100.dp)
                                    .semantics { testTagsAsResourceId = true }
                                    .testTag("sendFlow.coinControl.customAmount"),
                        )
                        Spacer(Modifier.width(4.dp))
                        Text(
                            sendFlowManager.unit.uppercase(),
                            fontSize = 15.sp,
                            fontWeight = FontWeight.SemiBold,
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                    }
                }

                Spacer(Modifier.height(8.dp))

                Text(
                    stringResource(R.string.wallet_send_slider_set_amount),
                    fontSize = 11.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )

                Spacer(Modifier.height(12.dp))

                Slider(
                    value = sliderState.amount.toFloat(),
                    onValueChange = { handleSliderChange(it.toDouble()) },
                    valueRange = minSend.toFloat()..maxSend.toFloat(),
                    onValueChangeFinished = { finishSliderEditing() },
                    colors =
                        SliderDefaults.colors(
                            thumbColor = MaterialTheme.colorScheme.primary,
                            activeTrackColor = MaterialTheme.colorScheme.primary,
                            inactiveTrackColor = MaterialTheme.colorScheme.outlineVariant,
                        ),
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }
    }
}

@Composable
private fun UtxoDetailRow(
    utxo: Utxo,
    displayAmount: String,
) {
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .background(MaterialTheme.colorScheme.surface, RoundedCornerShape(10.dp))
                .padding(16.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    text = utxo.localizedDisplayName(),
                    fontWeight = FontWeight.Normal,
                    color = MaterialTheme.colorScheme.onSurface,
                    fontSize = 13.sp,
                )
                if (utxo.type == UtxoType.CHANGE) {
                    Spacer(Modifier.width(4.dp))
                    Icon(
                        imageVector = Icons.Filled.Link,
                        contentDescription = null,
                        tint = CoveColor.WarningOrange,
                        modifier = Modifier.size(16.dp),
                    )
                }
            }
            Spacer(Modifier.height(4.dp))
            AddressText(
                address = utxo.address.unformatted(),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                fontSize = 11.sp,
                maxLines = 1,
                overflow = TextOverflow.MiddleEllipsis,
            )
        }
        Column(horizontalAlignment = Alignment.End) {
            Text(
                displayAmount,
                fontWeight = FontWeight.Normal,
                fontSize = 13.sp,
                color = MaterialTheme.colorScheme.onSurface,
            )
            Spacer(Modifier.height(4.dp))
            Text(
                utxo.displayDate,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                fontSize = 12.sp,
            )
        }
    }
}
