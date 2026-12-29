package dev.fairlycertain.spool

import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.util.Log
import java.net.HttpURLConnection
import java.net.InetSocketAddress
import java.net.Socket
import java.net.URL
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Coordinates Termux `RUN_COMMAND` invocations with explicit `PendingIntent` callbacks, live
 * capability probing, silent server launch, and the resumable 6-step Termux bootstrapper.
 */
internal object TermuxBootstrapManager {
    private const val TAG = "TermuxBootstrap"

    const val LOCAL_SPOOL_PORT = 7780
    private const val LOCAL_HEALTH_URL = "http://127.0.0.1:$LOCAL_SPOOL_PORT/v1/health"

    private const val EXTRA_COMMAND_PATH = "com.termux.RUN_COMMAND_PATH"
    private const val EXTRA_ARGUMENTS = "com.termux.RUN_COMMAND_ARGUMENTS"
    private const val EXTRA_WORKDIR = "com.termux.RUN_COMMAND_WORKDIR"
    private const val EXTRA_BACKGROUND = "com.termux.RUN_COMMAND_BACKGROUND"
    private const val EXTRA_PENDING_INTENT = "com.termux.RUN_COMMAND_PENDING_INTENT"
    private const val EXTRA_COMMAND_LABEL = "com.termux.RUN_COMMAND_COMMAND_LABEL"

    private const val TERMUX_BASH_PATH = "/data/data/com.termux/files/usr/bin/bash"
    private const val TERMUX_HOME = "/data/data/com.termux/files/home"

    private const val KIND_PROBE = "probe"
    private const val KIND_STEP = "step"
    private const val KIND_START = "start"

    private const val PROBE_TIMEOUT_MS = 8_000L
    private const val PREFLIGHT_TIMEOUT_MS = 30_000L
    private const val UPGRADE_TIMEOUT_MS = 300_000L
    private const val MEDIA_TOOLS_TIMEOUT_MS = 300_000L
    private const val YT_DLP_TIMEOUT_MS = 180_000L
    private const val SPOOL_BINARY_TIMEOUT_MS = 60_000L
    private const val START_SERVER_HEALTH_WAIT_MS = 10_000L

    private const val PATH_PREFIX =
        "export PATH=\"/data/data/com.termux/files/usr/bin:\$HOME/.local/share/spool/bin:\$HOME/.local/bin:\$PATH\""

    private const val LOCK_GUARD =
        "exec 9>\"\$HOME/.spool-setup.lock\"; " +
            "if command -v flock >/dev/null 2>&1; then " +
            "flock -n 9 || { echo \"Another Spool setup step is already running.\" >&2; exit 75; }; " +
            "fi"

    // Keep `spool serve` attached to TermuxService's background task (`exec`, never `nohup &`)
    // so Android 15/16 keeps Termux's foreground service and outbound networking active and
    // stops `spool serve` cleanly when Termux exits. Close setup lock fd 9 if inherited.
    // Rust `spool serve` owns TermuxWakeLock exclusively so idle servers never leak wake locks.
    private const val START_SERVER_SCRIPT =
        "$PATH_PREFIX; " +
            "command -v spool >/dev/null 2>&1 || { echo \"spool binary not found in Termux.\" >&2; exit 127; }; " +
            "pgrep -x spool >/dev/null 2>&1 && exit 0; " +
            "exec 9>&-; " +
            "exec spool serve --bind 127.0.0.1:$LOCAL_SPOOL_PORT >> \"\$HOME/.spool-serve.log\" 2>&1 </dev/null"

    private const val PROBE_SCRIPT =
        "$PATH_PREFIX; " +
            "check_tool() { " +
            "local key=\"\$1\" bin=\"\$2\" arg=\"\$3\"; " +
            "if ! command -v \"\$bin\" >/dev/null 2>&1; then echo \"\${key}=MISSING\"; return 0; fi; " +
            "local out ver; " +
            "if out=\"\$(\"\$bin\" \"\$arg\" 2>&1)\"; then " +
            "ver=\"\$(printf '%s\\n' \"\$out\" | head -n 1)\"; " +
            "echo \"\${key}=OK\"; " +
            "if [ \"\$key\" = \"SPOOL\" ]; then echo \"SPOOL_VER=\${ver}\"; fi; " +
            "else echo \"\${key}=BROKEN\"; fi; " +
            "}; " +
            "check_tool SPOOL spool --version; " +
            "check_tool PYTHON python --version; " +
            "check_tool FFMPEG ffmpeg -version; " +
            "check_tool DENO deno --version; " +
            "check_tool YT_DLP yt-dlp --version"

