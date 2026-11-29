//! The tabs over the right column: "At this step", the Runs panel, the
//! bookmarks, the file viewer, the source panel, the threads and where the
//! run's time went. Each shows in the column's whole
//! height when chosen, so none takes another's place or squeezes a fourth
//! column into the window. The file, the source and the runs close back to
//! "At this step", by their x or Escape, and the runs pill opens the runs
//! again.
//!
//! Only the chosen tab follows the playhead: a file or source tab behind
//! another asks the engine again once it is chosen, rather than forking
//! the run at every step the playhead rests on while nobody looks.

use gpui::{Context, Div, MouseButton, Role, SharedString, div, prelude::*, px, rgb};

use crate::address::Tab;
use crate::describe::clip;
use crate::theme::{self, size};
use crate::ui::icons::Icon;
use crate::ui::scrubber::Scrubber;
use crate::ui::widgets::icon;

/// How many characters of a file's name its tab shows.
const MAX_FILE_CHARS: usize = 24;

/// The tab bar's height.
const TAB_HEIGHT: f32 = 32.0;

/// The room around a tab's close icon that takes a click.
const CLOSE_PAD: f32 = 4.0;

/// What the right column shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RightTab {
    AtStep,
    /// Multi-node cluster overview: synced swimlanes + L2 network/fault stream.
    Cluster,
    /// Guest framebuffer (`/dev/fb0`) & paravirtual HID timeline for display nodes.
    Screen,
    /// The two runs' events side by side, while a run is compared.
    Compare,
    Runs,
    Bookmarks,
    File,
    /// One file in both runs, while a run is compared.
    FileDiff,
    Source,
    /// A lane per thread over a window of steps.
    Threads,
    /// The run's longest chain of work, and what would make it sooner.
    Time,
}

#[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
impl RightTab {
    /// The tab as a link to the browser viewer names it, for the tabs a
    /// link can name: those the viewer opens from the recording alone.
    pub fn linked(self) -> Option<Tab> {
        match self {
            RightTab::Compare => Some(Tab::Compare),
            RightTab::Bookmarks => Some(Tab::Bookmarks),
            RightTab::Threads => Some(Tab::Threads),
            RightTab::Time => Some(Tab::Time),
            RightTab::AtStep
            | RightTab::Cluster
            | RightTab::Screen
            | RightTab::Runs
            | RightTab::File
            | RightTab::FileDiff
            | RightTab::Source => None,
        }
    }

    /// The tab a link names.
    pub fn from_link(tab: Tab) -> RightTab {
        match tab {
            Tab::Compare => RightTab::Compare,
            Tab::Bookmarks => RightTab::Bookmarks,
            Tab::Threads => RightTab::Threads,
            Tab::Time => RightTab::Time,
        }
    }
}

impl Scrubber {
    /// Shows `tab`, and brings a file, source or threads tab up to the
    /// playhead.
    pub(super) fn select_tab(&mut self, tab: RightTab, cx: &mut Context<Self>) {
        self.right_tab = tab;
        match tab {
            RightTab::Runs => self.runs_tab = true,
            RightTab::Bookmarks => self.bookmarks_tab = true,
            _ => {}
        }
        match tab {
            RightTab::File => self.playhead_moved(cx),
            RightTab::FileDiff => self.file_diff_playhead_moved(cx),
            RightTab::Source => self.source_playhead_moved(cx),
            RightTab::Threads => self.lanes_playhead_moved(cx),
            RightTab::Time => self.ensure_time(cx),
            RightTab::Screen => self.screen_playhead_moved(cx),
            RightTab::AtStep
            | RightTab::Cluster
            | RightTab::Compare
            | RightTab::Runs
            | RightTab::Bookmarks => {}
        }
        cx.notify();
    }

    /// Closes `tab`: the file viewer, the source panel or the Runs panel,
    /// which the runs pill opens again. "At this step" stays.
    pub(super) fn close_tab(&mut self, tab: RightTab, cx: &mut Context<Self>) {
        match tab {
            RightTab::File => self.close_viewer(cx),
            RightTab::FileDiff => self.close_file_diff(cx),
            RightTab::Source => self.close_source(cx),
            RightTab::Threads => self.close_lanes(cx),
            RightTab::Time => self.close_time(cx),
            RightTab::Runs => {
                self.runs_tab = false;
                if self.right_tab == RightTab::Runs {
                    self.right_tab = RightTab::AtStep;
                }
                cx.notify();
            }
            RightTab::Bookmarks => {
                self.bookmarks_tab = false;
                if self.right_tab == RightTab::Bookmarks {
                    self.right_tab = RightTab::AtStep;
                }
                cx.notify();
            }
            RightTab::AtStep | RightTab::Cluster | RightTab::Screen | RightTab::Compare => {}
        }
    }

