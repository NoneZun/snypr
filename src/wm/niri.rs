//! Niri IPC backend (active window, window list, focused output).
//!
//! Connects to Niri's IPC socket (`$NIRI_SOCKET`) and speaks its JSON-line protocol: write one
//! JSON request encoded on a single line + `\n`, read one JSON reply on a single line,
//! `{"Ok": <Response>}` / `{"Err": "<message>"}`. See
//! <https://github.com/niri-wm/niri/wiki/IPC>.
//!
//! Niri's `Windows`/`FocusedWindow` responses carry no absolute on-screen rect — only a tile
//! position *relative to the current view of the window's workspace*
//! (`layout.tile_pos_in_workspace_view`) and a tile size (`layout.tile_size`). Resolving an
//! absolute logical-pixel rect requires combining three requests: the window's `workspace_id`
//! (`Windows`/`FocusedWindow`) → that workspace's `output` name (`Workspaces`) → that output's
//! logical position (`Outputs`). [`resolve_rect`] does this; it returns `None` for the position
//! when any piece is missing (e.g. the window isn't currently in its workspace's view).
//!
//! Window lists are additionally scoped to the *visible workspaces*: the one workspace each
//! output is currently displaying, which Niri marks `is_active`. The frozen frame covers every
//! output and shows, on each of them, that output's active workspace — so exactly those windows
//! are valid click targets. `tile_pos_in_workspace_view` is relative to the window's own
//! workspace view, so a window on a workspace nobody is displaying resolves to coordinates that
//! routinely coincide with (or overlap) a visible desktop — especially when two workspaces live
//! on the same output, or when the second output starts at a different offset than the window's
//! tile position. Highlighting such a window would outline somebody else's pixels, and committing
//! it would crop the live desktop at the wrong rectangle. [`visible_workspace_ids`] collects the
//! workspaces on screen; [`clients`] drops everything else.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{oneshot, watch};

use super::{ActiveWindow, WmBackend, WmWindow};

/// Niri [`WmBackend`] implementation.
pub struct Niri;

#[async_trait::async_trait]
impl WmBackend for Niri {
    fn name(&self) -> &'static str {
        "Niri"
    }

    fn socket_path(&self) -> Result<PathBuf> {
        socket_path()
    }

    async fn active_window(&self) -> Result<ActiveWindow> {
        active_window().await
    }

    async fn clients(&self) -> Result<Vec<WmWindow>> {
        clients().await
    }

    async fn focused_output(&self) -> Result<String> {
        focused_output().await
    }

    fn subscribe_focus(
        &self,
        handle: &tokio::runtime::Handle,
        shutdown: oneshot::Receiver<()>,
    ) -> watch::Receiver<Option<String>> {
        subscribe_focus(handle, shutdown)
    }
}

// ---- Wire protocol types ---------------------------------------------------------------

#[derive(Debug, Serialize)]
enum Request {
    FocusedWindow,
    FocusedOutput,
    Windows,
    Outputs,
    Workspaces,
    EventStream,
}

#[derive(Debug, Deserialize)]
enum Reply {
    Ok(Response),
    Err(String),
}

#[derive(Debug, Deserialize)]
enum Response {
    Handled,
    FocusedWindow(Option<WindowRaw>),
    FocusedOutput(Option<OutputRaw>),
    Windows(Vec<WindowRaw>),
    Outputs(HashMap<String, OutputRaw>),
    Workspaces(Vec<WorkspaceRaw>),
}

#[derive(Debug, Deserialize)]
struct WindowRaw {
    id: u64,
    title: Option<String>,
    app_id: Option<String>,
    workspace_id: Option<u64>,
    #[serde(default)]
    is_floating: bool,
    #[serde(default)]
    is_focused: bool,
    layout: WindowLayoutRaw,
}

#[derive(Debug, Deserialize)]
struct WindowLayoutRaw {
    tile_size: (f64, f64),
    tile_pos_in_workspace_view: Option<(f64, f64)>,
}

#[derive(Debug, Deserialize)]
struct WorkspaceRaw {
    id: u64,
    output: Option<String>,
    /// Set on the workspace its output is currently displaying, on every output — so the set of
    /// active workspaces is what a still frame covering all outputs shows. Older/partial replies
    /// omit it, hence `serde(default)` (see [`visible_workspace_ids`]).
    #[serde(default)]
    is_active: bool,
}

#[derive(Debug, Deserialize)]
struct OutputRaw {
    name: String,
    logical: Option<LogicalOutputRaw>,
}

#[derive(Debug, Deserialize)]
struct LogicalOutputRaw {
    x: i32,
    y: i32,
    /// Logical size of the output. `0` when the reply doesn't carry it (older Niri), which
    /// simply disables the clipping in [`resolve_rect`].
    #[serde(default, rename = "width")]
    w: u32,
    #[serde(default, rename = "height")]
    h: u32,
}

/// Resolve the Niri IPC socket path from `$NIRI_SOCKET`.
fn socket_path() -> Result<PathBuf> {
    std::env::var_os("NIRI_SOCKET")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("{}", crate::i18n::fl!("error-not-under-niri")))
}

