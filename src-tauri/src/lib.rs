mod metadata_fetcher;
mod nds_wfc;
mod relay_client;
mod relay_key_store;
mod switch_tunnel;
mod trade_hub;
mod update;

use core::sync::atomic::{AtomicU64, Ordering};
use metadata_fetcher::CoverFile;
use nds_wfc::NdsWfcGateway;
use relay_client::{RelayClient, RelayCreateParams, RelayJoinParams, RelayStatusSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use switch_tunnel::{SwitchLdnTunnel, SwitchTunnelStatus};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use trade_hub::{TradeHubManager, TradeHubStatus};
use zaimule_core::bios::{looks_like_bios_path, BiosImportReport};
use zaimule_core::catalog::SwitchEngineOverride;
use zaimule_core::external::{
    apply_switch_multiplayer_config, spawn_switch_process, SwitchEngineTarget,
    SwitchMultiplayerPatch,
};
use zaimule_core::keymap::KeymapWidget;
use zaimule_core::metadata::{sync_sram_directories, CloudSyncReport, GameMetadataUpdate};
use zaimule_core::netplay::{parse_optional_wfc_dns, NdsWifiMode, NdsWifiTelemetry};
use zaimule_core::overrides::{GlobalSettings, ShaderPreset};
use zaimule_core::pokemon_trade::{inspect_pokemon_save, PokemonSaveInventory};
use zaimule_core::rewind::SaveStateSlotInfo;
use zaimule_core::storage::{
    backup_files, decode_portable_pack, load_json_atomic, load_library_atomic, load_sram_bytes,
    load_state_slot_atomic, save_json_atomic, save_library_atomic, save_rom_binary_atomic,
    save_sram_with_rotation, save_state_slot_atomic, LoadedJson, PersistedLibrary,
    SramHexInspection,
};
use zaimule_emu::debugger::DebuggerPayload;
use zaimule_emu::session::{EmulatorSession, StationBootstrap, ViewportStepResponse};

const LIVE_SRAM_FLUSH_INTERVAL_MS: u64 = 10_000;
const LIVE_PLAYTIME_FLUSH_INTERVAL_MS: u64 = 30_000;

type EmuJob = Box<dyn FnOnce() + Send + 'static>;

struct OneShotState<T> {
    value: Option<Result<T, String>>,
    waker: Option<std::task::Waker>,
}

struct OneShotFuture<T>(Arc<Mutex<OneShotState<T>>>);

impl<T> std::future::Future for OneShotFuture<T> {
    type Output = Result<T, String>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut st = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(val) = st.value.take() {
            std::task::Poll::Ready(val)
        } else {
            st.waker = Some(cx.waker().clone());
            std::task::Poll::Pending
        }
    }
}

/// Persistent dedicated OS thread (`zaimule-emu-worker`) that runs all frame steps on the
/// exact same core, keeping ARM9/ARM7 RAM, CPU block caches, and 3D scratch buffers hot in L1/L2
/// instead of hopping across Tokio's `spawn_blocking` thread pool every frame.
struct EmuWorker {
    tx: Mutex<std::sync::mpsc::Sender<EmuJob>>,
}

impl EmuWorker {
    fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<EmuJob>();
        let _ = std::thread::Builder::new()
            .name("zaimule-emu-worker".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job();
                }
            });
        Self { tx: Mutex::new(tx) }
    }

    fn run<T, F>(&self, f: F) -> OneShotFuture<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, String> + Send + 'static,
    {
        let shared = Arc::new(Mutex::new(OneShotState {
            value: None,
            waker: None,
        }));
        let shared_done = Arc::clone(&shared);
        let job: EmuJob = Box::new(move || {
            let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
                Ok(inner) => inner,
                Err(_) => Err("panique interne dans le thread d'émulation".into()),
            };
            let waker = {
                let mut st = shared_done.lock().unwrap_or_else(|e| e.into_inner());
                st.value = Some(res);
                st.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        });
        let send_err = {
            let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
            guard.send(job).is_err()
        };
        if send_err {
            let mut st = shared.lock().unwrap_or_else(|e| e.into_inner());
            st.value = Some(Err("thread d'émulation interrompu".into()));
        }
        OneShotFuture(shared)
    }
}

struct AppState {
    session: Arc<Mutex<EmulatorSession>>,
    relay: Arc<RelayClient>,
    switch_tunnel: Arc<SwitchLdnTunnel>,
    trade_hub: Arc<TradeHubManager>,
    nds_wfc: Arc<NdsWfcGateway>,
    emu_worker: EmuWorker,
    last_sram_flush_ms: Arc<AtomicU64>,
    last_playtime_flush_ms: Arc<AtomicU64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepViewportOptions {
    stylus_x: Option<u8>,
    stylus_y: Option<u8>,
    stylus_pressed: Option<bool>,
    include_debug_meta: Option<bool>,
    prefer_rgb565: Option<bool>,
    skip_render: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UiPreferencesExtras {
    nds_hd_scale: Option<u8>,
    viewport_integer_scale: Option<bool>,
    rewind_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchSessionEndedEvent {
    game_id: String,
    target: SwitchEngineTarget,
    elapsed_seconds: u64,
    exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchShaderCacheClearResponse {
    cleared_bytes: u64,
    bootstrap: StationBootstrap,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BiosImportResponse {
    report: BiosImportReport,
    bootstrap: StationBootstrap,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CoverUpdateResponse {
    game_id: String,
    cover: Option<CoverFile>,
    bootstrap: StationBootstrap,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MetadataEnrichResponse {
    processed_count: usize,
    covers_found: usize,
    metadata_found: usize,
    covers: HashMap<String, CoverFile>,
    bootstrap: StationBootstrap,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CloudSyncResponse {
    report: CloudSyncReport,
    bootstrap: StationBootstrap,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn config_root(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_config_dir().map_err(|e| e.to_string())
}

fn settings_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("settings.json"))
}

fn library_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("library.json"))
}

fn system_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("system"))
}

fn save_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("saves"))
}

fn rom_cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("rom_cache"))
}

fn covers_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("covers"))
}

fn metadata_cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("metadata_cache"))
}

fn switch_vault_dir(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_root(app)?.join("switch"))
}

fn sram_path(app: &AppHandle, game_id: &str) -> Result<PathBuf, String> {
    Ok(config_root(app)?
        .join("saves")
        .join(format!("{game_id}.srm")))
}

fn state_slot_path(app: &AppHandle, game_id: &str, slot: u8) -> Result<PathBuf, String> {
    Ok(config_root(app)?
        .join("states")
        .join(game_id)
        .join(format!("slot_{slot}.zst")))
}

fn rom_archive_path(app: &AppHandle, game_id: &str) -> Result<PathBuf, String> {
    Ok(config_root(app)?
        .join("roms")
        .join(format!("{game_id}.rom")))
}

fn persist_library_best_effort(app: &AppHandle, session: &EmulatorSession) {
    if let Ok(path) = library_path(app) {
        let lib = session.to_persisted_library();
        let _ = save_library_atomic(&path, &lib);
    }
}

fn persist_settings_best_effort(app: &AppHandle, session: &mut EmulatorSession) {
    session.sync_runtime_to_settings();
    let _ = write_settings(app, session);
}

/// The relay key only goes to disk when the OS credential store could not take it.
fn settings_json(session: &EmulatorSession) -> Result<Value, String> {
    let mut value = serde_json::to_value(&session.settings).map_err(|e| e.to_string())?;
    if !session.relay_key_in_keychain {
        if let Some(key) = &session.settings.relay_access_key {
            value["relayAccessKey"] = Value::from(key.as_str());
        }
    }
    Ok(value)
}

fn write_settings(app: &AppHandle, session: &EmulatorSession) -> Result<(), String> {
    save_json_atomic(&settings_path(app)?, &settings_json(session)?)
}

/// Keeps the relay key in the OS credential store. A key still in `settings.json` moves there, and only
/// leaves the file once it reads back.
fn sync_relay_key(app: &AppHandle, session: &mut EmulatorSession) {
    if session.relay_key_in_keychain {
        return;
    }
    let service = &app.config().identifier;
    if let Some(key) = session.settings.relay_access_key.clone() {
        match relay_key_store::store(service, &key) {
            Ok(()) => {
                session.relay_key_in_keychain = true;
                persist_settings_best_effort(app, session);
            }
            Err(e) => {
                session.warning = Some(format!(
                    "La clé du relais reste en clair dans settings.json : {e}"
                ));
            }
        }
    } else if session.settings.relay_url.is_some() {
        // Skipped without a relay: macOS may prompt the player before giving access.
        match relay_key_store::load(service) {
            Ok(key) => {
                session.relay_key_in_keychain = key.is_some();
                session.settings.relay_access_key = key;
            }
            Err(e) => session.warning = Some(e),
        }
    }
}

fn flush_sram_best_effort(app: &AppHandle, session: &mut EmulatorSession) {
    if !session.refresh_sram_dirty_flag() {
        return;
    }
    if let Ok(path) = sram_path(app, &session.active_game_id) {
        if save_sram_with_rotation(&path, session.active_sram_bytes()).is_ok() {
            session.mark_sram_flushed();
        }
    }
}

fn persist_active_pack_assets(app: &AppHandle, session: &mut EmulatorSession) {
    flush_sram_best_effort(app, session);
    let game_id = session.active_game_id.clone();
    if !game_id.is_empty() {
        for slot in 1..=9u8 {
            if let Some(persisted) = session.export_save_state_envelope(slot) {
                if let Ok(path) = state_slot_path(app, &game_id, persisted.info.slot) {
                    let _ = save_state_slot_atomic(&path, &persisted);
                }
            }
        }
    }
    persist_settings_best_effort(app, session);
}

