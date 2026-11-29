//! Drawing the scrubber: the header, the timeline and its controls, the
//! three panels, the notices, and the empty state before a run is open.
//!
//! Every frame reads the precomputed tables in `model::Timeline`; nothing
//! here walks the trace.

use std::path::Path;

use gpui::{
    AnyElement, Bounds, ClickEvent, Context, CursorStyle, DispatchPhase, Div, Font, FontWeight,
    HighlightStyle, HitboxBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    NavigationDirection, PathBuilder, Pixels, Point, Role, ScrollStrategy, ScrollWheelEvent,
    SharedString, TextRun, Window, canvas, div, fill, font, point, prelude::*, px, relative, rgb,
    rgba, uniform_list,
};

use crate::describe::{self, EventTone, short_store_paths, thousands};
use crate::family::{Family, FoldEnding, Progress, Row, RowKind as RunsRowKind, RunEntry};
use crate::model::{FileOp, FileTone, LogFilter, Motion, RowKind, Tone};
use crate::proc_card::Pick;
use crate::run::{Agreement, Session, Verdict, short_id};
use crate::selection::{Mapped, Surface, part_of_line};
use crate::sweep::HereAction;
use crate::theme::{self, layout, size};
use crate::tour::Anchor;
use crate::ui::ansi::penned;
use crate::ui::chrome::client_tiling;
use crate::ui::icons::Icon;
use crate::ui::scrubber::{ForkState, NoticeAction, NoticeTone, Scrub, Scrubber};
use crate::ui::selectable::{PID_CHARS, mapped, process_row, selectable, selects};
use crate::ui::splits::{Edge, grip, measure};
use crate::ui::tabs::RightTab;
use crate::ui::toolbar::{ToolbarFit, ToolbarMemory, clip_label, next_fit};
use crate::ui::tour::explore_button;
use crate::ui::widgets::{
    Availability, ButtonStyle, PillTone, button, icon, panel_title, pill, pulsing, readout,
    spinner, tooltip,
};
use crate::ui::{
    AddBookmark, CloseNearest, CopySelection, EnterLicense, ForkHere, GoBack, GoForward, GoToEnd,
    GoToStart, GoToStep, JumpToDivergence, JumpToFailure, KEY_CONTEXT, NextEvent, NextPhase,
    OpenRun, OpenSearch, PreviousEvent, PreviousPhase, SelectAll, ShowOtherRun, ShowShortcuts,
    StartTour, StepBack, StepForward, ToggleSource, ToggleThreads, ToggleTime, ZoomIn, ZoomOut,
    ZoomReset,
};

/// Header labels are cut to this many characters.
const MAX_NAME_CHARS: usize = 36;
const MAX_SUBJECT_CHARS: usize = 72;

/// The processor count shown in the header: the engine runs one vCPU.
const VCPUS: u32 = 1;

impl Render for Scrubber {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_title(window);
        #[cfg(target_family = "wasm")]
        self.sync_address(cx);

        // The selectable lines register where they land as this frame is
        // laid out.
        self.selecting.registry.clear();

        // The root takes the keyboard: every binding in the scrubber's
        // context lands on one of these handlers.
        let root = div()
            .id("scrubber")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &PreviousEvent, _, cx| this.go(Motion::PreviousEvent, cx)),
            )
            .on_action(cx.listener(|this, _: &NextEvent, _, cx| this.go(Motion::NextEvent, cx)))
            .on_action(cx.listener(|this, _: &StepBack, _, cx| this.go(Motion::StepBack, cx)))
            .on_action(cx.listener(|this, _: &StepForward, _, cx| this.go(Motion::StepForward, cx)))
            .on_action(cx.listener(|this, _: &GoToStart, _, cx| this.go(Motion::Start, cx)))
            .on_action(cx.listener(|this, _: &GoToEnd, _, cx| this.go(Motion::End, cx)))
            .on_action(
                cx.listener(|this, _: &PreviousPhase, _, cx| this.go(Motion::PreviousPhase, cx)),
            )
            .on_action(cx.listener(|this, _: &NextPhase, _, cx| this.go(Motion::NextPhase, cx)))
            .on_action(cx.listener(|this, _: &JumpToFailure, _, cx| this.go(Motion::Failure, cx)))
            .on_action(
                cx.listener(|this, _: &JumpToDivergence, _, cx| this.go(Motion::Divergence, cx)),
            )
            .on_action(cx.listener(|this, _: &ShowOtherRun, _, cx| this.show_other_run(None, cx)))
            .on_action(
                cx.listener(|this, _: &CloseNearest, window, cx| this.close_nearest(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &GoToStep, window, cx| this.open_step_entry(window, cx)),
            )
            .on_action(cx.listener(|this, _: &OpenSearch, window, cx| this.open_search(window, cx)))
            .on_action(
                cx.listener(|this, _: &ShowShortcuts, window, cx| {
                    this.toggle_shortcuts(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom_in(cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom_out(cx)))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| this.zoom_reset(cx)))
            .on_action(cx.listener(|this, _: &AddBookmark, window, cx| {
                this.open_bookmark_editor(window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoBack, _, cx| this.go_back(cx)))
            .on_action(cx.listener(|this, _: &GoForward, _, cx| this.go_forward(cx)))
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, _, cx| this.go_back(cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, _, cx| this.go_forward(cx)),
            )
            .on_action(cx.listener(|this, _: &ForkHere, _, cx| this.fork_here(cx)))
            .on_action(cx.listener(|this, _: &ToggleSource, _, cx| this.toggle_source(cx)))
            .on_action(cx.listener(|this, _: &ToggleThreads, _, cx| this.toggle_lanes(cx)))
            .on_action(cx.listener(|this, _: &ToggleTime, _, cx| this.toggle_time(cx)))
            .on_action(cx.listener(|this, _: &OpenRun, _, cx| this.prompt_open(cx)))
            .on_action(cx.listener(|this, _: &crate::ui::OpenApiDialog, window, cx| {
                this.open_api_dialog(window, cx)
            }))
            .on_action(cx.listener(|this, _: &EnterLicense, window, cx| {
                this.open_license_dialog(window, cx)
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG))
            .text_color(rgb(theme::TEXT))
            .font_family(self.fonts.ui.clone())
            .text_size(px(size::TEXT_UI));

        let root = root
            .on_action(cx.listener(|this, _: &StartTour, window, cx| this.start_tour(window, cx)))
            .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                this.copy_selection(cx);
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &rewind_text_input::Copy, _, cx| {
                this.copy_selection(cx);
            }))
            .on_action(cx.listener(|this, _: &rewind_text_input::SelectAll, _, cx| {
                this.select_all(cx);
            }));

        // A run on screen, or the empty state asking for one.
        let body: AnyElement = if self.session.is_some() {
            self.render_session(window, cx).into_any_element()
        } else {
            self.render_empty(window, cx).into_any_element()
        };

        // The notices and the license dialog sit beside the scrubber's
        // key context, so keys typed in the dialog do not scrub.
        let mut window_root = div()
            .size_full()
            .relative()
            .text_color(rgb(theme::TEXT))
            .font_family(self.fonts.ui.clone())
            .text_size(px(size::TEXT_UI))
            .child(root.child(body))
            .child(self.render_notices(cx));
        if let Some(dialog) = self.render_license_dialog(cx) {
            window_root = window_root.child(dialog);
        }
        if let Some(dialog) = self.render_link_dialog(cx) {
            window_root = window_root.child(dialog);
        }
        if let Some(note) = self.render_value_note() {
            window_root = window_root.child(note);
        }
        if let Some(popover) = self.render_blame_popover(cx) {
            window_root = window_root.child(popover);
        }
        if let Some(menu) = self.render_context_menu(cx) {
            window_root = window_root.child(menu);
        }
        if let Some(menu) = self.render_stride_menu(cx) {
            window_root = window_root.child(menu);
        }
        if let Some(menu) = self.render_here_menu(cx) {
            window_root = window_root.child(menu);
        }
        if let Some(search) = self.render_search(cx) {
            window_root = window_root.child(search);
        }
        if let Some(dialog) = self.render_bookmark_editor(cx) {
            window_root = window_root.child(dialog);
        }
        if let Some(sheet) = self.render_shortcuts(cx) {
            window_root = window_root.child(sheet);
        }
        if let Some(dialog) = self.render_api_dialog(cx) {
            window_root = window_root.child(dialog);
        }
        window_root = window_root.child(self.selection_listener(cx));

        // Drawing its own chrome, the window needs a visible edge and
        // handles to resize it by.
        if let Some(tiling) = client_tiling(window) {
            if !tiling.is_tiled() {
                window_root = window_root.border_1().border_color(rgb(theme::LINE_2));
            }
            if let Some(edges) = self.resize_edges(window) {
                window_root = window_root.child(edges);
            }
        }
        window_root
    }
}

impl Scrubber {
    pub(super) fn session(&self) -> &Session {
        self.session
            .as_ref()
            .expect("rendering a session without one")
    }

    fn render_session(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (fit, labels_width) = self.choose_toolbar(window);
        let header = self.render_header(fit, window, cx);
        let timeline = self.render_timeline(fit, labels_width, window, cx);
        let log = self.render_log(cx);
        let middle = self.render_middle(cx);
        // The right column: the tab chosen, "At this step" at the width
        // of a side column, the runs, a file or the source at the log's.
        let splits = self.splits;
        let wide = splits.right * layout::LOG_FLEX / layout::SIDE_FLEX;
        let chosen = match self.right_tab {
            RightTab::Cluster => self.render_cluster_tab(cx),
            RightTab::Screen => self.render_screen_tab(cx),
            RightTab::File => self.render_viewer(cx),
            RightTab::FileDiff => self.render_file_diff(cx),
            RightTab::Source => self.render_source(cx),
            RightTab::Threads => self.render_lanes(cx),
            RightTab::Time => {
                let height = f32::from(window.viewport_size().height);
                self.render_time(crate::ui::time::TimeLayout::for_height(height), cx)
            }
            RightTab::Runs => self.runs.family.as_ref().map(|f| self.render_runs(f, cx)),
            RightTab::Bookmarks => Some(self.render_bookmarks_panel(cx)),
            RightTab::Compare => Some(self.render_compare(cx)),
            RightTab::AtStep => None,
        };
        let (panel, right_flex) = match chosen {
            Some(panel) if self.right_tab == RightTab::Time => {
                (panel, splits.right * layout::TIME_FLEX / layout::SIDE_FLEX)
            }
            Some(panel) => (panel, wide),
            None => (self.render_at_step(cx), splits.right),
        };
        let at_step = div()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .flex_basis(relative(0.0))
            .child(self.render_tabs(cx))
            .child(panel.flex_grow(layout::FILL));

        // The panel row: three columns with one pixel rules between them,
        // drawn by the row's background showing through the gaps. Each
        // column after the first has a grip on its left edge that drags it.
        let log_column = log.flex_grow(splits.log);
        let middle_column = middle
            .relative()
            .flex_grow(splits.middle)
            .child(measure(|m| &m.middle, &self.measured))
            .child(grip(Edge::LogMiddle, cx));
        let at_step_column = at_step
            .relative()
            .flex_grow(right_flex)
            .child(grip(Edge::MiddleRight, cx));
        let panels = div()
            .relative()
            .flex()
            .flex_grow(layout::FILL)
            .min_h_0()
            .gap(px(1.0))
            .bg(rgb(theme::LINE))
            .child(log_column)
            .child(middle_column)
            .child(at_step_column)
            .child(measure(|m| &m.panels, &self.measured));

        let cluster_bar = self.render_cluster_bar(cx);
        // The terminal pane, while a shell or gdb runs, under the panels.
        let terminal = self.render_terminal(window, cx);
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .child(header)
            .children(cluster_bar)
            .child(timeline)
            .child(panels)
            .children(terminal)
            .child(measure(|m| &m.session, &self.measured))
    }

    /// The header: the mark, the run and what it built, verdict pills, and
    /// the run's size on the right.
    fn render_header(
        &self,
        fit: ToolbarFit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let session = self.session();
        let run = &session.run;
        let fonts = &self.fonts;

        let brand = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(size::BRAND_GAP))
            .child(icon(Icon::Mark, size::MARK_ICON, theme::AMBER))
            .child(
                div()
                    .text_size(px(size::TEXT_BRAND))
                    .font_weight(FontWeight::BOLD)
                    .child("Rewind"),
            );

        let subject = div()
            .min_w_0()
            .truncate()
            .font_family(fonts.mono.clone())
            .text_size(px(size::TEXT_SUBJECT))
            .text_color(rgb(theme::MUTED))
            .child(describe::clip(
                &short_store_paths(&run.subject()),
                MAX_SUBJECT_CHARS,
            ));