/// Send `request` over a fresh connection and return the decoded `Response`.
async fn query(request: &Request) -> Result<Response> {
    let path = socket_path().context("locating Niri IPC socket")?;
    let fut = async {
        let mut stream = UnixStream::connect(&path)
            .await
            .with_context(|| format!("connecting to Niri IPC at {}", path.display()))?;
        let mut payload = serde_json::to_vec(request).context("encoding Niri IPC request")?;
        payload.push(b'\n');
        stream
            .write_all(&payload)
            .await
            .context("writing Niri IPC request")?;
        stream
            .shutdown()
            .await
            .context("closing Niri IPC write side")?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .context("reading Niri IPC response")?;
        let reply: Reply = serde_json::from_str(line.trim_end())
            .with_context(|| format!("parsing Niri IPC response: {line}"))?;
        match reply {
            Reply::Ok(response) => Ok(response),
            Reply::Err(message) => bail!("Niri IPC request failed: {message}"),
        }
    };
    tokio::time::timeout(std::time::Duration::from_millis(250), fut)
        .await
        .with_context(|| format!("Niri IPC request timed out after 250ms at {}", path.display()))?
}

async fn request_focused_window() -> Result<Option<WindowRaw>> {
    match query(&Request::FocusedWindow).await? {
        Response::FocusedWindow(w) => Ok(w),
        other => bail!("unexpected Niri IPC response to FocusedWindow: {other:?}"),
    }
}

async fn request_focused_output_raw() -> Result<Option<OutputRaw>> {
    match query(&Request::FocusedOutput).await? {
        Response::FocusedOutput(o) => Ok(o),
        other => bail!("unexpected Niri IPC response to FocusedOutput: {other:?}"),
    }
}

async fn request_windows() -> Result<Vec<WindowRaw>> {
    match query(&Request::Windows).await? {
        Response::Windows(w) => Ok(w),
        other => bail!("unexpected Niri IPC response to Windows: {other:?}"),
    }
}

async fn request_workspaces() -> Result<Vec<WorkspaceRaw>> {
    match query(&Request::Workspaces).await? {
        Response::Workspaces(w) => Ok(w),
        other => bail!("unexpected Niri IPC response to Workspaces: {other:?}"),
    }
}

async fn request_outputs() -> Result<HashMap<String, OutputRaw>> {
    match query(&Request::Outputs).await? {
        Response::Outputs(o) => Ok(o),
        other => bail!("unexpected Niri IPC response to Outputs: {other:?}"),
    }
}

/// The ids of every workspace currently on screen: one per output, the one that output displays.
///
/// Niri sets `is_active` on the workspace its output is displaying, on every output — not just
/// the focused one. That is the right scope for Window mode, because the frozen frame is grabbed
/// per output and each output's frame shows its own active workspace; anything else is off
/// screen and has no pixels to highlight or crop.
///
/// Returns `None` when no workspace is marked active (empty reply, transitional state, or a Niri
/// build that doesn't report the flag); callers then keep the list un-scoped rather than emptying
/// it.
fn visible_workspace_ids(workspaces: &[WorkspaceRaw]) -> Option<HashSet<u64>> {
    let ids: HashSet<u64> = workspaces
        .iter()
        .filter(|w| w.is_active)
        .map(|w| w.id)
        .collect();
    (!ids.is_empty()).then_some(ids)
}

/// Map each workspace id to its output name (workspaces with no output, e.g. because no
/// outputs are connected, are omitted).
fn workspace_outputs(workspaces: &[WorkspaceRaw]) -> HashMap<u64, String> {
    workspaces
        .iter()
        .filter_map(|w| w.output.clone().map(|o| (w.id, o)))
        .collect()
}

/// `(at, size, offscreen)`, matching [`WmWindow`]/[`ActiveWindow`]'s own geometry fields plus
/// whether the window's resolved rect had an empty intersection with its output.
type ResolvedGeometry = (Option<(i32, i32)>, Option<(u32, u32)>, bool);

/// Resolve a window's absolute logical-pixel rect from its tile layout and its workspace's
/// output. The tile size is always known (Niri reports it unconditionally), but the position
/// is `None` when either piece needed to place it absolutely is missing: the window isn't
/// currently in its workspace's view, its workspace has no output, or the output has no
/// logical geometry.
///
/// The resolved rect is clipped to the output's logical rect, mirroring what the compositor
/// actually renders (and what [`super::hyprland`] does for tiled windows): a window can be
/// larger than the screen it is on, and without clipping the highlight would spill onto a
/// neighbouring monitor and a crop would pull in that monitor's content — pixels that belong
/// to another workspace entirely.
fn resolve_rect(
    layout: &WindowLayoutRaw,
    output_name: Option<&str>,
    outputs: &HashMap<String, OutputRaw>,
) -> ResolvedGeometry {
    let size = (
        layout.tile_size.0.round().max(0.0) as u32,
        layout.tile_size.1.round().max(0.0) as u32,
    );
    let (Some((vx, vy)), Some(name)) = (layout.tile_pos_in_workspace_view, output_name) else {
        return (None, Some(size), false);
    };
    let Some(logical) = outputs.get(name).and_then(|o| o.logical.as_ref()) else {
        return (None, Some(size), false);
    };
    let at = (vx.round() as i32 + logical.x, vy.round() as i32 + logical.y);
    match clip_to_output((at.0, at.1, size.0, size.1), logical) {
        Some((x, y, w, h)) => (Some((x, y)), Some((w, h)), false),
        None => (Some(at), Some(size), true),
    }
}

