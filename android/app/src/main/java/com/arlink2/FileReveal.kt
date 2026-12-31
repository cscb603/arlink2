package com.arlink2

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Environment
import android.provider.DocumentsContract
import android.util.Log
import androidx.core.content.FileProvider
import java.io.File

/**
 * v2.3.0：安卓端「打开文件夹」真实现。
 *
 * ## 背景
 * 桌面端 `api.rs reveal()` 用 `open -R`（Mac）/ `explorer /select,`（Win）能直接
 * 打开文件管理器并选中文件。安卓**没有任何官方等价 API**，原实现（`api.rs` 的
 * `#[cfg(not(macos/windows))]` 分支）只返回 `revealed:false` + 一句文字提示，
 * 所以按钮点了没反应 —— 这就是本文件要修的问题。
 *
 * ## 为什么走 WebView JS 桥而不是 JNI 反向调用
 * 界面本身是 WebView 加载 `127.0.0.1:8221`，前端点按钮时**直接调 Kotlin** 最短路径：
 * - 零 Rust 改动（不需要 JavaVM OnceLock / fd 所有权管理，规避白皮书 §10 两个 P0 风险）
 * - 桌面端零影响（桌面端 WebView 里没有 `ARLinkAndroid` 对象，自动走原 `/api/reveal`）
 *
 * ## 打开目录的降级策略（安卓生态的硬限制）
 * Android **官方没有**「打开文件管理器并定位到指定子目录」的标准跨厂商 API
 * （见 android.content.Intent 文档与社区共识）。各厂商各自实现，没有任何方案
 * 能在 100% 设备上可靠定位子目录。作为个人开发，我们的务实策略是：
 *   1. **MIUI / HyperOS 私有「打开指定目录」** — 实测 `FileActivity` + `path` extra
 *      能直接定位到 `Download/ARLink` 子目录（小米/HyperOS 体验最好，优先尝试）。
 *   2. **OpenIntents 半标准** — `ACTION_VIEW` + `org.openintents.extra.ABSOLUTE_PATH`
 *      （部分第三方文件管理器认这个 extra 来定位目录）。
 *   3. **AOSP DocumentsUI 标准目录 Uri** — `ACTION_VIEW` + document Uri + MIME_DIR
 *      （Pixel / 部分三星可用）。
 *   4. **直接打开文件本身** — FileProvider content:// + 猜 MIME（用户真实意图往往就是看文件）。
 *   5. **系统下载列表** — `ACTION_VIEW_DOWNLOADS`（至少弹个能翻文件的界面）。
 *
 * **容错铁律（星大要求）**：任何一级失败都不崩、不抛异常、不报错给用户。
 * 全失败时只返回一段友好文字「文件在 XXX 路径」，前端会把完整路径显示在气泡下方，
 * 让用户自己去文件管理器手动打开。即使某些品牌打不开，App 也照常运行。
 *
 * 每级都用 try-catch 捕获 `ActivityNotFoundException` 后继续下一级，全失败才回报。
 * 不用 `resolveActivity()` 预判 —— Android 11+ 包可见性限制会让它误报 null，
 * 而 `startActivity` 隐式 Intent 本身不受该限制。
 */
object FileReveal {

    private const val TAG = "ARLink-Reveal"

    /** DocumentsUI 的目录 MIME，等价 `DocumentsContract.Document.MIME_TYPE_DIR`。 */
    private const val MIME_DIR = DocumentsContract.Document.MIME_TYPE_DIR

    /** AOSP 外置存储 DocumentsProvider 的 authority。 */
    private const val EXTERNAL_STORAGE_AUTHORITY = "com.android.externalstorage.documents"

    /** 各厂商文件管理器「打开指定目录」的私有 Intent 配置。
     *  Android 官方没有跨厂商标准，只能逐个适配已知方案；未覆盖的机型走 OpenIntents/SAF 兜底。
     *  全部 try-catch，失败不崩。 */
    private data class FolderHandler(
        val label: String,
        val pkg: String,
        val cls: String,
        val action: String,
        val pathExtraKey: String
    )

