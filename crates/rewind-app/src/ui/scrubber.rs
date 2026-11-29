//! The scrubber view's state and behavior: the playhead, where it can go,
//! the forks made from it, the notices shown over it, and opening runs.
//! Drawing lives in `render`.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AppContext, Context, Entity, FocusHandle, SharedString, Subscription, UniformListScrollHandle,
    Window, rgb, rgba,
};
use rewind_text_input::{TextInput, TextInputStyle};

use super::notices::Notices;
use super::runs::{Pick, RunsPanel};
use crate::answers::{Answers, DirKey, FileKey, PlaceKey};
use crate::bookmarks::Bookmarks;
use crate::clock::Instant;
use crate::describe::thousands;
use crate::engine::{
    Engine, EngineError, EngineResult, EngineVersion, FileAtStep, Forked, GdbAt, PROGRAM_ENV,
    REPLAYS_ANOTHER_WAY, goes_another_way,
};
use crate::family::{
    Executing, Family, Progress, Row, RowKind, RunEntry, families, family_of, scan,
};
use crate::history::History;
use crate::model::{LogFilter, Motion};
use crate::request::{Finished, Readings, Request, Requests, Reread};
use crate::run::{Origin, Replays, Session, short_id};
use crate::search::Indexed;
use crate::selection::Surface;
use crate::source::Located;
use crate::stride::{Direction, Stride};
use crate::theme;
use crate::tour::Tour;
use crate::ui::bookmarks::{BookmarkEditor, bookmarks_dir, load_bookmarks};
use crate::ui::licensing::Licensing;
use crate::ui::link::LinkDialog;
use crate::ui::search::SearchBox;
use crate::ui::selectable::SelectionState;
use crate::ui::source::SourcePanel;
use crate::ui::splits::{Drag, Measured, Splits};
use crate::ui::step_entry::StepEntry;
use crate::ui::tabs::RightTab;
use crate::ui::terminal::{PaneKind, TerminalPane};
use crate::ui::time::Place;
use crate::ui::viewer::FileViewer;
use crate::ui::widgets::Fonts;
use crate::ui::{Launch, RightColumn};
use crate::view::View;

/// The app's version, which the engine's should match.
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a notice that informs stays up.
const NOTICE_DURATION: Duration = Duration::from_secs(8);

/// How often a running export's notice reports the size written so far.
const EXPORT_PROGRESS_EVERY: Duration = Duration::from_millis(500);

/// Bytes in the megabytes the export's progress is counted in.
const MEGABYTE: f64 = 1_000_000.0;

/// The name an export is offered under when the run has no id.
const EXPORT_FALLBACK_NAME: &str = "run";

/// The extension of Rewind's export files.
const EXPORT_EXTENSION: &str = "rwd";

/// Why an example run cannot be forked, or checked from a step.
pub(super) const EXAMPLE_FORK: &str = "Forking runs the build again from the playhead, which needs the rewind command and KVM on this machine. The example's inputs, its kernel, initrd and Nix store paths, belong to the machine that recorded it. Record a run of your own with rewind nix to fork it.";

/// What the notices say of a rewind command of another version than the
/// app, of none on PATH, and of one that did not say its version. The
/// command line is named the rewind command everywhere the app speaks of
/// it.
const CLI_ANOTHER_VERSION: &str = "The rewind command is another version";
const CLI_NOT_INSTALLED: &str = "The rewind command is not installed";
const CLI_NO_VERSION: &str = "The rewind command did not say its version";

/// What the notice says under [`CLI_NOT_INSTALLED`]: `program` is the
/// name the command was looked for by.
fn cli_not_installed_body(program: &str) -> String {
    format!(
        "Runs open and scrub without it. Files, source, shells, gdb and forks need the rewind command on PATH as {program}, or {PROGRAM_ENV} naming it."
    )
}

/// Why a run the engine is still executing does not open.
const STILL_RUNNING: &str = "Its trace is written when it finishes, which for a fork takes about as long as the run it was forked from did.";

/// What a click on a run of the Runs list does when the list holds the
/// session's own runs, read from memory rather than a home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnRunClick {
    /// The compared run was clicked: it takes the screen.
    ShowCompared,
    /// The run on screen was clicked: it stays.
    OnScreen,
}

/// What a click on the Runs list's row for the run with the id `clicked`
/// does, in a `session` whose own runs the list holds. The runs are told
/// apart by their ids and not by their paths: in the browser a run's path
/// is the last part of its URL, which two artifacts named run.rwd share.
fn own_run_click(session: &Session, clicked: &str) -> OwnRunClick {
    let is_clicked = |run: &crate::run::Run| run.id().is_some_and(|id| id == clicked);
    let compared_clicked = session.other.as_ref().is_some_and(is_clicked);
    if compared_clicked && !is_clicked(&session.run) {
        return OwnRunClick::ShowCompared;
    }
    OwnRunClick::OnScreen
}

/// How often the Runs panel is read again while a run in it is running.
const RUNNING_POLL: Duration = Duration::from_secs(1);

/// Where "Buy" goes: the site's pricing section, whose buttons open
/// the Stripe checkouts, tagged so the site's analytics count the visit
/// as coming from the app.
pub const BUY_URL: &str = "https://rewindvm.dev/?utm_source=rewind-app&utm_medium=app#pricing";

/// Where a fork made from the playhead stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForkState {
    /// The engine is working on it.
    Pending,
    /// The engine made it: its id, its directory, and how it ended.
    Created(Forked),
    /// The engine could not make it.
    Failed(String),
}

/// A fork made from the playhead, marked on the timeline.
#[derive(Clone, Debug)]
pub struct ForkMark {
    /// The fork's request, which its answer finds the mark by.
    pub request: Request,
    pub step: u64,
    /// The schedule seed the fork perturbs the run with.
    pub schedule: u64,
    pub state: ForkState,
}

/// How a notice is colored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeTone {
    Info,
    Error,
}

impl NoticeTone {
    /// How long a notice of this tone stays up by itself: an error stays
    /// until it is closed, since it may arrive while the user looks
    /// elsewhere.
    fn lifetime(self) -> Option<Duration> {
        match self {
            NoticeTone::Info => Some(NOTICE_DURATION),
            NoticeTone::Error => None,
        }
    }
}

/// Something a notice offers to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoticeAction {
    /// Open a run, compared with another.
    OpenRun { dir: PathBuf, compare: PathBuf },
    /// Open the store page in the browser.
    Buy,
    /// Open the desktop app's page, from the browser viewer.
    GetApp,
    /// Open the license dialog.
    EnterLicense,
    /// Export the run on screen to this path, when there is no file
    /// chooser to ask with.
    ExportTo(PathBuf),
    /// Show a file in the desktop's file manager.
    Reveal(PathBuf),
    /// Put text on the clipboard.
    CopyText(String),
    /// Put the command that goes on in the desktop app on the clipboard;
    /// the browser viewer's alone.
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    CopyCommand(String),
    /// Remove runs and their forks from the engine's runs.
    RemoveRuns(Vec<PathBuf>),
    /// Close the notice.
    Dismiss,
}

impl NoticeAction {
    pub fn label(&self) -> &'static str {
        match self {
            NoticeAction::OpenRun { .. } => "Open fork",
            NoticeAction::Buy => "Buy",
            NoticeAction::GetApp => "Get the desktop app",
            NoticeAction::EnterLicense => "Enter license",
            NoticeAction::ExportTo(_) => "Export there",
            NoticeAction::Reveal(_) => "Show in folder",
            NoticeAction::CopyText(_) => "Copy path",
            NoticeAction::CopyCommand(_) => "Copy command",
            NoticeAction::RemoveRuns(_) => "Delete",
            NoticeAction::Dismiss => "Not now",
        }
    }
}

/// A message over the bottom right corner. One without actions goes away
/// on its own; one with actions stays until an action or its close button.
#[derive(Clone, Debug)]

/// An export the engine is writing.
pub struct ExportJob {
    pub out: PathBuf,
    /// The notice that shows its progress.
    pub notice: u64,
    pub started: Instant,
}

/// Where the browser viewer sends someone for what needs the machine.
pub const DESKTOP_APP_URL: &str = "https://rewindvm.dev/#pricing";

/// What the browser viewer says of `doing`, which runs the recording
/// again and so is the desktop app's.
pub fn in_desktop_app(doing: &str) -> String {
    format!(
        "{doing} runs the recording again from the playhead in Rewind's virtual machine, which the desktop app does on your machine. This viewer reads the recording in your browser."
    )
}

/// What the browser viewer says of exporting a run.
pub const EXPORT_IN_DESKTOP_APP: &str = "Export writes a run recorded on your machine to a .rwd file another machine can replay, which the desktop app does. This viewer reads recordings that were exported already.";

/// What reading a file at a step is doing, in the browser viewer's words.
pub const READING_A_FILE: &str = "Reading a file at a step";

/// What finding who wrote a value is doing, in the browser viewer's words.
pub const BLAMING_A_VALUE: &str = "Finding who wrote a value";

/// Where gdb or a shell starts: in the process of the event at the
/// playhead, or in a process or thread picked in the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aim {
    Playhead,
    Process { pid: u32, tid: u32 },
}

/// What needs the engine to bring a run back to a step, for the message
/// shown when a run cannot be brought back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replay {
    Shell,
    Gdb,
    Fork,
    Where,
    Check,
}

impl Replay {
    pub(super) fn doing(self) -> &'static str {
        match self {
            Replay::Shell => "Opening a shell",
            Replay::Gdb => "Attaching gdb",
            Replay::Fork => "Forking",
            Replay::Where => "Showing the source",
            Replay::Check => "Checking from here",
        }
    }

    fn to_do(self) -> &'static str {
        match self {
            Replay::Shell => "open a shell",
            Replay::Gdb => "attach gdb",
            Replay::Fork => "fork it",
            Replay::Where => "see its source",
            Replay::Check => "check it from a step",
        }
    }
}

/// Why `session`'s run cannot be brought back to a step for `replay`, in
/// words for a notice, or None when it can. `importing` says a replayable
/// export is on its way into the engine's runs.
pub fn replay_unavailable(session: &Session, replay: Replay, importing: bool) -> Option<String> {
    if session.replays == Replays::AnotherWay {
        return Some(REPLAYS_ANOTHER_WAY.to_string());
    }

    // An export with answers says where threads were at the steps it
    // answers, and why not at any other.
    if replay == Replay::Where && session.run.answers.is_some() {
        return None;
    }
    let origin = &session.run.origin;
    let needs = format!(
        "{} forks the run at the playhead, which needs the run's inputs and the rewind command with KVM on this machine.",
        replay.doing()
    );
    let why = match origin {
        Origin::Local => return None,
        Origin::Example => format!(
            "This example was recorded on another machine and ships as its trace only. Record a run of your own with rewind nix to {} at any step.",
            replay.to_do()
        ),
        Origin::Export(export) if !export.replayable => format!(
            "{} holds the run's trace only. Open its replayable export, the -replayable.rwd file, to {}.",
            export.source.display(),
            replay.to_do()
        ),
        Origin::Export(_) if importing => {
            "The run is being imported into Rewind; try again in a moment.".to_string()
        }
        Origin::Export(export) => format!(
            "Importing the run into Rewind did not work. Run rewind import {}, then open the imported run.",
            export.file.display()
        ),
        Origin::TraceFile => {
            "This run was opened from a bare trace file. Open its run directory instead."
                .to_string()
        }
    };
    Some(format!("{needs} {why}"))
}

/// How the pointer moved the playhead on the track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scrub {
    /// A press, which jumps.
    Press,
    /// A drag on from a press.
    Drag,
}