    private const val PREFLIGHT_SCRIPT =
        "$PATH_PREFIX; $LOCK_GUARD; " +
            "AVAIL_KB=\"\$(df -Pk \"\$HOME\" | awk 'NR==2 {print \$4}')\"; " +
            "if [ -n \"\$AVAIL_KB\" ] && [ \"\$AVAIL_KB\" -lt 204800 ] 2>/dev/null; then " +
            "AVAIL_MB=\$((AVAIL_KB / 1024)); " +
            "echo \"Need at least 200 MB free in Termux storage (found \${AVAIL_MB} MB).\" >&2; exit 1; " +
            "fi; " +
            "export DEBIAN_FRONTEND=noninteractive; " +
            "if command -v timeout >/dev/null 2>&1; then " +
            "timeout 10 dpkg --configure -a || true; " +
            "else " +
            "dpkg --configure -a || true; " +
            "fi; " +
            "if command -v apt-get >/dev/null 2>&1; then " +
            "apt-get -o DPkg::Lock::Timeout=10 check >/dev/null; " +
            "fi"

    private const val UPGRADE_SCRIPT =
        "$PATH_PREFIX; $LOCK_GUARD; " +
            "export DEBIAN_FRONTEND=noninteractive; " +
            "pkg update -y && " +
            "pkg upgrade -y -o DPkg::Lock::Timeout=15 -o Dpkg::Options::=\"--force-confdef\" -o Dpkg::Options::=\"--force-confold\""

    private const val MEDIA_TOOLS_SCRIPT =
        "$PATH_PREFIX; $LOCK_GUARD; " +
            "export DEBIAN_FRONTEND=noninteractive; " +
            "pkg install -y -o DPkg::Lock::Timeout=15 -o Dpkg::Options::=\"--force-confdef\" -o Dpkg::Options::=\"--force-confold\" python ffmpeg deno curl && " +
            "python --version && ffmpeg -version && deno --version"

    private const val YT_DLP_SCRIPT =
        "$PATH_PREFIX; $LOCK_GUARD; " +
            "DEST_DIR=\"\$HOME/.local/share/spool/bin\"; " +
            "DEST=\"\$DEST_DIR/yt-dlp\"; " +
            "TMP=\"\$DEST_DIR/.yt-dlp.new\"; " +
            "mkdir -p \"\$DEST_DIR\"; " +
            "rm -f \"\$TMP\"; " +
            "if curl -fsSL --connect-timeout 15 --max-time 120 " +
            "\"https://github.com/yt-dlp/yt-dlp-nightly-builds/releases/latest/download/yt-dlp\" -o \"\$TMP\" && " +
            "chmod +x \"\$TMP\" && mv -f \"\$TMP\" \"\$DEST\" && \"\$DEST\" --version; then " +
            "exit 0; " +
            "fi; " +
            "rm -f \"\$TMP\"; " +
            "echo \"Zipapp download failed, falling back to pip yt-dlp yt-dlp-ejs...\" >&2; " +
            "pip install -U yt-dlp yt-dlp-ejs && yt-dlp --version"

    private val SAFE_HEX_REGEX = Regex("^[0-9a-f]{64}$")

    private val nextRequestId = AtomicInteger(1000)
    private val probeRunning = AtomicBoolean(false)
    private val bootstrapRunning = AtomicBoolean(false)

    private class PendingCall(
        val kind: String,
        val stepWire: String?,
        val latch: CountDownLatch = CountDownLatch(1),
        @Volatile var result: TermuxCommandResult? = null,
    )

