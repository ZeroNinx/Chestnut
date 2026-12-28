package org.lighttouch.android

import org.junit.Assert.*
import org.junit.Test

class FirmwareSupportTest {
    private fun firmware(id: String, status: String = "experimental", version: String = "") = id.split('-').let { (board, build) ->
        CatalogFirmware(id, board, "", version, build, "", "", "", 0L, emptyList(), status)
    }

    @Test fun iPhone5JailbreakAvailabilityFollowsTheBuild() {
        assertNull(firmware("n42ap-10B350", version = "6.1.4").jailbreakUnavailable)
        assertNull(firmware("n42ap-11D257", version = "7.1.2").jailbreakUnavailable)
        assertTrue(firmware("n42ap-12H143", version = "8.4").jailbreakUnavailable.orEmpty().contains("8.4"))
        assertTrue(firmware("n42ap-14G61", version = "10.3.4").jailbreakUnavailable.orEmpty().contains("10.3.4"))
    }

    @Test fun labelsFollowTheCompatibilityRuns() {
        for (id in listOf("n72ap-7E18", "n81ap-10B500", "n88ap-9B206", "n90ap-8L1", "n90ap-10B329", "k48ap-9B206")) {
            assertEquals(id, Support.TESTED, firmware(id).support)
        }
        assertEquals(Support.EXPERIMENTAL, firmware("n90ap-11D257").support)
        assertEquals(Support.UNTESTED, firmware("n90ap-10A403", status = "untested").support)
        // The iPod touch 1G and original iPhone follow the catalog like every other board.
        assertEquals(Support.EXPERIMENTAL, firmware("n45ap-4B1").support)
        assertEquals(Support.UNTESTED, firmware("m68ap-1C25", status = "untested").support)
        assertFalse(Support.EXPERIMENTAL.tested)
    }

    @Test fun iPhone5DescriptionCoversEveryVersionRegardlessOfListOrder() {
        val versions = mapOf("10B350" to "6.1.4", "11D257" to "7.1.2", "12H143" to "8.4", "14G61" to "10.3.4")
        for (build in versions.keys) {
            val entry = firmware("n42ap-$build")
            assertEquals(Support.EXPERIMENTAL, entry.support)
            assertTrue(versions.values.all { it in entry.supportDetail })
        }
    }
}
