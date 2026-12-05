//! Application state, sampler lifecycle, window management, and services.

use crate::ipc::{IpcController, IpcData, MAIN_ROLE, MAIN_TITLE, RectF};
use crate::model::*;
use anti_webui::prelude::*;
use anti_webui::shell::{Layer, LayerHandle, Process, RunningProcess};
use minka_instance::{Event, Instance};
use minka_ipc::{IpcClient, IpcEvent};
use minka_settings::Layout;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MainHost {
    None,
    Floating,
    Pad(String),
}

fn exe_ancestors() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let mut cur = Some(dir.to_path_buf());
        for _ in 0..8 {
            let Some(path) = cur else { break };
            out.push(path.clone());
            cur = path.parent().map(PathBuf::from);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        out.push(cwd);
    }
    out
}

fn first_existing(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|p| p.exists())
}

/// The sampler: $MINKAMON_SAMPLER_BIN, else this binary run as
/// `minkamon-sampler`. MinkaDE's one binary holds both, and /proc/self/exe is
/// the build this MinkaMon runs even after an upgrade replaced the file.
fn sampler_process() -> Process {
    match std::env::var_os("MINKAMON_SAMPLER_BIN").filter(|v| !v.is_empty()) {
        Some(path) => Process::new(path),
        None => Process::new("/proc/self/exe").arg("minkamon-sampler"),
    }
}

fn assets_dir() -> PathBuf {
    if let Ok(path) = std::env::var("MINKAMON_ASSETS")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    // A checkout builds into MinkaDE's target/<profile>/, two levels below
    // MinkaMon/assets; the package installs them beside the QML tree.
    let mut candidates = Vec::new();
    for base in exe_ancestors() {
        candidates.push(base.join("assets"));
        candidates.push(base.join("MinkaMon").join("assets"));
    }
    candidates.push(PathBuf::from(INSTALLED_ASSETS));
    first_existing(candidates).unwrap_or_else(|| PathBuf::from("assets"))
}

/// Where the minkade package puts MinkaMon's assets.
const INSTALLED_ASSETS: &str = "/usr/share/minka/MinkaMon/assets";

/// Cleanup-time signal writes can race owner disposal (nodes are removed
/// before cleanups run). At whole-app teardown those writes no longer matter.
pub fn cleanup_write(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

fn set_if_alive<T: 'static>(sig: Signal<T>, value: T) {
    if sig.is_alive() {
        sig.set(value);
    }
}

#[derive(Clone)]
pub struct AppState {
    pub sample: Signal<Value>,
    pub meta: Signal<Value>,
    pub alive: Signal<bool>,
    pub sampler_status: Signal<String>,
    pub histories: Signal<Histories>,
    pub procs: Signal<Vec<ProcRow>>,
    pub conns: Signal<Vec<ConnRow>>,
    pub info_mode: Signal<bool>,
    pub temp_mode: Signal<bool>,
    pub hovered_zone: Signal<Option<Zone>>,
    pub hover_count: Signal<i32>,
    pub open_windows: Signal<Vec<WindowKind>>,
    pub overview_pending: Signal<bool>,
    pub raise_pending: Signal<bool>,
    pub configured_layout: Signal<String>,
    pub pad_mode: Signal<bool>,
    pub pad_settled: Signal<bool>,
    pub pad_lifted: Signal<bool>,
    pub main_host: Signal<MainHost>,
    pub ipc_data: Signal<IpcData>,
    pub leader_visible: Signal<bool>,

    sampler_process: Signal<Option<RunningProcess>>,
    sampler_generation: Rc<Cell<u64>>,
    window_handles: Rc<RefCell<HashMap<WindowKind, WindowHandle>>>,
    main_handle: Rc<RefCell<Option<WindowHandle>>>,
    pad_handle: Rc<RefCell<Option<LayerHandle>>>,
    overview_generation: Rc<Cell<u64>>,
    pad_lift_generation: Rc<Cell<u64>>,
    service_tick: Rc<Cell<u64>>,
    settings_mtime: Rc<Cell<Option<SystemTime>>>,
    /// The claim to be the session's one MinkaMon; `None` only in a test.
    instance: Option<Rc<Instance>>,
    pub ipc: Rc<IpcController>,
}

impl AppState {
    pub fn new(instance: Instance) -> Self {
        Self::with(Some(instance))
    }