        // The verdict of the run on screen, then the run it is compared
        // with, if any.
        let verdict = run.verdict();
        let tone = match verdict {
            Verdict::Failed => PillTone::Failed,
            Verdict::Passed => PillTone::Passed,
        };
        let name = describe::clip(&run.label(), MAX_NAME_CHARS);
        // The left side gives way to the run's size on the right: what
        // does not fit is cut off rather than drawn over it.
        let mut left = div()
            .flex()
            .min_w_0()
            .overflow_hidden()
            .items_center()
            .gap(px(size::HEADER_GAP))
            .child(brand)
            .child(subject)
            .child(
                div()
                    .id("shown-pill")
                    .flex_none()
                    .child(pill(
                        format!("{name} \u{b7} {}", run.verdict_label()),
                        tone,
                        fonts,
                    ))
                    .tooltip(tooltip(SHOWN_NOTE)),
            );
        if let Some(other) = &session.other {
            let other_name = describe::clip(&other.label(), MAX_NAME_CHARS);
            left = left.child(
                div()
                    .id("compared-pill")
                    .flex_none()
                    .child(pill(
                        format!("{other_name} \u{b7} {}", other.verdict_label()),
                        PillTone::Compared,
                        fonts,
                    ))
                    .tooltip(tooltip(if self.runs.pinned_compare.is_some() {
                        COMPARED_PINNED_NOTE
                    } else {
                        COMPARED_NOTE
                    })),
            );
        }