/// Importing a pack replaces cheats, macros, key layout, SRAM and save states, so copy the current ones
/// aside first and tell the player where they are.
fn import_pack_with_backup(
    app: &AppHandle,
    session: &mut EmulatorSession,
    bytes: &[u8],
) -> Result<(), String> {
    let pack = decode_portable_pack(bytes)?;
    let target = if session.catalog.iter().any(|g| g.id == pack.active_game_id) {
        pack.active_game_id
    } else {
        session.active_game_id.clone()
    };
    persist_active_pack_assets(app, session);

    let root = config_root(app)?;
    let backup = root
        .join("backups")
        .join(format!("pack-import-{}", now_unix_ms()));
    let mut files = vec![sram_path(app, &target)?];
    for slot in 1..=9u8 {
        files.push(state_slot_path(app, &target, slot)?);
    }
    // Serialized rather than copied: the file holds the relay key when there is no credential store.
    let settings = serde_json::to_value(&session.settings).map_err(|e| e.to_string())?;
    backup_files(&root, &files, &backup)
        .and_then(|()| save_json_atomic(&backup.join("settings.json"), &settings))
        .map_err(|e| format!("import annulé, sauvegarde préalable impossible : {e}"))?;

    session.import_portable_pack(bytes)?;
    persist_active_pack_assets(app, session);
    session.warning = Some(format!(
        "Pack importé. Vos réglages et sauvegardes précédents sont conservés dans {}",
        backup.display()
    ));
    Ok(())
}

fn maybe_collect_live_sram(
    last_sram_flush_ms: &AtomicU64,
    session: &mut EmulatorSession,
    now_ms: u64,
) -> Option<(String, Vec<u8>)> {
    let last_flush = last_sram_flush_ms.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last_flush) < LIVE_SRAM_FLUSH_INTERVAL_MS {
        return None;
    }
    // Always advance the check timestamp once the interval elapses so clean SRAM
    // is never copied and CRC32-hashed on every single video frame.
    last_sram_flush_ms.store(now_ms, Ordering::Relaxed);
    if session.refresh_sram_dirty_flag() {
        session.mark_sram_flushed();
        Some((
            session.active_game_id.clone(),
            session.active_sram_bytes().to_vec(),
        ))
    } else {
        None
    }
}

fn maybe_collect_live_library(
    last_playtime_flush_ms: &AtomicU64,
    session: &mut EmulatorSession,
    now_ms: u64,
) -> Option<PersistedLibrary> {
    let last_flush = last_playtime_flush_ms.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last_flush) < LIVE_PLAYTIME_FLUSH_INTERVAL_MS {
        return None;
    }
    last_playtime_flush_ms.store(now_ms, Ordering::Relaxed);
    if session.take_playtime_dirty() {
        Some(session.to_persisted_library())
    } else {
        None
    }
}

fn spawn_live_disk_flushes(
    app: AppHandle,
    sram_to_flush: Option<(String, Vec<u8>)>,
    lib_to_flush: Option<PersistedLibrary>,
) {
    if sram_to_flush.is_none() && lib_to_flush.is_none() {
        return;
    }
    tauri::async_runtime::spawn_blocking(move || {
        if let Some((game_id, bytes)) = sram_to_flush {
            if let Ok(path) = sram_path(&app, &game_id) {
                let _ = save_sram_with_rotation(&path, &bytes);
            }
        }
        if let Some(lib) = lib_to_flush {
            if let Ok(path) = library_path(&app) {
                let _ = save_library_atomic(&path, &lib);
            }
        }
    });
}

fn preload_disk_assets_for_game(app: &AppHandle, session: &mut EmulatorSession, game_id: &str) {
    if game_id.is_empty() {
        return;
    }
    if session.has_persistable_sram() {
        if let Ok(path) = sram_path(app, game_id) {
            if let Ok(Some(sram)) = load_sram_bytes(&path) {
                session.load_active_sram(&sram);
            }
        }
    }
    for slot in 1..=9u8 {
        if let Ok(path) = state_slot_path(app, game_id, slot) {
            if let Ok(Some(persisted)) = load_state_slot_atomic(&path) {
                session.import_save_state_envelope(game_id.to_string(), persisted);
            }
        }
    }
}

#[tauri::command]
async fn get_station_bootstrap(
    state: tauri::State<'_, AppState>,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.sync_active_sram();
        Ok(session.bootstrap_snapshot())
    })
    .await
    .map_err(|e| format!("tâche bootstrap interrompue : {e}"))?
}

#[tauri::command]
async fn select_game(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    game_id: String,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        flush_sram_best_effort(&app, &mut session);
        session.select_game(&game_id)?;
        preload_disk_assets_for_game(&app, &mut session, &game_id);
        let _ = session.take_playtime_dirty();
        persist_library_best_effort(&app, &session);
        Ok(session.bootstrap_snapshot())
    })
    .await
    .map_err(|e| format!("tâche sélection jeu interrompue : {e}"))?
}

#[tauri::command]
async fn reset_active_game(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        flush_sram_best_effort(&app, &mut session);
        let snap = session.reset_active_game()?;
        if session.take_playtime_dirty() {
            persist_library_best_effort(&app, &session);
        }
        Ok(snap)
    })
    .await
    .map_err(|e| format!("tâche réinitialisation interrompue : {e}"))?
}

#[tauri::command]
async fn import_rom_file(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    file_name: String,
    bytes: Vec<u8>,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        flush_sram_best_effort(&app, &mut session);
        let snap = session.import_custom_rom(&file_name, &bytes)?;
        if let Ok(rom_path) = rom_archive_path(&app, &snap.active_game_id) {
            let _ = save_rom_binary_atomic(&rom_path, &bytes);
        }
        preload_disk_assets_for_game(&app, &mut session, &snap.active_game_id);
        persist_library_best_effort(&app, &session);
        Ok(session.bootstrap_snapshot())
    })
    .await
    .map_err(|e| format!("tâche importation ROM interrompue : {e}"))?
}

#[tauri::command]
fn apply_ips_patch_file(
    state: tauri::State<AppState>,
    patch_name: String,
    patch_bytes: Vec<u8>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.apply_custom_ips_to_active_game(&patch_name, &patch_bytes)
}