    /// The state of a MinkaMon that holds `instance`, its claim to be the
    /// one MinkaMon of the session. `new` is this with the claim `main`
    /// made; a test has none, since it must not claim the session's lock,
    /// and then no launch is ever turned away.
    fn with(instance: Option<Instance>) -> Self {
        Self {
            sample: signal(Value::Null),
            meta: signal(Value::Null),
            alive: signal(false),
            sampler_status: signal(String::new()),
            histories: signal(Histories::default()),
            procs: signal(Vec::new()),
            conns: signal(Vec::new()),
            info_mode: signal(true),
            temp_mode: signal(false),
            hovered_zone: signal(None),
            hover_count: signal(0),
            open_windows: signal(Vec::new()),
            overview_pending: signal(false),
            raise_pending: signal(false),
            configured_layout: signal(Layout::Auto.name().to_owned()),
            pad_mode: signal(false),
            pad_settled: signal(false),
            pad_lifted: signal(false),
            main_host: signal(MainHost::None),
            ipc_data: signal(IpcData::default()),
            leader_visible: signal(false),
            sampler_process: signal(None),
            sampler_generation: Rc::new(Cell::new(0)),
            window_handles: Rc::new(RefCell::new(HashMap::new())),
            main_handle: Rc::new(RefCell::new(None)),
            pad_handle: Rc::new(RefCell::new(None)),
            overview_generation: Rc::new(Cell::new(0)),
            pad_lift_generation: Rc::new(Cell::new(0)),
            service_tick: Rc::new(Cell::new(0)),
            settings_mtime: Rc::new(Cell::new(None)),
            instance: instance.map(Rc::new),
            ipc: Rc::new(IpcController::new()),
        }
    }

    pub fn spawn_sampler(&self) {
        let generation = self.sampler_generation.get() + 1;
        self.sampler_generation.set(generation);

        let process = sampler_process()
            .arg(assets_dir())
            .stdin(true)
            .keep(4)
            .spawn();
        self.sampler_process.set(Some(process));

        let state = self.clone();
        process.on_line(move |line| state.handle_sampler_line(line));

        let state = self.clone();
        process.on_exit(move |code| {
            set_if_alive(state.alive, false);
            set_if_alive(
                state.sampler_status,
                match code {
                    Some(c) => format!("sampler exited ({c})"),
                    None => "sampler failed to start".to_owned(),
                },
            );
            let state = state.clone();
            set_timeout(Duration::from_millis(1000), move || {
                if state.sampler_generation.get() == generation {
                    state.spawn_sampler();
                }
            });
        });

        // The demand effect also runs when the process signal changes, but a
        // short delayed resend covers stdin becoming ready asynchronously.
        let state = self.clone();
        set_timeout(Duration::from_millis(50), move || state.send_demand());
    }

    fn handle_sampler_line(&self, line: &str) {
        if !self.sample.is_alive() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        self.alive.set(true);
        if let Some(meta) = value.get("meta") {
            self.meta.set(meta.clone());
            return;
        }

        let readings = self.meta.with(|meta| temp_readings(&value, meta));
        self.histories
            .update(|histories| histories.record(&value, &readings));
        if let Some(procs) = value.get("procs").and_then(Value::as_array) {
            self.procs.set(parse_procs(procs));
        }
        if let Some(conns) = value.get("conns").and_then(Value::as_array) {
            self.conns.set(parse_conns(conns));
        }
        self.sample.set(value);
    }

    pub fn is_open(&self, kind: WindowKind) -> bool {
        self.open_windows.with(|open| open.contains(&kind))
    }

    fn is_open_untracked(&self, kind: WindowKind) -> bool {
        self.open_windows
            .with_untracked(|open| open.contains(&kind))
    }

    pub fn open_window_kind(&self, kind: WindowKind) {
        if self.is_open_untracked(kind) {
            return;
        }
        self.open_windows.update(|open| open.push(kind));
        let (width, height) = kind.size();
        let state = self.clone();
        let handle = open_window(
            WindowOptions::new()
                .title(kind.title())
                .size(width, height)
                .top_level(),
            move || crate::panels::satellite_root(state, kind),
        );
        self.window_handles.borrow_mut().insert(kind, handle);
    }

    pub fn close_window_kind(&self, kind: WindowKind) {
        if let Some(handle) = self.window_handles.borrow().get(&kind).cloned() {
            handle.close();
        }
    }

    pub fn toggle_window_kind(&self, kind: WindowKind) {
        if self.is_open_untracked(kind) {
            self.close_window_kind(kind);
        } else {
            self.open_window_kind(kind);
        }
    }

    pub fn mark_window_closed(&self, kind: WindowKind) {
        self.window_handles.borrow_mut().remove(&kind);
        if self.open_windows.is_alive() {
            self.open_windows.update(|open| open.retain(|k| *k != kind));
        }
    }

