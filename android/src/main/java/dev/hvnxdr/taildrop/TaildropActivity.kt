package dev.hvnxdr.taildrop

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.system.Os
import dev.rune.RuneActivity
import java.io.File

/** Android host for the Taildrop Rune app. */
class TaildropActivity : RuneActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        val configDir = File(filesDir, "config").apply { mkdirs() }
        Os.setenv(ENV_CONFIG_DIR, configDir.absolutePath, true)

        val downloadDir = (getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
            ?: File(filesDir, "downloads")).apply { mkdirs() }
        Os.setenv(ENV_DOWNLOAD_DIR, downloadDir.absolutePath, true)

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
    }

    companion object {
        private const val ENV_CONFIG_DIR = "TAILDROP_CONFIG_DIR"
        private const val ENV_DOWNLOAD_DIR = "TAILDROP_DOWNLOAD_DIR"
        private const val REQUEST_CODE_POST_NOTIFICATIONS = 1002
    }
}