    private val VENDOR_HANDLERS = listOf(
        // 小米 / HyperOS / MIUI：已实测 `FileActivity` + `path` extra 可定位到子目录
        // 小米实测生效命令: am start -n com.android.fileexplorer/.activity.FileActivity --es path <真实路径>
        // 即「无 action + 指定组件 + path extra」。故 action 留空（不设 ACTION_VIEW），
        // 否则小米会按「打开文件」意图处理而非「定位目录」，回退到「最近」。
        FolderHandler("miui", "com.android.fileexplorer",
            "com.android.fileexplorer.activity.FileActivity",
            "", "path"),
        FolderHandler("miui-intl", "com.mi.android.globalFileexplorer",
            "com.android.fileexplorer.activity.FileActivity",
            "", "path"),
        // 三星 My Files：社区/文档证实的两种私有 action
        FolderHandler("samsung-view", "com.sec.android.app.myfiles",
            "com.sec.android.app.myfiles.MainActivity",
            "com.sec.android.app.myfiles.VIEW", "folderPath"),
        FolderHandler("samsung-launch", "com.sec.android.app.myfiles",
            "com.sec.android.app.myfiles.MainActivity",
            "samsung.myfiles.intent.action.LAUNCH_MY_FILES",
            "samsung.myfiles.intent.extra.START_PATH"),
    )

    /**
     * 打开 [rawPath] 所在位置。
     *
     * @param rawPath 收件箱内的文件或文件夹绝对路径（来自 `InboxEntry.path`）
     * @return 人类可读结果，形如 `ok:目录已在文件管理器打开` / `fail:原因`。
     *         前端据此决定要不要再弹文字提示。
     */
    fun reveal(activity: Activity, rawPath: String): String {
        if (rawPath.isBlank()) return "fail:路径为空"
        val targetRaw = File(rawPath)
        if (!targetRaw.exists()) return "fail:文件已不存在（可能被移动或删除）"
        // 解析符号链接（/sdcard -> /storage/emulated/0）。厂商文件管理器的 path extra
        // 只认真实路径，symlink 形式（如 /sdcard/Download/ARLink）会被忽略 → 回退「最近」。
        val target = try { targetRaw.canonicalFile } catch (_: Exception) { targetRaw }

        // 目标是文件夹 → 就打开它自己；是文件 → 打开它所在的文件夹
        val dir = if (target.isDirectory) target else target.parentFile
        Log.i(TAG, "reveal 请求: path=${target.absolutePath} isDir=${target.isDirectory} dir=${dir?.absolutePath}")

        // 第 1 级：各厂商私有「打开指定目录」（小米/三星已知可用，华为/OPPO/vivo 暂无私有公开参数）
        if (dir != null && openVendorSpecificDir(activity, dir)) {
            return "ok:已打开「下载/${dir.name}」文件夹"
        }
        // 第 2 级：OpenIntents 半标准 + EXTRA_INITIAL_URI（部分第三方文件管理器可定位）
        if (dir != null && openOpenIntentsDir(activity, dir)) {
            return "ok:已在文件管理器中打开 ${dir.name}"
        }
        // 第 3 级：AOSP DocumentsUI 标准目录 Uri（Pixel / 部分三星 / 原生）
        if (dir != null && openDirViaDocumentsUi(activity, dir)) {
            return "ok:已在「文件」中打开 ${dir.name}"
        }
        // 第 4 级：目标是文件 → 直接打开文件本身（用户真实意图往往就是看文件）
        if (!target.isDirectory && openFileItself(activity, target)) {
            return "ok:已打开 ${target.name}"
        }
        // 第 5 级：系统下载列表（至少弹个能翻文件的界面）
        if (openSystemDownloads(activity)) {
            return "ok:已打开系统下载列表"
        }
        // 全部失败：不崩溃，返回友好文字，前端会显示完整路径让用户手动打开
        return "fail:本机文件管理器打不开该目录，文件在 ${target.absolutePath}"
    }