    private val pendingCalls = ConcurrentHashMap<Int, PendingCall>()

    fun isLocalSpoolListening(): Boolean {
        return try {
            Socket().use { socket ->
                socket.connect(InetSocketAddress("127.0.0.1", LOCAL_SPOOL_PORT), 250)
            }
            true
        } catch (_: Exception) {
            false
        }
    }

    fun isLocalSpoolHealthy(): Boolean {
        var conn: HttpURLConnection? = null
        return try {
            conn = (URL(LOCAL_HEALTH_URL).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                connectTimeout = 750
                readTimeout = 750
                useCaches = false
                instanceFollowRedirects = false
            }
            val code = conn.responseCode
            code in 200..299
        } catch (_: Exception) {
            false
        } finally {
            conn?.disconnect()
        }
    }

    fun refreshLocalPortStatusAsync(context: Context) {
        val appContext = context.applicationContext
        Thread({
            val listening = isLocalSpoolListening()
            TermuxHostStatusStore.update(appContext) { prev ->
                prev.copy(localPortListening = listening)
            }
        }, "spool-port-check").start()
    }

    /**
     * Dispatches a live Termux capability probe.
     *
     * When [autoStartIfReady] is `true`, silently launches `spool serve` if the probe reports
     * `external_apps_status == enabled`, `spool == ok`, and port 7780 is not yet listening.
     */
    fun runProbe(context: Context, autoStartIfReady: Boolean = false) {
        val appContext = context.applicationContext
        val facts = TermuxHostStatusStore.refreshHostFacts(appContext)
        if (!facts.termuxInstalled || !facts.termuxHasRunCommand || !facts.termuxPermissionGranted) {
            return
        }
        if (!probeRunning.compareAndSet(false, true)) {
            return
        }

        TermuxHostStatusStore.update(appContext) { prev ->
            prev.copy(externalAppsStatus = ExternalAppsStatus.PROBING)
        }

        Thread({
            try {
                val listening = isLocalSpoolListening()
                TermuxHostStatusStore.update(appContext) { prev ->
                    prev.copy(localPortListening = listening)
                }

                val requestId = nextRequestId.getAndIncrement()
                val pending = PendingCall(kind = KIND_PROBE, stepWire = null)
                pendingCalls[requestId] = pending

                try {
                    dispatchTermuxCommand(
                        context = appContext,
                        requestId = requestId,
                        kind = KIND_PROBE,
                        stepWire = null,
                        label = "Spool probe",
                        script = PROBE_SCRIPT,
                    )
                } catch (err: SecurityException) {
                    pendingCalls.remove(requestId)
                    Log.w(TAG, "Probe rejected by Termux: ${err.message}")
                    TermuxHostStatusStore.update(appContext) { prev ->
                        prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
                    }
                    return@Thread
                } catch (err: Exception) {
                    pendingCalls.remove(requestId)
                    Log.w(TAG, "Probe dispatch failed: ${err.message}")
                    TermuxHostStatusStore.update(appContext) { prev ->
                        prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
                    }
                    return@Thread
                }

                val completed = try {
                    pending.latch.await(PROBE_TIMEOUT_MS, TimeUnit.MILLISECONDS)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                    false
                } finally {
                    pendingCalls.remove(requestId)
                }

                if (!completed || pending.result == null) {
                    TermuxHostStatusStore.update(appContext) { prev ->
                        prev.copy(externalAppsStatus = ExternalAppsStatus.TIMEOUT)
                    }
                    return@Thread
                }

                val result = pending.result!!
                val combinedErr = (result.errmsg + " " + result.stderr).lowercase(Locale.ROOT)
                if (result.err != 0 && combinedErr.contains("allow-external-apps")) {
                    TermuxHostStatusStore.update(appContext) { prev ->
                        prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
                    }
                    return@Thread
                }
                if (result.err != 0 && !result.stdout.contains("SPOOL=")) {
                    TermuxHostStatusStore.update(appContext) { prev ->
                        prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
                    }
                    return@Thread
                }

                val tools = parseProbeOutput(result.stdout)
                val updated = TermuxHostStatusStore.update(appContext) { prev ->
                    prev.copy(
                        externalAppsStatus = ExternalAppsStatus.ENABLED,
                        probeTools = tools,
                    )
                }

                if (autoStartIfReady &&
                    updated.externalAppsStatus == ExternalAppsStatus.ENABLED &&
                    updated.probeTools.spool == ProbeToolStatus.OK &&
                    !updated.localPortListening &&
                    !bootstrapRunning.get()
                ) {
                    dispatchStartServer(appContext, userInitiated = false)
                }
            } finally {
                probeRunning.set(false)
            }
        }, "spool-termux-probe").start()
    }

