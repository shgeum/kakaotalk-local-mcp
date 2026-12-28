//! Fail-closed Win32 adapter.
//!
//! Window discovery and clipboard-based transcript access were inspired by
//! https://github.com/kronenz/kakaotalk-mcp. This module is an original,
//! narrower implementation; see THIRD_PARTY_NOTICES.md for the reviewed revision.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::KakaoAdapter;
use super::desktop::{ClipboardItem, Desktop, Window};
use crate::errors::{Error, Result};
use crate::text::strip;

pub const KAKAO_WINDOW_CLASS: &str = "EVA_Window_Dblclk";
pub const KAKAO_MAIN_TITLE: &str = "카카오톡";
pub const CHAT_LIST_CLASS: &str = "EVA_VH_ListControl_Dblclk";
pub const PANEL_CLASS: &str = "EVA_Window";
const SEARCH_EDIT_CLASS: &str = "Edit";
const MAIN_SEARCH_EDIT_CONTROL_ID: i32 = 100;
const MAIN_CHAT_LIST_CONTROL_ID: i32 = 1003;
const MAIN_CHAT_PANEL_CONTROL_ID: i32 = 1150;
const ROW_HEIGHT: usize = 72;
const FIRST_ROW_CENTER: i32 = 36;
const DISCOVERY_MAX_PAGES: usize = 240;

const WM_GETTEXTLENGTH: u32 = 0x000E;
const WM_CLOSE: u32 = 0x0010;
const WM_COMMAND: u32 = 0x0111;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_MOUSEWHEEL: u32 = 0x020A;
const EN_CHANGE: i32 = 0x0300;
const MK_LBUTTON: usize = 1;
const WHEEL_DELTA: i32 = 120;
const SW_HIDE: i32 = 0;
const SW_SHOWNOACTIVATE: i32 = 4;
const SW_SHOW: i32 = 5;
const SW_SHOWMINNOACTIVE: i32 = 7;
const SW_RESTORE: i32 = 9;
const VK_TAB: u8 = 0x09;
const VK_CONTROL: u8 = 0x11;
const VK_END: u8 = 0x23;
/// CF_TEXT, CF_OEMTEXT, CF_UNICODETEXT and CF_LOCALE.
const SAFE_TEXT_FORMATS: [u32; 4] = [1, 7, 13, 16];
const CF_UNICODETEXT: u32 = 13;
/// Registered formats that accompany copied text as a plain memory block, so
/// their bytes can be saved and put back.
const RICH_TEXT_FORMATS: [&str; 14] = [
    "HTML Format",
    "Rich Text Format",
    "Rich Text Format Without Objects",
    "RTF As Text",
    "Chromium internal source URL",
    "Chromium internal source RFH token",
    "Chromium Web Custom MIME Data Format",
    "text/html",
    "text/_moz_htmlcontext",
    "text/_moz_htmlinfo",
    "text/x-moz-url-priv",
    "CanIncludeInClipboardHistory",
    "CanUploadToCloudClipboard",
    "ClipboardHistoryItemId",
];
/// Formats whose presence is the message; they often carry no data. The last
/// two are how password managers keep text out of clipboard histories.
const MARKER_FORMATS: [&str; 3] = [
    "WebKit Smart Paste Format",
    "Clipboard Viewer Ignore",
    "ExcludeClipboardContentFromMonitorProcessing",
];
/// OLE's own bookkeeping. It refers to the program that copied, so it is
/// meaningless once the clipboard has been emptied.
const OLE_FORMATS: [&str; 2] = ["DataObject", "Ole Private Data"];
const MAX_SAVED_CLIPBOARD: usize = 32 * 1024 * 1024;

