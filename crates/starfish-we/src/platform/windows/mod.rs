//! Win32 backend.
//! Win32 后端。
//!
//! Model: [`poll_event`](WindowInner::poll_event) drains this thread's
//! messages non-blockingly with `PeekMessageW`; `DispatchMessageW` feeds
//! [`wndproc`], which translates messages into the pending queue; one event
//! is returned per call. Control flow always stays with the caller.
//! 模型：[`poll_event`](WindowInner::poll_event) 用 `PeekMessageW` 非阻塞把
//! 本线程消息泵干，`DispatchMessageW` → [`wndproc`] 翻译消息，再从待发队列
//! 取一个返回。控制流始终在调用者手里。
//!
//! Conventions:
//! 约定：
//! - Sizes / coordinates are physical pixels (the process declares
//!   Per-Monitor V2 DPI awareness).
//!   尺寸 / 坐标均为物理像素（进程声明 Per-Monitor V2 DPI 感知）。
//! - `TextInput` goes through raw `WM_CHAR` passthrough; no IME
//!   composition (first-version agreement).
//!   `TextInput` 走 `WM_CHAR` 直通，不接 IME 组合过程（首版约定）。
//! - `WM_CLOSE` does not destroy the window: destruction is decided by
//!   dropping the [`Window`](crate::Window).
//!   `WM_CLOSE` 不直接销毁窗口：是否销毁由用户 drop [`Window`](crate::Window) 决定。
//!
//! Layering: all message→event translation lives in [`translate`]; this
//! module handles window creation, message pumping, state attachment and
//! system-default fallback.
//! 分层：消息 → 事件的翻译全部在 [`translate`]；
//! 本模块只负责建窗、泵消息、状态挂载与系统默认兜底。

mod translate;

use std::iter::once;
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use std::collections::VecDeque;

