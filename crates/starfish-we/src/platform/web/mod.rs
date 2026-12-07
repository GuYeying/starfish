//! Web (wasm32-unknown-unknown) backend.
//! Web (wasm32-unknown-unknown) 后端。
//!
//! The browser is callback-driven — the inverse of the poll model: DOM
//! event listeners **buffer events into a queue** and `poll_event` drains
//! it; the main loop's pacing is driven by the caller (interpreter tick /
//! `setTimeout`). A `requestAnimationFrame` loop only sets a redraw flag
//! (coalesced, never accumulated) so wgpu users poll exactly one
//! `RedrawRequested` per frame.
//! 浏览器是回调驱动的，与 poll 模型相反：DOM 事件监听器把事件
//! **缓冲进队列**，`poll_event` 排空；主循环节奏由调用者驱动
//! （解释器 tick / `setTimeout`）。`requestAnimationFrame` 循环只置
//! 一个重绘标志（合并，不堆积），使 wgpu 用户每帧轮询到一次
//! `RedrawRequested`。
//!
//! The window entity is a `<canvas>`: looked up by id `starfish-we`,
//! else the page's first canvas, otherwise one is created filling the
//! page. **Physical parity with desktop** (2026-11-28 定约回归): the
//! bitmap = physical pixels (1:1 device px, crisp), CSS = bitmap/dpr
//! (the canvas is visually the same size as a desktop window at the
//! same set_mode size); the page remains the layout authority (CSS may
//! clamp; the engine mirrors layout × dpr via ResizeObserver + window
//! resize, dedup by (rect, dpr), reporting physical `Resized` on bitmap
//! change). Browser zoom stays a pure view transform — layout
//! unchanged, only bitmap density re-syncs. Event coordinates:
//! (CSS client − canvas origin) × dpr = physical px. Keys follow the
//! W3C `KeyboardEvent.code`, same origin as [`KeyCode`] — a direct
//! mapping. Closing the page ends everything: the Web has no
//! `CloseRequested` semantics.
//! 窗口实体是 `<canvas>`：按 id `starfish-we` 查找，其次取页面
//! 第一个 canvas，都没有则自建并铺满页面。
//! **与桌面物理等大**（2026-11-28 定约回归）：位图 = 物理像素
//! （1:1 设备像素清晰），CSS = 位图/dpr（同尺寸 set_mode 的 canvas
//! 视觉与桌面窗口等大）；页面仍是布局权威（CSS 可钳制布局；引擎经
//! ResizeObserver + window resize 镜像布局×dpr，按 (rect, dpr) 去重，
//! 位图变化上报物理 `Resized`）。浏览器缩放仍是纯视图变换——布局
//! 不动，仅位图密度重同步。
//! 事件坐标：(CSS 客户坐标 − canvas 原点) × dpr = 物理像素。
//! 键盘走 W3C `KeyboardEvent.code`，与 [`KeyCode`] 命名同源，直接映射。
//! 页面关闭即结束，Web 没有 `CloseRequested` 语义。

use std::cell::RefCell;
use std::rc::Rc;

use std::collections::VecDeque;

use wasm_bindgen::prelude::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Document, HtmlCanvasElement, KeyboardEvent, MouseEvent, WheelEvent};

use crate::error::WindowError;
use crate::event::{Event, KeyCode, Modifiers, MouseButton, TouchPhase};
use crate::handle::RawWindowHandle;
use crate::window::WindowOptions;

thread_local! {
    /// 单窗口（wasm 单线程）：存活窗口的状态。
    static STATE: RefCell<Option<Rc<WebState>>> = const { RefCell::new(None) };
    /// rAF 重绘循环的自引用句柄；drop 即停止调度。
    static FRAME_LOOP: RefCell<Option<Closure<dyn FnMut()>>> = const { RefCell::new(None) };
    /// 最近一次 rAF 的 id（窗口 drop 时取消——已排队帧不得打进已释放
    /// 的闭包，否则浏览器抛 "closure ... dropped"）。
    static RAF_HANDLE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// DOM 事件监听器，**drop 时自动解除**——只释放 `Closure` 而不移除
/// 监听的话，监听会指向已释放状态，此后每个同类 DOM 事件都抛
/// "closure invoked recursively or after being dropped"。
struct Listener {
    target: web_sys::EventTarget,
    ty: &'static str,
    closure: Closure<dyn FnMut(JsValue)>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.target.remove_event_listener_with_callback(
            self.ty,
            self.closure.as_ref().unchecked_ref(),
        );
    }
}

/// DOM 闭包共享的上下文（画布 + 事件通道；只捕获它不捕获
/// `WebState`——避免 Rc 循环）。
#[derive(Clone)]
struct Ctx {
    canvas: HtmlCanvasElement,
    shared: Rc<RefCell<Shared>>,
    /// 上次同步的 CSS rect + dpr（布局/密度去重键）
    last_css: Rc<std::cell::Cell<(f64, f64, f64)>>,
}

struct WebState {
    canvas: HtmlCanvasElement,
    /// The event channel between DOM callbacks and `poll_event`.
    /// DOM 回调与 `poll_event` 之间的事件通道。
    shared: Rc<RefCell<Shared>>,
    /// Holds the listeners while alive; dropping detaches them from the
    /// DOM (see [`Listener`]).
    /// 存活期内持有监听器；drop 即从 DOM 解除（见 [`Listener`]）。
    _listeners: Vec<Listener>,
    /// 布局级尺寸观察者（`ResizeObserver`）——捕捉不经 window
    /// `resize` 的 flex/grid 重排；drop 时 disconnect。
    _resize_observer: Option<ResizeWatch>,
}

impl Drop for WebState {
    fn drop(&mut self) {
        self._resize_observer = None;
    }
}

/// `ResizeObserver` + 保活回调打包：drop 先 disconnect 再释放。
struct ResizeWatch {
    _callback: Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
    observer: web_sys::ResizeObserver,
}