/// The scrubber: one run, the playhead over it, and everything around.
pub struct Scrubber {
    /// Kept for as long as the scrubber, which keeps its quit hook.
    _on_quit: Subscription,
    pub(super) focus: FocusHandle,
    pub(super) fonts: Fonts,
    pub(super) engine: Arc<dyn Engine>,
    pub(super) session: Option<Session>,
    /// A run being read in the background.
    pub(super) loading: Option<PathBuf>,
    /// The run it is read to be compared with, when one was asked for.
    loading_compare: Option<PathBuf>,
    /// The request that reads it, the latest run asked for; a run read
    /// for an earlier request is not shown.
    pub(super) opening: Option<Request>,
    /// The request importing a replayable export into the engine's runs.
    pub(super) importing: Option<Request>,
    /// Where requests to the engine and other background work get their
    /// numbers (see `crate::request`).
    pub(super) requests: Requests,
    /// The scans of the engine's runs, one at a time.
    runs_readings: Readings,
    /// What files held at steps, as the engine said, by the file's version.
    pub(super) file_answers: Answers<FileKey, FileAtStep>,
    /// What directories held at steps, as the engine said.
    pub(super) dir_answers: Answers<DirKey, rewind_trace::Listing>,
    /// Where threads were at steps, as the engine said.
    pub(super) place_answers: Answers<PlaceKey, Located>,
    /// The families of the engine's runs, the one changed last first, for
    /// the empty state.
    pub(super) recent: Vec<Family>,
    /// Recorded multi-node clusters under `$REWIND_HOME/clusters/`, newest
    /// first, for the empty state.
    pub(super) recent_clusters: Vec<crate::cluster::ClusterEntry>,
    /// UI state for the Cluster tab (filter + scroll + swimlane hitbox).
    pub(super) cluster_panel: crate::ui::cluster::ClusterPanel,
    /// UI state for the Screen tab (`/dev/fb0` viewer + HID timeline).
    pub(super) screen_panel: crate::ui::screen::ScreenPanel,
    /// The empty state's field that filters the families it lists.
    pub(super) recent_filter: Entity<TextInput>,
    /// Draws the list again as the filter is typed into.
    _recent_typed: Subscription,
    /// The Runs panel: the family of the run on screen, the runs picked
    /// in it, its folds and its chosen comparison.
    pub(super) runs: RunsPanel,
    /// What the right column shows: "At this step", the Runs panel, the
    /// file viewer or the source panel.
    pub(super) right_tab: RightTab,
    /// Whether the Runs panel has a tab, which the runs pill opens and the
    /// tab's x takes away.
    pub(super) runs_tab: bool,
    /// Whether the bookmarks have a tab, which "All bookmarks" opens.
    pub(super) bookmarks_tab: bool,
    /// How the panels share the window, which their edges drag.
    pub(super) splits: Splits,
    /// The edge being dragged, if one is.
    pub(super) split_drag: Option<Drag>,
    /// Where the areas the edges divide were last painted.
    pub(super) measured: Rc<Measured>,
    /// The Open link dialog, when it is open.
    pub(super) link_dialog: Option<LinkDialog>,
    pub(super) step: u64,
    /// What belongs to the run on screen and goes with it.
    pub(super) shown: Shown,
    /// The step readout's field, while a step is being typed.
    pub(super) step_entry: Option<StepEntry>,
    /// How far along the track the pointer is, while it is over it.
    pub(super) hover: Option<f32>,
    /// How far along the switch band the pointer is, while it is over it.
    pub(super) band_hover: Option<f32>,
    /// The searchable text of the run on screen, as far as it is built.
    /// Another run on screen drops it.
    pub(super) search_index: Indexed,
    /// Where the "Stop at" menu opened, while it is open.
    pub(super) stride_menu: Option<gpui::Point<gpui::Pixels>>,
    pub(super) log_filter: LogFilter,
    pub(super) log_scroll: UniformListScrollHandle,
    pub(super) files_scroll: UniformListScrollHandle,
    /// The At this step column's scroll, which tells whether cards are
    /// hidden below its foot.
    pub(super) at_step_scroll: gpui::ScrollHandle,
    /// Whether the pointer is dragging the playhead. Shared with the
    /// timeline's mouse listeners, which outlive a render.
    pub(super) dragging: Rc<Cell<bool>>,
    pub(super) notices: Notices,
    /// The license, the dialog to enter one, and the reminder.
    pub(super) licensing: Licensing,
    /// The focus the guided tour's callout takes while the tour runs.
    pub(super) tour_focus: FocusHandle,
    /// Whether the shortcut sheet is open, and the focus it takes.
    pub(super) shortcuts_open: bool,
    pub(super) shortcuts_focus: FocusHandle,
    /// Supervised local gRPC Unix domain socket daemon (desktop builds).
    pub(super) api_daemon: Option<Arc<crate::api_daemon::ApiDaemon>>,
    /// Whether the API / CLI / SDK info dialog is open, and its keyboard focus handles.
    pub(super) api_dialog_open: bool,
    pub(super) api_dialog_focus: crate::ui::api_dialog::ApiDialogFocus,
    /// Selected destination directory for installing the `rewind` CLI symlink.
    pub(super) cli_install_dir: PathBuf,
    /// True while a CLI install/uninstall action is running on a worker thread.
    pub(super) cli_installing: bool,
    /// The searches for who wrote values the source panel shows, and the
    /// one on screen.
    pub(super) blames: crate::ui::blame::Blames,
    /// The Threads tab, while it is open.
    pub(super) lanes: Option<crate::ui::lanes::LanesPanel>,
    /// The Time tab, while it is open.
    pub(super) time: Option<crate::ui::time::TimePanel>,
    /// The chains and reports of the runs the Time tab was opened on.
    pub(super) times: crate::ui::time::Times,
    /// The latest check from a step, running or done, of the run on
    /// screen or of one shown before. Its card shows only with its run.
    pub(super) sweep: Option<crate::ui::sweep::Sweep>,
    /// What the amber button does at the playhead, and where its menu
    /// opened, while it is open.
    pub(super) here_action: crate::sweep::HereAction,
    /// Which toolbar is shown, and what it has learned of the full row's
    /// width; written as the toolbar is laid out.
    pub(super) toolbar: Rc<Cell<crate::ui::toolbar::ToolbarMemory>>,
    pub(super) here_menu: Option<gpui::Point<gpui::Pixels>>,
    /// A press on the title bar that the next motion turns into a window
    /// move.
    pub(super) titlebar_armed: bool,
    /// The text selection, the context menu, and where lines were drawn.
    pub(super) selecting: SelectionState,
    /// The terminal pane, while a shell or gdb is open in it.
    pub(super) terminal: Option<TerminalPane>,
    /// The export the engine is writing, if any.
    pub(super) exporting: Option<ExportJob>,
    /// The window title last set, to set it only when it changes.
    title: Option<String>,
    /// The browser's address bar, kept on the exports on screen.
    #[cfg(target_family = "wasm")]
    pub(super) address_bar: crate::web::AddressBar,
    /// The number of the newest fetch or file open the page has told the
    /// browser viewer of; what an older one brings is dropped.
    #[cfg(target_family = "wasm")]
    pub(super) page_newest: Option<Request>,
}

/// What belongs to the run on screen: the panels open on it, its
/// bookmarks, and where the user is in it. Showing a run replaces the
/// whole of it, so nothing of the run before stays behind; the same run
/// shown again, as a change of comparison does, keeps the user's place
/// (`keep_place_of`). A field added here is reset with the rest, which
/// a field of the scrubber reset by hand in `show` was not.
pub(super) struct Shown {
    /// The steps the playhead jumped from, for Back and Forward.
    pub(super) history: History<Place>,
    /// What Previous and Next stop at.
    pub(super) stride: Stride,
    /// The steps the timeline is zoomed in on; None shows the whole run.
    pub(super) view: Option<View>,
    /// The row picked in the process tree, whose card "At this step"
    /// shows in place of the last event's.
    pub(super) picked_row: Option<crate::proc_card::Pick>,
    /// The search box, while it is open.
    pub(super) search: Option<SearchBox>,
    /// The run's bookmarks.
    pub(super) bookmarks: Bookmarks,
    /// The bookmark note dialog, while it is open.
    pub(super) bookmark_editor: Option<BookmarkEditor>,
    /// The switch density the band last drew, kept while the view it was
    /// made for is the one shown. Two runs of the same length have the
    /// same view, so the view alone does not tell their densities apart:
    /// another run on screen drops it.
    pub(super) band: Option<Rc<crate::density::Density>>,
    /// The playhead and line count the log last followed, so that a
    /// render that does not move the playhead leaves the user's scroll.
    pub(super) log_followed: Option<(u64, LogFilter)>,
    pub(super) files_followed: Option<usize>,
    pub(super) forks: Vec<ForkMark>,
    /// The guided tour, while it runs.
    pub(super) tour: Option<Tour>,
    /// The file viewer, while a file is open in it.
    pub(super) viewer: Option<FileViewer>,
    /// The source panel, while it is open; it shares the file viewer's
    /// place.
    pub(super) source: Option<SourcePanel>,
    /// The two-run file view, while it is open.
    pub(super) file_diff: Option<crate::ui::file_diff::FileDiffPanel>,
}

impl Shown {
    /// Nothing open on a run with `bookmarks`, the user's place at the
    /// start.
    pub(super) fn fresh(bookmarks: Bookmarks) -> Shown {
        Shown {
            history: History::default(),
            stride: Stride::Every,
            view: None,
            picked_row: None,
            search: None,
            bookmarks,
            bookmark_editor: None,
            band: None,
            log_followed: None,
            files_followed: None,
            forks: Vec::new(),
            tour: None,
            viewer: None,
            source: None,
            file_diff: None,
        }
    }

    /// Takes the user's place in the run from `previous`, the same run
    /// shown before: the steps jumped from, the stride, the zoom and the
    /// picked row. The rest of `previous` is dropped, which stops the
    /// work its panels had running.
    pub(super) fn keep_place_of(&mut self, previous: Shown) {
        let Shown {
            history,
            stride,
            view,
            picked_row,
            search: _,
            bookmarks: _,
            bookmark_editor: _,
            band: _,
            log_followed: _,
            files_followed: _,
            forks: _,
            tour: _,
            viewer: _,
            source: _,
            file_diff: _,
        } = previous;
        self.history = history;
        self.stride = stride;
        self.view = view;
        self.picked_row = picked_row;
    }
}