const POLL: Duration = Duration::from_millis(10);
const CLIPBOARD_ATTEMPTS: usize = 10;
const CLIPBOARD_RETRY: Duration = Duration::from_millis(50);
/// KakaoTalk gives no signal when its search results are ready. Clicking early
/// could open, and mark as read, somebody else's room, so this wait is fixed.
const SEARCH_RESULTS_DELAY: Duration = Duration::from_millis(600);
const ROW_OPEN_TIMEOUT: Duration = Duration::from_millis(1200);
const COPY_TIMEOUT: Duration = Duration::from_millis(800);

/// Delays for UI steps whose completion cannot be observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// After the controls of a newly opened room exist.
    room_opened: Duration,
    after_focus: Duration,
    after_end: Duration,
    after_select_all: Duration,
}

impl Timing {
    /// The fixed delays of the Python edition.
    pub const CAREFUL: Self = Self {
        room_opened: Duration::from_millis(800),
        after_focus: Duration::from_millis(120),
        after_end: Duration::from_millis(120),
        after_select_all: Duration::from_millis(100),
    };
    /// Short settling times on top of the observable signals. A read that comes
    /// back empty is repeated with `CAREFUL`.
    pub const FAST: Self = Self {
        room_opened: Duration::from_millis(200),
        after_focus: Duration::from_millis(20),
        after_end: Duration::from_millis(40),
        after_select_all: Duration::from_millis(30),
    };
}

/// Connect to the real desktop. Only possible in Windows.
pub fn native_adapter(timing: Timing) -> Result<Win32KakaoAdapter> {
    #[cfg(windows)]
    return Ok(Win32KakaoAdapter::new(
        Box::new(super::win32_desktop::NativeDesktop::new()),
        timing,
    ));
    #[cfg(not(windows))]
    {
        let _ = timing;
        Err(Error::new(
            "windows_required",
            "The Win32 adapter must run in Windows",
        ))
    }
}

fn make_long(low: i32, high: i32) -> isize {
    (((high & 0xFFFF) << 16) | (low & 0xFFFF)) as isize
}

fn utf16_length(value: &str) -> isize {
    value.encode_utf16().count() as isize
}

fn row_positions(height: i32) -> Vec<i32> {
    (FIRST_ROW_CENTER..height).step_by(ROW_HEIGHT).collect()
}

struct OpenedRoom {
    window: Window,
    previous_foreground: Window,
}

/// Narrow Win32 adapter.
///
/// It never accesses KakaoTalk databases or touches network credentials. A
/// caller-supplied exact allowlisted title may be searched in the KakaoTalk main
/// window, and the resulting top-level title must match before any transcript is
/// read. It has no way to write into a room. Keys are only pressed while the intended window is in the foreground.
pub struct Win32KakaoAdapter {
    desktop: Box<dyn Desktop>,
    timing: Timing,
    /// The room this session opened, and therefore has to close.
    opened: Option<OpenedRoom>,
}

/// Windows treats format names as case-insensitive.
fn is_named(names: &[&str], name: &str) -> bool {
    names.iter().any(|known| known.eq_ignore_ascii_case(name))
}

fn complex_clipboard() -> Error {
    Error::new(
        "clipboard_complex",
        "Clipboard contains rich or non-text data and was left untouched",
    )
}

impl Win32KakaoAdapter {
    pub fn new(desktop: Box<dyn Desktop>, timing: Timing) -> Self {
        Self {
            desktop,
            timing,
            opened: None,
        }
    }

    /// Poll until `ready` or the timeout, and return the last answer.
    fn wait_until(&self, timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
        let deadline = self.desktop.now() + timeout;
        loop {
            if ready() {
                return true;
            }
            if self.desktop.now() >= deadline {
                return false;
            }
            self.desktop.sleep(POLL);
        }
    }

    fn main_window(&self) -> Result<Window> {
        match self
            .desktop
            .find_window(KAKAO_WINDOW_CLASS, KAKAO_MAIN_TITLE)
        {
            0 => Err(Error::new(
                "kakao_not_running",
                "KakaoTalk main window was not found",
            )),
            main => Ok(main),
        }
    }

