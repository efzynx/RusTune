package id.efzyn.rustune;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ServiceInfo;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.os.Build;
import android.os.IBinder;
import android.util.Log;

/**
 * Thin foreground-service stub. Android requires a Service class in the APK
 * for background media playback; every playback decision stays in Rust.
 * This class only owns the notification, the media session, audio focus,
 * and forwards user actions to Rust through {@link #nativeAction(String)}.
 */
public class PlaybackService extends Service {
    private static final String CHANNEL_ID = "rustune_playback";
    private static final int NOTIFICATION_ID = 1001;

    public static final String ACTION_UPDATE = "id.efzyn.rustune.UPDATE";
    public static final String ACTION_TOGGLE = "id.efzyn.rustune.TOGGLE";
    public static final String ACTION_NEXT = "id.efzyn.rustune.NEXT";
    public static final String ACTION_PREVIOUS = "id.efzyn.rustune.PREVIOUS";
    public static final String ACTION_STOP = "id.efzyn.rustune.STOP";

    static {
        System.loadLibrary("rustune");
    }

    private static native void nativeAction(String action);

    private MediaSession mediaSession;
    private AudioManager audioManager;
    private AudioFocusRequest focusRequest;
    private BroadcastReceiver noisyReceiver;
    private String title = "Rustune";
    private String artist = "";
    private String album = "";
    private boolean playing = false;
    private long positionMs = 0;
    private long durationMs = 0;

    private final AudioManager.OnAudioFocusChangeListener focusListener = change -> {
        if (change == AudioManager.AUDIOFOCUS_LOSS
                || change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) {
            nativeAction("pause");
        }
    };

