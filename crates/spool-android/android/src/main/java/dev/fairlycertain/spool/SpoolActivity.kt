package dev.fairlycertain.spool

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import dev.rune.RuneActivity
import java.net.URI
import java.util.Locale

/**
 * Spool Android host Activity extending [RuneActivity].
 *
 * Keeps the Rust `spool-android` crate 100% `#![forbid(unsafe_code)]` while providing:
 * 1. Accurate Termux & Android 15/16 host detection persisted atomically to
 *    `filesDir/host_status.json`.
 * 2. Interception of internal `https://spool-local.invalid/termux/<action>` actions triggered by
 *    `Tx::open_url` in the Rune UI (`install`, `battery`, `permission`, `settings`, `open`,
 *    `refresh`, `probe`, `bootstrap`, `start`).
 * 3. Live Termux `PendingIntent` capability probing, silent `spool serve` auto-start, and the
 *    resumable 6-step bootstrapper via [TermuxBootstrapManager].
 * 4. Branded Spool launch splash matching Rune's auto-fade behaviour on first frame.
 */
class SpoolActivity : RuneActivity() {

    private var pendingStartAfterPermission = false
    private var lastPermissionRequestAtMs = 0L

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        TermuxHostStatusStore.refreshHostFacts(this)
        TermuxHostStatusStore.setAppInBackground(this, false)
        handleNotificationActionIntent(intent)
        TermuxBootstrapManager.refreshLocalPortStatusAsync(this)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleNotificationActionIntent(intent)
    }

    override fun onResume() {
        super.onResume()
        TermuxHostStatusStore.setAppInBackground(this, false)
        val facts = TermuxHostStatusStore.refreshHostFacts(this)
        if (facts.termuxHasRunCommand && facts.termuxPermissionGranted) {
            Thread({
                val listening = TermuxBootstrapManager.isLocalSpoolListening()
                TermuxHostStatusStore.update(applicationContext) { prev ->
                    prev.copy(localPortListening = listening)
                }
                if (!listening) {
                    TermuxBootstrapManager.runProbe(applicationContext, autoStartIfReady = true)
                }
            }, "spool-resume-check").start()
        } else {
            TermuxBootstrapManager.refreshLocalPortStatusAsync(this)
        }
    }

    override fun onPause() {
        super.onPause()
        TermuxHostStatusStore.setAppInBackground(this, true)
        clearClipboardUrl()
    }

    override fun onStop() {
        super.onStop()
        TermuxHostStatusStore.setAppInBackground(this, true)
        clearClipboardUrl()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            inspectClipboardForUrl()
        }
    }

    override fun createSplashView(): View {
        val container = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(SPLASH_BG_COLOR)
            isClickable = false
            isFocusable = false
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }

        val iconPx = dpToPx(SPLASH_ICON_DP)
        val iconView = ImageView(this).apply {
            setImageDrawable(packageManager.getApplicationIcon(applicationInfo))
            scaleType = ImageView.ScaleType.FIT_CENTER
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        container.addView(iconView, LinearLayout.LayoutParams(iconPx, iconPx))

        val labelView = TextView(this).apply {
            text = "Spool"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, SPLASH_LABEL_SP)
            setTextColor(SPLASH_TEXT_COLOR)
            gravity = Gravity.CENTER
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        }
        val labelParams = LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.WRAP_CONTENT,
            ViewGroup.LayoutParams.WRAP_CONTENT,
        ).apply {
            topMargin = dpToPx(SPLASH_LABEL_TOP_MARGIN_DP)
        }
        container.addView(labelView, labelParams)
        return container
    }

    override fun startActivity(intent: Intent) {
        if (handleInternalAction(intent)) {
            return
        }
        super.startActivity(intent)
    }

    override fun startActivity(intent: Intent, options: Bundle?) {
        if (handleInternalAction(intent)) {
            return
        }
        super.startActivity(intent, options)
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_NOTIFICATIONS_PERMISSION) {
            TermuxHostStatusStore.refreshHostFacts(this)
            return
        }
        if (requestCode != REQUEST_TERMUX_PERMISSION) {
            return
        }
        val granted = grantResults.isNotEmpty() &&
            grantResults[0] == PackageManager.PERMISSION_GRANTED
        val shouldStart = pendingStartAfterPermission
        pendingStartAfterPermission = false

        val elapsedMs = if (lastPermissionRequestAtMs > 0L) {
            System.currentTimeMillis() - lastPermissionRequestAtMs
        } else {
            Long.MAX_VALUE
        }
        lastPermissionRequestAtMs = 0L

        if (granted) {
            TermuxHostStatusStore.refreshHostFacts(this, permissionDeniedOverride = false)
            if (shouldStart) {
                if (TermuxBootstrapManager.dispatchStartServer(applicationContext, userInitiated = true)) {
                    showToast("Starting local Spool sandbox in Termux...")
                } else {
                    showToast("Run the setup command in Termux first to enable allow-external-apps=true.")
                }
            } else {
                TermuxBootstrapManager.runProbe(applicationContext, autoStartIfReady = true)
            }
        } else {
            TermuxHostStatusStore.refreshHostFacts(this, permissionDeniedOverride = true)
            val hint = if (elapsedMs < 350L) {
                "Android hid this permission. Open Permissions -> Additional permissions -> Run commands in Termux."
            } else {
                "Enable Permissions -> Additional permissions -> Run commands in Termux."
            }
            showToast(hint)
            openAppSettings(packageName)
        }
    }

    private fun handleInternalAction(intent: Intent?): Boolean {
        if (intent == null || intent.action != Intent.ACTION_VIEW) {
            return false
        }
        val uri = intent.data ?: return false
        if (!INTERNAL_HOST.equals(uri.host, ignoreCase = true)) {
            return false
        }
        when (uri.path) {
            "/termux/install" -> openTermuxInstall()
            "/termux/battery" -> openTermuxBatterySettings()
            "/termux/permission" -> requestTermuxPermission(startAfter = false)
            "/termux/settings" -> openAppSettings(packageName)
            "/termux/open" -> openTermuxApp()
            "/termux/refresh" -> triggerRefreshFacts()
            "/termux/probe" -> triggerProbe()
            "/termux/bootstrap" -> triggerBootstrap(uri.getQueryParameter("step"))
            "/termux/start" -> requestStartTermuxSandbox()
            "/media/save" -> SpoolMediaActions.saveExportToMediaStore(
                context = this,
                fileParam = uri.getQueryParameter("file"),
                titleParam = uri.getQueryParameter("title"),
                mimeParam = uri.getQueryParameter("mime"),
            )
            "/media/open" -> SpoolMediaActions.openExportWithChooser(
                context = this,
                fileParam = uri.getQueryParameter("file"),
                mimeParam = uri.getQueryParameter("mime"),
                launch = { chooser -> super.startActivity(chooser) },
            )
            "/notify/request" -> requestNotificationPermission()
            "/notify/progress" -> SpoolNotificationManager.showProgress(
                context = this,
                profileId = uri.getQueryParameter("profile_id"),
                jobId = uri.getQueryParameter("job_id").orEmpty(),
                title = uri.getQueryParameter("title").orEmpty(),
                percent = uri.getQueryParameter("percent")?.trim()?.toIntOrNull(),
                stage = uri.getQueryParameter("stage"),
            )
            "/notify/complete" -> SpoolNotificationManager.showComplete(
                context = this,
                profileId = uri.getQueryParameter("profile_id"),
                jobId = uri.getQueryParameter("job_id").orEmpty(),
                mediaId = uri.getQueryParameter("media_id"),
                title = uri.getQueryParameter("title").orEmpty(),
            )
            "/notify/clear" -> SpoolNotificationManager.clearJob(
                context = this,
                profileId = uri.getQueryParameter("profile_id"),
                jobId = uri.getQueryParameter("job_id").orEmpty(),
            )
            "/notify/clear_profile" -> SpoolNotificationManager.clearProfileProgress(
                context = this,
                profileId = uri.getQueryParameter("profile_id"),
            )
            "/notify/reconcile" -> {
                val activeJobs = uri.getQueryParameter("active_jobs")
                    ?.split(',')
                    ?.mapNotNull { it.trim().takeIf { id -> id.isNotEmpty() } }
                    ?.toSet()
                    ?: emptySet()
                SpoolNotificationManager.reconcileActiveProgress(
                    context = this,
                    profileId = uri.getQueryParameter("profile_id"),
                    activeJobIds = activeJobs,
                )
            }
            "/notify/ack" -> {
                val seq = uri.getQueryParameter("seq")?.trim()?.toLongOrNull()
                if (seq != null && seq > 0L) {
                    TermuxHostStatusStore.ackPendingActions(this, seq)
                }
            }
            else -> return false
        }
        return true
    }

    private fun openTermuxInstall() {
        if (TermuxHostStatusStore.isPackageInstalled(this, TermuxHostStatusStore.FDROID_PACKAGE)) {
            val fdroidIntent = Intent(Intent.ACTION_VIEW, Uri.parse(FDROID_TERMUX_URL)).apply {
                setPackage(TermuxHostStatusStore.FDROID_PACKAGE)
            }
            try {
                super.startActivity(fdroidIntent)
                return
            } catch (_: Exception) {
                // Fall through to opening the F-Droid web page.
            }
            openExternalUrl(FDROID_TERMUX_URL)
        } else {
            openExternalUrl(TERMUX_RELEASES_LATEST_URL)
        }
    }

    private fun openTermuxBatterySettings() {
        try {
            super.startActivity(
                Intent(
                    Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                    Uri.fromParts("package", TermuxHostStatusStore.TERMUX_PACKAGE, null),
                ),
            )
            return
        } catch (_: Exception) {
            // Fall through to global battery optimisation settings.
        }
        try {
            super.startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
        } catch (_: Exception) {
            showToast("Open Android Settings -> Apps -> Termux -> Battery -> Unrestricted.")
        }
    }

    private fun requestTermuxPermission(startAfter: Boolean) {
        val facts = TermuxHostStatusStore.refreshHostFacts(this)
        if (!facts.termuxInstalled) {
            showToast("Install Termux (GitHub / F-Droid) first.")
            openTermuxInstall()
            return
        }
        if (facts.termuxPermissionGranted) {
            if (startAfter) {
                if (TermuxBootstrapManager.dispatchStartServer(applicationContext, userInitiated = true)) {
                    showToast("Starting local Spool sandbox in Termux...")
                } else {
                    showToast("Run the setup command in Termux first to enable allow-external-apps=true.")
                }
            } else {
                TermuxBootstrapManager.runProbe(applicationContext, autoStartIfReady = true)
            }
            return
        }
        pendingStartAfterPermission = startAfter
        lastPermissionRequestAtMs = System.currentTimeMillis()
        requestPermissions(
            arrayOf(TermuxHostStatusStore.TERMUX_RUN_PERMISSION),
            REQUEST_TERMUX_PERMISSION,
        )
    }

    private fun triggerRefreshFacts() {
        TermuxHostStatusStore.refreshHostFacts(this)
        TermuxBootstrapManager.refreshLocalPortStatusAsync(this)
    }

    private fun triggerProbe() {
        val facts = TermuxHostStatusStore.refreshHostFacts(this)
        if (!facts.termuxInstalled) {
            showToast("Install Termux (GitHub / F-Droid) to run Spool on this phone.")
            return
        }
        if (!facts.termuxHasRunCommand) {
            showToast("Google Play Termux removes RUN_COMMAND. Use GitHub/F-Droid Termux.")
            return
        }
        if (!facts.termuxPermissionGranted) {
            requestTermuxPermission(startAfter = false)
            return
        }
        TermuxBootstrapManager.runProbe(applicationContext, autoStartIfReady = false)
    }

    private fun triggerBootstrap(requestedStep: String?) {
        val facts = TermuxHostStatusStore.refreshHostFacts(this)
        if (!facts.termuxInstalled) {
            showToast("Install Termux (GitHub / F-Droid) first.")
            openTermuxInstall()
            return
        }
        if (!facts.termuxHasRunCommand) {
            showToast("Google Play Termux removes RUN_COMMAND. Use GitHub/F-Droid Termux.")
            openTermuxApp()
            return
        }
        if (!facts.termuxPermissionGranted) {
            requestTermuxPermission(startAfter = false)
            return
        }
        TermuxBootstrapManager.startOrResume(applicationContext, requestedStep)
    }

    private fun requestStartTermuxSandbox() {
        val facts = TermuxHostStatusStore.refreshHostFacts(this)
        if (!facts.termuxInstalled) {
            showToast("Install Termux (GitHub / F-Droid) to run Spool on this phone.")
            openTermuxInstall()
            return
        }
        if (!facts.termuxHasRunCommand) {
            showToast(
                "Google Play Termux removes RUN_COMMAND auto-start. Use GitHub/F-Droid Termux for 1-tap start, or run 'spool serve' inside Termux.",
            )
            openTermuxApp()
            return
        }
        if (!facts.termuxPermissionGranted) {
            requestTermuxPermission(startAfter = true)
            return
        }
        if (!facts.termuxBatteryUnrestricted) {
            showToast("Tip: set Termux Battery to Unrestricted so Android does not block background downloads.")
        }
        if (TermuxBootstrapManager.dispatchStartServer(applicationContext, userInitiated = true)) {
            showToast("Starting local Spool sandbox in Termux...")
        } else {
            showToast("Run the setup command in Termux first to enable allow-external-apps=true.")
        }
    }

    private fun openTermuxApp() {
        val launch = packageManager.getLaunchIntentForPackage(TermuxHostStatusStore.TERMUX_PACKAGE)
        if (launch != null) {
            try {
                super.startActivity(launch)
            } catch (_: ActivityNotFoundException) {
                openTermuxInstall()
            }
        } else {
            showToast("Termux is not installed. Opening Termux releases...")
            openTermuxInstall()
        }
    }

    private fun openExternalUrl(url: String) {
        try {
            super.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
        } catch (_: Exception) {
            showToast("No browser available to open $url")
        }
    }

    private fun openAppSettings(targetPackage: String) {
        try {
            super.startActivity(
                Intent(
                    Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                    Uri.fromParts("package", targetPackage, null),
                ),
            )
        } catch (_: Exception) {
            showToast("Open Android Settings -> Apps -> $targetPackage")
        }
    }

    private fun requestNotificationPermission() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
                PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(
                arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                REQUEST_NOTIFICATIONS_PERMISSION,
            )
        } else {
            TermuxHostStatusStore.refreshHostFacts(this)
        }
    }

    private fun handleNotificationActionIntent(intent: Intent?) {
        if (intent == null) {
            return
        }
        if ((intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0) {
            return
        }
        val rawKind = intent.getStringExtra(SpoolNotificationManager.EXTRA_NOTIF_ACTION) ?: return
        val kind = rawKind.trim().lowercase(Locale.ROOT)
        val profileId = intent.getStringExtra(SpoolNotificationManager.EXTRA_NOTIF_PROFILE_ID)
        val jobId = intent.getStringExtra(SpoolNotificationManager.EXTRA_NOTIF_JOB_ID)
        val mediaId = intent.getStringExtra(SpoolNotificationManager.EXTRA_NOTIF_MEDIA_ID)
        val notifTag = intent.getStringExtra(SpoolNotificationManager.EXTRA_NOTIF_TAG)
        val notifId = intent.getIntExtra(SpoolNotificationManager.EXTRA_NOTIF_ID, -1)

        intent.removeExtra(SpoolNotificationManager.EXTRA_NOTIF_ACTION)
        intent.removeExtra(SpoolNotificationManager.EXTRA_NOTIF_PROFILE_ID)
        intent.removeExtra(SpoolNotificationManager.EXTRA_NOTIF_JOB_ID)
        intent.removeExtra(SpoolNotificationManager.EXTRA_NOTIF_MEDIA_ID)
        intent.removeExtra(SpoolNotificationManager.EXTRA_NOTIF_TAG)
        intent.removeExtra(SpoolNotificationManager.EXTRA_NOTIF_ID)

        if (kind !in SpoolNotificationManager.VALID_ACTIONS) {
            return
        }
        if (notifId > 0) {
            SpoolNotificationManager.cancelByTagAndId(this, notifTag, notifId)
        }
        TermuxHostStatusStore.recordPendingAction(this, kind, profileId, jobId, mediaId)
    }

    private fun clearClipboardUrl() {
        if (TermuxHostStatusStore.snapshot().clipboardUrl == null) {
            return
        }
        TermuxHostStatusStore.update(applicationContext) { prev ->
            if (prev.clipboardUrl == null) prev else prev.copy(clipboardUrl = null)
        }
    }

    private fun inspectClipboardForUrl() {
        val extracted = try {
            val clipboard = getSystemService(ClipboardManager::class.java)
            val description = clipboard?.primaryClipDescription
            if (description?.extras?.getBoolean(EXTRA_IS_SENSITIVE, false) == true) {
                clearClipboardUrl()
                return
            }
            val hasText = description != null && (
                description.hasMimeType(ClipDescription.MIMETYPE_TEXT_PLAIN) ||
                    description.hasMimeType(ClipDescription.MIMETYPE_TEXT_HTML)
                )
            if (!hasText) {
                null
            } else {
                val clip = clipboard.primaryClip
                val text = if (clip != null && clip.itemCount > 0) {
                    clip.getItemAt(0)?.text?.toString()
                } else {
                    null
                }
                extractClipboardUrl(text)
            }
        } catch (_: SecurityException) {
            null
        } catch (_: Exception) {
            null
        }

        val current = TermuxHostStatusStore.snapshot().clipboardUrl
        if (extracted == current) {
            return
        }
        TermuxHostStatusStore.update(applicationContext) { prev ->
            if (extracted == prev.clipboardUrl) {
                prev
            } else if (extracted != null) {
                prev.copy(
                    clipboardUrl = extracted,
                    clipboardSeq = prev.clipboardSeq + 1L,
                )
            } else {
                prev.copy(clipboardUrl = null)
            }
        }
    }

    private fun showToast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_LONG).show()
    }

    private fun dpToPx(dp: Float): Int {
        return TypedValue.applyDimension(
            TypedValue.COMPLEX_UNIT_DIP,
            dp,
            resources.displayMetrics,
        ).toInt()
    }

    companion object {
        private const val INTERNAL_HOST = "spool-local.invalid"
        private const val REQUEST_TERMUX_PERMISSION = 0x5350
        private const val REQUEST_NOTIFICATIONS_PERMISSION = 0x5351
        private const val FDROID_TERMUX_URL = "https://f-droid.org/packages/com.termux/"
        private const val TERMUX_RELEASES_LATEST_URL = "https://github.com/termux/termux-app/releases/latest"

        private const val SPLASH_BG_COLOR = 0xFF0A0E15.toInt()
        private const val SPLASH_TEXT_COLOR = 0xFFF4F6FA.toInt()
        private const val SPLASH_ICON_DP = 72f
        private const val SPLASH_LABEL_SP = 18f
        private const val SPLASH_LABEL_TOP_MARGIN_DP = 16f

        // Matches ClipDescription.EXTRA_IS_SENSITIVE (API 33+) and AndroidX compat key.
        private const val EXTRA_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"
        private const val MAX_CLIPBOARD_SCAN_CHARS = 8192
        private const val MAX_CLIPBOARD_URL_CHARS = 512
        private val CLIPBOARD_URL_REGEX =
            Regex("https?://[^\\s<>\"'\\u0000-\\u001f\\u007f]+", RegexOption.IGNORE_CASE)

        internal fun extractClipboardUrl(raw: String?): String? {
            if (raw.isNullOrBlank()) {
                return null
            }
            val bounded = if (raw.length > MAX_CLIPBOARD_SCAN_CHARS) {
                raw.substring(0, MAX_CLIPBOARD_SCAN_CHARS)
            } else {
                raw
            }
            val match = CLIPBOARD_URL_REGEX.find(bounded) ?: return null
            var candidate = match.value
            val fragmentIndex = candidate.indexOf('#')
            if (fragmentIndex >= 0) {
                candidate = candidate.substring(0, fragmentIndex)
            }
            while (candidate.isNotEmpty()) {
                val last = candidate[candidate.length - 1]
                val strip = when (last) {
                    '.', ',', ';', '!', '?' -> true
                    ')' -> candidate.count { it == ')' } > candidate.count { it == '(' }
                    ']' -> candidate.count { it == ']' } > candidate.count { it == '[' }
                    '}' -> candidate.count { it == '}' } > candidate.count { it == '{' }
                    else -> false
                }
                if (!strip) break
                candidate = candidate.substring(0, candidate.length - 1)
            }
            if (candidate.isEmpty() || candidate.length > MAX_CLIPBOARD_URL_CHARS) {
                return null
            }
            if (candidate.contains('\\')) {
                return null
            }
            return try {
                val parsed = URI(candidate)
                val scheme = parsed.scheme?.lowercase(Locale.ROOT) ?: return null
                if (scheme != "http" && scheme != "https") {
                    return null
                }
                if (!parsed.rawUserInfo.isNullOrEmpty() || parsed.rawAuthority?.contains('@') == true) {
                    return null
                }
                val host = parsed.host?.trim() ?: return null
                if (host.isEmpty() || host.startsWith('.') || host.endsWith('.')) {
                    return null
                }
                val looksValidHost = host.contains('.') ||
                    host.equals("localhost", ignoreCase = true) ||
                    (host.startsWith('[') && host.endsWith(']'))
                if (!looksValidHost) {
                    return null
                }
                candidate
            } catch (_: Exception) {
                null
            }
        }
    }
}