        // Where a forked run branched off its parent.
        if let Some(m) = &run.manifest
            && let Some(parent) = &m.parent
        {
            let schedule = format!(" \u{b7} schedule {}", m.spec.schedule);
            left = left.child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(fonts.mono.clone())
                    .text_size(px(size::TEXT_SMALL))
                    .text_color(rgb(theme::MUTED))
                    .child(format!(
                        "fork of {} at {}{schedule}",
                        short_id(&parent.run),
                        thousands(parent.step)
                    )),
            );
        }

        // The Runs panel's toggle, with how many runs the build has.
        if let Some(family) = &self.runs.family {
            let open = self.right_tab == RightTab::Runs;
            let toggle = div()
                    .id("runs-toggle")
                    .role(Role::Button)
                    .aria_label(format!("Runs ({})", family.runs.len()))
                    .flex_none()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(pill(
                        format!("runs \u{b7} {}", family.runs.len()),
                        if open {
                            PillTone::Compared
                        } else {
                            PillTone::Quiet
                        },
                        fonts,
                    ))
                    .tooltip(tooltip(
                        "Show or hide the Runs panel: every run of this build, the run first recorded, the schedules rewind check tried and every fork, drawn as a tree.",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_runs(cx)));
            left = left.child(self.with_callout(toggle, Anchor::RunsPill, cx));
        }

        // The value blamed last, while its search runs and after.
        if let Some(chip) = self.blame_chip(cx) {
            left = left.child(chip);
        }

        // The run's size, or, while another run is read to take its place,
        // which one. A window too narrow for the full toolbar is too narrow
        // for the whole size too: it shows the steps, the rest in a note.
        let timeline = &run.timeline;
        let size_label = format!(
            "{} steps \u{b7} {} events \u{b7} {VCPUS} vCPU",
            thousands(timeline.total),
            thousands(timeline.trace.events.len() as u64)
        );
        let stats = match (&self.loading, fit) {
            (Some(path), _) => div().child(opening_label(path)),
            (None, ToolbarFit::Full) => div().child(size_label),
            (None, ToolbarFit::Compact) => div().child(
                div()
                    .id("run-size")
                    .tooltip(tooltip(size_label))
                    .child(format!("{} steps", thousands(timeline.total))),
            ),
        };
        self.header_frame(left, Some(stats.into_any_element()), window, cx)
    }

    /// The header bar around `left`: on the right the run's size, the
    /// license pill, the tour's "?" button and, when the app draws its own
    /// chrome, the window controls. The whole bar is the title bar then.
    fn header_frame(
        &self,
        left: Div,
        stats: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let mut right = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(size::HEADER_GAP))
            .font_family(self.fonts.mono.clone())
            .text_size(px(size::TEXT_SMALL))
            .text_color(rgb(theme::MUTED));
        if let Some(stats) = stats {
            right = right.child(stats);
        }
        // The browser viewer is free to use and has no license or local API.
        if !cfg!(target_family = "wasm") {
            if let Some(api_pill) = self.render_api_pill(cx) {
                right = right.child(api_pill);
            }
            right = right.child(self.render_license_pill(cx));
        }
        right = right.child(self.help_button(cx));
        let controls = self.window_controls(window);
        let pad_right = if controls.is_some() {
            size::CONTROLS_PAD_RIGHT
        } else {
            size::PAGE_PAD_X
        };
        if let Some(controls) = controls {
            right = right.child(controls);
        }

        let header = div()
            .h(px(size::HEADER_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(size::HEADER_GAP))
            .pl(px(size::PAGE_PAD_X))
            .pr(px(pad_right))
            .bg(rgb(theme::PANEL))
            .border_b_1()
            .border_color(rgb(theme::LINE))
            .child(left)
            .child(right);
        self.titlebar(header, window, cx)
    }

    /// The "?" button that lists the keys, and starts the tour from there.
    fn help_button(&self, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        div()
            .id("help")
            .role(Role::Button)
            .aria_label("Keys and the tour (?)")
            .size(px(size::ICON_BUTTON_WIDTH))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            .font_family(self.fonts.ui.clone())
            .text_size(px(size::TEXT_UI))
            .text_color(rgb(theme::MUTED))
            .hover(|s| s.text_color(rgb(theme::TEXT)).bg(rgb(theme::RAISED_HOVER)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| this.toggle_shortcuts(window, cx)))
            .child("?")
    }

    /// The mark of the step where the compared runs' schedules part, when
    /// the track shows it: dashed blue, as it leads to the divergence, and
    /// like the bookmarks it goes to its step on a click and says what the
    /// schedules do there when pointed at.
    fn split_mark(
        &self,
        view: crate::view::View,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let session = self.session.as_ref()?;
        let split = session.split.as_ref()?;
        let step = split.step;
        if !view.contains(step) {
            return None;
        }
        let note = split.tooltip(&session.other_run().unwrap_or_default());
        Some(
            div()
                .id("split-mark")
                .absolute()
                .left(relative(view.fraction_of(step)))
                .top(px(-size::MARKER_OVERHANG))
                .bottom(px(-size::MARKER_OVERHANG))
                .w(px(size::SPLIT_MARK_HIT_WIDTH))
                .ml(px(-size::SPLIT_MARK_HIT_WIDTH / 2.0))
                .flex()
                .justify_center()
                .cursor_pointer()
                .tooltip(tooltip(note))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| this.jump_to(step, cx)))
                .child(
                    div()
                        .h_full()
                        .w(px(size::DIVERGENCE_WIDTH))
                        .border_l_2()
                        .border_dashed()
                        .border_color(rgb(theme::BLUE)),
                ),
        )
    }

    /// The marks of forks, dashed pale amber: the step this run was forked
    /// from its parent at, and each step forks of this run on disk were
    /// made at. Like the split mark, each goes to its step on a click and
    /// says what was forked there when pointed at.
    fn fork_marks(
        &self,
        view: crate::view::View,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Stateful<Div>> {
        let Some(session) = self.session.as_ref() else {
            return Vec::new();
        };

        // The parent's step, with a thicker line, then this run's forks.
        let mut marks: Vec<(SharedString, u64, f32, String)> = Vec::new();
        if let (Some(parent), Some(note)) = (session.run.parent(), session.run.parent_note()) {
            marks.push((
                "fork-mark-parent".into(),
                parent.step,
                size::FORK_MARK_WIDTH,
                note,
            ));
        }
        let shown_id = session
            .run
            .id()
            .map(ToString::to_string)
            .unwrap_or_default();
        let runs = self.runs.family.iter().flat_map(|f| f.runs.iter());
        for (step, forks) in crate::family::forks_by_step(runs, &shown_id) {
            marks.push((
                format!("fork-mark-{step}").into(),
                step,
                size::DISK_FORK_MARK_WIDTH,
                crate::family::forks_note(step, &forks),
            ));
        }

        marks
            .into_iter()
            .filter(|(_, step, _, _)| view.contains(*step))
            .map(|(id, step, width, note)| {
                div()
                    .id(id)
                    .absolute()
                    .left(relative(view.fraction_of(step)))
                    .top(px(-size::MARKER_OVERHANG))
                    .bottom(px(-size::MARKER_OVERHANG))
                    .w(px(size::SPLIT_MARK_HIT_WIDTH))
                    .ml(px(-size::SPLIT_MARK_HIT_WIDTH / 2.0))
                    .flex()
                    .justify_center()
                    .cursor_pointer()
                    .tooltip(tooltip(note))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| this.jump_to(step, cx)))
                    .child(
                        div()
                            .h_full()
                            .w(px(width))
                            .border_l(px(width))
                            .border_dashed()
                            .border_color(rgb(theme::AMBER_PALE)),
                    )
            })
            .collect()
    }

    /// The timeline: phase segments, ticks, markers and the playhead over
    /// a track that scrubs on click and drag, the switch band under it,
    /// then the controls row.
    fn render_timeline(
        &mut self,
        fit: ToolbarFit,
        labels_width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let session = self.session();
        let t = &session.run.timeline;
        let step = self.step;
        let active_phase = t.phase_index_at(step);
        let mono = self.fonts.mono.clone();

        // Where a step sits along the track, which shows the zoomed
        // window or the whole run.
        let view = self.timeline_view();
        let place = |s: u64| view.fraction_of(s);

        let mut track = div()
            .id("track")
            .relative()
            .h(px(size::TRACK_HEIGHT))
            .w_full()
            .cursor_pointer()
            .font_family(mono)
            .text_size(px(size::TEXT_SMALL));

        // The phases, each a segment as wide as its share of the steps
        // shown.
        for (i, phase) in t.phases.iter().enumerate() {
            let start = place(phase.start).max(0.0);
            let end = place(phase.end).min(1.0);
            if end <= start {
                continue;
            }
            let share = end - start;
            let active = Some(i) == active_phase;
            let (bg, fg) = if active {
                (theme::AMBER_DEEP, theme::AMBER_PALE)
            } else {
                (
                    theme::PHASE_GREYS[i % theme::PHASE_GREYS.len()],
                    theme::SOFT,
                )
            };
            let mut segment = div()
                .size_full()
                .flex()
                .items_center()
                .pl(px(size::SEGMENT_LABEL_PAD))
                .overflow_hidden()
                .whitespace_nowrap()
                .rounded(px(size::RADIUS_SEGMENT))
                .bg(rgb(bg))
                .text_color(rgb(fg));
            if share > layout::LABEL_MIN_SHARE {
                segment = segment.child(phase.name.clone());
            }
            track = track.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(start))
                    .w(relative(share))
                    .pr(px(size::SEGMENT_GAP))
                    .child(segment),
            );
        }

        // Tick marks under the track at round step counts.
        for tick in view.ticks(layout::TICK_TARGET) {
            track = track.child(
                div()
                    .absolute()
                    .left(relative(place(tick)))
                    .bottom(px(-size::TICK_DROP))
                    .w(px(size::TICK_WIDTH))
                    .h(px(size::TICK_HEIGHT))
                    .bg(rgb(theme::TICK)),
            );
        }

        // Markers: forks made from here, the first divergence, the failure,
        // each where the track shows its step.
        let marker = |at: u64, width: f32, color: u32| {
            view.contains(at).then(|| {
                div()
                    .absolute()
                    .left(relative(place(at)))
                    .top(px(-size::MARKER_OVERHANG))
                    .bottom(px(-size::MARKER_OVERHANG))
                    .w(px(width))
                    .bg(rgb(color))
            })
        };
        track = track.children(self.fork_marks(view, cx));
        for (n, fork) in self.shown.forks.iter().enumerate() {
            let color = match fork.state {
                ForkState::Failed(_) => theme::MUTED,
                ForkState::Pending | ForkState::Created(_) => theme::AMBER_PALE,
            };
            let mark = marker(fork.step, size::FORK_MARK_WIDTH, color).map(|m| {
                m.bg(rgba(0))
                    .border_l_2()
                    .border_dashed()
                    .border_color(rgb(color))
            });

            // A fork the engine is still running pulses.
            if fork.state != ForkState::Pending {
                track = track.children(mark);
                continue;
            }
            track = track.children(mark.map(|m| pulsing(("fork-mark", n), m)));
        }
        if let Some(divergence) = session.divergence_step() {
            track = track.children(marker(divergence, size::DIVERGENCE_WIDTH, theme::BLUE));
        }
        track = track.children(self.split_mark(view, cx));
        track = track.children(self.bookmark_marks(view, cx));
        track = track.children(self.assertion_marks(view, cx));
        track = track.children(self.blame_marks(view, cx));
        if let Some(failure) = t.failure {
            track = track.children(marker(failure.step, size::FAILURE_WIDTH, theme::RED));
        }

        // The step under the pointer, and the steps a zoom shows.
        track = track.children(self.track_labels());

        // The playhead: an amber bar in a soft glow, when the track shows
        // its step.
        let at = relative(place(step));
        if view.contains(step) {
            track = track
                .child(
                    div()
                        .absolute()
                        .left(at)
                        .ml(px(-size::PLAYHEAD_GLOW_WIDTH / 2.0))
                        .top(px(-size::PLAYHEAD_OVERHANG - size::PLAYHEAD_WIDTH))
                        .bottom(px(-size::PLAYHEAD_OVERHANG - size::PLAYHEAD_WIDTH))
                        .w(px(size::PLAYHEAD_GLOW_WIDTH))
                        .rounded(px(size::PLAYHEAD_GLOW_WIDTH / 2.0))
                        .bg(rgba(theme::AMBER_GLOW_A)),
                )
                .child(
                    div()
                        .absolute()
                        .left(at)
                        .ml(px(-size::PLAYHEAD_WIDTH / 2.0))
                        .top(px(-size::PLAYHEAD_OVERHANG))
                        .bottom(px(-size::PLAYHEAD_OVERHANG))
                        .w(px(size::PLAYHEAD_WIDTH))
                        .rounded(px(size::RADIUS_PLAYHEAD))
                        .bg(rgb(theme::AMBER)),
                );
        }

        // The focus ring, while the scrubber has the keyboard.
        if self.focus.is_focused(window) {
            track = track.child(
                div()
                    .absolute()
                    .top(px(-size::FOCUS_RING_OUTSET_Y))
                    .bottom(px(-size::FOCUS_RING_OUTSET_Y))
                    .left(px(-size::FOCUS_RING_OUTSET_X))
                    .right(px(-size::FOCUS_RING_OUTSET_X))
                    .rounded(px(size::RADIUS_FOCUS))
                    .border_1()
                    .border_color(rgba(theme::FOCUS_RING_A)),
            );
        }

        track = track.child(self.track_input(cx));
        let track = self.with_callout(track, Anchor::Timeline, cx);
        let band = self.render_switch_band(view, cx);
        let tests = self.render_test_strip(view, cx);

        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(size::TRACK_TO_CONTROLS))
            .pt(px(size::TIMELINE_PAD_TOP))
            .pb(px(size::TIMELINE_PAD_BOTTOM))
            .px(px(size::PAGE_PAD_X))
            .border_b_1()
            .border_color(rgb(theme::LINE))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(track)
                    .children(band)
                    .children(tests),
            )
            .child(self.render_controls(fit, labels_width, cx))
    }

    /// An invisible layer over the track that turns clicks and drags into
    /// playhead moves. The listeners are window-wide so a drag keeps going
    /// when the pointer leaves the track. The window calls them for every
    /// event wherever the pointer is and whatever is drawn over the track,
    /// so a press, the pointer's readout and the wheel each ask the
    /// layer's hitbox whether the pointer is on the track with no menu,
    /// sheet or dialog over it.
    fn track_input(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let dragging = self.dragging.clone();
        let focus = self.focus.clone();
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, _| {
                let along = move |position: Point<Pixels>| {
                    let offset = position.x - bounds.origin.x;
                    offset / bounds.size.width
                };

                // A press on the track starts a drag and moves the playhead.
                let (down_view, down_drag) = (view.clone(), dragging.clone());
                let down_hitbox = hitbox.clone();
                window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                    let pressed = e.button == MouseButton::Left && down_hitbox.is_hovered(window);
                    if phase != DispatchPhase::Bubble || !pressed {
                        return;
                    }
                    down_drag.set(true);
                    window.focus(&focus, cx);
                    down_view.update(cx, |this, cx| {
                        this.scrub_to(along(e.position), Scrub::Press, cx)
                    });
                });

                // Moving with the button held drags the playhead; moving
                // without it over the track shows the step under the
                // pointer.
                let (move_view, move_drag) = (view.clone(), dragging.clone());
                let move_hitbox = hitbox.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let over = move_hitbox.is_hovered(window).then(|| along(e.position));
                    move_view.update(cx, |this, cx| this.set_hover(over, cx));
                    if !move_drag.get() {
                        return;
                    }
                    if e.pressed_button != Some(MouseButton::Left) {
                        move_drag.set(false);
                        return;
                    }
                    move_view.update(cx, |this, cx| {
                        this.scrub_to(along(e.position), Scrub::Drag, cx)
                    });
                });

                // The wheel over the track zooms and pans.
                let wheel_view = view.clone();
                window.on_mouse_event(move |e: &ScrollWheelEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || !hitbox.should_handle_scroll(window) {
                        return;
                    }
                    wheel_view.update(cx, |this, cx| {
                        this.track_wheel(along(e.position), e.delta, e.modifiers.shift, cx)
                    });
                });

                // Letting go anywhere ends the drag.
                let up_drag = dragging.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, _, _, _| {
                    if e.button == MouseButton::Left {
                        up_drag.set(false);
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    /// Which toolbar the window has room for this frame, and how wide the
    /// full row's labels that change are. The header follows the same
    /// choice.
    fn choose_toolbar(&self, window: &mut Window) -> (ToolbarFit, Pixels) {
        let t = &self.session().run.timeline;

        // The labels that change: the stride, the step and the run's
        // length, the phase and the amber button's. With them shaped in
        // their fonts, the full row is as wide as its other parts were
        // last laid out at plus these.
        let phase = clip_label(
            &t.phase_index_at(self.step)
                .map_or_else(String::new, |i| t.phases[i].name.clone()),
        );
        let (step_text, total_text) = self.step_readout_texts();
        let (ui, mono) = (&self.fonts.ui, &self.fonts.mono);
        let labels_width = [
            (
                self.chosen_stride().shown,
                ui,
                FontWeight::NORMAL,
                size::TEXT_UI,
            ),
            (step_text, mono, FontWeight::SEMIBOLD, size::TEXT_READOUT),
            (total_text, mono, FontWeight::SEMIBOLD, size::TEXT_READOUT),
            (phase.shown, mono, FontWeight::NORMAL, size::TEXT_READOUT),
            (
                here_label(self.here_action, ToolbarFit::Full),
                ui,
                FontWeight::SEMIBOLD,
                size::TEXT_UI,
            ),
        ]
        .into_iter()
        .map(|(text, family, weight, text_size)| {
            text_width(window, text, family, weight, text_size)
        })
        .fold(px(0.0), |sum, w| sum + w);

        // The toolbar to show; the full one until the full row has been
        // laid out once.
        let viewport = window.viewport_size().width;
        let memory = self.toolbar.get();
        let fit = match memory.full_fixed {
            Some(fixed) => next_fit(memory.shown, fixed + labels_width, viewport),
            None => ToolbarFit::Full,
        };
        self.toolbar.set(ToolbarMemory {
            shown: fit,
            ..memory
        });
        (fit, labels_width)
    }

    /// Transport buttons on the left; readouts and the fork button on the
    /// right. When the full row does not fit the window with the labels on
    /// screen, a compact toolbar gives the buttons shorter labels and puts
    /// their full names in their notes.
    fn render_controls(
        &self,
        fit: ToolbarFit,
        labels_width: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let session = self.session();
        let t = &session.run.timeline;
        let has_divergence = if session.divergence_step().is_some() {
            Availability::Enabled
        } else {
            Availability::Disabled
        };
        let has_failure = if t.failure.is_some() {
            Availability::Enabled
        } else {
            Availability::Disabled
        };

        // Back and Forward through the playhead's jumps.
        let availability = |can: bool| {
            if can {
                Availability::Enabled
            } else {
                Availability::Disabled
            }
        };
        let back = button(
            "back",
            ButtonStyle::Neutral,
            availability(self.shown.history.can_go_back()),
        )
        .aria_label("Back (Alt+Left)")
        .tooltip(tooltip(BACK_NOTE))
        .w(px(size::ICON_BUTTON_WIDTH))
        .px_0()
        .child(icon(Icon::Back, size::ICON_START, theme::TEXT))
        .on_click(cx.listener(|this, _, _, cx| this.go_back(cx)));
        let forward = button(
            "forward",
            ButtonStyle::Neutral,
            availability(self.shown.history.can_go_forward()),
        )
        .aria_label("Forward (Alt+Right)")
        .tooltip(tooltip(FORWARD_NOTE))
        .w(px(size::ICON_BUTTON_WIDTH))
        .px_0()
        .child(icon(Icon::Forward, size::ICON_START, theme::TEXT))
        .on_click(cx.listener(|this, _, _, cx| this.go_forward(cx)));

        let start = button("to-start", ButtonStyle::Neutral, Availability::Enabled)
            .aria_label("Go to start (Home)")
            .w(px(size::ICON_BUTTON_WIDTH))
            .px_0()
            .child(icon(Icon::GoToStart, size::ICON_START, theme::TEXT))
            .on_click(cx.listener(|this, _, _, cx| this.go(Motion::Start, cx)));
        // Previous and Next: named in the full toolbar, chevrons with
        // their names in a note in the compact one.
        let previous = button(
            "previous-event",
            ButtonStyle::Neutral,
            Availability::Enabled,
        )
        .aria_label("Previous stop (Left)")
        .child(icon(Icon::ChevronLeft, size::ICON_CHEVRON, theme::TEXT))
        .on_click(cx.listener(|this, _, _, cx| this.go(Motion::PreviousEvent, cx)));
        let next = button("next-event", ButtonStyle::Neutral, Availability::Enabled)
            .aria_label("Next stop (Right)")
            .on_click(cx.listener(|this, _, _, cx| this.go(Motion::NextEvent, cx)));
        let next_chevron = icon(Icon::ChevronRight, size::ICON_CHEVRON, theme::TEXT);
        let (previous, next) = match fit {
            ToolbarFit::Full => (
                previous.child("Previous"),
                next.child("Next").child(next_chevron),
            ),
            ToolbarFit::Compact => (
                previous
                    .tooltip(tooltip(PREVIOUS_NOTE))
                    .w(px(size::ICON_BUTTON_WIDTH))
                    .px_0(),
                next.tooltip(tooltip(NEXT_NOTE))
                    .w(px(size::ICON_BUTTON_WIDTH))
                    .px_0()
                    .child(next_chevron),
            ),
        };

        // The jumps: "Jump to" only when the full toolbar fits.
        let divergence = button("to-divergence", ButtonStyle::Divergence, has_divergence)
            .aria_label("Jump to divergence (D)")
            .on_click(cx.listener(|this, _, _, cx| this.go(Motion::Divergence, cx)));
        let failure = button("to-failure", ButtonStyle::Failure, has_failure)
            .aria_label("Jump to failure (F)")
            .on_click(cx.listener(|this, _, _, cx| this.go(Motion::Failure, cx)));
        let (divergence, failure) = match fit {
            ToolbarFit::Full => (
                divergence.child("Jump to divergence"),
                failure.child("Jump to failure"),
            ),
            ToolbarFit::Compact => (
                divergence
                    .tooltip(tooltip(DIVERGENCE_NOTE))
                    .child("Divergence"),
                failure.tooltip(tooltip(FAILURE_NOTE)).child("Failure"),
            ),
        };
        let divergence = self.with_callout(divergence, Anchor::DivergenceButton, cx);
        let failure = self.with_callout(failure, Anchor::FailureButton, cx);

        // The phase, cut to the toolbar's cap with the whole name in its
        // note; the compact toolbar leaves it to the phase track above.
        let phase = clip_label(
            &t.phase_index_at(self.step)
                .map_or_else(String::new, |i| t.phases[i].name.clone()),
        );
        let phase = div()
            .id("phase-readout")
            .when_some(phase.whole, |d, whole| {
                d.tooltip(tooltip(format!("Phase: {whole}")))
            })
            .child(readout(
                "phase",
                phase.shown,
                theme::TEXT,
                FontWeight::NORMAL,
            ));
        let readouts = div()
            .flex()
            .items_center()
            .gap(px(size::READOUT_GAP))
            .font_family(self.fonts.mono.clone())
            .text_size(px(size::TEXT_READOUT))
            .child(self.render_step_readout(cx))
            .when(fit == ToolbarFit::Full, |d| d.child(phase));
        // While forks made here run, the button's icon turns and its note
        // says how many; a click still starts another.
        let forking = self
            .shown
            .forks
            .iter()
            .filter(|f| f.state == ForkState::Pending)
            .count();
        // The button forks, or checks from here once its menu says so;
        // the menu opens from the chevron beside it.
        let busy = forking > 0 || self.checking();
        let fork_icon = if busy {
            spinner("fork-spinner", size::ICON_FORK, theme::AMBER_INK).into_any_element()
        } else {
            icon(Icon::Fork, size::ICON_FORK, theme::AMBER_INK).into_any_element()
        };
        // The compact toolbar drops "from here", and Fork says it in
        // its note.
        let label = here_label(self.here_action, fit);
        let note = match (self.here_action, fit) {
            (HereAction::Fork, ToolbarFit::Full) => None,
            (HereAction::Fork, ToolbarFit::Compact) => Some(FORK_NOTE.to_string()),
            (HereAction::Check { schedules, seeds }, _) => Some(check_note(schedules, seeds)),
        };
        let note = match (forking, note) {
            (0, note) => note,
            (forking, _) => Some(forking_note(forking)),
        };
        let fork = button("fork", ButtonStyle::Primary, Availability::Enabled)
            .aria_label(label.clone())
            .rounded_r(px(0.0))
            .child(fork_icon)
            .child(label)
            .when_some(note, |b, note| b.tooltip(tooltip(note)))
            .on_click(cx.listener(|this, _, _, cx| this.act_here(cx)));
        let chooser = button("fork-menu", ButtonStyle::Primary, Availability::Enabled)
            .aria_label("Choose action at playhead")
            .aria_expanded(self.here_menu.is_some())
            .rounded_l(px(0.0))
            .px(px(size::CONTROL_GAP))
            .border_l_1()
            .border_color(rgb(theme::AMBER_DEEP))
            .child("\u{25be}")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_here_menu(e.position, cx);
                }),
            );
        let fork = self.with_callout(
            div().flex().child(fork).child(chooser),
            Anchor::ForkButton,
            cx,
        );

        // Once laid out, the full row tells how wide its other parts are,
        // unless the step field stands in for the step readout. A full row
        // that turns out not to fit is drawn again, compact.
        let learn = fit == ToolbarFit::Full && self.step_entry.is_none();
        let memory = self.toolbar.clone();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(size::READOUT_GAP))
            .when(learn, |row| {
                row.on_children_prepainted(move |groups, window, _| {
                    let [left, right] = groups.as_slice() else {
                        return;
                    };
                    let row_width = left.size.width
                        + right.size.width
                        + px(size::READOUT_GAP + 2.0 * size::PAGE_PAD_X);
                    memory.set(ToolbarMemory {
                        full_fixed: Some(row_width - labels_width),
                        ..memory.get()
                    });
                    let viewport = window.viewport_size().width;
                    if next_fit(ToolbarFit::Full, row_width, viewport) == ToolbarFit::Compact {
                        window.on_next_frame(|window, _| window.refresh());
                    }
                })
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(size::CONTROL_GAP))
                    .child(back)
                    .child(forward)
                    .child(start)
                    .child(previous)
                    .child(next)
                    .child(self.render_stride_chooser(fit, cx))
                    .child(divergence)
                    .child(failure),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(size::READOUT_GAP))
                    .child(readouts)
                    .child(fork),
            )
    }

    /// The width of the step column: the run's longest step number.
    pub(super) fn step_column_width(&self) -> Pixels {
        let digits = thousands(self.session().run.timeline.total).len();
        px(digits as f32 * size::MONO_CHAR_WIDTH)
    }

    /// The build log up to the playhead, newest line at the bottom and
    /// highlighted. Only the rows on screen are built.
    fn render_log(&mut self, cx: &mut Context<Self>) -> Div {
        let filter = self.log_filter;
        let count = self.session().run.timeline.line_count_at(filter, self.step);

        // Follow the playhead: when it moves, scroll the newest line to
        // the bottom; otherwise leave the user's scroll alone.
        let key = (self.step, filter);
        if self.shown.log_followed != Some(key) && count > 0 {
            self.log_scroll
                .scroll_to_item_strict(count - 1, ScrollStrategy::Bottom);
            self.shown.log_followed = Some(key);
        }

        let console_on = filter == LogFilter::WithConsole;
        let console_label = if console_on {
            "kernel console: on"
        } else {
            "kernel console: off"
        };
        let toggle = div()
            .id("console-toggle")
            .role(Role::Button)
            .aria_label(console_label)
            .cursor_pointer()
            .text_color(rgb(if console_on {
                theme::AMBER
            } else {
                theme::MUTED
            }))
            .hover(|s| s.text_color(rgb(theme::TEXT)))
            .child(console_label)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_console(cx)));

        let step_width = self.step_column_width();
        let selected = self.selected_range(Surface::Log);
        let list = uniform_list(
            "log",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let lines = this.session().run.timeline.lines(this.log_filter);
                let registry = this.selecting.registry.clone();
                range
                    .map(|i| {
                        let line = &lines[i];
                        let now = i + 1 == count;
                        let seek = seek_on_click(line.step, cx);
                        let color = match line.tone {
                            Tone::Error => theme::RED,
                            Tone::Phase => theme::AMBER,
                            Tone::Stderr => theme::STDERR,
                            Tone::Console => theme::MUTED,
                            Tone::Normal => theme::SOFT,
                        };
                        // The line in its tone's color, with the runs its
                        // program colored on its terminal in theirs.
                        let shown = mapped(&line.text);
                        let pens = penned(&shown, &line.pens);
                        let text = shown.shown;
                        let part = selected
                            .as_ref()
                            .and_then(|r| part_of_line(r, i, text.len()));
                        // A click on the step goes there; the line itself
                        // is text to select.
                        div()
                            .w_full()
                            .h(px(size::LOG_ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .gap(px(size::LOG_COLUMN_GAP))
                            .px(px(size::PANEL_PAD_X))
                            .when(now, |d| d.bg(rgb(theme::ROW_NOW)))
                            .child(
                                div()
                                    .id(SharedString::from(format!("log-step-{i}")))
                                    .flex_none()
                                    .w(step_width)
                                    .flex()
                                    .justify_end()
                                    .cursor_pointer()
                                    .text_color(rgb(theme::FAINT))
                                    .hover(|s| s.text_color(rgb(theme::AMBER)))
                                    .on_click(seek)
                                    .tooltip(tooltip(LOG_STEP_NOTE))
                                    .child(thousands(line.step)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(color))
                                    .child(
                                        selectable(Surface::Log, i, text, part, &registry)
                                            .with_highlights(pens),
                                    ),
                            )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.log_scroll)
        .flex_grow(layout::FILL)
        .min_h_0()
        .py(px(size::LIST_PAD_Y));

        let body = div()
            .flex()
            .flex_col()
            .flex_grow(layout::FILL)
            .min_h_0()
            .cursor(CursorStyle::IBeam)
            .font_family(self.fonts.mono.clone())
            .text_size(px(size::TEXT_MONO))
            .when(count == 0, |d| {
                d.child(placeholder("No output up to this step."))
            })
            .child(list);
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .flex_basis(relative(0.0))
            .bg(rgb(theme::PANEL))
            .child(panel_title(
                "Build log \u{b7} up to this step",
                Some(toggle.into_any_element()),
            ))
            .child(selects(body, Surface::Log, cx))
    }

    /// The middle column: processes alive at the playhead above, files
    /// written up to it below.
    fn render_middle(&mut self, cx: &mut Context<Self>) -> Div {
        let step = self.step;
        let t = &self.session().run.timeline;
        let mono = self.fonts.mono.clone();

        // The process tree, indented by depth, threads in grey. Each row
        // is one line of text, the id padded to its column, so a selection
        // copies ids and labels together. The step each started at stands
        // before it, as in the files list, and goes there when clicked.
        let rows: Vec<_> = t.alive_rows(step).collect();
        let alive = rows.len();
        let now = t.active_row(step);
        let picked = self.shown.picked_row;
        let step_width = self.step_column_width();
        let selected = self.selected_range(Surface::Processes);
        let registry = self.selecting.registry.clone();
        let procs = div()
            .id("procs")
            .flex()
            .flex_col()
            .flex_grow(self.splits.procs)
            .flex_basis(relative(0.0))
            .min_h_0()
            .overflow_y_scroll()
            .py(px(size::LIST_PAD_Y))
            .cursor(CursorStyle::IBeam)
            .font_family(mono.clone())
            .text_size(px(size::TEXT_MONO))
            .children(rows.into_iter().enumerate().map(|(i, row)| {
                let (id_color, label_color) = match row.kind {
                    RowKind::Process => (theme::BLUE, theme::TEXT),
                    RowKind::Thread => (theme::FAINT, theme::MUTED),
                };
                let label = row.label_at(step);
                let text = process_row(row.tid, label).shown;
                let id_end = PID_CHARS.min(text.len());
                let part = selected
                    .as_ref()
                    .and_then(|r| part_of_line(r, i, text.len()));
                let colors = [
                    (0..id_end, color_only(id_color)),
                    (id_end..text.len(), color_only(label_color)),
                ];
                // The active thread or process from the last event or switch
                // is lit, as the log lights the playhead's line, and the
                // picked row more. A plain click on a row picks it, for its
                // card; a drag or a double click selects its text instead.
                let pick = Pick::of(row);
                div()
                    .id(SharedString::from(format!("proc-{i}")))
                    .role(Role::Button)
                    .aria_label(format!("Show the card of {} {label}", row.tid))
                    .flex()
                    .w_full()
                    .flex_none()
                    .items_center()
                    .gap(px(size::LIST_COLUMN_GAP))
                    .h(px(size::LIST_ROW_HEIGHT))
                    .px(px(size::PANEL_PAD_X))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::ROW_HOVER)))
                    .when(now == Some(i), |d| d.bg(rgb(theme::ROW_NOW)))
                    .when(picked == Some(pick), |d| d.bg(rgb(theme::ROW_PICKED)))
                    .on_click(
                        cx.listener(move |this, e: &ClickEvent, _, cx| this.click_row(pick, e, cx)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("proc-step-{i}")))
                            .flex_none()
                            .w(step_width)
                            .flex()
                            .justify_end()
                            .cursor_pointer()
                            .text_color(rgb(theme::FAINT))
                            .hover(|s| s.text_color(rgb(theme::AMBER)))
                            .on_click(seek_on_click(row.start, cx))
                            .tooltip(tooltip(PROCESS_STEP_NOTE))
                            .child(thousands(row.start)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .pl(px(row.depth as f32 * size::TREE_INDENT))
                            .child(
                                selectable(Surface::Processes, i, text, part, &registry)
                                    .with_highlights(colors),
                            ),
                    )
            }));
        let procs = selects(procs, Surface::Processes, cx);

        // Files, newest first: scroll back to the top when a new one lands.
        let files = t.file_count_at(step);
        if self.shown.files_followed != Some(files) {
            self.files_scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.shown.files_followed = Some(files);
        }
        let step_width = self.step_column_width();
        let selected = self.selected_range(Surface::Files);
        let file_list = uniform_list(
            "files",
            files,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let t = &this.session().run.timeline;
                let registry = this.selecting.registry.clone();
                range
                    .map(|i| {
                        let file = &t.files[files - 1 - i];
                        let color = match t.file_tone(file, step) {
                            FileTone::Error => theme::RED,
                            FileTone::Recent => theme::AMBER,
                            FileTone::Gone => theme::FAINT,
                            FileTone::Output => theme::GREEN_SOFT,
                            FileTone::Normal => theme::SOFT,
                        };
                        let op = match file.op {
                            FileOp::Write => "",
                            FileOp::Unlink => "rm",
                            FileOp::Rename => "mv",
                            FileOp::Output => "out",
                        };

                        // A click on the step goes there; a click anywhere
                        // else opens the file in the viewer, or, while two
                        // runs are open, compares it in both. A directory
                        // has no bytes to compare, so the viewer lists its
                        // files either way. A drag or a double click
                        // selects the path instead.
                        let (path, pid) = (file.path.clone(), file.pid);
                        let comparing = this.session().other.is_some() && !t.has_files_under(&path);
                        let open = cx.listener(move |this, e: &ClickEvent, _, cx| {
                            if !this.plain_click(e) {
                                return;
                            }
                            if comparing {
                                this.open_file_diff(path.clone(), cx);
                            } else {
                                this.open_file(path.clone(), pid, cx);
                            }
                        });
                        let label = if comparing {
                            format!("Compare {} in both runs", file.path)
                        } else {
                            format!("Show {} at this step", file.path)
                        };
                        let seek = seek_on_click(file.step, cx);
                        let text = mapped(&file.path).shown;
                        let part = selected
                            .as_ref()
                            .and_then(|r| part_of_line(r, i, text.len()));
                        div()
                            .id(i)
                            .role(Role::Button)
                            .aria_label(label)
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::ROW_HOVER)))
                            .on_click(open)
                            .w_full()
                            .h(px(size::LIST_ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .gap(px(size::LIST_COLUMN_GAP))
                            .px(px(size::PANEL_PAD_X))
                            .child(
                                div()
                                    .id(SharedString::from(format!("file-step-{i}")))
                                    .flex_none()
                                    .w(step_width)
                                    .flex()
                                    .justify_end()
                                    .text_color(rgb(theme::FAINT))
                                    .hover(|s| s.text_color(rgb(theme::AMBER)))
                                    .on_click(seek)
                                    .tooltip(tooltip(FILE_STEP_NOTE))
                                    .child(thousands(file.step)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(size::OP_COLUMN_WIDTH))
                                    .text_color(rgb(theme::FAINT))
                                    .child(op),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis_start()
                                    .text_color(rgb(color))
                                    .child(selectable(Surface::Files, i, text, part, &registry)),
                            )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.files_scroll)
        .flex_grow(self.splits.files)
        .flex_basis(relative(0.0))
        .min_h_0()
        .py(px(size::LIST_PAD_Y))
        .font_family(mono.clone())
        .text_size(px(size::TEXT_MONO));
        let file_list = selects(file_list, Surface::Files, cx);

        let count = |n: usize| div().font_family(mono.clone()).child(thousands(n as u64));
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .flex_basis(relative(0.0))
            .bg(rgb(theme::PANEL))
            .child(panel_title(
                "Process tree \u{b7} alive",
                Some(count(alive).into_any_element()),
            ))
            .child(procs)
            .child(
                div()
                    .relative()
                    .border_t_1()
                    .border_color(rgb(theme::LINE_SOFT))
                    .child(panel_title(
                        "Files \u{b7} newest first",
                        Some(count(files).into_any_element()),
                    ))
                    .child(grip(Edge::ProcsFiles, cx)),
            )
            .when(files == 0, |d| {
                d.child(placeholder("No files written up to this step."))
            })
            .child(file_list)
    }

    /// The right column: the switch or last event at the playhead, the divergence
    /// and fork cards when they apply, and the inspect buttons.
    fn render_at_step(&mut self, cx: &mut Context<Self>) -> Div {
        let session = self.session();
        let t = &session.run.timeline;
        let step = self.step;
        let mono = self.fonts.mono.clone();

        // The switch at the playhead or the last event: its step, then its description.
        let registry = self.selecting.registry.clone();
        let event_range = self.selected_range(Surface::EventCard);
        let event_lines = self.event_card_lines();
        let event_line = |line: usize| {
            let text = event_lines
                .get(line)
                .map(|m| m.shown.clone())
                .unwrap_or_default();
            let part = event_range
                .as_ref()
                .and_then(|r| part_of_line(r, line, text.len()));
            selectable(Surface::EventCard, line, text, part, &registry)
        };
        let stopped_here = session.run.stopped_at(step).is_some();
        let switched_here = t.switch_at(step).is_some_and(|s| s.step == step);
        let event_card = match t
            .event_index_at(step)
            .and_then(|i| t.event(i).map(|e| (i, e)))
        {
            // Stops and switches replace the last event's card and file link.
            _ if stopped_here || switched_here => card(theme::RAISED, theme::LINE)
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(size::TEXT_SMALL))
                        .text_color(rgb(theme::MUTED))
                        .child(event_line(0)),
                )
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(size::TEXT_EVENT))
                        .text_color(rgb(if stopped_here {
                            theme::RED
                        } else {
                            theme::TEXT
                        }))
                        .child(event_line(1)),
                ),
            None => card(theme::RAISED, theme::LINE)
                .child(div().text_color(rgb(theme::MUTED)).child(event_line(0))),
            Some((index, event)) => {
                let described = describe::describe(event);
                let diverged_here = session
                    .comparison
                    .as_ref()
                    .and_then(|c| c.point.as_ref())
                    .and_then(|p| p.here)
                    .is_some_and(|here| here.index == index);
                let color = if diverged_here {
                    theme::BLUE_SOFT
                } else if described.tone == EventTone::Error {
                    theme::RED
                } else {
                    theme::TEXT
                };
                card(theme::RAISED, theme::LINE)
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(event_line(0)),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(size::TEXT_EVENT))
                            .text_color(rgb(color))
                            .child(event_line(1)),
                    )
                    .when_some(file_named_by(event), |card, path| {
                        // An event on a file links to the file at this step.
                        let pid = event.pid;
                        let label = format!(
                            "Show {} at this step",
                            describe::clip(&path, MAX_NAME_CHARS)
                        );
                        card.child(
                            div()
                                .id("show-event-file")
                                .role(Role::Button)
                                .aria_label(label.clone())
                                .cursor_pointer()
                                .text_color(rgb(theme::AMBER))
                                .hover(|s| s.text_color(rgb(theme::AMBER_HI)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .child(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_file(path.clone(), pid, cx)
                                })),
                        )
                    })
            }
        };
        let event_card = selects(
            event_card.cursor(CursorStyle::IBeam),
            Surface::EventCard,
            cx,
        );

        let mut column = div()
            .id("at-step")
            .flex()
            .flex_col()
            .flex_grow(layout::FILL)
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.at_step_scroll)
            .gap(px(size::SECTION_GAP))
            .p(px(size::PANEL_PAD_X));

        // The picked process's card stands in for the step's card.
        column = match self.render_picked_row(cx) {
            Some(picked) => column.child(picked),
            None => column.child(self.with_callout(event_card, Anchor::EventCard, cx)),
        };

        // Against the compared run: where the two first part, once the
        // playhead is past it, or that they never do.
        if self.shown_agreement().is_some() {
            let range = self.selected_range(Surface::Divergence);
            let lines = self.divergence_lines();
            let mut divergence =
                card(theme::BLUE_CARD, theme::BLUE_BORDER).cursor(CursorStyle::IBeam);
            for (i, line) in lines.into_iter().enumerate() {
                let part = range
                    .as_ref()
                    .and_then(|r| part_of_line(r, i, line.shown.len()));
                let text = selectable(Surface::Divergence, i, line.shown, part, &registry);
                divergence = divergence.child(if i == 0 {
                    card_title(theme::BLUE_SOFT).child(text)
                } else {
                    div().text_color(rgb(theme::SOFT)).child(text)
                });
            }
            // The card ends with its way to the Compare tab, so the link
            // goes with the card rather than below it.
            divergence = divergence.child(
                crate::ui::bookmarks::link("compare-open", "Compare side by side")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| this.select_tab(RightTab::Compare, cx))),
            );
            column = column.child(selects(divergence, Surface::Divergence, cx));
        }

        // The latest fork made from the playhead.
        let fork_lines = self.fork_card_lines();
        if !fork_lines.is_empty() {
            let range = self.selected_range(Surface::ForkCard);
            let mut fork = card(theme::AMBER_CARD, theme::AMBER_DEEP).cursor(CursorStyle::IBeam);
            for (i, line) in fork_lines.into_iter().enumerate() {
                let part = range
                    .as_ref()
                    .and_then(|r| part_of_line(r, i, line.shown.len()));
                let text = selectable(Surface::ForkCard, i, line.shown, part, &registry);
                fork = fork.child(if i == 0 {
                    card_title(theme::AMBER_PALE).child(text)
                } else {
                    div().text_color(rgb(theme::SOFT)).child(text)
                });
            }
            column = column.child(selects(fork, Surface::ForkCard, cx));
        }

        // The latest check from a step of this run.
        if let Some(sweep) = self.render_sweep(cx) {
            column = column.child(sweep);
        }

        // The run's bookmarks.
        column = column.child(self.render_bookmark_here(cx));

        // Inspect: engine actions at the playhead.
        let inspect = |id: &'static str, label: String, availability: Availability| {
            button(id, ButtonStyle::Neutral, availability)
                .aria_label(label.clone())
                .flex_1()
                .min_w_0()
                .h(px(size::INSPECT_BUTTON_HEIGHT))
                .child(div().truncate().child(label))
        };
        let grid = div()
            .flex()
            .flex_col()
            .gap(px(size::CARD_GAP))
            .child(
                div()
                    .flex()
                    .gap(px(size::CARD_GAP))
                    .child(
                        inspect("gdb", "Attach gdb".into(), Availability::Enabled)
                            .tooltip(tooltip(GDB_NOTE))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.attach_gdb(window, cx)),
                            ),
                    )
                    .child(
                        inspect("shell", "Open shell".into(), Availability::Enabled)
                            .tooltip(tooltip(SHELL_NOTE))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_shell(window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(size::CARD_GAP))
                    .child(
                        inspect("source", "Show source".into(), Availability::Enabled)
                            .tooltip(tooltip(SOURCE_NOTE))
                            .on_click(cx.listener(|this, _, _, cx| this.open_source(cx))),
                    )
                    .child(
                        inspect("export", "Export run".into(), Availability::Enabled)
                            .tooltip(tooltip(EXPORT_NOTE))
                            .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(size::CARD_GAP))
                    .child(
                        inspect("threads", "Show threads".into(), Availability::Enabled)
                            .tooltip(tooltip(THREADS_NOTE))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_lanes(cx))),
                    )
                    .child(
                        inspect("time", "Show time".into(), Availability::Enabled)
                            .tooltip(tooltip(TIME_NOTE))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_time(cx))),
                    ),
            )
            // The browser viewer's Copy link, on a row of its own so no row
            // holds more than two buttons.
            .children(
                self.render_copy_link(&inspect, cx)
                    .map(|copy| div().flex().gap(px(size::CARD_GAP)).child(copy)),
            );
        // The buttons stay at the foot of the column however long the
        // cards above them grow, which scroll instead.
        let inspect = div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(size::CARD_GAP))
            .p(px(size::PANEL_PAD_X))
            .border_t_1()
            .border_color(rgb(theme::LINE_SOFT))
            .child(
                div()
                    .text_size(px(size::TEXT_SMALL))
                    .text_color(rgb(theme::MUTED))
                    .child("INSPECT"),
            )
            .child(grid);

        // A fade over the foot of the cards while more of them is scrolled
        // out of view below, since the column draws no scrollbar. The
        // handle's offset is negative as the column scrolls down.
        let scroll = &self.at_step_scroll;
        let hidden_below = scroll.max_offset().y + scroll.offset().y > px(SCROLL_SLACK);
        let panel = gpui::Hsla::from(rgb(theme::PANEL));
        let cards = div()
            .relative()
            .flex()
            .flex_col()
            .flex_grow(layout::FILL)
            .min_h_0()
            .child(column)
            .when(hidden_below, |cards| {
                cards.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(px(size::SCROLL_FADE_HEIGHT))
                        .bg(gpui::linear_gradient(
                            FADE_DOWNWARD,
                            gpui::linear_color_stop(panel.opacity(0.0), 0.0),
                            gpui::linear_color_stop(panel, 1.0),
                        )),
                )
            });

        div()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .flex_basis(relative(0.0))
            .bg(rgb(theme::PANEL))
            .child(cards)
            .child(inspect)
    }

    /// Notices stacked over the bottom right corner, newest last.
    fn render_notices(&self, cx: &mut Context<Self>) -> Div {
        let mut stack = div()
            .absolute()
            .right(px(size::NOTICE_INSET))
            .bottom(px(size::NOTICE_INSET))
            .w(px(size::NOTICE_WIDTH))
            .flex()
            .flex_col()
            .gap(px(size::CARD_GAP));
        let registry = self.selecting.registry.clone();
        for notice in self.notices.iter() {
            let surface = Surface::Notice(notice.id);
            let range = self.selected_range(surface);
            let line = |i: usize, text: String| {
                let part = range.as_ref().and_then(|r| part_of_line(r, i, text.len()));
                selectable(surface, i, text, part, &registry)
            };
            let (border, title_color) = match notice.tone {
                NoticeTone::Info => (theme::AMBER_DEEP, theme::AMBER_PALE),
                NoticeTone::Error => (theme::RED_BORDER, theme::RED_SOFT),
            };
            let id = notice.id;
            let close = div()
                .id(SharedString::from(format!("close-notice-{id}")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .flex_none()
                .cursor_pointer()
                .text_color(rgb(theme::MUTED))
                .hover(|s| s.text_color(rgb(theme::TEXT)))
                .child(icon(Icon::Close, size::ICON_CLOSE, theme::MUTED))
                .on_click(cx.listener(move |this, _, _, cx| this.dismiss(id, cx)));
            let body = div()
                .flex()
                .flex_col()
                .gap(px(size::CARD_GAP / 2.0))
                .cursor(CursorStyle::IBeam)
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(size::CARD_GAP))
                        .child(card_title(title_color).child(line(0, notice.title.to_string())))
                        .child(close),
                )
                .children(notice.body.lines().enumerate().map(|(i, text)| {
                    div()
                        .text_size(px(size::TEXT_CARD_TITLE))
                        .text_color(rgb(theme::SOFT))
                        .child(line(i + 1, mapped(text).shown))
                }));
            // A notice lies over the panels: a press on the notice or on
            // one of its buttons is the notice's alone, and does not also
            // click the row or the list under the notice.
            stack = stack.child(
                div()
                    .occlude()
                    .flex()
                    .flex_col()
                    .gap(px(size::CARD_GAP / 2.0))
                    .p(px(size::NOTICE_PAD))
                    .rounded(px(size::RADIUS_CARD))
                    .bg(rgb(theme::RAISED))
                    .border_1()
                    .border_color(rgb(border))
                    .shadow_lg()
                    .child(selects(body, surface, cx))
                    .when(!notice.actions.is_empty(), |d| {
                        d.child(self.render_notice_actions(id, &notice.actions, cx))
                    }),
            );
        }
        stack
    }

    /// A notice's actions as a row of small buttons, the first one
    /// filled.
    fn render_notice_actions(
        &self,
        id: u64,
        actions: &[NoticeAction],
        cx: &mut Context<Self>,
    ) -> Div {
        let mut row = div()
            .flex()
            .flex_wrap()
            .gap(px(size::CONTROL_GAP))
            .pt(px(size::CARD_GAP / 2.0));
        for (i, action) in actions.iter().enumerate() {
            let style = if i == 0 {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Neutral
            };
            let action = action.clone();
            row = row.child(
                button(
                    SharedString::from(format!("notice-{id}-{i}")),
                    style,
                    Availability::Enabled,
                )
                .aria_label(action.label())
                .h(px(size::NOTICE_BUTTON_HEIGHT))
                .child(action.label())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.run_action(id, action.clone(), window, cx)
                })),
            );
        }
        row
    }

    /// Before a run is open: the mark, a line of explanation, buttons to
    /// open a file or a link, and the runs recorded here most recently.
    fn render_empty(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let status = match &self.loading {
            Some(path) => format!("Opening {}\u{2026}", path.display()),
            None => "Open a recorded run to scrub through it, or look around an example first."
                .to_string(),
        };
        let open_file = button("open-file", ButtonStyle::Neutral, Availability::Enabled)
            .aria_label("Open recording")
            .child("Open\u{2026}")
            .on_click(cx.listener(|this, _, _, cx| this.prompt_open(cx)));
        let open_link = button("open-link", ButtonStyle::Neutral, Availability::Enabled)
            .aria_label("Open link")
            .child("Open link")
            .on_click(cx.listener(|this, _, window, cx| this.open_link_dialog(window, cx)));

        // The header, with only the mark on the left, is still the title
        // bar.
        let brand = div()
            .flex()
            .items_center()
            .gap(px(size::BRAND_GAP))
            .child(icon(Icon::Mark, size::MARK_ICON, theme::AMBER))
            .child(
                div()
                    .text_size(px(size::TEXT_BRAND))
                    .font_weight(FontWeight::BOLD)
                    .child("Rewind"),
            );
        let header = self.header_frame(brand, None, window, cx);

        let middle = div()
            .flex_grow(layout::FILL)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(size::EMPTY_GAP))
            .child(icon(Icon::Mark, size::EMPTY_MARK_ICON, theme::AMBER))
            .child(
                div()
                    .text_size(px(size::TEXT_EMPTY_TITLE))
                    .font_weight(FontWeight::BOLD)
                    .child("Rewind"),
            )
            .child(div().text_color(rgb(theme::SOFT)).child(status))
            .child(
                div()
                    .flex()
                    .gap(px(size::CONTROL_GAP))
                    .child(explore_button(cx))
                    .child(open_file)
                    .child(open_link),
            )
            .when(!self.recent_clusters.is_empty(), |d| {
                d.child(self.render_recent_clusters(cx))
            })
            .when(!self.recent.is_empty(), |d| d.child(self.render_recent(cx)));

        // The browser viewer lists the examples beside it; the desktop app
        // says how to open a run from the command line.
        #[cfg(target_family = "wasm")]
        let middle = middle.child(self.render_examples(cx));
        #[cfg(not(target_family = "wasm"))]
        let middle = middle.child(
            div()
                .font_family(self.fonts.mono.clone())
                .text_size(px(size::TEXT_SMALL))
                .text_color(rgb(theme::MUTED))
                .child("rewind-app <run-dir | run.rwd | URL | trace> [--compare <run>]    F1 starts the tour"),
        );

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(middle)
    }
}