    /**
     * Dispatches `exec spool serve` as a Termux foreground-backed background task.
     */
    fun dispatchStartServer(context: Context, userInitiated: Boolean): Boolean {
        val appContext = context.applicationContext
        val requestId = nextRequestId.getAndIncrement()
        return try {
            dispatchTermuxCommand(
                context = appContext,
                requestId = requestId,
                kind = KIND_START,
                stepWire = BootstrapStep.START_SERVER.wire,
                label = "Spool server",
                script = START_SERVER_SCRIPT,
            )
            true
        } catch (err: SecurityException) {
            Log.w(TAG, "Termux RUN_COMMAND rejected: ${err.message}")
            TermuxHostStatusStore.update(appContext) { prev ->
                prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
            }
            if (userInitiated) {
                Log.w(TAG, "allow-external-apps=true may not be enabled in Termux")
            }
            false
        } catch (err: Exception) {
            Log.w(TAG, "Failed to invoke Termux RUN_COMMAND: ${err.message}")
            false
        }
    }

    /**
     * Starts or resumes the 6-step resumable Termux bootstrapper.
     *
     * Serialised with [bootstrapRunning] in Kotlin and `~/.spool-setup.lock` (`flock -n`) in
     * Termux bash so double-taps can never collide.
     */
    fun startOrResume(context: Context, requestedStepWire: String? = null): Boolean {
        val appContext = context.applicationContext
        val facts = TermuxHostStatusStore.refreshHostFacts(appContext)
        if (!facts.termuxInstalled || !facts.termuxHasRunCommand || !facts.termuxPermissionGranted) {
            return false
        }
        if (!bootstrapRunning.compareAndSet(false, true)) {
            return false
        }

        val requestedStep = BootstrapStep.fromWire(requestedStepWire)
        val prevBootstrap = TermuxHostStatusStore.snapshot().bootstrap
        val startStep = resolveStartStep(prevBootstrap, requestedStep)
        val startIndex = BootstrapStep.RUN_ORDER.indexOf(startStep).coerceAtLeast(0)
        val initialCompleted = prevBootstrap.completedSteps
            .filter { step ->
                val idx = BootstrapStep.RUN_ORDER.indexOf(step)
                idx in 0 until startIndex
            }
            .distinct()

        Thread({
            var completed = ArrayList(initialCompleted)
            try {
                for (index in startIndex until BootstrapStep.RUN_ORDER.size) {
                    val step = BootstrapStep.RUN_ORDER[index]
                    TermuxHostStatusStore.update(appContext) { prev ->
                        prev.copy(
                            bootstrap = BootstrapSnapshot(
                                running = true,
                                currentStep = step,
                                completedSteps = completed.toList(),
                                failedStep = null,
                                lastError = null,
                            ),
                        )
                    }

                    val error = executeStep(appContext, step)
                    if (error != null) {
                        TermuxHostStatusStore.update(appContext) { prev ->
                            prev.copy(
                                bootstrap = BootstrapSnapshot(
                                    running = false,
                                    currentStep = BootstrapStep.FAILED,
                                    completedSteps = completed.toList(),
                                    failedStep = step,
                                    lastError = error,
                                ),
                            )
                        }
                        return@Thread
                    }

                    if (!completed.contains(step)) {
                        completed.add(step)
                        completed = ArrayList(
                            BootstrapStep.RUN_ORDER.filter { completed.contains(it) },
                        )
                    }
                    TermuxHostStatusStore.update(appContext) { prev ->
                        prev.copy(
                            localPortListening = if (step == BootstrapStep.START_SERVER) {
                                true
                            } else {
                                prev.localPortListening
                            },
                            bootstrap = BootstrapSnapshot(
                                running = index < BootstrapStep.RUN_ORDER.lastIndex,
                                currentStep = if (index < BootstrapStep.RUN_ORDER.lastIndex) {
                                    step
                                } else {
                                    BootstrapStep.DONE
                                },
                                completedSteps = completed.toList(),
                                failedStep = null,
                                lastError = null,
                            ),
                        )
                    }
                }
            } catch (err: Exception) {
                val failedAt = TermuxHostStatusStore.snapshot().bootstrap.currentStep
                    .takeIf { it in BootstrapStep.RUN_ORDER }
                    ?: startStep
                TermuxHostStatusStore.update(appContext) { prev ->
                    prev.copy(
                        bootstrap = BootstrapSnapshot(
                            running = false,
                            currentStep = BootstrapStep.FAILED,
                            completedSteps = completed.toList(),
                            failedStep = failedAt,
                            lastError = err.message ?: err.javaClass.simpleName,
                        ),
                    )
                }
            } finally {
                bootstrapRunning.set(false)
            }
        }, "spool-termux-bootstrap").start()
        return true
    }

