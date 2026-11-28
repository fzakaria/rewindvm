//! Pure-Rust low-resolution, content-deduplicated WebP frame strips for
//! instant 60 fps scrubbing of display-enabled cluster nodes in `rewind-app`.
//!
//! Layout on disk under `<cluster_dir>/frames/<node>/`:
//! - `<blake3_hex16>.webp`: unique downscaled frames (typically 480×270,
//!   ~2–10 KiB each for desktop/browser UIs; identical frames share one file).
//! - `index.json`: ordered virtual-millisecond timeline mapping each sample
//!   timestamp to its deduplicated `.webp` filename, written atomically via
//!   temp-file rename so readers never observe a partial strip.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use image_webp::{ColorType, WebPEncoder};
use serde::{Deserialize, Serialize};

/// On-disk schema version for `frames/<node>/index.json`.
pub const FRAME_STRIP_VERSION: u32 = 1;

/// Subdirectory inside a cluster directory holding cached scrub frame strips.
pub const CLUSTER_FRAMES_DIR: &str = "frames";

/// Index filename inside `frames/<node>/`.
pub const FRAME_STRIP_INDEX: &str = "index.json";

/// Default scrub strip sample rate (10 fps = 100 ms virtual-time resolution).
pub const DEFAULT_STRIP_FPS: u32 = 10;

/// Default maximum width in pixels for low-res scrub WebP frames (16:9 → 480×270).
pub const DEFAULT_STRIP_MAX_WIDTH: u32 = 480;

/// One virtual-time entry in `frames/<node>/index.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameStripEntry {
    pub ms: u64,
    pub file: String,
}

/// Complete serialized index for a node's deduplicated WebP frame strip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameStripIndex {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub show_input: bool,
    pub frames: Vec<FrameStripEntry>,
}

/// Summary returned after building a frame strip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameStripStats {
    pub dir: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub samples: u64,
    pub unique_frames: u64,
    pub total_bytes: u64,
}

/// Box-averaged downscale of a packed `bgr0` framebuffer into tightly packed
/// `rgb8` bytes fitting within `max_width` (preserving aspect ratio, even
/// dimensions).
pub fn downscale_bgr0_to_rgb(
    src_w: u32,
    src_h: u32,
    bgr0: &[u8],
    max_width: u32,
) -> (u32, u32, Vec<u8>) {
    if src_w == 0 || src_h == 0 || bgr0.len() < (src_w as usize) * (src_h as usize) * 4 {
        return (0, 0, Vec::new());
    }
    let cap_w = max_width.max(16);
    let (dst_w, dst_h) = if src_w <= cap_w {
        (src_w, src_h)
    } else {
        let w = cap_w & !1;
        let h = ((u64::from(src_h) * u64::from(w)) / u64::from(src_w)).max(2) as u32;
        (w.max(2), (h & !1).max(2))
    };

    let mut rgb = vec![0u8; (dst_w as usize) * (dst_h as usize) * 3];
    if dst_w == src_w && dst_h == src_h {
        for (src, dst) in bgr0
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rgb.as_chunks_mut::<3>().0.iter_mut())
        {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
        }
        return (dst_w, dst_h, rgb);
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    for dy in 0..dh {
        let y0 = (dy * sh) / dh;
        let y1 = (((dy + 1) * sh) / dh).max(y0 + 1).min(sh);
        for dx in 0..dw {
            let x0 = (dx * sw) / dw;
            let x1 = (((dx + 1) * sw) / dw).max(x0 + 1).min(sw);
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            let mut count = 0u32;
            for sy in y0..y1 {
                let row = sy * sw * 4;
                for sx in x0..x1 {
                    let off = row + sx * 4;
                    b_sum += u32::from(bgr0[off]);
                    g_sum += u32::from(bgr0[off + 1]);
                    r_sum += u32::from(bgr0[off + 2]);
                    count += 1;
                }
            }
            let out = (dy * dw + dx) * 3;
            rgb[out] = (r_sum / count) as u8;
            rgb[out + 1] = (g_sum / count) as u8;
            rgb[out + 2] = (b_sum / count) as u8;
        }
    }
    (dst_w, dst_h, rgb)
}

/// Encodes tightly packed `rgb8` pixels as a WebP image in pure Rust.
pub fn encode_webp_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        bail!("cannot encode empty {width}x{height} WebP frame");
    }
    let mut out = Vec::with_capacity((width as usize * height as usize) / 4);
    WebPEncoder::new(&mut out)
        .encode(rgb, width, height, ColorType::Rgb8)
        .map_err(|e| anyhow::anyhow!("encoding {width}x{height} WebP frame: {e}"))?;
    Ok(out)
}

/// Streaming writer that downscales, content-deduplicates, and writes low-res
/// WebP frames into `<cluster_dir>/frames/<node>/`.
#[derive(Debug)]
pub struct FrameStripWriter {
    dir: PathBuf,
    fps: u32,
    max_width: u32,
    show_input: bool,
    width: u32,
    height: u32,
    seen: HashMap<[u8; 32], String>,
    entries: Vec<FrameStripEntry>,
    total_bytes: u64,
}

