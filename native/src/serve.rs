use crate::command::{action_worker_loop, enqueue_command, parse_log_reading_cmd};
use crate::handlers::{
    reconcile_name_handler, reconcile_structure_handlers, reconcile_window_handlers,
};
use crate::labels::{
    control_signal, is_actuable, teams_webcam_in_use, CAMERA_LABELS, HAND_LABELS, MUTE_LABELS,
};
use crate::meeting::{cached_elem, locate_meeting, MeetingCache};
use crate::presence::{presence_reader_loop, presence_watcher_loop, PresenceEvent};
use crate::snapshot::{
    known, now_ms, Controls, Presence, PresenceState, Signal, Signals, Snapshot, SCHEMA,
};
use std::io::{BufRead, ErrorKind, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uiautomation::types::Handle;
use uiautomation::UIAutomation;
use windows::core::{w, BOOL};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM};
use windows::Win32::System::Registry::{
    RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_NOTIFY,
    REG_NOTIFY_CHANGE_LAST_SET,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, IsWindowVisible,
};

#[derive(Default)]
struct Desktop {
    teams: Vec<isize>,
    sharing: bool,
}

const SHARING_PREFIX: &str = "Sharing control bar";

impl Desktop {
    fn record(&mut self, hwnd: isize, class: &[u16], title: &[u16]) {
        if class.iter().copied().eq("TeamsWebView".encode_utf16()) {
            self.teams.push(hwnd);
        }
        self.sharing |= title
            .iter()
            .copied()
            .take(SHARING_PREFIX.len())
            .eq(SHARING_PREFIX.encode_utf16());
    }

    fn scan() -> Self {
        unsafe extern "system" fn visit(hwnd: HWND, context: LPARAM) -> BOOL {
            if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                let mut class = [0; 256];
                let mut title = [0; SHARING_PREFIX.len() + 1];
                let n = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
                let m = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
                let desktop = unsafe { &mut *(context.0 as *mut Desktop) };
                desktop.record(hwnd.0 as isize, &class[..n], &title[..m]);
            }
            BOOL(1)
        }

        let mut desktop = Self::default();
        // EnumWindows invokes the callback synchronously; no UIA calls inside the walk.
        let context = LPARAM(std::ptr::from_mut(&mut desktop) as isize);
        if let Err(error) = unsafe { EnumWindows(Some(visit), context) } {
            eprintln!("snapshot enumeration failed: {error}");
        }
        desktop
    }
}

pub(crate) fn failure_context(target: Option<isize>, enabled: Option<bool>) -> String {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowLongW, IsIconic, IsWindow, GWL_STYLE, WS_DISABLED,
    };

    let desktop = Desktop::scan();
    let others = desktop.teams.iter().filter(|&&h| Some(h) != target).count();
    let window = target
        .map(|h| HWND(h as *mut _))
        .filter(|&h| unsafe { IsWindow(Some(h)).as_bool() });
    let flag = |value| match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    format!(
        "otherVisibleTeamsWindows={others} foreground={} minimised={} windowDisabled={} controlEnabled={}",
        flag(window.map(|h| unsafe { GetForegroundWindow() == h })),
        flag(window.map(|h| unsafe { IsIconic(h).as_bool() })),
        flag(window.map(|h| unsafe { GetWindowLongW(h, GWL_STYLE) as u32 & WS_DISABLED.0 != 0 })),
        flag(enabled),
    )
}

#[derive(Clone, Copy)]
struct Stage {
    name: &'static str,
    start: Instant,
}

static ACTIVE: std::sync::Mutex<Option<Stage>> = std::sync::Mutex::new(None);

fn stage(next: Option<&'static str>) {
    let now = Instant::now();
    let previous = std::mem::replace(
        &mut *ACTIVE.lock().unwrap(),
        next.map(|name| Stage { name, start: now }),
    );
    if let Some(previous) = previous {
        let ms = now.duration_since(previous.start).as_millis();
        if ms >= 500 {
            eprintln!("snapshot completed stage={} elapsedMs={ms}", previous.name);
        }
    }
}

pub(crate) fn build_snapshot(
    automation: &UIAutomation,
    cache: &mut MeetingCache,
    presence: &PresenceState,
) -> Snapshot {
    build_snapshot_with_windows(automation, cache, presence).0
}