use windows_sys::Win32::Foundation::{
    GetLastError, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi as gdi;
use windows_sys::Win32::System::LibraryLoader as lib;
use windows_sys::Win32::UI::HiDpi as hid;
use windows_sys::Win32::Graphics::Dwm as dwm;
use windows_sys::Win32::UI::WindowsAndMessaging as wm;
use windows_sys::Win32::UI::Input as input;

use crate::error::WindowError;
use crate::event::Event;
use crate::handle::RawWindowHandle;
use crate::window::WindowOptions;

/// The window class name; registered once per process.
/// 窗口类名；进程内只注册一次。
const CLASS_NAME: &str = "starfish-we";

// Tray icon handle slot (feature "tray"): the icon lives as long as the
// stored handle — thread-local matching the window thread affinity.
// 托盘图标句柄槽（feature "tray"）：图标随句柄存活——thread-local
// 与窗口线程亲和配套。
#[cfg(feature = "tray")]
thread_local! {
    static TRAY: std::cell::RefCell<Option<tray_icon::TrayIcon>> = const { std::cell::RefCell::new(None) };
}

pub(crate) struct WindowInner {
    hwnd: HWND,
    /// The state block shared with [`wndproc`] via `GWLP_USERDATA`
    /// (boxed at creation, reclaimed in `Drop`).
    /// 经 `GWLP_USERDATA` 与 [`wndproc`] 共享的状态块（创建时 boxed，Drop 回收）。
    state: *mut WndState,
}

/// Per-window state shared by the window procedure and `poll_event`.
/// Single window + Win32 thread affinity: no synchronization needed.
/// 窗口过程与 `poll_event` 共享的每窗口状态。
/// 单窗口 + Win32 窗口线程亲和，无需同步。
struct WndState {
    hwnd: HWND,
    hinstance: HMODULE,
    /// Last known client size (physical pixels).
    /// 最近一次已知客户区尺寸（物理像素）。
    size: (u32, u32),
    /// Lower bound for user-driven client resizes.
    /// 用户拖拽调整的客户区尺寸下限。
    min_size: Option<(u32, u32)>,
    /// Upper bound for user-driven client resizes.
    /// 用户拖拽调整的客户区尺寸上限。
    max_size: Option<(u32, u32)>,
    /// Events translated by the wndproc, awaiting dispatch.
    /// wndproc 翻译出的待发事件。
    pending: VecDeque<Event>,
    /// Bitmask of held mouse buttons (see `translate::button_bit`),
    /// driving `SetCapture` / `ReleaseCapture`.
    /// 按下中的鼠标键位掩码（见 `translate::button_bit`），
    /// 驱动 `SetCapture` / `ReleaseCapture`。
    mouse_down: u8,
    // ── Runtime window state (SDL flag semantics on Win32) /
    //    运行期窗口状态（SDL flag 语义的 Win32 落地）──
    /// In fullscreen (placement saved on entry for restoration).
    /// 全屏中（进入时保存 placement 供退出还原）。
    fullscreen: bool,
    /// Window position and size before entering fullscreen.
    /// 进入全屏前的窗口位置与尺寸。
    saved_placement: Option<RECT>,
    /// Cursor visible (`ShowCursor` is a counter; managed here as a single
    /// show/hide by boolean).
    /// 光标可见（ShowCursor 为计数器，这里按布尔管理一次显/隐）。
    cursor_visible: bool,
    /// Mouse confined to the window client area (`ClipCursor`).
    /// 鼠标被捕获在窗口客户区内（ClipCursor）。
    mouse_grabbed: bool,
    /// In relative mouse mode: `WM_INPUT` packets are decoded into
    /// `Event::MouseMotionRaw` (raw input registered for this window).
    /// 是否处于相对鼠标模式：`WM_INPUT` 报文解码成
    /// `Event::MouseMotionRaw`（本窗口已注册原始输入）。
    mouse_relative: bool,
    /// Window opacity (1.0 = opaque; <1.0 requires `WS_EX_LAYERED`).
    /// 窗口不透明度（1.0 = 全不透明；<1.0 需 WS_EX_LAYERED）。
    opacity: f32,
    /// Corner radius in physical pixels (0 = square).
    /// 圆角半径（物理像素；0 = 直角）。
    corner_radius: u32,
}

impl WindowInner {
    pub(crate) fn new(options: &WindowOptions) -> Result<Self, WindowError> {
        // SAFETY: every FFI call passes documented-valid parameters; the
        // state block is reclaimed on all failure paths.
        // SAFETY: 各 FFI 调用均按文档传入有效参数；失败路径统一回收 state。
        unsafe { Self::create(options) }
    }

    pub(crate) fn poll_event(&self) -> Option<Event> {
        let state = self.state;
        // SAFETY: state is valid for the window's lifetime and accessed
        // only on this thread (Win32 thread affinity).
        // SAFETY: state 在窗口存活期内有效，且仅本线程访问（Win32 线程亲和）。
        unsafe {
            // Drain this thread's message queue first; DispatchMessageW
            // feeds wndproc which appends to `pending`.
            // 先把本线程消息泵干；DispatchMessageW 经 wndproc 写入 pending。
            loop {
                let mut msg: wm::MSG = mem::zeroed();
                if wm::PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, wm::PM_REMOVE) == 0 {
                    break;
                }
                if msg.message == wm::WM_QUIT {
                    // Someone asked the message thread to quit: report as a
                    // close request.
                    // 外部要求退出消息线程：按关闭请求上报。
                    (*state).pending.push_back(Event::CloseRequested);
                    continue;
                }
                // TranslateMessage produces WM_CHAR (the TextInput source).
                // TranslateMessage 产出 WM_CHAR（TextInput 的来源）。
                wm::TranslateMessage(&msg);
                wm::DispatchMessageW(&msg);
            }
            // Tray drain: the pump above already dispatched tray-icon's
            // hidden-window messages — collect the translated events.
            // 托盘排水：上方泵已派发 tray-icon 隐藏窗口消息——收取翻译后的事件。
            #[cfg(feature = "tray")]
            crate::tray::drain_events(&mut (*state).pending);
            (*state).pending.pop_front()
        }
    }

    /// 已翻译、待派发的事件条数（泵纪律自检的取证口——`pending` 是每窗
    /// 独立的：本线程消息泵经 wndproc 只写各自窗口的 state）。
    /// Number of translated events awaiting dispatch (per-window queue).
    pub(crate) fn pending_len(&self) -> usize {
        // SAFETY: state is valid for the window's lifetime, this-thread only.
        // SAFETY: state 在窗口存活期内有效，且仅本线程访问。
        unsafe { (*self.state).pending.len() }
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        // SAFETY: state is valid for the window's lifetime, this-thread only.
        // SAFETY: state 在窗口存活期内有效，且仅本线程访问。
        unsafe { (*self.state).size }
    }

    pub(crate) fn set_title(&self, title: &str) {
        let title_w: Vec<u16> = title.encode_utf16().chain(once(0)).collect();
        // SAFETY: title_w is NUL-terminated and outlives the call.
        // SAFETY: title_w 以 NUL 结尾，存活至调用返回。
        unsafe {
            wm::SetWindowTextW(self.hwnd, title_w.as_ptr());
        }
    }

    pub(crate) fn raw_handle(&self) -> RawWindowHandle {
        // SAFETY: state is valid for the window's lifetime, this-thread only.
        // SAFETY: state 在窗口存活期内有效，且仅本线程访问。
        let state = unsafe { &*self.state };
        RawWindowHandle::Win32 {
            hwnd: state.hwnd,
            hinstance: state.hinstance,
        }
    }

    // ── Runtime window capabilities (SDL flag semantics on Win32) /
    //    运行期窗口能力（SDL flag 语义的 Win32 落地）──────────────────

    /// Reads `GWL_STYLE` (WS_* constants are u32).
    /// GWL_STYLE 读样式（WS_* 常量为 u32）。
    fn style_raw(&self) -> u32 {
        // SAFETY: hwnd 在窗口存活期内有效。
        unsafe { wm::GetWindowLongW(self.hwnd, wm::GWL_STYLE) as u32 }
    }

    /// GWL_STYLE 写样式并使非客户区重算
    fn set_style_raw(&self, style: u32) {
        // SAFETY: hwnd 在窗口存活期内有效；FRAMECHANGED 使样式立即生效。
        unsafe {
            wm::SetWindowLongW(self.hwnd, wm::GWL_STYLE, style as i32);
            wm::SetWindowPos(
                self.hwnd,
                ptr::null_mut(),
                0,
                0,
                0,
                0,
                wm::SWP_NOMOVE
                    | wm::SWP_NOSIZE
                    | wm::SWP_NOZORDER
                    | wm::SWP_NOACTIVATE
                    | wm::SWP_FRAMECHANGED,
            );
        }
    }

    pub(crate) fn set_resizable(&self, resizable: bool) {
        let style = self.style_raw();
        let new_style = if resizable {
            style | (wm::WS_THICKFRAME | wm::WS_MAXIMIZEBOX)
        } else {
            style & !(wm::WS_THICKFRAME | wm::WS_MAXIMIZEBOX)
        };
        self.set_style_raw(new_style);
    }

    pub(crate) fn is_resizable(&self) -> bool {
        (self.style_raw() & wm::WS_THICKFRAME) != 0
    }

    pub(crate) fn set_fullscreen(&self, fullscreen: bool) {
        // SAFETY: hwnd 有效；进入全屏保存 placement，退出按 placement 还原。
        unsafe {
            let state = &mut *self.state;
            if fullscreen == state.fullscreen {
                return;
            }
            if fullscreen {
                let mut placement = wm::WINDOWPLACEMENT {
                    length: mem::size_of::<wm::WINDOWPLACEMENT>() as u32,
                    ..mem::zeroed()
                };
                wm::GetWindowPlacement(self.hwnd, &mut placement);
                state.saved_placement = Some(RECT {
                    left: placement.rcNormalPosition.left,
                    top: placement.rcNormalPosition.top,
                    right: placement.rcNormalPosition.right,
                    bottom: placement.rcNormalPosition.bottom,
                });
                state.fullscreen = true;

                // Strip decorations + fill the current monitor.
                // 去装饰 + 铺满所在显示器
                let style = wm::GetWindowLongW(self.hwnd, wm::GWL_STYLE) as u32;
                wm::SetWindowLongW(
                    self.hwnd,
                    wm::GWL_STYLE,
                    ((style & !wm::WS_OVERLAPPEDWINDOW) | wm::WS_POPUP) as i32,
                );
                let monitor = gdi::MonitorFromWindow(self.hwnd, gdi::MONITOR_DEFAULTTONEAREST);
                let mut mi = gdi::MONITORINFO {
                    cbSize: mem::size_of::<gdi::MONITORINFO>() as u32,
                    ..mem::zeroed()
                };
                if gdi::GetMonitorInfoW(monitor, &mut mi) != 0 {
                    let rc = mi.rcMonitor;
                    wm::SetWindowPos(
                        self.hwnd,
                        ptr::null_mut(),
                        rc.left,
                        rc.top,
                        rc.right - rc.left,
                        rc.bottom - rc.top,
                        wm::SWP_NOOWNERZORDER | wm::SWP_FRAMECHANGED,
                    );
                }
            } else {
                state.fullscreen = false;
                let style = wm::GetWindowLongW(self.hwnd, wm::GWL_STYLE) as u32;
                wm::SetWindowLongW(
                    self.hwnd,
                    wm::GWL_STYLE,
                    (style | wm::WS_OVERLAPPEDWINDOW) as i32,
                );
                if let Some(rc) = state.saved_placement.take() {
                    wm::SetWindowPos(
                        self.hwnd,
                        ptr::null_mut(),
                        rc.left,
                        rc.top,
                        rc.right - rc.left,
                        rc.bottom - rc.top,
                        wm::SWP_NOOWNERZORDER | wm::SWP_FRAMECHANGED,
                    );
                }
            }
        }
    }

    pub(crate) fn is_fullscreen(&self) -> bool {
        // SAFETY: state 在窗口存活期内有效。
        unsafe { (*self.state).fullscreen }
    }

    pub(crate) fn set_borderless(&self, borderless: bool) {
        let style = self.style_raw();
        let new_style = if borderless {
            (style & !(wm::WS_CAPTION | wm::WS_THICKFRAME)) | wm::WS_POPUP
        } else {
            (style & !wm::WS_POPUP) | wm::WS_CAPTION | wm::WS_THICKFRAME
        };
        self.set_style_raw(new_style);
    }

    pub(crate) fn is_borderless(&self) -> bool {
        (self.style_raw() & wm::WS_CAPTION) == 0
    }

    pub(crate) fn set_mouse_grabbed(&self, grabbed: bool) {
        // SAFETY: hwnd 有效；ClipCursor 限定在本窗口客户区（屏幕坐标）。
        unsafe {
            let state = &mut *self.state;
            state.mouse_grabbed = grabbed;
            if grabbed {
                let mut cr = mem::zeroed();
                wm::GetClientRect(self.hwnd, &mut cr);
                let tl = POINT {
                    x: cr.left,
                    y: cr.top,
                };
                let br = POINT {
                    x: cr.right,
                    y: cr.bottom,
                };
                let mut stl = tl;
                let mut sbr = br;
                gdi::ClientToScreen(self.hwnd, &mut stl);
                gdi::ClientToScreen(self.hwnd, &mut sbr);
                let clip = RECT {
                    left: stl.x,
                    top: stl.y,
                    right: sbr.x,
                    bottom: sbr.y,
                };
                wm::ClipCursor(&clip);
            } else {
                wm::ClipCursor(ptr::null());
            }
        }
    }

    pub(crate) fn is_mouse_grabbed(&self) -> bool {
        // SAFETY: state is valid for the window's lifetime. / state 在窗口存活期内有效。
        unsafe { (*self.state).mouse_grabbed }
    }

    /// Relative mouse mode: clip + hide cursor + **raw input**. The
    /// `WM_INPUT` stream (`RAWMOUSE.lLastX/lLastY`) is what makes turning
    /// independent of the window edge — the cursor is only a visual
    /// artifact at this point.
    /// 相对鼠标模式：抓屏 + 隐藏光标 + **原始输入**。`WM_INPUT` 流
    /// （`RAWMOUSE.lLastX/lLastY`）让转向不再受窗口边界支配——此时光标
    /// 只是视觉产物。
    pub(crate) fn set_mouse_relative(&self, enable: bool) -> bool {
        self.set_mouse_grabbed(enable);
        self.set_cursor_visible(!enable);
        // SAFETY: hwnd / state valid for the window's lifetime.
        // SAFETY: hwnd / state 在窗口存活期内有效。
        unsafe {
            (*self.state).mouse_relative = enable;
            register_raw_mouse(if enable { Some(self.hwnd) } else { None })
        }
    }

    pub(crate) fn set_cursor_visible(&self, visible: bool) {
        // SAFETY: ShowCursor 是显示计数器；按布尔一次显/隐，状态自管理。
        unsafe {
            let state = &mut *self.state;
            if state.cursor_visible == visible {
                return;
            }
            state.cursor_visible = visible;
            if visible {
                while wm::ShowCursor(1) < 0 {}
            } else {
                while wm::ShowCursor(0) >= 0 {}
            }
        }
    }

    pub(crate) fn is_cursor_visible(&self) -> bool {
        // SAFETY: state is valid for the window's lifetime. / state 在窗口存活期内有效。
        unsafe { (*self.state).cursor_visible }
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            wm::ShowWindow(self.hwnd, if visible { wm::SW_SHOW } else { wm::SW_HIDE });
        }
    }

    pub(crate) fn is_visible(&self) -> bool {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe { wm::IsWindowVisible(self.hwnd) != 0 }
    }

    pub(crate) fn set_always_on_top(&self, top: bool) {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            wm::SetWindowPos(
                self.hwnd,
                if top {
                    wm::HWND_TOPMOST
                } else {
                    wm::HWND_NOTOPMOST
                },
                0,
                0,
                0,
                0,
                wm::SWP_NOMOVE | wm::SWP_NOSIZE | wm::SWP_NOACTIVATE,
            );
        }
    }

    pub(crate) fn is_always_on_top(&self) -> bool {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            let ex = wm::GetWindowLongW(self.hwnd, wm::GWL_EXSTYLE) as u32;
            (ex & wm::WS_EX_TOPMOST) != 0
        }
    }

    /// Mouse click-through toggle: `WS_EX_LAYERED | WS_EX_TRANSPARENT` —
    /// hit-testing skips this window (events fall to windows beneath).
    /// 鼠标事件穿透开关（点击落到下层窗口——桌宠形态配套）。透明窗
    /// （WS_EX_NOREDIRECTIONBITMAP）兼容：只改命中测试，不影响 DWM
    /// 合成呈现（2026-11-07 穿透设计稿 M1）。OS 位 = 状态真值（读回
    /// 式查询，零状态同步问题）。feature `click-through` 门控。
    #[cfg(feature = "click-through")]
    pub(crate) fn set_click_through(&self, enable: bool) -> Result<(), WindowError> {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            let ex = wm::GetWindowLongW(self.hwnd, wm::GWL_EXSTYLE) as u32;
            let next = if enable {
                ex | wm::WS_EX_LAYERED | wm::WS_EX_TRANSPARENT
            } else {
                ex & !(wm::WS_EX_LAYERED | wm::WS_EX_TRANSPARENT)
            };
            if next != ex {
                wm::SetWindowLongW(self.hwnd, wm::GWL_EXSTYLE, next as i32);
            }
        }
        Ok(())
    }

    #[cfg(feature = "click-through")]
    pub(crate) fn is_click_through(&self) -> bool {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            let ex = wm::GetWindowLongW(self.hwnd, wm::GWL_EXSTYLE) as u32;
            (ex & wm::WS_EX_TRANSPARENT) != 0
        }
    }

    /// Taskbar hiding: `WS_EX_TOOLWINDOW` bit toggle — the same ex-style
    /// idiom as click-through; OS bit = state truth (readback-style query).
    /// Side effect: the window also leaves the Alt+Tab list (tool-window
    /// semantics — normally exactly what a desktop pet wants).
    /// 任务栏隐藏：`WS_EX_TOOLWINDOW` 位切换（与穿透同款 ex-style 习语；
    /// OS 位 = 状态真值读回式查询）。副作用：Alt+Tab 一并隐藏（工具窗
    /// 语义——桌宠场景通常正合预期）。运行时切换补一刀
    /// `SetWindowPos(SWP_FRAMECHANGED)` 让 Shell 立即重估。
    #[cfg(feature = "skip-taskbar")]
    pub(crate) fn set_skip_taskbar(&self, enable: bool) -> Result<(), WindowError> {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            let ex = wm::GetWindowLongW(self.hwnd, wm::GWL_EXSTYLE) as u32;
            let next = if enable {
                ex | wm::WS_EX_TOOLWINDOW
            } else {
                ex & !wm::WS_EX_TOOLWINDOW
            };
            if next != ex {
                wm::SetWindowLongW(self.hwnd, wm::GWL_EXSTYLE, next as i32);
                // Frame-changed nudge so the shell re-evaluates the taskbar
                // button immediately (style-only changes can lag).
                // 框架变更通知——Shell 立即重估任务栏按钮（只改样式可能滞后）。
                wm::SetWindowPos(
                    self.hwnd,
                    ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    wm::SWP_NOMOVE
                        | wm::SWP_NOSIZE
                        | wm::SWP_NOZORDER
                        | wm::SWP_NOACTIVATE
                        | wm::SWP_FRAMECHANGED,
                );
            }
            // Corner policy (2026-11-30 用户实测反馈改判)：
            //  - 开 skip_taskbar 时**默认方角**（radius = 0）——工具窗本来
            //    就只有小标题栏 + 关闭按钮，再叠 DWM 圆角视觉很乱；需要
            //    圆角的开发者自己再调 set_corner_radius(px)。
            //  - 关 skip_taskbar 时恢复 DEFAULT（交还 DWM 判定）并清裁剪区。
            // Corner policy: enabling the tool-window form defaults to
            // square; the developer opts into rounding via
            // `set_corner_radius`. Disabling restores DWM's own decision.
            if enable {
                self.set_corner_radius(0);
            } else {
                (*self.state).corner_radius = 0;
                gdi::SetWindowRgn(self.hwnd, ptr::null_mut(), 1);
                let pref: dwm::DWM_WINDOW_CORNER_PREFERENCE = dwm::DWMWCP_DEFAULT;
                dwm::DwmSetWindowAttribute(
                    self.hwnd,
                    dwm::DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    &pref as *const _ as *const core::ffi::c_void,
                    mem::size_of::<dwm::DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );
            }
        }
        Ok(())
    }

    #[cfg(feature = "skip-taskbar")]
    pub(crate) fn is_skip_taskbar(&self) -> bool {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            let ex = wm::GetWindowLongW(self.hwnd, wm::GWL_EXSTYLE) as u32;
            (ex & wm::WS_EX_TOOLWINDOW) != 0
        }
    }

    /// Installs (or replaces) the tray icon. The `TrayIcon` handle must stay
    /// alive for the icon to persist — kept in a thread-local matching the
    /// window thread-affinity model. Left click = [`Event::Tray`] click
    /// event, right click = popup menu, menu clicks = [`Event::Tray`] menu
    /// events (drained in `poll_event`).
    /// 安装（或替换）托盘图标。`TrayIcon` 句柄须常活图标才在——存
    /// thread-local（与窗口线程亲和模型配套）。左键 = [`Event::Tray`]
    /// 点击事件、右键 = 弹菜单、菜单项点击 = [`Event::Tray`] 菜单事件
    /// （poll_event 内排水）。
    #[cfg(feature = "tray")]
    pub(crate) fn set_tray(&self, spec: crate::tray::TraySpec) -> Result<(), WindowError> {
        let icon = tray_icon::Icon::from_rgba(spec.icon_rgba, spec.icon_w, spec.icon_h)
            .map_err(|e| WindowError::OsError(format!("tray icon: {e}")))?;
        let mut menu = tray_icon::menu::Menu::new();
        for (id, label) in &spec.menu {
            let item =
                tray_icon::menu::MenuItem::with_id(id.clone(), label.clone(), true, None);
            menu.append(&item)
                .map_err(|e| WindowError::OsError(format!("tray menu: {e}")))?;
        }
        let mut builder = tray_icon::TrayIconBuilder::new().with_icon(icon);
        if !spec.tooltip.is_empty() {
            builder = builder.with_tooltip(&spec.tooltip);
        }
        let tray = builder
            .with_menu(Box::new(menu))
            // 左键 = 点击事件上浮、右键 = 弹出菜单（桌宠惯例）
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|e| WindowError::OsError(format!("tray: {e}")))?;
        TRAY.with(|t| *t.borrow_mut() = Some(tray));
        Ok(())
    }

    #[cfg(feature = "tray")]
    pub(crate) fn remove_tray(&self) -> Result<(), WindowError> {
        TRAY.with(|t| {
            *t.borrow_mut() = None; // Drop = 摘除图标
        });
        Ok(())
    }

    pub(crate) fn minimize(&self) {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            wm::ShowWindow(self.hwnd, wm::SW_MINIMIZE);
        }
    }

    pub(crate) fn maximize(&self) {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            wm::ShowWindow(self.hwnd, wm::SW_MAXIMIZE);
        }
    }

    pub(crate) fn restore(&self) {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            wm::ShowWindow(self.hwnd, wm::SW_RESTORE);
        }
    }

    pub(crate) fn raise(&self) {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            wm::SetWindowPos(
                self.hwnd,
                wm::HWND_TOP,
                0,
                0,
                0,
                0,
                wm::SWP_NOMOVE | wm::SWP_NOSIZE | wm::SWP_NOACTIVATE,
            );
            wm::SetForegroundWindow(self.hwnd);
        }
    }

    pub(crate) fn is_minimized(&self) -> bool {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe { wm::IsIconic(self.hwnd) != 0 }
    }

    pub(crate) fn is_maximized(&self) -> bool {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe { wm::IsZoomed(self.hwnd) != 0 }
    }

    pub(crate) fn has_input_focus(&self) -> bool {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe { wm::GetForegroundWindow() == self.hwnd }
    }

    /// Occlusion query: no direct Win32 equivalent, always false (same
    /// gap as SDL; documented).
    /// 遮挡查询：Win32 无直接等价，恒 false（SDL 同款差异，文档注明）。
    pub(crate) fn is_occluded(&self) -> bool {
        false
    }

    /// Keyboard grab: no window-level Win32 equivalent (SetFocus is a
    /// thread-scoped concept), always a no-op.
    /// 键盘抓取：Win32 无窗口级等价（SetFocus 为线程内概念），恒 no-op。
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

    pub(crate) fn position(&self) -> (i32, i32) {
        // SAFETY: hwnd 有效；GetWindowRect = 外框左上（屏幕坐标）。
        unsafe {
            let mut rect = mem::zeroed();
            wm::GetWindowRect(self.hwnd, &mut rect);
            (rect.left, rect.top)
        }
    }

    pub(crate) fn set_position(&self, x: i32, y: i32) {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe {
            wm::SetWindowPos(
                self.hwnd,
                ptr::null_mut(),
                x,
                y,
                0,
                0,
                wm::SWP_NOSIZE | wm::SWP_NOZORDER | wm::SWP_NOACTIVATE,
            );
        }
    }

    /// Centers the window on its monitor's work area.
    /// 居中于所在显示器工作区。
    pub(crate) fn center_on_screen(&self) {
        // SAFETY: hwnd 有效；MonitorFromWindow/GetMonitorInfoW 均为查询。
        unsafe {
            let mut rect = mem::zeroed();
            wm::GetWindowRect(self.hwnd, &mut rect);
            let win_w = rect.right - rect.left;
            let win_h = rect.bottom - rect.top;
            let monitor = gdi::MonitorFromWindow(self.hwnd, gdi::MONITOR_DEFAULTTONEAREST);
            let mut mi = gdi::MONITORINFO {
                cbSize: mem::size_of::<gdi::MONITORINFO>() as u32,
                ..mem::zeroed()
            };
            if gdi::GetMonitorInfoW(monitor, &mut mi) != 0 {
                let rc = &mi.rcWork;
                let x = rc.left + (rc.right - rc.left - win_w) / 2;
                let y = rc.top + (rc.bottom - rc.top - win_h) / 2;
                wm::SetWindowPos(
                    self.hwnd,
                    ptr::null_mut(),
                    x,
                    y,
                    0,
                    0,
                    wm::SWP_NOSIZE | wm::SWP_NOZORDER | wm::SWP_NOACTIVATE,
                );
            }
        }
    }

    pub(crate) fn title(&self) -> String {
        // SAFETY: 先查长度（含 NUL），再取文本。
        unsafe {
            let len = wm::GetWindowTextLengthW(self.hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; len as usize + 1];
            wm::GetWindowTextW(self.hwnd, buf.as_mut_ptr(), len + 1);
            String::from_utf16_lossy(&buf[..len as usize])
        }
    }

    /// set_orientation：桌面/web = no-op Ok（方向是移动端 Activity 级概念——
    /// 跨端脚本零分支；Android 实装）
    pub(crate) fn set_orientation(&self, _orientation: &str) -> Result<(), crate::error::WindowError> {
        Ok(())
    }

    pub(crate) fn set_opacity(&self, opacity: f32) {
        // SAFETY: hwnd 有效；透明度 <1.0 需 WS_EX_LAYERED + 分层属性。
        unsafe {
            // 透明创建窗（WS_EX_NOREDIRECTIONBITMAP）不适用 LAYERED——
            // 分层路径与 DWM 直通合成冲突（会打断逐像素透明）。透明窗的
            // 整体透明度 v1 忽略（绘制侧 set_alpha 调制承载）。
            let ex = wm::GetWindowLongW(self.hwnd, wm::GWL_EXSTYLE) as u32;
            if ex & wm::WS_EX_NOREDIRECTIONBITMAP != 0 {
                return;
            }
            let state = &mut *self.state;
            state.opacity = opacity.clamp(0.0, 1.0);
            if state.opacity < 1.0 {
                wm::SetWindowLongW(self.hwnd, wm::GWL_EXSTYLE, (ex | wm::WS_EX_LAYERED) as i32);
                let alpha = (state.opacity * 255.0) as u8;
                wm::SetLayeredWindowAttributes(self.hwnd, 0, alpha, wm::LWA_ALPHA);
            } else {
                wm::SetLayeredWindowAttributes(self.hwnd, 0, 255, wm::LWA_ALPHA);
                wm::SetWindowLongW(self.hwnd, wm::GWL_EXSTYLE, (ex & !wm::WS_EX_LAYERED) as i32);
            }
        }
    }

    pub(crate) fn opacity(&self) -> f32 {
        // SAFETY: state is valid for the window's lifetime. / state 在窗口存活期内有效。
        unsafe { (*self.state).opacity }
    }

    /// Corner radius in physical pixels (0 = square).
    /// 圆角半径（物理像素；0 = 直角）。
    ///
    /// 两步走：
    /// 1. `DWMWA_WINDOW_CORNER_PREFERENCE = DONOTROUND`——Win11 会对所有
    ///    顶层窗口做"默认圆角"，不显式关掉的话直角根本出不来；DWM 原生
    ///    圆角只有三档（default/round/roundsmall），给不了任意半径。
    /// 2. `radius > 0` 时再挂 `SetWindowRgn` 圆角矩形裁剪（任意半径，代价
    ///    是硬边无抗锯齿）。区域按建区时的矩形凝固，但 `WM_SIZE` 里会自动
    ///    按新矩形重建，所以窗口缩放后不需要调用方操心。
    pub(crate) fn set_corner_radius(&self, radius: u32) {
        unsafe {
            (*self.state).corner_radius = radius;
            let pref: dwm::DWM_WINDOW_CORNER_PREFERENCE = dwm::DWMWCP_DONOTROUND;
            dwm::DwmSetWindowAttribute(
                self.hwnd,
                dwm::DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &pref as *const _ as *const core::ffi::c_void,
                mem::size_of::<dwm::DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            );
        }
        apply_corner_region(self.hwnd, radius);
    }

    pub(crate) fn corner_radius(&self) -> u32 {
        // SAFETY: state is valid for the window's lifetime. / state 在窗口存活期内有效。
        unsafe { (*self.state).corner_radius }
    }

    /// Native `HWND` as `isize` (0 before the window is created).
    ///
    /// 原生 `HWND` 的 `isize` 形态（窗口创建完成前为 0）。
    pub(crate) fn hwnd(&self) -> isize {
        self.hwnd as isize
    }

    /// DPI scale factor (follows the current monitor under Per-Monitor V2
    /// awareness).
    /// DPI 缩放比（Per-Monitor V2 感知下跟随所在显示器）。
    pub(crate) fn dpi_scale(&self) -> f32 {
        // SAFETY: hwnd is valid for the window's lifetime. / hwnd 在窗口存活期内有效。
        unsafe { hid::GetDpiForWindow(self.hwnd) as f32 / 96.0 }
    }

    /// High pixel density: the process declares Per-Monitor V2, so always
    /// true (same flag semantics as SDL).
    /// 高像素密度：进程声明 Per-Monitor V2，恒 true（SDL 同款 flag 语义）。
    pub(crate) fn high_pixel_density(&self) -> bool {
        true
    }

    pub(crate) fn set_size(&self, width: u32, height: u32) {
        // SAFETY: hwnd 有效；客户区尺寸 → 外框尺寸后 SetWindowPos。
        unsafe {
            let style = wm::GetWindowLongW(self.hwnd, wm::GWL_STYLE) as u32;
            let ex_style = wm::GetWindowLongW(self.hwnd, wm::GWL_EXSTYLE) as u32;
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            wm::AdjustWindowRectEx(&mut rect, style, 0, ex_style);
            let (x, y) = self.position();
            wm::SetWindowPos(
                self.hwnd,
                ptr::null_mut(),
                x,
                y,
                rect.right - rect.left,
                rect.bottom - rect.top,
                0,
            );
        }
    }
}

