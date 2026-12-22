package dev.hvnxdr.taildrop

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.FileObserver
import android.system.Os
import dev.rune.RuneActivity
import java.io.File
import java.net.Inet4Address
import java.net.NetworkInterface

/** Android host for the Taildrop Rune app. */
class TaildropActivity : RuneActivity() {
    private var updateSignalObserver: FileObserver? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        val configDir = File(filesDir, "config").apply { mkdirs() }
        Os.setenv(ENV_CONFIG_DIR, configDir.absolutePath, true)

        val downloadDir = TaildropFileProvider.downloadDir(this).apply { mkdirs() }
        Os.setenv(ENV_DOWNLOAD_DIR, downloadDir.absolutePath, true)

        val deviceName = Build.MODEL?.trim().orEmpty().ifEmpty { "Android" }
        Os.setenv(ENV_DEVICE_NAME, deviceName, true)

        Os.setenv(ENV_APP_VERSION, TaildropUpdater.installedVersionName(this), true)
        Os.setenv(ENV_ANDROID_SDK, Build.VERSION.SDK_INT.toString(), true)

        detectTailscaleIpv4()?.let { ip ->
            Os.setenv(ENV_LOCAL_IP, ip, true)
        }

        super.onCreate(savedInstanceState)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(
                arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                REQUEST_CODE_POST_NOTIFICATIONS,
            )
        }

        startForegroundService(Intent(this, TaildropForegroundService::class.java))
        startInstallSignalObserver(configDir)
    }

    override fun onResume() {
        super.onResume()
        TaildropUpdater.resumePendingInstall(this)
    }

    override fun onDestroy() {
        updateSignalObserver?.stopWatching()
        updateSignalObserver = null
        super.onDestroy()
    }

    private fun startInstallSignalObserver(configDir: File) {
        updateSignalObserver?.stopWatching()
        val mask = FileObserver.CLOSE_WRITE or FileObserver.CREATE or FileObserver.MOVED_TO
        val handleSignal = { path: String? ->
            when (path) {
                INSTALL_SIGNAL_FILE -> {
                    val apkFile = File(configDir, TaildropUpdater.UPDATE_APK_NAME)
                    TaildropUpdater.installDownloadedApk(this@TaildropActivity, apkFile)
                }
                OPEN_FILE_SIGNAL_FILE -> {
                    val target = runCatching {
                        File(configDir, OPEN_FILE_SIGNAL_FILE).readText().trim()
                    }.getOrNull()
                    if (!target.isNullOrEmpty()) {
                        runOnUiThread { openReceivedFile(File(target)) }
                    }
                }
            }
        }
        val observer = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            object : FileObserver(configDir, mask) {
                override fun onEvent(event: Int, path: String?) = handleSignal(path)
            }
        } else {
            @Suppress("DEPRECATION")
            object : FileObserver(configDir.absolutePath, mask) {
                override fun onEvent(event: Int, path: String?) = handleSignal(path)
            }
        }
        observer.startWatching()
        updateSignalObserver = observer
    }

    private fun openReceivedFile(file: File) {
        val uri = TaildropFileProvider.uriFor(this, file) ?: return
        val view = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, TaildropFileProvider.mimeTypeOf(file))
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        try {
            startActivity(Intent.createChooser(view, file.name))
        } catch (_: ActivityNotFoundException) {
            // No app can open this type; the chooser shows that itself on most devices.
        }
    }

    private fun detectTailscaleIpv4(): String? {
        return try {
            val ifaces = NetworkInterface.getNetworkInterfaces() ?: return null
            while (ifaces.hasMoreElements()) {
                val iface = ifaces.nextElement()
                if (!iface.isUp || iface.isLoopback) continue
                val addrs = iface.inetAddresses
                while (addrs.hasMoreElements()) {
                    val addr = addrs.nextElement()
                    if (addr is Inet4Address) {
                        val b = addr.address
                        val b0 = b[0].toInt() and 0xFF
                        val b1 = b[1].toInt() and 0xFF
                        if (b0 == 100 && (b1 and 0xC0) == 64) {
                            return addr.hostAddress
                        }
                    }
                }
            }
            null
        } catch (_: Throwable) {
            null
        }
    }

    companion object {
        private const val ENV_CONFIG_DIR = "TAILDROP_CONFIG_DIR"
        private const val ENV_DOWNLOAD_DIR = "TAILDROP_DOWNLOAD_DIR"
        private const val ENV_DEVICE_NAME = "TAILDROP_DEVICE_NAME"
        private const val ENV_LOCAL_IP = "TAILDROP_LOCAL_IP"
        private const val ENV_APP_VERSION = "TAILDROP_APP_VERSION"
        private const val ENV_ANDROID_SDK = "TAILDROP_ANDROID_SDK"
        private const val INSTALL_SIGNAL_FILE = ".install-apk"
        private const val OPEN_FILE_SIGNAL_FILE = ".open-file"
        private const val REQUEST_CODE_POST_NOTIFICATIONS = 1002
    }
}
