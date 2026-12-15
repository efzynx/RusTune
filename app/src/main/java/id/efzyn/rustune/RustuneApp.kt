package id.efzyn.rustune

import android.app.Application

/**
 * Initializes the Rust core once per process, before any activity or
 * service needs it. Playback state lives in the core, so it survives
 * activity recreation and backgrounding.
 */
class RustuneApp : Application() {
    override fun onCreate() {
        super.onCreate()
        RustCore.init(applicationContext, filesDir.absolutePath)
    }
}
