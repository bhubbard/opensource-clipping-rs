//! Source-pixel geometry and stable facecam selection for vertical gaming split-screen.
//!
//! Ported from upstream `clipping/gaming_split.py` (PR #28).

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

/// Integer pixel rectangle `(x, y, width, height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// Largest centered rectangle within `self` matching the requested `aspect_w:aspect_h` ratio.
    pub fn center_crop(&self, aspect_w: i32, aspect_h: i32) -> Self {
        let aw = aspect_w.max(1) as f64;
        let ah = aspect_h.max(1) as f64;
        let w = self
            .width
            .min(((self.height as f64 * aw / ah).round() as i32).max(1));
        let h = self
            .height
            .min(((self.width as f64 * ah / aw).round() as i32).max(1));
        Self {
            x: self.x + (self.width - w) / 2,
            y: self.y + (self.height - h) / 2,
            width: w,
            height: h,
        }
    }

    /// Formats as an FFmpeg `crop=w:h:x:y` filter string.
    pub fn to_ffmpeg_crop(&self) -> String {
        format!("crop={}:{}:{}:{}", self.width, self.height, self.x, self.y)
    }
}

/// Configuration for planning a vertical gaming split-screen layout.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GamingSplitConfig {
    pub output_width: i32,
    pub output_height: i32,
    pub top_ratio: f64,
    pub game_aspect: (i32, i32),
    pub fit_camera: bool,
    pub auto_height: bool,
}

impl Default for GamingSplitConfig {
    fn default() -> Self {
        Self {
            output_width: 1080,
            output_height: 1920,
            top_ratio: 0.35,
            game_aspect: (16, 9),
            fit_camera: false,
            auto_height: false,
        }
    }
}

/// Planned source crops and output panel geometry for gaming split-screen rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamingSplitLayout {
    pub camera: Option<Rect>,
    pub game: Rect,
    pub top_height: i32,
    pub camera_target: Option<Rect>,
}

/// Validates that `roi` lies within `source_width x source_height` and is at least `2x2`.
pub fn check_bounds(roi: Rect, source_width: i32, source_height: i32) -> Result<()> {
    if roi.x < 0
        || roi.y < 0
        || roi.width < 2
        || roi.height < 2
        || roi.x + roi.width > source_width
        || roi.y + roi.height > source_height
    {
        bail!(
            "facecam ROI ({},{},{},{}) is outside source {}x{}",
            roi.x,
            roi.y,
            roi.width,
            roi.height,
            source_width,
            source_height
        );
    }
    Ok(())
}

/// Plans the top facecam and bottom gameplay crops once per clip.
pub fn plan_gaming_split(
    source_width: i32,
    source_height: i32,
    roi: Option<Rect>,
    config: &GamingSplitConfig,
) -> Result<GamingSplitLayout> {
    let frame = Rect {
        x: 0,
        y: 0,
        width: source_width,
        height: source_height,
    };
    let width = config.output_width;
    let height = config.output_height;

    let Some(mut camera) = roi else {
        return Ok(GamingSplitLayout {
            camera: None,
            game: frame.center_crop(width, height),
            top_height: 0,
            camera_target: None,
        });
    };

    check_bounds(camera, source_width, source_height)?;

    // Nearest even height keeps the split aligned with the YUV 4:2:0 chroma grid.
    let natural =
        2 * ((width as f64 * camera.height as f64) / (2.0 * camera.width as f64)).round() as i32;
    let match_camera = config.auto_height && (2..=height - 2).contains(&natural);
    let top = if match_camera {
        natural
    } else {
        let raw = 2 * ((height as f64 * config.top_ratio) / 2.0).round() as i32;
        raw.clamp(2, (height - 2).max(2))
    };

    let panel = Rect {
        x: 0,
        y: 0,
        width,
        height: top,
    };

    let target = if match_camera {
        panel
    } else if config.fit_camera {
        let cropped = panel.center_crop(camera.width, camera.height);
        if width - cropped.width <= 1 && top - cropped.height <= 1 {
            panel
        } else {
            cropped
        }
    } else {
        camera = camera.center_crop(width, top);
        panel
    };

    let gameplay = frame.center_crop(config.game_aspect.0, config.game_aspect.1);
    let game = gameplay.center_crop(width, height - top);

    Ok(GamingSplitLayout {
        camera: Some(camera),
        game,
        top_height: top,
        camera_target: Some(target),
    })
}

/// Overlapping side close-up windows so short-range detectors can see a small webcam overlay.
pub fn side_windows(width: i32, height: i32) -> Vec<Rect> {
    let w = width.min((height as f64 * 0.60).round() as i32);
    let h = (height as f64 * 0.55).round() as i32;
    let mut windows = Vec::with_capacity(6);
    for x in [0, width - w] {
        for y in [0, (height - h) / 2, height - h] {
            windows.push(Rect {
                x,
                y,
                width: w,
                height: h,
            });
        }
    }
    windows
}

/// A detected face bounding box in source pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FaceSample {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

fn median_f64(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    let n = vals.len();
    if n % 2 == 1 {
        vals[n / 2]
    } else {
        (vals[n / 2 - 1] + vals[n / 2]) / 2.0
    }
}

