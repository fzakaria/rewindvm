//! The window: GPUI start-up, the keyboard map, and the scrubber view.
//!
//! `scrubber` holds the view's state and what it does; `render` draws it.

mod ansi;
mod api_dialog;
mod assertions;
mod band;
mod blame;
mod bookmarks;
mod chrome;
mod cluster;
mod compare;
#[cfg(any(target_family = "wasm", test))]
mod desktop;
mod file_diff;
mod icons;
mod lanes;
mod licensing;
mod link;
mod notices;
#[cfg(target_family = "wasm")]
mod page;
mod picked;
mod render;
mod runs;
mod screen;
mod scrubber;
mod search;
mod selectable;
mod shortcuts;
mod sideways;
mod source;
mod splits;
mod step_entry;
mod stride;
mod sweep;
mod tabs;
#[cfg_attr(target_family = "wasm", path = "terminal_web.rs")]
mod terminal;
mod time;
mod toolbar;
mod tour;
mod viewer;
mod waiting;
mod widgets;
mod zoom;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, KeyBinding, Menu, MenuItem, OsAction, SharedString, TitlebarOptions, WindowBounds,
    WindowOptions, actions, prelude::*, px, size,
};

use crate::api_daemon::ApiDaemon;
use crate::engine::Engine;
use crate::run::Session;
use scrubber::Scrubber;
use widgets::Fonts;

actions!(
    rewind,
    [
        PreviousEvent,
        NextEvent,
        StepBack,
        StepForward,
        GoToStart,
        GoToEnd,
        PreviousPhase,
        NextPhase,
        JumpToFailure,
        JumpToDivergence,
        ShowOtherRun,
        GoBack,
        GoForward,
        CloseNearest,
        GoToStep,
        ConfirmStep,
        OpenSearch,
        ConfirmSearch,
        AddBookmark,
        SaveBookmark,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ShowShortcuts,
        SearchNext,
        SearchPrevious,
        ForkHere,
        ToggleSource,
        ToggleThreads,
        ToggleTime,
        OpenRun,
        OpenApiDialog,
        ApiFocusNext,
        ApiFocusPrev,
        ApiActivate,
        EnterLicense,
        PasteLicense,
        ConfirmLink,
        CloseDialog,
        StartTour,
        TourNext,
        TourBack,
        TourSkip,
        CopySelection,
        SelectAll,
        TerminalCopy,
        TerminalPaste,
        Quit,
    ]
);

/// The key context of the scrubber's root.
const KEY_CONTEXT: &str = "Scrubber";

/// Where the scrubber's keys apply: anywhere in it but the terminal pane,
/// which sends its keys to the command running in it, and a text field,
/// where letters are typed.
const SCRUBBER_KEYS: &str = "Scrubber && !Terminal && !TextInput";

/// The key context of the terminal pane.
pub const TERMINAL_CONTEXT: &str = "Terminal";

/// Where the app-wide keys apply: everywhere but the terminal pane.
const APP_KEYS: &str = "!Terminal";

/// The key context of the license dialog's paste field.
const LICENSE_CONTEXT: &str = "LicenseDialog";

/// The key context of the Open link dialog's field.
const LINK_CONTEXT: &str = "LinkDialog";

/// The key context of the shortcut sheet.
const SHORTCUTS_CONTEXT: &str = "Shortcuts";

/// The key context of the API / CLI / SDK dialog.
const API_CONTEXT: &str = "ApiDialog";

/// The key context of the bookmark dialog's field.
const BOOKMARK_CONTEXT: &str = "BookmarkField";

/// The key context of the search box's field.
const SEARCH_CONTEXT: &str = "SearchField";

/// The key context of the step readout's field.
const STEP_CONTEXT: &str = "StepField";

/// The key context of the tour's callout.
const TOUR_CONTEXT: &str = "Tour";

/// The window's size on first open: the design's frame.
const WINDOW_WIDTH: f32 = 1440.0;
const WINDOW_HEIGHT: f32 = 900.0;

/// The smallest window the layout still reads in.
const MIN_WIDTH: f32 = 960.0;
const MIN_HEIGHT: f32 = 600.0;

/// The app id Wayland compositors and desktop files match the window by.
const APP_ID: &str = "surf.lunchtime.Rewind";

/// What the app opens with.
pub struct Launch {
    /// The run to show, already read; None shows the empty state.
    pub session: Option<Session>,
    /// Where to put the playhead first; None picks the failure, or the end.
    pub step: Option<u64>,
    /// What the right column shows first.
    pub right: RightColumn,
    pub engine: Arc<dyn Engine>,
    /// The supervised local gRPC UDS API daemon, on desktop builds.
    pub api_daemon: Option<Arc<ApiDaemon>>,
}

