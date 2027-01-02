//! Android JNI 入口。
//!
//! Java 侧对应类：`com.arlink2.ArLinkNative`
//!
//! 三个 JNI 函数：
//! - `startArLink(String homeDir, String inboxDir)` — 阻塞启动，应在子线程调用
//! - `stopArLink()` — 触发关闭令牌
//! - `getStatus()` — 返回运行状态
use jni::JNIEnv;
use jni::JavaVM;
use jni::objects::{JClass, JObject, JString, JValue};
use jni::sys::jint;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;

/// ndk-context 是否已初始化（防止重复初始化）
static NDK_CONTEXT_INITED: AtomicBool = AtomicBool::new(false);

/// v2.5.11：缓存 JavaVM 指针与 `com/arlink2/ArLinkNotify` 全局类引用（原始 jobject 地址）。
/// 只在 initContext（Java 线程内可 FindClass）时写入；落盘线程 attach 后重建引用调用静态方法。
static NOTIFY_VM: AtomicUsize = AtomicUsize::new(0);
static NOTIFY_CLASS: AtomicUsize = AtomicUsize::new(0);

/// 运行状态：0=未启动, 1=运行中, 2=已停止
static STATUS: AtomicI32 = AtomicI32::new(0);
/// 启动是否已被请求（防止重复启动）
static START_REQUESTED: AtomicBool = AtomicBool::new(false);
/// 全局关闭令牌（startArLink 时初始化，stopArLink 时 cancel）
static SHUTDOWN_TOKEN: OnceLock<CancellationToken> = OnceLock::new();

/// 获取或创建全局关闭令牌。
fn shutdown_token() -> &'static CancellationToken {
    SHUTDOWN_TOKEN.get_or_init(CancellationToken::new)
}

/// 初始化 Android JNI 上下文（ndk-context）。
///
/// 必须在 startArLink 之前调用，传入 Service/Activity 的 Context。
/// 否则 iroh 等依赖 ndk-context 的库会 panic: "android context was not initialized"
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_arlink2_ArLinkNative_initContext(
    mut env: JNIEnv,
    _class: JClass,
    context: JObject,
) {
    if NDK_CONTEXT_INITED.swap(true, Ordering::SeqCst) {
        eprintln!("[arlink-android] ndk-context 已初始化，跳过");
        return;
    }
    let vm = match env.get_java_vm() {
        Ok(vm) => vm,
        Err(e) => {
            eprintln!("[arlink-android] 获取 JavaVM 失败: {e}");
            return;
        }
    };
    // 关键修复：将 JNI 局部引用转换为全局引用。
    // 局部引用在 JNI 函数返回后即失效，ndk-context 存储原始指针后后续使用会触发
    // use-after-free → iroh 绑定端点时 segfault 闪退。全局引用生命周期与进程一致。
    let global_context = match env.new_global_ref(context) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("[arlink-android] 创建 Context 全局引用失败: {e}");
            return;
        }
    };
    let vm_ptr = vm.get_java_vm_pointer() as *mut std::os::raw::c_void;
    let context_ptr = global_context.as_raw() as *mut std::os::raw::c_void;
    eprintln!("[arlink-android] 初始化 ndk-context: vm={vm_ptr:?}, ctx={context_ptr:?} (全局引用)");
    // forget 全局引用：ndk-context 会持有该指针，不能让 Rust drop 它（drop 会释放全局引用）
    std::mem::forget(global_context);
    // v2.5.11：缓存 ArLinkNotify 全局类引用 + JavaVM 指针，供落盘线程发系统通知/相册扫描。
    // 必须在 Java 调用线程里 FindClass（native 线程用 boot classloader 找不到 app 类）。
    NOTIFY_VM.store(vm.get_java_vm_pointer() as usize, Ordering::SeqCst);
    match env
        .find_class("com/arlink2/ArLinkNotify")
        .and_then(|c| env.new_global_ref(c))
    {
        Ok(g) => {
            NOTIFY_CLASS.store(g.as_obj().as_raw() as usize, Ordering::SeqCst);
            std::mem::forget(g);
            eprintln!("[arlink-android] 已缓存 ArLinkNotify 类引用（原生通知可用）");
        }
        Err(e) => eprintln!("[arlink-android] 缓存 ArLinkNotify 失败（通知不可用）: {e}"),
    }
    unsafe {
        ndk_context::initialize_android_context(vm_ptr, context_ptr);
    }
    eprintln!("[arlink-android] ndk-context 初始化完成");
}

