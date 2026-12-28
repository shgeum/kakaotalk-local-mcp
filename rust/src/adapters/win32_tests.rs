//! Safety rules checked against a simulated KakaoTalk desktop.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::*;

const MAIN: Window = 1;
const MAIN_LIST: Window = 2;
const PANEL: Window = 3;
const SEARCH: Window = 4;
const OTHER_APP: Window = 9;
const TRANSCRIPT: &str = "[상대] [10:00] 안녕\n";

#[derive(Clone, Default)]
struct FakeWindow {
    class: &'static str,
    title: String,
    parent: Window,
    id: i32,
    visible: bool,
    text: String,
}

#[derive(Default)]
struct World {
    windows: BTreeMap<Window, FakeWindow>,
    /// Titles in the main window's chat list.
    rooms: Vec<&'static str>,
    transcripts: BTreeMap<String, String>,
    foreground: Window,
    focus: Window,
    foreground_locked: bool,
    main_minimized: bool,
    /// The panel appears after Ctrl+Tab, the search box after this many Tabs.
    tabs_to_search: usize,
    held: Vec<u8>,
    /// A key went down since the last completed combination.
    fresh: bool,
    selected: bool,
    /// Copies that come back empty before one works.
    failed_copies: usize,
    keys: Vec<(Window, Vec<u8>)>,
    clipboard: Vec<ClipboardItem>,
    format_names: BTreeMap<u32, &'static str>,
    /// Listed formats whose data cannot be read.
    unreadable: Vec<u32>,
    clipboard_reads: usize,
    stop_on_clear: Option<Arc<crate::watcher::Stop>>,
    sequence: u32,
    opened_titles: Vec<String>,
    scroll: usize,
    clock: Duration,
}

/// The fake clipboard keeps text as UTF-8.
fn plain(text: &str) -> Vec<ClipboardItem> {
    vec![(CF_UNICODETEXT, text.as_bytes().to_vec())]
}

impl World {
    fn add(&mut self, window: Window, class: &'static str, title: &str, parent: Window, id: i32) {
        self.windows.insert(
            window,
            FakeWindow {
                class,
                title: title.to_owned(),
                parent,
                id,
                visible: true,
                text: String::new(),
            },
        );
    }

    fn open_room(&mut self, title: &str) -> Window {
        let room = self.windows.keys().max().unwrap() + 10;
        self.add(room, KAKAO_WINDOW_CLASS, title, 0, 0);
        self.add(room + 1, CHAT_LIST_CLASS, "", room, 0);
        self.opened_titles.push(title.to_owned());
        self.foreground = room;
        room
    }

