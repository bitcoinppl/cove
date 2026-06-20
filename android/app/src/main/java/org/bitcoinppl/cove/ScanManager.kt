package org.bitcoinppl.cove

import android.content.Intent
import android.content.Context
import androidx.compose.runtime.Stable
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import org.bitcoinppl.cove_core.*
import org.bitcoinppl.cove_core.AppAlertState
import org.bitcoinppl.cove_core.tapcard.*
import org.bitcoinppl.cove_core.types.*
import java.util.concurrent.atomic.AtomicLong

@Stable
class ScanManager private constructor() {
    private val tag = "ScanManager"
    private val mainScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

    private val app: AppManager get() = AppManager.getInstance()

    // the latest scanned address, so an older address's alert never replaces a newer one's
    private val latestAddressScan = AtomicLong()
    private val keyTeleport = KeyTeleportScanHandler(app)

    internal fun handlePaymentIntent(intent: Intent): Boolean {
        try {
            val payment = intent.consumePaymentRequest() ?: return false
            handleAddress(payment)
        } catch (_: AddressException) {
            app.alertState = TaggedItem(AppAlertState.InvalidFormat("Invalid Bitcoin payment request."))
        }

        return true
    }

    fun handleMultiFormat(
        context: Context,
        multiFormat: MultiFormat,
    ) {
        try {
            routeMultiFormat(multiFormat)
        } catch (e: Exception) {
            Log.e(tag, "Unable to handle scanned code", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.InvalidFileFormat(e.displayMessage("Unknown error")),
                )
        }
    }

    private fun routeMultiFormat(multiFormat: MultiFormat) {
        when (multiFormat) {
            is MultiFormat.Mnemonic -> {
                multiFormat.v1.use { mnemonic ->
                    importHotWallet(mnemonic.words())
                }
            }

            is MultiFormat.HardwareExport -> {
                importColdWallet(multiFormat.v1)
            }

            is MultiFormat.Address -> {
                handleAddress(multiFormat.v1)
            }

            is MultiFormat.Transaction -> {
                handleTransaction(multiFormat.v1)
            }

            is MultiFormat.SignedPsbt -> {
                handleSignedPsbt(multiFormat.v1)
            }

            is MultiFormat.TapSignerUnused -> {
                app.alertState = TaggedItem(AppAlertState.UninitializedTapSigner(multiFormat.v1))
            }

            is MultiFormat.TapSignerReady -> {
                val wallet = app.findTapSignerWallet(multiFormat.v1)
                if (wallet != null) {
                    app.alertState = TaggedItem(AppAlertState.TapSignerWalletFound(wallet.id))
                } else {
                    app.alertState = TaggedItem(AppAlertState.InitializedTapSigner(multiFormat.v1))
                }
            }

            is MultiFormat.Bip329Labels -> {
                importLabels(multiFormat.v1)
            }

            is MultiFormat.KeyTeleportReceiver -> {
                keyTeleport.handleReceiver(multiFormat.v1)
            }

            is MultiFormat.KeyTeleportSender -> {
                keyTeleport.handleSender(multiFormat.v1)
            }
        }
    }

    internal fun handleKeyTeleportText(input: String): KeyTeleportIngestOutcome =
        keyTeleport.handleText(input)

    private fun importLabels(
        context: Context,
        labels: Bip329Labels,
    ) {
        val manager = app.walletManager
        val selectedWallet = Database().globalConfig().selectedWallet()
        if (manager == null || selectedWallet != manager.id) {
            app.alertState =
                TaggedItem(
                    AppAlertState.General(
                        context.getString(R.string.app_alert_invalid_file_format_title),
                        context.getString(R.string.common_remaining_labels_import_wallet_actions),
                    ),
                )
            return
        }

        try {
            manager.importLabels(labels)
            app.alertState = TaggedItem(AppAlertState.ImportedLabelsSuccessfully)
        } catch (e: Exception) {
            Log.e(tag, "Failed to import labels", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.InvalidFileFormat(
                        e.displayMessage("Failed to import labels"),
                    ),
                )
        }
    }

    private fun importHotWallet(words: List<String>) {
        val manager = ImportWalletManager()
        try {
            val walletMetadata = manager.importWallet(listOf(words))
            app.selectWalletOrThrow(walletMetadata.id)
        } catch (e: ImportWalletException.InvalidWordGroup) {
            Log.d(tag, "Invalid word group detected")
            app.alertState = TaggedItem(AppAlertState.InvalidWordGroup)
        } catch (e: ImportWalletException.WalletAlreadyExists) {
            Log.w(tag, "Attempted to import words for an existing hot wallet: ${e.v1}")
            app.alertState = TaggedItem(AppAlertState.DuplicateWallet(e.v1))
            try {
                app.selectWalletOrThrow(e.v1)
            } catch (selectError: Exception) {
                Log.e(tag, "Unable to select existing wallet", selectError)
            }
        } catch (e: Exception) {
            Log.e(tag, "Unable to import wallet", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.ErrorImportingHotWallet(e.displayMessage("Unknown error")),
                )
        } finally {
            manager.close()
        }
    }

