//! starfish-std：starfish 引擎的**核心共用组件** crate。
//!
//! 收拢跨模块共享的部分（原 `base` 恒编译件）：
//! - [`error`]：引擎统一错误类型（`Error(String)`）
//! - [`debug`]：线程契约守卫 / 停表 / panic 转发（日志已迁
//!   starfish-debug）
//!   线程契约守卫——wasm 上 `println!` 无处可去，诊断一律走 `console_log`
//! - [`app`]：平台驱动器垫片（桌面 `block_on` / Web `spawn_local` 再导出，
//!   [`app_entry!`] 宏的基础设施）
//!
//! 以及三平台统一的入口宏 [`app_entry!`]：运行循环归调用方（SDL 风格
//! poll 模型），驱动器内化——桌面 `block_on`+exit / Web
//! `#[wasm_bindgen(start)]`+`spawn_local`+panic hook / Android
//! `android_main` 桥接（需启用 `we` 特性）。

pub mod app;
pub mod debug;
pub mod error;
pub mod run_control;
pub mod letterbox;
pub mod screen;

/// （可选，feature `we`）starfish-we 窗口/事件 crate 再导出——
/// [`app_entry!`] 的 Android 分支经 `$crate::we` 取 `AndroidApp`/`android_init`。
#[cfg(feature = "we")]
pub use starfish_we as we;

/// 平台入口宏：统一 async 应用体，三平台驱动器内化。
///
/// # 形态（二选一，按首个片段自动分派；均可带可选的 `shutdown`）
///
/// - **块形态** `app_entry!({ 语句... })`：语句块，无错误出口——
///   初始化失败用 `expect`/panic（Web 经 panic hook 落控制台）。
/// - **表达式形态** `app_entry!(app_body())`：async 表达式，其
///   `Output = Result<(), E>`（`E: Display`）——退出错误由驱动器统一
///   [`console_log`](debug::console_log) 后干净退出。
///
/// # 退出前收尾（可选 `shutdown`）
///
/// `app_entry!(body(), shutdown = || { ... })`：正常退出前的最后一段同步
/// 代码，在驱动器返回后、`process::exit(0)` 之前执行（Android 复用同一
/// `main`，自动覆盖）。
/// - **为什么要有**：`exit` 跳过所有 `Drop`——音频线程（cpal Stream）不
///   join，所以不能把 exit 换成正常返回；GPU flush / 存档 / 音频停流只能
///   塞进这个回调。
/// - 错误出口（`Err` → `exit(1)`）**不执行**：状态未知，直接非零退出。
/// - panic 出口不执行（未包 `catch_unwind`）。
/// - 不带 `shutdown` 时展开与旧形态逐 token 相同，老调用点零影响。
///
/// # 展开结果（按平台）
///
/// - **桌面**：`fn main` → [`app::block_on`] 阻塞驱动 →
///   `process::exit(0)` 收尾（音频线程不 join，走进程清理）。
/// - **Android**：`android_main`（NativeActivity dlsym 此符号，缺失即
///   启动闪退）→ `android_init` 装配系统回调 → **复用同一 `fn main`**
///   （需启用 `we` 特性：宏经 `$crate::we` 取宿主装配）。
/// - **Web**：`#[wasm_bindgen(start)]` 入口 → panic hook →
///   [`app::spawn_local`] 驱动（页面期常驻）；`fn main` 仅是
///   wasm bin 目标的 rustc 存根，永不被调用。
///
/// # 约束
///
/// - 宏内驱动器全部走 `$crate::` 路径（本 crate 再导出），用户
///   crate 无需依赖 pollster / wasm-bindgen-futures。
/// - **Web 构建要求用户 crate 可见 `wasm-bindgen` 依赖**（`start` 属性
///   路径在用户 crate 解析）。
/// - Web 端 `shutdown` 会随 `spawn_local` 的 async 块移动，须 `'static`
///   （桌面/Android 无此约束——回调在主线程同步执行）。
/// - `block` 规则在前：`{ … }` 同时匹配两种片段，按序块形态优先；
///   `app_body()` 等调用表达式自动落表达式形态。
#[macro_export]
macro_rules! app_entry {
    // ── 块形态：无错误出口，错误走 panic ──────────────────────
    ($body:block $(, shutdown = $sd:expr)?) => {
        // 全平台统一 main：桌面是 OS bin 入口；Android 由 android_main
        // 装配后调用（cdylib 内普通函数）；Web 是 bin 存根，永不执行。
        #[cfg(not(target_arch = "wasm32"))]
        fn main() {
            $crate::app::block_on(async move { $body });
            // 退出前收尾（可选）：exit 跳过所有 Drop，能做的只有这里
            $( $sd(); )?
            std::process::exit(0);
        }

        // Android：OS dlopen 入口——装配后复用同一 main。
        #[cfg(target_os = "android")]
        #[unsafe(no_mangle)]
        fn android_main(app: $crate::we::AndroidApp) {
            $crate::we::android_init(app);
            main();
        }

        // Web：实例化即执行；panic → 浏览器控制台。
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        #[wasm_bindgen::prelude::wasm_bindgen(start)]
        fn __starfish_app_entry() -> Result<(), wasm_bindgen::prelude::JsValue> {
            $crate::debug::install_panic_hook();
            $crate::app::spawn_local(async move {
                $body
                // Web 无 process::exit——收尾挂在正常走完之后
                $( $sd(); )?
            });
            Ok(())
        }

        // wasm bin 目标的 rustc main 存根（实际入口 = start）。
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        fn main() {}
    };

    // ── 表达式形态：async expr，Output = Result<(), E>（E: Display）──
    ($body:expr $(, shutdown = $sd:expr)?) => {
        #[cfg(not(target_arch = "wasm32"))]
        fn main() {
            match $crate::app::block_on($body) {
                Ok(()) => {}
                // Err = 应用体失败：stderr 直出 + 非零退出（曾引用不存在的
                // $crate::__log_exit——2026-11-02 整理阶段 demos 实编译暴露）
                Err(e) => {
                    eprintln!("[starfish] 退出: {e}");
                    std::process::exit(1);
                }
            }
            // 退出前收尾（可选）：exit 跳过所有 Drop，能做的只有这里
            $( $sd(); )?
            // 收尾：音频线程（cpal Stream）不 join，走进程清理。
            std::process::exit(0);
        }

        #[cfg(target_os = "android")]
        #[unsafe(no_mangle)]
        fn android_main(app: $crate::we::AndroidApp) {
            $crate::we::android_init(app);
            main();
        }

        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        #[wasm_bindgen::prelude::wasm_bindgen(start)]
        fn __starfish_app_entry() -> Result<(), wasm_bindgen::prelude::JsValue> {
            $crate::debug::install_panic_hook();
            $crate::app::spawn_local(async move {
                match $body.await {
                    Ok(()) => {}
                    Err(e) => {
                        return Err(wasm_bindgen::prelude::JsValue::from_str(
                            &format!("[starfish] 退出: {e}"),
                        ))
                    }
                }
                // Web 无 process::exit——收尾挂在正常走完之后
                $( $sd(); )?
            });
            Ok(())
        }

        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        fn main() {}
    };
}
