package id.efzyn.rustune

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

private val Cream = Color(0xFFE8DCC8)
private val Paper = Color(0xFF211A14)
private val Panel = Color(0xFF2C231B)
private val Accent = Color(0xFFC0392B)
private val Muted = Color(0xFFB8A88F)

private enum class Mode { LOCAL, STREAM }
private enum class Chip { SONGS, ARTISTS, ALBUMS, PLAYLISTS }
private enum class Screen { BROWSE, NOW_PLAYING, SETTINGS }

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            MaterialTheme(
                colorScheme = darkColorScheme(
                    primary = Accent,
                    background = Paper,
                    surface = Panel,
                    onBackground = Cream,
                    onSurface = Cream,
                )
            ) {
                Surface(modifier = Modifier.fillMaxSize(), color = Paper) {
                    RustuneScreen()
                }
            }
        }
    }
}

@Composable
private fun RustuneScreen() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    var screen by remember { mutableStateOf(Screen.BROWSE) }
    var mode by remember { mutableStateOf(Mode.LOCAL) }
    var chip by remember { mutableStateOf(Chip.SONGS) }
    var busy by remember { mutableStateOf(false) }
    var status by remember { mutableStateOf("") }
    var listLabel by remember { mutableStateOf("LOCAL LIBRARY") }
    var searchQuery by remember { mutableStateOf("") }

    var localTracks by remember { mutableStateOf<List<Track>>(emptyList()) }
    var displayed by remember { mutableStateOf<List<Track>>(emptyList()) }
    var albums by remember { mutableStateOf<List<AlbumItem>>(emptyList()) }
    var artists by remember { mutableStateOf<List<ArtistItem>>(emptyList()) }
    var playlists by remember { mutableStateOf<List<PlaylistItem>>(emptyList()) }

    var playback by remember { mutableStateOf(PlaybackState()) }
    var settings by remember { mutableStateOf(JSONObject()) }
    var cover by remember { mutableStateOf<Bitmap?>(null) }
    var lyrics by remember { mutableStateOf<List<LyricLine>>(emptyList()) }
    var pipelineText by remember { mutableStateOf("") }
    var verdict by remember { mutableStateOf<List<Triple<String, Boolean, String>>>(emptyList()) }

    fun refreshSettings() {
        val result = parseCoreResult(RustCore.settingsJson())
        if (result.ok) settings = result.dataObject()
    }

    fun startService() {
        ContextCompat.startForegroundService(
            context,
            Intent(context, PlaybackService::class.java),
        )
    }

    fun loadLocal() {
        scope.launch {
            busy = true
            val tracks = withContext(Dispatchers.IO) {
                runCatching { MediaStoreLibrary.load(context) }.getOrElse { emptyList() }
            }
            localTracks = tracks
            if (mode == Mode.LOCAL && chip == Chip.SONGS) {
                displayed = tracks
                listLabel = "LOCAL LIBRARY (${tracks.size})"
            }
            status = if (tracks.isEmpty()) {
                "No local songs found. Grant audio permission, then rescan."
            } else {
                ""
            }
            busy = false
        }
    }

    fun serverCall(label: String, call: () -> String, onData: (CoreResult) -> Unit) {
        scope.launch {
            busy = true
            status = label
            val result = withContext(Dispatchers.IO) { parseCoreResult(call()) }
            busy = false
            if (result.ok) {
                status = ""
                onData(result)
            } else {
                status = result.error ?: "Server request failed"
            }
        }
    }

    fun loadStreamSongs() {
        serverCall("Loading songs from server...", { RustCore.allSongsJson() }) { result ->
            displayed = Track.listFromJson(result.dataArray())
            listLabel = "ALL SONGS (${displayed.size})"
        }
    }

    fun loadStreamChip(target: Chip) {
        when (target) {
            Chip.SONGS -> loadStreamSongs()
            Chip.ALBUMS -> serverCall("Loading albums...", { RustCore.albumsJson() }) {
                albums = AlbumItem.listFromJson(it.dataArray())
                listLabel = "ALBUMS (${albums.size})"
            }
            Chip.ARTISTS -> serverCall("Loading artists...", { RustCore.artistsJson() }) {
                artists = ArtistItem.listFromJson(it.dataArray())
                listLabel = "ARTISTS (${artists.size})"
            }
            Chip.PLAYLISTS -> serverCall("Loading playlists...", { RustCore.playlistsJson() }) {
                playlists = PlaylistItem.listFromJson(it.dataArray())
                listLabel = "PLAYLISTS (${playlists.size})"
            }
        }
    }

    fun localGroups(target: Chip) {
        when (target) {
            Chip.SONGS -> {
                displayed = localTracks
                listLabel = "LOCAL LIBRARY (${localTracks.size})"
            }
            Chip.ALBUMS -> {
                albums = localTracks.groupBy { it.album.ifEmpty { "Unknown album" } }
                    .map { (name, tracks) ->
                        AlbumItem(
                            id = name, name = name,
                            artist = tracks.firstOrNull()?.artist ?: "",
                            year = null, songCount = tracks.size, coverId = null,
                        )
                    }.sortedBy { it.name.lowercase() }
                listLabel = "LOCAL ALBUMS (${albums.size})"
            }
            Chip.ARTISTS -> {
                artists = localTracks.groupBy { it.artist }
                    .map { (name, tracks) ->
                        ArtistItem(
                            id = name, name = name,
                            albumCount = tracks.map { it.album }.distinct().size,
                        )
                    }.sortedBy { it.name.lowercase() }
                listLabel = "LOCAL ARTISTS (${artists.size})"
            }
            Chip.PLAYLISTS -> Unit // Playlists exist only in STREAM mode.
        }
    }

    val permissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { loadLocal() }

    LaunchedEffect(Unit) {
        refreshSettings()
        playback = PlaybackState.fromCore(RustCore.stateJson())
        if (playback.track != null) startService()
        val audioPermission = if (Build.VERSION.SDK_INT >= 33) {
            Manifest.permission.READ_MEDIA_AUDIO
        } else {
            Manifest.permission.READ_EXTERNAL_STORAGE
        }
        val wanted = mutableListOf<String>()
        if (ContextCompat.checkSelfPermission(context, audioPermission) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            wanted += audioPermission
        }
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            wanted += Manifest.permission.POST_NOTIFICATIONS
        }
        if (wanted.isEmpty()) loadLocal() else permissionLauncher.launch(wanted.toTypedArray())
    }

    // Poll core state: position, auto-advance, notification actions.
    LaunchedEffect(Unit) {
        while (true) {
            playback = PlaybackState.fromCore(RustCore.stateJson())
            if (screen == Screen.NOW_PLAYING) {
                val result = parseCoreResult(RustCore.pipelineJson())
                if (result.ok) {
                    val data = result.dataObject()
                    pipelineText = data.optString("text")
                    val array = data.optJSONArray("verdict") ?: JSONArray()
                    verdict = (0 until array.length()).map {
                        val o = array.getJSONObject(it)
                        Triple(
                            o.optString("label"),
                            o.optBoolean("passed"),
                            o.optString("detail"),
                        )
                    }
                }
            }
            delay(300)
        }
    }

    // Cover + lyrics follow the current track.
    val currentKey = playback.track?.key
    LaunchedEffect(currentKey) {
        val track = playback.track
        cover = null
        lyrics = emptyList()
        if (track != null) {
            val trackJson = track.toJson().toString()
            cover = withContext(Dispatchers.IO) {
                RustCore.coverArtBytes(trackJson)?.let { bytes ->
                    BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                }
            }
            val result = withContext(Dispatchers.IO) {
                parseCoreResult(RustCore.lyricsJson(trackJson))
            }
            if (result.ok) lyrics = LyricLine.listFromJson(result.dataArray())
        }
    }

    fun playFromList(index: Int) {
        RustCore.setQueue(Track.listToJson(displayed), index)
        startService()
        playback = PlaybackState.fromCore(RustCore.stateJson())
    }

    Column(modifier = Modifier.fillMaxSize().statusBarsPadding()) {
        // Header
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(
                modifier = Modifier.size(34.dp).clip(CircleShape).background(Accent),
                contentAlignment = Alignment.Center,
            ) {
                Box(modifier = Modifier.size(10.dp).clip(CircleShape).background(Paper))
            }
            Spacer(Modifier.size(10.dp))
            Text("RUSTUNE", fontWeight = FontWeight.Bold, fontSize = 20.sp, letterSpacing = 2.sp)
            Spacer(Modifier.weight(1f))
            TextButtonLike(if (screen == Screen.SETTINGS) "BROWSE" else "SETTINGS") {
                screen = if (screen == Screen.SETTINGS) Screen.BROWSE else Screen.SETTINGS
                if (screen == Screen.SETTINGS) refreshSettings()
            }
        }

        when (screen) {
            Screen.SETTINGS -> SettingsPane(
                settings = settings,
                onSettingsChanged = { refreshSettings() },
                onStatus = { status = it },
                modifier = Modifier.weight(1f),
            )
            Screen.NOW_PLAYING -> NowPlayingPane(
                playback = playback,
                cover = cover,
                lyrics = lyrics,
                pipelineText = pipelineText,
                verdict = verdict,
                onBack = { screen = Screen.BROWSE },
                modifier = Modifier.weight(1f),
            )
            Screen.BROWSE -> Column(modifier = Modifier.weight(1f)) {
                // LOCAL / STREAM segmented control
                Row(
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    SegmentButton("LOCAL", mode == Mode.LOCAL, Modifier.weight(1f)) {
                        mode = Mode.LOCAL
                        if (chip == Chip.PLAYLISTS) chip = Chip.SONGS
                        localGroups(chip)
                    }
                    SegmentButton("STREAM", mode == Mode.STREAM, Modifier.weight(1f)) {
                        mode = Mode.STREAM
                        refreshSettings()
                        if (settings.optBoolean("configured")) loadStreamChip(chip)
                    }
                }
                Spacer(Modifier.height(10.dp))

                if (mode == Mode.STREAM && !settings.optBoolean("configured")) {
                    LoginGate(
                        settings = settings,
                        busy = busy,
                        onConnect = { url, user, password ->
                            val payload = JSONObject()
                                .put("serverUrl", url)
                                .put("username", user)
                                .put("password", password)
                            RustCore.saveServer(payload.toString())
                            refreshSettings()
                            serverCall("Connecting to your server...", { RustCore.pingJson() }) {
                                val info = it.dataObject()
                                status = "Connected to ${info.optString("serverType")} " +
                                    info.optString("serverVersion")
                                loadStreamSongs()
                            }
                        },
                    )
                } else {
                    // One menu: Songs / Artists / Albums (+ Playlists in STREAM)
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        val chips = if (mode == Mode.STREAM) {
                            listOf(Chip.SONGS, Chip.ARTISTS, Chip.ALBUMS, Chip.PLAYLISTS)
                        } else {
                            listOf(Chip.SONGS, Chip.ARTISTS, Chip.ALBUMS)
                        }
                        chips.forEach { target ->
                            SegmentButton(target.name, chip == target, Modifier.weight(1f)) {
                                chip = target
                                if (mode == Mode.LOCAL) localGroups(target)
                                else loadStreamChip(target)
                            }
                        }
                    }
                    Spacer(Modifier.height(8.dp))
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        OutlinedTextField(
                            value = searchQuery,
                            onValueChange = { searchQuery = it },
                            label = { Text("Search") },
                            singleLine = true,
                            modifier = Modifier.weight(1f),
                        )
                        Button(onClick = {
                            if (mode == Mode.LOCAL) {
                                val q = searchQuery.lowercase()
                                displayed = localTracks.filter {
                                    it.title.lowercase().contains(q) ||
                                        it.artist.lowercase().contains(q) ||
                                        it.album.lowercase().contains(q)
                                }
                                chip = Chip.SONGS
                                listLabel = "SEARCH (${displayed.size})"
                            } else {
                                chip = Chip.SONGS
                                serverCall(
                                    "Searching...",
                                    { RustCore.searchJson(searchQuery) },
                                ) {
                                    displayed = Track.listFromJson(it.dataArray())
                                    listLabel = "SEARCH (${displayed.size})"
                                }
                            }
                        }) { Text("GO") }
                        if (mode == Mode.LOCAL) {
                            OutlinedButton(onClick = { loadLocal() }) { Text("RESCAN") }
                        }
                    }
                    Text(
                        listLabel,
                        color = Muted,
                        fontSize = 12.sp,
                        letterSpacing = 1.sp,
                        modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp),
                    )

                    Box(modifier = Modifier.weight(1f)) {
                        when {
                            chip == Chip.ALBUMS -> LazyColumn(Modifier.fillMaxSize()) {
                                itemsIndexed(albums) { _, album ->
                                    ListRow(
                                        title = album.name,
                                        subtitle = listOfNotNull(
                                            album.artist.ifEmpty { null },
                                            album.year?.toString(),
                                            "${album.songCount} songs",
                                        ).joinToString(" · "),
                                    ) {
                                        if (mode == Mode.LOCAL) {
                                            displayed = localTracks.filter {
                                                it.album.ifEmpty { "Unknown album" } == album.id
                                            }
                                            chip = Chip.SONGS
                                            listLabel = "ALBUM — ${album.name.uppercase()}"
                                        } else {
                                            serverCall(
                                                "Loading album...",
                                                { RustCore.albumTracksJson(album.id) },
                                            ) {
                                                displayed = Track.listFromJson(it.dataArray())
                                                chip = Chip.SONGS
                                                listLabel = "ALBUM — ${album.name.uppercase()}"
                                            }
                                        }
                                    }
                                }
                            }
                            chip == Chip.ARTISTS -> LazyColumn(Modifier.fillMaxSize()) {
                                itemsIndexed(artists) { _, artist ->
                                    ListRow(
                                        title = artist.name,
                                        subtitle = "${artist.albumCount} albums",
                                    ) {
                                        if (mode == Mode.LOCAL) {
                                            displayed = localTracks.filter {
                                                it.artist == artist.id
                                            }
                                            chip = Chip.SONGS
                                            listLabel = "ARTIST — ${artist.name.uppercase()}"
                                        } else {
                                            serverCall(
                                                "Loading artist...",
                                                { RustCore.searchJson(artist.name) },
                                            ) {
                                                displayed = Track.listFromJson(it.dataArray())
                                                    .filter {
                                                        it.artist.equals(
                                                            artist.name,
                                                            ignoreCase = true,
                                                        )
                                                    }
                                                chip = Chip.SONGS
                                                listLabel = "ARTIST — ${artist.name.uppercase()}"
                                            }
                                        }
                                    }
                                }
                            }
                            chip == Chip.PLAYLISTS -> PlaylistPane(
                                playlists = playlists,
                                currentTrack = playback.track,
                                onOpen = { playlist ->
                                    serverCall(
                                        "Loading playlist...",
                                        { RustCore.playlistTracksJson(playlist.id) },
                                    ) {
                                        displayed = Track.listFromJson(it.dataArray())
                                        chip = Chip.SONGS
                                        listLabel = "PLAYLIST — ${playlist.name.uppercase()}"
                                    }
                                },
                                onCreateFromQueue = { name ->
                                    val ids = playback.queue.filter { it.isServer }
                                        .map { it.sourceId }
                                    serverCall(
                                        "Creating playlist...",
                                        {
                                            RustCore.createPlaylistJson(
                                                name,
                                                JSONArray(ids).toString(),
                                            )
                                        },
                                    ) {
                                        status = "Playlist created."
                                        loadStreamChip(Chip.PLAYLISTS)
                                    }
                                },
                                onDelete = { playlist ->
                                    serverCall(
                                        "Deleting playlist...",
                                        { RustCore.deletePlaylistJson(playlist.id) },
                                    ) {
                                        status = "Playlist deleted."
                                        loadStreamChip(Chip.PLAYLISTS)
                                    }
                                },
                                onAddCurrent = { playlist ->
                                    val track = playback.track
                                    if (track != null && track.isServer) {
                                        serverCall(
                                            "Adding track...",
                                            {
                                                RustCore.addToPlaylistJson(
                                                    playlist.id,
                                                    JSONArray(listOf(track.sourceId)).toString(),
                                                )
                                            },
                                        ) { status = "Added to ${playlist.name}." }
                                    } else {
                                        status = "Play a server track first."
                                    }
                                },
                            )
                            else -> LazyColumn(Modifier.fillMaxSize()) {
                                itemsIndexed(displayed) { index, track ->
                                    val active = playback.track?.key == track.key
                                    ListRow(
                                        title = track.title,
                                        subtitle = listOf(
                                            track.artist,
                                            track.album,
                                            track.sourceInfo(),
                                            formatDuration(track.durationSecs),
                                        ).filter { it.isNotEmpty() }.joinToString(" · "),
                                        active = active,
                                    ) { playFromList(index) }
                                }
                            }
                        }
                    }
                }
            }
        }

        if (busy) {
            Text("Working...", color = Muted, modifier = Modifier.padding(horizontal = 16.dp))
        }
        val shownStatus = status.ifEmpty { playback.status }
        if (shownStatus.isNotEmpty()) {
            Text(
                shownStatus,
                color = Muted,
                fontSize = 13.sp,
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 4.dp),
            )
        }

        // Mini player: tap disc/text for the full player; transport
        // buttons are separate tap targets.
        if (playback.track != null && screen != Screen.NOW_PLAYING) {
            MiniPlayer(
                playback = playback,
                cover = cover,
                onOpen = { screen = Screen.NOW_PLAYING },
            )
        }
    }
}