impl Scrubber {
    pub fn new(launch: Launch, fonts: Fonts, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        // Lookups still running when the app quits are stopped, as
        // dropping the viewer and the source panel stops them, and so are
        // the forks, imports, exports and removals the engine runs.
        let on_quit = cx.on_app_quit(|this: &mut Scrubber, _| {
            this.close_run_panels();
            this.engine.stop_all();
            if let Some(daemon) = &this.api_daemon {
                daemon.stop();
            }
            async {}
        });
        let recent_filter = cx.new(|cx| {
            let style = TextInputStyle {
                placeholder: "Filter by name, derivation or run id".into(),
                placeholder_color: rgb(theme::MUTED).into(),
                caret_color: rgb(theme::AMBER).into(),
                selection_color: rgba(theme::FOCUS_RING_A).into(),
            };
            TextInput::new(style, cx)
        });
        let recent_typed = cx.observe(&recent_filter, |_, _, cx| cx.notify());
        let cli_install_dir = launch
            .api_daemon
            .as_ref()
            .and_then(|d| {
                let snap = d.snapshot();
                crate::cli_install::find_existing_install_dir(Path::new(&snap.bundle.rewind_bin))
            })
            .unwrap_or_else(|| crate::cli_install::InstallPreset::SystemLocal.dir());
        let mut this = Scrubber {
            _on_quit: on_quit,
            recent_filter,
            _recent_typed: recent_typed,
            focus,
            fonts,
            engine: launch.engine,
            session: None,
            loading: None,
            loading_compare: None,
            opening: None,
            importing: None,
            requests: Requests::default(),
            runs_readings: Readings::default(),
            file_answers: Answers::default(),
            dir_answers: Answers::default(),
            place_answers: Answers::default(),
            link_dialog: None,
            recent: Vec::new(),
            recent_clusters: Vec::new(),
            cluster_panel: crate::ui::cluster::ClusterPanel::default(),
            screen_panel: crate::ui::screen::ScreenPanel::default(),
            runs: RunsPanel::default(),
            right_tab: RightTab::AtStep,
            runs_tab: false,
            bookmarks_tab: false,
            splits: Splits::load_kept(),
            split_drag: None,
            measured: Rc::new(Measured::default()),
            step: 0,
            shown: Shown::fresh(Bookmarks::default()),
            step_entry: None,
            stride_menu: None,
            search_index: Indexed::default(),
            hover: None,
            band_hover: None,
            log_filter: LogFilter::Output,
            log_scroll: UniformListScrollHandle::new(),
            files_scroll: UniformListScrollHandle::new(),
            at_step_scroll: gpui::ScrollHandle::new(),
            dragging: Rc::new(Cell::new(false)),
            notices: Notices::default(),
            licensing: Licensing::load(),
            tour_focus: cx.focus_handle(),
            shortcuts_open: false,
            shortcuts_focus: cx.focus_handle(),
            api_daemon: launch.api_daemon,
            api_dialog_open: false,
            api_dialog_focus: crate::ui::api_dialog::ApiDialogFocus::new(cx),
            cli_install_dir,
            cli_installing: false,
            titlebar_armed: false,
            selecting: SelectionState::default(),
            terminal: None,
            exporting: None,
            blames: Default::default(),
            lanes: None,
            time: None,
            times: Default::default(),
            sweep: None,
            here_action: crate::sweep::HereAction::Fork,
            toolbar: Rc::default(),
            here_menu: None,
            title: None,
            #[cfg(target_family = "wasm")]
            address_bar: crate::web::AddressBar::default(),
            #[cfg(target_family = "wasm")]
            page_newest: None,
        };
        #[cfg(target_family = "wasm")]
        this.listen_to_page(window, cx);
        if let Some(session) = launch.session {
            this.show(session, launch.step, cx);
            if launch.right == RightColumn::Source {
                this.open_source(cx);
            }
        } else {
            this.reload_runs(cx);
        }
        this.check_engine(cx);
        // Keep observing the embedded UDS gRPC daemon for the lifetime of this
        // view so startup readiness, external-owner takeover, restarts, and
        // failures always refresh the header API pill and modal.
        if let Some(daemon) = this.api_daemon.clone() {
            cx.spawn(async move |this, cx| {
                let mut last = daemon.snapshot().status;
                loop {
                    let interval = if matches!(last, crate::api_daemon::ApiStatus::Starting) {
                        Duration::from_millis(150)
                    } else {
                        Duration::from_secs(1)
                    };
                    cx.background_executor().timer(interval).await;
                    let current = daemon.snapshot().status;
                    if current != last {
                        last = current;
                        if this.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    } else if this.upgrade().is_none() {
                        break;
                    }
                }
            })
            .detach();
        }
        this
    }

    /// Asks the engine its version once, at start, in the background, and
    /// says so when it is missing or of another version than the app: an
    /// older engine lacks commands the app runs, and its refusals would
    /// show where the answers go.
    fn check_engine(&mut self, cx: &mut Context<Self>) {
        // The browser build has no engine to ask.
        if cfg!(target_family = "wasm") {
            return;
        }
        let engine = self.engine.clone();
        let asked = crate::jobs::on_own_thread(move || engine.version());
        cx.spawn(async move |this, cx| {
            let result = asked.await;
            let _ = this.update(cx, |this, cx| this.engine_checked(result, cx));
        })
        .detach();
    }

    fn engine_checked(&mut self, result: EngineResult<EngineVersion>, cx: &mut Context<Self>) {
        match result {
            Ok(engine) => {
                if let Some(warning) = engine.mismatch(APP_VERSION) {
                    self.notify_user(NoticeTone::Error, CLI_ANOTHER_VERSION, warning, cx);
                }
            }
            Err(EngineError::Missing { program }) => self.notify_user(
                NoticeTone::Info,
                CLI_NOT_INSTALLED,
                cli_not_installed_body(&program),
                cx,
            ),
            Err(e) => self.report(CLI_NO_VERSION, e, cx),
        }
    }

    /// Puts a session on screen with the playhead at `step`, or at the
    /// failure, or at the end.
    pub(super) fn show(&mut self, session: Session, step: Option<u64>, cx: &mut Context<Self>) {
        let timeline = &session.run.timeline;
        let start = step
            .or(timeline.failure.map(|f| f.step))
            .unwrap_or(timeline.total)
            .min(timeline.total);
        if let Some(warning) = &session.run.manifest_warning {
            self.notify_user(NoticeTone::Error, "Manifest ignored", warning.clone(), cx);
        }
        if let Some(why) = &session.unopened_compare {
            self.notify_user(
                NoticeTone::Info,
                "Opened without a comparison",
                format!("The run to compare with did not open: {why}"),
                cx,
            );
        }
        // What was open on the run before goes; the same run shown again,
        // as a change of comparison does, keeps the user's place in it.
        // The search index is of the run it was built for, and the
        // blames are of its source.
        let same_run = self.shows_run_of(&session);
        let previous =
            std::mem::replace(&mut self.shown, Shown::fresh(load_bookmarks(&session.run)));
        if same_run {
            self.shown.keep_place_of(previous);
        } else {
            drop(previous);
            self.search_index.another_run();
            self.blames.leave_run();
        }
        let same_cluster = self
            .session
            .as_ref()
            .and_then(|s| s.cluster.as_ref())
            .map(|c| &c.dir)
            == session.cluster.as_ref().map(|c| &c.dir);
        self.step = start;
        let keeps = match self.right_tab {
            RightTab::Runs | RightTab::Bookmarks | RightTab::Threads | RightTab::Time => true,
            RightTab::Cluster => session.cluster.is_some(),
            RightTab::Screen => session.cluster.as_ref().is_some_and(|c| c.has_display()),
            RightTab::Compare => session.other.is_some(),
            RightTab::AtStep | RightTab::File | RightTab::FileDiff | RightTab::Source => false,
        };
        if !keeps {
            self.right_tab = RightTab::AtStep;
        }
        // Landing on a newly opened cluster opens Screen automatically when a
        // node has a paravirtual display (`/dev/fb0`), otherwise Cluster.
        let mut sync_screen = false;
        if let Some(cluster) = session.cluster.as_ref() {
            if !same_cluster {
                self.cluster_panel = crate::ui::cluster::ClusterPanel::default();
                self.screen_panel.cancel_in_flight();
                self.screen_panel = crate::ui::screen::ScreenPanel::default();
                if cluster.has_display() {
                    self.right_tab = RightTab::Screen;
                    sync_screen = true;
                    // When no explicit step was requested on a display cluster,
                    // land on the last recorded HID action (before shutdown
                    // clears /dev/fb0) so the desktop is immediately visible.
                    if step.is_none()
                        && let Some(node_idx) = session.cluster_node
                        && let Some(act) = cluster
                            .hid_actions
                            .iter()
                            .rev()
                            .find(|a| a.kind != crate::cluster::HidActionKind::Move)
                    {
                        let target_ns = act.at_ns.saturating_add(100_000_000).min(cluster.total_ns);
                        self.step = cluster.step_for_ns(node_idx, target_ns, &session.run.timeline.trace);
                    }
                } else {
                    self.right_tab = RightTab::Cluster;
                }
            } else if self.right_tab == RightTab::Screen {
                sync_screen = true;
            }
        } else {
            self.screen_panel.cancel_in_flight();
        }
        self.selecting.selection = None;

        // A replayable export goes into the engine's runs, where it can
        // be forked, while it is on screen.
        let replayable = match &session.run.origin {
            Origin::Export(export) if export.replayable => Some(export.file.clone()),
            _ => None,
        };
        // The example's two runs are its family, for the tour; they are
        // not among the engine's runs. In the browser, where there are no
        // engine's runs, every session's runs are its family.
        if session.run.origin == Origin::Example || cfg!(target_family = "wasm") {
            let now = crate::clock::now();
            let runs = std::iter::once(&session.run)
                .chain(session.other.as_ref())
                .filter_map(|run| {
                    Some(RunEntry::from_manifest(
                        &run.path,
                        run.manifest.as_ref()?,
                        now,
                        Executing::No,
                    ))
                })
                .collect();
            self.runs.set_family(Some(Family { runs }));
        }

        // The engine's runs are read after the run is on screen, for its
        // family and the forks it has.
        self.session = Some(session);
        if let Some(file) = replayable.filter(|_| !cfg!(target_family = "wasm")) {
            self.bring_in(file, cx);
        }
        self.lanes_session_changed();
        self.time_session_changed(cx);
        self.reload_runs(cx);
        if sync_screen {
            self.screen_playhead_moved(cx);
        }
        cx.notify();
    }

    /// Whether the run on screen is `session`'s run, by its id. Runs
    /// without an id, as a bare trace is, are never told to be the same.
    fn shows_run_of(&self, session: &Session) -> bool {
        self.session
            .as_ref()
            .is_some_and(|shown| shown.run.id().is_some() && shown.run.id() == session.run.id())
    }

    /// Puts `run` on screen in place of the export it was imported from:
    /// the same run, now read from the engine's runs. The run it is
    /// compared with stays the run it is: read again from the directory
    /// it was unpacked into, a compared export would pass for a run of
    /// this machine. The playhead, the search, the note dialog, the tabs
    /// and the selection stay as the user left them while the import ran,
    /// and the bookmarks on screen move to the imported run's directory.
    fn show_imported(&mut self, run: crate::run::Run, cx: &mut Context<Self>) {
        let Some(shown) = self.session.take() else {
            return;
        };
        let same_run = shown.run.id().is_some() && shown.run.id() == run.id();
        let session = shown.with_run(run);

        // A run that cannot be told to be the one that was on screen is
        // shown as any run is, at the playhead's step.
        if !same_run {
            let step = self.step;
            self.show(session, Some(step), cx);
            return;
        }

        // The bookmarks on screen hold what was marked while the import
        // ran; the imported run's directory holds only what the export
        // carried.
        if let Some(dir) = bookmarks_dir(&session.run) {
            let (bookmarks, written) = std::mem::take(&mut self.shown.bookmarks).moved_to(&dir);
            self.shown.bookmarks = bookmarks;
            if let Err(e) = written {
                self.notify_user(
                    NoticeTone::Error,
                    "Could not save the bookmarks",
                    format!("{}: {e}", dir.display()),
                    cx,
                );
            }
        }

        self.session = Some(session);

        // The panels that said the run was still being imported ask the
        // engine now, and the Runs panel reads the run's family.
        self.viewer_run_imported(cx);
        self.file_diff_run_imported(cx);
        self.source_run_imported(cx);
        self.reload_runs(cx);
        cx.notify();
    }

    /// Reads the engine's runs in the background after they changed, for
    /// the families the empty state lists and the family of the run on
    /// screen.
    pub(super) fn reload_runs(&mut self, cx: &mut Context<Self>) {
        self.read_runs(Reread::Changed, cx);
    }

    /// Reads the engine's runs in the background, one scan at a time. A
    /// scan reads every run's manifest, so a scan asked for while one runs
    /// starts none; a scan the runs changed under is dropped and made
    /// again, so a scan from before a delete is never the one shown.
    fn read_runs(&mut self, why: Reread, cx: &mut Context<Self>) {
        // The browser has no engine's runs to read.
        if cfg!(target_family = "wasm") {
            return;
        }
        let Some(request) = self.runs_readings.ask(why, &mut self.requests) else {
            return;
        };
        let read = cx.background_executor().spawn(async move {
            let runs = crate::engine::runs_dir()
                .map(|dir| scan(&dir))
                .unwrap_or_default();
            let clusters = crate::engine::clusters_dir()
                .map(|dir| crate::cluster::scan_clusters(&dir))
                .unwrap_or_default();
            (runs, clusters)
        });
        cx.spawn(async move |this, cx| {
            let (runs, clusters) = read.await;
            let _ = this.update(cx, |this, cx| match this.runs_readings.finished(request) {
                Finished::Show => this.apply_runs(runs, clusters, cx),
                Finished::ReadAgain => this.read_runs(Reread::Changed, cx),
                Finished::Drop => {}
            });
        })
        .detach();
    }