impl Drop for ResizeWatch {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

struct Shared {
    /// DOM 回调翻译出的待发事件。
    pending: VecDeque<Event>,
    /// rAF 置位、poll 消费的重绘请求（合并去重）。
    redraw: bool,
    /// 相对模式开关（`set_mouse_relative` 写；`on_mouse` 读它判定要不要
    /// 把 `movementX/Y` 上报成 `Event::MouseMotionRaw`）。
    relative: bool,
}

pub(crate) struct WindowInner {
    state: Rc<WebState>,
}

impl WindowInner {
    pub(crate) fn new(options: &WindowOptions) -> Result<Self, WindowError> {
        let document = Self::document()?;
        let canvas = Self::acquire_canvas(&document)?;
        canvas.set_tab_index(0);

        Self::sync_canvas_size(&canvas); // The return value doesn't matter here: the first sync always sizes the canvas
        // 返回值无关紧要：首同步必装配尺寸

        let mut state = Rc::new(WebState {
            canvas: canvas.clone(),
            shared: Rc::new(RefCell::new(Shared {
                pending: VecDeque::new(),
                redraw: false,
                relative: false,
            })),
            _listeners: Vec::new(),
            _resize_observer: None,
        });

        // Closures capture only Ctx (canvas + channel), so listeners can be
        // attached before back-filling the state.
        // 闭包只捕获 Ctx（canvas + 通道），因此可以先挂监听再回填 state。
        let (listeners, observer) = Self::attach_listeners(&Ctx {
            canvas: canvas.clone(),
            shared: state.shared.clone(),
            last_css: std::rc::Rc::new(std::cell::Cell::new((0.0, 0.0, 0.0))),
        })?;
        if let Some(inner) = Rc::get_mut(&mut state) {
            inner._listeners = listeners;
            inner._resize_observer = observer;
        }

        if STATE.with_borrow_mut(|slot| slot.replace(state).is_some()) {
            // Window::build's global guard already blocks a second window;
            // this is just a safety net.
            // Window::build 的全局守卫已挡住第二窗口；此处仅兜底。
            return Err(WindowError::AlreadyExists);
        }
        Self::start_frame_loop(&document);
        let _ = options; // Title goes through document.title semantics; size is canvas-driven
        Ok(Self {
            // The slot.replace above consumed the Rc; take it back.
            // 上面 slot.replace 消耗了 Rc，这里重新取回。
            state: STATE.with_borrow(|slot| {
                slot.clone()
                    .expect("STATE was just written / STATE 刚刚写入")
            }),
        })
    }

    pub(crate) fn poll_event(&self) -> Option<Event> {
        let mut shared = self.state.shared.borrow_mut();
        if let Some(event) = shared.pending.pop_front() {
            return Some(event);
        }
        if shared.redraw {
            shared.redraw = false;
            return Some(Event::RedrawRequested);
        }
        None
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        Self::measure(&self.state.canvas)
    }

    pub(crate) fn set_title(&self, title: &str) {
        if let Ok(document) = Self::document() {
            document.set_title(title);
        }
    }

    pub(crate) fn raw_handle(&self) -> RawWindowHandle {
        // The canvas element's JsValue object pointer (same source as
        // wgpu's Web-backend WebCanvas path).
        // canvas 元素的 JsValue 对象指针（wgpu Web 后端 WebCanvas 路径同源）
        let canvas: &HtmlCanvasElement = &self.state.canvas;
        let js: &JsValue = canvas;
        RawWindowHandle::Web {
            canvas: js as *const JsValue as *mut std::ffi::c_void,
        }
    }

    // ── Runtime window capabilities (the Web column of the platform
    //    matrix) / 运行期窗口能力（平台矩阵：Web 列）────────────────
    // What the browser cannot do = warn-once no-op; what it can maps
    // directly onto DOM/canvas. warn-once uses a thread_local set (once
    // per key, no per-frame spam).
    // 浏览器做不到的 = warn-once no-op；能做的直接映射 DOM/canvas。
    // warn-once 用 thread_local 集合（每 key 一次，不随帧刷屏）。

    fn warn_once(key: &'static str, msg: &str) {
        thread_local! {
            static WARNED: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
        }
        WARNED.with(|set| {
            let mut set = set.borrow_mut();
            if !set.contains(&key) {
                set.push(key);
                web_sys::console::warn_1(&wasm_bindgen::JsValue::from_str(msg));
            }
        });
    }

    /// Style-writing helper (`canvas.style`).
    /// 样式写入辅助（canvas.style）。
    fn set_canvas_style(&self, prop: &str, value: &str) {
        self.state.canvas.style().set_property(prop, value).ok();
    }

    pub(crate) fn set_resizable(&self, _resizable: bool) {
        // The browser window's size is managed by the user / page layout:
        // canvas offers no resize handle. Silent no-op (by design, not a
        // misuse — pygame set_mode(RESIZABLE) is a normal call).
        // 浏览器窗口尺寸由用户/页面管理：canvas 不提供 resize 把手。
        // 设计性 no-op（pygame set_mode(RESIZABLE) 是正常调用），静默。
    }

    pub(crate) fn is_resizable(&self) -> bool {
        false
    }

    /// Sets the client size (physical-pixel semantics, matching desktop).
    ///
    /// Writes both representations directly: the attribute = physical
    /// pixels, the inline style = physical/dpr CSS pixels. Deliberately
    /// does NOT go through [`Self::sync_canvas_size`] (which reads layout
    /// and multiplies by dpr — the physical parameter would be scaled a
    /// second time).
    /// 设置客户区尺寸（物理像素语义，与桌面约定一致）。
    ///
    /// 直接写两份：属性 = 物理像素，内联样式 = 物理/dpr 的 CSS 像素。
    /// 不走 [`Self::sync_canvas_size`]（那会读布局再乘 dpr，物理参数
    /// 被二次缩放）。
    pub(crate) fn set_size(&self, width: u32, height: u32) {
        // **Web 尺寸定约（2026-11-28 物理等大回归）**：位图 = 物理
        // 像素（w×h，1:1 设备像素清晰），CSS = 物理/dpr（视觉与桌面
        // 窗口物理等大——高 DPI 屏不再放大 dpr 倍）。窗口大小控制权
        // 在页面（CSS 可约束布局），引擎 set_size 语义与桌面一致；
        // 浏览器缩放仍纯视图变换（dpr 变 → CSS 盒随动，设备尺寸恒定）。
        let w = width.max(1);
        let h = height.max(1);
        let dpr = web_sys::window()
            .map(|win| win.device_pixel_ratio())
            .unwrap_or(1.0)
            .max(0.001);
        let style = self.state.canvas.style();
        style
            .set_property("width", &format!("{}px", w as f64 / dpr))
            .ok();
        style
            .set_property("height", &format!("{}px", h as f64 / dpr))
            .ok();
        self.state.canvas.set_width(w);
        self.state.canvas.set_height(h);
        // wgpu Web 表面自动跟随 canvas 属性，而引擎侧 Screen（swapchain
        // + 深度纹理）停在旧尺寸——不补发 Resized，应用侧永不重建 → 深度
        // 与颜色附件脱节。Windows 侧 set_size 经 WM_SIZE→wndproc 自动推
        // Resized，web 缺这一环，此处补上（尺寸 = canvas 位图属性，
        // 与 swapchain 严格一致）。
        self.state
            .shared
            .borrow_mut()
            .pending
            .push_back(Event::Resized {
                width: w,
                height: h,
            });
    }

