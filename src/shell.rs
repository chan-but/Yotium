//! Windows 托盘、全局热键与窗口辅助。
//!
//! 只用 Win32 FFI，不引入额外 crate：一个隐藏窗口 + 独立线程跑消息循环，
//! 负责托盘图标、托盘菜单与全局热键，事件通过 crossbeam 通道送回 UI 线程。

#![allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms)]

use crossbeam_channel::{unbounded, Receiver, Sender};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::OnceLock;

pub type HWND = *mut std::ffi::c_void;
type HINSTANCE = *mut std::ffi::c_void;
type HICON = *mut std::ffi::c_void;
type HMENU = *mut std::ffi::c_void;
type HANDLE = *mut std::ffi::c_void;
type HBRUSH = *mut std::ffi::c_void;
type HCURSOR = *mut std::ffi::c_void;
type UINT = u32;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type BOOL = i32;
type DWORD = u32;
type HHOOK = *mut std::ffi::c_void;
type HOOKPROC = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;
type SUBCLASSPROC = unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM, usize, usize) -> LRESULT;

#[repr(C)]
#[derive(Clone, Copy)]
struct RECTW {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct GUITHREADINFO {
    cbSize: DWORD,
    flags: DWORD,
    hwndActive: HWND,
    hwndFocus: HWND,
    hwndCapture: HWND,
    hwndMenuOwner: HWND,
    hwndMoveSize: HWND,
    hwndCaret: HWND,
    rcCaret: RECTW,
}

#[repr(C)]
struct WNDCLASSW {
    style: UINT,
    lpfnWndProc: Option<unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM) -> LRESULT>,
    cbClsExtra: i32,
    cbWndExtra: i32,
    hInstance: HINSTANCE,
    hIcon: HICON,
    hCursor: HCURSOR,
    hbrBackground: HBRUSH,
    lpszMenuName: *const u16,
    lpszClassName: *const u16,
}

#[repr(C)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct NOTIFYICONDATAW {
    cbSize: DWORD,
    hWnd: HWND,
    uID: UINT,
    uFlags: UINT,
    uCallbackMessage: UINT,
    hIcon: HICON,
    szTip: [u16; 128],
    dwState: DWORD,
    dwStateMask: DWORD,
    szInfo: [u16; 256],
    uVersion: UINT,
    szInfoTitle: [u16; 64],
    dwInfoFlags: DWORD,
    guidItem: GUID,
    hBalloonIcon: HICON,
}

