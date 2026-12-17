//! Single-threaded background worker actor coordinating Tapo LAN operations,
//! DHCP auto-recovery, slider command coalescing, lockout protection, and
//! idle session reaping for ~0% idle CPU and minimal RAM.

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::task::JoinSet;

use crate::config::{AppConfig, BulbGroup, Preset};
use crate::tapo_client::{BulbAction, BulbBackend, BulbSnapshot, ClientError, TapoCredentials};

/// Idle period (while the control window is closed) before cached Tapo HTTP
/// handlers are dropped and the Windows working set is trimmed.
pub const DEFAULT_IDLE_REAP_TIMEOUT: Duration = Duration::from_secs(60);

/// Target selector for lighting commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulbTarget {
    All,
    Group(String),
    Device(String),
}

/// Commands dispatched from the Win32 UI thread to the worker thread.
#[derive(Debug, Clone)]
pub enum AppCommand {
    Discover,
    RefreshAll,
    ApplyAction {
        target: BulbTarget,
        action: BulbAction,
        seq: u64,
    },
    ApplyPreset {
        target: BulbTarget,
        preset: Preset,
        seq: u64,
    },
    SavePreset(Preset),
    DeletePreset(String),
    SaveGroup(BulbGroup),
    DeleteGroup(String),
    SaveCustomColors([u32; 16]),
    UpdateCredentials(Option<TapoCredentials>),
    SetWindowOpen(bool),
    Shutdown,
}

/// Snapshot emitted back to the Win32 UI thread whenever state changes.
#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub bulbs: Vec<BulbSnapshot>,
    pub groups: Vec<BulbGroup>,
    pub presets: Vec<Preset>,
    pub custom_colors: [u32; 16],
    pub has_credentials: bool,
    pub auth_halted: bool,
    pub busy: bool,
    pub status: String,
    /// Highest command sequence number finished by the worker (prevents slider rubberbanding).
    pub last_completed_seq: u64,
}

/// Platform callbacks injected into the worker so it stays testable on Linux.
pub struct WorkerHooks {
    pub enumerate_interfaces: Box<dyn Fn() -> Vec<(Ipv4Addr, Ipv4Addr)> + Send + Sync>,
    pub notify_ui: Box<dyn Fn() + Send + Sync>,
    pub trim_working_set: Box<dyn Fn() + Send + Sync>,
    pub idle_reap_timeout: Duration,
}

impl Default for WorkerHooks {
    fn default() -> Self {
        Self {
            enumerate_interfaces: Box::new(Vec::new),
            notify_ui: Box::new(|| {}),
            trim_working_set: Box::new(|| {}),
            idle_reap_timeout: DEFAULT_IDLE_REAP_TIMEOUT,
        }
    }
}