    /// 全屏（2026-11-12 实装）：canvas `requestFullscreen()` /
    /// document `exitFullscreen()`。Promise 异步生效——拒绝（浏览器
    /// 策略/非用户手势）吞掉仅日志（状态经 fullscreenchange 事件面
    /// 通知，is_fullscreen 以 document.fullscreenElement 为准）。
    pub(crate) fn set_fullscreen(&self, fullscreen: bool) {
        if fullscreen {
            // requestFullscreen 同步 catch（拒绝经 fullscreenchange 不
            // 到来体现——is_fullscreen 仍是事实源）
            if let Err(e) = self.canvas().request_fullscreen() {
                starfish_debug::log_warn!(&format!(
                    "[starfish-we] web requestFullscreen 失败：{e:?}"
                ));
            }
        } else if let Some(doc) =
            web_sys::window().and_then(|w| w.document())
        {
            // 仅在全屏态才调退出（2026-11-19 wasm 实测修）：Chrome 对
            // 非 active document 的 exitFullscreen 抛同步 TypeError
            //（穿透 = Uncaught in promise——非全屏 set_mode 的无条件
            // set_fullscreen(false) 走到这里 = 视频启动链被打断）；
            // 非全屏态 fullscreen_element 为空 = 本就无可退出
            if doc.fullscreen_element().is_some() {
                doc.exit_fullscreen();
            }
        }
    }

    pub(crate) fn is_fullscreen(&self) -> bool {
        web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.fullscreen_element())
            .map(|el| el == *elem_cmp(&self.canvas()))
            .unwrap_or(false)
    }

    pub(crate) fn set_borderless(&self, _borderless: bool) {
        // Browser windows have no decoration concept: no-op.
        // 浏览器窗口无装饰概念：no-op
    }

    /// Corner radius — no-op: CSS `border-radius` on the canvas is a page
    /// style decision, not a window capability.
    /// 圆角半径——空实现：canvas 的 `border-radius` 属于页面样式，不是
    /// 窗口能力。
    pub(crate) fn set_corner_radius(&self, _radius: u32) {}

    pub(crate) fn corner_radius(&self) -> u32 {
        0
    }

    pub(crate) fn is_borderless(&self) -> bool {
        false
    }

    /// Mouse grab is a v0 no-op (Pointer Lock API integration is a
    /// follow-up).
    /// 鼠标抓取 v0 no-op（Pointer Lock API 接入为后续项）。
    pub(crate) fn set_mouse_grabbed(&self, grabbed: bool) {
        Self::warn_once(
            "mouse_grabbed",
            "[starfish-we] web: MOUSE_GRABBED not supported in v0 (Pointer Lock is a follow-up) / v0 暂不支持(后续接 Pointer Lock)",
        );
        let _ = grabbed;
    }

    pub(crate) fn is_mouse_grabbed(&self) -> bool {
        false
    }

    /// Relative mouse mode via **Pointer Lock**: the browser parks the
    /// cursor and hands out unaccelerated `movementX/Y` — the closest thing
    /// to raw input a page can get (and warp is simply not allowed).
    ///
    /// `requestPointerLock` requires *transient user activation*: call this
    /// from inside a click / key handler, otherwise the browser rejects it
    /// and only the cursor-hiding half takes effect.
    ///
    /// 相对鼠标模式（**Pointer Lock**）：浏览器把光标钉住，改发未加速的
    /// `movementX/Y`——页面能拿到的最接近原始输入的东西（warp 则根本
    /// 不被允许）。
    ///
    /// `requestPointerLock` 需要**瞬时用户激活**：必须在 click / key
    /// 处理器里调用，否则浏览器拒绝，只生效"隐藏光标"那一半。
    pub(crate) fn set_mouse_relative(&self, enable: bool) -> bool {
        self.state.shared.borrow_mut().relative = enable;
        self.set_cursor_visible(!enable);
        if enable {
            // `request_pointer_lock` 在 web-sys 里返回 unit——浏览器拒绝
            // （无用户手势 / 策略禁用）只打 console 警告，同步拿不到结果；
            // 真正的锁定由 `pointerlockchange` 决定。`on_mouse` 里还会用
            // `pointer_lock_element().is_some()` 二次把关，所以即使这里
            // 报 true 也不会漏进假的 raw 增量。
            self.state.canvas.request_pointer_lock();
            true
        } else {
            if let Some(doc) = self.state.canvas.owner_document() {
                doc.exit_pointer_lock();
            }
            true
        }
    }

    pub(crate) fn set_cursor_visible(&self, visible: bool) {
        self.set_canvas_style("cursor", if visible { "default" } else { "none" });
    }

    pub(crate) fn is_cursor_visible(&self) -> bool {
        self.state
            .canvas
            .style()
            .get_property_value("cursor")
            .map(|v| v != "none")
            .unwrap_or(true)
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.set_canvas_style("visibility", if visible { "visible" } else { "hidden" });
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.state
            .canvas
            .style()
            .get_property_value("visibility")
            .map(|v| v != "hidden")
            .unwrap_or(true)
    }