#[tauri::command]
fn add_cheat_code(
    app: AppHandle,
    state: tauri::State<AppState>,
    raw_code: String,
    label: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.add_cheat_code(&raw_code, label)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn toggle_cheat_code(
    app: AppHandle,
    state: tauri::State<AppState>,
    cheat_id: String,
    enabled: bool,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.toggle_cheat_code(&cheat_id, enabled)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn remove_cheat_code(
    app: AppHandle,
    state: tauri::State<AppState>,
    cheat_id: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.remove_cheat_code(&cheat_id)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn scan_ram_byte(state: tauri::State<AppState>, target_value: u8) -> Result<Vec<String>, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.scan_active_ram(target_value))
}

#[tauri::command]
fn create_netplay_room(
    state: tauri::State<AppState>,
    title: String,
    host_name: String,
    peer_addr: Option<String>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.create_netplay_room(title, host_name, peer_addr)
}

#[tauri::command]
fn join_netplay_deep_link(
    state: tauri::State<AppState>,
    uri: String,
    peer_addr: Option<String>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.join_netplay_deep_link(&uri, peer_addr)
}

#[tauri::command]
fn connect_netplay_peer(
    state: tauri::State<AppState>,
    peer_addr: Option<String>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.connect_netplay_peer(peer_addr.as_deref())
}

#[tauri::command]
fn configure_relay_server(
    app: AppHandle,
    state: tauri::State<AppState>,
    relay_url: Option<String>,
    access_key: Option<String>,
    clear_access_key: Option<bool>,
    player_name: Option<String>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let clear_key = clear_access_key.unwrap_or(false);
    let new_key = access_key.as_deref().is_some_and(|k| !k.trim().is_empty());
    session.set_relay_config(relay_url, access_key, clear_key, player_name)?;

    let mut cleared = Ok(());
    if clear_key {
        cleared = relay_key_store::clear(&app.config().identifier);
        session.relay_key_in_keychain = false;
    } else {
        if new_key {
            session.relay_key_in_keychain = false;
        }
        sync_relay_key(&app, &mut session);
    }
    session.sync_runtime_to_settings();
    // Not best effort: a stale key left in the file would replace the new one at the next start.
    write_settings(&app, &session)?;
    cleared.map(|()| session.bootstrap_snapshot())
}

#[tauri::command]
async fn relay_create_room(
    state: tauri::State<'_, AppState>,
    player_name: Option<String>,
    password: Option<String>,
    max_players: Option<u8>,
) -> Result<RelayStatusSnapshot, String> {
    let (relay_url, access_key, default_name, console_str, game_title, rom_crc32) =
        {
            let session = state
                .session
                .lock()
                .map_err(|_| "verrou session indisponible".to_string())?;
            let url = session.settings.relay_url.clone().ok_or_else(|| {
                "configurez d'abord l'adresse du serveur relais (wss://)".to_string()
            })?;
            let key = session.settings.relay_access_key.clone().ok_or_else(|| {
                "configurez d'abord votre clé d'accès privée du relais".to_string()
            })?;
            let default_name = session
                .settings
                .relay_player_name
                .clone()
                .unwrap_or_else(|| "Joueur 1".into());
            let game = session.active_game();
            let console_str = game.console.label().to_string();
            let is_switch = matches!(
                game.console,
                zaimule_core::catalog::ConsoleKind::Switch
                    | zaimule_core::catalog::ConsoleKind::Switch2
            );
            let crc = if is_switch || game.crc32_hex.trim().is_empty() || game.id.is_empty() {
                None
            } else {
                Some(game.crc32_hex.clone())
            };
            let title = if game.title.trim().is_empty() {
                "Salon Zaimule".to_string()
            } else {
                game.title.clone()
            };
            (url, key, default_name, console_str, title, crc)
        };

    let chosen_name = player_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(default_name);

    let snapshot = state
        .relay
        .create_room(RelayCreateParams {
            relay_url,
            access_key,
            console: console_str,
            game_title,
            rom_crc32,
            player_name: chosen_name,
            password,
            max_players: max_players.unwrap_or(2),
        })
        .await?;

    let gba_role = state.relay.gba_player_id();
    let peer_id = state.relay.peer_id();
    if let Ok(mut session) = state.session.lock() {
        session.set_online_link_enabled_with_role(true, gba_role);
        if snapshot.console.eq_ignore_ascii_case("NDS") && session.nds_wifi_mode == NdsWifiMode::Off
        {
            let dns = session.nds_wifi_wfc_dns;
            session.configure_nds_wifi(NdsWifiMode::LocalNiFi, peer_id, dns);
        }
    }
    Ok(snapshot)
}

#[tauri::command]
async fn relay_join_room(
    state: tauri::State<'_, AppState>,
    invite_or_code: String,
    session_key: Option<String>,
    player_name: Option<String>,
    password: Option<String>,
) -> Result<RelayStatusSnapshot, String> {
    let (relay_url, access_key, default_name, local_crc) =
        {
            let session = state
                .session
                .lock()
                .map_err(|_| "verrou session indisponible".to_string())?;
            let url = session.settings.relay_url.clone().ok_or_else(|| {
                "configurez d'abord l'adresse du serveur relais (wss://)".to_string()
            })?;
            let key = session.settings.relay_access_key.clone().ok_or_else(|| {
                "configurez d'abord votre clé d'accès privée du relais".to_string()
            })?;
            let default_name = session
                .settings
                .relay_player_name
                .clone()
                .unwrap_or_else(|| "Joueur 2".into());
            let game = session.active_game();
            let is_switch = matches!(
                game.console,
                zaimule_core::catalog::ConsoleKind::Switch
                    | zaimule_core::catalog::ConsoleKind::Switch2
            );
            let crc = if is_switch || game.crc32_hex.trim().is_empty() || game.id.is_empty() {
                None
            } else {
                Some(game.crc32_hex.clone())
            };
            (url, key, default_name, crc)
        };

    let chosen_name = player_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(default_name);

    let snapshot = state
        .relay
        .join_room(RelayJoinParams {
            relay_url,
            access_key,
            invite_or_code,
            explicit_session_key: session_key,
            local_rom_crc32: local_crc,
            player_name: chosen_name,
            password,
        })
        .await?;

    let gba_role = state.relay.gba_player_id();
    let peer_id = state.relay.peer_id();
    if let Ok(mut session) = state.session.lock() {
        session.set_online_link_enabled_with_role(true, gba_role);
        if snapshot.console.eq_ignore_ascii_case("NDS") && session.nds_wifi_mode == NdsWifiMode::Off
        {
            let dns = session.nds_wifi_wfc_dns;
            session.configure_nds_wifi(NdsWifiMode::LocalNiFi, peer_id, dns);
        }
    }
    Ok(snapshot)
}

#[tauri::command]
fn relay_leave_room(state: tauri::State<AppState>) -> RelayStatusSnapshot {
    let _ = state.switch_tunnel.stop(&state.relay);
    state.trade_hub.reset();
    if let Ok(mut session) = state.session.lock() {
        session.set_online_link_enabled_with_role(false, 0);
        let dns = session.nds_wifi_wfc_dns;
        session.configure_nds_wifi(NdsWifiMode::Off, 1, dns);
    }
    state.nds_wfc.reset();
    state.relay.leave_room()
}

#[tauri::command]
fn relay_send_chat(
    state: tauri::State<AppState>,
    text: String,
) -> Result<RelayStatusSnapshot, String> {
    state.relay.send_chat(&text)
}

#[tauri::command]
fn get_relay_status(state: tauri::State<AppState>) -> RelayStatusSnapshot {
    state.relay.status_snapshot()
}

#[tauri::command]
async fn relay_start_switch_tunnel(
    state: tauri::State<'_, AppState>,
    host_room_port: Option<u16>,
) -> Result<SwitchTunnelStatus, String> {
    state
        .switch_tunnel
        .start(Arc::clone(&state.relay), host_room_port)
        .await
}

#[tauri::command]
fn relay_stop_switch_tunnel(state: tauri::State<AppState>) -> SwitchTunnelStatus {
    state.switch_tunnel.stop(&state.relay)
}

#[tauri::command]
fn get_switch_tunnel_status(state: tauri::State<AppState>) -> SwitchTunnelStatus {
    state.switch_tunnel.status_snapshot()
}

fn resolve_trade_sram_target(
    app: &AppHandle,
    session: &mut EmulatorSession,
    requested_game_id: Option<String>,
) -> Result<(String, PathBuf, Vec<u8>), String> {
    let target_id = requested_game_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| session.active_game_id.clone());
    if target_id.is_empty() {
        return Err(
            "sélectionnez d'abord un jeu Pokémon GB, GBA ou NDS dans votre bibliothèque".into(),
        );
    }
    let path = sram_path(app, &target_id)?;

    // Si le jeu demandé est actuellement chargé en mémoire, synchroniser sa SRAM vivante
    if session.active_game_id == target_id {
        session.sync_active_sram();
        let live = session.active_sram_bytes();
        if !live.is_empty() {
            return Ok((target_id, path, live.to_vec()));
        }
    }

    if let Some(disk_bytes) = load_sram_bytes(&path)? {
        if !disk_bytes.is_empty() {
            return Ok((target_id, path, disk_bytes));
        }
    }

    // Repli pratique : vérifier si un fichier `.sav` existe directement à côté de la ROM
    if let Some(rom_str) = session
        .catalog
        .iter()
        .find(|g| g.id == target_id)
        .and_then(|g| g.rom_path.as_deref())
    {
        let sidecar_sav = PathBuf::from(rom_str).with_extension("sav");
        if sidecar_sav.is_file() {
            if let Ok(bytes) = fs::read(&sidecar_sav) {
                if !bytes.is_empty() {
                    return Ok((target_id, sidecar_sav, bytes));
                }
            }
        }
    }

    Err(
        "aucune sauvegarde .srm / .sav trouvée pour ce jeu (sauvegardez au moins une fois en jeu avant d'ouvrir le Trade Hub)"
            .into(),
    )
}

#[tauri::command]
fn trade_inspect_active_save(
    app: AppHandle,
    state: tauri::State<AppState>,
    game_id: Option<String>,
) -> Result<PokemonSaveInventory, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let (_id, _path, bytes) = resolve_trade_sram_target(&app, &mut session, game_id)?;
    inspect_pokemon_save(&bytes)
}

#[tauri::command]
fn trade_offer_pokemon(
    app: AppHandle,
    state: tauri::State<AppState>,
    game_id: Option<String>,
    box_index: u8,
    slot_index: u8,
) -> Result<TradeHubStatus, String> {
    let (resolved_id, path, bytes) = {
        let mut session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        resolve_trade_sram_target(&app, &mut session, game_id)?
    };
    state.trade_hub.post_offer(
        &state.relay,
        Some(&state.session),
        resolved_id,
        path,
        &bytes,
        box_index,
        slot_index,
    )
}

#[tauri::command]
fn trade_accept_and_commit(
    state: tauri::State<AppState>,
    allow_evolution: Option<bool>,
) -> Result<TradeHubStatus, String> {
    state.trade_hub.accept_offer(
        &state.relay,
        Some(&state.session),
        allow_evolution.unwrap_or(true),
    )
}

#[tauri::command]
fn trade_cancel(state: tauri::State<AppState>, reason: Option<String>) -> TradeHubStatus {
    state.trade_hub.cancel_trade(&state.relay, reason)
}

#[tauri::command]
fn get_trade_hub_status(state: tauri::State<AppState>) -> TradeHubStatus {
    state
        .trade_hub
        .poll_and_snapshot(&state.relay, Some(&state.session))
}