    pub fn open_zone(&self, zone: Zone) {
        let info = self.info_mode.get_untracked();
        let temp = self.temp_mode.get_untracked();
        match zone {
            Zone::Board => {
                if temp {
                    self.open_window_kind(WindowKind::Temp(TempKind::Board));
                }
            }
            Zone::Cpu => {
                if info {
                    self.open_window_kind(WindowKind::Cpu);
                }
                if temp {
                    self.open_window_kind(WindowKind::Temp(TempKind::Cpu));
                }
            }
            Zone::Gpu => {
                if info {
                    self.open_window_kind(WindowKind::Gpu);
                }
                if temp {
                    self.open_window_kind(WindowKind::Temp(TempKind::Gpu));
                }
            }
            Zone::Ram => {
                if info {
                    self.open_window_kind(WindowKind::Memory);
                }
            }
            Zone::Wifi => {
                if info {
                    self.open_window_kind(WindowKind::Network);
                    self.open_window_kind(WindowKind::Globe);
                }
                if temp {
                    self.open_window_kind(WindowKind::Temp(TempKind::Wifi));
                }
            }
            Zone::Ssd => {
                if info {
                    self.open_window_kind(WindowKind::Disk);
                }
                if temp {
                    self.open_window_kind(WindowKind::Temp(TempKind::Ssd));
                }
            }
        }
    }

    pub fn close_all(&self) {
        self.overview_generation
            .set(self.overview_generation.get() + 1);
        self.overview_pending.set(false);
        let handles: Vec<WindowHandle> = self.window_handles.borrow().values().cloned().collect();
        for handle in handles {
            handle.close();
        }
    }

    pub fn set_main_handle(&self, handle: Option<WindowHandle>) {
        *self.main_handle.borrow_mut() = handle;
    }

    pub fn set_pad_handle(&self, handle: Option<LayerHandle>) {
        *self.pad_handle.borrow_mut() = handle;
    }

    pub fn send_demand(&self) {
        let interactive = self.hover_count.get_untracked() > 0
            || !self.open_windows.with_untracked(|open| open.is_empty());
        self.write_demand(interactive);
    }

    fn write_demand(&self, interactive: bool) {
        let want_procs = self.is_open_untracked(WindowKind::Processes);
        let want_conns = self.is_open_untracked(WindowKind::Globe);
        if !want_procs && !self.procs.with_untracked(|procs| procs.is_empty()) {
            self.procs.set(Vec::new());
        }
        if !want_conns && !self.conns.with_untracked(|conns| conns.is_empty()) {
            self.conns.set(Vec::new());
        }
        if let Some(process) = self.sampler_process.get_untracked() {
            let tick = if interactive { 1000 } else { 5000 };
            let _ = process.write(&format!(
                "{{\"wantProcs\":{want_procs},\"wantConns\":{want_conns},\"tickMs\":{tick}}}\n"
            ));
        }
    }

    pub fn install_demand_effect(&self) {
        let state = self.clone();
        effect(move || {
            let _process = state.sampler_process.get();
            let interactive = state.hover_count.get() > 0 || !state.open_windows.get().is_empty();
            state.write_demand(interactive);
        });
    }

    pub fn start_services(&self) {
        self.poll_settings();
        self.listen(IpcClient::socket_path());
        schedule_service(self.clone());
    }

    fn poll_settings(&self) {
        let Some(path) = minka_settings::path() else {
            return;
        };
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok();
        if modified.is_some() && self.settings_mtime.get() == modified {
            return;
        }
        self.settings_mtime.set(modified);
        // "duo", "general" or "auto", by MinkaShell's rule
        // (`minka_settings::Layout::of`); a file that cannot be read, or is
        // not JSON, is "auto".
        let layout = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .map(|data| Layout::of(&data))
            .unwrap_or_default();
        self.configured_layout
            .set_if_changed(layout.name().to_owned());
    }

    fn prune_window_handles(&self) {
        let closed: Vec<WindowKind> = self
            .window_handles
            .borrow()
            .iter()
            .filter(|(_, handle)| !handle.is_open())
            .map(|(kind, _)| *kind)
            .collect();
        for kind in closed {
            self.mark_window_closed(kind);
        }
    }

    fn ipc_active(&self) -> bool {
        if self.raise_pending.get_untracked() || self.overview_pending.get_untracked() {
            return true;
        }
        let main_visible = self.pad_mode.get_untracked()
            || matches!(
                self.main_host.get_untracked(),
                MainHost::Floating | MainHost::Pad(_)
            );
        main_visible && !self.open_windows.with_untracked(|open| open.is_empty())
    }

    fn claim_roles(&self) {
        let claims: Vec<(String, String)> = self.ipc_data.with(|data| {
            let mut out = Vec::new();
            let mut claim = |title: &str, role: &str| {
                if let Some(window) = data.by_title(title)
                    && window.role.as_deref() != Some(role)
                {
                    out.push((window.id.clone(), role.to_owned()));
                }
            };
            claim(MAIN_TITLE, MAIN_ROLE);
            for kind in WindowKind::INFO.into_iter().chain(
                crate::model::TempKind::ALL
                    .into_iter()
                    .map(WindowKind::Temp),
            ) {
                claim(&kind.title(), &kind.role());
            }
            out
        });
        for (id, role) in claims {
            self.ipc.identify(&id, &role);
        }
    }

