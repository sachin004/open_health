import SwiftUI
import UIKit

/// Shared breathing-pacer math and sidecar persistence helpers backed by `oura-core`.
/// Mirrors `crates/oura-summary/src/biofeedback.rs` verbatim so tests and UI stay exact.
struct BreathProtocolSpec: Codable, Identifiable, Equatable {
    let id: String
    let name: String
    let inhale_s: Double
    let top_up_s: Double
    let hold_in_s: Double
    let exhale_s: Double
    let hold_out_s: Double
    let default_minutes: Int
    let blurb: String

    var cycleS: Double {
        max(0.1, inhale_s + top_up_s + hold_in_s + exhale_s + hold_out_s)
    }

    var breathsPerMin: Double { 60.0 / cycleS }
}

struct PacerSnapshot: Equatable {
    let phase: String
    let label: String
    let progress: Double
    let fullness: Double
    let phaseRemainingS: Double
    let cycles: Int
}

struct BreatheSessionSummary: Codable, Equatable {
    let duration_s: Double?
    let total_beats: Int?
    let clean_beats: Int?
    let min_bpm: Int?
    let max_bpm: Int?
    let avg_bpm: Double?
    let pre_rmssd_ms: Double?
    let post_rmssd_ms: Double?
    let delta_rmssd_ms: Double?
    let mean_rsa_bpm: Double?
}

struct BreatheSessionRecord: Codable, Identifiable, Equatable {
    let id: String
    let started_unix: Int64
    let protocol_id: String
    let protocol_name: String
    let duration_s: Double
    let breaths_completed: Int
    let visual_only: Bool
    let summary: BreatheSessionSummary?
}

enum BreathePacer {
    static let fallbackProtocols: [BreathProtocolSpec] = [
        BreathProtocolSpec(
            id: "coherence", name: "Resonance 5.5",
            inhale_s: 5.5, top_up_s: 0, hold_in_s: 0, exhale_s: 5.5, hold_out_s: 0,
            default_minutes: 5,
            blurb: "About 5.5 breaths a minute. Near most people's resonance rate, where the heart-rate swing (RSA) is largest."),
        BreathProtocolSpec(
            id: "relax_4_6", name: "Relax 4–6",
            inhale_s: 4, top_up_s: 0, hold_in_s: 0, exhale_s: 6, hold_out_s: 0,
            default_minutes: 5,
            blurb: "A longer exhale than inhale, for winding down."),
        BreathProtocolSpec(
            id: "box_4", name: "Box 4-4-4-4",
            inhale_s: 4, top_up_s: 0, hold_in_s: 4, exhale_s: 4, hold_out_s: 4,
            default_minutes: 5,
            blurb: "Equal inhale, hold, exhale and hold. Steadying and easy to follow."),
        BreathProtocolSpec(
            id: "unwind_4_7_8", name: "Unwind 4-7-8",
            inhale_s: 4, top_up_s: 0, hold_in_s: 7, exhale_s: 8, hold_out_s: 0,
            default_minutes: 3,
            blurb: "Long hold and slow exhale. Often used before sleep. Keep sessions short."),
        BreathProtocolSpec(
            id: "phys_sigh", name: "Physiological sigh",
            inhale_s: 2, top_up_s: 1, hold_in_s: 0, exhale_s: 6, hold_out_s: 0,
            default_minutes: 3,
            blurb: "Two inhales through the nose (the second a short top-up), then a long exhale."),
    ]

    static let fallbackDurationsMin = [3, 5, 10, 15, 0]

    static func phaseLabel(_ phase: String) -> String {
        switch phase {
        case "inhale": return "Inhale"
        case "top_up": return "Top-up inhale"
        case "hold_in": return "Hold"
        case "exhale": return "Exhale"
        case "hold_out": return "Hold"
        default: return phase
        }
    }