#[repr(C)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
struct MSG {
    hwnd: HWND,
    message: UINT,
    wParam: WPARAM,
    lParam: LPARAM,
    time: DWORD,
    pt: POINT,
    lPrivate: DWORD,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(c: *const WNDCLASSW) -> u16;
    fn CreateWindowExW(
        ex: DWORD,
        class: *const u16,
        name: *const u16,
        style: DWORD,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: HWND,
        menu: HMENU,
        inst: HINSTANCE,
        param: *mut std::ffi::c_void,
    ) -> HWND;
    fn DefWindowProcW(h: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT;
    fn GetMessageW(m: *mut MSG, h: HWND, min: UINT, max: UINT) -> BOOL;
    fn TranslateMessage(m: *const MSG) -> BOOL;
    fn DispatchMessageW(m: *const MSG) -> LRESULT;
    fn RegisterHotKey(h: HWND, id: i32, mods: UINT, vk: UINT) -> BOOL;
    fn CreatePopupMenu() -> HMENU;
    fn AppendMenuW(menu: HMENU, flags: UINT, id: usize, text: *const u16) -> BOOL;
    fn DestroyMenu(menu: HMENU) -> BOOL;
    fn TrackPopupMenu(menu: HMENU, flags: UINT, x: i32, y: i32, res: i32, h: HWND, r: *const POINT) -> BOOL;
    fn GetCursorPos(p: *mut POINT) -> BOOL;
    fn ScreenToClient(h: HWND, p: *mut POINT) -> BOOL;
    fn SetForegroundWindow(h: HWND) -> BOOL;
    fn BringWindowToTop(h: HWND) -> BOOL;
    fn GetForegroundWindow() -> HWND;
    fn GetCurrentThreadId() -> DWORD;
    fn AttachThreadInput(a: DWORD, b: DWORD, attach: BOOL) -> BOOL;
    fn PostMessageW(h: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> BOOL;
    fn LoadImageW(inst: HINSTANCE, name: *const u16, ty: UINT, cx: i32, cy: i32, flags: UINT) -> HANDLE;
    fn SetLayeredWindowAttributes(h: HWND, key: u32, alpha: u8, flags: DWORD) -> BOOL;
    fn GetWindowLongPtrW(h: HWND, idx: i32) -> isize;
    fn SetWindowLongPtrW(h: HWND, idx: i32, val: isize) -> isize;
    fn SetWindowPos(h: HWND, after: HWND, x: i32, y: i32, cx: i32, cy: i32, flags: UINT) -> BOOL;
    fn EnumWindows(cb: unsafe extern "system" fn(HWND, LPARAM) -> BOOL, l: LPARAM) -> BOOL;
    fn GetWindowThreadProcessId(h: HWND, pid: *mut DWORD) -> DWORD;
    fn IsWindowVisible(h: HWND) -> BOOL;
    fn GetWindowTextW(h: HWND, buf: *mut u16, max: i32) -> i32;
    fn IsWindow(h: HWND) -> BOOL;
    fn GetDpiForWindow(h: HWND) -> u32;
    fn GetDpiForSystem() -> u32;
    fn ReleaseCapture() -> BOOL;
    fn SendMessageW(h: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT;
    fn IsZoomed(h: HWND) -> BOOL;
    fn ShowWindow(h: HWND, cmd: i32) -> BOOL;
    fn GetActiveWindow() -> HWND;
    fn GetFocus() -> HWND;
    fn GetClassNameW(h: HWND, buf: *mut u16, max: i32) -> i32;
    fn WindowFromPoint(p: POINT) -> HWND;
    fn GetGUIThreadInfo(tid: DWORD, info: *mut GUITHREADINFO) -> BOOL;
    fn GetWindowRect(h: HWND, r: *mut RECTW) -> BOOL;
    fn GetClientRect(h: HWND, r: *mut RECTW) -> BOOL;
    fn SetWindowsHookExW(id: i32, proc: HOOKPROC, inst: HINSTANCE, tid: DWORD) -> HHOOK;
    fn CallNextHookEx(hook: HHOOK, code: i32, w: WPARAM, l: LPARAM) -> LRESULT;
    fn UnhookWindowsHookEx(hook: HHOOK) -> BOOL;
}

#[link(name = "comctl32")]
extern "system" {
    fn SetWindowSubclass(h: HWND, proc: SUBCLASSPROC, id: usize, data: usize) -> BOOL;
    fn DefSubclassProc(h: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(msg: DWORD, data: *const NOTIFYICONDATAW) -> BOOL;
    fn ILCreateFromPathW(path: *const u16) -> *mut std::ffi::c_void;
    fn ILFree(pidl: *mut std::ffi::c_void);
    fn SHOpenFolderAndSelectItems(
        pidl: *const std::ffi::c_void,
        cidl: u32,
        apidl: *const *const std::ffi::c_void,
        flags: u32,
    ) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut std::ffi::c_void, coinit: u32) -> i32;
    fn CoUninitialize();
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> HINSTANCE;
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmSetWindowAttribute(hwnd: HWND, attr: u32, val: *const std::ffi::c_void, size: u32) -> i32;
}

const WM_DESTROY: UINT = 0x0002;
const WM_COMMAND: UINT = 0x0111;
const WM_CONTEXTMENU: UINT = 0x007B;
const WM_LBUTTONUP: UINT = 0x0202;
const WM_RBUTTONUP: UINT = 0x0205;
const WM_HOTKEY: UINT = 0x0312;
const WM_NULL: UINT = 0x0000;
const WM_SETICON: UINT = 0x0080;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const TRAY_CB: UINT = 0x8001;

const NIM_ADD: DWORD = 0;
const NIF_MESSAGE: UINT = 0x1;
const NIF_ICON: UINT = 0x2;
const NIF_TIP: UINT = 0x4;

const IMAGE_ICON: UINT = 1;
const LR_LOADFROMFILE: UINT = 0x10;

const MOD_ALT: UINT = 0x0001;
const MOD_CONTROL: UINT = 0x0002;
const MOD_NOREPEAT: UINT = 0x4000;
const VK_SPACE: UINT = 0x20;
const VK_LEFT: UINT = 0x25;
const VK_RIGHT: UINT = 0x27;
const VK_Y: UINT = 0x59;

const MF_STRING: UINT = 0x0;
const MF_SEPARATOR: UINT = 0x800;
const TPM_RIGHTBUTTON: UINT = 0x2;
const TPM_RETURNCMD: UINT = 0x100;

const GWL_EXSTYLE: i32 = -20;
const GWL_STYLE: i32 = -16;
const WS_CAPTION: isize = 0x00C0_0000;
const WS_THICKFRAME: isize = 0x0004_0000;
const WS_SYSMENU: isize = 0x0008_0000;
const WS_MINIMIZEBOX: isize = 0x0002_0000;
const WS_MAXIMIZEBOX: isize = 0x0001_0000;
const WM_NCLBUTTONDOWN: UINT = 0x00A1;
const HTCAPTION: isize = 2;
const SW_MAXIMIZE: i32 = 3;
const SW_SHOW: i32 = 5;
const SW_MINIMIZE: i32 = 6;
const SW_RESTORE: i32 = 9;
const WS_EX_LAYERED: isize = 0x0008_0000;
const LWA_ALPHA: DWORD = 0x2;
const SWP_NOMOVE: UINT = 0x0002;
const SWP_NOSIZE: UINT = 0x0001;
const SWP_NOZORDER: UINT = 0x0004;
const SWP_FRAMECHANGED: UINT = 0x0020;

const HOTKEY_PLAY: i32 = 1;
const HOTKEY_PREV: i32 = 2;
const HOTKEY_NEXT: i32 = 3;
const HOTKEY_SHOW: i32 = 4;

const CMD_SHOW: usize = 101;
const CMD_TOGGLE: usize = 102;
const CMD_PREV: usize = 103;
const CMD_NEXT: usize = 104;
const CMD_SETTINGS: usize = 105;
const CMD_QUIT: usize = 106;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Toggle,
    Prev,
    Next,
    Show,
    Settings,
    Quit,
}

static TX: OnceLock<Sender<Event>> = OnceLock::new();
static TRAY_OK: AtomicBool = AtomicBool::new(false);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn send(ev: Event) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(ev);
    }
}