#[cfg(not(target_family = "wasm"))]
impl Scrubber {
    /// The desktop app has no link to copy: no Copy link row.
    fn render_copy_link(
        &self,
        _inspect: &dyn Fn(&'static str, String, Availability) -> gpui::Stateful<Div>,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        None
    }
}

#[cfg(target_family = "wasm")]
impl Scrubber {
    /// The browser viewer's Copy link button, on a row of its own, made
    /// with `inspect` as the other Inspect buttons are. It can be pressed
    /// while there is a link to what is on screen: not for a run opened
    /// from a file.
    fn render_copy_link(
        &self,
        inspect: &dyn Fn(&'static str, String, Availability) -> gpui::Stateful<Div>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        use crate::ui::page::COPY_LINK_NOTE;

        let availability = match self.link_here(cx) {
            Some(_) => Availability::Enabled,
            None => Availability::Disabled,
        };
        Some(
            inspect("copy-link", "Copy link".into(), availability)
                .tooltip(tooltip(COPY_LINK_NOTE))
                .on_click(cx.listener(|this, _, _, cx| this.copy_link(cx))),
        )
    }

    /// What the browser viewer's start screen adds: where a file comes
    /// from, and the examples served beside the viewer, one row each with
    /// its title and the file it opens.
    fn render_examples(&self, cx: &mut Context<Self>) -> Div {
        use crate::ui::link::CORS_NOTE;
        use crate::ui::page::{EXAMPLES, NOT_UPLOADED};

        let mut rows = div().flex().flex_col();
        for (i, example) in EXAMPLES.iter().enumerate() {
            let file = match example.compare {
                Some(compare) => format!("{} compared with {}", example.url, compare),
                None => example.url.to_string(),
            };
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("example-{i}")))
                    .flex()
                    .flex_col()
                    .px(px(size::RECENT_ROW_PAD_X))
                    .py(px(size::RECENT_ROW_PAD_Y))
                    .rounded(px(size::RADIUS_CARD))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::RAISED_HOVER)))
                    .child(div().text_color(rgb(theme::SOFT)).child(example.title))
                    .child(
                        div()
                            .font_family(self.fonts.mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(file),
                    )
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.open_example(&EXAMPLES[i], cx)),
                    ),
            );
        }
        let note = div()
            .w(px(size::RECENT_WIDTH))
            .text_size(px(size::TEXT_SMALL))
            .text_color(rgb(theme::MUTED))
            .child(format!(
                "Open a .rwd file from rewind export, or drop one anywhere on the page. {NOT_UPLOADED} {CORS_NOTE}"
            ));
        let examples = card(theme::PANEL, theme::LINE)
            .w(px(size::RECENT_WIDTH))
            .child(card_title(theme::MUTED).child("Examples"))
            .child(rows);
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(size::EMPTY_GAP))
            .child(note)
            .child(examples)
    }
}

