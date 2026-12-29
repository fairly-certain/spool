package dev.fairlycertain.spool

import android.content.ActivityNotFoundException
import android.content.ComponentName
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import android.util.Log
import android.widget.Toast
import dev.rune.RuneActivity
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Spool Android host Activity extending [RuneActivity].
 *
 * Keeps the Rust `spool-android` crate 100% `#![forbid(unsafe_code)]` while providing:
 * 1. Automatic background launch of `spool serve --bind 127.0.0.1:7780` in Termux via
 *    `com.termux.RUN_COMMAND` whenever Termux is installed and permission is granted.
 * 2. Interception of internal `https://spool-local.invalid/termux/<action>` actions triggered by
 *    `Tx::open_url` in the Rune UI (`start` and `open`).
 */
class SpoolActivity : RuneActivity() {

    private val autoStartInFlight = AtomicBoolean(false)
    private var pendingStartAfterPermission = false

    override fun onResume() {
        super.onResume()
        maybeAutoStartTermuxSandbox()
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
        if (requestCode == REQUEST_TERMUX_PERMISSION) {
            val granted = grantResults.isNotEmpty() &&
                grantResults[0] == PackageManager.PERMISSION_GRANTED
            val shouldStart = pendingStartAfterPermission
            pendingStartAfterPermission = false
            if (granted && shouldStart) {
                dispatchTermuxStart(userInitiated = true)
            } else if (!granted) {
                showToast("Enable Permissions -> Additional permissions -> Run commands in Termux.")
                openAppSettings(packageName)
            }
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
            "/termux/start" -> requestStartTermuxSandbox()
            "/termux/open" -> openTermuxApp()
            else -> return false
        }
        return true
    }