fn popup_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let items: [(usize, &str); 6] = [
            (CMD_SHOW, "显示主窗口"),
            (CMD_TOGGLE, "播放 / 暂停"),
            (CMD_PREV, "上一首"),
            (CMD_NEXT, "下一首"),
            (CMD_SETTINGS, "设置"),
            (CMD_QUIT, "退出"),
        ];
        for (i, (id, label)) in items.iter().enumerate() {
            if i == 5 {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            }
            let w = wide(label);
            AppendMenuW(menu, MF_STRING, *id, w.as_ptr());
        }
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match cmd as usize {
            CMD_SHOW => send(Event::Show),
            CMD_TOGGLE => send(Event::Toggle),
            CMD_PREV => send(Event::Prev),
            CMD_NEXT => send(Event::Next),
            CMD_SETTINGS => send(Event::Settings),
            CMD_QUIT => send(Event::Quit),
            _ => {}
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            match w as i32 {
                HOTKEY_PLAY => send(Event::Toggle),
                HOTKEY_PREV => send(Event::Prev),
                HOTKEY_NEXT => send(Event::Next),
                HOTKEY_SHOW => send(Event::Show),
                _ => {}
            }
            0
        }
        TRAY_CB => {
            let ev = (l as usize) & 0xFFFF;
            match ev as u32 {
                WM_LBUTTONUP => send(Event::Show),
                WM_RBUTTONUP | WM_CONTEXTMENU => popup_menu(h),
                _ => {}
            }
            0
        }
        WM_COMMAND => 0,
        WM_DESTROY => 0,
        _ => DefWindowProcW(h, msg, w, l),
    }
}