    @Override
    public void onCreate() {
        super.onCreate();
        Log.i("rustune", "PlaybackService onCreate");
        audioManager = (AudioManager) getSystemService(Context.AUDIO_SERVICE);

        NotificationManager manager =
                (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
        if (manager != null && manager.getNotificationChannel(CHANNEL_ID) == null) {
            NotificationChannel channel = new NotificationChannel(
                    CHANNEL_ID, "Playback", NotificationManager.IMPORTANCE_LOW);
            channel.setDescription("Rustune playback controls");
            manager.createNotificationChannel(channel);
        }

        mediaSession = new MediaSession(this, "Rustune");
        mediaSession.setCallback(new MediaSession.Callback() {
            @Override public void onPlay() { nativeAction("play"); }
            @Override public void onPause() { nativeAction("pause"); }
            @Override public void onSkipToNext() { nativeAction("next"); }
            @Override public void onSkipToPrevious() { nativeAction("previous"); }
            @Override public void onStop() { stopPlayback(); }
        });
        mediaSession.setActive(true);

        noisyReceiver = new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                if (AudioManager.ACTION_AUDIO_BECOMING_NOISY.equals(intent.getAction())) {
                    nativeAction("pause");
                }
            }
        };
        registerReceiver(noisyReceiver,
                new IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY));
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent != null ? intent.getAction() : null;
        if (action == null || ACTION_UPDATE.equals(action)) {
            if (intent != null) {
                title = valueOr(intent.getStringExtra("title"), title);
                artist = valueOr(intent.getStringExtra("artist"), artist);
                album = valueOr(intent.getStringExtra("album"), album);
                playing = intent.getBooleanExtra("playing", playing);
                positionMs = intent.getLongExtra("position_ms", positionMs);
                durationMs = intent.getLongExtra("duration_ms", durationMs);
            }
            if (playing) {
                requestAudioFocus();
            }
            showNotification();
        } else if (ACTION_TOGGLE.equals(action)) {
            nativeAction("toggle");
            showNotification();
        } else if (ACTION_NEXT.equals(action)) {
            nativeAction("next");
            showNotification();
        } else if (ACTION_PREVIOUS.equals(action)) {
            nativeAction("previous");
            showNotification();
        } else if (ACTION_STOP.equals(action)) {
            stopPlayback();
        }
        return START_NOT_STICKY;
    }

    private void stopPlayback() {
        nativeAction("stop");
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
    }

    private void requestAudioFocus() {
        if (audioManager == null) {
            return;
        }
        AudioAttributes attributes = new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_MEDIA)
                .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                .build();
        focusRequest = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                .setAudioAttributes(attributes)
                .setOnAudioFocusChangeListener(focusListener)
                .build();
        audioManager.requestAudioFocus(focusRequest);
    }

    private PendingIntent serviceIntent(String action) {
        Intent intent = new Intent(this, PlaybackService.class).setAction(action);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
        // getForegroundService: notification actions must also work
        // when the app process is in the background (Android 12+
        // blocks plain startService from the background).
        if (Build.VERSION.SDK_INT >= 26) {
            return PendingIntent.getForegroundService(
                    this, action.hashCode(), intent, flags);
        }
        return PendingIntent.getService(this, action.hashCode(), intent, flags);
    }

    private void showNotification() {
        mediaSession.setMetadata(new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, title)
                .putString(MediaMetadata.METADATA_KEY_ARTIST, artist)
                .putString(MediaMetadata.METADATA_KEY_ALBUM, album)
                .putLong(MediaMetadata.METADATA_KEY_DURATION, durationMs)
                .build());
        mediaSession.setActive(true);
        mediaSession.setPlaybackState(new PlaybackState.Builder()
                .setActions(PlaybackState.ACTION_PLAY
                        | PlaybackState.ACTION_PAUSE
                        | PlaybackState.ACTION_SKIP_TO_NEXT
                        | PlaybackState.ACTION_SKIP_TO_PREVIOUS
                        | PlaybackState.ACTION_STOP)
                .setState(
                        playing ? PlaybackState.STATE_PLAYING : PlaybackState.STATE_PAUSED,
                        positionMs,
                        playing ? 1.0f : 0.0f)
                .build());

        Intent openApp = new Intent(this, android.app.NativeActivity.class)
                .setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent contentIntent = PendingIntent.getActivity(
                this, 0, openApp,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);

        Notification.Builder builder = new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(android.R.drawable.ic_media_play)
                .setContentTitle(title)
                .setContentText(artist)
                .setContentIntent(contentIntent)
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setCategory(Notification.CATEGORY_TRANSPORT)
                .setOnlyAlertOnce(true)
                .setShowWhen(false)
                .setOngoing(playing)
                .addAction(new Notification.Action.Builder(
                        android.R.drawable.ic_media_previous, "Previous",
                        serviceIntent(ACTION_PREVIOUS)).build())
                .addAction(new Notification.Action.Builder(
                        playing
                                ? android.R.drawable.ic_media_pause
                                : android.R.drawable.ic_media_play,
                        playing ? "Pause" : "Play",
                        serviceIntent(ACTION_TOGGLE)).build())
                .addAction(new Notification.Action.Builder(
                        android.R.drawable.ic_media_next, "Next",
                        serviceIntent(ACTION_NEXT)).build())
                .setStyle(new Notification.MediaStyle()
                        .setMediaSession(mediaSession.getSessionToken())
                        .setShowActionsInCompactView(0, 1, 2));
        if (Build.VERSION.SDK_INT >= 31) {
            // Show the media controls immediately instead of deferring
            // the foreground-service notification.
            builder.setForegroundServiceBehavior(
                    Notification.FOREGROUND_SERVICE_IMMEDIATE);
        }
        Notification notification = builder.build();

        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(NOTIFICATION_ID, notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
    }

    private static String valueOr(String value, String fallback) {
        return value != null && !value.isEmpty() ? value : fallback;
    }

    @Override
    public void onDestroy() {
        if (noisyReceiver != null) {
            unregisterReceiver(noisyReceiver);
        }
        if (audioManager != null && focusRequest != null) {
            audioManager.abandonAudioFocusRequest(focusRequest);
        }
        if (mediaSession != null) {
            mediaSession.setActive(false);
            mediaSession.release();
        }
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