#[tauri::command]
fn save_recorded_macro(
    app: AppHandle,
    state: tauri::State<AppState>,
    name: String,
    frames: Vec<u16>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.save_custom_macro(name, frames)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn save_keymapper_layout(
    app: AppHandle,
    state: tauri::State<AppState>,
    widgets: Vec<KeymapWidget>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.update_keymapper_widgets(widgets)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn configure_nds_wifi(
    state: tauri::State<AppState>,
    mode: String,
    wfc_dns: Option<String>,
) -> Result<NdsWifiTelemetry, String> {
    let parsed_mode = NdsWifiMode::parse_str(&mode)?;
    let parsed_dns = parse_optional_wfc_dns(wfc_dns.as_deref())?;
    let peer_id = state.relay.peer_id();
    // Same lock order as a frame step, which could otherwise reopen flows right after the reset.
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    if parsed_mode != NdsWifiMode::WfcAccessPoint {
        state.nds_wfc.reset();
    }
    state.nds_wfc.set_wfc_server(parsed_dns);
    session.configure_nds_wifi(parsed_mode, peer_id, parsed_dns);
    Ok(session.nds_wifi_telemetry())
}

#[tauri::command]
fn get_nds_wifi_status(state: tauri::State<AppState>) -> Result<NdsWifiTelemetry, String> {
    let session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.nds_wifi_telemetry())
}

#[tauri::command]
async fn step_viewport(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    buttons_p1: u16,
    buttons_p2: u16,
    turbo_active: bool,
    speed_mult: Option<u8>,
) -> Result<ViewportStepResponse, String> {
    let session_arc = Arc::clone(&state.session);
    let relay_arc = Arc::clone(&state.relay);
    let nds_wfc_arc = Arc::clone(&state.nds_wfc);
    let last_sram_flush = Arc::clone(&state.last_sram_flush_ms);
    let last_playtime_flush = Arc::clone(&state.last_playtime_flush_ms);
    let speed = speed_mult.unwrap_or(1);

    let (resp, sram_to_flush, lib_to_flush) = state
        .emu_worker
        .run(move || -> Result<_, String> {
            let now = now_unix_ms();
            let mut session = session_arc
                .lock()
                .map_err(|_| "verrou session indisponible".to_string())?;
            let online_active = relay_arc.is_in_room();
            if online_active {
                let gba_role = relay_arc.gba_player_id();
                if !session.online_link_enabled || session.online_gba_player_id != gba_role {
                    session.set_online_link_enabled_with_role(true, gba_role);
                }
                for incoming in relay_arc.drain_incoming_gb_link() {
                    session.push_remote_link_payload(incoming);
                }
                for incoming in relay_arc.drain_incoming_gba_link() {
                    session.push_remote_gba_link_payload(incoming);
                }
                for incoming in relay_arc.drain_incoming_nds_wifi() {
                    session.push_remote_nds_wifi_packet(incoming);
                }
            } else if session.online_link_enabled {
                session.set_online_link_enabled_with_role(false, 0);
            }
            if session.nds_wifi_mode == NdsWifiMode::WfcAccessPoint {
                for incoming_ip in nds_wfc_arc.poll_inbound_ipv4() {
                    session.push_nds_wfc_external_ip(incoming_ip);
                }
            }
            let out = session.step_viewport_with_speed(buttons_p1, buttons_p2, turbo_active, speed);
            if online_active {
                for outgoing in session.drain_outgoing_link_payloads() {
                    relay_arc.send_gb_link_payload(outgoing);
                }
                for outgoing in session.drain_outgoing_gba_link_payloads() {
                    relay_arc.send_gba_link_payload(outgoing);
                }
                for outgoing in session.drain_outgoing_nds_wifi_packets() {
                    relay_arc.send_nds_wifi_packet(outgoing);
                }
            }
            if session.nds_wifi_mode == NdsWifiMode::WfcAccessPoint {
                for ext_ip in session.drain_nds_wfc_external_ip() {
                    nds_wfc_arc.submit_outbound_ipv4(&ext_ip);
                }
            }
            let flush_sram = maybe_collect_live_sram(&last_sram_flush, &mut session, now);
            let flush_lib = maybe_collect_live_library(&last_playtime_flush, &mut session, now);
            Ok((out, flush_sram, flush_lib))
        })
        .await?;

    spawn_live_disk_flushes(app, sram_to_flush, lib_to_flush);
    Ok(resp)
}

#[tauri::command]
async fn step_viewport_binary(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    buttons_p1: u16,
    buttons_p2: u16,
    turbo_active: bool,
    speed_mult: Option<u8>,
    options: Option<StepViewportOptions>,
) -> Result<tauri::ipc::Response, String> {
    let session_arc = Arc::clone(&state.session);
    let relay_arc = Arc::clone(&state.relay);
    let nds_wfc_arc = Arc::clone(&state.nds_wfc);
    let last_sram_flush = Arc::clone(&state.last_sram_flush_ms);
    let last_playtime_flush = Arc::clone(&state.last_playtime_flush_ms);
    let speed = speed_mult.unwrap_or(1);

    let (pkt, sram_to_flush, lib_to_flush) = state
        .emu_worker
        .run(move || -> Result<_, String> {
            let now = now_unix_ms();
            let mut session = session_arc
                .lock()
                .map_err(|_| "verrou session indisponible".to_string())?;
            let online_active = relay_arc.is_in_room();
            if online_active {
                let gba_role = relay_arc.gba_player_id();
                if !session.online_link_enabled || session.online_gba_player_id != gba_role {
                    session.set_online_link_enabled_with_role(true, gba_role);
                }
                for incoming in relay_arc.drain_incoming_gb_link() {
                    session.push_remote_link_payload(incoming);
                }
                for incoming in relay_arc.drain_incoming_gba_link() {
                    session.push_remote_gba_link_payload(incoming);
                }
                for incoming in relay_arc.drain_incoming_nds_wifi() {
                    session.push_remote_nds_wifi_packet(incoming);
                }
            } else if session.online_link_enabled {
                session.set_online_link_enabled_with_role(false, 0);
            }
            if session.nds_wifi_mode == NdsWifiMode::WfcAccessPoint {
                for incoming_ip in nds_wfc_arc.poll_inbound_ipv4() {
                    session.push_nds_wfc_external_ip(incoming_ip);
                }
            }
            let mut step_opts = zaimule_emu::session::BinaryStepOptions::default();
            if let Some(opts) = options {
                if let (Some(x), Some(y), Some(pressed)) =
                    (opts.stylus_x, opts.stylus_y, opts.stylus_pressed)
                {
                    session.set_nds_stylus(x, y, pressed);
                }
                if let Some(flag) = opts.include_debug_meta {
                    step_opts.include_debug_meta = flag;
                }
                if let Some(flag) = opts.prefer_rgb565 {
                    step_opts.prefer_rgb565 = flag;
                }
                if let Some(flag) = opts.skip_render {
                    step_opts.skip_render = flag;
                }
            }
            let out = session.step_viewport_binary_bytes_with_options(
                buttons_p1,
                buttons_p2,
                turbo_active,
                speed,
                step_opts,
            );
            if online_active {
                for outgoing in session.drain_outgoing_link_payloads() {
                    relay_arc.send_gb_link_payload(outgoing);
                }
                for outgoing in session.drain_outgoing_gba_link_payloads() {
                    relay_arc.send_gba_link_payload(outgoing);
                }
                for outgoing in session.drain_outgoing_nds_wifi_packets() {
                    relay_arc.send_nds_wifi_packet(outgoing);
                }
            }
            if session.nds_wifi_mode == NdsWifiMode::WfcAccessPoint {
                for ext_ip in session.drain_nds_wfc_external_ip() {
                    nds_wfc_arc.submit_outbound_ipv4(&ext_ip);
                }
            }
            let flush_sram = maybe_collect_live_sram(&last_sram_flush, &mut session, now);
            let flush_lib = maybe_collect_live_library(&last_playtime_flush, &mut session, now);
            Ok((out, flush_sram, flush_lib))
        })
        .await?;

    spawn_live_disk_flushes(app, sram_to_flush, lib_to_flush);
    Ok(tauri::ipc::Response::new(pkt))
}

#[tauri::command]
fn set_dual_link_enabled(
    state: tauri::State<AppState>,
    enabled: bool,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.set_dual_link_enabled(enabled))
}

#[tauri::command]
fn set_quad_link_enabled(
    state: tauri::State<AppState>,
    enabled: bool,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.set_quad_link_mode(enabled))
}

#[tauri::command]
async fn get_vram_and_disassembly(
    state: tauri::State<'_, AppState>,
) -> Result<DebuggerPayload, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<DebuggerPayload, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        Ok(session.inspect_vram_and_disassembly())
    })
    .await
    .map_err(|e| format!("tâche débogueur interrompue : {e}"))?
}

#[tauri::command]
fn toggle_breakpoint(state: tauri::State<AppState>, addr: u32) -> Result<DebuggerPayload, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.toggle_breakpoint(addr))
}

#[tauri::command]
async fn create_save_state(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    slot: u8,
    label: String,
) -> Result<SaveStateSlotInfo, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<SaveStateSlotInfo, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        let info = session.create_save_state(slot, label, now_unix_ms())?;
        if let Some(persisted) = session.export_save_state_envelope(slot) {
            if let Ok(path) = state_slot_path(&app, &session.active_game_id, persisted.info.slot) {
                let _ = save_state_slot_atomic(&path, &persisted);
            }
        }
        flush_sram_best_effort(&app, &mut session);
        Ok(info)
    })
    .await
    .map_err(|e| format!("tâche save state interrompue : {e}"))?
}

#[tauri::command]
async fn restore_save_state(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    slot: u8,
) -> Result<SaveStateSlotInfo, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<SaveStateSlotInfo, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        let game_id = session.active_game_id.clone();
        if let Ok(path) = state_slot_path(&app, &game_id, slot.clamp(1, 9)) {
            if let Ok(Some(persisted)) = load_state_slot_atomic(&path) {
                session.import_save_state_envelope(game_id, persisted);
            }
        }
        session.restore_save_state(slot)
    })
    .await
    .map_err(|e| format!("tâche restauration save state interrompue : {e}"))?
}

#[tauri::command]
fn delete_save_state(
    app: AppHandle,
    state: tauri::State<AppState>,
    slot: u8,
) -> Result<Vec<SaveStateSlotInfo>, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let game_id = session.active_game_id.clone();
    let slots = session.delete_save_state(slot)?;
    if !game_id.is_empty() {
        if let Ok(path) = state_slot_path(&app, &game_id, slot.clamp(1, 9)) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(slots)
}

#[tauri::command]
async fn rewind_frames(
    state: tauri::State<'_, AppState>,
    steps_back: usize,
) -> Result<u64, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<u64, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.rewind(steps_back.max(1))
    })
    .await
    .map_err(|e| format!("tâche rembobinage interrompue : {e}"))?
}

#[tauri::command]
fn set_active_macro(
    state: tauri::State<AppState>,
    macro_id: Option<String>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.set_active_macro(macro_id))
}

#[tauri::command]
fn update_game_override(
    app: AppHandle,
    state: tauri::State<AppState>,
    game_id: String,
    shader: ShaderPreset,
    scale: u8,
    speed_multiplier: u8,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let entry = session.settings.game_overrides.entry(game_id).or_default();
    entry.custom_shader = Some(shader);
    entry.custom_scale = Some(scale.clamp(1, 8));
    entry.custom_speed_multiplier = Some(speed_multiplier.clamp(1, 8));

    persist_settings_best_effort(&app, &mut session);
    Ok(session.bootstrap_snapshot())
}

#[tauri::command]
async fn update_ui_preferences(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    shader_css: Option<String>,
    upscaler_mode: Option<String>,
    speed_multiplier: Option<u8>,
    nds_layout: Option<String>,
    extras: Option<UiPreferencesExtras>,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        let (nds_3d_scale, viewport_integer_scale, rewind_enabled) = match extras {
            Some(ex) => (
                ex.nds_hd_scale,
                ex.viewport_integer_scale,
                ex.rewind_enabled,
            ),
            None => (None, None, None),
        };
        let snap = session.update_ui_preferences_extended(
            shader_css,
            upscaler_mode,
            speed_multiplier,
            nds_layout,
            nds_3d_scale,
            viewport_integer_scale,
            rewind_enabled,
        );
        persist_settings_best_effort(&app, &mut session);
        Ok(snap)
    })
    .await
    .map_err(|e| format!("tâche préférences interrompue : {e}"))?
}

#[tauri::command]
fn toggle_mod_layer(
    state: tauri::State<AppState>,
    mod_id: String,
    enabled: bool,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    for layer in &mut session.mod_layers {
        if layer.id == mod_id {
            layer.enabled = enabled;
        }
    }
    Ok(session.bootstrap_snapshot())
}

#[tauri::command]
fn export_ips_diff(state: tauri::State<AppState>) -> Result<Vec<u8>, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.export_active_ips_patch()
}

