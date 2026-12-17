package dev.hvnxdr.taildrop

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import java.io.File
import java.io.FileNotFoundException

/**
 * Serves received files read-only to the app the user opens them with.
 *
 * Only files inside the download directory are served; URIs look like
 * `content://dev.hvnxdr.taildrop.files/<path relative to the download directory>`.
 */
class TaildropFileProvider : ContentProvider() {
    override fun onCreate(): Boolean = true

    override fun getType(uri: Uri): String = resolve(uri)?.let(::mimeTypeOf) ?: FALLBACK_MIME

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        if (mode != "r") throw SecurityException("read-only")
        val file = resolve(uri) ?: throw FileNotFoundException(uri.toString())
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? {
        val file = resolve(uri) ?: return null
        val columns = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        val values = columns.map { column ->
            when (column) {
                OpenableColumns.DISPLAY_NAME -> file.name
                OpenableColumns.SIZE -> file.length()
                else -> null
            }
        }
        return MatrixCursor(columns, 1).apply { addRow(values) }
    }

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0
    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0

    private fun resolve(uri: Uri): File? {
        val root = downloadDir(context ?: return null).canonicalFile
        val relative = uri.path?.trimStart('/') ?: return null
        val file = File(root, relative).canonicalFile
        val inside = file.path.startsWith(root.path + File.separator)
        return file.takeIf { inside && it.isFile }
    }

    companion object {
        const val AUTHORITY = "dev.hvnxdr.taildrop.files"
        private const val FALLBACK_MIME = "application/octet-stream"

        fun downloadDir(context: Context): File =
            context.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
                ?: File(context.filesDir, "downloads")

        /** A content URI for [file], or null when it isn't inside the download directory. */
        fun uriFor(context: Context, file: File): Uri? {
            val root = downloadDir(context).canonicalFile
            val target = file.canonicalFile
            if (!target.path.startsWith(root.path + File.separator)) return null
            val relative = target.path.removePrefix(root.path + File.separator)
            return Uri.Builder()
                .scheme("content")
                .authority(AUTHORITY)
                .path(relative)
                .build()
        }

        fun mimeTypeOf(file: File): String {
            val ext = file.extension.lowercase()
            return MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: FALLBACK_MIME
        }
    }
}
