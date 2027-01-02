package com.arlink2

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.provider.MediaStore
import android.media.MediaScannerConnection
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import android.webkit.JsPromptResult
import android.webkit.JsResult
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.LinearLayout
import android.widget.Toast
import android.util.Log
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.appcompat.widget.PopupMenu
import androidx.core.content.ContextCompat
import java.io.BufferedReader
import java.io.File
import java.io.InputStreamReader
import java.net.InetSocketAddress
import java.net.Socket

/**
 * ARLink 主界面：WebView 加载本地 Rust HTTP 服务 (http://127.0.0.1:8221)。
 *
 * 启动时实时显示 Rust 侧 logcat 日志（tag: ARLink），方便诊断启动问题。
 */
class MainActivity : AppCompatActivity() {
    companion object {
        private const val TAG = "ARLink-Activity"
    }

    private lateinit var webView: WebView
    private lateinit var loadingLayout: LinearLayout
    private lateinit var loadingText: TextView
    private lateinit var loadingProgress: ProgressBar
    private lateinit var retryButton: Button
    private lateinit var copyLogButton: Button
    private lateinit var logText: TextView
    private lateinit var logScroll: ScrollView
    private lateinit var logPanel: LinearLayout
    private lateinit var overflowButton: Button
    private lateinit var closeLogButton: Button
    private var logVisible = false
    private var filePathCallback: ValueCallback<Array<Uri>>? = null
    /** 冷启动从系统分享进入时，页面还没加载完，先把落盘路径暂存，onPageFinished 后派发。 */
    private var pendingSharePaths: List<String>? = null
    private val handler = Handler(Looper.getMainLooper())
    private var logcatProcess: Process? = null
    private var logcatThread: Thread? = null
    private var pollCount = 0
    private val maxPollCount = 60

    // ── 日志环形缓冲（v2.2.4 性能修复）───────────────────────────────────
    // 旧实现：StringBuilder + 每读一行就 handler.post 一次 + lines()/joinToString()。
    //   实测 iroh 每秒产生 160+ 行日志 → 主线程每秒执行 160 次「拆 500 个 String 再 join」，
    //   ≈ 8 万次 String 分配/秒 → 主线程 CPU 91%、GC 线程 38%，输入框点了半天没反应。
    // 新实现：后台线程只写环形缓冲（O(1)），主线程最多每 LOG_FLUSH_INTERVAL_MS 合并刷新一次，
    //   且日志面板隐藏时完全不往主线程派发任务。
    private val maxLogLines = 500
    private val logFlushIntervalMs = 400L
    private val logLock = Any()
    private val logLines = ArrayDeque<String>(maxLogLines + 16)
    @Volatile private var logDirty = false
    @Volatile private var flushScheduled = false
    /** 诊断线程开关：release 默认关闭（每秒 HTTP 轮询 + 每 15 秒全网扫描，白白耗电抢 CPU）。 */
    private val diagnosticEnabled = false