    /**
     * 直接打开某个文件（供前端「打开文件」入口用，绕过目录这一层）。
     */
    fun openFile(activity: Activity, rawPath: String): String {
        if (rawPath.isBlank()) return "fail:路径为空"
        val fRaw = File(rawPath)
        if (!fRaw.exists()) return "fail:文件已不存在"
        // 同样解析 symlink，保证 FileProvider / 厂商 path extra 都拿到真实路径
        val f = try { fRaw.canonicalFile } catch (_: Exception) { fRaw }
        if (f.isDirectory) return reveal(activity, rawPath)
        return if (openFileItself(activity, f)) "ok:已打开 ${f.name}"
        else "fail:没有能打开 ${f.extension} 的应用"
    }

    // ---------------------------------------------------------------- 内部实现

    /**
     * 把绝对路径转成 DocumentsProvider 的 documentId。
     *
     * `/storage/emulated/0/Download/ARLink` → `primary:Download/ARLink`
     *
     * 仅支持主存储（primary）。SD 卡等外置卷 volumeId 不固定，返回 null 走下一级降级。
     */
    private fun toPrimaryDocId(dir: File): String? {
        return try {
            val root = Environment.getExternalStorageDirectory().absolutePath.trimEnd('/')
            val path = dir.absolutePath.trimEnd('/')
            if (path == root) return "primary:"
            if (!path.startsWith("$root/")) return null
            "primary:" + path.removePrefix("$root/")
        } catch (e: Exception) {
            Log.w(TAG, "toPrimaryDocId 失败: ${e.message}")
            null
        }
    }

