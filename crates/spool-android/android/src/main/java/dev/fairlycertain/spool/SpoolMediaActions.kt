package dev.fairlycertain.spool

import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.util.Log
import android.widget.Toast
import java.io.File
import java.io.FileInputStream
import java.io.IOException

/**
 * Handles internal `/media/save` (MediaStore export) and `/media/open` (`ACTION_VIEW` chooser
 * backed by [SpoolMediaProvider]) actions triggered by the Rune UI.
 */
internal object SpoolMediaActions {
    private const val TAG = "SpoolMediaActions"
    private const val COPY_BUFFER_BYTES = 64 * 1024
    private const val MAX_ERROR_LEN = 240
    private const val MAX_DISPLAY_NAME_LEN = 180
    private const val SPOOL_FOLDER = "Spool"
    private const val LEGACY_ANDROID_SAVE_ERROR = "Use Share to save files on Android 8–9."

    private val mainHandler = Handler(Looper.getMainLooper())

    private data class MediaDestination(
        val relativePath: String,
        val isVideo: Boolean,
        val isAudio: Boolean,
    )

    fun saveExportToMediaStore(
        context: Context,
        fileParam: String?,
        titleParam: String?,
        mimeParam: String?,
    ) {
        val appContext = context.applicationContext
        Thread({
            val exportFile = SpoolMediaProvider.resolveExportFile(appContext, fileParam)
            if (exportFile == null) {
                recordSaveFailure(
                    appContext,
                    fileName = fileParam?.take(MAX_DISPLAY_NAME_LEN),
                    error = "Export file not found.",
                )
                postToast(appContext, "Export file not found.")
                return@Thread
            }

            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                recordSaveFailure(
                    appContext,
                    fileName = exportFile.name,
                    error = LEGACY_ANDROID_SAVE_ERROR,
                )
                postToast(appContext, LEGACY_ANDROID_SAVE_ERROR)
                return@Thread
            }

            val mime = SpoolMediaProvider.resolveMimeType(exportFile.name, mimeParam)
            val destination = destinationForMime(mime)
            val displayName = buildDisplayName(exportFile.name, titleParam)
            val title = buildTitle(exportFile.name, titleParam)

            try {
                saveViaMediaStore(appContext, exportFile, displayName, title, mime, destination)
                recordSaveSuccess(appContext, exportFile.name, destination.relativePath)
                postToast(appContext, "Saved to ${destination.relativePath}")
            } catch (err: Exception) {
                val message = err.message?.trim().takeUnless { it.isNullOrEmpty() }
                    ?: "Could not save media."
                Log.w(TAG, "Failed to save export to ${destination.relativePath}: $message")
                recordSaveFailure(appContext, exportFile.name, message)
                postToast(appContext, "Save failed: $message")
            }
        }, "spool-media-save").start()
    }

    fun openExportWithChooser(
        context: Context,
        fileParam: String?,
        mimeParam: String?,
        launch: (Intent) -> Unit,
    ) {
        val exportFile = SpoolMediaProvider.resolveExportFile(context, fileParam)
        if (exportFile == null) {
            Toast.makeText(context, "Export file not found.", Toast.LENGTH_LONG).show()
            return
        }
        val mime = SpoolMediaProvider.resolveMimeType(exportFile.name, mimeParam)
        val uri = SpoolMediaProvider.buildExportUri(exportFile.name)
        val viewIntent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, mime)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            clipData = ClipData.newRawUri(exportFile.name, uri)
        }
        val chooser = Intent.createChooser(viewIntent, "Open with").apply {
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        try {
            launch(chooser)
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(
                context,
                "No compatible app installed to open this file.",
                Toast.LENGTH_LONG,
            ).show()
        } catch (_: Exception) {
            Toast.makeText(
                context,
                "Could not open this file in another app.",
                Toast.LENGTH_LONG,
            ).show()
        }
    }

    private fun destinationForMime(mime: String): MediaDestination {
        return when {
            mime.startsWith("video/") -> MediaDestination(
                relativePath = "Movies/$SPOOL_FOLDER",
                isVideo = true,
                isAudio = false,
            )
            mime.startsWith("audio/") -> MediaDestination(
                relativePath = "Music/$SPOOL_FOLDER",
                isVideo = false,
                isAudio = true,
            )
            else -> MediaDestination(
                relativePath = "Downloads/$SPOOL_FOLDER",
                isVideo = false,
                isAudio = false,
            )
        }
    }

    private fun saveViaMediaStore(
        context: Context,
        sourceFile: File,
        displayName: String,
        title: String,
        mime: String,
        destination: MediaDestination,
    ) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            throw IOException("MediaStore scoped storage requires Android 10 or newer.")
        }
        val collection: Uri = when {
            destination.isVideo -> MediaStore.Video.Media.EXTERNAL_CONTENT_URI
            destination.isAudio -> MediaStore.Audio.Media.EXTERNAL_CONTENT_URI
            else -> MediaStore.Downloads.EXTERNAL_CONTENT_URI
        }
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, displayName)
            put(MediaStore.MediaColumns.MIME_TYPE, mime)
            put(MediaStore.MediaColumns.RELATIVE_PATH, destination.relativePath)
            put(MediaStore.MediaColumns.IS_PENDING, 1)
            if (destination.isVideo || destination.isAudio) {
                put(MediaStore.MediaColumns.TITLE, title)
            }
        }
        val resolver = context.contentResolver
        val itemUri = resolver.insert(collection, values)
            ?: throw IOException("MediaStore rejected insert for ${destination.relativePath}.")
        try {
            val outStream = resolver.openOutputStream(itemUri)
                ?: throw IOException("Could not open MediaStore output stream.")
            outStream.use { out ->
                FileInputStream(sourceFile).use { input ->
                    val buffer = ByteArray(COPY_BUFFER_BYTES)
                    while (true) {
                        val read = input.read(buffer)
                        if (read < 0) break
                        out.write(buffer, 0, read)
                    }
                    out.flush()
                }
            }
            val completeValues = ContentValues().apply {
                put(MediaStore.MediaColumns.IS_PENDING, 0)
            }
            val updated = resolver.update(itemUri, completeValues, null, null)
            if (updated <= 0) {
                throw IOException("Could not finalize saved file in MediaStore.")
            }
        } catch (err: Exception) {
            try {
                resolver.delete(itemUri, null, null)
            } catch (_: Exception) {
                // Best-effort cleanup of the pending row.
            }
            throw err
        }
    }

    private fun buildDisplayName(sourceName: String, titleParam: String?): String {
        val sanitizedTitle = sanitizeTitle(titleParam) ?: return sourceName
        val dot = sourceName.lastIndexOf('.')
        val ext = if (dot >= 0 && dot < sourceName.length - 1) {
            sourceName.substring(dot)
        } else {
            ""
        }
        val maxStemLen = (MAX_DISPLAY_NAME_LEN - ext.length).coerceAtLeast(16)
        val stem = if (ext.isNotEmpty() && sanitizedTitle.endsWith(ext, ignoreCase = true)) {
            sanitizedTitle.substring(0, sanitizedTitle.length - ext.length)
        } else {
            sanitizedTitle
        }.trim().take(maxStemLen).trimEnd('.')
        return if (stem.isEmpty()) sourceName else "$stem$ext"
    }

    private fun buildTitle(sourceName: String, titleParam: String?): String {
        sanitizeTitle(titleParam)?.let { return it }
        val dot = sourceName.lastIndexOf('.')
        return if (dot > 0) sourceName.substring(0, dot) else sourceName
    }

    private fun sanitizeTitle(raw: String?): String? {
        if (raw.isNullOrBlank()) {
            return null
        }
        val cleaned = buildString(raw.length) {
            for (ch in raw.trim()) {
                when {
                    ch < ' ' || ch == '\u007f' -> continue
                    ch == '/' || ch == '\\' || ch == ':' || ch == '*' || ch == '?' ||
                        ch == '"' || ch == '<' || ch == '>' || ch == '|' -> append('_')
                    else -> append(ch)
                }
            }
        }.trim().trimStart('.').replace("..", "_")
        return cleaned.take(MAX_DISPLAY_NAME_LEN).trim().takeIf { it.isNotEmpty() }
    }

    private fun recordSaveSuccess(context: Context, fileName: String, destination: String) {
        TermuxHostStatusStore.update(context) { prev ->
            prev.copy(
                lastMediaSave = LastMediaSaveSnapshot(
                    seq = prev.lastMediaSave.seq + 1L,
                    fileName = fileName,
                    ok = true,
                    destination = destination,
                    error = null,
                ),
            )
        }
    }

    private fun recordSaveFailure(context: Context, fileName: String?, error: String) {
        val clipped = error.take(MAX_ERROR_LEN)
        TermuxHostStatusStore.update(context) { prev ->
            prev.copy(
                lastMediaSave = LastMediaSaveSnapshot(
                    seq = prev.lastMediaSave.seq + 1L,
                    fileName = fileName,
                    ok = false,
                    destination = null,
                    error = clipped,
                ),
            )
        }
    }

    private fun postToast(context: Context, message: String) {
        mainHandler.post {
            Toast.makeText(context, message, Toast.LENGTH_LONG).show()
        }
    }
}