    /// Shows `runs` and `clusters`, the engine's recorded runs and multi-node
    /// clusters: the empty state lists both and the Runs panel shows the family
    /// of the run on screen.
    fn apply_runs(
        &mut self,
        runs: Vec<RunEntry>,
        clusters: Vec<crate::cluster::ClusterEntry>,
        cx: &mut Context<Self>,
    ) {
        let running = runs.iter().any(|r| r.progress == Progress::Running);
        let origin = self.session.as_ref().map(|s| &s.run.origin);
        if origin != Some(&Origin::Example) {
            let shown = self
                .session
                .as_ref()
                .filter(|s| s.run.origin == Origin::Local)
                .and_then(|s| s.run.id())
                .map(ToString::to_string);
            self.runs
                .set_family(shown.and_then(|id| family_of(runs.clone(), &id)));
        }
        self.recent = families(runs);
        self.recent_clusters = clusters;
        if running {
            self.watch_running(cx);
        }
        cx.notify();
    }

    /// Reads the engine's runs again every RUNNING_POLL while a fork made
    /// here or any run the engine executes is running, so the Runs panel
    /// lists a fork as running once its directory appears, and as how it
    /// ended once it finishes.
    pub(super) fn watch_running(&mut self, cx: &mut Context<Self>) {
        if self.runs.watching {
            return;
        }
        self.runs.watching = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(RUNNING_POLL).await;
                let more = this.update(cx, |this, cx| {
                    let forking = this
                        .shown
                        .forks
                        .iter()
                        .any(|f| f.state == ForkState::Pending);
                    if !forking && !this.runs.any_running() {
                        this.runs.watching = false;
                        return false;
                    }
                    this.read_runs(Reread::Poll, cx);
                    true
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// The runs pill: shows the Runs panel, opening its tab, or closes
    /// the tab when the panel shows.
    pub(super) fn toggle_runs(&mut self, cx: &mut Context<Self>) {
        if self.right_tab == RightTab::Runs {
            self.close_tab(RightTab::Runs, cx);
            return;
        }
        self.select_tab(RightTab::Runs, cx);
    }

    /// Opens a run of the family, compared with the run
    /// [`Family::compare_with`] names unless another comparison is pinned.
    pub(super) fn open_family_run(&mut self, run: RunEntry, cx: &mut Context<Self>) {
        // A run the engine is still executing has no trace to open yet.
        if run.progress == Progress::Running {
            self.notify_user(
                NoticeTone::Info,
                format!("Run {} is still running", short_id(&run.id)),
                STILL_RUNNING,
                cx,
            );
            return;
        }
        // The example's runs, and in the browser every session's, are the
        // session's own and are not on disk: the click swaps to the
        // compared run, or keeps the run on screen.
        let in_memory =
            |s: &Session| s.run.origin == Origin::Example || cfg!(target_family = "wasm");
        if let Some(session) = self.session.as_ref().filter(|s| in_memory(s)) {
            if own_run_click(session, &run.id) == OwnRunClick::ShowCompared {
                self.show_other_run(None, cx);
            }
            return;
        }
        // The chosen comparison holds, except against the run itself.
        // Without one, the run is compared with the run it hangs under in
        // the panel, which for a run from boot is not in its manifest, or
        // for a window rewind check narrowed, with the window one step
        // shorter, as check reports the two.
        let above = self
            .runs
            .family
            .as_ref()
            .and_then(|f| f.compare_with(&run))
            .map(|r| r.dir.clone());
        let compare = self
            .runs
            .pinned_compare
            .clone()
            .filter(|pinned| *pinned != run.dir)
            .or(above);
        self.open(run.dir, compare, cx);
    }

    /// The Runs panel's rows as it draws them, folded as the user left
    /// them. The runs on screen and compared always have rows of their own.
    pub(super) fn runs_rows(&self) -> Rc<Vec<Row>> {
        let ids = |run: Option<&crate::run::Run>| {
            run.and_then(|r| r.id())
                .map(ToString::to_string)
                .unwrap_or_default()
        };
        let shown = ids(self.session.as_ref().map(|s| &s.run));
        let compared = ids(self.session.as_ref().and_then(|s| s.other.as_ref()));
        self.runs.rows(&shown, &compared)
    }

    /// How many forks of the family repeat an older fork's trace.
    pub(super) fn identical_forks(&self) -> usize {
        self.runs.identical()
    }

    /// The folding row that Runs panel row `index` goes with, as the id
    /// of the schedule 0 run it is under and whether it is folded.
    pub(super) fn fold_for_row(&self, index: usize) -> Option<(String, RowKind)> {
        self.runs.fold_for_row(&self.runs_rows(), index)
    }

    /// Shows the runs a folding row stands for, or folds them again.
    pub(super) fn toggle_fold(&mut self, under: &str, cx: &mut Context<Self>) {
        self.runs.toggle_fold(under);
        cx.notify();
    }

    /// Opens `run` compared with the run on screen.
    /// Compares the run on screen with `run`, and keeps comparing with it
    /// as other runs are opened from the Runs panel.
    pub(super) fn compare_against(&mut self, run: RunEntry, cx: &mut Context<Self>) {
        let Some(shown) = self.session.as_ref().map(|s| s.run.path.clone()) else {
            return;
        };
        self.runs.pinned_compare = Some(run.dir.clone());
        self.open(shown, Some(run.dir), cx);
    }

    /// Drops the chosen comparison: the run on screen, and every run
    /// opened after, is compared with its parent again.
    pub(super) fn compare_with_parents(&mut self, cx: &mut Context<Self>) {
        self.runs.pinned_compare = None;
        let Some(shown) = self.session.as_ref().map(|s| s.run.path.clone()) else {
            return;
        };
        let above = self.runs.family.as_ref().and_then(|f| {
            let run = f.runs.iter().find(|r| r.dir == shown)?;
            f.tree_parent(run).map(|r| r.dir.clone())
        });
        self.open(shown, above, cx);
    }

    /// A press on Runs panel row `index` with a modifier: Ctrl picks or
    /// unpicks the run, Shift picks every run from the last one picked.
    /// Returns whether the press was a pick, which a click then ignores.
    pub(super) fn pick_run(
        &mut self,
        index: usize,
        modifiers: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        let how = if modifiers.shift {
            Pick::Range
        } else if modifiers.control || modifiers.platform {
            Pick::Toggle
        } else {
            Pick::Open
        };
        let picked = self.runs.pick(&self.runs_rows(), index, how);
        if picked {
            cx.notify();
        }
        picked
    }

    /// Picks every run in the Runs panel.
    pub(super) fn pick_all_runs(&mut self, cx: &mut Context<Self>) {
        self.runs.pick_all();
        cx.notify();
    }

    /// A right click on row `index`: the row joins the pick unless it is
    /// in it already, when the click acts on every picked run.
    pub(super) fn pick_for_menu(&mut self, index: usize) {
        let rows = self.runs_rows();
        self.runs.pick_for_menu(&rows, index);
    }

    /// The runs the Runs panel's menu acts on: the picked ones, in the
    /// panel's order.
    pub(super) fn runs_menu_targets(&self) -> Vec<RunEntry> {
        self.runs.menu_targets()
    }

    /// Deletes `runs` and their forks: a single fork with no forks of its
    /// own at once, anything more once the user says so.
    pub(super) fn ask_delete_runs(
        &mut self,
        runs: Vec<RunEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(deletion) = self.runs.deletion(&runs) else {
            return;
        };
        let Some(question) = deletion.question else {
            self.remove_runs(deletion.dirs, window, cx);
            return;
        };
        self.offer(
            NoticeTone::Info,
            question,
            "Their traces and keyframes are deleted from Rewind's runs. Pages other runs share stay.",
            vec![NoticeAction::RemoveRuns(deletion.dirs), NoticeAction::Dismiss],
            cx,
        );
    }

    /// Has the engine delete the runs in `dirs` and their forks. When the
    /// run on screen was one of them, the nearest run left above it takes
    /// its place, or the empty state when none is; when the compared run
    /// was, the run on screen stays alone. A failure part of the way is
    /// reported, and the runs removed before it are taken off all the
    /// same.
    fn remove_runs(&mut self, dirs: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        // The answer is taken with the window: when no run is left to
        // show, the keyboard goes back to the scrubber.
        let engine = self.engine.clone();
        let task = crate::jobs::on_own_thread(move || remove_each(&dirs, |dir| engine.remove(dir)));
        cx.spawn_in(window, async move |this, cx| {
            let (removed, failed) = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(e) = failed {
                    this.report("Could not delete", e, cx);
                }
                this.runs_removed(removed, window, cx);
                this.reload_runs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Takes the runs with the ids in `removed`, which the engine
    /// deleted, off the screen: out of the pick, the chosen comparison,
    /// the check and the session.
    fn runs_removed(&mut self, removed: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        if removed.is_empty() {
            return;
        }
        let in_removed = |dir: &Path| removed.iter().any(|id| dir.ends_with(id));
        self.runs.picked.retain(|id| !removed.contains(id));

        // A comparison chosen with a run that is gone is dropped, or
        // every run opened after would be compared with nothing.
        self.runs.pinned_compare = self
            .runs
            .pinned_compare
            .take()
            .filter(|dir| !in_removed(dir));

        // A check of a run that is gone has no run to show its card with,
        // and its forks went with the run.
        if self.sweep.as_ref().is_some_and(|s| in_removed(&s.run)) {
            self.sweep = None;
        }

        // A run still being read when it was deleted must not come on
        // screen when its reading ends, and one read beside a deleted run
        // is read again without it.
        let reopen = match open_after_delete(
            &removed,
            self.loading.as_deref(),
            self.loading_compare.as_deref(),
        ) {
            OpenAfterDelete::Stands => None,
            OpenAfterDelete::Dropped => {
                self.opening = None;
                self.loading = None;
                self.loading_compare = None;
                None
            }
            OpenAfterDelete::Alone(dir) => Some(dir),
        };

        // What is left of the session on screen.
        let id_of =
            |run: Option<&crate::run::Run>| run.and_then(|r| r.id()).map(ToString::to_string);
        let shown = id_of(self.session.as_ref().map(|s| &s.run));
        let compared = id_of(self.session.as_ref().and_then(|s| s.other.as_ref()));
        let after = after_delete(
            &removed,
            shown.as_deref(),
            compared.as_deref(),
            self.runs.family.as_ref(),
        );
        match &after {
            AfterDelete::Stays | AfterDelete::Replaced(_) => {}
            AfterDelete::Alone => self.drop_comparison(),
            AfterDelete::Gone => {
                self.session = None;
                self.runs.set_family(None);
                self.close_run_panels();

                // A field that was closed may have had the keyboard, and a
                // window whose focused field is gone sends its keys to no
                // one.
                window.focus(&self.focus, cx);
            }
        }
        self.notify_user(
            NoticeTone::Info,
            match removed.len() {
                1 => "Deleted 1 run".to_string(),
                n => format!("Deleted {n} runs"),
            },
            removed
                .iter()
                .map(|id| short_id(id))
                .collect::<Vec<_>>()
                .join(", "),
            cx,
        );
        if let Some(dir) = reopen {
            self.open(dir, None, cx);
        }

        // A run the user asked for meanwhile, and that is left, is on its
        // way to the screen: the run above the deleted one gives way.
        if let AfterDelete::Replaced(dir) = after
            && self.opening.is_none()
        {
            self.open(dir, None, cx);
        }
    }

    /// Closes the panels that hold one run's answers and engine jobs, and
    /// the fields over the run that search it, note a step of it and take
    /// a step of it to go to, as when the app quits or the run on screen
    /// is deleted with no run to take its place. Dropping a panel stops
    /// the engine command it waits on.
    fn close_run_panels(&mut self) {
        self.blames.stop_all();
        self.screen_panel.cancel_in_flight();
        self.shown.viewer = None;
        self.shown.file_diff = None;
        self.shown.source = None;
        self.lanes = None;
        self.time = None;
        self.sweep = None;
        self.shown.search = None;
        self.shown.bookmark_editor = None;
        self.step_entry = None;
        self.right_tab = RightTab::AtStep;
    }

    /// Leaves the run on screen alone, once the run it was compared with
    /// is gone: the tabs that compare two runs close, and the lanes show
    /// the one run.
    fn drop_comparison(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let replays = session.replays;
        let cluster = session.cluster;
        let cluster_node = session.cluster_node;
        let mut alone = Session::new(session.run, None);
        alone.replays = replays;
        alone.cluster = cluster;
        alone.cluster_node = cluster_node;
        self.session = Some(alone);
        self.close_comparison_tabs();

        // A selection in a card or tab that compared the two runs would
        // now cover other text.
        self.selecting.selection = None;
        self.lanes_session_changed();
    }

    /// Closes the tabs that compare two runs, when the session has one
    /// run only.
    fn close_comparison_tabs(&mut self) {
        self.shown.file_diff = None;
        if matches!(self.right_tab, RightTab::Compare | RightTab::FileDiff) {
            self.right_tab = RightTab::AtStep;
        }
    }

    /// Opens a family from the empty state: a failing run compared with a
    /// passing one when it has both, else its base run, with "At this
    /// step" showing where the two part.
    pub(super) fn open_family(&mut self, family: &Family, cx: &mut Context<Self>) {
        self.right_tab = RightTab::AtStep;
        self.runs.pinned_compare = None;
        let (run, compare) = family.to_open();
        self.open(run.dir.clone(), compare.map(|c| c.dir.clone()), cx);
    }

    /// Has the engine remove the forks that repeat an older fork's trace,
    /// under each run of the family that has some, then reads the runs
    /// again.
    pub(super) fn prune_identical(&mut self, cx: &mut Context<Self>) {
        let Some(family) = &self.runs.family else {
            return;
        };
        let roots: Vec<PathBuf> = family
            .roots_with_identical()
            .into_iter()
            .map(|r| r.dir)
            .collect();
        if roots.is_empty() {
            return;
        }
        self.runs.pruning = true;
        cx.notify();
        self.with_engine(
            cx,
            move |engine| {
                let mut removed = Vec::new();
                for root in &roots {
                    removed.extend(engine.prune_identical(root)?);
                }
                Ok(removed)
            },
            |this, result, cx| {
                this.runs.pruning = false;
                match result {
                    Ok(removed) => this.notify_user(
                        NoticeTone::Info,
                        format!(
                            "Deleted {} identical fork{}",
                            removed.len(),
                            if removed.len() == 1 { "" } else { "s" }
                        ),
                        "Each repeated the trace of an older fork, which is kept.",
                        cx,
                    ),
                    Err(e) => this.report("Could not delete identical forks", e, cx),
                }
                this.reload_runs(cx);
            },
        );
    }

    /// Imports the export `file` into the engine's runs in the background,
    /// then shows the imported run in the export's place, with the panels
    /// as they are, so the shell, gdb, fork and file buttons work on it. The app already has the file, so
    /// nothing is downloaded again. A failure leaves the trace on screen.
    fn bring_in(&mut self, file: PathBuf, cx: &mut Context<Self>) {
        let request = self.requests.issue();
        self.importing = Some(request);
        let engine = self.engine.clone();
        let read = crate::jobs::on_own_thread({
            let file = file.clone();
            move || {
                let imported = engine.import(&file).map_err(|e| e.to_string())?;
                crate::run::Run::open(&imported.dir).map_err(|e| format!("{e:#}"))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                // An import started after this one is the one to wait on.
                if this.importing != Some(request) {
                    return;
                }
                this.importing = None;

                // Another run opened meanwhile keeps the screen.
                let still_shown = matches!(
                    this.session.as_ref().map(|s| &s.run.origin),
                    Some(Origin::Export(export)) if export.file == file
                );
                if !still_shown {
                    return;
                }
                match result {
                    Ok(run) => this.show_imported(run, cx),
                    Err(message) => this.notify_user(
                        NoticeTone::Info,
                        "Shown from its trace",
                        format!(
                            "Importing the run into Rewind did not work, so the shell, gdb and forks are off: {message}"
                        ),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Sets the window title to the run's (or cluster + node's) name when it changes.
    pub(super) fn sync_title(&mut self, window: &mut Window) {
        let title = match &self.session {
            Some(s) => match (&s.cluster, s.cluster_node) {
                (Some(c), Some(idx)) => format!(
                    "Rewind \u{b7} {} \u{b7} {}",
                    c.manifest.name,
                    c.node_name(idx)
                ),
                _ => format!("Rewind \u{b7} {}", s.run.label()),
            },
            None => "Rewind".to_string(),
        };
        if self.title.as_deref() == Some(title.as_str()) {
            return;
        }
        window.set_window_title(&title);
        self.title = Some(title);
    }

    /// Moves the playhead to `step`, clamped to the run.
    pub(super) fn go_to(&mut self, step: u64, cx: &mut Context<Self>) {
        let Some(session) = &self.session else {
            return;
        };
        let step = step.min(session.run.timeline.total);
        if step == self.step {
            return;
        }
        self.step = step;
        self.keep_playhead_in_view();

        // The lists and cards say what is true at the playhead, so a
        // selection in them would now cover other text.
        self.clear_selection_in(&[
            Surface::Processes,
            Surface::Files,
            Surface::EventCard,
            Surface::Divergence,
        ]);
        // Only the tab on screen follows the playhead; one behind it
        // catches up when it is chosen.
        match self.right_tab {
            RightTab::File => self.playhead_moved(cx),
            RightTab::FileDiff => self.file_diff_playhead_moved(cx),
            RightTab::Source => self.source_playhead_moved(cx),
            RightTab::Threads => self.lanes_playhead_moved(cx),
            RightTab::Screen => self.screen_playhead_moved(cx),
            RightTab::AtStep
            | RightTab::Cluster
            | RightTab::Compare
            | RightTab::Runs
            | RightTab::Bookmarks
            | RightTab::Time => {}
        }
        cx.notify();
    }

    /// Moves the playhead to `step` as a jump, which Back undoes.
    pub(super) fn jump_to(&mut self, step: u64, cx: &mut Context<Self>) {
        let Some(session) = &self.session else {
            return;
        };
        let step = step.min(session.run.timeline.total);
        let (from, to) = (self.place_at(self.step), self.place_at(step));
        self.shown.history.jumped(from, to);
        self.go_to(step, cx);
    }

    /// Moves the playhead by a motion: an event, a step, a phase, or to
    /// one of the markers. Motions that leave the neighbourhood are jumps.
    pub(super) fn go(&mut self, motion: Motion, cx: &mut Context<Self>) {
        let Some(session) = &self.session else {
            return;
        };
        let target = session
            .run
            .timeline
            .seek(motion, self.step, session.divergence_step());
        if motion.is_jump() {
            self.jump_to(target, cx);
            if motion == Motion::Divergence {
                self.value_moment(cx);
            }
            return;
        }
        match motion {
            Motion::PreviousEvent => self.step_by_stride(Direction::Back, cx),
            Motion::NextEvent => self.step_by_stride(Direction::Forward, cx),
            _ => self.go_to(target, cx),
        }
    }

    /// Closes the nearest thing open, as Escape does outside the
    /// terminal pane: the menu, the file, source or runs tab on screen,
    /// or the terminal pane, and gives the keyboard back to the scrubber.
    pub(super) fn close_nearest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = Open {
            menu: self.selecting.menu.is_some()
                || self.stride_menu.is_some()
                || self.here_menu.is_some(),
            blame: self.blames.popover_open(),
            tab: self.right_tab,
            picked: self.shown.picked_row.is_some(),
            terminal: self.terminal.is_some(),
            time_inside: self.time_inside(),
        };
        match escape_closes(open) {
            Some(Closable::Menu) => {
                self.close_context_menu(cx);
                self.close_stride_menu(cx);
                self.close_here_menu(cx);
            }
            Some(Closable::Blame) => self.close_blame(true, cx),
            Some(Closable::Out) => self.time_out(cx),
            Some(Closable::Tab(tab)) => self.close_tab(tab, cx),
            Some(Closable::Pick) => self.pick_row(None, cx),
            Some(Closable::Terminal) => self.close_terminal(window, cx),
            None => return,
        }
        window.focus(&self.focus, cx);
    }

    /// Moves the playhead back to the step it last jumped from.
    pub(super) fn go_back(&mut self, cx: &mut Context<Self>) {
        if let Some(place) = self.shown.history.back(self.place_at(self.step)) {
            self.go_to(place.step, cx);
            self.time_restore(place, cx);
        }
        cx.notify();
    }

    /// Moves the playhead forward to the step Back last left.
    pub(super) fn go_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(place) = self.shown.history.forward(self.place_at(self.step)) {
            self.go_to(place.step, cx);
            self.time_restore(place, cx);
        }
        cx.notify();
    }

    /// Moves the playhead to a point along the track, from 0 to 1. A
    /// press there is a jump; dragging on from it is not.
    pub(super) fn scrub_to(&mut self, fraction: f32, scrub: Scrub, cx: &mut Context<Self>) {
        if self.session.is_none() {
            return;
        }
        let step = self.timeline_view().step_at(fraction);
        match scrub {
            Scrub::Press => self.jump_to(step, cx),
            Scrub::Drag => self.go_to(step, cx),
        }
    }

    pub(super) fn toggle_console(&mut self, cx: &mut Context<Self>) {
        self.log_filter = match self.log_filter {
            LogFilter::Output => LogFilter::WithConsole,
            LogFilter::WithConsole => LogFilter::Output,
        };
        self.clear_selection_in(&[Surface::Log]);
        cx.notify();
    }

    /// Shows a notice, and takes it down after its tone's lifetime; an
    /// error stays until it is closed.
    pub(super) fn notify_user(
        &mut self,
        tone: NoticeTone,
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let id = self.post(tone, title.into(), body.into(), Vec::new(), cx);
        let Some(lifetime) = tone.lifetime() else {
            return;
        };
        let timer = cx.background_executor().timer(lifetime);
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| this.dismiss(id, cx));
        })
        .detach();
    }

    /// Shows a notice that offers `actions` and stays until one is taken
    /// or the notice is closed.
    pub(super) fn offer(
        &mut self,
        tone: NoticeTone,
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        actions: Vec<NoticeAction>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.post(tone, title.into(), body.into(), actions, cx)
    }

    /// Says that `title`'s action is the desktop app's, as the browser
    /// viewer says of everything that needs the machine, with a link to
    /// the app.
    pub(super) fn in_desktop_app(
        &mut self,
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.offer(
            NoticeTone::Info,
            title,
            body,
            vec![NoticeAction::GetApp, NoticeAction::Dismiss],
            cx,
        );
    }

    /// Says that `doing` is the desktop app's, in the browser viewer,
    /// with the command that opens the recording on screen there at the
    /// playhead, the right column on `right`, and a button that copies
    /// the command.
    pub(super) fn replay_in_desktop_app(
        &mut self,
        doing: &str,
        right: RightColumn,
        cx: &mut Context<Self>,
    ) {
        let title = format!("{doing} is in the desktop app");
        let said = in_desktop_app(doing);

        // The desktop build never says so: the command is the browser
        // viewer's to give.
        #[cfg(target_family = "wasm")]
        if let Some(command) = self.desktop_command_here(right) {
            let body = crate::ui::desktop::go_on_words(&said, &command);
            self.offer(
                NoticeTone::Info,
                title,
                body,
                vec![
                    NoticeAction::CopyCommand(command),
                    NoticeAction::GetApp,
                    NoticeAction::Dismiss,
                ],
                cx,
            );
            return;
        }
        #[cfg(not(target_family = "wasm"))]
        let _ = right;
        self.in_desktop_app(title, said, cx);
    }

    /// The engine the panes that read files and locate threads ask about
    /// the run on screen: the export's answers in front of the app's
    /// engine, when the run came from an export written with answers.
    pub(super) fn engine_for_run(&self) -> Arc<dyn Engine> {
        let Some(session) = &self.session else {
            return self.engine.clone();
        };
        let Some(answers) = &session.run.answers else {
            return self.engine.clone();
        };
        Arc::new(crate::packed::Answering::new(
            session.run.path.clone(),
            answers.clone(),
            self.engine.clone(),
        ))
    }

    /// Whether the run on screen carries answers at the playhead, which
    /// the browser viewer shows in place of the desktop app's notice.
    pub(super) fn answered_here(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.run.answers_at(self.step))
    }

    /// Changes the body of a notice on screen.
    pub(super) fn update_notice(&mut self, id: u64, body: String, cx: &mut Context<Self>) {
        if self.notices.set_body(id, body.into()) {
            cx.notify();
        }
    }

    pub(super) fn post(
        &mut self,
        tone: NoticeTone,
        title: SharedString,
        body: SharedString,
        actions: Vec<NoticeAction>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.notices.post(tone, title, body, actions);
        cx.notify();
        id
    }

    pub(super) fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        self.notices.remove(id);
        self.clear_selection_in(&[Surface::Notice(id)]);
        cx.notify();
    }

    /// Takes a notice's action and closes the notice.
    pub(super) fn run_action(
        &mut self,
        id: u64,
        action: NoticeAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss(id, cx);
        match action {
            NoticeAction::OpenRun { dir, compare } => self.open(dir, Some(compare), cx),
            NoticeAction::Buy => cx.open_url(BUY_URL),
            NoticeAction::GetApp => cx.open_url(DESKTOP_APP_URL),
            NoticeAction::EnterLicense => self.open_license_dialog(window, cx),
            NoticeAction::ExportTo(path) => self.start_export(path, cx),
            NoticeAction::Reveal(path) => cx.reveal_path(&path),
            NoticeAction::CopyText(text) | NoticeAction::CopyCommand(text) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text))
            }
            NoticeAction::RemoveRuns(dirs) => self.remove_runs(dirs, window, cx),
            NoticeAction::Dismiss => {}
        }
    }

    /// Shows an engine error as an error titled `failed`.
    fn report(&mut self, failed: &str, error: EngineError, cx: &mut Context<Self>) {
        self.notify_user(NoticeTone::Error, failed.to_string(), error.to_string(), cx);
    }

    /// Runs an engine call on a background thread and hands its result to
    /// `done` on the UI thread.
    fn with_engine<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        call: impl FnOnce(&dyn Engine) -> EngineResult<T> + Send + 'static,
        done: impl FnOnce(&mut Self, EngineResult<T>, &mut Context<Self>) + 'static,
    ) {
        let engine = self.engine.clone();
        let task = crate::jobs::on_own_thread(move || call(engine.as_ref()));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Forks the run at the playhead, and marks the step on the timeline
    /// while the engine works. The schedule seed is one more than the
    /// forks already made from this run, on disk or in this session.
    pub(super) fn fork_here(&mut self, cx: &mut Context<Self>) {
        // The browser viewer has no machine to run the recording on.
        if cfg!(target_family = "wasm") && self.session.is_some() {
            self.replay_in_desktop_app(Replay::Fork.doing(), RightColumn::AtStep, cx);
            return;
        }

        let Some(session) = &self.session else {
            return;
        };

        // The example's inputs are another machine's, and forking runs
        // them again.
        if session.run.origin == Origin::Example {
            self.notify_user(
                NoticeTone::Info,
                "The example can be scrubbed, not forked",
                EXAMPLE_FORK,
                cx,
            );
            return;
        }
        if let Some(reason) = replay_unavailable(session, Replay::Fork, self.importing.is_some()) {
            self.notify_user(
                NoticeTone::Info,
                "This run cannot be forked yet",
                reason,
                cx,
            );
            return;
        }
        let step = self.step;
        let id = session.run.id().map_or("", |id| id.as_str());
        let schedule = next_fork_schedule(self.runs.family.as_ref(), id, &self.shown.forks);
        let run = session.run.path.clone();
        let parent = run.clone();
        let request = self.requests.issue();
        self.shown.forks.push(ForkMark {
            request,
            step,
            schedule,
            state: ForkState::Pending,
        });
        self.watch_running(cx);
        cx.notify();

        self.with_engine(
            cx,
            move |engine| engine.fork(&run, step, schedule),
            move |this, result, cx| {
                // The fork's mark, unless another run was shown meanwhile;
                // the fork is made either way, so it is announced either way.
                let mark = this.shown.forks.iter_mut().find(|m| m.request == request);
                match result {
                    Ok(forked) => {
                        if let Some(mark) = mark {
                            mark.state = ForkState::Created(forked.clone());
                        }
                        this.reload_runs(cx);
                        if forked.first_difference.is_some() {
                            this.value_moment(cx);
                        }
                        this.offer(
                            NoticeTone::Info,
                            format!(
                                "Forked at step {} as run {}",
                                thousands(step),
                                short_id(&forked.id)
                            ),
                            forked.summary.clone(),
                            vec![
                                NoticeAction::OpenRun {
                                    dir: forked.dir,
                                    compare: parent,
                                },
                                NoticeAction::Dismiss,
                            ],
                            cx,
                        );
                    }
                    Err(e) => {
                        if let Some(mark) = mark {
                            mark.state = ForkState::Failed(e.to_string());
                        }

                        // A run this build replays another way cannot be
                        // brought to a step again, while it is on screen.
                        let shown = this.session.as_mut().filter(|s| s.run.path == parent);
                        if let Some(session) = shown.filter(|_| goes_another_way(&e)) {
                            session.replays = Replays::AnotherWay;
                        }
                        this.report("Could not fork", e, cx);
                    }
                }
            },
        );
    }

    /// Runs gdb against a fork of the run at the playhead, in the
    /// terminal pane.
    pub(super) fn attach_gdb(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replay(Replay::Gdb, Aim::Playhead, window, cx);
    }

    /// Opens a shell inside a fork of the run at the playhead, in the
    /// terminal pane.
    pub(super) fn open_shell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replay(Replay::Shell, Aim::Playhead, window, cx);
    }