/// Finds a small, persistent side facecam across sampled frames and freezes its median ROI.
///
/// Rejects competing overlays and transient cutaways.
pub fn stable_facecam(
    samples: &[Vec<FaceSample>],
    source_width: i32,
    source_height: i32,
) -> Option<Rect> {
    let w_f = source_width as f64;
    let h_f = source_height as f64;

    let frames: Vec<Vec<(f64, f64, f64)>> = samples
        .iter()
        .map(|boxes| {
            boxes
                .iter()
                .filter_map(|b| {
                    let cx = b.x + b.width / 2.0;
                    let cy = b.y + b.height / 2.0;
                    let edge_dist = cx.min(w_f - cx);
                    let h_ratio = b.height / h_f;
                    if edge_dist > w_f * 0.26 || !(0.025..=0.26).contains(&h_ratio) {
                        None
                    } else {
                        Some((cx, cy, b.width.max(b.height)))
                    }
                })
                .collect()
        })
        .collect();

    let nearby = |a: (f64, f64, f64), b: (f64, f64, f64)| -> bool {
        let ratio = a.2 / b.2.max(1e-6);
        (a.0 - b.0).abs() <= 0.09 * w_f
            && (a.1 - b.1).abs() <= 0.13 * h_f
            && (0.55..=1.8).contains(&ratio)
    };

    let required = 3usize.max((frames.len() as f64 * 0.5).ceil() as usize);
    let mut candidates: Vec<(usize, (f64, f64, f64))> = Vec::new();

    for frame in &frames {
        for &anchor in frame {
            let mut matches = Vec::new();
            for faces in &frames {
                if let Some(&closest) =
                    faces
                        .iter()
                        .filter(|&&face| nearby(face, anchor))
                        .min_by(|&&a, &&b| {
                            let da = (a.0 - anchor.0).abs() + (a.1 - anchor.1).abs();
                            let db = (b.0 - anchor.0).abs() + (b.1 - anchor.1).abs();
                            da.total_cmp(&db)
                        })
                {
                    matches.push(closest);
                }
            }
            if matches.len() >= required {
                let mut xs: Vec<f64> = matches.iter().map(|m| m.0).collect();
                let mut ys: Vec<f64> = matches.iter().map(|m| m.1).collect();
                let mut ss: Vec<f64> = matches.iter().map(|m| m.2).collect();
                candidates.push((
                    matches.len(),
                    (
                        median_f64(&mut xs),
                        median_f64(&mut ys),
                        median_f64(&mut ss),
                    ),
                ));
            }
        }
    }

    let (votes, best) = candidates.iter().max_by(|a, b| a.0.cmp(&b.0)).copied()?;

    // Reject if a second equally persistent overlay exists elsewhere.
    let competing = candidates
        .iter()
        .any(|&(count, face)| (count as f64) >= (votes as f64) * 0.9 && !nearby(face, best));
    if competing {
        return None;
    }

    let (cx, cy, size) = best;
    let w = source_width.min((size * 3.2).round() as i32);
    let h = source_height.min((size * 2.2).round() as i32);
    let x = ((cx - w as f64 / 2.0).round() as i32).clamp(0, source_width - w);
    let y = ((cy - h as f64 * 0.43).round() as i32).clamp(0, source_height - h);

    Some(Rect {
        x,
        y,
        width: w,
        height: h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plan_without_roi_falls_back_to_full_vertical() {
        let layout = plan_gaming_split(1920, 1080, None, &GamingSplitConfig::default()).unwrap();
        assert_eq!(layout.camera, None);
        assert_eq!(layout.top_height, 0);
        assert_eq!(
            layout.game,
            Rect {
                x: 656,
                y: 0,
                width: 608,
                height: 1080
            }
        );
    }

    #[test]
    fn test_plan_with_roi_splits_camera_and_game() {
        let roi = Rect {
            x: 20,
            y: 40,
            width: 320,
            height: 240,
        };
        let layout =
            plan_gaming_split(1920, 1080, Some(roi), &GamingSplitConfig::default()).unwrap();
        assert!(layout.camera.is_some());
        assert_eq!(layout.top_height, 672);
        assert_eq!(
            layout.camera_target,
            Some(Rect {
                x: 0,
                y: 0,
                width: 1080,
                height: 672
            })
        );
    }

    #[test]
    fn test_plan_out_of_bounds_errors() {
        let roi = Rect {
            x: 1800,
            y: 0,
            width: 300,
            height: 200,
        };
        assert!(plan_gaming_split(1920, 1080, Some(roi), &GamingSplitConfig::default()).is_err());
    }

    #[test]
    fn test_side_windows_count() {
        let wins = side_windows(1920, 1080);
        assert_eq!(wins.len(), 6);
        assert!(wins.iter().all(|r| r.width > 0 && r.height > 0));
    }

    #[test]
    fn test_stable_facecam_finds_persistent_side_overlay() {
        let sample = vec![FaceSample {
            x: 60.0,
            y: 80.0,
            width: 100.0,
            height: 100.0,
        }];
        let frames = vec![sample; 5];
        let cam = stable_facecam(&frames, 1920, 1080).unwrap();
        assert!(cam.x < 300);
        assert_eq!(cam.width, 320);
        assert_eq!(cam.height, 220);
    }

    #[test]
    fn test_stable_facecam_rejects_competing_overlays() {
        let left = FaceSample {
            x: 60.0,
            y: 80.0,
            width: 100.0,
            height: 100.0,
        };
        let right = FaceSample {
            x: 1760.0,
            y: 80.0,
            width: 100.0,
            height: 100.0,
        };
        let frames = vec![vec![left, right]; 5];
        assert!(stable_facecam(&frames, 1920, 1080).is_none());
    }
}