    /** 第 1 级：AOSP DocumentsUI 打开指定目录。 */
    private fun openDirViaDocumentsUi(activity: Activity, dir: File): Boolean {
        val docId = toPrimaryDocId(dir) ?: return false
        // buildDocumentUri 而非 buildTreeDocumentUri：后者是 SAF 授权用的，
        // ACTION_VIEW 直接展示目录内容要用 document uri。
        val uri: Uri = try {
            DocumentsContract.buildDocumentUri(EXTERNAL_STORAGE_AUTHORITY, docId)
        } catch (e: Exception) {
            Log.w(TAG, "buildDocumentUri 失败: ${e.message}")
            return false
        }
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, MIME_DIR)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return tryStart(activity, intent, "DocumentsUI[$docId]")
    }

    /** 第 1 级：厂商私有「打开指定目录」。
     *  小米/HyperOS 的 `FileActivity` + `path` extra 已实测可定位到 `Download/ARLink` 子目录。
     *  三星 My Files 有 `com.sec.android.app.myfiles.VIEW` / `samsung.myfiles.intent.action.LAUNCH_MY_FILES`
     *  两种私有 action。其余品牌官方未公开定位参数，走后面 OpenIntents / DocumentsUI 兜底。 */
    private fun openVendorSpecificDir(activity: Activity, dir: File): Boolean {
        for (h in VENDOR_HANDLERS) {
            // 小米实测生效命令 = 无 action + 指定组件 + path extra；三星需其私有 action。
            // action 为空时创建无 action 的 Intent（否则小米按「打开文件」意图处理，回退「最近」）。
            val intent = Intent().apply {
                if (h.action.isNotEmpty()) setAction(h.action)
                setClassName(h.pkg, h.cls)
                putExtra(h.pathExtraKey, dir.absolutePath)
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            if (tryStart(activity, intent, h.label)) return true
        }
        return false
    }

    /** 第 2 级：OpenIntents 半标准 + DocumentsContract.EXTRA_INITIAL_URI。
     *  OpenIntents 约定 extra `org.openintents.extra.ABSOLUTE_PATH` 给文件管理器定位目录；
     *  EXTRA_INITIAL_URI 让 Android 10+ 的选择器尽量以该目录为初始位置。 */
    private fun openOpenIntentsDir(activity: Activity, dir: File): Boolean {
        val docId = toPrimaryDocId(dir) ?: return false
        val uri = try {
            DocumentsContract.buildDocumentUri(EXTERNAL_STORAGE_AUTHORITY, docId)
        } catch (e: Exception) {
            Log.w(TAG, "buildDocumentUri 失败: ${e.message}")
            return false
        }
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, MIME_DIR)
            if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.O) {
                putExtra(DocumentsContract.EXTRA_INITIAL_URI, uri)
            }
            putExtra("org.openintents.extra.ABSOLUTE_PATH", dir.absolutePath)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return tryStart(activity, intent, "openintents[$docId]")
    }

    /** 第 3 级：FileProvider + ACTION_VIEW 打开文件本身。 */
    private fun openFileItself(activity: Activity, file: File): Boolean {
        val uri: Uri = try {
            FileProvider.getUriForFile(
                activity,
                "${activity.packageName}.fileprovider",
                file
            )
        } catch (e: Exception) {
            // 路径不在 file_paths.xml 白名单内会抛 IllegalArgumentException
            Log.w(TAG, "FileProvider 转换失败: ${e.message}")
            return false
        }
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, guessMime(file.name))
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        // 先直开，失败再套 chooser（有些机型对 image/* 需要选择器）
        if (tryStart(activity, intent, "viewFile[${file.name}]")) return true
        val chooser = Intent.createChooser(intent, "打开 ${file.name}").apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return tryStart(activity, chooser, "viewFileChooser[${file.name}]")
    }

    /** 第 4 级：系统下载管理界面。 */
    private fun openSystemDownloads(activity: Activity): Boolean {
        val intent = Intent(DownloadManagerCompat.ACTION_VIEW_DOWNLOADS).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return tryStart(activity, intent, "systemDownloads")
    }

    private fun tryStart(activity: Activity, intent: Intent, tag: String): Boolean {
        return try {
            activity.startActivity(intent)
            Log.i(TAG, "打开成功: $tag")
            true
        } catch (e: ActivityNotFoundException) {
            Log.i(TAG, "无处理者，降级: $tag")
            false
        } catch (e: SecurityException) {
            Log.w(TAG, "权限被拒，降级: $tag / ${e.message}")
            false
        } catch (e: Exception) {
            Log.w(TAG, "打开异常，降级: $tag / ${e.message}")
            false
        }
    }

    /**
     * 按扩展名猜 MIME。
     *
     * 不用 `MimeTypeMap.getMimeTypeFromExtension()` 唯一依赖 —— 它对
     * heic/webp/avif 等新格式在部分机型返回 null，会导致 ACTION_VIEW 无处理者。
     * 这里先查自维护表，未命中再走系统表，最后兜底通配 MIME（星号斜杠星号）。
     *
     * 注意：本段注释刻意不写通配 MIME 的字面形式 —— Kotlin **支持嵌套块注释**，
     * 注释里出现斜杠加星号会开启一层嵌套注释，导致外层注释一路吃到下面代码里的
     * 通配字符串才闭合，整个函数被静默注释掉（本文件曾因此编译失败）。
     */
    private fun guessMime(name: String): String {
        val ext = name.substringAfterLast('.', "").lowercase()
        val known = when (ext) {
            "jpg", "jpeg" -> "image/jpeg"
            "png" -> "image/png"
            "gif" -> "image/gif"
            "webp" -> "image/webp"
            "bmp" -> "image/bmp"
            "heic", "heif" -> "image/heif"
            "avif" -> "image/avif"
            "mp4", "m4v" -> "video/mp4"
            "mov" -> "video/quicktime"
            "mkv" -> "video/x-matroska"
            "webm" -> "video/webm"
            "3gp" -> "video/3gpp"
            "mp3" -> "audio/mpeg"
            "wav" -> "audio/wav"
            "flac" -> "audio/flac"
            "m4a" -> "audio/mp4"
            "pdf" -> "application/pdf"
            "txt", "md", "log" -> "text/plain"
            "zip" -> "application/zip"
            "7z" -> "application/x-7z-compressed"
            "rar" -> "application/vnd.rar"
            "doc" -> "application/msword"
            "docx" -> "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            "xls" -> "application/vnd.ms-excel"
            "xlsx" -> "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            "ppt" -> "application/vnd.ms-powerpoint"
            "pptx" -> "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            else -> null
        }
        if (known != null) return known
        return try {
            android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "*/*"
        } catch (_: Exception) {
            "*/*"
        }
    }

    /** `DownloadManager.ACTION_VIEW_DOWNLOADS` 的常量副本，避免多引一个 import。 */
    private object DownloadManagerCompat {
        const val ACTION_VIEW_DOWNLOADS = "android.intent.action.VIEW_DOWNLOADS"
    }
}