    static func state(for proto: BreathProtocolSpec, elapsed tS: Double) -> PacerSnapshot {
        let cycle = proto.cycleS
        let t = max(0, tS)
        let cycles = Int(floor(t / cycle))
        var x = t - Double(cycles) * cycle
        let fullAfterInhale = proto.top_up_s > 0 ? 0.8 : 1.0
        let phases: [(String, Double, Double, Double)] = [
            ("inhale", proto.inhale_s, 0.0, fullAfterInhale),
            ("top_up", proto.top_up_s, fullAfterInhale, 1.0),
            ("hold_in", proto.hold_in_s, 1.0, 1.0),
            ("exhale", proto.exhale_s, 1.0, 0.0),
            ("hold_out", proto.hold_out_s, 0.0, 0.0),
        ]
        for (phase, len, from, to) in phases {
            if len <= 0 { continue }
            if x < len {
                let progress = x / len
                let eased = 0.5 - 0.5 * cos(.pi * progress)
                return PacerSnapshot(
                    phase: phase,
                    label: phaseLabel(phase),
                    progress: progress,
                    fullness: from + (to - from) * eased,
                    phaseRemainingS: len - x,
                    cycles: cycles
                )
            }
            x -= len
        }
        return PacerSnapshot(
            phase: "inhale", label: "Inhale", progress: 0, fullness: 0,
            phaseRemainingS: proto.inhale_s, cycles: cycles + 1
        )
    }

    private struct CatalogPayload: Decodable {
        let protocols: [BreathProtocolSpec]
        let durations_min: [Int]
    }

    private struct HistoryPayload: Decodable {
        let sessions: [BreatheSessionRecord]
    }

    static func loadCatalog() -> (protocols: [BreathProtocolSpec], durationsMin: [Int]) {
        guard let data = breathProtocolsJson().data(using: .utf8),
              let payload = try? JSONDecoder().decode(CatalogPayload.self, from: data),
              !payload.protocols.isEmpty
        else {
            return (fallbackProtocols, fallbackDurationsMin)
        }
        return (payload.protocols, payload.durations_min.isEmpty ? fallbackDurationsMin : payload.durations_min)
    }

    /// Always use the writable Application Support path (`DB.url.path`), never the
    /// read-only bundled seed fallback (`DB.readPath()`), so visual-only sessions save
    /// even before the first ring sync.
    static func loadSessions(dbPath: String = DB.url.path) -> [BreatheSessionRecord] {
        guard let data = breatheSessionsJson(dbPath: dbPath).data(using: .utf8),
              let payload = try? JSONDecoder().decode(HistoryPayload.self, from: data)
        else { return [] }
        return payload.sessions
    }

    static func saveSession(
        dbPath: String = DB.url.path,
        startedUnix: Int64,
        protocolId: String,
        durationS: Double,
        breathsCompleted: Int,
        visualOnly: Bool,
        summaryJson: String?
    ) throws -> BreatheSessionRecord {
        var obj: [String: Any] = [
            "started_unix": startedUnix,
            "protocol_id": protocolId,
            "duration_s": (durationS * 10).rounded() / 10,
            "breaths_completed": breathsCompleted,
            "visual_only": visualOnly,
        ]
        if !visualOnly,
           let s = summaryJson,
           let sData = s.data(using: .utf8),
           let sObj = try? JSONSerialization.jsonObject(with: sData) {
            obj["summary"] = sObj
        } else {
            obj["summary"] = NSNull()
        }
        let body = try JSONSerialization.data(withJSONObject: obj)
        let saved = try recordBreatheSessionJson(dbPath: dbPath, sessionJson: String(decoding: body, as: UTF8.self))
        return try JSONDecoder().decode(BreatheSessionRecord.self, from: Data(saved.utf8))
    }

    static func removeSession(dbPath: String = DB.url.path, id: String) throws -> Bool {
        try deleteBreatheSession(dbPath: dbPath, id: id)
    }

    static func formatClock(_ seconds: Double) -> String {
        let s = max(0, Int(seconds))
        return String(format: "%02d:%02d", s / 60, s % 60)
    }
}

/// Bridges Rust `LiveHrListener` callbacks onto the main actor.
private final class LiveHrBridge: LiveHrListener, @unchecked Sendable {
    private let onStageUpdate: @MainActor (String) -> Void
    private let onBeatUpdate: @MainActor (LiveBeat) -> Void