/// 启动 ARLink 服务（阻塞调用，Android 端应在子线程执行）。
///
/// 参数 `home_dir`：应用私有数据目录绝对路径。
/// 参数 `inbox_dir`：接收文件存放目录（公共 Download/ARLink/），用户在文件管理器可见。
/// 返回：0=正常退出, -1=字符串解析失败, -2=重复启动, -3=运行时错误。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_arlink2_ArLinkNative_startArLink(
    mut env: JNIEnv,
    _class: JClass,
    home_dir: JString,
    inbox_dir: JString,
) -> jint {
    // 防止重复启动
    if START_REQUESTED.swap(true, Ordering::SeqCst) {
        return -2;
    }
    // 解析 Java 字符串为 Rust String
    let home: String = match env.get_string(&home_dir) {
        Ok(s) => s.into(),
        Err(e) => {
            eprintln!("[arlink-android] 无法解析 home_dir: {e}");
            START_REQUESTED.store(false, Ordering::SeqCst);
            return -1;
        }
    };
    let inbox: String = match env.get_string(&inbox_dir) {
        Ok(s) => s.into(),
        Err(e) => {
            eprintln!("[arlink-android] 无法解析 inbox_dir: {e}");
            START_REQUESTED.store(false, Ordering::SeqCst);
            return -1;
        }
    };
    eprintln!("[arlink-android] 启动服务，home={home}, inbox={inbox}");
    STATUS.store(1, Ordering::SeqCst);

    // 获取全局关闭令牌并注入 lib.rs
    let token = shutdown_token();
    crate::set_android_shutdown(token.clone());

    // 创建 tokio 运行时并阻塞执行
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[arlink-android] 创建运行时失败: {e}");
            STATUS.store(2, Ordering::SeqCst);
            START_REQUESTED.store(false, Ordering::SeqCst);
            return -3;
        }
    };

    let result = rt.block_on(async move { crate::run_headless(&home, Some(&inbox)).await });

    STATUS.store(2, Ordering::SeqCst);
    START_REQUESTED.store(false, Ordering::SeqCst);

    match result {
        Ok(()) => {
            eprintln!("[arlink-android] 服务正常退出");
            0
        }
        Err(e) => {
            eprintln!("[arlink-android] 服务异常退出: {e}");
            -3
        }
    }
}

/// 停止 ARLink 服务（非阻塞，触发关闭令牌后立即返回）。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_arlink2_ArLinkNative_stopArLink(_env: JNIEnv, _class: JClass) {
    eprintln!("[arlink-android] 请求停止服务");
    shutdown_token().cancel();
    STATUS.store(2, Ordering::SeqCst);
}

/// 获取服务状态。
/// 返回：0=未启动, 1=运行中, 2=已停止。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_arlink2_ArLinkNative_getStatus(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    STATUS.load(Ordering::SeqCst)
}

/// v2.5.11：落盘成功 → 调 Kotlin `ArLinkNotify.onFileReceived(path, name, from, isDir, isImage)`。
///
/// - 任意线程调用（Tokio worker）；先 attach 到 JVM。
/// - 未初始化（桌面 / 测试 / initContext 未跑到）静默 no-op，绝不 panic。
/// - Kotlin 侧负责：发系统通知（声音+震动）+ MediaStore 递归扫描（图片入相册）。
pub fn notify_file_received(
    path: &std::path::Path,
    filename: &str,
    from: &str,
    is_dir: bool,
    is_image: bool,
) {
    let vm_raw = NOTIFY_VM.load(Ordering::SeqCst);
    let cls_raw = NOTIFY_CLASS.load(Ordering::SeqCst);
    if vm_raw == 0 || cls_raw == 0 {
        return;
    }
    // SAFETY: vm_raw 来自 initContext 的 get_java_vm_pointer，进程生命周期内有效。
    let Ok(vm) = (unsafe { JavaVM::from_raw(vm_raw as *mut jni::sys::JavaVM) }) else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let mut run = || -> jni::errors::Result<()> {
        let cls = unsafe { JClass::from_raw(cls_raw as jni::sys::jclass) };
        let gref = env.new_global_ref(&cls)?;
        let jp = env.new_string(path.to_string_lossy())?;
        let jn = env.new_string(filename)?;
        let jf = env.new_string(from)?;
        env.call_static_method(
            &gref,
            "onFileReceived",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZ)V",
            &[
                JValue::from(&jp),
                JValue::from(&jn),
                JValue::from(&jf),
                JValue::Bool(is_dir as u8),
                JValue::Bool(is_image as u8),
            ],
        )?;
        Ok(())
    };
    if let Err(e) = run() {
        log::warn!("[notify] JNI onFileReceived 失败: {e}");
    }
}
