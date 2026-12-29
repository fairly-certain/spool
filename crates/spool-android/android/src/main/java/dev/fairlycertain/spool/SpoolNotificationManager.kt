package dev.fairlycertain.spool

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.drawable.Icon
import android.net.Uri
import android.os.Build
import android.util.Log

/**
 * Pure Android framework (API 26+) notification helper for download progress and completed grabs.
 *
 * Uses [PendingIntent.getActivity] targeting [SpoolActivity] directly so action buttons comply
 * with Android 12+ notification trampoline restrictions without needing AndroidX or receivers.
 */
internal object SpoolNotificationManager {
    private const val TAG = "SpoolNotifications"

    const val CHANNEL_DOWNLOADS = "spool_downloads"
    const val CHANNEL_COMPLETED = "spool_completed"

    const val ACTION_CANCEL = "cancel"
    const val ACTION_PLAY = "play"
    const val ACTION_CLIP = "clip"
    const val ACTION_SHARE = "share"
    const val ACTION_OPEN_QUEUE = "open_queue"

    val VALID_ACTIONS: Set<String> = setOf(
        ACTION_CANCEL,
        ACTION_PLAY,
        ACTION_CLIP,
        ACTION_SHARE,
        ACTION_OPEN_QUEUE,
    )

    const val EXTRA_NOTIF_ACTION = "dev.fairlycertain.spool.EXTRA_NOTIF_ACTION"
    const val EXTRA_NOTIF_PROFILE_ID = "dev.fairlycertain.spool.EXTRA_NOTIF_PROFILE_ID"
    const val EXTRA_NOTIF_JOB_ID = "dev.fairlycertain.spool.EXTRA_NOTIF_JOB_ID"
    const val EXTRA_NOTIF_MEDIA_ID = "dev.fairlycertain.spool.EXTRA_NOTIF_MEDIA_ID"
    const val EXTRA_NOTIF_TAG = "dev.fairlycertain.spool.EXTRA_NOTIF_TAG"
    const val EXTRA_NOTIF_ID = "dev.fairlycertain.spool.EXTRA_NOTIF_ID"

    const val PROGRESS_ID = 1001
    const val COMPLETE_ID = 1002

    private const val DEFAULT_PROFILE = "local"
    private const val PROGRESS_TAG_PREFIX = "spool:progress:"
    private const val COMPLETE_TAG_PREFIX = "spool:complete:"

    private const val REQ_CODE_OPEN_PROGRESS = 0
    private const val REQ_CODE_CANCEL = 1
    private const val REQ_CODE_OPEN_COMPLETE = 2
    private const val REQ_CODE_PLAY = 3
    private const val REQ_CODE_CLIP = 4
    private const val REQ_CODE_SHARE = 5
    private const val REQ_CODE_OPEN_QUEUE = 6

