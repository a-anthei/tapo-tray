//! Tapo L530E LAN client wrapper with multi-subnet discovery, unicast `/24`
//! fallback, session-expiry recovery, and credential lockout protection.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tapo::responses::DeviceInfoColorLightResult;
use tapo::{
    ApiClient, ColorLightHandler, DiscoveryResult, Error as TapoError, StreamExt, TapoResponseError,
};
use thiserror::Error;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use zeroize::Zeroizing;

use crate::color::{clamp_brightness, clamp_hue_sat, clamp_kelvin};
use crate::config::{CachedBulb, PresetMode};
use crate::discovery::{
    compute_broadcast_targets, compute_unicast_fallback_ips, is_allowed_lan_ip,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const BROADCAST_DISCOVERY_SECS: u64 = 4;
const UNICAST_DISCOVERY_SECS: u64 = 1;
const UNICAST_MAX_CONCURRENCY: usize = 48;

/// Local Tapo account credentials kept in memory with zero-on-drop password.
#[derive(Clone)]
pub struct TapoCredentials {
    pub email: String,
    pub password: Zeroizing<String>,
}

impl TapoCredentials {
    pub fn new(email: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            email: email.into().trim().to_string(),
            password: Zeroizing::new(password.into()),
        }
    }

    pub fn is_complete(&self) -> bool {
        !self.email.is_empty() && !self.password.is_empty()
    }
}

impl fmt::Debug for TapoCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TapoCredentials")
            .field("email", &self.email)
            .field("password", &"<REDACTED>")
            .finish()
    }
}

/// Live or cached state of a discovered Tapo color light bulb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulbSnapshot {
    pub device_id: String,
    pub nickname: String,
    pub model: String,
    pub mac: String,
    pub ip: String,
    pub port: u16,
    pub is_on: bool,
    pub brightness: u8,
    /// `2500..=6500` when in white/CCT mode, `0` when in HSV color mode.
    pub color_temp: u16,
    pub hue: Option<u16>,
    pub saturation: Option<u8>,
    pub online: bool,
}

impl BulbSnapshot {
    pub fn from_cached(cached: &CachedBulb) -> Self {
        Self {
            device_id: cached.device_id.clone(),
            nickname: cached.nickname.clone(),
            model: cached.model.clone(),
            mac: cached.mac.clone(),
            ip: cached.last_ip.clone(),
            port: cached.last_port,
            is_on: false,
            brightness: 100,
            color_temp: 2700,
            hue: None,
            saturation: None,
            online: false,
        }
    }

    pub fn from_device_info(info: &DeviceInfoColorLightResult, ip: String, port: u16) -> Self {
        Self {
            device_id: info.device_id.clone(),
            nickname: info.nickname.clone(),
            model: info.model.clone(),
            mac: info.mac.clone(),
            ip,
            port,
            is_on: info.device_on,
            brightness: clamp_brightness(info.brightness),
            color_temp: info.color_temp,
            hue: info.hue,
            saturation: info.saturation.map(|s| s.min(100) as u8),
            online: true,
        }
    }

    pub fn to_cached(&self) -> CachedBulb {
        CachedBulb {
            device_id: self.device_id.clone(),
            nickname: self.nickname.clone(),
            model: self.model.clone(),
            mac: self.mac.clone(),
            last_ip: self.ip.clone(),
            last_port: self.port,
        }
    }

    pub fn display_name(&self) -> &str {
        if self.nickname.trim().is_empty() {
            if self.model.trim().is_empty() {
                &self.ip
            } else {
                &self.model
            }
        } else {
            &self.nickname
        }
    }

    pub fn endpoint(&self) -> String {
        if self.port == 80 || self.port == 0 {
            self.ip.clone()
        } else {
            format!("{}:{}", self.ip, self.port)
        }
    }
}

/// Lighting mutation sent to one bulb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulbAction {
    SetPower(bool),
    Toggle,
    SetBrightness(u8),
    SetColorTemp(u16),
    SetHueSat { hue: u16, saturation: u8 },
    ApplyPreset { brightness: u8, mode: PresetMode },
}

/// Classified client errors so the worker can decide whether to self-heal or halt.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Wrong credentials, refused KLAP login, or TPAP auth lockout.
    /// MUST NOT be retried automatically.
    #[error("Authentication failed (auto-retry halted): {0}")]
    AuthHalted(String),
    /// Existing authenticated session expired; safe to re-handshake once.
    #[error("Session expired: {0}")]
    SessionExpired(String),
    /// Network timeout, connection refused, or bulb powered off / IP changed.
    #[error("Bulb unreachable: {0}")]
    Network(String),
    /// Validation or unexpected device error.
    #[error("Device error: {0}")]
    Other(String),
}

