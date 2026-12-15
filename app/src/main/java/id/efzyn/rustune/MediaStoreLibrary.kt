package id.efzyn.rustune

import android.content.ContentUris
import android.content.Context
import android.os.Build
import android.provider.MediaStore

/**
 * Local library from MediaStore. This replaces the Slint build's folder
 * walking, which scanned /storage/emulated/0/Music and /sdcard/Music as
 * two folders and showed every song twice.
 */
object MediaStoreLibrary {
    fun load(context: Context): List<Track> {
        val collection = MediaStore.Audio.Media.EXTERNAL_CONTENT_URI
        val projection = mutableListOf(
            MediaStore.Audio.Media._ID,
            MediaStore.Audio.Media.TITLE,
            MediaStore.Audio.Media.ARTIST,
            MediaStore.Audio.Media.ALBUM,
            MediaStore.Audio.Media.DURATION,
            MediaStore.Audio.Media.DATA,
            MediaStore.Audio.Media.MIME_TYPE,
        )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            projection += MediaStore.Audio.Media.RELATIVE_PATH
            projection += MediaStore.Audio.Media.DISPLAY_NAME
        }
        val tracks = mutableListOf<Track>()
        val seenPaths = mutableSetOf<String>()
        context.contentResolver.query(
            collection,
            projection.toTypedArray(),
            "${MediaStore.Audio.Media.IS_MUSIC} != 0",
            null,
            "${MediaStore.Audio.Media.TITLE} COLLATE NOCASE ASC",
        )?.use { cursor ->
            val idCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media._ID)
            val titleCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.TITLE)
            val artistCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.ARTIST)
            val albumCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.ALBUM)
            val durationCol = cursor.getColumnIndexOrThrow(MediaStore.Audio.Media.DURATION)
            val dataCol = cursor.getColumnIndex(MediaStore.Audio.Media.DATA)
            val mimeCol = cursor.getColumnIndex(MediaStore.Audio.Media.MIME_TYPE)
            val relativeCol = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                cursor.getColumnIndex(MediaStore.Audio.Media.RELATIVE_PATH)
            } else {
                -1
            }
            val nameCol = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                cursor.getColumnIndex(MediaStore.Audio.Media.DISPLAY_NAME)
            } else {
                -1
            }
            while (cursor.moveToNext()) {
                val id = cursor.getLong(idCol)
                // The Rust decoder opens real files, so resolve a path:
                // DATA when available, else RELATIVE_PATH + DISPLAY_NAME
                // under primary external storage.
                var path = if (dataCol >= 0) cursor.getString(dataCol) else null
                if (path.isNullOrEmpty() && relativeCol >= 0 && nameCol >= 0) {
                    val relative = cursor.getString(relativeCol).orEmpty()
                    val name = cursor.getString(nameCol).orEmpty()
                    if (name.isNotEmpty()) {
                        path = "/storage/emulated/0/" + relative.trim('/') + "/" + name
                    }
                }
                if (path.isNullOrEmpty()) continue
                val canonical = try {
                    java.io.File(path).canonicalPath
                } catch (e: Exception) {
                    path
                }
                if (!seenPaths.add(canonical)) continue
                val mime = if (mimeCol >= 0) cursor.getString(mimeCol).orEmpty() else ""
                val suffix = canonical.substringAfterLast('.', "")
                    .ifEmpty { mime.substringAfterLast('/', "") }
                    .ifEmpty { null }
                tracks += Track(
                    title = cursor.getString(titleCol)?.ifEmpty { null }
                        ?: canonical.substringAfterLast('/'),
                    artist = cursor.getString(artistCol)?.takeIf {
                        it.isNotEmpty() && it != "<unknown>"
                    } ?: "Unknown artist",
                    album = cursor.getString(albumCol)?.takeIf {
                        it.isNotEmpty() && it != "<unknown>"
                    } ?: "",
                    durationSecs = cursor.getLong(durationCol) / 1000.0,
                    sourceType = "local",
                    sourceId = canonical,
                    coverId = ContentUris.withAppendedId(collection, id).toString(),
                    suffix = suffix,
                    sampleRate = null,
                    bitDepth = null,
                    bitRateKbps = null,
                    replayGainDb = null,
                )
            }
        }
        return tracks
    }
}
