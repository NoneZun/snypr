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
//!
//! How long the selector *waits* is bounded by [`FREEZE_CAPTURE_TIMEOUT`]: a hung screencopy
//! frame or an output that never answers must not delay the selector (the user pressed a
//! shortcut and expects chrome within a frame or two). Timing out simply means "no frozen
//! frame", i.e. the historical live-desktop background. The bound covers grab *and*
//! orientation, but it only stops the waiting: work already handed to a blocking thread keeps
//! running in the background, bounded by `wlr::FREEZE_FRAME_TIMEOUT`. Individual
//! outputs are also best-effort: one broken monitor is left unfrozen, it does not take every
//! other monitor down with it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use super::region::{Output, OutputTransform, Rect};
use super::wlr::WlrCapturer;
use super::{CapturedImage, PixelFormat, Selection};

/// Upper bound on how long the selector waits for grab + orient. `zwlr_screencopy` normally
/// answers in well under 100 ms; this is generous enough for a slow multi-monitor round trip
/// while staying below the ~300 ms latency budget for the selector to appear. Orientation is
/// awaited inside the same budget, so the total delay really is bounded.
/// `SNYPR_FREEZE_TIMEOUT_MS` overrides it.
pub const FREEZE_CAPTURE_TIMEOUT: Duration = Duration::from_millis(300);

/// `false` when `SNYPR_FREEZE=0` (or `false`/`no`/`off`) asks for the historical live-desktop
/// selector background. Read once per selector session, not cached, so it stays testable.
pub fn freeze_enabled() -> bool {
    match std::env::var("SNYPR_FREEZE") {
        Ok(value) => parse_freeze_switch(&value),
        Err(_) => true,
    }
}