/// Handle held by the UI thread to send commands and read the latest snapshot.
pub struct WorkerHandle {
    tx: mpsc::Sender<AppCommand>,
    state: Arc<Mutex<UiSnapshot>>,
    next_seq: AtomicU64,
    join: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    pub fn next_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn send(&self, cmd: AppCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn snapshot(&self) -> UiSnapshot {
        self.state.lock().expect("ui state lock poisoned").clone()
    }

    pub fn shutdown(mut self) {
        let _ = self.tx.send(AppCommand::Shutdown);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Coalesces rapid bursts of continuous slider commands (`SetBrightness`,
/// `SetColorTemp`, `SetHueSat`) targeting the same bulb(s) so only the latest
/// value is transmitted to the firmware.
pub fn coalesce_queued_commands(mut pending: VecDeque<AppCommand>) -> VecDeque<AppCommand> {
    if pending.len() <= 1 {
        return pending;
    }

    let mut out: VecDeque<AppCommand> = VecDeque::with_capacity(pending.len());
    while let Some(cmd) = pending.pop_front() {
        let replace_idx = match &cmd {
            AppCommand::ApplyAction { target, action, .. } if is_coalescable(*action) => {
                out.iter().rposition(|prev| {
                    matches!(
                        prev,
                        AppCommand::ApplyAction {
                            target: pt,
                            action: pa,
                            ..
                        } if pt == target && same_coalesce_kind(*pa, *action)
                    )
                })
            }
            AppCommand::RefreshAll => out
                .iter()
                .rposition(|prev| matches!(prev, AppCommand::RefreshAll)),
            AppCommand::Discover => out
                .iter()
                .rposition(|prev| matches!(prev, AppCommand::Discover)),
            _ => None,
        };

        if let Some(idx) = replace_idx {
            out[idx] = cmd;
        } else {
            out.push_back(cmd);
        }
    }
    out
}

fn is_coalescable(action: BulbAction) -> bool {
    matches!(
        action,
        BulbAction::SetBrightness(_) | BulbAction::SetColorTemp(_) | BulbAction::SetHueSat { .. }
    )
}

fn same_coalesce_kind(a: BulbAction, b: BulbAction) -> bool {
    matches!(
        (a, b),
        (BulbAction::SetBrightness(_), BulbAction::SetBrightness(_))
            | (BulbAction::SetColorTemp(_), BulbAction::SetColorTemp(_))
            | (BulbAction::SetHueSat { .. }, BulbAction::SetHueSat { .. })
    )
}

/// Spawns the single worker thread with a lazy `current_thread` Tokio runtime.
pub fn spawn_worker<B: BulbBackend + 'static>(
    backend: Arc<B>,
    config: AppConfig,
    config_path: PathBuf,
    initial_creds: Option<TapoCredentials>,
    hooks: WorkerHooks,
) -> WorkerHandle {
    let initial_bulbs: Vec<BulbSnapshot> =
        config.bulbs.iter().map(BulbSnapshot::from_cached).collect();
    let has_creds = initial_creds
        .as_ref()
        .is_some_and(TapoCredentials::is_complete);
    let initial_status = if !has_creds {
        "Set Tapo credentials to discover bulbs.".to_string()
    } else if initial_bulbs.is_empty() {
        "Ready — click Discover to find L530E bulbs.".to_string()
    } else {
        format!("Loaded {} cached bulb(s).", initial_bulbs.len())
    };

    let shared_state = Arc::new(Mutex::new(UiSnapshot {
        bulbs: initial_bulbs,
        groups: config.groups.clone(),
        presets: config.presets.clone(),
        custom_colors: config.custom_colors,
        has_credentials: has_creds,
        auth_halted: false,
        busy: false,
        status: initial_status,
        last_completed_seq: 0,
    }));

    let (tx, rx) = mpsc::channel();
    let thread_state = Arc::clone(&shared_state);

    let join = thread::Builder::new()
        .name("tapo-worker".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build current_thread tokio runtime");

            let mut actor = WorkerActor {
                backend,
                config,
                config_path,
                creds: initial_creds.filter(TapoCredentials::is_complete),
                auth_halted: false,
                window_open: false,
                sessions_active: false,
                shared_state: thread_state,
                hooks,
            };

            actor.run_loop(&rt, rx);
        })
        .expect("failed to spawn worker thread");

    WorkerHandle {
        tx,
        state: shared_state,
        next_seq: AtomicU64::new(0),
        join: Some(join),
    }
}

struct WorkerActor<B: BulbBackend> {
    backend: Arc<B>,
    config: AppConfig,
    config_path: PathBuf,
    creds: Option<TapoCredentials>,
    auth_halted: bool,
    window_open: bool,
    sessions_active: bool,
    shared_state: Arc<Mutex<UiSnapshot>>,
    hooks: WorkerHooks,
}

impl<B: BulbBackend + 'static> WorkerActor<B> {
    fn run_loop(&mut self, rt: &tokio::runtime::Runtime, rx: mpsc::Receiver<AppCommand>) {
        let mut queue: VecDeque<AppCommand> = VecDeque::new();

        loop {
            let next_cmd = if let Some(cmd) = queue.pop_front() {
                cmd
            } else if self.sessions_active && !self.window_open {
                match rx.recv_timeout(self.hooks.idle_reap_timeout) {
                    Ok(cmd) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        rt.block_on(self.backend.clear_sessions());
                        self.sessions_active = false;
                        (self.hooks.trim_working_set)();
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                // Truly idle: park unconditionally on OS wait primitive (0% CPU).
                match rx.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => break,
                }
            };

            // Drain any additional commands that queued up while busy and coalesce
            // rapid slider drags so we only send the latest target values.
            queue.push_front(next_cmd);
            while let Ok(extra) = rx.try_recv() {
                queue.push_back(extra);
            }
            queue = coalesce_queued_commands(queue);

            let Some(cmd) = queue.pop_front() else {
                continue;
            };

            if matches!(cmd, AppCommand::Shutdown) {
                rt.block_on(self.backend.clear_sessions());
                break;
            }

            rt.block_on(self.handle_command(cmd));
        }
    }

    async fn handle_command(&mut self, cmd: AppCommand) {
        match cmd {
            AppCommand::SetWindowOpen(open) => {
                self.window_open = open;
            }
            AppCommand::SavePreset(preset) => {
                if self.config.upsert_preset(preset.clone()) {
                    let _ = self.config.save_to(&self.config_path);
                    self.update_state(|st| {
                        st.presets = self.config.presets.clone();
                        st.status = format!("Saved preset '{}'.", preset.name.trim());
                    });
                }
            }
            AppCommand::DeletePreset(name) => {
                if self.config.remove_preset(&name) {
                    let _ = self.config.save_to(&self.config_path);
                    self.update_state(|st| {
                        st.presets = self.config.presets.clone();
                        st.status = format!("Deleted preset '{name}'.");
                    });
                }
            }
            AppCommand::SaveGroup(group) => {
                let display_name = group.name.trim().to_string();
                if self.config.upsert_group(group) {
                    let _ = self.config.save_to(&self.config_path);
                    self.update_state(|st| {
                        st.groups = self.config.groups.clone();
                        st.status = format!("Saved group '{display_name}'.");
                    });
                }
            }
            AppCommand::DeleteGroup(name) => {
                if self.config.remove_group(&name) {
                    let _ = self.config.save_to(&self.config_path);
                    self.update_state(|st| {
                        st.groups = self.config.groups.clone();
                        st.status = format!("Deleted group '{name}'.");
                    });
                }
            }
            AppCommand::SaveCustomColors(colors) => {
                self.config.custom_colors = colors;
                let _ = self.config.save_to(&self.config_path);
                self.update_state(|st| {
                    st.custom_colors = colors;
                });
            }
            AppCommand::UpdateCredentials(new_creds) => {
                self.creds = new_creds.filter(TapoCredentials::is_complete);
                self.auth_halted = false;
                self.backend.clear_sessions().await;
                self.sessions_active = false;
                let has = self.creds.is_some();
                self.update_state(|st| {
                    st.has_credentials = has;
                    st.auth_halted = false;
                    st.status = if has {
                        "Credentials updated.".to_string()
                    } else {
                        "Credentials cleared.".to_string()
                    };
                });
            }
            AppCommand::Discover => {
                self.run_discover(false).await;
            }
            AppCommand::RefreshAll => {
                self.run_refresh_all().await;
            }
            AppCommand::ApplyAction {
                target,
                action,
                seq,
            } => {
                self.run_apply_action(target, action, seq).await;
            }
            AppCommand::ApplyPreset {
                target,
                preset,
                seq,
            } => {
                self.run_apply_action(
                    target,
                    BulbAction::ApplyPreset {
                        brightness: preset.brightness,
                        mode: preset.mode,
                    },
                    seq,
                )
                .await;
            }
            AppCommand::Shutdown => {}
        }
    }

    fn require_creds(&mut self) -> Option<TapoCredentials> {
        if self.auth_halted {
            self.update_state(|st| {
                st.auth_halted = true;
                st.busy = false;
                st.status =
                    "Auth halted after login error — update Credentials to resume.".to_string();
            });
            return None;
        }
        match &self.creds {
            Some(c) if c.is_complete() => Some(c.clone()),
            _ => {
                self.update_state(|st| {
                    st.has_credentials = false;
                    st.busy = false;
                    st.status = "Credentials required — open Credentials to sign in.".to_string();
                });
                None
            }
        }
    }

    fn trip_auth_halt(&mut self, msg: String) {
        self.auth_halted = true;
        self.sessions_active = false;
        self.update_state(|st| {
            st.auth_halted = true;
            st.busy = false;
            st.status = format!("Auth failed (retries halted): {msg}");
        });
    }

    async fn run_discover(&mut self, silent_if_none: bool) -> bool {
        let Some(creds) = self.require_creds() else {
            return false;
        };

        self.set_busy(true, "Discovering Tapo bulbs on LAN...");
        let interfaces = (self.hooks.enumerate_interfaces)();
        let expected_ids: Vec<String> = self
            .config
            .bulbs
            .iter()
            .map(|b| b.device_id.clone())
            .collect();

        match self
            .backend
            .discover(&creds, &interfaces, &expected_ids)
            .await
        {
            Ok(found) => {
                self.sessions_active = !found.is_empty();
                for snap in &found {
                    self.config.upsert_bulb(snap.to_cached());
                }
                let _ = self.config.save_to(&self.config_path);

                let found_map: HashMap<String, BulbSnapshot> = found
                    .into_iter()
                    .map(|b| (b.device_id.clone(), b))
                    .collect();

                let merged: Vec<BulbSnapshot> = self
                    .config
                    .bulbs
                    .iter()
                    .map(|cached| {
                        found_map
                            .get(&cached.device_id)
                            .cloned()
                            .unwrap_or_else(|| BulbSnapshot::from_cached(cached))
                    })
                    .collect();

                let online_count = merged.iter().filter(|b| b.online).count();
                let status = if online_count == 0 && !silent_if_none {
                    "No Tapo color bulbs found. Check LAN & Third-Party Compatibility.".to_string()
                } else {
                    format!("Found {online_count} online bulb(s).")
                };

                self.update_state(|st| {
                    st.bulbs = merged;
                    st.busy = false;
                    st.status = status;
                });
                true
            }
            Err(ClientError::AuthHalted(msg)) => {
                self.backend.clear_sessions().await;
                self.trip_auth_halt(msg);
                false
            }
            Err(err) => {
                self.update_state(|st| {
                    st.busy = false;
                    st.status = format!("Discovery error: {err}");
                });
                false
            }
        }
    }

    async fn run_refresh_all(&mut self) {
        let Some(creds) = self.require_creds() else {
            return;
        };

        if self.config.bulbs.is_empty() {
            self.run_discover(false).await;
            return;
        }

        self.set_busy(true, "Refreshing bulb states...");
        let cached_list = self.config.bulbs.clone();

        let mut set = JoinSet::new();
        for cached in cached_list {
            let backend = Arc::clone(&self.backend);
            let c = creds.clone();
            set.spawn(async move {
                let res = backend.refresh_bulb(&c, &cached).await;
                (cached, res)
            });
        }

        let mut refreshed: HashMap<String, BulbSnapshot> = HashMap::new();
        let mut unreachable_ids: Vec<String> = Vec::new();
        let mut auth_err: Option<String> = None;

        while let Some(joined) = set.join_next().await {
            if let Ok((cached, outcome)) = joined {
                match outcome {
                    Ok(snap) => {
                        refreshed.insert(snap.device_id.clone(), snap);
                    }
                    Err(ClientError::AuthHalted(msg)) => {
                        auth_err = Some(msg);
                    }
                    Err(_) => {
                        unreachable_ids.push(cached.device_id);
                    }
                }
            }
        }

        if let Some(msg) = auth_err {
            self.backend.clear_sessions().await;
            self.trip_auth_halt(msg);
            return;
        }

        // Self-heal DHCP IP changes for any cached bulb that failed to respond.
        if !unreachable_ids.is_empty() {
            let interfaces = (self.hooks.enumerate_interfaces)();
            match self
                .backend
                .discover(&creds, &interfaces, &unreachable_ids)
                .await
            {
                Ok(discovered) => {
                    for snap in discovered {
                        self.config.upsert_bulb(snap.to_cached());
                        refreshed.insert(snap.device_id.clone(), snap);
                    }
                    let _ = self.config.save_to(&self.config_path);
                }
                Err(ClientError::AuthHalted(msg)) => {
                    self.backend.clear_sessions().await;
                    self.trip_auth_halt(msg);
                    return;
                }
                Err(_) => {}
            }
        }

        self.sessions_active = !refreshed.is_empty();
        let mut online_count = 0usize;
        let mut offline_count = 0usize;

        let merged: Vec<BulbSnapshot> = self
            .config
            .bulbs
            .iter()
            .map(|cached| {
                if let Some(snap) = refreshed.get(&cached.device_id) {
                    online_count += 1;
                    snap.clone()
                } else {
                    offline_count += 1;
                    BulbSnapshot::from_cached(cached)
                }
            })
            .collect();

        let status = if offline_count == 0 {
            format!("{online_count} bulb(s) ready.")
        } else {
            format!("{online_count} online, {offline_count} offline.")
        };

        self.update_state(|st| {
            st.bulbs = merged;
            st.busy = false;
            st.status = status;
        });
    }

    fn mark_seq_completed(&self, seq: u64) {
        if seq == 0 {
            return;
        }
        self.update_state(|st| {
            st.last_completed_seq = st.last_completed_seq.max(seq);
        });
    }

    async fn run_apply_action(&mut self, target: BulbTarget, action: BulbAction, seq: u64) {
        let Some(creds) = self.require_creds() else {
            self.mark_seq_completed(seq);
            return;
        };

        if self.config.bulbs.is_empty() && !self.run_discover(false).await {
            self.mark_seq_completed(seq);
            return;
        }

        let target_bulbs: Vec<_> = match &target {
            BulbTarget::All => self.config.bulbs.clone(),
            BulbTarget::Group(group_name) => {
                if let Some(group) = self.config.find_group(group_name) {
                    self.config
                        .bulbs
                        .iter()
                        .filter(|b| group.device_ids.contains(&b.device_id))
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                }
            }
            BulbTarget::Device(id) => self
                .config
                .bulbs
                .iter()
                .filter(|b| &b.device_id == id)
                .cloned()
                .collect(),
        };

        if target_bulbs.is_empty() {
            self.update_state(|st| {
                st.busy = false;
                st.last_completed_seq = st.last_completed_seq.max(seq);
                st.status = match &target {
                    BulbTarget::Group(name) => {
                        format!("Group '{name}' has no discovered bulbs.")
                    }
                    _ => "No matching bulbs found. Click Discover.".to_string(),
                };
            });
            return;
        }

        // For multi-bulb targets (All or Group), resolve Toggle into a unified
        // SetPower so mixed-state bulbs switch together instead of flipping out of sync.
        let effective_action = if matches!(action, BulbAction::Toggle) && target_bulbs.len() > 1 {
            let target_ids: Vec<&str> = target_bulbs.iter().map(|b| b.device_id.as_str()).collect();
            let any_on = {
                let guard = self.shared_state.lock().expect("ui state lock poisoned");
                guard
                    .bulbs
                    .iter()
                    .any(|b| b.online && b.is_on && target_ids.contains(&b.device_id.as_str()))
            };
            BulbAction::SetPower(!any_on)
        } else {
            action
        };

        self.set_busy(true, "Applying command...");

        // Attempt fast-path concurrently across all targeted bulbs.
        let (mut updated, retry_ids, auth_err) = self
            .dispatch_batch(&creds, &target_bulbs, effective_action)
            .await;

        if let Some(msg) = auth_err {
            self.backend.clear_sessions().await;
            self.trip_auth_halt(msg);
            self.mark_seq_completed(seq);
            return;
        }

        // Self-healing DHCP recovery: if any bulb failed with a network error,
        // rediscover once, update cached IPs, and retry only those bulbs.
        let mut healed_ips = false;
        if !retry_ids.is_empty() {
            self.set_busy(true, "Bulb unreachable — rediscovering LAN IP...");
            let interfaces = (self.hooks.enumerate_interfaces)();
            match self.backend.discover(&creds, &interfaces, &retry_ids).await {
                Ok(discovered) => {
                    for snap in &discovered {
                        self.config.upsert_bulb(snap.to_cached());
                    }
                    let _ = self.config.save_to(&self.config_path);

                    let retry_bulbs: Vec<_> = self
                        .config
                        .bulbs
                        .iter()
                        .filter(|b| {
                            retry_ids.contains(&b.device_id)
                                && discovered.iter().any(|d| d.device_id == b.device_id)
                        })
                        .cloned()
                        .collect();

                    if !retry_bulbs.is_empty() {
                        healed_ips = true;
                        let (retry_ok, _still_failed, retry_auth_err) = self
                            .dispatch_batch(&creds, &retry_bulbs, effective_action)
                            .await;
                        if let Some(msg) = retry_auth_err {
                            self.backend.clear_sessions().await;
                            self.trip_auth_halt(msg);
                            self.mark_seq_completed(seq);
                            return;
                        }
                        for (id, snap) in retry_ok {
                            updated.insert(id, snap);
                        }
                    }
                }
                Err(ClientError::AuthHalted(msg)) => {
                    self.backend.clear_sessions().await;
                    self.trip_auth_halt(msg);
                    self.mark_seq_completed(seq);
                    return;
                }
                Err(_) => {}
            }
        }

        self.sessions_active = !updated.is_empty();
        let target_id_set: Vec<String> = target_bulbs.iter().map(|b| b.device_id.clone()).collect();
        let ok_count = updated.len();
        let fail_count = target_id_set.len().saturating_sub(ok_count);

        self.update_state(|st| {
            // Ensure UI bulb list matches config ordering and reflects live updates.
            let prev_by_id: HashMap<String, BulbSnapshot> = st
                .bulbs
                .iter()
                .cloned()
                .map(|b| (b.device_id.clone(), b))
                .collect();

            st.bulbs = self
                .config
                .bulbs
                .iter()
                .map(|cached| {
                    if let Some(fresh) = updated.get(&cached.device_id) {
                        fresh.clone()
                    } else if target_id_set.contains(&cached.device_id) {
                        let mut offline = prev_by_id
                            .get(&cached.device_id)
                            .cloned()
                            .unwrap_or_else(|| BulbSnapshot::from_cached(cached));
                        offline.ip = cached.last_ip.clone();
                        offline.port = cached.last_port;
                        offline.online = false;
                        offline
                    } else {
                        prev_by_id
                            .get(&cached.device_id)
                            .cloned()
                            .unwrap_or_else(|| BulbSnapshot::from_cached(cached))
                    }
                })
                .collect();

            st.busy = false;
            st.last_completed_seq = st.last_completed_seq.max(seq);
            st.status = if fail_count == 0 {
                if healed_ips {
                    format!("Rediscovered IP & updated {ok_count} bulb(s).")
                } else {
                    format!("Updated {ok_count} bulb(s).")
                }
            } else if ok_count > 0 {
                format!("Updated {ok_count} bulb(s); {fail_count} offline.")
            } else {
                "Target bulb(s) unreachable (switched off or offline).".to_string()
            };
        });
    }

    async fn dispatch_batch(
        &self,
        creds: &TapoCredentials,
        bulbs: &[crate::config::CachedBulb],
        action: BulbAction,
    ) -> (HashMap<String, BulbSnapshot>, Vec<String>, Option<String>) {
        let mut set = JoinSet::new();
        for cached in bulbs.iter().cloned() {
            let backend = Arc::clone(&self.backend);
            let c = creds.clone();
            set.spawn(async move {
                let res = backend.apply_action(&c, &cached, action).await;
                (cached.device_id, res)
            });
        }

        let mut ok_map = HashMap::new();
        let mut network_failures = Vec::new();
        let mut auth_err = None;

        while let Some(joined) = set.join_next().await {
            if let Ok((id, res)) = joined {
                match res {
                    Ok(snap) => {
                        ok_map.insert(id, snap);
                    }
                    Err(ClientError::AuthHalted(msg)) => {
                        auth_err = Some(msg);
                    }
                    Err(_) => {
                        network_failures.push(id);
                    }
                }
            }
        }

        (ok_map, network_failures, auth_err)
    }

    fn set_busy(&self, busy: bool, status: impl Into<String>) {
        self.update_state(|st| {
            st.busy = busy;
            st.status = status.into();
        });
    }

    fn update_state(&self, f: impl FnOnce(&mut UiSnapshot)) {
        {
            let mut guard = self.shared_state.lock().expect("ui state lock poisoned");
            f(&mut guard);
        }
        (self.hooks.notify_ui)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CachedBulb, PresetMode};
    use async_trait::async_trait;
    use std::sync::atomic::AtomicUsize;

    struct MockBulb {
        ip: String,
        is_on: bool,
        brightness: u8,
        color_temp: u16,
        hue: Option<u16>,
        saturation: Option<u8>,
        offline: bool,
    }

    struct MockBackend {
        bulbs: Mutex<HashMap<String, MockBulb>>,
        fail_auth: Mutex<bool>,
        discover_calls: AtomicUsize,
        apply_calls: AtomicUsize,
        clear_calls: AtomicUsize,
    }

    impl MockBackend {
        fn new(bulbs: Vec<(&str, &str, bool)>) -> Self {
            let mut map = HashMap::new();
            for (id, ip, offline) in bulbs {
                map.insert(
                    id.to_string(),
                    MockBulb {
                        ip: ip.to_string(),
                        is_on: false,
                        brightness: 80,
                        color_temp: 2700,
                        hue: None,
                        saturation: None,
                        offline,
                    },
                );
            }
            Self {
                bulbs: Mutex::new(map),
                fail_auth: Mutex::new(false),
                discover_calls: AtomicUsize::new(0),
                apply_calls: AtomicUsize::new(0),
                clear_calls: AtomicUsize::new(0),
            }
        }

        fn snapshot(id: &str, b: &MockBulb) -> BulbSnapshot {
            BulbSnapshot {
                device_id: id.to_string(),
                nickname: format!("Bulb {id}"),
                model: "L530E".to_string(),
                mac: format!("AA-BB-CC-{id}"),
                ip: b.ip.clone(),
                port: 80,
                is_on: b.is_on,
                brightness: b.brightness,
                color_temp: b.color_temp,
                hue: b.hue,
                saturation: b.saturation,
                online: !b.offline,
            }
        }
    }

    #[async_trait]
    impl BulbBackend for MockBackend {
        async fn discover(
            &self,
            _creds: &TapoCredentials,
            _interfaces: &[(Ipv4Addr, Ipv4Addr)],
            _expected_ids: &[String],
        ) -> Result<Vec<BulbSnapshot>, ClientError> {
            self.discover_calls.fetch_add(1, Ordering::SeqCst);
            if *self.fail_auth.lock().unwrap() {
                return Err(ClientError::AuthHalted("TPAP_CREDENTIALS".to_string()));
            }
            let guard = self.bulbs.lock().unwrap();
            Ok(guard
                .iter()
                .filter(|(_, b)| !b.offline)
                .map(|(id, b)| Self::snapshot(id, b))
                .collect())
        }

        async fn refresh_bulb(
            &self,
            _creds: &TapoCredentials,
            cached: &CachedBulb,
        ) -> Result<BulbSnapshot, ClientError> {
            if *self.fail_auth.lock().unwrap() {
                return Err(ClientError::AuthHalted("HASH_MISMATCH".to_string()));
            }
            let guard = self.bulbs.lock().unwrap();
            let b = guard
                .get(&cached.device_id)
                .ok_or_else(|| ClientError::Network("unknown".to_string()))?;
            if b.offline || b.ip != cached.last_ip {
                return Err(ClientError::Network("timeout".to_string()));
            }
            Ok(Self::snapshot(&cached.device_id, b))
        }

        async fn apply_action(
            &self,
            _creds: &TapoCredentials,
            cached: &CachedBulb,
            action: BulbAction,
        ) -> Result<BulbSnapshot, ClientError> {
            self.apply_calls.fetch_add(1, Ordering::SeqCst);
            if *self.fail_auth.lock().unwrap() {
                return Err(ClientError::AuthHalted("HASH_MISMATCH".to_string()));
            }
            let mut guard = self.bulbs.lock().unwrap();
            let b = guard
                .get_mut(&cached.device_id)
                .ok_or_else(|| ClientError::Network("unknown".to_string()))?;
            if b.offline || b.ip != cached.last_ip {
                return Err(ClientError::Network("timeout".to_string()));
            }
            match action {
                BulbAction::SetPower(on) => b.is_on = on,
                BulbAction::Toggle => b.is_on = !b.is_on,
                BulbAction::SetBrightness(v) => {
                    b.is_on = true;
                    b.brightness = v;
                }
                BulbAction::SetColorTemp(k) => {
                    b.is_on = true;
                    b.color_temp = k;
                    b.hue = None;
                    b.saturation = None;
                }
                BulbAction::SetHueSat { hue, saturation } => {
                    b.is_on = true;
                    b.color_temp = 0;
                    b.hue = Some(hue);
                    b.saturation = Some(saturation);
                }
                BulbAction::ApplyPreset { brightness, mode } => {
                    b.is_on = true;
                    b.brightness = brightness;
                    match mode {
                        PresetMode::ColorTemp { kelvin } => {
                            b.color_temp = kelvin;
                            b.hue = None;
                            b.saturation = None;
                        }
                        PresetMode::HueSat { hue, saturation } => {
                            b.color_temp = 0;
                            b.hue = Some(hue);
                            b.saturation = Some(saturation);
                        }
                    }
                }
            }
            Ok(Self::snapshot(&cached.device_id, b))
        }

        async fn clear_sessions(&self) {
            self.clear_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn temp_cfg_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("tapo_worker_test_{}_{tag}", std::process::id()))
            .join("config.json")
    }

    fn wait_until(handle: &WorkerHandle, pred: impl Fn(&UiSnapshot) -> bool) -> UiSnapshot {
        for _ in 0..200 {
            let st = handle.snapshot();
            if pred(&st) {
                return st;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for worker condition; last state: {:?}",
            handle.snapshot()
        );
    }

    #[test]
    fn coalesces_rapid_slider_drags_to_latest_value() {
        let mut q = VecDeque::new();
        for (idx, b) in [10, 20, 30, 45, 77].into_iter().enumerate() {
            q.push_back(AppCommand::ApplyAction {
                target: BulbTarget::All,
                action: BulbAction::SetBrightness(b),
                seq: (idx + 1) as u64,
            });
        }
        q.push_back(AppCommand::ApplyAction {
            target: BulbTarget::All,
            action: BulbAction::SetColorTemp(3000),
            seq: 6,
        });
        q.push_back(AppCommand::ApplyAction {
            target: BulbTarget::All,
            action: BulbAction::SetColorTemp(5500),
            seq: 7,
        });

        let out = coalesce_queued_commands(q);
        assert_eq!(out.len(), 2);
        assert!(matches!(
            out[0],
            AppCommand::ApplyAction {
                target: BulbTarget::All,
                action: BulbAction::SetBrightness(77),
                seq: 5,
            }
        ));
        assert!(matches!(
            out[1],
            AppCommand::ApplyAction {
                target: BulbTarget::All,
                action: BulbAction::SetColorTemp(5500),
                seq: 7,
            }
        ));
    }

    #[test]
    fn dhcp_ip_change_self_heals_transparently() {
        let path = temp_cfg_path("dhcp");
        let mut cfg = AppConfig::default();
        // Cached IP is stale (.10), real bulb moved to .55 via DHCP.
        cfg.upsert_bulb(CachedBulb {
            device_id: "L1".to_string(),
            nickname: "Desk".to_string(),
            model: "L530E".to_string(),
            mac: "AA-BB".to_string(),
            last_ip: "192.168.1.10".to_string(),
            last_port: 80,
        });

        let backend = Arc::new(MockBackend::new(vec![("L1", "192.168.1.55", false)]));
        let handle = spawn_worker(
            Arc::clone(&backend),
            cfg,
            path.clone(),
            Some(TapoCredentials::new("user@example.com", "secret")),
            WorkerHooks::default(),
        );

        let seq1 = handle.next_seq();
        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::Device("L1".to_string()),
            action: BulbAction::SetPower(true),
            seq: seq1,
        });

        let st = wait_until(&handle, |s| {
            !s.busy
                && s.last_completed_seq >= seq1
                && s.bulbs.iter().any(|b| b.device_id == "L1" && b.is_on)
        });
        assert_eq!(st.bulbs[0].ip, "192.168.1.55");
        assert!(st.bulbs[0].online);
        assert_eq!(backend.discover_calls.load(Ordering::SeqCst), 1);

        // Subsequent command hits the healed cached IP directly with zero discovery.
        let seq2 = handle.next_seq();
        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::Device("L1".to_string()),
            action: BulbAction::SetBrightness(42),
            seq: seq2,
        });
        let st2 = wait_until(&handle, |s| {
            !s.busy && s.last_completed_seq >= seq2 && s.bulbs[0].brightness == 42
        });
        assert_eq!(st2.bulbs[0].brightness, 42);
        assert_eq!(backend.discover_calls.load(Ordering::SeqCst), 1);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn partial_offline_bulb_does_not_block_online_bulbs() {
        let path = temp_cfg_path("partial");
        let mut cfg = AppConfig::default();
        for (id, ip) in [("L1", "192.168.1.11"), ("L2", "192.168.1.12")] {
            cfg.upsert_bulb(CachedBulb {
                device_id: id.to_string(),
                nickname: format!("Bulb {id}"),
                model: "L530E".to_string(),
                mac: format!("AA-{id}"),
                last_ip: ip.to_string(),
                last_port: 80,
            });
        }

        let backend = Arc::new(MockBackend::new(vec![
            ("L1", "192.168.1.11", false),
            ("L2", "192.168.1.12", true), // wall switch off
        ]));
        let handle = spawn_worker(
            Arc::clone(&backend),
            cfg,
            path.clone(),
            Some(TapoCredentials::new("user@example.com", "secret")),
            WorkerHooks::default(),
        );

        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::All,
            action: BulbAction::SetPower(true),
            seq: handle.next_seq(),
        });

        let st = wait_until(&handle, |s| !s.busy && s.status.contains("1 offline"));
        let l1 = st.bulbs.iter().find(|b| b.device_id == "L1").unwrap();
        let l2 = st.bulbs.iter().find(|b| b.device_id == "L2").unwrap();
        assert!(l1.online && l1.is_on);
        assert!(!l2.online);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn group_target_controls_only_member_bulbs_and_toggles_in_sync() {
        let path = temp_cfg_path("groups");
        let mut cfg = AppConfig::default();
        for (id, ip) in [
            ("C1", "192.168.1.21"),
            ("C2", "192.168.1.22"),
            ("D1", "192.168.1.23"),
        ] {
            cfg.upsert_bulb(CachedBulb {
                device_id: id.to_string(),
                nickname: format!("Bulb {id}"),
                model: "L530E".to_string(),
                mac: format!("AA-{id}"),
                last_ip: ip.to_string(),
                last_port: 80,
            });
        }

        let backend = Arc::new(MockBackend::new(vec![
            ("C1", "192.168.1.21", false),
            ("C2", "192.168.1.22", false),
            ("D1", "192.168.1.23", false),
        ]));
        let handle = spawn_worker(
            Arc::clone(&backend),
            cfg,
            path.clone(),
            Some(TapoCredentials::new("user@example.com", "secret")),
            WorkerHooks::default(),
        );

        handle.send(AppCommand::RefreshAll);
        wait_until(&handle, |s| !s.busy && s.bulbs.iter().all(|b| b.online));

        handle.send(AppCommand::SaveGroup(BulbGroup {
            name: "Ceiling".to_string(),
            device_ids: vec!["C1".to_string(), "C2".to_string()],
        }));
        wait_until(&handle, |s| s.groups.len() == 1);

        // Turn on only C1 so Ceiling is in a mixed (1 on / 1 off) state.
        let s1 = handle.next_seq();
        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::Device("C1".to_string()),
            action: BulbAction::SetPower(true),
            seq: s1,
        });
        wait_until(&handle, |s| !s.busy && s.last_completed_seq >= s1);

        // Toggling Ceiling when C1 is ON should turn BOTH C1 and C2 OFF, leaving D1 untouched.
        let s2 = handle.next_seq();
        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::Group("Ceiling".to_string()),
            action: BulbAction::Toggle,
            seq: s2,
        });
        let st = wait_until(&handle, |s| !s.busy && s.last_completed_seq >= s2);
        let c1 = st.bulbs.iter().find(|b| b.device_id == "C1").unwrap();
        let c2 = st.bulbs.iter().find(|b| b.device_id == "C2").unwrap();
        let d1 = st.bulbs.iter().find(|b| b.device_id == "D1").unwrap();
        assert!(!c1.is_on && !c2.is_on);
        assert!(!d1.is_on);

        // Setting brightness on Ceiling updates only C1 and C2.
        let s3 = handle.next_seq();
        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::Group("Ceiling".to_string()),
            action: BulbAction::SetBrightness(35),
            seq: s3,
        });
        let st2 = wait_until(&handle, |s| !s.busy && s.last_completed_seq >= s3);
        let c1 = st2.bulbs.iter().find(|b| b.device_id == "C1").unwrap();
        let c2 = st2.bulbs.iter().find(|b| b.device_id == "C2").unwrap();
        let d1 = st2.bulbs.iter().find(|b| b.device_id == "D1").unwrap();
        assert_eq!(c1.brightness, 35);
        assert_eq!(c2.brightness, 35);
        assert_eq!(d1.brightness, 80);

        handle.send(AppCommand::DeleteGroup("Ceiling".to_string()));
        wait_until(&handle, |s| s.groups.is_empty());

        handle.shutdown();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn auth_error_halts_all_retries_until_credentials_updated() {
        let path = temp_cfg_path("auth");
        let mut cfg = AppConfig::default();
        cfg.upsert_bulb(CachedBulb {
            device_id: "L1".to_string(),
            nickname: "Desk".to_string(),
            model: "L530E".to_string(),
            mac: "AA-BB".to_string(),
            last_ip: "192.168.1.10".to_string(),
            last_port: 80,
        });

        let backend = Arc::new(MockBackend::new(vec![("L1", "192.168.1.10", false)]));
        *backend.fail_auth.lock().unwrap() = true;

        let handle = spawn_worker(
            Arc::clone(&backend),
            cfg,
            path.clone(),
            Some(TapoCredentials::new("user@example.com", "wrong")),
            WorkerHooks::default(),
        );

        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::All,
            action: BulbAction::SetPower(true),
            seq: handle.next_seq(),
        });
        let st = wait_until(&handle, |s| s.auth_halted);
        assert!(st.auth_halted);
        let calls_after_halt = backend.apply_calls.load(Ordering::SeqCst);
        assert_eq!(calls_after_halt, 1);

        // Sending another command while halted must NOT touch the bulb.
        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::All,
            action: BulbAction::SetPower(false),
            seq: handle.next_seq(),
        });
        thread::sleep(Duration::from_millis(60));
        assert_eq!(backend.apply_calls.load(Ordering::SeqCst), calls_after_halt);

        // Updating credentials clears the halt and resumes control.
        *backend.fail_auth.lock().unwrap() = false;
        handle.send(AppCommand::UpdateCredentials(Some(TapoCredentials::new(
            "user@example.com",
            "correct",
        ))));
        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::All,
            action: BulbAction::SetPower(true),
            seq: handle.next_seq(),
        });
        let st2 = wait_until(&handle, |s| !s.auth_halted && !s.busy && s.bulbs[0].is_on);
        assert!(st2.bulbs[0].is_on);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn idle_reaper_drops_sessions_and_trims_working_set() {
        let path = temp_cfg_path("reap");
        let mut cfg = AppConfig::default();
        cfg.upsert_bulb(CachedBulb {
            device_id: "L1".to_string(),
            nickname: "Desk".to_string(),
            model: "L530E".to_string(),
            mac: "AA-BB".to_string(),
            last_ip: "192.168.1.10".to_string(),
            last_port: 80,
        });

        let backend = Arc::new(MockBackend::new(vec![("L1", "192.168.1.10", false)]));
        let trims = Arc::new(AtomicUsize::new(0));
        let trims_cb = Arc::clone(&trims);

        let hooks = WorkerHooks {
            trim_working_set: Box::new(move || {
                trims_cb.fetch_add(1, Ordering::SeqCst);
            }),
            idle_reap_timeout: Duration::from_millis(40),
            ..WorkerHooks::default()
        };

        let handle = spawn_worker(
            Arc::clone(&backend),
            cfg,
            path.clone(),
            Some(TapoCredentials::new("user@example.com", "secret")),
            hooks,
        );

        handle.send(AppCommand::ApplyAction {
            target: BulbTarget::All,
            action: BulbAction::SetPower(true),
            seq: handle.next_seq(),
        });
        wait_until(&handle, |s| !s.busy && s.bulbs[0].is_on);

        // Wait for idle reaper timeout while window is closed.
        for _ in 0..50 {
            if trims.load(Ordering::SeqCst) > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert!(trims.load(Ordering::SeqCst) >= 1);
        assert!(backend.clear_calls.load(Ordering::SeqCst) >= 1);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