impl Scrubber {
    /// Recorded multi-node clusters under `$REWIND_HOME/clusters/`, newest
    /// first. When clusters are present, this card holds the shared filter
    /// input (so `recent_filter` is never mounted twice in one frame).
    fn render_recent_clusters(&self, cx: &mut Context<Self>) -> Div {
        let now = crate::clock::now();
        let query = self.recent_filter.read(cx).text().to_string();
        let shown: Vec<(usize, &crate::cluster::ClusterEntry)> = self
            .recent_clusters
            .iter()
            .enumerate()
            .filter(|(_, c)| c.matches(&query))
            .collect();
        let filter = div()
            .p(px(size::NOTICE_PAD / 2.0))
            .rounded(px(size::RADIUS_BUTTON))
            .bg(rgb(theme::BG))
            .border_1()
            .border_color(rgb(theme::LINE_2))
            .text_color(rgb(theme::TEXT))
            .child(self.recent_filter.clone());
        let count = match (shown.len(), self.recent_clusters.len()) {
            (n, all) if n == all => format!("{all} clusters"),
            (n, all) => format!("{n} of {all} clusters"),
        };
        let mut rows = div()
            .id("recent-cluster-rows")
            .flex()
            .flex_col()
            .max_h(px(size::RECENT_MAX_HEIGHT))
            .overflow_y_scroll();
        for (i, entry) in shown {
            let (headline, failed) = entry.headline();
            let tone = if failed {
                PillTone::Failed
            } else {
                PillTone::Passed
            };
            let when = now
                .duration_since(entry.modified)
                .map(crate::describe::ago)
                .unwrap_or_default();
            let detail = format!(
                "{} nodes \u{b7} {} \u{b7} {} faults \u{b7} {} tx",
                entry.node_count,
                crate::cluster::format_virtual_ns(entry.virtual_ns),
                entry.fault_count,
                thousands(entry.tx_frames),
            );
            let aria_cluster = format!("Open cluster {} ({headline})", entry.name);
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("recent-cluster-{i}")))
                    .role(Role::Button)
                    .aria_label(aria_cluster)
                    .flex()
                    .items_center()
                    .gap(px(size::CONTROL_GAP))
                    .px(px(size::RECENT_ROW_PAD_X))
                    .py(px(size::RECENT_ROW_PAD_Y))
                    .rounded(px(size::RADIUS_CARD))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::RAISED_HOVER)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(size::RECENT_ENDING_WIDTH))
                            .child(pill(headline, tone, &self.fonts)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(self.fonts.mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(short_id(&entry.id)),
                    )
                    .when(entry.has_display, |d| {
                        d.child(pill("GUI", PillTone::Compared, &self.fonts))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_grow(layout::FILL)
                            .min_w_0()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_color(rgb(theme::SOFT))
                                    .child(entry.name.clone()),
                            )
                            .child(
                                div()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_size(px(size::TEXT_SMALL))
                                    .text_color(rgb(theme::MUTED))
                                    .child(detail),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(when),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(entry) = this.recent_clusters.get(i) else {
                            return;
                        };
                        this.open(entry.dir.clone(), None, cx);
                    })),
            );
        }
        card(theme::PANEL, theme::LINE)
            .w(px(size::RECENT_WIDTH))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(card_title(theme::AMBER_PALE).child("Recent clusters"))
                    .child(
                        div()
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(count),
                    ),
            )
            .child(filter)
            .child(rows)
    }

    /// The families of runs, the one changed last first, one row each
    /// however many forks they hold: how many failed, or else the base
    /// run's ending, its id and title, how many runs and how they ended,
    /// and when one last changed. A row opens a failing run against a
    /// passing one, and the field above filters the rows.
    fn render_recent(&self, cx: &mut Context<Self>) -> Div {
        let now = crate::clock::now();
        let query = self.recent_filter.read(cx).text().to_string();
        // Each row keeps its family's index in the list, not a copy of
        // the family: a family holds every one of its runs, thousands for
        // a checked one, and the rows are built again every frame.
        let shown: Vec<(usize, &Family)> = self
            .recent
            .iter()
            .enumerate()
            .filter(|(_, f)| f.matches(&query))
            .collect();
        let filter = self.recent_clusters.is_empty().then(|| {
            div()
                .p(px(size::NOTICE_PAD / 2.0))
                .rounded(px(size::RADIUS_BUTTON))
                .bg(rgb(theme::BG))
                .border_1()
                .border_color(rgb(theme::LINE_2))
                .text_color(rgb(theme::TEXT))
                .child(self.recent_filter.clone())
        });
        let count = match (shown.len(), self.recent.len()) {
            (n, all) if n == all => format!("{all} builds"),
            (n, all) => format!("{n} of {all} builds"),
        };
        let mut rows = div()
            .id("recent-rows")
            .flex()
            .flex_col()
            .max_h(px(size::RECENT_MAX_HEIGHT))
            .overflow_y_scroll();
        for (i, family) in shown {
            let base = family.base();
            let (headline, failed) = family.headline();
            let headline_tone = if failed {
                PillTone::Failed
            } else {
                PillTone::Passed
            };
            let when = now
                .duration_since(family.modified())
                .map(crate::describe::ago)
                .unwrap_or_default();
            let summary = (family.runs.len() > 1).then(|| family.summary());
            let aria_run = format!("Open run {} ({headline})", base.title);
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("recent-{i}")))
                    .role(Role::Button)
                    .aria_label(aria_run)
                    .flex()
                    .items_center()
                    .gap(px(size::CONTROL_GAP))
                    .px(px(size::RECENT_ROW_PAD_X))
                    .py(px(size::RECENT_ROW_PAD_Y))
                    .rounded(px(size::RADIUS_CARD))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::RAISED_HOVER)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(size::RECENT_ENDING_WIDTH))
                            .child(pill(headline, headline_tone, &self.fonts)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(self.fonts.mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(short_id(&base.id)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_grow(layout::FILL)
                            .min_w_0()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_color(rgb(theme::SOFT))
                                    .child(base.title.clone()),
                            )
                            .when_some(summary, |d, summary| {
                                d.child(
                                    div()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_size(px(size::TEXT_SMALL))
                                        .text_color(rgb(theme::MUTED))
                                        .child(summary),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(when),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // The list may have been read again since the
                        // row was drawn.
                        let Some(family) = this.recent.get(i).cloned() else {
                            return;
                        };
                        this.open_family(&family, cx);
                    })),
            );
        }
        card(theme::PANEL, theme::LINE)
            .w(px(size::RECENT_WIDTH))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(card_title(theme::MUTED).child("Recent runs"))
                    .child(
                        div()
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child(count),
                    ),
            )
            .children(filter)
            .child(rows)
    }

    /// The Runs panel: the family of the run on screen as a tree, the run
    /// on screen marked. A row opens its run, compared with the run it
    /// was forked from, and a folding row shows or hides the runs from
    /// boot it stands for. The title offers to remove forks that repeat an
    /// older fork's trace.
    fn render_runs(&self, family: &Family, cx: &mut Context<Self>) -> Div {
        let rows = self.runs_rows();
        let count = rows.len();
        let shown_id = self
            .session()
            .run
            .id()
            .map(ToString::to_string)
            .unwrap_or_default();
        let compared_id = self
            .session()
            .other
            .as_ref()
            .and_then(|o| o.id())
            .map(ToString::to_string)
            .unwrap_or_default();
        let picked = self.runs.picked.clone();
        let identical = self.identical_forks();

        // What the rings in the graph mean, as the header's pills.
        let legend_dot = |color: u32, label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(px(size::LEGEND_GAP))
                .child(
                    div()
                        .size(px(size::GRAPH_RING))
                        .rounded_full()
                        .border_1()
                        .border_color(rgb(color)),
                )
                .child(label)
        };
        let legend = div()
            .flex()
            .gap(px(size::CONTROL_GAP))
            .child(legend_dot(theme::AMBER, "on screen"))
            .when(self.session().other.is_some(), |d| {
                d.child(legend_dot(theme::BLUE, "compared"))
            });
        let prune = (identical > 0).then(|| {
            let label = if self.runs.pruning {
                "deleting\u{2026}".to_string()
            } else {
                format!("delete {identical} identical")
            };
            div()
                .id("prune-identical")
                .cursor_pointer()
                .text_color(rgb(theme::AMBER))
                .hover(|s| s.text_color(rgb(theme::TEXT)))
                .child(label)
                .on_click(cx.listener(|this, _, _, cx| this.prune_identical(cx)))
                .into_any_element()
        });

        // Every row's graph is as wide as the deepest row's, so the dots
        // and the text after them line up.
        let columns = rows.iter().map(|r| r.depth + 1).max().unwrap_or(1);
        let fonts = self.fonts.clone();
        let selected = self.selected_range(Surface::Runs);
        let list = uniform_list(
            "runs",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let registry = this.selecting.registry.clone();
                range
                    .map(|i| {
                        let row = &rows[i];
                        let is_run = row.kind == RunsRowKind::Run;
                        let shown = is_run && row.run.id == shown_id;
                        let compared = is_run && row.run.id == compared_id;
                        let is_picked = is_run && picked.contains(&row.run.id);
                        let run = row.run.clone();

                        // For a row that folds runs, open or closed, the
                        // runs it stands for, and how they ended.
                        let hidden: Vec<&RunEntry> = this
                            .runs
                            .family
                            .iter()
                            .flat_map(|f| &f.runs)
                            .filter(|r| row.stands_for.contains(&r.id))
                            .collect();
                        let fold_ending = FoldEnding::of(&hidden);

                        // The id and how the run came to be, one line of
                        // text to select and copy, the id in its color.
                        let line = runs_line(row);
                        let id_len = if is_run {
                            short_id(&row.run.id).len()
                        } else {
                            0
                        };
                        let id_color = if shown { theme::AMBER } else { theme::SOFT };
                        let part = selected
                            .as_ref()
                            .and_then(|r| part_of_line(r, i, line.len()));
                        let text = selectable(Surface::Runs, i, line, part, &registry)
                            .with_highlights([(
                                0..id_len,
                                HighlightStyle {
                                    color: Some(rgb(id_color).into()),
                                    ..Default::default()
                                },
                            )]);
                        div()
                            .id(i)
                            .w_full()
                            .h(px(size::RUNS_ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .gap(px(size::CONTROL_GAP))
                            .pl(px(size::PANEL_PAD_X))
                            .pr(px(size::PANEL_PAD_X))
                            .cursor_pointer()
                            .when(shown, |d| d.bg(rgb(theme::ROW_NOW)))
                            .when(is_picked, |d| d.bg(rgb(theme::ROW_PICKED)))
                            .hover(|s| s.bg(rgb(theme::RAISED_HOVER)))
                            .child(graph_cell(row, columns, shown, compared))
                            .child({
                                // How the run ended, or for a row that folds
                                // runs how they ended; a run the engine is
                                // executing pulses.
                                let ending = match fold_ending {
                                    Some(FoldEnding::Like(run)) => {
                                        pill(run.ending.clone(), ending_tone(run), &fonts)
                                    }
                                    Some(mixed @ FoldEnding::Mixed { failed, .. }) => {
                                        let tone = if failed > 0 {
                                            PillTone::Failed
                                        } else {
                                            PillTone::Quiet
                                        };
                                        pill(mixed.words(), tone, &fonts)
                                    }
                                    None => {
                                        pill(row.run.ending.clone(), ending_tone(&row.run), &fonts)
                                    }
                                };
                                match row.run.progress {
                                    Progress::Running => {
                                        pulsing(("running", i), ending).into_any_element()
                                    }
                                    Progress::Ended | Progress::Interrupted => {
                                        ending.into_any_element()
                                    }
                                }
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(fonts.mono.clone())
                                    .text_size(px(size::TEXT_SMALL))
                                    .text_color(rgb(theme::MUTED))
                                    .child(text),
                            )
                            // Ctrl and Shift pick runs; a plain press goes on
                            // to start a text selection.
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                    if this.pick_run(i, e.modifiers, cx) {
                                        cx.stop_propagation();
                                    }
                                }),
                            )
                            // A click opens the run; a pick or a drag that
                            // selected text does not.
                            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                                let m = e.modifiers();
                                if m.shift || m.control || m.platform {
                                    return;
                                }
                                if this.selected_text().is_some_and(|t| !t.is_empty())
                                    && this
                                        .selecting
                                        .selection
                                        .is_some_and(|s| s.surface == Surface::Runs)
                                {
                                    return;
                                }
                                if !is_run {
                                    this.toggle_fold(&run.id, cx);
                                    return;
                                }
                                this.open_family_run(run.clone(), cx)
                            }))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.runs.scroll)
        .flex_grow(layout::FILL)
        .min_h_0()
        .py(px(size::LIST_PAD_Y));

        div()
            .relative()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .bg(rgb(theme::PANEL))
            .child(panel_title(
                &format!("Runs of this build \u{b7} {}", family.runs.len()),
                Some(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(size::CONTROL_GAP))
                        .child(legend)
                        .children(prune)
                        .into_any_element(),
                ),
            ))
            .child(selects(
                div()
                    .flex()
                    .flex_col()
                    .flex_grow(layout::FILL)
                    .min_h_0()
                    .child(list),
                Surface::Runs,
                cx,
            ))
    }

    /// The Runs panel's lines as the selection sees them.
    pub(super) fn runs_lines(&self) -> Vec<Mapped> {
        self.runs_rows()
            .iter()
            .map(|r| Mapped::plain(runs_line(r)))
            .collect()
    }
}