    pub(crate) fn set_always_on_top(&self, _top: bool) {
        Self::warn_once(
            "always_on_top",
            "[starfish-we] web: ALWAYS_ON_TOP does not apply; ignored / 不适用,忽略",
        );
    }

    pub(crate) fn is_always_on_top(&self) -> bool {
        false
    }

    /// Click-through stub：web 无窗口穿透概念（浏览器沙箱）——Err 垫底。
    #[cfg(feature = "click-through")]
    pub(crate) fn set_click_through(&self, enable: bool) -> Result<(), WindowError> {
        let _ = enable;
        Err(WindowError::OsError(
            "click-through: web 平台不支持（浏览器沙箱）".into(),
        ))
    }

    #[cfg(feature = "click-through")]
    pub(crate) fn is_click_through(&self) -> bool {
        false
    }

    // Taskbar / tray stubs: no such concepts in the browser sandbox.
    // 任务栏 / 托盘站桩：浏览器沙箱无此概念——Err 垫底。
    #[cfg(feature = "skip-taskbar")]
    pub(crate) fn set_skip_taskbar(&self, enable: bool) -> Result<(), WindowError> {
        let _ = enable;
        Err(WindowError::OsError(
            "skip-taskbar: web 平台不支持（浏览器沙箱）".into(),
        ))
    }

    #[cfg(feature = "skip-taskbar")]
    pub(crate) fn is_skip_taskbar(&self) -> bool {
        false
    }

    #[cfg(feature = "tray")]
    pub(crate) fn set_tray(&self, spec: crate::tray::TraySpec) -> Result<(), WindowError> {
        let _ = spec;
        Err(WindowError::OsError(
            "tray: web 平台不支持（浏览器沙箱）".into(),
        ))
    }

    #[cfg(feature = "tray")]
    pub(crate) fn remove_tray(&self) -> Result<(), WindowError> {
        Err(WindowError::OsError(
            "tray: web 平台不支持（浏览器沙箱）".into(),
        ))
    }

    pub(crate) fn minimize(&self) {
        Self::warn_once(
            "minimize",
            "[starfish-we] web: minimize does not apply; ignored / 不适用,忽略",
        );
    }

    pub(crate) fn maximize(&self) {
        Self::warn_once(
            "maximize",
            "[starfish-we] web: maximize does not apply; ignored / 不适用,忽略",
        );
    }

    pub(crate) fn restore(&self) {}

    pub(crate) fn raise(&self) {
        Self::warn_once(
            "raise",
            "[starfish-we] web: raise does not apply; ignored / 不适用,忽略",
        );
    }

    pub(crate) fn is_minimized(&self) -> bool {
        // Page hidden ≈ minimized (visibilitychange semantics).
        // 页面隐藏 ≈ 最小化（visibilitychange 语义）
        web_sys::window()
            .and_then(|w| w.document())
            .map(|d| d.visibility_state() == web_sys::VisibilityState::Hidden)
            .unwrap_or(false)
    }

    pub(crate) fn is_maximized(&self) -> bool {
        false
    }

    pub(crate) fn has_input_focus(&self) -> bool {
        web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.has_focus().ok())
            .unwrap_or(false)
    }

    pub(crate) fn center_on_screen(&self) {
        // The browser manages window position: no-op.
        // 浏览器管理窗口位置：no-op
    }

    pub(crate) fn is_occluded(&self) -> bool {
        false
    }

    pub(crate) fn set_keyboard_grabbed(&self, _grab: bool) {}

    pub(crate) fn set_text_input_visible(&self, _visible: bool) -> bool {
        // 桌面/Web/Android：文本随按键事件自动送达，无软键盘可控显隐。
        // Desktop/Web/Android: text arrives with the key events; no
        // controllable soft keyboard.
        false
    }

    pub(crate) fn is_text_input_visible(&self) -> bool {
        false
    }

    pub(crate) fn set_position(&self, _x: i32, _y: i32) {
        Self::warn_once(
            "position",
            "[starfish-we] web: window positioning does not apply; ignored / 窗口定位不适用,忽略",
        );
    }

    pub(crate) fn position(&self) -> (i32, i32) {
        (0, 0)
    }

    pub(crate) fn title(&self) -> String {
        Self::document().map(|d| d.title()).unwrap_or_default()
    }

    /// set_orientation：桌面/web = no-op Ok（方向是移动端 Activity 级概念——
    /// 跨端脚本零分支；Android 实装）
    pub(crate) fn set_orientation(&self, _orientation: &str) -> Result<(), crate::error::WindowError> {
        Ok(())
    }

    pub(crate) fn set_opacity(&self, opacity: f32) {
        let v = opacity.clamp(0.0, 1.0);
        self.set_canvas_style("opacity", &format!("{v}"));
    }

    pub(crate) fn opacity(&self) -> f32 {
        self.state
            .canvas
            .style()
            .get_property_value("opacity")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .unwrap_or(1.0)
    }

    /// The DPI scale factor (`devicePixelRatio`; the basis of the
    /// physical-pixel convention).
    /// DPI 缩放比（devicePixelRatio；物理像素约定的基准）。
    pub(crate) fn dpi_scale(&self) -> f32 {
        web_sys::window()
            .map(|w| w.device_pixel_ratio() as f32)
            .unwrap_or(1.0)
    }

    /// Bitmap = CSS × dpr (dpr supersampling under the physical-parity
    /// convention) — true.
    /// 位图 = CSS × dpr（物理等大定约下的 dpr 超采样）——恒 true。
    pub(crate) fn high_pixel_density(&self) -> bool {
        true
    }

    /// The underlying `<canvas>` (wasm builds only; used by the Web
    /// rendering path).
    /// 底层 `<canvas>`（仅 wasm 构建，供 Web 渲染路径使用）。
    pub(crate) fn canvas(&self) -> HtmlCanvasElement {
        self.state.canvas.clone()
    }
}