    fun onCommandResult(context: Context, result: TermuxCommandResult) {
        val pending = pendingCalls[result.requestId]
        if (pending != null) {
            if (pending.kind != result.kind || pending.stepWire != result.stepWire) {
                Log.w(
                    TAG,
                    "Ignoring mismatched Termux callback for requestId=${result.requestId}: " +
                        "expected (${pending.kind}, ${pending.stepWire}), got (${result.kind}, ${result.stepWire})",
                )
                return
            }
            pending.result = result
            pending.latch.countDown()
            return
        }
        // Unpaired start-server failure callback (e.g. exit 127 or Termux error).
        if (result.kind == KIND_START &&
            result.stepWire == BootstrapStep.START_SERVER.wire &&
            (result.err != 0 || (result.exitCode != null && result.exitCode != 0))
        ) {
            val combinedErr = (result.errmsg + " " + result.stderr).lowercase(Locale.ROOT)
            if (combinedErr.contains("allow-external-apps")) {
                TermuxHostStatusStore.update(context) { prev ->
                    prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
                }
            }
        }
    }

    private fun resolveStartStep(
        prev: BootstrapSnapshot,
        requested: BootstrapStep?,
    ): BootstrapStep {
        if (requested != null) return requested
        val failed = prev.failedStep
        if (failed != null && failed in BootstrapStep.RUN_ORDER) {
            return failed
        }
        for (step in BootstrapStep.RUN_ORDER) {
            if (!prev.completedSteps.contains(step)) {
                return step
            }
        }
        return BootstrapStep.START_SERVER
    }

    /**
     * Executes a single bootstrap step. Returns `null` on success or a concise error message.
     */
    private fun executeStep(context: Context, step: BootstrapStep): String? {
        return when (step) {
            BootstrapStep.PREFLIGHT -> runCommandStep(
                context = context,
                step = step,
                label = "Spool preflight",
                script = PREFLIGHT_SCRIPT,
                timeoutMs = PREFLIGHT_TIMEOUT_MS,
            )
            BootstrapStep.UPGRADE -> runCommandStep(
                context = context,
                step = step,
                label = "Spool Termux upgrade",
                script = UPGRADE_SCRIPT,
                timeoutMs = UPGRADE_TIMEOUT_MS,
            )
            BootstrapStep.MEDIA_TOOLS -> runCommandStep(
                context = context,
                step = step,
                label = "Spool media tools",
                script = MEDIA_TOOLS_SCRIPT,
                timeoutMs = MEDIA_TOOLS_TIMEOUT_MS,
            )
            BootstrapStep.YT_DLP -> runCommandStep(
                context = context,
                step = step,
                label = "Spool yt-dlp",
                script = YT_DLP_SCRIPT,
                timeoutMs = YT_DLP_TIMEOUT_MS,
            )
            BootstrapStep.SPOOL_BINARY -> executeSpoolBinaryStep(context)
            BootstrapStep.START_SERVER -> executeStartServerStep(context)
            else -> null
        }
    }