    /// Opens gdb or a shell in a fork of the run at the playhead, in the
    /// terminal pane, started where `aim` says.
    pub(super) fn open_replay(
        &mut self,
        replay: Replay,
        aim: Aim,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The browser viewer has no machine to run the recording on.
        if cfg!(target_family = "wasm") && self.session.is_some() {
            self.replay_in_desktop_app(replay.doing(), RightColumn::AtStep, cx);
            return;
        }

        let Some(session) = &self.session else {
            return;
        };

        // Runs the engine cannot bring back say so instead of opening a
        // pane that would only print an error.
        if let Some(reason) = replay_unavailable(session, replay, self.importing.is_some()) {
            self.notify_user(
                NoticeTone::Info,
                format!("{} needs a run recorded here", replay.doing()),
                reason,
                cx,
            );
            return;
        }
        let (run, step) = (session.run.path.clone(), self.step);

        // The shell starts in the process aimed at, or else the one the
        // playhead's event is from, with its root, working directory and
        // environment; the engine takes the job's once that process has
        // exited.
        let t = &session.run.timeline;
        let pid = match aim {
            Aim::Process { pid, .. } => Some(pid),
            Aim::Playhead => t
                .event_index_at(step)
                .and_then(|i| t.event(i))
                .map(|e| e.pid),
        };
        let (kind, pid, command) = match replay {
            Replay::Shell => (
                PaneKind::Shell,
                pid,
                self.engine.shell_command(&run, step, pid),
            ),
            // gdb starts in the thread aimed at, or else in the thread and
            // frame the source panel shows for this step, when it shows
            // one; else the engine picks the thread `rewind where` would.
            Replay::Gdb => {
                let at = match aim {
                    Aim::Process { pid, tid } => Some(GdbAt {
                        pid,
                        tid,
                        frame: None,
                    }),
                    Aim::Playhead => self.place_at_playhead().map(|(located, frame)| GdbAt {
                        pid: located.pid,
                        tid: located.tid,
                        frame: frame.and_then(|f| located.level_of(f)),
                    }),
                };
                (PaneKind::Gdb, None, self.engine.gdb_command(&run, step, at))
            }
            // A fork and a check make runs, and the source fills a tab
            // rather than a pane; fork_here, check_here and open_source
            // do them.
            Replay::Fork | Replay::Where | Replay::Check => return,
        };
        self.open_terminal(kind, step, pid, command, window, cx);
    }