#[tauri::command]
fn export_portable_pack_archive(state: tauri::State<AppState>) -> Result<Vec<u8>, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.export_portable_pack()
}

#[tauri::command]
fn import_portable_pack_archive(
    app: AppHandle,
    state: tauri::State<AppState>,
    bytes: Vec<u8>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    import_pack_with_backup(&app, &mut session, &bytes)?;
    Ok(session.bootstrap_snapshot())
}

#[tauri::command]
async fn set_nds_stylus(
    state: tauri::State<'_, AppState>,
    x: u8,
    y: u8,
    pressed: bool,
) -> Result<(), String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.set_nds_stylus(x, y, pressed);
        Ok(())
    })
    .await
    .map_err(|e| format!("tâche stylet interrompue : {e}"))?
}

#[tauri::command]
fn paint_vram_atlas_pixel(
    state: tauri::State<AppState>,
    atlas_x: u16,
    atlas_y: u16,
    color_idx: u8,
) -> Result<DebuggerPayload, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.paint_vram_atlas_pixel(atlas_x, atlas_y, color_idx))
}

#[tauri::command]
fn post_netplay_chat_message(
    state: tauri::State<AppState>,
    sender: String,
    text: String,
    share_slot: Option<u8>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.post_netplay_chat_message(sender, text, share_slot, now_unix_ms())
}

#[tauri::command]
fn set_hardware_overclock_profile(
    app: AppHandle,
    state: tauri::State<AppState>,
    cpu_overclock_pct: u16,
    pgxp_subpixel: bool,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.set_hardware_overclock_profile(cpu_overclock_pct, pgxp_subpixel);
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn submit_ghost_leaderboard_run(
    state: tauri::State<AppState>,
    player_name: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.submit_ghost_leaderboard_run(player_name))
}

#[tauri::command]
fn challenge_ghost_run(
    state: tauri::State<AppState>,
    ghost_id: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.challenge_ghost_run(&ghost_id)
}

#[tauri::command]
fn install_community_ips_mod(
    state: tauri::State<AppState>,
    mod_id: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.install_community_ips_mod(&mod_id)
}

#[tauri::command]
fn inspect_sram_hex_view(
    state: tauri::State<AppState>,
    offset: usize,
) -> Result<SramHexInspection, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.sync_active_sram();
    Ok(session.inspect_active_sram_hex(offset))
}

#[tauri::command]
fn write_sram_byte_live(
    app: AppHandle,
    state: tauri::State<AppState>,
    offset: usize,
    value: u8,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.write_active_sram_byte(offset, value)?;
    flush_sram_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn transfer_sram_p1_to_p2(
    app: AppHandle,
    state: tauri::State<AppState>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.transfer_sram_p1_to_p2()?;
    flush_sram_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn advance_tournament_match(
    state: tauri::State<AppState>,
    match_id: String,
    score_a: u32,
    score_b: u32,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.advance_tournament_match(&match_id, score_a, score_b)
}

#[tauri::command]
fn toggle_tournament_spectator(state: tauri::State<AppState>) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.toggle_tournament_spectator_mode())
}

#[tauri::command]
fn add_memory_watchpoint(
    app: AppHandle,
    state: tauri::State<AppState>,
    raw_addr: String,
    label: String,
    frozen: bool,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.add_memory_watchpoint(&raw_addr, &label, frozen)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn toggle_watchpoint_freeze(
    app: AppHandle,
    state: tauri::State<AppState>,
    watch_id: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.toggle_watchpoint_freeze(&watch_id)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn remove_memory_watchpoint(
    app: AppHandle,
    state: tauri::State<AppState>,
    watch_id: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.remove_memory_watchpoint(&watch_id)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn toggle_tas_timeline_button(
    app: AppHandle,
    state: tauri::State<AppState>,
    macro_id: Option<String>,
    segment_index: usize,
    button_bit: u16,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap =
        session.toggle_tas_timeline_button(macro_id.as_deref(), segment_index, button_bit)?;
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn load_settings(app: AppHandle) -> Result<LoadedJson, String> {
    let mut loaded = load_json_atomic(&settings_path(&app)?)?;
    if let Some(obj) = loaded.value.as_object_mut() {
        obj.remove("relayUrl");
        obj.remove("relayAccessKey");
    }
    Ok(loaded)
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    state: tauri::State<AppState>,
    settings: Value,
) -> Result<(), String> {
    if let Ok(mut parsed) = serde_json::from_value::<GlobalSettings>(settings.clone()) {
        if let Ok(mut session) = state.session.lock() {
            if parsed.relay_url.is_none() {
                parsed.relay_url = session.settings.relay_url.clone();
            }
            // The key only changes through configure_relay_server, which also updates the OS store.
            parsed.relay_access_key = session.settings.relay_access_key.clone();
            if parsed.relay_player_name.is_none() {
                parsed.relay_player_name = session.settings.relay_player_name.clone();
            }
            session.apply_loaded_settings(parsed);
            return write_settings(&app, &session);
        }
    }
    save_json_atomic(&settings_path(&app)?, &settings)
}

fn import_paths_impl(
    app: &AppHandle,
    session_arc: &Arc<Mutex<EmulatorSession>>,
    paths: Vec<PathBuf>,
) -> Result<StationBootstrap, String> {
    let mut session = session_arc
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    flush_sram_best_effort(app, &mut session);

    let mut rom_paths = Vec::new();
    let mut key_paths = Vec::new();
    let mut bios_paths = Vec::new();
    let mut ips_paths = Vec::new();
    let mut pack_paths = Vec::new();
    let mut special_handled = false;

    for p in paths {
        let lower_name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();

        if p.is_file() && lower_name.ends_with(".ips") {
            ips_paths.push((lower_name, p));
            continue;
        }
        if p.is_file() && lower_name.ends_with(".zaimule-pack") {
            pack_paths.push(p);
            continue;
        }
        if p.is_file() && lower_name.ends_with(".keys") {
            key_paths.push(p);
            continue;
        }
        if p.is_file() && looks_like_bios_path(&p) {
            bios_paths.push(p);
            continue;
        }
        rom_paths.push(p);
    }

    // 1. Switch encryption keys & console BIOS/firmware packs first
    if !key_paths.is_empty() {
        session.import_switch_keys(&key_paths)?;
        special_handled = true;
    }
    if !bios_paths.is_empty() {
        let _ = session.import_bios_paths(&bios_paths)?;
        special_handled = true;
    }

    // 2. ROM files and directories next so active game is selected before applying patches/packs
    if !rom_paths.is_empty() {
        let report = session.import_paths(&rom_paths)?;
        if report.imported_entries.is_empty()
            && !special_handled
            && ips_paths.is_empty()
            && pack_paths.is_empty()
        {
            if !report.errors.is_empty() {
                return Err(report.errors.join(" · "));
            }
            if report.skipped_files > 0 {
                return Err(
                    "Aucun jeu reconnu (.gb, .gbc, .gba, .nds, .nsp, .xci, .nsz, .xcz, .nro, .nso, .nx, .nup, .zip, .7z)."
                        .into(),
                );
            }
        }
    }

    // 3. Preload existing disk SRAM/save states BEFORE applying portable packs so packs aren't overwritten
    if !rom_paths.is_empty() {
        let active_id = session.active_game_id.clone();
        preload_disk_assets_for_game(app, &mut session, &active_id);
    }

    // 4. Apply IPS patches onto the newly-imported or active ROM
    for (lower_name, p) in ips_paths {
        let patch_bytes = fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let _ = session.apply_custom_ips_to_active_game(&lower_name, &patch_bytes)?;
    }

    // 5. Apply portable packs LAST and persist their SRAM/slots/settings directly to disk
    for p in pack_paths {
        let bytes = fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        import_pack_with_backup(app, &mut session, &bytes)?;
    }

    persist_library_best_effort(app, &session);
    persist_settings_best_effort(app, &mut session);
    Ok(session.bootstrap_snapshot())
}

fn scan_directory_impl(
    app: &AppHandle,
    session_arc: &Arc<Mutex<EmulatorSession>>,
    dir: PathBuf,
) -> Result<StationBootstrap, String> {
    let mut session = session_arc
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    flush_sram_best_effort(app, &mut session);
    let prev_active = session.active_game_id.clone();
    let report = session.scan_directory_and_merge(&dir);
    if session.active_game_id != prev_active {
        let active_id = session.active_game_id.clone();
        preload_disk_assets_for_game(app, &mut session, &active_id);
    }
    persist_library_best_effort(app, &session);
    persist_settings_best_effort(app, &mut session);

    if report.imported_entries.is_empty() && !report.unsupported_archives.is_empty() {
        return Err(format!(
            "Archive non supportée détectée ({}). Utilisez .zip, .7z ou le fichier ROM direct.",
            report.unsupported_archives[0]
        ));
    }
    if report.imported_entries.is_empty() && !report.errors.is_empty() {
        return Err(report.errors.join(" · "));
    }
    Ok(session.bootstrap_snapshot())
}

#[tauri::command]
async fn pick_and_import_roms(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<StationBootstrap, String> {
    let app_for_dialog = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app_for_dialog
            .dialog()
            .file()
            .set_title("Importer des jeux ou archives (.gb, .gba, .nds, .nsp, .nx, .zip, .7z)")
            .add_filter(
                "Jeux & Archives",
                &[
                    "gb", "gbc", "dmg", "gba", "nds", "srl", "zip", "7z", "nsp", "xci", "nsz",
                    "xcz", "nro", "nso", "nx", "nup",
                ],
            )
            .blocking_pick_files()
    })
    .await
    .map_err(|e| format!("échec ouverture sélecteur de fichiers : {e}"))?;

    let Some(files) = picked else {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        return Ok(session.bootstrap_snapshot());
    };
    let paths: Vec<PathBuf> = files
        .into_iter()
        .filter_map(|f| f.into_path().ok())
        .collect();
    if paths.is_empty() {
        return Err("aucun chemin de fichier valide sélectionné".into());
    }
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || import_paths_impl(&app, &session_arc, paths))
        .await
        .map_err(|e| format!("tâche importation interrompue : {e}"))?
}

#[tauri::command]
async fn pick_and_scan_folder(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<StationBootstrap, String> {
    let app_for_dialog = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app_for_dialog
            .dialog()
            .file()
            .set_title("Choisir un dossier de jeux (.gb, .gba, .nds, .nsp, .nx, .zip, .7z)")
            .blocking_pick_folder()
    })
    .await
    .map_err(|e| format!("échec ouverture sélecteur de dossier : {e}"))?;

    let Some(folder) = picked else {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        return Ok(session.bootstrap_snapshot());
    };
    let dir = folder
        .into_path()
        .map_err(|e| format!("dossier sélectionné invalide : {e}"))?;
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || scan_directory_impl(&app, &session_arc, dir))
        .await
        .map_err(|e| format!("tâche scan dossier interrompue : {e}"))?
}