    pub fn full_overview(&self) {
        for kind in [
            WindowKind::Cpu,
            WindowKind::Gpu,
            WindowKind::Memory,
            WindowKind::Network,
            WindowKind::Disk,
            WindowKind::Globe,
        ] {
            self.open_window_kind(kind);
        }
        let generation = self.overview_generation.get() + 1;
        self.overview_generation.set(generation);
        self.overview_pending.set(true);
        self.ipc.request_geometry();
        self.try_arrange_overview();
        let state = self.clone();
        set_timeout(Duration::from_millis(4000), move || {
            if state.overview_generation.get() == generation {
                state.overview_pending.set(false);
            }
        });
    }

    fn try_arrange_overview(&self) {
        if !self.overview_pending.get_untracked() {
            return;
        }
        let arranged = self.ipc_data.with(|data| {
            let roles = [
                MAIN_ROLE,
                "minkamon.cpu",
                "minkamon.gpu",
                "minkamon.network",
                "minkamon.memory",
                "minkamon.disk",
                "minkamon.globe",
            ];
            let mut ids: Vec<(&str, String)> = Vec::new();
            for role in roles {
                let Some(window) = data.by_role(role) else {
                    return false;
                };
                ids.push((role, window.id.clone()));
            }
            let main = data.by_role(MAIN_ROLE).expect("checked above");
            let Some(usable) = data.usable.get(&main.monitor).copied() else {
                return false;
            };

            // The 0.4.0 monitor-page proportions from shell.qml, inflated by
            // the compositor's 14px chrome halo so visible borders land on
            // the grid.
            let pad = 10.0;
            let chrome = 14.0;
            let (w, h) = (usable.width, usable.height);
            let col_left = w * 0.32;
            let col_right = w * 0.30;
            let col_mid = w - col_left - col_right - pad * 4.0;
            let mem_h = (h - pad * 4.0) * 0.40;
            let disk_h = (h - pad * 4.0) * 0.32;
            let cpu_h = (h - pad * 4.0) * 0.36;
            let gpu_h = (h - pad * 4.0) * 0.26;
            let place = |role: &str, x: f64, y: f64, width: f64, height: f64| {
                if let Some((_, id)) = ids.iter().find(|(r, _)| *r == role) {
                    self.ipc.set_rect(
                        id,
                        RectF {
                            x: usable.x + x - chrome,
                            y: usable.y + y - chrome,
                            width: width + chrome * 2.0,
                            height: height + chrome * 2.0,
                        },
                    );
                }
            };
            place("minkamon.memory", pad, pad, col_left, mem_h);
            place("minkamon.disk", pad, pad * 2.0 + mem_h, col_left, disk_h);
            place(
                "minkamon.network",
                pad,
                pad * 3.0 + mem_h + disk_h,
                col_left,
                h - mem_h - disk_h - pad * 4.0,
            );
            place(MAIN_ROLE, col_left + pad * 2.0, pad, col_mid, h - pad * 2.0);
            place("minkamon.cpu", w - col_right - pad, pad, col_right, cpu_h);
            place(
                "minkamon.gpu",
                w - col_right - pad,
                pad * 2.0 + cpu_h,
                col_right,
                gpu_h,
            );
            place(
                "minkamon.globe",
                w - col_right - pad,
                pad * 3.0 + cpu_h + gpu_h,
                col_right,
                h - cpu_h - gpu_h - pad * 4.0,
            );
            true
        });
        if arranged {
            self.overview_pending.set(false);
        } else if self
            .ipc_data
            .with(|data| data.by_role(MAIN_ROLE).is_some() && data.usable.is_empty())
        {
            self.ipc.request_geometry();
        }
    }

    fn on_duplicate(&self) {
        if self.pad_mode.get_untracked() {
            self.pad_lifted.set(true);
            if let Some(handle) = self.pad_handle.borrow().as_ref() {
                handle.set_layer(Layer::Top);
            }
            let generation = self.pad_lift_generation.get() + 1;
            self.pad_lift_generation.set(generation);
            let state = self.clone();
            set_timeout(Duration::from_millis(4000), move || {
                if state.pad_lift_generation.get() == generation {
                    state.pad_lifted.set(false);
                    if let Some(handle) = state.pad_handle.borrow().as_ref() {
                        handle.set_layer(Layer::Bottom);
                    }
                }
            });
            return;
        }

        // Floating: the compositor is asked to bring the main window up,
        // on a thread of its own and a connection of its own (`raise.rs`),
        // unless the window is in front already.
        crate::raise::start();
        // What a raise has always done besides, and still does: this app's
        // own link to the compositor is started and asked for the windows
        // for a quarter of a second (`ipc_active`), so the windows' roles
        // are claimed from then on (`claim_roles`). The raise itself no
        // longer needs their answer.
        self.raise_pending.set(true);
        self.ipc.ensure_started();
        self.ipc.request_windows();
        let state = self.clone();
        set_timeout(Duration::from_millis(250), move || {
            state.raise_pending.set(false);
        });
    }

