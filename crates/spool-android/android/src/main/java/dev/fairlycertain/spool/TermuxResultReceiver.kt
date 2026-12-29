package dev.fairlycertain.spool

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Log
import java.security.SecureRandom

internal data class TermuxCommandResult(
    val requestId: Int,
    val kind: String,
    val stepWire: String?,
    val exitCode: Int?,
    val stdout: String,
    val stderr: String,
    val err: Int,
    val errmsg: String,
) {
    fun conciseError(): String {
        val parts = ArrayList<String>(3)
        if (errmsg.isNotBlank()) parts.add(errmsg.trim())
        val errLine = stderr.lineSequence().map { it.trim() }.lastOrNull { it.isNotEmpty() }
        if (errLine != null) parts.add(errLine)
        val outLine = stdout.lineSequence().map { it.trim() }.lastOrNull { it.isNotEmpty() }
        if (parts.isEmpty() && outLine != null) parts.add(outLine)
        val summary = if (parts.isEmpty()) {
            when {
                exitCode != null -> "Command exited with code $exitCode."
                err != 0 -> "Termux error code $err."
                else -> "Command failed."
            }
        } else {
            parts.joinToString(" | ")
        }
        return if (summary.length > 400) summary.take(397) + "..." else summary
    }
}

/**
 * Explicit non-exported [BroadcastReceiver] receiving Termux `RUN_COMMAND` results via a mutable
 * [android.app.PendingIntent].
 *
 * Reads Termux's actual `EXTRA_PLUGIN_RESULT_BUNDLE = "result"` key first and falls back to
 * `"com.termux.RUN_COMMAND_RESULT_BUNDLE"` so results work across Termux releases.
 */
class TermuxResultReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent?) {
        if (intent == null || intent.action != ACTION_TERMUX_RESULT) {
            return
        }
        val data = intent.data
        val segments = data?.pathSegments
        if (data == null ||
            data.scheme != CALLBACK_URI_SCHEME ||
            data.host != CALLBACK_URI_HOST ||
            segments == null ||
            segments.size != 4
        ) {
            Log.d(TAG, "Ignoring Termux callback with invalid URI")
            return
        }
        val token = intent.getStringExtra(EXTRA_CALLBACK_TOKEN)
        if (token == null || token != processToken || segments[0] != processToken) {
            Log.d(TAG, "Ignoring stale or unmatched Termux callback")
            return
        }
        val requestId = intent.getIntExtra(EXTRA_CALLBACK_REQUEST_ID, -1)
        if (requestId < 0 || segments[1] != requestId.toString()) {
            Log.d(TAG, "Ignoring Termux callback with mismatched requestId")
            return
        }
        val kind = intent.getStringExtra(EXTRA_CALLBACK_KIND) ?: return
        if (kind.isBlank() || segments[2] != kind) {
            Log.d(TAG, "Ignoring Termux callback with mismatched kind")
            return
        }
        val stepWire = intent.getStringExtra(EXTRA_CALLBACK_STEP)
        val expectedStepSegment = stepWire?.takeIf { it.isNotBlank() } ?: CALLBACK_STEP_NONE
        if (segments[3] != expectedStepSegment) {
            Log.d(TAG, "Ignoring Termux callback with mismatched step")
            return
        }

        val resultBundle: Bundle? = intent.getBundleExtra(EXTRA_RESULT_BUNDLE)
            ?: intent.getBundleExtra(EXTRA_RESULT_BUNDLE_COMPAT)

        val exitCode: Int? = when {
            resultBundle != null && resultBundle.containsKey("exitCode") ->
                resultBundle.getInt("exitCode", -1)
            resultBundle != null && resultBundle.containsKey("exit_code") ->
                resultBundle.getInt("exit_code", -1)
            else -> null
        }
        val stdout = resultBundle?.getString("stdout") ?: intent.getStringExtra("stdout") ?: ""
        val stderr = resultBundle?.getString("stderr") ?: intent.getStringExtra("stderr") ?: ""
        val err = when {
            resultBundle != null && resultBundle.containsKey("err") ->
                resultBundle.getInt("err", 0)
            else -> 0
        }
        val errmsg = resultBundle?.getString("errmsg") ?: ""

        val result = TermuxCommandResult(
            requestId = requestId,
            kind = kind,
            stepWire = stepWire,
            exitCode = exitCode,
            stdout = stdout,
            stderr = stderr,
            err = err,
            errmsg = errmsg,
        )
        TermuxBootstrapManager.onCommandResult(context.applicationContext, result)
    }

    companion object {
        private const val TAG = "TermuxResultReceiver"
        const val CALLBACK_URI_SCHEME = "spool-termux"
        const val CALLBACK_URI_HOST = "callback"
        const val CALLBACK_STEP_NONE = "none"
        const val ACTION_TERMUX_RESULT = "dev.fairlycertain.spool.ACTION_TERMUX_RESULT"
        const val EXTRA_CALLBACK_TOKEN = "dev.fairlycertain.spool.CALLBACK_TOKEN"
        const val EXTRA_CALLBACK_REQUEST_ID = "dev.fairlycertain.spool.CALLBACK_REQUEST_ID"
        const val EXTRA_CALLBACK_KIND = "dev.fairlycertain.spool.CALLBACK_KIND"
        const val EXTRA_CALLBACK_STEP = "dev.fairlycertain.spool.CALLBACK_STEP"

        // Termux's actual `TermuxConstants.TERMUX_APP.TERMUX_SERVICE.EXTRA_PLUGIN_RESULT_BUNDLE` is "result".
        private const val EXTRA_RESULT_BUNDLE = "result"
        private const val EXTRA_RESULT_BUNDLE_COMPAT = "com.termux.RUN_COMMAND_RESULT_BUNDLE"

        val processToken: String by lazy {
            val bytes = ByteArray(16)
            SecureRandom().nextBytes(bytes)
            val hex = CharArray(bytes.size * 2)
            val digits = "0123456789abcdef"
            for (i in bytes.indices) {
                val v = bytes[i].toInt() and 0xFF
                hex[i * 2] = digits[v ushr 4]
                hex[i * 2 + 1] = digits[v and 0x0F]
            }
            String(hex)
        }
    }
}
