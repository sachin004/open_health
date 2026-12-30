package md.thomas.openoura.ui

import android.content.Context
import android.view.HapticFeedbackConstants
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableDoubleStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import md.thomas.openoura.ble.LiveHrController
import md.thomas.openoura.store.DB
import uniffi.oura_core.breathProtocolsJson
import uniffi.oura_core.breatheSessionsJson
import uniffi.oura_core.deleteBreatheSession
import uniffi.oura_core.recordBreatheSessionJson
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlin.math.PI
import kotlin.math.cos
import kotlin.math.floor
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Pure breathing-pacer math mirroring `crates/oura-summary/src/biofeedback.rs` verbatim.
 * Kept Android-free so JVM tests (`BreathePacerTest`) exercise it directly.
 */
@Serializable
data class BreathProtocolSpec(
    val id: String,
    val name: String,
    val inhale_s: Double,
    val top_up_s: Double = 0.0,
    val hold_in_s: Double = 0.0,
    val exhale_s: Double,
    val hold_out_s: Double = 0.0,
    val default_minutes: Int = 5,
    val blurb: String = "",
) {
    val cycleS: Double
        get() = max(0.1, inhale_s + top_up_s + hold_in_s + exhale_s + hold_out_s)

    val breathsPerMin: Double
        get() = 60.0 / cycleS
}

data class PacerSnapshot(
    val phase: String,
    val label: String,
    val progress: Double,
    val fullness: Double,
    val phaseRemainingS: Double,
    val cycles: Int,
)

object BreathePacer {
    val fallbackProtocols: List<BreathProtocolSpec> = listOf(
        BreathProtocolSpec(
            id = "coherence", name = "Resonance 5.5",
            inhale_s = 5.5, exhale_s = 5.5, default_minutes = 5,
            blurb = "About 5.5 breaths a minute. Near most people's resonance rate, where the heart-rate swing (RSA) is largest.",
        ),
        BreathProtocolSpec(
            id = "relax_4_6", name = "Relax 4–6",
            inhale_s = 4.0, exhale_s = 6.0, default_minutes = 5,
            blurb = "A longer exhale than inhale, for winding down.",
        ),
        BreathProtocolSpec(
            id = "box_4", name = "Box 4-4-4-4",
            inhale_s = 4.0, hold_in_s = 4.0, exhale_s = 4.0, hold_out_s = 4.0, default_minutes = 5,
            blurb = "Equal inhale, hold, exhale and hold. Steadying and easy to follow.",
        ),
        BreathProtocolSpec(
            id = "unwind_4_7_8", name = "Unwind 4-7-8",
            inhale_s = 4.0, hold_in_s = 7.0, exhale_s = 8.0, default_minutes = 3,
            blurb = "Long hold and slow exhale. Often used before sleep. Keep sessions short.",
        ),
        BreathProtocolSpec(
            id = "phys_sigh", name = "Physiological sigh",
            inhale_s = 2.0, top_up_s = 1.0, exhale_s = 6.0, default_minutes = 3,
            blurb = "Two inhales through the nose (the second a short top-up), then a long exhale.",
        ),
    )

    val fallbackDurationsMin: List<Int> = listOf(3, 5, 10, 15, 0)

    fun phaseLabel(phase: String): String = when (phase) {
        "inhale" -> "Inhale"
        "top_up" -> "Top-up inhale"
        "hold_in" -> "Hold"
        "exhale" -> "Exhale"
        "hold_out" -> "Hold"
        else -> phase
    }

    fun state(proto: BreathProtocolSpec, elapsedS: Double): PacerSnapshot {
        val cycle = proto.cycleS
        val t = max(0.0, elapsedS)
        val cycles = floor(t / cycle).toInt()
        var x = t - cycles * cycle
        val fullAfterInhale = if (proto.top_up_s > 0.0) 0.8 else 1.0
        val phases = listOf(
            PhaseDef("inhale", proto.inhale_s, 0.0, fullAfterInhale),
            PhaseDef("top_up", proto.top_up_s, fullAfterInhale, 1.0),
            PhaseDef("hold_in", proto.hold_in_s, 1.0, 1.0),
            PhaseDef("exhale", proto.exhale_s, 1.0, 0.0),
            PhaseDef("hold_out", proto.hold_out_s, 0.0, 0.0),
        )
        for (p in phases) {
            if (p.len <= 0.0) continue
            if (x < p.len) {
                val progress = x / p.len
                val eased = 0.5 - 0.5 * cos(PI * progress)
                return PacerSnapshot(
                    phase = p.name,
                    label = phaseLabel(p.name),
                    progress = progress,
                    fullness = p.from + (p.to - p.from) * eased,
                    phaseRemainingS = p.len - x,
                    cycles = cycles,
                )
            }
            x -= p.len
        }
        return PacerSnapshot("inhale", "Inhale", 0.0, 0.0, proto.inhale_s, cycles + 1)
    }