    init(
        onStage: @escaping @MainActor (String) -> Void,
        onBeat: @escaping @MainActor (LiveBeat) -> Void
    ) {
        self.onStageUpdate = onStage
        self.onBeatUpdate = onBeat
    }

    func onStage(stage: String) {
        Task { @MainActor in self.onStageUpdate(stage) }
    }

    func onBeat(beat: LiveBeat) {
        Task { @MainActor in self.onBeatUpdate(beat) }
    }
}

/// Shared live BLE HR session controller reused across the Live HR and Breathe tabs
/// so switching tabs never disconnects the ring.
@MainActor
final class LiveHrController: ObservableObject {
    @Published private(set) var isStreaming = false
    @Published private(set) var stage: String = "idle"
    @Published private(set) var status: String = "Wear your ring and keep your hand still."
    @Published private(set) var latestBeat: LiveBeat?
    @Published private(set) var bpmHistory: [Double] = []
    @Published private(set) var beatPulseCount = 0
    @Published private(set) var lastSummary: LiveSummary?
    @Published private(set) var error: String?

    private var session: RingSession?
    private var transport: BLETransport?
    private var pump: Task<Void, Never>?
    private var runTask: Task<Void, Never>?
    private var bgTask: UIBackgroundTaskIdentifier = .invalid

    private static func isValidHexKey(_ key: String) -> Bool {
        key.utf8.count == 32 && key.utf8.allSatisfy {
            (48...57).contains($0) || (65...70).contains($0) || (97...102).contains($0)
        }
    }

    private static func stageMessage(_ stage: String) -> String {
        switch stage {
        case "connecting": return "Looking for your ring nearby…"
        case "auth": return "Authenticating…"
        case "preparing": return "Preparing sensor…"
        case "waiting_for_pulse": return "Waiting for pulse… keep your hand still."
        case "live": return "Live (~1 Hz). Keep your hand still."
        case "stopping": return "Restoring ring mode…"
        default: return stage
        }
    }

    func start(maxSeconds: Int = 60) {
        guard !isStreaming else { return }
        guard let key = Keychain.loadKey(), Self.isValidHexKey(key) else {
            error = "Missing ring auth key. Open Sync to pair or enter your key first."
            status = error ?? ""
            return
        }
        error = nil
        latestBeat = nil
        bpmHistory = []
        lastSummary = nil
        isStreaming = true
        stage = "connecting"
        status = Self.stageMessage("connecting")

        let capped = UInt32(min(3600, max(15, maxSeconds)))
        runTask = Task { [weak self] in
            guard let self else { return }
            await self.runStream(keyHex: key, maxSeconds: capped)
        }
    }

    func stop(reason: String = "user stopped") {
        guard isStreaming || session != nil else { return }
        beginTeardownBackgroundTask()
        stage = "stopping"
        status = Self.stageMessage("stopping")
        session?.cancel(reason: reason)
    }

    private func beginTeardownBackgroundTask() {
        guard bgTask == .invalid else { return }
        bgTask = UIApplication.shared.beginBackgroundTask(withName: "live-hr-teardown") { [weak self] in
            Task { @MainActor in
                self?.endTeardownBackgroundTask()
            }
        }
    }

    private func endTeardownBackgroundTask() {
        if bgTask != .invalid {
            UIApplication.shared.endBackgroundTask(bgTask)
            bgTask = .invalid
        }
    }