impl Drop for WindowInner {
    fn drop(&mut self) {
        // Cancel the already-queued frame FIRST (it would otherwise fire
        // into the closure being released below), then release closures.
        // The listeners detach via `Listener::drop` as the Rc hits zero.
        // 先取消已排队的帧（否则它会打进下面即将释放的闭包），再释放
        // 闭包；监听器随 Rc 归零经 `Listener::drop` 自动解除。
        if let Some(w) = web_sys::window() {
            let id = RAF_HANDLE.with(|h| h.replace(0));
            if id != 0 {
                let _ = w.cancel_animation_frame(id);
            }
        }
        STATE.with_borrow_mut(|slot| *slot = None);
        FRAME_LOOP.with_borrow_mut(|cb| *cb = None);
    }
}

impl WindowInner {
    fn document() -> Result<Document, WindowError> {
        web_sys::window().and_then(|w| w.document()).ok_or_else(|| {
            WindowError::OsError(
                "browser environment unavailable (no document) / 浏览器环境不可用".into(),
            )
        })
    }

    fn acquire_canvas(document: &Document) -> Result<HtmlCanvasElement, WindowError> {
        let found = document
            .get_element_by_id("starfish-we")
            .or_else(|| document.query_selector("canvas").ok().flatten());
        let canvas: HtmlCanvasElement = match found {
            Some(el) => el.dyn_into().map_err(|_| {
                WindowError::OsError(
                    "the element with id=starfish-we is not a <canvas> / id=starfish-we 的元素不是 <canvas>"
                        .into(),
                )
            })?,
            None => {
                let canvas: HtmlCanvasElement = document
                    .create_element("canvas")
                    .map_err(|_| WindowError::OsError("failed to create canvas / 创建 canvas 失败".into()))?
                    .dyn_into()
                    .map_err(|_| WindowError::OsError("the element is not a canvas / 元素不是 canvas".into()))?;
                canvas
                    .style()
                    .set_css_text("position:fixed;inset:0;width:100vw;height:100vh;display:block;");
                let body = document
                    .body()
                    .ok_or_else(|| WindowError::OsError("no body element / 无 body 元素".into()))?;
                body.append_child(&canvas)
                    .map_err(|_| WindowError::OsError("failed to mount canvas / 挂载 canvas 失败".into()))?;
                canvas
            }
        };
        Ok(canvas)
    }

    /// The window's physical size = the bitmap (width/height attributes)
    /// — bitmap pixels are physical pixels under the physical-parity
    /// convention.
    /// 窗口物理尺寸 = 位图（width/height 属性）——物理等大定约下位图
    /// 像素即物理像素。
    fn measure(canvas: &HtmlCanvasElement) -> (u32, u32) {
        (canvas.width().max(1), canvas.height().max(1))
    }

    /// Synchronizes the canvas resolution (width/height attributes) to
    /// **CSS size × dpr** — bitmap pixels are physical pixels (physical
    /// parity with desktop windows; 1 bitmap px = 1 device px).
    /// 把画布分辨率（width/height 属性）同步为 **CSS 尺寸 × dpr**——
    /// 位图像素即物理像素（与桌面窗口物理等大同清晰度）。
    ///
    /// Returns whether the attributes actually changed (for resize
    /// deduplication).
    /// 返回属性是否真的变化（供 resize 去重）。
    ///
    /// **The inline CSS size must also be pinned** (only when the inline
    /// style has no explicit width/height): without a CSS size, a canvas's
    /// layout size is derived from its width/height attributes — writing
    /// only the attributes creates a positive feedback loop: the next
    /// round reads the already-enlarged attribute as the client size,
    /// multiplies by dpr and writes it back, growing by ×dpr on every
    /// resize event. Measured in practice: DevTools docking / window
    /// zooming hit 22763×17073 within 14 rounds, blew past the max texture
    /// limit (8192) and permanently black-screened the whole
    /// depth/swapchain chain. Pinning the style decouples the two: the
    /// attribute only governs render density (physical pixels), the style
    /// only governs layout size (CSS pixels) — the loop is gone. CSS
    /// itself is never rewritten here: layout authority lives with the
    /// page (and engine `set_size`, which writes CSS = physical/dpr).
    /// **必须同时钉住内联 CSS 尺寸**（仅当内联样式未定宽高时）：canvas
    /// 无 CSS 尺寸时布局尺寸由 width/height 属性决定，只写属性不钉样式
    /// 会形成正反馈——每轮把放大后的属性当 client 尺寸再乘 dpr 写回，
    /// 实测 DevTools 停靠 / 窗口缩放连发 resize 时 14 轮即
    /// 22763×17073，爆掉 max texture limit（8192）后全链黑屏。钉住样式
    /// 后属性只管渲染密度（物理像素），样式只管布局尺寸（CSS 像素）。
    /// CSS 本身这里从不改写：布局权威在页面（及引擎 `set_size`——它写
    /// CSS = 物理/dpr）。
    fn sync_canvas_size(canvas: &HtmlCanvasElement) -> bool {
        let style = canvas.style();
        // An explicit inline width/height (e.g. the auto-created canvas's
        // 100vw/100vh) means layout and attributes are already decoupled —
        // don't overwrite (preserving the page's responsive layout
        // semantics).
        // 内联样式已定宽高（如自建画布的 100vw/100vh）= 布局与属性已解耦，
        // 不覆盖（保留页面的响应式布局语义）。
        let inline = |prop: &str| {
            style
                .get_property_value(prop)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
        };
        let rect = canvas.get_bounding_client_rect();
        let css_w = rect.width().round().max(1.0);
        let css_h = rect.height().round().max(1.0);
        if !inline("width") {
            style.set_property("width", &format!("{css_w}px")).ok();
        }
        if !inline("height") {
            style.set_property("height", &format!("{css_h}px")).ok();
        }
        // 位图 = CSS 布局尺寸 × dpr（物理像素——与桌面窗口物理等大，
        // 高 DPI 屏 1:1 设备像素清晰；2026-11-28 物理等大回归）
        let dpr = web_sys::window()
            .map(|win| win.device_pixel_ratio())
            .unwrap_or(1.0)
            .max(0.001);
        let width = ((css_w * dpr).round() as u32).max(1);
        let height = ((css_h * dpr).round() as u32).max(1);
        let changed = canvas.width() != width || canvas.height() != height;
        canvas.set_width(width);
        canvas.set_height(height);
        changed
    }