    /// The tabs there are: "At this step" always, and the cluster, screen,
    /// compare, runs, file and source while they are open.
    fn tabs(&self) -> Vec<RightTab> {
        let mut tabs = vec![RightTab::AtStep];
        if let Some(cluster) = self.session.as_ref().and_then(|s| s.cluster.as_ref()) {
            tabs.push(RightTab::Cluster);
            if cluster.has_display() {
                tabs.push(RightTab::Screen);
            }
        }
        if self.session.as_ref().is_some_and(|s| s.other.is_some()) {
            tabs.push(RightTab::Compare);
        }
        if self.runs_tab && self.runs.family.is_some() {
            tabs.push(RightTab::Runs);
        }
        if self.bookmarks_tab {
            tabs.push(RightTab::Bookmarks);
        }
        if self.shown.viewer.is_some() {
            tabs.push(RightTab::File);
        }
        if self.shown.file_diff.is_some() {
            tabs.push(RightTab::FileDiff);
        }
        if self.shown.source.is_some() {
            tabs.push(RightTab::Source);
        }
        if self.lanes.is_some() {
            tabs.push(RightTab::Threads);
        }
        if self.time.is_some() {
            tabs.push(RightTab::Time);
        }
        tabs
    }

    fn tab_label(&self, tab: RightTab) -> String {
        match tab {
            RightTab::AtStep => "At this step".to_string(),
            RightTab::Cluster => match self.session.as_ref().and_then(|s| s.cluster.as_ref()) {
                Some(c) => format!("Cluster \u{b7} {}", c.nodes.len()),
                None => "Cluster".to_string(),
            },
            RightTab::Screen => "Screen".to_string(),
            RightTab::Compare => "Compare".to_string(),
            RightTab::Runs => match &self.runs.family {
                Some(family) => format!("Runs \u{b7} {}", family.runs.len()),
                None => "Runs".to_string(),
            },
            RightTab::File => {
                // The path's last name, or the whole path when it has
                // none, as the root has.
                let name = self.shown.viewer.as_ref().map_or("", |viewer| {
                    let last = viewer.path.trim_end_matches('/').rsplit('/').next();
                    last.filter(|name| !name.is_empty()).unwrap_or(&viewer.path)
                });
                format!("File \u{b7} {}", clip(name, MAX_FILE_CHARS))
            }
            RightTab::FileDiff => self
                .shown
                .file_diff
                .as_ref()
                .map(|panel| panel.label())
                .unwrap_or_default(),
            RightTab::Source => "Source".to_string(),
            RightTab::Threads => "Threads".to_string(),
            RightTab::Time => "Time".to_string(),
            RightTab::Bookmarks => format!("Bookmarks \u{b7} {}", self.shown.bookmarks.len()),
        }
    }

    /// The tab bar.
    pub(super) fn render_tabs(&self, cx: &mut Context<Self>) -> Div {
        let mut bar = div()
            .flex()
            .flex_none()
            .items_end()
            .h(px(TAB_HEIGHT))
            .px(px(size::PANEL_PAD_X / 2.0))
            .gap(px(size::CARD_GAP / 2.0))
            .bg(rgb(theme::PANEL))
            .border_b_1()
            .border_color(rgb(theme::LINE_SOFT))
            .text_size(px(size::TEXT_SMALL));
        for tab in self.tabs() {
            let chosen = tab == self.right_tab;
            let closable = !matches!(
                tab,
                RightTab::AtStep | RightTab::Cluster | RightTab::Screen | RightTab::Compare
            );
            let name = format!("{tab:?}");
            let label = self.tab_label(tab);
            let mut item = div()
                .id(SharedString::from(format!("tab-{name}")))
                .role(Role::Tab)
                .aria_label(label.clone())
                .aria_selected(chosen)
                .flex()
                .items_center()
                .gap(px(size::CARD_GAP / 2.0))
                .h(px(TAB_HEIGHT - 4.0))
                .px(px(size::CARD_GAP))
                .cursor_pointer()
                .border_b_2()
                .border_color(rgb(if chosen { theme::AMBER } else { theme::PANEL }))
                .text_color(rgb(if chosen { theme::TEXT } else { theme::MUTED }))
                .hover(|s| s.text_color(rgb(theme::TEXT)))
                .on_click(cx.listener(move |this, _, _, cx| this.select_tab(tab, cx)))
                .child(label.clone());
            if closable {
                item = item.child(
                    div()
                        .id(SharedString::from(format!("tab-close-{name}")))
                        .role(Role::Button)
                        .aria_label(format!("Close {label} tab"))
                        .p(px(CLOSE_PAD))
                        .rounded(px(size::RADIUS_MENU_ITEM))
                        .hover(|s| s.bg(rgb(theme::RAISED_HOVER)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_tab(tab, cx)
                        }))
                        .child(icon(Icon::Close, size::ICON_CLOSE, theme::MUTED)),
                );
            }
            bar = bar.child(item);
        }
        bar
    }
}

#[cfg(test)]
mod tests {
    // The tabs as a link to the browser viewer names them.
    use super::*;

    #[test]
    fn a_link_names_the_tabs_the_viewer_opens_from_the_recording() {
        // The compare, bookmarks, threads and time tabs go into a link and
        // come back as themselves. The file, source and runs tabs need the
        // machine, and "At this step" is what a link without a tab shows,
        // so none of them is named.
        for tab in [
            RightTab::Compare,
            RightTab::Bookmarks,
            RightTab::Threads,
            RightTab::Time,
        ] {
            let named = tab.linked().expect("named in a link");
            assert_eq!(RightTab::from_link(named), tab);
        }
        for tab in [
            RightTab::AtStep,
            RightTab::Runs,
            RightTab::File,
            RightTab::FileDiff,
            RightTab::Source,
        ] {
            assert_eq!(tab.linked(), None, "{tab:?}");
        }
    }
}