#[tauri::command]
async fn import_rom_paths(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    paths: Vec<String>,
) -> Result<StationBootstrap, String> {
    if paths.is_empty() {
        return Err("aucun fichier ou dossier reçu".into());
    }
    let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || import_paths_impl(&app, &session_arc, path_bufs))
        .await
        .map_err(|e| format!("tâche importation chemins interrompue : {e}"))?
}

#[tauri::command]
async fn scan_rom_directory(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    dir_path: String,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        scan_directory_impl(&app, &session_arc, PathBuf::from(dir_path))
    })
    .await
    .map_err(|e| format!("tâche scan dossier interrompue : {e}"))?
}

#[tauri::command]
fn remove_rom_directory(
    app: AppHandle,
    state: tauri::State<AppState>,
    dir_path: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.remove_rom_directory(&dir_path)?;
    persist_library_best_effort(&app, &session);
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
async fn rescan_all_rom_directories(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        flush_sram_best_effort(&app, &mut session);
        let prev_active = session.active_game_id.clone();
        let report = session.rescan_all_rom_directories();
        if session.active_game_id != prev_active {
            let active_id = session.active_game_id.clone();
            preload_disk_assets_for_game(&app, &mut session, &active_id);
        }
        let _ = session.take_playtime_dirty();
        persist_library_best_effort(&app, &session);
        persist_settings_best_effort(&app, &mut session);

        if report.imported_entries.is_empty() && !report.errors.is_empty() {
            return Err(report.errors.join(" · "));
        }
        Ok(session.bootstrap_snapshot())
    })
    .await
    .map_err(|e| format!("tâche rescan dossiers interrompue : {e}"))?
}

#[tauri::command]
async fn remove_game_from_library(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    game_id: String,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        flush_sram_best_effort(&app, &mut session);
        let snap = session.remove_game(&game_id)?;
        if let Ok(rp) = rom_archive_path(&app, &game_id) {
            let _ = fs::remove_file(rp);
        }
        if let Ok(cdir) = covers_dir(&app) {
            metadata_fetcher::remove_cached_cover_files(&cdir, &game_id);
        }
        persist_library_best_effort(&app, &session);
        Ok(snap)
    })
    .await
    .map_err(|e| format!("tâche suppression jeu interrompue : {e}"))?
}

#[tauri::command]
async fn toggle_game_favorite(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    game_id: String,
) -> Result<StationBootstrap, String> {
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        let snap = session.toggle_game_favorite(&game_id)?;
        persist_library_best_effort(&app, &session);
        Ok(snap)
    })
    .await
    .map_err(|e| format!("tâche favori interrompue : {e}"))?
}

#[tauri::command]
fn create_collection(
    app: AppHandle,
    state: tauri::State<AppState>,
    name: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.create_collection(&name)?;
    persist_library_best_effort(&app, &session);
    Ok(snap)
}

#[tauri::command]
fn delete_collection(
    app: AppHandle,
    state: tauri::State<AppState>,
    name: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.delete_collection(&name)?;
    persist_library_best_effort(&app, &session);
    Ok(snap)
}

#[tauri::command]
fn toggle_game_collection(
    app: AppHandle,
    state: tauri::State<AppState>,
    game_id: String,
    collection: String,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.toggle_game_collection(&game_id, &collection)?;
    persist_library_best_effort(&app, &session);
    Ok(snap)
}

#[tauri::command]
fn update_game_metadata(
    app: AppHandle,
    state: tauri::State<AppState>,
    game_id: String,
    update: GameMetadataUpdate,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.update_game_metadata(&game_id, update)?;
    persist_library_best_effort(&app, &session);
    Ok(snap)
}

#[tauri::command]
async fn load_library_covers(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<HashMap<String, CoverFile>, String> {
    let catalog = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.catalog.clone()
    };
    let cdir = covers_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        metadata_fetcher::load_catalog_cover_map(&cdir, &catalog)
    })
    .await
    .map_err(|e| format!("chargement des jaquettes interrompu : {e}"))
}

#[tauri::command]
async fn pick_game_cover(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    game_id: String,
) -> Result<CoverUpdateResponse, String> {
    let app_for_dialog = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app_for_dialog
            .dialog()
            .file()
            .set_title("Choisir une jaquette (.png, .jpg, .webp)")
            .add_filter(
                "Images (.png, .jpg, .jpeg, .webp)",
                &["png", "jpg", "jpeg", "webp"],
            )
            .blocking_pick_file()
    })
    .await
    .map_err(|e| format!("dialogue jaquette interrompu : {e}"))?;

    let Some(file_path) = picked else {
        return Err("sélection annulée".into());
    };
    let src_path = file_path
        .into_path()
        .map_err(|e| format!("chemin d'image invalide : {e}"))?;

    let cdir = covers_dir(&app)?;
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<CoverUpdateResponse, String> {
        let filename = metadata_fetcher::import_custom_cover_file(&cdir, &game_id, &src_path)?;
        let cover = metadata_fetcher::find_cover_file(&cdir, &filename);
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        let bootstrap = session.set_game_cover_path(&game_id, Some(filename))?;
        persist_library_best_effort(&app, &session);
        Ok(CoverUpdateResponse {
            game_id,
            cover,
            bootstrap,
        })
    })
    .await
    .map_err(|e| format!("importation jaquette interrompue : {e}"))?
}

#[tauri::command]
async fn clear_game_cover(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    game_id: String,
) -> Result<StationBootstrap, String> {
    let cdir = covers_dir(&app)?;
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<StationBootstrap, String> {
        metadata_fetcher::remove_cached_cover_files(&cdir, &game_id);
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        let bootstrap = session.set_game_cover_path(&game_id, None)?;
        persist_library_best_effort(&app, &session);
        Ok(bootstrap)
    })
    .await
    .map_err(|e| format!("suppression jaquette interrompue : {e}"))?
}

async fn apply_enrichment_outcomes(
    app: &AppHandle,
    session_arc: &Arc<Mutex<EmulatorSession>>,
    outcomes: Vec<metadata_fetcher::SingleEnrichOutcome>,
) -> Result<MetadataEnrichResponse, String> {
    let processed_count = outcomes.len();
    let mut covers_found = 0usize;
    let mut metadata_found = 0usize;
    let mut covers = HashMap::new();

    let mut session = session_arc
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;

    for item in outcomes {
        if item.metadata_found {
            metadata_found += 1;
            if let Some(upd) = item.metadata_update {
                let _ = session.update_game_metadata(&item.game_id, upd);
            }
        }
        if item.cover_found {
            covers_found += 1;
            if let Some(fname) = item.cover_filename {
                let _ = session.set_game_cover_path(&item.game_id, Some(fname));
            }
            if let Some(cover) = item.cover {
                covers.insert(item.game_id.clone(), cover);
            }
        }
    }

    persist_library_best_effort(app, &session);
    Ok(MetadataEnrichResponse {
        processed_count,
        covers_found,
        metadata_found,
        covers,
        bootstrap: session.bootstrap_snapshot(),
    })
}

#[tauri::command]
async fn fetch_game_metadata_and_cover(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    game_id: String,
    force_cover_refresh: Option<bool>,
) -> Result<MetadataEnrichResponse, String> {
    let target_game = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session
            .catalog
            .iter()
            .find(|g| g.id == game_id)
            .cloned()
            .ok_or_else(|| format!("jeu introuvable : {game_id}"))?
    };

    let cdir = covers_dir(&app)?;
    let mdir = metadata_cache_dir(&app)?;
    let outcomes = metadata_fetcher::enrich_games_list(
        vec![target_game],
        cdir,
        mdir,
        force_cover_refresh.unwrap_or(true),
    )
    .await?;
    apply_enrichment_outcomes(&app, &state.session, outcomes).await
}

#[tauri::command]
async fn fetch_all_library_metadata(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    force_cover_refresh: Option<bool>,
) -> Result<MetadataEnrichResponse, String> {
    let games = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.catalog.clone()
    };
    if games.is_empty() {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        return Ok(MetadataEnrichResponse {
            processed_count: 0,
            covers_found: 0,
            metadata_found: 0,
            covers: HashMap::new(),
            bootstrap: session.bootstrap_snapshot(),
        });
    }

    let cdir = covers_dir(&app)?;
    let mdir = metadata_cache_dir(&app)?;
    let outcomes = metadata_fetcher::enrich_games_list(
        games,
        cdir,
        mdir,
        force_cover_refresh.unwrap_or(false),
    )
    .await?;
    apply_enrichment_outcomes(&app, &state.session, outcomes).await
}

