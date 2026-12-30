package md.thomas.openoura.data

import md.thomas.openoura.ui.BreathePacer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class BreathePacerTest {
    @Test
    fun boxProtocolWalksAllPhasesAndWrapsCycles() {
        val box = BreathePacer.fallbackProtocols.first { it.id == "box_4" }
        assertEquals(16.0, box.cycleS, 1e-9)
        assertEquals("inhale", BreathePacer.state(box, 0.0).phase)
        assertEquals(0.5, BreathePacer.state(box, 2.0).fullness, 1e-9)
        assertEquals("hold_in", BreathePacer.state(box, 5.0).phase)
        assertEquals("exhale", BreathePacer.state(box, 9.0).phase)
        assertEquals("hold_out", BreathePacer.state(box, 13.0).phase)
        assertEquals(1, BreathePacer.state(box, 17.0).cycles)
    }

    @Test
    fun physiologicalSighSplitsInhaleAtEightyPercentForTopUp() {
        val sigh = BreathePacer.fallbackProtocols.first { it.id == "phys_sigh" }
        val startTop = BreathePacer.state(sigh, 2.0)
        assertEquals("top_up", startTop.phase)
        assertEquals(0.8, startTop.fullness, 1e-9)

        val midTop = BreathePacer.state(sigh, 2.5)
        assertEquals("top_up", midTop.phase)
        assertTrue("expected top-up fullness in (0.8, 1.0), got ${midTop.fullness}", midTop.fullness in 0.8001..0.9999)
        assertEquals("exhale", BreathePacer.state(sigh, 3.5).phase)
    }
}
