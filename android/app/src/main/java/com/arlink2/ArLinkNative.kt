package com.arlink2

/**
 * JNI 绑定：加载 libarlink2.so 并调用 Rust 侧函数。
 *
 * 对应 Rust 侧 src/android.rs 中的三个 JNI 函数：
 * - Java_com_arlink2_ArLinkNative_startArLink
 * - Java_com_arlink2_ArLinkNative_stopArLink
 * - Java_com_arlink2_ArLinkNative_getStatus
 */
object ArLinkNative {

    init {
        System.loadLibrary("arlink2")
    }

    /**
     * 初始化 Android JNI 上下文（ndk-context）。
     *
     * 必须在 startArLink 之前调用，传入 Service 的 Context。
     * 否则 iroh 等依赖 ndk-context 的库会 panic: "android context was not initialized"
     *
     * @param context Android Context（传 Service 本身即可）
     */
    external fun initContext(context: android.content.Context)

    /**
     * 启动 ARLink 核心服务（阻塞调用，应在子线程执行）。
     *
     * @param homeDir 应用私有数据目录绝对路径
     * @param inboxDir 接收文件存放目录（公共 Download/ARLink/），用户在文件管理器可见
     * @return 0=正常退出, 负数=错误码
     */
    external fun startArLink(homeDir: String, inboxDir: String): Int

    /**
     * 停止 ARLink 核心服务（非阻塞，触发关闭后立即返回）。
     */
    external fun stopArLink()

    /**
     * 获取服务状态。
     *
     * @return 0=未启动, 1=运行中, 2=已停止
     */
    external fun getStatus(): Int
}