@Composable
private fun TextButtonLike(label: String, onClick: () -> Unit) {
    Text(
        label,
        color = Cream,
        fontSize = 13.sp,
        letterSpacing = 1.sp,
        modifier = Modifier
            .clip(RoundedCornerShape(8.dp))
            .background(Panel)
            .clickable { onClick() }
            .padding(horizontal = 12.dp, vertical = 8.dp),
    )
}

@Composable
private fun SegmentButton(
    label: String,
    selected: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    Button(
        onClick = onClick,
        modifier = modifier,
        colors = ButtonDefaults.buttonColors(
            containerColor = if (selected) Accent else Panel,
            contentColor = Cream,
        ),
        shape = RoundedCornerShape(10.dp),
    ) { Text(label, fontSize = 13.sp) }
}

@Composable
private fun ListRow(
    title: String,
    subtitle: String,
    active: Boolean = false,
    onClick: () -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clickable { onClick() }
            .background(if (active) Panel else Color.Transparent)
            .padding(horizontal = 16.dp, vertical = 10.dp),
    ) {
        Text(
            title,
            color = if (active) Accent else Cream,
            fontWeight = if (active) FontWeight.Bold else FontWeight.Normal,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        if (subtitle.isNotEmpty()) {
            Text(
                subtitle,
                color = Muted,
                fontSize = 13.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun MiniPlayer(playback: PlaybackState, cover: Bitmap?, onOpen: () -> Unit) {
    val track = playback.track ?: return
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(Panel)
            .padding(horizontal = 12.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Row(
            modifier = Modifier.weight(1f).clickable { onOpen() },
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (cover != null) {
                Image(
                    bitmap = cover.asImageBitmap(),
                    contentDescription = null,
                    modifier = Modifier.size(44.dp).clip(CircleShape),
                )
            } else {
                Box(
                    modifier = Modifier.size(44.dp).clip(CircleShape).background(Accent),
                    contentAlignment = Alignment.Center,
                ) {
                    Box(modifier = Modifier.size(12.dp).clip(CircleShape).background(Paper))
                }
            }
            Spacer(Modifier.size(10.dp))
            Column {
                Text(track.title, maxLines = 1, overflow = TextOverflow.Ellipsis)
                Text(
                    "${track.artist} · ${formatDuration(playback.positionSecs)} / " +
                        formatDuration(playback.durationSecs),
                    color = Muted,
                    fontSize = 12.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        TransportButton("PREV") { RustCore.previous() }
        TransportButton(if (playback.playing) "PAUSE" else "PLAY") {
            if (playback.playing) RustCore.pause() else RustCore.resume()
        }
        TransportButton("NEXT") { RustCore.next() }
    }
}

@Composable
private fun TransportButton(label: String, onClick: () -> Unit) {
    Text(
        label,
        fontSize = 12.sp,
        fontWeight = FontWeight.Bold,
        modifier = Modifier
            .clip(RoundedCornerShape(8.dp))
            .clickable { onClick() }
            .padding(horizontal = 8.dp, vertical = 10.dp),
    )
}

@Composable
private fun LoginGate(
    settings: JSONObject,
    busy: Boolean,
    onConnect: (String, String, String) -> Unit,
) {
    var url by remember(settings) { mutableStateOf(settings.optString("serverUrl")) }
    var user by remember(settings) { mutableStateOf(settings.optString("username")) }
    var password by remember { mutableStateOf("") }
    Column(
        modifier = Modifier.fillMaxWidth().padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text("Connect to your OpenSubsonic server", fontWeight = FontWeight.Bold)
        OutlinedTextField(
            value = url, onValueChange = { url = it },
            label = { Text("Server URL") }, singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )
        OutlinedTextField(
            value = user, onValueChange = { user = it },
            label = { Text("Username") }, singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )
        OutlinedTextField(
            value = password, onValueChange = { password = it },
            label = {
                Text(
                    if (settings.optBoolean("hasPassword")) {
                        "Password (leave empty to keep stored)"
                    } else {
                        "Password"
                    }
                )
            },
            singleLine = true,
            visualTransformation = PasswordVisualTransformation(),
            modifier = Modifier.fillMaxWidth(),
        )
        Button(
            onClick = { onConnect(url, user, password) },
            enabled = !busy && url.isNotBlank() && user.isNotBlank(),
            modifier = Modifier.fillMaxWidth(),
        ) { Text("CONNECT") }
    }
}

@Composable
private fun PlaylistPane(
    playlists: List<PlaylistItem>,
    currentTrack: Track?,
    onOpen: (PlaylistItem) -> Unit,
    onCreateFromQueue: (String) -> Unit,
    onDelete: (PlaylistItem) -> Unit,
    onAddCurrent: (PlaylistItem) -> Unit,
) {
    var newName by remember { mutableStateOf("") }
    Column(Modifier.fillMaxSize()) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            OutlinedTextField(
                value = newName, onValueChange = { newName = it },
                label = { Text("New playlist from queue") }, singleLine = true,
                modifier = Modifier.weight(1f),
            )
            Button(
                onClick = {
                    if (newName.isNotBlank()) {
                        onCreateFromQueue(newName.trim())
                        newName = ""
                    }
                },
            ) { Text("CREATE") }
        }
        LazyColumn(Modifier.weight(1f)) {
            itemsIndexed(playlists) { _, playlist ->
                Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp)) {
                    ListRow(
                        title = playlist.name,
                        subtitle = "${playlist.songCount} songs · " +
                            formatDuration(playlist.durationSecs),
                    ) { onOpen(playlist) }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedButton(
                            onClick = { onAddCurrent(playlist) },
                            enabled = currentTrack?.isServer == true,
                        ) { Text("ADD CURRENT", fontSize = 11.sp) }
                        OutlinedButton(onClick = { onDelete(playlist) }) {
                            Text("DELETE", fontSize = 11.sp)
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun NowPlayingPane(
    playback: PlaybackState,
    cover: Bitmap?,
    lyrics: List<LyricLine>,
    pipelineText: String,
    verdict: List<Triple<String, Boolean, String>>,
    onBack: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val track = playback.track
    var seekValue by remember(track?.key) { mutableStateOf<Float?>(null) }
    Column(
        modifier = modifier
            .fillMaxWidth()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Row(Modifier.fillMaxWidth()) {
            TextButtonLike("BACK") { onBack() }
            Spacer(Modifier.weight(1f))
            if (playback.bitPerfectActive) {
                Text("BIT-PERFECT", color = Accent, fontWeight = FontWeight.Bold, fontSize = 12.sp)
            }
        }
        if (track == null) {
            Text("Nothing playing", color = Muted)
            return@Column
        }
        if (cover != null) {
            Image(
                bitmap = cover.asImageBitmap(),
                contentDescription = null,
                modifier = Modifier.size(240.dp).clip(CircleShape),
            )
        } else {
            Box(
                modifier = Modifier.size(240.dp).clip(CircleShape).background(Panel),
                contentAlignment = Alignment.Center,
            ) {
                Box(
                    modifier = Modifier.size(84.dp).clip(CircleShape).background(Accent),
                    contentAlignment = Alignment.Center,
                ) {
                    Box(modifier = Modifier.size(18.dp).clip(CircleShape).background(Paper))
                }
            }
        }
        Text(track.title, fontWeight = FontWeight.Bold, fontSize = 20.sp)
        Text(
            listOf(track.artist, track.album).filter { it.isNotEmpty() }.joinToString(" — "),
            color = Muted,
        )
        if (track.sourceInfo().isNotEmpty()) {
            Text(track.sourceInfo(), color = Muted, fontSize = 12.sp)
        }
        val duration = playback.durationSecs.coerceAtLeast(0.0)
        val position = seekValue?.toDouble() ?: playback.positionSecs
        Slider(
            value = if (duration > 0) (position / duration).toFloat().coerceIn(0f, 1f) else 0f,
            onValueChange = { seekValue = it * duration.toFloat() },
            onValueChangeFinished = {
                seekValue?.let { RustCore.seek(it.toDouble()) }
                seekValue = null
            },
            modifier = Modifier.fillMaxWidth(),
        )
        Row(Modifier.fillMaxWidth()) {
            Text(formatDuration(position), color = Muted, fontSize = 12.sp)
            Spacer(Modifier.weight(1f))
            Text(formatDuration(duration), color = Muted, fontSize = 12.sp)
        }
        Row(
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            TransportButton(if (playback.shuffle) "SHUFFLE ON" else "SHUFFLE") {
                RustCore.setShuffle(!playback.shuffle)
            }
            TransportButton("PREV") { RustCore.previous() }
            Button(onClick = {
                if (playback.playing) RustCore.pause() else RustCore.resume()
            }) { Text(if (playback.playing) "PAUSE" else "PLAY") }
            TransportButton("NEXT") { RustCore.next() }
            TransportButton(
                when (playback.repeatMode) {
                    1 -> "REPEAT ALL"
                    2 -> "REPEAT ONE"
                    else -> "REPEAT OFF"
                }
            ) { RustCore.setRepeatMode((playback.repeatMode + 1) % 3) }
        }
        if (playback.outputInfo.isNotEmpty()) {
            Text(playback.outputInfo, color = Muted, fontSize = 12.sp)
        }

        if (lyrics.isNotEmpty()) {
            Spacer(Modifier.height(8.dp))
            Text("LYRICS", fontWeight = FontWeight.Bold, letterSpacing = 1.sp)
            val activeIndex = lyrics.indexOfLast { line ->
                line.startMs != null && line.startMs <= playback.positionSecs * 1000
            }
            lyrics.forEachIndexed { index, line ->
                Text(
                    line.text,
                    color = if (index == activeIndex) Accent else Muted,
                    fontWeight = if (index == activeIndex) FontWeight.Bold else FontWeight.Normal,
                )
            }
        }

        Spacer(Modifier.height(8.dp))
        Text("AUDIO PIPELINE", fontWeight = FontWeight.Bold, letterSpacing = 1.sp)
        verdict.forEach { (label, passed, detail) ->
            Row(Modifier.fillMaxWidth()) {
                Text(
                    if (passed) "PASS" else "FAIL",
                    color = if (passed) Color(0xFF7FB069) else Accent,
                    fontWeight = FontWeight.Bold,
                    fontSize = 12.sp,
                    modifier = Modifier.size(width = 44.dp, height = 18.dp),
                )
                Column {
                    Text(label, fontSize = 13.sp)
                    Text(detail, color = Muted, fontSize = 12.sp)
                }
            }
        }
        Text(
            pipelineText,
            fontFamily = FontFamily.Monospace,
            fontSize = 11.sp,
            color = Muted,
            modifier = Modifier.fillMaxWidth(),
        )
    }
}

@Composable
private fun SettingsPane(
    settings: JSONObject,
    onSettingsChanged: () -> Unit,
    onStatus: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val scope = rememberCoroutineScope()
    val audio = settings.optJSONObject("audio") ?: JSONObject()
    var devices by remember { mutableStateOf<List<Pair<String, String>>>(emptyList()) }

    fun applyAudio(change: (JSONObject) -> Unit) {
        val updated = JSONObject(audio.toString())
        change(updated)
        val payload = JSONObject()
            .put("audio", updated)
            .put("maxBitRateKbps", settings.optInt("maxBitRateKbps"))
        RustCore.applySettings(payload.toString())
        onSettingsChanged()
    }

    LaunchedEffect(Unit) {
        devices = withContext(Dispatchers.IO) {
            val result = parseCoreResult(RustCore.listOutputDevicesJson())
            if (!result.ok) {
                emptyList()
            } else {
                val array = result.dataArray()
                (0 until array.length()).map {
                    val o = array.getJSONObject(it)
                    o.optString("id") to o.optString("label")
                }
            }
        }
    }

    Column(
        modifier = modifier
            .fillMaxWidth()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text("SERVER", fontWeight = FontWeight.Bold, letterSpacing = 1.sp)
        LoginGate(settings = settings, busy = false) { url, user, password ->
            val payload = JSONObject()
                .put("serverUrl", url)
                .put("username", user)
                .put("password", password)
            RustCore.saveServer(payload.toString())
            onSettingsChanged()
            scope.launch {
                val result = withContext(Dispatchers.IO) {
                    parseCoreResult(RustCore.pingJson())
                }
                onStatus(
                    if (result.ok) {
                        "Connected to ${result.dataObject().optString("serverType")} " +
                            result.dataObject().optString("serverVersion")
                    } else {
                        result.error ?: "Connection failed"
                    }
                )
            }
        }

        Text("AUDIO", fontWeight = FontWeight.Bold, letterSpacing = 1.sp)
        ToggleRow("Bit-perfect (match source, bypass DSP)", audio.optBoolean("bit_perfect")) {
            applyAudio { a -> a.put("bit_perfect", it) }
        }
        ToggleRow("Exclusive output (direct AAudio)", audio.optBoolean("exclusive")) {
            applyAudio { a -> a.put("exclusive", it) }
        }
        ToggleRow("Low latency", audio.optBoolean("low_latency")) {
            applyAudio { a -> a.put("low_latency", it) }
        }
        ToggleRow("ReplayGain", audio.optBoolean("replay_gain")) {
            applyAudio { a -> a.put("replay_gain", it) }
        }
        ToggleRow("Mono downmix", audio.optBoolean("mono")) {
            applyAudio { a -> a.put("mono", it) }
        }
        ToggleRow("Equalizer", audio.optBoolean("eq_enabled")) {
            applyAudio { a -> a.put("eq_enabled", it) }
        }
        if (audio.optBoolean("eq_enabled")) {
            val bands = audio.optJSONArray("eq_bands_db") ?: JSONArray(listOf(0, 0, 0, 0, 0))
            val labels = listOf("60 Hz", "230 Hz", "910 Hz", "3.6 kHz", "14 kHz")
            labels.forEachIndexed { index, label ->
                SliderRow(label, bands.optDouble(index, 0.0).toFloat(), -12f, 12f) { value ->
                    applyAudio { a ->
                        val updated = JSONArray()
                        for (i in 0 until 5) {
                            updated.put(if (i == index) value.toDouble() else bands.optDouble(i, 0.0))
                        }
                        a.put("eq_bands_db", updated)
                    }
                }
            }
        }
        SliderRow("Volume", audio.optDouble("volume", 1.0).toFloat(), 0f, 1f) { value ->
            applyAudio { a -> a.put("volume", value.toDouble()) }
        }
        SliderRow("Balance", audio.optDouble("balance", 0.0).toFloat(), -1f, 1f) { value ->
            applyAudio { a -> a.put("balance", value.toDouble()) }
        }

        Text("OUTPUT DEVICE", fontWeight = FontWeight.Bold, letterSpacing = 1.sp)
        val selectedId = audio.optString("output_device_id")
        ListRow(
            title = "System default (automatic routing)",
            subtitle = "",
            active = selectedId.isEmpty(),
        ) {
            applyAudio { a ->
                a.put("output_device_id", "")
                a.put("output_device_name", "")
            }
        }
        devices.forEach { (id, label) ->
            ListRow(title = label, subtitle = id, active = id == selectedId) {
                applyAudio { a ->
                    a.put("output_device_id", id)
                    a.put("output_device_name", label)
                }
            }
        }
        Text(
            "Device changes apply to the next track, or immediately while playing.",
            color = Muted,
            fontSize = 12.sp,
        )
    }
}

@Composable
private fun ToggleRow(label: String, checked: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(label, modifier = Modifier.weight(1f))
        Switch(checked = checked, onCheckedChange = onChange)
    }
}

@Composable
private fun SliderRow(
    label: String,
    value: Float,
    min: Float,
    max: Float,
    onFinished: (Float) -> Unit,
) {
    var local by remember(value) { mutableStateOf(value) }
    Column(Modifier.fillMaxWidth()) {
        Row(Modifier.fillMaxWidth()) {
            Text(label, modifier = Modifier.weight(1f))
            Text("%.2f".format(local), color = Muted, fontSize = 12.sp)
        }
        Slider(
            value = local,
            onValueChange = { local = it },
            onValueChangeFinished = { onFinished(local) },
            valueRange = min..max,
        )
    }
}
