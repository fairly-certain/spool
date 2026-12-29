package dev.fairlycertain.spool

import android.content.Context
import android.util.Log
import java.io.BufferedInputStream
import java.io.Closeable
import java.io.OutputStream
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketTimeoutException
import java.security.MessageDigest
import java.security.SecureRandom
import java.util.Locale
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Ephemeral `127.0.0.1` HTTP server that hands `assets/spool-cli/spool` to Termux once over
 * loopback using a 32-byte random bearer token verified in constant time.
 *
 * Always call [close] in a `finally` block so sockets and threads are never leaked.
 */
internal class SpoolAssetLoopbackServer(
    context: Context,
    private val assetPath: String = TermuxHostStatusStore.ASSET_SPOOL_BIN,
    private val timeoutMs: Long = DEFAULT_TIMEOUT_MS,
) : Closeable {

    private val appContext = context.applicationContext
    private val closed = AtomicBoolean(false)
    private val activeClient = AtomicReference<Socket?>(null)
    private val expectedAuthBytes: ByteArray
    private val serverSocket: ServerSocket
    private val workerThread: Thread
    private val contentLength: Long

    val port: Int
    val token: String

    init {
        contentLength = measureAssetLength(appContext, assetPath)
        token = generateTokenHex(TOKEN_BYTES)
        expectedAuthBytes = "Bearer $token".toByteArray(Charsets.UTF_8)

        serverSocket = ServerSocket(0, BACKLOG, InetAddress.getByName("127.0.0.1"))
        port = serverSocket.localPort
        serverSocket.soTimeout = ACCEPT_SLICE_MS

        workerThread = Thread({ serveLoop() }, "spool-asset-loopback").apply {
            isDaemon = true
            start()
        }
    }

    val url: String
        get() = "http://127.0.0.1:$port$SERVE_PATH"

    override fun close() {
        if (!closed.compareAndSet(false, true)) {
            return
        }
        try {
            serverSocket.close()
        } catch (_: Exception) {
            // Ignore close races.
        }
        closeActiveClient()
        try {
            if (Thread.currentThread() !== workerThread) {
                workerThread.join(1_000L)
            }
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
    }

    private fun closeActiveClient() {
        val client = activeClient.getAndSet(null) ?: return
        try {
            client.close()
        } catch (_: Exception) {
            // Ignore close races.
        }
    }

    private fun remainingTimeoutMs(deadlineNs: Long): Long {
        val remainingNs = deadlineNs - System.nanoTime()
        return if (remainingNs <= 0L) 0L else TimeUnit.NANOSECONDS.toMillis(remainingNs).coerceAtLeast(1L)
    }

    private fun serveLoop() {
        val deadlineNs = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)
        try {
            while (!closed.get()) {
                val remainingMs = remainingTimeoutMs(deadlineNs)
                if (remainingMs <= 0L) {
                    break
                }
                try {
                    serverSocket.soTimeout = remainingMs.coerceAtMost(ACCEPT_SLICE_MS.toLong()).toInt()
                } catch (_: Exception) {
                    break
                }
                val client: Socket = try {
                    serverSocket.accept()
                } catch (_: SocketTimeoutException) {
                    continue
                } catch (_: Exception) {
                    break
                }

                activeClient.set(client)
                val served = try {
                    if (closed.get()) {
                        true
                    } else {
                        handleClient(client, deadlineNs)
                    }
                } catch (err: Exception) {
                    if (!closed.get()) {
                        Log.w(TAG, "Loopback asset transfer failed: ${err.message}")
                    }
                    true
                } finally {
                    activeClient.compareAndSet(client, null)
                    try {
                        client.close()
                    } catch (_: Exception) {
                        // Ignore close errors.
                    }
                }
                if (served) {
                    break
                }
            }
        } finally {
            closed.set(true)
            closeActiveClient()
            try {
                serverSocket.close()
            } catch (_: Exception) {
                // Ignore close races.
            }
        }
    }

    /**
     * Returns `true` when the server should stop (authorized transfer attempted or finished).
     */
    private fun handleClient(client: Socket, deadlineNs: Long): Boolean {
        val initialRemainingMs = remainingTimeoutMs(deadlineNs)
        if (initialRemainingMs <= 0L) {
            return true
        }
        client.soTimeout = initialRemainingMs.coerceAtMost(CLIENT_READ_TIMEOUT_MS.toLong()).toInt()
        val input = BufferedInputStream(client.getInputStream())
        val output = client.getOutputStream()

        val requestLine = readBoundedLine(input, MAX_LINE_BYTES) ?: return false
        val parts = requestLine.split(' ')
        if (parts.size < 2) {
            writeSimpleResponse(output, 400, "Bad Request")
            return false
        }
        val method = parts[0]
        val path = parts[1].substringBefore('?')

        var authHeader: String? = null
        var headerCount = 0
        while (true) {
            val headerRemainingMs = remainingTimeoutMs(deadlineNs)
            if (headerRemainingMs <= 0L) {
                return true
            }
            client.soTimeout = headerRemainingMs.coerceAtMost(CLIENT_READ_TIMEOUT_MS.toLong()).toInt()
            val line = readBoundedLine(input, MAX_LINE_BYTES) ?: break
            if (line.isEmpty()) break
            headerCount += 1
            if (headerCount > MAX_HEADERS) {
                writeSimpleResponse(output, 431, "Request Header Fields Too Large")
                return false
            }
            val colon = line.indexOf(':')
            if (colon <= 0) continue
            val name = line.substring(0, colon).trim().lowercase(Locale.ROOT)
            if (name == "authorization") {
                authHeader = line.substring(colon + 1).trim()
            }
        }

        if (method != "GET") {
            writeSimpleResponse(output, 405, "Method Not Allowed")
            return false
        }
        if (path != SERVE_PATH) {
            writeSimpleResponse(output, 404, "Not Found")
            return false
        }

        val actualAuthBytes = authHeader?.toByteArray(Charsets.UTF_8) ?: ByteArray(0)
        if (!MessageDigest.isEqual(actualAuthBytes, expectedAuthBytes)) {
            writeSimpleResponse(output, 401, "Unauthorized")
            return false
        }

        if (closed.get() || remainingTimeoutMs(deadlineNs) <= 0L) {
            return true
        }

        appContext.assets.open(assetPath).use { assetStream ->
            val headers = (
                "HTTP/1.1 200 OK\r\n" +
                    "Content-Type: application/octet-stream\r\n" +
                    "Content-Length: $contentLength\r\n" +
                    "Cache-Control: no-store\r\n" +
                    "Connection: close\r\n" +
                    "\r\n"
                ).toByteArray(Charsets.US_ASCII)
            output.write(headers)

            val buffer = ByteArray(COPY_BUFFER_BYTES)
            var sent = 0L
            while (!closed.get()) {
                if (remainingTimeoutMs(deadlineNs) <= 0L) {
                    Log.w(TAG, "Loopback asset transfer hit deadline after $sent of $contentLength bytes")
                    break
                }
                val read = assetStream.read(buffer)
                if (read < 0) break
                if (closed.get() || remainingTimeoutMs(deadlineNs) <= 0L) {
                    Log.w(TAG, "Loopback asset transfer aborted after $sent of $contentLength bytes")
                    break
                }
                output.write(buffer, 0, read)
                sent += read
            }
            if (!closed.get() && remainingTimeoutMs(deadlineNs) > 0L) {
                output.flush()
            }
            if (sent != contentLength) {
                Log.w(TAG, "Loopback asset transfer truncated: sent $sent of $contentLength bytes")
            }
        }
        return true
    }

    private fun readBoundedLine(input: BufferedInputStream, maxBytes: Int): String? {
        val buf = ByteArray(maxBytes)
        var count = 0
        while (true) {
            val b = input.read()
            if (b < 0) {
                return if (count == 0) null else String(buf, 0, count, Charsets.ISO_8859_1)
            }
            if (b == '\n'.code) {
                val len = if (count > 0 && buf[count - 1] == '\r'.code.toByte()) count - 1 else count
                return String(buf, 0, len, Charsets.ISO_8859_1)
            }
            if (count >= maxBytes) {
                return null
            }
            buf[count++] = b.toByte()
        }
    }

    private fun writeSimpleResponse(output: OutputStream, code: Int, reason: String) {
        val body = "$reason\n".toByteArray(Charsets.US_ASCII)
        val response = (
            "HTTP/1.1 $code $reason\r\n" +
                "Content-Type: text/plain\r\n" +
                "Content-Length: ${body.size}\r\n" +
                "Connection: close\r\n" +
                "\r\n"
            ).toByteArray(Charsets.US_ASCII)
        output.write(response)
        output.write(body)
        output.flush()
    }

    companion object {
        private const val TAG = "SpoolAssetLoopback"
        private const val SERVE_PATH = "/spool"
        private const val BACKLOG = 4
        private const val TOKEN_BYTES = 32
        private const val DEFAULT_TIMEOUT_MS = 45_000L
        private const val ACCEPT_SLICE_MS = 500
        private const val CLIENT_READ_TIMEOUT_MS = 5_000
        private const val MAX_LINE_BYTES = 4_096
        private const val MAX_HEADERS = 64
        private const val COPY_BUFFER_BYTES = 64 * 1024

        private fun generateTokenHex(byteCount: Int): String {
            val bytes = ByteArray(byteCount)
            SecureRandom().nextBytes(bytes)
            val hex = CharArray(bytes.size * 2)
            val digits = "0123456789abcdef"
            for (i in bytes.indices) {
                val v = bytes[i].toInt() and 0xFF
                hex[i * 2] = digits[v ushr 4]
                hex[i * 2 + 1] = digits[v and 0x0F]
            }
            return String(hex)
        }

        private fun measureAssetLength(context: Context, assetPath: String): Long {
            val assets = context.assets
            // Fast path when the APK stores the binary uncompressed.
            try {
                assets.openFd(assetPath).use { afd ->
                    if (afd.length >= 0L) {
                        return afd.length
                    }
                }
            } catch (_: Exception) {
                // Compressed assets cannot be opened via openFd; stream once to compute exact length.
            }
            return assets.open(assetPath).use { stream ->
                val buf = ByteArray(COPY_BUFFER_BYTES)
                var total = 0L
                while (true) {
                    val read = stream.read(buf)
                    if (read < 0) break
                    total += read
                }
                total
            }
        }
    }
}
