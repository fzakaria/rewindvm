//! The Screen right-hand tab: instant 60 fps low-res WebP scrub strip
//! (`clusters/<id>/frames/<node>/`) synchronized with the cluster virtual-time
//! playhead, optional full-resolution on-demand HD frame rendering, playback
//! controls, PNG/MP4 export, and a clickable HID input event timeline.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    Context, Div, FontWeight, Image, ImageFormat, ObjectFit, Role, ScrollStrategy, SharedString,
    UniformListScrollHandle, div, img, prelude::*, px, rgb, rgba, uniform_list,
};
use serde::Deserialize;

use crate::cluster::{ClusterData, ClusterHidAction, HidActionKind, format_virtual_ns};
use crate::engine::{Cancel, EngineError};
use crate::request::Request;
use crate::theme::{self, layout, size};
use crate::ui::scrubber::{NoticeAction, NoticeTone, Scrubber};
use crate::ui::tabs::RightTab;

/// Maximum cached full-res on-demand HD frames kept in memory.
const MAX_CACHED_HD_FRAMES: usize = 32;

/// Default low-res WebP scrub strip sample rate (10 fps = 100 ms steps).
const STRIP_FPS: u32 = 10;

/// Default maximum width in pixels for the low-res WebP scrub strip (16:9 -> 480x270).
const STRIP_MAX_WIDTH: u32 = 480;

/// Filter for the Screen tab's recorded HID input timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HidFilter {
    #[default]
    Actions,
    Clicks,
    Keys,
    All,
}

#[derive(Deserialize)]
struct StripEntryDisk {
    ms: u64,
    file: String,
}

#[derive(Deserialize)]
struct StripIndexDisk {
    version: u32,
    width: u32,
    height: u32,
    fps: u32,
    show_input: bool,
    frames: Vec<StripEntryDisk>,
}

/// Decoded, deduplicated low-res WebP scrub strip held in RAM for 0 ms scrubbing.
struct LoadedStrip {
    cluster_dir: PathBuf,
    node_name: String,
    width: u32,
    height: u32,
    fps: u32,
    show_input: bool,
    total_bytes: u64,
    /// Sorted `(virtual_ms, filename)` timeline entries.
    samples: Vec<(u64, String)>,
    /// Unique decoded `Image` objects keyed by filename (identical frames share one `Arc`).
    images: HashMap<String, Arc<Image>>,
}

impl LoadedStrip {
    fn load(cluster_dir: &Path, node_name: &str) -> Option<LoadedStrip> {
        let dir = cluster_dir.join("frames").join(node_name);
        let idx_bytes = std::fs::read(dir.join("index.json")).ok()?;
        let idx: StripIndexDisk = serde_json::from_slice(&idx_bytes).ok()?;
        if idx.version != 1 || idx.frames.is_empty() {
            return None;
        }
        let mut images: HashMap<String, Arc<Image>> = HashMap::new();
        let mut total_bytes = idx_bytes.len() as u64;
        for entry in &idx.frames {
            if !images.contains_key(&entry.file) {
                let webp = std::fs::read(dir.join(&entry.file)).ok()?;
                total_bytes += webp.len() as u64;
                images.insert(
                    entry.file.clone(),
                    Arc::new(Image::from_bytes(ImageFormat::Webp, webp)),
                );
            }
        }
        let samples = idx.frames.into_iter().map(|e| (e.ms, e.file)).collect();
        Some(LoadedStrip {
            cluster_dir: cluster_dir.to_path_buf(),
            node_name: node_name.to_string(),
            width: idx.width,
            height: idx.height,
            fps: idx.fps,
            show_input: idx.show_input,
            total_bytes,
            samples,
            images,
        })
    }

    fn matches(&self, cluster_dir: &Path, node_name: &str, show_input: bool) -> bool {
        self.cluster_dir == cluster_dir
            && self.node_name == node_name
            && self.show_input == show_input
    }

    /// Nearest frame at or before `at_ms` (0 ms O(log N) lookup).
    fn frame_at(&self, at_ms: u64) -> Option<(u64, Arc<Image>)> {
        let pos = self.samples.partition_point(|(ms, _)| *ms <= at_ms);
        let idx = pos.saturating_sub(1);
        let (ms, file) = self.samples.get(idx)?;
        Some((*ms, self.images.get(file)?.clone()))
    }
}

