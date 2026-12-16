package dev.hvnxdr.taildrop

import android.app.Activity
import android.app.AlertDialog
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
import android.util.TypedValue
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.lang.ref.WeakReference
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Checks GitHub Releases for newer Taildrop APKs and installs them in-place
 * via Android's PackageInstaller (no Play Store or external updater required).
 */
object TaildropUpdater {
    private const val TAG = "TaildropUpdater"
    private const val RELEASES_API_URL =
        "https://api.github.com/repos/hvnxdr/taildrop/releases/latest"
    private const val CHECK_COOLDOWN_MS = 5 * 60 * 1000L
    private const val CONNECT_TIMEOUT_MS = 10_000
    private const val READ_TIMEOUT_MS = 20_000
    internal const val UPDATE_APK_NAME = "taildrop-update.apk"
    internal const val UPDATE_AVAILABLE_FILE = ".update-available"
    internal const val UPDATE_INFO_FILE = ".update-info.json"

    private val mainHandler = Handler(Looper.getMainLooper())
    private val checking = AtomicBoolean(false)

    @Volatile
    private var lastCheckMs: Long = 0L

    @Volatile
    private var dismissedTagInSession: String? = null

    @Volatile
    private var pendingApkFile: File? = null

    @Volatile
    private var latestRelease: ReleaseInfo? = null

    private data class ReleaseInfo(
        val tagName: String,
        val version: String,
        val notes: String,
        val assetName: String,
        val downloadUrl: String,
        val sizeBytes: Long,
    )

    fun checkForUpdates(
        activity: Activity,
        force: Boolean = false,
        notifyIfUpToDate: Boolean = false,
        autoDownload: Boolean = false,
    ) {
        val now = System.currentTimeMillis()
        if (!force && now - lastCheckMs < CHECK_COOLDOWN_MS) return

        if (autoDownload) {
            val cached = latestRelease
            val currentVersion = installedVersionName(activity)
            if (cached != null && compareVersions(cached.version, currentVersion) > 0) {
                mainHandler.post {
                    if (!activity.isFinishing && !activity.isDestroyed) {
                        downloadAndInstall(activity, cached)
                    }
                }
                return
            }
        }

        if (!checking.compareAndSet(false, true)) return

        val activityRef = WeakReference(activity)
        val currentVersion = installedVersionName(activity)

        Thread({
            try {
                val release = fetchLatestRelease(currentVersion)
                if (release == null) {
                    if (notifyIfUpToDate) {
                        mainHandler.post {
                            activityRef.get()?.let { act ->
                                Toast.makeText(
                                    act,
                                    "No update release found",
                                    Toast.LENGTH_SHORT,
                                ).show()
                            }
                        }
                    }
                    return@Thread
                }
                lastCheckMs = System.currentTimeMillis()
                if (compareVersions(release.version, currentVersion) <= 0) {
                    latestRelease = null
                    writeAvailableUpdate(activityRef.get(), null)
                    Log.d(TAG, "Up to date ($currentVersion >= ${release.version})")
                    if (notifyIfUpToDate) {
                        mainHandler.post {
                            activityRef.get()?.let { act ->
                                Toast.makeText(
                                    act,
                                    "Taildrop v$currentVersion is up to date",
                                    Toast.LENGTH_SHORT,
                                ).show()
                            }
                        }
                    }
                    return@Thread
                }

                latestRelease = release
                writeAvailableUpdate(activityRef.get(), release)

                if (autoDownload) {
                    mainHandler.post {
                        val act = activityRef.get()
                        if (act != null && !act.isFinishing && !act.isDestroyed) {
                            downloadAndInstall(act, release)
                        }
                    }
                    return@Thread
                }

                if (!force && release.tagName == dismissedTagInSession) return@Thread

                mainHandler.post {
                    val act = activityRef.get()
                    if (act != null && !act.isFinishing && !act.isDestroyed) {
                        showUpdatePrompt(act, currentVersion, release)
                    }
                }
            } catch (e: Throwable) {
                Log.d(TAG, "Update check skipped: ${e.message}")
                if (notifyIfUpToDate) {
                    mainHandler.post {
                        activityRef.get()?.let { act ->
                            Toast.makeText(
                                act,
                                "Couldn't check for updates",
                                Toast.LENGTH_SHORT,
                            ).show()
                        }
                    }
                }
            } finally {
                checking.set(false)
            }
        }, "taildrop-updater-check").start()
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
        installApk(activity, apk)
    }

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

    private fun writeAvailableUpdate(activity: Activity?, release: ReleaseInfo?) {
        val act = activity ?: return
        try {
            val configDir = File(act.filesDir, "config")
            val legacyMarker = File(configDir, UPDATE_AVAILABLE_FILE)
            val infoFile = File(configDir, UPDATE_INFO_FILE)
            if (release == null) {
                legacyMarker.delete()
                infoFile.delete()
            } else {
                configDir.mkdirs()
                legacyMarker.writeText(release.version)
                val obj = JSONObject().apply {
                    put("version", release.version)
                    put("size_bytes", release.sizeBytes)
                    put("notes", release.notes.take(280))
                }
                infoFile.writeText(obj.toString())
            }
        } catch (_: Throwable) {
        }
    }

