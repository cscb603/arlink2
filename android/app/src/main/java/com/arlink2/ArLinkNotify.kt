package com.arlink2

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.media.MediaScannerConnection
import android.os.Build
import android.util.Log
import androidx.core.app.NotificationCompat
import java.io.File
import java.util.concurrent.atomic.AtomicInteger

/**
 * v2.5.11：接收端原生提示（由 Rust `notify.rs` 落盘后经 JNI 调用）。
 *
 * 为什么放 Kotlin 而不是 WebView JS：
 *   图片落盘时 WebUI 可能根本没活（App 在后台 / 锁屏 / 页面被挂起），
 *   之前 `scanMedia` 全靠前端 SSE 触发 → 后台收到图，相册不更新、也没任何通知。
 *   现在 Rust 在 `finalize_into_inbox` 落盘成功后直接回调这里 →
 *   1) 系统通知（高优先级渠道 arlink_recv：声音+震动，点开进 ARLink）
 *   2) MediaStore 递归扫描（图片/文件夹里所有照片进相册，不依赖前端）
 *
 * 线程：JNI 调用来自 Tokio worker 线程；NotificationManager 与
 * MediaScannerConnection 都是线程安全的（binder 调用）。
 */
object ArLinkNotify {
    private const val TAG = "ARLink-Notify"
    private const val CHANNEL_ID = "arlink_recv"
    @Volatile
    private var appContext: Context? = null
    private val nextId = AtomicInteger(2001)

    /** 在 Service.onCreate / MainActivity 调用，保存 applicationContext 并建通知渠道。 */
    fun init(ctx: Context) {
        appContext = ctx.applicationContext
        ensureChannel()
        Log.i(TAG, "ArLinkNotify 初始化完成")
    }

    private fun ensureChannel() {
        val ctx = appContext ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val nm = ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            if (nm.getNotificationChannel(CHANNEL_ID) != null) return
            val ch = NotificationChannel(
                CHANNEL_ID,
                "收到文件与图片",
                NotificationManager.IMPORTANCE_HIGH
            ).apply {
                description = "收到新的图片、文件或文件夹时提醒"
                enableVibration(true)
                enableLights(true)
            }
            nm.createNotificationChannel(ch)
        }
    }

    /**
     * Rust 落盘成功后调用：`(path, name, from, isDir, isImage)`。
     * JNI 签名：`(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZ)V`
     */
    @JvmStatic
    fun onFileReceived(path: String, name: String, from: String, isDir: Boolean, isImage: Boolean) {
        val ctx = appContext ?: return
        // 1) 相册收录：图片 / 文件夹内所有图片（递归，幂等）
        try {
            if (isImage || isDir) scanMediaTree(ctx, path)
        } catch (e: Exception) {
            Log.w(TAG, "scanMediaTree 失败: ${e.message}")
        }
        // 2) 系统通知
        try {
            ensureChannel()
            val kind = when {
                isDir -> "文件夹"
                isImage -> "图片"
                else -> "文件"
            }
            val fromTxt = if (from.isBlank()) "对端" else from
            val intent = Intent(ctx, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_NEW_TASK
            }
            val pi = PendingIntent.getActivity(
                ctx, 0, intent,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            )
            val n = NotificationCompat.Builder(ctx, CHANNEL_ID)
                .setContentTitle("ARLink 收到${kind}：$name")
                .setContentText("来自 $fromTxt · 已保存到 下载/ARLink")
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setPriority(NotificationCompat.PRIORITY_HIGH)
                .setAutoCancel(true)
                .setContentIntent(pi)
                .setWhen(System.currentTimeMillis())
                .setShowWhen(true)
                .build()
            val nm = ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.notify(nextId.getAndIncrement(), n)
            Log.i(TAG, "已发通知: [$kind] $name (来自 $fromTxt)")
        } catch (e: Exception) {
            Log.w(TAG, "发通知失败: ${e.message}")
        }
    }

    /** 递归收集图片并一次性通知 MediaStore（与 RevealBridge.scanMedia 逻辑一致）。 */
    private fun scanMediaTree(ctx: Context, root: String) {
        val f = File(root).canonicalFile
        if (!f.exists()) return
        val paths = mutableListOf<String>()
        val mimes = mutableListOf<String>()
        fun collect(file: File, depth: Int) {
            if (depth > 12) return
            if (file.isDirectory) {
                val kids = file.listFiles() ?: return
                for (k in kids) collect(k, depth + 1)
            } else if (file.isFile) {
                val m = guessImageMime(file.name) ?: return
                paths.add(file.absolutePath)
                mimes.add(m)
            }
        }
        collect(f, 0)
        if (paths.isEmpty()) return
        MediaScannerConnection.scanFile(
            ctx,
            paths.toTypedArray(),
            mimes.toTypedArray(),
            null
        )
        Log.i(TAG, "scanMediaTree: 已通知媒体库扫描 ${paths.size} 张图片 (根=${f.absolutePath})")
    }

    private fun guessImageMime(name: String): String? {
        val lower = name.lowercase()
        return when {
            lower.endsWith(".png") -> "image/png"
            lower.endsWith(".jpg") || lower.endsWith(".jpeg") -> "image/jpeg"
            lower.endsWith(".gif") -> "image/gif"
            lower.endsWith(".webp") -> "image/webp"
            lower.endsWith(".bmp") -> "image/bmp"
            lower.endsWith(".heic") || lower.endsWith(".heif") -> "image/heic"
            lower.endsWith(".avif") -> "image/avif"
            else -> null
        }
    }
}