    fn service_tick(&self) {
        let tick = self.service_tick.get() + 1;
        self.service_tick.set(tick);

        // A launch turned away asks for the window. It is read here, on
        // the thread that draws, and not on a thread of its own
        // (`Instance::on_turned_away`): on the ScreenPad the answer is to
        // lift the layer, which only this thread can do. Requests are not
        // for MinkaMon: dropping one closes its connection.
        let turned_away = self.instance.as_ref().is_some_and(|instance| {
            let events = instance.events().try_iter();
            events
                .filter(|event| matches!(event, Event::TurnedAway))
                .count()
                > 0
        });
        if turned_away {
            self.on_duplicate();
        }
        if tick % 5 == 1 {
            self.poll_settings();
            self.prune_window_handles();
        }
        self.tick_link();
    }

    /// What every tick does for the link to the compositor. The compositor's
    /// events are not waited for here: each is handled as it arrives
    /// (`on_ipc_event`).
    fn tick_link(&self) {
        let active = self.ipc_active();
        let leader = !self.open_windows.with_untracked(|open| open.is_empty())
            && (self.pad_mode.get_untracked()
                || matches!(
                    self.main_host.get_untracked(),
                    MainHost::Floating | MainHost::Pad(_)
                ));
        self.leader_visible.set_if_changed(leader);
        if active {
            // Asked on every tick, not only for the answer: the request
            // renews the compositor's two-second lease for `windows.rects`,
            // which it sends only to a client that holds one.
            self.ipc.ensure_started();
            self.ipc.request_windows();
        }
    }

    /// Makes the way for the compositor's events at `socket` to this
    /// thread (`IpcController::listen`). Called from `start_services`, and
    /// so from the app's root, under whose owner the way then lives: for as
    /// long as MinkaMon runs, whichever of its windows come and go.
    fn listen(&self, socket: Option<PathBuf>) {
        let state = self.clone();
        self.ipc
            .listen(socket, move |event| state.on_ipc_event(event));
    }

    /// Folds one event from the compositor into the state. It runs on the UI
    /// thread as the event arrives, before the next frame, and several that
    /// arrived together run one after another in the order they came.
    fn on_ipc_event(&self, event: IpcEvent) {
        if !self.ipc_data.is_alive() {
            return;
        }
        // The data is changed first, and what follows reads it again and
        // asks the compositor: that runs once `update` has returned.
        let update = self.ipc_data.update(|data| data.apply_event(event));
        if update.just_connected && self.ipc_active() {
            self.ipc.request_windows();
            if self.overview_pending.get_untracked() {
                self.ipc.request_geometry();
            }
        }
        if update.windows_changed {
            self.claim_roles();
            self.try_arrange_overview();
        }
        if update.geometry_changed {
            self.try_arrange_overview();
        }
    }
}