    fn open_chat_windows(&self) -> Vec<(Window, String)> {
        self.desktop
            .top_level_windows()
            .into_iter()
            .filter(|&window| {
                self.desktop.is_visible(window)
                    && self.desktop.class_name(window) == KAKAO_WINDOW_CLASS
            })
            .map(|window| (window, self.desktop.title(window)))
            .filter(|(_, title)| !title.is_empty() && title != KAKAO_MAIN_TITLE)
            .collect()
    }

    /// Return one local title for setup without exposing a room-list API.
    pub fn single_open_room_title(&self) -> Result<String> {
        let mut windows = self.open_chat_windows();
        match (windows.pop(), windows.len()) {
            (Some((_, title)), 0) => Ok(title),
            (last, rest) => Err(Error::new(
                "single_room_required",
                "Exactly one KakaoTalk chat window must be open for safe local adoption",
            )
            .with_detail("open_chat_count", rest + usize::from(last.is_some()))),
        }
    }

    fn find_exact_room(&self, exact_title: &str) -> Result<Window> {
        let matches: Vec<Window> = self
            .open_chat_windows()
            .into_iter()
            .filter(|(_, title)| title == exact_title)
            .map(|(window, _)| window)
            .collect();
        match matches[..] {
            [room] => Ok(room),
            _ => Err(Error::new(
                if matches.is_empty() {
                    "room_not_open"
                } else {
                    "ambiguous_room"
                },
                "Exactly one already-open allowed room window is required",
            )),
        }
    }

    fn visible_descendants(
        &self,
        parent: Window,
        class_name: &str,
        control_id: i32,
    ) -> Vec<Window> {
        self.desktop
            .descendants(parent)
            .into_iter()
            .filter(|&window| {
                self.desktop.is_visible(window)
                    && self.desktop.class_name(window) == class_name
                    && self.desktop.control_id(window) == control_id
            })
            .collect()
    }

    fn chat_lists(&self, main: Window) -> Vec<Window> {
        self.visible_descendants(main, CHAT_LIST_CLASS, MAIN_CHAT_LIST_CONTROL_ID)
    }

    fn chat_panels(&self, main: Window) -> Vec<Window> {
        self.visible_descendants(main, PANEL_CLASS, MAIN_CHAT_PANEL_CONTROL_ID)
    }

    fn find_child(&self, parent: Window, class_name: &str) -> Result<Window> {
        self.desktop
            .descendants(parent)
            .into_iter()
            .find(|&window| self.desktop.class_name(window) == class_name)
            .ok_or_else(|| {
                Error::new(
                    "control_not_found",
                    "Required KakaoTalk control was not found",
                )
            })
    }

    fn has_focus_within(&self, window: Window) -> bool {
        let focused = self.desktop.focus();
        focused == window || (focused != 0 && self.desktop.is_child(window, focused))
    }

    fn focus_within(&self, window: Window, message: &str) -> Result<()> {
        if !self.has_focus_within(window) {
            self.desktop.set_focus(window);
            if !self.has_focus_within(window) {
                return Err(Error::new("room_search_focus_unavailable", message));
            }
        }
        Ok(())
    }

    /// Press keys together, but only into the window they are meant for.
    fn press(&self, foreground: Window, keys: &[u8]) -> Result<()> {
        if self.desktop.foreground() != foreground {
            return Err(Error::new(
                "focus_failed",
                "Another window came to the foreground; no key was pressed",
            ));
        }
        for &key in keys {
            self.desktop.key_event(key, false);
        }
        for &key in keys.iter().rev() {
            self.desktop.key_event(key, true);
        }
        Ok(())
    }

    /// Run `action` with this thread joined to the input queues that Windows
    /// requires for changing the foreground window and the focus.
    fn with_input_attached<T>(
        &self,
        window: Window,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let previous = self.desktop.foreground();
        let foreground = previous != 0 && self.desktop.attach_input(previous, true);
        let target = self.desktop.attach_input(window, true);
        let result = action();
        if target {
            self.desktop.attach_input(window, false);
        }
        if foreground {
            self.desktop.attach_input(previous, false);
        }
        result
    }

