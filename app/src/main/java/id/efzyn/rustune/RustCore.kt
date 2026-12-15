package id.efzyn.rustune

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject

/**
 * JNI bridge to the Rust core (librustune.so). Structured data crosses
 * as JSON strings; every reply is {"ok":true,"data":...} or
 * {"ok":false,"error":"..."}. Server calls block on network I/O and
 * must be made from a background dispatcher.
 */
object RustCore {
    init {
        System.loadLibrary("rustune")
    }

    @JvmStatic external fun init(context: Context, dataDir: String): String
    @JvmStatic external fun stateJson(): String
    @JvmStatic external fun pipelineJson(): String
    @JvmStatic external fun settingsJson(): String
    @JvmStatic external fun setQueue(tracksJson: String, index: Int): String
    @JvmStatic external fun pause(): String
    @JvmStatic external fun resume(): String
    @JvmStatic external fun stop(): String
    @JvmStatic external fun seek(seconds: Double): String
    @JvmStatic external fun next(): String
    @JvmStatic external fun previous(): String
    @JvmStatic external fun setShuffle(enabled: Boolean): String
    @JvmStatic external fun setRepeatMode(mode: Int): String
    @JvmStatic external fun saveServer(json: String): String
    @JvmStatic external fun applySettings(json: String): String
    @JvmStatic external fun listOutputDevicesJson(): String
    @JvmStatic external fun pingJson(): String
    @JvmStatic external fun allSongsJson(): String
    @JvmStatic external fun searchJson(query: String): String
    @JvmStatic external fun albumsJson(): String
    @JvmStatic external fun albumTracksJson(albumId: String): String
    @JvmStatic external fun artistsJson(): String
    @JvmStatic external fun playlistsJson(): String
    @JvmStatic external fun playlistTracksJson(playlistId: String): String
    @JvmStatic external fun createPlaylistJson(name: String, songIdsJson: String): String
    @JvmStatic external fun deletePlaylistJson(playlistId: String): String
    @JvmStatic external fun addToPlaylistJson(playlistId: String, songIdsJson: String): String
    @JvmStatic external fun lyricsJson(trackJson: String): String
    @JvmStatic external fun coverArtBytes(trackJson: String): ByteArray?
}

/** Parsed bridge reply. */
class CoreResult(val data: Any?, val error: String?) {
    val ok: Boolean get() = error == null
    fun dataObject(): JSONObject = data as? JSONObject ?: JSONObject()
    fun dataArray(): JSONArray = data as? JSONArray ?: JSONArray()
}

fun parseCoreResult(text: String): CoreResult {
    return try {
        val root = JSONObject(text)
        if (root.optBoolean("ok")) {
            CoreResult(root.opt("data"), null)
        } else {
            CoreResult(null, root.optString("error", "Unknown core error"))
        }
    } catch (e: Exception) {
        CoreResult(null, "Invalid core reply: ${e.message}")
    }
}

private fun JSONObject.nullableString(name: String): String? =
    if (has(name) && !isNull(name)) optString(name).ifEmpty { null } else null

private fun JSONObject.nullableInt(name: String): Int? =
    if (has(name) && !isNull(name)) optInt(name) else null

private fun JSONObject.nullableDouble(name: String): Double? =
    if (has(name) && !isNull(name)) {
        optDouble(name).takeIf { it.isFinite() }
    } else {
        null
    }

data class Track(
    val title: String,
    val artist: String,
    val album: String,
    val durationSecs: Double,
    val sourceType: String, // "local" or "server"
    val sourceId: String,   // file path or OpenSubsonic song id
    val coverId: String?,
    val suffix: String?,
    val sampleRate: Int?,
    val bitDepth: Int?,
    val bitRateKbps: Int?,
    val replayGainDb: Double?,
) {
    val key: String get() = "$sourceType:$sourceId"
    val isServer: Boolean get() = sourceType == "server"

    fun toJson(): JSONObject = JSONObject().apply {
        put("title", title)
        put("artist", artist)
        put("album", album)
        // JSONObject.put(Double) throws on NaN/Infinity; never let a
        // non-finite value reach it.
        put("durationSecs", if (durationSecs.isFinite()) durationSecs else 0.0)
        put("sourceType", sourceType)
        put("sourceId", sourceId)
        coverId?.let { put("coverId", it) }
        suffix?.let { put("suffix", it) }
        sampleRate?.let { put("sampleRate", it) }
        bitDepth?.let { put("bitDepth", it) }
        bitRateKbps?.let { put("bitRateKbps", it) }
        replayGainDb?.takeIf { it.isFinite() }?.let { put("replayGainDb", it) }
    }

    fun sourceInfo(): String {
        val parts = mutableListOf<String>()
        suffix?.let { parts += it.uppercase() }
        sampleRate?.let {
            parts += if (it % 1000 == 0) "${it / 1000} kHz" else "%.1f kHz".format(it / 1000.0)
        }
        bitDepth?.let { parts += "$it-bit" }
        bitRateKbps?.let { parts += "$it kbps" }
        return parts.joinToString(" · ")
    }

    companion object {
        fun fromJson(obj: JSONObject): Track = Track(
            title = obj.optString("title"),
            artist = obj.optString("artist"),
            album = obj.optString("album"),
            durationSecs = obj.optDouble("durationSecs", 0.0)
                .takeIf { it.isFinite() } ?: 0.0,
            sourceType = obj.optString("sourceType", "server"),
            sourceId = obj.optString("sourceId"),
            // The Rust core serializes Option::None as JSON null.
            // optString/optInt/optDouble do not treat that as absent:
            // optString returns "null", optDouble returns NaN (which
            // later crashed JSONObject.put in toJson). Guard with isNull.
            coverId = obj.nullableString("coverId"),
            suffix = obj.nullableString("suffix"),
            sampleRate = obj.nullableInt("sampleRate"),
            bitDepth = obj.nullableInt("bitDepth"),
            bitRateKbps = obj.nullableInt("bitRateKbps"),
            replayGainDb = obj.nullableDouble("replayGainDb"),
        )

        fun listFromJson(array: JSONArray): List<Track> =
            (0 until array.length()).map { fromJson(array.getJSONObject(it)) }

        fun listToJson(tracks: List<Track>): String =
            JSONArray().apply { tracks.forEach { put(it.toJson()) } }.toString()
    }
}

