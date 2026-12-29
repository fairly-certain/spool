package dev.fairlycertain.spool

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import java.io.File
import java.io.FileNotFoundException
import java.util.Locale

/**
 * Read-only [ContentProvider] exposing exported media strictly inside `filesDir/exports/`
 * to external apps via `content://dev.fairlycertain.spool.media/exports/<basename>`.
 */
class SpoolMediaProvider : ContentProvider() {

    override fun onCreate(): Boolean = true

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? {
        val file = resolveUriToFile(uri) ?: return null
        val columns = if (!projection.isNullOrEmpty()) {
            projection
        } else {
            DEFAULT_PROJECTION
        }
        val row = arrayOfNulls<Any?>(columns.size)
        for (i in columns.indices) {
            when (columns[i]) {
                OpenableColumns.DISPLAY_NAME -> row[i] = file.name
                OpenableColumns.SIZE -> row[i] = file.length()
            }
        }
        return MatrixCursor(columns, 1).apply {
            addRow(row)
        }
    }

    override fun getType(uri: Uri): String? {
        val file = resolveUriToFile(uri) ?: return null
        return resolveMimeType(file.name)
    }

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        if (mode != "r") {
            throw SecurityException("SpoolMediaProvider only allows read-only access")
        }
        val file = resolveUriToFile(uri)
            ?: throw FileNotFoundException("Export file not found or disallowed")
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    override fun insert(uri: Uri, values: ContentValues?): Uri? {
        throw UnsupportedOperationException("SpoolMediaProvider is read-only")
    }

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int {
        throw UnsupportedOperationException("SpoolMediaProvider is read-only")
    }

    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int {
        throw UnsupportedOperationException("SpoolMediaProvider is read-only")
    }

    private fun resolveUriToFile(uri: Uri): File? {
        if (uri.authority != AUTHORITY) {
            return null
        }
        val encodedPath = uri.encodedPath ?: return null
        val lowerEncoded = encodedPath.lowercase(Locale.ROOT)
        if (
            lowerEncoded.contains("%2f") ||
            lowerEncoded.contains("%5c") ||
            lowerEncoded.contains("%00")
        ) {
            return null
        }
        val segments = uri.pathSegments ?: return null
        if (segments.size != 2 || segments[0] != EXPORTS_DIR_NAME) {
            return null
        }
        val ctx = context ?: return null
        return resolveExportFile(ctx, segments[1])
    }

    companion object {
        const val AUTHORITY = "dev.fairlycertain.spool.media"
        const val EXPORTS_DIR_NAME = "exports"
        private const val FALLBACK_MIME = "application/octet-stream"

        private val DEFAULT_PROJECTION = arrayOf(
            OpenableColumns.DISPLAY_NAME,
            OpenableColumns.SIZE,
        )

        private val EXPLICIT_MIME_BY_EXT = mapOf(
            "mp4" to "video/mp4",
            "mkv" to "video/x-matroska",
            "webm" to "video/webm",
            "m4a" to "audio/mp4",
            "mp3" to "audio/mpeg",
            "opus" to "audio/opus",
            "wav" to "audio/wav",
        )

        private val MIME_PATTERN = Regex("^[a-z0-9][a-z0-9!#\$&^_.+-]*/[a-z0-9][a-z0-9!#\$&^_.+-]*$")

        fun buildExportUri(basename: String): Uri {
            return Uri.parse("content://$AUTHORITY/$EXPORTS_DIR_NAME/${Uri.encode(basename)}")
        }

        fun resolveExportFile(context: Context, basename: String?): File? {
            if (basename.isNullOrBlank()) {
                return null
            }
            if (
                basename.contains('/') ||
                basename.contains('\\') ||
                basename.contains("..") ||
                basename.contains('\u0000') ||
                basename.startsWith('.')
            ) {
                return null
            }
            return try {
                val exportsDir = File(context.filesDir, EXPORTS_DIR_NAME)
                val canonicalExports = exportsDir.canonicalFile
                val canonicalTarget = File(canonicalExports, basename).canonicalFile
                if (canonicalTarget.parentFile == canonicalExports && canonicalTarget.isFile) {
                    canonicalTarget
                } else {
                    null
                }
            } catch (_: Exception) {
                null
            }
        }

        fun resolveMimeType(fileName: String, hintMime: String? = null): String {
            val normalizedHint = hintMime?.trim()?.lowercase(Locale.ROOT)
            if (
                normalizedHint != null &&
                normalizedHint != FALLBACK_MIME &&
                !normalizedHint.endsWith("/*") &&
                MIME_PATTERN.matches(normalizedHint)
            ) {
                return normalizedHint
            }
            val dot = fileName.lastIndexOf('.')
            if (dot >= 0 && dot < fileName.length - 1) {
                val ext = fileName.substring(dot + 1).lowercase(Locale.ROOT)
                EXPLICIT_MIME_BY_EXT[ext]?.let { return it }
                MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)?.let { mapped ->
                    if (mapped.isNotBlank()) {
                        return mapped
                    }
                }
            }
            return FALLBACK_MIME
        }
    }
}