    fn restore_foreground(&self, previous: Window) {
        if previous != 0 && self.desktop.is_window(previous) {
            self.desktop.show(previous, SW_SHOW);
            self.desktop.set_foreground(previous);
        }
    }

    fn ensure_chat_search_edit(&self, main: Window) -> Result<Window> {
        let in_front = || self.desktop.foreground() == main;
        if !self.wait_until(Duration::from_millis(150), in_front) {
            return Err(Error::new(
                "room_search_foreground_unavailable",
                "KakaoTalk main window was not foreground for local room search",
            ));
        }
        let [room_list] = self.chat_lists(main)[..] else {
            return Err(Error::new(
                "room_search_focus_unavailable",
                "KakaoTalk visible list was not uniquely available for local room search",
            ));
        };
        self.focus_within(
            room_list,
            "KakaoTalk visible list could not be focused for local room search",
        )?;

        let mut panels = self.chat_panels(main);
        if panels.is_empty() {
            self.press(main, &[VK_CONTROL, VK_TAB])?;
            self.wait_until(Duration::from_millis(500), || {
                panels = self.chat_panels(main);
                !panels.is_empty()
            });
        }
        let [panel] = panels[..] else {
            return Err(Error::new(
                "room_chat_tab_unavailable",
                "KakaoTalk chat-list tab was not uniquely available",
            ));
        };

        let search_edits = || -> Vec<Window> {
            self.visible_descendants(main, SEARCH_EDIT_CLASS, MAIN_SEARCH_EDIT_CONTROL_ID)
                .into_iter()
                .filter(|&edit| self.desktop.parent(edit) == panel)
                .collect()
        };
        let mut edits = search_edits();
        if edits.is_empty() {
            self.focus_within(
                panel,
                "KakaoTalk chat panel could not be focused for local room search",
            )?;
            for _ in 0..4 {
                self.press(main, &[VK_TAB])?;
                let found = self.wait_until(Duration::from_millis(150), || {
                    edits = search_edits();
                    !edits.is_empty()
                });
                if found {
                    break;
                }
            }
        }
        match edits[..] {
            [edit] => Ok(edit),
            _ => Err(Error::new(
                "room_search_unavailable",
                "KakaoTalk chat search edit was not uniquely available",
            )),
        }
    }

    /// Tell KakaoTalk that the search text changed.
    fn notify_change(&self, edit: Window) {
        let command = make_long(self.desktop.control_id(edit), EN_CHANGE) as usize;
        self.desktop
            .send_message(self.desktop.parent(edit), WM_COMMAND, command, edit);
    }

    /// Double-click one list row and return the windows that it opened.
    fn open_row(&self, list: Window, width: i32, y: i32) -> Vec<(Window, String)> {
        let before: Vec<Window> = self
            .open_chat_windows()
            .into_iter()
            .map(|(window, _)| window)
            .collect();
        let point = make_long((width / 2).max(1), y);
        for (message, buttons) in [
            (WM_LBUTTONDOWN, MK_LBUTTON),
            (WM_LBUTTONUP, 0),
            (WM_LBUTTONDBLCLK, MK_LBUTTON),
            (WM_LBUTTONUP, 0),
        ] {
            self.desktop.send_message(list, message, buttons, point);
        }
        let mut opened = Vec::new();
        self.wait_until(ROW_OPEN_TIMEOUT, || {
            opened = self.open_chat_windows();
            opened.retain(|(window, _)| !before.contains(window));
            !opened.is_empty()
        });
        opened
    }

    fn close_all(&self, windows: &[(Window, String)]) -> Result<()> {
        windows
            .iter()
            .try_for_each(|(window, title)| self.close_exact_room(*window, title))
    }