/// Maps `tapo::Error` into our strict recovery/halt taxonomy.
pub fn classify_tapo_error(err: &TapoError) -> ClientError {
    match err {
        TapoError::Tapo(TapoResponseError::Unauthorized { kind, description }) => match *kind {
            "SESSION_TIMEOUT" | "SESSION_EXPIRED" | "TPAP_SESSION_INVALID" => {
                ClientError::SessionExpired(format!("{kind}: {description}"))
            }
            _ => ClientError::AuthHalted(format!("{kind}: {description}")),
        },
        TapoError::Http(http_err) => ClientError::Network(http_err.to_string()),
        TapoError::DeviceNotFound => ClientError::Network("device not found".to_string()),
        TapoError::Tapo(TapoResponseError::HttpError {
            status_code,
            description,
        }) => {
            if *status_code == 401 || *status_code == 403 {
                ClientError::SessionExpired(format!("HTTP {status_code}: {description}"))
            } else {
                ClientError::Network(format!("HTTP {status_code}: {description}"))
            }
        }
        other => ClientError::Other(other.to_string()),
    }
}

/// Abstraction over Tapo LAN I/O so the worker's self-healing logic can be
/// exhaustively unit-tested with a mock backend.
#[async_trait]
pub trait BulbBackend: Send + Sync {
    /// Broadcasts (and if needed, unicast-sweeps) local LAN subnets for Tapo color bulbs.
    async fn discover(
        &self,
        creds: &TapoCredentials,
        interfaces: &[(Ipv4Addr, Ipv4Addr)],
        expected_ids: &[String],
    ) -> Result<Vec<BulbSnapshot>, ClientError>;

    /// Queries the live state of a bulb using its cached session or last-known endpoint.
    async fn refresh_bulb(
        &self,
        creds: &TapoCredentials,
        cached: &CachedBulb,
    ) -> Result<BulbSnapshot, ClientError>;

    /// Applies an action to a single bulb and returns its updated state snapshot.
    async fn apply_action(
        &self,
        creds: &TapoCredentials,
        cached: &CachedBulb,
        action: BulbAction,
    ) -> Result<BulbSnapshot, ClientError>;

    /// Drops cached authenticated handlers and HTTP pools to minimize idle RAM.
    async fn clear_sessions(&self);
}

/// Real Tapo LAN client backed by the `tapo` crate.
pub struct TapoBackend {
    /// Cached authenticated handlers keyed by hardware `device_id`.
    handlers: Arc<Mutex<HashMap<String, ColorLightHandler>>>,
}

impl Default for TapoBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl TapoBackend {
    pub fn new() -> Self {
        Self {
            handlers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn build_client(creds: &TapoCredentials) -> ApiClient {
        ApiClient::new(&creds.email, creds.password.as_str()).with_timeout(CONNECT_TIMEOUT)
    }

    async fn connect_fresh(
        &self,
        creds: &TapoCredentials,
        cached: &CachedBulb,
    ) -> Result<ColorLightHandler, ClientError> {
        // Security check: never connect to non-LAN IPs even if config.json was edited.
        let parsed_ip: IpAddr = cached
            .last_ip
            .parse()
            .map_err(|_| ClientError::Network(format!("invalid cached IP '{}'", cached.last_ip)))?;
        if !is_allowed_lan_ip(parsed_ip) {
            return Err(ClientError::Network(format!(
                "refusing non-LAN bulb IP '{}'",
                cached.last_ip
            )));
        }

        let handler = Self::build_client(creds)
            .l530(cached.endpoint())
            .await
            .map_err(|e| classify_tapo_error(&e))?;

        Ok(handler)
    }

    async fn store_handler(&self, device_id: String, handler: ColorLightHandler) {
        let mut guard = self.handlers.lock().await;
        guard.insert(device_id, handler);
    }

    async fn take_handler(&self, device_id: &str) -> Option<ColorLightHandler> {
        let mut guard = self.handlers.lock().await;
        guard.remove(device_id)
    }

    async fn discover_on_target(
        creds: TapoCredentials,
        target: Ipv4Addr,
        timeout_s: u64,
    ) -> Result<Vec<(BulbSnapshot, ColorLightHandler)>, ClientError> {
        let client = Self::build_client(&creds);
        let mut stream = match client.discover_devices(target.to_string(), timeout_s).await {
            Ok(s) => s,
            Err(e) => {
                let classified = classify_tapo_error(&e);
                return match classified {
                    ClientError::AuthHalted(_) => Err(classified),
                    _ => Ok(Vec::new()),
                };
            }
        };

        let mut found = Vec::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(DiscoveryResult::ColorLight {
                    device_info,
                    handler,
                }) => {
                    let (ip, port) = handler.address();
                    let allowed = ip.parse::<IpAddr>().map(is_allowed_lan_ip).unwrap_or(false);
                    if !allowed {
                        log::warn!("Ignoring discovered device with non-LAN IP: {ip}");
                        continue;
                    }
                    let snapshot = BulbSnapshot::from_device_info(&device_info, ip, port);
                    found.push((snapshot, handler));
                }
                Ok(_) => {
                    // Ignore non-color-light Tapo devices (plugs, cameras, hubs, etc.).
                }
                Err(disc_err) => {
                    let classified = classify_tapo_error(&disc_err.source);
                    if matches!(classified, ClientError::AuthHalted(_)) {
                        return Err(classified);
                    }
                }
            }
        }
        Ok(found)
    }