    fun areNotificationsPermitted(context: Context): Boolean {
        val nm = context.getSystemService(NotificationManager::class.java) ?: return false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val runtimeGranted =
                context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
                    PackageManager.PERMISSION_GRANTED
            if (!runtimeGranted) {
                return false
            }
        }
        return try {
            nm.areNotificationsEnabled()
        } catch (_: Exception) {
            false
        }
    }

    fun showProgress(
        context: Context,
        profileId: String?,
        jobId: String,
        title: String,
        percent: Int?,
        stage: String?,
    ) {
        val cleanJobId = jobId.trim()
        if (cleanJobId.isEmpty() || !areNotificationsPermitted(context)) {
            return
        }
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        ensureChannels(nm)

        val safeProfile = safeProfileId(profileId)
        val tag = progressTag(safeProfile, cleanJobId)
        val clampedPercent = percent?.takeIf { it in 0..100 }
        val cleanTitle = title.trim().ifEmpty { "Downloading..." }
        val contentText = stage?.trim()?.takeIf { it.isNotEmpty() }
            ?: if (clampedPercent != null) "$clampedPercent%" else "Working..."

        val openIntent = Intent(context, SpoolActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or
                Intent.FLAG_ACTIVITY_CLEAR_TOP or
                Intent.FLAG_ACTIVITY_NEW_TASK
            data = Uri.parse("spool-notif://progress/${Uri.encode(safeProfile)}/${Uri.encode(cleanJobId)}")
            putExtra(EXTRA_NOTIF_PROFILE_ID, safeProfile)
            putExtra(EXTRA_NOTIF_TAG, tag)
        }
        val openPendingIntent = PendingIntent.getActivity(
            context,
            requestCodeFor(safeProfile, cleanJobId, REQ_CODE_OPEN_PROGRESS),
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val cancelIntent = buildActionIntent(
            context = context,
            kind = ACTION_CANCEL,
            profileId = safeProfile,
            jobId = cleanJobId,
            mediaId = null,
            tag = tag,
            notifId = PROGRESS_ID,
            uriPath = "spool-notif://cancel/${Uri.encode(safeProfile)}/${Uri.encode(cleanJobId)}",
        )
        val cancelPendingIntent = PendingIntent.getActivity(
            context,
            requestCodeFor(safeProfile, cleanJobId, REQ_CODE_CANCEL),
            cancelIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val cancelAction = Notification.Action.Builder(
            null as Icon?,
            "Cancel",
            cancelPendingIntent,
        ).build()

        val builder = Notification.Builder(context, CHANNEL_DOWNLOADS)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle(cleanTitle)
            .setContentText(contentText)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(openPendingIntent)
            .addAction(cancelAction)

        if (clampedPercent != null) {
            builder.setProgress(100, clampedPercent, false)
        } else {
            builder.setProgress(0, 0, true)
        }

        try {
            nm.notify(tag, PROGRESS_ID, builder.build())
        } catch (err: SecurityException) {
            Log.w(TAG, "Progress notification rejected: ${err.message}")
        }
    }

    fun showComplete(
        context: Context,
        profileId: String?,
        jobId: String,
        mediaId: String?,
        title: String,
    ) {
        val cleanJobId = jobId.trim()
        if (cleanJobId.isEmpty()) {
            return
        }
        val safeProfile = safeProfileId(profileId)
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        try {
            nm.cancel(progressTag(safeProfile, cleanJobId), PROGRESS_ID)
        } catch (_: Exception) {
            // Best-effort cleanup of the prior progress notification.
        }
        if (!areNotificationsPermitted(context)) {
            return
        }
        ensureChannels(nm)

        val cleanMediaId = mediaId?.trim()?.takeIf { it.isNotEmpty() }
        val tag = completeTag(safeProfile, cleanJobId)
        val cleanTitle = title.trim().ifEmpty { "Grab complete" }
        val encodedProfile = Uri.encode(safeProfile)
        val encodedJob = Uri.encode(cleanJobId)

        val builder = Notification.Builder(context, CHANNEL_COMPLETED)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle(cleanTitle)
            .setAutoCancel(true)

        if (cleanMediaId == null) {
            val contentPendingIntent = createCompleteActionPendingIntent(
                context = context,
                kind = ACTION_OPEN_QUEUE,
                profileId = safeProfile,
                jobId = cleanJobId,
                mediaId = null,
                tag = tag,
                slot = REQ_CODE_OPEN_COMPLETE,
                uriSchemePath = "spool-notif://content/$encodedProfile/$encodedJob",
            )
            val openQueueAction = Notification.Action.Builder(
                null as Icon?,
                "Open Queue",
                createCompleteActionPendingIntent(
                    context = context,
                    kind = ACTION_OPEN_QUEUE,
                    profileId = safeProfile,
                    jobId = cleanJobId,
                    mediaId = null,
                    tag = tag,
                    slot = REQ_CODE_OPEN_QUEUE,
                    uriSchemePath = "spool-notif://open_queue/$encodedProfile/$encodedJob",
                ),
            ).build()
            builder
                .setContentText("Job completed")
                .setContentIntent(contentPendingIntent)
                .addAction(openQueueAction)
        } else {
            val encodedMedia = Uri.encode(cleanMediaId)
            val contentPendingIntent = createCompleteActionPendingIntent(
                context = context,
                kind = ACTION_PLAY,
                profileId = safeProfile,
                jobId = cleanJobId,
                mediaId = cleanMediaId,
                tag = tag,
                slot = REQ_CODE_OPEN_COMPLETE,
                uriSchemePath = "spool-notif://content/$encodedProfile/$encodedJob/$encodedMedia",
            )
            val playAction = Notification.Action.Builder(
                null as Icon?,
                "Play",
                createCompleteActionPendingIntent(
                    context = context,
                    kind = ACTION_PLAY,
                    profileId = safeProfile,
                    jobId = cleanJobId,
                    mediaId = cleanMediaId,
                    tag = tag,
                    slot = REQ_CODE_PLAY,
                    uriSchemePath = "spool-notif://play/$encodedProfile/$encodedJob/$encodedMedia",
                ),
            ).build()
            val clipAction = Notification.Action.Builder(
                null as Icon?,
                "Clip",
                createCompleteActionPendingIntent(
                    context = context,
                    kind = ACTION_CLIP,
                    profileId = safeProfile,
                    jobId = cleanJobId,
                    mediaId = cleanMediaId,
                    tag = tag,
                    slot = REQ_CODE_CLIP,
                    uriSchemePath = "spool-notif://clip/$encodedProfile/$encodedJob/$encodedMedia",
                ),
            ).build()
            val shareAction = Notification.Action.Builder(
                null as Icon?,
                "Share",
                createCompleteActionPendingIntent(
                    context = context,
                    kind = ACTION_SHARE,
                    profileId = safeProfile,
                    jobId = cleanJobId,
                    mediaId = cleanMediaId,
                    tag = tag,
                    slot = REQ_CODE_SHARE,
                    uriSchemePath = "spool-notif://share/$encodedProfile/$encodedJob/$encodedMedia",
                ),
            ).build()
            builder
                .setContentText("Ready to play, clip, or share")
                .setContentIntent(contentPendingIntent)
                .addAction(playAction)
                .addAction(clipAction)
                .addAction(shareAction)
        }

        try {
            nm.notify(tag, COMPLETE_ID, builder.build())
        } catch (err: SecurityException) {
            Log.w(TAG, "Complete notification rejected: ${err.message}")
        }
    }

    fun clearJob(context: Context, profileId: String?, jobId: String) {
        val cleanJobId = jobId.trim()
        if (cleanJobId.isEmpty()) {
            return
        }
        val safeProfile = safeProfileId(profileId)
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        try {
            nm.cancel(progressTag(safeProfile, cleanJobId), PROGRESS_ID)
            nm.cancel(completeTag(safeProfile, cleanJobId), COMPLETE_ID)
        } catch (_: Exception) {
            // Ignore cancellation failures.
        }
    }

    fun clearProfileProgress(context: Context, profileId: String?) {
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        val prefix = if (profileId.isNullOrBlank()) {
            PROGRESS_TAG_PREFIX
        } else {
            progressTagPrefix(profileId.trim())
        }
        val active = try {
            nm.activeNotifications
        } catch (_: Exception) {
            return
        }
        for (sbn in active) {
            val tag = sbn.tag ?: continue
            if (tag.startsWith(prefix)) {
                try {
                    nm.cancel(tag, sbn.id)
                } catch (_: Exception) {
                    // Ignore cancellation failures.
                }
            }
        }
    }

    fun reconcileActiveProgress(
        context: Context,
        profileId: String?,
        activeJobIds: Set<String>,
    ) {
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        val prefix = progressTagPrefix(safeProfileId(profileId))
        val normalizedActive = activeJobIds
            .mapNotNull { it.trim().takeIf { id -> id.isNotEmpty() } }
            .toSet()
        val active = try {
            nm.activeNotifications
        } catch (_: Exception) {
            return
        }
        for (sbn in active) {
            val tag = sbn.tag ?: continue
            if (!tag.startsWith(prefix)) {
                continue
            }
            val jobId = tag.removePrefix(prefix)
            if (jobId !in normalizedActive) {
                try {
                    nm.cancel(tag, sbn.id)
                } catch (_: Exception) {
                    // Ignore cancellation failures.
                }
            }
        }
    }

    fun cancelByTagAndId(context: Context, tag: String?, notificationId: Int) {
        if (notificationId <= 0) {
            return
        }
        val nm = context.getSystemService(NotificationManager::class.java) ?: return
        try {
            if (!tag.isNullOrEmpty()) {
                nm.cancel(tag, notificationId)
            } else {
                nm.cancel(notificationId)
            }
        } catch (_: Exception) {
            // Ignore cancellation failures.
        }
    }

    private fun safeProfileId(profileId: String?): String {
        return profileId?.trim()?.takeIf { it.isNotEmpty() } ?: DEFAULT_PROFILE
    }

    private fun progressTagPrefix(safeProfile: String): String {
        return "$PROGRESS_TAG_PREFIX$safeProfile:"
    }

    private fun progressTag(safeProfile: String, jobId: String): String {
        return "$PROGRESS_TAG_PREFIX$safeProfile:$jobId"
    }

    private fun completeTag(safeProfile: String, jobId: String): String {
        return "$COMPLETE_TAG_PREFIX$safeProfile:$jobId"
    }

    private fun ensureChannels(nm: NotificationManager) {
        if (nm.getNotificationChannel(CHANNEL_DOWNLOADS) == null) {
            val downloads = NotificationChannel(
                CHANNEL_DOWNLOADS,
                "Downloads",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                setShowBadge(false)
                enableVibration(false)
                setSound(null, null)
            }
            nm.createNotificationChannel(downloads)
        }
        if (nm.getNotificationChannel(CHANNEL_COMPLETED) == null) {
            val completed = NotificationChannel(
                CHANNEL_COMPLETED,
                "Completed grabs",
                NotificationManager.IMPORTANCE_DEFAULT,
            )
            nm.createNotificationChannel(completed)
        }
    }

    private fun createCompleteActionPendingIntent(
        context: Context,
        kind: String,
        profileId: String,
        jobId: String,
        mediaId: String?,
        tag: String,
        slot: Int,
        uriSchemePath: String,
    ): PendingIntent {
        val intent = buildActionIntent(
            context = context,
            kind = kind,
            profileId = profileId,
            jobId = jobId,
            mediaId = mediaId,
            tag = tag,
            notifId = COMPLETE_ID,
            uriPath = uriSchemePath,
        )
        return PendingIntent.getActivity(
            context,
            requestCodeFor(profileId, jobId, slot),
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    private fun buildActionIntent(
        context: Context,
        kind: String,
        profileId: String,
        jobId: String,
        mediaId: String?,
        tag: String,
        notifId: Int,
        uriPath: String,
    ): Intent {
        return Intent(context, SpoolActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or
                Intent.FLAG_ACTIVITY_CLEAR_TOP or
                Intent.FLAG_ACTIVITY_NEW_TASK
            data = Uri.parse(uriPath)
            putExtra(EXTRA_NOTIF_ACTION, kind)
            putExtra(EXTRA_NOTIF_PROFILE_ID, profileId)
            putExtra(EXTRA_NOTIF_JOB_ID, jobId)
            if (!mediaId.isNullOrEmpty()) {
                putExtra(EXTRA_NOTIF_MEDIA_ID, mediaId)
            }
            putExtra(EXTRA_NOTIF_TAG, tag)
            putExtra(EXTRA_NOTIF_ID, notifId)
        }
    }

    private fun requestCodeFor(safeProfile: String, jobId: String, slot: Int): Int {
        val key = "$safeProfile:$jobId"
        return ((key.hashCode() and 0x07FF_FFFF) shl 3) or (slot and 0x7)
    }
}