#[tauri::command]
fn set_auto_rescan_on_startup(
    app: AppHandle,
    state: tauri::State<AppState>,
    enabled: bool,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.set_auto_rescan_on_startup(enabled);
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
async fn pick_cloud_sync_dir(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<StationBootstrap, String> {
    let app_for_dialog = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app_for_dialog
            .dialog()
            .file()
            .set_title("Choisir le dossier de synchronisation Cloud Saves (Drive, OneDrive, iCloud, NAS...)")
            .blocking_pick_folder()
    })
    .await
    .map_err(|e| format!("dialogue dossier cloud interrompu : {e}"))?;

    let Some(folder) = picked else {
        return Err("sélection annulée".into());
    };
    let path = folder
        .into_path()
        .map_err(|e| format!("chemin de dossier invalide : {e}"))?;
    let path_str = path.to_string_lossy().to_string();

    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.set_cloud_sync_dir(Some(path_str));
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
fn clear_cloud_sync_dir(
    app: AppHandle,
    state: tauri::State<AppState>,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.set_cloud_sync_dir(None);
    persist_settings_best_effort(&app, &mut session);
    Ok(snap)
}

#[tauri::command]
async fn sync_cloud_saves_now(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CloudSyncResponse, String> {
    let session_arc = Arc::clone(&state.session);
    let local_saves = save_dir(&app)?;
    tauri::async_runtime::spawn_blocking(move || -> Result<CloudSyncResponse, String> {
        let (cloud_dir, active_id) = {
            let mut session = session_arc
                .lock()
                .map_err(|_| "verrou session indisponible".to_string())?;
            flush_sram_best_effort(&app, &mut session);
            let dir =
                session.settings.cloud_sync_dir.clone().ok_or_else(|| {
                    "aucun dossier de synchronisation cloud configuré".to_string()
                })?;
            (PathBuf::from(dir), session.active_game_id.clone())
        };

        let report = sync_sram_directories(&local_saves, &cloud_dir)?;

        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        if report.downloaded_count > 0 && !active_id.is_empty() {
            preload_disk_assets_for_game(&app, &mut session, &active_id);
        }
        Ok(CloudSyncResponse {
            report,
            bootstrap: session.bootstrap_snapshot(),
        })
    })
    .await
    .map_err(|e| format!("synchronisation cloud interrompue : {e}"))?
}

#[tauri::command]
async fn import_bios_paths(
    state: tauri::State<'_, AppState>,
    paths: Vec<String>,
) -> Result<BiosImportResponse, String> {
    if paths.is_empty() {
        return Err("aucun fichier BIOS ou firmware sélectionné".into());
    }
    let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    let session_arc = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || -> Result<BiosImportResponse, String> {
        let mut session = session_arc
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        let (report, bootstrap) = session.import_bios_paths(&path_bufs)?;
        Ok(BiosImportResponse { report, bootstrap })
    })
    .await
    .map_err(|e| format!("tâche importation BIOS interrompue : {e}"))?
}

#[tauri::command]
async fn pick_and_import_bios(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<BiosImportResponse, String> {
    let app_for_dialog = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app_for_dialog
            .dialog()
            .file()
            .set_title("Importer BIOS / Firmware (.zip, .7z, .bin, .rom)")
            .add_filter(
                "BIOS & Firmware (.zip, .7z, .bin, .rom)",
                &["zip", "7z", "bin", "rom", "bios"],
            )
            .blocking_pick_files()
    })
    .await
    .map_err(|e| format!("échec ouverture sélecteur BIOS : {e}"))?;

    let Some(files) = picked else {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        return Ok(BiosImportResponse {
            report: BiosImportReport::default(),
            bootstrap: session.bootstrap_snapshot(),
        });
    };
    let paths: Vec<PathBuf> = files
        .into_iter()
        .filter_map(|f| f.into_path().ok())
        .collect();
    if paths.is_empty() {
        return Err("aucun fichier BIOS valide sélectionné".into());
    }

    let sys_dir = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.system_dir.clone()
    };
    let report = tauri::async_runtime::spawn_blocking(move || {
        zaimule_core::bios::import_bios_from_paths(&paths, &sys_dir)
    })
    .await
    .map_err(|e| format!("échec importation BIOS : {e}"))??;

    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.refresh_bios_cache();
    Ok(BiosImportResponse {
        report,
        bootstrap: session.bootstrap_snapshot(),
    })
}

#[tauri::command]
fn refresh_switch_vault(state: tauri::State<AppState>) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.refresh_switch_vault())
}

#[tauri::command]
async fn import_switch_engine_path(
    state: tauri::State<'_, AppState>,
    target: SwitchEngineTarget,
    source_path: String,
) -> Result<StationBootstrap, String> {
    let vault_root = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.switch_vault_root.clone()
    };
    let src = PathBuf::from(source_path);
    tauri::async_runtime::spawn_blocking(move || {
        zaimule_core::external::import_switch_engine(&src, &vault_root, target)
    })
    .await
    .map_err(|e| format!("échec tâche d'import Switch : {e}"))??;

    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.refresh_switch_vault())
}

#[tauri::command]
async fn pick_and_import_switch_engine(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    target: SwitchEngineTarget,
    mode: Option<String>,
) -> Result<StationBootstrap, String> {
    let app_for_dialog = app.clone();
    let pick_folder = mode.as_deref() == Some("folder");
    let title = format!("Importer {}", target.label());

    let picked = tauri::async_runtime::spawn_blocking(move || {
        let builder = app_for_dialog.dialog().file().set_title(&title);
        if pick_folder {
            builder.blocking_pick_folder()
        } else {
            builder
                .add_filter(
                    "Émulateur / Archive (.exe, .zip, .7z)",
                    &["exe", "zip", "7z", "AppImage", "app", "bin"],
                )
                .blocking_pick_file()
        }
    })
    .await
    .map_err(|e| format!("échec ouverture sélecteur Switch : {e}"))?;

    let Some(picked_item) = picked else {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        return Ok(session.bootstrap_snapshot());
    };
    let src = picked_item
        .into_path()
        .map_err(|e| format!("chemin sélectionné invalide : {e}"))?;

    let vault_root = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.switch_vault_root.clone()
    };
    tauri::async_runtime::spawn_blocking(move || {
        zaimule_core::external::import_switch_engine(&src, &vault_root, target)
    })
    .await
    .map_err(|e| format!("échec importation moteur Switch : {e}"))??;

    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.refresh_switch_vault())
}

#[tauri::command]
fn import_switch_keys_path(
    state: tauri::State<AppState>,
    paths: Vec<String>,
) -> Result<StationBootstrap, String> {
    if paths.is_empty() {
        return Err("aucun fichier de clés sélectionné".into());
    }
    let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.import_switch_keys(&path_bufs)
}

#[tauri::command]
async fn pick_and_import_switch_keys(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<StationBootstrap, String> {
    let app_for_dialog = app.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app_for_dialog
            .dialog()
            .file()
            .set_title("Importer vos clés Switch (prod.keys / title.keys)")
            .add_filter("Clés Switch (.keys)", &["keys"])
            .blocking_pick_files()
    })
    .await
    .map_err(|e| format!("échec ouverture sélecteur de clés : {e}"))?;

    let Some(files) = picked else {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        return Ok(session.bootstrap_snapshot());
    };
    let paths: Vec<PathBuf> = files
        .into_iter()
        .filter_map(|f| f.into_path().ok())
        .collect();
    if paths.is_empty() {
        return Err("aucun fichier clé valide sélectionné".into());
    }
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    session.import_switch_keys(&paths)
}

#[tauri::command]
async fn import_switch_firmware_path(
    state: tauri::State<'_, AppState>,
    source_path: String,
) -> Result<StationBootstrap, String> {
    let vault_root = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.switch_vault_root.clone()
    };
    let src = PathBuf::from(source_path);
    tauri::async_runtime::spawn_blocking(move || {
        zaimule_core::external::import_switch_firmware(&src, &vault_root)
    })
    .await
    .map_err(|e| format!("échec tâche d'import firmware Switch : {e}"))??;

    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.refresh_switch_vault())
}

#[tauri::command]
async fn pick_and_import_switch_firmware(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    mode: Option<String>,
) -> Result<StationBootstrap, String> {
    let app_for_dialog = app.clone();
    let pick_folder = mode.as_deref() == Some("folder");

    let picked = tauri::async_runtime::spawn_blocking(move || {
        let builder = app_for_dialog
            .dialog()
            .file()
            .set_title("Importer le Firmware Nintendo Switch (.zip, .7z ou dossier .nca)");
        if pick_folder {
            builder.blocking_pick_folder()
        } else {
            builder
                .add_filter("Archive Firmware Switch (.zip, .7z)", &["zip", "7z"])
                .blocking_pick_file()
        }
    })
    .await
    .map_err(|e| format!("échec ouverture sélecteur firmware Switch : {e}"))?;

    let Some(picked_item) = picked else {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        return Ok(session.bootstrap_snapshot());
    };
    let src = picked_item
        .into_path()
        .map_err(|e| format!("chemin firmware invalide : {e}"))?;

    let vault_root = {
        let session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        session.switch_vault_root.clone()
    };
    tauri::async_runtime::spawn_blocking(move || {
        zaimule_core::external::import_switch_firmware(&src, &vault_root)
    })
    .await
    .map_err(|e| format!("échec importation firmware Switch : {e}"))??;

    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    Ok(session.refresh_switch_vault())
}

#[tauri::command]
fn set_game_switch_engine(
    app: AppHandle,
    state: tauri::State<AppState>,
    game_id: String,
    mode: SwitchEngineOverride,
) -> Result<StationBootstrap, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let snap = session.set_game_switch_engine(&game_id, mode)?;
    persist_library_best_effort(&app, &session);
    Ok(snap)
}

#[tauri::command]
fn clear_switch_shader_cache(
    state: tauri::State<AppState>,
    target: SwitchEngineTarget,
) -> Result<SwitchShaderCacheClearResponse, String> {
    let mut session = state
        .session
        .lock()
        .map_err(|_| "verrou session indisponible".to_string())?;
    let (cleared_bytes, bootstrap) = session.clear_switch_shader_cache(target)?;
    Ok(SwitchShaderCacheClearResponse {
        cleared_bytes,
        bootstrap,
    })
}