    async fn run_command_once(
        handler: &ColorLightHandler,
        action: BulbAction,
    ) -> Result<BulbSnapshot, ClientError> {
        let (ip, port) = handler.address();
        match action {
            BulbAction::SetPower(true) => {
                handler.on().await.map_err(|e| classify_tapo_error(&e))?;
            }
            BulbAction::SetPower(false) => {
                handler.off().await.map_err(|e| classify_tapo_error(&e))?;
            }
            BulbAction::Toggle => {
                let info = handler
                    .get_device_info()
                    .await
                    .map_err(|e| classify_tapo_error(&e))?;
                if info.device_on {
                    handler.off().await.map_err(|e| classify_tapo_error(&e))?;
                } else {
                    handler.on().await.map_err(|e| classify_tapo_error(&e))?;
                }
            }
            BulbAction::SetBrightness(level) => {
                handler
                    .set_brightness(clamp_brightness(level))
                    .await
                    .map_err(|e| classify_tapo_error(&e))?;
            }
            BulbAction::SetColorTemp(kelvin) => {
                handler
                    .set_color_temperature(clamp_kelvin(kelvin))
                    .await
                    .map_err(|e| classify_tapo_error(&e))?;
            }
            BulbAction::SetHueSat { hue, saturation } => {
                let (h, s) = clamp_hue_sat(hue, saturation);
                handler
                    .set_hue_saturation(h, s)
                    .await
                    .map_err(|e| classify_tapo_error(&e))?;
            }
            BulbAction::ApplyPreset { brightness, mode } => {
                let b = clamp_brightness(brightness);
                let builder = match mode {
                    PresetMode::ColorTemp { kelvin } => handler
                        .set()
                        .brightness(b)
                        .color_temperature(clamp_kelvin(kelvin)),
                    PresetMode::HueSat { hue, saturation } => {
                        let (h, s) = clamp_hue_sat(hue, saturation);
                        handler.set().brightness(b).hue_saturation(h, s)
                    }
                };
                builder
                    .send(handler)
                    .await
                    .map_err(|e| classify_tapo_error(&e))?;
            }
        }

        let updated = handler
            .get_device_info()
            .await
            .map_err(|e| classify_tapo_error(&e))?;
        Ok(BulbSnapshot::from_device_info(&updated, ip, port))
    }
}

// Note: `ColorLightHandler` in `tapo` v0.13 does not implement `Clone`, so
// we take ownership temporarily out of the map during a command and return it
// upon completion, ensuring zero lock contention and zero duplicate sessions.
impl TapoBackend {
    async fn acquire_handler(
        &self,
        creds: &TapoCredentials,
        cached: &CachedBulb,
    ) -> Result<(ColorLightHandler, bool), ClientError> {
        if let Some(existing) = self.take_handler(&cached.device_id).await {
            let (ip, port) = existing.address();
            if ip == cached.last_ip && (port == cached.last_port || cached.last_port == 0) {
                return Ok((existing, true));
            }
        }
        let fresh = self.connect_fresh(creds, cached).await?;
        Ok((fresh, false))
    }
}

