package dev.fairlycertain.spool

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.PowerManager
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

internal enum class ExternalAppsStatus(val wire: String) {
    UNKNOWN("unknown"),
    PROBING("probing"),
    ENABLED("enabled"),
    BLOCKED("blocked"),
    TIMEOUT("timeout");

    companion object {
        fun fromWire(value: String?): ExternalAppsStatus {
            if (value.isNullOrBlank()) return UNKNOWN
            val normalized = value.trim().lowercase(Locale.ROOT)
            return values().firstOrNull { it.wire == normalized } ?: UNKNOWN
        }
    }
}

internal enum class ProbeToolStatus(val wire: String) {
    UNKNOWN("unknown"),
    OK("ok"),
    MISSING("missing"),
    BROKEN("broken");

    companion object {
        fun fromWire(value: String?): ProbeToolStatus {
            if (value.isNullOrBlank()) return UNKNOWN
            val normalized = value.trim().lowercase(Locale.ROOT)
            return values().firstOrNull { it.wire == normalized } ?: UNKNOWN
        }
    }
}

internal enum class BootstrapStep(val wire: String) {
    IDLE("idle"),
    PREFLIGHT("preflight"),
    UPGRADE("upgrade"),
    MEDIA_TOOLS("media_tools"),
    YT_DLP("yt_dlp"),
    SPOOL_BINARY("spool_binary"),
    START_SERVER("start_server"),
    DONE("done"),
    FAILED("failed");

    companion object {
        val RUN_ORDER: List<BootstrapStep> = listOf(
            PREFLIGHT,
            UPGRADE,
            MEDIA_TOOLS,
            YT_DLP,
            SPOOL_BINARY,
            START_SERVER,
        )

        fun fromWire(value: String?): BootstrapStep? {
            if (value.isNullOrBlank()) return null
            val normalized = value.trim().lowercase(Locale.ROOT)
            return RUN_ORDER.firstOrNull { it.wire == normalized }
        }

        fun fromAnyWire(value: String?): BootstrapStep? {
            if (value.isNullOrBlank()) return null
            val normalized = value.trim().lowercase(Locale.ROOT)
            return values().firstOrNull { it.wire == normalized }
        }
    }
}

internal data class ProbeToolsSnapshot(
    val spool: ProbeToolStatus = ProbeToolStatus.UNKNOWN,
    val spoolVersion: String? = null,
    val python: ProbeToolStatus = ProbeToolStatus.UNKNOWN,
    val ffmpeg: ProbeToolStatus = ProbeToolStatus.UNKNOWN,
    val deno: ProbeToolStatus = ProbeToolStatus.UNKNOWN,
    val ytDlp: ProbeToolStatus = ProbeToolStatus.UNKNOWN,
) {
    fun allOk(): Boolean {
        return spool == ProbeToolStatus.OK &&
            python == ProbeToolStatus.OK &&
            ffmpeg == ProbeToolStatus.OK &&
            deno == ProbeToolStatus.OK &&
            ytDlp == ProbeToolStatus.OK
    }

    fun toJson(): JSONObject {
        return JSONObject()
            .put("spool", spool.wire)
            .put("spool_version", spoolVersion ?: JSONObject.NULL)
            .put("python", python.wire)
            .put("ffmpeg", ffmpeg.wire)
            .put("deno", deno.wire)
            .put("yt_dlp", ytDlp.wire)
    }
}

internal data class BootstrapSnapshot(
    val running: Boolean = false,
    val currentStep: BootstrapStep = BootstrapStep.IDLE,
    val completedSteps: List<BootstrapStep> = emptyList(),
    val failedStep: BootstrapStep? = null,
    val lastError: String? = null,
) {
    fun toJson(): JSONObject {
        val completed = JSONArray()
        for (step in completedSteps) {
            completed.put(step.wire)
        }
        return JSONObject()
            .put("running", running)
            .put("current_step", currentStep.wire)
            .put("completed_steps", completed)
            .put("failed_step", failedStep?.wire ?: JSONObject.NULL)
            .put("last_error", lastError ?: JSONObject.NULL)
    }
}

internal data class BundledSpoolCliInfo(
    val available: Boolean,
    val sha256: String?,
)