#[tauri::command]
async fn launch_switch_game(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    game_id: Option<String>,
) -> Result<String, String> {
    let (resolved_game_id, plan, default_player_name) = {
        let mut session = state
            .session
            .lock()
            .map_err(|_| "verrou session indisponible".to_string())?;
        flush_sram_best_effort(&app, &mut session);
        let name = session
            .settings
            .relay_player_name
            .clone()
            .unwrap_or_else(|| "Joueur".into());
        let (gid, plan) = session.prepare_switch_launch(game_id.as_deref())?;
        (gid, plan, name)
    };

    // Si connecté à un salon Multijoueur E2EE, active automatiquement le tunnel loopback 127.0.0.1
    // et pré-remplit `[Multiplayer]` dans le `qt-config.ini` portable de Torzu / Fritchii.
    let mut auto_started_tunnel = false;
    let mut tunnel_note = String::new();
    if state.relay.is_in_room() {
        let tunnel_status = if state.switch_tunnel.is_active() {
            state.switch_tunnel.status_snapshot()
        } else {
            let st = state
                .switch_tunnel
                .start(Arc::clone(&state.relay), None)
                .await?;
            auto_started_tunnel = true;
            st
        };
        let relay_snap = state.relay.status_snapshot();
        let nickname = if relay_snap.player_name.is_empty() {
            default_player_name
        } else {
            relay_snap.player_name
        };
        let room_label = relay_snap
            .room_code
            .as_deref()
            .map(|c| format!("Zaimule #{c}"));
        if tunnel_status.local_port > 0 {
            let _ = apply_switch_multiplayer_config(
                &plan.engine_dir,
                Some(&plan.executable_path),
                &SwitchMultiplayerPatch {
                    nickname,
                    ip: "127.0.0.1".into(),
                    port: tunnel_status.local_port,
                    room_name: room_label,
                },
            );
            tunnel_note = format!(" · Tunnel E2EE 127.0.0.1:{}", tunnel_status.local_port);
        }
    }

    let mut child = spawn_switch_process(&plan.executable_path, &plan.rom_path, plan.target)?;
    let started_at = Instant::now();
    let session_arc = Arc::clone(&state.session);
    let tunnel_arc = Arc::clone(&state.switch_tunnel);
    let relay_arc = Arc::clone(&state.relay);
    let app_handle = app.clone();
    let game_id_for_wait = resolved_game_id;
    let target = plan.target;

    std::thread::spawn(move || {
        let exit_code = child.wait().ok().and_then(|s| s.code());
        if auto_started_tunnel {
            let _ = tunnel_arc.stop(&relay_arc);
        }
        let elapsed_seconds = started_at.elapsed().as_secs();
        if let Ok(mut guard) = session_arc.lock() {
            guard.record_switch_playtime(&game_id_for_wait, elapsed_seconds);
            persist_library_best_effort(&app_handle, &guard);
        }
        let _ = app_handle.emit(
            "switch-session-ended",
            SwitchSessionEndedEvent {
                game_id: game_id_for_wait,
                target,
                elapsed_seconds,
                exit_code,
            },
        );
    });

    Ok(format!(
        "{} lancé : {} ({}){}",
        plan.target.label(),
        plan.rom_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        plan.executable_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        tunnel_note
    ))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let session = Arc::new(Mutex::new(EmulatorSession::new_clean()));
    let session_for_setup = Arc::clone(&session);

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .manage(AppState {
            session,
            relay: Arc::new(RelayClient::new()),
            switch_tunnel: Arc::new(SwitchLdnTunnel::new()),
            trade_hub: Arc::new(TradeHubManager::new()),
            nds_wfc: Arc::new(NdsWfcGateway::new()),
            emu_worker: EmuWorker::spawn(),
            last_sram_flush_ms: Arc::new(AtomicU64::new(0)),
            last_playtime_flush_ms: Arc::new(AtomicU64::new(0)),
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            if let Ok(mut guard) = session_for_setup.lock() {
                if let (Ok(sys), Ok(sav), Ok(cache), Ok(vault)) = (
                    system_dir(&handle),
                    save_dir(&handle),
                    rom_cache_dir(&handle),
                    switch_vault_dir(&handle),
                ) {
                    let _ = fs::create_dir_all(&sys);
                    let _ = fs::create_dir_all(&sav);
                    let _ = fs::create_dir_all(&cache);
                    let _ = fs::create_dir_all(&vault);
                    guard.configure_paths(sys, sav, cache);
                    guard.set_switch_vault_root(vault);
                }

                if let Ok(path) = settings_path(&handle) {
                    if let Ok(loaded) = load_json_atomic(&path) {
                        if loaded.warning.is_some() {
                            guard.warning = loaded.warning;
                        }
                        if !loaded.value.is_null() {
                            if let Ok(parsed) =
                                serde_json::from_value::<GlobalSettings>(loaded.value)
                            {
                                guard.apply_loaded_settings(parsed);
                            }
                        }
                    }
                }

                if let Ok(lp) = library_path(&handle) {
                    if let Ok((lib, lib_warn)) = load_library_atomic(&lp) {
                        if lib_warn.is_some() && guard.warning.is_none() {
                            guard.warning = lib_warn;
                        }
                        for g in &lib.catalog {
                            if g.rom_path.is_none() {
                                if let Ok(rp) = rom_archive_path(&handle, &g.id) {
                                    if rp.is_file() {
                                        if let Ok(bytes) = fs::read(&rp) {
                                            guard.custom_roms.insert(g.id.clone(), bytes);
                                        }
                                    }
                                }
                            }
                        }
                        if !lib.catalog.is_empty()
                            || !lib.rom_directories.is_empty()
                            || !lib.collections.is_empty()
                        {
                            guard.restore_persisted_library(lib);
                        }
                    }
                }

                let active_id = guard.active_game_id.clone();
                preload_disk_assets_for_game(&handle, &mut guard, &active_id);
                // Last, because restoring the library clears the warning this may raise.
                sync_relay_key(&handle, &mut guard);

                if guard.settings.auto_rescan_rom_dirs_on_startup
                    && !guard.settings.rom_directories.is_empty()
                {
                    let rescan_handle = handle.clone();
                    let session_arc = Arc::clone(&session_for_setup);
                    tauri::async_runtime::spawn_blocking(move || {
                        let Ok(mut guard) = session_arc.lock() else {
                            return;
                        };
                        let report = guard.rescan_all_rom_directories();
                        if !report.imported_entries.is_empty() {
                            persist_library_best_effort(&rescan_handle, &guard);
                            let snap = guard.bootstrap_snapshot();
                            let _ = rescan_handle.emit("zaimule-library-updated", snap);
                        }
                    });
                }
            }
            update::check_in_background(handle);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { .. } = event {
                let app = window.app_handle();
                if let Some(state) = app.try_state::<AppState>() {
                    let _ = state.switch_tunnel.stop(&state.relay);
                    state.trade_hub.reset();
                    state.nds_wfc.reset();
                    let _ = state.relay.leave_room();
                    if let Ok(mut guard) = state.session.lock() {
                        flush_sram_best_effort(app, &mut guard);
                        let _ = guard.take_playtime_dirty();
                        persist_library_best_effort(app, &guard);
                        persist_settings_best_effort(app, &mut guard);
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_station_bootstrap,
            select_game,
            reset_active_game,
            import_rom_file,
            pick_and_import_roms,
            pick_and_scan_folder,
            import_rom_paths,
            scan_rom_directory,
            remove_rom_directory,
            rescan_all_rom_directories,
            remove_game_from_library,
            toggle_game_favorite,
            create_collection,
            delete_collection,
            toggle_game_collection,
            update_game_metadata,
            load_library_covers,
            pick_game_cover,
            clear_game_cover,
            fetch_game_metadata_and_cover,
            fetch_all_library_metadata,
            set_auto_rescan_on_startup,
            pick_cloud_sync_dir,
            clear_cloud_sync_dir,
            sync_cloud_saves_now,
            import_bios_paths,
            pick_and_import_bios,
            refresh_switch_vault,
            import_switch_engine_path,
            pick_and_import_switch_engine,
            import_switch_keys_path,
            pick_and_import_switch_keys,
            import_switch_firmware_path,
            pick_and_import_switch_firmware,
            set_game_switch_engine,
            clear_switch_shader_cache,
            launch_switch_game,
            apply_ips_patch_file,
            export_ips_diff,
            export_portable_pack_archive,
            import_portable_pack_archive,
            set_nds_stylus,
            paint_vram_atlas_pixel,
            post_netplay_chat_message,
            set_hardware_overclock_profile,
            submit_ghost_leaderboard_run,
            challenge_ghost_run,
            install_community_ips_mod,
            inspect_sram_hex_view,
            write_sram_byte_live,
            transfer_sram_p1_to_p2,
            advance_tournament_match,
            toggle_tournament_spectator,
            add_memory_watchpoint,
            toggle_watchpoint_freeze,
            remove_memory_watchpoint,
            toggle_tas_timeline_button,
            add_cheat_code,
            toggle_cheat_code,
            remove_cheat_code,
            scan_ram_byte,
            create_netplay_room,
            join_netplay_deep_link,
            connect_netplay_peer,
            configure_relay_server,
            relay_create_room,
            relay_join_room,
            relay_leave_room,
            relay_send_chat,
            get_relay_status,
            relay_start_switch_tunnel,
            relay_stop_switch_tunnel,
            get_switch_tunnel_status,
            trade_inspect_active_save,
            trade_offer_pokemon,
            trade_accept_and_commit,
            trade_cancel,
            get_trade_hub_status,
            configure_nds_wifi,
            get_nds_wifi_status,
            save_recorded_macro,
            save_keymapper_layout,
            step_viewport,
            step_viewport_binary,
            set_dual_link_enabled,
            set_quad_link_enabled,
            get_vram_and_disassembly,
            toggle_breakpoint,
            create_save_state,
            restore_save_state,
            delete_save_state,
            rewind_frames,
            set_active_macro,
            update_game_override,
            update_ui_preferences,
            toggle_mod_layer,
            load_settings,
            save_settings
        ])
        .run(tauri::generate_context!())
        .expect("error while running Zaimule application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_key_reaches_disk_only_without_a_credential_store() {
        let mut session = EmulatorSession::new_clean();
        session.settings.relay_access_key = Some("0123456789abcdef".into());

        session.relay_key_in_keychain = true;
        assert_eq!(settings_json(&session).unwrap().get("relayAccessKey"), None);

        session.relay_key_in_keychain = false;
        assert_eq!(
            settings_json(&session).unwrap()["relayAccessKey"],
            "0123456789abcdef"
        );
    }
}