/// What the header's two run pills are, for their hover notes.
const SHOWN_NOTE: &str = "The run on screen. Clicking a run in the Runs panel puts it here.";
const COMPARED_NOTE: &str = "The run it is compared with, here the run it was forked from: the blue mark and the divergence card are where the two first differ. Right-click a run in the Runs panel to compare against it instead; it stays the comparison as you open other runs.";
const COMPARED_PINNED_NOTE: &str = "The run you chose to compare against, which stays the comparison as you open other runs. Right-click in the Runs panel and choose Compare each run with its parent to go back.";

/// What the inspect buttons do, for their hover notes.
/// How far, in pixels, the At this step column may be from its end and
/// still count as scrolled to it.
const SCROLL_SLACK: f32 = 1.0;
/// The angle of a gradient running from the top down, in degrees.
const FADE_DOWNWARD: f32 = 180.0;
const SOURCE_NOTE: &str = "The line of the program's own code the thread at the playhead was on, past the C library and other libraries, with the frames that called it. Rewind finds it in gdb on a throwaway copy of the VM at this step, and again when the playhead rests elsewhere. Key: s.";
const GDB_NOTE: &str = "gdb on a throwaway copy of the VM at this step, with the symbols and sources of the kernel and the process. It starts in the thread and frame the source panel shows, or else in the thread that ran at this step. Breakpoints and watchpoints in user space stop only in that process. Breakpoints, step and continue run the copy forward; the recording does not change.";
const SHELL_NOTE: &str = "A shell inside a throwaway copy of the VM at this step, in the process's directory with its environment, while everything else in the VM stays where it was. Nothing done in it changes the recording.";
const FILE_STEP_NOTE: &str = "The step this file was last written, removed or renamed at. Click to go there; click the path to see the file at the playhead.";
const LOG_STEP_NOTE: &str = "The step this line was written at. Click to go there.";
const PROCESS_STEP_NOTE: &str = "The step this process or thread started at. Click to go there.";
const BACK_NOTE: &str = "Back to where the playhead was before its last jump: to the failure, the divergence, a phase, an end, a clicked line or a step typed in. Key: Alt+Left, or the mouse's back button.";
const PREVIOUS_NOTE: &str = "Previous stop, of the ones the chooser beside it picks. Key: Left.";
const NEXT_NOTE: &str = "Next stop, of the ones the chooser beside it picks. Key: Right.";
const DIVERGENCE_NOTE: &str = "Jump to divergence: the first event where this run does something different from the run it is compared with. Key: D.";
const FAILURE_NOTE: &str = "Jump to failure. Key: F.";
const FORK_NOTE: &str = "Fork from here: runs this run again from the playhead under another thread schedule, so Rewind switches and pauses threads at other steps. The menu beside it turns it into a check of many schedules.";
const FORWARD_NOTE: &str =
    "Forward again, after Back. Key: Alt+Right, or the mouse's forward button.";
