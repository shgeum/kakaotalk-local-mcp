use std::time::Duration;

/// A native window handle. Zero means "no window".
pub type Window = isize;

/// One clipboard format and its bytes.
pub type ClipboardItem = (u32, Vec<u8>);

/// The Windows calls the KakaoTalk adapter is allowed to make.
///
/// Keeping them behind a trait lets the adapter's safety rules be tested
/// against a simulated desktop on any platform. Queries about a window that has
/// disappeared return an empty value instead of failing.
pub trait Desktop: Send {
    fn find_window(&self, class_name: &str, title: &str) -> Window;
    fn top_level_windows(&self) -> Vec<Window>;
    /// All descendants, not only direct children.
    fn descendants(&self, parent: Window) -> Vec<Window>;

    fn is_window(&self, window: Window) -> bool;
    fn is_visible(&self, window: Window) -> bool;
    fn is_minimized(&self, window: Window) -> bool;
    fn is_child(&self, parent: Window, window: Window) -> bool;
    fn class_name(&self, window: Window) -> String;
    fn title(&self, window: Window) -> String;
    fn control_id(&self, window: Window) -> i32;
    fn parent(&self, window: Window) -> Window;
    /// Client width and height.
    fn client_size(&self, window: Window) -> (i32, i32);
    /// Center in screen coordinates.
    fn screen_center(&self, window: Window) -> (i32, i32);

    fn foreground(&self) -> Window;
    fn set_foreground(&self, window: Window);
    fn focus(&self) -> Window;
    fn set_focus(&self, window: Window);
    fn show(&self, window: Window, command: i32);
    /// Join or leave the input queue of the thread that owns `window`.
    /// Returns false when nothing changed, such as for this thread's own window.
    fn attach_input(&self, window: Window, attach: bool) -> bool;

    fn send_message(&self, window: Window, message: u32, wparam: usize, lparam: isize) -> isize;
    fn send_text_message(&self, window: Window, text: &str) -> isize;
    fn post_message(&self, window: Window, message: u32, wparam: usize, lparam: isize) -> bool;
    fn key_event(&self, virtual_key: u8, up: bool);

    fn open_clipboard(&self) -> bool;
    fn close_clipboard(&self);
    /// In the owner's order of preference. Requires an open clipboard, like
    /// `clipboard_text`, `clipboard_data` and `replace_clipboard`.
    fn clipboard_formats(&self) -> Vec<u32>;
    /// The registered name, or nothing for a format built into Windows.
    fn format_name(&self, format: u32) -> String;
    fn clipboard_text(&self) -> Option<String>;
    /// The bytes stored for `format`. Only valid for formats that hold a plain
    /// memory block, which excludes images and other handles.
    fn clipboard_data(&self, format: u32) -> Option<Vec<u8>>;
    /// Empty the clipboard, then store `contents` in order.
    fn replace_clipboard(&self, contents: &[ClipboardItem]) -> bool;
    /// Changes whenever any program changes the clipboard.
    fn clipboard_sequence(&self) -> u32;

    /// Monotonic time.
    fn now(&self) -> Duration;
    fn sleep(&self, duration: Duration);
}
