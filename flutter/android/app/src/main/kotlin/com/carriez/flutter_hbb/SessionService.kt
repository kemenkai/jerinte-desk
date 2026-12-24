package com.carriez.flutter_hbb

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import ffi.FFI

/**
 * Runs while this device controls others: Android cuts the network of an app some seconds after it
 * went to the background, which ended the session. Separate from [MainService], which is for being
 * controlled.
 */
class SessionService : Service() {
    override fun onCreate() {
        super.onCreate()
        try {
            showNotification()
        } catch (e: RuntimeException) {
            // Not allowed from the background, or refused by the system. The session goes on as
            // it would without this service.
            Log.e(TAG, "cannot run in the foreground", e)
            stopSelf()
        }
    }

    // Not started again on its own: the sessions ended with the process.
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int = START_NOT_STICKY

    override fun onBind(intent: Intent?): IBinder? = null

    // As in MainService, which may not be running: no UI is left to close the sessions with.
    override fun onTaskRemoved(rootIntent: Intent?) {
        FFI.closeAllSessions()
        stopSelf()
        super.onTaskRemoved(rootIntent)
    }

    private fun showNotification() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            // Low: no sound and no pop-up at the start of each session.
            val channel = NotificationChannel(
                CHANNEL, getString(R.string.session_service_channel), NotificationManager.IMPORTANCE_LOW
            )
            channel.setShowBadge(false)
            getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
        }
        val open = Intent(this, MainActivity::class.java).apply {
            action = Intent.ACTION_MAIN
            addCategory(Intent.CATEGORY_LAUNCHER)
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED
        }
        var pendingFlags = PendingIntent.FLAG_UPDATE_CURRENT
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            pendingFlags = pendingFlags or PendingIntent.FLAG_IMMUTABLE
        }
        val notification = NotificationCompat.Builder(this, CHANNEL)
            .setOngoing(true)
            .setSmallIcon(R.mipmap.ic_stat_logo)
            .setColor(ContextCompat.getColor(this, R.color.primary))
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setContentTitle(applicationInfo.loadLabel(packageManager))
            .setContentText(getString(R.string.session_service_text))
            .setContentIntent(PendingIntent.getActivity(this, NOTIFICATION_ID, open, pendingFlags))
            .build()
        when {
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE -> startForeground(
                NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
            )
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q -> startForeground(
                NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_NONE
            )
            else -> startForeground(NOTIFICATION_ID, notification)
        }
    }

    companion object {
        private const val TAG = "SessionService"
        private const val CHANNEL = "outgoing_session"
        // 1 is MainService's, and those from NOTIFY_ID_OFFSET on are its clients'.
        private const val NOTIFICATION_ID = 2

        // startService and not startForegroundService: a session starts with the app on screen, and
        // the latter crashes the app when a session ends before the service came up.
        fun start(context: Context): Boolean = try {
            context.startService(Intent(context, SessionService::class.java)) != null
        } catch (e: IllegalStateException) {
            Log.e(TAG, "cannot start", e)
            false
        }

        fun stop(context: Context) {
            context.stopService(Intent(context, SessionService::class.java))
        }
    }
}
