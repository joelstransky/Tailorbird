use tao::window::Icon;

#[cfg(target_os = "windows")]
use std::sync::{Arc, Mutex};
#[cfg(target_os = "windows")]
use tao::event_loop::EventLoopProxy;

#[cfg(target_os = "windows")]
use crate::ipc::AppEvent;

// Embedded icon bytes for window title bar and taskbar
const ICON_RGBA: &[u8] = include_bytes!("assets/icon_32.rgba");

pub fn load_window_icon() -> Option<Icon> {
    Icon::from_rgba(ICON_RGBA.to_vec(), 32, 32).ok()
}

#[cfg(target_os = "macos")]
pub fn setup_macos_menu() {
    use muda::{Menu, PredefinedMenuItem, Submenu};
    let app_menu = Submenu::new("Tailorbird", true);
    let _ = app_menu.append(&PredefinedMenuItem::about(None, None));
    let _ = app_menu.append(&PredefinedMenuItem::separator());
    let _ = app_menu.append(&PredefinedMenuItem::hide(None));
    let _ = app_menu.append(&PredefinedMenuItem::hide_others(None));
    let _ = app_menu.append(&PredefinedMenuItem::show_all(None));
    let _ = app_menu.append(&PredefinedMenuItem::separator());
    let _ = app_menu.append(&PredefinedMenuItem::quit(None));

    let edit_menu = Submenu::new("Edit", true);
    let _ = edit_menu.append(&PredefinedMenuItem::undo(None));
    let _ = edit_menu.append(&PredefinedMenuItem::redo(None));
    let _ = edit_menu.append(&PredefinedMenuItem::separator());
    let _ = edit_menu.append(&PredefinedMenuItem::cut(None));
    let _ = edit_menu.append(&PredefinedMenuItem::copy(None));
    let _ = edit_menu.append(&PredefinedMenuItem::paste(None));
    let _ = edit_menu.append(&PredefinedMenuItem::select_all(None));

    let window_menu = Submenu::new("Window", true);
    let _ = window_menu.append(&PredefinedMenuItem::minimize(None));
    let _ = window_menu.append(&PredefinedMenuItem::close_window(None));

    let menu = Menu::new();
    let _ = menu.append(&app_menu);
    let _ = menu.append(&edit_menu);
    let _ = menu.append(&window_menu);
    menu.init_for_nsapp();
    Box::leak(Box::new(menu));
}

#[cfg(target_os = "windows")]
pub fn apply_windows_dark_titlebar(hwnd_raw: isize) {
    // Enforce Windows 10/11 immersive dark mode on window frame & title bar immediately
    // 20 = DWMWA_USE_IMMERSIVE_DARK_MODE, 35 = DWMWA_CAPTION_COLOR
    type DwmSetWindowAttrFn =
        unsafe extern "system" fn(isize, u32, *const std::ffi::c_void, u32) -> i32;

    unsafe {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
        let h_dwm = LoadLibraryA(c"dwmapi.dll".as_ptr() as *const u8);
        if !h_dwm.is_null() {
            let proc = GetProcAddress(h_dwm, c"DwmSetWindowAttribute".as_ptr() as *const u8);
            if let Some(func_ptr) = proc {
                let func: DwmSetWindowAttrFn = std::mem::transmute(func_ptr);
                let dark_mode: i32 = 1;
                let _ = func(
                    hwnd_raw,
                    20, // DWMWA_USE_IMMERSIVE_DARK_MODE
                    &dark_mode as *const _ as *const std::ffi::c_void,
                    std::mem::size_of::<i32>() as u32,
                );
                // Dark background caption color 0x00130D0B (COLORREF for #0B0D13)
                let caption_color: u32 = 0x00130D0B;
                let _ = func(
                    hwnd_raw,
                    35, // DWMWA_CAPTION_COLOR
                    &caption_color as *const _ as *const std::ffi::c_void,
                    std::mem::size_of::<u32>() as u32,
                );
            }
            FreeLibrary(h_dwm);
        }
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy)]
pub struct ResizeMetrics {
    pub left_width: f64,
    pub win_width: f64,
    pub scale_factor: f64,
}

#[cfg(target_os = "windows")]
pub fn spawn_windows_split_resize(
    hwnd_isize: isize,
    metrics: Arc<Mutex<ResizeMetrics>>,
    proxy: EventLoopProxy<AppEvent>,
) {
    std::thread::spawn(move || {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let start_lw = metrics
            .lock()
            .map(|m| m.left_width)
            .unwrap_or(420.0);
        let mut start_pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut start_pt);
            ScreenToClient(hwnd_isize as _, &mut start_pt);
        }

        let mut last_w = start_lw;

        while (unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } as u16 & 0x8000) != 0 {
            let mut pt = POINT { x: 0, y: 0 };
            unsafe {
                GetCursorPos(&mut pt);
                ScreenToClient(hwnd_isize as _, &mut pt);
            }

            let (win_width, scale_factor) = metrics
                .lock()
                .map(|m| (m.win_width, m.scale_factor.max(0.1)))
                .unwrap_or((1280.0, 1.0));
            let delta_physical = pt.x - start_pt.x;
            let delta_logical = (delta_physical as f64) / scale_factor;

            let min_w = 220.0;
            let max_w = (win_width - 250.0).max(min_w);
            let new_w = (start_lw + delta_logical).clamp(min_w, max_w);
            last_w = new_w;

            let _ = proxy.send_event(AppEvent::SetLeftWidth { width: new_w });
            std::thread::sleep(std::time::Duration::from_millis(16));
        }

        let final_w = metrics
            .lock()
            .map(|m| m.left_width)
            .unwrap_or(last_w);
        if let Err(e) = crate::prospect::update_stored_data(|data| {
            data.split_width = Some(final_w);
        }) {
            eprintln!("[Tailorbird Host] Error persisting split width: {}", e);
        }
    });
}