    private fun fetchLatestRelease(currentVersion: String): ReleaseInfo? {
        val conn = openConnection(RELEASES_API_URL, currentVersion, acceptJson = true)
        try {
            val code = conn.responseCode
            if (code !in 200..299) {
                Log.d(TAG, "GitHub releases API returned HTTP $code")
                return null
            }
            val body = conn.inputStream.bufferedReader().use { it.readText() }
            val json = JSONObject(body)
            if (json.optBoolean("draft", false)) return null

            val tagName = json.optString("tag_name", "").trim()
            if (tagName.isEmpty()) return null
            val version = tagName.removePrefix("v").removePrefix("V")
            val notes = json.optString("body", "").trim()

            val assets = json.optJSONArray("assets") ?: return null
            val abis = Build.SUPPORTED_ABIS.toList()
            var matchedUrl: String? = null
            var matchedName: String? = null
            var matchedSize = 0L

            outer@ for (abi in abis) {
                val exactName = "taildrop-$abi.apk"
                for (i in 0 until assets.length()) {
                    val asset = assets.optJSONObject(i) ?: continue
                    val name = asset.optString("name", "")
                    if (name.equals(exactName, ignoreCase = true) ||
                        (name.endsWith(".apk", ignoreCase = true) && name.contains(abi))
                    ) {
                        val url = asset.optString("browser_download_url", "")
                        if (url.startsWith("https://")) {
                            matchedName = name
                            matchedUrl = url
                            matchedSize = asset.optLong("size", 0L)
                            break@outer
                        }
                    }
                }
            }

            val url = matchedUrl ?: return null
            val name = matchedName ?: return null
            return ReleaseInfo(
                tagName = tagName,
                version = version,
                notes = notes,
                assetName = name,
                downloadUrl = url,
                sizeBytes = matchedSize,
            )
        } finally {
            conn.disconnect()
        }
    }

