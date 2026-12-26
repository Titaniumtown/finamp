package org.rustyamp

import android.content.Context
import android.os.Build
import android.os.storage.StorageManager
import android.util.Log
import java.io.IOException
import kotlin.concurrent.thread

/**
 * The Java side of the RustyAmp audio engine (librustyamp.so).
 *
 * The engine is driven from Dart. All it needs here is the application's
 * context, once, before the first engine is made: to have the system check
 * the certificates of the servers it fetches from (so that certificates the
 * user installed count), and to find the audio devices. It is also told how
 * much the system would have the application keep in caches.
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
            if (ready) tellQuota(context.applicationContext)
        } catch (e: UnsatisfiedLinkError) {
            Log.i(TAG, "the engine is not part of this build")
        }
    }

    /** Says how much the system would have the application keep in caches; finding that out may take seconds. */
    private fun tellQuota(context: Context) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        thread(name = "rustyamp-quota") {
            try {
                val storage = context.getSystemService(StorageManager::class.java)
                cacheQuota(storage.getCacheQuotaBytes(storage.getUuidForPath(context.cacheDir)))
            } catch (e: IOException) {
                Log.i(TAG, "the system gives no quota for caches")
            }
        }
    }

    @JvmStatic
    private external fun cacheQuota(bytes: Long)

    @JvmStatic
    private external fun init(context: Context): Int
}
