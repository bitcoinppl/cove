package org.bitcoinppl.cove.nfc

import android.app.Activity
import android.nfc.FormatException
import android.nfc.NdefMessage
import android.nfc.NfcAdapter
import android.nfc.Tag
import android.nfc.tech.Ndef
import android.nfc.tech.NdefFormatable
import android.os.Handler
import android.os.Looper
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.launch
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.uitest.UiTestSeams
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.UiText
import java.nio.charset.Charset
import org.bitcoinppl.cove.displayMessage

enum class NfcReadingState {
    WAITING,
    TAG_DETECTED,
    READING,
    SUCCESS,
}

class NfcReader(
    private val activity: Activity,
) {
    private val nfcAdapter: NfcAdapter? = NfcAdapter.getDefaultAdapter(activity)
    private val _scanResults = Channel<NfcScanResult>(Channel.BUFFERED)
    val scanResults: Flow<NfcScanResult> = _scanResults.receiveAsFlow()
    private val mainHandler = Handler(Looper.getMainLooper())
    private var scriptedScan: Job? = null

    var isScanning by mutableStateOf(false)
        private set

    var message by mutableStateOf<UiText?>(null)
        private set

    var readingState by mutableStateOf(NfcReadingState.WAITING)
        private set

    fun startScanning() {
        // both UI test seams are null or false in release builds; the TAPSIGNER bridge wins when
        // a test sets both, since it answers every tag read itself
        val scriptedMessages = UiTestSeams.nfcNdefMessages()

        when {
            UiTestSeams.tapSignerBridgeConfigured -> scanBridge()
            scriptedMessages != null -> scanScriptedMessage(scriptedMessages)
            nfcAdapter == null -> scanFailed(UiText.resource(R.string.nfc_not_supported))
            !nfcAdapter.isEnabled -> scanFailed(UiText.resource(R.string.nfc_disabled))
            else -> scanTag(nfcAdapter)
        }
    }

    private fun scanFailed(message: UiText) {
        _scanResults.trySend(NfcScanResult.Error(message))
    }

    private fun scanTag(nfcAdapter: NfcAdapter) {
        isScanning = true
        message = UiText.resource(R.string.nfc_hold_near_tag)
        readingState = NfcReadingState.WAITING

        // must be called on UI thread
        activity.runOnUiThread {
            nfcAdapter.enableReaderMode(
                activity,
                { tag ->
                    handleTag(tag)
                },
                NfcAdapter.FLAG_READER_NFC_A or
                    NfcAdapter.FLAG_READER_NFC_B or
                    NfcAdapter.FLAG_READER_NFC_F or
                    NfcAdapter.FLAG_READER_NFC_V or
                    NfcAdapter.FLAG_READER_NO_PLATFORM_SOUNDS,
                null,
            )
        }
    }

    fun stopScanning() {
        isScanning = false
        message = null
        readingState = NfcReadingState.WAITING
        scriptedScan?.cancel()
        scriptedScan = null
        // must be called on UI thread
        activity.runOnUiThread {
            nfcAdapter?.disableReaderMode(activity)
        }
    }

    /** Reads the UI test card emulator as if a TAPSIGNER were held to the phone */
    // debug-only test path, so it does not justify threading a dispatcher through the reader
    @Suppress("InjectDispatcher")
    private fun scanBridge() {
        isScanning = true
        message = UiText.resource(R.string.nfc_hold_near_tag)
        readingState = NfcReadingState.WAITING

        CoroutineScope(Dispatchers.IO).launch {
            val result =
                runCatching { UiTestSeams.readTapSignerNdefUrl() }
                    .map { NfcScanResult.Success(it, null) }
                    .getOrElse {
                        Log.e("NfcReader", "UI test bridge read failed", it)
                        NfcScanResult.Error(UiText.resource(R.string.nfc_error_reading_tag))
                    }

            mainHandler.post {
                _scanResults.trySend(result)
                stopScanning()
            }
        }
    }

    /**
     * Reads the next NDEF message a UI test scripts as if a tag holding it were held to the phone
     *
     * Only the NFC adapter and tag discovery are replaced: the bytes go through the platform's NDEF
     * parser and the record processing a real tag read uses
     */
    // debug-only test path, so it does not justify threading a dispatcher through the reader
    @Suppress("InjectDispatcher")
    private fun scanScriptedMessage(messages: Flow<ByteArray>) {
        isScanning = true
        message = UiText.resource(R.string.nfc_hold_near_tag)
        readingState = NfcReadingState.WAITING

        scriptedScan?.cancel()
        scriptedScan =
            CoroutineScope(Dispatchers.IO).launch {
                val bytes = messages.first()
                mainHandler.post {
                    readingState = NfcReadingState.READING
                    message = UiText.resource(R.string.nfc_reading)
                }

                try {
                    processNdefMessage(NdefMessage(bytes))
                } catch (e: FormatException) {
                    Log.e("NfcReader", "UI test NDEF message is not valid", e)
                    _scanResults.trySend(NfcScanResult.Error(UiText.resource(R.string.nfc_error_reading_tag)))
                }
            }
    }

    private fun handleTag(tag: Tag) {
        Log.d("NfcReader", "Tag detected: ${tag.techList.joinToString()}")

        // update state on main thread - tag detected!
        mainHandler.post {
            readingState = NfcReadingState.TAG_DETECTED
            message = UiText.resource(R.string.nfc_reading)
        }

        try {
            // try reading NDEF data
            val ndef = Ndef.get(tag)
            if (ndef != null) {
                // update state on main thread - now reading
                mainHandler.post {
                    readingState = NfcReadingState.READING
                }

                ndef.connect()
                val ndefMessage = ndef.ndefMessage
                ndef.close()

                if (ndefMessage != null) {
                    processNdefMessage(ndefMessage)
                    return
                }
            }

            // if NDEF didn't work, try to format and read
            val ndefFormatable = NdefFormatable.get(tag)
            if (ndefFormatable != null) {
                _scanResults.trySend(NfcScanResult.Error(UiText.resource(R.string.nfc_tag_not_formatted)))
                return
            }

            _scanResults.trySend(NfcScanResult.Error(UiText.resource(R.string.nfc_unable_to_read_tag)))
        } catch (e: Exception) {
            Log.e("NfcReader", "Error reading NFC tag", e)
            _scanResults.trySend(NfcScanResult.Error(UiText.resource(R.string.nfc_error_reading_tag)))
        }
    }

    private fun processNdefMessage(ndefMessage: NdefMessage) {
        Log.d("NfcReader", "Processing NDEF message with ${ndefMessage.records.size} records")

        var textContent = ""
        var binaryData: ByteArray? = null

        for (record in ndefMessage.records) {
            val typeString = String(record.type)
            Log.d("NfcReader", "Record type: $typeString, TNF: ${record.tnf}")

            val payload = record.payload
            if (payload.isNotEmpty()) {
                // handle external type records (TNF = 4)
                // includes bitcoin.org:txn for signed transactions
                if (record.tnf == android.nfc.NdefRecord.TNF_EXTERNAL_TYPE) {
                    Log.d("NfcReader", "External type record: $typeString, ${payload.size} bytes")
                    binaryData = payload
                    continue
                }

                // handle well-known record types
                if (record.tnf == android.nfc.NdefRecord.TNF_WELL_KNOWN) {
                    when (typeString) {
                        // text record (type "T")
                        "T" -> {
                            val statusByte = payload[0]
                            val textEncoding = if (statusByte.toInt() and 0x80 == 0) "UTF-8" else "UTF-16"
                            val languageCodeLength = statusByte.toInt() and 0x3F
                            val text =
                                String(
                                    payload,
                                    languageCodeLength + 1,
                                    payload.size - languageCodeLength - 1,
                                    Charset.forName(textEncoding),
                                )
                            textContent = text

                            // only the length, since a tag's text can be a key or a recovery phrase
                            Log.d("NfcReader", "Found text record, ${text.length} characters")
                        }
                        // URI record (type "U") - used by ColdCard PushTx
                        "U" -> {
                            val uri = record.toUri()?.toString()
                            if (uri != null) {
                                textContent = uri

                                // only the length, since a PushTx URI carries the signed transaction
                                Log.d("NfcReader", "Found URI, ${uri.length} characters")
                            }
                        }
                        else -> {
                            // try as raw string for other well-known types
                            try {
                                val text = String(payload, Charsets.UTF_8)
                                if (text.isNotBlank()) {
                                    textContent = text
                                    Log.d("NfcReader", "Found raw text, ${text.length} characters")
                                }
                            } catch (e: Exception) {
                                Log.d("NfcReader", "Not text, storing as binary")
                                binaryData = payload
                            }
                        }
                    }
                } else {
                    // try as raw string for other TNF types
                    try {
                        val text = String(payload, Charsets.UTF_8)
                        if (text.isNotBlank()) {
                            textContent = text
                            Log.d("NfcReader", "Found raw text, ${text.length} characters")
                        }
                    } catch (e: Exception) {
                        Log.d("NfcReader", "Not text, storing as binary")
                        binaryData = payload
                    }
                }
            }
        }

        if (textContent.isNotBlank() || binaryData != null) {
            // set SUCCESS state and show success message
            mainHandler.post {
                readingState = NfcReadingState.SUCCESS
                message = UiText.resource(R.string.nfc_tag_read_successfully)
            }

            // delay sending the result so UI can show success message
            val result =
                if (textContent.isNotBlank()) {
                    NfcScanResult.Success(textContent, binaryData)
                } else {
                    NfcScanResult.Success(null, binaryData)
                }

            mainHandler.postDelayed({
                _scanResults.trySend(result)
                stopScanning()
            }, SUCCESS_DISPLAY_DELAY_MS)
        } else {
            _scanResults.trySend(NfcScanResult.Error(UiText.resource(R.string.nfc_no_readable_data)))
            stopScanning()
        }
    }

    companion object {
        private const val SUCCESS_DISPLAY_DELAY_MS = 1000L
    }

    fun reset() {
        stopScanning()
        isScanning = false
        message = null
        readingState = NfcReadingState.WAITING
    }
}

sealed class NfcScanResult {
    data class Success(
        val text: String?,
        val data: ByteArray?,
    ) : NfcScanResult() {
        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (javaClass != other?.javaClass) return false

            other as Success

            if (text != other.text) return false
            if (data != null) {
                if (other.data == null) return false
                if (!data.contentEquals(other.data)) return false
            } else if (other.data != null) {
                return false
            }

            return true
        }

        override fun hashCode(): Int {
            var result = text?.hashCode() ?: 0
            result = 31 * result + (data?.contentHashCode() ?: 0)
            return result
        }
    }

    data class Error(
        val message: UiText,
    ) : NfcScanResult()
}