    private func runStream(keyHex: String, maxSeconds: UInt32) async {
        await WorkGate.shared.acquire()
        IdleTimerLock.acquire("live-hr")
        var localWriter: RingWriter?
        var localTransport: BLETransport?
        defer {
            let writerToFlush = localWriter
            let transportToClose = localTransport
            let pumpToCancel = pump
            pump = nil
            session = nil
            transport = nil
            isStreaming = false
            runTask = nil
            Task { @MainActor in
                if let writerToFlush {
                    await withTaskGroup(of: Void.self) { group in
                        group.addTask { await writerToFlush.flush() }
                        group.addTask { try? await Task.sleep(nanoseconds: 2_000_000_000) }
                        _ = await group.next()
                        group.cancelAll()
                    }
                }
                pumpToCancel?.cancel()
                transportToClose?.disconnect()
                IdleTimerLock.release("live-hr")
                await WorkGate.shared.release()
                self.endTeardownBackgroundTask()
            }
        }

        let t = BLETransport(
            nameContains: "Oura",
            preferredPeripheralID: RingSync.savedPreferredPeripheralID
        )
        localTransport = t
        transport = t
        do {
            try await t.connect()
        } catch {
            self.error = "Couldn't reach your ring: \(error.localizedDescription)"
            self.status = self.error ?? "Connection failed."
            self.stage = "idle"
            return
        }

        let writer = RingWriter(t)
        localWriter = writer
        let s = RingSession(writer: writer)
        session = s

        let notifications = t.notifications
        pump = Task.detached {
            for await frame in notifications {
                s.pushFrame(data: frame)
            }
        }

        let bridge = LiveHrBridge(
            onStage: { [weak self] st in
                guard let self else { return }
                self.stage = st
                self.status = Self.stageMessage(st)
            },
            onBeat: { [weak self] beat in
                guard let self else { return }
                self.stage = "live"
                self.latestBeat = beat
                if beat.isClean {
                    self.bpmHistory.append(Double(beat.bpm))
                    if self.bpmHistory.count > 60 {
                        self.bpmHistory.removeFirst(self.bpmHistory.count - 60)
                    }
                    self.beatPulseCount += 1
                }
                self.status = "\(beat.cleanBeats)/\(beat.totalBeats) clean · IBI \(beat.ibiMs) ms"
            }
        )

        do {
            let summary = try await s.liveHeartRate(keyHex: keyHex, maxSeconds: maxSeconds, listener: bridge)
            lastSummary = summary
            stage = "idle"
            if summary.totalBeats == 0 {
                status = "No beats captured. Make sure the ring is worn snugly."
            } else {
                status = "\(summary.cleanBeats)/\(summary.totalBeats) clean beats · ended (\(summary.ended))."
            }
        } catch {
            stage = "idle"
            self.error = "\(error)"
            status = "Live stream stopped: \(error)"
        }
    }
}

/// Live HR + Guided HRV Breathing biofeedback view (Quiet Ink).
struct LiveBreatheView: View {
    enum Tab: String, CaseIterable {
        case live = "Live HR"
        case breathe = "Breathe"
    }

    var initialTab: Tab = .live

    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @StateObject private var live = LiveHrController()

    @State private var tab: Tab
    @State private var protocols: [BreathProtocolSpec] = BreathePacer.fallbackProtocols
    @State private var durationsMin: [Int] = BreathePacer.fallbackDurationsMin
    @State private var selectedProtocolId: String = "coherence"
    @State private var selectedDurationMin: Int = 5
    @State private var useRingHr: Bool = true
    @State private var hapticsEnabled: Bool = true

    @State private var pacingActive = false
    @State private var pacingStartDate = Date()
    @State private var pacingStartedUnix: Int64 = 0
    @State private var ownedRingStream = false
    @State private var lastPhase: String = ""
    @State private var completedCycles = 0

    @State private var lastSessionBanner: String?
    @State private var sessions: [BreatheSessionRecord] = []
    @State private var historyError: String?

    init(initialTab: Tab = .live) {
        self.initialTab = initialTab
        _tab = State(initialValue: initialTab)
    }

    private var activeProtocol: BreathProtocolSpec {
        protocols.first { $0.id == selectedProtocolId } ?? protocols[0]
    }

