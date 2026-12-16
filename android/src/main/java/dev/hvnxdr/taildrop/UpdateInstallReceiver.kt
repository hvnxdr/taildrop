package dev.hvnxdr.taildrop

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import android.util.Log
import android.widget.Toast
import java.io.File

/** Receives PackageInstaller session results for in-app self-updates. */
class UpdateInstallReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val status = intent.getIntExtra(
            PackageInstaller.EXTRA_STATUS,
            PackageInstaller.STATUS_FAILURE,
        )
        val message = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)

        when (status) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                val confirmIntent = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(Intent.EXTRA_INTENT)
                }
                if (confirmIntent != null) {
                    confirmIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    try {
                        context.startActivity(confirmIntent)
                    } catch (e: Throwable) {
                        Log.w(TAG, "Failed to launch installer confirmation", e)
                        Toast.makeText(
                            context,
                            "Unable to open update installer: ${e.message}",
                            Toast.LENGTH_LONG,
                        ).show()
                    }
                }
            }

            PackageInstaller.STATUS_SUCCESS -> {
                File(context.cacheDir, TaildropUpdater.UPDATE_APK_NAME).delete()
                val configDir = File(context.filesDir, "config")
                File(configDir, TaildropUpdater.UPDATE_AVAILABLE_FILE).delete()
                File(configDir, TaildropUpdater.UPDATE_INFO_FILE).delete()
                Toast.makeText(context, "Taildrop updated", Toast.LENGTH_SHORT).show()
            }

            PackageInstaller.STATUS_FAILURE_ABORTED -> {
                Log.i(TAG, "Update installation cancelled by user")
            }

            else -> {
                Log.w(TAG, "Update install failed (status=$status): $message")
                val detail = message?.takeIf { it.isNotBlank() } ?: "error $status"
                Toast.makeText(
                    context,
                    "Update failed: $detail",
                    Toast.LENGTH_LONG,
                ).show()
            }
        }
    }

    companion object {
        private const val TAG = "TaildropUpdater"
    }
}