/// 启动托盘与全局热键线程。`icon` 是 ICO 文件路径（不存在则只注册热键）。
pub fn spawn(icon: Option<&Path>) -> Receiver<Event> {
    let (tx, rx) = unbounded::<Event>();
    let _ = TX.set(tx);
    let icon_path = icon.map(|p| wide(&p.to_string_lossy()));
    std::thread::Builder::new()
        .name("yotium-shell".into())
        .spawn(move || unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let class = wide("YotiumShellWindow");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                wide("Yotium").as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                crate::dlog("SHELL_FAIL create_window");
                return;
            }
            // 全局热键
            let mods = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
            let mut ok = 0;
            for (id, vk) in [
                (HOTKEY_PLAY, VK_SPACE),
                (HOTKEY_PREV, VK_LEFT),
                (HOTKEY_NEXT, VK_RIGHT),
                (HOTKEY_SHOW, VK_Y),
            ] {
                if RegisterHotKey(hwnd, id, mods, vk) != 0 {
                    ok += 1;
                }
            }
            crate::dlog(&format!("HOTKEY_READY n={ok}/4 combos=Ctrl+Alt+Space/Left/Right/Y"));

            // 托盘图标
            let hicon = match &icon_path {
                Some(p) => LoadImageW(
                    std::ptr::null_mut(),
                    p.as_ptr(),
                    IMAGE_ICON,
                    32,
                    32,
                    LR_LOADFROMFILE,
                ) as HICON,
                None => std::ptr::null_mut(),
            };
            if !hicon.is_null() {
                let mut data: NOTIFYICONDATAW = std::mem::zeroed();
                data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as DWORD;
                data.hWnd = hwnd;
                data.uID = 1;
                data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
                data.uCallbackMessage = TRAY_CB;
                data.hIcon = hicon;
                let tip = wide("Yotium");
                let n = tip.len().min(127);
                data.szTip[..n].copy_from_slice(&tip[..n]);
                let added = Shell_NotifyIconW(NIM_ADD, &data) != 0;
                TRAY_OK.store(added, Ordering::SeqCst);
                crate::dlog(if added { "TRAY_READY" } else { "TRAY_FAIL" });
            } else {
                crate::dlog("TRAY_FAIL icon");
            }

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok();
    rx
}

pub fn tray_ready() -> bool {
    TRAY_OK.load(Ordering::SeqCst)
}

static FOUND: AtomicIsize = AtomicIsize::new(0);
/// 找到一次就缓存，后台卫兵每 400ms 调用时不重复枚举窗口
static CACHED: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn find_main(h: HWND, _l: LPARAM) -> BOOL {
    let mut pid: DWORD = 0;
    GetWindowThreadProcessId(h, &mut pid);
    if pid == std::process::id() && IsWindowVisible(h) != 0 {
        let mut buf = [0u16; 64];
        let n = GetWindowTextW(h, buf.as_mut_ptr(), 64);
        if n > 0 {
            FOUND.store(h as isize, Ordering::SeqCst);
            return 0;
        }
    }
    1
}

/// 主窗口句柄（按当前进程 id + 可见且有标题的顶层窗口找）
pub fn main_hwnd() -> HWND {
    let cached = CACHED.load(Ordering::SeqCst);
    if cached != 0 {
        return cached as HWND;
    }
    FOUND.store(0, Ordering::SeqCst);
    unsafe {
        EnumWindows(find_main, 0);
    }
    let h = FOUND.load(Ordering::SeqCst);
    if h != 0 {
        CACHED.store(h, Ordering::SeqCst);
    }
    h as HWND
}

pub fn focus_main() {
    let h = main_hwnd();
    if !h.is_null() {
        unsafe {
            SetForegroundWindow(h);
        }
    }
}

/// 给主窗口装自定义图标（任务栏 / Alt-Tab / 窗口缩略图都取它），
/// 图标来自数据目录里的 tray.ico（与托盘、安装包同一个 logo）
pub fn set_window_icon(path: &std::path::Path) {
    let h = main_hwnd();
    if h.is_null() || !path.exists() {
        return;
    }
    let p = wide(&path.to_string_lossy());
    unsafe {
        let big = LoadImageW(
            std::ptr::null_mut(),
            p.as_ptr(),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | 0x0040, // LR_DEFAULTSIZE：按系统大图标尺寸取
        );
        let small = LoadImageW(
            std::ptr::null_mut(),
            p.as_ptr(),
            IMAGE_ICON,
            16,
            16,
            LR_LOADFROMFILE,
        );
        if !big.is_null() {
            SendMessageW(h, WM_SETICON, ICON_BIG as WPARAM, big as isize);
        }
        if !small.is_null() {
            SendMessageW(h, WM_SETICON, ICON_SMALL as WPARAM, small as isize);
        }
    }
}