    private fun isTermuxInstalled(): Boolean {
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                packageManager.getPackageInfo(
                    TERMUX_PACKAGE,
                    PackageManager.PackageInfoFlags.of(0),
                )
            } else {
                @Suppress("DEPRECATION")
                packageManager.getPackageInfo(TERMUX_PACKAGE, 0)
            }
            true
        } catch (_: PackageManager.NameNotFoundException) {
            false
        }
    }

    private fun hasTermuxRunCommandService(): Boolean {
        val probe = Intent(TERMUX_RUN_ACTION).apply {
            component = ComponentName(TERMUX_PACKAGE, TERMUX_RUN_SERVICE)
        }
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                packageManager.resolveService(
                    probe,
                    PackageManager.ResolveInfoFlags.of(0),
                ) != null
            } else {
                @Suppress("DEPRECATION")
                packageManager.resolveService(probe, 0) != null
            }
        } catch (_: Exception) {
            false
        }
    }

    private fun isTermuxBatteryUnrestricted(): Boolean {
        val pm = getSystemService(PowerManager::class.java) ?: return false
        return pm.isIgnoringBatteryOptimizations(TERMUX_PACKAGE)
    }

    private fun hasTermuxPermission(): Boolean {
        return checkSelfPermission(TERMUX_RUN_PERMISSION) == PackageManager.PERMISSION_GRANTED
    }

    private fun maybeAutoStartTermuxSandbox() {
        if (!isTermuxInstalled() || !hasTermuxRunCommandService() || !hasTermuxPermission()) {
            return
        }
        if (!autoStartInFlight.compareAndSet(false, true)) {
            return
        }
        Thread({
            try {
                if (!isLocalSpoolListening()) {
                    runOnUiThread {
                        if (!isFinishing && !isDestroyed) {
                            dispatchTermuxStart(userInitiated = false)
                        }
                    }
                }
            } finally {
                autoStartInFlight.set(false)
            }
        }, "spool-termux-probe").start()
    }

    private fun isLocalSpoolListening(): Boolean {
        return try {
            Socket().use { socket ->
                socket.connect(InetSocketAddress("127.0.0.1", LOCAL_SPOOL_PORT), 250)
            }
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun requestStartTermuxSandbox() {
        if (!isTermuxInstalled()) {
            showToast("Install Termux (GitHub / F-Droid) to run Spool on this phone.")
            openExternalUrl(TERMUX_RELEASES_URL)
            return
        }
        if (!hasTermuxRunCommandService()) {
            showToast(
                "Google Play Termux removes RUN_COMMAND auto-start. Use GitHub/F-Droid Termux for 1-tap start, or run 'spool serve' inside Termux.",
            )
            openTermuxApp()
            return
        }
        if (!hasTermuxPermission()) {
            pendingStartAfterPermission = true
            requestPermissions(arrayOf(TERMUX_RUN_PERMISSION), REQUEST_TERMUX_PERMISSION)
            return
        }
        if (!isTermuxBatteryUnrestricted()) {
            showToast("Tip: set Termux Battery to Unrestricted so Android does not block background downloads.")
        }
        dispatchTermuxStart(userInitiated = true)
    }

    private fun dispatchTermuxStart(userInitiated: Boolean) {
        val intent = Intent(TERMUX_RUN_ACTION).apply {
            component = ComponentName(TERMUX_PACKAGE, TERMUX_RUN_SERVICE)
            putExtra(EXTRA_COMMAND_PATH, TERMUX_BASH_PATH)
            putExtra(EXTRA_ARGUMENTS, arrayOf("-lc", START_SERVER_SCRIPT))
            putExtra(EXTRA_WORKDIR, TERMUX_HOME)
            putExtra(EXTRA_BACKGROUND, true)
        }
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(intent)
            } else {
                startService(intent)
            }
            if (userInitiated) {
                showToast("Starting local Spool sandbox in Termux...")
            }
        } catch (err: SecurityException) {
            Log.w(TAG, "Termux RUN_COMMAND rejected: ${err.message}")
            if (userInitiated) {
                showToast("Run the setup command in Termux first to enable allow-external-apps=true.")
            }
        } catch (err: Exception) {
            Log.w(TAG, "Failed to invoke Termux RUN_COMMAND: ${err.message}")
            if (userInitiated) {
                showToast("Could not start Termux (${err.javaClass.simpleName}). Open Termux once first.")
            }
        }
    }

    private fun openTermuxApp() {
        val launch = packageManager.getLaunchIntentForPackage(TERMUX_PACKAGE)
        if (launch != null) {
            try {
                super.startActivity(launch)
            } catch (_: ActivityNotFoundException) {
                openExternalUrl(TERMUX_RELEASES_URL)
            }
        } else {
            showToast("Termux is not installed. Opening Termux releases...")
            openExternalUrl(TERMUX_RELEASES_URL)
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

    private fun showToast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_LONG).show()
    }

    companion object {
        private const val TAG = "SpoolActivity"
        private const val INTERNAL_HOST = "spool-local.invalid"
        private const val LOCAL_SPOOL_PORT = 7780
        private const val REQUEST_TERMUX_PERMISSION = 0x5350
        private const val TERMUX_PACKAGE = "com.termux"
        private const val TERMUX_RUN_SERVICE = "com.termux.app.RunCommandService"
        private const val TERMUX_RUN_ACTION = "com.termux.RUN_COMMAND"
        private const val TERMUX_RUN_PERMISSION = "com.termux.permission.RUN_COMMAND"
        private const val EXTRA_COMMAND_PATH = "com.termux.RUN_COMMAND_PATH"
        private const val EXTRA_ARGUMENTS = "com.termux.RUN_COMMAND_ARGUMENTS"
        private const val EXTRA_WORKDIR = "com.termux.RUN_COMMAND_WORKDIR"
        private const val EXTRA_BACKGROUND = "com.termux.RUN_COMMAND_BACKGROUND"
        private const val TERMUX_BASH_PATH = "/data/data/com.termux/files/usr/bin/bash"
        private const val TERMUX_HOME = "/data/data/com.termux/files/home"
        private const val TERMUX_RELEASES_URL = "https://github.com/termux/termux-app/releases"

        // Keep `spool serve` attached to TermuxService's background task (`exec`, never `nohup &`)
        // so Android 15/16 keeps Termux's foreground service and outbound networking active and
        // stops `spool serve` cleanly when Termux exits.
        private const val START_SERVER_SCRIPT =
            "export PATH=\"/data/data/com.termux/files/usr/bin:\$HOME/.local/bin:\$PATH\"; " +
                "command -v spool >/dev/null 2>&1 || exit 127; " +
                "pgrep -f \"spool.*serve\" >/dev/null 2>&1 && exit 0; " +
                "command -v termux-wake-lock >/dev/null 2>&1 && termux-wake-lock >/dev/null 2>&1 || true; " +
                "exec spool serve --bind 127.0.0.1:7780 >> \"\$HOME/.spool-serve.log\" 2>&1 </dev/null"
    }
}