    /// Open one caller-approved exact title through KakaoTalk's visible UI.
    fn open_exact_room(&self, exact_title: &str) -> Result<OpenedRoom> {
        let main = self.main_window()?;
        let was_visible = self.desktop.is_visible(main);
        let was_minimized = self.desktop.is_minimized(main);
        let previous_foreground = self.desktop.foreground();

        let result = self.with_input_attached(main, || {
            if was_minimized {
                self.desktop.show(main, SW_RESTORE);
            } else if !was_visible {
                self.desktop.show(main, SW_SHOWNOACTIVATE);
            }
            if was_minimized || !was_visible {
                self.wait_until(Duration::from_millis(500), || {
                    !self.chat_lists(main).is_empty()
                });
            }
            self.desktop.show(main, SW_SHOW);
            self.desktop.set_foreground(main);

            let edit = self.ensure_chat_search_edit(main)?;
            let result = self.search_and_open(main, edit, exact_title);
            if self.desktop.is_window(edit) {
                self.desktop.send_text_message(edit, "");
                self.notify_change(edit);
            }
            result
        });

        if self.desktop.is_window(main) {
            if was_minimized {
                self.desktop.show(main, SW_SHOWMINNOACTIVE);
            } else if !was_visible {
                self.desktop.show(main, SW_HIDE);
            }
        }
        match result {
            Ok(window) => Ok(OpenedRoom {
                window,
                previous_foreground,
            }),
            Err(error) => {
                self.restore_foreground(previous_foreground);
                Err(error)
            }
        }
    }

    fn search_and_open(&self, main: Window, edit: Window, exact_title: &str) -> Result<Window> {
        self.desktop.send_text_message(edit, exact_title);
        let accepted = self.desktop.send_message(edit, WM_GETTEXTLENGTH, 0, 0);
        if accepted != utf16_length(exact_title) {
            return Err(Error::new(
                "room_search_unavailable",
                "KakaoTalk chat search could not enter an exact local title",
            ));
        }
        self.notify_change(edit);
        self.desktop.sleep(SEARCH_RESULTS_DELAY);

        let [results] = self.chat_lists(main)[..] else {
            return Err(Error::new(
                "room_search_unavailable",
                "KakaoTalk filtered chat result list was not uniquely available",
            ));
        };
        let (width, height) = self.desktop.client_size(results);
        let rows = row_positions(height);
        for &y in &rows {
            let opened = self.open_row(results, width, y);
            match &opened[..] {
                [] => {}
                [(window, title)] if title == exact_title => {
                    self.wait_until(Timing::CAREFUL.room_opened, || {
                        self.find_child(*window, CHAT_LIST_CLASS)
                            .is_ok_and(|list| self.desktop.is_visible(list))
                    });
                    self.desktop.sleep(self.timing.room_opened);
                    return Ok(*window);
                }
                [_] => {
                    self.close_all(&opened)?;
                    self.desktop.show(main, SW_SHOW);
                }
                _ => {
                    self.close_all(&opened)?;
                    return Err(Error::new(
                        "ambiguous_room",
                        "One filtered room row opened more than one window",
                    ));
                }
            }
        }
        Err(Error::new(
            "room_open_failed",
            "No visible filtered result matched the exact local room title",
        )
        .with_detail("checked_rows", rows.len()))
    }

    fn close_exact_room(&self, window: Window, exact_title: &str) -> Result<()> {
        if !self.desktop.is_window(window) {
            return Ok(());
        }
        if self.desktop.class_name(window) != KAKAO_WINDOW_CLASS
            || self.desktop.title(window) != exact_title
        {
            return Err(Error::new(
                "room_cleanup_mismatch",
                "Refused to close a window that no longer matched the auto-opened room",
            ));
        }
        self.desktop.post_message(window, WM_CLOSE, 0, 0);
        let closed = self.wait_until(Duration::from_secs(2), || {
            !self.desktop.is_window(window) || !self.desktop.is_visible(window)
        });
        if !closed {
            return Err(Error::new(
                "room_cleanup_failed",
                "The auto-opened KakaoTalk room did not close after the read session",
            ));
        }
        Ok(())
    }