/// 整窗不透明度（1.0 表示完全还原，不动窗口样式）
pub fn set_opacity(alpha: f32) {
    let h = main_hwnd();
    if h.is_null() {
        return;
    }
    let alpha = alpha.clamp(0.35, 1.0);
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_EXSTYLE);
        if alpha >= 0.999 {
            if style & WS_EX_LAYERED != 0 {
                SetWindowLongPtrW(h, GWL_EXSTYLE, style & !WS_EX_LAYERED);
                SetWindowPos(
                    h,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
                );
            }
        } else {
            SetWindowLongPtrW(h, GWL_EXSTYLE, style | WS_EX_LAYERED);
            SetLayeredWindowAttributes(h, 0, (alpha * 255.0) as u8, LWA_ALPHA);
        }
    }
}

pub fn window_alive() -> bool {
    let h = main_hwnd();
    !h.is_null() && unsafe { IsWindow(h) != 0 }
}

/// 系统外框跟随主题：浅色模式关掉深色框，并把 1px 边框换成浅色，
/// 否则 DWM 会按深色主题给窗口画一圈近黑边框（浅色主题下就是顶部那条黑边）。
pub fn set_window_frame(light: bool) {
    let h = main_hwnd();
    if h.is_null() {
        return;
    }
    let dark: i32 = if light { 0 } else { 1 };
    // DWMWA_BORDER_COLOR 是 COLORREF：0x00BBGGRR
    let border: u32 = if light { 0x00F7_F2F2 } else { 0x0017_1019 };
    unsafe {
        let p = &dark as *const i32 as *const std::ffi::c_void;
        // 20 = DWMWA_USE_IMMERSIVE_DARK_MODE（1903+），19 为旧版本
        if DwmSetWindowAttribute(h, 20, p, 4) != 0 {
            DwmSetWindowAttribute(h, 19, p, 4);
        }
        // 34 = DWMWA_BORDER_COLOR，让 1px 外框与当前主题同色
        DwmSetWindowAttribute(h, 34, &border as *const u32 as *const std::ffi::c_void, 4);
    }
}

/// 窗口当前是否最大化
pub fn is_maximized() -> bool {
    let h = main_hwnd();
    !h.is_null() && unsafe { IsZoomed(h) } != 0
}

/// 去掉系统标题栏与边框，只保留可缩放边缘（自绘顶栏接管）
pub fn make_borderless() {
    apply_borderless(false);
}

/// 只在系统样式被重新加回来时才修正，避免无谓的 FRAMECHANGED 闪烁
pub fn ensure_borderless() {
    apply_borderless(true);
}

fn apply_borderless(only_if_needed: bool) {
    let h = main_hwnd();
    if h.is_null() {
        return;
    }
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE) as isize;
        if only_if_needed && (style & (WS_CAPTION | WS_SYSMENU)) == 0 {
            return;
        }
        let keep = style & !(WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX);
        SetWindowLongPtrW(h, GWL_STYLE, keep | WS_THICKFRAME | WS_MAXIMIZEBOX | WS_MINIMIZEBOX);
        SetWindowPos(
            h,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    }
}

/// 后台卫兵：winit 在 set_size / set_maximized / 迷你进出等路径会按它记录的初始样式
/// 重设 GWL_STYLE，把 WS_CAPTION 连同系统按钮一起加回来。这里低频巡检，
/// 只在真的被加回来时再剥一次（不产生常驻动画，也不碰绘制）。
pub fn start_borderless_guard() {
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(400));
            let h = main_hwnd();
            if h.is_null() {
                continue;
            }
            unsafe {
                if IsWindowVisible(h) == 0 {
                    continue;
                }
            }
            ensure_borderless();
        }
    });
}

/// 系统最小化（与活动窗口按钮一致的真正最小化，不是切迷你窗）
pub fn minimize_main() {
    let h = main_hwnd();
    if h.is_null() {
        return;
    }
    unsafe {
        ShowWindow(h, SW_MINIMIZE);
    }
}

/// 光标当前落在客户区的坐标（物理像素）；拿不到时返回 None
pub fn cursor_client() -> Option<(i32, i32)> {
    let h = main_hwnd();
    if h.is_null() {
        return None;
    }
    unsafe {
        let mut p = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut p) == 0 {
            return None;
        }
        if ScreenToClient(h, &mut p) == 0 {
            return None;
        }
        Some((p.x, p.y))
    }
}

