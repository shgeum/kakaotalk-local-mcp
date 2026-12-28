//! The real Windows desktop.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardSequenceNumber, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, KEYEVENTF_KEYUP, SetFocus, keybd_event,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, FindWindowW, GetClassNameW, GetClientRect, GetDlgCtrlID,
    GetForegroundWindow, GetParent, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsChild, IsIconic, IsWindow, IsWindowVisible, PostMessageW, SendMessageW, SetForegroundWindow,
    ShowWindow, WM_SETTEXT,
};
use windows_sys::core::BOOL;

use super::desktop::{ClipboardItem, Desktop, Window};

const CF_UNICODETEXT: u32 = 13;

pub struct NativeDesktop {
    started: Instant,
}

impl NativeDesktop {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

fn handle(window: Window) -> HWND {
    window as HWND
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

unsafe extern "system" fn collect(window: HWND, windows: LPARAM) -> BOOL {
    // SAFETY: `windows` is the vector that the caller lends for the enumeration.
    unsafe { (*(windows as *mut Vec<Window>)).push(window as Window) };
    1
}

fn client_rect(window: Window) -> RECT {
    let mut rect = RECT::default();
    // SAFETY: `rect` is writable; an invalid window leaves it zeroed.
    unsafe { GetClientRect(handle(window), &mut rect) };
    rect
}

// SAFETY, for every block below: window handles may be stale, which these
// functions report as an error or zero. All pointers refer to live local buffers
// whose lengths are passed along.
/// Requires an open clipboard.
fn store_clipboard_data(format: u32, data: &[u8]) -> bool {
    // SAFETY: the block is large enough for the copy, and belongs to Windows
    // once SetClipboardData succeeds.
    unsafe {
        // Zeroed and never empty: Windows cannot lock a block of no bytes.
        let block = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, data.len().max(1));
        if block.is_null() {
            return false;
        }
        let target = GlobalLock(block) as *mut u8;
        if target.is_null() {
            GlobalFree(block);
            return false;
        }
        target.copy_from_nonoverlapping(data.as_ptr(), data.len());
        GlobalUnlock(block);
        if SetClipboardData(format, block as HANDLE).is_null() {
            GlobalFree(block);
            return false;
        }
        true
    }
}

impl Desktop for NativeDesktop {
    fn find_window(&self, class_name: &str, title: &str) -> Window {
        unsafe { FindWindowW(wide(class_name).as_ptr(), wide(title).as_ptr()) as Window }
    }

    fn top_level_windows(&self) -> Vec<Window> {
        let mut windows: Vec<Window> = Vec::new();
        unsafe { EnumWindows(Some(collect), &raw mut windows as LPARAM) };
        windows
    }

    fn descendants(&self, parent: Window) -> Vec<Window> {
        let mut windows: Vec<Window> = Vec::new();
        // A null parent would enumerate the whole desktop.
        if parent != 0 {
            unsafe { EnumChildWindows(handle(parent), Some(collect), &raw mut windows as LPARAM) };
        }
        windows
    }

    fn is_window(&self, window: Window) -> bool {
        unsafe { IsWindow(handle(window)) != 0 }
    }

    fn is_visible(&self, window: Window) -> bool {
        unsafe { IsWindowVisible(handle(window)) != 0 }
    }

    fn is_minimized(&self, window: Window) -> bool {
        unsafe { IsIconic(handle(window)) != 0 }
    }

    fn is_child(&self, parent: Window, window: Window) -> bool {
        unsafe { IsChild(handle(parent), handle(window)) != 0 }
    }

    fn class_name(&self, window: Window) -> String {
        // Class names are at most 256 characters long.
        let mut buffer = [0u16; 257];
        let length =
            unsafe { GetClassNameW(handle(window), buffer.as_mut_ptr(), buffer.len() as i32) };
        String::from_utf16_lossy(&buffer[..length.max(0) as usize])
    }

    fn title(&self, window: Window) -> String {
        let capacity = unsafe { GetWindowTextLengthW(handle(window)) }.max(0) as usize + 1;
        let mut buffer = vec![0u16; capacity];
        let length =
            unsafe { GetWindowTextW(handle(window), buffer.as_mut_ptr(), capacity as i32) };
        String::from_utf16_lossy(&buffer[..length.max(0) as usize])
    }

