package com.arlink2

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat
import java.io.File

/**
 * ARLink 前台服务：保活 + 运行 Rust 核心 + 通知栏显示运行状态。
 *
 * 关键架构设计：Rust 核心（startArLink）在服务的子线程中运行，
 * 与 Activity 生命周期完全解耦。Activity 被销毁重建不会导致服务停止。
 *
 * 前台服务类型为 dataSync（Android 14+ 要求）。
 * 通知栏点击返回 MainActivity。
 */
class ArLinkService : Service() {
    companion object {
        private const val CHANNEL_ID = "arlink_service"
        private const val NOTIFICATION_ID = 1001
        private const val TAG = "ARLink-Service"
        const val EXTRA_HOME_DIR = "home_dir"
        const val EXTRA_INBOX_DIR = "inbox_dir"
        /** Activity 回到前台：持续持有组播锁，保证 mDNS 发现即时可用。 */
        const val ACTION_UI_FOREGROUND = "com.arlink2.action.UI_FOREGROUND"
        /** Activity 退到后台：改为间歇持有组播锁，省电。 */
        const val ACTION_UI_BACKGROUND = "com.arlink2.action.UI_BACKGROUND"

        // ── 组播锁省电参数（v2.2.5）──
        // 后台时每 MULTICAST_IDLE_INTERVAL_MS 获取一次、持 MULTICAST_HOLD_MS 后释放。
        // 默认 2 分钟一轮、每轮 12 秒 ≈ 90% 的时间不持锁。
        private const val MULTICAST_HOLD_MS = 12_000L
        private const val MULTICAST_IDLE_INTERVAL_MS = 120_000L
    }

    private var multicastLock: WifiManager.MulticastLock? = null
    private var rustThread: Thread? = null
    @Volatile
    private var rustRunning = false

    // ── 组播锁按需调度（v2.2.5 省电优化）──
    // 原实现在 onCreate 获取、onDestroy 才释放；而本服务是 START_STICKY 常驻前台服务，
    // 等于 MulticastLock 永久持有 → batterystats 持续标记 `+wifi_multicast`，
    // 阻止 WiFi 进入省电模式，显著增加待机耗电。
    // 现改为：前台常持（用户正在用，体验优先）；后台每 2 分钟只持 12 秒做一轮发现。
    private val lockHandler = android.os.Handler(android.os.Looper.getMainLooper())
    @Volatile
    private var uiForeground = true
    private val releaseLockRunnable = Runnable { releaseMulticastLock() }
    private val acquireLockRunnable = object : Runnable {
        override fun run() {
            if (!uiForeground) {
                acquireMulticastLock()
                lockHandler.postDelayed(releaseLockRunnable, MULTICAST_HOLD_MS)
            }
            lockHandler.postDelayed(this, MULTICAST_IDLE_INTERVAL_MS)
        }
    }

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        // v2.5.11：接收端原生通知 + 相册扫描（Rust 落盘后经 JNI 回调 ArLinkNotify）
        ArLinkNotify.init(applicationContext)
        // v2.2.5：启动时先持锁（Activity 正在拉起），并挂上后台间歇调度。
        acquireMulticastLock()
        lockHandler.postDelayed(acquireLockRunnable, MULTICAST_IDLE_INTERVAL_MS)
        // v2.2.2 传输修复：初始化 ndk-context。
        // 传入 applicationContext（生命周期与进程一致，不会因 Service 销毁而失效）。
        // Rust 侧已修复：将 JNI 局部引用转为全局引用，防止 use-after-free 导致闪退。
        try {
            ArLinkNative.initContext(applicationContext)
            Log.i(TAG, "ndk-context 初始化成功（applicationContext 全局引用）")
        } catch (e: Exception) {
            Log.e(TAG, "ndk-context 初始化失败: ${e.message}", e)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // v2.2.5：Activity 前后台切换时调整组播锁策略（省电）。
        when (intent?.action) {
            ACTION_UI_FOREGROUND -> handleUiForeground(true)
            ACTION_UI_BACKGROUND -> handleUiForeground(false)
        }
        val notification = buildNotification()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(
                NOTIFICATION_ID,
                notification,
                android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }

        // 启动 Rust 核心（在子线程中，阻塞运行）
        // 防止重复启动
        if (!rustRunning) {
            val homeDir = intent?.getStringExtra(EXTRA_HOME_DIR) ?: run {
                val defaultHome = File(filesDir, "arlink").absolutePath
                File(defaultHome).mkdirs()
                defaultHome
            }
            val inboxDir = intent?.getStringExtra(EXTRA_INBOX_DIR) ?: resolveInboxDir()

            Log.i(TAG, "启动 Rust 核心, home=$homeDir, inbox=$inboxDir")
            rustRunning = true
            rustThread = Thread {
                try {
                    val result = ArLinkNative.startArLink(homeDir, inboxDir)
                    Log.i(TAG, "Rust 核心退出, result=$result")
                } catch (e: Exception) {
                    Log.e(TAG, "Rust 核心异常: ${e.message}", e)
                } finally {
                    rustRunning = false
                }
            }.apply {
                name = "arlink-rust"
                start()
            }
        }

        return START_STICKY
    }