data class AlbumItem(
    val id: String, val name: String, val artist: String,
    val year: Int?, val songCount: Int, val coverId: String?,
) {
    companion object {
        fun listFromJson(array: JSONArray): List<AlbumItem> =
            (0 until array.length()).map {
                val o = array.getJSONObject(it)
                AlbumItem(
                    id = o.optString("id"),
                    name = o.optString("name"),
                    artist = o.optString("artist"),
                    year = if (o.has("year") && !o.isNull("year")) o.optInt("year") else null,
                    songCount = o.optInt("songCount"),
                    coverId = o.optString("coverId").ifEmpty { null },
                )
            }
    }
}

data class ArtistItem(val id: String, val name: String, val albumCount: Int) {
    companion object {
        fun listFromJson(array: JSONArray): List<ArtistItem> =
            (0 until array.length()).map {
                val o = array.getJSONObject(it)
                ArtistItem(o.optString("id"), o.optString("name"), o.optInt("albumCount"))
            }
    }
}

data class PlaylistItem(
    val id: String, val name: String, val songCount: Int, val durationSecs: Double,
) {
    companion object {
        fun listFromJson(array: JSONArray): List<PlaylistItem> =
            (0 until array.length()).map {
                val o = array.getJSONObject(it)
                PlaylistItem(
                    o.optString("id"), o.optString("name"),
                    o.optInt("songCount"), o.optDouble("durationSecs", 0.0),
                )
            }
    }
}

data class LyricLine(val startMs: Long?, val text: String) {
    companion object {
        fun listFromJson(array: JSONArray): List<LyricLine> =
            (0 until array.length()).map {
                val o = array.getJSONObject(it)
                LyricLine(
                    startMs = if (o.has("startMs") && !o.isNull("startMs")) {
                        o.optLong("startMs")
                    } else {
                        null
                    },
                    text = o.optString("text"),
                )
            }
    }
}

data class PlaybackState(
    val playing: Boolean = false,
    val positionSecs: Double = 0.0,
    val durationSecs: Double = 0.0,
    val queueIndex: Int? = null,
    val queueLength: Int = 0,
    val shuffle: Boolean = false,
    val repeatMode: Int = 0,
    val outputInfo: String = "",
    val bitPerfectActive: Boolean = false,
    val status: String = "",
    val track: Track? = null,
    val queue: List<Track> = emptyList(),
) {
    companion object {
        fun fromCore(text: String): PlaybackState {
            val result = parseCoreResult(text)
            if (!result.ok) return PlaybackState(status = result.error ?: "")
            val o = result.dataObject()
            return PlaybackState(
                playing = o.optBoolean("playing"),
                positionSecs = o.optDouble("positionSecs", 0.0),
                durationSecs = o.optDouble("durationSecs", 0.0),
                queueIndex = if (o.has("queueIndex") && !o.isNull("queueIndex")) {
                    o.optInt("queueIndex")
                } else {
                    null
                },
                queueLength = o.optInt("queueLength"),
                shuffle = o.optBoolean("shuffle"),
                repeatMode = o.optInt("repeatMode"),
                outputInfo = o.optString("outputInfo"),
                bitPerfectActive = o.optBoolean("bitPerfectActive"),
                status = o.optString("status"),
                track = o.optJSONObject("track")?.let { Track.fromJson(it) },
                queue = o.optJSONArray("queue")?.let { Track.listFromJson(it) } ?: emptyList(),
            )
        }
    }
}

fun formatDuration(secs: Double): String {
    if (!secs.isFinite() || secs < 0) return "0:00"
    val total = secs.toLong()
    val h = total / 3600
    val m = (total % 3600) / 60
    val s = total % 60
    return if (h > 0) "%d:%02d:%02d".format(h, m, s) else "%d:%02d".format(m, s)
}
