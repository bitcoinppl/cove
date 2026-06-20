package org.bitcoinppl.cove.nfc

import android.app.Activity
import android.nfc.NfcAdapter
import android.nfc.Tag
import android.nfc.tech.IsoDep
import android.os.Handler
import android.os.Looper
import java.io.IOException
import java.lang.ref.WeakReference
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.bitcoinppl.cove.Log
import org.bitcoinppl.cove.uitest.UiTestSeams
import org.bitcoinppl.cove_core.TapSignerCmd
import org.bitcoinppl.cove_core.TapSignerReader
import org.bitcoinppl.cove_core.TapSignerResponse
import org.bitcoinppl.cove.R
import org.bitcoinppl.cove.UiText
import org.bitcoinppl.cove_core.TapcardTransportProtocol
import org.bitcoinppl.cove_core.TransportException
import org.bitcoinppl.cove_core.createTapSignerReader

/** Owns one serialized stream of TAPSIGNER NFC operations. */
class TapCardNfcManager private constructor(
    private val ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
) {
    private val logTag = "TapCardNfcManager"
    private val mainHandler = Handler(Looper.getMainLooper())
    private val operationMutex = Mutex()
    private val nextSessionId = AtomicLong(0)

    // reader-mode state is owned by the main handler because Android invokes reader callbacks there
    private var activityRef: WeakReference<Activity>? = null
    private var nfcAdapter: NfcAdapter? = null
    private var activeSession: OperationSession? = null
    private var activeOperationJob: Job? = null
    private var readerOwner: OperationSession? = null
    private var pendingDisable: PendingDisable? = null

    /** Initialize the manager with the activity that owns reader mode. */
    fun initialize(activity: Activity) {
        mainHandler.runOnMain {
            activityRef = WeakReference(activity)
            nfcAdapter = NfcAdapter.getDefaultAdapter(activity)
            cancelPendingDisable()
            Log.d(logTag, "TapCardNfcManager initialized")
        }
    }

    /** Callbacks for one NFC operation. They are never shared with another operation. */
    data class OperationCallbacks(
        val onMessageUpdate: ((String) -> Unit)? = null,
        val onTagDetected: (() -> Unit)? = null,
    )

    /** Identifies the helper that owns a sequence of NFC commands. */
    class OperationToken internal constructor() {
        private val cancelled = AtomicBoolean(false)

        internal fun cancel() {
            cancelled.set(true)
        }

        internal fun ensureActive() {
            if (cancelled.get()) {
                throw CancellationException("NFC operation owner was closed")
            }
        }

        internal fun isCancelled(): Boolean = cancelled.get()
    }

    /** Perform one command and return its typed response. */
    suspend fun performTapSignerCmd(
        operationToken: OperationToken,
        cmd: TapSignerCmd,
        callbacks: OperationCallbacks = OperationCallbacks(),
    ): TapSignerResponse =
        operationMutex.withLock {
            operationToken.ensureActive()

            if (UiTestSeams.tapSignerBridgeConfigured) {
                return@withLock performBridgeOperation(cmd, callbacks, mainHandler, logTag)
            }

            val session =
                kotlinx.coroutines.withContext(Dispatchers.Main.immediate) {
                    operationToken.ensureActive()

                    val activity =
                        activityRef?.get()
                            ?: throw TapCardNfcException("Activity no longer available")
                    val adapter =
                        nfcAdapter
                            ?: throw TapCardNfcException("NFC is not available on this device")
                    if (!adapter.isEnabled) {
                        throw TapCardNfcException("NFC is disabled. Please enable it in Settings")
                    }

                    cancelPendingDisable()

                    OperationSession(
                        nextSessionId.incrementAndGet(),
                        operationToken,
                        activity,
                        adapter,
                        callbacks,
                    ).also { newSession ->
                        activeSession = newSession
                        activeOperationJob =
                            kotlinx.coroutines.currentCoroutineContext()[Job]
                        readerOwner = newSession
                    }
                }

            performOperation(cmd, session)
        }

    private suspend fun performOperation(
        cmd: TapSignerCmd,
        session: OperationSession,
    ): TapSignerResponse {
        var isoDep: IsoDep? = null
        var reader: TapSignerReader? = null

        return try {
            withContext(Dispatchers.Main.immediate) {
                enableReaderMode(session.adapter, session.activity, session)
            }

            val detectedTag = awaitTag(session.tagDetected)

            withContext(ioDispatcher) {
                kotlinx.coroutines.currentCoroutineContext().ensureActive()
                Log.d(logTag, "Processing detected tag for operation ${session.id}")

                val connectedIsoDep = isoDepFor(detectedTag)
                isoDep = connectedIsoDep

                if (!connectedIsoDep.isConnected) {
                    connectIsoDepOrThrow(connectedIsoDep, logTag)
                }

                val timeout = timeoutFor(cmd)
                connectedIsoDep.timeout = timeout
                Log.d(
                    logTag,
                    "Connected to IsoDep tag (timeout=${timeout}ms, operation=${operationKind(cmd)})",
                )

                if (timeout == TapCardTransport.ISODEP_LONG_TIMEOUT_MS) {
                    session.updateMessage("Keep your phone steady on the card — this may take a few seconds")
                }

                val transport = TapCardTransport(connectedIsoDep, session, timeout, ioDispatcher)
                reader = createTapSignerReader(transport, cmd)
                reader.run()
            }
        } finally {
            withContext(NonCancellable + ioDispatcher) {
                runCatching { reader?.close() }
                    .onFailure { Log.e(logTag, "Failed to close TapSigner reader", it) }
                runCatching {
                    isoDep?.let {
                        if (it.isConnected) {
                            it.close()
                            Log.d(logTag, "IsoDep connection closed")
                        }
                    }
                }.onFailure { Log.e(logTag, "Failed to close IsoDep connection", it) }
            }

            withContext(NonCancellable) { finishSession(session) }
        }
    }

    /** Cancel active work only when it belongs to the supplied token. */
    fun cancelOperation(operationToken: OperationToken) {
        operationToken.cancel()

        mainHandler.runOnMain {
            val session = activeSession ?: return@runOnMain
            // a dismissed owner must not cancel the scan that replaced it
            if (session.owner !== operationToken) return@runOnMain

            cancelSession(session)
        }
    }

    /** Cancel active work and release reader-mode callbacks. */
    fun close() {
        mainHandler.runOnMain {
            val session = activeSession ?: return@runOnMain

            session.owner.cancel()
            cancelSession(session)
        }
    }

    private fun cancelSession(session: OperationSession) {
        activeOperationJob?.cancel()
        session.tagDetected.cancel(CancellationException("NFC operation cancelled"))
        scheduleReaderDisable(session)
    }

    private fun enableReaderMode(
        adapter: NfcAdapter,
        activity: Activity,
        session: OperationSession,
    ) {
        if (!isCurrent(session)) return

        adapter.enableReaderMode(
            activity,
            { detectedTag -> session.onTagDetected(detectedTag) },
            NfcAdapter.FLAG_READER_NFC_A or
                NfcAdapter.FLAG_READER_NFC_B or
                NfcAdapter.FLAG_READER_SKIP_NDEF_CHECK or
                NfcAdapter.FLAG_READER_NO_PLATFORM_SOUNDS,
            null,
        )
        Log.d(logTag, "NFC reader mode enabled for operation ${session.id}")
    }

    private suspend fun finishSession(session: OperationSession) {
        kotlinx.coroutines.withContext(Dispatchers.Main.immediate) {
            if (activeSession === session) {
                activeSession = null
                activeOperationJob = null
            }

            scheduleReaderDisable(session)
        }
    }

    private fun scheduleReaderDisable(session: OperationSession) {
        val activity = session.activity
        if (readerOwner !== session) return

        pendingDisable?.let { mainHandler.removeCallbacks(it.runnable) }

        val runnable =
            Runnable {
                if (readerOwner === session) {
                    session.adapter.disableReaderMode(activity)
                    readerOwner = null
                    pendingDisable = null
                    Log.d(logTag, "NFC reader mode disabled for operation ${session.id}")
                }
            }
        pendingDisable = PendingDisable(session, runnable)
        mainHandler.postDelayed(runnable, READER_MODE_DISABLE_DELAY_MS)
    }

    private fun cancelPendingDisable() {
        pendingDisable?.let { mainHandler.removeCallbacks(it.runnable) }
        pendingDisable = null
    }

    private fun isCurrent(session: OperationSession): Boolean =
        activeSession === session && !session.owner.isCancelled()

    private inner class OperationSession(
        val id: Long,
        val owner: OperationToken,
        val activity: Activity,
        val adapter: NfcAdapter,
        private val callbacks: OperationCallbacks,
    ) : NfcOperationSession {
        val tagDetected = CompletableDeferred<Tag>()

        fun onTagDetected(tag: Tag) {
            if (!isCurrent(this) || tagDetected.isCompleted) return

            postIfCurrent { callbacks.onTagDetected?.invoke() }
            tagDetected.complete(tag)
        }

        override fun updateMessage(message: String) {
            postIfCurrent { callbacks.onMessageUpdate?.invoke(message) }
        }

        private fun postIfCurrent(block: () -> Unit) {
            mainHandler.post {
                if (isCurrent(this)) block()
            }
        }
    }

    private data class PendingDisable(
        val session: OperationSession,
        val runnable: Runnable,
    )

    companion object {
        @Volatile
        private var instance: TapCardNfcManager? = null

        fun getInstance(): TapCardNfcManager =
            instance ?: synchronized(this) {
                instance ?: TapCardNfcManager().also { instance = it }
            }
    }

    private fun appString(id: Int): String =
        activityRef?.get()?.getString(id) ?: ""
}