    override fun onDestroy() {
        Log.i(TAG, "服务销毁，停止 Rust 核心")
        rustRunning = false
        try {
            ArLinkNative.stopArLink()
        } catch (e: Exception) {
            Log.e(TAG, "停止 Rust 核心异常: ${e.message}")
        }
        rustThread?.interrupt()
        lockHandler.removeCallbacks(acquireLockRunnable)
        lockHandler.removeCallbacks(releaseLockRunnable)
        releaseMulticastLock()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    /**
     * 解析收件箱目录：优先使用公共 Download/ARLink/（用户在文件管理器可见），
     * 若权限不足无法创建，则回退到应用外部私有目录（至少不会崩溃）。
     *
     * v2.3.0 阶段 0：每个分支都打日志，用真机 logcat 校准落点推断
     * （白皮书 §2：需确认是公共 /storage/emulated/0/Download/ARLink
     *  还是私有 /storage/emulated/0/Android/data/com.arlink2/files/Download）。
     */
    private fun resolveInboxDir(): String {
        val publicDir = android.os.Environment.getExternalStoragePublicDirectory(
            android.os.Environment.DIRECTORY_DOWNLOADS
        )
        val appExternal = getExternalFilesDir(android.os.Environment.DIRECTORY_DOWNLOADS)
        val internal = File(filesDir, "inbox").absolutePath
        Log.i(
            TAG,
            "resolveInboxDir 诊断: SDK_INT=${Build.VERSION.SDK_INT} " +
                "公共Download=${publicDir.absolutePath} " +
                "应用外部Download=${appExternal?.absolutePath} " +
                "内部files/inbox=$internal"
        )
        try {
            val publicDownload = File(publicDownloadRoot(), "ARLink")
            val mkdirsOk = publicDownload.mkdirs() || publicDownload.isDirectory
            Log.i(TAG, "resolveInboxDir: 候选=${publicDownload.absolutePath} mkdirs/isDirectory=$mkdirsOk")
            if (mkdirsOk) {
                val probe = File(publicDownload, ".write_test")
                val probeOk = probe.createNewFile()
                Log.i(TAG, "resolveInboxDir: 写探针 createNewFile=$probeOk")
                if (probeOk) {
                    probe.delete()
                    Log.i(TAG, "resolveInboxDir => 命中【公共目录】${publicDownload.absolutePath}")
                    return publicDownload.absolutePath
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "resolveInboxDir: 公共目录不可用: ${e.javaClass.simpleName}: ${e.message}")
        }
        val fallback = appExternal?.absolutePath ?: internal
        Log.i(TAG, "resolveInboxDir => 回退【应用私有目录】$fallback")
        return fallback
    }

    /** 仅用于阶段 0 诊断：单独取公共 Download 根目录，便于打印绝对路径。 */
    private fun publicDownloadRoot(): File =
        android.os.Environment.getExternalStoragePublicDirectory(
            android.os.Environment.DIRECTORY_DOWNLOADS
        )

    /**
     * 获取 WiFi 多播锁：Android 默认过滤多播流量以省电，
     * 必须获取 MulticastLock 才能接收 mDNS 浏览响应（发现其他设备）。
     * 这是 peat/LocalSend 等项目在 Android 上的标准做法。
     */
    /** 幂等：已持有则直接返回，可安全重复调用。 */
    private fun acquireMulticastLock() {
        try {
            val existing = multicastLock
            if (existing != null && existing.isHeld) return
            val wifiManager = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            // 非引用计数：acquire/release 一一对应，适合「按需获取、用完释放」的调度模式。
            multicastLock = wifiManager.createMulticastLock("arlink-mdns").apply {
                setReferenceCounted(false)
                acquire()
            }
            Log.i(TAG, "MulticastLock 已获取，mDNS 浏览可用")
        } catch (e: Exception) {
            Log.e(TAG, "获取 MulticastLock 失败: ${e.message}")
        }
    }

    /** 处理 Activity 前后台切换，调整组播锁策略。 */
    private fun handleUiForeground(foreground: Boolean) {
        uiForeground = foreground
        lockHandler.removeCallbacks(releaseLockRunnable)
        if (foreground) {
            acquireMulticastLock()
            Log.i(TAG, "界面前台：组播锁常驻")
        } else {
            releaseMulticastLock()
            Log.i(TAG, "界面后台：组播锁改为间歇持有（每 2 分钟持有 12 秒）")
        }
    }

    private fun releaseMulticastLock() {
        try {
            multicastLock?.let {
                if (it.isHeld) {
                    it.release()
                    Log.i(TAG, "MulticastLock 已释放")
                }
            }
            multicastLock = null
        } catch (e: Exception) {
            Log.e(TAG, "释放 MulticastLock 失败: ${e.message}")
        }
    }

    private fun createNotificationChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                CHANNEL_ID,
                "ARLink 传输服务",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                description = "ARLink P2P 文件传输后台服务"
                setShowBadge(false)
            }
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.createNotificationChannel(channel)
        }
    }

    private fun buildNotification(): Notification {
        val intent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val pendingIntent = PendingIntent.getActivity(
            this, 0, intent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("ARLink · 星传")
            .setContentText("P2P 传输服务运行中")
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentIntent(pendingIntent)
            .setOngoing(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }
}
