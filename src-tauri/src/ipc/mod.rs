//! Stable Tauri command surface and desktop runtime wiring.

use crate::app::{
    host,
    state::{AppState, HostState, StartupState},
    window_chrome,
};
use crate::auth_storage::AuthStorage;
use crate::clipboard::contract::ClipboardAdapter;
use crate::clipboard::{
    capture_coherent, consume_self_write_token, is_self_write_snapshot, SystemClipboardAdapter,
};
use crate::contracts::{self, FactoryResetResult, StartupStatus};
use crate::contributions::transformer as transformers;
use crate::extensions::{BridgeOutcome, BridgeRequest, ExtensionService};
use crate::foundation::AppRoots;
use crate::history::{CaptureSettings, HistoryRepository, ListRequest};
use crate::search::semantic as embeddings;
use crate::{
    artifacts, contributions, foundation, history,
    output::{self, paste},
    search,
};
use anyhow::Context;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_global_shortcut::{Shortcut, ShortcutState};
use tauri_plugin_shell::ShellExt;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClipFacetsUpdated {
    clip_id: Option<String>,
}

fn emit_clip_facets_updated(app: &tauri::AppHandle, clip_id: Option<&str>) {
    let _ = app.emit(
        "clip-facets-updated",
        ClipFacetsUpdated {
            clip_id: clip_id.map(str::to_string),
        },
    );
}

fn emit_capture_privacy_status(app: &tauri::AppHandle, pending: usize) {
    let _ = app.emit(
        "capture-privacy-status",
        serde_json::json!({ "pending": pending }),
    );
}

fn is_extension_webview_label(label: &str) -> bool {
    label.starts_with("extension-")
}

fn is_extension_asset_navigation(url: &url::Url, token: &str) -> bool {
    let path_prefix = format!("/{token}/");
    (url.scheme() == "clipsx-extension"
        && url.host_str() == Some("localhost")
        && url.path().starts_with(&path_prefix))
        || (matches!(url.scheme(), "http" | "https")
            && url.host_str() == Some("clipsx-extension.localhost")
            && url.path().starts_with(&path_prefix))
}

fn is_extension_bridge_close_navigation(url: &url::Url, token: &str) -> bool {
    (url.scheme() == "clipsx-extension-bridge"
        && url.host_str() == Some(token)
        && url.path() == "/close")
        || (matches!(url.scheme(), "http" | "https")
            && url.host_str() == Some("clipsx-extension-bridge.localhost")
            && url.path() == format!("/{token}/close"))
}