    private fun executeSpoolBinaryStep(context: Context): String? {
        val bundled = TermuxHostStatusStore.readBundledSpoolCliInfo(context)
        TermuxHostStatusStore.update(context) { prev ->
            prev.copy(
                bundledSpoolCliAvailable = bundled.available,
                bundledSpoolCliSha256 = bundled.sha256,
            )
        }
        if (!bundled.available || bundled.sha256 == null) {
            val checkScript =
                "$PATH_PREFIX; " +
                    "if command -v spool >/dev/null 2>&1 && spool --version; then exit 0; fi; " +
                    "echo \"No bundled spool CLI asset in this APK and spool is not installed in Termux.\" >&2; exit 127"
            return runCommandStep(
                context = context,
                step = BootstrapStep.SPOOL_BINARY,
                label = "Spool CLI check",
                script = checkScript,
                timeoutMs = SPOOL_BINARY_TIMEOUT_MS,
            )
        }

        val expectedSha = bundled.sha256.lowercase(Locale.ROOT)
        if (!SAFE_HEX_REGEX.matches(expectedSha)) {
            return "Bundled spool CLI SHA-256 digest is invalid."
        }

        val server = try {
            SpoolAssetLoopbackServer(context, TermuxHostStatusStore.ASSET_SPOOL_BIN)
        } catch (err: Exception) {
            return "Could not start local asset server: ${err.message ?: err.javaClass.simpleName}"
        }
        server.use { loopback ->
            val token = loopback.token
            if (!SAFE_HEX_REGEX.matches(token)) {
                return "Generated loopback bearer token is invalid."
            }
            val script =
                "$PATH_PREFIX; $LOCK_GUARD; " +
                    "PREFIX=\"\${PREFIX:-/data/data/com.termux/files/usr}\"; " +
                    "mkdir -p \"\$PREFIX/bin\"; " +
                    "TMP=\"\$PREFIX/bin/.spool.new\"; " +
                    "DST=\"\$PREFIX/bin/spool\"; " +
                    "rm -f \"\$TMP\"; " +
                    "curl -fsSL --connect-timeout 5 --max-time 40 " +
                    "-H \"Authorization: Bearer $token\" \"${loopback.url}\" -o \"\$TMP\"; " +
                    "ACTUAL=\"\$(sha256sum \"\$TMP\" | awk '{print tolower(\$1)}')\"; " +
                    "if [ \"\$ACTUAL\" != \"$expectedSha\" ]; then " +
                    "rm -f \"\$TMP\"; " +
                    "echo \"SHA-256 mismatch: expected $expectedSha, got \$ACTUAL\" >&2; exit 1; " +
                    "fi; " +
                    "chmod +x \"\$TMP\" && mv -f \"\$TMP\" \"\$DST\" && \"\$DST\" --version"
            return runCommandStep(
                context = context,
                step = BootstrapStep.SPOOL_BINARY,
                label = "Spool CLI install",
                script = script,
                timeoutMs = SPOOL_BINARY_TIMEOUT_MS,
            )
        }
    }