const EXPORT_NOTE: &str = "Writes this run to one .rwd file, with the keyframes and inputs another machine needs to open, replay and fork it.";
const TIME_NOTE: &str = "Where the run's time went: its longest chain of work, which no number of CPUs makes shorter, and what would make the job finish sooner, as rewind time says it. Key: w.";
const THREADS_NOTE: &str = "A lane per thread over a window of steps, a bar where the thread held the CPU, beside the compared run's. The lanes are read from the context switches each run recorded. Key: t.";

/// The amber button's note when it checks from here.
fn check_note(schedules: u64, seeds: u64) -> String {
    if seeds > 1 {
        return format!(
            "Forks this run at the playhead many times and counts how many forks end differently from this run. With the program's own random seed, it tries {schedules} other thread schedules. It also gives the program {} new random seeds at this step, and runs each with its threads left alone and under {schedules} schedules. The forks stay among this run's forks. The menu beside it turns it back to Fork from here.",
            seeds - 1
        );
    }
    format!(
        "Forks this run at the playhead {schedules} times, each under another thread schedule, and counts how many forks end differently from this run. The forks stay among this run's forks. The menu beside it turns it back to Fork from here."
    )
}

/// The amber button's label for `action`: "from here" in the full toolbar
/// only.
fn here_label(action: HereAction, fit: ToolbarFit) -> String {
    let (fork, check) = match fit {
        ToolbarFit::Full => ("Fork from here", "Check from here"),
        ToolbarFit::Compact => ("Fork", "Check"),
    };
    match action {
        HereAction::Fork => fork.to_string(),
        HereAction::Check {
            schedules,
            seeds: 1,
        } => format!("{check} \u{b7} {schedules}"),
        HereAction::Check { schedules, seeds } => {
            format!("{check} \u{b7} {seeds}\u{d7}{schedules}")
        }
    }
}

