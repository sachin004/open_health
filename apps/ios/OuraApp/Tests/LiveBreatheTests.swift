import XCTest
@testable import OuraApp

final class LiveBreatheTests: XCTestCase {
    func testPacerWalksThroughBoxAndSighPhases() {
        let box = BreathePacer.fallbackProtocols.first { $0.id == "box_4" }!
        XCTAssertEqual(box.cycleS, 16.0, accuracy: 1e-9)
        XCTAssertEqual(BreathePacer.state(for: box, elapsed: 0).phase, "inhale")
        XCTAssertEqual(BreathePacer.state(for: box, elapsed: 2).fullness, 0.5, accuracy: 1e-9)
        XCTAssertEqual(BreathePacer.state(for: box, elapsed: 5).phase, "hold_in")
        XCTAssertEqual(BreathePacer.state(for: box, elapsed: 9).phase, "exhale")
        XCTAssertEqual(BreathePacer.state(for: box, elapsed: 13).phase, "hold_out")
        XCTAssertEqual(BreathePacer.state(for: box, elapsed: 17).cycles, 1)

        let sigh = BreathePacer.fallbackProtocols.first { $0.id == "phys_sigh" }!
        let atTop = BreathePacer.state(for: sigh, elapsed: 2.0)
        XCTAssertEqual(atTop.phase, "top_up")
        XCTAssertEqual(atTop.fullness, 0.8, accuracy: 1e-9)
        let midTop = BreathePacer.state(for: sigh, elapsed: 2.5)
        XCTAssertEqual(midTop.phase, "top_up")
        XCTAssertGreaterThan(midTop.fullness, 0.8)
        XCTAssertLessThan(midTop.fullness, 1.0)
    }

    func testFfiCatalogAndSessionSidecarRoundTrip() throws {
        let catalog = BreathePacer.loadCatalog()
        XCTAssertEqual(catalog.protocols.count, 5)

        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("oh-breathe-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let dbPath = dir.appendingPathComponent("oura.db").path
        XCTAssertThrowsError(
            try BreathePacer.saveSession(
                dbPath: dbPath,
                startedUnix: 1_700_000_000,
                protocolId: "box_4",
                durationS: 30,
                breathsCompleted: 2,
                visualOnly: true,
                summaryJson: nil
            )
        )

        let saved = try BreathePacer.saveSession(
            dbPath: dbPath,
            startedUnix: 1_700_000_000,
            protocolId: "coherence",
            durationS: 300,
            breathsCompleted: 27,
            visualOnly: true,
            summaryJson: nil
        )
        XCTAssertEqual(saved.protocol_name, "Resonance 5.5")
        XCTAssertFalse(FileManager.default.fileExists(atPath: dbPath))
        XCTAssertEqual(BreathePacer.loadSessions(dbPath: dbPath).count, 1)
        XCTAssertTrue(try BreathePacer.removeSession(dbPath: dbPath, id: saved.id))
        XCTAssertTrue(BreathePacer.loadSessions(dbPath: dbPath).isEmpty)
    }
}
