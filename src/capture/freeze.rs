//! One-shot "freeze frame" of the whole desktop for the interactive selector.
//!
//! The selector's layer-shell surfaces used to be fully transparent, so the desktop underneath
//! stayed live while the user was picking a mode / hovering a window / dragging a rectangle —
//! videos kept playing, animations kept moving. [`FrozenDesktop::capture`] grabs every output
//! once, right before the selector maps, and the per-monitor overlay paints its slice as an
//! opaque background. Selection chrome (dim veils, window highlight, region rectangle, mode
//! badge) is then composited on top of a still image.
//!
//! The buffers come from `zwlr_screencopy_frame_v1`, which hands back the output's
//! *framebuffer*: on a rotated output the pixels are still in the panel's orientation (see
//! [`OutputTransform`]). [`orient`] undoes that transform so each slice is in the same logical
//! orientation as the selector's surface.
//!
//! This module is toolkit-free on purpose: it may be used by the `--no-default-features`
//! build, which has no GTK. Turning the returned pixels into a `gdk::Texture` is the UI's job.

use std::sync::Arc;

use anyhow::Result;

use super::region::{OutputTransform, Rect};
use super::wlr::WlrCapturer;
use super::{CapturedImage, Capturer, PixelFormat, Selection};

/// Every output captured in one pass, keyed by the `Output` metadata on each image.
///
/// Slices are derived on demand and own a copy (orientation and alpha-forcing rewrite every
/// pixel), so the raw capture can be dropped as soon as the UI has uploaded its textures.
pub struct FrozenDesktop {
    images: Vec<CapturedImage>,
}

/// A tightly packed, upright RGBA/BGRA slice for one monitor, ready to be uploaded as a
/// `gdk::Texture` and painted across that monitor's layer surface.
#[derive(Clone)]
pub struct FrozenSlice {
    pub width: u32,
    pub height: u32,
    /// Bytes per row; always `width * 4` (padding from the capture stride is dropped).
    pub stride: u32,
    /// Premultiplied pixel bytes in the byte order named by `format`. Alpha is forced to
    /// opaque.
    pub pixels: Arc<[u8]>,
    pub format: PixelFormat,
}

impl FrozenDesktop {
    /// Capture every output once, without the cursor.
    ///
    /// Fails on compositors without `zwlr_screencopy_manager_v1`; callers treat that as
    /// "no freeze available" and fall back to the old live-desktop behaviour.
    pub async fn capture() -> Result<Self> {
        let capturer = WlrCapturer::new()?;
        let images = capturer.capture(Selection::Full, false).await?;
        Ok(Self { images })
    }

    /// `true` if the capture produced nothing (no outputs / all failed).
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Number of outputs held by this frame (one per monitor, normally).
    pub fn output_count(&self) -> usize {
        self.images.len()
    }

    /// The slice that belongs on the monitor identified by `connector` (a `wl_output` name
    /// such as `DP-1`, matching `gdk::Monitor::connector`) and laid out at `geometry` in
    /// compositor logical coordinates.
    ///
    /// Matching is deliberately belt-and-braces: connector names are authoritative, but GDK
    /// and the compositor can disagree on a name (or one side can leave it unset), so an
    /// output whose logical rectangle is exactly the monitor's geometry is accepted too.
    /// Returns `None` when nothing matches — the caller then keeps that monitor transparent
    /// instead of painting the wrong screen's pixels in the wrong place.
    pub fn slice_for(&self, connector: Option<&str>, geometry: Rect) -> Option<FrozenSlice> {
        let image = connector
            .and_then(|name| {
                self.images
                    .iter()
                    .find(|img| img.source.as_ref().is_some_and(|o| o.name == name))
            })
            .or_else(|| {
                self.images
                    .iter()
                    .find(|img| img.source.as_ref().is_some_and(|o| o.logical == geometry))
            })?;
        orient(image)
    }
}

