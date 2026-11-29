//! The header's API pill and modal showing the local gRPC Unix domain socket
//! endpoint, one-click CLI installation into PATH (like VS Code's "Install
//! 'code' command in PATH"), and the bundled gRPC protobuf schema path.

use std::path::{Path, PathBuf};

use gpui::{
    AccessibleAction, ClipboardItem, Context, Div, FocusHandle, FontWeight, MouseButton, Role,
    ScrollHandle, SharedString, Window, div, prelude::*, px, rgb, rgba,
};

use crate::api_daemon::{ApiStatus, SOCKET_ENV};
use crate::cli_install::{self, InstallPreset, InstallState, PathStatus};
use crate::theme::{self, size};
use crate::ui::scrubber::{NoticeTone, Scrubber};
use crate::ui::widgets::{Availability, ButtonStyle, PillTone, button, pill, tooltip};
use crate::ui::{API_CONTEXT, ApiActivate, ApiFocusNext, ApiFocusPrev, CloseDialog};

const DIALOG_WIDTH: f32 = 660.0;
const DIALOG_PAD: f32 = 24.0;
const BACKDROP_A: u32 = 0x0b0d_11cc;

/// Focus handles and scroll handle for keyboard navigation (`Tab` /
/// `Shift+Tab` / `Enter` / `Space` / `Escape`) inside the API & CLI modal.
pub(super) struct ApiDialogFocus {
    pub scroll: ScrollHandle,
    pub backdrop: FocusHandle,
    pub preset_sys: FocusHandle,
    pub preset_user: FocusHandle,
    pub choose_dir: FocusHandle,
    pub uninstall: FocusHandle,
    pub install: FocusHandle,
    pub copy_path_hint: FocusHandle,
    pub copy_socket: FocusHandle,
    pub copy_proto: FocusHandle,
    pub done: FocusHandle,
}

impl ApiDialogFocus {
    pub(super) fn new<V>(cx: &mut Context<V>) -> Self {
        Self {
            scroll: ScrollHandle::new(),
            backdrop: cx.focus_handle(),
            preset_sys: cx.focus_handle().tab_stop(true).tab_index(1),
            preset_user: cx.focus_handle().tab_stop(true).tab_index(2),
            choose_dir: cx.focus_handle().tab_stop(true).tab_index(3),
            uninstall: cx.focus_handle().tab_stop(true).tab_index(4),
            install: cx.focus_handle().tab_stop(true).tab_index(5),
            copy_path_hint: cx.focus_handle().tab_stop(true).tab_index(6),
            copy_socket: cx.focus_handle().tab_stop(true).tab_index(7),
            copy_proto: cx.focus_handle().tab_stop(true).tab_index(8),
            done: cx.focus_handle().tab_stop(true).tab_index(9),
        }
    }
}

/// Builds a GPUI `on_a11y_action(AccessibleAction::Click, ...)` callback that
/// updates `Scrubber` directly without synthesizing mouse events.
fn a11y_click(
    cx: &Context<Scrubber>,
    mut f: impl FnMut(&mut Scrubber, &mut Window, &mut Context<Scrubber>) + 'static,
) -> impl FnMut(Option<&gpui::accesskit::ActionData>, &mut Window, &mut gpui::App) + 'static {
    let entity = cx.entity().downgrade();
    move |_, window, cx| {
        let _ = entity.update(cx, |this, cx| f(this, window, cx));
    }
}

