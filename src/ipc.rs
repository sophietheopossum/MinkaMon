//! ShojiWM IPC state for leader lines and overview arrangement.
//!
//! Transport is the shared `MinkaIPC` crate, whose thread hands each event,
//! as its line arrives, to the UI thread through the toolkit's channel
//! (`IpcController::listen`): an event is handled before the next frame and
//! nothing polls for it. This module owns the parsed window view and the
//! geometry maths that the QML `ShojiIpc` service and `LeaderOverlay`
//! performed. Raising the main window is not done over this connection: it
//! is `raise.rs`, on `minka_ipc::raise`.

use crate::model::{WindowKind, Zone, arr_at, at, bool_at, f64_at, obj_at, str_at};
use anti_webui::prelude::{UiSender, ui_channel};
use minka_ipc::{IpcClient, IpcEvent};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl RectF {
    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            x: obj.get("x").and_then(Value::as_f64).unwrap_or(0.0),
            y: obj.get("y").and_then(Value::as_f64).unwrap_or(0.0),
            width: obj.get("width").and_then(Value::as_f64).unwrap_or(0.0),
            height: obj.get("height").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    pub fn inset(self, by: f64) -> Self {
        Self {
            x: self.x + by,
            y: self.y + by,
            width: self.width - by * 2.0,
            height: self.height - by * 2.0,
        }
    }

    pub fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct IpcWindow {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub monitor: String,
    pub minimized: bool,
    pub fullscreen: bool,
    pub last_focused_at: f64,
    pub rect: RectF,
    pub drag_tab: Option<RectF>,
}

#[derive(Clone, Debug, Default)]
pub struct IpcData {
    pub connected: bool,
    pub windows: Vec<IpcWindow>,
    pub usable: BTreeMap<String, RectF>,
}

impl IpcData {
    pub fn by_role(&self, role: &str) -> Option<&IpcWindow> {
        self.windows
            .iter()
            .find(|w| w.role.as_deref() == Some(role))
    }

    pub fn by_title(&self, title: &str) -> Option<&IpcWindow> {
        self.windows.iter().find(|w| w.title == title)
    }

    pub fn fullscreen_on(&self, monitor: &str) -> bool {
        self.windows
            .iter()
            .any(|w| w.fullscreen && w.monitor == monitor)
    }

    fn apply_view(&mut self, view: &Value) {
        let mut windows = Vec::new();
        for monitor in arr_at(view, &["monitors"]) {
            let monitor_name = str_at(monitor, &["name"]).to_owned();
            for workspace in arr_at(monitor, &["workspaces"]) {
                for w in arr_at(workspace, &["windows"]) {
                    let rect = at(w, &["rect"])
                        .and_then(RectF::from_value)
                        .unwrap_or_default();
                    let drag_tab = w.get("dragTab").and_then(RectF::from_value);
                    windows.push(IpcWindow {
                        id: str_at(w, &["id"]).to_owned(),
                        title: str_at(w, &["title"]).to_owned(),
                        role: w.get("role").and_then(Value::as_str).map(str::to_owned),
                        monitor: monitor_name.clone(),
                        minimized: bool_at(w, &["minimized"]),
                        fullscreen: bool_at(w, &["fullscreen"]),
                        last_focused_at: f64_at(w, &["lastFocusedAt"]),
                        rect,
                        drag_tab,
                    });
                }
            }
        }
        self.windows = windows;
    }

    fn apply_rects(&mut self, payload: &Value) {
        for item in arr_at(payload, &["windows"]) {
            let id = str_at(item, &["id"]);
            let Some(window) = self.windows.iter_mut().find(|w| w.id == id) else {
                continue;
            };
            if let Some(rect) = RectF::from_value(item) {
                window.rect = rect;
            }
            if let Some(tab) = item.get("dragTab") {
                window.drag_tab = RectF::from_value(tab);
            }
        }
    }

    fn apply_geometry(&mut self, result: &Value) {
        if let Some(usable) = obj_at(result, &["usable"]) {
            self.usable = usable
                .iter()
                .filter_map(|(name, rect)| RectF::from_value(rect).map(|r| (name.clone(), r)))
                .collect();
        }
    }
}

/// What one event changed, for the state to act on as the event arrives
/// (`AppState::on_ipc_event`).
#[derive(Clone, Copy, Debug, Default)]
pub struct IpcUpdate {
    pub windows_changed: bool,
    pub geometry_changed: bool,
    pub just_connected: bool,
}

impl IpcData {
    /// Folds one event from the compositor into the data and says what it
    /// changed.
    pub fn apply_event(&mut self, event: IpcEvent) -> IpcUpdate {
        let mut update = IpcUpdate::default();
        match event {
            IpcEvent::Connected => {
                self.connected = true;
                update.just_connected = true;
            }
            IpcEvent::Disconnected => {
                self.connected = false;
            }
            IpcEvent::Broadcast { event, payload } => match event.as_str() {
                "workspaces.changed" => {
                    self.apply_view(&payload);
                    update.windows_changed = true;
                }
                "windows.rects" => {
                    self.apply_rects(&payload);
                    update.windows_changed = true;
                }
                _ => {}
            },
            IpcEvent::Response { result, .. } => {
                if let Ok(value) = result {
                    if value.get("monitors").is_some() {
                        self.apply_view(&value);
                        update.windows_changed = true;
                    } else if value.get("usable").is_some() {
                        self.apply_geometry(&value);
                        update.geometry_changed = true;
                    }
                }
            }
        }
        update
    }
}

/// The broadcasts MinkaMon handles. The compositor sends every client every
/// broadcast: MinkaIPC's thread hands these on and drops the rest, so no
/// other wakes the UI thread.
const BROADCASTS: [&str; 2] = ["workspaces.changed", "windows.rects"];

/// What `listen` leaves for `ensure_started`: where the compositor's socket
/// is, and the way to the UI thread for what comes from it.
type Way = (PathBuf, UiSender<IpcEvent>);

/// ShojiWM client, started when it is first needed (`ensure_started`).
/// MinkaIPC's I/O thread reconnects forever and hands each event, as its
/// line arrives, to the UI thread, down the way `listen` made when the app
/// started. Nothing polls for an event.
pub struct IpcController {
    client: RefCell<Option<Arc<IpcClient>>>,
    /// There from `listen` until the client is started with it.
    way: RefCell<Option<Way>>,
}

impl Default for IpcController {
    fn default() -> Self {
        Self::new()
    }
}

impl IpcController {
    pub fn new() -> Self {
        Self {
            client: RefCell::new(None),
            way: RefCell::new(None),
        }
    }

    /// Makes the way to the UI thread for the compositor's events: once the
    /// client runs (`ensure_started`), `on_event` is called on the UI thread
    /// with each event as it arrives, before the next frame. Nothing waits
    /// for a timer. No client is started here: MinkaMon talks to the
    /// compositor only once it has a use for it.
    ///
    /// Call it once, from the app's root (`AppState::start_services`). The
    /// toolkit's channel stops with the owner it is made under, and its
    /// closure runs in the window it is made in. The client is first needed
    /// on a tick of the service timer, whose callback has no owner, or in a
    /// click in the main window, which closes and opens again with the
    /// ScreenPad: a channel made then would never be taken down, or would
    /// run in a window that is gone. So the channel is made here, under the
    /// root, and only the client waits.
    pub fn listen(&self, socket: Option<PathBuf>, on_event: impl Fn(IpcEvent) + 'static) {
        let Some(socket) = socket else {
            minka_note::note!(
                "minkamon: XDG_RUNTIME_DIR or WAYLAND_DISPLAY is not set: there is no compositor \
                 to talk to"
            );
            return;
        };
        let inbox = ui_channel(move |event: IpcEvent| {
            #[cfg(test)]
            tests::ARRIVED.with(|arrived| arrived.set(arrived.get() + 1));
            on_event(event);
        });
        *self.way.borrow_mut() = Some((socket, inbox));
    }

    /// Starts the client on the way `listen` made, the first time it is
    /// called after it; after that, and with no way made (no socket), it
    /// does nothing. A client that cannot be started is not tried again.
    pub fn ensure_started(&self) {
        // Taken out in a statement of its own, so nothing is borrowed while
        // the thread is started.
        let way = self.way.borrow_mut().take();
        let Some((socket, inbox)) = way else {
            return;
        };
        // On MinkaIPC's thread, for each event as its line arrives.
        let sink = move |event: IpcEvent| {
            if event.is_for(&BROADCASTS) {
                inbox.send(event);
            }
            ControlFlow::Continue(())
        };
        match IpcClient::spawn_to(socket, sink) {
            Ok(client) => *self.client.borrow_mut() = Some(client),
            Err(e) => minka_note::note!(
                "minkamon: no thread for the compositor's socket, so there are no leader lines \
                 and no overview: {e}"
            ),
        }
    }

    /// Whether a client was started, for a test to tell.
    #[cfg(test)]
    pub(crate) fn started(&self) -> bool {
        self.client.borrow().is_some()
    }

    fn request(&self, method: &str, params: Value) -> Option<u64> {
        self.ensure_started();
        self.client
            .borrow()
            .as_ref()
            .and_then(|client| client.request(method, params))
    }

    pub fn request_windows(&self) {
        self.request("workspaces.get", json!({ "rectsLease": "minkamon" }));
    }

    pub fn request_geometry(&self) {
        self.request("debug.geometry", json!({}));
    }

    pub fn identify(&self, window_id: &str, role: &str) {
        self.request(
            "windows.identify",
            json!({ "windowId": window_id, "role": role }),
        );
    }

    pub fn set_rect(&self, window_id: &str, rect: RectF) {
        self.request(
            "windows.setRect",
            json!({
                "windowId": window_id,
                "x": rect.x.round(),
                "y": rect.y.round(),
                "width": rect.width.round(),
                "height": rect.height.round(),
            }),
        );
    }
}

pub const MAIN_ROLE: &str = "minkamon.main";
/// The main window's title, which a satellite's only starts with
/// (`WindowKind::title`). The role is claimed for the window of this title,
/// and until it is, a raise finds the main window by it (`raise.rs`).
pub const MAIN_TITLE: &str = "MinkaMon";
const CHROME_INSET: f64 = 14.0;
const CLIENT_INSET: f64 = 16.0;

#[derive(Clone, Debug)]
pub struct LeaderLine {
    pub ax: f64,
    pub ay: f64,
    pub bx: f64,
    pub by: f64,
    pub spans: Vec<(f64, f64)>,
}

/// Liang-Barsky: the `[t0, t1]` slice of segment a->b inside `r`.
fn seg_rect_interval(x0: f64, y0: f64, x1: f64, y1: f64, r: RectF) -> Option<(f64, f64)> {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let (mut t0, mut t1) = (0.0_f64, 1.0_f64);
    let p = [-dx, dx, -dy, dy];
    let q = [x0 - r.x, r.x + r.width - x0, y0 - r.y, r.y + r.height - y0];
    for i in 0..4 {
        if p[i] == 0.0 {
            if q[i] < 0.0 {
                return None;
            }
        } else {
            let t = q[i] / p[i];
            if p[i] < 0.0 {
                if t > t1 {
                    return None;
                }
                t0 = t0.max(t);
            } else {
                if t < t0 {
                    return None;
                }
                t1 = t1.min(t);
            }
        }
    }
    Some((t0, t1))
}

fn visible_spans(mut covered: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    covered.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut spans = Vec::new();
    let mut pos = 0.0;
    for interval in covered {
        if interval.0 > pos {
            spans.push((pos, interval.0.min(1.0)));
        }
        pos = pos.max(interval.1);
        if pos >= 1.0 {
            break;
        }
    }
    if pos < 1.0 {
        spans.push((pos, 1.0));
    }
    spans
        .into_iter()
        .filter(|span| span.1 - span.0 > 0.004)
        .collect()
}

const TIES: [(WindowKind, Zone); 12] = [
    (WindowKind::Cpu, Zone::Cpu),
    (WindowKind::Gpu, Zone::Gpu),
    (WindowKind::Memory, Zone::Ram),
    (WindowKind::Network, Zone::Wifi),
    (WindowKind::Globe, Zone::Wifi),
    (WindowKind::Temp(crate::model::TempKind::Wifi), Zone::Wifi),
    (WindowKind::Disk, Zone::Ssd),
    (WindowKind::Temp(crate::model::TempKind::Ssd), Zone::Ssd),
    (WindowKind::Temp(crate::model::TempKind::Board), Zone::Board),
    (WindowKind::Temp(crate::model::TempKind::Cpu), Zone::Cpu),
    (WindowKind::Temp(crate::model::TempKind::Gpu), Zone::Gpu),
    (WindowKind::Processes, Zone::Cpu),
];

/// Builds leader lines in layout coordinates. `anchor` maps a schematic zone
/// plus the main window's client size to a window-local scene point.
pub fn leader_lines(
    data: &IpcData,
    anchor: impl Fn(Zone, f64, f64) -> Option<(f64, f64)>,
) -> Vec<LeaderLine> {
    let mut out = Vec::new();
    let Some(main) = data.by_role(MAIN_ROLE) else {
        return out;
    };
    if main.minimized {
        return out;
    }
    let client_w = (main.rect.width - CLIENT_INSET * 2.0).max(1.0);
    let client_h = (main.rect.height - CLIENT_INSET * 2.0).max(1.0);

    for (kind, zone) in TIES {
        let Some(sat) = data.by_role(&kind.role()) else {
            continue;
        };
        if sat.minimized || data.fullscreen_on(&main.monitor) || data.fullscreen_on(&sat.monitor) {
            continue;
        }
        let Some((scene_x, scene_y)) = anchor(zone, client_w, client_h) else {
            continue;
        };
        let ax = main.rect.x + CLIENT_INSET + scene_x;
        let ay = main.rect.y + CLIENT_INSET + scene_y;

        let sat_vis = sat.rect.inset(CHROME_INSET);
        let (cx, cy) = sat_vis.center();
        let Some(hit) = seg_rect_interval(ax, ay, cx, cy, sat_vis) else {
            continue;
        };
        if hit.0 <= 0.0 {
            continue;
        }
        let bx = ax + (cx - ax) * hit.0;
        let by = ay + (cy - ay) * hit.0;

        let zref = main.last_focused_at.max(sat.last_focused_at);
        let mut covered = Vec::new();
        for w in &data.windows {
            if w.minimized {
                continue;
            }
            if w.id != main.id
                && w.id != sat.id
                && w.last_focused_at > zref
                && let Some(iv) = seg_rect_interval(ax, ay, bx, by, w.rect.inset(CHROME_INSET))
            {
                covered.push(iv);
            }
            if let Some(tab) = w.drag_tab
                && let Some(iv) = seg_rect_interval(ax, ay, bx, by, tab)
            {
                covered.push(iv);
            }
        }
        let spans = visible_spans(covered);
        if !spans.is_empty() {
            out.push(LeaderLine {
                ax,
                ay,
                bx,
                by,
                spans,
            });
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use anti_webui::core::channel::pump;
    use minka_ipc::fake::until;
    use std::cell::Cell;

    thread_local! {
        /// How many events have reached this thread from the socket's: what
        /// MinkaIPC's thread let through, counted as the channel hands each
        /// over.
        pub(crate) static ARRIVED: Cell<usize> = const { Cell::new(0) };
    }

    /// Lets what has come from the socket's thread reach this one, until
    /// `done` says so. A test fails if that takes ten seconds. Only the
    /// channel is run: no timer fires in a test, MinkaMon's service ticker
    /// included.
    pub(crate) fn wait(what: &str, mut done: impl FnMut() -> bool) {
        until(what, || {
            pump();
            done()
        });
    }

    #[test]
    fn with_no_way_made_nothing_is_started() {
        // Before `listen`, a request is dropped, as one made while
        // disconnected is.
        let ipc = IpcController::new();
        ipc.ensure_started();
        ipc.request_windows();
        ipc.identify("w1", MAIN_ROLE);
        assert!(!ipc.started());
        // With no socket in the environment `listen` makes no way, so there
        // is still nothing to start, and no event ever comes.
        ipc.listen(None, |event| panic!("{event:?} with no socket"));
        assert!(ipc.way.borrow().is_none());
        ipc.ensure_started();
        ipc.request_geometry();
        assert!(!ipc.started());
    }

    fn broadcast(event: &str, payload: Value) -> IpcEvent {
        IpcEvent::Broadcast {
            event: event.to_owned(),
            payload,
        }
    }

    fn answer(result: Result<Value, Value>) -> IpcEvent {
        IpcEvent::Response { id: 1, result }
    }

    /// One monitor with one workspace, and on it windows of these ids, each
    /// 300 by 200 at (100, 20).
    fn view(ids: &[&str]) -> Value {
        let windows: Vec<Value> = ids
            .iter()
            .map(|id| {
                json!({
                    "id": id,
                    "title": format!("window {id}"),
                    "rect": { "x": 100.0, "y": 20.0, "width": 300.0, "height": 200.0 },
                })
            })
            .collect();
        json!({ "monitors": [{ "name": "eDP-1", "workspaces": [{ "windows": windows }] }] })
    }

    /// What `update` says changed: (windows, geometry, just connected).
    fn said(update: IpcUpdate) -> (bool, bool, bool) {
        (
            update.windows_changed,
            update.geometry_changed,
            update.just_connected,
        )
    }

    fn ids(data: &IpcData) -> Vec<&str> {
        data.windows.iter().map(|w| w.id.as_str()).collect()
    }

    #[test]
    fn an_event_is_folded_into_the_data_and_says_what_it_changed() {
        let mut data = IpcData::default();
        // The connection, coming and going.
        assert_eq!(
            said(data.apply_event(IpcEvent::Connected)),
            (false, false, true)
        );
        assert!(data.connected);
        assert_eq!(
            said(data.apply_event(IpcEvent::Disconnected)),
            (false, false, false)
        );
        assert!(!data.connected);

        // The windows: as the answer to `workspaces.get`, and as a broadcast.
        let got = data.apply_event(answer(Ok(view(&["a", "b"]))));
        assert_eq!(said(got), (true, false, false));
        assert_eq!(ids(&data), ["a", "b"]);
        let changed = data.apply_event(broadcast("workspaces.changed", view(&["a", "b", "c"])));
        assert_eq!(said(changed), (true, false, false));
        assert_eq!(ids(&data), ["a", "b", "c"]);

        // A window moved: its rect and its drag tab, and no other window's.
        // A window the data does not hold is passed over.
        let rects = json!({ "windows": [
            { "id": "b", "x": 640.0, "y": 48.0, "width": 320.0, "height": 240.0,
              "dragTab": { "x": 650.0, "y": 30.0, "width": 80.0, "height": 18.0 } },
            { "id": "gone", "x": 1.0, "y": 2.0, "width": 3.0, "height": 4.0 },
        ] });
        let moved = data.apply_event(broadcast("windows.rects", rects));
        assert_eq!(said(moved), (true, false, false));
        let there = RectF {
            x: 100.0,
            y: 20.0,
            width: 300.0,
            height: 200.0,
        };
        assert_eq!(data.windows[0].rect, there);
        assert_eq!(data.windows[0].drag_tab, None);
        assert_eq!(
            data.windows[1].rect,
            RectF {
                x: 640.0,
                y: 48.0,
                width: 320.0,
                height: 240.0,
            }
        );
        assert_eq!(
            data.windows[1].drag_tab,
            Some(RectF {
                x: 650.0,
                y: 30.0,
                width: 80.0,
                height: 18.0,
            })
        );
        assert_eq!(data.windows[2].rect, there);
        assert_eq!(ids(&data), ["a", "b", "c"]);

        // The usable area of each monitor, as the answer to `debug.geometry`.
        let usable = json!({ "usable": { "eDP-1": { "x": 0.0, "y": 44.0, "width": 1920.0, "height": 1036.0 } } });
        assert_eq!(
            said(data.apply_event(answer(Ok(usable)))),
            (false, true, false)
        );
        assert_eq!(
            data.usable.get("eDP-1"),
            Some(&RectF {
                x: 0.0,
                y: 44.0,
                width: 1920.0,
                height: 1036.0,
            })
        );

        // Nothing else changes anything: an answer that is neither (to
        // `windows.identify`, say), an error, and a broadcast MinkaMon has
        // no use for, should one ever reach it.
        for event in [
            answer(Ok(json!({ "ok": true }))),
            answer(Ok(Value::Null)),
            answer(Err(json!("no such method"))),
            broadcast("snap.preview", json!({ "monitors": [] })),
        ] {
            assert_eq!(said(data.apply_event(event)), (false, false, false));
        }
        assert_eq!(ids(&data), ["a", "b", "c"]);
        assert_eq!(data.usable.len(), 1);
    }
}