    fun formatClock(seconds: Double): String {
        val s = max(0, seconds.toInt())
        return "%02d:%02d".format(s / 60, s % 60)
    }

    private data class PhaseDef(val name: String, val len: Double, val from: Double, val to: Double)
}

@Serializable
private data class CatalogPayload(
    val protocols: List<BreathProtocolSpec> = emptyList(),
    val durations_min: List<Int> = emptyList(),
)

@Serializable
private data class BreatheSessionSummary(
    val duration_s: Double? = null,
    val total_beats: Int? = null,
    val clean_beats: Int? = null,
    val avg_bpm: Double? = null,
    val pre_rmssd_ms: Double? = null,
    val post_rmssd_ms: Double? = null,
    val delta_rmssd_ms: Double? = null,
    val mean_rsa_bpm: Double? = null,
)

@Serializable
private data class BreatheSessionRecord(
    val id: String,
    val started_unix: Long,
    val protocol_id: String,
    val protocol_name: String,
    val duration_s: Double,
    val breaths_completed: Int = 0,
    val visual_only: Boolean = false,
    val summary: BreatheSessionSummary? = null,
)

@Serializable
private data class HistoryPayload(
    val sessions: List<BreatheSessionRecord> = emptyList(),
)

private val BioJson = Json { ignoreUnknownKeys = true }

private suspend fun loadCatalog(): Pair<List<BreathProtocolSpec>, List<Int>> = withContext(Dispatchers.IO) {
    try {
        val parsed = BioJson.decodeFromString(CatalogPayload.serializer(), breathProtocolsJson())
        if (parsed.protocols.isNotEmpty()) {
            parsed.protocols to parsed.durations_min.ifEmpty { BreathePacer.fallbackDurationsMin }
        } else {
            BreathePacer.fallbackProtocols to BreathePacer.fallbackDurationsMin
        }
    } catch (_: Throwable) {
        BreathePacer.fallbackProtocols to BreathePacer.fallbackDurationsMin
    }
}

private suspend fun loadSessions(context: Context): List<BreatheSessionRecord> = withContext(Dispatchers.IO) {
    try {
        BioJson.decodeFromString(
            HistoryPayload.serializer(),
            breatheSessionsJson(DB.writePath(context)),
        ).sessions
    } catch (_: Throwable) {
        emptyList()
    }
}