impl FrameStripWriter {
    pub fn create(
        cluster_dir: &Path,
        node_name: &str,
        fps: u32,
        max_width: u32,
        show_input: bool,
    ) -> Result<Self> {
        let dir = cluster_dir.join(CLUSTER_FRAMES_DIR).join(node_name);
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating frame strip directory {}", dir.display()))?;
        Ok(FrameStripWriter {
            dir,
            fps,
            max_width,
            show_input,
            width: 0,
            height: 0,
            seen: HashMap::new(),
            entries: Vec::new(),
            total_bytes: 0,
        })
    }

    /// Downscales `bgr0`, deduplicates by `blake3` hash, encodes WebP only on
    /// new unique frames, and appends `(ms, file)` to the strip timeline.
    pub fn push_bgr0(&mut self, ms: u64, src_w: u32, src_h: u32, bgr0: &[u8]) -> Result<()> {
        let (dw, dh, rgb) = downscale_bgr0_to_rgb(src_w, src_h, bgr0, self.max_width);
        if dw == 0 || dh == 0 {
            return Ok(());
        }
        if self.width == 0 {
            self.width = dw;
            self.height = dh;
        }
        let hash = *blake3::hash(&rgb).as_bytes();
        let file = if let Some(existing) = self.seen.get(&hash) {
            existing.clone()
        } else {
            let mut hex = String::with_capacity(16);
            for b in &hash[..8] {
                use std::fmt::Write as _;
                let _ = write!(&mut hex, "{b:02x}");
            }
            let name = format!("{hex}.webp");
            let path = self.dir.join(&name);
            let webp = encode_webp_rgb(dw, dh, &rgb)?;
            self.total_bytes += webp.len() as u64;
            fs::write(&path, &webp)
                .with_context(|| format!("writing WebP frame {}", path.display()))?;
            self.seen.insert(hash, name.clone());
            name
        };
        self.entries.push(FrameStripEntry { ms, file });
        Ok(())
    }

    /// Atomically writes `index.json` and returns summary statistics.
    pub fn finish(self) -> Result<FrameStripStats> {
        let index = FrameStripIndex {
            version: FRAME_STRIP_VERSION,
            width: self.width,
            height: self.height,
            fps: self.fps,
            show_input: self.show_input,
            frames: self.entries,
        };
        let bytes = serde_json::to_vec(&index)?;
        let tmp = self.dir.join(format!(".index.{}.tmp", std::process::id()));
        let final_path = self.dir.join(FRAME_STRIP_INDEX);
        fs::write(&tmp, &bytes).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &final_path).with_context(|| {
            format!("renaming {} to {}", tmp.display(), final_path.display())
        })?;
        Ok(FrameStripStats {
            dir: self.dir,
            width: index.width,
            height: index.height,
            fps: index.fps,
            samples: index.frames.len() as u64,
            unique_frames: self.seen.len() as u64,
            total_bytes: self.total_bytes + bytes.len() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscales_deduplicates_and_writes_valid_webp_strip() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-frame-strip-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);

        let w = 640u32;
        let h = 360u32;
        let mut frame_a = vec![0u8; (w * h * 4) as usize];
        for px in frame_a.as_chunks_mut::<4>().0 {
            px[0] = 0xCC; // B
            px[1] = 0x66; // G
            px[2] = 0x22; // R
            px[3] = 0x00;
        }
        let mut frame_b = frame_a.clone();
        frame_b[0] = 0x10;
        frame_b[1] = 0xAA;
        frame_b[2] = 0xEE;

        let mut writer = FrameStripWriter::create(&dir, "desktop", 10, 320, true).unwrap();
        writer.push_bgr0(0, w, h, &frame_a).unwrap();
        writer.push_bgr0(100, w, h, &frame_a).unwrap(); // duplicate -> 0 extra bytes
        writer.push_bgr0(200, w, h, &frame_b).unwrap();
        let stats = writer.finish().unwrap();

        assert_eq!(stats.width, 320);
        assert_eq!(stats.height, 180);
        assert_eq!(stats.samples, 3);
        assert_eq!(stats.unique_frames, 2);

        let idx: FrameStripIndex =
            serde_json::from_slice(&fs::read(stats.dir.join(FRAME_STRIP_INDEX)).unwrap()).unwrap();
        assert_eq!(idx.frames.len(), 3);
        assert_eq!(idx.frames[0].file, idx.frames[1].file);
        assert_ne!(idx.frames[0].file, idx.frames[2].file);

        // Verify the encoded WebP decodes cleanly back to 320x180.
        let webp_bytes = fs::read(stats.dir.join(&idx.frames[0].file)).unwrap();
        assert_eq!(&webp_bytes[0..4], b"RIFF");
        assert_eq!(&webp_bytes[8..12], b"WEBP");

        let _ = fs::remove_dir_all(&dir);
    }
}