/// 启动后把主窗口提到前台（不参与首次点击命中逻辑，仅调整前后台关系）
pub fn activate_main() -> bool {
    let h = main_hwnd();
    if h.is_null() {
        return false;
    }
    unsafe {
        ShowWindow(h, SW_SHOW);
        BringWindowToTop(h);
        // 直接 SetForegroundWindow 常被前台锁拒绝，先挂到当前前台线程再抢
        let fg = GetForegroundWindow();
        let mut ok = SetForegroundWindow(h) != 0;
        if !ok && !fg.is_null() {
            let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
            let self_tid = GetCurrentThreadId();
            if fg_tid != 0 && fg_tid != self_tid {
                AttachThreadInput(self_tid, fg_tid, 1);
                ok = SetForegroundWindow(h) != 0;
                AttachThreadInput(self_tid, fg_tid, 0);
            }
        }
        ok
    }
}

/// 在资源管理器里选中该文件（而不是打开它的上级目录）。
///
/// 不能用 `explorer.exe /select,<path>`：路径带空格时 Rust 会给整个参数加引号，
/// explorer 的解析器会把 `/select,` 和路径拆开，最后退化成打开「文档」目录。
/// 这里走 Shell API：文件路径 → PIDL，再交给 SHOpenFolderAndSelectItems 选中。
pub fn reveal_in_explorer(path: &str) -> bool {
    unsafe {
        // S_OK=0、S_FALSE=1 都表示本次调用持有 COM；RPC_E_CHANGED_MODE(<0) 表示别人已用别的套间初始化过
        let hr_init = CoInitializeEx(std::ptr::null_mut(), 0x2 /* COINIT_APARTMENTTHREADED */);
        let w = wide(path);
        let pidl = ILCreateFromPathW(w.as_ptr());
        if pidl.is_null() {
            if hr_init >= 0 {
                CoUninitialize();
            }
            return false;
        }
        // cidl=0 + apidl=null：表示「选中 pidl 本身」，文件夹与文件都适用
        let hr = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
        ILFree(pidl);
        if hr_init >= 0 {
            CoUninitialize();
        }
        hr == 0
    }
}

/// 自绘顶栏 / 迷你窗拖动：交给系统的非客户区拖拽逻辑，行为与原生标题栏一致
pub fn drag_window() {
    let h = main_hwnd();
    if h.is_null() {
        return;
    }
    unsafe {
        ReleaseCapture();
        SendMessageW(h, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
        // 系统移动循环会吞掉这次拖拽的抬起消息，winit 仍以为左键按着，
        // 于是「拖完窗口后的第一次点击」会被当成旧按下的释放而丢弃。
        // 循环结束后补一条抬起（带当前光标位置），让输入状态归位。
        let mut p = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut p) != 0 && ScreenToClient(h, &mut p) != 0 {
            let lp = (((p.y as isize) & 0xFFFF) << 16) | ((p.x as isize) & 0xFFFF);
            PostMessageW(h, WM_LBUTTONUP, 0, lp);
        }
    }
}

/// 双击顶栏：最大化 / 还原
pub fn toggle_maximize() {
    let h = main_hwnd();
    if h.is_null() {
        return;
    }
    unsafe {
        if IsZoomed(h) != 0 {
            ShowWindow(h, SW_RESTORE);
        } else {
            ShowWindow(h, SW_MAXIMIZE);
        }
        // 最大化/还原会触发 winit 重设窗口样式，立刻补一次（卫兵 400ms 内也会兜底）
        ensure_borderless();
    }
}

