package io.github.geoffsee.specai

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import uniffi.spec_ai_sdk.SessionConfig
import java.nio.file.Files

class SpecAiSdkTest {
    @Test
    fun mockSessionReturnsCannedResponseAndCloses() {
        NativeLoader.ensureLoaded()
        val root = Files.createTempDirectory("spec-ai-sdk")
        val project = root.resolve("project")
        Files.createDirectories(project)
        val catalog = root.resolve("catalog.db")
        val config = root.resolve("spec-ai.config.toml")
        Files.writeString(
            config,
            """
            [model]
            provider = "mock"

            [database]
            path = "$catalog"

            [skills]
            enabled = false

            [audio]
            speak_responses = false
            provider = "mock"
            """.trimIndent(),
        )

        val session = SpecAiSdk.openSession(
            SessionConfig(
                configPath = config.toString(),
                projectDir = project.toString(),
            ),
        )
        try {
            val result = session.prompt("hello")
            assertEquals("This is a mock response from the test provider.", result.response)
            assertTrue(result.runId.isNotEmpty(), "expected a run id")
        } finally {
            session.close()
            session.close()
        }
    }
}
