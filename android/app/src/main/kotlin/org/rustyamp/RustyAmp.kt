package org.rustyamp

import android.content.Context
import android.util.Log

/**
 * The Java side of the RustyAmp audio engine (librustyamp.so).
 *
 * The engine is driven from Dart. All it needs here is the application's
 * context, once, before the first engine is made: to have the system check
 * the certificates of the servers it fetches from (so that certificates the
 * user installed count), and to find the audio devices.
 */
object RustyAmp {
    private const val TAG = "RustyAmp"
    private var ready = false

    /** Hands the context over. Does nothing if the library is not part of this build. */
    @JvmStatic
    @Synchronized
    fun prepare(context: Context) {
        if (ready) return
        try {
            System.loadLibrary("rustyamp")
            ready = init(context.applicationContext) == 1
            if (!ready) Log.w(TAG, "the engine could not take the application's context")
        } catch (e: UnsatisfiedLinkError) {
            Log.i(TAG, "the engine is not part of this build")
        }
    }

    @JvmStatic
    private external fun init(context: Context): Int
}