// SAFETY: `Sync` exists only to satisfy renderer bounds (wgpu's
// `create_surface(&window)` and friends require shared references); they
// only read handle values and never dereference window data. The methods
// of this type remain bound to the creating thread (see `Window` docs) —
// cross-thread calls violate the contract.
// SAFETY: `Sync` 仅为满足渲染后端的 bound（wgpu `create_surface(&window)`
// 等要求共享引用）；它们只读取句柄值，不解引用窗口数据。本类型的
// 方法仍受创建线程约束（见 `Window` 文档），跨线程调用属违反契约。
unsafe impl Sync for WindowInner {}

impl Drop for WindowInner {
    fn drop(&mut self) {
        // SAFETY: hwnd / state are valid for the window's lifetime; destroy
        // the window first, then reclaim the state block.
        // SAFETY: hwnd / state 均在窗口存活期内；先销毁窗口，再回收状态块。
        unsafe {
            wm::DestroyWindow(self.hwnd);
            drop(Box::from_raw(self.state));
        }
    }
}

impl WindowInner {
    unsafe fn create(options: &WindowOptions) -> Result<Self, WindowError> {
        // SAFETY: see the comments at each FFI call.
        // SAFETY: 见各 FFI 调用处注释。
        unsafe {
            // Keep coordinates in physical pixels (Per-Monitor V2); failure
            // usually means it was declared already — ignore.
            // 让坐标停留在物理像素（Per-Monitor V2）；失败多半是已声明过，忽略。
            let _ =
                hid::SetProcessDpiAwarenessContext(hid::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

            let hinstance = lib::GetModuleHandleW(ptr::null());
            if hinstance.is_null() {
                return Err(WindowError::OsError("GetModuleHandleW failed".into()));
            }
            Self::register_class_once(hinstance)?;

            let class_name: Vec<u16> = CLASS_NAME.encode_utf16().chain(once(0)).collect();
            let title_w: Vec<u16> = options.title.encode_utf16().chain(once(0)).collect();
            let (width, height) = options.size;

            // SDL flags → Win32 style bits: resizable = THICKFRAME +
            // MAXIMIZEBOX; borderless = WS_POPUP (keep THICKFRAME for a
            // resizable borderless edge).
            // SDL flag → Win32 样式位：resizable = THICKFRAME + MAXIMIZEBOX，
            // borderless = WS_POPUP（可拖边时保留 THICKFRAME）。
            let mut style = wm::WS_OVERLAPPEDWINDOW;
            if !options.resizable {
                style &= !(wm::WS_THICKFRAME | wm::WS_MAXIMIZEBOX);
            }
            if options.borderless {
                style = wm::WS_POPUP
                    | if options.resizable {
                        wm::WS_THICKFRAME
                    } else {
                        0
                    };
            }

            let state = Box::into_raw(Box::new(WndState {
                hwnd: ptr::null_mut(),
                hinstance,
                size: (width, height),
                min_size: options.min_size,
                max_size: options.max_size,
                pending: VecDeque::new(),
                mouse_down: 0,
                fullscreen: false,
                saved_placement: None,
                cursor_visible: true,
                mouse_grabbed: false,
                mouse_relative: false,
                opacity: 1.0,
                corner_radius: 0,
            }));

            // Client size → outer frame size, so the client area exactly
            // equals the requested value.
            // 客户区 size → 外框尺寸，使客户区精确等于请求值。
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            if wm::AdjustWindowRectEx(&mut rect, style, 0, 0) == 0 {
                drop(Box::from_raw(state));
                return Err(WindowError::OsError(format!(
                    "AdjustWindowRectEx failed: {}",
                    GetLastError()
                )));
            }

            // lpCreateParams carries the state pointer; wndproc attaches it
            // on WM_NCCREATE.
            // lpCreateParams 携带 state 指针，WM_NCCREATE 时由 wndproc 挂上窗口。
            // TRANSPARENT：WS_EX_NOREDIRECTIONBITMAP——去掉 GDI 重定向位图，
            // DWM 直接合成交换链内容（交换链 alpha 预乘 → 逐像素透明，
            // 桌宠/悬浮件形态。GDI 绘制在此类窗口不可用——纯 wgpu 渲染无碍）
            let mut ex_style = 0u32;
            if options.transparent {
                ex_style |= wm::WS_EX_NOREDIRECTIONBITMAP;
            }
            let hwnd = wm::CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                title_w.as_ptr(),
                style,
                wm::CW_USEDEFAULT,
                wm::CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                state.cast(),
            );
            if hwnd.is_null() {
                drop(Box::from_raw(state));
                return Err(WindowError::OsError(format!(
                    "CreateWindowExW failed: {}",
                    GetLastError()
                )));
            }

            if options.always_on_top {
                // SAFETY: hwnd is valid; SWP_NOMOVE | SWP_NOSIZE make the
                // remaining parameters ignored.
                // SAFETY: hwnd 有效；SWP_NOMOVE | SWP_NOSIZE 使其余参数被忽略。
                wm::SetWindowPos(
                    hwnd,
                    wm::HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    wm::SWP_NOMOVE | wm::SWP_NOSIZE | wm::SWP_NOACTIVATE,
                );
            }

            // HIDDEN flag: created but not shown yet (shown later via
            // set_visible(true)).
            // HIDDEN flag：创建但先不显示（运行期 set_visible(true) 再上屏）。
            if !options.hidden {
                wm::ShowWindow(hwnd, wm::SW_SHOW);
            }
            let this = Self { hwnd, state };

            // Apply post-create flags (the runtime method family works
            // directly on the creating thread).
            // post-create flag 应用（运行期方法族在创建线程上直接可用）
            if options
                .flags
                .contains(crate::flags::WindowFlags::FULLSCREEN)
            {
                this.set_fullscreen(true);
            }
            if options
                .flags
                .contains(crate::flags::WindowFlags::MOUSE_GRABBED)
            {
                this.set_mouse_grabbed(true);
            }
            if options.flags.contains(crate::flags::WindowFlags::MINIMIZED) {
                this.minimize();
            }
            if options.flags.contains(crate::flags::WindowFlags::MAXIMIZED) {
                this.maximize();
            }
            Ok(this)
        }
    }