    /**
     * v2.3.3：统一接管「相册多选 / 文件管理器多选」的原生选择器结果。
     *
     * 旧实现用 ActivityResultContracts.GetMultipleContents() + 全部类型 MIME（底层
     * ACTION_GET_CONTENT），在小米/HyperOS 上直接落到「最近文件/内部存储列表」，
     * 进不了图库，也看不到相册网格。
     *
     * 新实现按入口分别发 ACTION_PICK（图库多选）与 ACTION_OPEN_DOCUMENT（任意文件多选），
     * 两者都通过 EXTRA_ALLOW_MULTIPLE 支持多选，结果统一从 ClipData / data.getData 提取，
     * 交回 WebView 的 ValueCallback。取消时必须回调 null，否则 <input type=file> 会永久挂起。
     */
    private val pickerLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        val cb = filePathCallback
        filePathCallback = null
        if (result.resultCode != RESULT_OK || cb == null) {
            cb?.onReceiveValue(null)
            return@registerForActivityResult
        }
        val data = result.data
        val uris = mutableListOf<Uri>()
        data?.clipData?.let { clip ->
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i).uri?.let { uris.add(it) }
            }
        }
        if (uris.isEmpty()) {
            data?.data?.let { uris.add(it) }
        }
        if (uris.isEmpty()) {
            cb.onReceiveValue(null)
            return@registerForActivityResult
        }
        // 给本包授予每个 Uri 的临时读权限，确保 WebView 侧 File 读取稳定（含 ACTION_PICK 的 media Uri）
        for (uri in uris) {
            runCatching {
                grantUriPermission(packageName, uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
        }
        cb.onReceiveValue(uris.toTypedArray())
    }

    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) {
        startArLinkService()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
        webView = findViewById(R.id.webview)
        loadingLayout = findViewById(R.id.loading_layout)
        loadingText = findViewById(R.id.loading_text)
        loadingProgress = findViewById(R.id.loading_progress)
        retryButton = findViewById(R.id.retry_button)
        copyLogButton = findViewById(R.id.copy_log_button)
        logText = findViewById(R.id.log_text)
        logScroll = findViewById(R.id.log_scroll)
        logPanel = findViewById(R.id.log_panel)
        overflowButton = findViewById(R.id.overflow_button)
        closeLogButton = findViewById(R.id.close_log_button)

        retryButton.setOnClickListener { retryStartup() }
        copyLogButton.setOnClickListener { copyLogToClipboard() }
        overflowButton.setOnClickListener { showOverflowMenu() }
        closeLogButton.setOnClickListener { toggleLog() }

        setupWebView()
        startLogcatCapture()

        val perms = mutableListOf<String>()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            perms.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        // 存储权限：发送文件时需要读取用户文件
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            // Android 13+：细分媒体权限
            perms.add(Manifest.permission.READ_MEDIA_IMAGES)
            perms.add(Manifest.permission.READ_MEDIA_VIDEO)
            perms.add(Manifest.permission.READ_MEDIA_AUDIO)
        } else {
            // Android 12 及以下：READ_EXTERNAL_STORAGE
            perms.add(Manifest.permission.READ_EXTERNAL_STORAGE)
        }
        // Android 9 及以下：写公共目录需要 WRITE_EXTERNAL_STORAGE
        if (Build.VERSION.SDK_INT <= Build.VERSION_CODES.P) {
            perms.add(Manifest.permission.WRITE_EXTERNAL_STORAGE)
        }
        if (perms.isNotEmpty() && perms.any {
                ContextCompat.checkSelfPermission(this, it) != PackageManager.PERMISSION_GRANTED
            }) {
            permissionLauncher.launch(perms.toTypedArray())
        } else {
            startArLinkService()
        }
        // v2.5 P1：系统「分享到 ARLink」冷启动入口
        handleShareIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleShareIntent(intent)
    }

    /**
     * v2.5 P1：接收系统分享（ACTION_SEND / ACTION_SEND_MULTIPLE）。
     *
     * 把 content:// Uri 流式拷贝到应用私有 tmp/arlink_share/，再调 WebView 的
     * nativeDrop(paths) 走 /api/send 零拷贝发送管道——不把大文件塞进 JS 字符串，
     * 也不依赖 WebView 读 content:// 的权限。
     */
    @Suppress("DEPRECATION")
    private fun handleShareIntent(intent: Intent?) {
        if (intent == null) return
        val action = intent.action
        if (action != Intent.ACTION_SEND && action != Intent.ACTION_SEND_MULTIPLE) return
        val uris = mutableListOf<Uri>()
        if (action == Intent.ACTION_SEND) {
            (intent.getParcelableExtra(Intent.EXTRA_STREAM) as? Uri)?.let { uris.add(it) }
        } else {
            intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)?.let { uris.addAll(it) }
        }
        intent.clipData?.let { clip ->
            for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let { uris.add(it) }
        }
        // adb / 部分第三方分享只给 data: Uri，补兜底
        intent.data?.let { uris.add(it) }
        if (uris.isEmpty()) return
        Log.i(TAG, "系统分享入口收到 ${uris.size} 个文件")
        Thread {
            val paths = mutableListOf<String>()
            val shareRoot = File(File(filesDir, "arlink/tmp"), "arlink_share")
            val dir = File(shareRoot, java.util.UUID.randomUUID().toString())
            dir.mkdirs()
            for (uri in uris) {
                val raw = queryDisplayName(uri) ?: "shared_${System.currentTimeMillis()}.bin"
                val safe = raw.replace(Regex("[\\\\/:*?\"<>|]"), "_").trim('.')
                val dst = File(dir, safe.ifEmpty { "shared.bin" })
                runCatching {
                    contentResolver.openInputStream(uri)?.use { input ->
                        dst.outputStream().use { out -> input.copyTo(out) }
                    }
                    if (dst.exists() && dst.length() > 0) paths.add(dst.absolutePath)
                }.onFailure { Log.w(TAG, "分享文件拷贝失败 $uri: ${it.message}") }
            }
            if (paths.isEmpty()) {
                runOnUiThread {
                    Toast.makeText(this@MainActivity, "分享失败：无法读取所选文件", Toast.LENGTH_SHORT).show()
                }
                return@Thread
            }
            runOnUiThread {
                dispatchSharePaths(paths)
                Toast.makeText(
                    this@MainActivity,
                    "已收到 ${paths.size} 个分享文件，正在发送…",
                    Toast.LENGTH_SHORT
                ).show()
            }
        }.start()
    }

    private fun queryDisplayName(uri: Uri): String? = try {
        contentResolver.query(uri, null, null, null, null)?.use { c ->
            val idx = c.getColumnIndex(android.provider.OpenableColumns.DISPLAY_NAME)
            if (idx >= 0 && c.moveToFirst()) c.getString(idx) else null
        }
    } catch (_: Exception) {
        null
    }

    private fun dispatchSharePaths(paths: List<String>) {
        // 冷启动时页面尚未加载，先暂存，onPageFinished 后补派发
        val url = webView.url
        if (url == null || !url.startsWith("http://127.0.0.1")) {
            pendingSharePaths = paths
            return
        }
        val arr = paths.joinToString(",", "[", "]") {
            "\"" + it.replace("\\", "\\\\").replace("\"", "\\\"") + "\""
        }
        val js = "if(typeof nativeDrop==='function')nativeDrop($arr);"
        webView.evaluateJavascript(js, null)
    }

    /**
     * 启动 logcat 捕获：先清空，然后实时读取 ARLink tag 的日志。
     */
    private fun startLogcatCapture() {
        try {
            // 清空现有日志
            Runtime.getRuntime().exec("logcat -c")
        } catch (_: Exception) {}

        logcatThread = Thread {
            try {
                // 只显示 ARLink tag 的 Info 及以上级别日志
                val process = Runtime.getRuntime().exec(
                    arrayOf("logcat", "-v", "time", "ARLink:I", "*:S")
                )
                logcatProcess = process
                val reader = BufferedReader(InputStreamReader(process.inputStream))
                var line: String?
                while (reader.readLine().also { line = it } != null) {
                    val l = line ?: continue
                    // 过滤掉空行和纯分隔线
                    if (l.isBlank()) continue
                    // 高频噪声在后台线程就地丢弃，绝不让它进缓冲区、更不碰主线程
                    if (isLogNoise(l)) continue
                    appendLog(l)
                }
            } catch (e: Exception) {
                appendLog("[logcat 读取异常] ${e.message}")
            }
        }.apply {
            name = "logcat-capture"
            start()
        }
    }

    /**
     * 日志噪声过滤（只在后台线程调用）。
     *
     * 实测：iroh::socket::* 占全部日志约 96%（poll_send 每秒 160+ 行），对排查问题毫无价值，
     * 却会冲垮缓冲区并拖死主线程。这里保留 iroh::endpoint / iroh::protocol / iroh::net_report
     * 等低频但有诊断价值的连接事件，以及 ARLink 自身日志。
     */
    private fun isLogNoise(line: String): Boolean =
        line.contains("iroh::socket::") ||
        line.contains("poll_send") ||
        line.contains("quinn_proto") ||
        line.contains("rustls::")

    /**
     * 追加一行日志。**只写环形缓冲，O(1)，绝不触碰主线程。**
     * 可安全地在任意后台线程高频调用。
     */
    private fun appendLog(line: String) {
        synchronized(logLock) {
            while (logLines.size >= maxLogLines) logLines.removeFirst()
            logLines.addLast(line)
            logDirty = true
        }
        scheduleLogFlush()
    }

    /**
     * 合并刷新：无论一秒内来了多少行日志，主线程最多每 [logFlushIntervalMs] 被派发一次任务。
     * 日志面板隐藏时干脆不派发——后台照样记录，需要时打开面板/复制即可看到全部。
     */
    private fun scheduleLogFlush() {
        if (!logVisible) return
        if (flushScheduled) return
        flushScheduled = true
        handler.postDelayed({
            flushScheduled = false
            renderLogIfDirty()
        }, logFlushIntervalMs)
    }

    /** 主线程执行：仅当缓冲有变化时才重建文本，避免无谓的字符串拼接与布局重排。 */
    private fun renderLogIfDirty() {
        if (!logVisible) return
        val text: String?
        synchronized(logLock) {
            if (!logDirty) return
            logDirty = false
            text = logLines.joinToString("\n")
        }
        if (text != null) {
            logText.text = text
            logScroll.post { logScroll.fullScroll(View.FOCUS_DOWN) }
        }
    }

    /** 取全部日志文本（复制/展开面板时用）。 */
    private fun snapshotLog(): String = synchronized(logLock) { logLines.joinToString("\n") }

    private fun copyLogToClipboard() {
        val clipboard = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val clip = ClipData.newPlainText("ARLink 启动日志", snapshotLog())
        clipboard.setPrimaryClip(clip)
        Toast.makeText(this, "日志已复制到剪贴板", Toast.LENGTH_SHORT).show()
    }

    /**
     * 切换调试日志面板的显示/隐藏。日志后台持续记录（logcat 捕获 + 诊断线程），
     * 仅控制 UI 是否可见，不影响记录与复制功能。
     */
    private fun toggleLog() {
        logVisible = !logVisible
        logPanel.visibility = if (logVisible) View.VISIBLE else View.GONE
        if (logVisible) {
            // 展开时立即渲染一次全量，后续由 scheduleLogFlush 增量合并刷新
            logText.text = snapshotLog()
            logScroll.post { logScroll.fullScroll(View.FOCUS_DOWN) }
        }
    }

    /**
     * 右上角「⋮」隐藏菜单：平时朋友看不到首页有日志入口；
     * 需要时展开「调试日志」查看/复制，便于排查问题。
     */
    private fun showOverflowMenu() {
        val pm = PopupMenu(this, overflowButton)
        pm.menu.add(0, 1, 0, "调试日志")
        pm.menu.add(0, 2, 0, "复制日志")
        pm.setOnMenuItemClickListener { item ->
            when (item.itemId) {
                1 -> toggleLog()
                2 -> copyLogToClipboard()
            }
            true
        }
        pm.show()
    }

    private fun startArLinkService() {
        showLoading("正在启动 ARLink 服务…")
        appendLog("=== ARLink 启动开始 ===")
        // 用 BuildConfig 取真实版本，避免手写字符串与实际版本脱节
        appendLog("应用版本: ${BuildConfig.VERSION_NAME} (code ${BuildConfig.VERSION_CODE}), SDK: ${Build.VERSION.SDK_INT}")

        val homeDir = File(filesDir, "arlink").absolutePath
        File(homeDir).mkdirs()
        val inboxDir = resolveInboxDir()
        appendLog("数据目录: $homeDir")
        appendLog("收件箱目录: $inboxDir")
        appendLog("启动前台服务（Rust 核心在服务中运行，与 Activity 解耦）")

        val intent = Intent(this, ArLinkService::class.java).apply {
            putExtra(ArLinkService.EXTRA_HOME_DIR, homeDir)
            putExtra(ArLinkService.EXTRA_INBOX_DIR, inboxDir)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            startForegroundService(intent)
        } else {
            startService(intent)
        }

        pollCount = 0
        startPortPolling()
    }

    private var pollThread: Thread? = null
    @Volatile
    private var pollRunning = false
    private var diagnosticThread: Thread? = null
    @Volatile
    private var diagnosticRunning = false

    private fun startPortPolling() {
        pollRunning = true
        pollCount = 0
        pollThread = Thread {
            while (pollRunning) {
                if (isPortOpen(8221)) {
                    appendLog("HTTP 端口 8221 已就绪，加载 WebView")
                    runOnUiThread {
                        loadingLayout.visibility = View.GONE
                        webView.visibility = View.VISIBLE
                        webView.loadUrl("http://127.0.0.1:8221/")
                    }
                    // 启动诊断线程：自动扫描 + 定期输出 peer/inbox 状态。
                    // release 版默认关闭——它每秒发一次 HTTP 轮询、每 15 秒触发一次全网扫描，
                    // 对日常使用是纯粹的耗电与 CPU 浪费，只在排查问题时手动打开开关重新编译。
                    if (diagnosticEnabled) startDiagnosticThread()
                    return@Thread
                }
                pollCount++
                if (pollCount >= maxPollCount) {
                    appendLog("!!! 端口 8221 在 30 秒内未就绪，启动超时 !!!")
                    runOnUiThread {
                        showError("服务启动超时，请点击「复制日志」把日志发给开发者排查")
                    }
                    return@Thread
                }
                if (pollCount % 4 == 0) {
                    val seconds = pollCount / 2
                    runOnUiThread {
                        loadingText.text = "正在启动 ARLink 服务…（${seconds}s）"
                    }
                }
                try {
                    Thread.sleep(500)
                } catch (_: InterruptedException) {
                    return@Thread
                }
            }
        }.apply {
            name = "port-poll"
            start()
        }
    }

    /**
     * 解析收件箱目录：优先使用公共 Download/ARLink/（用户在文件管理器可见），
     * 若权限不足无法创建，则回退到应用外部私有目录（至少不会崩溃）。
     */
    private fun resolveInboxDir(): String {
        // v2.3.0 阶段 0：逐分支打日志，用真机 logcat 校准落点推断。
        // 注意：Service 里的同名函数是兜底路径，本 Activity 算出的结果会随 Intent 传过去，
        // 因此真正生效的是这里——诊断日志必须加在此处。
        val appExternal = getExternalFilesDir(android.os.Environment.DIRECTORY_DOWNLOADS)
        val internal = File(filesDir, "inbox").absolutePath
        Log.i(
            TAG,
            "resolveInboxDir 诊断: SDK_INT=${android.os.Build.VERSION.SDK_INT} " +
                "应用外部Download=${appExternal?.absolutePath} 内部files/inbox=$internal"
        )
        // 优先尝试公共 Download 目录
        try {
            val publicDownload = java.io.File(
                android.os.Environment.getExternalStoragePublicDirectory(
                    android.os.Environment.DIRECTORY_DOWNLOADS
                ), "ARLink"
            )
            val mkdirsOk = publicDownload.mkdirs() || publicDownload.isDirectory
            Log.i(TAG, "resolveInboxDir: 候选=${publicDownload.absolutePath} mkdirs/isDirectory=$mkdirsOk")
            if (mkdirsOk) {
                // 验证可写
                val probe = java.io.File(publicDownload, ".write_test")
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

        // 回退：应用外部私有目录 /sdcard/Android/data/com.arlink2/files/Download/
        val fallback = appExternal?.absolutePath ?: internal
        Log.i(TAG, "resolveInboxDir => 回退【应用私有目录】$fallback")
        return fallback
    }

    /**
     * 诊断线程：自动扫描局域网 + 定期输出 peer/inbox 状态到日志。
     * 帮助定位 mDNS 发现、连接建立、消息接收等问题。
     */
    private fun startDiagnosticThread() {
        diagnosticRunning = true
        diagnosticThread = Thread {
            var tick = 0
            // 启动后 3 秒触发第一次扫描
            Thread.sleep(3000)
            while (diagnosticRunning) {
                try {
                    // 每 15 秒触发一次局域网扫描（不依赖 mDNS 浏览）
                    if (tick % 15 == 0) {
                        val scanResult = httpPost("/api/scan", "{}")
                        appendLog("[诊断] 局域网扫描触发: ${scanResult.take(200)}")
                    }
                    // 每 5 秒查询 peer 列表
                    if (tick % 5 == 0) {
                        val peers = httpGet("/api/peers")
                        appendLog("[诊断] peer列表: ${peers.take(300)}")
                    }
                    // 每 10 秒查询 inbox
                    if (tick % 10 == 0) {
                        val inbox = httpGet("/api/inbox")
                        appendLog("[诊断] inbox消息数: ${inbox.take(300)}")
                    }
                    // 每 20 秒查询本机信息（IP、端口）
                    if (tick % 20 == 0) {
                        val token = httpGet("/api/token")
                        appendLog("[诊断] 本机token信息: ${token.take(200)}")
                    }
                    tick++
                    Thread.sleep(1000)
                } catch (_: InterruptedException) {
                    return@Thread
                } catch (e: Exception) {
                    appendLog("[诊断] 异常: ${e.message}")
                }
            }
        }.apply {
            name = "diagnostic"
            start()
        }
    }

    private fun httpGet(path: String): String {
        return try {
            val url = java.net.URL("http://127.0.0.1:8221$path")
            val conn = url.openConnection() as java.net.HttpURLConnection
            conn.requestMethod = "GET"
            conn.connectTimeout = 3000
            conn.readTimeout = 3000
            val code = conn.responseCode
            val body = if (code == 200) {
                conn.inputStream.bufferedReader().use { it.readText() }
            } else {
                "HTTP $code"
            }
            conn.disconnect()
            body
        } catch (e: Exception) {
            "ERROR: ${e.message}"
        }
    }

    private fun httpPost(path: String, body: String): String {
        return try {
            val url = java.net.URL("http://127.0.0.1:8221$path")
            val conn = url.openConnection() as java.net.HttpURLConnection
            conn.requestMethod = "POST"
            conn.doOutput = true
            conn.connectTimeout = 5000
            conn.readTimeout = 5000
            conn.setRequestProperty("Content-Type", "application/json")
            conn.outputStream.use { it.write(body.toByteArray()) }
            val code = conn.responseCode
            val response = if (code == 200) {
                conn.inputStream.bufferedReader().use { it.readText() }
            } else {
                "HTTP $code"
            }
            conn.disconnect()
            response
        } catch (e: Exception) {
            "ERROR: ${e.message}"
        }
    }

    private fun isPortOpen(port: Int): Boolean {
        return try {
            Socket().use { socket ->
                socket.connect(InetSocketAddress("127.0.0.1", port), 200)
                true
            }
        } catch (e: Exception) {
            false
        }
    }

    private fun showLoading(text: String) {
        loadingLayout.visibility = View.VISIBLE
        webView.visibility = View.GONE
        retryButton.visibility = View.GONE
        loadingProgress.visibility = View.VISIBLE
        loadingText.text = text
    }

    private fun showError(text: String) {
        loadingLayout.visibility = View.VISIBLE
        webView.visibility = View.GONE
        loadingProgress.visibility = View.GONE
        retryButton.visibility = View.VISIBLE
        loadingText.text = text
        // 启动失败时自动展开日志面板，方便用户一键复制发给开发者排查
        if (!logVisible) toggleLog()
    }

    private fun retryStartup() {
        try {
            ArLinkNative.stopArLink()
        } catch (_: Exception) {}
        synchronized(logLock) { logLines.clear() }
        logText.text = ""
        startArLinkService()
    }

    private fun setupWebView() {
        webView.settings.apply {
            javaScriptEnabled = true
            domStorageEnabled = true
            allowFileAccess = true
            allowContentAccess = true
            mediaPlaybackRequiresUserGesture = false
            setSupportZoom(true)
            builtInZoomControls = true
            displayZoomControls = false
            mixedContentMode = android.webkit.WebSettings.MIXED_CONTENT_ALWAYS_ALLOW
            // v2.3.2 修复：让 WebView 遵循 <meta name="viewport" width=device-width>，
            // 并按设备宽度整体缩放（overview）。否则布局视口会被当成 mock 980px 且不缩放，
            // 导致 15 Pro 等机型走「桌面布局」、header 右侧按钮与连接面板被裁切。
            // （viewport-fit=cover 由 HTML 的 meta 标签提供，此处无需程序化设置。）
            useWideViewPort = true
            loadWithOverviewMode = true
        }
        // v2.3.0：注入「打开文件夹」原生桥。
        //
        // 桌面端（Mac/Win）的 WebView 里没有这个对象，前端 revealPath() 会自动回落到
        // 原来的 /api/reveal 走 open -R / explorer /select，因此桌面端行为一行未变。
        // 安卓端有了这个对象后，点「打开文件夹」直接走 Kotlin Intent，不再只弹文字提示。
        webView.addJavascriptInterface(RevealBridge(), "ARLinkAndroid")

        // 确保 WebView 可聚焦，软键盘能正常弹出（Android WebView 常见问题）
        webView.isFocusable = true
        webView.isFocusableInTouchMode = true
        webView.isClickable = true
        webView.isEnabled = true
        webView.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(
                view: WebView?,
                request: WebResourceRequest?
            ): Boolean {
                return false
            }
            override fun onPageFinished(view: WebView?, url: String?) {
                super.onPageFinished(view, url)
                // v2.5 P1：冷启动分享进入时，页面就绪后补派发
                pendingSharePaths?.let { dispatchSharePaths(it) }
                pendingSharePaths = null
                // 【v2.2.2 修复】不要在这里强制 requestFocus(FOCUS_DOWN)！
                // FOCUS_DOWN 会在页面每次加载完成后把焦点强行拉回 WebView 顶部/整体，
                // 导致用户正在输入的 input（如直连 IP）每次刷新都被抢走焦点 → 每输一个字就失焦。
                // 软键盘是否能弹出由 input 自身的 focusin 自然处理，无需在此抢焦点。
            }
        }
        webView.webChromeClient = object : WebChromeClient() {
            /**
             * v2.3.3：附件选择双入口。
             *
             * 旧实现 `GetMultipleContents().launch(全部类型 MIME)` 走 ACTION_GET_CONTENT，
             * 小米/HyperOS 直接进「最近文件列表」，无法进图库网格多选。
             * 现在先弹原生菜单二选一：
             *   1) 相册多选：ACTION_PICK + MediaStore.Images + EXTRA_ALLOW_MULTIPLE → 直接进系统图库
             *   2) 文件管理器：ACTION_OPEN_DOCUMENT + 全部类型 MIME + EXTRA_ALLOW_MULTIPLE → 任意文件多选
             * 两条路都把 Uri[] 回交给 WebView，JS 侧 onFiles() 无需任何改动。
             */
            override fun onShowFileChooser(
                webView: WebView?,
                callback: ValueCallback<Array<Uri>>?,
                fileChooserParams: FileChooserParams?
            ): Boolean {
                filePathCallback?.onReceiveValue(null)
                filePathCallback = callback ?: return true
                runOnUiThread {
                    androidx.appcompat.app.AlertDialog.Builder(this@MainActivity)
                        .setTitle("选择要发送的内容")
                        .setItems(
                            arrayOf("📷 从相册多选（直接进图库）", "📁 从文件管理器选（任意文件）")
                        ) { _, which ->
                            val intent = when (which) {
                                0 -> Intent(
                                    Intent.ACTION_PICK,
                                    MediaStore.Images.Media.EXTERNAL_CONTENT_URI
                                ).apply {
                                    type = "image/*"
                                    putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                                }
                                else -> Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                                    type = "*/*"
                                    addCategory(Intent.CATEGORY_OPENABLE)
                                    putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                                }
                            }
                            runCatching { pickerLauncher.launch(intent) }.onFailure { e ->
                                Log.w(TAG, "附件选择启动失败: ${e.message}")
                                filePathCallback?.onReceiveValue(null)
                                filePathCallback = null
                                Toast.makeText(
                                    this@MainActivity,
                                    "无法打开选择器：${e.message}",
                                    Toast.LENGTH_SHORT
                                ).show()
                            }
                        }
                        .setOnCancelListener {
                            filePathCallback?.onReceiveValue(null)
                            filePathCallback = null
                        }
                        .show()
                }
                return true
            }

            // 【v2.2.3 修复】Android WebView 默认禁用 js prompt()/alert()，
            // 否则重命名设备的 prompt() 会静默失败 → 双击/长按改名弹不出输入框。
            // 用 native AlertDialog + EditText 承接改名输入。
            override fun onJsPrompt(
                view: WebView?, url: String?, message: String?, defaultValue: String?,
                result: JsPromptResult?
            ): Boolean {
                runOnUiThread {
                    val et = EditText(this@MainActivity)
                    et.setText(defaultValue ?: "")
                    et.setSelection((defaultValue ?: "").length)
                    androidx.appcompat.app.AlertDialog.Builder(this@MainActivity)
                        .setTitle("给设备起个名字")
                        .setMessage(message)
                        .setView(et)
                        .setPositiveButton("确定") { _, _ -> result?.confirm(et.text.toString()) }
                        .setNegativeButton("取消", null)
                        .setOnCancelListener { result?.cancel() }
                        .show()
                }
                return true
            }
            override fun onJsAlert(view: WebView?, url: String?, message: String?, result: JsResult?): Boolean {
                androidx.appcompat.app.AlertDialog.Builder(this@MainActivity)
                    .setMessage(message ?: "")
                    .setPositiveButton("确定", null)
                    .show()
                return true
            }
        }
    }

    /**
     * v2.3.0：暴露给 WebView 前端的「打开文件夹 / 打开文件」原生桥。
     *
     * 前端在 `index.html revealPath()` 里先探测 `window.ARLinkAndroid`：
     * 存在（安卓）→ 走这里发系统 Intent；不存在（Mac/Win）→ 走原 `/api/reveal`。
     *
     * ## 线程
     * `@JavascriptInterface` 方法跑在 WebView 的 JS 线程，不是主线程。
     * `startActivity` 从非主线程调用虽然多数机型能过，但小米部分 ROM 会告警甚至丢弃，
     * 所以统一 `runOnUiThread` 派发；返回值只表示「已受理」，真实结果通过 Toast + 日志反馈。
     *
     * ## 安全
     * 只接受收件箱根（`inboxDir`）之下的路径，防止前端被注入后读任意文件——
     * 与桌面端 `api.rs reveal()` 的 `path.starts_with(inbox)` 校验等价。
     */
    inner class RevealBridge {

        @android.webkit.JavascriptInterface
        fun reveal(path: String): String = dispatch(path, openFileOnly = false)

        @android.webkit.JavascriptInterface
        fun openFile(path: String): String = dispatch(path, openFileOnly = true)

        /** 供前端判断桥是否可用（也可直接判断对象存在性）。 */
        @android.webkit.JavascriptInterface
        fun isAvailable(): Boolean = true

        // v2.5.9：图片/文件夹落盘后通知系统媒体库（MediaStore）扫描。
        // 支持目录递归（文件夹 tar 解包出来的照片也要进图库），一次批量 scanFile 更高效。
        // 仅扫描 image 类型，文档/其他文件原样不动；非图片直接返回 skip，不触碰媒体库。
        // MediaScannerConnection.scanFile 由系统服务后台扫描，不需主线程，也不要求写权限。
        @android.webkit.JavascriptInterface
        fun scanMedia(path: String): String {
            if (!isInsideInbox(path)) {
                Log.w(TAG, "scanMedia 拒绝越界路径: $path")
                return "fail:路径不在收件箱内"
            }
            return try {
                val f = java.io.File(path).canonicalFile
                if (!f.exists()) return "fail:文件不存在"
                val paths = mutableListOf<String>()
                val mimes = mutableListOf<String>()
                fun collect(file: java.io.File, depth: Int) {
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
                if (paths.isEmpty()) return "skip:非图片"
                MediaScannerConnection.scanFile(
                    this@MainActivity.applicationContext,
                    paths.toTypedArray(),
                    mimes.toTypedArray(),
                    null
                )
                Log.i(TAG, "scanMedia: 已通知媒体库扫描 ${paths.size} 张图片 (根=${f.absolutePath})")
                "ok:已扫描${paths.size}张"
            } catch (e: Exception) {
                Log.w(TAG, "scanMedia 异常: ${e.message}")
                "fail:${e.message}"
            }
        }

        /** v2.5.9：一键直达公共下载目录（Download/ARLink），供图片气泡「📂 下载目录」按钮使用。 */
        @android.webkit.JavascriptInterface
        fun revealInbox(): String {
            val dir = resolveInboxDir()
            runOnUiThread {
                val result = FileReveal.reveal(this@MainActivity, dir)
                Log.i(TAG, "revealInbox 结果: $result")
                if (result.startsWith("fail:")) {
                    Toast.makeText(
                        this@MainActivity,
                        result.removePrefix("fail:"),
                        Toast.LENGTH_LONG
                    ).show()
                }
            }
            return "ok:已受理"
        }

        // v2.5.11：接收端「📋 复制」桥。前端优先调这里（Android 10+ 剪贴板只能在有焦点的前台 App 写）；
        // kind = "text" → 纯文本；"image" / "file" → 收件箱内文件转 FileProvider content:// Uri 放入剪贴板。
        // 直接返回结果字符串（ok:… / fail:…），前端据此弹 toast，不依赖异步回调。
        @android.webkit.JavascriptInterface
        fun copyToClipboard(kind: String, value: String): String {
            return try {
                val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                when (kind.lowercase()) {
                    "text" -> {
                        if (value.isEmpty()) return "fail:没有可复制的文字"
                        cm.setPrimaryClip(ClipData.newPlainText("ARLink", value))
                        Log.i(TAG, "copyToClipboard: 已复制文字 ${value.length} 字")
                        "ok:已复制文字到剪贴板，可直接粘贴"
                    }
                    "image", "file" -> {
                        if (value.isBlank()) return "fail:没有文件路径"
                        if (!isInsideInbox(value)) {
                            Log.w(TAG, "copyToClipboard 拒绝越界路径: $value")
                            return "fail:只能复制收件箱内的文件"
                        }
                        val f = File(value).canonicalFile
                        if (!f.isFile) return "fail:文件不存在"
                        val uri: Uri = androidx.core.content.FileProvider.getUriForFile(
                            this@MainActivity,
                            "${packageName}.fileprovider",
                            f
                        )
                        val label = if (kind.lowercase() == "image") "ARLink 图片" else "ARLink 文件"
                        cm.setPrimaryClip(ClipData.newUri(contentResolver, label, uri))
                        Log.i(TAG, "copyToClipboard: 已复制 $kind → $uri (${f.name})")
                        if (kind.lowercase() == "image") "ok:已复制图片到剪贴板，可直接粘贴" else "ok:已复制文件到剪贴板，可直接粘贴"
                    }
                    else -> "fail:不支持的复制类型 $kind"
                }
            } catch (e: Exception) {
                Log.w(TAG, "copyToClipboard 异常: ${e.message}")
                "fail:${e.message}"
            }
        }

        /** 仅图片类返回对应 MIME；其他格式返回 null（不扫描，保持原样）。 */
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

        private fun dispatch(path: String, openFileOnly: Boolean): String {
            if (!isInsideInbox(path)) {
                Log.w(TAG, "reveal 拒绝越界路径: $path")
                return "fail:路径不在收件箱内"
            }
            runOnUiThread {
                val result = if (openFileOnly) {
                    FileReveal.openFile(this@MainActivity, path)
                } else {
                    FileReveal.reveal(this@MainActivity, path)
                }
                Log.i(TAG, "reveal 结果: $result")
                if (result.startsWith("fail:")) {
                    Toast.makeText(
                        this@MainActivity,
                        result.removePrefix("fail:"),
                        Toast.LENGTH_LONG
                    ).show()
                }
            }
            return "ok:已受理"
        }

        /** 路径白名单校验：必须落在收件箱目录内（含所有回退位置）。 */
        private fun isInsideInbox(path: String): Boolean {
            if (path.isBlank()) return false
            return try {
                val target = java.io.File(path).canonicalPath
                val roots = listOfNotNull(
                    resolveInboxDir(),
                    getExternalFilesDir(android.os.Environment.DIRECTORY_DOWNLOADS)?.absolutePath,
                    File(filesDir, "inbox").absolutePath,
                )
                roots.any { root ->
                    val r = java.io.File(root).canonicalPath
                    target == r || target.startsWith("$r/")
                }
            } catch (e: Exception) {
                Log.w(TAG, "isInsideInbox 校验异常: ${e.message}")
                false
            }
        }
    }

    @Suppress("DEPRECATION")
    override fun onBackPressed() {
        if (webView.canGoBack()) {
            webView.goBack()
        } else {
            super.onBackPressed()
        }
    }

    override fun onResume() {
        super.onResume()
        // v2.2.5：通知服务进入前台 → 持续持有组播锁，保证局域网设备即时可见。
        runCatching {
            startService(
                Intent(this, ArLinkService::class.java)
                    .setAction(ArLinkService.ACTION_UI_FOREGROUND)
            )
        }
    }

    override fun onPause() {
        // v2.2.5：退到后台 → 服务改为间歇持有组播锁（每 2 分钟 12 秒），
        // 避免常驻持锁阻止 WiFi 省电（batterystats 的 +wifi_multicast）。
        runCatching {
            startService(
                Intent(this, ArLinkService::class.java)
                    .setAction(ArLinkService.ACTION_UI_BACKGROUND)
            )
        }
        super.onPause()
    }

    override fun onDestroy() {
        pollRunning = false
        pollThread?.interrupt()
        diagnosticRunning = false
        diagnosticThread?.interrupt()
        logcatProcess?.destroy()
        logcatThread?.interrupt()
        // 注意：不停止 ArLinkService 和 Rust 核心！
        // 服务与 Activity 生命周期解耦，Activity 销毁后服务继续在后台运行，
        // 这样用户才能接收文件。服务由系统管理（START_STICKY 自动重启）。
        webView.destroy()
        super.onDestroy()
    }
}
