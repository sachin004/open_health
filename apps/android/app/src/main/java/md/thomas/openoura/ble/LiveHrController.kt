package md.thomas.openoura.ble

import android.content.Context
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.consumeEach
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import md.thomas.openoura.store.RingKeyStore
import md.thomas.openoura.store.isValidRingKey
import uniffi.oura_core.LiveBeat
import uniffi.oura_core.LiveHrListener
import uniffi.oura_core.LiveSummary
import uniffi.oura_core.RingSession

data class LiveHrState(
    val isStreaming: Boolean = false,
    val stage: String = "idle",
    val status: String = "Wear your ring and keep your hand still.",
    val latestBeat: LiveBeat? = null,
    val bpmHistory: List<Double> = emptyList(),
    val beatPulseCount: Int = 0,
    val lastSummary: LiveSummary? = null,
    val error: String? = null,
)

/**
 * Shared foreground Live HR session controller reused across the Live HR and Breathe tabs
 * so switching tabs never disconnects the ring. Shares [SyncEngine]'s process-wide BLE lock
 * and always flushes queued teardown GATT writes before disconnecting.
 */
class LiveHrController(private val appContext: Context) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val _state = MutableStateFlow(LiveHrState())
    val state: StateFlow<LiveHrState> = _state.asStateFlow()

    @Volatile
    private var activeSession: RingSession? = null
    private var runJob: Job? = null

    fun start(maxSeconds: Int = 60) {
        if (_state.value.isStreaming) return
        val key = RingKeyStore.load(appContext)
        if (key == null || !isValidRingKey(key)) {
            val msg = "Missing ring auth key. Open Sync to pair or enter your key first."
            _state.update { it.copy(error = msg, status = msg, stage = "idle") }
            return
        }
        val capped = maxSeconds.coerceIn(15, 3600)
        _state.update {
            LiveHrState(
                isStreaming = true,
                stage = "connecting",
                status = stageMessage("connecting"),
            )
        }
        runJob = scope.launch {
            val ran = SyncEngine.tryWithBleLock {
                runStream(key, capped)
            }
            if (ran == null) {
                val msg = "Ring is busy with a sync. Try again in a moment."
                _state.update { it.copy(isStreaming = false, stage = "idle", error = msg, status = msg) }
            }
        }
    }

    fun stop(reason: String = "user stopped") {
        val session = activeSession
        if (session != null) {
            _state.update { it.copy(stage = "stopping", status = stageMessage("stopping")) }
            try {
                session.cancel(reason)
            } catch (_: Throwable) {
            }
        } else if (_state.value.isStreaming) {
            runJob?.cancel()
            _state.update { it.copy(isStreaming = false, stage = "idle", status = "Stopped.") }
        }
    }

    private suspend fun runStream(key: String, maxSeconds: Int) {
        WakeLockOwner.acquire(appContext, "live-hr")
        var transport: BleTransport? = null
        var writer: RingWriter? = null
        var session: RingSession? = null
        var pump: Job? = null
        try {
            val t = BleTransport(appContext, nameContains = "Oura")
            transport = t
            try {
                t.connect()
            } catch (e: Throwable) {
                val msg = "Couldn't reach your ring: ${e.message ?: e}"
                _state.update { it.copy(stage = "idle", error = msg, status = msg) }
                return
            }

            val w = RingWriter(t, scope)
            writer = w
            val s = RingSession(w)
            session = s
            activeSession = s

            pump = scope.launch(Dispatchers.IO) {
                t.notifications().consumeEach { s.pushFrame(it) }
            }

            val listener = object : LiveHrListener {
                override fun onStage(stage: String) {
                    _state.update { it.copy(stage = stage, status = stageMessage(stage)) }
                }

                override fun onBeat(beat: LiveBeat) {
                    _state.update { cur ->
                        val nextHistory = if (beat.isClean) {
                            (cur.bpmHistory + beat.bpm.toDouble()).takeLast(60)
                        } else {
                            cur.bpmHistory
                        }
                        cur.copy(
                            stage = "live",
                            latestBeat = beat,
                            bpmHistory = nextHistory,
                            beatPulseCount = if (beat.isClean) cur.beatPulseCount + 1 else cur.beatPulseCount,
                            status = "${beat.cleanBeats}/${beat.totalBeats} clean · IBI ${beat.ibiMs} ms",
                        )
                    }
                }
            }

            val summary = s.liveHeartRate(key, maxSeconds.toUInt(), listener)
            _state.update {
                it.copy(
                    stage = "idle",
                    lastSummary = summary,
                    status = if (summary.totalBeats == 0u) {
                        "No beats captured. Make sure the ring is worn snugly."
                    } else {
                        "${summary.cleanBeats}/${summary.totalBeats} clean beats · ended (${summary.ended})."
                    },
                )
            }
        } catch (e: Throwable) {
            val msg = e.message ?: e.toString()
            _state.update { it.copy(stage = "idle", error = msg, status = "Live stream stopped: $msg") }
        } finally {
            // Flush queued subscription-OFF and prior-mode writes BEFORE closing GATT.
            withContext(NonCancellable) {
                activeSession = null
                writer?.let { w ->
                    withTimeoutOrNull(2_000L) { w.flush() }
                }
                pump?.cancelAndJoin()
                transport?.shutdown()
                session?.close()
                WakeLockOwner.release("live-hr")
                _state.update { it.copy(isStreaming = false, stage = "idle") }
            }
        }
    }

    private fun stageMessage(stage: String): String = when (stage) {
        "connecting" -> "Looking for your ring nearby…"
        "auth" -> "Authenticating…"
        "preparing" -> "Preparing sensor…"
        "waiting_for_pulse" -> "Waiting for pulse… keep your hand still."
        "live" -> "Live (~1 Hz). Keep your hand still."
        "stopping" -> "Restoring ring mode…"
        else -> stage
    }
}