    /// Bring a room to the front with the keyboard focus on one of its controls.
    fn activate_and_focus(&self, window: Window, control: Window) -> Result<()> {
        self.with_input_attached(window, || {
            self.desktop.show(window, SW_RESTORE);
            self.desktop.set_foreground(window);
            self.desktop.set_focus(control);
            let ready = self.wait_until(Duration::from_millis(150), || {
                self.desktop.focus() == control && self.desktop.foreground() == window
            });
            if !ready {
                return Err(Error::new(
                    "focus_failed",
                    "Could not focus the KakaoTalk control",
                ));
            }
            Ok(())
        })
    }

    /// Run `action` with the clipboard open, retrying while it is in use.
    fn with_clipboard<T>(
        &self,
        busy_message: &str,
        mut action: impl FnMut() -> Option<T>,
    ) -> Result<T> {
        for _ in 0..CLIPBOARD_ATTEMPTS {
            if self.desktop.open_clipboard() {
                let result = action();
                self.desktop.close_clipboard();
                if let Some(result) = result {
                    return Ok(result);
                }
            }
            self.desktop.sleep(CLIPBOARD_RETRY);
        }
        Err(Error::new("clipboard_busy", busy_message))
    }

    /// What to put back later. Empty when the clipboard was empty.
    fn snapshot_clipboard(&self) -> Result<Vec<ClipboardItem>> {
        self.with_clipboard(
            "Could not acquire the Windows clipboard for a safe snapshot",
            || self.saved_clipboard(),
        )?
    }

    /// `None` asks for another attempt: data that cannot be read must not be
    /// treated as absent, because it would be lost when the clipboard is restored.
    fn saved_clipboard(&self) -> Option<Result<Vec<ClipboardItem>>> {
        let formats = self.desktop.clipboard_formats();
        // Nothing is read, not even its size, until every format is known to be
        // safe to copy.
        let mut kept = Vec::new();
        let mut unsupported = Vec::new();
        for &format in &formats {
            if format == CF_UNICODETEXT {
                kept.push((format, false));
            } else if !SAFE_TEXT_FORMATS.contains(&format) {
                let name = self.desktop.format_name(format);
                if is_named(&MARKER_FORMATS, &name) {
                    kept.push((format, true));
                } else if is_named(&RICH_TEXT_FORMATS, &name) {
                    kept.push((format, false));
                } else if !is_named(&OLE_FORMATS, &name) {
                    unsupported.push(if name.is_empty() {
                        format!("#{format}")
                    } else {
                        name
                    });
                }
            }
        }
        if !unsupported.is_empty() {
            return Some(Err(complex_clipboard().with_detail("formats", unsupported)));
        }
        if formats.is_empty() {
            return Some(Ok(Vec::new()));
        }
        if !formats.contains(&CF_UNICODETEXT) {
            return Some(Err(Error::new(
                "clipboard_non_text",
                "Clipboard contains non-text data; copy or clear text before reading KakaoTalk",
            )));
        }

        let mut contents = Vec::new();
        let mut size = 0;
        for (format, is_marker) in kept {
            let data = match self.desktop.clipboard_data(format) {
                Some(data) => data,
                None if is_marker => Vec::new(),
                None => return None,
            };
            size += data.len();
            if size > MAX_SAVED_CLIPBOARD {
                return Some(Err(complex_clipboard()));
            }
            contents.push((format, data));
        }
        Some(Ok(contents))
    }

    fn set_clipboard(&self, contents: &[ClipboardItem]) -> Result<()> {
        self.with_clipboard("Could not acquire the Windows clipboard", || {
            self.desktop.replace_clipboard(contents).then_some(())
        })
    }