fn build_snapshot_with_windows(
    automation: &UIAutomation,
    cache: &mut MeetingCache,
    presence: &PresenceState,
) -> (Snapshot, Vec<isize>) {
    let mut snap = Snapshot {
        schema: SCHEMA,
        ts: now_ms(),
        teams_running: false,
        in_meeting: false,
        signals: Signals {
            mute: Signal::unknown(),
            camera: Signal::unknown(),
            hand: Signal::unknown(),
            sharing: Signal::unknown(),
        },
        controls: Controls {
            leave: false,
            react: false,
        },
        presence: presence.clone(),
    };

    stage(Some("windows"));
    let Desktop { teams, sharing } = Desktop::scan();
    let team_windows = teams.clone();
    snap.teams_running = !teams.is_empty();
    stage(Some("teams-elements"));
    let candidates: Vec<_> = teams
        .into_iter()
        .filter_map(|h| automation.element_from_handle(Handle::from(h)).ok())
        .collect();

    stage(Some("meeting"));
    if let Some(m) = locate_meeting(automation, cache, &candidates) {
        stage(Some("microphone-lookup"));
        // The mic read is the liveness gate: present => in a meeting (else drop the cache and bail).
        match cached_elem(automation, cache, &m, "microphone-button") {
            Some(mic) => {
                snap.in_meeting = true;
                snap.teams_running = true;
                stage(Some("microphone-state"));
                snap.signals.mute = control_signal(&mic, MUTE_LABELS);
                stage(Some("camera"));
                snap.signals.camera = match cached_elem(automation, cache, &m, "video-button") {
                    Some(video) => control_signal(&video, CAMERA_LABELS),
                    None => Signal::unknown(),
                };
                stage(Some("hand"));
                snap.signals.hand = match cached_elem(automation, cache, &m, "raisehands-button") {
                    Some(hand) => control_signal(&hand, HAND_LABELS),
                    None => Signal::unknown(),
                };
                stage(Some("leave"));
                snap.controls.leave = cached_elem(automation, cache, &m, "hangup-button")
                    .is_some_and(|element| is_actuable(&element));
                stage(Some("reaction"));
                snap.controls.react = cached_elem(automation, cache, &m, "reaction-menu-button")
                    .is_some_and(|element| is_actuable(&element));
                snap.signals.sharing = known(sharing, "uia-window");
            }
            None => cache.rebind(None),
        }
    }

    if !snap.teams_running && snap.presence.value != Presence::Unknown {
        snap.presence.value = Presence::Unknown;
        snap.presence.known = false;
    }

    stage(None);
    (snap, team_windows)
}

/// Messages multiplexed by the service loop.
pub(crate) enum Msg {
    Cmd(String),
    Ping,
    Observed(crate::command::Observation),
    Snapshot(String, bool, Option<isize>),
    Started(String),
    Result(String),
    Presence(Presence),
    Eof,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Sender<Msg>>();
};

pub(crate) fn emit_line(s: &str) -> bool {
    let out = std::io::stdout();
    let mut h = out.lock();
    writeln!(h, "{s}").and_then(|_| h.flush()).is_ok()
}

fn heartbeat_line() -> String {
    serde_json::json!({ "type": "heartbeat", "schema": SCHEMA, "ts": now_ms() }).to_string()
}