internal data class LastMediaSaveSnapshot(
    val seq: Long = 0L,
    val fileName: String? = null,
    val ok: Boolean = false,
    val destination: String? = null,
    val error: String? = null,
) {
    fun toJson(): JSONObject {
        return JSONObject()
            .put("seq", seq)
            .put("file_name", fileName ?: JSONObject.NULL)
            .put("ok", ok)
            .put("destination", destination ?: JSONObject.NULL)
            .put("error", error ?: JSONObject.NULL)
    }
}

internal data class PendingNotificationAction(
    val seq: Long = 0L,
    val kind: String = "",
    val profileId: String? = null,
    val jobId: String? = null,
    val mediaId: String? = null,
) {
    fun toJson(): JSONObject {
        return JSONObject()
            .put("seq", seq)
            .put("kind", kind)
            .put("profile_id", profileId ?: JSONObject.NULL)
            .put("job_id", jobId ?: JSONObject.NULL)
            .put("media_id", mediaId ?: JSONObject.NULL)
    }
}

internal data class TermuxHostStatus(
    val updatedAtMs: Long = 0L,
    val termuxInstalled: Boolean = false,
    val termuxHasRunCommand: Boolean = false,
    val termuxVersionName: String? = null,
    val termuxPermissionGranted: Boolean = false,
    val termuxPermissionDenied: Boolean = false,
    val termuxBatteryUnrestricted: Boolean = false,
    val localPortListening: Boolean = false,
    val externalAppsStatus: ExternalAppsStatus = ExternalAppsStatus.UNKNOWN,
    val probeTools: ProbeToolsSnapshot = ProbeToolsSnapshot(),
    val bundledSpoolCliAvailable: Boolean = false,
    val bundledSpoolCliSha256: String? = null,
    val bootstrap: BootstrapSnapshot = BootstrapSnapshot(),
    val clipboardUrl: String? = null,
    val clipboardSeq: Long = 0L,
    val lastMediaSave: LastMediaSaveSnapshot = LastMediaSaveSnapshot(),
    val notificationsGranted: Boolean = false,
    val appInBackground: Boolean = false,
    val lastActionSeq: Long = 0L,
    val pendingActions: List<PendingNotificationAction> = emptyList(),
) {
    fun toJson(): JSONObject {
        val actions = JSONArray()
        for (action in pendingActions) {
            actions.put(action.toJson())
        }
        return JSONObject()
            .put("updated_at_ms", updatedAtMs)
            .put("termux_installed", termuxInstalled)
            .put("termux_has_run_command", termuxHasRunCommand)
            .put("termux_version_name", termuxVersionName ?: JSONObject.NULL)
            .put("termux_permission_granted", termuxPermissionGranted)
            .put("termux_permission_denied", termuxPermissionDenied)
            .put("termux_battery_unrestricted", termuxBatteryUnrestricted)
            .put("local_port_listening", localPortListening)
            .put("external_apps_status", externalAppsStatus.wire)
            .put("probe_tools", probeTools.toJson())
            .put("bundled_spool_cli_available", bundledSpoolCliAvailable)
            .put("bundled_spool_cli_sha256", bundledSpoolCliSha256 ?: JSONObject.NULL)
            .put("bootstrap", bootstrap.toJson())
            .put("clipboard_url", clipboardUrl ?: JSONObject.NULL)
            .put("clipboard_seq", clipboardSeq)
            .put("last_media_save", lastMediaSave.toJson())
            .put("notifications_granted", notificationsGranted)
            .put("app_in_background", appInBackground)
            .put("last_action_seq", lastActionSeq)
            .put("pending_actions", actions)
    }
}

/**
 * Thread-safe owner of the in-memory [TermuxHostStatus] snapshot and atomic writer for
 * `filesDir/host_status.json`.
 */
internal object TermuxHostStatusStore {
    private const val TAG = "TermuxHostStatus"
    private const val STATUS_FILE_NAME = "host_status.json"
    private const val STATUS_TMP_FILE_NAME = "host_status.json.tmp"
    private const val MAX_STATUS_FILE_BYTES = 64L * 1024L
    private const val MAX_PENDING_ACTIONS = 16
    private const val INTERRUPTED_BOOTSTRAP_ERROR = "Setup was interrupted; tap Retry to resume."