impl Scrubber {
    pub(super) fn open_api_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Only open when a desktop API daemon exists (avoids stranding focus on wasm).
        if self.api_daemon.is_none() {
            return;
        }
        self.api_dialog_open = true;
        self.api_dialog_focus.scroll.scroll_to_item(0);
        window.focus(&self.api_dialog_focus.preset_sys, cx);
        cx.notify();
    }

    fn reveal_focused_api_control(&self, window: &Window) {
        let f = &self.api_dialog_focus;
        if f.preset_sys.is_focused(window) || f.preset_user.is_focused(window) {
            f.scroll.scroll_to_item(0);
            return;
        }
        if f.choose_dir.is_focused(window)
            || f.uninstall.is_focused(window)
            || f.install.is_focused(window)
            || f.copy_path_hint.is_focused(window)
        {
            f.scroll.scroll_to_item(1);
            return;
        }
        if f.copy_socket.is_focused(window) {
            f.scroll.scroll_to_item(2);
            return;
        }
        let Some(daemon) = &self.api_daemon else {
            return;
        };
        if daemon.snapshot().bundle.proto_file.is_some() && f.copy_proto.is_focused(window) {
            f.scroll.scroll_to_item(3);
        }
    }

    pub(super) fn close_api_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.api_dialog_open = false;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn choose_cli_install_dir(&mut self, cx: &mut Context<Self>) {
        #[cfg(not(target_family = "wasm"))]
        {
            let options = gpui::PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some(SharedString::from("Choose CLI install folder")),
            };
            let answer = cx.prompt_for_paths(options);
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(Some(paths))) = answer.await
                    && let Some(dir) = paths.into_iter().next()
                {
                    let _ = this.update(cx, |this, cx| {
                        this.cli_install_dir = dir;
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        #[cfg(target_family = "wasm")]
        let _ = cx;
    }

    fn run_install_cli(
        &mut self,
        bundled_cli: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cli_installing {
            return;
        }
        // Keep focus on a persistent modal control while action buttons disable.
        window.focus(&self.api_dialog_focus.preset_sys, cx);
        self.cli_installing = true;
        let dir = self.cli_install_dir.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { cli_install::install_cli(&dir, &bundled_cli) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.cli_installing = false;
                match result {
                    Ok(out) => {
                        let detail = match out.path_status {
                            PathStatus::OnPath => {
                                format!("Linked {} (already on PATH)", out.link_path.display())
                            }
                            PathStatus::AddSnippet(snippet) => format!(
                                "Linked {} — add to your shell profile: {snippet}",
                                out.link_path.display()
                            ),
                            PathStatus::Unrepresentable(reason) => {
                                format!("Linked {}, but {reason}", out.link_path.display())
                            }
                        };
                        this.notify_user(
                            NoticeTone::Info,
                            "Installed 'rewind' CLI",
                            detail,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.notify_user(
                            NoticeTone::Error,
                            "Could not install 'rewind' CLI",
                            err,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_uninstall_cli(
        &mut self,
        bundled_cli: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cli_installing {
            return;
        }
        // Transfer focus to a persistent modal control before Uninstall detaches.
        window.focus(&self.api_dialog_focus.preset_sys, cx);
        self.cli_installing = true;
        let dir = self.cli_install_dir.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { cli_install::uninstall_cli(&dir, &bundled_cli) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.cli_installing = false;
                match result {
                    Ok(out) => {
                        let body = match out.removed_link {
                            Some(link) => format!("Removed {}", link.display()),
                            None => "Nothing to remove.".to_string(),
                        };
                        this.notify_user(
                            NoticeTone::Info,
                            "Uninstalled 'rewind' CLI",
                            body,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.notify_user(
                            NoticeTone::Error,
                            "Could not uninstall 'rewind' CLI",
                            err,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Header pill reflecting the state of the local gRPC UDS API daemon.
    pub(super) fn render_api_pill(&self, cx: &mut Context<Self>) -> Option<Div> {
        let daemon = self.api_daemon.as_ref()?;
        let snap = daemon.snapshot();
        let (label, tone, tip) = match &snap.status {
            ApiStatus::Listening { .. } => (
                "API · UDS",
                PillTone::Passed,
                format!(
                    "gRPC API listening at {} — click for CLI install & API details",
                    snap.endpoint()
                ),
            ),
            ApiStatus::External { .. } => (
                "API · UDS",
                PillTone::Compared,
                format!(
                    "gRPC API active at {} — click for CLI install & API details",
                    snap.endpoint()
                ),
            ),
            ApiStatus::Starting => (
                "API · starting",
                PillTone::Running,
                "Starting local gRPC Unix domain socket server…".to_string(),
            ),
            ApiStatus::Failed(msg) => (
                "API · offline",
                PillTone::Failed,
                format!("gRPC API unavailable: {msg}"),
            ),
            ApiStatus::Disabled | ApiStatus::Stopped => (
                "API · off",
                PillTone::Quiet,
                "Local gRPC API daemon is off — click for CLI install & API details".to_string(),
            ),
        };
        Some(
            div().child(
                div()
                    .id("api-pill")
                    .role(Role::Button)
                    .aria_label(format!("Local gRPC API ({label})"))
                    .cursor_pointer()
                    .tooltip(tooltip(tip))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(pill(label, tone, &self.fonts))
                    .on_a11y_action(
                        AccessibleAction::Click,
                        a11y_click(cx, |this, window, cx| this.open_api_dialog(window, cx)),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.open_api_dialog(window, cx))),
            ),
        )
    }

    /// Modal displaying the UDS endpoint, CLI PATH installer, and SDK paths.
    pub(super) fn render_api_dialog(&self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.api_dialog_open {
            return None;
        }
        let daemon = self.api_daemon.as_ref()?;
        let snap = daemon.snapshot();
        let mono = self.fonts.mono.clone();

        let (status_color, status_text) = match &snap.status {
            ApiStatus::Listening { pid, .. } => (
                theme::GREEN_SOFT,
                format!("Listening (rewind cluster serve, pid {pid})"),
            ),
            ApiStatus::External { .. } => (
                theme::BLUE_SOFT,
                "Connected to existing daemon on socket".to_string(),
            ),
            ApiStatus::Starting => (theme::AMBER, "Starting gRPC UDS server…".to_string()),
            ApiStatus::Failed(err) => (theme::RED_SOFT, format!("Unavailable: {err}")),
            ApiStatus::Disabled => (theme::MUTED, "Disabled (--no-api)".to_string()),
            ApiStatus::Stopped => (theme::MUTED, "Stopped".to_string()),
        };

        let socket_str = snap.socket_path.display().to_string();
        let endpoint_str = snap.endpoint();
        let cli_path = PathBuf::from(&snap.bundle.rewind_bin);
        let cli_str = snap.bundle.rewind_bin_display();
        let env_export = format!(
            "export {SOCKET_ENV}={}",
            cli_install::shell_quote(&socket_str)
        );
        let ephemeral_warning = cli_install::ephemeral_bundle_reason(&cli_path);

        let install_state = cli_install::inspect_install(&self.cli_install_dir, &cli_path);
        let (install_badge, install_badge_color, primary_label, can_uninstall) =
            match &install_state {
                InstallState::Installed {
                    link_path,
                    matches_bundled: true,
                    ..
                } => (
                    format!("Installed at {}", link_path.display()),
                    theme::GREEN_SOFT,
                    "Reinstall in PATH",
                    true,
                ),
                InstallState::Installed {
                    link_path,
                    target,
                    owned_by_rewind,
                    ..
                } => (
                    format!(
                        "{} points to {}",
                        link_path.display(),
                        target.display()
                    ),
                    theme::AMBER,
                    "Update symlink in PATH",
                    *owned_by_rewind,
                ),
                InstallState::NotInstalled { link_path } => (
                    format!("Will symlink {}", link_path.display()),
                    theme::MUTED,
                    "Install 'rewind' in PATH",
                    false,
                ),
                InstallState::Occupied { link_path } => (
                    format!("{} already exists (not a symlink)", link_path.display()),
                    theme::RED_SOFT,
                    "Install 'rewind' in PATH",
                    false,
                ),
            };

        let user_dir = InstallPreset::UserLocal.dir();
        let sys_dir = InstallPreset::SystemLocal.dir();
        let preset_chip = |id: &'static str,
                           label: &'static str,
                           dest: PathBuf,
                           selected: bool,
                           focus: &FocusHandle,
                           tab_idx: isize,
                           cx: &mut Context<Self>| {
            let dest_a11y = dest.clone();
            let dest_key = dest.clone();
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(format!("Install destination: {label}"))
                .track_focus(focus)
                .tab_stop(true)
                .tab_index(tab_idx)
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(size::RADIUS_BUTTON))
                .bg(rgb(if selected {
                    theme::AMBER_CARD
                } else {
                    theme::RAISED
                }))
                .border_1()
                .border_color(rgb(if selected {
                    theme::AMBER
                } else {
                    theme::LINE_2
                }))
                .focus(|s| s.border_color(rgb(theme::AMBER_HI)))
                .font_family(mono.clone())
                .text_size(px(size::TEXT_SMALL))
                .text_color(rgb(if selected {
                    theme::AMBER_PALE
                } else {
                    theme::SOFT
                }))
                .cursor_pointer()
                .child(label)
                .on_action(cx.listener(move |this, _: &ApiActivate, _, cx| {
                    this.cli_install_dir = dest_key.clone();
                    cx.notify();
                }))
                .on_a11y_action(
                    AccessibleAction::Click,
                    a11y_click(cx, move |this, _, cx| {
                        this.cli_install_dir = dest_a11y.clone();
                        cx.notify();
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.cli_install_dir = dest.clone();
                    cx.notify();
                }))
        };

        let install_enabled = !self.cli_installing
            && ephemeral_warning.is_none()
            && Path::new(&cli_path).is_file();
        let install_avail = if install_enabled {
            Availability::Enabled
        } else {
            Availability::Disabled
        };
        let cli_path_for_install = cli_path.clone();
        let cli_path_for_a11y = cli_path.clone();
        let cli_path_for_key = cli_path.clone();
        let cli_path_for_uninstall = cli_path.clone();
        let cli_path_for_uninstall_a11y = cli_path.clone();
        let cli_path_for_uninstall_key = cli_path.clone();

        let path_status = cli_install::path_status_for_dir(&self.cli_install_dir);

        let install_section = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(size::RADIUS_BUTTON))
            .bg(rgb(theme::BG))
            .border_1()
            .border_color(rgb(theme::LINE_2))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(size::CONTROL_GAP))
                    .child(
                        div()
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::MUTED))
                            .child("INSTALL 'REWIND' COMMAND IN PATH"),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(install_badge_color))
                            .overflow_x_hidden()
                            .child(install_badge),
                    ),
            )
            .when_some(ephemeral_warning.clone(), |section, warning| {
                section.child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(size::RADIUS_BUTTON))
                        .bg(rgb(theme::AMBER_CARD))
                        .border_1()
                        .border_color(rgb(theme::AMBER))
                        .text_size(px(size::TEXT_SMALL))
                        .text_color(rgb(theme::AMBER_PALE))
                        .child(warning),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(size::BUTTON_GAP))
                    .child(preset_chip(
                        "cli-preset-sys",
                        "/usr/local/bin (on PATH)",
                        sys_dir.clone(),
                        self.cli_install_dir == sys_dir,
                        &self.api_dialog_focus.preset_sys,
                        1,
                        cx,
                    ))
                    .child(preset_chip(
                        "cli-preset-user",
                        "~/.local/bin (no sudo)",
                        user_dir.clone(),
                        self.cli_install_dir == user_dir,
                        &self.api_dialog_focus.preset_user,
                        2,
                        cx,
                    ))
                    .child(
                        button(
                            "cli-choose-dir",
                            ButtonStyle::Neutral,
                            Availability::Enabled,
                        )
                        .aria_label("Choose install folder")
                        .track_focus(&self.api_dialog_focus.choose_dir)
                        .focus(|s| s.border_color(rgb(theme::AMBER_HI)))
                        .child("Choose folder\u{2026}")
                        .on_action(cx.listener(|this, _: &ApiActivate, _, cx| {
                            this.choose_cli_install_dir(cx)
                        }))
                        .on_a11y_action(
                            AccessibleAction::Click,
                            a11y_click(cx, |this, _, cx| this.choose_cli_install_dir(cx)),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.choose_cli_install_dir(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(size::BUTTON_GAP))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::SOFT))
                            .overflow_x_hidden()
                            .child(format!(
                                "{} -> {}",
                                self.cli_install_dir.join("rewind").display(),
                                cli_str
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(size::BUTTON_GAP))
                            .when(can_uninstall, |row| {
                                row.child(
                                    button(
                                        "cli-uninstall",
                                        ButtonStyle::Neutral,
                                        if self.cli_installing {
                                            Availability::Disabled
                                        } else {
                                            Availability::Enabled
                                        },
                                    )
                                    .aria_label("Uninstall rewind CLI")
                                    .when(!self.cli_installing, |btn| {
                                        btn.track_focus(&self.api_dialog_focus.uninstall)
                                            .focus(|s| s.border_color(rgb(theme::AMBER_HI)))
                                            .on_action(cx.listener(
                                                move |this, _: &ApiActivate, window, cx| {
                                                    this.run_uninstall_cli(
                                                        cli_path_for_uninstall_key.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                },
                                            ))
                                            .on_a11y_action(
                                                AccessibleAction::Click,
                                                a11y_click(cx, move |this, window, cx| {
                                                    this.run_uninstall_cli(
                                                        cli_path_for_uninstall_a11y.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                }),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.run_uninstall_cli(
                                                    cli_path_for_uninstall.clone(),
                                                    window,
                                                    cx,
                                                )
                                            }))
                                    })
                                    .child("Uninstall"),
                                )
                            })
                            .child(
                                button("cli-install", ButtonStyle::Primary, install_avail)
                                    .aria_label(primary_label)
                                    .child(if self.cli_installing {
                                        "Installing\u{2026}"
                                    } else {
                                        primary_label
                                    })
                                    .when(install_enabled, |btn| {
                                        btn.track_focus(&self.api_dialog_focus.install)
                                            .focus(|s| s.border_color(rgb(theme::TEXT)))
                                            .on_action(cx.listener(
                                                move |this, _: &ApiActivate, window, cx| {
                                                    this.run_install_cli(
                                                        cli_path_for_key.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                },
                                            ))
                                            .on_a11y_action(
                                                AccessibleAction::Click,
                                                a11y_click(cx, move |this, window, cx| {
                                                    this.run_install_cli(
                                                        cli_path_for_a11y.clone(),
                                                        window,
                                                        cx,
                                                    )
                                                }),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.run_install_cli(
                                                    cli_path_for_install.clone(),
                                                    window,
                                                    cx,
                                                )
                                            }))
                                    }),
                            ),
                    ),
            )
            .when_some(
                match &path_status {
                    PathStatus::AddSnippet(s) => Some(s.clone()),
                    _ => None,
                },
                |section, snippet| {
                    let copy_key = snippet.clone();
                    let copy_a11y = snippet.clone();
                    let copy_click = snippet.clone();
                    section.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(size::BUTTON_GAP))
                            .pt(px(2.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(mono.clone())
                                    .text_size(px(size::TEXT_SMALL))
                                    .text_color(rgb(theme::MUTED))
                                    .overflow_x_hidden()
                                    .child(format!("Not on PATH — add to profile: {snippet}")),
                            )
                            .child(
                                button("cli-copy-path", ButtonStyle::Neutral, Availability::Enabled)
                                    .aria_label("Copy PATH export command")
                                    .track_focus(&self.api_dialog_focus.copy_path_hint)
                                    .focus(|s| s.border_color(rgb(theme::AMBER_HI)))
                                    .child("Copy PATH")
                                    .on_action(cx.listener(move |this, _: &ApiActivate, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_key.clone(),
                                        ));
                                        this.notify_user(
                                            NoticeTone::Info,
                                            "Copied PATH command",
                                            copy_key.clone(),
                                            cx,
                                        );
                                    }))
                                    .on_a11y_action(
                                        AccessibleAction::Click,
                                        a11y_click(cx, move |this, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_a11y.clone(),
                                            ));
                                            this.notify_user(
                                                NoticeTone::Info,
                                                "Copied PATH command",
                                                copy_a11y.clone(),
                                                cx,
                                            );
                                        }),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_click.clone(),
                                        ));
                                        this.notify_user(
                                            NoticeTone::Info,
                                            "Copied PATH command",
                                            copy_click.clone(),
                                            cx,
                                        );
                                    })),
                            ),
                    )
                },
            )
            .when_some(
                match &path_status {
                    PathStatus::Unrepresentable(reason) => Some(reason.clone()),
                    _ => None,
                },
                |section, reason| {
                    section.child(
                        div()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(size::RADIUS_BUTTON))
                            .bg(rgb(theme::AMBER_CARD))
                            .border_1()
                            .border_color(rgb(theme::AMBER))
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::AMBER_PALE))
                            .child(reason),
                    )
                },
            );

        let copy_row = |id: &'static str,
                        caption: &'static str,
                        value: String,
                        copy_label: &'static str,
                        copy_value: String,
                        focus: &FocusHandle,
                        tab_idx: isize,
                        cx: &mut Context<Self>| {
            let copy_a11y = copy_value.clone();
            let copy_key = copy_value.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(size::TEXT_SMALL))
                        .text_color(rgb(theme::MUTED))
                        .child(caption.to_uppercase()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(size::BUTTON_GAP))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(size::RADIUS_BUTTON))
                                .bg(rgb(theme::BG))
                                .border_1()
                                .border_color(rgb(theme::LINE_2))
                                .font_family(mono.clone())
                                .text_size(px(size::TEXT_SMALL))
                                .text_color(rgb(theme::SOFT))
                                .overflow_x_hidden()
                                .child(value),
                        )
                        .child(
                            button(id, ButtonStyle::Neutral, Availability::Enabled)
                                .aria_label(format!("{copy_label} ({caption})"))
                                .track_focus(focus)
                                .tab_stop(true)
                                .tab_index(tab_idx)
                                .focus(|s| s.border_color(rgb(theme::AMBER_HI)))
                                .child(copy_label)
                                .on_action(cx.listener(move |this, _: &ApiActivate, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_key.clone(),
                                    ));
                                    this.notify_user(
                                        NoticeTone::Info,
                                        format!("Copied {caption}"),
                                        copy_key.clone(),
                                        cx,
                                    );
                                }))
                                .on_a11y_action(
                                    AccessibleAction::Click,
                                    a11y_click(cx, move |this, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_a11y.clone(),
                                        ));
                                        this.notify_user(
                                            NoticeTone::Info,
                                            format!("Copied {caption}"),
                                            copy_a11y.clone(),
                                            cx,
                                        );
                                    }),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_value.clone(),
                                    ));
                                    this.notify_user(
                                        NoticeTone::Info,
                                        format!("Copied {caption}"),
                                        copy_value.clone(),
                                        cx,
                                    );
                                })),
                        ),
                )
        };

        let mut body = div()
            .id("api-dialog-body-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.api_dialog_focus.scroll)
            .flex()
            .flex_col()
            .gap(px(size::SECTION_GAP))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(size::TEXT_BRAND))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Local API & CLI"),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(status_color))
                            .child(status_text),
                    ),
            )
            .child(install_section)
            .child(copy_row(
                "copy-api-socket",
                "gRPC Unix Domain Socket",
                endpoint_str,
                "Copy export",
                env_export,
                &self.api_dialog_focus.copy_socket,
                7,
                cx,
            ));

        if let Some(proto) = &snap.bundle.proto_file {
            let proto_str = proto.display().to_string();
            body = body.child(copy_row(
                "copy-proto-path",
                "gRPC Protobuf Schema",
                proto_str.clone(),
                "Copy path",
                proto_str,
                &self.api_dialog_focus.copy_proto,
                8,
                cx,
            ));
        }

        let card = div()
            .w(px(DIALOG_WIDTH))
            .max_h_full()
            .flex()
            .flex_col()
            .gap(px(size::SECTION_GAP))
            .p(px(DIALOG_PAD))
            .rounded(px(size::RADIUS_CARD))
            .bg(rgb(theme::PANEL))
            .border_1()
            .border_color(rgb(theme::LINE_2))
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(body)
            .child(
                div().flex().flex_none().justify_end().child(
                    button("api-dialog-close", ButtonStyle::Primary, Availability::Enabled)
                        .aria_label("Done")
                        .track_focus(&self.api_dialog_focus.done)
                        .focus(|s| s.border_color(rgb(theme::TEXT)))
                        .child("Done")
                        .on_action(cx.listener(|this, _: &ApiActivate, window, cx| {
                            this.close_api_dialog(window, cx)
                        }))
                        .on_a11y_action(
                            AccessibleAction::Click,
                            a11y_click(cx, |this, window, cx| this.close_api_dialog(window, cx)),
                        )
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_api_dialog(window, cx)),
                        ),
                ),
            );

        Some(
            div().absolute().top_0().left_0().size_full().child(
                div()
                    .id("api-dialog-backdrop")
                    .occlude()
                    .tab_group()
                    .track_focus(&self.api_dialog_focus.backdrop)
                    .key_context(API_CONTEXT)
                    .on_action(cx.listener(|this, _: &CloseDialog, window, cx| {
                        this.close_api_dialog(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &ApiFocusNext, window, cx| {
                        window.focus_next(cx);
                        this.reveal_focused_api_control(window);
                    }))
                    .on_action(cx.listener(|this, _: &ApiFocusPrev, window, cx| {
                        window.focus_prev(cx);
                        this.reveal_focused_api_control(window);
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| this.close_api_dialog(window, cx)),
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .p(px(16.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgba(BACKDROP_A))
                    .child(card),
            ),
        )
    }
}