pub(crate) fn start_heartbeat_writer() {
    std::thread::spawn(|| loop {
        if !emit_line(&heartbeat_line()) {
            break;
        }
        let active = *ACTIVE.lock().unwrap();
        if let Some(active) = active {
            let ms = active.start.elapsed().as_millis();
            if ms >= 1000 {
                eprintln!("snapshot pending stage={} elapsedMs={ms}", active.name);
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    });
}

fn snapshot_loop(
    automation: &UIAutomation,
    tx: Sender<Msg>,
    requests: mpsc::Receiver<(PresenceState, Option<String>)>,
) {
    let mut cache = MeetingCache::new();
    let mut name_reg = None;
    let mut structure_regs = Vec::new();
    let mut window_reg = None;
    let mut retired_name_regs = Vec::new();
    let mut retired_structure_regs = Vec::new();
    let mut retired_window_regs = Vec::new();
    let mut window_reg_attempts = 0;
    for (presence, refresh) in requests {
        stage(Some("window-handlers"));
        if refresh.is_some() {
            cache = MeetingCache::new();
        }
        if reconcile_window_handlers(
            automation,
            &mut window_reg,
            &mut retired_window_regs,
            &mut window_reg_attempts,
            &tx,
        ) {
            eprintln!("teamdeck-helper: window event handlers failed after 3 attempts; relying on the tick");
        }
        let (snap, mut team_windows) =
            build_snapshot_with_windows(automation, &mut cache, &presence);
        if snap.in_meeting {
            if let Some(hwnd) = cache.hwnd {
                if !team_windows.contains(&hwnd) {
                    team_windows.push(hwnd);
                }
            }
        }
        stage(Some("structure-handlers"));
        reconcile_structure_handlers(
            automation,
            &mut structure_regs,
            &mut retired_structure_regs,
            &team_windows,
            &tx,
        );
        stage(Some("name-handler"));
        reconcile_name_handler(
            automation,
            &mut name_reg,
            &mut retired_name_regs,
            cache.hwnd,
            snap.in_meeting,
            &tx,
        );
        stage(Some("publish"));
        let mut value = serde_json::to_value(&snap).expect("serialisable snapshot");
        value["type"] = serde_json::json!("snapshot");
        if let Some(id) = refresh {
            value["refresh"] = id.into();
        }
        if tx
            .send(Msg::Snapshot(
                value.to_string(),
                snap.in_meeting,
                cache.hwnd,
            ))
            .is_err()
        {
            break;
        }
        stage(None);
    }
}

#[derive(Default)]
struct Scan {
    running: bool,
    dirty: bool,
    invalidated: bool,
}

impl Scan {
    fn request(&mut self, invalidate: bool) {
        self.dirty = true;
        self.invalidated |= self.running && invalidate;
    }

    fn begin(&mut self) -> bool {
        if self.running || !self.dirty {
            return false;
        }
        self.running = true;
        self.dirty = false;
        true
    }

    fn complete(&mut self) -> bool {
        self.running = false;
        !std::mem::take(&mut self.invalidated)
    }
}

fn effective_tick(in_meeting: bool, meeting_tick: Duration, idle_tick: Duration) -> Duration {
    if in_meeting {
        meeting_tick
    } else {
        idle_tick
    }
}

fn camera_reader_loop(tx: Sender<Msg>) {
    loop {
        let mut key = HKEY::default();
        let webcam_status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w!(
                    r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam"
                ),
                None,
                KEY_NOTIFY,
                &mut key,
            )
        };
        let mut owned = webcam_status == ERROR_SUCCESS;
        if !owned {
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager"),
                    None,
                    KEY_NOTIFY,
                    &mut key,
                )
            };
            if status != ERROR_SUCCESS {
                key = HKEY_CURRENT_USER;
            } else {
                owned = true;
            }
        }
        let mut previous = teams_webcam_in_use();
        while unsafe { RegNotifyChangeKeyValue(key, true, REG_NOTIFY_CHANGE_LAST_SET, None, false) }
            == ERROR_SUCCESS
        {
            let current = teams_webcam_in_use();
            if current != previous {
                previous = current;
                if tx.send(Msg::Ping).is_err() {
                    if owned {
                        let _ = unsafe { RegCloseKey(key) };
                    }
                    return;
                }
            }
        }
        if owned {
            let _ = unsafe { RegCloseKey(key) };
        }
        if tx.send(Msg::Ping).is_err() {
            return;
        }
    }
}

/// Persistent service: streams snapshots, heartbeats and command results on stdout.
pub(crate) fn serve(automation: &UIAutomation) {
    let (tx, rx) = mpsc::channel::<Msg>();
    let (requests, scans) = mpsc::channel();
    let events = tx.clone();
    std::thread::spawn(move || dispatch(events, rx, requests));
    snapshot_loop(automation, tx, scans);
}