/// 窗口所在显示器的 DPI 缩放（首帧前窗口还不可见，退回系统 DPI）
pub fn dpi_scale() -> f32 {
    let h = main_hwnd();
    let dpi = if h.is_null() {
        unsafe { GetDpiForSystem() }
    } else {
        unsafe { GetDpiForWindow(h) }
    };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

// ---------------- WDIAG：首次点击 / 激活诊断 ----------------
//
// 默认关闭。只有环境变量 YOTIUM_WDIAG=1 时才安装窗口子类化与鼠标低级钩子，
// 用于采集「第一次点击无效 / 双击整页放大」的现场证据；正常运行时零开销。

const WM_NCHITTEST: UINT = 0x0084;
const WM_MOUSEACTIVATE: UINT = 0x0021;
const WM_ACTIVATE: UINT = 0x0006;
const WM_LBUTTONDOWN: UINT = 0x0201;
const WM_LBUTTONDBLCLK: UINT = 0x0203;
const WM_NCLBUTTONDBLCLK: UINT = 0x00A3;
const WM_SYSCOMMAND: UINT = 0x0112;
const HTCLIENT: isize = 1;
const WH_MOUSE_LL: i32 = 14;

static WDIAG_ON: OnceLock<bool> = OnceLock::new();

pub fn wdiag_enabled() -> bool {
    *WDIAG_ON.get_or_init(|| {
        std::env::var("YOTIUM_WDIAG").map(|v| v == "1").unwrap_or(false)
            || std::env::args().any(|a| a == "--wdiag")
    })
}

fn wlog(msg: &str) {
    crate::dlog(&format!("[WDIAG] {msg}"));
}

fn win_tag(h: HWND) -> String {
    if h.is_null() {
        return "null".into();
    }
    unsafe {
        let mut cls = [0u16; 64];
        let cn = GetClassNameW(h, cls.as_mut_ptr(), 64);
        let mut ttl = [0u16; 96];
        let tn = GetWindowTextW(h, ttl.as_mut_ptr(), 96);
        let mut pid: DWORD = 0;
        GetWindowThreadProcessId(h, &mut pid);
        format!(
            "0x{:X} class=\"{}\" title=\"{}\" pid={}{}",
            h as usize,
            String::from_utf16_lossy(&cls[..cn.max(0) as usize]),
            String::from_utf16_lossy(&ttl[..tn.max(0) as usize]),
            pid,
            if pid == std::process::id() { "(self)" } else { "" }
        )
    }
}

fn style_text(h: HWND) -> String {
    unsafe {
        let st = GetWindowLongPtrW(h, GWL_STYLE);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let mut flags = Vec::new();
        let bit = |v: isize, n: &'static str, out: &mut Vec<&'static str>| {
            if v != 0 {
                out.push(n);
            }
        };
        bit(st & 0x00C0_0000, "WS_CAPTION", &mut flags);
        bit(st & 0x0008_0000, "WS_SYSMENU", &mut flags);
        bit(st & 0x0004_0000, "WS_THICKFRAME", &mut flags);
        bit(st & 0x0001_0000, "WS_MAXIMIZEBOX", &mut flags);
        bit(st & 0x0002_0000, "WS_MINIMIZEBOX", &mut flags);
        bit(st & 0x1000_0000, "WS_VISIBLE", &mut flags);
        bit(st & 0x0800_0000, "WS_BORDER", &mut flags);
        bit(st & 0x0100_0000, "WS_MAXIMIZE", &mut flags);
        bit(ex & 0x0008_0000, "WS_EX_LAYERED", &mut flags);
        bit(ex & 0x0800_0000, "WS_EX_NOACTIVATE", &mut flags);
        bit(ex & 0x0200_0000, "WS_EX_TOPMOST", &mut flags);
        bit(ex & 0x0000_0080, "WS_EX_TOOLWINDOW", &mut flags);
        format!("style=0x{st:08X} ex=0x{ex:08X} [{}]", flags.join("|"))
    }
}

/// 一次性现场快照：前台 / 活动 / 焦点 / 光标下的窗口 / 本窗口样式
fn snapshot(tag: &str) {
    let h = main_hwnd();
    unsafe {
        let fg = GetForegroundWindow();
        let act = GetActiveWindow();
        let focus = GetFocus();
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let under = WindowFromPoint(POINT { x: pt.x, y: pt.y });
        let mut gi: GUITHREADINFO = std::mem::zeroed();
        gi.cbSize = std::mem::size_of::<GUITHREADINFO>() as DWORD;
        let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
        GetGUIThreadInfo(fg_tid, &mut gi);
        let mut wr: RECTW = std::mem::zeroed();
        let mut cr: RECTW = std::mem::zeroed();
        GetWindowRect(h, &mut wr);
        GetClientRect(h, &mut cr);
        wlog(&format!(
            "{tag} cursor=({},{}) under={} fg={} active={} focus={} gui_active={} gui_focus={} zoomed={} rect=({},{}..{},{} ) client={}x{} {}",
            pt.x, pt.y,
            win_tag(under),
            win_tag(fg),
            win_tag(act),
            win_tag(focus),
            win_tag(gi.hwndActive),
            win_tag(gi.hwndFocus),
            IsZoomed(h),
            wr.left, wr.top, wr.right, wr.bottom,
            cr.right, cr.bottom,
            style_text(h)
        ));
    }
}

unsafe extern "system" fn wdiag_subclass(
    h: HWND,
    msg: UINT,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let ret = DefSubclassProc(h, msg, w, l);
    let x = (l as i32) & 0xFFFF;
    let y = ((l as i32) >> 16) & 0xFFFF;
    match msg {
        WM_NCHITTEST => {
            // 客户区命中不刷屏，只记录非 HTCLIENT（说明系统把界面当成了标题栏/边框）
            if ret as i32 != HTCLIENT as i32 {
                wlog(&format!("NCHITTEST screen=({x},{y}) ret={ret}({})", ht_name(ret)));
            }
        }
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
            wlog(&format!(
                "{} hit={} pt=({x},{y}) {}",
                if msg == WM_NCLBUTTONDOWN { "NCLBUTTONDOWN" } else { "NCLBUTTONDBLCLK" },
                ht_name(w as LRESULT),
                style_text(h)
            ));
            snapshot(if msg == WM_NCLBUTTONDOWN { "NCL_DOWN" } else { "NCL_DBLCLK" });
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            wlog(&format!(
                "{} client=({x},{y}) {}",
                if msg == WM_LBUTTONDOWN { "LBUTTONDOWN" } else { "LBUTTONDBLCLK" },
                style_text(h)
            ));
            snapshot(if msg == WM_LBUTTONDOWN { "L_DOWN" } else { "L_DBLCLK" });
        }
        WM_MOUSEACTIVATE => {
            wlog(&format!("MOUSEACTIVATE ret={ret}"));
        }
        WM_ACTIVATE => {
            wlog(&format!("ACTIVATE state={} (0=WA_INACTIVE)", w & 0xFFFF));
        }
        WM_SYSCOMMAND => {
            if w & 0xFFF0 == 0xF030 || w & 0xFFF0 == 0xF120 {
                wlog(&format!("SYSCOMMAND {} (maximize/restore)", w & 0xFFF0));
            }
        }
        _ => {}
    }
    ret
}