    fn control_id(&self, window: Window) -> i32 {
        unsafe { GetDlgCtrlID(handle(window)) }
    }

    fn parent(&self, window: Window) -> Window {
        unsafe { GetParent(handle(window)) as Window }
    }

    fn client_size(&self, window: Window) -> (i32, i32) {
        let rect = client_rect(window);
        (rect.right, rect.bottom)
    }

    fn screen_center(&self, window: Window) -> (i32, i32) {
        let rect = client_rect(window);
        let mut point = POINT {
            x: rect.right / 2,
            y: rect.bottom / 2,
        };
        unsafe { ClientToScreen(handle(window), &mut point) };
        (point.x, point.y)
    }

    fn foreground(&self) -> Window {
        unsafe { GetForegroundWindow() as Window }
    }

    fn set_foreground(&self, window: Window) {
        unsafe { SetForegroundWindow(handle(window)) };
    }

    fn focus(&self) -> Window {
        unsafe { GetFocus() as Window }
    }

    fn set_focus(&self, window: Window) {
        unsafe { SetFocus(handle(window)) };
    }

    fn show(&self, window: Window, command: i32) {
        unsafe { ShowWindow(handle(window), command) };
    }

    fn attach_input(&self, window: Window, attach: bool) -> bool {
        unsafe {
            let current = GetCurrentThreadId();
            let owner = GetWindowThreadProcessId(handle(window), std::ptr::null_mut());
            owner != 0 && owner != current && AttachThreadInput(current, owner, attach.into()) != 0
        }
    }

    fn send_message(&self, window: Window, message: u32, wparam: usize, lparam: isize) -> isize {
        unsafe { SendMessageW(handle(window), message, wparam, lparam) }
    }

    fn send_text_message(&self, window: Window, text: &str) -> isize {
        let text = wide(text);
        unsafe { SendMessageW(handle(window), WM_SETTEXT, 0, text.as_ptr() as LPARAM) }
    }

    fn post_message(&self, window: Window, message: u32, wparam: usize, lparam: isize) -> bool {
        // A null window would post to this thread instead.
        window != 0 && unsafe { PostMessageW(handle(window), message, wparam, lparam) != 0 }
    }

    fn key_event(&self, virtual_key: u8, up: bool) {
        unsafe { keybd_event(virtual_key, 0, if up { KEYEVENTF_KEYUP } else { 0 }, 0) };
    }

    fn open_clipboard(&self) -> bool {
        unsafe { OpenClipboard(std::ptr::null_mut()) != 0 }
    }

    fn close_clipboard(&self) {
        unsafe { CloseClipboard() };
    }

    fn clipboard_formats(&self) -> Vec<u32> {
        let mut formats = Vec::new();
        let mut current = 0;
        loop {
            current = unsafe { EnumClipboardFormats(current) };
            if current == 0 {
                return formats;
            }
            formats.push(current);
        }
    }

    fn format_name(&self, format: u32) -> String {
        let mut name = [0u16; 256];
        // SAFETY: the buffer is writable for the length that is passed.
        let length =
            unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
        String::from_utf16_lossy(&name[..length.max(0) as usize])
    }

    fn clipboard_text(&self) -> Option<String> {
        let units: Vec<u16> = self
            .clipboard_data(CF_UNICODETEXT)?
            .as_chunks()
            .0
            .iter()
            .map(|&pair| u16::from_ne_bytes(pair))
            .take_while(|&unit| unit != 0)
            .collect();
        Some(String::from_utf16_lossy(&units))
    }

    fn clipboard_data(&self, format: u32) -> Option<Vec<u8>> {
        // SAFETY: the clipboard is open, so the block stays valid until it is
        // unlocked, and reads stay inside the size that Windows reports.
        unsafe {
            let block = GetClipboardData(format);
            if block.is_null() {
                return None;
            }
            let data = GlobalLock(block) as *const u8;
            if data.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(data, GlobalSize(block)).to_vec();
            GlobalUnlock(block);
            Some(bytes)
        }
    }