fn dispatch(
    tx: Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    requests: Sender<(PresenceState, Option<String>)>,
) {
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(line) => {
                        if tx.send(Msg::Cmd(line)).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::InvalidData => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send(Msg::Eof);
        });
    }

    let (action_tx, action_rx) = mpsc::sync_channel(crate::command::QUEUE_CAPACITY);
    {
        let tx = tx.clone();
        std::thread::spawn(move || action_worker_loop(action_rx, tx));
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || camera_reader_loop(tx));
    }

    let (presence_control, presence_rx) = mpsc::channel();
    let presence_enabled = Arc::new(AtomicBool::new(false));
    {
        let tx = tx.clone();
        std::thread::spawn(move || presence_reader_loop(tx, presence_rx));
    }
    {
        let control = presence_control.clone();
        let enabled = Arc::clone(&presence_enabled);
        std::thread::spawn(move || presence_watcher_loop(control, enabled));
    }
    let mut current_presence = PresenceState::disabled();
    let meeting_tick = Duration::from_secs(5);
    let idle_tick = Duration::from_secs(15);
    let mut scan = Scan::default();
    scan.request(false);
    let mut refresh: Option<String> = None;
    let mut in_meeting = false;
    let mut worker_window = None;
    let mut last_emit = Instant::now();
    loop {
        let tick = effective_tick(in_meeting, meeting_tick, idle_tick);
        if !scan.running && last_emit.elapsed() >= tick {
            scan.request(false);
        }
        if scan.begin()
            && requests
                .send((current_presence.clone(), refresh.clone()))
                .is_err()
        {
            break;
        }
        let message = if scan.running {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(tick.saturating_sub(last_emit.elapsed()))
        };
        match message {
            Ok(Msg::Cmd(line)) => {
                if let Some(id) = serde_json::from_str::<serde_json::Value>(&line)
                    .ok()
                    .filter(|v| v["cmd"] == "refresh")
                    .and_then(|v| v["arg"].as_str().map(String::from))
                {
                    refresh = Some(id);
                    scan.request(true);
                } else if let Some(on) = parse_log_reading_cmd(&line) {
                    presence_enabled.store(on, Ordering::Release);
                    if presence_control.send(PresenceEvent::Enabled(on)).is_err() {
                        eprintln!("teamdeck-helper: presence reader unavailable");
                    }
                    if on {
                        current_presence = PresenceState::seeking();
                    } else {
                        current_presence = PresenceState::disabled();
                    }
                    scan.request(true);
                } else if let Some(result) = enqueue_command(&line, &action_tx) {
                    if !emit_line(&result) {
                        break;
                    }
                }
            }
            Ok(Msg::Ping) => scan.request(false),
            Ok(Msg::Observed(event)) => {
                if action_tx
                    .try_send(crate::command::Input::Observed(event))
                    .is_err()
                {
                    eprintln!("teamdeck-helper: event delivery deferred to state reconciliation");
                }
                scan.request(false);
            }
            Ok(Msg::Snapshot(line, active, hwnd)) => {
                if scan.complete() {
                    let window = hwnd.filter(|_| active);
                    if window != worker_window || refresh.is_some() {
                        if action_tx
                            .try_send(crate::command::Input::Meeting(window))
                            .is_ok()
                        {
                            worker_window = window;
                        } else {
                            eprintln!("teamdeck-helper: could not prepare command controls");
                        }
                    }
                    if !emit_line(&line) {
                        break;
                    }
                    refresh = None;
                    in_meeting = active;
                    last_emit = Instant::now();
                }
            }
            Ok(Msg::Started(line)) => {
                if !emit_line(&line) {
                    break;
                }
            }
            Ok(Msg::Presence(p)) => {
                if presence_enabled.load(Ordering::Acquire) {
                    current_presence = PresenceState::from_value(p);
                    scan.request(false);
                }
            }
            Ok(Msg::Result(line)) => {
                if !emit_line(&line) {
                    break;
                }
                scan.request(true);
            }
            Ok(Msg::Eof) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => scan.request(false),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_target_and_unreadable_control_are_not_reported_as_disabled() {
        let context = failure_context(None, None);
        assert!(context.ends_with(
            "foreground=unknown minimised=unknown windowDisabled=unknown controlEnabled=unknown"
        ));
    }

    #[test]
    fn only_teams_windows_become_candidates_but_sharing_can_be_a_sibling() {
        let wide = |text: &str| text.encode_utf16().collect::<Vec<_>>();
        let mut desktop = Desktop::default();
        desktop.record(1, &wide("TeamsWebViewOther"), &wide("Sharing control"));
        assert!(!desktop.sharing);
        desktop.record(2, &wide("Other"), &wide("Sharing control bar - Teams"));
        desktop.record(3, &wide("TeamsWebView"), &[]);
        assert!(desktop.sharing);
        assert_eq!(desktop.teams, [3]);
    }

    #[test]
    fn a_result_invalidates_an_older_scan_and_coalesces_follow_up_events() {
        let mut scan = Scan::default();
        scan.request(false);
        assert!(scan.begin());
        scan.request(true);
        for _ in 0..100 {
            scan.request(false);
            assert!(!scan.begin());
        }
        assert!(!scan.complete(), "do not publish pre-command state");
        assert!(scan.begin());
        assert!(scan.complete());
        assert!(!scan.begin());
    }

    #[test]
    fn ordinary_notifications_do_not_starve_snapshot_delivery() {
        let mut scan = Scan::default();
        scan.request(false);
        for _ in 0..10 {
            assert!(scan.begin());
            scan.request(false);
            assert!(scan.complete());
        }
    }

    #[test]
    fn heartbeat_line_has_the_versioned_contract() {
        let value: serde_json::Value = serde_json::from_str(&heartbeat_line()).unwrap();
        assert_eq!(value["type"], "heartbeat");
        assert_eq!(value["schema"], SCHEMA);
        assert!(value["ts"].is_number());
    }

    #[test]
    fn effective_tick_is_short_in_meeting_and_long_otherwise() {
        let meeting = Duration::from_secs(5);
        let idle = Duration::from_secs(15);
        assert_eq!(
            effective_tick(true, meeting, idle),
            meeting,
            "in a meeting: short backstop bounds a missed mute/leave"
        );
        assert_eq!(
            effective_tick(false, meeting, idle),
            idle,
            "out of a meeting: long backstop, events catch a meeting starting"
        );
    }
}