/// Rotate/flip a captured framebuffer back into logical orientation and make it opaque.
///
/// The mapping is the inverse of the `wl_output` transform the compositor applied when it
/// rendered into that framebuffer — with the same convention grim uses when it untransforms
/// screencopy output (`_90` is counter-clockwise on screen, so the buffer is turned clockwise
/// back). Returns `None` if the buffer metadata is inconsistent (which should never happen for
/// a buffer this crate allocated itself).
pub fn orient(img: &CapturedImage) -> Option<FrozenSlice> {
    let (width, height) = (img.width as usize, img.height as usize);
    let stride = img.stride as usize;
    if width == 0 || height == 0 || stride < width * 4 || img.pixels.len() < stride * height {
        return None;
    }

    let transform = img
        .source
        .as_ref()
        .map_or(OutputTransform::Normal, |o| o.transform);
    let (dst_w, dst_h) = if transform.swaps_axes() {
        (height, width)
    } else {
        (width, height)
    };
    let dst_stride = dst_w * 4;
    let mut out = vec![0u8; dst_stride * dst_h];

    for y in 0..height {
        let src_row = &img.pixels[y * stride..y * stride + width * 4];
        for x in 0..width {
            let (dx, dy) = orient_coords(x, y, width, height, transform);
            let si = x * 4;
            let di = dy * dst_stride + dx * 4;
            out[di..di + 3].copy_from_slice(&src_row[si..si + 3]);
            // The screencopy format is XRGB/ARGB: the high byte is either padding or the
            // possibly-uninitialised alpha channel. Force it fully opaque — a transparent
            // freeze frame would let the live desktop show through again.
            out[di + 3] = 0xFF;
        }
    }

    Some(FrozenSlice {
        width: dst_w as u32,
        height: dst_h as u32,
        stride: dst_stride as u32,
        pixels: Arc::from(out.into_boxed_slice()),
        format: img.format,
    })
}