#[async_trait]
impl BulbBackend for TapoBackend {
    async fn discover(
        &self,
        creds: &TapoCredentials,
        interfaces: &[(Ipv4Addr, Ipv4Addr)],
        expected_ids: &[String],
    ) -> Result<Vec<BulbSnapshot>, ClientError> {
        let broadcast_targets = compute_broadcast_targets(interfaces);
        let mut results: HashMap<String, BulbSnapshot> = HashMap::new();

        // Phase 1: Concurrent directed subnet broadcast + 255.255.255.255.
        let mut set = JoinSet::new();
        for target in broadcast_targets {
            let c = creds.clone();
            set.spawn(async move {
                Self::discover_on_target(c, target, BROADCAST_DISCOVERY_SECS).await
            });
        }

        while let Some(joined) = set.join_next().await {
            if let Ok(outcome) = joined {
                match outcome {
                    Ok(items) => {
                        for (snap, handler) in items {
                            self.store_handler(snap.device_id.clone(), handler).await;
                            results.insert(snap.device_id.clone(), snap);
                        }
                    }
                    Err(e @ ClientError::AuthHalted(_)) => {
                        set.abort_all();
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
        }

        // Phase 2: Unicast /24 fallback ONLY if broadcast returned 0 bulbs or
        // missed a previously known bulb (bypasses AP wired<->Wi-Fi broadcast filtering).
        let missing_expected = expected_ids.iter().any(|id| !results.contains_key(id));
        if results.is_empty() || missing_expected {
            let unicast_ips = compute_unicast_fallback_ips(interfaces);
            let sem = Arc::new(Semaphore::new(UNICAST_MAX_CONCURRENCY));
            let mut u_set = JoinSet::new();

            for ip in unicast_ips {
                let c = creds.clone();
                let permit_sem = Arc::clone(&sem);
                u_set.spawn(async move {
                    let _permit = permit_sem.acquire_owned().await.ok()?;
                    Some(Self::discover_on_target(c, ip, UNICAST_DISCOVERY_SECS).await)
                });
            }

            while let Some(joined) = u_set.join_next().await {
                if let Ok(Some(outcome)) = joined {
                    match outcome {
                        Ok(items) => {
                            for (snap, handler) in items {
                                self.store_handler(snap.device_id.clone(), handler).await;
                                results.insert(snap.device_id.clone(), snap);
                            }
                            if !expected_ids.is_empty()
                                && expected_ids.iter().all(|id| results.contains_key(id))
                            {
                                u_set.abort_all();
                                break;
                            }
                        }
                        Err(e @ ClientError::AuthHalted(_)) => {
                            u_set.abort_all();
                            return Err(e);
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        let mut list: Vec<BulbSnapshot> = results.into_values().collect();
        list.sort_by(|a, b| {
            a.display_name()
                .to_lowercase()
                .cmp(&b.display_name().to_lowercase())
        });
        Ok(list)
    }

    async fn refresh_bulb(
        &self,
        creds: &TapoCredentials,
        cached: &CachedBulb,
    ) -> Result<BulbSnapshot, ClientError> {
        let (mut handler, was_cached) = self.acquire_handler(creds, cached).await?;
        let (ip, port) = handler.address();

        match handler.get_device_info().await {
            Ok(info) => {
                let snap = BulbSnapshot::from_device_info(&info, ip, port);
                self.store_handler(cached.device_id.clone(), handler).await;
                Ok(snap)
            }
            Err(err) => {
                let classified = classify_tapo_error(&err);
                if was_cached && matches!(classified, ClientError::SessionExpired(_)) {
                    handler
                        .refresh_session()
                        .await
                        .map_err(|e| classify_tapo_error(&e))?;
                    let info = handler
                        .get_device_info()
                        .await
                        .map_err(|e| classify_tapo_error(&e))?;
                    let snap = BulbSnapshot::from_device_info(&info, ip, port);
                    self.store_handler(cached.device_id.clone(), handler).await;
                    Ok(snap)
                } else {
                    Err(classified)
                }
            }
        }
    }

    async fn apply_action(
        &self,
        creds: &TapoCredentials,
        cached: &CachedBulb,
        action: BulbAction,
    ) -> Result<BulbSnapshot, ClientError> {
        let (mut handler, was_cached) = self.acquire_handler(creds, cached).await?;

        match Self::run_command_once(&handler, action).await {
            Ok(snap) => {
                self.store_handler(cached.device_id.clone(), handler).await;
                Ok(snap)
            }
            Err(ClientError::SessionExpired(_)) if was_cached => {
                // Self-heal stale session once without risking credential lockout.
                handler
                    .refresh_session()
                    .await
                    .map_err(|e| classify_tapo_error(&e))?;
                let snap = Self::run_command_once(&handler, action).await?;
                self.store_handler(cached.device_id.clone(), handler).await;
                Ok(snap)
            }
            Err(err) => Err(err),
        }
    }

    async fn clear_sessions(&self) {
        let mut guard = self.handlers.lock().await;
        guard.clear();
        guard.shrink_to_fit();
    }
}