private const val NFC_SCAN_TIMEOUT_MS = 60_000L
private const val READER_MODE_DISABLE_DELAY_MS = 5_000L

private fun Handler.runOnMain(block: () -> Unit) {
    if (Looper.myLooper() == Looper.getMainLooper()) {
        block()
    } else {
        post(block)
    }
}

/** Runs the command against the UI test card emulator instead of an NFC tag */
// detekt cannot resolve the generated cove_core types it excludes, so it misses that
// withTapSignerTransport suspends
@Suppress("RedundantSuspendModifier")
private suspend fun performBridgeOperation(
    cmd: TapSignerCmd,
    callbacks: TapCardNfcManager.OperationCallbacks,
    mainHandler: Handler,
    logTag: String,
): TapSignerResponse {
    Log.d(logTag, "Running TapSigner ${operationKind(cmd)} through the UI test bridge")
    mainHandler.post { callbacks.onTagDetected?.invoke() }

    return UiTestSeams.withTapSignerTransport(
        onMessage = { message -> mainHandler.post { callbacks.onMessageUpdate?.invoke(message) } },
    ) { transport ->
        val reader = createTapSignerReader(transport, cmd)
        try {
            reader.run()
        } finally {
            reader.close()
        }
    }
}

private suspend fun awaitTag(tagDetected: CompletableDeferred<Tag>): Tag =
    withTimeoutOrNull(NFC_SCAN_TIMEOUT_MS) {
        tagDetected.await()
    } ?: throw TapCardNfcException("NFC scan timed out. Please try again")