    /// Asks where to save the run as a replayable .rwd file, then has the
    /// engine write it there. Runs that are not a run directory on this
    /// machine say what can be done with them instead.
    pub(super) fn export(&mut self, cx: &mut Context<Self>) {
        // The browser viewer has no run directory to export from.
        if cfg!(target_family = "wasm") && self.session.is_some() {
            self.in_desktop_app("Export is in the desktop app", EXPORT_IN_DESKTOP_APP, cx);
            return;
        }

        let Some(session) = &self.session else {
            return;
        };
        let refusal = match &session.run.origin {
            Origin::Local => None,
            Origin::Example => Some((
                "The example cannot be exported".to_string(),
                "Export writes a run with everything another machine needs to replay it: its keyframes, memory pages, inputs and kernel. The example ships as its trace only. Record a run of your own with rewind nix, then export it.".to_string(),
            )),
            Origin::Export(export) => Some((
                "This run already is a .rwd file".to_string(),
                format!(
                    "It was opened from {}; share that. Export writes a replayable .rwd from a run directory on this machine.",
                    export.source.display()
                ),
            )),
            Origin::TraceFile => Some((
                "A bare trace cannot be exported".to_string(),
                "Export needs the run's directory, with its manifest, keyframes and inputs. Open the run directory, then export it.".to_string(),
            )),
        };
        if let Some((title, body)) = refusal {
            self.notify_user(NoticeTone::Info, title, body, cx);
            return;
        }
        if let Some(job) = &self.exporting {
            let body = format!(
                "The export to {} is still being written.",
                job.out.display()
            );
            self.notify_user(NoticeTone::Info, "An export is running", body, cx);
            return;
        }

        let name = session
            .run
            .id()
            .map_or(EXPORT_FALLBACK_NAME, |id| id.as_str());
        let suggested = format!("{name}.{EXPORT_EXTENSION}");
        let directory = export_directory();
        let fallback = directory.join(&suggested);
        let answer = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Ok(Some(path))) => this.start_export(path, cx),
                Ok(Ok(None)) | Err(_) => {}
                Ok(Err(e)) => {
                    this.offer(
                        NoticeTone::Info,
                        "No file chooser",
                        format!(
                            "{e:#}. Rewind can write the export to {} instead.",
                            fallback.display()
                        ),
                        vec![NoticeAction::ExportTo(fallback), NoticeAction::Dismiss],
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// Has the engine write the run on screen to `out`, with a notice that
    /// counts what is written until it is done.
    pub(super) fn start_export(&mut self, out: PathBuf, cx: &mut Context<Self>) {
        let Some(session) = &self.session else {
            return;
        };
        if self.exporting.is_some() {
            return;
        }
        let run = session.run.path.clone();
        let existed = out.exists();
        let notice = self.offer(
            NoticeTone::Info,
            "Exporting the run",
            format!("Writing {}\u{2026}", out.display()),
            Vec::new(),
            cx,
        );
        self.exporting = Some(ExportJob {
            out: out.clone(),
            notice,
            started: Instant::now(),
        });
        self.watch_export(cx);

        let target = out.clone();
        self.with_engine(
            cx,
            move |engine| engine.export(&run, &target),
            move |this, result, cx| {
                let Some(job) = this.exporting.take() else {
                    return;
                };
                this.dismiss(job.notice, cx);
                match result {
                    Ok(()) => {
                        let written = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                        this.offer(
                            NoticeTone::Info,
                            "Exported the run",
                            format!(
                                "{} ({:.1} MB). Another machine with a compatible CPU can open and replay it.",
                                out.display(),
                                written as f64 / MEGABYTE
                            ),
                            vec![
                                NoticeAction::Reveal(out.clone()),
                                NoticeAction::CopyText(out.display().to_string()),
                                NoticeAction::Dismiss,
                            ],
                            cx,
                        );
                        this.value_moment(cx);
                    }
                    Err(e) => {
                        // A file the export started is half written.
                        if !existed {
                            let _ = std::fs::remove_file(&out);
                        }
                        this.report("Could not export the run", e, cx);
                    }
                }
            },
        );
    }

    /// Updates the export's notice with the size written so far, until
    /// the export is done.
    fn watch_export(&mut self, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(EXPORT_PROGRESS_EVERY);
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                let Some(job) = &this.exporting else {
                    return;
                };
                let written = std::fs::metadata(&job.out).map(|m| m.len()).unwrap_or(0);
                let body = format!(
                    "Writing {} \u{b7} {:.1} MB so far \u{b7} {} s",
                    job.out.display(),
                    written as f64 / MEGABYTE,
                    job.started.elapsed().as_secs()
                );
                let notice = job.notice;
                this.update_notice(notice, body, cx);
                this.watch_export(cx);
            });
        })
        .detach();
    }

    /// Asks for a run to open, and opens it: a .rwd file, a bare trace, or
    /// the manifest.json in a run's directory, which opens the run. A
    /// desktop file chooser picks files or directories but not both, so
    /// one prompt for files reaches every kind.
    pub(super) fn prompt_open(&mut self, cx: &mut Context<Self>) {
        // The browser has no paths to prompt for; the page's own file
        // chooser reads the file and hands it to the app.
        #[cfg(target_family = "wasm")]
        {
            let _ = cx;
            crate::web::pick_file();
        }
        #[cfg(not(target_family = "wasm"))]
        self.prompt_for_path(cx);
    }

    /// Asks the desktop's file chooser for a run to open.
    #[cfg(not(target_family = "wasm"))]
    fn prompt_for_path(&mut self, cx: &mut Context<Self>) {
        let options = gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("Open")),
        };
        let answer = cx.prompt_for_paths(options);
        cx.spawn(async move |this, cx| {
            let picked = match answer.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.notify_user(
                            NoticeTone::Error,
                            "No file chooser",
                            format!("{e:#}. Pass the run on the command line instead."),
                            cx,
                        );
                    });
                    None
                }
                _ => None,
            };
            let Some(path) = picked else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.open(path, None, cx));
        })
        .detach();
    }

    /// Reads a run, and the run to compare it with, on a background
    /// thread and shows them.
    pub(super) fn open(&mut self, path: PathBuf, compare: Option<PathBuf>, cx: &mut Context<Self>) {
        let request = self.requests.issue();
        self.opening = Some(request);
        self.loading = Some(path.clone());
        self.loading_compare = compare.clone();
        cx.notify();

        // A run named by a URL is downloaded first, which waits on the
        // network for as long as the download takes: on a thread of its
        // own, so the wait holds none of the background executor's few.
        let downloads = std::iter::once(&path)
            .chain(&compare)
            .any(|p| crate::archive::is_url(p));
        let read = move || Session::open(&path, compare.as_deref());
        let read = match downloads {
            true => cx
                .background_executor()
                .spawn(crate::jobs::on_own_thread(read)),
            false => cx.background_executor().spawn(async move { read() }),
        };
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                // A run asked for after this one is the one to show.
                if this.opening != Some(request) {
                    return;
                }
                this.opening = None;
                this.loading = None;
                this.loading_compare = None;
                match result {
                    Ok(session) => this.show(session, None, cx),
                    Err(e) => this.notify_user(
                        NoticeTone::Error,
                        "Could not open the run",
                        format!("{e:#}"),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Where the save dialog for an export starts: the home directory, or the
/// working directory without one.
fn export_directory() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| Path::new("/").to_path_buf())
}

/// What is open over or beside the panels, for Escape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Open {
    menu: bool,
    /// Whether the blame popover is open.
    blame: bool,
    /// The tab the right column shows.
    tab: RightTab,
    /// Whether a row of the process tree is picked, its card showing.
    picked: bool,
    terminal: bool,
    /// Whether the Time tab shows a process gone into.
    time_inside: bool,
}