fn schedule_service(state: AppState) {
    set_timeout(Duration::from_millis(200), move || {
        state.service_tick();
        schedule_service(state);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::tests::{ARRIVED, wait};
    use anti_webui::core::Ui;
    use anti_webui::core::window::{WindowId, current_window, in_window, start_root, take_opens};
    use minka_ipc::fake::Fake;
    use serde_json::json;

    /// A MinkaMon as `Shell::run` starts one, with no surface: a root that
    /// lives as long as the app, and in it the state and its way for the
    /// compositor's events.
    struct Running {
        state: AppState,
        /// The root, which is a window with no surface to the toolkit.
        root: WindowId,
    }

    /// Starts a root as the toolkit's `run_shell` does and, in it, what
    /// `shell_root` starts through `start_services`, less what wants a
    /// session: the sampler (a process), the settings file, the outputs and
    /// the claim to the instance's lock. The compositor is `fake`. The
    /// service ticker is set up as in the app and never fires: a test runs
    /// the channel and no timer (`wait`).
    fn monitor(fake: &Fake) -> Running {
        let made: Rc<RefCell<Option<AppState>>> = Rc::default();
        let out = made.clone();
        let socket = fake.socket.clone();
        let handle = current_window();
        let root = handle.id();
        start_root(
            handle,
            Box::new(move || {
                let state = AppState::with(None);
                state.listen(Some(socket));
                schedule_service(state.clone());
                *out.borrow_mut() = Some(state);
            }),
        );
        let state = made.borrow_mut().take().expect("the root ran");
        Running { state, root }
    }

    /// The main window floats and a satellite is open beside it: what makes
    /// MinkaMon talk to the compositor (`ipc_active`).
    fn open_a_satellite(state: &AppState) {
        state.main_host.set(MainHost::Floating);
        state.open_windows.update(|open| open.push(WindowKind::Cpu));
    }

    /// A window as `workspaces.get` gives it, 300 by 200 at (`x`, 20).
    fn window(id: &str, title: &str, role: Option<&str>, x: f64) -> Value {
        json!({
            "id": id,
            "title": title,
            "role": role,
            "minimized": false,
            "fullscreen": false,
            "lastFocusedAt": 1.0,
            "rect": { "x": x, "y": 20.0, "width": 300.0, "height": 200.0 },
        })
    }

    /// A `workspaces.get` result: one monitor with one workspace, and on it
    /// `windows`.
    fn view(windows: &[Value]) -> Value {
        json!({
            "currentMonitor": "eDP-1",
            "monitors": [{
                "name": "eDP-1",
                "workspaces": [{ "index": 1, "active": true, "windows": windows }],
            }],
        })
    }

    /// The main window and the CPU satellite, each with the role MinkaMon
    /// claims for it.
    fn claimed() -> Vec<Value> {
        let cpu = WindowKind::Cpu;
        vec![
            window("w1", MAIN_TITLE, Some(MAIN_ROLE), 100.0),
            window("w2", &cpu.title(), Some(&cpu.role()), 700.0),
        ]
    }

    /// A session with `windows`, which answers nothing else.
    fn session(windows: Vec<Value>) -> impl Fn(&Value) -> Option<Value> + Send + 'static {
        move |request| {
            (request["method"] == "workspaces.get").then(|| json!({ "result": view(&windows) }))
        }
    }

    /// The windows the state holds, in the view's order: (id, where its
    /// left edge is).
    fn held(state: &AppState) -> Vec<(String, f64)> {
        state.ipc_data.with_untracked(|data| {
            data.windows
                .iter()
                .map(|window| (window.id.clone(), window.rect.x))
                .collect()
        })
    }

    fn connected(state: &AppState) -> bool {
        state.ipc_data.with_untracked(|data| data.connected)
    }

    /// How many times the service ticker has fired.
    fn ticks(state: &AppState) -> u64 {
        state.service_tick.get()
    }

    /// A `windows.rects` payload that puts the window `id` at (`x`, 48).
    fn moved(id: &str, x: f64) -> Value {
        json!({ "windows": [{ "id": id, "x": x, "y": 48.0, "width": 300.0, "height": 200.0 }] })
    }

    #[test]
    fn on_connecting_the_windows_are_asked_for_and_their_roles_claimed() {
        // The main window has no role yet; the satellite has its own.
        let cpu = WindowKind::Cpu;
        let fake = Fake::new(
            "mon-connect",
            session(vec![
                window("w1", MAIN_TITLE, None, 100.0),
                window("w2", &cpu.title(), Some(&cpu.role()), 700.0),
            ]),
        );
        let Running { state, .. } = monitor(&fake);
        open_a_satellite(&state);
        // As MinkaMon starts: no client, and nothing is known.
        assert!(!state.ipc.started());
        assert!(!connected(&state));
        assert_eq!(held(&state), []);

        // What the first tick with a satellite open does, and a raise. A
        // second time starts no second client.
        state.ipc.ensure_started();
        state.ipc.ensure_started();
        wait("the windows and the claim", || fake.received().len() == 2);
        assert!(connected(&state));
        assert_eq!(
            held(&state),
            [("w1".to_owned(), 100.0), ("w2".to_owned(), 700.0)]
        );
        // On connecting the windows were asked for, under the token of the
        // lease for `windows.rects`. When they came, the role of the main
        // window was claimed, and no other: the satellite has its own.
        let received = fake.received();
        assert_eq!(received[0].1["method"], "workspaces.get");
        assert_eq!(received[0].1["params"], json!({ "rectsLease": "minkamon" }));
        assert_eq!(received[1].1["method"], "windows.identify");
        assert_eq!(
            received[1].1["params"],
            json!({ "windowId": "w1", "role": MAIN_ROLE })
        );
        assert!(received.iter().all(|(connection, _)| *connection == 1));
        // It took no tick: the ticker has not fired.
        assert_eq!(ticks(&state), 0);
    }

    #[test]
    fn a_view_the_compositor_broadcasts_is_folded_in_with_no_timer_firing() {
        let fake = Fake::new("mon-broadcast", session(claimed()));
        let Running { state, .. } = monitor(&fake);
        open_a_satellite(&state);
        state.ipc.ensure_started();
        wait("the first windows", || held(&state).len() == 2);

        let gpu = WindowKind::Gpu;
        let mut now = claimed();
        now.push(window("w3", &gpu.title(), Some(&gpu.role()), 1300.0));
        fake.broadcast("workspaces.changed", view(&now));
        wait("the broadcast windows", || held(&state).len() == 3);
        assert_eq!(held(&state)[2], ("w3".to_owned(), 1300.0));
        // Only the channel ran. The 200 ms ticker is set up, as in the app,
        // and has not fired once: the windows changed without it.
        assert_eq!(ticks(&state), 0);
        // Every window has its role, so nothing was asked but the windows,
        // on connecting.
        assert_eq!(fake.methods(), ["workspaces.get"]);
    }

    #[test]
    fn a_windows_rects_message_moves_a_window_with_no_timer_firing() {
        let fake = Fake::new("mon-rects", session(claimed()));
        let Running { state, .. } = monitor(&fake);
        open_a_satellite(&state);
        state.ipc.ensure_started();
        wait("the first windows", || held(&state).len() == 2);

        // What the compositor sends a lease holder as a window is dragged.
        fake.broadcast("windows.rects", moved("w2", 640.0));
        wait("the moved window", || held(&state)[1].1 == 640.0);
        let satellite = state
            .ipc_data
            .with_untracked(|data| data.windows[1].clone());
        assert_eq!(
            satellite.rect,
            RectF {
                x: 640.0,
                y: 48.0,
                width: 300.0,
                height: 200.0,
            }
        );
        // The main window stays where it was, and the leader line's other
        // end with it.
        assert_eq!(held(&state)[0], ("w1".to_owned(), 100.0));
        assert_eq!(ticks(&state), 0);
        assert_eq!(fake.methods(), ["workspaces.get"]);
    }

    #[test]
    fn a_broadcast_minkamon_does_not_handle_never_reaches_the_ui_thread() {
        let fake = Fake::new("mon-unhandled", session(claimed()));
        let Running { state, .. } = monitor(&fake);
        open_a_satellite(&state);
        state.ipc.ensure_started();
        wait("the first windows", || held(&state).len() == 2);
        // Two events have reached this thread: "connected", and the answer.
        assert_eq!(ARRIVED.get(), 2);

        // Three lines in one write: two broadcasts MinkaMon has no use for
        // (the compositor sends every client every broadcast), then one it
        // handles. They come down one connection in order, so once the last
        // has arrived the first two have been through MinkaIPC's thread.
        fake.say(format!(
            "{}\n{}\n{}",
            json!({ "event": "snap.preview", "payload": { "monitor": "eDP-1" } }),
            json!({ "event": "ui.startMenu", "payload": { "action": "toggle" } }),
            json!({ "event": "windows.rects", "payload": moved("w2", 640.0) }),
        ));
        wait("the moved window", || held(&state)[1].1 == 640.0);
        assert_eq!(ARRIVED.get(), 3, "only windows.rects came through");
    }

    #[test]
    fn events_still_arrive_after_the_window_that_started_the_client_has_closed() {
        let fake = Fake::new("mon-later", session(claimed()));
        let Running { state, root } = monitor(&fake);
        open_a_satellite(&state);
        assert!(!state.ipc.started());

        // The main window: opened from the root after the way was made, a
        // window of its own with an owner of its own. The client is started
        // in it, as a click on "overview" there starts it when no tick has
        // yet (`full_overview` asks for the geometry).
        let asking = state.clone();
        in_window(root, || {
            open_window(WindowOptions::new().title("later"), move || {
                asking.ipc.request_geometry();
                div()
            });
        });
        let mut opens = take_opens();
        assert_eq!(opens.len(), 1, "one window was asked for");
        let mut main = Ui::open(opens.remove(0));
        main.update();
        assert_ne!(main.window(), root);
        assert!(state.ipc.started());

        // The main window goes, as it does when the ScreenPad takes MinkaMon
        // over: what its root owns is disposed, and its window is forgotten.
        main.close();

        // The way was made in the app's root, not in that window, so it is
        // still there: the connection is heard of and the windows asked for
        // and held,
        wait("the windows", || held(&state).len() == 2);
        assert!(connected(&state));
        // and a window that moves is followed.
        fake.broadcast("windows.rects", moved("w2", 640.0));
        wait("the moved window", || held(&state)[1].1 == 640.0);
        assert_eq!(ticks(&state), 0);
    }

    #[test]
    fn every_tick_asks_for_the_windows_while_a_satellite_is_open_and_none_otherwise() {
        let fake = Fake::new("mon-lease", |_| None);
        let Running { state, .. } = monitor(&fake);
        // No satellite: a tick starts no client,
        state.tick_link();
        assert!(!state.ipc.started());
        assert!(!state.leader_visible.get_untracked());
        // and when one is started (a raise does that), neither connecting
        // nor a tick asks anything.
        state.ipc.ensure_started();
        wait("the connection", || connected(&state));
        state.tick_link();

        // A satellite is open: every tick asks for the windows, under the
        // token that renews the lease for `windows.rects`.
        open_a_satellite(&state);
        state.tick_link();
        state.tick_link();
        assert!(state.leader_visible.get_untracked());

        // It closes: the ticks ask no more. A request of another kind after
        // them, to tell what was sent before it: requests go down one
        // connection in order.
        state.open_windows.update(|open| open.clear());
        state.tick_link();
        state.tick_link();
        assert!(!state.leader_visible.get_untracked());
        state.ipc.request_geometry();
        let asked: Vec<(Value, Value)> = fake
            .wait_for(3)
            .into_iter()
            .map(|(_, request)| (request["method"].clone(), request["params"].clone()))
            .collect();
        let lease = json!({ "rectsLease": "minkamon" });
        assert_eq!(
            asked,
            [
                (json!("workspaces.get"), lease.clone()),
                (json!("workspaces.get"), lease),
                (json!("debug.geometry"), json!({})),
            ]
        );
    }

    #[test]
    fn an_overview_is_arranged_as_the_answers_arrive() {
        // The seven windows of an overview, in the order of their ids, each
        // with its role, on a monitor whose usable area is 1920 by 1080.
        const ROLES: [&str; 7] = [
            MAIN_ROLE,
            "minkamon.cpu",
            "minkamon.gpu",
            "minkamon.network",
            "minkamon.memory",
            "minkamon.disk",
            "minkamon.globe",
        ];
        let windows: Vec<Value> = ROLES
            .iter()
            .enumerate()
            .map(|(at, role)| window(&format!("w{at}"), "a window", Some(role), 100.0))
            .collect();
        let geometry = json!({ "usable": {
            "eDP-1": { "x": 0.0, "y": 0.0, "width": 1920.0, "height": 1080.0 },
        } });
        let fake = Fake::new("mon-overview", move |request| {
            let result = match request["method"].as_str() {
                Some("workspaces.get") => view(&windows),
                Some("debug.geometry") => geometry.clone(),
                _ => return None,
            };
            Some(json!({ "result": result }))
        });
        let Running { state, root } = monitor(&fake);

        // The click on "overview". It asks for the six satellites, which no
        // test opens, and starts the client.
        in_window(root, || state.full_overview());
        assert_eq!(take_opens().len(), 6);
        assert!(state.overview_pending.get_untracked());
        assert!(state.ipc.started());

        // Connected, the windows, the geometry: as the last of them arrives
        // each window is put in its place, and the overview is done.
        wait("the windows to be placed", || {
            fake.asked("windows.setRect").len() == 7
        });
        assert!(!state.overview_pending.get_untracked());
        let placed = fake.asked("windows.setRect");
        let ids: Vec<&str> = placed
            .iter()
            .map(|(_, request)| request["params"]["windowId"].as_str().unwrap())
            .collect();
        // Memory, disk and network down the left, the main window in the
        // middle, CPU, GPU and the globe down the right.
        assert_eq!(ids, ["w4", "w5", "w3", "w0", "w1", "w2", "w6"]);
        // Memory: 10 from the corner, 32% of the width and 40% of the
        // height less the gaps, and 14 more on every side for the frame the
        // compositor draws.
        assert_eq!(
            placed[0].1["params"],
            json!({ "windowId": "w4", "x": -4.0, "y": -4.0, "width": 642.0, "height": 444.0 })
        );
        assert!(!fake.asked("workspaces.get").is_empty());
        assert!(!fake.asked("debug.geometry").is_empty());
        // No tick took part.
        assert_eq!(ticks(&state), 0);
    }

    #[test]
    fn a_session_that_goes_is_said_and_the_next_is_asked_for_its_windows() {
        let fake = Fake::new("mon-gone", session(claimed()));
        let Running { state, .. } = monitor(&fake);
        open_a_satellite(&state);
        state.ipc.ensure_started();
        wait("the first windows", || held(&state).len() == 2);
        assert!(connected(&state));

        // The session goes, and stays away until this test has looked.
        fake.leave();
        wait("the disconnect", || !connected(&state));
        // The windows it last told of stay as they were.
        assert_eq!(held(&state).len(), 2);

        // A session is there again: MinkaIPC finds it within a second, and
        // its windows are asked for, on the new connection.
        fake.come_back();
        wait("the new session to be asked", || {
            fake.asked("workspaces.get").len() == 2
        });
        assert!(connected(&state));
        let asked = fake.asked("workspaces.get");
        assert_eq!((asked[0].0, asked[1].0), (1, 2));
        assert_eq!(ticks(&state), 0);
    }
}