/// What the right column shows: "At this step", or the source panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RightColumn {
    AtStep,
    Source,
}

#[derive(Default)]
struct OpenUrlBridge {
    pending: Vec<PathBuf>,
    window: Option<gpui::WindowHandle<Scrubber>>,
    async_app: Option<gpui::AsyncApp>,
}

/// Converts a URL string delivered by macOS `application:openURLs:` (such as
/// `file:///Users/alice/My%20Run.rwd` or `https://...`) into a local or remote
/// path suitable for [`Scrubber::open`].
fn decode_open_url(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        // Strip optional `localhost` authority: `file://localhost/path` -> `/path`.
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        let bytes = percent_decode_bytes(path_part.as_bytes());
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;
            return Some(PathBuf::from(OsString::from_vec(bytes)));
        }
        #[cfg(not(unix))]
        {
            return Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    Some(PathBuf::from(trimmed))
}

fn percent_decode_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%'
            && i + 2 < input.len()
            && let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Runs the app until its window closes.
pub fn run(launch: Launch) {
    let app = application().with_assets(icons::Assets);
    let url_bridge = Rc::new(RefCell::new(OpenUrlBridge::default()));

    let bridge_for_urls = Rc::clone(&url_bridge);
    app.on_open_urls(move |urls| {
        let paths: Vec<PathBuf> = urls.iter().filter_map(|u| decode_open_url(u)).collect();
        if paths.is_empty() {
            return;
        }
        let target = {
            let mut state = bridge_for_urls.borrow_mut();
            match (state.window, state.async_app.clone()) {
                (Some(window), Some(async_app)) => Some((window, async_app)),
                _ => {
                    state.pending.extend(paths.clone());
                    None
                }
            }
        };
        if let Some((window, async_app)) = target {
            let first = paths[0].clone();
            let second = paths.get(1).cloned();
            async_app.update(move |cx| {
                let _ = window.update(cx, |scrubber, _win, cx| {
                    scrubber.open(first, second, cx);
                });
                cx.activate(true);
            });
        }
    });

    app.run(move |cx: &mut App| {
        bind_keys(cx);
        set_app_menus(cx);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        load_bundled_fonts(cx);
        let fonts = Fonts::resolve(&cx.text_system().all_font_names());
        let bounds = Bounds::centered(None, size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(MIN_WIDTH), px(MIN_HEIGHT))),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from("Rewind VM")),
                ..Default::default()
            }),
            app_id: Some(APP_ID.to_string()),
            window_decorations: Some(chrome::requested_decorations()),
            ..Default::default()
        };
        let has_initial_session = launch.session.is_some();
        let opened = cx.open_window(options, |window, cx| {
            cx.new(|cx| Scrubber::new(launch, fonts, window, cx))
        });
        let handle = match opened {
            Ok(h) => h,
            Err(e) => {
                eprintln!("rewind-app: could not open a window: {e:#}");
                cx.quit();
                return;
            }
        };

        let pending = {
            let mut state = url_bridge.borrow_mut();
            state.window = Some(handle);
            state.async_app = Some(cx.to_async());
            std::mem::take(&mut state.pending)
        };
        if !pending.is_empty() && !has_initial_session {
            let first = pending[0].clone();
            let second = pending.get(1).cloned();
            let _ = handle.update(cx, |scrubber, _window, cx| {
                scrubber.open(first, second, cx);
            });
        }

        cx.activate(true);
    });
}

/// GPUI on the desktop's windowing system.
#[cfg(not(target_family = "wasm"))]
fn application() -> gpui::Application {
    gpui_platform::application()
}

/// GPUI on the browser's canvas, single threaded: wasm threads need
/// SharedArrayBuffer, which needs cross-origin isolation headers a static
/// host like GitHub Pages cannot send.
#[cfg(target_family = "wasm")]
fn application() -> gpui::Application {
    const MULTITHREADED: bool = false;
    let platform = std::rc::Rc::new(gpui_web::WebPlatform::new(MULTITHREADED));
    gpui::Application::with_platform(platform)
}

/// Loads the fonts the page fetched before the app started: the web
/// platform starts with none, and the page cannot read the system's. A
/// font that did not come only costs itself: the browser draws what is
/// missing with its own fonts.
#[cfg(target_family = "wasm")]
fn load_bundled_fonts(cx: &App) {
    let fonts = crate::web::take_fonts()
        .into_iter()
        .map(std::borrow::Cow::Owned)
        .collect();
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        log::warn!("the page's fonts: {e:#}");
    }
}

/// A directory of .ttf and .otf files the app loads at start, for installs
/// that ship their own fonts, like the portable tarball.
pub const FONTS_ENV: &str = "REWIND_APP_FONTS";