    private fun executeStartServerStep(context: Context): String? {
        if (isLocalSpoolHealthy()) {
            return null
        }
        val requestId = nextRequestId.getAndIncrement()
        val pending = PendingCall(kind = KIND_START, stepWire = BootstrapStep.START_SERVER.wire)
        pendingCalls[requestId] = pending

        try {
            dispatchTermuxCommand(
                context = context,
                requestId = requestId,
                kind = KIND_START,
                stepWire = BootstrapStep.START_SERVER.wire,
                label = "Spool server",
                script = START_SERVER_SCRIPT,
            )
        } catch (err: SecurityException) {
            pendingCalls.remove(requestId)
            TermuxHostStatusStore.update(context) { prev ->
                prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
            }
            return "Termux rejected RUN_COMMAND. Ensure allow-external-apps=true is enabled."
        } catch (err: Exception) {
            pendingCalls.remove(requestId)
            return "Could not launch spool serve: ${err.message ?: err.javaClass.simpleName}"
        }

        val deadlineMs = System.currentTimeMillis() + START_SERVER_HEALTH_WAIT_MS
        try {
            while (System.currentTimeMillis() < deadlineMs) {
                if (isLocalSpoolHealthy()) {
                    return null
                }
                val early = pending.result
                if (early != null && (early.err != 0 || (early.exitCode != null && early.exitCode != 0))) {
                    val combinedErr = (early.errmsg + " " + early.stderr).lowercase(Locale.ROOT)
                    if (combinedErr.contains("allow-external-apps")) {
                        TermuxHostStatusStore.update(context) { prev ->
                            prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
                        }
                    }
                    return early.conciseError()
                }
                try {
                    Thread.sleep(250L)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                    return "Interrupted while waiting for local Spool server."
                }
            }
            if (isLocalSpoolHealthy()) {
                return null
            }
            return "Local Spool server did not answer /v1/health on 127.0.0.1:$LOCAL_SPOOL_PORT within 10s."
        } finally {
            pendingCalls.remove(requestId)
        }
    }

    private fun runCommandStep(
        context: Context,
        step: BootstrapStep,
        label: String,
        script: String,
        timeoutMs: Long,
    ): String? {
        val requestId = nextRequestId.getAndIncrement()
        val pending = PendingCall(kind = KIND_STEP, stepWire = step.wire)
        pendingCalls[requestId] = pending

        try {
            dispatchTermuxCommand(
                context = context,
                requestId = requestId,
                kind = KIND_STEP,
                stepWire = step.wire,
                label = label,
                script = script,
            )
        } catch (err: SecurityException) {
            pendingCalls.remove(requestId)
            TermuxHostStatusStore.update(context) { prev ->
                prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
            }
            return "Termux rejected RUN_COMMAND. Ensure allow-external-apps=true is enabled."
        } catch (err: Exception) {
            pendingCalls.remove(requestId)
            return "Could not run ${step.wire}: ${err.message ?: err.javaClass.simpleName}"
        }

        val completed = try {
            pending.latch.await(timeoutMs, TimeUnit.MILLISECONDS)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            return "Interrupted during ${step.wire}."
        } finally {
            pendingCalls.remove(requestId)
        }

        if (!completed || pending.result == null) {
            TermuxHostStatusStore.update(context) { prev ->
                prev.copy(externalAppsStatus = ExternalAppsStatus.TIMEOUT)
            }
            return "Timed out waiting for Termux during ${step.wire} (${timeoutMs / 1000}s)."
        }

        val result = pending.result!!
        val combinedErr = (result.errmsg + " " + result.stderr).lowercase(Locale.ROOT)
        if (result.err != 0 && combinedErr.contains("allow-external-apps")) {
            TermuxHostStatusStore.update(context) { prev ->
                prev.copy(externalAppsStatus = ExternalAppsStatus.BLOCKED)
            }
            return result.conciseError()
        }
        TermuxHostStatusStore.update(context) { prev ->
            if (prev.externalAppsStatus == ExternalAppsStatus.UNKNOWN ||
                prev.externalAppsStatus == ExternalAppsStatus.TIMEOUT ||
                prev.externalAppsStatus == ExternalAppsStatus.PROBING
            ) {
                prev.copy(externalAppsStatus = ExternalAppsStatus.ENABLED)
            } else {
                prev
            }
        }
        if (result.err != 0) {
            return result.conciseError()
        }
        if (result.exitCode != null && result.exitCode != 0) {
            return result.conciseError()
        }
        return null
    }