    /// Select everything in the focused transcript and return the copied text.
    fn copy_transcript(&self, room: Window, transcript: Window, timing: Timing) -> Result<String> {
        self.set_clipboard(&[])?;
        let emptied = self.desktop.clipboard_sequence();
        self.activate_and_focus(room, transcript)?;
        self.desktop.sleep(timing.after_focus);
        self.press(room, &[VK_END])?;
        self.desktop.sleep(timing.after_end);
        self.press(room, &[VK_CONTROL, b'A'])?;
        self.desktop.sleep(timing.after_select_all);
        self.press(room, &[VK_CONTROL, b'C'])?;

        let mut copied = String::new();
        self.wait_until(COPY_TIMEOUT, || {
            if self.desktop.clipboard_sequence() != emptied && self.desktop.open_clipboard() {
                copied = self.desktop.clipboard_text().unwrap_or_default();
                self.desktop.close_clipboard();
            }
            !copied.is_empty()
        });
        Ok(copied)
    }

    fn wheel(&self, list: Window, direction: i32) {
        let (x, y) = self.desktop.screen_center(list);
        let wparam = make_long(0, direction * WHEEL_DELTA) as usize;
        self.desktop
            .send_message(list, WM_MOUSEWHEEL, wparam, make_long(x, y));
        self.desktop.sleep(Duration::from_millis(50));
    }

    fn scroll_to_top(&self, list: Window) {
        for _ in 0..DISCOVERY_MAX_PAGES + 10 {
            self.wheel(list, 1);
        }
    }

    fn discover_row(&self, list: Window, width: i32, y: i32) -> Result<Option<String>> {
        let opened = self.open_row(list, width, y);
        self.close_all(&opened)?;
        if opened.len() > 1 {
            return Err(Error::new(
                "room_discovery_ambiguous",
                "One room-list row opened more than one KakaoTalk window",
            ));
        }
        Ok(opened.into_iter().next().map(|(_, title)| title))
    }

    fn discover_page(&self, list: Window, width: i32, rows: &[i32]) -> Result<BTreeSet<String>> {
        let mut titles = BTreeSet::new();
        for &y in rows {
            titles.extend(self.discover_row(list, width, y)?);
        }
        Ok(titles)
    }

    fn collect_titles(&self, list: Window) -> Result<BTreeSet<String>> {
        let (width, height) = self.desktop.client_size(list);
        let rows = row_positions(height);
        let [.., last_row] = rows[..] else {
            return Err(discovery_layout_changed());
        };
        if rows.len() < 2 {
            return Err(discovery_layout_changed());
        }
        self.scroll_to_top(list);
        let mut titles = self.discover_page(list, width, &rows)?;
        if titles.is_empty() {
            return Err(Error::new(
                "room_discovery_empty",
                "No KakaoTalk room rows could be opened",
            ));
        }
        self.wheel(list, -1);
        let second_page = self.discover_page(list, width, &rows)?;
        let overlap = titles.intersection(&second_page).count();
        if !second_page.is_empty() && overlap < rows.len().saturating_sub(2).max(1) {
            return Err(Error::new(
                "room_discovery_gap",
                "KakaoTalk room-list scroll moved too far to prove complete discovery",
            ));
        }
        titles.extend(second_page);
        let mut stagnant_pages = 0;
        for _ in 2..DISCOVERY_MAX_PAGES {
            self.wheel(list, -1);
            match self.discover_row(list, width, last_row)? {
                Some(title) if titles.insert(title.clone()) => stagnant_pages = 0,
                _ => stagnant_pages += 1,
            }
            if stagnant_pages >= 5 {
                return Ok(titles);
            }
        }
        Err(Error::new(
            "room_discovery_incomplete",
            "KakaoTalk room discovery reached its bounded page limit",
        )
        .with_detail("max_pages", DISCOVERY_MAX_PAGES))
    }