fn ht_name(v: LRESULT) -> &'static str {
    match v as i32 {
        0 => "HTNOWHERE",
        1 => "HTCLIENT",
        2 => "HTCAPTION",
        3 => "HTSYSMENU",
        10 => "HTLEFT",
        11 => "HTRIGHT",
        12 => "HTTOP",
        13 => "HTTOPLEFT",
        14 => "HTTOPRIGHT",
        15 => "HTBOTTOM",
        16 => "HTBOTTOMLEFT",
        17 => "HTBOTTOMRIGHT",
        -1 => "HTTRANSPARENT",
        _ => "?",
    }
}

/// 低级鼠标钩子：即使点击被别的窗口吞掉，也能看到落点、前台与命中窗口
unsafe extern "system" fn wdiag_mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 && w as u32 == WM_LBUTTONDOWN {
        snapshot("HOOK_L_DOWN");
    }
    CallNextHookEx(std::ptr::null_mut(), code, w, l)
}

/// 启动诊断（仅 YOTIUM_WDIAG=1）：窗口子类化 + 鼠标钩子 + 前 12 秒状态采样
pub fn start_wdiag() {
    if !wdiag_enabled() {
        return;
    }
    let h = main_hwnd();
    if h.is_null() {
        wlog("no hwnd");
        return;
    }
    unsafe {
        let ok = SetWindowSubclass(h, wdiag_subclass, 0x5744_4941, 0);
        wlog(&format!("subclass hwnd=0x{:X} ok={ok}", h as usize));
    }
    snapshot("T0");
    std::thread::spawn(|| unsafe {
        let hook = SetWindowsHookExW(WH_MOUSE_LL, wdiag_mouse_hook, std::ptr::null_mut(), 0);
        wlog(&format!("mouse hook 0x{:X}", hook as usize));
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        UnhookWindowsHookEx(hook);
    });
    std::thread::spawn(|| {
        for i in 1..=24 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            snapshot(&format!("T{i}x500ms"));
        }
    });
}