/// What Escape closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Closable {
    Menu,
    /// The blame popover, which stops its search if it still runs.
    Blame,
    /// One process back out, in the Time tab.
    Out,
    Tab(RightTab),
    /// The picked row's card, which gives way to the last event's.
    Pick,
    Terminal,
}

/// What one press of Escape closes: the nearest thing open, from the
/// menu over everything and the blame popover, through the process gone
/// into in the Time tab, the file, source or runs tab on screen
/// and the picked process's card, to the terminal pane under the panels.
fn escape_closes(open: Open) -> Option<Closable> {
    if open.menu {
        return Some(Closable::Menu);
    }
    if open.blame {
        return Some(Closable::Blame);
    }
    if open.tab == RightTab::Time && open.time_inside {
        return Some(Closable::Out);
    }
    if open.tab != RightTab::AtStep {
        return Some(Closable::Tab(open.tab));
    }
    if open.picked {
        return Some(Closable::Pick);
    }
    if open.terminal {
        return Some(Closable::Terminal);
    }
    None
}

/// Has `remove` delete each run in `dirs` in turn, as far as it goes: the
/// ids of the runs removed, and the failure that stopped the deleting,
/// when one did. The runs removed before a failure are gone all the same.
fn remove_each(
    dirs: &[PathBuf],
    mut remove: impl FnMut(&Path) -> EngineResult<Vec<String>>,
) -> (Vec<String>, Option<EngineError>) {
    let mut removed = Vec::new();
    for dir in dirs {
        match remove(dir) {
            Ok(ids) => removed.extend(ids),
            Err(e) => return (removed, Some(e)),
        }
    }
    (removed, None)
}

/// What deleting runs leaves of an open that is still reading its runs.
#[derive(Clone, Debug, PartialEq, Eq)]
enum OpenAfterDelete {
    /// Nothing is being opened, or neither of its runs was deleted.
    Stands,
    /// The run being opened was deleted: the open is dropped, so the
    /// deleted run is not shown when its reading ends.
    Dropped,
    /// The run to compare with was deleted: the run in this directory is
    /// opened again without it.
    Alone(PathBuf),
}

/// What is left of an open of the run in `run`, compared with the run in
/// `compare`, once the runs with the ids in `removed` are deleted. A
/// run's directory is named by its id.
fn open_after_delete(
    removed: &[String],
    run: Option<&Path>,
    compare: Option<&Path>,
) -> OpenAfterDelete {
    let is_removed = |dir: &Path| removed.iter().any(|id| dir.ends_with(id));
    let Some(run) = run else {
        return OpenAfterDelete::Stands;
    };
    if is_removed(run) {
        return OpenAfterDelete::Dropped;
    }
    match compare.is_some_and(is_removed) {
        true => OpenAfterDelete::Alone(run.to_path_buf()),
        false => OpenAfterDelete::Stands,
    }
}

/// What deleting runs leaves of the session on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AfterDelete {
    /// Neither run on screen was deleted.
    Stays,
    /// The compared run was deleted: the run on screen stays, alone.
    Alone,
    /// The run on screen was deleted: the nearest run left above it, in
    /// this directory, takes its place.
    Replaced(PathBuf),
    /// The run on screen was deleted and no run above it is left: the
    /// empty state takes its place.
    Gone,
}

/// What is left of a session of the run `shown`, compared with the run
/// `compared`, once the runs with the ids in `removed` are deleted.
/// `family` is the family of the run on screen, as read before the
/// deleting.
fn after_delete(
    removed: &[String],
    shown: Option<&str>,
    compared: Option<&str>,
    family: Option<&Family>,
) -> AfterDelete {
    let is_removed = |id: &str| removed.iter().any(|r| r == id);
    let Some(shown) = shown.filter(|id| is_removed(id)) else {
        return match compared.is_some_and(is_removed) {
            true => AfterDelete::Alone,
            false => AfterDelete::Stays,
        };
    };

    // The nearest ancestor of the run on screen that is left.
    let runs = family.map_or(&[][..], |f| &f.runs);
    let mut at = runs.iter().find(|r| r.id == shown);
    while let Some(run) = at {
        if !is_removed(&run.id) {
            return AfterDelete::Replaced(run.dir.clone());
        }
        at = run
            .parent
            .as_ref()
            .and_then(|p| runs.iter().find(|r| r.id == p.id));
    }
    AfterDelete::Gone
}

