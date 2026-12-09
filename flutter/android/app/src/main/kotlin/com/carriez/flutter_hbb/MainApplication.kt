package com.carriez.flutter_hbb

import android.app.Application
import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.util.Log
import ffi.FFI

class MainApplication : Application() {
    internal val documentStorage by lazy { DocumentStorage(this) }

    @androidx.annotation.Keep
    fun rustDocumentStorage(request: String): String = documentStorage.request(request)

    // For the status report: "wired", "wifi", "cellular", or "" when not known.
    @androidx.annotation.Keep
    @Suppress("DEPRECATION")
    fun rustNetType(): String {
        try {
            val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
                ?: return ""
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                val caps = cm.getNetworkCapabilities(cm.activeNetwork) ?: return ""
                return when {
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "wired"
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
                    else -> ""
                }
            }
            return when (cm.activeNetworkInfo?.type) {
                ConnectivityManager.TYPE_ETHERNET -> "wired"
                ConnectivityManager.TYPE_WIFI -> "wifi"
                ConnectivityManager.TYPE_MOBILE -> "cellular"
                else -> ""
            }
        } catch (e: Exception) {
            return ""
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