    fn replace_clipboard(&self, contents: &[ClipboardItem]) -> bool {
        if unsafe { EmptyClipboard() } == 0 {
            return false;
        }
        contents
            .iter()
            .all(|(format, data)| store_clipboard_data(*format, data))
    }

    fn clipboard_sequence(&self) -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WM_GETTEXTLENGTH, WS_CHILD, WS_OVERLAPPED, WS_VISIBLE,
    };

    use super::*;

    fn create(class: &str, title: &str, style: u32, parent: Window, id: isize) -> Window {
        let window = unsafe {
            CreateWindowExW(
                0,
                wide(class).as_ptr(),
                wide(title).as_ptr(),
                style,
                0,
                0,
                300,
                200,
                handle(parent),
                id as *mut c_void,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!window.is_null());
        window as Window
    }

    #[test]
    fn windows_are_described_correctly() {
        let desktop = NativeDesktop::new();
        let title = "hermes 시험 🌴";
        let top = create("STATIC", title, WS_OVERLAPPED, 0, 0);
        let panel = create("STATIC", "", WS_CHILD | WS_VISIBLE, top, 1150);
        let edit = create("EDIT", "", WS_CHILD | WS_VISIBLE, panel, 100);

        assert_eq!(desktop.find_window("STATIC", title), top);
        assert!(desktop.top_level_windows().contains(&top));
        assert_eq!(desktop.descendants(top), [panel, edit]);
        assert!(desktop.descendants(0).is_empty());
        assert_eq!(desktop.title(top), title);
        assert_eq!(desktop.class_name(edit).to_lowercase(), "edit");
        assert_eq!(desktop.control_id(edit), 100);
        assert_eq!(desktop.parent(edit), panel);
        assert!(desktop.is_child(top, edit));
        assert!(!desktop.is_visible(top));
        assert_eq!(desktop.client_size(edit), (300, 200));

        desktop.send_text_message(edit, "방🌴");
        assert_eq!(desktop.send_message(edit, WM_GETTEXTLENGTH, 0, 0), 3);

        unsafe { DestroyWindow(handle(top)) };
        assert!(!desktop.is_window(top));
        assert_eq!(desktop.title(top), "");
        assert_eq!(desktop.class_name(top), "");
        assert!(!desktop.post_message(top, 0, 0, 0));
        assert!(!desktop.post_message(0, 0, 0, 0));
    }

    #[test]
    #[ignore = "replaces the Windows clipboard; run only on an isolated test desktop"]
    fn clipboard_text_round_trips() {
        let desktop = NativeDesktop::new();
        let open = || {
            for _ in 0..50 {
                if desktop.open_clipboard() {
                    return;
                }
                desktop.sleep(Duration::from_millis(20));
            }
            panic!("clipboard stayed busy");
        };
        let text: Vec<u8> = wide("줄 하나\r\n줄 🌴")
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect();
        let html = unsafe { RegisterClipboardFormatW(wide("HTML Format").as_ptr()) };
        let marker = unsafe { RegisterClipboardFormatW(wide("Clipboard Viewer Ignore").as_ptr()) };
        let contents = [
            (html, b"Version:0.9".to_vec()),
            (CF_UNICODETEXT, text),
            (marker, Vec::new()),
        ];

        let before = desktop.clipboard_sequence();
        open();
        assert!(desktop.replace_clipboard(&contents));
        desktop.close_clipboard();
        assert_ne!(desktop.clipboard_sequence(), before);
        open();
        assert_eq!(
            desktop.clipboard_formats()[..3],
            [html, CF_UNICODETEXT, marker]
        );
        assert_eq!(desktop.format_name(html), "HTML Format");
        assert_eq!(desktop.format_name(CF_UNICODETEXT), "");
        assert!(
            desktop
                .clipboard_data(html)
                .unwrap()
                .starts_with(b"Version:0.9")
        );
        assert_eq!(
            desktop.clipboard_text().as_deref(),
            Some("줄 하나\r\n줄 🌴")
        );
        assert!(desktop.replace_clipboard(&[]));
        assert!(desktop.clipboard_formats().is_empty());
        assert_eq!(desktop.clipboard_text(), None);
        desktop.close_clipboard();
    }
}
