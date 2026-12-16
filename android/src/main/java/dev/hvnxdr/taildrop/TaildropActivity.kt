package dev.hvnxdr.taildrop

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Environment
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

        val downloadDir = (getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
            ?: File(filesDir, "downloads")).apply { mkdirs() }
        Os.setenv(ENV_DOWNLOAD_DIR, downloadDir.absolutePath, true)

        val deviceName = Build.MODEL?.trim().orEmpty().ifEmpty { "Android" }
        Os.setenv(ENV_DEVICE_NAME, deviceName, true)

        Os.setenv(ENV_APP_VERSION, TaildropUpdater.installedVersionName(this), true)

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
        startUpdateSignalObserver(configDir)
        TaildropUpdater.checkForUpdates(this)
    }

    override fun onResume() {
        super.onResume()
        TaildropUpdater.resumePendingInstall(this)
        TaildropUpdater.checkForUpdates(this)
    }

    override fun onDestroy() {
        updateSignalObserver?.stopWatching()
        updateSignalObserver = null
        super.onDestroy()
    }

    private fun startUpdateSignalObserver(configDir: File) {
        updateSignalObserver?.stopWatching()
        val mask = FileObserver.CLOSE_WRITE or FileObserver.CREATE or FileObserver.MOVED_TO
        val observer = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            object : FileObserver(configDir, mask) {
                override fun onEvent(event: Int, path: String?) {
                    if (path == UPDATE_SIGNAL_FILE) {
                        TaildropUpdater.checkForUpdates(
                            this@TaildropActivity,
                            force = true,
                            notifyIfUpToDate = true,
                        )
                    }
                }
            }
        } else {
            @Suppress("DEPRECATION")
            object : FileObserver(configDir.absolutePath, mask) {
                override fun onEvent(event: Int, path: String?) {
                    if (path == UPDATE_SIGNAL_FILE) {
                        TaildropUpdater.checkForUpdates(
                            this@TaildropActivity,
                            force = true,
                            notifyIfUpToDate = true,
                        )
                    }
                }
            }
        }
        observer.startWatching()
        updateSignalObserver = observer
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
        private const val UPDATE_SIGNAL_FILE = ".check-update"
        private const val REQUEST_CODE_POST_NOTIFICATIONS = 1002
    }
}