/// Destination pixel for framebuffer pixel `(x, y)` once the output transform is undone.
/// `width`/`height` are the *buffer's* dimensions. Each flipped transform and 180° is its own
/// inverse; 90° and 270° invert each other.
fn orient_coords(
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    transform: OutputTransform,
) -> (usize, usize) {
    match transform {
        OutputTransform::Normal => (x, y),
        OutputTransform::Rotate90 => (height - 1 - y, x),
        OutputTransform::Rotate180 => (width - 1 - x, height - 1 - y),
        OutputTransform::Rotate270 => (y, width - 1 - x),
        OutputTransform::Flipped => (width - 1 - x, y),
        OutputTransform::Flipped90 => (y, x),
        OutputTransform::Flipped180 => (x, height - 1 - y),
        OutputTransform::Flipped270 => (height - 1 - y, width - 1 - x),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pretty_assertions::assert_eq;
    use rstest::rstest;

    use super::*;
    use crate::capture::region::{Output, Rect};

    /// 3×2 buffer whose R channel holds 1..=6 and whose alpha is deliberately garbage (0x00),
    /// with four bytes of row padding to prove the stride is dropped.
    fn sample(transform: OutputTransform) -> CapturedImage {
        let mut pixels = Vec::new();
        for value in 1u8..=6 {
            pixels.extend_from_slice(&[value, 0x10 + value, 0x20 + value, 0x00]);
            if value == 3 || value == 6 {
                pixels.extend_from_slice(&[0xEE; 4]);
            }
        }
        CapturedImage {
            width: 3,
            height: 2,
            stride: 16,
            pixels: Arc::from(pixels.into_boxed_slice()),
            format: PixelFormat::Bgra,
            source: Some(Output {
                name: "DP-1".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    w: 3,
                    h: 2,
                },
                scale: 1,
                transform,
            }),
        }
    }

    /// R channel of each destination row, i.e. a readable picture of the orientation.
    fn grid(slice: &FrozenSlice) -> Vec<Vec<u8>> {
        (0..slice.height as usize)
            .map(|y| {
                (0..slice.width as usize)
                    .map(|x| slice.pixels[y * slice.stride as usize + x * 4])
                    .collect()
            })
            .collect()
    }

    #[test]
    fn sample_rows_are_padded_and_alpha_is_garbage() {
        let img = sample(OutputTransform::Normal);
        assert_eq!(img.pixels.len(), 32, "2 rows of 16 bytes");
        assert_eq!(
            img.pixels[3], 0x00,
            "alpha byte is uninitialised in the fixture"
        );
    }

    #[rstest]
    #[case(OutputTransform::Normal, vec![vec![1, 2, 3], vec![4, 5, 6]])]
    #[case(OutputTransform::Rotate90, vec![vec![4, 1], vec![5, 2], vec![6, 3]])]
    #[case(OutputTransform::Rotate180, vec![vec![6, 5, 4], vec![3, 2, 1]])]
    #[case(OutputTransform::Rotate270, vec![vec![3, 6], vec![2, 5], vec![1, 4]])]
    #[case(OutputTransform::Flipped, vec![vec![3, 2, 1], vec![6, 5, 4]])]
    #[case(OutputTransform::Flipped90, vec![vec![1, 4], vec![2, 5], vec![3, 6]])]
    #[case(OutputTransform::Flipped180, vec![vec![4, 5, 6], vec![1, 2, 3]])]
    #[case(OutputTransform::Flipped270, vec![vec![6, 3], vec![5, 2], vec![4, 1]])]
    fn orient_undoes_every_output_transform(
        #[case] transform: OutputTransform,
        #[case] expected: Vec<Vec<u8>>,
    ) {
        let slice = orient(&sample(transform)).expect("valid buffer");
        assert_eq!(grid(&slice), expected, "{transform:?}");

        let (w, h) = (slice.width, slice.height);
        assert_eq!(
            (w, h),
            if transform.swaps_axes() {
                (2, 3)
            } else {
                (3, 2)
            },
            "{transform:?} swaps the axes only for quarter turns"
        );
        assert_eq!(
            slice.stride,
            w * 4,
            "{transform:?} leaves tightly packed rows"
        );
    }

    #[test]
    fn orient_forces_every_pixel_opaque() {
        let slice = orient(&sample(OutputTransform::Rotate90)).expect("valid buffer");
        assert!(
            slice
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 0xFF),
            "a transparent freeze frame would show the live desktop through the overlay"
        );
    }

    #[test]
    fn orient_keeps_the_colour_channels_in_order() {
        let slice = orient(&sample(OutputTransform::Normal)).expect("valid buffer");
        assert_eq!(&slice.pixels[0..4], &[1, 0x11, 0x21, 0xFF]);
    }

    #[test]
    fn orient_rejects_a_buffer_shorter_than_its_stride() {
        let mut img = sample(OutputTransform::Normal);
        img.pixels = Arc::from(vec![0u8; 8].into_boxed_slice());
        assert!(orient(&img).is_none());
    }

    fn desktop() -> FrozenDesktop {
        FrozenDesktop {
            images: vec![sample(OutputTransform::Normal), {
                let mut img = sample(OutputTransform::Rotate90);
                img.source = Some(Output {
                    name: "HDMI-A-1".into(),
                    logical: Rect {
                        x: 3,
                        y: 0,
                        w: 2,
                        h: 3,
                    },
                    scale: 1,
                    transform: OutputTransform::Rotate90,
                });
                img
            }],
        }
    }

    #[test]
    fn slice_for_prefers_the_connector_name() {
        let desktop = desktop();
        let slice = desktop
            .slice_for(
                Some("HDMI-A-1"),
                Rect {
                    x: 3,
                    y: 0,
                    w: 2,
                    h: 3,
                },
            )
            .expect("a slice");
        // The rotated output, rotated back upright: 2×3 in logical space.
        assert_eq!((slice.width, slice.height), (2, 3));
    }

    #[test]
    fn slice_for_falls_back_to_the_logical_geometry() {
        let desktop = desktop();
        let slice = desktop
            .slice_for(
                None,
                Rect {
                    x: 0,
                    y: 0,
                    w: 3,
                    h: 2,
                },
            )
            .expect("a slice");
        assert_eq!((slice.width, slice.height), (3, 2));
    }

    #[test]
    fn slice_for_returns_none_when_no_output_matches() {
        let desktop = desktop();
        assert!(
            desktop
                .slice_for(
                    Some("eDP-9"),
                    Rect {
                        x: 90,
                        y: 0,
                        w: 3,
                        h: 2
                    }
                )
                .is_none(),
            "an unknown monitor must stay transparent, not show the wrong screen"
        );
    }

    #[test]
    fn is_empty_reflects_the_capture() {
        assert!(FrozenDesktop { images: vec![] }.is_empty());
        assert!(!desktop().is_empty());
    }
}