/// Intersect `(x, y, w, h)` — a window rect in compositor logical coordinates — with the
/// output it lives on, so a window never extends past the monitor it is rendered on.
///
/// Falls back to the unclipped rect only when the output lacks usable geometry; returns `None`
/// when the intersection is empty so off-screen windows do not spill onto neighbouring outputs.
fn clip_to_output(
    rect: (i32, i32, u32, u32),
    output: &LogicalOutputRaw,
) -> Option<(i32, i32, u32, u32)> {
    let (x, y, w, h) = rect;
    if output.w == 0 || output.h == 0 {
        return Some(rect);
    }
    let left = x.max(output.x);
    let top = y.max(output.y);
    let right = (x + w as i32).min(output.x + output.w as i32);
    let bottom = (y + h as i32).min(output.y + output.h as i32);
    if right <= left || bottom <= top {
        return None;
    }
    Some((left, top, (right - left) as u32, (bottom - top) as u32))
}

async fn active_window() -> Result<ActiveWindow> {
    let window = request_focused_window()
        .await?
        .ok_or_else(|| anyhow!("{}", crate::i18n::fl!("error-no-active-window")))?;
    let (workspaces, outputs) = tokio::try_join!(request_workspaces(), request_outputs())?;
    let ws_outputs = workspace_outputs(&workspaces);
    let output_name = window
        .workspace_id
        .and_then(|id| ws_outputs.get(&id))
        .cloned();
    let (at, size, offscreen) = resolve_rect(&window.layout, output_name.as_deref(), &outputs);
    let (at, size) = if offscreen {
        (None, Some((0, 0)))
    } else {
        (at, size)
    };
    Ok(ActiveWindow {
        title: window.title.unwrap_or_default(),
        class: window.app_id.unwrap_or_default(),
        at,
        size,
        monitor: output_name.unwrap_or_default(),
    })
}

/// List the Niri windows that may be picked in Window mode: those on a workspace some output is
/// currently displaying.
///
/// Order is whatever Niri's `Windows` response returns (no documented z-order guarantee) — a
/// best-effort limitation, same as Sway's.
///
/// Scoping to the visible workspaces is what keeps the selector honest, because its still frame
/// shows each output's active workspace and nothing else: another workspace's window has a tile
/// position that resolves to plausible-looking coordinates on a visible desktop (see the module
/// docs), and picking it would highlight and crop the wrong pixels. Windows Niri reports without
/// a `workspace_id` (floating/overview/transitional states) are dropped for the same reason —
/// they cannot be attributed to what is on screen. If the visible set can't be identified at all
/// (empty or failing `Workspaces` reply, nothing marked active), the list is kept un-scoped
/// instead of emptied, so a degraded IPC reply never silently disables Window mode;
/// geometry-less windows are still marked `hidden` in that case.
async fn clients() -> Result<Vec<WmWindow>> {
    let (windows, workspaces_res, outputs) = tokio::try_join!(
        request_windows(),
        async { Ok::<_, anyhow::Error>(request_workspaces().await) },
        request_outputs(),
    )?;
    // Best-effort: without the workspace list nothing can be scoped (nor placed on an output),
    // but the window list itself is still worth returning. Callers treat unplaceable windows as
    // `hidden`, so a failing `Workspaces` reply degrades to "nothing to click" rather than to an
    // error that takes Window mode down entirely.
    let workspaces = match workspaces_res {
        Ok(workspaces) => workspaces,
        Err(err) => {
            tracing::debug!(error = %err, "Niri: workspace list unavailable while listing windows");
            Vec::new()
        }
    };
    let visible_workspaces = visible_workspace_ids(&workspaces);
    let ws_outputs = workspace_outputs(&workspaces);

    let mut ordered_windows = windows;
    ordered_windows.sort_by(|a, b| {
        b.is_floating
            .cmp(&a.is_floating)
            .then_with(|| b.is_focused.cmp(&a.is_focused))
    });

    let mut kept = Vec::with_capacity(ordered_windows.len());
    let mut skipped_other_workspace = 0usize;
    let mut skipped_no_workspace = 0usize;
    for w in ordered_windows {
        // No workspace id: the window cannot be attributed to what is on screen right now.
        let Some(id) = w.workspace_id else {
            skipped_no_workspace += 1;
            continue;
        };
        // A known visible set and a window outside it (another workspace, or the same output's
        // previous workspace during a switch): not a candidate.
        if visible_workspaces
            .as_ref()
            .is_some_and(|visible| !visible.contains(&id))
        {
            skipped_other_workspace += 1;
            continue;
        }
        let output_name = ws_outputs.get(&id).cloned();
        let (at, size, offscreen) = resolve_rect(&w.layout, output_name.as_deref(), &outputs);
        kept.push(WmWindow {
            id: w.id.to_string(),
            title: w.title.unwrap_or_default(),
            class: w.app_id.unwrap_or_default(),
            at,
            size,
            monitor: output_name.unwrap_or_default(),
            workspace_id: id as i64,
            mapped: true,
            // Unresolved geometry means we can't place this window; hide it from hit-testing
            // rather than reporting a window with an unknown location as clickable.
            hidden: at.is_none() || offscreen,
        });
    }
    if skipped_other_workspace > 0 || skipped_no_workspace > 0 {
        tracing::debug!(
            visible_workspaces = ?visible_workspaces,
            skipped_other_workspace,
            skipped_no_workspace,
            kept = kept.len(),
            "Niri: scoped the window list to the visible workspaces"
        );
    }
    Ok(kept)
}

