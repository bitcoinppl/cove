package org.bitcoinppl.cove

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.bitcoinppl.cove_core.Route
import org.bitcoinppl.cove_core.RouteFactory
import org.bitcoinppl.cove_core.SendRoute
import org.bitcoinppl.cove_core.types.AddressException
import org.bitcoinppl.cove_core.types.AddressWithNetwork
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class PaymentLinkTest {
    private val address = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"

    @Test
    fun repeatedPaymentRouteReadsCompareByRequestValue() {
        // use the v2 test vector from cove-types so both endpoints survive parsing
        val endpoint =
            "HTTPS://PAYJO.IN/TXJCGKTKXLUUZ%23EX1C4UC6ES-OH1QYPM5JXYNS754Y4R45QWE336QFX6ZR8DQGVQCULVZTV20TFVEYDMFQC-RK1Q0DJS3VVDXWQQTLQ8022QGXSX7ML9PHZ6EDSF6AKEWQG758JPS2EV"
        val uri = "bitcoin:$address?amount=0.001&pj=$endpoint"
        val factory = RouteFactory()

        fun lift(request: AddressWithNetwork) = factory.sendSetAmount("wallet", request) as Route.Send
        fun request(route: Route.Send) = requireNotNull((route.v1 as SendRoute.SetAmount).request)

        val original = AddressWithNetwork(uri)
        val first = lift(original)
        val echo = lift(original)
        val changedAmount = lift(AddressWithNetwork(uri.replace("0.001", "0.002")))
        val changedEndpoint = lift(AddressWithNetwork(uri.replace("PAYJO.IN", "EXAMPLE.INVALID")))

        assertNotSame(request(first), request(echo))
        assertNotEquals(requireNotNull(request(first).payjoin()).endpoint, requireNotNull(request(changedEndpoint).payjoin()).endpoint)
        assertNotEquals(first, changedEndpoint)
        assertNotEquals(first, changedAmount)
        assertEquals(first, echo)
        assertEquals(first.hashCode(), echo.hashCode())
    }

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