    /// The rAF loop: sets the redraw flag once per frame. The
    /// self-reference handle lives in [`FRAME_LOOP`]; clearing it on window
    /// drop stops the loop (the closure does not hold itself — no leak).
    /// rAF 循环：每帧置一次重绘标志。自引用句柄放在 [`FRAME_LOOP`]，
    /// 窗口 drop 时清空即停摆（闭包不持有自身，无泄漏）。
    fn start_frame_loop(document: &Document) -> () {
        let _ = document;
        let Some(js_window) = web_sys::window() else {
            return;
        };
        let shared = STATE.with_borrow(|slot| slot.as_ref().expect("STATE 已写入").shared.clone());
        let canvas = STATE.with_borrow(|slot| slot.as_ref().expect("STATE 已写入").canvas.clone());
        // dpr 基线（NaN = 首帧只记基线不动作——启动期 IAB/浏览器可能
        // 短暂以系统 dpr 跑再切到页面 zoom，基线后只对真实变化自愈）
        let last_dpr: std::rc::Rc<std::cell::Cell<f64>> =
            std::rc::Rc::new(std::cell::Cell::new(f64::NAN));
        let closure = Closure::wrap(Box::new(move || {
            shared.borrow_mut().redraw = true;
            if Self::heal_dpr_change(&canvas, &last_dpr) {
                // 位图密度变化 → 上报物理 Resized（同 report_layout_change）
                let (width, height) = Self::measure(&canvas);
                shared.borrow_mut().pending.push_back(Event::Resized { width, height });
            }
            if let Some(w) = web_sys::window() {
                FRAME_LOOP.with_borrow(|cb| {
                    if let Some(cb) = cb.as_ref() {
                        // Record the handle so window drop can cancel the
                        // queued frame (Listener-style hygiene for rAF).
                        // 记录句柄供窗口 drop 取消已排队帧（rAF 版监听
                        // 卫生，同 Listener）。
                        if let Ok(id) = w.request_animation_frame(cb.as_ref().unchecked_ref()) {
                            RAF_HANDLE.with(|h| h.set(id));
                        }
                    }
                });
            }
        }) as Box<dyn FnMut()>);
        if let Ok(id) = js_window.request_animation_frame(closure.as_ref().unchecked_ref()) {
            RAF_HANDLE.with(|h| h.set(id));
        }
        FRAME_LOOP.with_borrow_mut(|slot| *slot = Some(closure));
    }

    /// dpr 变化自愈（2026-11-28 物理等大配套）：浏览器缩放/跨屏迁移
    /// 改变 devicePixelRatio 时（ResizeObserver 与 window resize 都
    /// 不响应纯 zoom）——① 引擎托管的内联 CSS(px) 重写 = 位图/dpr_new
    /// （视觉设备尺寸恒定，物理等大不漂移）；② 位图重同步 = 布局
    /// ×dpr_new（密度跟随）。页面托管的 CSS（vw/百分比/无内联）不动
    /// ——布局权威在页面。返回位图是否变化（供 Resized 上报）。
    fn heal_dpr_change(canvas: &HtmlCanvasElement, last_dpr: &std::cell::Cell<f64>) -> bool {
        let Some(win) = web_sys::window() else {
            return false;
        };
        let dpr = win.device_pixel_ratio().max(0.001);
        let prev = last_dpr.get();
        if prev.is_nan() {
            last_dpr.set(dpr);
            return false;
        }
        if (dpr - prev).abs() < 1e-9 {
            return false;
        }
        last_dpr.set(dpr);
        let style = canvas.style();
        // 引擎托管判定：内联 px（set_size/sync 写的都是 px；vw/百分比
        // = 页面响应式语义，不动）
        let inline_px = |prop: &str| {
            style
                .get_property_value(prop)
                .map(|v| v.trim().ends_with("px"))
                .unwrap_or(false)
        };
        if inline_px("width") && inline_px("height") {
            let w = canvas.width().max(1) as f64;
            let h = canvas.height().max(1) as f64;
            style
                .set_property("width", &format!("{}px", w / dpr))
                .ok();
            style
                .set_property("height", &format!("{}px", h / dpr))
                .ok();
        }
        Self::sync_canvas_size(canvas)
    }

    // ---------------- Event listeners and translation (event feature
    //                  only) / 事件监听与翻译（仅 event feature）---------