    fn listed(&self) -> Vec<&'static str> {
        let query = self.windows.get(&SEARCH).map_or("", |edit| &edit.text);
        let rooms = self.rooms.iter().filter(|title| title.contains(query));
        rooms.skip(self.scroll).copied().collect()
    }

    fn is_open(&self, title: &str) -> bool {
        self.windows.values().any(|window| window.title == title)
    }

    fn pressed(&mut self) {
        let keys = self.held.clone();
        self.keys.push((self.foreground, keys.clone()));
        let room = self
            .windows
            .get(&self.foreground)
            .map(|window| window.title.clone())
            .unwrap_or_default();
        match keys[..] {
            [VK_CONTROL, VK_TAB] => self.add(PANEL, PANEL_CLASS, "", MAIN, 1150),
            [VK_TAB] => {
                self.tabs_to_search -= 1;
                if self.tabs_to_search == 0 {
                    self.add(SEARCH, SEARCH_EDIT_CLASS, "", PANEL, 100);
                }
            }
            [VK_CONTROL, b'A'] => self.selected = true,
            [VK_CONTROL, b'C'] if self.selected => {
                self.selected = false;
                self.sequence += 1;
                if self.failed_copies > 0 {
                    self.failed_copies -= 1;
                } else if let Some(text) = self.transcripts.get(&room) {
                    self.clipboard = plain(text);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone)]
struct FakeDesktop(Arc<Mutex<World>>);

impl FakeDesktop {
    fn with<T>(&self, action: impl FnOnce(&mut World) -> T) -> T {
        action(&mut self.0.lock().unwrap())
    }

    fn window<T>(&self, window: Window, read: impl FnOnce(&FakeWindow) -> T) -> Option<T> {
        self.with(|world| world.windows.get(&window).map(read))
    }
}

impl Desktop for FakeDesktop {
    fn find_window(&self, class_name: &str, title: &str) -> Window {
        self.with(|world| {
            let mut windows = world.windows.iter();
            windows
                .find(|(_, window)| window.class == class_name && window.title == title)
                .map_or(0, |(&id, _)| id)
        })
    }
    fn top_level_windows(&self) -> Vec<Window> {
        self.with(|world| {
            let windows = world
                .windows
                .iter()
                .filter(|(_, window)| window.parent == 0);
            windows.map(|(&id, _)| id).collect()
        })
    }
    fn descendants(&self, parent: Window) -> Vec<Window> {
        let all: Vec<Window> = self.with(|world| world.windows.keys().copied().collect());
        all.into_iter()
            .filter(|&window| self.is_child(parent, window))
            .collect()
    }
    fn is_window(&self, window: Window) -> bool {
        self.window(window, |_| ()).is_some()
    }
    fn is_visible(&self, window: Window) -> bool {
        self.window(window, |window| window.visible)
            .unwrap_or(false)
    }
    fn is_minimized(&self, window: Window) -> bool {
        window == MAIN && self.with(|world| world.main_minimized)
    }
    fn is_child(&self, parent: Window, window: Window) -> bool {
        match self.parent(window) {
            0 => false,
            found => found == parent || self.is_child(parent, found),
        }
    }
    fn class_name(&self, window: Window) -> String {
        self.window(window, |window| window.class.to_owned())
            .unwrap_or_default()
    }
    fn title(&self, window: Window) -> String {
        self.window(window, |window| window.title.clone())
            .unwrap_or_default()
    }
    fn control_id(&self, window: Window) -> i32 {
        self.window(window, |window| window.id).unwrap_or(0)
    }
    fn parent(&self, window: Window) -> Window {
        self.window(window, |window| window.parent).unwrap_or(0)
    }
    fn client_size(&self, _window: Window) -> (i32, i32) {
        (300, 4 * ROW_HEIGHT as i32)
    }
    fn screen_center(&self, _window: Window) -> (i32, i32) {
        (-5, 100)
    }
    fn foreground(&self) -> Window {
        self.with(|world| world.foreground)
    }
    fn set_foreground(&self, window: Window) {
        self.with(|world| {
            if !world.foreground_locked {
                world.foreground = window;
            }
        });
    }
    fn focus(&self) -> Window {
        self.with(|world| world.focus)
    }
    fn set_focus(&self, window: Window) {
        self.with(|world| world.focus = window);
    }
    fn show(&self, window: Window, command: i32) {
        self.with(|world| {
            if window == MAIN {
                match command {
                    SW_RESTORE | SW_SHOWNOACTIVATE => world.main_minimized = false,
                    SW_SHOWMINNOACTIVE => world.main_minimized = true,
                    _ => {}
                }
            }
            if let Some(window) = world.windows.get_mut(&window) {
                window.visible = command != SW_HIDE;
            }
        });
    }
    fn attach_input(&self, _window: Window, _attach: bool) -> bool {
        true
    }
    fn send_message(&self, window: Window, message: u32, wparam: usize, lparam: isize) -> isize {
        self.with(|world| match message {
            WM_GETTEXTLENGTH => utf16_length(&world.windows[&window].text),
            WM_LBUTTONDBLCLK => {
                let row = (lparam >> 16) as usize / ROW_HEIGHT;
                if let Some(title) = world.listed().get(row) {
                    world.open_room(title);
                }
                0
            }
            WM_MOUSEWHEEL => {
                let down = ((wparam >> 16) as u16).cast_signed() < 0;
                world.scroll = if down {
                    (world.scroll + 1).min(world.rooms.len().saturating_sub(4))
                } else {
                    world.scroll.saturating_sub(1)
                };
                0
            }
            _ => 0,
        })
    }
    fn send_text_message(&self, window: Window, text: &str) -> isize {
        self.with(|world| world.windows.get_mut(&window).unwrap().text = text.to_owned());
        1
    }
    fn post_message(&self, window: Window, message: u32, _wparam: usize, _lparam: isize) -> bool {
        assert_eq!(message, WM_CLOSE);
        self.with(|world| {
            let windows = &mut world.windows;
            windows.retain(|&id, found| id != window && found.parent != window);
        });
        true
    }
    fn key_event(&self, virtual_key: u8, up: bool) {
        self.with(|world| {
            if up {
                // The whole combination is down when its first key is released.
                if std::mem::take(&mut world.fresh) {
                    world.pressed();
                }
                world.held.retain(|&key| key != virtual_key);
            } else {
                world.held.push(virtual_key);
                world.fresh = true;
            }
        });
    }
    fn open_clipboard(&self) -> bool {
        true
    }
    fn close_clipboard(&self) {}
    fn clipboard_formats(&self) -> Vec<u32> {
        self.with(|world| world.clipboard.iter().map(|item| item.0).collect())
    }
    fn format_name(&self, format: u32) -> String {
        self.with(|world| {
            let name = world.format_names.get(&format);
            name.copied().unwrap_or_default().to_owned()
        })
    }
    fn clipboard_text(&self) -> Option<String> {
        let data = self.clipboard_data(CF_UNICODETEXT)?;
        Some(String::from_utf8(data).unwrap())
    }
    fn clipboard_data(&self, format: u32) -> Option<Vec<u8>> {
        self.with(|world| {
            world.clipboard_reads += 1;
            let item = world.clipboard.iter().find(|item| item.0 == format)?;
            (!world.unreadable.contains(&format)).then(|| item.1.clone())
        })
    }
    fn replace_clipboard(&self, contents: &[ClipboardItem]) -> bool {
        self.with(|world| {
            world.sequence += 1;
            world.clipboard = contents.to_vec();
            if contents.is_empty()
                && let Some(stop) = world.stop_on_clear.take()
            {
                stop.request();
            }
        });
        true
    }
    fn clipboard_sequence(&self) -> u32 {
        self.with(|world| world.sequence)
    }
    fn now(&self) -> Duration {
        self.with(|world| world.clock)
    }
    fn sleep(&self, duration: Duration) {
        self.with(|world| world.clock += duration);
    }
}

fn fixture(rooms: &[&'static str]) -> (Win32KakaoAdapter, FakeDesktop) {
    let mut world = World {
        rooms: rooms.to_vec(),
        foreground: OTHER_APP,
        clipboard: plain("keep me"),
        ..World::default()
    };
    world.add(MAIN, KAKAO_WINDOW_CLASS, KAKAO_MAIN_TITLE, 0, 0);
    world.add(MAIN_LIST, CHAT_LIST_CLASS, "", MAIN, 1003);
    world.add(PANEL, PANEL_CLASS, "", MAIN, 1150);
    world.add(SEARCH, SEARCH_EDIT_CLASS, "", PANEL, 100);
    world.add(OTHER_APP, "Editor", "메모", 0, 0);
    for room in rooms {
        world
            .transcripts
            .insert((*room).to_owned(), TRANSCRIPT.to_owned());
    }
    let desktop = FakeDesktop(Arc::new(Mutex::new(world)));
    let adapter = Win32KakaoAdapter::new(Box::new(desktop.clone()), Timing::FAST);
    (adapter, desktop)
}

/// Every key must have gone to a window with one of these titles.
fn assert_keys_only_in(desktop: &FakeDesktop, titles: &[&str]) {
    let opened: Vec<Window> = desktop.with(|world| {
        let keys = world.keys.iter();
        keys.map(|(window, _)| *window).collect()
    });
    assert!(!opened.contains(&OTHER_APP));
    for window in opened {
        // Rooms that were closed again no longer have a title.
        let title = desktop.title(window);
        assert!(title.is_empty() || titles.contains(&title.as_str()));
    }
}

fn read_once(adapter: &mut Win32KakaoAdapter, title: &str) -> Result<String> {
    adapter.begin_room_session(title)?;
    let result = adapter.read_raw(title);
    adapter.end_room_session(title)?;
    result
}

#[test]
fn closed_room_is_opened_read_and_cleaned_up() {
    // The first search result is a different room with a longer title.
    let (mut adapter, desktop) = fixture(&["가족방 🌴 2", "가족방 🌴"]);
    assert_eq!(read_once(&mut adapter, "가족방 🌴").unwrap(), TRANSCRIPT);

    desktop.with(|world| {
        assert_eq!(world.opened_titles, ["가족방 🌴 2", "가족방 🌴"]);
        assert!(!world.is_open("가족방 🌴") && !world.is_open("가족방 🌴 2"));
        assert_eq!(world.windows[&SEARCH].text, "");
        assert_eq!(world.clipboard, plain("keep me"));
        assert_eq!(world.foreground, OTHER_APP);
    });
    assert_keys_only_in(&desktop, &["가족방 🌴"]);
}

#[test]
fn already_open_room_stays_open() {
    let (mut adapter, desktop) = fixture(&["가족방"]);
    desktop.with(|world| {
        world.open_room("가족방");
        world.foreground = OTHER_APP;
    });
    assert_eq!(read_once(&mut adapter, "가족방").unwrap(), TRANSCRIPT);
    desktop.with(|world| {
        assert!(world.is_open("가족방"));
        assert_eq!(world.opened_titles.len(), 1);
        assert_eq!(world.foreground, OTHER_APP);
    });
}

#[test]
fn entering_an_open_room_never_opens_or_closes_one() {
    let (mut adapter, desktop) = fixture(&["가족방"]);
    let error = adapter.enter_open_room("가족방").unwrap_err();
    assert_eq!(error.code(), "room_not_open");
    desktop.with(|world| {
        assert!(world.opened_titles.is_empty() && world.keys.is_empty());
        assert_eq!(world.foreground, OTHER_APP);
        world.open_room("가족방");
        world.foreground = OTHER_APP;
    });
    adapter.enter_open_room("가족방").unwrap();
    adapter.end_room_session("가족방").unwrap();
    desktop.with(|world| {
        assert!(world.is_open("가족방") && world.keys.is_empty());
        assert_eq!(world.foreground, OTHER_APP);
    });
}

#[test]
fn missing_and_ambiguous_rooms_are_refused() {
    let (mut adapter, desktop) = fixture(&["가족방 2"]);
    let error = adapter.begin_room_session("가족방").unwrap_err();
    assert_eq!(error.code(), "room_open_failed");
    desktop.with(|world| {
        assert!(!world.is_open("가족방 2"));
        assert_eq!(world.foreground, OTHER_APP);
        world.open_room("같은방");
        world.open_room("같은방");
    });
    let error = adapter.begin_room_session("같은방").unwrap_err();
    assert_eq!(error.code(), "ambiguous_room");
    desktop.with(|world| world.windows.remove(&MAIN));
    let error = adapter.begin_room_session("가족방").unwrap_err();
    assert_eq!(error.code(), "kakao_not_running");
}

#[test]
fn hidden_or_minimized_main_window_is_put_back() {
    for minimized in [false, true] {
        let (mut adapter, desktop) = fixture(&["가족방"]);
        desktop.with(|world| {
            world.main_minimized = minimized;
            world.windows.get_mut(&MAIN).unwrap().visible = minimized;
        });
        assert!(read_once(&mut adapter, "가족방").is_ok());
        desktop.with(|world| {
            assert_eq!(world.main_minimized, minimized);
            assert_eq!(world.windows[&MAIN].visible, minimized);
        });
    }
}

#[test]
fn search_box_is_reached_from_the_friends_tab() {
    let (mut adapter, desktop) = fixture(&["가족방"]);
    desktop.with(|world| {
        world.windows.remove(&PANEL);
        world.windows.remove(&SEARCH);
        world.tabs_to_search = 2;
    });
    assert!(read_once(&mut adapter, "가족방").is_ok());
    let main_keys: Vec<Vec<u8>> = desktop.with(|world| {
        let keys = world.keys.iter().filter(|(window, _)| *window == MAIN);
        keys.map(|(_, keys)| keys.clone()).collect()
    });
    assert_eq!(
        main_keys,
        [vec![VK_CONTROL, VK_TAB], vec![VK_TAB], vec![VK_TAB]]
    );
}

const HTML: u32 = 49161;
const MARKER: u32 = 49162;
const OLE: u32 = 49163;
const UNKNOWN: u32 = 49164;

fn copy_rich_text(world: &mut World) {
    world.format_names = BTreeMap::from([
        (HTML, "HTML FORMAT"),
        (MARKER, "ExcludeClipboardContentFromMonitorProcessing"),
        (OLE, "Ole Private Data"),
        (UNKNOWN, "Embed Source"),
    ]);
    world.clipboard = vec![
        (OLE, vec![1]),
        (HTML, b"<b>keep me</b>".to_vec()),
        (CF_UNICODETEXT, b"keep me".to_vec()),
        (MARKER, Vec::new()),
    ];
    world.unreadable = vec![MARKER];
}

#[test]
fn formatted_text_is_put_back_after_reading() {
    let (mut adapter, desktop) = fixture(&["가족방"]);
    desktop.with(|world| {
        world.open_room("가족방");
        copy_rich_text(world);
    });
    assert_eq!(adapter.read_raw("가족방").unwrap(), TRANSCRIPT);
    desktop.with(|world| {
        assert_eq!(
            world.clipboard,
            [
                (HTML, b"<b>keep me</b>".to_vec()),
                (CF_UNICODETEXT, b"keep me".to_vec()),
                (MARKER, Vec::new()),
            ]
        );
    });
}

#[test]
fn interrupt_during_copy_finishes_cleanup_before_stopping() {
    use crate::{config::load_settings, service::KakaoService, watcher};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.json");
    let config = json!({
        "rooms": [
            {"id":"first", "title":"첫째", "my_name":"나"},
            {"id":"second", "title":"둘째", "my_name":"나"},
        ],
        "webhook": {"url":"http://127.0.0.1:1/", "secret_env":"HERMES_TEST_UNSET_SECRET"},
    });
    std::fs::write(&path, config.to_string()).unwrap();
    let settings = load_settings(Some(&path)).unwrap();
    let (adapter, desktop) = fixture(&["첫째", "둘째"]);
    let stop = Arc::new(watcher::Stop::default());
    desktop.with(|world| {
        copy_rich_text(world);
        world.stop_on_clear = Some(Arc::clone(&stop));
    });
    let mut service = KakaoService::new(settings.clone(), Box::new(adapter)).unwrap();
    let mut reports = Vec::new();
    watcher::run_cycles(
        &settings,
        &mut service,
        &["first".into(), "second".into()],
        false,
        &stop,
        |report| reports.push(report.clone()),
    )
    .unwrap();
    assert!(stop.requested());
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["observed"].as_array().unwrap().len(), 1);
    assert_eq!(reports[0]["observed"][0]["ok"], true);
    assert!(reports[0].get("webhook").is_none());
    desktop.with(|world| {
        assert_eq!(world.opened_titles, ["첫째"]);
        assert!(!world.is_open("첫째"));
        assert_eq!(world.foreground, OTHER_APP);
        assert_eq!(world.clipboard[0], (HTML, b"<b>keep me</b>".to_vec()));
        assert_eq!(world.clipboard[1], (CF_UNICODETEXT, b"keep me".to_vec()));
    });
}

#[test]
fn clipboard_that_cannot_be_put_back_is_left_untouched() {
    // An image (CF_DIB), and a registered format that is not known to be safe.
    for (format, name) in [(8, "#8"), (UNKNOWN, "Embed Source")] {
        let (mut adapter, desktop) = fixture(&["가족방"]);
        desktop.with(|world| {
            world.open_room("가족방");
            copy_rich_text(world);
            world.clipboard.push((format, vec![1]));
        });
        let error = adapter.read_raw("가족방").unwrap_err();
        assert_eq!(error.code(), "clipboard_complex");
        assert_eq!(error.to_json()["details"]["formats"][0], name);
        desktop.with(|world| {
            assert_eq!((world.clipboard_reads, world.sequence), (0, 0));
            assert!(world.keys.is_empty());
        });
    }
}

#[test]
fn unreadable_formatting_is_not_dropped() {
    let (mut adapter, desktop) = fixture(&["가족방"]);
    desktop.with(|world| {
        world.open_room("가족방");
        copy_rich_text(world);
        world.unreadable = vec![HTML];
    });
    let error = adapter.read_raw("가족방").unwrap_err();
    assert_eq!(error.code(), "clipboard_busy");
    desktop.with(|world| {
        assert_eq!(world.sequence, 0);
        assert!(world.keys.is_empty());
    });
}

#[test]
fn no_key_is_pressed_while_another_window_is_in_front() {
    let (mut adapter, desktop) = fixture(&["가족방"]);
    desktop.with(|world| {
        world.foreground_locked = true;
    });
    let error = adapter.begin_room_session("가족방").unwrap_err();
    assert_eq!(error.code(), "room_search_foreground_unavailable");

    desktop.with(|world| {
        world.open_room("가족방");
        world.foreground = OTHER_APP;
    });
    let error = adapter.read_raw("가족방").unwrap_err();
    assert_eq!(error.code(), "focus_failed");
    desktop.with(|world| {
        assert!(world.keys.is_empty());
        assert_eq!(world.clipboard, plain("keep me"));
    });
}

#[test]
fn empty_copy_is_repeated_with_careful_timing() {
    let (mut adapter, desktop) = fixture(&["가족방"]);
    desktop.with(|world| {
        world.open_room("가족방");
        world.failed_copies = 1;
    });
    assert_eq!(adapter.read_raw("가족방").unwrap(), TRANSCRIPT);
    desktop.with(|world| world.failed_copies = 2);
    let error = adapter.read_raw("가족방").unwrap_err();
    assert_eq!(error.code(), "empty_transcript");
    desktop.with(|world| assert_eq!(world.clipboard, plain("keep me")));
}

#[test]
fn fast_timing_is_shorter() {
    let elapsed = |timing| {
        let (_, desktop) = fixture(&["가족방"]);
        desktop.with(|world| world.open_room("가족방"));
        let mut adapter = Win32KakaoAdapter::new(Box::new(desktop.clone()), timing);
        adapter.read_raw("가족방").unwrap();
        desktop.now()
    };
    assert_eq!(elapsed(Timing::CAREFUL), Duration::from_millis(340));
    assert_eq!(elapsed(Timing::FAST), Duration::from_millis(90));
}

#[test]
fn discovery_scrolls_through_all_rooms_without_reading() {
    let rooms = ["a", "b", "c", "d", "e", "f", "g"];
    let (adapter, desktop) = fixture(&rooms);
    assert_eq!(adapter.discover_room_titles().unwrap(), rooms);
    desktop.with(|world| {
        assert!(world.keys.is_empty());
        assert_eq!(world.clipboard_reads, 0);
        assert!(rooms.iter().all(|room| !world.is_open(room)));
        world.open_room("a");
    });
    let error = adapter.discover_room_titles().unwrap_err();
    assert_eq!(error.code(), "room_discovery_requires_closed_rooms");
}

#[test]
fn adoption_needs_exactly_one_open_room() {
    let (adapter, desktop) = fixture(&[]);
    let count = |adapter: &Win32KakaoAdapter| {
        let error = adapter.single_open_room_title().unwrap_err();
        error.to_json()["details"]["open_chat_count"].clone()
    };
    assert_eq!(count(&adapter), 0);
    desktop.with(|world| world.open_room("하나"));
    assert_eq!(adapter.single_open_room_title().unwrap(), "하나");
    desktop.with(|world| world.open_room("둘"));
    assert_eq!(count(&adapter), 2);
}
