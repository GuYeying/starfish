//! pygame.mouse 对应物（契约 ADR-7：状态表随事件翻译维护）
//!
//! 坐标 = 逻辑中心系（原点屏幕中心、y 向上——坐标系正交化定约）；
//! 按键三元组对齐 pygame 惯例
//! （左/中/右）。可见态走窗口层 `set_cursor_visible`；warp（set_pos）
//! 垫底——仅更新状态表（starfish-window v1 无光标扭曲，无合成事件）。

use std::cell::Cell;

use starfish_we::MouseButton;

thread_local! {
    static POS: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    static BUTTONS: Cell<(bool, bool, bool)> = const { Cell::new((false, false, false)) };
    /// get_rel 的相对位移基准（上次调用时的位置）
    static LAST_READ: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    /// 光标可见态（set_visible 维护；窗口实际态可能被系统改写）
    static VISIBLE: Cell<bool> = const { Cell::new(true) };
    /// 相对模式下的原始增量累加（逻辑单位、y 向上；**不取整**——余量
    /// 留在这里，慢速移动才不会被截成 0）
    static REL: Cell<(f64, f64)> = const { Cell::new((0.0, 0.0)) };
    /// 是否处于相对模式（set_relative 维护；窗口层无廉价查询）
    static RELATIVE: Cell<bool> = const { Cell::new(false) };
}



pub const BUTTON_LEFT: MouseButton = MouseButton::Left;
pub const BUTTON_MIDDLE: MouseButton = MouseButton::Middle;
pub const BUTTON_RIGHT: MouseButton = MouseButton::Right;
pub const BUTTON_BACK: MouseButton = MouseButton::Back;
pub const BUTTON_FORWARD: MouseButton = MouseButton::Forward;


/// 更新状态表位置（事件翻译喂 + `pygame.mouse.set_pos` 垫底共用——
/// starfish-window v1 无光标扭曲，仅状态表生效）
pub fn set_pos(x: i32, y: i32) {
    POS.with(|p| p.set((x, y)));
}

/// button：1=左 2=中 3=右（pygame 惯例；4/5 忽略不占三元组）
pub(crate) fn press(button: u8) {
    set_button(button, true);
}

pub(crate) fn release(button: u8) {
    set_button(button, false);
}

fn set_button(button: u8, down: bool) {
    BUTTONS.with(|b| {
        let cur = b.get();
        b.set(match button {
            1 => (down, cur.1, cur.2),
            2 => (cur.0, down, cur.2),
            3 => (cur.0, cur.1, down),
            _ => cur,
        });
    });
}

/// 鼠标位置（客户区物理像素）
pub fn get_pos() -> (i32, i32) {
    POS.with(|p| p.get())
}

/// 相对位移（自上次 get_rel 调用起；pygame 语义——连续调用逐段累加）
///
/// 两种模式：**绝对模式** = 位置差分（光标撞到窗口边界就归零）；
/// **相对模式** = 硬件增量累加（`add_rel` 由事件翻译填充，**永不因
/// 边界归零**——FPS 用这个）。取整的余量留在累加器里，慢速移动不会
/// 被截成 0。
pub fn get_rel() -> (i32, i32) {
    if is_relative() {
        return REL.with(|r| {
            let (ax, ay) = r.get();
            let (ix, iy) = (ax as i32, ay as i32);
            r.set((ax - ix as f64, ay - iy as f64));
            (ix, iy)
        });
    }
    let cur = get_pos();
    LAST_READ.with(|last| {
        let d = (cur.0 - last.get().0, cur.1 - last.get().1);
        last.set(cur);
        d
    })
}

/// 相对鼠标模式开关（raw input）：开启后光标被限制 / 隐藏，指针设备改
/// 报**硬件增量**——`get_rel()` 从"位置差分"切成"增量累加"，转向不再
/// 受窗口边界支配。FPS 转向原语。
///
/// 各端机制：Windows `RAWMOUSE`（WM_INPUT）/ macOS
/// `CGGetLastMouseDelta` / Wayland `zwp_relative_pointer_v1` / Web
/// Pointer Lock。移动端 no-op。
///
/// 返回底层是否**真的**进入了相对模式：合成器 / 浏览器拒绝锁定时是
/// `false`，此时 `is_relative()` 也为 `false`，`get_rel()` 仍是位置差分
/// ——调用方不该据此假装模式已开。
pub fn set_relative(enable: bool) -> bool {
    REL.with(|r| r.set((0.0, 0.0)));
    // 绝对模式的差分基准同步到当前位置——切回绝对模式时不甩假位移
    let pos = get_pos();
    LAST_READ.with(|l| l.set(pos));
    let ok = super::display::with_window(|w| w.set_mouse_relative(enable)).unwrap_or(false);
    RELATIVE.with(|r| r.set(ok));
    ok
}

/// 相对模式态——**底层实际状态**（不是调用意图：请求被平台拒绝时为
/// `false`）
pub fn is_relative() -> bool {
    RELATIVE.with(|r| r.get())
}

/// 累积一帧内的原始增量（逻辑单位、y 向上）——事件翻译专用
pub(crate) fn add_rel(dx: f64, dy: f64) {
    REL.with(|r| {
        let (x, y) = r.get();
        r.set((x + dx, y + dy));
    });
}

/// 三键状态（左/中/右，pygame 惯例）
pub fn get_pressed() -> (bool, bool, bool) {
    BUTTONS.with(|b| b.get())
}

/// 光标可见态（窗口层 set_cursor_visible；移动端无光标 = 无操作语义）
pub fn set_visible(visible: bool) {
    VISIBLE.with(|s| s.set(visible));
    let _ = super::display::with_window(|w| w.set_cursor_visible(visible));
}

/// 光标可见态查询（set_visible 维护的本地态）
pub fn get_visible() -> bool {
    VISIBLE.with(|s| s.get())
}

/// 鼠标抓取（限定客户区逃不出——FPS 沉浸式定约 2026-11-20；Windows =
/// ClipCursor，macOS = CG 关联开关；web = no-op 降级[Pointer Lock 挂账]，
/// 移动端 = no-op 无鼠标语义）
pub fn set_grab(grabbed: bool) {
    let _ = super::display::with_window(|w| w.set_mouse_grabbed(grabbed));
}

/// 鼠标抓取态（窗口层真值；web/移动恒 false）
pub fn get_grab() -> bool {
    super::display::with_window(|w| w.is_mouse_grabbed()).unwrap_or(false)
}

/// 窗口鼠标聚焦态（简化：与键盘聚焦同源——FocusGained/Lost 事件）
pub fn get_focused() -> bool {
    super::key::get_focused()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos_and_buttons_roundtrip() {
        set_pos(5, 6);
        assert_eq!(get_pos(), (5, 6));
        press(1);
        press(3);
        assert_eq!(get_pressed(), (true, false, true));
        release(1);
        release(3);
        assert_eq!(get_pressed(), (false, false, false));
        // 4/5（后/前键）不进三元组，不 panic
        press(4);
        release(5);
    }
}