    /// Discover all visible chat-list rooms without reading their messages.
    pub fn discover_room_titles(&self) -> Result<Vec<String>> {
        if !self.open_chat_windows().is_empty() {
            return Err(Error::new(
                "room_discovery_requires_closed_rooms",
                "Close all separate KakaoTalk room windows before discovery",
            ));
        }
        let main = self.main_window()?;
        let previous = self.desktop.foreground();
        let was_visible = self.desktop.is_visible(main);
        let was_minimized = self.desktop.is_minimized(main);
        if !was_visible || was_minimized {
            self.desktop.show(main, SW_SHOWNOACTIVATE);
            self.desktop.sleep(Duration::from_millis(200));
        }
        let result = match (&self.chat_panels(main)[..], &self.chat_lists(main)[..]) {
            ([_], &[list]) => {
                let titles = self.collect_titles(list);
                self.scroll_to_top(list);
                titles
            }
            _ => Err(Error::new(
                "room_discovery_unavailable",
                "KakaoTalk must be on its chat-list tab for room discovery",
            )),
        };
        if self.desktop.is_window(main) {
            if was_minimized {
                self.desktop.show(main, SW_SHOWMINNOACTIVE);
            } else if !was_visible {
                self.desktop.show(main, SW_HIDE);
            }
        }
        self.restore_foreground(previous);
        result.map(|titles| titles.into_iter().collect())
    }
}

fn discovery_layout_changed() -> Error {
    Error::new(
        "room_discovery_layout_changed",
        "KakaoTalk room-list geometry did not expose enough row positions",
    )
}

impl KakaoAdapter for Win32KakaoAdapter {
    fn health(&mut self) -> Result<Map<String, Value>> {
        Ok(Map::from_iter([
            ("running".to_owned(), json!(self.main_window().is_ok())),
            ("adapter".to_owned(), json!("win32")),
            (
                "open_chat_count".to_owned(),
                json!(self.open_chat_windows().len()),
            ),
        ]))
    }

    /// Open a missing allowed room. `end_room_session` closes only that window.
    fn begin_room_session(&mut self, exact_room_title: &str) -> Result<()> {
        self.opened = None;
        match self.find_exact_room(exact_room_title) {
            Ok(_) => Ok(()),
            Err(error) if error.code() == "room_not_open" => {
                self.opened = Some(self.open_exact_room(exact_room_title)?);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn enter_open_room(&mut self, exact_room_title: &str) -> Result<()> {
        self.opened = None;
        self.find_exact_room(exact_room_title).map(|_| ())
    }

    fn end_room_session(&mut self, exact_room_title: &str) -> Result<()> {
        let Some(opened) = self.opened.take() else {
            return Ok(());
        };
        let closed = self.close_exact_room(opened.window, exact_room_title);
        self.restore_foreground(opened.previous_foreground);
        closed
    }

    fn read_raw(&mut self, exact_room_title: &str) -> Result<String> {
        let room = self.find_exact_room(exact_room_title)?;
        let transcript = self.find_child(room, CHAT_LIST_CLASS)?;
        let previous_foreground = self.desktop.foreground();
        let previous_contents = self.snapshot_clipboard()?;

        let mut copied = self.copy_transcript(room, transcript, self.timing);
        if self.timing != Timing::CAREFUL
            && copied.as_ref().is_ok_and(|text| strip(text).is_empty())
        {
            copied = self.copy_transcript(room, transcript, Timing::CAREFUL);
        }
        let restored = self.set_clipboard(&previous_contents);
        self.restore_foreground(previous_foreground);
        restored?;

        let copied = copied?;
        if strip(&copied).is_empty() {
            return Err(Error::new(
                "empty_transcript",
                "KakaoTalk returned no readable transcript text",
            ));
        }
        Ok(copied)
    }
}

#[cfg(test)]
#[path = "win32_tests.rs"]
mod tests;