async fn focused_output() -> Result<String> {
    request_focused_output_raw()
        .await?
        .map(|o| o.name)
        .ok_or_else(|| anyhow!("{}", crate::i18n::fl!("error-no-focused-monitor")))
}

/// Subscribe to Niri focused-output changes.
///
/// Sends `EventStream`, consumes the `Handled` ack, then on *every* subsequent event line
/// re-queries [`focused_output`] over a fresh connection rather than parsing the full `Event`
/// schema — mirrors Sway's documented trade-off (simple and robust over exact). Note Niri's
/// event stream also replays the full current state as an initial burst of events right after
/// the ack, causing a handful of redundant re-queries at subscribe time; acceptable since this
/// only powers the best-effort "toolbar follows focus" feature.
fn subscribe_focus(
    handle: &tokio::runtime::Handle,
    shutdown: oneshot::Receiver<()>,
) -> watch::Receiver<Option<String>> {
    let (tx, rx) = watch::channel(None);
    handle.spawn(async move {
        tokio::select! {
            _ = shutdown => {}
            _ = pump_focus_events(&tx) => {}
        }
        tracing::debug!("Niri focus subscription stopped");
    });
    rx
}

async fn pump_focus_events(tx: &watch::Sender<Option<String>>) {
    let path = match socket_path() {
        Ok(p) => p,
        Err(err) => {
            tracing::debug!(error = ?err, "Niri IPC socket unavailable; focus-follow disabled");
            return;
        }
    };
    let mut stream = match UnixStream::connect(&path).await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(error = ?err, path = %path.display(), "connecting to Niri IPC socket failed");
            return;
        }
    };
    let mut payload = match serde_json::to_vec(&Request::EventStream) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(error = ?err, "encoding Niri EventStream request failed");
            return;
        }
    };
    payload.push(b'\n');
    if let Err(err) = stream.write_all(&payload).await {
        tracing::warn!(error = ?err, "subscribing to Niri event stream failed");
        return;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    // Consume the EventStream ack (`{"Ok":"Handled"}`) before reading events.
    if let Err(err) = reader.read_line(&mut line).await {
        tracing::warn!(error = ?err, "reading Niri EventStream ack failed");
        return;
    }
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break, // EOF: compositor closed the socket.
            Ok(_) => match focused_output().await {
                Ok(name) => {
                    if tx.send(Some(name)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    tracing::debug!(error = %err, "querying focused Niri output after an event failed");
                }
            },
            Err(err) => {
                tracing::warn!(error = ?err, "reading Niri event stream failed");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::LazyLock;
    use pretty_assertions::assert_eq;
    use serde_json::{Value, json};
    use tokio::net::UnixListener;
    use tokio::sync::Mutex;

    /// `NIRI_SOCKET` is process-global; serialize async socket tests so concurrent test
    /// threads don't overwrite each other's temporary socket path mid-request.
    static SOCKET_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    /// Force a hermetic environment for the socket-resolution tests. Safe because nextest
    /// runs every test in its own process.
    fn set_env(sock: Option<&std::path::Path>) {
        unsafe {
            match sock {
                Some(v) => std::env::set_var("NIRI_SOCKET", v),
                None => std::env::remove_var("NIRI_SOCKET"),
            }
        }
    }

    #[test]
    fn socket_path_requires_niri_socket() {
        set_env(None);
        let err = socket_path().unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    /// Accept one connection on `listener`, read+discard the request line, and reply with
    /// `{"Ok": response}`.
    async fn serve_once(listener: &UnixListener, response: &Value) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).await.unwrap();
        let mut stream = reader.into_inner();
        let body = json!({ "Ok": response }).to_string();
        stream.write_all(body.as_bytes()).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        stream.flush().await.unwrap();
    }

    /// Serve `responses` in order, each on its own accepted connection — every Niri query
    /// opens a fresh connection, so multi-request free functions (`active_window`, `clients`)
    /// see one `accept()` per request.
    async fn serve_sequence(listener: UnixListener, responses: Vec<Value>) {
        let mut open_streams = Vec::with_capacity(responses.len());
        for response in responses {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            let mut stream = reader.into_inner();
            let body = json!({ "Ok": response }).to_string();
            stream.write_all(body.as_bytes()).await.unwrap();
            stream.write_all(b"\n").await.unwrap();
            stream.flush().await.unwrap();
            open_streams.push(stream);
        }
        // Keep accepted connections open until all responses are served so concurrent
        // readers do not see an early EOF/reset before finishing `read_line`.
        drop(open_streams);
    }

    /// Same as [`serve_once`], but answer with `{"Err": message}` (what Niri sends for a
    /// request it refuses).
    async fn serve_err(listener: &UnixListener, message: &str) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).await.unwrap();
        let mut stream = reader.into_inner();
        let body = json!({ "Err": message }).to_string();
        stream.write_all(body.as_bytes()).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        stream.flush().await.unwrap();
    }

    fn sample_window() -> Value {
        json!({
            "id": 7,
            "title": "term",
            "app_id": "kitty",
            "workspace_id": 42,
            "layout": {
                "tile_size": [800.0, 600.0],
                "tile_pos_in_workspace_view": [10.0, 20.0],
            }
        })
    }

    fn sample_workspaces() -> Value {
        json!([{ "id": 42, "output": "eDP-1", "is_active": true }])
    }

    fn sample_outputs() -> Value {
        json!({ "eDP-1": { "name": "eDP-1", "logical": { "x": 1920, "y": 0 } } })
    }

    #[test]
    fn resolve_rect_combines_view_position_and_output_offset() {
        let layout: WindowLayoutRaw =
            serde_json::from_value(sample_window()["layout"].clone()).unwrap();
        let outputs: HashMap<String, OutputRaw> = serde_json::from_value(sample_outputs()).unwrap();
        let (at, size, offscreen) = resolve_rect(&layout, Some("eDP-1"), &outputs);
        assert!(!offscreen);
        assert_eq!(at, Some((1930, 20)));
        assert_eq!(size, Some((800, 600)));
    }

    #[test]
    fn resolve_rect_position_is_none_when_tile_pos_is_unset() {
        let layout = WindowLayoutRaw {
            tile_size: (800.0, 600.0),
            tile_pos_in_workspace_view: None,
        };
        let outputs: HashMap<String, OutputRaw> = serde_json::from_value(sample_outputs()).unwrap();
        let (at, size, offscreen) = resolve_rect(&layout, Some("eDP-1"), &outputs);
        assert!(!offscreen);
        // The tile size is still reported even when the position can't be resolved.
        assert_eq!(at, None);
        assert_eq!(size, Some((800, 600)));
    }

    #[test]
    fn resolve_rect_position_is_none_when_output_is_unknown() {
        let layout: WindowLayoutRaw =
            serde_json::from_value(sample_window()["layout"].clone()).unwrap();
        let outputs: HashMap<String, OutputRaw> = HashMap::new();
        let (at, size, offscreen) = resolve_rect(&layout, Some("eDP-1"), &outputs);
        assert!(!offscreen);
        assert_eq!(at, None);
        assert_eq!(size, Some((800, 600)));
    }

    #[test]
    fn resolve_rect_clips_a_window_to_the_output_it_is_rendered_on() {
        // A window wider than its monitor (oversized min size, scrolling layout) starts at
        // x = 900 in the workspace view; the 1000-wide output starts at 1920, so only the
        // 100-pixel strip from 2820 to 2920 and the 100 pixels below y = 600 are on screen.
        let outputs: HashMap<String, OutputRaw> = serde_json::from_value(json!({
            "eDP-1": {
                "name": "eDP-1",
                "logical": { "x": 1920, "y": 0, "width": 1000, "height": 700 },
            }
        }))
        .unwrap();
        let layout = WindowLayoutRaw {
            tile_size: (800.0, 600.0),
            tile_pos_in_workspace_view: Some((900.0, 600.0)),
        };
        let (at, size, offscreen) = resolve_rect(&layout, Some("eDP-1"), &outputs);
        assert!(!offscreen);
        assert_eq!(at, Some((2820, 600)));
        assert_eq!(size, Some((100, 100)));
    }

    #[test]
    fn resolve_rect_keeps_a_window_that_already_fits_its_output() {
        let outputs: HashMap<String, OutputRaw> = serde_json::from_value(json!({
            "eDP-1": {
                "name": "eDP-1",
                "logical": { "x": 1920, "y": 0, "width": 2560, "height": 1440 },
            }
        }))
        .unwrap();
        let layout: WindowLayoutRaw =
            serde_json::from_value(sample_window()["layout"].clone()).unwrap();
        let (at, size, offscreen) = resolve_rect(&layout, Some("eDP-1"), &outputs);
        assert!(!offscreen);
        assert_eq!(at, Some((1930, 20)));
        assert_eq!(size, Some((800, 600)));
    }

    #[test]
    fn resolve_rect_leaves_an_empty_intersection_alone() {
        // Stale reply: the window claims to be nowhere on its output. Clipping would produce
        // a zero-sized (uncapturable) rect, so the resolved geometry is left untouched.
        let outputs: HashMap<String, OutputRaw> = serde_json::from_value(json!({
            "eDP-1": {
                "name": "eDP-1",
                "logical": { "x": 1920, "y": 0, "width": 100, "height": 100 },
            }
        }))
        .unwrap();
        let layout = WindowLayoutRaw {
            tile_size: (800.0, 600.0),
            tile_pos_in_workspace_view: Some((900.0, 600.0)),
        };
        let (at, size, offscreen) = resolve_rect(&layout, Some("eDP-1"), &outputs);
        assert!(offscreen);
        assert_eq!(at, Some((2820, 600)));
        assert_eq!(size, Some((800, 600)));
    }

    #[test]
    fn workspace_outputs_skips_workspaces_without_an_output() {
        let workspaces: Vec<WorkspaceRaw> = serde_json::from_value(json!([
            { "id": 1, "output": "eDP-1" },
            { "id": 2, "output": null },
        ]))
        .unwrap();
        let map = workspace_outputs(&workspaces);
        assert_eq!(map.get(&1).map(String::as_str), Some("eDP-1"));
        assert_eq!(map.get(&2), None);
    }

    #[test]
    fn visible_workspace_ids_collects_every_outputs_active_workspace() {
        // Two outputs, each displaying its own active workspace: both are on screen in the
        // frozen frame, so both stay candidates. Inactive workspaces (the ones scrolled away
        // on either output) are not.
        let workspaces: Vec<WorkspaceRaw> = serde_json::from_value(json!([
            { "id": 1, "output": "HDMI-A-2", "is_active": true },
            { "id": 2, "output": "DP-1", "is_active": true },
            { "id": 5, "output": "DP-1", "is_active": false },
            { "id": 6, "output": "HDMI-A-2", "is_active": false },
        ]))
        .unwrap();
        let ids = visible_workspace_ids(&workspaces).unwrap();
        assert_eq!(ids, HashSet::from([1, 2]));
    }

    #[test]
    fn visible_workspace_ids_does_not_depend_on_a_focused_output() {
        // The set comes from `is_active` alone: an active workspace whose output Niri didn't
        // name still counts (it is what some frame shows), and no `FocusedOutput` is needed.
        let workspaces: Vec<WorkspaceRaw> = serde_json::from_value(json!([
            { "id": 3, "output": null, "is_active": true },
        ]))
        .unwrap();
        assert_eq!(
            visible_workspace_ids(&workspaces).unwrap(),
            HashSet::from([3])
        );
    }

    #[test]
    fn visible_workspace_ids_is_none_when_nothing_is_active() {
        let empty: Vec<WorkspaceRaw> = Vec::new();
        assert_eq!(visible_workspace_ids(&empty), None);
        // A reply that omits `is_active` everywhere (transitional state, older Niri) yields no
        // set either, so callers keep the list un-scoped instead of emptying it.
        let inactive: Vec<WorkspaceRaw> = serde_json::from_value(json!([
            { "id": 42, "output": "eDP-1" },
            { "id": 43, "output": "eDP-1", "is_active": false },
        ]))
        .unwrap();
        assert_eq!(visible_workspace_ids(&inactive), None);
    }

    #[tokio::test]
    async fn focused_output_parses_focused_output_reply() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let response =
            json!({ "FocusedOutput": { "name": "DP-2", "logical": { "x": 0, "y": 0 } } });
        let server = tokio::spawn(async move { serve_once(&listener, &response).await });

        let name = focused_output().await.unwrap();
        assert_eq!(name, "DP-2");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn focused_output_errors_when_nothing_is_focused() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let response = json!({ "FocusedOutput": null });
        let server = tokio::spawn(async move { serve_once(&listener, &response).await });

        let err = focused_output().await.unwrap_err();
        assert!(!err.to_string().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn active_window_resolves_absolute_position_from_workspace_and_output() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let responses = vec![
            json!({ "FocusedWindow": sample_window() }),
            json!({ "Workspaces": sample_workspaces() }),
            json!({ "Outputs": sample_outputs() }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let win = active_window().await.unwrap();
        assert_eq!(win.title, "term");
        assert_eq!(win.class, "kitty");
        assert_eq!(win.monitor, "eDP-1");
        assert_eq!(win.at, Some((1930, 20)));
        assert_eq!(win.size, Some((800, 600)));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn clients_lists_windows_with_resolved_geometry_and_marks_unresolved_ones_hidden() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let unresolvable = json!({
            "id": 9,
            "title": "orphan",
            "app_id": "orphan",
            // On a visible workspace, but scrolled out of its view: stays in the list (so
            // callers can see it) and is hidden from hit-testing.
            "workspace_id": 42,
            "layout": {
                "tile_size": [100.0, 100.0],
                "tile_pos_in_workspace_view": null,
            }
        });
        let windows = json!([sample_window(), unresolvable]);
        let responses = vec![
            json!({ "Windows": windows }),
            json!({ "Workspaces": sample_workspaces() }),
            json!({ "Outputs": sample_outputs() }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let list = clients().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "7");
        assert_eq!(list[0].at, Some((1930, 20)));
        assert_eq!(list[0].size, Some((800, 600)));
        assert!(!list[0].hidden);
        assert_eq!(list[1].id, "9");
        assert_eq!(list[1].at, None);
        assert_eq!(list[1].size, Some((100, 100)));
        assert!(list[1].hidden);
        assert!(list.iter().all(|w| w.mapped));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn clients_skips_windows_on_other_workspaces_and_windows_without_one() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        // Same output, same *tile* position: without the workspace filter this window
        // resolves to exactly the visible window's rect and would win the hit-test, so the
        // selector would highlight — and later crop — a window that isn't even on screen.
        let other_workspace = json!({
            "id": 8,
            "title": "scrolled-away",
            "app_id": "firefox",
            "workspace_id": 43,
            "layout": {
                "tile_size": [800.0, 600.0],
                "tile_pos_in_workspace_view": [10.0, 20.0],
            }
        });
        // No workspace at all (floating/overview/transitional): can't be attributed to what
        // is on screen, so it is not a candidate either — even with usable geometry.
        let workspace_less = json!({
            "id": 9,
            "title": "overview-leftover",
            "app_id": "kitty",
            "workspace_id": null,
            "layout": {
                "tile_size": [100.0, 100.0],
                "tile_pos_in_workspace_view": [0.0, 0.0],
            }
        });
        let workspaces = json!([
            { "id": 42, "output": "eDP-1", "is_active": true },
            { "id": 43, "output": "eDP-1", "is_active": false },
        ]);
        let responses = vec![
            json!({ "Windows": json!([sample_window(), other_workspace, workspace_less]) }),
            json!({ "Workspaces": workspaces }),
            json!({ "Outputs": sample_outputs() }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let list = clients().await.unwrap();
        assert_eq!(
            list.len(),
            1,
            "only the visible workspace's window survives"
        );
        assert_eq!(list[0].id, "7");
        assert_eq!(list[0].at, Some((1930, 20)));
        assert!(!list[0].hidden);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn clients_keeps_windows_on_another_outputs_active_workspace() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        // The frozen frame covers all outputs, so what the second monitor is displaying is a
        // valid click target too — even though focus sits on the first monitor.
        let secondary = json!({
            "id": 11,
            "title": "browser",
            "app_id": "firefox",
            "workspace_id": 7,
            "layout": {
                "tile_size": [300.0, 200.0],
                "tile_pos_in_workspace_view": [100.0, 200.0],
            }
        });
        let workspaces = json!([
            { "id": 42, "output": "eDP-1", "is_active": true },
            { "id": 43, "output": "eDP-1", "is_active": false },
            { "id": 7, "output": "HDMI-A-2", "is_active": true },
        ]);
        let outputs = json!({
            "eDP-1": { "name": "eDP-1", "logical": { "x": 1920, "y": 0 } },
            "HDMI-A-2": { "name": "HDMI-A-2", "logical": { "x": 0, "y": 0 } },
        });
        let responses = vec![
            json!({ "Windows": json!([sample_window(), secondary]) }),
            json!({ "Workspaces": workspaces }),
            json!({ "Outputs": outputs }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let list = clients().await.unwrap();
        assert_eq!(list.len(), 2, "both outputs' visible windows survive");
        assert_eq!(list[0].id, "7");
        assert_eq!(list[0].monitor, "eDP-1");
        assert_eq!(list[0].at, Some((1930, 20)));
        assert_eq!(list[1].id, "11");
        assert_eq!(list[1].monitor, "HDMI-A-2");
        assert_eq!(list[1].at, Some((100, 200)));
        assert!(list.iter().all(|w| !w.hidden));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn clients_follows_an_ongoing_workspace_switch() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        // Mid-switch reply: the workspace that just left is already `is_active: false`, the one
        // arriving already `true`. Only the arriving one's windows are on screen.
        let leaving = json!({
            "id": 8,
            "title": "leaving",
            "app_id": "firefox",
            "workspace_id": 42,
            "layout": {
                "tile_size": [800.0, 600.0],
                "tile_pos_in_workspace_view": [10.0, 20.0],
            }
        });
        let arriving = json!({
            "id": 12,
            "title": "arriving",
            "app_id": "kitty",
            "workspace_id": 44,
            "layout": {
                "tile_size": [400.0, 300.0],
                "tile_pos_in_workspace_view": [0.0, 0.0],
            }
        });
        let workspaces = json!([
            { "id": 42, "output": "eDP-1", "is_active": false },
            { "id": 44, "output": "eDP-1", "is_active": true },
        ]);
        let responses = vec![
            json!({ "Windows": json!([leaving, arriving]) }),
            json!({ "Workspaces": workspaces }),
            json!({ "Outputs": sample_outputs() }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let list = clients().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "12");
        assert_eq!(list[0].workspace_id, 44);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn clients_stays_unscoped_when_no_workspace_is_active() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        // A reply that marks nothing `is_active` (overview, a transitional state, older Niri):
        // we cannot tell what is on screen, so keep every placeable window instead of silently
        // emptying Window mode.
        let other = json!({
            "id": 8,
            "title": "elsewhere",
            "app_id": "firefox",
            "workspace_id": 43,
            "layout": {
                "tile_size": [800.0, 600.0],
                "tile_pos_in_workspace_view": [10.0, 20.0],
            }
        });
        let workspaces = json!([
            { "id": 42, "output": "eDP-1" },
            { "id": 43, "output": "eDP-1", "is_active": false },
        ]);
        let responses = vec![
            json!({ "Windows": json!([sample_window(), other]) }),
            json!({ "Workspaces": workspaces }),
            json!({ "Outputs": sample_outputs() }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let list = clients().await.unwrap();
        assert_eq!(list.len(), 2);
        assert!(
            list.iter().all(|w| w.at.is_some() && !w.hidden),
            "unscoped windows keep their resolved geometry: {list:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn clients_falls_back_to_an_unscoped_list_when_the_workspace_query_fails() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        // `Workspaces` refusing the request must not take Window mode down: the windows are
        // still reported, but without a workspace→output mapping they can't be placed and are
        // all `hidden`, so hit-testing degrades to "nothing" rather than to an error.
        let server = tokio::spawn(async move {
            serve_once(&listener, &json!({ "Windows": json!([sample_window()]) })).await;
            serve_err(&listener, "workspaces unavailable").await;
            serve_once(&listener, &json!({ "Outputs": sample_outputs() })).await;
        });

        let list = clients().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "7");
        assert_eq!(list[0].at, None);
        assert_eq!(list[0].monitor, "");
        assert!(list[0].hidden);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn niri_backend_name_and_socket_path_delegate() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        std::fs::write(&sock, b"").unwrap();
        set_env(Some(&sock));

        let backend: &dyn WmBackend = &Niri;
        assert_eq!(backend.name(), "Niri");
        assert_eq!(backend.socket_path().unwrap(), sock);
    }

    #[tokio::test]
    async fn niri_backend_active_window_delegates_to_the_free_function() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let responses = vec![
            json!({ "FocusedWindow": sample_window() }),
            json!({ "Workspaces": sample_workspaces() }),
            json!({ "Outputs": sample_outputs() }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let backend: &dyn WmBackend = &Niri;
        let win = backend.active_window().await.unwrap();
        assert_eq!(win.title, "term");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn niri_backend_clients_delegates_to_the_free_function() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let windows = json!([sample_window()]);
        let responses = vec![
            json!({ "Windows": windows }),
            json!({ "Workspaces": sample_workspaces() }),
            json!({ "Outputs": sample_outputs() }),
        ];
        let server = tokio::spawn(async move { serve_sequence(listener, responses).await });

        let backend: &dyn WmBackend = &Niri;
        let list = backend.clients().await.unwrap();
        assert_eq!(list.len(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn niri_backend_focused_output_delegates_to_the_free_function() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let response =
            json!({ "FocusedOutput": { "name": "eDP-1", "logical": { "x": 0, "y": 0 } } });
        let server = tokio::spawn(async move { serve_once(&listener, &response).await });

        let backend: &dyn WmBackend = &Niri;
        assert_eq!(backend.focused_output().await.unwrap(), "eDP-1");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn subscribe_focus_publishes_the_focused_output_after_an_event() {
        let _guard = SOCKET_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        set_env(Some(&sock));

        let server = tokio::spawn(async move {
            // First connection: the EventStream session pump_focus_events opens and keeps
            // open.
            let (sub_conn, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(sub_conn);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            assert_eq!(request_line.trim_end(), "\"EventStream\"");
            let mut sub_conn = reader.into_inner();
            // Ack the EventStream request, then push one fake event line to trigger a
            // re-query.
            sub_conn.write_all(b"{\"Ok\":\"Handled\"}\n").await.unwrap();
            sub_conn
                .write_all(b"{\"WindowFocusChanged\":{\"id\":1}}\n")
                .await
                .unwrap();

            // Second connection: the fresh `focused_output()` query triggered by that event.
            let response =
                json!({ "FocusedOutput": { "name": "DP-3", "logical": { "x": 0, "y": 0 } } });
            serve_once(&listener, &response).await;
            // Dropping the listener here lets pump_focus_events' next read see EOF and stop
            // the task cleanly once the test is done observing the update.
        });

        let handle = tokio::runtime::Handle::current();
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let mut rx = subscribe_focus(&handle, shutdown_rx);
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow(), Some("DP-3".to_string()));
        server.await.unwrap();
    }
}