    var body: some View {
        NavigationStack {
            ZStack {
                Obs.canvas.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 18) {
                        Picker("Mode", selection: $tab) {
                            ForEach(Tab.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                        }
                        .pickerStyle(.segmented)

                        if tab == .live {
                            liveTab
                        } else {
                            breatheTab
                        }
                    }
                    .padding(.horizontal, 20)
                    .padding(.top, 12)
                    .padding(.bottom, 32)
                }
            }
            .navigationTitle("Live & Breathe")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") {
                        stopAll(reason: "dismissed")
                        dismiss()
                    }
                    .foregroundStyle(Obs.ink)
                }
            }
            .onAppear {
                let catalog = BreathePacer.loadCatalog()
                protocols = catalog.protocols
                durationsMin = catalog.durationsMin
                refreshHistory()
            }
            .onChange(of: scenePhase) { _, newPhase in
                if newPhase == .background {
                    stopAll(reason: "app backgrounded")
                }
            }
            .onDisappear {
                stopAll(reason: "dismissed")
            }
        }
    }

    // ── Live HR tab ──────────────────────────────────────────────────────────

    private var liveTab: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("Live RMSSD and RSA are short-window (~1 Hz) biofeedback estimates, not comparable to overnight HRV. Nothing is written to oura.db.")
                .font(Obs.prose(13))
                .foregroundStyle(Obs.ink2)

            VStack(alignment: .leading, spacing: 14) {
                HStack(spacing: 10) {
                    Circle()
                        .fill(live.stage == "live" ? Obs.good : Obs.rule)
                        .frame(width: 9, height: 9)
                        .scaleEffect(live.beatPulseCount % 2 == 0 ? 1.0 : 1.35)
                        .animation(.easeOut(duration: 0.25), value: live.beatPulseCount)
                    Text(heroBpmText)
                        .font(Obs.mono(42, .medium))
                        .foregroundStyle(Obs.ink)
                    Text("bpm")
                        .font(Obs.mono(14))
                        .foregroundStyle(Obs.muted)
                    Spacer()
                }

                if live.bpmHistory.count > 1 {
                    Sparkline(series: live.bpmHistory, accent: Obs.chart)
                        .frame(height: 36)
                }

                ObsStat(label: "60s rmssd", value: rmssdText)
                ObsStat(label: "20s rsa swing", value: rsaText)
                ObsStat(label: "signal", value: signalText)
            }
            .obsCard()

            Text(live.status)
                .font(Obs.mono(12))
                .foregroundStyle(live.error == nil ? Obs.muted : Obs.bad)

            Button {
                if live.isStreaming { live.stop(reason: "user stopped") }
                else { live.start(maxSeconds: 60) }
            } label: {
                Text(live.isStreaming ? "Stop stream" : "Start live HR (60 s)")
                    .font(Obs.mono(13, .medium))
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 12)
                    .foregroundStyle(Obs.paper)
                    .background(Obs.ink, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            }
            .buttonStyle(.plain)

            if let sum = live.lastSummary, sum.totalBeats > 0 {
                VStack(alignment: .leading, spacing: 8) {
                    ObsTag("last session", icon: "waveform.path.ecg")
                    ObsStat(label: "clean beats", value: "\(sum.cleanBeats)/\(sum.totalBeats)")
                    if let avg = sum.avgBpm {
                        ObsStat(label: "avg hr", value: String(format: "%.0f bpm", avg))
                    }
                    if let pre = sum.preRmssdMs, let post = sum.postRmssdMs {
                        let d = sum.deltaRmssdMs ?? (post - pre)
                        ObsStat(label: "rmssd", value: String(format: "%.0f → %.0f ms (%+.1f)", pre, post, d))
                    }
                    if let rsa = sum.meanRsaBpm {
                        ObsStat(label: "mean rsa", value: String(format: "%.1f bpm", rsa))
                    }
                }
                .obsCard()
            }
        }
    }

    // ── Breathe tab ──────────────────────────────────────────────────────────

    private var breatheTab: some View {
        VStack(alignment: .leading, spacing: 18) {
            // Protocol selector
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(protocols) { p in
                        chipButton(
                            p.name,
                            selected: p.id == selectedProtocolId,
                            disabled: pacingActive
                        ) {
                            selectedProtocolId = p.id
                            selectedDurationMin = p.default_minutes
                        }
                    }
                }
            }
            Text("\(activeProtocol.blurb) (\(String(format: "%.1f", activeProtocol.breathsPerMin)) breaths/min)")
                .font(Obs.prose(13))
                .foregroundStyle(Obs.ink2)

            // Duration selector
            HStack(spacing: 8) {
                ForEach(durationsMin, id: \.self) { m in
                    chipButton(
                        m == 0 ? "∞" : "\(m)m",
                        selected: m == selectedDurationMin,
                        disabled: pacingActive
                    ) {
                        selectedDurationMin = m
                    }
                }
            }

            HStack(spacing: 16) {
                Toggle("Pair ring HR", isOn: $useRingHr)
                    .disabled(pacingActive)
                Toggle("Haptics", isOn: $hapticsEnabled)
            }
            .font(Obs.mono(11))
            .tint(Obs.good)

            // Animated pacer canvas
            TimelineView(.animation(minimumInterval: 1.0 / 30.0, paused: !pacingActive)) { timeline in
                let elapsed = pacingActive ? max(0, timeline.date.timeIntervalSince(pacingStartDate)) : 0
                let snap = BreathePacer.state(for: activeProtocol, elapsed: elapsed)
                let targetS = selectedDurationMin > 0 ? Double(selectedDurationMin * 60) : 0
                let timerText = targetS > 0 ? BreathePacer.formatClock(max(0, targetS - elapsed)) : BreathePacer.formatClock(elapsed)

                VStack(spacing: 12) {
                    ZStack {
                        Canvas { ctx, size in
                            let center = CGPoint(x: size.width / 2, y: size.height / 2)
                            let maxR = min(size.width, size.height) * 0.44
                            let minR = maxR * 0.38
                            let r = minR + (maxR - minR) * (pacingActive ? snap.fullness : 0.15)

                            ctx.stroke(
                                Path(ellipseIn: CGRect(x: center.x - maxR, y: center.y - maxR, width: maxR * 2, height: maxR * 2)),
                                with: .color(Obs.rule), lineWidth: 1.5
                            )
                            if activeProtocol.top_up_s > 0 {
                                let topR = minR + (maxR - minR) * 0.8
                                ctx.stroke(
                                    Path(ellipseIn: CGRect(x: center.x - topR, y: center.y - topR, width: topR * 2, height: topR * 2)),
                                    with: .color(Obs.muted.opacity(0.45)),
                                    style: StrokeStyle(lineWidth: 1, dash: [4, 4])
                                )
                            }
                            let fillRect = CGRect(x: center.x - r, y: center.y - r, width: r * 2, height: r * 2)
                            ctx.fill(Path(ellipseIn: fillRect), with: .color(Obs.good.opacity(0.14)))
                            ctx.stroke(Path(ellipseIn: fillRect), with: .color(Obs.good), lineWidth: 2)
                        }
                        .frame(width: 210, height: 210)

                        VStack(spacing: 2) {
                            Text(pacingActive ? snap.label : "Ready")
                                .font(Obs.serif(18))
                                .foregroundStyle(Obs.ink)
                            Text(pacingActive ? String(format: "%.1f", snap.phaseRemainingS) : "–")
                                .font(Obs.mono(26, .medium))
                                .foregroundStyle(Obs.good)
                        }
                    }

                    HStack(spacing: 18) {
                        Text(timerText).font(Obs.mono(12)).foregroundStyle(Obs.ink2)
                        Text("\(pacingActive ? snap.cycles : 0) breaths").font(Obs.mono(12)).foregroundStyle(Obs.muted)
                    }
                }
                .frame(maxWidth: .infinity)
                .obsCard()
                .onChange(of: pacingActive ? snap.phase : "") { _, newPhase in
                    guard pacingActive, !newPhase.isEmpty else { return }
                    if newPhase != lastPhase {
                        lastPhase = newPhase
                        completedCycles = snap.cycles
                        if hapticsEnabled {
                            UIImpactFeedbackGenerator(style: .soft).impactOccurred()
                        }
                    }
                }
                .onChange(of: pacingActive && targetS > 0 && elapsed >= targetS) { _, done in
                    if done { finishBreathe() }
                }
            }

            // Live strip / visual-only badge
            HStack(spacing: 12) {
                miniStat("bpm", useRingHr ? heroBpmText : "–")
                miniStat("60s rmssd", useRingHr ? rmssdText : "–")
                miniStat("20s rsa", useRingHr ? rsaText : "–")
                miniStat("ring", useRingHr ? (live.stage == "live" ? "live" : live.stage) : "visual only")
            }
            .obsCard(padding: 12)

            Button {
                if pacingActive { finishBreathe() }
                else { startBreathe() }
            } label: {
                Text(pacingActive ? "Finish & save" : "Begin session")
                    .font(Obs.mono(13, .medium))
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 12)
                    .foregroundStyle(Obs.paper)
                    .background(Obs.ink, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            }
            .buttonStyle(.plain)

            if let banner = lastSessionBanner {
                Text(banner)
                    .font(Obs.mono(11))
                    .foregroundStyle(Obs.ink2)
                    .obsCard(padding: 12)
            }

            ObsRule()
            ObsTag("recent sessions", icon: "clock")
            if let historyError {
                Text(historyError).font(Obs.mono(11)).foregroundStyle(Obs.bad)
            }
            if sessions.isEmpty {
                Text("No saved sessions yet (sessions ≥ 60 s save to breathe_sessions.json).")
                    .font(Obs.mono(11))
                    .foregroundStyle(Obs.muted)
            } else {
                VStack(spacing: 10) {
                    ForEach(sessions) { rec in
                        HStack(alignment: .top, spacing: 10) {
                            VStack(alignment: .leading, spacing: 4) {
                                Text("\(rec.protocol_name) · \(BreathePacer.formatClock(rec.duration_s))")
                                    .font(Obs.mono(12, .medium))
                                    .foregroundStyle(Obs.ink)
                                Text(historyDetail(rec))
                                    .font(Obs.mono(11))
                                    .foregroundStyle(Obs.muted)
                            }
                            Spacer()
                            Button {
                                deleteSession(rec.id)
                            } label: {
                                Image(systemName: "trash")
                                    .font(.system(size: 13))
                                    .foregroundStyle(Obs.muted)
                            }
                            .buttonStyle(.plain)
                        }
                        .obsCard(padding: 12)
                    }
                }
            }
        }
    }

    // ── Helpers ──────────────────────────────────────────────────────────────

    private var heroBpmText: String {
        guard let b = live.latestBeat else { return "–" }
        return "\(Int((b.smoothedBpm ?? Double(b.bpm)).rounded()))"
    }

    private var rmssdText: String {
        guard let b = live.latestBeat else { return "–" }
        guard let r = b.rollingRmssdMs else { return "warming up" }
        return String(format: "%.0f ms", r)
    }

    private var rsaText: String {
        guard let b = live.latestBeat else { return "–" }
        guard let r = b.rsaAmplitudeBpm else { return "warming up" }
        return String(format: "%.1f bpm", r)
    }

    private var signalText: String {
        guard let b = live.latestBeat, b.totalBeats > 0 else { return "–" }
        return "\(b.cleanBeats)/\(b.totalBeats) clean"
    }

    private func miniStat(_ label: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label.uppercased()).font(Obs.mono(9, .medium)).foregroundStyle(Obs.muted)
            Text(value).font(Obs.mono(12, .medium)).foregroundStyle(Obs.ink).lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func chipButton(_ title: String, selected: Bool, disabled: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(Obs.mono(11, selected ? .medium : .regular))
                .padding(.horizontal, 12)
                .padding(.vertical, 7)
                .foregroundStyle(selected ? Obs.paper : Obs.ink2)
                .background(selected ? Obs.ink : Obs.paper, in: Capsule())
                .overlay(Capsule().strokeBorder(selected ? Obs.ink : Obs.rule, lineWidth: 1))
        }
        .buttonStyle(.plain)
        .disabled(disabled)
        .opacity(disabled && !selected ? 0.5 : 1)
    }

    private func startBreathe() {
        lastSessionBanner = nil
        pacingStartDate = Date()
        pacingStartedUnix = Int64(Date().timeIntervalSince1970)
        lastPhase = ""
        completedCycles = 0
        pacingActive = true
        ownedRingStream = false
        if useRingHr && !live.isStreaming {
            let maxS = selectedDurationMin > 0 ? selectedDurationMin * 60 : 3600
            live.start(maxSeconds: maxS)
            ownedRingStream = true
        }
    }

    private func finishBreathe() {
        guard pacingActive else { return }
        let elapsed = max(0, Date().timeIntervalSince(pacingStartDate))
        let proto = activeProtocol
        let finalCycles = max(completedCycles, BreathePacer.state(for: proto, elapsed: elapsed).cycles)
        let startedUnix = pacingStartedUnix
        let ringPaired = useRingHr
        let shouldStopStream = ownedRingStream
        pacingActive = false
        ownedRingStream = false

        if shouldStopStream { live.stop(reason: "breathe finished") }

        guard elapsed >= 60 else {
            lastSessionBanner = "\(proto.name) stopped after \(BreathePacer.formatClock(elapsed)). Sessions under 60 s are not saved."
            return
        }

        Task {
            // Brief wait so RingSession finishes teardown and publishes lastSummary.
            if shouldStopStream {
                for _ in 0..<20 where live.isStreaming {
                    try? await Task.sleep(nanoseconds: 100_000_000)
                }
            }
            let sumJson = ringPaired ? live.lastSummary?.summaryJson : nil
            let visualOnly = !ringPaired || sumJson == nil
            let result = await Task.detached { () -> Result<BreatheSessionRecord, Error> in
                do {
                    let rec = try BreathePacer.saveSession(
                        startedUnix: startedUnix,
                        protocolId: proto.id,
                        durationS: elapsed,
                        breathsCompleted: finalCycles,
                        visualOnly: visualOnly,
                        summaryJson: sumJson
                    )
                    return .success(rec)
                } catch {
                    return .failure(error)
                }
            }.value
            switch result {
            case .success(let rec):
                lastSessionBanner = "Saved \(rec.protocol_name) · \(BreathePacer.formatClock(rec.duration_s)) · \(rec.breaths_completed) breaths."
                refreshHistory()
            case .failure(let err):
                lastSessionBanner = "Could not save session: \(err.localizedDescription)"
            }
        }
    }

    private func stopAll(reason: String) {
        if pacingActive {
            pacingActive = false
            ownedRingStream = false
        }
        if live.isStreaming {
            live.stop(reason: reason)
        }
    }

    private func refreshHistory() {
        Task {
            let loaded = await Task.detached { BreathePacer.loadSessions() }.value
            sessions = loaded
        }
    }

    private func deleteSession(_ id: String) {
        Task {
            let res = await Task.detached { () -> Result<Bool, Error> in
                do { return .success(try BreathePacer.removeSession(id: id)) }
                catch { return .failure(error) }
            }.value
            switch res {
            case .success:
                historyError = nil
                refreshHistory()
            case .failure(let err):
                historyError = err.localizedDescription
            }
        }
    }

    private func historyDetail(_ rec: BreatheSessionRecord) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(rec.started_unix))
        let fmt = DateFormatter()
        fmt.dateFormat = "MMM d HH:mm"
        var parts = [fmt.string(from: date), "\(rec.breaths_completed) breaths"]
        if rec.visual_only || rec.summary == nil {
            parts.append("visual only")
        } else if let s = rec.summary {
            if let pre = s.pre_rmssd_ms, let post = s.post_rmssd_ms {
                let d = s.delta_rmssd_ms ?? (post - pre)
                parts.append(String(format: "RMSSD %.0f→%.0f ms (%+.1f)", pre, post, d))
            }
            if let avg = s.avg_bpm {
                parts.append(String(format: "avg %.0f bpm", avg))
            }
        }
        return parts.joined(separator: " · ")
    }
}