    private fun importColdWallet(export: HardwareExport) {
        try {
            val wallet = Wallet.newFromExport(export)
            try {
                val id = wallet.id()
                Log.d(tag, "Imported Wallet: $id")

                if (app.walletManager?.id != id) {
                    app.selectWalletOrThrow(id)
                }

                val walletManager = app.walletManager
                if (walletManager?.id == id && walletManager.walletMetadata?.walletType != WalletType.COLD) {
                    mainScope.launch {
                        try {
                            walletManager.setWalletType(WalletType.COLD)
                            app.alertState = TaggedItem(AppAlertState.ImportedSuccessfully)
                        } catch (e: kotlinx.coroutines.CancellationException) {
                            throw e
                        } catch (e: Exception) {
                            Log.e(tag, "Failed to set wallet type to cold", e)
                            app.alertState =
                                TaggedItem(
                                    AppAlertState.ErrorImportingHardwareWallet(
                                        e.displayMessage("Failed to convert wallet to hardware wallet"),
                                    ),
                                )
                        }
                    }
                } else {
                    app.alertState = TaggedItem(AppAlertState.ImportedSuccessfully)
                }
            } finally {
                wallet.close()
            }
        } catch (e: WalletException.WalletAlreadyExists) {
            app.alertState = TaggedItem(AppAlertState.DuplicateWallet(e.v1))
            try {
                app.selectWalletOrThrow(e.v1)
            } catch (selectError: Exception) {
                Log.e(tag, "Unable to select existing wallet", selectError)
                app.alertState = TaggedItem(AppAlertState.UnableToSelectWallet)
            }
        } catch (e: Exception) {
            Log.e(tag, "Error importing hardware wallet", e)
            app.alertState =
                TaggedItem(
                    AppAlertState.ErrorImportingHardwareWallet(e.displayMessage("Unknown error")),
                )
        }
    }

    private fun handleAddress(addressWithNetwork: AddressWithNetwork) {
        val db = Database()
        val currentNetwork = db.globalConfig().selectedNetwork()
        val address = addressWithNetwork.address()
        val network = addressWithNetwork.network()
        val selectedWallet = db.globalConfig().selectedWallet()

        if (selectedWallet == null) {
            app.alertState = TaggedItem(AppAlertState.NoWalletSelected(address))
            return
        }

        if (!addressWithNetwork.isValidForNetwork(currentNetwork)) {
            app.alertState =
                TaggedItem(
                    AppAlertState.AddressWrongNetwork(
                        address = address,
                        network = network,
                        currentNetwork = currentNetwork,
                    ),
                )
            return
        }

        val scan = latestAddressScan.incrementAndGet()
        val alertChangesBefore = app.alertChanges
        mainScope.launch {
            val alert = foundAddressAlert(addressWithNetwork)

            // anything that happened while the lookup ran makes this alert stale: a newer address,
            // another alert shown or dismissed from any path, or a wallet or mode switch
            val selectedNow = Database().globalConfig().selectedWallet()
            val stale =
                scan != latestAddressScan.get() ||
                    app.alertChanges != alertChangesBefore ||
                    selectedNow != selectedWallet
            if (stale) return@launch

            app.alertState = TaggedItem(alert)
        }
    }

    private fun handleTransaction(transaction: BitcoinTransaction) {
        Log.d(tag, "Received BitcoinTransaction: $transaction: ${transaction.txIdHash()}")

        val db = Database().unsignedTransactions()
        val txnRecord = db.getTx(transaction.unsignedTxId())

        if (txnRecord == null) {
            Log.e(tag, "No unsigned transaction found for ${transaction.unsignedTxId()}")
            app.alertState = TaggedItem(AppAlertState.NoUnsignedTransactionFound(transaction.unsignedTxId()))
            return
        }

        val route =
            RouteFactory().sendConfirmSignedTransaction(
                id = txnRecord.walletId(),
                details = txnRecord.confirmDetails(),
                transaction = transaction,
            )

        app.pushRoute(route)
    }

    private fun handleSignedPsbt(psbt: Psbt) {
        Log.d(tag, "Received signed PSBT: ${psbt.txId()}")

        val db = Database().unsignedTransactions()
        val txnRecord = db.getTx(psbt.txId())

        if (txnRecord == null) {
            Log.e(tag, "No unsigned transaction found for PSBT ${psbt.txId()}")
            app.alertState = TaggedItem(AppAlertState.NoUnsignedTransactionFound(psbt.txId()))
            return
        }

        val route =
            RouteFactory().sendConfirmSignedPsbt(
                id = txnRecord.walletId(),
                details = txnRecord.confirmDetails(),
                psbt = psbt,
            )

        app.pushRoute(route)
    }

    companion object {
        @Volatile
        private var instance: ScanManager? = null

        fun getInstance(): ScanManager =
            instance ?: synchronized(this) {
                instance ?: ScanManager().also { instance = it }
            }
    }
}

val Scanner: ScanManager
    get() = ScanManager.getInstance()

/** Leaves other intents for their handlers and consumes even malformed payment links once */
internal fun Intent.consumePaymentRequest(): AddressWithNetwork? {
    val uri = data
    if (action != Intent.ACTION_VIEW || uri == null || uri.scheme?.lowercase() !in setOf("bitcoin", "cove")) return null

    action = Intent.ACTION_MAIN
    data = null

    // preserve the full encoded query for the BIP21 parser
    return AddressWithNetwork("bitcoin:" + uri.toString().substringAfter(':'))
}