/// Loads the fonts in the directory REWIND_APP_FONTS names, or bundled under
/// `Rewind.app/Contents/Resources/fonts`. A font that does not load only costs
/// itself: the system's fonts stand in.
#[cfg(not(target_family = "wasm"))]
fn load_bundled_fonts(cx: &App) {
    const FONT_EXTENSIONS: [&str; 2] = ["ttf", "otf"];
    let Some(dir) = std::env::var_os(FONTS_ENV)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| crate::api_daemon::BundleInfo::discover().fonts_dir)
    else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        log::warn!("{FONTS_ENV}: cannot read {}", dir.display());
        return;
    };
    let fonts: Vec<std::borrow::Cow<'static, [u8]>> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| FONT_EXTENSIONS.contains(&e))
        })
        .filter_map(|path| std::fs::read(path).ok())
        .map(std::borrow::Cow::Owned)
        .collect();
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        log::warn!("{FONTS_ENV}: {e:#}");
    }
}

/// Registers the native application menu bar (including "Install 'rewind'
/// Command in PATH…" under the Rewind VM menu on macOS).
fn set_app_menus(cx: &mut App) {
    cx.set_menus(vec![
        Menu::new("Rewind VM").items([
            MenuItem::action("Install 'rewind' Command in PATH\u{2026}", OpenApiDialog),
            MenuItem::action("Local API & CLI\u{2026}", OpenApiDialog),
            MenuItem::separator(),
            MenuItem::action("Quit Rewind VM", Quit),
        ]),
        Menu::new("File").items([MenuItem::action("Open\u{2026}", OpenRun)]),
        Menu::new("Edit").items([
            MenuItem::os_action("Cut", rewind_text_input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", rewind_text_input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", rewind_text_input::Paste, OsAction::Paste),
            MenuItem::os_action(
                "Select All",
                rewind_text_input::SelectAll,
                OsAction::SelectAll,
            ),
            MenuItem::separator(),
            MenuItem::action("Find\u{2026}", OpenSearch),
        ]),
    ]);
}