private fun isoDepFor(tag: Tag): IsoDep =
    IsoDep.get(tag) ?: throw TapCardNfcException("Tag does not support IsoDep (ISO7816)")

private fun connectIsoDep(isoDep: IsoDep, logTag: String) {
    runCatching { isoDep.connect() }.getOrElse { error ->
        throw when (error) {
            is IllegalStateException, is SecurityException, is IOException -> {
                connectionFailure(logTag, error)
            }
            else -> error
        }
    }
}

private fun connectIsoDepOrThrow(isoDep: IsoDep, logTag: String) {
    try {
        connectIsoDep(isoDep, logTag)
    } catch (error: TransportException) {
        throw TapCardNfcException(
            "Tag connection lost, please hold your phone still and try again",
            error,
        )
    }
}

private fun connectionFailure(logTag: String, error: Throwable): TransportException.UnknownException {
    Log.e(logTag, "Failed to connect to IsoDep tag", error)
    return TransportException.UnknownException(
        "Tag connection lost, please hold your phone still and try again",
    )
}

/** Android NFC transport for the Rust TAPSIGNER reader. */
private class TapCardTransport(
    private val isoDep: IsoDep,
    private val session: NfcOperationSession,
    private val timeoutMs: Int,
    private val ioDispatcher: CoroutineDispatcher,
) : TapcardTransportProtocol {
    private val logTag = "TapCardTransport"
    private var currentMessage = ""

    override fun setMessage(message: String) {
        Log.d(logTag, "TapSigner progress message updated")
        currentMessage = message
        session.updateMessage(message)
    }

    override fun appendMessage(message: String) {
        Log.d(logTag, "TapSigner progress message appended")
        currentMessage += message
        session.updateMessage(currentMessage)
    }

    override suspend fun transmitApdu(commandApdu: ByteArray): ByteArray {
        Log.d(logTag, "Transmitting APDU: ${commandApdu.size} bytes")
        kotlinx.coroutines.currentCoroutineContext().ensureActive()

        return withContext(ioDispatcher) {
            runCatching {
                if (!isoDep.isConnected) {
                    connectIsoDep(isoDep)
                    isoDep.timeout = timeoutMs
                }

                val response = isoDep.transceive(commandApdu)
                Log.d(logTag, "APDU response: ${response.size} bytes")
                response
            }.getOrElse { error ->
                throw when (error) {
                    is CancellationException, is TransportException -> error
                    is IOException, is IllegalStateException, is SecurityException -> transportFailure(error)
                    else -> error
                }
            }
        }
    }

    private fun connectIsoDep(isoDep: IsoDep) {
        runCatching { isoDep.connect() }.getOrElse { error ->
            throw if (error is IllegalStateException || error is SecurityException) {
                transportFailure(error)
            } else {
                error
            }
        }
    }

    private fun transportFailure(error: Throwable): TransportException.Transport {
        Log.e(logTag, "TapSigner APDU transmission failed", error)
        return TransportException.Transport(
            "Tag connection lost, please hold your phone still and try again",
        )
    }

    companion object {
        const val ISODEP_TIMEOUT_MS = 5_000
        const val ISODEP_LONG_TIMEOUT_MS = 15_000
    }
}

private interface NfcOperationSession {
    fun updateMessage(message: String)
}

internal class TapCardNfcException(
    message: String,
    cause: Throwable? = null,
) : Exception(message, cause)

private fun timeoutFor(cmd: TapSignerCmd): Int =
    when (cmd) {
        is TapSignerCmd.Setup,
        is TapSignerCmd.ContinueSetup,
        is TapSignerCmd.ContinueOperation,
        is TapSignerCmd.Backup,
        is TapSignerCmd.Change,
        -> TapCardTransport.ISODEP_LONG_TIMEOUT_MS
        is TapSignerCmd.Derive,
        is TapSignerCmd.Sign,
        -> TapCardTransport.ISODEP_TIMEOUT_MS
    }

private fun operationKind(cmd: TapSignerCmd): String =
    when (cmd) {
        is TapSignerCmd.Setup -> "setup"
        is TapSignerCmd.ContinueSetup -> "continue_setup"
        is TapSignerCmd.ContinueOperation -> "continue_operation"
        is TapSignerCmd.Backup -> "backup"
        is TapSignerCmd.Derive -> "derive"
        is TapSignerCmd.Change -> "change"
        is TapSignerCmd.Sign -> "sign"
    }