    private fun showUpdatePrompt(
        activity: Activity,
        currentVersion: String,
        release: ReleaseInfo,
    ) {
        val sizeText = if (release.sizeBytes > 0) {
            val mb = release.sizeBytes.toDouble() / (1024.0 * 1024.0)
            String.format(" (%.1f MB)", mb)
        } else {
            ""
        }

        val summary = buildString {
            append("Version ${release.version} is available (installed: $currentVersion)$sizeText.")
            if (release.notes.isNotBlank()) {
                append("\n\n")
                val trimmed = release.notes.take(400)
                append(trimmed)
                if (release.notes.length > 400) append("…")
            }
        }

        AlertDialog.Builder(activity, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Update available")
            .setMessage(summary)
            .setPositiveButton("Update") { _, _ ->
                downloadAndInstall(activity, release)
            }
            .setNegativeButton("Later") { _, _ ->
                dismissedTagInSession = release.tagName
            }
            .setCancelable(true)
            .show()
    }

    private fun downloadAndInstall(activity: Activity, release: ReleaseInfo) {
        val cancelled = AtomicBoolean(false)
        val dp = { v: Int ->
            TypedValue.applyDimension(
                TypedValue.COMPLEX_UNIT_DIP,
                v.toFloat(),
                activity.resources.displayMetrics,
            ).toInt()
        }

        val container = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(24), dp(16), dp(24), dp(8))
        }
        val statusText = TextView(activity).apply {
            text = "Downloading ${release.assetName}…"
        }
        val progressBar = ProgressBar(
            activity,
            null,
            android.R.attr.progressBarStyleHorizontal,
        ).apply {
            max = 100
            progress = 0
            isIndeterminate = release.sizeBytes <= 0
            val lp = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT,
            )
            lp.topMargin = dp(12)
            layoutParams = lp
        }
        container.addView(statusText)
        container.addView(progressBar)

        val dialog = AlertDialog.Builder(activity, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Updating Taildrop")
            .setView(container)
            .setNegativeButton("Cancel") { _, _ -> cancelled.set(true) }
            .setCancelable(false)
            .show()

        val activityRef = WeakReference(activity)
        val currentVersion = installedVersionName(activity)

        Thread({
            val partFile = File(activity.cacheDir, "$UPDATE_APK_NAME.part")
            val finalFile = File(activity.cacheDir, UPDATE_APK_NAME)
            try {
                partFile.delete()
                val conn = openConnectionFollowingRedirects(release.downloadUrl, currentVersion)
                try {
                    val code = conn.responseCode
                    if (code !in 200..299) {
                        throw IllegalStateException("Download failed (HTTP $code)")
                    }
                    val total = conn.contentLengthLong.takeIf { it > 0 } ?: release.sizeBytes
                    var downloaded = 0L
                    var lastUiUpdate = 0L

                    BufferedInputStream(conn.inputStream).use { input ->
                        FileOutputStream(partFile).use { output ->
                            val buf = ByteArray(32 * 1024)
                            while (true) {
                                if (cancelled.get()) {
                                    partFile.delete()
                                    return@Thread
                                }
                                val n = input.read(buf)
                                if (n < 0) break
                                output.write(buf, 0, n)
                                downloaded += n

                                val now = System.currentTimeMillis()
                                if (now - lastUiUpdate >= 120L) {
                                    lastUiUpdate = now
                                    val dl = downloaded
                                    mainHandler.post {
                                        if (total > 0) {
                                            val pct = ((dl * 100L) / total).toInt().coerceIn(0, 100)
                                            progressBar.isIndeterminate = false
                                            progressBar.progress = pct
                                            statusText.text = String.format(
                                                "Downloading %.1f / %.1f MB (%d%%)",
                                                dl / (1024.0 * 1024.0),
                                                total / (1024.0 * 1024.0),
                                                pct,
                                            )
                                        } else {
                                            statusText.text = String.format(
                                                "Downloading %.1f MB…",
                                                dl / (1024.0 * 1024.0),
                                            )
                                        }
                                    }
                                }
                            }
                            output.flush()
                        }
                    }
                } finally {
                    conn.disconnect()
                }

                if (cancelled.get()) {
                    partFile.delete()
                    return@Thread
                }

                finalFile.delete()
                if (!partFile.renameTo(finalFile)) {
                    partFile.copyTo(finalFile, overwrite = true)
                    partFile.delete()
                }

                mainHandler.post {
                    if (dialog.isShowing) dialog.dismiss()
                    val act = activityRef.get()
                    if (act != null && !act.isFinishing && !act.isDestroyed) {
                        requestInstallOrPromptPermission(act, finalFile)
                    }
                }
            } catch (e: Throwable) {
                partFile.delete()
                Log.w(TAG, "Update download failed", e)
                mainHandler.post {
                    if (dialog.isShowing) dialog.dismiss()
                    val act = activityRef.get()
                    if (act != null && !cancelled.get()) {
                        Toast.makeText(
                            act,
                            "Update download failed: ${e.message}",
                            Toast.LENGTH_LONG,
                        ).show()
                    }
                }
            }
        }, "taildrop-updater-download").start()
    }

    private fun requestInstallOrPromptPermission(activity: Activity, apkFile: File) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            !activity.packageManager.canRequestPackageInstalls()
        ) {
            pendingApkFile = apkFile
            AlertDialog.Builder(activity, android.R.style.Theme_DeviceDefault_Dialog_Alert)
                .setTitle("Allow app installs")
                .setMessage(
                    "Enable \"Install unknown apps\" for Taildrop so it can install updates. " +
                        "Return to Taildrop after enabling it to finish updating.",
                )
                .setPositiveButton("Open Settings") { _, _ ->
                    val intent = Intent(
                        Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                        Uri.parse("package:${activity.packageName}"),
                    )
                    activity.startActivity(intent)
                }
                .setNegativeButton("Cancel") { _, _ ->
                    pendingApkFile = null
                }
                .show()
            return
        }
        installApk(activity, apkFile)
    }

    private fun installApk(activity: Activity, apkFile: File) {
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
                    val act = activityRef.get()
                    if (act != null) {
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

    private fun openConnection(
        urlStr: String,
        currentVersion: String,
        acceptJson: Boolean,
    ): HttpURLConnection {
        val conn = URL(urlStr).openConnection() as HttpURLConnection
        conn.connectTimeout = CONNECT_TIMEOUT_MS
        conn.readTimeout = READ_TIMEOUT_MS
        conn.instanceFollowRedirects = true
        conn.setRequestProperty("User-Agent", "Taildrop-Android/$currentVersion")
        if (acceptJson) {
            conn.setRequestProperty("Accept", "application/vnd.github+json")
        }
        return conn
    }

    private fun openConnectionFollowingRedirects(
        startUrl: String,
        currentVersion: String,
    ): HttpURLConnection {
        var current = startUrl
        repeat(6) {
            val conn = openConnection(current, currentVersion, acceptJson = false)
            conn.instanceFollowRedirects = false
            val code = conn.responseCode
            if (code in 300..399) {
                val location = conn.getHeaderField("Location")
                conn.disconnect()
                if (location.isNullOrBlank()) {
                    throw IllegalStateException("Redirect missing Location header")
                }
                current = URL(URL(current), location).toString()
            } else {
                return conn
            }
        }
        throw IllegalStateException("Too many redirects while downloading update")
    }

    internal fun compareVersions(a: String, b: String): Int {
        val pa = parseVersionParts(a)
        val pb = parseVersionParts(b)
        val len = maxOf(pa.size, pb.size)
        for (i in 0 until len) {
            val va = pa.getOrElse(i) { 0 }
            val vb = pb.getOrElse(i) { 0 }
            if (va != vb) return va.compareTo(vb)
        }
        return 0
    }

    private fun parseVersionParts(raw: String): List<Int> {
        val core = raw.trim()
            .removePrefix("v")
            .removePrefix("V")
            .substringBefore('-')
            .substringBefore('+')
        if (core.isEmpty()) return listOf(0)
        return core.split('.').map { it.toIntOrNull() ?: 0 }
    }
}
