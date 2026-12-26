package org.bitcoinppl.cove.views

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import org.bitcoinppl.cove.ui.theme.CoveColor

@Composable
fun RecoveryWordChip(
    modifier: Modifier = Modifier,
    index: Int,
    word: String,
    selected: Boolean = false,
    onClick: (() -> Unit)? = null,
) {
    val shape = RoundedCornerShape(14.dp)
    val borderColor = if (selected) CoveColor.midnightBlue else Color.Transparent
    Box(
        modifier =
            modifier
                .fillMaxWidth()
                .heightIn(min = 46.dp)
                .background(CoveColor.btnPrimary, shape)
                .border(width = 1.dp, color = borderColor, shape = shape)
                .clickable(enabled = onClick != null) { onClick?.invoke() }
                .padding(horizontal = 14.dp, vertical = 14.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            AutoSizeText(
                text = "$index.",
                color = CoveColor.midnightBlue,
                maxFontSize = 12.sp,
                minimumScaleFactor = 0.5f,
            )
            Spacer(Modifier.width(8.dp))
            AutoSizeText(
                text = word,
                color = CoveColor.midnightBlue,
                fontWeight = FontWeight.Medium,
                modifier = Modifier.weight(1f),
                textAlign = TextAlign.Center,
                maxFontSize = 12.sp,
                minimumScaleFactor = 0.75f,
            )
        }
    }
}