/// The keyboard map. The shortcut sheet lists every key by what it does
/// (`shortcuts::SHORTCUTS`), so a key added here is added there too.
///
/// The scrubber's keys apply outside the terminal pane and the text
/// fields, where they are typed; each dialog and field binds Enter and
/// Escape in its own key context. In the terminal pane, where Ctrl+C
/// belongs to the command, Ctrl+Shift+C and Ctrl+Shift+V copy and paste.
fn bind_keys(cx: &mut App) {
    // The Open link dialog's text field edits with its own keys.
    cx.bind_keys(rewind_text_input::bindings());
    let context = Some(SCRUBBER_KEYS);

    // On macOS, register Command bindings BEFORE Control bindings so native
    // AppKit menus (File -> Open, Edit -> Find, Rewind VM -> Quit / Local API)
    // display Command key equivalents rather than Control shortcuts.
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-f", OpenSearch, context),
        KeyBinding::new("cmd-c", CopySelection, context),
        KeyBinding::new("cmd-a", SelectAll, context),
        KeyBinding::new("cmd-c", CopySelection, Some(LICENSE_CONTEXT)),
        KeyBinding::new("cmd-a", SelectAll, Some(LICENSE_CONTEXT)),
        KeyBinding::new("cmd-v", PasteLicense, Some(LICENSE_CONTEXT)),
        KeyBinding::new("cmd-c", TerminalCopy, Some(TERMINAL_CONTEXT)),
        KeyBinding::new("cmd-v", TerminalPaste, Some(TERMINAL_CONTEXT)),
        KeyBinding::new("cmd-o", OpenRun, Some(APP_KEYS)),
        KeyBinding::new("cmd-q", Quit, Some(APP_KEYS)),
        KeyBinding::new("cmd-shift-a", OpenApiDialog, Some(APP_KEYS)),
    ]);

    cx.bind_keys([
        KeyBinding::new("left", PreviousEvent, context),
        KeyBinding::new("right", NextEvent, context),
        KeyBinding::new("shift-left", StepBack, context),
        KeyBinding::new("shift-right", StepForward, context),
        KeyBinding::new("home", GoToStart, context),
        KeyBinding::new("end", GoToEnd, context),
        KeyBinding::new("pageup", PreviousPhase, context),
        KeyBinding::new("pagedown", NextPhase, context),
        KeyBinding::new("f", JumpToFailure, context),
        KeyBinding::new("d", JumpToDivergence, context),
        KeyBinding::new("x", ShowOtherRun, context),
        KeyBinding::new("alt-left", GoBack, context),
        KeyBinding::new("alt-right", GoForward, context),
        KeyBinding::new("escape", CloseNearest, context),
        KeyBinding::new("g", GoToStep, context),
        KeyBinding::new("ctrl-f", OpenSearch, context),
        KeyBinding::new("/", OpenSearch, context),
        KeyBinding::new("b", AddBookmark, context),
        KeyBinding::new("=", ZoomIn, context),
        KeyBinding::new("+", ZoomIn, context),
        KeyBinding::new("shift-=", ZoomIn, context),
        KeyBinding::new("-", ZoomOut, context),
        KeyBinding::new("0", ZoomReset, context),
        KeyBinding::new("?", ShowShortcuts, context),
        KeyBinding::new("shift-/", ShowShortcuts, context),
        KeyBinding::new("escape", CloseDialog, Some(SHORTCUTS_CONTEXT)),
        KeyBinding::new("?", ShowShortcuts, Some(SHORTCUTS_CONTEXT)),
        KeyBinding::new("shift-/", ShowShortcuts, Some(SHORTCUTS_CONTEXT)),
        KeyBinding::new("escape", CloseDialog, Some(API_CONTEXT)),
        KeyBinding::new("tab", ApiFocusNext, Some(API_CONTEXT)),
        KeyBinding::new("shift-tab", ApiFocusPrev, Some(API_CONTEXT)),
        KeyBinding::new("enter", ApiActivate, Some(API_CONTEXT)),
        KeyBinding::new("space", ApiActivate, Some(API_CONTEXT)),
        KeyBinding::new("s", ToggleSource, context),
        KeyBinding::new("t", ToggleThreads, context),
        KeyBinding::new("w", ToggleTime, context),
        KeyBinding::new("ctrl-c", CopySelection, context),
        KeyBinding::new("ctrl-a", SelectAll, context),
        KeyBinding::new("ctrl-c", CopySelection, Some(LICENSE_CONTEXT)),
        KeyBinding::new("ctrl-a", SelectAll, Some(LICENSE_CONTEXT)),
        KeyBinding::new("ctrl-shift-c", TerminalCopy, Some(TERMINAL_CONTEXT)),
        KeyBinding::new("ctrl-shift-v", TerminalPaste, Some(TERMINAL_CONTEXT)),
        KeyBinding::new("ctrl-v", PasteLicense, Some(LICENSE_CONTEXT)),
        KeyBinding::new("escape", CloseDialog, Some(LICENSE_CONTEXT)),
        KeyBinding::new("enter", SaveBookmark, Some(BOOKMARK_CONTEXT)),
        KeyBinding::new("escape", CloseDialog, Some(BOOKMARK_CONTEXT)),
        KeyBinding::new("enter", ConfirmSearch, Some(SEARCH_CONTEXT)),
        KeyBinding::new("escape", CloseDialog, Some(SEARCH_CONTEXT)),
        KeyBinding::new("down", SearchNext, Some(SEARCH_CONTEXT)),
        KeyBinding::new("up", SearchPrevious, Some(SEARCH_CONTEXT)),
        KeyBinding::new("enter", ConfirmStep, Some(STEP_CONTEXT)),
        KeyBinding::new("escape", CloseDialog, Some(STEP_CONTEXT)),
        KeyBinding::new("enter", ConfirmLink, Some(LINK_CONTEXT)),
        KeyBinding::new("escape", CloseDialog, Some(LINK_CONTEXT)),
        KeyBinding::new("enter", TourNext, Some(TOUR_CONTEXT)),
        KeyBinding::new("right", TourNext, Some(TOUR_CONTEXT)),
        KeyBinding::new("left", TourBack, Some(TOUR_CONTEXT)),
        KeyBinding::new("escape", TourSkip, Some(TOUR_CONTEXT)),
        KeyBinding::new("f1", StartTour, Some(APP_KEYS)),
        KeyBinding::new("ctrl-o", OpenRun, Some(APP_KEYS)),
        KeyBinding::new("ctrl-q", Quit, Some(APP_KEYS)),
        #[cfg(not(target_arch = "wasm32"))]
        KeyBinding::new("ctrl-shift-a", OpenApiDialog, Some(APP_KEYS)),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_open_url_handles_file_urls_and_percent_encoding() {
        assert_eq!(
            decode_open_url("file:///Users/alice/My%20Run.rwd"),
            Some(PathBuf::from("/Users/alice/My Run.rwd"))
        );
        assert_eq!(
            decode_open_url("file://localhost/tmp/O%27Brien.rwd"),
            Some(PathBuf::from("/tmp/O'Brien.rwd"))
        );
        assert_eq!(
            decode_open_url("https://example.com/demo.rwd"),
            Some(PathBuf::from("https://example.com/demo.rwd"))
        );
        assert_eq!(decode_open_url("   "), None);
    }
}