/// The schedule seed for the next fork of the run `id`: one past the
/// highest any fork of it has, on disk in `family` or still being made in
/// `pending`, so two forks of one run never share a seed.
fn next_fork_schedule(family: Option<&Family>, id: &str, pending: &[ForkMark]) -> u64 {
    let on_disk = family
        .into_iter()
        .flat_map(|f| &f.runs)
        .filter(|r| r.parent.as_ref().is_some_and(|p| p.id == id))
        .map(|r| r.schedule);
    let being_made = pending.iter().map(|m| m.schedule);
    1 + on_disk.chain(being_made).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    // What the scrubber decides about a run, with no window.
    use super::*;

    #[test]
    fn two_own_runs_with_one_file_name_are_told_apart_by_their_ids() {
        // In the browser, and for the desktop's example, the Runs list
        // holds the session's two runs. Tests that a click on the compared
        // run swaps to it, and one on the run on screen keeps it, when
        // both runs were opened under the same file name, as two CI
        // artifacts named run.rwd are in the browser. Opens the failing
        // and passing example exports from memory under one name, clicks
        // each row by the id the Runs list gives it, and swaps as the
        // click asks.
        const NAME: &str = "run.rwd";
        let open = |bytes: &[u8]| {
            crate::run::Run::open_bytes(NAME, bytes, crate::run::InMemoryOrigin::Export).unwrap()
        };
        let failing = open(crate::examples::FAILING);
        let passing = open(crate::examples::PASSING);
        let id_of = |run: &crate::run::Run| run.id().expect("an export has a manifest").to_string();
        let (failing_id, passing_id) = (id_of(&failing), id_of(&passing));
        assert_eq!(failing.opened_from(), passing.opened_from());

        // The failing run is on screen: its own row keeps it, the passing
        // run's row swaps.
        let session = Session::new(failing, Some(passing));
        assert_eq!(own_run_click(&session, &failing_id), OwnRunClick::OnScreen);
        assert_eq!(
            own_run_click(&session, &passing_id),
            OwnRunClick::ShowCompared
        );

        // Swapped, the failing run's row swaps back.
        let session = session.swapped();
        assert_eq!(own_run_click(&session, &passing_id), OwnRunClick::OnScreen);
        assert_eq!(
            own_run_click(&session, &failing_id),
            OwnRunClick::ShowCompared
        );

        // A run shown alone stays on screen.
        let alone = Session::new(open(crate::examples::FAILING), None);
        assert_eq!(own_run_click(&alone, &failing_id), OwnRunClick::OnScreen);
    }

    #[test]
    fn the_same_run_shown_again_keeps_the_place_and_drops_the_rest() {
        // A run with a jump in its history, a zoom, a picked row and a
        // followed log, shown again: the history, zoom and picked row
        // carry over to the fresh state, and the followed log does not.
        let mut previous = Shown::fresh(Bookmarks::default());
        previous.history.jumped(Place::at(10), Place::at(500));
        previous.view = Some(View { lo: 100, hi: 900 });
        previous.picked_row = Some(crate::proc_card::Pick {
            pid: 7,
            tid: 7,
            start: 3,
        });
        previous.log_followed = Some((500, LogFilter::Output));

        let mut shown = Shown::fresh(Bookmarks::default());
        shown.keep_place_of(previous);
        assert!(shown.history.can_go_back());
        assert_eq!(shown.view, Some(View { lo: 100, hi: 900 }));
        assert_eq!(shown.picked_row.map(|p| p.pid), Some(7));
        assert_eq!(shown.log_followed, None);
    }

    #[test]
    fn escape_closes_the_nearest_thing_first() {
        // With everything open, Escape takes the menu first, then the
        // blame popover, then the tab on screen unless it is "At this
        // step", the Time tab only once it is back out at the job, then
        // the picked process's card, then the terminal pane; with nothing
        // open it closes nothing.
        let all = Open {
            menu: true,
            blame: true,
            tab: RightTab::File,
            picked: true,
            terminal: true,
            time_inside: true,
        };
        assert_eq!(escape_closes(all), Some(Closable::Menu));
        let blame = Open { menu: false, ..all };
        assert_eq!(escape_closes(blame), Some(Closable::Blame));
        let tabs = Open {
            blame: false,
            ..blame
        };
        assert_eq!(escape_closes(tabs), Some(Closable::Tab(RightTab::File)));
        let runs = Open {
            tab: RightTab::Runs,
            ..tabs
        };
        assert_eq!(escape_closes(runs), Some(Closable::Tab(RightTab::Runs)));
        let inside = Open {
            tab: RightTab::Time,
            ..tabs
        };
        assert_eq!(escape_closes(inside), Some(Closable::Out));
        let job = Open {
            time_inside: false,
            ..inside
        };
        assert_eq!(escape_closes(job), Some(Closable::Tab(RightTab::Time)));
        let picked = Open {
            tab: RightTab::AtStep,
            ..tabs
        };
        assert_eq!(escape_closes(picked), Some(Closable::Pick));
        let terminal = Open {
            picked: false,
            ..picked
        };
        assert_eq!(escape_closes(terminal), Some(Closable::Terminal));
        let nothing = Open {
            terminal: false,
            ..terminal
        };
        assert_eq!(escape_closes(nothing), None);
    }

    #[test]
    fn each_fork_of_a_run_gets_a_schedule_of_its_own() {
        // Forks of base with seeds 1 and 4 on disk, a fork of another run
        // with seed 9, and one of base being made with seed 5: the next
        // fork of base takes 6, and of a run with no forks, 1.
        let manifest = crate::examples::manifest_of(crate::examples::FAILING);
        let entry = |id: &str, parent: Option<&str>, schedule: u64| RunEntry {
            id: id.into(),
            parent: parent.map(|id| crate::family::Parent {
                id: id.into(),
                step: 10,
            }),
            schedule,
            ..RunEntry::from_manifest(
                Path::new(id),
                &manifest,
                std::time::SystemTime::UNIX_EPOCH,
                Executing::No,
            )
        };
        let family = Family {
            runs: vec![
                entry("base", None, 0),
                entry("f1", Some("base"), 1),
                entry("f4", Some("base"), 4),
                entry("g9", Some("f1"), 9),
            ],
        };
        let pending = [ForkMark {
            request: Requests::default().issue(),
            step: 20,
            schedule: 5,
            state: ForkState::Pending,
        }];
        assert_eq!(next_fork_schedule(Some(&family), "base", &pending), 6);
        assert_eq!(next_fork_schedule(Some(&family), "f4", &[]), 1);
        assert_eq!(next_fork_schedule(None, "base", &[]), 1);
    }

    /// A family for the delete tests: base, its forks f1 and f4, and g9,
    /// a fork of f1, each in a directory named by its id.
    fn delete_family() -> Family {
        let manifest = crate::examples::manifest_of(crate::examples::FAILING);
        let entry = |id: &str, parent: Option<&str>| RunEntry {
            id: id.into(),
            dir: PathBuf::from(format!("/runs/{id}")),
            parent: parent.map(|id| crate::family::Parent {
                id: id.into(),
                step: 10,
            }),
            ..RunEntry::from_manifest(
                Path::new(id),
                &manifest,
                std::time::SystemTime::UNIX_EPOCH,
                Executing::No,
            )
        };
        Family {
            runs: vec![
                entry("base", None),
                entry("f1", Some("base")),
                entry("f4", Some("base")),
                entry("g9", Some("f1")),
            ],
        }
    }

    #[test]
    fn a_failed_delete_still_reports_the_runs_removed_before_it() {
        // Three runs are deleted in turn and the engine fails on the
        // second: the first run's ids come back with the failure, and the
        // third is not tried. With no failure every id comes back.
        let dirs: Vec<PathBuf> = ["/runs/a", "/runs/b", "/runs/c"]
            .map(PathBuf::from)
            .to_vec();
        let mut tried = Vec::new();
        let (removed, failed) = remove_each(&dirs, |dir| {
            tried.push(dir.to_path_buf());
            if dir.ends_with("b") {
                return Err(EngineError::Lost { id: "b".into() });
            }
            Ok(vec![
                dir.file_name().unwrap().to_string_lossy().into_owned(),
                "fork".into(),
            ])
        });
        assert_eq!(removed, vec!["a".to_string(), "fork".to_string()]);
        assert_eq!(failed, Some(EngineError::Lost { id: "b".into() }));
        assert_eq!(tried, dirs[..2]);

        let (removed, failed) = remove_each(&dirs, |_| Ok(vec!["x".into()]));
        assert_eq!((removed.len(), failed), (3, None));
    }

    #[test]
    fn deleting_a_run_on_screen_changes_the_session() {
        // g9 is on screen. Deleting other runs leaves the session alone;
        // deleting the run it is compared with leaves g9 alone; deleting
        // g9, or g9 and f1, shows the nearest run left above; deleting
        // every run above too, or with no family read, leaves no run.
        let family = delete_family();
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let after = |removed: &[&str], compared| {
            after_delete(&ids(removed), Some("g9"), compared, Some(&family))
        };
        assert_eq!(after(&["f4"], Some("f1")), AfterDelete::Stays);
        assert_eq!(after(&["f4"], None), AfterDelete::Stays);
        assert_eq!(after(&["f4"], Some("f4")), AfterDelete::Alone);
        assert_eq!(
            after(&["g9"], Some("f1")),
            AfterDelete::Replaced("/runs/f1".into())
        );
        assert_eq!(
            after(&["f1", "g9"], Some("f1")),
            AfterDelete::Replaced("/runs/base".into())
        );
        assert_eq!(
            after(&["base", "f1", "f4", "g9"], Some("f4")),
            AfterDelete::Gone
        );
        assert_eq!(
            after_delete(&ids(&["g9"]), Some("g9"), None, None),
            AfterDelete::Gone
        );
        assert_eq!(
            after_delete(&ids(&["g9"]), None, None, Some(&family)),
            AfterDelete::Stays
        );
    }

    #[test]
    fn a_delete_drops_an_open_of_a_deleted_run() {
        // f1 and g9 are deleted while a run is still being read. An open
        // of g9 is dropped; an open of f4 beside g9 is made again without
        // g9; an open of f4 beside base stands, as does no open at all.
        let removed = vec!["f1".to_string(), "g9".to_string()];
        let after = |run: &str, compare: Option<&str>| {
            open_after_delete(&removed, Some(Path::new(run)), compare.map(Path::new))
        };
        assert_eq!(
            after("/runs/g9", Some("/runs/f1")),
            OpenAfterDelete::Dropped
        );
        assert_eq!(after("/runs/g9", None), OpenAfterDelete::Dropped);
        assert_eq!(
            after("/runs/f4", Some("/runs/g9")),
            OpenAfterDelete::Alone("/runs/f4".into())
        );
        assert_eq!(
            after("/runs/f4", Some("/runs/base")),
            OpenAfterDelete::Stands
        );
        assert_eq!(after("/runs/f4", None), OpenAfterDelete::Stands);
        assert_eq!(
            open_after_delete(&removed, None, None),
            OpenAfterDelete::Stands
        );
    }

    #[test]
    fn an_error_stays_until_it_is_closed() {
        // A notice that informs goes after a while; one that reports an
        // error stays until it is closed, so a message arriving while the
        // user looks elsewhere is still there to read.
        assert_eq!(NoticeTone::Info.lifetime(), Some(NOTICE_DURATION));
        assert_eq!(NoticeTone::Error.lifetime(), None);
    }

    #[test]
    fn a_run_replayed_another_way_cannot_be_brought_to_a_step() {
        // A run in a directory of its own can be forked and looked inside
        // until an answer finds this build replays it another way; then
        // every way of bringing it to a step says why not.
        let dir = std::env::temp_dir().join(format!("rewind-app-replays-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let trace = crate::examples::trace_of(crate::examples::FAILING);
        std::fs::write(dir.join(rewind_trace::manifest::TRACE), trace).unwrap();
        let mut session = Session::open(&dir, None).unwrap();
        assert_eq!(replay_unavailable(&session, Replay::Fork, false), None);

        session.replays = Replays::AnotherWay;
        for replay in [Replay::Fork, Replay::Shell, Replay::Gdb, Replay::Where] {
            let why = replay_unavailable(&session, replay, false);
            assert_eq!(why.as_deref(), Some(REPLAYS_ANOTHER_WAY));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_run_that_cannot_be_forked_here_says_what_would_let_it() {
        // The same run opened from each place a run comes from: a run
        // directory can be forked; the example, a view export, a bare
        // trace, and a replayable export still importing or whose import
        // failed each say what to do instead, naming what was asked for.
        let dir = std::env::temp_dir().join(format!("rewind-app-origins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let trace = crate::examples::trace_of(crate::examples::FAILING);
        std::fs::write(dir.join(rewind_trace::manifest::TRACE), trace).unwrap();
        let mut session = Session::open(&dir, None).unwrap();
        let export = |replayable| {
            Origin::Export(crate::run::Export {
                source: "/tmp/crash.rwd".into(),
                file: "/tmp/crash.rwd".into(),
                replayable,
            })
        };
        let mut why = |origin, importing| {
            session.run.origin = origin;
            replay_unavailable(&session, Replay::Shell, importing)
        };
        assert_eq!(why(Origin::Local, false), None);
        let example = why(Origin::Example, false).unwrap();
        assert!(example.contains("rewind nix to open a shell"), "{example}");
        let view = why(export(false), false).unwrap();
        assert!(view.contains("-replayable.rwd"), "{view}");
        let importing = why(export(true), true).unwrap();
        assert!(importing.contains("being imported"), "{importing}");
        let failed = why(export(true), false).unwrap();
        assert!(failed.contains("rewind import /tmp/crash.rwd"), "{failed}");
        let bare = why(Origin::TraceFile, false).unwrap();
        assert!(bare.contains("run directory"), "{bare}");
        assert!(bare.starts_with("Opening a shell forks the run"), "{bare}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_command_line_has_one_name_in_the_apps_words() {
        // Every notice that names the command line calls it the rewind
        // command, so the user is told one thing to install: the words
        // that called it the engine, or Rewind with KVM, are gone. The
        // example's refusals, a missing or lost command, one of another
        // version and the three notices about its version are checked.
        let dir = std::env::temp_dir().join(format!("rewind-app-cli-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let trace = crate::examples::trace_of(crate::examples::FAILING);
        std::fs::write(dir.join(rewind_trace::manifest::TRACE), trace).unwrap();
        let mut session = Session::open(&dir, None).unwrap();
        session.run.origin = Origin::Example;
        let version = EngineVersion::parse("rewind 0.1.0").unwrap();
        let words = [
            EXAMPLE_FORK.to_string(),
            replay_unavailable(&session, Replay::Fork, false).unwrap(),
            crate::ui::viewer::EXAMPLE_REASON.to_string(),
            EngineError::Missing {
                program: "rewind".into(),
            }
            .to_string(),
            EngineError::Lost { id: "abc".into() }.to_string(),
            version.mismatch(APP_VERSION).unwrap(),
            CLI_ANOTHER_VERSION.to_string(),
            CLI_NOT_INSTALLED.to_string(),
            CLI_NO_VERSION.to_string(),
            cli_not_installed_body("rewind"),
        ];
        for said in words {
            assert!(said.contains("rewind command"), "{said}");
            for other in [
                "the engine",
                "The engine",
                "Rewind with KVM",
                "engine command",
            ] {
                assert!(!said.contains(other), "{said}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