/// Cache key for a full-resolution on-demand HD framebuffer frame.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FrameKey {
    pub cluster_dir: PathBuf,
    pub node_name: String,
    pub at_ms: u64,
    pub show_input: bool,
    pub show_timestamp: bool,
}

struct InFlightFrame {
    request: Request,
    key: FrameKey,
    cancel: Cancel,
}

struct InFlightStrip {
    request: Request,
    cluster_dir: PathBuf,
    node_name: String,
    show_input: bool,
    cancel: Cancel,
}

/// UI state for the Screen tab inside `Scrubber`.
pub struct ScreenPanel {
    pub node_idx: Option<usize>,
    pub show_input: bool,
    pub show_timestamp: bool,
    pub hid_filter: HidFilter,
    pub hid_scroll: UniformListScrollHandle,
    pub playing: bool,
    /// In-memory low-res WebP scrub strip (0 ms dragging + 10 fps playback).
    strip: Option<LoadedStrip>,
    building_strip: Option<InFlightStrip>,
    /// Currently displayed image + whether it is full-res HD.
    current: Option<(u64, bool, Arc<Image>)>,
    hd_cache: HashMap<FrameKey, Arc<Image>>,
    hd_cache_order: VecDeque<FrameKey>,
    loading_hd: Option<InFlightFrame>,
    error: Option<String>,
    exporting: Option<String>,
}

impl Default for ScreenPanel {
    fn default() -> Self {
        ScreenPanel {
            node_idx: None,
            show_input: true,
            show_timestamp: false,
            hid_filter: HidFilter::Actions,
            hid_scroll: UniformListScrollHandle::new(),
            playing: false,
            strip: None,
            building_strip: None,
            current: None,
            hd_cache: HashMap::new(),
            hd_cache_order: VecDeque::new(),
            loading_hd: None,
            error: None,
            exporting: None,
        }
    }
}

impl ScreenPanel {
    /// Cancels any in-flight HD frame or strip build and pauses playback.
    pub fn cancel_in_flight(&mut self) {
        if let Some(flight) = self.loading_hd.take() {
            flight.cancel.cancel();
        }
        if let Some(strip) = self.building_strip.take() {
            strip.cancel.cancel();
        }
        self.playing = false;
    }

    fn hd_cache_insert(&mut self, key: FrameKey, image: Arc<Image>) {
        if !self.hd_cache.contains_key(&key) {
            if self.hd_cache_order.len() >= MAX_CACHED_HD_FRAMES
                && let Some(oldest) = self.hd_cache_order.pop_front()
            {
                self.hd_cache.remove(&oldest);
            }
            self.hd_cache_order.push_back(key.clone());
        }
        self.hd_cache.insert(key, image);
    }
}

impl Scrubber {
    /// Updates the Screen tab immediately when the playhead moves:
    /// - If the low-res WebP scrub strip is loaded, swaps the frame in 0 ms.
    /// - If the strip is already on disk, loads it in ~2 ms and swaps immediately.
    /// - Otherwise kicks off ONE single background pass to build & cache the
    ///   low-res WebP strip on disk so every scrub afterward is 0 ms instant.
    pub(super) fn screen_playhead_moved(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(cluster) = session.cluster.clone() else {
            return;
        };
        if !cluster.has_display() {
            return;
        }
        let Some(node_idx) = self
            .screen_panel
            .node_idx
            .filter(|&i| cluster.nodes.get(i).is_some_and(|n| n.display))
            .or_else(|| cluster.default_display_node(session.cluster_node))
        else {
            return;
        };
        self.screen_panel.node_idx = Some(node_idx);

        let now_ns = self.current_cluster_ns().unwrap_or(0);
        let at_ms = now_ns / 1_000_000;
        let node_name = cluster.nodes[node_idx].name.clone();
        let show_input = self.screen_panel.show_input;
        let show_timestamp = self.screen_panel.show_timestamp;

        // If an exact HD frame is already cached for this moment, prefer it.
        let hd_key = FrameKey {
            cluster_dir: cluster.dir.clone(),
            node_name: node_name.clone(),
            at_ms: (at_ms / 10) * 10,
            show_input,
            show_timestamp,
        };
        if let Some(hd) = self.screen_panel.hd_cache.get(&hd_key).cloned() {
            self.screen_panel.current = Some((hd_key.at_ms, true, hd));
            self.screen_panel.error = None;
            cx.notify();
            return;
        }

        // 1. Check in-memory WebP strip first (0 ms O(log N) lookup).
        if !self
            .screen_panel
            .strip
            .as_ref()
            .is_some_and(|s| s.matches(&cluster.dir, &node_name, show_input))
        {
            // Try loading an existing cached WebP strip from disk (~2 ms).
            if let Some(loaded) = LoadedStrip::load(&cluster.dir, &node_name)
                && loaded.show_input == show_input
            {
                self.screen_panel.strip = Some(loaded);
            } else {
                self.screen_panel.strip = None;
            }
        }

        if let Some(strip) = self.screen_panel.strip.as_ref()
            && !show_timestamp
            && let Some((sample_ms, image)) = strip.frame_at(at_ms)
        {
            self.screen_panel.current = Some((sample_ms, false, image));
            self.screen_panel.error = None;
            cx.notify();
            return;
        }

        // 2. No matching strip yet: kick off ONE background pass to build the
        //    low-res WebP scrub strip on disk (480p, 10 fps, deduplicated).
        if !show_timestamp {
            self.ensure_screen_strip(cluster.dir.clone(), node_name, show_input, cx);
        } else {
            self.request_hd_screen_frame(cx);
        }
    }