    unsafe fn register_class_once(hinstance: HMODULE) -> Result<(), WindowError> {
        // SAFETY: all RegisterClassExW parameters are valid static /
        // process-lifetime data.
        // SAFETY: RegisterClassExW 参数均为有效静态/进程级数据。
        unsafe {
            static REGISTERED: AtomicBool = AtomicBool::new(false);
            if REGISTERED.swap(true, Ordering::Relaxed) {
                return Ok(());
            }
            let class_name: Vec<u16> = CLASS_NAME.encode_utf16().chain(once(0)).collect();
            let wc = wm::WNDCLASSEXW {
                cbSize: mem::size_of::<wm::WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                // No background erasing: rendering is the user's job (wgpu
                // surface); avoids flicker at creation.
                // 不擦背景：渲染由用户负责（wgpu surface），避免建窗闪烁。
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            if wm::RegisterClassExW(&wc) == 0 {
                REGISTERED.store(false, Ordering::Relaxed);
                return Err(WindowError::OsError(format!(
                    "RegisterClassExW failed: {}",
                    GetLastError()
                )));
            }
            Ok(())
        }
    }
}

/// Registers / unregisters mouse raw input for `hwnd`.
///
/// `RIDEV_INPUTSINK` keeps delivering while another window holds focus —
/// which is what a game window wants when it still owns the capture; the
/// script is expected to leave relative mode on `FocusLost`.
/// `RIDEV_REMOVE` (null target) tears the registration down.
///
/// 为 `hwnd` 注册 / 注销鼠标原始输入。
///
/// `RIDEV_INPUTSINK` 让窗口失焦后仍收到报文——对"丢了焦点但还握着抓取"
/// 的游戏窗口正是所需；脚本应在 `FocusLost` 时自行退出相对模式。
/// 注销用 `RIDEV_REMOVE`（目标传空）。
/// Registers / unregisters the raw mouse device. `false` means the OS
/// refused the registration — the caller must not claim relative mode is
/// on.
///
/// 注册 / 注销 raw 鼠标设备。`false` 表示系统拒绝了注册——调用方不得据此
/// 声称相对模式已开。
unsafe fn register_raw_mouse(hwnd: Option<HWND>) -> bool {
    let (flags, target) = match hwnd {
        Some(h) => (input::RIDEV_INPUTSINK, h),
        None => (input::RIDEV_REMOVE, ptr::null_mut()),
    };
    let dev = input::RAWINPUTDEVICE {
        usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
        usUsage: 0x02,     // HID_USAGE_GENERIC_MOUSE
        dwFlags: flags,
        hwndTarget: target,
    };
    // SAFETY: `dev` 是栈上有效描述符，1 项，结构尺寸由编译器给出。
    unsafe {
        input::RegisterRawInputDevices(&dev, 1, mem::size_of::<input::RAWINPUTDEVICE>() as u32) != 0
    }
}

/// Decodes one `WM_INPUT` packet into `Event::MouseMotionRaw`.
///
/// Absolute-coordinate devices (remote desktop, some tablets) report
/// `MOUSE_MOVE_ABSOLUTE`; their deltas are meaningless for a look vector,
/// so they are skipped rather than feeding garbage into it.
///
/// 把一条 `WM_INPUT` 报文解码成 `Event::MouseMotionRaw`。
///
/// 绝对坐标设备（远程桌面、部分数位板）会报 `MOUSE_MOVE_ABSOLUTE`，其
/// 增量对视角无意义——直接跳过，避免把垃圾喂进去。
unsafe fn read_raw_mouse(state: &mut WndState, lparam: LPARAM) {
    // SAFETY: `lparam` 是 WM_INPUT 的报文句柄；缓冲按 8 字节对齐分配，
    // 尺寸由第一趟查询给出，第二趟写入不超过该尺寸。
    unsafe {
        let header = mem::size_of::<input::RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        input::GetRawInputData(
            lparam as input::HRAWINPUT,
            input::RID_INPUT,
            ptr::null_mut(),
            &mut size,
            header,
        );
        if size == 0 {
            return;
        }
        // u64 words keep the buffer 8-byte aligned (RAWINPUT holds HANDLE /
        // WPARAM). / u64 承载保证 8 字节对齐（RAWINPUT 含 HANDLE / WPARAM）。
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let mut got = size;
        let read = input::GetRawInputData(
            lparam as input::HRAWINPUT,
            input::RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut got,
            header,
        );
        if read != size {
            return;
        }
        let raw = &*(buf.as_ptr() as *const input::RAWINPUT);
        if raw.header.dwType != input::RIM_TYPEMOUSE {
            return;
        }
        let mouse = &raw.data.mouse;
        if mouse.usFlags & input::MOUSE_MOVE_ABSOLUTE != 0 {
            return;
        }
        let (dx, dy) = (mouse.lLastX, mouse.lLastY);
        if dx != 0 || dy != 0 {
            state.push(Event::MouseMotionRaw {
                dx: dx as f64,
                dy: dy as f64,
            });
        }
    }
}

/// The window procedure: state attachment + size cache + event translation
/// (see [`translate`]) + system-default fallback. Same thread as
/// `poll_event`.
/// 窗口过程：状态挂载 + 尺寸缓存 + 事件翻译（见 [`translate`]）+ 系统默认兜底。
/// 与 `poll_event` 同线程。
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: every FFI call's parameters come from the system callback
    // itself; hwnd is valid for the duration of the callback.
    // SAFETY: 所有 FFI 调用的参数均来自系统回调本身，hwnd 在回调期内有效。
    unsafe {
        if msg == wm::WM_NCCREATE {
            // CREATESTRUCTW.lpCreateParams is the state pointer we passed
            // in; attach it to the window.
            // CREATESTRUCTW.lpCreateParams 是我们传入的 state 指针，挂到窗口上。
            let cs = &*(lparam as *const wm::CREATESTRUCTW);
            let state = cs.lpCreateParams as *mut WndState;
            wm::SetWindowLongPtrW(hwnd, wm::GWLP_USERDATA, state as isize);
            (*state).hwnd = hwnd;
            return wm::DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = wm::GetWindowLongPtrW(hwnd, wm::GWLP_USERDATA) as *mut WndState;
        if state.is_null() {
            // Messages before NCCREATE (e.g. WM_GETMINMAXINFO): no state
            // available yet.
            // NCCREATE 之前的消息（如 WM_GETMINMAXINFO）：尚无状态可用。
            return wm::DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = &mut *state;

        // The size cache is always maintained (size() must be correct even
        // in window-only builds).
        // 尺寸缓存始终维护（仅 window、无事件时 size() 也要正确）。
        if msg == wm::WM_SIZE {
            cache_size(state, wparam, lparam);
            // SetWindowRgn's region is frozen at the size it was built with, so
            // a resize would clip the window back to the old rectangle. Rebuild
            // it from the new rect (skip while minimized — the rect is bogus).
            // 圆角裁剪区按创建时尺寸凝固——变尺寸后不重挂就会被裁回旧矩形；
            // 这里按新矩形重建（最小化时矩形无意义，跳过）。
            if state.corner_radius > 0 && wparam as u32 != wm::SIZE_MINIMIZED {
                apply_corner_region(hwnd, state.corner_radius);
            }
        }

        // Raw mouse input (relative mode): decode the packet, then hand it
        // to the default procedure — WM_INPUT must reach DefWindowProcW or
        // the RAWINPUT buffer is never released.
        // 原始鼠标输入（相对模式）：先解码报文，再交默认过程释放——
        // WM_INPUT 必须走到 DefWindowProcW，否则 RAWINPUT 缓冲泄漏。
        if msg == wm::WM_INPUT {
            if state.mouse_relative {
                read_raw_mouse(state, lparam);
            }
            return wm::DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        // Event translation: Some = handled, return the result to the
        // system directly.
        // 事件翻译：返回 Some 即已处理，直接把结果交还系统。
        if let Some(result) = translate::handle_message(state, hwnd, msg, wparam, lparam) {
            return result;
        }

        match msg {
            // Destruction is decided by the user dropping the Window; only
            // the system default destruction is intercepted here.
            // 是否销毁由用户 drop Window 决定；这里只拦下系统默认销毁。
            wm::WM_CLOSE => 0,
            // Size-range constraints for user-driven resizes (builder's
            // min_size / max_size).
            // 用户拖拽调整的尺寸范围约束（builder 的 min_size / max_size）。
            wm::WM_GETMINMAXINFO => {
                let mmi = &mut *(lparam as *mut wm::MINMAXINFO);
                if let Some((w, h)) = state.min_size {
                    mmi.ptMinTrackSize = POINT {
                        x: w as i32,
                        y: h as i32,
                    };
                }
                if let Some((w, h)) = state.max_size {
                    mmi.ptMaxTrackSize = POINT {
                        x: w as i32,
                        y: h as i32,
                    };
                }
                0
            }
            // Client-area cursor reset (2026-10-24 fix): the window class
            // registers hCursor = NULL, so DefWindowProc's HTCLIENT branch
            // (`SetCursor(class cursor)`) is a no-op — after a hover over
            // the non-client border (resize cursors set by the system),
            // moving into the client area keeps the stale resize cursor.
            // Explicitly restore the standard arrow for HTCLIENT; every
            // other hit test falls back to DefWindowProc so border resize
            // cursors keep their system semantics. (Cursor hiding via
            // `set_cursor_visible`/ShowCursor is display-level and wins
            // over SetCursor — no interaction.)
            // 客户区光标显式重置（2026-10-24 修复）：窗口类注册 hCursor =
            // NULL，DefWindowProc 的 HTCLIENT 分支（SetCursor(类光标)）
            // 是空操作——悬停边框（系统设缩放光标）后移入客户区会滞留
            // 缩放光标。HTCLIENT 显式恢复标准箭头；其余命中测试回落
            // DefWindowProc（边框缩放光标保持系统语义）。（经
            // `set_cursor_visible`/ShowCursor 的光标隐藏是显示层计数，
            // 优先于 SetCursor——互不干扰。）
            wm::WM_SETCURSOR => {
                if (lparam as u32) & 0xFFFF == wm::HTCLIENT {
                    let arrow = wm::LoadCursorW(ptr::null_mut(), wm::IDC_ARROW);
                    wm::SetCursor(arrow);
                    1 // TRUE：已处理
                } else {
                    wm::DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            _ => wm::DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Extracts the client size from `WM_SIZE`'s lParam into the cache (not
/// updated while minimized).
/// 从 `WM_SIZE` 的 lParam 提取客户区尺寸写入缓存（最小化时不更新）。
/// Clips the window to a rounded rectangle of `radius` physical pixels
/// (0 = clear the region, back to the plain rectangle).
/// 按 `radius`（物理像素）把窗口裁成圆角矩形；0 = 清掉区域、回到普通矩形。
///
/// Called on set and on every `WM_SIZE` (a region is frozen at the rect it
/// was built from, so it must be rebuilt after the window changes size).
/// 设置时调用，`WM_SIZE` 时也调用（区域按建区时的矩形凝固，尺寸变了必须重建）。
fn apply_corner_region(hwnd: HWND, radius: u32) {
    // SAFETY: hwnd 有效；SetWindowRgn 成功后区域句柄归系统所有（不可再删）。
    unsafe {
        if radius == 0 {
            // 清裁剪区 = 恢复整窗矩形
            gdi::SetWindowRgn(hwnd, ptr::null_mut(), 1);
            return;
        }
        let mut rc: RECT = mem::zeroed();
        wm::GetWindowRect(hwnd, &mut rc);
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w <= 0 || h <= 0 {
            return;
        }
        // 圆角直径：夹到短边以内，避免 d 超过矩形导致区域无效
        let d = (radius.min((w.min(h) / 2) as u32) as i32) * 2;
        // 宽高 +1：右/下边界含在区域内，避免最后一列像素被裁掉
        let rgn = gdi::CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
        if !rgn.is_null() {
            gdi::SetWindowRgn(hwnd, rgn, 1);
        }
    }
}

fn cache_size(state: &mut WndState, wparam: WPARAM, lparam: LPARAM) {
    let width = (lparam & 0xFFFF) as u16 as u32;
    let height = ((lparam >> 16) & 0xFFFF) as u16 as u32;
    if wparam as u32 != wm::SIZE_MINIMIZED {
        state.size = (width, height);
    }
}