    const val ASSET_SPOOL_BIN = "spool-cli/spool"
    const val ASSET_SPOOL_SHA256 = "spool-cli/sha256.txt"

    const val TERMUX_PACKAGE = "com.termux"
    const val FDROID_PACKAGE = "org.fdroid.fdroid"
    const val TERMUX_RUN_SERVICE = "com.termux.app.RunCommandService"
    const val TERMUX_RUN_ACTION = "com.termux.RUN_COMMAND"
    const val TERMUX_RUN_PERMISSION = "com.termux.permission.RUN_COMMAND"

    private val SHA256_HEX_REGEX = Regex("^[0-9a-f]{64}$")

    private val stateLock = Any()
    private val ioExecutor = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "spool-host-status-io").apply { isDaemon = true }
    }
    private val pendingSnapshot = AtomicReference<TermuxHostStatus?>(null)
    private val writeScheduled = AtomicBoolean(false)
    private var initializedFromDisk = false
    private var current = TermuxHostStatus()

    fun snapshot(): TermuxHostStatus {
        synchronized(stateLock) {
            return current
        }
    }

    fun update(context: Context, transform: (TermuxHostStatus) -> TermuxHostStatus): TermuxHostStatus {
        val appContext = context.applicationContext
        val updated = synchronized(stateLock) {
            ensureLoadedLocked(appContext)
            val next = transform(current).copy(updatedAtMs = System.currentTimeMillis())
            current = next
            next
        }
        scheduleWrite(appContext, updated)
        return updated
    }

    /**
     * Restores persisted bootstrap progress, external-apps state, and tool probe results from
     * `filesDir/host_status.json` once per process lifetime. Caller must hold [stateLock].
     */
    private fun ensureLoadedLocked(context: Context) {
        if (initializedFromDisk) {
            return
        }
        initializedFromDisk = true
        val file = File(context.filesDir, STATUS_FILE_NAME)
        if (!file.isFile) {
            return
        }
        try {
            if (file.length() > MAX_STATUS_FILE_BYTES) {
                Log.w(TAG, "Ignoring oversized host_status.json (${file.length()} bytes)")
                return
            }
            val raw = file.readText(Charsets.UTF_8)
            if (raw.isBlank()) {
                return
            }
            val root = JSONObject(raw)
            val parsedExternal = ExternalAppsStatus.fromWire(optNullableString(root, "external_apps_status"))
            val restoredExternal = if (parsedExternal == ExternalAppsStatus.PROBING) {
                ExternalAppsStatus.UNKNOWN
            } else {
                parsedExternal
            }
            val restoredTools = parseProbeTools(root.optJSONObject("probe_tools"))
            val restoredBootstrap = parseBootstrap(root.optJSONObject("bootstrap"))
            val restoredClipboardSeq = root.optLong("clipboard_seq", 0L).coerceAtLeast(0L)
            val restoredLastMediaSave = parseLastMediaSave(root.optJSONObject("last_media_save"))
            val restoredPendingActions = parsePendingActions(root.optJSONArray("pending_actions"))
            val restoredLastActionSeq = maxOf(
                root.optLong("last_action_seq", 0L).coerceAtLeast(0L),
                restoredPendingActions.maxOfOrNull { it.seq } ?: 0L,
            )
            current = current.copy(
                externalAppsStatus = restoredExternal,
                probeTools = restoredTools,
                bootstrap = restoredBootstrap,
                clipboardSeq = restoredClipboardSeq,
                lastMediaSave = restoredLastMediaSave,
                lastActionSeq = restoredLastActionSeq,
                pendingActions = restoredPendingActions,
            )
        } catch (err: Exception) {
            Log.w(TAG, "Failed to restore host_status.json: ${err.message}")
        }
    }

    private fun parseProbeTools(obj: JSONObject?): ProbeToolsSnapshot {
        if (obj == null) {
            return ProbeToolsSnapshot()
        }
        return ProbeToolsSnapshot(
            spool = ProbeToolStatus.fromWire(optNullableString(obj, "spool")),
            spoolVersion = optNullableString(obj, "spool_version")?.take(120),
            python = ProbeToolStatus.fromWire(optNullableString(obj, "python")),
            ffmpeg = ProbeToolStatus.fromWire(optNullableString(obj, "ffmpeg")),
            deno = ProbeToolStatus.fromWire(optNullableString(obj, "deno")),
            ytDlp = ProbeToolStatus.fromWire(optNullableString(obj, "yt_dlp")),
        )
    }

    private fun parseBootstrap(obj: JSONObject?): BootstrapSnapshot {
        if (obj == null) {
            return BootstrapSnapshot()
        }
        val completedSet = HashSet<BootstrapStep>()
        val completedArray = obj.optJSONArray("completed_steps")
        if (completedArray != null) {
            for (i in 0 until completedArray.length()) {
                val item = if (completedArray.isNull(i)) null else completedArray.optString(i)
                val step = BootstrapStep.fromWire(item)
                if (step != null) {
                    completedSet.add(step)
                }
            }
        }
        val completed = BootstrapStep.RUN_ORDER.filter { completedSet.contains(it) }
        val wasRunning = obj.optBoolean("running", false)
        val parsedCurrent = BootstrapStep.fromAnyWire(optNullableString(obj, "current_step"))
            ?: BootstrapStep.IDLE
        val parsedFailed = BootstrapStep.fromWire(optNullableString(obj, "failed_step"))
        val parsedError = optNullableString(obj, "last_error")

        return if (wasRunning) {
            BootstrapSnapshot(
                running = false,
                currentStep = BootstrapStep.FAILED,
                completedSteps = completed,
                failedStep = parsedCurrent.takeIf { it in BootstrapStep.RUN_ORDER } ?: parsedFailed,
                lastError = INTERRUPTED_BOOTSTRAP_ERROR,
            )
        } else {
            BootstrapSnapshot(
                running = false,
                currentStep = parsedCurrent,
                completedSteps = completed,
                failedStep = parsedFailed,
                lastError = parsedError,
            )
        }
    }

    private fun parseLastMediaSave(obj: JSONObject?): LastMediaSaveSnapshot {
        if (obj == null) {
            return LastMediaSaveSnapshot()
        }
        return LastMediaSaveSnapshot(
            seq = obj.optLong("seq", 0L).coerceAtLeast(0L),
            fileName = optNullableString(obj, "file_name"),
            ok = obj.optBoolean("ok", false),
            destination = optNullableString(obj, "destination"),
            error = optNullableString(obj, "error"),
        )
    }

    private fun parsePendingActions(array: JSONArray?): List<PendingNotificationAction> {
        if (array == null) {
            return emptyList()
        }
        val parsed = ArrayList<PendingNotificationAction>()
        for (i in 0 until array.length()) {
            val obj = array.optJSONObject(i) ?: continue
            val seq = obj.optLong("seq", 0L)
            val kind = optNullableString(obj, "kind")?.trim()?.lowercase(Locale.ROOT)
            if (seq <= 0L || kind.isNullOrEmpty()) {
                continue
            }
            parsed.add(
                PendingNotificationAction(
                    seq = seq,
                    kind = kind,
                    profileId = optNullableString(obj, "profile_id")?.trim()?.takeIf { it.isNotEmpty() },
                    jobId = optNullableString(obj, "job_id")?.trim()?.takeIf { it.isNotEmpty() },
                    mediaId = optNullableString(obj, "media_id")?.trim()?.takeIf { it.isNotEmpty() },
                ),
            )
        }
        return if (parsed.size > MAX_PENDING_ACTIONS) {
            parsed.subList(parsed.size - MAX_PENDING_ACTIONS, parsed.size).toList()
        } else {
            parsed
        }
    }

    private fun optNullableString(obj: JSONObject, key: String): String? {
        if (!obj.has(key) || obj.isNull(key)) {
            return null
        }
        return obj.optString(key).takeIf { it.isNotBlank() }
    }

    /**
     * Refreshes synchronous host facts (Termux package, RUN_COMMAND service, permission, battery
     * exemption, and bundled CLI asset metadata) without touching the network.
     */
    fun refreshHostFacts(
        context: Context,
        permissionDeniedOverride: Boolean? = null,
    ): TermuxHostStatus {
        val appContext = context.applicationContext
        val pm = appContext.packageManager
        val versionInfo = getPackageVersionName(pm, TERMUX_PACKAGE)
        val installed = versionInfo.first
        val versionName = versionInfo.second
        val hasRunCommand = installed && hasTermuxRunCommandService(pm)
        val permissionGranted =
            appContext.checkSelfPermission(TERMUX_RUN_PERMISSION) == PackageManager.PERMISSION_GRANTED
        val batteryUnrestricted = isTermuxBatteryUnrestricted(appContext)
        val notificationsGranted = SpoolNotificationManager.areNotificationsPermitted(appContext)
        val bundled = readBundledSpoolCliInfo(appContext)

        return update(appContext) { prev ->
            val denied = when {
                permissionGranted -> false
                permissionDeniedOverride != null -> permissionDeniedOverride
                else -> prev.termuxPermissionDenied
            }
            prev.copy(
                termuxInstalled = installed,
                termuxHasRunCommand = hasRunCommand,
                termuxVersionName = versionName,
                termuxPermissionGranted = permissionGranted,
                termuxPermissionDenied = denied,
                termuxBatteryUnrestricted = batteryUnrestricted,
                bundledSpoolCliAvailable = bundled.available,
                bundledSpoolCliSha256 = bundled.sha256,
                notificationsGranted = notificationsGranted,
            )
        }
    }

    fun setAppInBackground(context: Context, inBackground: Boolean): TermuxHostStatus {
        val appContext = context.applicationContext
        var changed: TermuxHostStatus? = null
        val result = synchronized(stateLock) {
            ensureLoadedLocked(appContext)
            if (current.appInBackground != inBackground) {
                val next = current.copy(
                    appInBackground = inBackground,
                    updatedAtMs = System.currentTimeMillis(),
                )
                current = next
                changed = next
                next
            } else {
                current
            }
        }
        val toWrite = changed
        if (toWrite != null) {
            scheduleWrite(appContext, toWrite)
        }
        return result
    }

    fun recordPendingAction(
        context: Context,
        kind: String,
        profileId: String?,
        jobId: String?,
        mediaId: String?,
    ): TermuxHostStatus {
        val cleanKind = kind.trim().lowercase(Locale.ROOT)
        val cleanProfileId = profileId?.trim()?.takeIf { it.isNotEmpty() }
        val cleanJobId = jobId?.trim()?.takeIf { it.isNotEmpty() }
        val cleanMediaId = mediaId?.trim()?.takeIf { it.isNotEmpty() }
        return update(context) { prev ->
            val nextSeq = prev.lastActionSeq + 1L
            val nextActions = ArrayList<PendingNotificationAction>(prev.pendingActions.size + 1)
            nextActions.addAll(prev.pendingActions)
            nextActions.add(
                PendingNotificationAction(
                    seq = nextSeq,
                    kind = cleanKind,
                    profileId = cleanProfileId,
                    jobId = cleanJobId,
                    mediaId = cleanMediaId,
                ),
            )
            val trimmed = if (nextActions.size > MAX_PENDING_ACTIONS) {
                nextActions.subList(nextActions.size - MAX_PENDING_ACTIONS, nextActions.size).toList()
            } else {
                nextActions
            }
            prev.copy(
                lastActionSeq = nextSeq,
                pendingActions = trimmed,
            )
        }
    }

    fun ackPendingActions(context: Context, upToSeq: Long): TermuxHostStatus {
        if (upToSeq <= 0L) {
            return snapshot()
        }
        val appContext = context.applicationContext
        var changed: TermuxHostStatus? = null
        val result = synchronized(stateLock) {
            ensureLoadedLocked(appContext)
            val remaining = current.pendingActions.filter { it.seq > upToSeq }
            if (remaining.size != current.pendingActions.size) {
                val next = current.copy(
                    pendingActions = remaining,
                    updatedAtMs = System.currentTimeMillis(),
                )
                current = next
                changed = next
                next
            } else {
                current
            }
        }
        val toWrite = changed
        if (toWrite != null) {
            scheduleWrite(appContext, toWrite)
        }
        return result
    }

    fun isPackageInstalled(context: Context, packageName: String): Boolean {
        return getPackageVersionName(context.packageManager, packageName).first
    }

    fun readBundledSpoolCliInfo(context: Context): BundledSpoolCliInfo {
        val assets = context.assets
        return try {
            val raw = assets.open(ASSET_SPOOL_SHA256).bufferedReader(Charsets.UTF_8).use { it.readText() }
            val sha = raw.trim().split(Regex("\\s+")).firstOrNull()?.lowercase(Locale.ROOT)
            if (sha == null || !SHA256_HEX_REGEX.matches(sha)) {
                return BundledSpoolCliInfo(available = false, sha256 = null)
            }
            // Verify the binary asset actually exists and can be opened cleanly.
            assets.open(ASSET_SPOOL_BIN).use { _ -> }
            BundledSpoolCliInfo(available = true, sha256 = sha)
        } catch (_: Exception) {
            BundledSpoolCliInfo(available = false, sha256 = null)
        }
    }

    private fun getPackageVersionName(pm: PackageManager, packageName: String): Pair<Boolean, String?> {
        return try {
            val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                pm.getPackageInfo(packageName, PackageManager.PackageInfoFlags.of(0))
            } else {
                @Suppress("DEPRECATION")
                pm.getPackageInfo(packageName, 0)
            }
            true to info.versionName
        } catch (_: PackageManager.NameNotFoundException) {
            false to null
        } catch (_: Exception) {
            false to null
        }
    }

    private fun hasTermuxRunCommandService(pm: PackageManager): Boolean {
        val probe = Intent(TERMUX_RUN_ACTION).apply {
            component = ComponentName(TERMUX_PACKAGE, TERMUX_RUN_SERVICE)
        }
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                pm.resolveService(probe, PackageManager.ResolveInfoFlags.of(0)) != null
            } else {
                @Suppress("DEPRECATION")
                pm.resolveService(probe, 0) != null
            }
        } catch (_: Exception) {
            false
        }
    }

    private fun isTermuxBatteryUnrestricted(context: Context): Boolean {
        val pm = context.getSystemService(PowerManager::class.java) ?: return false
        return try {
            pm.isIgnoringBatteryOptimizations(TERMUX_PACKAGE)
        } catch (_: Exception) {
            false
        }
    }

    private fun scheduleWrite(appContext: Context, status: TermuxHostStatus) {
        pendingSnapshot.set(status)
        if (writeScheduled.compareAndSet(false, true)) {
            ioExecutor.execute { drainWrites(appContext) }
        }
    }

    private fun drainWrites(appContext: Context) {
        try {
            while (true) {
                val next = pendingSnapshot.getAndSet(null) ?: break
                writeSnapshotAtomic(appContext, next)
            }
        } finally {
            writeScheduled.set(false)
            if (pendingSnapshot.get() != null && writeScheduled.compareAndSet(false, true)) {
                ioExecutor.execute { drainWrites(appContext) }
            }
        }
    }

    private fun writeSnapshotAtomic(context: Context, status: TermuxHostStatus) {
        try {
            val dir = context.filesDir
            if (!dir.exists() && !dir.mkdirs()) {
                Log.w(TAG, "Could not create filesDir for host_status.json")
                return
            }
            val tmp = File(dir, STATUS_TMP_FILE_NAME)
            val target = File(dir, STATUS_FILE_NAME)
            val bytes = status.toJson().toString().toByteArray(Charsets.UTF_8)
            FileOutputStream(tmp).use { out ->
                out.write(bytes)
                out.flush()
                try {
                    out.fd.sync()
                } catch (_: Exception) {
                    // Ignore filesystems that reject fsync on app files.
                }
            }
            if (!tmp.renameTo(target)) {
                if (target.exists() && !target.delete()) {
                    Log.w(TAG, "Failed to replace existing host_status.json")
                }
                if (!tmp.renameTo(target)) {
                    Log.w(TAG, "Failed to rename host_status.json.tmp -> host_status.json")
                    tmp.delete()
                }
            }
        } catch (err: Exception) {
            Log.w(TAG, "Failed to write host_status.json: ${err.message}")
        }
    }
}