/// How wide `text` is in `family` at `weight` and `text_size`, shaped as
/// the window draws it.
fn text_width(
    window: &Window,
    text: String,
    family: &SharedString,
    weight: FontWeight,
    text_size: f32,
) -> Pixels {
    if text.is_empty() {
        return px(0.0);
    }
    let run = TextRun {
        len: text.len(),
        font: Font {
            weight,
            ..font(family.clone())
        },
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(SharedString::from(text), px(text_size), &[run], None)
        .width()
}

/// The fork button's note while forks made from this window run.
fn forking_note(forking: usize) -> String {
    let runs = if forking == 1 {
        "1 fork made here is running".to_string()
    } else {
        format!("{forking} forks made here are running")
    };
    format!(
        "{runs}. A fork takes about as long as the run did, and the Runs panel lists it as running until it finishes. A click forks again with the next schedule."
    )
}

/// A Runs panel row's text: the run's id and how it came to be, or what
/// a folding row stands for.
fn runs_line(row: &Row) -> String {
    match row.kind {
        RunsRowKind::Run => format!("{}  {}", short_id(&row.run.id), row.detail()),
        RunsRowKind::Folded { .. } | RunsRowKind::Unfolded { .. } => row.detail(),
    }
}

/// One row of the family graph, drawn as ISL and Jujutsu draw a history:
/// the lines passing through, the parent's line with a curve off it to
/// this run's dot, this run's own line down to its forks, and the dot,
/// colored by how the run ended and ringed when it is the run on screen.
fn graph_cell(row: &Row, columns: usize, shown: bool, compared: bool) -> impl IntoElement {
    let graph = row.graph.clone();
    let depth = row.depth;
    let chevron = match row.kind {
        RunsRowKind::Run => None,
        RunsRowKind::Folded { .. } => Some(Chevron::Closed),
        RunsRowKind::Unfolded { .. } => Some(Chevron::Open),
    };
    let dot_color = if row.run.failed {
        theme::RED
    } else if row.run.passed {
        theme::GREEN_SOFT
    } else {
        theme::MUTED
    };
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let lane = px(size::GRAPH_LANE);
            let x = |column: usize| bounds.left() + lane * column as f32 + lane / 2.0;
            let (top, bottom) = (bounds.top(), bounds.bottom());
            let mid = top + (bottom - top) / 2.0;
            let curve = px(size::GRAPH_CURVE);
            let dot = px(size::GRAPH_DOT);
            let line_color = rgb(theme::GRAPH_LINE);
            let mut stroke =
                |points: &[Point<Pixels>], bend: Option<(Point<Pixels>, Point<Pixels>)>| {
                    let mut path = PathBuilder::stroke(px(size::GRAPH_STROKE));
                    path.move_to(points[0]);
                    if let Some((to, ctrl)) = bend {
                        path.curve_to(to, ctrl);
                    }
                    for p in &points[1..] {
                        path.line_to(*p);
                    }
                    if let Ok(path) = path.build() {
                        window.paint_path(path, line_color);
                    }
                };

            // Lines of ancestors with forks still to come pass through.
            for (column, through) in graph.through.iter().enumerate() {
                if *through {
                    stroke(&[point(x(column), top), point(x(column), bottom)], None);
                }
            }

            // The parent's line comes down and curves off to this dot, and
            // goes on unless this is its last fork.
            if depth > 0 {
                let parent = x(depth - 1);
                let end = if graph.last { mid - curve } else { bottom };
                stroke(&[point(parent, top), point(parent, end)], None);
                stroke(
                    &[point(parent, mid - curve), point(x(depth) - dot, mid)],
                    Some((point(parent + curve, mid), point(parent, mid))),
                );
            }

            // This run's line, down to its forks.
            if graph.has_forks {
                stroke(&[point(x(depth), mid), point(x(depth), bottom)], None);
            }

            // The dot, and a ring around the run on screen.
            let center = point(x(depth), mid);
            let circle = |radius: Pixels| {
                Bounds::new(
                    point(center.x - radius, center.y - radius),
                    gpui::size(radius * 2.0, radius * 2.0),
                )
            };
            // A folding row has a chevron in place of a dot, as a file tree
            // draws a folder: pointing right while its runs are hidden and
            // down while they show, in the color of how its run ended.
            match chevron {
                None => {
                    window.paint_quad(fill(circle(dot), rgb(dot_color)).corner_radii(dot));
                }
                Some(chevron) => {
                    let h = px(size::GRAPH_CHEVRON);
                    let (c, a, b) = (center, h * 0.6, h * 0.8);
                    let corners = match chevron {
                        Chevron::Closed => [
                            point(c.x - a, c.y - h),
                            point(c.x - a, c.y + h),
                            point(c.x + b, c.y),
                        ],
                        Chevron::Open => [
                            point(c.x - h, c.y - a),
                            point(c.x + h, c.y - a),
                            point(c.x, c.y + b),
                        ],
                    };
                    let mut path = PathBuilder::fill();
                    path.move_to(corners[0]);
                    path.line_to(corners[1]);
                    path.line_to(corners[2]);
                    path.close();
                    if let Ok(path) = path.build() {
                        window.paint_path(path, rgb(dot_color));
                    }
                }
            }
            // The run on screen is ringed in amber, the run it is compared
            // with in blue, as their pills in the header are colored.
            let ring_color = match (shown, compared) {
                (true, _) => Some(theme::AMBER),
                (false, true) => Some(theme::BLUE),
                _ => None,
            };
            if let Some(color) = ring_color {
                let ring = px(size::GRAPH_RING);
                window.paint_quad(
                    fill(circle(ring), gpui::transparent_black())
                        .corner_radii(ring)
                        .border_widths(px(size::GRAPH_STROKE))
                        .border_color(rgb(color)),
                );
            }
        },
    )
    .flex_none()
    .w(px(size::GRAPH_LANE * columns as f32))
    .h_full()
}

/// Which way a folding row's chevron points.
#[derive(Clone, Copy)]
enum Chevron {
    /// Right: the runs are hidden.
    Closed,
    /// Down: the runs show below.
    Open,
}

/// The pill tone for how a run ended, or that it is running.
fn ending_tone(run: &RunEntry) -> PillTone {
    if run.progress == Progress::Running {
        PillTone::Running
    } else if run.failed {
        PillTone::Failed
    } else if run.passed {
        PillTone::Passed
    } else {
        PillTone::Quiet
    }
}

/// A rounded card with a border.
pub(super) fn card(bg: u32, border: u32) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(size::CARD_GAP))
        .p(px(size::CARD_PAD))
        .rounded(px(size::RADIUS_CARD))
        .bg(rgb(bg))
        .border_1()
        .border_color(rgb(border))
}

/// A card's title line; the caller adds its text.
pub(super) fn card_title(color: u32) -> Div {
    div()
        .text_size(px(size::TEXT_CARD_TITLE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(color))
}

/// A highlight that only colors text.
pub(super) fn color_only(color: u32) -> HighlightStyle {
    HighlightStyle {
        color: Some(rgb(color).into()),
        ..Default::default()
    }
}

/// A click handler that jumps the playhead to `step`, unless the click
/// was a double click or ended a drag that selected text. The click stops
/// here, so a row the target sits in does not take it too.
pub(super) fn seek_on_click(
    step: u64,
    cx: &mut Context<Scrubber>,
) -> impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static {
    cx.listener(move |this, e: &ClickEvent, _, cx| {
        cx.stop_propagation();
        if this.plain_click(e) {
            this.jump_to(step, cx);
        }
    })
}

/// Muted text standing in for an empty list.
fn placeholder(text: &'static str) -> Div {
    div()
        .px(px(size::PANEL_PAD_X))
        .py(px(size::LIST_PAD_Y))
        .text_color(rgb(theme::MUTED))
        .child(text)
}

/// The file an event wrote, deleted or renamed onto, if it names one.
fn file_named_by(event: &rewind_trace::Event) -> Option<String> {
    match &event.kind {
        rewind_trace::EventKind::Open { path, .. } | rewind_trace::EventKind::Unlink { path } => {
            Some(path.clone())
        }
        rewind_trace::EventKind::Rename { to, .. } => Some(to.clone()),
        _ => None,
    }
}

/// The text of the cards, notices and lists, built once for both drawing
/// and copying so the two always agree.
impl Scrubber {
    /// The process tree rows alive at the playhead, without the step
    /// column, which a copy leaves out as it does the files list's.
    pub(super) fn process_lines(&self) -> Vec<Mapped> {
        let Some(session) = &self.session else {
            return Vec::new();
        };
        session
            .run
            .timeline
            .alive_rows(self.step)
            .map(|row| process_row(row.tid, row.label_at(self.step)))
            .collect()
    }

    /// The files written up to the playhead, newest first.
    pub(super) fn file_lines(&self) -> Vec<Mapped> {
        let Some(session) = &self.session else {
            return Vec::new();
        };
        let t = &session.run.timeline;
        let count = t.file_count_at(self.step);
        (0..count)
            .map(|i| mapped(&t.files[count - 1 - i].path))
            .collect()
    }

    /// The step card: a stop or exact switch, otherwise the last event.
    pub(super) fn event_card_lines(&self) -> Vec<Mapped> {
        const NOTHING_YET: &str = "Nothing has happened yet at this step.";
        let Some(session) = &self.session else {
            return Vec::new();
        };
        let t = &session.run.timeline;

        // Where the machine stopped before the job exited, how it stopped.
        if let Some(stop) = session.run.stopped_at(self.step) {
            let meta = format!("machine stopped \u{b7} step {}", thousands(t.total));
            return vec![Mapped::plain(meta), mapped(&stop.to_string())];
        }

        // A switch has no event; show the task taking the CPU at this step.
        if let Some(switch) = t.switch_at(self.step).filter(|s| s.step == self.step) {
            let meta = format!("context switch \u{b7} step {}", thousands(switch.step));
            return vec![
                Mapped::plain(meta),
                mapped(&describe::describe_switch(switch)),
            ];
        }

        let Some(event) = t.event_index_at(self.step).and_then(|i| t.event(i)) else {
            return vec![Mapped::plain(NOTHING_YET)];
        };
        let mut meta = format!(
            "last event \u{b7} step {} \u{b7} pid {}",
            thousands(event.step),
            event.pid
        );
        if event.tid != event.pid {
            meta.push_str(&format!(" \u{b7} tid {}", event.tid));
        }
        if let Some(name) = t.name_at(event.pid, event.step) {
            meta.push_str(&format!(
                " \u{b7} {}",
                describe::clip(&name, MAX_NAME_CHARS)
            ));
        }
        vec![Mapped::plain(meta), mapped(&describe::describe(event).text)]
    }

    /// Where the run parts from the one it is compared with, once the
    /// playhead is past it, or that the two never part.
    fn shown_agreement(&self) -> Option<(String, Vec<String>)> {
        match self.session.as_ref()?.agreement()? {
            Agreement::Parted {
                step: at,
                title,
                lines,
            } if self.step >= at => Some((title, lines)),
            Agreement::Same { title, lines } => Some((title, lines)),
            Agreement::Parted { .. } => None,
        }
    }

    /// The divergence card: its title, then its lines.
    pub(super) fn divergence_lines(&self) -> Vec<Mapped> {
        let Some((title, lines)) = self.shown_agreement() else {
            return Vec::new();
        };
        std::iter::once(Mapped::plain(title))
            .chain(lines.iter().map(|l| mapped(l)))
            .collect()
    }

    /// The fork card for the latest fork made from the playhead.
    pub(super) fn fork_card_lines(&self) -> Vec<Mapped> {
        let Some(fork) = self.shown.forks.last() else {
            return Vec::new();
        };
        let step = thousands(fork.step);
        let schedule = fork.schedule;
        let (title, body) = match &fork.state {
            ForkState::Pending => (
                format!("Forking at step {step} with schedule {schedule}"),
                "Rewind is running the fork. It takes about as long as the original run did."
                    .to_string(),
            ),
            ForkState::Created(forked) => (
                format!(
                    "Forked at step {step} with schedule {schedule} \u{2192} run {}",
                    short_id(&forked.id)
                ),
                forked.summary.clone(),
            ),
            ForkState::Failed(error) => (
                format!("Fork at step {step} with schedule {schedule} failed"),
                error.clone(),
            ),
        };
        vec![Mapped::plain(title), mapped(&body)]
    }
}

/// What the header says while the run at `path` is read: its file name,
/// cut to fit.
fn opening_label(path: &Path) -> String {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    format!("opening {}\u{2026}", describe::clip(&name, MAX_NAME_CHARS))
}

#[cfg(test)]
mod tests {
    // What the header says, with no window.
    use super::*;

    #[test]
    fn the_header_names_the_run_being_opened() {
        // A run's directory is named by its last part, a long name cut to
        // the header's width, and a path with no name as a whole.
        assert_eq!(
            opening_label(Path::new(
                "/home/u/.local/share/rewind/runs/8fd5378ddf70075e"
            )),
            "opening 8fd5378ddf70075e\u{2026}"
        );
        let long = format!("/tmp/{}.rwd", "x".repeat(80));
        assert!(opening_label(Path::new(&long)).chars().count() < 60);
        assert_eq!(opening_label(Path::new("/")), "opening /\u{2026}");
    }
}