    fn ensure_screen_strip(
        &mut self,
        cluster_dir: PathBuf,
        node_name: String,
        show_input: bool,
        cx: &mut Context<Self>,
    ) {
        if self.screen_panel.building_strip.as_ref().is_some_and(|b| {
            b.cluster_dir == cluster_dir && b.node_name == node_name && b.show_input == show_input
        }) {
            return;
        }
        if let Some(prev) = self.screen_panel.building_strip.take() {
            prev.cancel.cancel();
        }

        let request = self.requests.issue();
        let cancel = Cancel::default();
        self.screen_panel.building_strip = Some(InFlightStrip {
            request,
            cluster_dir: cluster_dir.clone(),
            node_name: node_name.clone(),
            show_input,
            cancel: cancel.clone(),
        });
        self.screen_panel.error = None;
        cx.notify();

        let engine = self.engine.clone();
        let dir_for_bg = cluster_dir.clone();
        let node_for_bg = node_name.clone();
        let task = cx.background_executor().spawn(async move {
            engine.cluster_frame_strip(
                &dir_for_bg,
                &node_for_bg,
                STRIP_FPS,
                STRIP_MAX_WIDTH,
                show_input,
                &cancel,
            )?;
            Ok(LoadedStrip::load(&dir_for_bg, &node_for_bg))
        });

        cx.spawn(async move |this, cx| {
            let result: Result<Option<LoadedStrip>, EngineError> = task.await;
            let _ = this.update(cx, |this, cx| {
                let matches = this
                    .screen_panel
                    .building_strip
                    .as_ref()
                    .is_some_and(|b| b.request == request);
                if !matches {
                    return;
                }
                this.screen_panel.building_strip = None;
                match result {
                    Ok(Some(loaded)) => {
                        let now_ms = this.current_cluster_ns().unwrap_or(0) / 1_000_000;
                        if let Some((sample_ms, image)) = loaded.frame_at(now_ms) {
                            this.screen_panel.current = Some((sample_ms, false, image));
                        }
                        this.screen_panel.strip = Some(loaded);
                        this.screen_panel.error = None;
                        if this.screen_panel.playing && this.right_tab == RightTab::Screen {
                            this.schedule_screen_play_tick(cx);
                        }
                    }
                    Ok(None) => {
                        this.screen_panel.error =
                            Some("Frame strip completed but index.json was empty.".into());
                    }
                    Err(EngineError::Cancelled) => {}
                    Err(e) => {
                        this.screen_panel.playing = false;
                        this.screen_panel.error = Some(e.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders a single exact full-resolution (`1280×720`) frame at the current
    /// playhead millisecond on demand.
    fn request_hd_screen_frame(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(cluster) = session.cluster.clone() else {
            return;
        };
        let Some(node_idx) = self
            .screen_panel
            .node_idx
            .filter(|&i| cluster.nodes.get(i).is_some_and(|n| n.display))
            .or_else(|| cluster.default_display_node(session.cluster_node))
        else {
            return;
        };
        let now_ns = self.current_cluster_ns().unwrap_or(0);
        let at_ms = (now_ns / 10_000_000) * 10;
        let node_name = cluster.nodes[node_idx].name.clone();
        let key = FrameKey {
            cluster_dir: cluster.dir.clone(),
            node_name: node_name.clone(),
            at_ms,
            show_input: self.screen_panel.show_input,
            show_timestamp: self.screen_panel.show_timestamp,
        };
        if let Some(cached) = self.screen_panel.hd_cache.get(&key).cloned() {
            self.screen_panel.current = Some((at_ms, true, cached));
            self.screen_panel.error = None;
            cx.notify();
            return;
        }
        if self
            .screen_panel
            .loading_hd
            .as_ref()
            .is_some_and(|f| f.key == key)
        {
            return;
        }
        if let Some(prev) = self.screen_panel.loading_hd.take() {
            prev.cancel.cancel();
        }
        let request = self.requests.issue();
        let cancel = Cancel::default();
        self.screen_panel.loading_hd = Some(InFlightFrame {
            request,
            key: key.clone(),
            cancel: cancel.clone(),
        });
        self.screen_panel.error = None;
        cx.notify();

        let engine = self.engine.clone();
        let cluster_dir = cluster.dir.clone();
        let show_input = key.show_input;
        let show_timestamp = key.show_timestamp;
        let render = cx.background_executor().spawn(async move {
            engine.cluster_frame(
                &cluster_dir,
                &node_name,
                at_ms,
                show_input,
                show_timestamp,
                &cancel,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = render.await;
            let _ = this.update(cx, |this, cx| {
                let matches = this
                    .screen_panel
                    .loading_hd
                    .as_ref()
                    .is_some_and(|f| f.request == request);
                if !matches {
                    return;
                }
                this.screen_panel.loading_hd = None;
                match result {
                    Ok(bytes) => {
                        let image = Arc::new(Image::from_bytes(ImageFormat::Bmp, bytes));
                        this.screen_panel
                            .hd_cache_insert(key.clone(), image.clone());
                        this.screen_panel.current = Some((key.at_ms, true, image));
                        this.screen_panel.error = None;
                    }
                    Err(EngineError::Cancelled) => {}
                    Err(e) => {
                        this.screen_panel.error = Some(e.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn schedule_screen_play_tick(&self, cx: &mut Context<Self>) {
        let step_ms = self
            .screen_panel
            .strip
            .as_ref()
            .map_or(100, |s| (1000 / s.fps.max(1)) as u64);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(step_ms))
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.screen_panel.playing || this.right_tab != RightTab::Screen {
                    return;
                }
                let Some(cluster) = this.session.as_ref().and_then(|s| s.cluster.as_ref()) else {
                    this.screen_panel.playing = false;
                    return;
                };
                let now_ns = this.current_cluster_ns().unwrap_or(0);
                let next_ns = now_ns.saturating_add(step_ms * 1_000_000);
                if next_ns >= cluster.total_ns {
                    this.screen_panel.playing = false;
                    this.jump_to_cluster_ns(cluster.total_ns, cx);
                    return;
                }
                this.jump_to_cluster_ns(next_ns, cx);
                this.schedule_screen_play_tick(cx);
            });
        })
        .detach();
    }

    fn step_screen_ms(&mut self, delta_ms: i64, cx: &mut Context<Self>) {
        let Some(cluster) = self.session.as_ref().and_then(|s| s.cluster.as_ref()) else {
            return;
        };
        let total_ns = cluster.total_ns;
        let now_ns = self.current_cluster_ns().unwrap_or(0);
        let target_ns = if delta_ms >= 0 {
            now_ns
                .saturating_add((delta_ms as u64).saturating_mul(1_000_000))
                .min(total_ns)
        } else {
            now_ns.saturating_sub(delta_ms.unsigned_abs().saturating_mul(1_000_000))
        };
        self.screen_panel.playing = false;
        self.jump_to_cluster_ns(target_ns, cx);
    }

    fn export_screen_media(&mut self, as_video: bool, cx: &mut Context<Self>) {
        let Some(cluster) = self.session.as_ref().and_then(|s| s.cluster.clone()) else {
            return;
        };
        let Some(node_idx) = self.screen_panel.node_idx.or_else(|| {
            cluster.default_display_node(self.session.as_ref().and_then(|s| s.cluster_node))
        }) else {
            return;
        };
        let node_name = cluster.nodes[node_idx].name.clone();
        let now_ms = self.current_cluster_ns().unwrap_or(0) / 1_000_000;
        let exports_dir = crate::engine::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("exports");
        let _ = std::fs::create_dir_all(&exports_dir);
        let short_id: String = cluster.manifest.id.as_str().chars().take(8).collect();
        let out_path = if as_video {
            exports_dir.join(format!("{short_id}-{node_name}.mp4"))
        } else {
            exports_dir.join(format!("{short_id}-{node_name}-{now_ms}ms.png"))
        };
        let label = if as_video { "MP4" } else { "PNG" };
        self.screen_panel.exporting = Some(format!("Exporting {label}…"));
        cx.notify();

        let engine = self.engine.clone();
        let cluster_dir = cluster.dir.clone();
        let show_input = self.screen_panel.show_input;
        let show_timestamp = self.screen_panel.show_timestamp;
        let from_ms = (!as_video).then_some(now_ms);
        let out_for_bg = out_path.clone();
        let task = cx.background_executor().spawn(async move {
            let cancel = Cancel::default();
            engine.cluster_video(
                &cluster_dir,
                &node_name,
                &out_for_bg,
                from_ms,
                20,
                show_input,
                show_timestamp,
                &cancel,
            )
        });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.screen_panel.exporting = None;
                match res {
                    Ok(()) => {
                        this.post(
                            NoticeTone::Info,
                            format!("Saved {label}").into(),
                            out_path.display().to_string().into(),
                            vec![
                                NoticeAction::Reveal(out_path.clone()),
                                NoticeAction::CopyText(out_path.display().to_string()),
                            ],
                            cx,
                        );
                    }
                    Err(e) => {
                        this.notify_user(
                            NoticeTone::Error,
                            format!("Could not export {label}"),
                            e.to_string(),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders the Screen right-hand tab: instant low-res WebP scrub viewer,
    /// HD exact-frame button, playback controls, PNG/MP4 export, and clickable
    /// HID input timeline.
    pub(super) fn render_screen_tab(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let session = self.session.as_ref()?;
        let cluster: Arc<ClusterData> = session.cluster.clone()?;
        let display_nodes = cluster.display_nodes();
        if display_nodes.is_empty() {
            return None;
        }
        let active_display = self
            .screen_panel
            .node_idx
            .filter(|&i| cluster.nodes.get(i).is_some_and(|n| n.display))
            .unwrap_or(display_nodes[0]);
        let node = &cluster.nodes[active_display];
        let native_w = node.display_width.unwrap_or(1280);
        let native_h = node.display_height.unwrap_or(720);
        let now_ns = self.current_cluster_ns().unwrap_or(0);

        // 1. Top toolbar: node selector, toggles, HD exact button, export buttons
        let mut toolbar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(8.0))
            .bg(rgb(theme::PANEL))
            .border_b_1()
            .border_color(rgb(theme::LINE_SOFT));

        let mut left_controls = div().flex().items_center().gap(px(6.0));
        for idx in &display_nodes {
            let n = &cluster.nodes[*idx];
            let selected = *idx == active_display;
            let idx_val = *idx;
            left_controls = left_controls.child(
                div()
                    .id(SharedString::from(format!("screen-node-{idx_val}")))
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
                    .font_family(self.fonts.mono.clone())
                    .text_size(px(size::TEXT_SMALL))
                    .text_color(rgb(if selected {
                        theme::AMBER_PALE
                    } else {
                        theme::TEXT
                    }))
                    .cursor_pointer()
                    .child(format!("{} · {}×{}", n.name, native_w, native_h))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.screen_panel.node_idx = Some(idx_val);
                        this.screen_playhead_moved(cx);
                    })),
            );
        }

        let show_input = self.screen_panel.show_input;
        let show_timestamp = self.screen_panel.show_timestamp;
        left_controls = left_controls
            .child(screen_toggle(
                "screen-toggle-input",
                "Input overlay",
                show_input,
                self.fonts.mono.clone(),
                cx.listener(|this, _, _, cx| {
                    this.screen_panel.show_input = !this.screen_panel.show_input;
                    this.screen_playhead_moved(cx);
                }),
            ))
            .child(screen_toggle(
                "screen-toggle-vt",
                "VT HUD",
                show_timestamp,
                self.fonts.mono.clone(),
                cx.listener(|this, _, _, cx| {
                    this.screen_panel.show_timestamp = !this.screen_panel.show_timestamp;
                    this.screen_playhead_moved(cx);
                }),
            ));

        let mut right_controls = div().flex().items_center().gap(px(6.0));
        if let Some(status) = &self.screen_panel.exporting {
            right_controls = right_controls.child(
                div()
                    .font_family(self.fonts.mono.clone())
                    .text_size(px(size::TEXT_SMALL))
                    .text_color(rgb(theme::AMBER))
                    .child(status.clone()),
            );
        } else {
            right_controls = right_controls
                .child(screen_button(
                    "screen-render-hd",
                    "HD",
                    self.fonts.mono.clone(),
                    cx.listener(|this, _, _, cx| {
                        this.screen_panel.playing = false;
                        this.request_hd_screen_frame(cx);
                    }),
                ))
                .child(screen_button(
                    "screen-save-png",
                    "Save PNG",
                    self.fonts.mono.clone(),
                    cx.listener(|this, _, _, cx| this.export_screen_media(false, cx)),
                ))
                .child(screen_button(
                    "screen-export-mp4",
                    "Export MP4",
                    self.fonts.mono.clone(),
                    cx.listener(|this, _, _, cx| this.export_screen_media(true, cx)),
                ));
        }

        toolbar = toolbar.child(left_controls).child(right_controls);

        // 2. Playback & virtual-time stepping strip
        let playing = self.screen_panel.playing;
        let play_label = if playing { "Pause" } else { "Play" };
        let strip_badge = self.screen_panel.strip.as_ref().map(|s| {
            format!(
                "{}×{} WebP · {} frames · {:.0} KB",
                s.width,
                s.height,
                s.images.len(),
                s.total_bytes as f64 / 1024.0
            )
        });
        let playback = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(6.0))
            .bg(rgb(theme::BG))
            .border_b_1()
            .border_color(rgb(theme::LINE_SOFT))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(screen_button(
                        "screen-step-back-500",
                        "-500ms",
                        self.fonts.mono.clone(),
                        cx.listener(|this, _, _, cx| this.step_screen_ms(-500, cx)),
                    ))
                    .child(screen_button(
                        "screen-step-back-100",
                        "-100ms",
                        self.fonts.mono.clone(),
                        cx.listener(|this, _, _, cx| this.step_screen_ms(-100, cx)),
                    ))
                    .child(screen_toggle(
                        "screen-play-pause",
                        play_label,
                        playing,
                        self.fonts.mono.clone(),
                        cx.listener(|this, _, _, cx| {
                            this.screen_panel.playing = !this.screen_panel.playing;
                            if this.screen_panel.playing {
                                if this.screen_panel.strip.is_some() {
                                    this.schedule_screen_play_tick(cx);
                                } else {
                                    this.screen_playhead_moved(cx);
                                }
                            }
                            cx.notify();
                        }),
                    ))
                    .child(screen_button(
                        "screen-step-fwd-100",
                        "+100ms",
                        self.fonts.mono.clone(),
                        cx.listener(|this, _, _, cx| this.step_screen_ms(100, cx)),
                    ))
                    .child(screen_button(
                        "screen-step-fwd-500",
                        "+500ms",
                        self.fonts.mono.clone(),
                        cx.listener(|this, _, _, cx| this.step_screen_ms(500, cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .when_some(strip_badge, |d, badge| {
                        d.child(
                            div()
                                .font_family(self.fonts.mono.clone())
                                .text_size(px(10.0))
                                .text_color(rgb(theme::MUTED))
                                .child(badge),
                        )
                    })
                    .child(
                        div()
                            .font_family(self.fonts.mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::AMBER_PALE))
                            .child(format!(
                                "VT {} / {}",
                                format_virtual_ns(now_ns),
                                format_virtual_ns(cluster.total_ns)
                            )),
                    ),
            );

        // 3. Main framebuffer display viewport
        let mut viewport = div()
            .relative()
            .flex_grow(layout::FILL)
            .min_h(px(240.0))
            .flex()
            .items_center()
            .justify_center()
            .p(px(12.0))
            .bg(rgb(theme::BG));

        if let Some((_sample_ms, is_hd, image)) = &self.screen_panel.current {
            viewport = viewport.child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(rgb(theme::LINE_2))
                    .bg(rgb(0x000000))
                    .overflow_hidden()
                    .child(
                        img(image.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    ),
            );
            if *is_hd {
                viewport = viewport.child(
                    div()
                        .absolute()
                        .top(px(18.0))
                        .left(px(18.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgba(0x141418D8))
                        .border_1()
                        .border_color(rgb(theme::GREEN_SOFT))
                        .font_family(self.fonts.mono.clone())
                        .text_size(px(10.0))
                        .text_color(rgb(theme::GREEN_SOFT))
                        .child(format!("HD {}×{}", native_w, native_h)),
                );
            }
            if self.screen_panel.loading_hd.is_some() || self.screen_panel.building_strip.is_some()
            {
                let msg = if self.screen_panel.building_strip.is_some() {
                    "Indexing 480p WebP scrub strip (one-time)…"
                } else {
                    "Rendering HD frame…"
                };
                viewport = viewport.child(
                    div()
                        .absolute()
                        .top(px(18.0))
                        .right(px(18.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(4.0))
                        .bg(rgba(0x141418D8))
                        .border_1()
                        .border_color(rgb(theme::AMBER))
                        .font_family(self.fonts.mono.clone())
                        .text_size(px(11.0))
                        .text_color(rgb(theme::AMBER_PALE))
                        .child(msg),
                );
            }
        } else if let Some(err) = &self.screen_panel.error {
            viewport = viewport.child(
                div()
                    .max_w(px(480.0))
                    .p(px(14.0))
                    .rounded(px(6.0))
                    .bg(rgb(theme::PANEL))
                    .border_1()
                    .border_color(rgb(theme::RED))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(size::TEXT_UI))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::RED))
                            .child("Could not render screen frame"),
                    )
                    .child(
                        div()
                            .font_family(self.fonts.mono.clone())
                            .text_size(px(size::TEXT_SMALL))
                            .text_color(rgb(theme::SOFT))
                            .child(err.clone()),
                    ),
            );
        } else {
            viewport = viewport.child(
                div()
                    .font_family(self.fonts.mono.clone())
                    .text_size(px(size::TEXT_SMALL))
                    .text_color(rgb(theme::AMBER_PALE))
                    .child(if self.screen_panel.building_strip.is_some() {
                        format!(
                            "Building low-res WebP scrub strip for {} (one-time pass)…",
                            node.name
                        )
                    } else if self.screen_panel.loading_hd.is_some() {
                        format!("Rendering HD frame at {}…", format_virtual_ns(now_ns))
                    } else {
                        "Click Play or scrub the timeline to view /dev/fb0".into()
                    }),
            );
        }

        // 4. Clickable HID Input Timeline strip (clicks, keys, scrolls, moves)
        let all_hid = cluster.hid_actions_for(active_display);
        let hid_section = (!all_hid.is_empty()).then(|| {
            let filter = self.screen_panel.hid_filter;
            let filtered: Vec<ClusterHidAction> = all_hid
                .iter()
                .copied()
                .filter(|a| match filter {
                    HidFilter::Actions => a.kind != HidActionKind::Move,
                    HidFilter::Clicks => a.kind == HidActionKind::Click,
                    HidFilter::Keys => a.kind == HidActionKind::Key,
                    HidFilter::All => true,
                })
                .cloned()
                .collect();
            let clicks_n = all_hid
                .iter()
                .filter(|a| a.kind == HidActionKind::Click)
                .count();
            let keys_n = all_hid
                .iter()
                .filter(|a| a.kind == HidActionKind::Key)
                .count();
            let actions_n = all_hid
                .iter()
                .filter(|a| a.kind != HidActionKind::Move)
                .count();

            let filters = [
                (HidFilter::Actions, format!("Actions ({actions_n})")),
                (HidFilter::Clicks, format!("Clicks ({clicks_n})")),
                (HidFilter::Keys, format!("Keys ({keys_n})")),
                (HidFilter::All, format!("All HID ({})", all_hid.len())),
            ];
            let mut fbar = div()
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .px(px(12.0))
                .py(px(6.0))
                .bg(rgb(theme::PANEL))
                .border_t_1()
                .border_b_1()
                .border_color(rgb(theme::LINE_SOFT));

            let mut pills = div().flex().items_center().gap(px(6.0));
            for (kind, label) in filters {
                let selected = filter == kind;
                pills = pills.child(screen_toggle(
                    SharedString::from(format!("hid-filter-{kind:?}")),
                    label,
                    selected,
                    self.fonts.mono.clone(),
                    cx.listener(move |this, _, _, cx| {
                        this.screen_panel.hid_filter = kind;
                        this.screen_panel
                            .hid_scroll
                            .scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    }),
                ));
            }
            fbar = fbar
                .child(
                    div()
                        .font_family(self.fonts.mono.clone())
                        .text_size(px(size::TEXT_SMALL))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::MUTED))
                        .child("HID INPUT TIMELINE"),
                )
                .child(pills);

            let items = Arc::new(filtered);
            let item_count = items.len();
            let mono = self.fonts.mono.clone();
            let list = uniform_list(
                "screen-hid-events",
                item_count,
                cx.processor(move |_this, range: std::ops::Range<usize>, _window, cx| {
                    let mut rows = Vec::with_capacity(range.len());
                    for row_i in range {
                        let ev = &items[row_i];
                        let (badge, color) = match ev.kind {
                            HidActionKind::Click => ("CLICK", theme::AMBER),
                            HidActionKind::Key => ("KEY", theme::BLUE),
                            HidActionKind::Scroll => ("SCROLL", theme::GREEN_SOFT),
                            HidActionKind::Move => ("MOVE", theme::MUTED),
                        };
                        let at_ns = ev.at_ns;
                        let near = now_ns.abs_diff(at_ns) <= 80_000_000;
                        rows.push(
                            div()
                                .id(SharedString::from(format!("hid-row-{row_i}")))
                                .h(px(24.0))
                                .px(px(12.0))
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .bg(rgb(if near {
                                    theme::AMBER_CARD
                                } else if row_i % 2 == 0 {
                                    theme::BG
                                } else {
                                    theme::PANEL
                                }))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::RAISED)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.screen_panel.playing = false;
                                    this.jump_to_cluster_ns(at_ns, cx);
                                }))
                                .child(
                                    div()
                                        .w(px(66.0))
                                        .font_family(mono.clone())
                                        .text_size(px(11.0))
                                        .text_color(rgb(theme::MUTED))
                                        .child(format_virtual_ns(at_ns)),
                                )
                                .child(
                                    div()
                                        .w(px(52.0))
                                        .font_family(mono.clone())
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(color))
                                        .child(badge),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .font_family(mono.clone())
                                        .text_size(px(size::TEXT_SMALL))
                                        .text_color(rgb(theme::TEXT))
                                        .truncate()
                                        .child(ev.label.clone()),
                                ),
                        );
                    }
                    rows
                }),
            )
            .h(px(176.0))
            .track_scroll(&self.screen_panel.hid_scroll);

            div()
                .flex_none()
                .flex()
                .flex_col()
                .child(fbar)
                .child(list)
        });

        Some(
            div()
                .flex()
                .flex_col()
                .size_full()
                .min_h_0()
                .bg(rgb(theme::BG))
                .child(toolbar)
                .child(playback)
                .child(viewport)
                .children(hid_section),
        )
    }
}

fn screen_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    mono: SharedString,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<Div> {
    let label = label.into();
    div()
        .id(id.into())
        .role(Role::Button)
        .aria_label(label.clone())
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(size::RADIUS_BUTTON))
        .bg(rgb(theme::RAISED))
        .border_1()
        .border_color(rgb(theme::LINE_2))
        .font_family(mono)
        .text_size(px(size::TEXT_SMALL))
        .text_color(rgb(theme::TEXT))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::RAISED_HOVER)))
        .on_click(on_click)
        .child(label)
}

fn screen_toggle(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    mono: SharedString,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<Div> {
    let label = label.into();
    div()
        .id(id.into())
        .role(Role::Button)
        .aria_label(label.clone())
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(size::RADIUS_BUTTON))
        .bg(rgb(if active {
            theme::AMBER_CARD
        } else {
            theme::RAISED
        }))
        .border_1()
        .border_color(rgb(if active {
            theme::AMBER
        } else {
            theme::LINE_2
        }))
        .font_family(mono)
        .text_size(px(size::TEXT_SMALL))
        .text_color(rgb(if active {
            theme::AMBER_PALE
        } else {
            theme::SOFT
        }))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(if active { theme::AMBER_CARD } else { theme::RAISED_HOVER })))
        .on_click(on_click)
        .child(label)
}