    fn attach_listeners(ctx: &Ctx) -> Result<(Vec<Listener>, Option<ResizeWatch>), WindowError> {
        let js_window = web_sys::window().ok_or_else(|| {
            WindowError::OsError("browser environment unavailable / 浏览器环境不可用".into())
        })?;
        let document = Self::document()?;
        let canvas: &web_sys::EventTarget = &ctx.canvas;
        let mut listeners = Vec::new();

        // Keyboard (window level).
        // 键盘（window 级）。
        for (ty, down) in [("keydown", true), ("keyup", false)] {
            let ctx = ctx.clone();
            listeners.push(add_listener(js_window.as_ref(), ty, move |v| {
                on_key(&ctx, v, down)
            })?);
        }
        // Mouse (canvas level).
        // 鼠标（canvas 级）。
        for ty in ["mousedown", "mousemove", "mouseup"] {
            let ctx = ctx.clone();
            listeners.push(add_listener(canvas, ty, move |v| on_mouse(&ctx, v))?);
        }
        // Wheel.
        // 滚轮。
        {
            let ctx = ctx.clone();
            listeners.push(add_listener(canvas, "wheel", move |v| on_wheel(&ctx, v))?);
        }
        // Focus.
        // 焦点。
        for (ty, gained) in [("focus", true), ("blur", false)] {
            let ctx = ctx.clone();
            listeners.push(add_listener(canvas, ty, move |_| {
                ctx.shared.borrow_mut().pending.push_back(if gained {
                    Event::FocusGained
                } else {
                    Event::FocusLost
                });
            })?);
        }
        // 全屏状态变化（document 级：canvas 进入/退出全屏——含**用户
        // ESC 手动退出**；2026-11-12 web 全屏实装配套）。fullscreenElement
        // 与本 canvas 比对 = 事实源（外部元素全屏 = 非本画布，false 侧）。
        {
            let ctx = ctx.clone();
            let document: web_sys::EventTarget = web_sys::window()
                .and_then(|w| w.document())
                .map(|d| d.into())
                .ok_or_else(|| {
                    WindowError::OsError("document 不可用（fullscreenchange 挂载）".into())
                })?;
            listeners.push(add_listener(&document, "fullscreenchange", move |_| {
                let fs = web_sys::window()
                    .and_then(|w| w.document())
                    .and_then(|d| d.fullscreen_element())
                    .map(|el| el == *elem_cmp(&ctx.canvas))
                    .unwrap_or(false);
                ctx.shared
                    .borrow_mut()
                    .pending
                    .push_back(Event::FullscreenChanged { fullscreen: fs });
            })?);
        }
        // Touch (with primary-finger mouse synthesis).
        // 触摸（含主手指合成鼠标）。
        for ty in ["touchstart", "touchmove", "touchend", "touchcancel"] {
            let ctx = ctx.clone();
            listeners.push(add_listener(canvas, ty, move |v| on_touch(&ctx, v, ty))?);
        }
        // Window resize: same dedup/sync/report body as the
        // ResizeObserver (kept for browsers/paths where layout changes
        // without an observer entry).
        // window resize：与 ResizeObserver 共用去重/同步/上报体（保留
        // 以覆盖观察者条目之外的布局变化路径）。
        {
            let ctx = ctx.clone();
            listeners.push(add_listener(js_window.as_ref(), "resize", move |_| {
                Self::report_layout_change(&ctx);
            })?);
        }
        // Page visibility → lifecycle.
        // 页面可见性 → 生命周期。
        {
            let ctx = ctx.clone();
            listeners.push(add_listener(
                document.as_ref(),
                "visibilitychange",
                move |_| {
                    let hidden = Self::document()
                        .is_ok_and(|d| d.visibility_state() == web_sys::VisibilityState::Hidden);
                    ctx.shared.borrow_mut().pending.push_back(if hidden {
                        Event::Suspended
                    } else {
                        Event::Resumed
                    });
                },
            )?);
        }

        // Layout-level size watcher: ResizeObserver on the canvas —
        // flex/grid reflow, DevTools docking, style changes from the page
        // all land here without a window `resize`. Same dedup/sync/report
        // body as the window-resize listener.
        // 布局级尺寸观察：canvas 上的 ResizeObserver——flex/grid 重排、
        // DevTools 停靠、页面改样式都会落到这里而不经 window `resize`。
        // 与 window-resize 监听共用去重/同步/上报体。
        let obs_ctx = ctx.clone();
        let obs_callback = Closure::wrap(
            Box::new(
                move |_entries: js_sys::Array, _observer: web_sys::ResizeObserver| {
                    Self::report_layout_change(&obs_ctx);
                },
            ) as Box<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
        );
        let observer = web_sys::ResizeObserver::new(obs_callback.as_ref().unchecked_ref())
            .map_err(|_| {
                WindowError::OsError(
                    "ResizeObserver creation failed / ResizeObserver 创建失败".into(),
                )
            })?;
        observer.observe(&ctx.canvas);
        let resize_watch = Some(ResizeWatch {
            _callback: obs_callback,
            observer,
        });

        Ok((listeners, resize_watch))
    }

    /// Shared body of the window-resize listener and the ResizeObserver:
    /// **only layout/density changes act**（CSS rect 或 dpr 变）——位图
    /// 重同步为布局×dpr（物理）并上报物理 `Resized`。布局不变的纯缩放
    /// 只刷新位图密度（CSS 盒不动，零布局扰动）。
    /// window-resize 监听与 ResizeObserver 的共用体：**只有布局/密度
    /// 变化才动作**（CSS rect 或 dpr 变）——位图重同步为布局×dpr
    /// （物理）并上报物理 `Resized`。
    fn report_layout_change(ctx: &Ctx) {
        let rect = ctx.canvas.get_bounding_client_rect();
        let dpr = web_sys::window()
            .map(|win| win.device_pixel_ratio())
            .unwrap_or(1.0);
        let css_key = (rect.width().round(), rect.height().round(), dpr);
        if css_key == ctx.last_css.get() {
            return; // 布局与密度都没变：渲染零扰动
        }
        ctx.last_css.set(css_key);
        if Self::sync_canvas_size(&ctx.canvas) {
            let (width, height) = Self::measure(&ctx.canvas);
            ctx.shared
                .borrow_mut()
                .pending
                .push_back(Event::Resized { width, height });
        }
    }
}

fn add_listener<F>(
    target: &web_sys::EventTarget,
    ty: &'static str,
    handler: F,
) -> Result<Listener, WindowError>
where
    F: FnMut(JsValue) + 'static,
{
    let closure = Closure::wrap(Box::new(handler) as Box<dyn FnMut(JsValue)>);
    target
        .add_event_listener_with_callback(ty, closure.as_ref().unchecked_ref())
        .map_err(|_| {
            WindowError::OsError(format!(
                "addEventListener({ty}) failed / addEventListener({ty}) 失败"
            ))
        })?;
    Ok(Listener {
        target: target.clone(),
        ty,
        closure,
    })
}

/// Event coordinates: (CSS client coordinates − canvas origin) × dpr —
/// physical pixels, matching the bitmap and the desktop convention
/// (2026-11-28 物理等大回归).
/// 事件坐标：(CSS 客户坐标 − canvas 原点) × dpr——物理像素，与位图
/// 及桌面约定一致。
fn canvas_coords(ctx: &Ctx, client_x: f64, client_y: f64) -> (f64, f64) {
    let rect = ctx.canvas.get_bounding_client_rect();
    let dpr = web_sys::window()
        .map(|win| win.device_pixel_ratio())
        .unwrap_or(1.0)
        .max(0.001);
    (
        (client_x - rect.left()) * dpr,
        (client_y - rect.top()) * dpr,
    )
}