@Composable
fun LiveBreatheScreen(
    startOnBreathe: Boolean = false,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    val view = LocalView.current
    val colors = Obs.colors
    val scope = rememberCoroutineScope()
    val controller = remember { LiveHrController(context.applicationContext) }
    val live by controller.state.collectAsState()

    var tabIndex by remember { mutableIntStateOf(if (startOnBreathe) 1 else 0) }
    var protocols by remember { mutableStateOf(BreathePacer.fallbackProtocols) }
    var durationsMin by remember { mutableStateOf(BreathePacer.fallbackDurationsMin) }
    var selectedProtocolId by remember { mutableStateOf("coherence") }
    var selectedDurationMin by remember { mutableIntStateOf(5) }
    var useRingHr by remember { mutableStateOf(true) }
    var hapticsEnabled by remember { mutableStateOf(true) }

    var pacingActive by remember { mutableStateOf(false) }
    var pacingStartNanos by remember { mutableLongStateOf(0L) }
    var pacingStartedUnix by remember { mutableLongStateOf(0L) }
    var elapsedS by remember { mutableDoubleStateOf(0.0) }
    var ownedRingStream by remember { mutableStateOf(false) }
    var lastPhase by remember { mutableStateOf("") }
    var completedCycles by remember { mutableIntStateOf(0) }

    var banner by remember { mutableStateOf<String?>(null) }
    var sessions by remember { mutableStateOf<List<BreatheSessionRecord>>(emptyList()) }
    var historyError by remember { mutableStateOf<String?>(null) }

    val activeProtocol = protocols.firstOrNull { it.id == selectedProtocolId } ?: protocols.first()

    LaunchedEffect(Unit) {
        val (p, d) = loadCatalog()
        protocols = p
        durationsMin = d
        sessions = loadSessions(context)
    }

    // Keep the screen awake only while actively streaming or pacing.
    DisposableEffect(live.isStreaming || pacingActive) {
        val prev = view.keepScreenOn
        if (live.isStreaming || pacingActive) view.keepScreenOn = true
        onDispose { view.keepScreenOn = prev }
    }

    // Stop BLE streaming cleanly when the screen closes or the app backgrounds.
    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_STOP) {
                pacingActive = false
                ownedRingStream = false
                controller.stop("app backgrounded")
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            controller.stop("dismissed")
        }
    }

    fun finishBreathe() {
        if (!pacingActive) return
        val finalElapsed = elapsedS
        val proto = activeProtocol
        val finalCycles = max(completedCycles, BreathePacer.state(proto, finalElapsed).cycles)
        val startedUnix = pacingStartedUnix
        val ringPaired = useRingHr
        val shouldStopStream = ownedRingStream
        pacingActive = false
        ownedRingStream = false

        if (shouldStopStream) controller.stop("breathe finished")

        if (finalElapsed < 60.0) {
            banner = "${proto.name} stopped after ${BreathePacer.formatClock(finalElapsed)}. Sessions under 60 s are not saved."
            return
        }

        scope.launch {
            if (shouldStopStream) {
                repeat(20) {
                    if (!controller.state.value.isStreaming) return@repeat
                    delay(100)
                }
            }
            val sumJson = if (ringPaired) controller.state.value.lastSummary?.summaryJson else null
            val visualOnly = !ringPaired || sumJson == null
            val res = withContext(Dispatchers.IO) {
                runCatching {
                    val payload = buildJsonObject {
                        put("started_unix", startedUnix)
                        put("protocol_id", proto.id)
                        put("duration_s", (finalElapsed * 10.0).roundToInt() / 10.0)
                        put("breaths_completed", finalCycles)
                        put("visual_only", visualOnly)
                        if (!visualOnly && sumJson != null) {
                            put("summary", BioJson.decodeFromString(JsonObject.serializer(), sumJson))
                        } else {
                            put("summary", JsonNull)
                        }
                    }
                    val savedJson = recordBreatheSessionJson(
                        DB.writePath(context),
                        BioJson.encodeToString(payload),
                    )
                    BioJson.decodeFromString(BreatheSessionRecord.serializer(), savedJson)
                }
            }
            res.onSuccess { rec ->
                banner = "Saved ${rec.protocol_name} · ${BreathePacer.formatClock(rec.duration_s)} · ${rec.breaths_completed} breaths."
                sessions = loadSessions(context)
            }.onFailure { err ->
                banner = "Could not save session: ${err.message ?: err}"
            }
        }
    }

    LaunchedEffect(pacingActive, activeProtocol, selectedDurationMin) {
        if (!pacingActive) return@LaunchedEffect
        val targetS = if (selectedDurationMin > 0) selectedDurationMin * 60.0 else 0.0
        while (pacingActive) {
            val now = withFrameNanos { it }
            if (pacingStartNanos == 0L) pacingStartNanos = now
            val e = max(0.0, (now - pacingStartNanos) / 1e9)
            elapsedS = e
            val snap = BreathePacer.state(activeProtocol, e)
            completedCycles = snap.cycles
            if (snap.phase != lastPhase) {
                lastPhase = snap.phase
                if (hapticsEnabled) {
                    view.performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
                }
            }
            if (targetS > 0.0 && e >= targetS) {
                finishBreathe()
                break
            }
        }
    }

    val heroBpm = live.latestBeat?.let {
        (it.smoothedBpm ?: it.bpm.toDouble()).roundToInt().toString()
    } ?: "—"
    val rmssdText = live.latestBeat?.rollingRmssdMs?.let { "${it.roundToInt()} ms" }
        ?: if (live.latestBeat != null) "warming up" else "—"
    val rsaText = live.latestBeat?.rsaAmplitudeBpm?.let { "%.1f bpm".format(it) }
        ?: if (live.latestBeat != null) "warming up" else "—"
    val signalText = live.latestBeat?.takeIf { it.totalBeats > 0u }?.let {
        "${it.cleanBeats}/${it.totalBeats} clean"
    } ?: "—"

    Sheet("live & breathe", {
        pacingActive = false
        controller.stop("dismissed")
        onBack()
    }) {
        Column(
            Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(start = 20.dp, end = 20.dp, bottom = 40.dp),
            verticalArrangement = Arrangement.spacedBy(18.dp),
        ) {
            Segmented(
                options = listOf("live hr", "breathe"),
                selectedIndex = tabIndex,
                onSelect = { tabIndex = it },
            )

            if (tabIndex == 0) {
                Text(
                    "Live RMSSD and RSA are short-window (~1 Hz) biofeedback estimates, not comparable to overnight HRV. Nothing is written to oura.db.",
                    fontFamily = Obs.prose,
                    fontSize = 13.sp,
                    color = colors.ink2,
                )

                Column(Modifier.fillMaxWidth().obsCard(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Box(
                            Modifier
                                .size(if (live.beatPulseCount % 2 == 0) 9.dp else 12.dp)
                                .background(if (live.stage == "live") colors.good else colors.rule, CircleShape),
                        )
                        Spacer(Modifier.width(10.dp))
                        Text(
                            heroBpm,
                            fontFamily = Obs.mono,
                            fontSize = 40.sp,
                            fontWeight = FontWeight.Medium,
                            color = colors.ink,
                        )
                        Spacer(Modifier.width(6.dp))
                        Text("bpm", fontFamily = Obs.mono, fontSize = 13.sp, color = colors.muted)
                    }
                    if (live.bpmHistory.size > 1) {
                        Sparkline(
                            series = live.bpmHistory,
                            modifier = Modifier.fillMaxWidth().height(36.dp),
                        )
                    }
                    ObsStat("60s rmssd", rmssdText)
                    ObsStat("20s rsa swing", rsaText)
                    ObsStat("signal", signalText)
                }

                Text(
                    live.status,
                    fontFamily = Obs.mono,
                    fontSize = 12.sp,
                    color = if (live.error == null) colors.muted else colors.bad,
                )

                PrimaryInkButton(
                    label = if (live.isStreaming) "stop stream" else "start live hr (60 s)",
                    onClick = {
                        if (live.isStreaming) controller.stop("user stopped")
                        else controller.start(60)
                    },
                )

                live.lastSummary?.takeIf { it.totalBeats > 0u }?.let { sum ->
                    Column(Modifier.fillMaxWidth().obsCard(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        ObsTag("last session")
                        ObsStat("clean beats", "${sum.cleanBeats}/${sum.totalBeats}")
                        sum.avgBpm?.let { ObsStat("avg hr", "%.0f bpm".format(it)) }
                        if (sum.preRmssdMs != null && sum.postRmssdMs != null) {
                            val d = sum.deltaRmssdMs ?: (sum.postRmssdMs - sum.preRmssdMs)
                            ObsStat("rmssd", "%.0f → %.0f ms (%+.1f)".format(sum.preRmssdMs, sum.postRmssdMs, d))
                        }
                        sum.meanRsaBpm?.let { ObsStat("mean rsa", "%.1f bpm".format(it)) }
                    }
                }
            } else {
                Row(
                    Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    for (p in protocols) {
                        Chip(
                            label = p.name,
                            selected = p.id == selectedProtocolId,
                            enabled = !pacingActive,
                            onClick = {
                                selectedProtocolId = p.id
                                selectedDurationMin = p.default_minutes
                            },
                        )
                    }
                }
                Text(
                    "${activeProtocol.blurb} (${"%.1f".format(activeProtocol.breathsPerMin)} breaths/min)",
                    fontFamily = Obs.prose,
                    fontSize = 13.sp,
                    color = colors.ink2,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (m in durationsMin) {
                        Chip(
                            label = if (m == 0) "∞" else "${m}m",
                            selected = m == selectedDurationMin,
                            enabled = !pacingActive,
                            onClick = { selectedDurationMin = m },
                        )
                    }
                }
                Row(
                    Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("pair ring hr", fontFamily = Obs.mono, fontSize = 11.sp, color = colors.ink2)
                        Spacer(Modifier.width(8.dp))
                        Switch(
                            checked = useRingHr,
                            onCheckedChange = { useRingHr = it },
                            enabled = !pacingActive,
                            colors = SwitchDefaults.colors(checkedTrackColor = colors.good),
                        )
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("haptics", fontFamily = Obs.mono, fontSize = 11.sp, color = colors.ink2)
                        Spacer(Modifier.width(8.dp))
                        Switch(
                            checked = hapticsEnabled,
                            onCheckedChange = { hapticsEnabled = it },
                            colors = SwitchDefaults.colors(checkedTrackColor = colors.good),
                        )
                    }
                }

                val snap = BreathePacer.state(activeProtocol, if (pacingActive) elapsedS else 0.0)
                val targetS = if (selectedDurationMin > 0) selectedDurationMin * 60.0 else 0.0
                val timerText = if (targetS > 0.0) {
                    BreathePacer.formatClock(max(0.0, targetS - elapsedS))
                } else {
                    BreathePacer.formatClock(elapsedS)
                }

                Column(
                    Modifier.fillMaxWidth().obsCard(),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Box(Modifier.size(210.dp), contentAlignment = Alignment.Center) {
                        Canvas(Modifier.fillMaxSize()) {
                            val maxR = min(size.width, size.height) * 0.44f
                            val minR = maxR * 0.38f
                            val frac = if (pacingActive) snap.fullness.toFloat() else 0.15f
                            val r = minR + (maxR - minR) * frac
                            val center = Offset(size.width / 2f, size.height / 2f)

                            drawCircle(
                                color = colors.rule,
                                radius = maxR,
                                center = center,
                                style = Stroke(width = 3f),
                            )
                            if (activeProtocol.top_up_s > 0.0) {
                                val topR = minR + (maxR - minR) * 0.8f
                                drawCircle(
                                    color = colors.muted.copy(alpha = 0.45f),
                                    radius = topR,
                                    center = center,
                                    style = Stroke(
                                        width = 2f,
                                        pathEffect = PathEffect.dashPathEffect(floatArrayOf(8f, 8f)),
                                    ),
                                )
                            }
                            drawArc(
                                color = colors.good.copy(alpha = 0.14f),
                                startAngle = 0f,
                                sweepAngle = 360f,
                                useCenter = true,
                                topLeft = Offset(center.x - r, center.y - r),
                                size = Size(r * 2f, r * 2f),
                            )
                            drawCircle(
                                color = colors.good,
                                radius = r,
                                center = center,
                                style = Stroke(width = 4f),
                            )
                        }
                        Column(horizontalAlignment = Alignment.CenterHorizontally) {
                            Text(
                                if (pacingActive) snap.label else "Ready",
                                fontFamily = Obs.serif,
                                fontSize = 19.sp,
                                color = colors.ink,
                            )
                            Text(
                                if (pacingActive) "%.1f".format(snap.phaseRemainingS) else "—",
                                fontFamily = Obs.mono,
                                fontSize = 26.sp,
                                fontWeight = FontWeight.Medium,
                                color = colors.good,
                                textAlign = TextAlign.Center,
                            )
                        }
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(18.dp)) {
                        Text(timerText, fontFamily = Obs.mono, fontSize = 12.sp, color = colors.ink2)
                        Text("${if (pacingActive) snap.cycles else 0} breaths", fontFamily = Obs.mono, fontSize = 12.sp, color = colors.muted)
                    }
                }

                Row(
                    Modifier.fillMaxWidth().obsCard(padding = 12.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    MiniStat("bpm", if (useRingHr) heroBpm else "—")
                    MiniStat("60s rmssd", if (useRingHr) rmssdText else "—")
                    MiniStat("20s rsa", if (useRingHr) rsaText else "—")
                    MiniStat("ring", if (useRingHr) live.stage else "visual only")
                }

                PrimaryInkButton(
                    label = if (pacingActive) "finish & save" else "begin session",
                    onClick = {
                        if (pacingActive) {
                            finishBreathe()
                        } else {
                            banner = null
                            elapsedS = 0.0
                            pacingStartNanos = 0L
                            pacingStartedUnix = System.currentTimeMillis() / 1000L
                            lastPhase = ""
                            completedCycles = 0
                            pacingActive = true
                            ownedRingStream = false
                            if (useRingHr && !live.isStreaming) {
                                val maxS = if (selectedDurationMin > 0) selectedDurationMin * 60 else 3600
                                controller.start(maxS)
                                ownedRingStream = true
                            }
                        }
                    },
                )

                banner?.let {
                    Text(
                        it,
                        fontFamily = Obs.mono,
                        fontSize = 11.sp,
                        color = colors.ink2,
                        modifier = Modifier.fillMaxWidth().obsCard(padding = 12.dp),
                    )
                }

                Rule("recent sessions")
                historyError?.let {
                    Text(it, fontFamily = Obs.mono, fontSize = 11.sp, color = colors.bad)
                }
                if (sessions.isEmpty()) {
                    Text(
                        "No saved sessions yet (sessions ≥ 60 s save to breathe_sessions.json).",
                        fontFamily = Obs.mono,
                        fontSize = 11.sp,
                        color = colors.muted,
                    )
                } else {
                    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        for (rec in sessions) {
                            Row(
                                Modifier.fillMaxWidth().obsCard(padding = 12.dp),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.Top,
                            ) {
                                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    Text(
                                        "${rec.protocol_name} · ${BreathePacer.formatClock(rec.duration_s)}",
                                        fontFamily = Obs.mono,
                                        fontSize = 12.sp,
                                        fontWeight = FontWeight.Medium,
                                        color = colors.ink,
                                    )
                                    Text(
                                        historyDetail(rec),
                                        fontFamily = Obs.mono,
                                        fontSize = 11.sp,
                                        color = colors.muted,
                                    )
                                }
                                Spacer(Modifier.width(8.dp))
                                Text(
                                    "delete",
                                    modifier = Modifier.clickable {
                                        scope.launch {
                                            val res = withContext(Dispatchers.IO) {
                                                runCatching { deleteBreatheSession(DB.writePath(context), rec.id) }
                                            }
                                            res.onSuccess {
                                                historyError = null
                                                sessions = loadSessions(context)
                                            }.onFailure { err ->
                                                historyError = err.message ?: err.toString()
                                            }
                                        }
                                    },
                                    fontFamily = Obs.mono,
                                    fontSize = 11.sp,
                                    color = colors.muted,
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun Chip(label: String, selected: Boolean, enabled: Boolean, onClick: () -> Unit) {
    val colors = Obs.colors
    val shape = RoundedCornerShape(999.dp)
    Box(
        Modifier
            .background(if (selected) colors.ink else colors.paper, shape)
            .border(1.dp, if (selected) colors.ink else colors.rule, shape)
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 12.dp, vertical = 7.dp),
    ) {
        Text(
            label,
            fontFamily = Obs.mono,
            fontSize = 11.sp,
            color = if (selected) colors.paper else colors.ink2.copy(alpha = if (enabled) 1f else 0.5f),
        )
    }
}

@Composable
private fun MiniStat(label: String, value: String) {
    val colors = Obs.colors
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(label.uppercase(), fontFamily = Obs.mono, fontSize = 9.sp, color = colors.muted)
        Text(value, fontFamily = Obs.mono, fontSize = 12.sp, fontWeight = FontWeight.Medium, color = colors.ink)
    }
}

@Composable
private fun PrimaryInkButton(label: String, onClick: () -> Unit) {
    val colors = Obs.colors
    Box(
        Modifier
            .fillMaxWidth()
            .background(colors.ink, RoundedCornerShape(8.dp))
            .clickable(onClick = onClick)
            .padding(vertical = 12.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, fontFamily = Obs.mono, fontSize = 13.sp, fontWeight = FontWeight.Medium, color = colors.paper)
    }
}

private fun historyDetail(rec: BreatheSessionRecord): String {
    val stamp = SimpleDateFormat("MMM d HH:mm", Locale.US).format(Date(rec.started_unix * 1000L))
    val parts = mutableListOf(stamp, "${rec.breaths_completed} breaths")
    val s = rec.summary
    if (rec.visual_only || s == null) {
        parts += "visual only"
    } else {
        if (s.pre_rmssd_ms != null && s.post_rmssd_ms != null) {
            val d = s.delta_rmssd_ms ?: (s.post_rmssd_ms - s.pre_rmssd_ms)
            parts += "RMSSD %.0f→%.0f ms (%+.1f)".format(s.pre_rmssd_ms, s.post_rmssd_ms, d)
        }
        s.avg_bpm?.let { parts += "avg %.0f bpm".format(it) }
    }
    return parts.joinToString(" · ")
}
