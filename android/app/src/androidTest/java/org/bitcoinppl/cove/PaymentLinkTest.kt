package org.bitcoinppl.cove

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.bitcoinppl.cove_core.types.AddressException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class PaymentLinkTest {
    private val address = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"

    @Test
    fun restoredTaskDoesNotReplayTheOriginalPayment() {
        val original = Intent(Intent.ACTION_VIEW, Uri.parse("bitcoin:$address?amount=0.0001"))
        val launch = requireNotNull(initialExternalIntent(Intent(original), null))

        requireNotNull(launch.consumePaymentRequest()).use { payment ->
            assertEquals(10000uL, payment.amount()?.use { it.asSats() })
        }

        assertNull(initialExternalIntent(Intent(original), Bundle()))
        assertNull(initialExternalIntent(Intent(original).addFlags(Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY), null))
        assertEquals(original.data, initialExternalIntent(Intent(original), null)?.data)
    }

    @Test
    fun paymentLinksResolveToCoveAndPreserveDestinationAndAmountOnce() {
        val context = InstrumentationRegistry.getInstrumentation().targetContext

        for (scheme in listOf("bitcoin", "cove")) {
            val uri = Uri.parse("$scheme:$address?amount=0.00012345&label=Lunch%20order")
            val intent =
                Intent(Intent.ACTION_VIEW, uri)
                    .addCategory(Intent.CATEGORY_BROWSABLE)
                    .setPackage(context.packageName)

            assertEquals(MainActivity::class.java.name, intent.resolveActivity(context.packageManager)?.className)
            requireNotNull(intent.consumePaymentRequest()).use { payment ->
                assertEquals(address, payment.address().use { it.unformatted() })
                assertEquals(12345uL, payment.amount()?.use { it.asSats() })
            }

            assertNull(intent.consumePaymentRequest())
        }
    }

    @Test
    fun invalidPaymentIsConsumedButSharedTextIsNot() {
        val uri = Uri.parse("bitcoin:$address?amount=oops")
        val invalid = Intent(Intent.ACTION_VIEW, uri)
        val share = Intent(Intent.ACTION_SEND, uri)

        assertThrows(AddressException::class.java) { invalid.consumePaymentRequest() }
        assertNull(invalid.consumePaymentRequest())
        assertNull(share.consumePaymentRequest())
        assertEquals(uri, share.data)
    }
}