fn route_webview_invokes<R, F, G>(
    application_handler: F,
    extension_handler: G,
) -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static
where
    R: tauri::Runtime,
    F: Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static,
    G: Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static,
{
    move |invoke| {
        if is_extension_webview_label(invoke.message.webview_ref().label()) {
            extension_handler(invoke)
        } else {
            application_handler(invoke)
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CoreUtility {
    id: String,
    kind: String,
    label: String,
    version: String,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum ContextActionRunResponse {
    OpenHttpsUrl { url: String },
    Notification { level: String, message: String },
    OpenDialog,
    NativeAction,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtifactUpdate {
    clip_id: String,
    source_id: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionViewState {
    token: String,
    label: String,
    state: &'static str,
    message: Option<String>,
}

async fn emit_clip_artifact_updates(
    app: &tauri::AppHandle,
    repo: &HistoryRepository,
    clip_id: &str,
) {
    let Ok(detail) = repo.detail(clip_id).await else {
        return;
    };
    for representation in detail.representations.iter().filter(|representation| {
        representation
            .canonical_mime_type
            .as_deref()
            .is_some_and(|mime| mime.starts_with("image/"))
    }) {
        let _ = app.emit(
            "clip-artifacts-updated",
            ArtifactUpdate {
                clip_id: clip_id.to_string(),
                source_id: representation.id.clone(),
            },
        );
    }
}

const LOCAL_AUTH_CALLBACK_EVENT: &str = "auth-callback-url";
const LOCAL_AUTH_CALLBACK_PATH: &str = "/auth/desktop/callback";

#[tauri::command]
async fn auth_storage_get(
    state: State<'_, AuthStorage>,
    key: String,
) -> Result<Option<String>, String> {
    state.get(key).await
}

#[tauri::command]
async fn auth_storage_set(
    state: State<'_, AuthStorage>,
    key: String,
    value: String,
) -> Result<(), String> {
    state.set(key, value).await
}

#[tauri::command]
async fn auth_storage_remove(state: State<'_, AuthStorage>, key: String) -> Result<(), String> {
    state.remove(key).await
}

#[tauri::command]
async fn auth_storage_reset(state: State<'_, AuthStorage>) -> Result<(), String> {
    state.reset().await
}

async fn detect_with_extensions(
    history: &HistoryRepository,
    extensions: &ExtensionService,
    clip_id: &str,
    force: bool,
) -> anyhow::Result<()> {
    contributions::detect_clip(history, clip_id).await?;
    if force {
        extensions.redetect_clip(history, clip_id).await?;
    } else {
        extensions.detect_clip(history, clip_id).await?;
    }
    extensions
        .refresh_compact_presentations(history, clip_id)
        .await?;
    Ok(())
}

fn wake_embedding_worker(app: tauri::AppHandle, history: HistoryRepository) {
    crate::app::workers::wake_text_index(&app, history);
}

async fn refresh_search_for_clip(
    app: &tauri::AppHandle,
    history: &HistoryRepository,
    clip_id: &str,
) -> anyhow::Result<()> {
    search::upsert_projection(history, clip_id).await?;
    embeddings::enqueue_clip(history, clip_id).await?;
    wake_embedding_worker(app.clone(), history.clone());
    Ok(())
}

fn refresh_ocr_dependents(app: tauri::AppHandle, history: HistoryRepository) {
    tauri::async_runtime::spawn(async move {
        let Ok(clip_ids) = artifacts::ocr_clip_ids(&history).await else {
            return;
        };
        for clip_id in clip_ids {
            emit_clip_artifact_updates(&app, &history, &clip_id).await;
        }
        // OCR writes and invalidation commit their own durable index intents.
        // A settings notification (including an unchanged sync) is not new data.
        wake_embedding_worker(app, history);
    });
}

fn source_is_excluded(snapshot: &history::CapturedSnapshot, excluded_apps: &[String]) -> bool {
    let candidates = [
        snapshot.source_app_id.as_deref(),
        snapshot.source_app_name.as_deref(),
    ];
    candidates.iter().flatten().any(|candidate| {
        excluded_apps
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(candidate.trim()))
    })
}

fn apply_capture_filters(
    snapshot: &mut history::CapturedSnapshot,
    filters: &history::CaptureFilters,
) {
    snapshot.representations.retain(|representation| {
        let native = representation.native_type.as_deref().unwrap_or_default();
        if let Some(capability) =
            crate::clipboard::capabilities::resolve(&representation.platform, None, native)
        {
            return match capability.settings_gate.as_deref() {
                Some("images") => filters.images,
                Some("files") => filters.files,
                Some("rich_text") => filters.rich_text,
                Some("office_and_documents") => filters.office_and_documents,
                _ => true,
            };
        }
        let mime = representation
            .canonical_mime_type
            .as_deref()
            .unwrap_or_default();
        (!matches!(&representation.payload, history::CapturedPayload::Files(_)) || filters.files)
            && (!mime.starts_with("image/") || filters.images)
            && (!matches!(mime, "text/html" | "text/rtf" | "application/rtf") || filters.rich_text)
            && (mime != "application/pdf" || filters.office_and_documents)
    });
    for observation in &mut snapshot.format_observations {
        let Some(capability_id) = observation.capability_id.as_deref() else {
            continue;
        };
        let Some(capability) = crate::clipboard::capabilities::matrix().by_id(capability_id) else {
            continue;
        };
        let enabled = match capability.settings_gate.as_deref() {
            Some("images") => filters.images,
            Some("files") => filters.files,
            Some("rich_text") => filters.rich_text,
            Some("office_and_documents") => filters.office_and_documents,
            _ => true,
        };
        if !enabled && observation.decision == "captured" {
            observation.decision = "disabled".into();
            observation.reason = "disabled_by_capture_setting".into();
        }
    }
}

fn apply_representation_size_limit(snapshot: &mut history::CapturedSnapshot, limit: Option<u64>) {
    let Some(limit) = limit else { return };
    let mut removed = std::collections::BTreeSet::new();
    snapshot.representations.retain(|representation| {
        let size = match &representation.payload {
            history::CapturedPayload::Text(value) => value.len() as u64,
            history::CapturedPayload::Binary(value) => value.len() as u64,
            history::CapturedPayload::Files(values) => {
                values.iter().map(|value| value.len() as u64).sum()
            }
        };
        if size > limit {
            removed.insert(
                representation
                    .native_type
                    .clone()
                    .unwrap_or_else(|| representation.format_key.clone()),
            );
            false
        } else {
            true
        }
    });
    for observation in &mut snapshot.format_observations {
        if removed.contains(&observation.native_identifier) && observation.decision == "captured" {
            observation.decision = "too_large".into();
            observation.reason = "representation_size_limit".into();
        }
    }
}

#[tauri::command]
fn get_startup_status(state: State<'_, StartupState>) -> StartupStatus {
    foundation::startup_status(*state.schema_state.lock().unwrap_or_else(|e| e.into_inner()))
}

#[tauri::command]
fn factory_reset(
    confirmation: String,
    state: State<'_, StartupState>,
) -> Result<FactoryResetResult, String> {
    foundation::factory_reset(
        state
            .roots
            .as_ref()
            .ok_or("Storage location is unavailable")?,
        &confirmation,
        |roots| {
            #[cfg(not(target_os = "windows"))]
            return crate::recall::credentials::reset_owned(&roots.data.join("ai-credentials"));
            #[cfg(target_os = "windows")]
            {
                let _ = roots;
                Ok(())
            }
        },
    )
    .map_err(|error| error.to_string())
}

#[tauri::command]
async fn restart_app(app: tauri::AppHandle) {
    crate::app::window_size::flush(&app).await;
    app.request_restart();
}

#[tauri::command]
fn show_main_window_command(app: tauri::AppHandle) -> Result<(), String> {
    host::show_main_window(&app)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrayLabels {
    open: String,
    settings: String,
    quit: String,
}

#[tauri::command]
fn set_tray_labels(labels: TrayLabels, state: State<'_, HostState>) -> Result<(), String> {
    state
        .tray_open_item
        .set_text(labels.open)
        .map_err(|error| error.to_string())?;
    state
        .tray_settings_item
        .set_text(labels.settings)
        .map_err(|error| error.to_string())?;
    state
        .tray_quit_item
        .set_text(labels.quit)
        .map_err(|error| error.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseInfo {
    updater_configured: bool,
    version: String,
    commit: Option<&'static str>,
    modified: Option<bool>,
    os: &'static str,
    architecture: &'static str,
    build_type: &'static str,
}

#[tauri::command]
fn get_release_info(app: tauri::AppHandle, state: State<'_, HostState>) -> ReleaseInfo {
    ReleaseInfo {
        updater_configured: state.updater_configured,
        version: app.package_info().version.to_string(),
        commit: option_env!("CLIPSX_BUILD_COMMIT").filter(|value| !value.is_empty()),
        modified: match option_env!("CLIPSX_BUILD_MODIFIED") {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        },
        os: std::env::consts::OS,
        architecture: std::env::consts::ARCH,
        build_type: if cfg!(debug_assertions) {
            "development"
        } else {
            "release"
        },
    }
}

fn parse_local_auth_callback_request_line(
    request_line: &str,
    port: u16,
) -> Result<Option<String>, String> {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" || target.is_empty() {
        return Ok(None);
    }
    let url = url::Url::parse(&format!("http://127.0.0.1:{port}{target}"))
        .map_err(|error| format!("Unable to parse local auth callback URL: {error}"))?;
    if url.path() != LOCAL_AUTH_CALLBACK_PATH {
        return Ok(None);
    }
    Ok(Some(url.to_string()))
}

fn local_auth_callback_response(status_line: &str, body: &str) -> String {
    format!(
        "{status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn serve_local_auth_callback(listener: TcpListener, port: u16, app: tauri::AppHandle) {
    let Ok(accept_result) = tokio::time::timeout(Duration::from_secs(300), listener.accept()).await
    else {
        crate::diagnostic!("[AUTH] Local auth callback listener timed out.");
        return;
    };
    let Ok((mut stream, _)) = accept_result else {
        crate::diagnostic!("[AUTH] Local auth callback listener failed to accept a connection.");
        return;
    };
    let mut buffer = [0_u8; 8 * 1024];
    let Ok(bytes_read) = stream.read(&mut buffer).await else {
        crate::diagnostic!("[AUTH] Local auth callback listener failed to read the request.");
        return;
    };
    if bytes_read == 0 {
        return;
    }
    let request = String::from_utf8_lossy(&buffer[..bytes_read]);
    let request_line = request.lines().next().unwrap_or_default();
    let response = match parse_local_auth_callback_request_line(request_line, port) {
        Ok(Some(callback_url)) => {
            if app.emit(LOCAL_AUTH_CALLBACK_EVENT, callback_url).is_err() {
                local_auth_callback_response(
                    "HTTP/1.1 500 Internal Server Error",
                    "<!doctype html><title>ClipsX Sign-in</title><p>ClipsX could not finish sign-in. Return to the app and try again.</p>",
                )
            } else {
                let _ = host::show_main_window(&app);
                local_auth_callback_response(
                    "HTTP/1.1 200 OK",
                    "<!doctype html><title>ClipsX Sign-in</title><p>ClipsX received the sign-in callback. You can return to the app.</p><script>window.close()</script>",
                )
            }
        }
        Ok(None) => local_auth_callback_response(
            "HTTP/1.1 404 Not Found",
            "<!doctype html><title>Not Found</title><p>This callback URL is not used by ClipsX.</p>",
        ),
        Err(_) => {
            crate::diagnostic!("[AUTH] Failed to parse local auth callback request");
            local_auth_callback_response(
                "HTTP/1.1 400 Bad Request",
                "<!doctype html><title>Bad Request</title><p>ClipsX could not read the sign-in callback.</p>",
            )
        }
    };
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[tauri::command]
async fn start_local_auth_callback_listener(app: tauri::AppHandle) -> Result<String, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|error| format!("Unable to start a local auth callback listener: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("Unable to read the local auth callback address: {error}"))?
        .port();
    tauri::async_runtime::spawn(serve_local_auth_callback(listener, port, app));
    Ok(format!("http://127.0.0.1:{port}{LOCAL_AUTH_CALLBACK_PATH}"))
}

#[tauri::command]
#[allow(deprecated)]
fn open_external_url(url: String, app: tauri::AppHandle) -> Result<(), String> {
    let parsed = url::Url::parse(url.trim()).map_err(|_| "invalid URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only HTTP and HTTPS URLs are supported".into());
    }
    app.shell()
        .open(parsed.as_str(), None)
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(deprecated)]
fn compose_email(address: String, app: tauri::AppHandle) -> Result<(), String> {
    let address = address.trim();
    if address.contains(['\r', '\n']) || !address.contains('@') || address.contains(' ') {
        return Err("invalid email address".into());
    }
    app.shell()
        .open(format!("mailto:{address}"), None)
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(deprecated)]
fn start_phone_action(number: String, message: bool, app: tauri::AppHandle) -> Result<(), String> {
    let number = number.trim();
    if number.is_empty()
        || !number.chars().all(|character| {
            character.is_ascii_digit() || matches!(character, '+' | '-' | '(' | ')' | ' ' | '.')
        })
    {
        return Err("invalid phone number".into());
    }
    let scheme = if message { "sms" } else { "tel" };
    app.shell()
        .open(format!("{scheme}:{number}"), None)
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(deprecated)]
async fn open_clip_file(
    clip_id: String,
    path: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let detail = state
        .history
        .detail(&clip_id)
        .await
        .map_err(|error| error.to_string())?;
    let allowed = detail.representations.iter().any(|representation| {
        representation
            .file_references
            .iter()
            .any(|reference| reference == &path)
    });
    if !allowed {
        return Err("file is not part of this clip".into());
    }
    app.shell()
        .open(path, None)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_clip_file_preview(
    clip_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let detail = state
        .history
        .detail(&clip_id)
        .await
        .map_err(|error| error.to_string())?;
    let allowed = detail.representations.iter().any(|representation| {
        representation
            .file_references
            .iter()
            .any(|reference| reference == &path)
    });
    if !allowed {
        return Err("file is not part of this clip".into());
    }
    let metadata = std::fs::metadata(&path).map_err(|_| "preview file is unavailable")?;
    if !metadata.is_file() || metadata.len() > 4 * 1024 * 1024 {
        return Err("preview file exceeds its 4 MiB limit".into());
    }
    let bytes = std::fs::read(&path).map_err(|_| "preview file is unavailable")?;
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        return Err("file is not a supported raster preview".into());
    };
    Ok(format!("data:{mime};base64,{}", BASE64.encode(bytes)))
}

#[tauri::command]
#[allow(deprecated)]
async fn open_detected_path(
    clip_id: String,
    path: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let allowed = contributions::facets(&state.history, &clip_id)
        .await
        .map_err(|error| error.to_string())?
        .iter()
        .any(|facet| {
            facet.id == "core.file.path"
                && facet
                    .payload
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    == Some(path.as_str())
        });
    if !allowed {
        return Err("path is not a validated facet of this clip".into());
    }
    app.shell()
        .open(path, None)
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(deprecated)]
async fn open_clip_image_externally(
    clip_id: String,
    source: crate::contracts::ImageSource,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let path = crate::image_editor::prepare(
        &state.history,
        &state.roots.data.join("editor_previews"),
        &clip_id,
        &source,
    )
    .await
    .map_err(|_| "image_export_failed".to_string())?;
    app.shell()
        .open(path.to_string_lossy(), None)
        .map_err(|_| "image_launch_failed".to_string())
}

#[tauri::command]
#[allow(deprecated)]
async fn open_clip_text_in_editor(
    clip_id: String,
    extension: String,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let extension = extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if extension.is_empty()
        || extension.len() > 12
        || !extension
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return Err("invalid editor file extension".into());
    }
    let detail = state
        .history
        .detail(&clip_id)
        .await
        .map_err(|error| error.to_string())?;
    let text = detail
        .representations
        .iter()
        .find(|representation| representation.canonical_mime_type.as_deref() == Some("text/plain"))
        .and_then(|representation| representation.text_value.as_deref())
        .or_else(|| {
            detail
                .representations
                .iter()
                .find_map(|representation| representation.text_value.as_deref())
        })
        .ok_or_else(|| "clip has no text representation".to_string())?;
    let directory = state.roots.data.join("editor_previews");
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let path = directory.join(format!("{clip_id}.{extension}"));
    std::fs::write(&path, text.as_bytes()).map_err(|error| error.to_string())?;
    app.shell()
        .open(path.to_string_lossy(), None)
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_extensions(
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::ExtensionSummary>, String> {
    state
        .extensions
        .list(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_extension_registry(
    state: State<'_, AppState>,
) -> Result<crate::extensions::RegistryIndex, String> {
    state
        .extensions
        .registry()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_extension_catalog(
    state: State<'_, AppState>,
) -> Result<crate::extensions::ExtensionCatalog, String> {
    state
        .extensions
        .catalog(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_extension_package_detail(
    package_id: String,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ExtensionPackageDetail, String> {
    state
        .extensions
        .package_detail(&state.history, &package_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn check_extension_updates(
    force: bool,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<crate::extensions::ExtensionCatalog, String> {
    let catalog = state
        .extensions
        .check_for_updates(&state.history, force)
        .await
        .map_err(|error| error.to_string())?;
    let _ = app.emit("extension-catalog-updated", ());
    let missing_icons: Vec<_> = catalog
        .packages
        .iter()
        .filter_map(|entry| entry.package.icon_assets.as_ref())
        .flat_map(|icons| [&icons.light, &icons.dark])
        .filter(|icon| icon.data_url.is_none())
        .cloned()
        .collect();
    if !missing_icons.is_empty() {
        let extensions = state.extensions.clone();
        tauri::async_runtime::spawn(async move {
            if extensions.refresh_catalog_icons(missing_icons).await {
                let _ = app.emit("extension-catalog-updated", ());
            }
        });
    }
    Ok(catalog)
}

#[tauri::command]
async fn get_extension_auto_updates_enabled(state: State<'_, AppState>) -> Result<bool, String> {
    state
        .extensions
        .auto_update_enabled(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_extension_auto_updates_enabled(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .extensions
        .set_auto_update_enabled(&state.history, enabled)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_extension_update_preference(
    package_id: String,
    mode: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .extensions
        .set_update_preference(&state.history, &package_id, &mode)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn refresh_extension_registry(
    state: State<'_, AppState>,
) -> Result<crate::extensions::RegistryIndex, String> {
    state
        .extensions
        .refresh_registry()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn install_registry_extension(
    package_id: String,
    version: String,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<crate::extensions::ExtensionSummary, String> {
    close_extension_webviews(&app);
    let installed = state
        .extensions
        .install_registry(&state.history, &package_id, &version)
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .redetect_history(&state.history)
        .await
        .map_err(|error| error.to_string())?;
    emit_clip_facets_updated(&app, None);
    let _ = app.emit("extension-catalog-updated", ());
    Ok(installed)
}

#[tauri::command]
async fn install_local_extension(
    path: String,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<crate::extensions::ExtensionSummary, String> {
    close_extension_webviews(&app);
    let installed = state
        .extensions
        .install_local(&state.history, std::path::Path::new(&path))
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .redetect_history(&state.history)
        .await
        .map_err(|error| error.to_string())?;
    emit_clip_facets_updated(&app, None);
    let _ = app.emit("extension-catalog-updated", ());
    Ok(installed)
}

#[tauri::command]
async fn inspect_local_extension(
    path: String,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ExtensionSummary, String> {
    state
        .extensions
        .inspect_local(&state.history, std::path::Path::new(&path))
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_extension_enabled(
    package_id: String,
    enabled: bool,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    state
        .extensions
        .set_enabled(&state.history, &package_id, enabled)
        .await
        .map_err(|error| error.to_string())?;
    if enabled {
        state
            .extensions
            .redetect_history(&state.history)
            .await
            .map_err(|error| error.to_string())?;
    } else {
        state
            .extensions
            .refresh_compact_history(&state.history)
            .await
            .map_err(|error| error.to_string())?;
    }
    if !enabled {
        close_extension_webviews(&app);
    }
    emit_clip_facets_updated(&app, None);
    let _ = app.emit("extension-catalog-updated", ());
    Ok(())
}

#[tauri::command]
async fn recover_extension(
    package_id: String,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    state
        .extensions
        .recover(&state.history, &package_id)
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .redetect_history(&state.history)
        .await
        .map_err(|error| error.to_string())?;
    emit_clip_facets_updated(&app, None);
    let _ = app.emit("extension-runtime-state-updated", ());
    let _ = app.emit("extension-catalog-updated", ());
    Ok(())
}

#[tauri::command]
async fn uninstall_extension(
    package_id: String,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    close_extension_webviews(&app);
    state
        .extensions
        .uninstall(&state.history, &package_id)
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .refresh_compact_history(&state.history)
        .await
        .map_err(|error| error.to_string())?;
    emit_clip_facets_updated(&app, None);
    let _ = app.emit("extension-catalog-updated", ());
    Ok(())
}

fn close_extension_webviews(app: &tauri::AppHandle) {
    for (label, webview) in app.webviews() {
        if label.starts_with("extension-") {
            let _ = webview.close();
        }
    }
}

#[tauri::command]
async fn get_extension_developer_mode(state: State<'_, AppState>) -> Result<bool, String> {
    state
        .extensions
        .developer_mode(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_extension_developer_mode(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .extensions
        .set_developer_mode(&state.history, enabled)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_clips(
    request: ListRequest,
    state: State<'_, AppState>,
) -> Result<history::ClipPage, String> {
    let mut page = state
        .history
        .list(request)
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .apply_history_extension_icons(&state.history, &mut page.items)
        .await;
    Ok(page)
}
#[tauri::command]
async fn list_pinned_shortcuts(
    state: State<'_, AppState>,
) -> Result<Vec<history::ClipSummary>, String> {
    let mut items = state
        .history
        .pinned_shortcuts()
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .apply_history_extension_icons(&state.history, &mut items)
        .await;
    Ok(items)
}
#[tauri::command]
async fn get_clip_detail(
    clip_id: String,
    state: State<'_, AppState>,
) -> Result<history::ClipDetail, String> {
    let mut detail = state
        .history
        .detail(&clip_id)
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .apply_history_extension_icons(&state.history, std::iter::once(&mut detail.clip))
        .await;
    Ok(detail)
}
#[tauri::command]
async fn capture_clipboard(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let app_settings = state
        .history
        .app_settings()
        .await
        .map_err(|e| e.to_string())?;
    let mut adapter = SystemClipboardAdapter::new();
    let mut snapshot = capture_coherent(&mut adapter).map_err(|e| e.to_string())?;
    if source_is_excluded(&snapshot, &app_settings.excluded_apps) {
        return Err("Clipboard source is excluded by capture settings".into());
    }
    apply_capture_filters(&mut snapshot, &app_settings.capture_filters);
    apply_representation_size_limit(&mut snapshot, app_settings.capture.max_representation_bytes);
    if snapshot.representations.is_empty() {
        return Err(
            "Every representation in this clipboard snapshot is disabled by capture filters".into(),
        );
    }
    match state.history.capture(snapshot, &app_settings.capture).await {
        Ok((id, duplicate)) => {
            crate::app::workers::wake_managed_files(&app, state.history.clone());
            let history = state.history.clone();
            let extensions = state.extensions.clone();
            let event_app = app.clone();
            let detect_id = id.clone();
            tauri::async_runtime::spawn(async move {
                match detect_with_extensions(&history, &extensions, &detect_id, false).await {
                    Ok(_) => {
                        emit_clip_facets_updated(&event_app, Some(&detect_id));
                    }
                    Err(error) => {
                        let _ = event_app.emit("detection-job-failed", error.to_string());
                    }
                }
            });
            let history_for_artifacts = state.history.clone();
            let artifact_id = id.clone();
            let artifact_app = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = artifacts::produce_for_clip(&history_for_artifacts, &artifact_id).await;
                emit_clip_artifact_updates(&artifact_app, &history_for_artifacts, &artifact_id)
                    .await;
                let _ = search::upsert_projection(&history_for_artifacts, &artifact_id).await;
                let _ = embeddings::enqueue_clip(&history_for_artifacts, &artifact_id).await;
                crate::app::workers::wake_ocr(&artifact_app, history_for_artifacts.clone());
                wake_embedding_worker(artifact_app, history_for_artifacts);
            });
            let _ = app.emit(
                if duplicate {
                    "clip-updated"
                } else {
                    "clip-captured"
                },
                &id,
            );
            Ok(id)
        }
        Err(error) => {
            let _ = app.emit("capture-rejected", error.to_string());
            Err(error.to_string())
        }
    }
}
#[tauri::command]
async fn list_transformer_contributions(
    clip_id: String,
    source_id: String,
    presentation_kind: String,
    state: State<'_, AppState>,
) -> Result<Vec<transformers::TransformerDescriptor>, String> {
    let _ = presentation_kind;
    state
        .extensions
        .transformer_descriptors_for(&state.history, &clip_id, &source_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn enqueue_extension_transform(
    request: crate::extensions::EnqueueExtensionJob,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ExtensionJobResult, crate::failure::OperationFailure> {
    let result = state
        .extensions
        .enqueue_durable_transform(&state.history, request, false)
        .await
        .map_err(|error| crate::failure::OperationFailure::from_error(&error))?;
    let clip_id: Option<String> =
        sqlx::query_scalar("SELECT source_clip_id FROM extension_jobs WHERE id=?")
            .bind(&result.job_id)
            .fetch_optional(&state.history.pool)
            .await
            .map_err(|_| crate::failure::FailureCode::UnknownFailure.failure())?;
    if let Some(clip_id) = clip_id {
        let _ = app.emit("extension-job-updated", serde_json::json!({"jobId":result.job_id,"clipId":clip_id,"status":"pending","reasonCode":null}));
    }
    crate::app::workers::wake_extensions(&app, state.history.clone(), state.extensions.clone());
    Ok(result)
}

#[tauri::command]
async fn list_clip_extension_results(
    clip_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::ExtensionJobSummary>, String> {
    state
        .extensions
        .list_durable_results(&state.history, &clip_id)
        .await
        .map_err(|error| error.to_string())
}

async fn enqueue_existing_extension_job(
    job_id: String,
    request_id: String,
    invocation_token: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ExtensionJobResult, crate::failure::OperationFailure> {
    let row = sqlx::query("SELECT source_clip_id,source_representation_id,contribution_id,parameters_json,display_label,default_view FROM extension_jobs WHERE id=?")
        .bind(&job_id).fetch_optional(&state.history.pool).await.map_err(|_| crate::failure::FailureCode::UnknownFailure.failure())?
        .ok_or_else(|| crate::failure::FailureCode::StaleContext.failure())?;
    let request = crate::extensions::EnqueueExtensionJob {
        clip_id: row.get(0),
        source_id: row.get(1),
        transformer_id: row.get(2),
        parameters: serde_json::from_str(&row.get::<String, _>(3))
            .map_err(|_| crate::failure::FailureCode::UnknownFailure.failure())?,
        request_id: Some(request_id),
        regenerate: true,
        invocation_token: Some(invocation_token),
        capture_application: None,
        automation_rule_id: None,
        settings_snapshot_json: String::new(),
        settings_snapshot_revision: None,
        inventory_json: String::new(),
        setup_id: None,
        display_label: Some(row.get(4)),
        default_view: Some(row.get(5)),
        result_controls: Vec::new(),
    };
    enqueue_extension_transform(request, app, state).await
}

#[tauri::command]
async fn retry_extension_job(
    job_id: String,
    request_id: String,
    invocation_token: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ExtensionJobResult, crate::failure::OperationFailure> {
    enqueue_existing_extension_job(job_id, request_id, invocation_token, app, state).await
}

#[tauri::command]
async fn regenerate_extension_result(
    job_id: String,
    request_id: String,
    invocation_token: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ExtensionJobResult, crate::failure::OperationFailure> {
    enqueue_existing_extension_job(job_id, request_id, invocation_token, app, state).await
}

#[tauri::command]
async fn cancel_extension_job(job_id: String, state: State<'_, AppState>) -> Result<(), String> {
    state
        .extensions
        .cancel_durable_job(&state.history, &job_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn delete_extension_result(job_id: String, state: State<'_, AppState>) -> Result<(), String> {
    state
        .extensions
        .delete_durable_result(&state.history, &job_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn promote_extension_result(
    job_id: String,
    request_id: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    state
        .extensions
        .promote_durable_result(&state.history, &job_id, &request_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_source_applications(
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::SourceApplication>, String> {
    let rows = sqlx::query("SELECT source_app_platform,source_app_id,max(source_app_name) FROM clip_items WHERE lifecycle_state='ready' AND source_app_platform IS NOT NULL AND source_app_id IS NOT NULL AND source_app_name IS NOT NULL GROUP BY source_app_platform,source_app_id ORDER BY lower(max(source_app_name)),source_app_id LIMIT 256")
        .fetch_all(&state.history.pool).await.map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| crate::extensions::SourceApplication {
            platform: row.get(0),
            id: row.get(1),
            display_name: row.get(2),
        })
        .collect())
}

#[tauri::command]
async fn render_extension_result_output(
    job_id: String,
    ordinal: i64,
    raw: bool,
    state: State<'_, AppState>,
) -> Result<crate::contracts::RenderModel, String> {
    crate::extensions::jobs::render_output(&state.history, &job_id, ordinal, raw)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn render_extension_result_source(
    job_id: String,
    state: State<'_, AppState>,
) -> Result<crate::contracts::RenderModel, String> {
    crate::extensions::jobs::render_source(&state.history, &job_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_extension_transform_setups(
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::SavedTransformSetup>, String> {
    state
        .extensions
        .list_transform_setups(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn save_extension_transform_setup(
    id: Option<String>,
    expected_revision: Option<i64>,
    transformer_id: String,
    label: String,
    parameters: serde_json::Value,
    default_view: String,
    state: State<'_, AppState>,
) -> Result<crate::extensions::SavedTransformSetup, String> {
    state
        .extensions
        .save_transform_setup(
            &state.history,
            id.as_deref(),
            expected_revision,
            &transformer_id,
            &label,
            parameters,
            &default_view,
        )
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn delete_extension_transform_setup(
    id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .extensions
        .delete_transform_setup(&state.history, &id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_extension_automation(
    package_id: String,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let (revision, rules) = state
        .extensions
        .automation_rules(&state.history, &package_id)
        .await
        .map_err(|error| error.to_string())?;
    let attempts = crate::extensions::automation::attempts(
        &state.history,
        crate::extensions::automation::AttemptScope::Package(&package_id),
    )
    .await
    .map_err(|_| "automation_status_unavailable".to_string())?;
    Ok(serde_json::json!({"revision":revision,"rules":rules,"attempts":attempts}))
}

#[tauri::command]
async fn list_clip_automation_attempts(
    clip_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::automation::Attempt>, String> {
    crate::extensions::automation::attempts(
        &state.history,
        crate::extensions::automation::AttemptScope::Clip(&clip_id),
    )
    .await
    .map_err(|_| "automation_status_unavailable".into())
}

#[tauri::command]
async fn set_extension_automation(
    package_id: String,
    expected_revision: i64,
    rules: Vec<crate::extensions::ApplicationRule>,
    state: State<'_, AppState>,
) -> Result<i64, String> {
    state
        .extensions
        .set_automation_rules(&state.history, &package_id, expected_revision, rules)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn test_extension_automation(
    package_id: String,
    activation_id: String,
    rules: Vec<crate::extensions::ApplicationRule>,
    application: Option<crate::extensions::SourceApplication>,
    text: String,
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::automation::RuleEvaluation>, String> {
    state
        .extensions
        .test_automation_rules(
            &state.history,
            &package_id,
            &activation_id,
            rules,
            application,
            text,
        )
        .await
        .map_err(|_| "automation_test_failed".into())
}
#[tauri::command]
async fn retry_extension_automation(
    package_id: String,
    event_id: String,
    activation_id: String,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let clip_id = state
        .extensions
        .retry_automation(&state.history, &package_id, &event_id, &activation_id)
        .await
        .map_err(|_| "automation_retry_failed".to_string())?;
    if let Some(clip_id) = clip_id {
        let _ = app.emit("clip-automation-updated", &clip_id);
    }
    crate::app::workers::wake_extensions(&app, state.history.clone(), state.extensions.clone());
    Ok(())
}

#[tauri::command]
async fn list_context_actions(
    clip_id: String,
    source_id: String,
    facet_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::ContextActionDescriptor>, String> {
    state
        .extensions
        .context_actions(&state.history, &clip_id, &source_id, facet_id.as_deref())
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn list_extension_actions(
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::ContextActionDescriptor>, String> {
    state
        .extensions
        .action_catalog(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn run_context_action(
    app: tauri::AppHandle,
    clip_id: String,
    source_id: String,
    facet_id: Option<String>,
    action_id: String,
    parameters: serde_json::Value,
    invocation_token: Option<String>,
    state: State<'_, AppState>,
) -> Result<ContextActionRunResponse, crate::failure::OperationFailure> {
    match state
        .extensions
        .run_action(
            &state.history,
            &action_id,
            &clip_id,
            &source_id,
            facet_id.as_deref(),
            parameters.clone(),
            invocation_token.as_deref(),
        )
        .await
        .map_err(|error| crate::failure::OperationFailure::from_error(&error))?
    {
        crate::extensions::ActionOutcome::OpenHttpsUrl(url) => {
            open_external_url(url.clone(), app)
                .map_err(|_| crate::failure::FailureCode::UnknownFailure.failure())?;
            Ok(ContextActionRunResponse::OpenHttpsUrl { url })
        }
        crate::extensions::ActionOutcome::Notification { level, message } => {
            let _ = app.emit(
                "extension-action-notification",
                serde_json::json!({ "level": level, "message": message }),
            );
            Ok(ContextActionRunResponse::Notification { level, message })
        }
        crate::extensions::ActionOutcome::OpenDialog => Ok(ContextActionRunResponse::OpenDialog),
        crate::extensions::ActionOutcome::ComposeEmail(address) => {
            compose_email(address, app)
                .map_err(|_| crate::failure::FailureCode::UnknownFailure.failure())?;
            Ok(ContextActionRunResponse::NativeAction)
        }
        crate::extensions::ActionOutcome::DialPhone(number) => {
            start_phone_action(number, false, app)
                .map_err(|_| crate::failure::FailureCode::UnknownFailure.failure())?;
            Ok(ContextActionRunResponse::NativeAction)
        }
    }
}

#[tauri::command]
async fn grant_extension_action_permissions(
    action_id: String,
    state: State<'_, AppState>,
) -> Result<(), crate::failure::OperationFailure> {
    state
        .extensions
        .grant_action_permissions(&state.history, &action_id)
        .await
        .map_err(|error| crate::failure::OperationFailure::from_error(&error))
}

#[tauri::command]
async fn issue_extension_action_invocation(
    action_id: String,
    clip_id: String,
    source_id: String,
    facet_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ActionInvocation, crate::failure::OperationFailure> {
    state
        .extensions
        .issue_action_invocation(
            &state.history,
            &action_id,
            &clip_id,
            &source_id,
            facet_id.as_deref(),
        )
        .await
        .map_err(|error| crate::failure::OperationFailure::from_error(&error))
}

#[tauri::command]
async fn grant_extension_transformer_permissions(
    transformer_id: String,
    state: State<'_, AppState>,
) -> Result<(), crate::failure::OperationFailure> {
    state
        .extensions
        .grant_transformer_permissions(&state.history, &transformer_id)
        .await
        .map_err(|error| crate::failure::OperationFailure::from_error(&error))
}

#[tauri::command]
async fn issue_extension_transformer_invocation(
    transformer_id: String,
    clip_id: String,
    source_id: String,
    state: State<'_, AppState>,
) -> Result<crate::extensions::ActionInvocation, crate::failure::OperationFailure> {
    state
        .extensions
        .issue_transformer_invocation(&state.history, &transformer_id, &clip_id, &source_id)
        .await
        .map_err(|error| crate::failure::OperationFailure::from_error(&error))
}

#[tauri::command]
async fn get_extension_package_settings(
    package_id: String,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    state
        .extensions
        .package_settings(&state.history, &package_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_extension_package_setting(
    package_id: String,
    setting_id: String,
    value: serde_json::Value,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .extensions
        .set_package_setting(&state.history, &package_id, &setting_id, value)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_extension_credential_status(
    package_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<crate::extensions::CredentialStatus>, String> {
    state
        .extensions
        .credential_status(&state.history, &package_id)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_extension_credential(
    package_id: String,
    credential_id: String,
    value: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .extensions
        .set_credential(
            &state.history,
            &package_id,
            &credential_id,
            value.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn open_extension_custom_view(
    app: tauri::AppHandle,
    renderer_id: String,
    clip_id: String,
    source_id: String,
    facet_id: Option<String>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    surface: String,
    theme: String,
    locale: String,
    state: State<'_, AppState>,
) -> Result<crate::extensions::CustomViewSession, String> {
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width < 100.0
        || height < 80.0
        || width > 10_000.0
        || height > 10_000.0
    {
        return Err("extension custom view bounds are invalid".into());
    }
    let surface = match surface.as_str() {
        "detail" => crate::extensions::UiSurface::Detail,
        "dialog" => crate::extensions::UiSurface::Dialog,
        _ => return Err("unsupported extension custom view surface".into()),
    };
    let session = state
        .extensions
        .begin_custom_view(
            &state.history,
            &renderer_id,
            &clip_id,
            &source_id,
            facet_id.as_deref(),
            surface,
            &theme,
            &locale,
        )
        .await
        .map_err(|error| error.to_string())?;
    let creation = (|| -> Result<(), String> {
        let url = url::Url::parse(&session.entry_url).map_err(|error| error.to_string())?;
        let allowed_token = session.token.clone();
        let bridge_token = session.token.clone();
        let bridge_label = session.label.clone();
        let bridge_app = app.clone();
        let initialization_script = state
            .extensions
            .custom_view_initialization_script(&session.token)
            .map_err(|error| error.to_string())?;
        let builder = tauri::webview::WebviewBuilder::new(
            session.label.clone(),
            tauri::WebviewUrl::External(url),
        )
        // Wry focuses child WebViews by default on Windows. A preview detail view
        // must not take history focus merely by loading; dialogs focus after ready.
        .focused(false)
        .initialization_script(initialization_script)
        .initialization_script(format!(r#"window.addEventListener('keydown', event => {{ if(event.key === 'Escape') {{ event.preventDefault(); location.assign('clipsx-extension-bridge://{}/escape'); }} }});"#, session.token))
        .incognito(true)
        .background_color(tauri::webview::Color(0, 0, 0, 0))
        .devtools(cfg!(debug_assertions))
        .on_navigation(move |url| {
            let mut escape_url = url.clone();
            if url.path().ends_with("/escape") {
                let path = url.path().strip_suffix("escape").unwrap_or_default().to_string() + "close";
                escape_url.set_path(&path);
                if is_extension_bridge_close_navigation(&escape_url, &bridge_token) {
                    if let Some(main) = bridge_app.get_webview("main") { let _ = main.set_focus(); }
                    let _ = bridge_app.emit_to("main", "extension-custom-view-escape", serde_json::json!({"token": bridge_token, "label": bridge_label}));
                    return false;
                }
            }
            if is_extension_bridge_close_navigation(url, &bridge_token) {
                if let Some(webview) = bridge_app.get_webview(&bridge_label) {
                    let _ = webview.close();
                }
                if let Some(state) = bridge_app.try_state::<AppState>() {
                    state.extensions.end_custom_view(&bridge_token);
                }
                if let Some(main) = bridge_app.get_webview("main") {
                    let _ = main.set_focus();
                }
                return false;
            }
            is_extension_asset_navigation(url, &allowed_token)
        })
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .on_download(|_, _| false);
        let parent = app
            .get_window("main")
            .ok_or_else(|| "main window is unavailable".to_string())?;
        let child = parent
            .add_child(
                builder,
                tauri::LogicalPosition::new(x, y),
                tauri::LogicalSize::new(width, height),
            )
            .map_err(|error| error.to_string())?;
        child.hide().map_err(|error| error.to_string())?;
        Ok(())
    })();
    if let Err(error) = creation {
        state
            .extensions
            .report_custom_view_creation_failure(&session.token);
        if let Some(webview) = app.get_webview(&session.label) {
            let _ = webview.close();
        }
        state.extensions.end_custom_view(&session.token);
        return Err(error);
    }
    Ok(session)
}

#[tauri::command]
async fn close_extension_custom_view(
    app: tauri::AppHandle,
    label: String,
    token: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if !label.starts_with("extension-") {
        return Err("invalid extension custom view label".into());
    }
    if let Some(webview) = app.get_webview(&label) {
        webview.close().map_err(|error| error.to_string())?;
    }
    state.extensions.end_custom_view(&token);
    if let Some(main) = app.get_webview("main") {
        let _ = main.set_focus();
    }
    Ok(())
}

#[tauri::command]
async fn sync_extension_custom_view(
    app: tauri::AppHandle,
    label: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    visible: Option<bool>,
) -> Result<(), String> {
    if !label.starts_with("extension-")
        || !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width < 100.0
        || height < 80.0
    {
        return Err("extension custom view bounds are invalid".into());
    }
    let webview = app
        .get_webview(&label)
        .ok_or_else(|| "extension custom view is unavailable".to_string())?;
    webview
        .set_position(tauri::LogicalPosition::new(x, y))
        .and_then(|_| webview.set_size(tauri::LogicalSize::new(width, height)))
        .and_then(|_| match visible {
            Some(true) => webview.show(),
            Some(false) => webview.hide(),
            None => Ok(()),
        })
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(deprecated)]
async fn extension_bridge(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    token: String,
    request: BridgeRequest,
    state: State<'_, AppState>,
    host_state: State<'_, HostState>,
) -> Result<serde_json::Value, String> {
    let outcome = state
        .extensions
        .bridge_request(&state.history, webview.label(), &token, request)
        .await
        .map_err(|error| error.to_string())?;
    match outcome {
        BridgeOutcome::ViewReady { focus } => {
            webview.show().map_err(|error| error.to_string())?;
            if focus {
                webview.set_focus().map_err(|error| error.to_string())?;
            }
            app.emit_to(
                "main",
                "extension-custom-view-state",
                ExtensionViewState {
                    token,
                    label: webview.label().to_string(),
                    state: "ready",
                    message: None,
                },
            )
            .map_err(|error| error.to_string())?;
            Ok(serde_json::json!({ "ready": true }))
        }
        BridgeOutcome::ViewFailed(message) => {
            let label = webview.label().to_string();
            webview.close().map_err(|error| error.to_string())?;
            state.extensions.end_custom_view(&token);
            if let Some(main) = app.get_webview("main") {
                let _ = main.set_focus();
            }
            app.emit_to(
                "main",
                "extension-custom-view-state",
                ExtensionViewState {
                    token,
                    label,
                    state: "failed",
                    message: Some(message),
                },
            )
            .map_err(|error| error.to_string())?;
            Ok(serde_json::json!({ "closed": true }))
        }
        BridgeOutcome::Https(response) => {
            serde_json::to_value(response).map_err(|error| error.to_string())
        }
        BridgeOutcome::OpenExternal(url) => {
            app.shell()
                .open(&url, None)
                .map_err(|error| error.to_string())?;
            Ok(serde_json::json!({ "opened": true }))
        }
        BridgeOutcome::GenerationText(text) => Ok(serde_json::json!({ "text": text })),
        BridgeOutcome::CopyText { text, clip_id } => {
            execute_clipboard_output_impl(
                app,
                output::ClipboardOutputRequest {
                    disposition: output::ClipboardOutputDisposition::Copy,
                    source: output::ClipboardOutputSource::LiteralText {
                        text,
                        html: None,
                        source_clip_id: Some(clip_id),
                    },
                },
                &state,
                &host_state,
            )
            .await?;
            Ok(serde_json::json!({ "copied": true }))
        }
    }
}

#[tauri::command]
async fn set_extension_action_shortcut(
    action_id: String,
    accelerator: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if let Some(value) = accelerator.as_deref() {
        let normalized = value.to_ascii_lowercase();
        if !normalized.contains('+')
            || !["cmd", "ctrl", "alt", "shift", "super", "meta"]
                .iter()
                .any(|modifier| normalized.split('+').any(|part| part.trim() == *modifier))
        {
            return Err("action shortcuts require at least one modifier".into());
        }
        value
            .parse::<Shortcut>()
            .map_err(|_| "action shortcut is not a valid accelerator".to_string())?;
        crate::sync::validate_shortcut_assignment(&state.history, &action_id, value)
            .await
            .map_err(|error| error.to_string())?;
    }
    state
        .extensions
        .set_action_shortcut(&state.history, &action_id, accelerator.as_deref())
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn execute_clipboard_output(
    app: tauri::AppHandle,
    request: output::ClipboardOutputRequest,
    state: State<'_, AppState>,
    host_state: State<'_, HostState>,
) -> Result<(), String> {
    execute_clipboard_output_impl(app, request, &state, &host_state).await
}

async fn execute_clipboard_output_impl(
    app: tauri::AppHandle,
    request: output::ClipboardOutputRequest,
    state: &AppState,
    host_state: &HostState,
) -> Result<(), String> {
    if let Err(error) = output::write_source(&request.source, &state.history).await {
        let message = error.to_string();
        if request.disposition == output::ClipboardOutputDisposition::Paste {
            let _ = app.emit("paste-failed", &message);
        }
        return Err(message);
    }
    if request.disposition == output::ClipboardOutputDisposition::Copy {
        return Ok(());
    }
    let focus_target = host_state.take_paste_target();
    if let Ok(window) = host::main_window(&app) {
        if let Err(error) = crate::app::window_size::hide(window).await {
            let message = error.to_string();
            let _ = app.emit("paste-failed", &message);
            return Err(message);
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let paste_result =
        match tokio::task::spawn_blocking(move || paste::simulate_paste(focus_target)).await {
            Ok(result) => result,
            Err(error) => {
                let message = error.to_string();
                let _ = app.emit("paste-failed", &message);
                return Err(message);
            }
        };
    if let Err(error) = paste_result {
        let message = error.to_string();
        let _ = app.emit("paste-failed", &message);
        return Err(message);
    }
    let _ = app.emit("paste-completed", ());
    Ok(())
}

#[tauri::command]
async fn share_clip(
    clip_id: String,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let payload = crate::share::prepare(&state.history, &state.roots, &clip_id)
        .await
        .map_err(|error| error.to_string())?;
    crate::share::show(&window, payload)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn delete_clip(
    app: tauri::AppHandle,
    clip_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .history
        .delete(&clip_id)
        .await
        .map_err(|e| e.to_string())?;
    crate::app::workers::wake_managed_files(&app, state.history.clone());
    crate::app::workers::wake_text_index(&app, state.history.clone());
    let _ = app.emit("clip-deleted", clip_id);
    Ok(())
}
#[tauri::command]
async fn clear_history(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<u64, String> {
    let ids = state
        .history
        .clear_history()
        .await
        .map_err(|e| e.to_string())?;
    crate::app::workers::wake_managed_files(&app, state.history.clone());
    crate::app::workers::wake_text_index(&app, state.history.clone());
    for id in &ids {
        let _ = app.emit("clip-deleted", id);
    }
    Ok(ids.len() as u64)
}
#[tauri::command]
async fn set_clip_pinned(
    app: tauri::AppHandle,
    clip_id: String,
    value: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .history
        .set_flag(&clip_id, "is_pinned", value)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("clip-updated", clip_id);
    Ok(())
}
#[tauri::command]
async fn move_pinned_clip(
    app: tauri::AppHandle,
    clip_id: String,
    direction: String,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let neighbor = state
        .history
        .move_pinned_clip(&clip_id, &direction)
        .await
        .map_err(|e| e.to_string())?;
    if neighbor.is_some() {
        let _ = app.emit("pinned-order-changed", ());
    }
    Ok(neighbor)
}
#[tauri::command]
async fn set_clip_favorite(
    app: tauri::AppHandle,
    clip_id: String,
    value: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .history
        .set_flag(&clip_id, "is_favorite", value)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("clip-updated", clip_id);
    Ok(())
}
#[tauri::command]
async fn update_clip_note(
    app: tauri::AppHandle,
    clip_id: String,
    note: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .history
        .note(&clip_id, note)
        .await
        .map_err(|e| e.to_string())?;
    refresh_search_for_clip(&app, &state.history, &clip_id)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("clip-updated", clip_id);
    Ok(())
}
#[tauri::command]
async fn list_tags(state: State<'_, AppState>) -> Result<Vec<history::Tag>, String> {
    state.history.tags().await.map_err(|e| e.to_string())
}
#[tauri::command]
async fn create_tag(
    name: String,
    color: Option<String>,
    state: State<'_, AppState>,
) -> Result<history::Tag, String> {
    state
        .history
        .create_tag(name, color)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn delete_tag(
    app: tauri::AppHandle,
    tag_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let clips = state
        .history
        .clips_for_tag(&tag_id)
        .await
        .map_err(|e| e.to_string())?;
    state
        .history
        .delete_tag(&tag_id)
        .await
        .map_err(|e| e.to_string())?;
    for clip_id in clips {
        refresh_search_for_clip(&app, &state.history, &clip_id)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
#[tauri::command]
async fn add_clip_tag(
    app: tauri::AppHandle,
    clip_id: String,
    tag_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .history
        .tag_clip(&clip_id, &tag_id, true)
        .await
        .map_err(|e| e.to_string())?;
    refresh_search_for_clip(&app, &state.history, &clip_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
#[tauri::command]
async fn remove_clip_tag(
    app: tauri::AppHandle,
    clip_id: String,
    tag_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .history
        .tag_clip(&clip_id, &tag_id, false)
        .await
        .map_err(|e| e.to_string())?;
    refresh_search_for_clip(&app, &state.history, &clip_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
#[tauri::command]
async fn get_capture_settings(state: State<'_, AppState>) -> Result<CaptureSettings, String> {
    state.history.settings().await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_app_settings(state: State<'_, AppState>) -> Result<history::AppSettings, String> {
    state
        .history
        .app_settings()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_history_split_ratio(state: State<'_, AppState>) -> Result<f64, String> {
    state
        .history
        .history_split_ratio()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_history_split_ratio(ratio: f64, state: State<'_, AppState>) -> Result<f64, String> {
    state
        .history
        .set_history_split_ratio(ratio)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_sync_status(state: State<'_, AppState>) -> Result<crate::sync::SyncStatus, String> {
    crate::sync::status(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_sync_device_name(
    device_id: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    crate::sync::set_device_name(&state.history, &device_id, &name)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn set_sync_enabled(
    user_id: String,
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<crate::sync::SyncStatus, String> {
    crate::sync::set_enabled(&state.history, &user_id, enabled)
        .await
        .map_err(|error| error.to_string())?;
    crate::sync::status(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn begin_configuration_sync(
    user_id: String,
    device_id: String,
    generation: i64,
    server_time_ms: i64,
    upload: bool,
    state: State<'_, AppState>,
) -> Result<crate::sync::SyncStatus, String> {
    crate::sync::begin(
        &state.history,
        &user_id,
        &device_id,
        generation,
        server_time_ms,
        upload,
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn sync_recovery(
    app: tauri::AppHandle,
    action: String,
    id: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<serde_json::Value>, String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    if action == "retry_effects" {
        state
            .extensions
            .reconcile_configuration_sync(&state.history)
            .await
            .map_err(|e| e.to_string())?;
    }
    crate::sync::recovery(&state.history, &action, id.as_deref())
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn get_command_shortcuts(
    state: State<'_, AppState>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    crate::sync::command_shortcuts(&state.history)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn get_command_catalog(
    state: State<'_, AppState>,
) -> Result<Vec<crate::sync::CommandDescriptor>, String> {
    crate::sync::command_catalog(&state.history)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn set_command_shortcut(
    app: tauri::AppHandle,
    command_id: String,
    accelerator: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    crate::sync::set_command_shortcut(&state.history, &command_id, accelerator.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn snapshot_configuration_sync(
    state: State<'_, AppState>,
) -> Result<Vec<serde_json::Value>, String> {
    crate::sync::snapshot(&state.history)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn prepare_sync_batch(state: State<'_, AppState>) -> Result<crate::sync::SyncBatch, String> {
    crate::sync::batch(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn apply_sync_response(
    app: tauri::AppHandle,
    response: crate::sync::SyncServerResponse,
    state: State<'_, AppState>,
) -> Result<crate::sync::SyncStatus, String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    let previous_ocr = artifacts::ocr_settings(&state.history)
        .await
        .map_err(|error| error.to_string())?;
    let status = crate::sync::apply(&state.history, response)
        .await
        .map_err(|error| error.to_string())?;
    artifacts::reconcile_ocr_settings(&state.history, &previous_ocr)
        .await
        .map_err(|error| error.to_string())?;
    crate::app::workers::wake_ocr(&app, state.history.clone());
    refresh_ocr_dependents(app.clone(), state.history.clone());
    let _ = app.emit("ocr-status-changed", ());
    let _ = app.emit("renderer-preferences-updated", ());
    state
        .extensions
        .reconcile_configuration_sync(&state.history)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("extensions-changed", ());
    Ok(status)
}

#[tauri::command]
async fn record_sync_error(message: String, state: State<'_, AppState>) -> Result<(), String> {
    crate::sync::record_error(&state.history, &message)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn write_diagnostic(event: String) {
    if let Some(message) = crate::app::diagnostics::frontend_message(&event) {
        crate::diagnostic!("{message}");
        crate::app::diagnostics::breadcrumb(message);
    }
}

#[tauri::command]
async fn get_diagnostics_summary(
    app: tauri::AppHandle,
) -> Result<crate::app::diagnostics::DiagnosticsSummary, String> {
    let state = app.try_state::<AppState>();
    crate::app::diagnostics::summary(state.as_ref().map(|state| &state.history))
        .await
        .map_err(|_| "Unable to read diagnostics summary".into())
}

#[tauri::command]
async fn export_diagnostic_bundle(path: String, app: tauri::AppHandle) -> Result<(), String> {
    let state = app.try_state::<AppState>();
    crate::app::diagnostics::export_bundle(
        &app,
        state.as_ref().map(|state| &state.history),
        std::path::Path::new(&path),
    )
    .await
    .map_err(|_| "Unable to export diagnostic bundle".into())
}

#[tauri::command]
fn get_crash_report(
    path: Option<String>,
) -> Result<Option<crate::app::crash_reports::CrashReport>, String> {
    match path {
        Some(path) => crate::app::crash_reports::read(std::path::Path::new(&path))
            .map(Some)
            .map_err(|e| e.to_string()),
        None => Ok(crate::app::crash_reports::discover()),
    }
}

#[tauri::command]
fn export_crash_report(
    selected: crate::app::diagnostics::ReportSelection,
    destination: String,
) -> Result<(), String> {
    crate::app::crash_reports::export(
        std::path::Path::new(&selected.path),
        &selected.sha256,
        std::path::Path::new(&destination),
    )
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn send_diagnostic_report(
    app: tauri::AppHandle,
    consent: bool,
    selected: Option<crate::app::diagnostics::ReportSelection>,
    include_logs: bool,
) -> Result<crate::app::diagnostics::ReportSubmission, String> {
    crate::app::diagnostics::submit_report(&app, consent, selected, include_logs)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn open_diagnostics_log_folder(app: tauri::AppHandle) -> Result<(), String> {
    crate::app::diagnostics::open_log_directory(&app)
        .map_err(|_| "Unable to open diagnostic log folder".into())
}

#[tauri::command]
fn set_telemetry_identity(identity: Option<crate::app::diagnostics::TelemetryIdentity>) {
    crate::app::diagnostics::set_identity(identity);
}

#[tauri::command]
fn set_error_reporting_enabled(enabled: bool) {
    crate::app::diagnostics::set_error_reporting_enabled(enabled);
}

#[tauri::command]
fn bootstrap_telemetry(
    webview: tauri::Webview,
    user_agent: String,
) -> Result<crate::app::telemetry::RuntimeSnapshot, String> {
    if webview.label() != "main" {
        return Err("Telemetry bootstrap is restricted to the main webview".into());
    }
    Ok(crate::app::telemetry::bootstrap(&user_agent))
}

#[tauri::command]
fn set_verbose_logging_enabled(enabled: bool) {
    crate::app::diagnostics::set_verbose_enabled(enabled);
}

#[tauri::command]
async fn export_portable_settings(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<String, String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    crate::sync::portable::export(&state.history)
        .await
        .map_err(|_| "Unable to export portable settings".into())
}

#[tauri::command]
async fn import_portable_settings(
    document: String,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<crate::app::settings::SettingsResult, String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    let records = crate::sync::portable::parse(&document).map_err(|e| e.to_string())?;
    state
        .extensions
        .validate_portable_import(&state.history, &records)
        .await
        .map_err(|_| "An imported setting does not match its signed package declaration")?;
    let settings = crate::sync::portable::import(&state.history, &document)
        .await
        .map_err(|e| e.to_string())?;
    let mut result = lifecycle.reconcile(&app, &state.history, settings).await;
    if artifacts::resume_ocr_settings(&state.history)
        .await
        .is_err()
    {
        lifecycle.record_failure("ocr");
        result.failed_effects.push("ocr".into());
    }
    if state
        .extensions
        .reconcile_configuration_sync(&state.history)
        .await
        .is_err()
    {
        lifecycle.record_failure("extensions");
        result.failed_effects.push("extensions".into());
    }
    crate::app::workers::wake_ocr(&app, state.history.clone());
    refresh_ocr_dependents(app.clone(), state.history.clone());
    for event in [
        "ocr-status-changed",
        "renderer-preferences-updated",
        "extensions-changed",
        "app-settings-updated",
    ] {
        let _ = app.emit(event, ());
    }
    Ok(result)
}

async fn save_desktop_settings(
    settings: history::AppSettings,
    reset: bool,
    state: &AppState,
    app: &tauri::AppHandle,
) -> Result<crate::app::settings::SettingsResult, String> {
    settings.validate().map_err(|error| error.to_string())?;
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let previous_language = state
        .history
        .app_settings()
        .await
        .ok()
        .map(|value| value.language);
    let language_changed = previous_language.as_deref() != Some(&settings.language);
    let host = app.state::<HostState>();
    let previous_shortcut = host.global_shortcut.current();
    let changed = previous_shortcut.as_deref() != Some(&settings.global_shortcut);
    if changed {
        host.global_shortcut
            .replace(app, &settings.global_shortcut)?;
    }
    if state
        .history
        .save_app_settings(&settings, reset)
        .await
        .is_err()
    {
        let rollback = if !changed {
            Ok(())
        } else if let Some(previous) = previous_shortcut {
            host.global_shortcut.replace(app, &previous)
        } else {
            host.global_shortcut.clear(app)
        };
        if rollback.is_err() {
            lifecycle.record_failure("shortcut");
            return Err(
                "Settings were not saved; shortcut recovery is required. Retry native effects."
                    .into(),
            );
        }
        return Err("Unable to save settings. Check available disk space and retry.".into());
    }
    let mut result = lifecycle.reconcile(app, &state.history, settings).await;
    if language_changed {
        if artifacts::resume_ocr_settings(&state.history)
            .await
            .is_err()
        {
            lifecycle.record_failure("ocr");
            result.failed_effects.push("ocr".into());
        }
        crate::app::workers::wake_ocr(app, state.history.clone());
        refresh_ocr_dependents(app.clone(), state.history.clone());
    }
    crate::app::workers::wake_managed_files(app, state.history.clone());
    crate::app::workers::wake_text_index(app, state.history.clone());
    Ok(result)
}

#[tauri::command]
async fn update_app_settings(
    settings: serde_json::Value,
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<crate::app::settings::SettingsResult, String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    // IPC accepts a patch, merged against the latest committed host values.
    let current = state
        .history
        .app_settings()
        .await
        .map_err(|_| "Unable to read settings")?;
    let next = crate::app::settings::merge_settings(current, settings)?;
    save_desktop_settings(next, false, &state, &app).await
}

#[tauri::command]
async fn reset_app_settings(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<crate::app::settings::SettingsResult, String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    save_desktop_settings(history::AppSettings::default(), true, &state, &app).await
}

#[tauri::command]
fn get_settings_effects(app: tauri::AppHandle) -> Vec<String> {
    app.state::<crate::app::settings::SettingsLifecycle>()
        .failures()
}

#[tauri::command]
async fn retry_settings_effects(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<crate::app::settings::SettingsResult, String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    let settings = state
        .history
        .app_settings()
        .await
        .map_err(|_| "Unable to read settings")?;
    let mut result = lifecycle.reconcile(&app, &state.history, settings).await;
    if artifacts::resume_ocr_settings(&state.history)
        .await
        .is_err()
    {
        lifecycle.record_failure("ocr");
    }
    if state
        .extensions
        .reconcile_configuration_sync(&state.history)
        .await
        .is_err()
    {
        lifecycle.record_failure("extensions");
    }
    crate::app::workers::wake_ocr(&app, state.history.clone());
    refresh_ocr_dependents(app.clone(), state.history.clone());
    let _ = app.emit("extensions-changed", ());
    result.failed_effects = lifecycle.failures();
    Ok(result)
}

#[tauri::command]
async fn update_capture_settings(
    app: tauri::AppHandle,
    settings: CaptureSettings,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
    let _guard = lifecycle.gate.lock().await;
    state
        .history
        .update_settings(&settings)
        .await
        .map_err(|e| e.to_string())?;
    crate::app::workers::wake_managed_files(&app, state.history.clone());
    crate::app::workers::wake_text_index(&app, state.history.clone());
    Ok(())
}

#[tauri::command]
async fn get_clip_views(
    clip_id: String,
    state: State<'_, AppState>,
) -> Result<contributions::ClipViewSet, String> {
    contributions::views(&state.history, &state.extensions, &clip_id)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn render_clip_view(
    clip_id: String,
    renderer_id: String,
    source_id: String,
    facet_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<contracts::RenderModel, String> {
    contributions::render(
        &state.history,
        &state.extensions,
        &clip_id,
        &renderer_id,
        &source_id,
        facet_id.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_clip_secret_status(
    clip_id: String,
    state: State<'_, AppState>,
) -> Result<crate::ai::privacy::ClipSecretStatus, String> {
    crate::ai::privacy::clip_secret_status(&state.history, &clip_id)
        .await
        .map_err(|_| "privacy_status_unavailable".into())
}
#[tauri::command]
async fn clear_clip_secret(
    app: tauri::AppHandle,
    clip_id: String,
    capture_hash: String,
    state: State<'_, AppState>,
) -> Result<crate::ai::privacy::ClipSecretStatus, String> {
    let result = crate::ai::privacy::clear_secret(&state.history, &clip_id, &capture_hash)
        .await
        .map_err(|_| "privacy_clear_failed".to_string())?;
    // Classification is already cleared; derived refresh failures are reported separately.
    if let Err(error) = search::upsert_projection(&state.history, &clip_id).await {
        crate::app::diagnostics::operational_error("privacy.clear.projection_failed", &error)
    }
    if let Err(error) = embeddings::enqueue_clip(&state.history, &clip_id).await {
        crate::app::diagnostics::operational_error("privacy.clear.index_failed", &error)
    }
    emit_clip_facets_updated(&app, Some(&clip_id));
    let _ = app.emit("clip-updated", &clip_id);
    wake_embedding_worker(app, state.history.clone());
    Ok(result)
}

#[tauri::command]
async fn retry_clip_ocr(
    app: tauri::AppHandle,
    clip_id: String,
    source_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    artifacts::retry_ocr(&state.history, &clip_id, &source_id)
        .await
        .map_err(|error| error.to_string())?;
    crate::app::workers::wake_ocr(&app, state.history.clone());
    let _ = app.emit(
        "clip-artifacts-updated",
        ArtifactUpdate { clip_id, source_id },
    );
    Ok(())
}

#[tauri::command]
async fn get_ocr_runtime_status(
    state: State<'_, AppState>,
) -> Result<artifacts::OcrRuntimeStatus, String> {
    artifacts::ocr_runtime_status(&state.history)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn update_ocr_settings(
    settings: artifacts::OcrSettings,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<artifacts::OcrRuntimeStatus, String> {
    artifacts::update_ocr_settings(&state.history, &settings)
        .await
        .map_err(|error| error.to_string())?;
    crate::app::workers::wake_ocr(&app, state.history.clone());
    refresh_ocr_dependents(app.clone(), state.history.clone());
    let _ = app.emit("ocr-status-changed", ());
    artifacts::ocr_runtime_status(&state.history)
        .await
        .map_err(|error| error.to_string())
}
#[tauri::command]
async fn list_renderer_contributions(
    state: State<'_, AppState>,
) -> Result<Vec<contributions::RendererDescriptor>, String> {
    let mut renderers = contributions::renderers();
    if let Ok(mut extensions) = state.extensions.renderer_descriptors(&state.history).await {
        renderers.append(&mut extensions);
    }
    Ok(renderers)
}

#[tauri::command]
fn list_core_utilities() -> Vec<CoreUtility> {
    let mut utilities: Vec<_> = contributions::detector_descriptors()
        .into_iter()
        .map(|item| CoreUtility {
            id: item.id,
            kind: "Detector".into(),
            label: item.display_name,
            version: item.version,
        })
        .collect();
    utilities.extend(
        contributions::renderers()
            .into_iter()
            .map(|item| CoreUtility {
                id: item.id,
                kind: "Renderer".into(),
                label: item.display_name,
                version: item.version,
            }),
    );
    utilities
}
#[tauri::command]
async fn get_renderer_preferences(
    state: State<'_, AppState>,
) -> Result<contributions::RendererPreferences, String> {
    contributions::preferences(&state.history)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn update_renderer_preferences(
    app: tauri::AppHandle,
    preferences: contributions::RendererPreferences,
    state: State<'_, AppState>,
) -> Result<(), String> {
    contributions::update_preferences(&state.history, &preferences)
        .await
        .map_err(|e| e.to_string())?;
    state
        .extensions
        .refresh_compact_history(&state.history)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("renderer-preferences-updated", ());
    Ok(())
}
#[tauri::command]
async fn redetect_clip(
    app: tauri::AppHandle,
    clip_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    detect_with_extensions(&state.history, &state.extensions, &clip_id, true)
        .await
        .map_err(|e| e.to_string())?;
    refresh_search_for_clip(&app, &state.history, &clip_id)
        .await
        .map_err(|e| e.to_string())?;
    emit_clip_facets_updated(&app, Some(&clip_id));
    Ok(())
}
#[tauri::command]
async fn redetect_history(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<u64, String> {
    let mut count = 0;
    let mut cursor = None;
    loop {
        let page = state
            .history
            .list(ListRequest {
                cursor,
                limit: Some(100),
                scope: Some("all".into()),
                tag_id: None,
            })
            .await
            .map_err(|e| e.to_string())?;
        for clip in page.items {
            detect_with_extensions(&state.history, &state.extensions, &clip.id, true)
                .await
                .map_err(|e| e.to_string())?;
            refresh_search_for_clip(&app, &state.history, &clip.id)
                .await
                .map_err(|e| e.to_string())?;
            count += 1;
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    emit_clip_facets_updated(&app, None);
    Ok(count)
}

#[tauri::command]
fn prepare_interactive_search(webview: tauri::Webview) -> Result<tauri::ResourceId, String> {
    if webview.label() != "main" {
        return Err("interactive search requires the main window".into());
    }
    Ok(webview
        .resources_table()
        .add(search::InteractiveSearch::default()))
}

#[tauri::command]
async fn search_clips(
    request: search::SearchRequest,
    state: State<'_, AppState>,
    webview: tauri::Webview,
    cancellation_id: Option<tauri::ResourceId>,
) -> Result<search::SearchPage, String> {
    search::InteractiveSearch::run(&webview, cancellation_id, |semantic_budget| async move {
        let settings = search::get_settings(&state.history.pool).await?;
        let mut page = search::search(&state.history, &request, &settings, semantic_budget).await?;
        state
            .extensions
            .apply_history_extension_icons(
                &state.history,
                page.items.iter_mut().map(|result| &mut result.clip),
            )
            .await;
        Ok(page)
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
async fn get_model_provider_connection(
    state: State<'_, AppState>,
) -> Result<crate::providers::model_catalog::ModelProviderConnectionStatus, String> {
    crate::providers::model_catalog::state(&state.history)
        .await
        .map_err(|error| error.to_string())
}
#[tauri::command]
async fn save_model_provider_connection(
    provider_id: String,
    endpoint: String,
    state: State<'_, AppState>,
) -> Result<crate::providers::model_catalog::ModelProviderConnectionStatus, String> {
    crate::providers::model_catalog::save(&state.history, provider_id, endpoint)
        .await
        .map_err(|error| error.to_string())
}
#[tauri::command]
async fn configure_text_embedding_provider(
    app: tauri::AppHandle,
    model: String,
    state: State<'_, AppState>,
) -> Result<embeddings::ProviderStatus, String> {
    let status = embeddings::configure(&state.history, model)
        .await
        .map_err(|e| e.to_string())?;
    let mut search_settings = search::get_settings(&state.history.pool)
        .await
        .map_err(|e| e.to_string())?;
    if !search_settings
        .enabled_source_ids
        .iter()
        .any(|id| id == search::SEMANTIC_TEXT_SOURCE_ID)
    {
        search_settings
            .enabled_source_ids
            .push(search::SEMANTIC_TEXT_SOURCE_ID.into());
        search::update_settings(&state.history.pool, &search_settings)
            .await
            .map_err(|e| e.to_string())?;
    }
    wake_embedding_worker(app.clone(), state.history.clone());
    let _ = app.emit("embedding-provider-status-changed", ());
    Ok(status)
}
#[tauri::command]
async fn disable_text_embedding_provider(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    embeddings::disable(&state.history)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("embedding-provider-status-changed", ());
    Ok(())
}
#[tauri::command]
async fn get_text_embedding_status(
    state: State<'_, AppState>,
) -> Result<embeddings::ProviderStatus, String> {
    embeddings::status(&state.history)
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn update_text_embedding_threshold(
    app: tauri::AppHandle,
    minimum_similarity_percent: Option<u8>,
    state: State<'_, AppState>,
) -> Result<embeddings::ProviderStatus, String> {
    let status = embeddings::update_minimum_similarity(&state.history, minimum_similarity_percent)
        .await
        .map_err(|error| error.to_string())?;
    let _ = app.emit("embedding-provider-status-changed", ());
    let _ = app.emit("meaning-search-threshold-changed", ());
    Ok(status)
}

#[tauri::command]
async fn update_text_embedding_timeout(
    timeout_seconds: u16,
    state: State<'_, AppState>,
) -> Result<(), String> {
    crate::ai::embedding::set_indexing_timeout(&state.history, timeout_seconds)
        .await
        .map_err(|error| error.to_string())
}
#[tauri::command]
async fn list_failed_text_embedding_jobs(
    state: State<'_, AppState>,
) -> Result<Vec<embeddings::FailedEmbeddingJob>, String> {
    let mut jobs = embeddings::failed_jobs(&state.history, 5)
        .await
        .map_err(|error| error.to_string())?;
    state
        .extensions
        .apply_history_extension_icons(&state.history, jobs.iter_mut().map(|job| &mut job.clip))
        .await;
    Ok(jobs)
}
#[tauri::command]
async fn configure_text_generation_provider(
    model: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::providers::generation::GenerationProviderStatus, String> {
    let status = crate::providers::generation::configure(&state.history, model)
        .await
        .map_err(|error| error.to_string())?;
    let _ = app.emit("generation-provider-status-changed", ());
    Ok(status)
}
#[tauri::command]
async fn disable_text_generation_provider(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    crate::providers::generation::disable(&state.history)
        .await
        .map_err(|error| error.to_string())?;
    let _ = app.emit("generation-provider-status-changed", ());
    Ok(())
}
#[tauri::command]
async fn get_text_generation_status(
    state: State<'_, AppState>,
) -> Result<crate::providers::generation::GenerationProviderStatus, String> {
    crate::providers::generation::status(&state.history)
        .await
        .map_err(|error| error.to_string())
}
#[tauri::command]
async fn reindex_text_embeddings(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    embeddings::reindex(&state.history)
        .await
        .map_err(|e| e.to_string())?;
    wake_embedding_worker(app, state.history.clone());
    Ok(())
}
#[tauri::command]
async fn index_missing_text_embeddings(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    embeddings::index_missing(&state.history)
        .await
        .map_err(|e| e.to_string())?;
    wake_embedding_worker(app, state.history.clone());
    Ok(())
}

#[tauri::command]
async fn retry_text_embedding_provider(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    embeddings::retry_failed(&state.history)
        .await
        .map_err(|e| e.to_string())?;
    wake_embedding_worker(app, state.history.clone());
    Ok(())
}
#[tauri::command]
async fn clear_text_embedding_space(
    app: tauri::AppHandle,
    space_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    embeddings::clear_space(&state.history, &space_id)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("embedding-space-changed", ());
    Ok(())
}

#[tauri::command]
async fn get_search_settings(state: State<'_, AppState>) -> Result<search::SearchSettings, String> {
    search::get_settings(&state.history.pool)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_search_sources(
    state: State<'_, AppState>,
) -> Result<Vec<search::SearchSourceDescriptor>, String> {
    search::list_sources(&state.history)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn update_search_settings(
    settings: search::SearchSettings,
    state: State<'_, AppState>,
) -> Result<(), String> {
    search::update_settings(&state.history.pool, &settings)
        .await
        .map_err(|e| e.to_string())
}

fn updater_configured() -> bool {
    option_env!("TAURI_UPDATER_PUBLIC_KEY")
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
        || serde_json::from_str::<serde_json::Value>(include_str!("../../tauri.conf.json"))
            .ok()
            .and_then(|config| {
                config
                    .get("plugins")?
                    .get("updater")?
                    .get("pubkey")?
                    .as_str()
                    .map(|value| !value.trim().is_empty())
            })
            .unwrap_or(false)
}

fn quit_app(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        let should_clear = tauri::async_runtime::block_on(state.history.app_settings())
            .map(|settings| settings.clear_on_exit)
            .unwrap_or(false);
        if should_clear && tauri::async_runtime::block_on(state.history.clear_history()).is_err() {
            crate::diagnostic!("[EXIT] Failed to clear clipboard history");
        }
    }
    app.exit(0);
}

fn recover_startup(
    app: &tauri::AppHandle,
    roots: Option<AppRoots>,
    code: &str,
    error: &anyhow::Error,
) {
    crate::app::diagnostics::operational_error("startup.operation.failed", error);
    crate::app::diagnostics::startup_failure(code);
    if let Some(state) = app.try_state::<StartupState>() {
        *state.schema_state.lock().unwrap_or_else(|e| e.into_inner()) =
            foundation::SchemaState::StartupFailed;
    } else {
        app.manage(StartupState {
            roots,
            schema_state: std::sync::Mutex::new(foundation::SchemaState::StartupFailed),
        });
    }
}

fn app_builder() -> tauri::Builder<tauri::Wry> {
    let builder = tauri::Builder::default()
        .manage(std::sync::Arc::new(
            crate::app::window_size::WindowSizeController::default(),
        ))
        .manage(crate::recall::transport::Transport::default())
        .manage(crate::recall::mcp::McpRuntime::default())
        .manage(crate::recall::agent::AgentRuntime::default())
        .plugin(crate::app::diagnostics::log_plugin())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            let _ = host::show_main_window(app);
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]),
        ));
    #[cfg(target_os = "windows")]
    let builder = builder
        .plugin(tauri_plugin_decorum::init())
        .plugin(crate::app::preview_gestures::plugin());
    builder
}

pub(crate) fn run() {
    let _sentry_guard = crate::app::diagnostics::initialize_sentry();
    crate::app::diagnostics::install_panic_logging();
    app_builder()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        crate::diagnostic!("[SHORTCUT] Global shortcut pressed");
                        let app = app.clone();
                        tauri::async_runtime::spawn_blocking(move || {
                            if host::toggle_main_window(&app).is_err() {
                                crate::diagnostic!("[SHORTCUT] Failed to toggle main window");
                            }
                        });
                    }
                })
                .build(),
        )
        .register_uri_scheme_protocol("clipsx-artifact", |context, request| {
            let id = request.uri().path().trim_start_matches('/');
            let Some(state) = context.app_handle().try_state::<AppState>() else {
                return tauri::http::Response::builder()
                    .status(503)
                    .header("Content-Type", "text/plain")
                    .body(b"application recovery required".to_vec())
                    .unwrap();
            };
            match tauri::async_runtime::block_on(artifacts::artifact_binary(&state.history, id)) {
                Ok((bytes, mime)) => tauri::http::Response::builder()
                    .status(200)
                    .header("Content-Type", mime)
                    .header("Cache-Control", "private, max-age=31536000, immutable")
                    .header("X-Content-Type-Options", "nosniff")
                    .body(bytes)
                    .unwrap(),
                Err(_) => tauri::http::Response::builder()
                    .status(404)
                    .header("Content-Type", "text/plain")
                    .body(b"artifact not found".to_vec())
                    .unwrap(),
            }
        })
        .register_uri_scheme_protocol("clipsx-asset", |context, request| {
            let id = request.uri().path().trim_start_matches('/');
            let Some(state) = context.app_handle().try_state::<AppState>() else {
                return tauri::http::Response::builder()
                    .status(503)
                    .header("Content-Type", "text/plain")
                    .body(b"application recovery required".to_vec())
                    .unwrap();
            };
            match tauri::async_runtime::block_on(state.history.asset(id)) {
                Ok((bytes, mime)) => tauri::http::Response::builder()
                    .status(200)
                    .header("Content-Type", mime)
                    .header("Cache-Control", "private, max-age=31536000, immutable")
                    .header("X-Content-Type-Options", "nosniff")
                    .body(bytes)
                    .unwrap(),
                Err(_) => tauri::http::Response::builder()
                    .status(404)
                    .header("Content-Type", "text/plain")
                    .body(b"asset not found".to_vec())
                    .unwrap(),
            }
        })
        .register_uri_scheme_protocol("clipsx-extension", |context, request| {
            let path = request.uri().path().trim_start_matches('/');
            let mut parts = path.splitn(2, '/');
            let token = parts.next().unwrap_or_default();
            let asset_path = parts.next().unwrap_or_default();
            let response = context
                .app_handle()
                .try_state::<AppState>()
                .and_then(|state| state.extensions.custom_view_asset(token, asset_path).ok());
            match response {
                Some((bytes, mime)) => tauri::http::Response::builder()
                    .status(200)
                    .header("Content-Type", mime)
                    .header("Cache-Control", "no-store")
                    .header("X-Content-Type-Options", "nosniff")
                    .header("Referrer-Policy", "no-referrer")
                    .header(
                        "Content-Security-Policy",
                        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'",
                    )
                    .body(bytes)
                    .unwrap(),
                None => tauri::http::Response::builder()
                    .status(404)
                    .header("Content-Type", "text/plain")
                    .header("Cache-Control", "no-store")
                    .body(b"extension asset unavailable".to_vec())
                    .unwrap(),
            }
        })
        .setup(|app| {
            let _window_startup = crate::app::window_size::StartupGuard(
                crate::app::window_size::controller(app.handle()),
            );
            use tauri::menu::{Menu, MenuItem};
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

            if let Some(window) = app.get_webview_window("main") {
                window_chrome::configure(&window)?;
            }

            let open_item = MenuItem::with_id(app, "open", "Open Clips", true, None::<&str>)?;
            let settings_item = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&open_item, &settings_item, &quit_item])?;
            let mut tray_builder = TrayIconBuilder::new()
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "open" => {
                        let _ = host::show_main_window_and_focus_search(app);
                    }
                    "settings" => {
                        if host::show_main_window(app).is_ok() {
                            let _ = app.emit("open-settings", ());
                        }
                    }
                    "quit" => quit_app(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    // TODO(maintainer/LLM): The ideal behavior is to open and focus ClipsX when it
                    // was hidden or in the background, and hide it when it was already active.
                    // Windows emits both mouse-down and mouse-up events and may move foreground
                    // focus to the tray between them. If you can preserve the pre-click activation
                    // state reliably without timing workarounds, implement and test that toggle.
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Down,
                        ..
                    } = event
                    {
                        let _ = host::show_main_window_and_focus_search(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            let _tray = tray_builder.build(app)?;
            app.manage(crate::app::settings::SettingsLifecycle::default());
            app.manage(HostState {
                updater_configured: updater_configured(),
                tray_open_item: open_item,
                tray_settings_item: settings_item,
                tray_quit_item: quit_item,
                paste_target: std::sync::Mutex::new(None),
                activation: Default::default(),
                window_behavior: std::sync::Arc::new(Default::default()),
                global_shortcut: Default::default(),
            });

            #[cfg(any(target_os = "linux", all(debug_assertions, target_os = "windows")))]
            app.deep_link().register_all()?;
            let deep_link_app = app.handle().clone();
            app.deep_link().on_open_url(move |_| {
                let _ = host::show_main_window(&deep_link_app);
            });

            crate::diagnostic!("startup.storage.begin");
            let roots = match AppRoots::from_app(app.handle()) {
                Ok(roots) => roots,
                Err(error) => { recover_startup(app.handle(), None, "storage_roots", &error); return Ok(()); }
            };
            let auth_data = match app.path().app_local_data_dir() {
                Ok(path) => path,
                Err(error) => { recover_startup(app.handle(), Some(roots), "auth_storage_root", &error.into()); return Ok(()); }
            };
            app.manage(AuthStorage::new(auth_data));
            if crate::share::cleanup_stale(&roots).is_err() {
                crate::diagnostic!("[SHARE] Failed to clean stale share exports");
            }
            crate::clipboard::capabilities::validate_embedded()
                .context("embedded clipboard capability policy is invalid")?;
            let foundation_started = Instant::now();
            let schema_state = match tauri::async_runtime::block_on(foundation::prepare(&roots)) {
                Ok(state) => state,
                Err(error) => { recover_startup(app.handle(), Some(roots), "database_prepare", &error); return Ok(()); }
            };
            let foundation_elapsed = foundation_started.elapsed();
            if schema_state == foundation::SchemaState::Ready {
                if let Err(error) = tauri::async_runtime::block_on(crate::app::diagnostics::initialize(&roots.database())) {
                    crate::app::diagnostics::operational_error("startup.diagnostics_policy.failed", &error);
                    crate::app::diagnostics::startup_failure("diagnostics_policy");
                }
            } else {
                let status = foundation::startup_status(schema_state);
                crate::app::diagnostics::startup_failure(&status.state);
                crate::diagnostic!("startup.storage.blocked state={} migration_version={:?}", status.state, status.migration_version);
            }
            crate::diagnostic!("app.started");
            if cfg!(debug_assertions) || foundation_elapsed.as_millis() >= 250 {
                crate::diagnostic!(
                    "[PERF] foundation-prepare count=0 duration_ms={}",
                    foundation_elapsed.as_millis()
                );
            }
            app.manage(StartupState {
                roots: Some(roots.clone()),
                schema_state: std::sync::Mutex::new(schema_state),
            });
            if schema_state != foundation::SchemaState::Ready {
                crate::app::diagnostics::startup_failure(&foundation::startup_status(schema_state).state);
            }
            if schema_state == foundation::SchemaState::Ready {
                crate::diagnostic!("startup.services.begin");
                let initialized = (|| -> anyhow::Result<_> {
                let history = tauri::async_runtime::block_on(HistoryRepository::connect(
                    &roots.database(),
                    roots.clipboard_data(),
                ))
                .context("Failed to open ClipsX history")?;
                if let Ok(settings) = tauri::async_runtime::block_on(history.app_settings()) {
                    let lifecycle = app.state::<crate::app::settings::SettingsLifecycle>();
                    tauri::async_runtime::block_on(lifecycle.reconcile(app.handle(), &history, settings));
                }
                let extensions = ExtensionService::new(&roots, &app.path().app_cache_dir()?.join("extensions"))
                    .context("Failed to initialize ClipsX extension storage")?;
                tauri::async_runtime::block_on(contributions::initialize(&history))
                    .context("Failed to initialize ClipsX facet registry")?;
                Ok((history, extensions))
                })();
                let (history, extensions) = match initialized {
                    Ok(services) => services,
                    Err(error) => { recover_startup(app.handle(), Some(roots), "services_initialize", &error); return Ok(()); }
                };
                if let Ok(window) = host::main_window(app.handle()) {
                    crate::app::window_size::controller(app.handle()).restore(&window, &history);
                }
                if let Err(error)=tauri::async_runtime::block_on(crate::recall::configuration::migrate_legacy(&history)) { recover_startup(app.handle(),Some(roots),"ai_configuration_migrate",&error); return Ok(()); }
                if let Err(error)=tauri::async_runtime::block_on(crate::recall::conversations::recover(&history)) { recover_startup(app.handle(),Some(roots),"recall_conversations_recover",&error); return Ok(()); }
                crate::diagnostic!("startup.services.ready");
                app.manage(AppState {
                    roots: roots.clone(),
                    history: history.clone(),
                    extensions: extensions.clone(),
                    workers: crate::app::workers::BackgroundWorkers::default(),
                });
                let mcp_history=history.clone();let mcp_app=app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let runtime=mcp_app.state::<crate::recall::mcp::McpRuntime>();
                    let _=runtime.reconcile(mcp_history,Some(mcp_app.clone())).await;
                });
                // Materialize the host-owned artifact registry during startup.
                let _ = artifacts::registered_producers();
                // Rebuild any stale FTS projections from previous sessions.
                let fts_history = history.clone();
                let fts_app = app.handle().clone();
                let fts_extensions = extensions.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = search::rebuild_stale_projections(&fts_history).await;
                    let _ = embeddings::recover_interrupted(&fts_history).await;
                    let _ = embeddings::ensure_current_chunker(&fts_history).await;
                    let _ = artifacts::recover_ocr_queue(&fts_history).await;
                    let _ = crate::extensions::jobs::recover(&fts_history).await;
                    crate::app::workers::wake_ocr(&fts_app, fts_history.clone());
                    crate::app::workers::wake_extensions(&fts_app, fts_history.clone(), fts_extensions);
                    wake_embedding_worker(fts_app.clone(), fts_history.clone());
                    crate::app::workers::wake_managed_files(&fts_app, fts_history);
                });
                let redetect_history = history.clone();
                let redetect_extensions = extensions.clone();
                let redetect_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    match contributions::redetect_outdated(&redetect_history).await {
                        Ok(count) if count > 0 => {
                            emit_clip_facets_updated(&redetect_app, None);
                        }
                        Err(error) => {
                            let _ = redetect_app.emit("detection-job-failed", error.to_string());
                        }
                        _ => {}
                    }
                });
                let extension_history = history.clone();
                let extension_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let lifecycle = extension_app.state::<crate::app::settings::SettingsLifecycle>();
                    let _guard = lifecycle.gate.lock().await;
                    let _ = redetect_extensions.reconcile_configuration_sync(&extension_history).await;
                    drop(_guard);
                    match redetect_extensions.redetect_outdated(&extension_history).await {
                        Ok(count) if count > 0 => emit_clip_facets_updated(&extension_app, None),
                        Err(_) => crate::diagnostic!("extension.detection.recovery.failed"),
                        _ => {}
                    }
                });
                let auto_clear_history = history.clone();
                let auto_clear_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
                    loop {
                        interval.tick().await;
                        let Ok(settings) = auto_clear_history.app_settings().await else {
                            continue;
                        };
                        let Some(minutes) = settings.auto_clear_minutes.filter(|value| *value > 0)
                        else {
                            continue;
                        };
                        let cutoff = history::now_ms()
                            .saturating_sub(i64::from(minutes).saturating_mul(60_000));
                        if let Ok(ids) = auto_clear_history.auto_clear_sensitive(cutoff).await {
                            for id in ids {
                                let _ = auto_clear_app.emit("clip-deleted", id);
                            }
                            crate::app::workers::wake_managed_files(
                                &auto_clear_app,
                                auto_clear_history.clone(),
                            );
                            crate::app::workers::wake_text_index(
                                &auto_clear_app,
                                auto_clear_history.clone(),
                            );
                        }
                    }
                });
                // Keep native clipboard observation independent of model latency. Pending payloads
                // remain memory-only, bounded, and are never sent to extensions before classification.
                let (capture_sender, mut capture_receiver) = tokio::sync::mpsc::channel::<(history::CapturedSnapshot, history::CaptureSettings)>(4);
                let capture_history = history.clone();
                let capture_extensions = extensions.clone();
                let capture_app = app.handle().clone();
                let capture_privacy_pending = Arc::new(AtomicUsize::new(0));
                let worker_privacy_pending = capture_privacy_pending.clone();
                tauri::async_runtime::spawn(async move {
                    let monitor_history = capture_history;
                    let monitor_extensions = capture_extensions;
                    let monitor_app = capture_app;
                    while let Some((snapshot, settings)) = capture_receiver.recv().await {
                        let _ = monitor_app.emit("capture-decision-phase", "privacy");
                        let progress = |phase: &str| {
                            if matches!(phase, "privacy" | "organizing") {
                                let _ = monitor_app.emit("capture-decision-phase", phase);
                            }
                        };
                        match monitor_history.capture_with_progress(snapshot, &settings, &progress).await {
                            Ok((id, duplicate)) => {
                                crate::app::workers::wake_managed_files(
                                    &monitor_app,
                                    monitor_history.clone(),
                                );
                                let _ = monitor_app.emit(
                                    if duplicate {
                                        "clip-updated"
                                    } else {
                                        "clip-captured"
                                    },
                                    &id,
                                );
                                let detection_history = monitor_history.clone();
                                let detection_extensions = monitor_extensions.clone();
                                let detection_app = monitor_app.clone();
                                tauri::async_runtime::spawn(async move {
                                    match detect_with_extensions(
                                        &detection_history,
                                        &detection_extensions,
                                        &id,
                                        false,
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            emit_clip_facets_updated(
                                                &detection_app,
                                                Some(&id),
                                            );
                                        }
                                        Err(error) => {
                                            let _ = detection_app
                                                .emit("detection-job-failed", error.to_string());
                                        }
                                    }
                                    let _ =
                                        artifacts::produce_for_clip(&detection_history, &id).await;
                                    emit_clip_artifact_updates(
                                        &detection_app,
                                        &detection_history,
                                        &id,
                                    )
                                    .await;
                                    crate::app::workers::wake_extensions(&detection_app, detection_history.clone(), detection_extensions.clone());
                                    let _ =
                                        search::upsert_projection(&detection_history, &id).await;
                                    let _ = embeddings::enqueue_clip(&detection_history, &id).await;
                                    crate::app::workers::wake_ocr(
                                        &detection_app,
                                        detection_history.clone(),
                                    );
                                    wake_embedding_worker(detection_app, detection_history);
                                });
                            }
                            Err(error) => {
                                let _ = monitor_app.emit("capture-rejected", error.to_string());
                            }
                        }
                        let pending = worker_privacy_pending.fetch_sub(1, Ordering::AcqRel) - 1;
                        emit_capture_privacy_status(&monitor_app, pending);
                    }
                });
                let monitor_history = history.clone();
                let monitor_app = app.handle().clone();
                let monitor_privacy_pending = capture_privacy_pending;
                tauri::async_runtime::spawn(async move {
                    let mut adapter = SystemClipboardAdapter::new();
                    let mut last_token = adapter.snapshot_token().unwrap_or_default();
                    let mut interval = tokio::time::interval(std::time::Duration::from_millis(350));
                    loop {
                        interval.tick().await;
                        let token = match adapter.snapshot_token() {
                            Ok(value) => value,
                            Err(_) => continue,
                        };
                        if token == last_token {
                            last_token = token;
                            continue;
                        }
                        last_token = token;
                        if consume_self_write_token(token) {
                            continue;
                        }
                        let mut snapshot = match capture_coherent(&mut adapter) {
                            Ok(value) => value,
                            Err(error) => {
                                let _ = monitor_app.emit("capture-rejected", error.to_string());
                                continue;
                            }
                        };
                        if is_self_write_snapshot(&snapshot) {
                            continue;
                        }
                        let app_settings = match monitor_history.app_settings().await {
                            Ok(value) => value,
                            Err(_) => continue,
                        };
                        if source_is_excluded(&snapshot, &app_settings.excluded_apps) {
                            continue;
                        }
                        apply_capture_filters(&mut snapshot, &app_settings.capture_filters);
                        let representation_count = snapshot.representations.len();
                        apply_representation_size_limit(
                            &mut snapshot,
                            app_settings.capture.max_representation_bytes,
                        );
                        if snapshot.representations.is_empty() {
                            let _ = monitor_app.emit("capture-rejected", "representation exceeds configured limit");
                            continue;
                        }
                        if snapshot.representations.len() < representation_count {
                            let _ = monitor_app.emit("capture-rejected", "representation exceeds configured limit");
                        }
                        match capture_sender.try_reserve() {
                            Ok(permit) => {
                                let pending = monitor_privacy_pending
                                    .fetch_add(1, Ordering::AcqRel)
                                    + 1;
                                emit_capture_privacy_status(&monitor_app, pending);
                                permit.send((snapshot, app_settings.capture));
                            }
                            Err(_) => {
                                let _ = monitor_app.emit("capture-rejected", "Privacy checks are busy; this snapshot was not saved");
                            }
                        }
                    }
                });
            }
            if !std::env::args().any(|argument| argument == "--hidden") {
                let _ = host::show_main_window(app.handle());
            }
            Ok(())
        })
        .invoke_handler(route_webview_invokes(tauri::generate_handler![
            crate::recall::transport::ai_http_start,
            crate::recall::transport::ai_http_acknowledge,
            crate::recall::transport::ai_http_cancel,
            crate::recall::ipc::assistant_clipboard_status,
            crate::recall::ipc::assistant_clipboard_filters,
            crate::recall::ipc::assistant_search_clips,
            crate::recall::ipc::assistant_read_clip,
            crate::recall::ipc::assistant_read_clip_image,
            crate::recall::ipc::assistant_create_clip,
            crate::recall::ipc::assistant_organize_clips,
            crate::recall::ipc::assistant_undo_action,
            crate::recall::ipc::assistant_action_activity,
            crate::recall::ipc::mcp_integration_status,
            crate::recall::ipc::mcp_configure,
            crate::recall::ipc::mcp_list_grants,
            crate::recall::ipc::mcp_issue_grant,
            crate::recall::ipc::mcp_revoke_grant,
            crate::recall::ipc::mcp_delete_grant,
            crate::recall::ipc::mcp_test_access,
            crate::recall::ipc::ai_configuration_state,
            crate::recall::ipc::ai_configuration_export,
            crate::recall::ipc::ai_configuration_import,
            crate::recall::ipc::ai_configuration_edit,
            crate::recall::ipc::ai_local_setup_probe,
            crate::recall::ipc::ai_local_setup_open,
            crate::recall::ipc::ai_local_setup_finish,
            crate::recall::ipc::ai_configuration_remove,
            crate::recall::ipc::ai_configuration_retry_cleanup,
            crate::recall::ipc::ai_configuration_preview,
            crate::recall::ipc::ai_test_decision,
            crate::recall::ipc::privacy_settings,
            crate::recall::ipc::privacy_save_settings,
            crate::recall::ipc::privacy_test_rule,
            crate::recall::ipc::ai_set_credential,
            crate::recall::ipc::ai_discover_models,
            crate::recall::ipc::ai_test_connection,
            crate::recall::ipc::assistant_run_begin,
            crate::recall::ipc::assistant_model_options,
            crate::recall::ipc::ai_model_information,
            crate::recall::ipc::recall_context_load,
            crate::recall::ipc::recall_context_save,
crate::recall::ipc::recall_thread_initialize,
crate::recall::ipc::recall_thread_list,
crate::recall::ipc::recall_thread_load,
crate::recall::ipc::recall_thread_update,
crate::recall::ipc::recall_thread_delete,
crate::recall::ipc::recall_message_append,
crate::recall::ipc::recall_run_start,
crate::recall::ipc::recall_run_checkpoint,
crate::recall::ipc::recall_snapshot_image,
            crate::recall::ipc::assistant_run_finish,
            crate::recall::ipc::assistant_run_tool,
            crate::recall::ipc::assistant_verify_tools,
            show_main_window_command,
            set_tray_labels,
            get_release_info,
            start_local_auth_callback_listener,
            get_startup_status,
            auth_storage_get,
            auth_storage_set,
            auth_storage_remove,
            auth_storage_reset,
            list_extensions,
            get_extension_registry,
            get_extension_catalog,
            get_extension_package_detail,
            check_extension_updates,
            get_extension_auto_updates_enabled,
            set_extension_auto_updates_enabled,
            set_extension_update_preference,
            refresh_extension_registry,
            install_registry_extension,
            install_local_extension,
            inspect_local_extension,
            set_extension_enabled,
            recover_extension,
            uninstall_extension,
            get_extension_developer_mode,
            set_extension_developer_mode,
            factory_reset,
            restart_app,
            open_external_url,
            compose_email,
            start_phone_action,
            open_clip_file,
            get_clip_file_preview,
            open_detected_path,
            open_clip_text_in_editor,
            open_clip_image_externally,
            list_clips,
            list_pinned_shortcuts,
            get_clip_detail,
            capture_clipboard,
            list_transformer_contributions,
            enqueue_extension_transform,
            list_clip_extension_results,
            render_extension_result_output,
            render_extension_result_source,
            retry_extension_job,
            regenerate_extension_result,
            cancel_extension_job,
            delete_extension_result,
            promote_extension_result,
            list_source_applications,
            list_extension_transform_setups,
            save_extension_transform_setup,
            delete_extension_transform_setup,
            get_extension_automation,
            list_clip_automation_attempts,
            set_extension_automation,
            test_extension_automation,
            retry_extension_automation,
            list_context_actions,
            list_extension_actions,
            run_context_action,
            grant_extension_action_permissions,
            issue_extension_action_invocation,
            grant_extension_transformer_permissions,
            issue_extension_transformer_invocation,
            get_extension_package_settings,
            set_extension_package_setting,
            get_extension_credential_status,
            set_extension_credential,
            open_extension_custom_view,
            close_extension_custom_view,
            sync_extension_custom_view,
            set_extension_action_shortcut,
            execute_clipboard_output,
            share_clip,
            delete_clip,
            clear_history,
            set_clip_pinned,
            move_pinned_clip,
            set_clip_favorite,
            update_clip_note,
            list_tags,
            create_tag,
            delete_tag,
            add_clip_tag,
            remove_clip_tag,
            get_capture_settings,
            get_app_settings,
            get_history_split_ratio,
            set_history_split_ratio,
            update_app_settings,
            reset_app_settings,
            get_settings_effects,
            retry_settings_effects,
            write_diagnostic,
            get_diagnostics_summary,
            get_crash_report,
            export_crash_report,
            send_diagnostic_report,
            export_diagnostic_bundle,
            open_diagnostics_log_folder,
            set_telemetry_identity,
            bootstrap_telemetry,
            set_error_reporting_enabled,
            set_verbose_logging_enabled,
            export_portable_settings,
            import_portable_settings,
            get_sync_status,
            set_sync_device_name,
            set_sync_enabled,
            prepare_sync_batch,
            begin_configuration_sync,
            snapshot_configuration_sync,
            sync_recovery,
            get_command_shortcuts,
            get_command_catalog,
            set_command_shortcut,
            apply_sync_response,
            record_sync_error,
            update_capture_settings,
            get_clip_views,
            render_clip_view,
            get_clip_secret_status,
            clear_clip_secret,
            retry_clip_ocr,
            get_ocr_runtime_status,
            update_ocr_settings,
            list_renderer_contributions,
            list_core_utilities,
            get_renderer_preferences,
            update_renderer_preferences,
            redetect_clip,
            redetect_history,
            prepare_interactive_search,
            search_clips,
            get_search_settings,
            update_search_settings,
            list_search_sources,
            get_model_provider_connection,
            save_model_provider_connection,
            configure_text_embedding_provider,
            disable_text_embedding_provider,
            get_text_embedding_status,
            update_text_embedding_threshold,
            update_text_embedding_timeout,
            list_failed_text_embedding_jobs,
            configure_text_generation_provider,
            disable_text_generation_provider,
            get_text_generation_status,
            retry_text_embedding_provider,
            reindex_text_embeddings,
            index_missing_text_embeddings,
            clear_text_embedding_space
        ], tauri::generate_handler![extension_bridge]))
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            // Tauri only re-syncs the webview's prefers-color-scheme on OS theme
            // changes on Windows; macOS needs the same push or the glass tint's
            // theme-mismatch CSS in styles.css never sees a live system value.
            #[cfg(target_os = "macos")]
            if let tauri::WindowEvent::ThemeChanged(theme) = event {
                let _ = window.set_theme(Some(*theme));
            }
            if let Some(host_state) = window.app_handle().try_state::<HostState>() {
                match event {
                    tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) => {
                        host_state.window_behavior.mark_native_interaction();
                    }
                    tauri::WindowEvent::Focused(true) => {
                        host_state.window_behavior.mark_focused();
                    }
                    tauri::WindowEvent::Focused(false) => {
                        host_state
                            .window_behavior
                            .schedule_blur_hide(window.clone());
                    }
                    _ => {}
                }
            }
            if matches!(event, tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. }) {
                crate::app::window_size::controller(window.app_handle()).resized(window.clone());
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let window = window.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = crate::app::window_size::hide(window).await;
                });
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building ClipsX")
        .run(|app, event| {
            // Restart is flushed by restart_app before requesting it; Tauri does
            // not allow preventing a restart ExitRequested event.
            if let tauri::RunEvent::ExitRequested { code, api, .. } = &event {
                let controller = crate::app::window_size::controller(app);
                if *code != Some(tauri::RESTART_EXIT_CODE) && !controller.exit_ready() {
                    api.prevent_exit();
                    if controller.begin_exit() {
                        let app = app.clone();
                        let code = code.unwrap_or(0);
                        tauri::async_runtime::spawn(async move {
                            crate::app::window_size::flush(&app).await;
                            controller.finish_exit();
                            app.exit(code);
                        });
                    }
                }
            }
            // Clicking the Dock icon must always surface the window, including
            // when it is hidden in the tray or sitting behind other windows.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                let _ = host::show_main_window_and_focus_search(app);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, fs, path::Path};

    fn collect_frontend_sources(path: &Path, output: &mut Vec<String>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                collect_frontend_sources(&path, output);
                continue;
            }
            // This feature-only HTML entry has its own isolated Tauri builder.
            if path.ends_with(Path::new("recall/runtime/fixtures/gate.tsx"))
                || path.ends_with(Path::new("recall/runtime/fixtures/acceptance.ts"))
            {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy();
            if name.contains(".test.") || name.contains(".spec.") {
                continue;
            }
            if matches!(
                path.extension().and_then(|value| value.to_str()),
                Some("ts" | "tsx")
            ) {
                output.push(fs::read_to_string(path).unwrap());
            }
        }
    }

    fn literal_invocations(source: &str) -> Vec<String> {
        let mut commands = Vec::new();
        let mut remainder = source;
        while let Some(index) = remainder.find("invoke") {
            remainder = &remainder[index + "invoke".len()..];
            let Some(open) = remainder.find('(') else {
                break;
            };
            if remainder[..open].contains(['\n', ';']) {
                continue;
            }
            let arguments = remainder[open + 1..].trim_start();
            let Some(quote) = arguments
                .chars()
                .next()
                .filter(|value| matches!(value, '\'' | '"'))
            else {
                continue;
            };
            let quoted = &arguments[quote.len_utf8()..];
            if let Some(end) = quoted.find(quote) {
                commands.push(quoted[..end].to_string());
            }
            remainder = arguments;
        }
        commands
    }

    #[test]
    fn acceptance_probe_commands_stay_out_of_the_production_handler() {
        let source = include_str!("../../../src/features/recall/runtime/fixtures/acceptance.ts");
        let isolated = include_str!("../recall/acceptance_probe.rs")
            .split_once(".invoke_handler(tauri::generate_handler![")
            .unwrap()
            .1
            .split_once("])")
            .unwrap()
            .0;
        let production = include_str!("mod.rs")
            .split_once(".invoke_handler(route_webview_invokes(tauri::generate_handler![")
            .unwrap()
            .1
            .split_once("])")
            .unwrap()
            .0;
        for command in literal_invocations(source) {
            assert!(isolated.contains(&command));
            if command.starts_with("acceptance_probe_") {
                assert!(!production.contains(&command));
            } else {
                assert!(production.contains(&command));
            }
        }
    }

    #[test]
    fn runtime_probe_invocations_stay_in_the_isolated_handler() {
        let source = include_str!("../../../src/features/recall/runtime/fixtures/gate.tsx");
        let host = include_str!("../recall/runtime_probe.rs");
        let handler = host
            .split_once(".invoke_handler(tauri::generate_handler![")
            .unwrap()
            .1
            .split_once("])")
            .unwrap()
            .0;
        let production = include_str!("mod.rs")
            .split_once(".invoke_handler(route_webview_invokes(tauri::generate_handler![")
            .unwrap()
            .1
            .split_once("])")
            .unwrap()
            .0;
        for command in literal_invocations(source) {
            assert!(handler.contains(&command));
            assert!(!production.contains(&command));
        }
    }

    #[test]
    fn every_frontend_invoke_has_a_registered_handler() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut sources = Vec::new();
        collect_frontend_sources(&manifest.join("../src"), &mut sources);
        let invoked = sources
            .iter()
            .flat_map(|source| literal_invocations(source))
            .collect::<BTreeSet<_>>();
        let ipc_source = include_str!("mod.rs");
        let handler = ipc_source
            .split_once(".invoke_handler(route_webview_invokes(tauri::generate_handler![")
            .and_then(|(_, value)| value.split_once("])"))
            .map(|(value, _)| value)
            .expect("invoke handler block must be present");
        let registered = handler
            .split(|value: char| !(value.is_ascii_alphanumeric() || value == '_'))
            .filter(|value| !value.is_empty())
            .collect::<BTreeSet<_>>();
        let registered_plugin_commands = BTreeSet::from(["plugin:decorum|show_snap_overlay"]);
        let missing = invoked
            .iter()
            .filter(|command| {
                !registered.contains(command.as_str())
                    && !registered_plugin_commands.contains(command.as_str())
            })
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            missing.is_empty(),
            "frontend invokes commands missing from generate_handler!: {missing:?}"
        );

        let application_permissions = include_str!("../../permissions/main-app-commands.toml");
        let unauthorized = invoked
            .iter()
            .filter(|command| !registered_plugin_commands.contains(command.as_str()))
            .filter(|command| {
                let permission = format!("allow-{}", command.replace('_', "-"));
                !application_permissions.contains(&format!("\"{permission}\""))
            })
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            unauthorized.is_empty(),
            "frontend invokes commands missing from main-app-commands: {unauthorized:?}"
        );
    }

    #[test]
    fn extension_child_labels_are_reserved_from_application_commands() {
        assert!(is_extension_webview_label("extension-0198"));
        assert!(!is_extension_webview_label("main"));
        let source = include_str!("mod.rs");
        assert!(source.contains(".on_download(|_, _| false)"));
        assert!(source.contains("child.hide()"));
        assert!(source.contains(".focused(false)"));
        assert!(source.contains(".initialization_script(initialization_script)"));
        assert!(source.contains("BridgeOutcome::ViewReady"));
        assert!(source.contains("], tauri::generate_handler![extension_bridge]))"));

        let capability: serde_json::Value = serde_json::from_str(include_str!(
            "../../capabilities/extension-custom-views.json"
        ))
        .unwrap();
        assert_eq!(capability["webviews"], serde_json::json!(["extension-*"]));
        assert_eq!(capability["local"], serde_json::json!(true));
        assert!(capability.get("remote").is_none());
        assert_eq!(
            capability["permissions"],
            serde_json::json!(["allow-extension-bridge"])
        );

        let token = "session-token";
        assert!(is_extension_asset_navigation(
            &url::Url::parse("clipsx-extension://localhost/session-token/ui/index.html").unwrap(),
            token
        ));
        assert!(is_extension_asset_navigation(
            &url::Url::parse("http://clipsx-extension.localhost/session-token/ui/index.html")
                .unwrap(),
            token
        ));
        assert!(is_extension_bridge_close_navigation(
            &url::Url::parse("clipsx-extension-bridge://session-token/close").unwrap(),
            token
        ));
        assert!(is_extension_bridge_close_navigation(
            &url::Url::parse("http://clipsx-extension-bridge.localhost/session-token/close")
                .unwrap(),
            token
        ));
        assert!(!is_extension_asset_navigation(
            &url::Url::parse("http://clipsx-extension.localhost/other-token/ui/index.html")
                .unwrap(),
            token
        ));

        let main_capability: serde_json::Value =
            serde_json::from_str(include_str!("../../capabilities/default.json")).unwrap();
        assert!(main_capability["permissions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("main-app-commands")));
        let main_permissions = include_str!("../../permissions/main-app-commands.toml");
        assert!(main_permissions.contains("\"allow-get-clip-secret-status\""));
        assert!(main_permissions.contains("\"allow-clear-clip-secret\""));
        assert!(main_permissions.contains("\"allow-get-ocr-runtime-status\""));
        assert!(main_permissions.contains("\"allow-update-ocr-settings\""));
        assert!(main_permissions.contains("\"allow-update-text-embedding-threshold\""));
    }

    #[test]
    fn frontend_clipboard_output_cannot_bypass_the_unified_bridge() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut sources = Vec::new();
        collect_frontend_sources(&manifest.join("../src"), &mut sources);
        let frontend = sources.join("\n");

        assert!(
            !frontend.contains("navigator.clipboard.writeText"),
            "desktop clipboard writes must be owned by the Rust output boundary"
        );
        for retired in [
            "copy_clip_output",
            "paste_clip_output",
            "copy_text_value",
            "copy_clip_original",
        ] {
            assert!(
                !frontend.contains(retired),
                "frontend still references retired clipboard command {retired}"
            );
        }
    }

    #[test]
    fn main_window_config_preserves_native_rounded_translucent_chrome() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        let window = &config["app"]["windows"][0];

        assert_eq!(window["label"], "main");
        assert_eq!(window["transparent"], true);
        assert_eq!(window["shadow"], true);
        assert_eq!(
            window["windowEffects"]["effects"],
            serde_json::json!(["acrylic", "underWindowBackground"])
        );
    }

    #[test]
    fn windows_snap_layout_is_scoped_to_the_main_webview() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        assert_eq!(config["app"]["withGlobalTauri"], false);

        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../../capabilities/windows.json")).unwrap();
        assert_eq!(capability["webviews"], serde_json::json!(["main"]));
        assert_eq!(
            capability["permissions"],
            serde_json::json!(["decorum:allow-show-snap-overlay"])
        );
    }

    #[test]
    fn local_auth_callback_accepts_only_the_owned_get_path() {
        let accepted = parse_local_auth_callback_request_line(
            "GET /auth/desktop/callback?code=abc HTTP/1.1",
            43123,
        )
        .unwrap();
        assert_eq!(
            accepted.as_deref(),
            Some("http://127.0.0.1:43123/auth/desktop/callback?code=abc")
        );
        assert_eq!(
            parse_local_auth_callback_request_line("GET /other HTTP/1.1", 43123).unwrap(),
            None
        );
        assert_eq!(
            parse_local_auth_callback_request_line("POST /auth/desktop/callback HTTP/1.1", 43123)
                .unwrap(),
            None
        );
    }
}