fn on_key(ctx: &Ctx, value: JsValue, down: bool) {
    let Some(ev) = value.dyn_ref::<KeyboardEvent>() else {
        return;
    };
    if ev.is_composing() {
        return; // No IME composition in the first version (agreement); final text only.
        // IME 组合过程首版不接（约定），只收最终文本。
    }
    let modifiers = Modifiers {
        shift: ev.shift_key(),
        ctrl: ev.ctrl_key(),
        alt: ev.alt_key(),
        meta: ev.meta_key(),
    };
    // Unrecognized codes carry no extra information (Other only takes
    // native numeric key codes).
    // 未识别的 code 不携带更多信息（Other 只收原生数字键码）。
    let key = KeyCode::from_w3c_code(&ev.code()).unwrap_or(KeyCode::Other(0));
    let mut shared = ctx.shared.borrow_mut();
    if down {
        // A single printable character → TextInput (W3C `key`; no IME
        // composition).
        // 可打印单字符 → TextInput（W3C `key`；无 IME 组合）。
        let text = ev.key();
        let mut chars = text.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            if !c.is_control() {
                shared.pending.push_back(Event::TextInput {
                    text: c.to_string(),
                });
            }
        }
        shared.pending.push_back(Event::KeyDown {
            key,
            modifiers,
            repeat: ev.repeat(),
        });
    } else {
        shared.pending.push_back(Event::KeyUp { key, modifiers });
    }
}

fn on_mouse(ctx: &Ctx, value: JsValue) {
    let Some(ev) = value.dyn_ref::<MouseEvent>() else {
        return;
    };
    let (x, y) = canvas_coords(ctx, ev.client_x() as f64, ev.client_y() as f64);
    let mut shared = ctx.shared.borrow_mut();
    match ev.type_().as_str() {
        "mousemove" => {
            // Pointer Lock 生效时：`movementX/Y` 是浏览器给的未加速增量，
            // 直接当 raw 通道。未锁定（用户按了 ESC）就退回绝对模式语义
            // ——`get_rel` 归零，不会误报。
            if shared.relative
                && ctx
                    .canvas
                    .owner_document()
                    .and_then(|d| d.pointer_lock_element())
                    .is_some()
            {
                let (dx, dy) = (ev.movement_x(), ev.movement_y());
                if dx != 0 || dy != 0 {
                    shared.pending.push_back(Event::MouseMotionRaw {
                        dx: dx as f64,
                        dy: dy as f64,
                    });
                }
            }
            shared.pending.push_back(Event::MouseMoved { x, y });
        }
        "mousedown" | "mouseup" => {
            // W3C button: 0 left / 1 middle / 2 right / 3 back / 4 forward.
            // W3C button：0 左 / 1 中 / 2 右 / 3 后退 / 4 前进。
            let button = match ev.button() {
                0 => MouseButton::Left,
                1 => MouseButton::Middle,
                2 => MouseButton::Right,
                3 => MouseButton::Back,
                4 => MouseButton::Forward,
                n => MouseButton::Other(n as u8),
            };
            let event = if ev.type_() == "mousedown" {
                Event::MouseDown { button }
            } else {
                Event::MouseUp { button }
            };
            shared.pending.push_back(event);
        }
        _ => {}
    }
}

fn on_wheel(ctx: &Ctx, value: JsValue) {
    let Some(ev) = value.dyn_ref::<WheelEvent>() else {
        return;
    };
    // deltaMode: 0 pixels / 1 line / 2 pages — normalized to a pixel
    // scale (×dpr — physical px, matching desktop).
    // deltaMode：0 像素 / 1 行 / 2 页，统一折算成像素量纲（×dpr——
    // 物理像素，与桌面一致）。
    let dpr = web_sys::window()
        .map(|w| w.device_pixel_ratio())
        .unwrap_or(1.0)
        .max(0.001);
    let unit = match ev.delta_mode() {
        1 => 16.0 * dpr,
        2 => {
            web_sys::window()
                .and_then(|w| w.inner_height().ok())
                .and_then(|h| h.as_f64())
                .unwrap_or(800.0)
                * dpr
        }
        _ => dpr,
    };
    // The browser scrolls positive-down; this crate's convention is
    // positive-up — negate.
    // 浏览器滚动向下为正；本 crate 约定正值向上，取反。
    ctx.shared
        .borrow_mut()
        .pending
        .push_back(Event::MouseWheel {
            delta_x: -ev.delta_x() * unit,
            delta_y: -ev.delta_y() * unit,
        });
}

fn on_touch(ctx: &Ctx, value: JsValue, ty: &str) {
    let Some(ev) = value.dyn_ref::<web_sys::TouchEvent>() else {
        return;
    };
    let phase = match ty {
        "touchstart" => TouchPhase::Started,
        "touchmove" => TouchPhase::Moved,
        "touchend" => TouchPhase::Ended,
        _ => TouchPhase::Cancelled,
    };
    let touches = ev.changed_touches();
    let mut shared = ctx.shared.borrow_mut();
    for i in 0..touches.length() {
        let Some(t) = touches.get(i) else {
            continue;
        };
        let (x, y) = canvas_coords(ctx, t.client_x() as f64, t.client_y() as f64);
        let finger = t.identifier() as u64;
        shared.pending.push_back(Event::Touch {
            phase,
            finger,
            x,
            y,
        });
        // The primary finger (identifier 0) is synthesized into mouse
        // events (SDL convention).
        // 主手指（identifier 0）合成鼠标事件（SDL 惯例）。
        if t.identifier() == 0 {
            let mouse = match phase {
                TouchPhase::Started => Event::MouseDown {
                    button: MouseButton::Left,
                },
                TouchPhase::Moved => Event::MouseMoved { x, y },
                TouchPhase::Ended | TouchPhase::Cancelled => Event::MouseUp {
                    button: MouseButton::Left,
                },
            };
            shared.pending.push_back(mouse);
        }
    }
}

/// canvas → Element 比较（fullscreen_element 返回 Element——HtmlCanvasElement
/// 经 dyn_into 上行；比较失败 = 恒 false 不 panic）
fn elem_cmp(canvas: &HtmlCanvasElement) -> std::rc::Rc<web_sys::Element> {
    use wasm_bindgen::JsCast;
    // canvas → Element 上行（恒成功；Rc 包一层使解引用与 el（JS 引用
    // 值语义 ==）可直接比对——wasm-bindgen 对象 == 即 JS 严格等）
    std::rc::Rc::new(canvas.clone().dyn_into().unwrap())
}
