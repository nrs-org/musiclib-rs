package app.musiclib

import android.app.Application

/** Starts the embedded tailnet node with the process, before the UI or the service need it. */
class MusiclibApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Tailnet.start(this)
    }
}
