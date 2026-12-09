package com.carriez.flutter_hbb

import android.app.Application
import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.os.PowerManager
import android.util.Log
import ffi.FFI
import org.json.JSONObject

class MainApplication : Application() {
    internal val documentStorage by lazy { DocumentStorage(this) }

    @androidx.annotation.Keep
    fun rustDocumentStorage(request: String): String = documentStorage.request(request)

    // For the status report: "vpn" (a VPN or a proxy's TUN carries it), "wired", "wifi",
    // "cellular", or "" when not known.
    @androidx.annotation.Keep
    @Suppress("DEPRECATION")
    fun rustNetType(): String {
        try {
            val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
                ?: return ""
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                val caps = cm.getNetworkCapabilities(cm.activeNetwork) ?: return ""
                return when {
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> "vpn"
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "wired"
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
                    else -> ""
                }
            }
            return when (cm.activeNetworkInfo?.type) {
                ConnectivityManager.TYPE_VPN -> "vpn"
                ConnectivityManager.TYPE_ETHERNET -> "wired"
                ConnectivityManager.TYPE_WIFI -> "wifi"
                ConnectivityManager.TYPE_MOBILE -> "cellular"
                else -> ""
            }
        } catch (e: Exception) {
            return ""
        }
    }

    // For the status report: whether the screen is being captured, the accessibility service is
    // on and battery optimization may stop the app, as JSON; null for what Android does not tell.
    @androidx.annotation.Keep
    fun rustHostPerms(): String {
        return try {
            val batteryOpt: Any = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                (getSystemService(Context.POWER_SERVICE) as? PowerManager)
                    ?.let { !it.isIgnoringBatteryOptimizations(packageName) }
                    ?: JSONObject.NULL
            } else {
                JSONObject.NULL
            }
            JSONObject().apply {
                put("screen", MainService.isStart)
                put("input", InputService.isOpen)
                put("battery_opt", batteryOpt)
            }.toString()
        } catch (e: Exception) {
            ""
        }
    }

    companion object {
        private const val TAG = "MainApplication"
    }

    override fun onCreate() {
        super.onCreate()
        Log.d(TAG, "App start")
        FFI.onAppStart(applicationContext)
    }
}
