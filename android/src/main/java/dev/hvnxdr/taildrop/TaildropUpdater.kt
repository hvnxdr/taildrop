package dev.hvnxdr.taildrop

import android.app.Activity
import android.app.PendingIntent
import android.content.Intent
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.util.Log
import android.widget.Toast
import java.io.File
import java.io.FileInputStream
import java.lang.ref.WeakReference

/**
 * Installs an APK already downloaded by Taildrop's Rust updater via Android's
 * native PackageInstaller (no custom AlertDialogs).
 */
object TaildropUpdater {
    private const val TAG = "TaildropUpdater"
    internal const val UPDATE_APK_NAME = "taildrop-update.apk"

    private val mainHandler = Handler(Looper.getMainLooper())

    @Volatile
    private var pendingApkFile: File? = null

    internal fun installedVersionName(activity: Activity): String {
        return try {
            val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                activity.packageManager.getPackageInfo(
                    activity.packageName,
                    PackageManager.PackageInfoFlags.of(0),
                )
            } else {
                @Suppress("DEPRECATION")
                activity.packageManager.getPackageInfo(activity.packageName, 0)
            }
            info.versionName?.trim().orEmpty().ifEmpty { "0.0.0" }
        } catch (_: Throwable) {
            "0.0.0"
        }
    }

    fun installDownloadedApk(activity: Activity, apkFile: File) {
        if (!apkFile.exists()) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !activity.packageManager.canRequestPackageInstalls()
        ) {
            pendingApkFile = apkFile
            mainHandler.post {
                if (activity.isFinishing || activity.isDestroyed) return@post
                Toast.makeText(
                    activity,
                    "Enable \"Install unknown apps\" for Taildrop, then return to finish updating",
                    Toast.LENGTH_LONG,
                ).show()
                val intent = Intent(
                    Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:${activity.packageName}"),
                )
                activity.startActivity(intent)
            }
            return
        }
        commitPackageInstallerSession(activity, apkFile)
    }

    fun resumePendingInstall(activity: Activity) {
        val apk = pendingApkFile ?: return
        if (!apk.exists()) {
            pendingApkFile = null
            return
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !activity.packageManager.canRequestPackageInstalls()
        ) {
            return
        }
        pendingApkFile = null
        commitPackageInstallerSession(activity, apk)
    }

    private fun commitPackageInstallerSession(activity: Activity, apkFile: File) {
        val activityRef = WeakReference(activity)
        Thread({
            var session: PackageInstaller.Session? = null
            try {
                val installer = activity.packageManager.packageInstaller
                val params = PackageInstaller.SessionParams(
                    PackageInstaller.SessionParams.MODE_FULL_INSTALL,
                ).apply {
                    setAppPackageName(activity.packageName)
                    setSize(apkFile.length())
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                        setRequireUserAction(
                            PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED,
                        )
                    }
                }
                val sessionId = installer.createSession(params)
                session = installer.openSession(sessionId)

                FileInputStream(apkFile).use { input ->
                    session.openWrite("taildrop-update", 0, apkFile.length()).use { output ->
                        input.copyTo(output, bufferSize = 64 * 1024)
                        session.fsync(output)
                    }
                }

                val callbackIntent = Intent(activity, UpdateInstallReceiver::class.java)
                val flags = PendingIntent.FLAG_UPDATE_CURRENT or
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                        PendingIntent.FLAG_MUTABLE
                    } else {
                        0
                    }
                val pendingIntent = PendingIntent.getBroadcast(
                    activity,
                    sessionId,
                    callbackIntent,
                    flags,
                )
                session.commit(pendingIntent.intentSender)
                session.close()
                session = null
            } catch (e: Throwable) {
                try {
                    session?.abandon()
                } catch (_: Throwable) {
                }
                Log.w(TAG, "Failed to commit PackageInstaller session", e)
                mainHandler.post {
                    activityRef.get()?.let { act ->
                        Toast.makeText(
                            act,
                            "Update install failed: ${e.message}",
                            Toast.LENGTH_LONG,
                        ).show()
                    }
                }
            }
        }, "taildrop-updater-install").start()
    }
}