/// Interprets the `SNYPR_FREEZE` value. Split out so the spellings are testable without
/// mutating the process environment.
fn parse_freeze_switch(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn freeze_timeout() -> Duration {
    std::env::var("SNYPR_FREEZE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(FREEZE_CAPTURE_TIMEOUT)
}

/// Every output captured in one pass, already oriented, keyed by the `Output` metadata of the
/// slice it came from.
///
/// Orientation (the expensive per-pixel pass) happens on a blocking worker inside
/// [`FrozenDesktop::capture`], never on the GTK main thread: the UI only has to match a slice
/// to a monitor and hand its bytes to `gdk::MemoryTexture`.
pub struct FrozenDesktop {
    slices: Vec<FrozenSlice>,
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
    /// opaque. `Arc` so handing it to `glib::Bytes::from_owned` never copies the image.
    pub pixels: Arc<[u8]>,
    pub format: PixelFormat,
    /// The output this slice was captured from (connector name, logical rect, scale,
    /// transform). Used to match the slice to a monitor.
    pub source: Option<Output>,
}

impl FrozenDesktop {
    /// Capture every output once, without the cursor, and orient the slices off-thread.
    ///
    /// Fails on compositors without `zwlr_screencopy_manager_v1`, when the capture exceeds
    /// [`FREEZE_CAPTURE_TIMEOUT`], or when no output produced a usable frame; callers treat
    /// that as "no freeze available" and fall back to the old live-desktop behaviour.
    pub async fn capture() -> Result<Self> {
        let started = Instant::now();
        let timeout = freeze_timeout();
        let slices = match tokio::time::timeout(timeout, Self::grab_and_orient()).await {
            Ok(result) => result?,
            Err(_) => {
                tracing::warn!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    timeout_ms = timeout.as_millis() as u64,
                    "freeze: desktop capture timed out; selector background stays live"
                );
                bail!(
                    "freeze capture exceeded {} ms; selector background stays live",
                    timeout.as_millis()
                );
            }
        };

        if slices.is_empty() {
            bail!("freeze: no output produced a usable still frame");
        }
        tracing::debug!(
            outputs = slices.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "freeze: captured selector background"
        );
        Ok(Self { slices })
    }

    /// Grab every output, then orient the batch off-thread, both inside the caller's timeout.
    ///
    /// Orientation rewrites every pixel, so it stays off the GTK main thread. Consuming the
    /// capture frees each raw image as soon as its slice exists, but the finished slices
    /// accumulate: the transient peak is the raw frames still queued *plus* every slice built
    /// so far — two full frames for a single monitor, N+1 for N monitors.
    async fn grab_and_orient() -> Result<Vec<FrozenSlice>> {
        let images = Self::grab().await?;
        tokio::task::spawn_blocking(move || {
            images
                .into_iter()
                .filter_map(|img| orient(&img))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|err| anyhow!("freeze orientation task panicked: {err}"))
    }

    async fn grab() -> Result<Vec<CapturedImage>> {
        let capturer = WlrCapturer::new()?;
        // Best-effort per output: a failing monitor is skipped, never fatal for the batch.
        // The frame waits use the shorter freeze-specific screencopy timeout so a capture
        // abandoned by the outer timeout above cannot pin the SHM pool for 2 × 5 s.
        capturer.capture_best_effort(Selection::Full, false).await
    }

    /// `true` if the capture produced nothing (no outputs / all failed).
    pub fn is_empty(&self) -> bool {
        self.slices.is_empty()
    }

    /// Number of outputs held by this frame (one per monitor, normally).
    pub fn output_count(&self) -> usize {
        self.slices.len()
    }

    /// The slice that belongs on the monitor identified by `connector` (a `wl_output` name
    /// such as `DP-1`, matching `gdk::Monitor::connector`) and laid out at `geometry` in
    /// compositor logical coordinates.
    ///
    /// Matching is deliberately belt-and-braces: connector names are authoritative, but GDK
    /// and the compositor can disagree on a name (or one side can leave it unset), so an
    /// output whose logical rectangle is exactly the monitor's geometry is accepted too.
    ///
    /// A name is only trusted when it is *unique*: compositors that never name an output get
    /// [`super::wlr`]'s placeholder for every one of them (`"unknown"`), and blindly taking
    /// the first hit would paint monitor A's pixels on monitor B. Duplicate name hits are
    /// therefore disambiguated by exact logical geometry; a geometry match must be unique too.
    ///
    /// Returns `None` when nothing matches — the caller then paints that monitor's opaque
    /// backdrop instead of the wrong screen's pixels.
    pub fn slice_for(&self, connector: Option<&str>, geometry: Rect) -> Option<&FrozenSlice> {
        if let Some(name) = connector {
            let mut named = self
                .slices
                .iter()
                .filter(|slice| slice.source.as_ref().is_some_and(|o| o.name == name));
            if let Some(first) = named.next() {
                if named.next().is_none() {
                    if first.source.as_ref().is_some_and(|o| o.logical != geometry) {
                        tracing::debug!(
                            monitor = name,
                            ?geometry,
                            "freeze: connector name matched but logical geometry differs; trusting the unique name"
                        );
                    }
                    return Some(first);
                }
                tracing::debug!(
                    monitor = name,
                    "freeze: connector name is not unique; falling back to logical geometry"
                );
            }
        }

        let mut positional = self
            .slices
            .iter()
            .filter(|slice| slice.source.as_ref().is_some_and(|o| o.logical == geometry));
        let first = positional.next()?;
        positional.next().is_none().then_some(first)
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

    let mut transform = img
        .source
        .as_ref()
        .map_or(OutputTransform::Normal, |o| o.transform);

    // Self-check: some compositors hand back an already-upright buffer (they burnt the
    // transform into the framebuffer) and still announce the transform. Only *override* the
    // announcement when the unrotated buffer is an exact match for the size the output should
    // have and rotating it would not be. A "pick the smaller error" comparison is wrong here:
    // with stale or asymmetric logical geometry both candidates carry a non-zero error, and
    // the smaller one can easily be the unrotated reading of a genuinely rotated buffer.
    // Fractional scaling makes `logical × ceil(scale)` approximate too, so an inexact fit
    // simply leaves the announced transform in place. An exact tie (e.g. a square buffer)
    // also keeps the announcement — there is no evidence either way.
    if let Some(expected) = expected_pixels(img.source.as_ref()) {
        let rotated = if transform.swaps_axes() {
            (height, width)
        } else {
            (width, height)
        };
        let exact_upright = expected.0 != expected.1
            && dimension_error((width, height), expected) == 0
            && dimension_error(rotated, expected) != 0;
        let orientation_disagrees = expected.0 != expected.1
            && transform.swaps_axes()
            && width != height
            && ((width > height && expected.0 < expected.1)
                || (width < height && expected.0 > expected.1))
            && !((rotated.0 > rotated.1 && expected.0 < expected.1)
                || (rotated.0 < rotated.1 && expected.0 > expected.1));
        if exact_upright || orientation_disagrees
        {
            tracing::debug!(
                buffer = ?(width, height),
                expected = ?expected,
                transform = ?transform,
                exact_upright,
                orientation_disagrees,
                "freeze: buffer is already upright; ignoring the announced transform"
            );
            transform = OutputTransform::Normal;
        }
    }

    let (dst_w, dst_h) = if transform.swaps_axes() {
        (height, width)
    } else {
        (width, height)
    };
    let dst_stride = dst_w * 4;
    let mut out = vec![0u8; dst_stride * dst_h];

    match transform {
        // Fast path: an unrotated buffer is a straight row-by-row copy (dropping the capture
        // stride's padding). A single memcpy-ish pass instead of a per-pixel match, which is
        // what made 2 × 1440p freezes noticeable on the main thread before; force alpha = 0xFF
        // inline to avoid a second full-buffer sweep.
        OutputTransform::Normal => {
            for y in 0..height {
                let src_row = &img.pixels[y * stride..y * stride + width * 4];
                let dst_row = &mut out[y * dst_stride..y * dst_stride + width * 4];
                dst_row.copy_from_slice(src_row);
                for pixel in dst_row.as_chunks_mut::<4>().0 {
                    pixel[3] = 0xFF;
                }
            }
        }
        _ => {
            for y in 0..height {
                let src_row = &img.pixels[y * stride..y * stride + width * 4];
                for x in 0..width {
                    let (dx, dy) = orient_coords(x, y, width, height, transform);
                    let si = x * 4;
                    let di = dy * dst_stride + dx * 4;
                    out[di..di + 3].copy_from_slice(&src_row[si..si + 3]);
                    out[di + 3] = 0xFF;
                }
            }
        }
    }

    Some(FrozenSlice {
        width: dst_w as u32,
        height: dst_h as u32,
        stride: dst_stride as u32,
        pixels: Arc::from(out.into_boxed_slice()),
        format: img.format,
        source: img.source.clone(),
    })
}

/// Physical pixel size an output should have, from its logical rect and scale. `None` when the
/// compositor reported no usable geometry (zero-sized logical rect).
fn expected_pixels(source: Option<&Output>) -> Option<(u64, u64)> {
    let output = source?;
    if output.logical.w == 0 || output.logical.h == 0 {
        return None;
    }
    let scale = output.scale.max(1) as u64;
    Some((
        output.logical.w as u64 * scale,
        output.logical.h as u64 * scale,
    ))
}

/// How far a candidate result is from the expected size, as the sum of absolute differences on
/// both axes (cheap, and exact at zero for integral scaling).
fn dimension_error((w, h): (usize, usize), (expected_w, expected_h): (u64, u64)) -> u64 {
    (w as u64).abs_diff(expected_w) + (h as u64).abs_diff(expected_h)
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
                // Logical space is the *displayed* orientation, so a quarter turn swaps the
                // axes: the fixture stays self-consistent and the orient self-check keeps
                // the announced transform instead of degrading to "unrotated".
                logical: if transform.swaps_axes() {
                    Rect {
                        x: 0,
                        y: 0,
                        w: 2,
                        h: 3,
                    }
                } else {
                    Rect {
                        x: 0,
                        y: 0,
                        w: 3,
                        h: 2,
                    }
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
        let rotated = {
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
        };
        FrozenDesktop {
            slices: vec![
                orient(&sample(OutputTransform::Normal)).expect("upright buffer"),
                orient(&rotated).expect("rotated buffer"),
            ],
        }
    }

    #[test]
    fn orient_trusts_an_upright_buffer_over_a_stale_transform() {
        // Some compositors bake the transform into the framebuffer and still announce it.
        // 2×3 buffer, 2×3 logical output: "rotate 90" would produce 3×2 and be wrong.
        let mut img = sample(OutputTransform::Rotate90);
        img.width = 2;
        img.height = 3;
        img.stride = 8;
        let mut pixels = Vec::new();
        for value in 1u8..=6 {
            pixels.extend_from_slice(&[value, value, value, 0x00]);
        }
        img.pixels = Arc::from(pixels.into_boxed_slice());
        img.source = Some(Output {
            name: "eDP-1".into(),
            logical: Rect {
                x: 0,
                y: 0,
                w: 2,
                h: 3,
            },
            scale: 1,
            transform: OutputTransform::Rotate90,
        });

        let slice = orient(&img).expect("valid buffer");
        assert_eq!((slice.width, slice.height), (2, 3));
        assert_eq!(grid(&slice), vec![vec![1, 2], vec![3, 4], vec![5, 6]]);
    }

    #[test]
    fn orient_keeps_the_transform_when_only_an_inexact_fit_would_drop_it() {
        // Stale/asymmetric logical geometry: the output claims 4×2 while its buffer really is
        // a rotated 4×3. Neither candidate matches exactly — unrotated (4×3) is off by 1,
        // rotated (3×4) by 3 — so the old "pick the smaller error" rule would leave a
        // genuinely rotated screen sideways. Only an exact unrotated fit may override the
        // announced transform.
        let mut img = CapturedImage {
            width: 4,
            height: 3,
            stride: 16,
            pixels: Arc::from(Vec::new().into_boxed_slice()),
            format: PixelFormat::Bgra,
            source: Some(Output {
                name: "DP-1".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 2,
                },
                scale: 1,
                transform: OutputTransform::Rotate90,
            }),
        };
        let mut pixels = Vec::new();
        for value in 1u8..=12 {
            pixels.extend_from_slice(&[value, value, value, 0x00]);
        }
        img.pixels = Arc::from(pixels.into_boxed_slice());

        let slice = orient(&img).expect("valid buffer");
        assert_eq!(
            (slice.width, slice.height),
            (3, 4),
            "an inexact geometry fit must not count as evidence that the buffer is upright"
        );
        assert_eq!(
            grid(&slice),
            vec![
                vec![9, 5, 1],
                vec![10, 6, 2],
                vec![11, 7, 3],
                vec![12, 8, 4],
            ]
        );
    }

    #[test]
    fn slice_for_disambiguates_duplicate_unnamed_outputs_by_geometry() {
        // Both plates were never named, so both carry the `"unknown"` placeholder.
        let unnamed = |x: i32| {
            let mut img = sample(OutputTransform::Normal);
            img.source = Some(Output {
                name: "unknown".into(),
                logical: Rect {
                    x,
                    y: 0,
                    w: 3,
                    h: 2,
                },
                scale: 1,
                transform: OutputTransform::Normal,
            });
            orient(&img).expect("valid buffer")
        };
        let desktop = FrozenDesktop {
            slices: vec![unnamed(0), unnamed(50)],
        };

        let right = desktop
            .slice_for(
                Some("unknown"),
                Rect {
                    x: 50,
                    y: 0,
                    w: 3,
                    h: 2,
                },
            )
            .expect("the unique geometric match");
        assert_eq!(right.source.as_ref().map(|o| o.logical.x), Some(50));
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
    fn slice_for_prefers_the_connector_name_over_geometry() {
        let desktop = desktop();
        let slice = desktop
            .slice_for(
                Some("HDMI-A-1"),
                Rect {
                    x: 0,
                    y: 0,
                    w: 3,
                    h: 2,
                },
            )
            .expect("a slice");
        // Name wins even though the geometry belongs to the other output.
        assert_eq!((slice.width, slice.height), (2, 3));
    }

    #[test]
    fn slice_for_returns_no_slice_for_ambiguous_geometry() {
        // Two outputs with the same logical rect (a compositor bug, but cheap to guard):
        // painting either would be a coin flip, so the caller gets the opaque backdrop.
        let mut desktop = desktop();
        let mut twin = desktop.slices[0].clone();
        twin.source.as_mut().expect("source").name = "DP-2".into();
        desktop.slices.push(twin);
        assert!(
            desktop
                .slice_for(
                    None,
                    Rect {
                        x: 0,
                        y: 0,
                        w: 3,
                        h: 2
                    }
                )
                .is_none()
        );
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
        assert!(FrozenDesktop { slices: Vec::new() }.is_empty());
        assert!(!desktop().is_empty());
    }

    /// Serialises the tests below that read or write `SNYPR_FREEZE`: `cargo test` runs tests
    /// as threads in one process (nextest gives each its own), so the lock plus the restoring
    /// guard keep them from seeing each other's value.
    static FREEZE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Sets `SNYPR_FREEZE` for the guard's lifetime and restores the previous value on drop,
    /// holding [`FREEZE_ENV_LOCK`] from construction until after the restore.
    struct FreezeEnv {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl FreezeEnv {
        fn set(value: Option<&str>) -> Self {
            let lock = FREEZE_ENV_LOCK
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let previous = std::env::var_os("SNYPR_FREEZE");
            unsafe {
                match value {
                    Some(v) => std::env::set_var("SNYPR_FREEZE", v),
                    None => std::env::remove_var("SNYPR_FREEZE"),
                }
            }
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for FreezeEnv {
        fn drop(&mut self) {
            // `Drop::drop` runs before the fields, so `_lock` is still held here.
            unsafe {
                match &self.previous {
                    Some(v) => std::env::set_var("SNYPR_FREEZE", v),
                    None => std::env::remove_var("SNYPR_FREEZE"),
                }
            }
        }
    }

    #[test]
    fn freeze_is_enabled_by_default() {
        // Clear the variable first: the environment is shared, so a `SNYPR_FREEZE=0`
        // exported by whoever runs the suite must not turn this test red.
        let _env = FreezeEnv::set(None);
        assert!(freeze_enabled());
    }

    #[test]
    fn freeze_is_disabled_by_an_exported_switch() {
        let _env = FreezeEnv::set(Some("0"));
        assert!(!freeze_enabled(), "SNYPR_FREEZE=0 must disable the freeze");
    }

    #[rstest]
    #[case("0", false)]
    #[case("false", false)]
    #[case(" off ", false)]
    #[case("1", true)]
    #[case("yes", true)]
    fn freeze_switch_parses_common_spellings(#[case] value: &str, #[case] expected: bool) {
        assert_eq!(parse_freeze_switch(value), expected, "value {value:?}");
    }
}