    private fun dispatchTermuxCommand(
        context: Context,
        requestId: Int,
        kind: String,
        stepWire: String?,
        label: String,
        script: String,
    ) {
        val stepSegment = stepWire?.takeIf { it.isNotBlank() } ?: TermuxResultReceiver.CALLBACK_STEP_NONE
        val callbackUri = Uri.parse(
            "${TermuxResultReceiver.CALLBACK_URI_SCHEME}://${TermuxResultReceiver.CALLBACK_URI_HOST}/" +
                "${TermuxResultReceiver.processToken}/$requestId/${Uri.encode(kind)}/${Uri.encode(stepSegment)}",
        )
        val callbackIntent = Intent(context, TermuxResultReceiver::class.java).apply {
            action = TermuxResultReceiver.ACTION_TERMUX_RESULT
            data = callbackUri
            putExtra(TermuxResultReceiver.EXTRA_CALLBACK_TOKEN, TermuxResultReceiver.processToken)
            putExtra(TermuxResultReceiver.EXTRA_CALLBACK_REQUEST_ID, requestId)
            putExtra(TermuxResultReceiver.EXTRA_CALLBACK_KIND, kind)
            if (stepWire != null) {
                putExtra(TermuxResultReceiver.EXTRA_CALLBACK_STEP, stepWire)
            }
        }
        // Android 14+ (API 34+) allows FLAG_MUTABLE when the Intent has an explicit component,
        // which is required so Termux's fillInIntent ("result" Bundle) is preserved.
        // FLAG_ONE_SHOT plus the unique callback URI ensures Android never coalesces callbacks.
        val pendingFlags = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            PendingIntent.FLAG_ONE_SHOT or PendingIntent.FLAG_MUTABLE
        } else {
            PendingIntent.FLAG_ONE_SHOT
        }
        val pendingIntent = PendingIntent.getBroadcast(
            context,
            requestId,
            callbackIntent,
            pendingFlags,
        )

        val intent = Intent(TermuxHostStatusStore.TERMUX_RUN_ACTION).apply {
            component = ComponentName(
                TermuxHostStatusStore.TERMUX_PACKAGE,
                TermuxHostStatusStore.TERMUX_RUN_SERVICE,
            )
            putExtra(EXTRA_COMMAND_PATH, TERMUX_BASH_PATH)
            putExtra(EXTRA_ARGUMENTS, arrayOf("-lc", script))
            putExtra(EXTRA_WORKDIR, TERMUX_HOME)
            putExtra(EXTRA_BACKGROUND, true)
            putExtra(EXTRA_COMMAND_LABEL, label)
            putExtra(EXTRA_PENDING_INTENT, pendingIntent)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            context.startForegroundService(intent)
        } else {
            context.startService(intent)
        }
    }

    internal fun parseProbeOutput(stdout: String): ProbeToolsSnapshot {
        var spool = ProbeToolStatus.UNKNOWN
        var spoolVersion: String? = null
        var python = ProbeToolStatus.UNKNOWN
        var ffmpeg = ProbeToolStatus.UNKNOWN
        var deno = ProbeToolStatus.UNKNOWN
        var ytDlp = ProbeToolStatus.UNKNOWN

        for (rawLine in stdout.lineSequence()) {
            val line = rawLine.trim()
            val eq = line.indexOf('=')
            if (eq <= 0) continue
            val key = line.substring(0, eq).trim()
            val value = line.substring(eq + 1).trim()
            when (key) {
                "SPOOL" -> spool = parseToolStatus(value)
                "SPOOL_VER" -> spoolVersion = value.takeIf { it.isNotEmpty() }?.take(120)
                "PYTHON" -> python = parseToolStatus(value)
                "FFMPEG" -> ffmpeg = parseToolStatus(value)
                "DENO" -> deno = parseToolStatus(value)
                "YT_DLP" -> ytDlp = parseToolStatus(value)
            }
        }

        return ProbeToolsSnapshot(
            spool = spool,
            spoolVersion = spoolVersion,
            python = python,
            ffmpeg = ffmpeg,
            deno = deno,
            ytDlp = ytDlp,
        )
    }

    private fun parseToolStatus(value: String): ProbeToolStatus {
        return when (value.uppercase(Locale.ROOT)) {
            "OK" -> ProbeToolStatus.OK
            "MISSING" -> ProbeToolStatus.MISSING
            "BROKEN" -> ProbeToolStatus.BROKEN
            else -> ProbeToolStatus.UNKNOWN
        }
    }
}
