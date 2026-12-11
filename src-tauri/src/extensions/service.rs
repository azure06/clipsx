use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures::{stream, StreamExt as _};
use reqwest::{redirect::Policy, Client, Response, Url};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;

use crate::{
    app::telemetry::{self, ExecutionTelemetry, ExtensionTelemetryContext, FailureState, Stage},
    contracts::{CompactPresentation, LeadingVisual, RenderModel},
    contributions::transformer::MAX_OUTPUT_BYTES,
    foundation::AppRoots,
    history::{new_id, now_ms, CapturedPayload, CapturedRepresentation, HistoryRepository},
};

use super::packages::{
    MAX_ARCHIVE_BYTES, MAX_CATALOG_ICON_BYTES, MAX_REGISTRY_BYTES, MAX_REGISTRY_SIGNATURE_BYTES,
};
use super::{
    permission_fingerprint, ActionEffect, ActionHandler, ContributionKind, ContributionMatcher,
    ExecutionClass, ExtensionActionResult, ExtensionActionState, ExtensionCatalog,
    ExtensionCatalogEntry, ExtensionContent, ExtensionLeadingVisual, ExtensionPackageDetail,
    ExtensionPackageStore, ExtensionRenderModel, ExtensionRepresentation, ExtensionRuntime,
    ExtensionSummary, InstallSource, ManifestContribution, RegistryIconAsset, RegistryIndex,
    RegistryPackage, RegistryStatus, RenderSurface, RuntimeStatus, UiSurface, ViewPurpose,
    OFFICIAL_REGISTRY_SIGNATURES_URL, OFFICIAL_REGISTRY_URL,
};

async fn providers_available(repo: &HistoryRepository, providers: &[String]) -> Result<bool> {
    for provider in providers {
        let available = match provider.as_str() {
            "generation.text" => crate::providers::generation::available(repo).await?,
            "decision.text" => crate::ai::decision::available(repo).await?,
            _ => false,
        };
        if !available {
            return Ok(false);
        }
    }
    Ok(true)
}

const RELEASE_REDIRECT_LIMIT: usize = 5;
const RELEASE_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextActionDescriptor {
    pub id: String,
    pub package_id: String,
    pub source_id: Option<String>,
    pub facet_id: Option<String>,
    pub label: String,
    pub icon: Option<String>,
    pub icon_svg: Option<String>,
    pub icon_svg_dark: Option<String>,
    pub icon_scale: f32,
    pub placements: Vec<String>,
    pub effects: Vec<String>,
    pub execution: String,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub parameter_schema: serde_json::Value,
    pub shortcut: Option<String>,
    pub consent_required: bool,
    pub external_navigation_origins: Vec<String>,
    pub http_origins: Vec<String>,
    pub providers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionInvocation {
    pub token: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomViewSession {
    pub token: String,
    pub label: String,
    pub entry_url: String,
}

#[derive(Debug, Clone)]
pub enum ActionOutcome {
    OpenHttpsUrl(String),
    Notification { level: String, message: String },
    OpenDialog,
    ComposeEmail(String),
    DialPhone(String),
}

#[derive(Debug, Clone)]
pub struct ActiveContribution {
    pub telemetry: ExtensionTelemetryContext,
    pub extension_id: String,
    pub package_id: String,
    pub package_label: String,
    pub package_icon_assets: Option<super::manifest::ThemedIconAssets>,
    pub sha256: String,
    pub local_id: String,
    pub id: String,
    pub version: String,
    pub declaration: ManifestContribution,
    pub external_navigation_origins: Vec<String>,
    pub http_permissions: Vec<super::manifest::HttpPermission>,
    pub write_permissions: Vec<super::manifest::HttpPermission>,
    pub credential_permissions: Vec<super::manifest::CredentialPermission>,
    pub providers: Vec<String>,
    pub package_relative_path: std::path::PathBuf,
}

#[derive(Debug, Clone)]
struct PendingInvocation {
    package_sha256: String,
    action_id: String,
    clip_id: String,
    source_id: String,
    facet_id: Option<String>,
    expires_at: i64,
}

#[derive(Debug, Clone)]
struct PendingCustomView {
    telemetry: ExtensionTelemetryContext,
    label: String,
    package_relative_path: std::path::PathBuf,
    extension_id: String,
    package_id: String,
    package_sha256: String,
    clip_id: String,
    effects: Vec<ActionEffect>,
    http_permissions: Vec<super::manifest::HttpPermission>,
    credential_permissions: Vec<super::manifest::CredentialPermission>,
    external_navigation_origins: Vec<String>,
    providers: Vec<String>,
    focus_on_ready: bool,
    context_script: String,
    expires_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum BridgeRequest {
    ViewReady,
    ViewFailed {
        message: String,
    },
    Https {
        request: super::BrokerHttpRequest,
    },
    OpenExternal {
        url: String,
    },
    GenerationText {
        prompt: String,
    },
    SubmitOutput {
        mime_type: String,
        text: String,
        disposition: String,
    },
}

#[derive(Debug, Clone)]
pub enum BridgeOutcome {
    ViewReady { focus: bool },
    ViewFailed(String),
    Https(super::BrokerHttpResponse),
    OpenExternal(String),
    GenerationText(String),
    CopyText { text: String, clip_id: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialStatus {
    pub id: String,
    pub label: String,
    pub configured: bool,
}

#[derive(Clone)]
pub struct ExtensionService {
    store: ExtensionPackageStore,
    registry_refresh: Arc<tokio::sync::Mutex<()>>,
    runtime: ExtensionRuntime,
    invocations: Arc<Mutex<HashMap<String, PendingInvocation>>>,
    custom_views: Arc<Mutex<HashMap<String, PendingCustomView>>>,
    dialog_authorizations: Arc<Mutex<HashMap<String, i64>>>,
}

impl ExtensionService {
    pub fn new(roots: &AppRoots, cache_directory: &Path) -> Result<Self> {
        Ok(Self {
            store: ExtensionPackageStore::new(roots.extensions())?,
            registry_refresh: Arc::new(tokio::sync::Mutex::new(())),
            runtime: ExtensionRuntime::new(cache_directory)?,
            invocations: Arc::new(Mutex::new(HashMap::new())),
            custom_views: Arc::new(Mutex::new(HashMap::new())),
            dialog_authorizations: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn invalidate_runtime_sessions(&self) {
        self.invocations
            .lock()
            .expect("extension invocation store poisoned")
            .clear();
        self.custom_views
            .lock()
            .expect("extension custom view store poisoned")
            .clear();
        self.dialog_authorizations
            .lock()
            .expect("extension dialog authorization store poisoned")
            .clear();
    }

    pub async fn refresh_registry(&self) -> Result<RegistryIndex> {
        let _refresh = self.registry_refresh.lock().await;
        self.fetch_registry().await.inspect_err(|error| {
            crate::app::diagnostics::operational_error("extensions.registry.refresh_failed", error);
        })
    }

    async fn fetch_registry(&self) -> Result<RegistryIndex> {
        let client = registry_client().context("initialize registry client")?;
        let index = download_registry_file(
            &client,
            OFFICIAL_REGISTRY_URL,
            MAX_REGISTRY_BYTES,
            "registry catalog",
        )
        .await?;
        let signatures = download_registry_file(
            &client,
            OFFICIAL_REGISTRY_SIGNATURES_URL,
            MAX_REGISTRY_SIGNATURE_BYTES,
            "registry signatures",
        )
        .await?;
        self.store.cache_registry(&index, &signatures)
    }

    pub(crate) async fn refresh_catalog_icons(&self, icons: Vec<RegistryIconAsset>) -> bool {
        let Ok(client) = registry_client() else {
            return false;
        };
        let mut seen = HashSet::new();
        stream::iter(icons)
            .filter(|icon| std::future::ready(seen.insert(icon.sha256.to_ascii_lowercase())))
            .map(|icon| {
                let client = &client;
                async move {
                    if self.store.cached_catalog_icon(&icon).is_some() {
                        return false;
                    }
                    let result = async {
                        let bytes = download_registry_file(
                            client,
                            &icon.url,
                            MAX_CATALOG_ICON_BYTES,
                            "catalog icon",
                        )
                        .await?;
                        self.store.cache_catalog_icon(&icon, &bytes)
                    }
                    .await;
                    if let Err(error) = &result {
                        let error = anyhow::anyhow!("{url}: {error:#}", url = icon.url);
                        crate::app::diagnostics::operational_error(
                            "extensions.registry.icon_failed",
                            &error,
                        );
                    }
                    result.is_ok()
                }
            })
            .buffer_unordered(4)
            .fold(false, |changed, saved| std::future::ready(changed || saved))
            .await
    }

    pub fn cached_registry(&self) -> Result<Option<RegistryIndex>> {
        self.store.cached_registry()
    }

    pub async fn registry(&self) -> Result<RegistryIndex> {
        match self.refresh_registry().await {
            Ok(index) => Ok(index),
            Err(_) => self
                .cached_registry()?
                .context("extension registry is unavailable and has no cached copy"),
        }
    }

    pub async fn catalog(&self, repo: &HistoryRepository) -> Result<ExtensionCatalog> {
        let mut installed = self.list(repo).await?;
        let index = self.cached_registry()?;
        if let Some(index) = &index {
            self.enforce_revocations(repo, index, &installed).await?;
            installed = self.list(repo).await?;
        }
        let cached = index.is_some();
        let error = (!cached).then(|| "The registry has not been checked yet.".into());
        let mut latest = std::collections::BTreeMap::<String, RegistryPackage>::new();
        if let Some(index) = &index {
            for release in index.packages.iter().filter(|release| {
                release.api_version == "^3.2"
                    && release.package_id != super::BUILTIN_MERMAID_PACKAGE_ID
            }) {
                let replace = latest
                    .get(&release.package_id)
                    .is_none_or(|current| version_cmp(&release.version, &current.version).is_gt());
                if replace {
                    latest.insert(release.package_id.clone(), release.clone());
                }
            }
        }
        let mut packages = latest
            .into_values()
            .map(|package| {
                let installed_release = installed
                    .iter()
                    .find(|item| item.package_id == package.package_id)
                    .cloned();
                let update = installed_release.as_ref().and_then(|item| {
                    (version_cmp(&package.version, &item.version).is_gt()).then(|| package.clone())
                });
                let eligible = installed_release
                    .as_ref()
                    .zip(update.as_ref())
                    .is_some_and(|(item, update)| self.safe_update_eligible(item, update));
                let revoked = installed_release.as_ref().is_some_and(|item| {
                    item.checksum.as_deref().is_some_and(|checksum| {
                        index.as_ref().is_some_and(|registry| {
                            registry
                                .revocation(&item.package_id, &item.version, checksum)
                                .is_some()
                        })
                    })
                });
                ExtensionCatalogEntry {
                    package,
                    installed: installed_release,
                    update,
                    auto_update_eligible: eligible,
                    revoked,
                }
            })
            .collect::<Vec<_>>();
        for extension in installed {
            if !packages.iter().any(|item| {
                item.installed
                    .as_ref()
                    .is_some_and(|value| value.package_id == extension.package_id)
            }) {
                packages.push(ExtensionCatalogEntry {
                    package: self
                        .snapshot_for(repo, &extension.package_id)
                        .await?
                        .unwrap_or_else(|| registry_from_summary(&extension)),
                    installed: Some(extension),
                    update: None,
                    auto_update_eligible: false,
                    revoked: false,
                });
            }
        }
        packages.sort_by(|left, right| left.package.display_name.cmp(&right.package.display_name));
        Ok(ExtensionCatalog {
            packages,
            registry: RegistryStatus {
                schema_version: index.as_ref().map(|value| value.schema_version),
                cached,
                last_successful_check_at: self.last_registry_check(repo).await?,
                error,
            },
        })
    }

    pub async fn package_detail(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
    ) -> Result<ExtensionPackageDetail> {
        let catalog = self.catalog(repo).await?;
        let entry = catalog
            .packages
            .into_iter()
            .find(|entry| entry.package.package_id == package_id)
            .context("extension package was not found")?;
        let installed = entry.installed.clone();
        let (activations, transformers, automation_permissions) = if installed.is_some() {
            let (_, package) = self.package_for_settings(repo, package_id).await?;
            let provider_available =
                providers_available(repo, &package.manifest.permissions.providers).await?;
            let transformers = package
                .manifest
                .contributions
                .iter()
                .filter(|item| item.kind == ContributionKind::Transformer)
                .map(|item| super::TransformerConfiguration {
                    id: package.manifest.qualified_contribution_id(&item.id),
                    local_id: item.id.clone(),
                    label: item.display_name.clone(),
                    parameter_schema: item.parameter_schema.clone(),
                    parameter_ui: item.parameter_ui.clone(),
                    setup_selector_parameter: item.setup_selector_parameter.clone(),
                    setups: item.setups.clone(),
                    default_view: item.default_view,
                    provider_available,
                })
                .collect();
            (
                package.manifest.activations,
                transformers,
                package.manifest.permissions,
            )
        } else {
            (Vec::new(), Vec::new(), Default::default())
        };

        let automation_consent_required = if automation_permissions.background_clip_created {
            !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM extension_installs i JOIN extension_permission_grants g ON g.extension_id=i.id AND g.package_sha256=i.sha256 WHERE i.package_id=? AND g.permission_kind='background_clip_created' AND g.permission_value='clip.created')")
                .bind(package_id).fetch_one(&repo.pool).await?
        } else {
            false
        };

        let (settings, credentials, actions, diagnostics) = if let Some(installed) = &installed {
            let mut diagnostics = Vec::new();
            if installed.status != RuntimeStatus::Ready {
                diagnostics.push(format!("Runtime status: {:?}", installed.status));
            }
            if !installed.enabled {
                diagnostics.push("Disabled packages do not participate at runtime.".into());
            }
            let actions = self
                .action_catalog(repo)
                .await?
                .into_iter()
                .filter(|action| action.package_id == installed.package_id)
                .collect();
            (
                self.package_settings(repo, package_id).await?,
                self.credential_status(repo, package_id).await?,
                actions,
                diagnostics,
            )
        } else {
            (serde_json::json!({}), Vec::new(), Vec::new(), Vec::new())
        };
        Ok(ExtensionPackageDetail {
            installed,
            package: Some(entry.package),
            actions,
            activations,
            transformers,
            automation_permissions,
            automation_consent_required,
            settings,
            credentials,
            update: entry.update,
            auto_update_mode: self.update_preference(repo, package_id).await?,
            auto_update_eligible: entry.auto_update_eligible,
            grants_revoked_on_update: true,
            diagnostics,
            revoked: entry.revoked,
        })
    }

    pub async fn update_preference(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
    ) -> Result<String> {
        Ok(
            sqlx::query_scalar("SELECT mode FROM extension_update_preferences WHERE package_id=?")
                .bind(package_id)
                .fetch_optional(&repo.pool)
                .await?
                .unwrap_or_else(|| "inherit".into()),
        )
    }

    pub async fn set_update_preference(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        mode: &str,
    ) -> Result<()> {
        if !matches!(mode, "inherit" | "enabled" | "disabled") {
            bail!("extension update preference is invalid");
        }
        let source: Option<String> =
            sqlx::query_scalar("SELECT source FROM extension_installs WHERE package_id=?")
                .bind(package_id)
                .fetch_optional(&repo.pool)
                .await?;
        if source.as_deref() == Some("developer") && mode == "enabled" {
            bail!("Developer Mode packages cannot receive registry auto-updates");
        }
        sqlx::query("INSERT INTO extension_update_preferences(package_id,mode,updated_at) VALUES(?,?,?) ON CONFLICT(package_id) DO UPDATE SET mode=excluded.mode,updated_at=excluded.updated_at")
            .bind(package_id).bind(mode).bind(now_ms()).execute(&repo.pool).await?;
        Ok(())
    }

    pub async fn auto_update_enabled(&self, repo: &HistoryRepository) -> Result<bool> {
        let value: Option<String> = sqlx::query_scalar("SELECT value_json FROM config_profile_values WHERE key='extensions.auto_updates_enabled'")
            .fetch_optional(&repo.pool).await?;
        Ok(value
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or(false))
    }

    pub async fn set_auto_update_enabled(
        &self,
        repo: &HistoryRepository,
        enabled: bool,
    ) -> Result<()> {
        sqlx::query("INSERT INTO config_profile_values(key,value_json,updated_at) VALUES('extensions.auto_updates_enabled',?,?) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at")
            .bind(json!(enabled).to_string()).bind(now_ms()).execute(&repo.pool).await?;
        Ok(())
    }

    pub async fn check_for_updates(
        &self,
        repo: &HistoryRepository,
        force: bool,
    ) -> Result<ExtensionCatalog> {
        let due = self
            .last_registry_check(repo)
            .await?
            .is_none_or(|last| now_ms() - last >= 24 * 60 * 60 * 1000);
        if !force && !due {
            return self.catalog(repo).await;
        }
        let index = self.refresh_registry().await?;
        self.record_registry_check(repo).await?;
        let global = self.auto_update_enabled(repo).await?;
        for installed in self.list(repo).await? {
            let mode = self.update_preference(repo, &installed.package_id).await?;
            let opted_in = match mode.as_str() {
                "enabled" => true,
                "disabled" => false,
                _ => global,
            };
            let candidate = index
                .packages
                .iter()
                .filter(|entry| entry.package_id == installed.package_id)
                .max_by(|left, right| version_cmp(&left.version, &right.version));
            if opted_in
                && candidate.is_some_and(|entry| self.safe_update_eligible(&installed, entry))
            {
                let _ = self
                    .install_registry(repo, &installed.package_id, &candidate.unwrap().version)
                    .await;
            }
        }
        self.catalog(repo).await
    }

    async fn last_registry_check(&self, repo: &HistoryRepository) -> Result<Option<i64>> {
        let value: Option<String> = sqlx::query_scalar("SELECT value_json FROM config_profile_values WHERE key='extensions.registry_last_successful_check_at'")
            .fetch_optional(&repo.pool).await?;
        Ok(value.and_then(|value| serde_json::from_str(&value).ok()))
    }

    async fn record_registry_check(&self, repo: &HistoryRepository) -> Result<()> {
        sqlx::query("INSERT INTO config_profile_values(key,value_json,updated_at) VALUES('extensions.registry_last_successful_check_at',?,?) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at")
            .bind(json!(now_ms()).to_string()).bind(now_ms()).execute(&repo.pool).await?;
        Ok(())
    }

    async fn snapshot_for(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
    ) -> Result<Option<RegistryPackage>> {
        let value: Option<String> = sqlx::query_scalar(
            "SELECT metadata_json FROM extension_registry_snapshots WHERE package_id=?",
        )
        .bind(package_id)
        .fetch_optional(&repo.pool)
        .await?;
        value
            .map(|value| {
                serde_json::from_str(&value).context("stored registry metadata is invalid")
            })
            .transpose()
    }

    fn safe_update_eligible(&self, installed: &ExtensionSummary, update: &RegistryPackage) -> bool {
        installed.source == InstallSource::Registry
            && installed.enabled
            && matches!(installed.status, RuntimeStatus::Ready)
            && !update.version.contains('-')
            && version_cmp(&update.version, &installed.version).is_gt()
            && update.permission_fingerprint.as_deref()
                == Some(installed.permission_fingerprint.as_str())
    }

    pub async fn install_registry(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        version: &str,
    ) -> Result<ExtensionSummary> {
        self.install_registry_guarded(repo, package_id, version, None)
            .await
    }

    async fn install_registry_guarded(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        version: &str,
        epoch: Option<i64>,
    ) -> Result<ExtensionSummary> {
        crate::diagnostic!("extension.install.registry.begin");
        super::ensure_installable_package(package_id)?;
        let index = self.registry().await?;
        let entry = index
            .find(package_id, version)
            .context("reviewed extension package was not found")?
            .clone();
        if index
            .revocation(&entry.package_id, &entry.version, &entry.sha256)
            .is_some()
        {
            bail!("this reviewed extension release has been revoked");
        }
        let archive = download_release(&entry).await?;
        if let Some(epoch) = epoch {
            let current = crate::sync::status(repo).await?;
            if !current.enabled || current.local_epoch != epoch {
                bail!("Sync session changed during package download");
            }
        }
        let package = self
            .store
            .install(&archive, InstallSource::Registry, Some(&entry))?;
        if let Some(component_path) = &package.component_path {
            self.runtime
                .validate_component(&package.sha256, component_path)
                .await?;
        }
        if let Some(epoch) = epoch {
            let current = crate::sync::status(repo).await?;
            if !current.enabled || current.local_epoch != epoch {
                bail!("Sync session changed during package validation");
            }
        }
        if epoch.is_some() {
            crate::sync::set_applying_remote(repo, true).await?;
        }
        let result = self
            .persist_install(repo, package, InstallSource::Registry, Some(&entry))
            .await;
        if epoch.is_some() {
            crate::sync::set_applying_remote(repo, false).await?;
        }
        result
    }

    async fn enforce_revocations(
        &self,
        repo: &HistoryRepository,
        index: &RegistryIndex,
        installed: &[ExtensionSummary],
    ) -> Result<()> {
        for package in installed {
            let Some(checksum) = package.checksum.as_deref() else {
                continue;
            };
            if matches!(package.source, InstallSource::Registry)
                && index
                    .revocation(&package.package_id, &package.version, checksum)
                    .is_some()
            {
                sqlx::query("UPDATE extension_runtime_state SET status='quarantined',last_error='The signed registry revoked this release.',updated_at=? WHERE extension_id=(SELECT id FROM extension_installs WHERE package_id=?)")
                    .bind(now_ms())
                    .bind(&package.package_id)
                    .execute(&repo.pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn install_local(
        &self,
        repo: &HistoryRepository,
        path: &Path,
    ) -> Result<ExtensionSummary> {
        if !self.developer_mode(repo).await? {
            bail!("Developer Mode must be enabled before installing a local extension");
        }
        if path.extension().and_then(|value| value.to_str()) != Some("clipsx") {
            bail!("local extension package must use the .clipsx extension");
        }
        crate::diagnostic!("extension.install.local.begin");
        let archive = fs::read(path).context("unable to read local extension package")?;
        let package = self
            .store
            .install(&archive, InstallSource::Developer, None)?;
        if let Some(component_path) = &package.component_path {
            self.runtime
                .validate_component(&package.sha256, component_path)
                .await?;
        }
        self.persist_install(repo, package, InstallSource::Developer, None)
            .await
    }

    pub async fn inspect_local(
        &self,
        repo: &HistoryRepository,
        path: &Path,
    ) -> Result<ExtensionSummary> {
        if !self.developer_mode(repo).await? {
            bail!("Developer Mode must be enabled before inspecting a local extension");
        }
        if path.extension().and_then(|value| value.to_str()) != Some("clipsx") {
            bail!("local extension package must use the .clipsx extension");
        }
        crate::diagnostic!("extension.install.local.begin");
        let archive = fs::read(path).context("unable to read local extension package")?;
        let manifest = self.store.inspect(&archive)?;
        super::ensure_installable_package(&manifest.package_id)?;
        Ok(summary_from_manifest(
            manifest,
            InstallSource::Developer,
            false,
            RuntimeStatus::Ready,
        ))
    }

    pub async fn list(&self, repo: &HistoryRepository) -> Result<Vec<ExtensionSummary>> {
        let rows = sqlx::query("SELECT i.package_id,i.version,i.source,i.enabled,s.status,i.relative_path FROM extension_installs i JOIN extension_runtime_state s ON s.extension_id=i.id WHERE i.package_id <> ? ORDER BY i.package_id")
            .bind(super::BUILTIN_MERMAID_PACKAGE_ID).fetch_all(&repo.pool).await?;
        rows.into_iter()
            .map(|row| {
                let source = match row.get::<String, _>(2).as_str() {
                    "registry" => InstallSource::Registry,
                    "developer" => InstallSource::Developer,
                    _ => bail!("stored extension source is invalid"),
                };
                let status = match row.get::<String, _>(4).as_str() {
                    "ready" => RuntimeStatus::Ready,
                    "quarantined" => RuntimeStatus::Quarantined,
                    "incompatible" => RuntimeStatus::Incompatible,
                    _ => bail!("stored extension status is invalid"),
                };
                let package = self.store.load(Path::new(&row.get::<String, _>(5)))?;
                let (icon_svg, icon_svg_dark) = self.package_identity_icons(
                    &package.relative_path,
                    package.manifest.icon_assets.as_ref(),
                );
                let permission_fingerprint = permission_fingerprint(&package.manifest);
                Ok(ExtensionSummary {
                    package_id: row.get(0),
                    version: row.get(1),
                    display_name: package.manifest.display_name,
                    description: package.manifest.description,
                    icon_svg,
                    icon_svg_dark,
                    source,
                    enabled: row.get::<i64, _>(3) != 0,
                    status,
                    http_origins: package
                        .manifest
                        .permissions
                        .http
                        .iter()
                        .map(|permission| permission.origin.clone())
                        .collect(),
                    credential_labels: package
                        .manifest
                        .permissions
                        .credentials
                        .iter()
                        .map(|permission| permission.label.clone())
                        .collect(),
                    unavailable_contributions: package
                        .manifest
                        .contributions
                        .iter()
                        .filter(|item| item.execution == ExecutionClass::CapabilityBacked)
                        .map(|item| item.display_name.clone())
                        .collect(),
                    checksum: Some(package.sha256),
                    external_navigation_origins: package
                        .manifest
                        .permissions
                        .external_navigation
                        .iter()
                        .map(|permission| permission.origin.clone())
                        .collect(),
                    providers: package.manifest.permissions.providers,
                    settings: package.manifest.settings,
                    permission_fingerprint,
                })
            })
            .collect()
    }

    pub async fn set_enabled(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        enabled: bool,
    ) -> Result<()> {
        let result =
            sqlx::query("UPDATE extension_installs SET enabled=?,updated_at=? WHERE package_id=?")
                .bind(enabled)
                .bind(now_ms())
                .bind(package_id)
                .execute(&repo.pool)
                .await?;
        if result.rows_affected() == 0 {
            bail!("extension is not installed");
        }
        if !enabled {
            self.invalidate_runtime_sessions();
            sqlx::query("UPDATE extension_jobs SET status='cancelled',reason_code='extension_disabled',completed_at=?,updated_at=?,claim_generation=claim_generation+1 WHERE package_id=? AND status IN ('pending','running','waiting_provider','waiting_write_review')")
                .bind(now_ms()).bind(now_ms()).bind(package_id).execute(&repo.pool).await?;
            sqlx::query("DELETE FROM extension_permission_grants WHERE extension_id=(SELECT id FROM extension_installs WHERE package_id=?)")
                .bind(package_id)
                .execute(&repo.pool)
                .await?;
            sqlx::query("INSERT INTO extension_package_revisions(package_id,grant_revision,updated_at) VALUES(?,1,?) ON CONFLICT(package_id) DO UPDATE SET grant_revision=extension_package_revisions.grant_revision+1,updated_at=excluded.updated_at")
                .bind(package_id).bind(now_ms()).execute(&repo.pool).await?;
            sqlx::query("DELETE FROM content_compact_presentations WHERE renderer_id LIKE ?")
                .bind(format!("{package_id}/%"))
                .execute(&repo.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn recover(&self, repo: &HistoryRepository, package_id: &str) -> Result<()> {
        let installed: Option<(String, String, String)> = sqlx::query_as(
            "SELECT version,sha256,source FROM extension_installs WHERE package_id=?",
        )
        .bind(package_id)
        .fetch_optional(&repo.pool)
        .await?;
        if let Some((version, checksum, source)) = installed {
            if source == "registry"
                && self.cached_registry()?.is_some_and(|index| {
                    index.revocation(package_id, &version, &checksum).is_some()
                })
            {
                bail!("a release revoked by the signed registry cannot be recovered");
            }
        }
        let mut transaction = repo.pool.begin().await?;
        let result = sqlx::query("UPDATE extension_runtime_state SET status='ready',updated_at=? WHERE extension_id=(SELECT id FROM extension_installs WHERE package_id=?) AND status='quarantined'")
            .bind(now_ms()).bind(package_id).execute(&mut *transaction).await?;
        if result.rows_affected() == 0 {
            bail!("extension is not quarantined");
        }
        sqlx::query("DELETE FROM extension_contribution_runtime_state WHERE extension_id=(SELECT id FROM extension_installs WHERE package_id=?)")
            .bind(package_id).execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn uninstall(&self, repo: &HistoryRepository, package_id: &str) -> Result<()> {
        self.invalidate_runtime_sessions();
        let (_, package) = self.package_for_settings(repo, package_id).await?;
        for credential in &package.manifest.permissions.credentials {
            match extension_credential_entry(package_id, &credential.id)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(error) => return Err(error.into()),
            }
        }
        sqlx::query("DELETE FROM content_compact_presentations WHERE renderer_id LIKE ?")
            .bind(format!("{package_id}/%"))
            .execute(&repo.pool)
            .await?;
        let mut transaction = repo.pool.begin().await?;
        sqlx::query("UPDATE extension_jobs SET status='cancelled',reason_code='extension_uninstalled',completed_at=?,updated_at=?,claim_generation=claim_generation+1 WHERE package_id=? AND status IN ('pending','running','waiting_provider','waiting_write_review')")
            .bind(now_ms()).bind(now_ms()).bind(package_id).execute(&mut *transaction).await?;
        sqlx::query("DELETE FROM extension_package_state WHERE package_id=?")
            .bind(package_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM extension_transform_setups WHERE package_id=?")
            .bind(package_id)
            .execute(&mut *transaction)
            .await?;
        let result = sqlx::query("DELETE FROM extension_installs WHERE package_id=?")
            .bind(package_id)
            .execute(&mut *transaction)
            .await?;
        if result.rows_affected() == 0 {
            bail!("extension is not installed");
        }
        transaction.commit().await?;
        self.cleanup_unreferenced(repo).await
    }

    pub async fn developer_mode(&self, repo: &HistoryRepository) -> Result<bool> {
        let value: Option<String> = sqlx::query_scalar(
            "SELECT value_json FROM config_profile_values WHERE key='extensions.developer_mode'",
        )
        .fetch_optional(&repo.pool)
        .await?;
        Ok(value
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or(false))
    }

    pub async fn set_developer_mode(&self, repo: &HistoryRepository, enabled: bool) -> Result<()> {
        sqlx::query("INSERT INTO config_profile_values(key,value_json,updated_at) VALUES('extensions.developer_mode',?,?) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at")
            .bind(json!(enabled).to_string()).bind(now_ms()).execute(&repo.pool).await?;
        Ok(())
    }

    /// Discovery reads declarations only; guest callers prepare their matching package.
    pub async fn contributions(
        &self,
        repo: &HistoryRepository,
        kind: ContributionKind,
    ) -> Result<Vec<ActiveContribution>> {
        let rows = sqlx::query("SELECT i.id,i.package_id,i.sha256,i.relative_path,i.source FROM extension_installs i JOIN extension_runtime_state s ON s.extension_id=i.id WHERE i.enabled=1 AND s.status='ready' AND i.package_id <> ? ORDER BY i.package_id")
            .bind(super::BUILTIN_MERMAID_PACKAGE_ID).fetch_all(&repo.pool).await?;
        let mut values = Vec::new();
        for row in rows {
            let package = self.store.load(Path::new(&row.get::<String, _>(3)))?;
            let has_kind =
                package.manifest.contributions.iter().any(|item| {
                    std::mem::discriminant(&item.kind) == std::mem::discriminant(&kind)
                });
            if !has_kind {
                continue;
            }
            for declaration in
                package.manifest.contributions.iter().filter(|item| {
                    std::mem::discriminant(&item.kind) == std::mem::discriminant(&kind)
                })
            {
                values.push(ActiveContribution {
                    telemetry: extension_telemetry(&package, declaration, &row.get::<String, _>(4)),
                    package_label: package.manifest.display_name.clone(),
                    package_icon_assets: package.manifest.icon_assets.clone(),
                    extension_id: row.get(0),
                    package_id: package.manifest.package_id.clone(),
                    sha256: package.sha256.clone(),
                    local_id: declaration.id.clone(),
                    id: package.manifest.qualified_contribution_id(&declaration.id),
                    version: declaration.version.clone(),
                    declaration: declaration.clone(),
                    external_navigation_origins: package
                        .manifest
                        .permissions
                        .external_navigation
                        .iter()
                        .map(|permission| permission.origin.clone())
                        .collect(),
                    http_permissions: package.manifest.permissions.http.clone(),
                    write_permissions: package.manifest.permissions.external_writes.clone(),
                    credential_permissions: package.manifest.permissions.credentials.clone(),
                    providers: package.manifest.permissions.providers.clone(),
                    package_relative_path: package.relative_path.clone(),
                });
            }
        }
        Ok(values)
    }

    async fn prepare_contribution(&self, contribution: &ActiveContribution) -> Result<()> {
        if self.runtime.component(&contribution.sha256).is_some() {
            return Ok(());
        }
        let package = self.store.load(&contribution.package_relative_path)?;
        self.prepare_package(&package, &contribution.telemetry.installation_source)
            .await
    }

    async fn prepare_package(&self, package: &super::ExtensionPackage, source: &str) -> Result<()> {
        let path = package
            .component_path
            .as_ref()
            .context("extension component is missing")?;
        if let Err(error) = self.runtime.validate_component(&package.sha256, path).await {
            telemetry::report_extension(
                &package_telemetry(package, source),
                Stage::Validation,
                crate::failure::OperationFailure::from_error(&error).code,
                FailureState::default(),
            );
            return Err(error);
        }
        Ok(())
    }

    pub async fn detect_clip(&self, repo: &HistoryRepository, clip_id: &str) -> Result<usize> {
        let detectors = self.contributions(repo, ContributionKind::Detector).await?;
        self.detect_representations(repo, clip_id, &detectors, false)
            .await
    }

    pub async fn redetect_clip(&self, repo: &HistoryRepository, clip_id: &str) -> Result<usize> {
        let detectors = self.contributions(repo, ContributionKind::Detector).await?;
        self.detect_representations(repo, clip_id, &detectors, true)
            .await
    }

    async fn detect_representations(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
        detectors: &[ActiveContribution],
        force: bool,
    ) -> Result<usize> {
        if detectors.is_empty() || crate::ai::privacy::restricted(repo, clip_id).await? {
            return Ok(0);
        }
        let settled: HashSet<(String, String, String)> = if force {
            HashSet::new()
        } else {
            sqlx::query_as("SELECT j.representation_id,j.detector_id,j.detector_version FROM content_detection_jobs j JOIN clip_representations r ON r.id=j.representation_id WHERE r.clip_id=? AND j.status IN ('completed','unsupported')")
                .bind(clip_id).fetch_all(&repo.pool).await?.into_iter().collect()
        };
        let detail = repo.detail(clip_id).await?;
        let mut count = 0;
        for representation_detail in detail.representations {
            if representation_detail.storage_kind != "text" {
                continue;
            }
            let unfinished = detectors
                .iter()
                .filter(|contribution| {
                    !settled.contains(&(
                        representation_detail.id.clone(),
                        contribution.id.clone(),
                        contribution.version.clone(),
                    ))
                })
                .collect::<Vec<_>>();
            if unfinished.is_empty() {
                continue;
            }
            let (input, _) = repo
                .source_representation(clip_id, &representation_detail.id)
                .await?;
            if !matches!(input.payload, CapturedPayload::Text(_)) {
                continue;
            }
            for contribution in unfinished {
                if !accepts(&contribution.declaration, &input, None)
                    || payload_bytes(&input) > contribution.declaration.input_limit_bytes
                {
                    self.persist_detection(
                        repo,
                        &representation_detail.id,
                        contribution,
                        Vec::new(),
                        "unsupported",
                    )
                    .await?;
                    count += 1;
                    continue;
                }
                self.prepare_contribution(contribution).await?;
                let facets = self
                    .runtime
                    .detect(
                        &contribution.sha256,
                        &contribution.local_id,
                        representation(input.clone(), contribution.declaration.input_limit_bytes)?,
                    )
                    .await;
                match facets {
                    Ok(facets) => {
                        if facets.len() > 32 {
                            self.failure(
                                repo,
                                contribution,
                                &crate::failure::FailureCode::InvalidOutput.failure().into(),
                                true,
                                Some(Stage::Detection),
                            )
                            .await?;
                            continue;
                        }
                        if let Err(error) = self
                            .persist_detection(
                                repo,
                                &representation_detail.id,
                                contribution,
                                facets,
                                "completed",
                            )
                            .await
                        {
                            telemetry::report_extension(
                                &contribution.telemetry,
                                Stage::Detection,
                                crate::failure::OperationFailure::from_error(&error).code,
                                FailureState::default(),
                            );
                            return Err(error);
                        }
                        self.success(repo, contribution).await?;
                        count += 1;
                    }
                    Err(error)
                        if crate::failure::OperationFailure::from_error(&error).code
                            == crate::failure::FailureCode::UnsupportedInput =>
                    {
                        self.persist_detection(
                            repo,
                            &representation_detail.id,
                            contribution,
                            Vec::new(),
                            "unsupported",
                        )
                        .await?;
                        self.success(repo, contribution).await?;
                        count += 1;
                    }
                    Err(error) => {
                        self.failure(repo, contribution, &error, true, Some(Stage::Detection))
                            .await?;
                    }
                }
            }
        }
        Ok(count)
    }

    pub async fn redetect_history(&self, repo: &HistoryRepository) -> Result<u64> {
        let detectors = self.contributions(repo, ContributionKind::Detector).await?;
        let mut count = 0;
        let mut cursor: Option<(i64, String)> = None;
        loop {
            let rows = self.history_batch(repo, cursor.as_ref()).await?;
            if rows.is_empty() {
                break;
            }
            for (_, id) in &rows {
                let changed = self
                    .detect_representations(repo, id, &detectors, true)
                    .await?;
                if changed > 0 {
                    self.refresh_compact_presentations(repo, id).await?;
                }
                count += changed as u64;
            }
            cursor = rows.last().cloned();
            tokio::task::yield_now().await;
        }
        Ok(count)
    }

    pub async fn redetect_outdated(&self, repo: &HistoryRepository) -> Result<u64> {
        const BATCH_SIZE: i64 = 100;
        let started = Instant::now();
        let detectors = self.contributions(repo, ContributionKind::Detector).await?;
        let mut completed = 0_u64;
        for detector in detectors {
            let mut cursor: Option<(i64, String)> = None;
            loop {
                let rows = Self::outdated_clip_batch(
                    repo,
                    &detector.id,
                    &detector.version,
                    cursor.as_ref(),
                    BATCH_SIZE,
                )
                .await?;
                if rows.is_empty() {
                    break;
                }
                for row in &rows {
                    let clip_id: String = row.get(1);
                    let changed = self
                        .detect_representations(
                            repo,
                            &clip_id,
                            std::slice::from_ref(&detector),
                            false,
                        )
                        .await?;
                    if changed > 0 {
                        self.refresh_compact_presentations(repo, &clip_id).await?;
                        completed += changed as u64;
                    }
                }
                let last = rows.last().context("extension detection batch is empty")?;
                cursor = Some((last.get(0), last.get(1)));
                tokio::task::yield_now().await;
            }
        }
        let elapsed = started.elapsed();
        if cfg!(debug_assertions) || elapsed.as_millis() >= 250 {
            crate::diagnostic!(
                "[PERF] extension-stale-detection count={completed} duration_ms={}",
                elapsed.as_millis()
            );
        }
        Ok(completed)
    }

    async fn outdated_clip_batch(
        repo: &HistoryRepository,
        detector_id: &str,
        detector_version: &str,
        cursor: Option<&(i64, String)>,
        limit: i64,
    ) -> Result<Vec<sqlx::sqlite::SqliteRow>> {
        let mut query = String::from(
            "SELECT DISTINCT c.captured_at,c.id FROM clip_items c \
             JOIN clip_representations r ON r.clip_id=c.id \
             JOIN clip_text_values t ON t.representation_id=r.id \
             WHERE c.lifecycle_state='ready' AND r.lifecycle_state='ready' \
             AND NOT EXISTS(SELECT 1 FROM content_detection_jobs j \
             WHERE j.representation_id=r.id AND j.detector_id=? AND j.detector_version=? \
             AND j.status IN ('completed','unsupported'))",
        );
        if cursor.is_some() {
            query.push_str(" AND (c.captured_at>? OR (c.captured_at=? AND c.id>?))");
        }
        query.push_str(" ORDER BY c.captured_at,c.id LIMIT ?");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(detector_id)
            .bind(detector_version);
        if let Some((captured_at, id)) = cursor {
            query = query.bind(captured_at).bind(captured_at).bind(id);
        }
        Ok(query
            .bind(limit.clamp(1, 100))
            .fetch_all(&repo.pool)
            .await?)
    }

    pub async fn refresh_compact_history(&self, repo: &HistoryRepository) -> Result<u64> {
        let mut count = 0;
        let mut cursor: Option<(i64, String)> = None;
        loop {
            let rows = self.history_batch(repo, cursor.as_ref()).await?;
            if rows.is_empty() {
                break;
            }
            for (_, id) in &rows {
                count += self.refresh_compact_presentations(repo, id).await? as u64;
            }
            cursor = rows.last().cloned();
            tokio::task::yield_now().await;
        }
        Ok(count)
    }

    async fn history_batch(
        &self,
        repo: &HistoryRepository,
        cursor: Option<&(i64, String)>,
    ) -> Result<Vec<(i64, String)>> {
        let mut query =
            String::from("SELECT captured_at,id FROM clip_items WHERE lifecycle_state='ready'");
        if cursor.is_some() {
            query.push_str(" AND (captured_at>? OR (captured_at=? AND id>?))");
        }
        query.push_str(" ORDER BY captured_at,id LIMIT 100");
        let mut query = sqlx::query_as::<_, (i64, String)>(sqlx::AssertSqlSafe(query));
        if let Some((captured_at, id)) = cursor {
            query = query.bind(captured_at).bind(captured_at).bind(id);
        }
        Ok(query.fetch_all(&repo.pool).await?)
    }

    pub async fn refresh_compact_presentations(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
    ) -> Result<bool> {
        sqlx::query("DELETE FROM content_compact_presentations WHERE clip_id=?")
            .bind(clip_id)
            .execute(&repo.pool)
            .await?;
        let view_set = crate::contributions::views(repo, self, clip_id).await?;
        let Some(primary_view) = view_set
            .views
            .iter()
            .find(|view| view.id == view_set.primary_view_id)
        else {
            return Ok(false);
        };
        if primary_view.renderer_id.starts_with("builtin.") {
            let model = CompactPresentation {
                leading: crate::contributions::history_leading_for_view(
                    primary_view,
                    &view_set.facets,
                ),
                title: None,
                subtitle: None,
                badge: primary_view.facet_id.as_ref().and_then(|facet_id| {
                    view_set
                        .facets
                        .iter()
                        .find(|facet| {
                            facet.id == *facet_id
                                && facet.source_representation_id == primary_view.source_id
                        })
                        .map(|facet| facet.display_name.clone())
                }),
                accessibility_label: format!("{} view", primary_view.label),
            };
            let model_json = serde_json::to_string(&model)?;
            sqlx::query("INSERT INTO content_compact_presentations(clip_id,source_representation_id,renderer_id,renderer_version,facet_id,model_json,updated_at) VALUES(?,?,?,?,?,?,?)")
                .bind(clip_id)
                .bind(&primary_view.source_id)
                .bind(&primary_view.renderer_id)
                .bind("1")
                .bind(primary_view.facet_id.as_deref().unwrap_or_default())
                .bind(model_json)
                .bind(now_ms())
                .execute(&repo.pool)
                .await?;
            return Ok(true);
        }
        let renderers = self.contributions(repo, ContributionKind::Renderer).await?;
        let Some(contribution) = renderers
            .into_iter()
            .find(|renderer| renderer.id == primary_view.renderer_id)
        else {
            return Ok(false);
        };
        if contribution.declaration.execution != ExecutionClass::Local {
            return Ok(false);
        }
        let has_package_icon = contribution.declaration.icon_assets.is_some()
            || contribution.declaration.icon_asset.is_some();
        let (input, _) = repo
            .source_representation(clip_id, &primary_view.source_id)
            .await?;
        if payload_bytes(&input) > contribution.declaration.input_limit_bytes {
            return Ok(false);
        }
        let facet = primary_view.facet_id.as_ref().and_then(|facet_id| {
            view_set.facets.iter().find(|facet| {
                facet.id == *facet_id && facet.source_representation_id == primary_view.source_id
            })
        });
        let declared_host_icon = contribution
            .declaration
            .icon
            .as_ref()
            .map(|name| LeadingVisual::HostIcon { name: name.clone() });
        let mut model = if contribution
            .declaration
            .surfaces
            .contains(&RenderSurface::Compact)
        {
            self.prepare_contribution(&contribution).await?;
            let model = self
                .runtime
                .render_compact(
                    &contribution.sha256,
                    &contribution.local_id,
                    representation(input.clone(), contribution.declaration.input_limit_bytes)?,
                    facet.cloned().map(|facet| super::ExtensionFacet {
                        id: facet.id,
                        payload_json: serde_json::to_string(&facet.payload).unwrap_or_default(),
                    }),
                )
                .await;
            match model {
                Ok(model) => match validate_compact(model, &input).map_err(|_| {
                    anyhow::Error::from(crate::failure::FailureCode::InvalidOutput.failure())
                }) {
                    Ok(model) => model,
                    Err(error) => {
                        telemetry::report_extension(
                            &contribution.telemetry,
                            Stage::CompactRendering,
                            crate::failure::OperationFailure::from_error(&error).code,
                            FailureState::default(),
                        );
                        return Err(error);
                    }
                },
                Err(error) => {
                    self.failure(
                        repo,
                        &contribution,
                        &error,
                        true,
                        Some(Stage::CompactRendering),
                    )
                    .await?;
                    return Ok(false);
                }
            }
        } else {
            CompactPresentation {
                leading: declared_host_icon.clone().unwrap_or(LeadingVisual::None),
                title: None,
                subtitle: None,
                badge: None,
                accessibility_label: format!("{} view", contribution.declaration.display_name),
            }
        };
        apply_declared_compact_leading(&mut model, declared_host_icon, has_package_icon);
        if matches!(model.leading, LeadingVisual::None)
            && model.title.is_none()
            && !has_package_icon
        {
            return Ok(false);
        }
        let model_json = serde_json::to_string(&model)?;
        if model_json.len() > 2048 {
            bail!("extension compact presentation exceeds 2 KiB");
        }
        sqlx::query("INSERT INTO content_compact_presentations(clip_id,source_representation_id,renderer_id,renderer_version,facet_id,model_json,updated_at) VALUES(?,?,?,?,?,?,?)")
            .bind(clip_id)
            .bind(&primary_view.source_id)
            .bind(&contribution.id)
            .bind(&contribution.version)
            .bind(primary_view.facet_id.as_deref().unwrap_or_default())
            .bind(model_json)
            .bind(now_ms())
            .execute(&repo.pool)
            .await?;
        self.success(repo, &contribution).await?;
        Ok(true)
    }

    pub async fn transformer_descriptors_for(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
        preferred_source_id: &str,
    ) -> Result<Vec<crate::contributions::transformer::TransformerDescriptor>> {
        let detail = repo.detail(clip_id).await?;
        let inventory = format_inventory(&detail.representations);
        let mut candidates = detail.representations.iter().collect::<Vec<_>>();
        candidates.sort_by_key(|item| {
            (
                item.id != preferred_source_id,
                item.capture_priority,
                item.ordinal,
            )
        });
        let mut descriptors = Vec::new();
        for item in self
            .contributions(repo, ContributionKind::Transformer)
            .await?
        {
            let mut sources = Vec::new();
            for candidate in &candidates {
                if candidate.byte_length < 0
                    || candidate.byte_length as usize > item.declaration.input_limit_bytes
                {
                    continue;
                }
                let (source, _) = repo.source_representation(clip_id, &candidate.id).await?;
                if accepts(&item.declaration, &source, None) {
                    sources.push((candidate.id.clone(), source));
                }
            }
            let Some((selected_source_id, _)) = sources.first() else {
                continue;
            };
            let selected_source_id = selected_source_id.clone();
            let settings = self.package_settings(repo, &item.package_id).await?;
            let context_json = serde_json::json!({
                "origin": "selection",
                "settings": settings,
                "formats": inventory,
            })
            .to_string();
            let mut setup_availability = std::collections::BTreeMap::new();
            for setup in &item.declaration.setups {
                let decision = self
                    .assess_transform_sources(&item, &sources, &context_json, &setup.parameters)
                    .await?;
                setup_availability.insert(setup.id.clone(), decision);
            }
            for row in sqlx::query("SELECT id,parameters_json FROM extension_transform_setups WHERE package_id=? AND transformer_id=?")
                .bind(&item.package_id).bind(&item.id).fetch_all(&repo.pool).await? {
                let parameters: serde_json::Value = serde_json::from_str(&row.get::<String, _>(1))?;
                let decision = self.assess_transform_sources(&item, &sources, &context_json, &parameters).await?;
                setup_availability.insert(format!("saved:{}", row.get::<String, _>(0)), decision);
            }
            let custom_availability = self
                .assess_transform_sources(&item, &sources, &context_json, &serde_json::json!({}))
                .await?;
            if custom_availability.state == "hidden"
                && setup_availability
                    .values()
                    .all(|value| value.state == "hidden")
            {
                continue;
            }
            let consent_required = self.consent_required(repo, &item).await?;
            let (icon_svg, icon_svg_dark) = self.contribution_icons(&item);
            descriptors.push(crate::contributions::transformer::TransformerDescriptor {
                id: item.id,
                source_id: selected_source_id,
                package_id: item.package_id.clone(),
                version: item.version,
                label: item.declaration.display_name,
                icon: item.declaration.icon,
                icon_svg,
                icon_svg_dark,
                icon_scale: item.declaration.icon_scale,
                parameter_schema: item.declaration.parameter_schema,
                parameter_ui: item.declaration.parameter_ui,
                setup_selector_parameter: item.declaration.setup_selector_parameter,
                package_label: item.package_label,
                input_limit_bytes: item.declaration.input_limit_bytes,
                timeout_ms: if item.declaration.execution == ExecutionClass::CapabilityBacked {
                    125_000
                } else {
                    500
                },
                execution: execution_name(item.declaration.execution).into(),
                consent_required,
                http_origins: item
                    .http_permissions
                    .iter()
                    .map(|value| value.origin.clone())
                    .collect(),
                providers: item.providers.clone(),
                setups: item.declaration.setups,
                default_view: item.declaration.default_view,
                result_controls: item.declaration.result_controls,
                provider_available: providers_available(repo, &item.providers).await?,
                setup_availability,
                custom_availability,
            });
        }
        Ok(descriptors)
    }

    async fn assess_transform_sources(
        &self,
        item: &ActiveContribution,
        sources: &[(String, CapturedRepresentation)],
        context_json: &str,
        parameters: &serde_json::Value,
    ) -> Result<crate::contributions::transformer::OperationAvailabilityDescriptor> {
        use crate::contributions::transformer::OperationAvailabilityDescriptor;
        for (source_id, source) in sources {
            self.prepare_contribution(item).await?;
            let decision = self
                .runtime
                .assess(
                    &item.sha256,
                    &item.local_id,
                    representation(source.clone(), item.declaration.input_limit_bytes)?,
                    context_json.to_owned(),
                    parameters.to_string(),
                )
                .await;
            let (state, reason) = match decision {
                Ok(super::OperationAvailability::Hidden) => continue,
                Ok(super::OperationAvailability::Ready) => ("ready", None),
                Ok(super::OperationAvailability::Disabled(reason)) => {
                    ("disabled", Some(reason.chars().take(120).collect()))
                }
                Err(_) => ("disabled", Some("Availability check failed".into())),
            };
            return Ok(OperationAvailabilityDescriptor {
                state: state.into(),
                reason,
                source_id: Some(source_id.clone()),
            });
        }
        Ok(OperationAvailabilityDescriptor {
            state: "hidden".into(),
            reason: None,
            source_id: None,
        })
    }

    pub async fn list_transform_setups(
        &self,
        repo: &HistoryRepository,
    ) -> Result<Vec<super::SavedTransformSetup>> {
        let active = self
            .contributions(repo, ContributionKind::Transformer)
            .await?;
        let rows = sqlx::query("SELECT id,package_id,transformer_id,label,parameters_json,default_view,revision FROM extension_transform_setups ORDER BY updated_at DESC,id")
            .fetch_all(&repo.pool).await?;
        rows.into_iter()
            .map(|row| {
                let package_id: String = row.get(1);
                let transformer_id: String = row.get(2);
                let parameters: serde_json::Value = serde_json::from_str(&row.get::<String, _>(4))?;
                let available = active
                    .iter()
                    .find(|item| item.package_id == package_id && item.id == transformer_id)
                    .is_some_and(|item| {
                        super::parameters::normalize(
                            &item.declaration.parameter_schema,
                            &item.declaration.parameter_ui,
                            &parameters,
                        )
                        .is_ok()
                    });
                Ok(super::SavedTransformSetup {
                    id: row.get(0),
                    package_id,
                    transformer_id,
                    label: row.get(3),
                    parameters,
                    default_view: row.get(5),
                    revision: row.get(6),
                    available,
                })
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn save_transform_setup(
        &self,
        repo: &HistoryRepository,
        id: Option<&str>,
        expected_revision: Option<i64>,
        transformer_id: &str,
        label: &str,
        parameters: serde_json::Value,
        default_view: &str,
    ) -> Result<super::SavedTransformSetup> {
        if label.trim().is_empty()
            || label.len() > 80
            || !matches!(default_view, "result_only" | "compare")
        {
            bail!("transform setup label or view is invalid");
        }
        let transformer = self
            .contributions(repo, ContributionKind::Transformer)
            .await?
            .into_iter()
            .find(|item| item.id == transformer_id)
            .context("extension transformer is unavailable")?;
        let parameters = super::parameters::normalize(
            &transformer.declaration.parameter_schema,
            &transformer.declaration.parameter_ui,
            &parameters,
        )?;
        let parameters_json = serde_json::to_string(&parameters)?;
        if parameters_json.len() > 16_384 {
            bail!("transform setup parameters exceed 16 KiB");
        }
        let now = now_ms();
        let mut tx = repo.pool.begin().await?;
        let (id, revision) = if let Some(id) = id {
            let revision = expected_revision.context("transform setup revision is required")?;
            let changed = sqlx::query("UPDATE extension_transform_setups SET label=?,parameters_json=?,default_view=?,revision=revision+1,updated_at=? WHERE id=? AND package_id=? AND transformer_id=? AND revision=?")
                .bind(label.trim()).bind(&parameters_json).bind(default_view).bind(now).bind(id)
                .bind(&transformer.package_id).bind(transformer_id).bind(revision)
                .execute(&mut *tx).await?.rows_affected();
            if changed != 1 {
                bail!("transform setup changed or is unavailable");
            }
            (id.to_owned(), revision + 1)
        } else {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM extension_transform_setups WHERE package_id=?",
            )
            .bind(&transformer.package_id)
            .fetch_one(&mut *tx)
            .await?;
            if count >= 64 {
                bail!("extension already has 64 saved setups");
            }
            let id = new_id();
            sqlx::query("INSERT INTO extension_transform_setups(id,package_id,transformer_id,label,parameters_json,default_view,revision,created_at,updated_at) VALUES(?,?,?,?,?,?,1,?,?)")
                .bind(&id).bind(&transformer.package_id).bind(transformer_id).bind(label.trim())
                .bind(&parameters_json).bind(default_view).bind(now).bind(now)
                .execute(&mut *tx).await?;
            (id, 1)
        };
        sqlx::query("UPDATE extension_automation_rules SET parameters_json=?,setup_label=?,default_view=?,reason_code=NULL,revision=revision+1,updated_at=? WHERE package_id=? AND setup_kind='saved' AND setup_ref=?")
            .bind(&parameters_json).bind(setup_display_label(&transformer.declaration.display_name,label.trim())).bind(default_view).bind(now).bind(&transformer.package_id).bind(&id).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO extension_package_revisions(package_id,configuration_revision,updated_at) VALUES(?,1,?) ON CONFLICT(package_id) DO UPDATE SET configuration_revision=configuration_revision+1,updated_at=excluded.updated_at")
            .bind(&transformer.package_id).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(super::SavedTransformSetup {
            id,
            package_id: transformer.package_id,
            transformer_id: transformer_id.into(),
            label: label.trim().into(),
            parameters,
            default_view: default_view.into(),
            revision,
            available: true,
        })
    }

    pub async fn delete_transform_setup(&self, repo: &HistoryRepository, id: &str) -> Result<()> {
        let mut tx = repo.pool.begin().await?;
        let package_id: Option<String> =
            sqlx::query_scalar("SELECT package_id FROM extension_transform_setups WHERE id=?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        sqlx::query("UPDATE extension_automation_rules SET enabled=0,reason_code='setup_deleted',revision=revision+1,updated_at=? WHERE setup_kind='saved' AND setup_ref=?")
            .bind(now_ms()).bind(id).execute(&mut *tx).await?;
        sqlx::query("UPDATE extension_jobs SET status='cancelled',reason_code='automation_rule_disabled',claim_generation=claim_generation+1,completed_at=?,updated_at=? WHERE EXISTS(SELECT 1 FROM extension_automation_rules r WHERE r.package_id=extension_jobs.package_id AND r.rule_id=extension_jobs.automation_rule_id AND r.setup_kind='saved' AND r.setup_ref=?) AND status IN ('pending','running','waiting_provider','waiting_write_review') AND NOT EXISTS(SELECT 1 FROM extension_jobs_with_enabled_automation a WHERE a.job_id=extension_jobs.id)")
            .bind(now_ms()).bind(now_ms()).bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM extension_transform_setups WHERE id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if let Some(package_id) = package_id {
            sqlx::query("UPDATE extension_package_revisions SET configuration_revision=configuration_revision+1,updated_at=? WHERE package_id=?").bind(now_ms()).bind(package_id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn renderer_descriptors(
        &self,
        repo: &HistoryRepository,
    ) -> Result<Vec<crate::contributions::RendererDescriptor>> {
        Ok(self
            .contributions(repo, ContributionKind::Renderer)
            .await?
            .into_iter()
            .map(|item| crate::contributions::RendererDescriptor {
                id: item.id,
                version: item.version,
                display_name: item.declaration.display_name,
                purpose: purpose_name(item.declaration.purpose).into(),
                surfaces: item
                    .declaration
                    .surfaces
                    .iter()
                    .map(|surface| surface_name(*surface).into())
                    .collect(),
                trusted_html: false,
            })
            .collect())
    }

    pub async fn context_actions(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
        source_id: &str,
        facet_id: Option<&str>,
    ) -> Result<Vec<ContextActionDescriptor>> {
        let detail = repo.detail(clip_id).await?;
        let mut sources = Vec::with_capacity(detail.representations.len());
        for representation_detail in &detail.representations {
            let (source, _) = repo
                .source_representation(clip_id, &representation_detail.id)
                .await?;
            sources.push((
                representation_detail.id.clone(),
                representation_detail.capture_priority,
                representation_detail.ordinal,
                source,
            ));
        }
        let shortcuts = self.action_shortcuts(repo).await?;
        let facets = crate::contributions::facets(repo, clip_id).await?;
        let mut actions = Vec::new();
        for item in self.contributions(repo, ContributionKind::Action).await? {
            let Some((selected_source_id, source, selected_facet_id)) =
                select_action_source(&item.declaration, source_id, facet_id, &sources, &facets)
            else {
                continue;
            };
            let facet = selected_facet_id.as_deref().and_then(|selected_facet_id| {
                facets
                    .iter()
                    .find(|facet| {
                        facet.id == selected_facet_id
                            && facet.source_representation_id == selected_source_id
                    })
                    .cloned()
            });
            let state = self
                .action_state(repo, &item, &source, facet.clone())
                .await?;
            if state == ExtensionActionState::Hidden {
                continue;
            }
            let (available, unavailable_reason) = match state {
                ExtensionActionState::Enabled => (true, None),
                ExtensionActionState::Disabled(reason) => (false, Some(reason)),
                ExtensionActionState::Hidden => unreachable!(),
            };
            let consent_required = self.consent_required(repo, &item).await?;
            let (icon_svg, icon_svg_dark) = self.contribution_icons(&item);
            actions.push(ContextActionDescriptor {
                shortcut: shortcuts.get(&item.id).cloned(),
                id: item.id,
                package_id: item.package_id,
                source_id: Some(selected_source_id),
                facet_id: selected_facet_id,
                label: item.declaration.display_name,
                icon: item.declaration.icon,
                icon_svg,
                icon_svg_dark,
                icon_scale: item.declaration.icon_scale,
                placements: item
                    .declaration
                    .placements
                    .iter()
                    .map(|placement| match placement {
                        super::ActionPlacement::PreviewToolbar => "preview_toolbar".into(),
                        super::ActionPlacement::ActionMenu => "action_menu".into(),
                    })
                    .collect(),
                effects: item
                    .declaration
                    .effects
                    .into_iter()
                    .map(action_effect_name)
                    .map(str::to_string)
                    .collect(),
                execution: execution_name(item.declaration.execution).into(),
                available,
                unavailable_reason,
                parameter_schema: item.declaration.parameter_schema,
                consent_required,
                external_navigation_origins: item.external_navigation_origins,
                http_origins: item
                    .http_permissions
                    .iter()
                    .map(|value| value.origin.clone())
                    .collect(),
                providers: item.providers,
            });
        }
        actions.sort_by(|left, right| left.label.cmp(&right.label).then(left.id.cmp(&right.id)));
        Ok(actions)
    }

    pub async fn action_catalog(
        &self,
        repo: &HistoryRepository,
    ) -> Result<Vec<ContextActionDescriptor>> {
        let shortcuts = self.action_shortcuts(repo).await?;
        let mut actions: Vec<_> = self
            .contributions(repo, ContributionKind::Action)
            .await?
            .into_iter()
            .map(|item| {
                let available = true;
                let (icon_svg, icon_svg_dark) = self.contribution_icons(&item);
                ContextActionDescriptor {
                    shortcut: shortcuts.get(&item.id).cloned(),
                    id: item.id,
                    package_id: item.package_id,
                    source_id: None,
                    facet_id: None,
                    label: item.declaration.display_name,
                    icon: item.declaration.icon,
                    icon_svg,
                    icon_svg_dark,
                    icon_scale: item.declaration.icon_scale,
                    placements: item
                        .declaration
                        .placements
                        .iter()
                        .map(|placement| match placement {
                            super::ActionPlacement::PreviewToolbar => "preview_toolbar".into(),
                            super::ActionPlacement::ActionMenu => "action_menu".into(),
                        })
                        .collect(),
                    effects: item
                        .declaration
                        .effects
                        .into_iter()
                        .map(action_effect_name)
                        .map(str::to_string)
                        .collect(),
                    execution: execution_name(item.declaration.execution).into(),
                    available,
                    unavailable_reason: None,
                    parameter_schema: item.declaration.parameter_schema,
                    consent_required: false,
                    external_navigation_origins: item.external_navigation_origins,
                    http_origins: item
                        .http_permissions
                        .iter()
                        .map(|value| value.origin.clone())
                        .collect(),
                    providers: item.providers,
                }
            })
            .collect();
        actions.sort_by(|left, right| {
            left.package_id
                .cmp(&right.package_id)
                .then(left.label.cmp(&right.label))
        });
        Ok(actions)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_action(
        &self,
        repo: &HistoryRepository,
        action_id: &str,
        clip_id: &str,
        source_id: &str,
        facet_id: Option<&str>,
        parameters: serde_json::Value,
        invocation_token: Option<&str>,
    ) -> Result<ActionOutcome> {
        if !parameters.is_object() {
            return Err(crate::failure::FailureCode::InvalidParameters
                .failure()
                .into());
        }
        let (source, _) = repo
            .source_representation(clip_id, source_id)
            .await
            .map_err(|_| crate::failure::FailureCode::StaleContext.failure())?;
        let contribution = self
            .contributions(repo, ContributionKind::Action)
            .await?
            .into_iter()
            .find(|item| item.id == action_id && accepts(&item.declaration, &source, facet_id))
            .ok_or_else(|| crate::failure::FailureCode::UnsupportedInput.failure())?;
        super::manifest::validate_parameters(
            &contribution.declaration.parameter_schema,
            &parameters,
        )
        .map_err(|_| crate::failure::FailureCode::InvalidParameters.failure())?;
        if contribution.declaration.execution == ExecutionClass::CapabilityBacked
            || contribution.declaration.effects.iter().any(|effect| {
                matches!(
                    effect,
                    ActionEffect::OpenHttpsUrl
                        | ActionEffect::OpenDialog
                        | ActionEffect::ComposeEmail
                        | ActionEffect::DialPhone
                )
            })
        {
            self.consume_invocation(
                &contribution,
                action_id,
                clip_id,
                source_id,
                facet_id,
                invocation_token
                    .ok_or_else(|| crate::failure::FailureCode::PermissionRequired.failure())?,
            )
            .map_err(|_| crate::failure::FailureCode::PermissionRequired.failure())?;
        }
        let facet = self
            .action_facet(repo, clip_id, source_id, facet_id)
            .await?;
        match self
            .action_state(repo, &contribution, &source, facet.clone())
            .await?
        {
            ExtensionActionState::Enabled => {}
            ExtensionActionState::Hidden => {
                return Err(crate::failure::FailureCode::UnsupportedInput
                    .failure()
                    .into())
            }
            ExtensionActionState::Disabled(_) => {
                return Err(crate::failure::FailureCode::ExtensionFailed
                    .failure()
                    .into());
            }
        }
        let outcome = match contribution
            .declaration
            .handler
            .clone()
            .context("action handler is missing")?
        {
            ActionHandler::Dialog => ActionOutcome::OpenDialog,
            ActionHandler::ComposeEmail {
                facet_value_pointer,
            } => ActionOutcome::ComposeEmail(facet_string_value(
                facet.as_ref(),
                &facet_value_pointer,
            )?),
            ActionHandler::DialPhone {
                facet_value_pointer,
            } => {
                ActionOutcome::DialPhone(facet_string_value(facet.as_ref(), &facet_value_pointer)?)
            }
            ActionHandler::Guest => {
                self.prepare_contribution(&contribution).await?;
                let broker =
                    if contribution.declaration.execution == ExecutionClass::CapabilityBacked {
                        Some(self.runtime_broker_context(repo, &contribution).await?)
                    } else {
                        None
                    };
                let result = self
                    .runtime
                    .run_action(
                        &contribution.sha256,
                        &contribution.local_id,
                        representation(source, contribution.declaration.input_limit_bytes)?,
                        facet.map(|facet| super::ExtensionFacet {
                            id: facet.id,
                            payload_json: serde_json::to_string(&facet.payload).unwrap_or_default(),
                        }),
                        serde_json::to_string(&parameters)?,
                        broker,
                    )
                    .await;
                match result {
                    Ok(result) => action_outcome(result),
                    Err(error) => {
                        self.failure(repo, &contribution, &error, true, Some(Stage::Execution))
                            .await?;
                        return Err(error);
                    }
                }
            }
        };
        if validate_action_outcome(&contribution, &outcome).is_err() {
            let error = crate::failure::FailureCode::InvalidOutput.failure().into();
            telemetry::report_extension(
                &contribution.telemetry,
                Stage::Execution,
                crate::failure::FailureCode::InvalidOutput,
                FailureState::default(),
            );
            return Err(error);
        }
        if matches!(outcome, ActionOutcome::OpenDialog) {
            let key = dialog_authorization_key(action_id, clip_id, source_id, facet_id);
            let mut authorizations = self
                .dialog_authorizations
                .lock()
                .expect("extension dialog authorization store poisoned");
            authorizations.retain(|_, expires_at| *expires_at > now_ms());
            authorizations.insert(key, now_ms() + 30_000);
        }
        self.success(repo, &contribution).await?;
        Ok(outcome)
    }

    pub async fn grant_action_permissions(
        &self,
        repo: &HistoryRepository,
        action_id: &str,
    ) -> Result<()> {
        let contribution = self
            .contributions(repo, ContributionKind::Action)
            .await?
            .into_iter()
            .find(|item| item.id == action_id)
            .context("extension action is not installed and enabled")?;
        let package_permissions = self
            .store
            .load(&contribution.package_relative_path)?
            .manifest
            .permissions;
        if contribution.external_navigation_origins.is_empty()
            && contribution.http_permissions.is_empty()
            && contribution.write_permissions.is_empty()
            && contribution.providers.is_empty()
            && !package_permissions.source_application
            && !package_permissions.package_state
        {
            bail!("extension action has no grantable external-data permission");
        }
        let mut transaction = repo.pool.begin().await?;
        for origin in &contribution.external_navigation_origins {
            sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?, 'external_navigation', ?, ?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                .bind(&contribution.extension_id)
                .bind(&contribution.sha256)
                .bind(origin)
                .bind(now_ms())
                .execute(&mut *transaction)
                .await?;
        }
        for permission in &contribution.http_permissions {
            sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?, 'http', ?, ?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                .bind(&contribution.extension_id)
                .bind(&contribution.sha256)
                .bind(&permission.origin)
                .bind(now_ms())
                .execute(&mut *transaction)
                .await?;
        }
        for permission in &contribution.write_permissions {
            sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?, 'external_write', ?, ?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                .bind(&contribution.extension_id).bind(&contribution.sha256).bind(&permission.origin).bind(now_ms())
                .execute(&mut *transaction).await?;
        }
        for provider in &contribution.providers {
            sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?, 'provider', ?, ?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                .bind(&contribution.extension_id)
                .bind(&contribution.sha256)
                .bind(provider)
                .bind(now_ms())
                .execute(&mut *transaction)
                .await?;
        }
        for (required, kind, value) in [
            (
                package_permissions.source_application,
                "source_application",
                "normalized",
            ),
            (
                package_permissions.package_state,
                "package_state",
                "declared",
            ),
        ] {
            if required {
                sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?,?,?,?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                    .bind(&contribution.extension_id).bind(&contribution.sha256).bind(kind).bind(value).bind(now_ms())
                    .execute(&mut *transaction).await?;
            }
        }
        sqlx::query("INSERT INTO extension_package_revisions(package_id,grant_revision,updated_at) VALUES(?,1,?) ON CONFLICT(package_id) DO UPDATE SET grant_revision=extension_package_revisions.grant_revision+1,updated_at=excluded.updated_at")
            .bind(&contribution.package_id).bind(now_ms()).execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn issue_action_invocation(
        &self,
        repo: &HistoryRepository,
        action_id: &str,
        clip_id: &str,
        source_id: &str,
        facet_id: Option<&str>,
    ) -> Result<ActionInvocation> {
        let (source, _) = repo.source_representation(clip_id, source_id).await?;
        let contribution = self
            .contributions(repo, ContributionKind::Action)
            .await?
            .into_iter()
            .find(|item| item.id == action_id && accepts(&item.declaration, &source, facet_id))
            .context("contextual action is not available for this representation")?;
        if self.consent_required(repo, &contribution).await? {
            return Err(crate::failure::FailureCode::PermissionRequired
                .failure()
                .into());
        }
        let facet = self
            .action_facet(repo, clip_id, source_id, facet_id)
            .await?;
        match self
            .action_state(repo, &contribution, &source, facet)
            .await?
        {
            ExtensionActionState::Enabled => {}
            ExtensionActionState::Hidden => bail!("extension action is hidden for this clip"),
            ExtensionActionState::Disabled(reason) => {
                bail!("extension action is disabled: {reason}")
            }
        }
        let token = uuid::Uuid::now_v7().to_string();
        let expires_at = now_ms() + 30_000;
        let mut invocations = self
            .invocations
            .lock()
            .expect("extension invocation store poisoned");
        invocations.retain(|_, invocation| invocation.expires_at > now_ms());
        invocations.insert(
            token.clone(),
            PendingInvocation {
                package_sha256: contribution.sha256,
                action_id: action_id.into(),
                clip_id: clip_id.into(),
                source_id: source_id.into(),
                facet_id: facet_id.map(str::to_string),
                expires_at,
            },
        );
        Ok(ActionInvocation { token, expires_at })
    }

    pub async fn grant_transformer_permissions(
        &self,
        repo: &HistoryRepository,
        transformer_id: &str,
    ) -> Result<()> {
        let contribution = self
            .contributions(repo, ContributionKind::Transformer)
            .await?
            .into_iter()
            .find(|item| item.id == transformer_id)
            .context("extension transformer is not installed and enabled")?;
        let package_permissions = self
            .store
            .load(&contribution.package_relative_path)?
            .manifest
            .permissions;
        let mut transaction = repo.pool.begin().await?;
        for permission in &contribution.http_permissions {
            sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?, 'http', ?, ?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                .bind(&contribution.extension_id).bind(&contribution.sha256).bind(&permission.origin).bind(now_ms())
                .execute(&mut *transaction).await?;
        }
        for permission in &contribution.write_permissions {
            sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?, 'external_write', ?, ?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                .bind(&contribution.extension_id).bind(&contribution.sha256).bind(&permission.origin).bind(now_ms())
                .execute(&mut *transaction).await?;
        }
        for provider in &contribution.providers {
            sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?, 'provider', ?, ?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                .bind(&contribution.extension_id).bind(&contribution.sha256).bind(provider).bind(now_ms())
                .execute(&mut *transaction).await?;
        }
        for (required, kind, value) in [
            (
                package_permissions.source_application,
                "source_application",
                "normalized",
            ),
            (
                package_permissions.package_state,
                "package_state",
                "declared",
            ),
        ] {
            if required {
                sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?,?,?,?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                    .bind(&contribution.extension_id).bind(&contribution.sha256).bind(kind).bind(value).bind(now_ms())
                    .execute(&mut *transaction).await?;
            }
        }
        sqlx::query("INSERT INTO extension_package_revisions(package_id,grant_revision,updated_at) VALUES(?,1,?) ON CONFLICT(package_id) DO UPDATE SET grant_revision=extension_package_revisions.grant_revision+1,updated_at=excluded.updated_at")
            .bind(&contribution.package_id).bind(now_ms()).execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn issue_transformer_invocation(
        &self,
        repo: &HistoryRepository,
        transformer_id: &str,
        clip_id: &str,
        source_id: &str,
    ) -> Result<ActionInvocation> {
        let (source, _) = repo.source_representation(clip_id, source_id).await?;
        let contribution = self
            .contributions(repo, ContributionKind::Transformer)
            .await?
            .into_iter()
            .find(|item| item.id == transformer_id && accepts(&item.declaration, &source, None))
            .context("extension transformer is not available for this representation")?;
        if contribution.declaration.execution != ExecutionClass::CapabilityBacked {
            bail!("local transformers do not require invocation tokens");
        }
        if self.consent_required(repo, &contribution).await? {
            return Err(crate::failure::FailureCode::PermissionRequired
                .failure()
                .into());
        }
        if !providers_available(repo, &contribution.providers).await? {
            bail!("required model provider is not configured");
        }
        let token = uuid::Uuid::now_v7().to_string();
        let expires_at = now_ms() + 30_000;
        self.invocations
            .lock()
            .expect("extension invocation store poisoned")
            .insert(
                token.clone(),
                PendingInvocation {
                    package_sha256: contribution.sha256,
                    action_id: transformer_id.into(),
                    clip_id: clip_id.into(),
                    source_id: source_id.into(),
                    facet_id: None,
                    expires_at,
                },
            );
        Ok(ActionInvocation { token, expires_at })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn begin_custom_view(
        &self,
        repo: &HistoryRepository,
        renderer_id: &str,
        clip_id: &str,
        source_id: &str,
        facet_id: Option<&str>,
        surface: UiSurface,
        theme: &str,
        locale: &str,
    ) -> Result<CustomViewSession> {
        if !matches!(theme, "light" | "dark") {
            bail!("custom extension view theme is invalid");
        }
        if locale.is_empty()
            || locale.len() > 35
            || !locale
                .bytes()
                .all(|value| value.is_ascii_alphanumeric() || matches!(value, b'-' | b'_'))
        {
            bail!("custom extension view locale is invalid");
        }
        let (source, _) = repo.source_representation(clip_id, source_id).await?;
        let contribution = self
            .contributions(repo, ContributionKind::Renderer)
            .await?
            .into_iter()
            .chain(self.contributions(repo, ContributionKind::Action).await?)
            .find(|item| {
                item.id == renderer_id
                    && accepts(&item.declaration, &source, facet_id)
                    && item.declaration.ui_surfaces.contains(&surface)
                    && (item.declaration.kind == ContributionKind::Renderer
                        || (surface == UiSurface::Dialog
                            && matches!(item.declaration.handler, Some(ActionHandler::Dialog))))
            })
            .context("custom extension detail view is unavailable")?;
        let telemetry_context = contribution.telemetry.clone();
        let result = async {
        if contribution.declaration.kind == ContributionKind::Action {
            let key = dialog_authorization_key(renderer_id, clip_id, source_id, facet_id);
            let expires_at = self
                .dialog_authorizations
                .lock()
                .expect("extension dialog authorization store poisoned")
                .remove(&key)
                .ok_or_else(|| crate::failure::FailureCode::PermissionRequired.failure())?;
            if expires_at <= now_ms() {
                return Err(crate::failure::FailureCode::StaleContext.failure().into());
            }
        }
        let entry = contribution
            .declaration
            .ui_entry
            .as_deref()
            .context("custom extension view has no entrypoint")?;
        let settings = self
            .package_settings(repo, &contribution.package_id)
            .await?;
        let credentials = self
            .credential_status(repo, &contribution.package_id)
            .await?;
        let token = uuid::Uuid::now_v7().to_string();
        let label = format!("extension-{}", uuid::Uuid::now_v7());
        let entry_url = format!("clipsx-extension://localhost/{token}/{entry}");
        let mut sessions = self
            .custom_views
            .lock()
            .expect("extension custom view store poisoned");
        sessions.retain(|_, session| session.expires_at > now_ms());
        sessions.insert(
            token.clone(),
            PendingCustomView {
                telemetry: contribution.telemetry.clone(),
                label: label.clone(),
                package_relative_path: contribution.package_relative_path,
                extension_id: contribution.extension_id,
                package_id: contribution.package_id,
                package_sha256: contribution.sha256,
                clip_id: clip_id.into(),
                effects: contribution.declaration.effects,
                http_permissions: contribution.http_permissions,
                credential_permissions: contribution.credential_permissions,
                external_navigation_origins: contribution.external_navigation_origins,
                providers: contribution.providers,
                // Preview detail views must not take focus merely by loading.
                // Explicit dialogs receive focus after their UI reports ready.
                focus_on_ready: surface == UiSurface::Dialog,
                context_script: format!(
                    "window.ClipsX={{context:Object.freeze({})}};",
                    serde_json::to_string(&json!({
                        "representation": {
                            "formatKey": source.format_key,
                            "mimeType": source.canonical_mime_type,
                            "storageKind": match &source.payload {
                                CapturedPayload::Text(_) => "text",
                                CapturedPayload::Binary(_) => "binary_asset",
                                CapturedPayload::Files(_) => "file_list",
                            },
                            "text": match &source.payload {
                                CapturedPayload::Text(value) => Some(value.as_str()),
                                _ => None,
                            },
                        },
                        "facetId": facet_id,
                        "settings": settings,
                        "credentials": credentials,
                        "surface": match surface { UiSurface::Detail => "detail", UiSurface::Dialog => "dialog" },
                        "theme": theme,
                        "locale": locale,
                    }))?
                )
                + &format!(r#"const __clipsxInvoke=window.__TAURI_INTERNALS__?.invoke;const __clipsxSend=(request)=>typeof __clipsxInvoke==='function'?__clipsxInvoke('extension_bridge',{{token:'{token}',request}}):Promise.reject(new Error('The ClipsX extension bridge is unavailable.'));window.ClipsX.ready=()=>__clipsxSend({{kind:'view_ready'}});window.ClipsX.https=(request)=>__clipsxSend({{kind:'https',request}});window.ClipsX.openExternal=(url)=>__clipsxSend({{kind:'open_external',url}});window.ClipsX.generateText=(prompt)=>__clipsxSend({{kind:'generation_text',prompt}});window.ClipsX.submitText=(mimeType,text,disposition='copy')=>__clipsxSend({{kind:'submit_output',mimeType,text,disposition}});window.ClipsX.close=()=>location.assign('clipsx-extension-bridge://{token}/close');const __clipsxFail=(message)=>__clipsxSend({{kind:'view_failed',message:String(message||'The extension view failed to load.').slice(0,500)}}).catch(()=>{{}});window.addEventListener('error',(event)=>__clipsxFail(event.message||'An extension view resource failed to load.'),true);window.addEventListener('unhandledrejection',(event)=>__clipsxFail(event.reason?.message||event.reason||'The extension view failed to start.'));window.ClipsX=Object.freeze(window.ClipsX);"#),
                expires_at: now_ms() + 60 * 60 * 1000,
            },
        );
        Ok(CustomViewSession {
            token,
            label,
            entry_url,
        })
        }.await;
        if let Err(error) = &result {
            telemetry::report_extension(
                &telemetry_context,
                Stage::CustomViewCreation,
                crate::failure::OperationFailure::from_error(error).code,
                FailureState::default(),
            );
        }
        result
    }

    pub fn custom_view_asset(&self, token: &str, path: &str) -> Result<(Vec<u8>, &'static str)> {
        let sessions = self
            .custom_views
            .lock()
            .expect("extension custom view store poisoned");
        let session = sessions
            .get(token)
            .filter(|session| session.expires_at > now_ms())
            .context("extension custom view session is invalid or expired")?;
        // Pre-document-start injection is authoritative. Keep this route so
        // already-installed pre-release packages that imported the old SDK
        // resource continue to load while their exact package bytes remain pinned.
        // It must be a no-op: serving the bootstrap here as well would redeclare
        // its top-level bindings after the host has already injected it.
        if path == "__clipsx/context.js" {
            return Ok((
                b"/* ClipsX bridge is injected by the host at document start. */".to_vec(),
                "text/javascript; charset=utf-8",
            ));
        }
        let bytes = self
            .store
            .package_asset(&session.package_relative_path, path)?;
        let mime = match path.rsplit('.').next().unwrap_or_default() {
            "html" => "text/html; charset=utf-8",
            "js" | "mjs" => "text/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "json" => "application/json",
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "woff2" => "font/woff2",
            _ => "application/octet-stream",
        };
        Ok((bytes, mime))
    }

    pub fn custom_view_initialization_script(&self, token: &str) -> Result<String> {
        self.custom_views
            .lock()
            .expect("extension custom view store poisoned")
            .get(token)
            .filter(|session| session.expires_at > now_ms())
            .map(|session| session.context_script.clone())
            .context("extension custom view session is invalid or expired")
    }

    pub fn end_custom_view(&self, token: &str) {
        self.custom_views
            .lock()
            .expect("extension custom view store poisoned")
            .remove(token);
    }

    pub fn report_custom_view_creation_failure(&self, token: &str) {
        let context = self
            .custom_views
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(token)
            .map(|session| session.telemetry.clone());
        if let Some(context) = context {
            telemetry::report_extension(
                &context,
                Stage::CustomViewCreation,
                crate::failure::FailureCode::UnknownFailure,
                FailureState::default(),
            );
        }
    }

    pub async fn bridge_request(
        &self,
        repo: &HistoryRepository,
        webview_label: &str,
        token: &str,
        request: BridgeRequest,
    ) -> Result<BridgeOutcome> {
        let session = self
            .custom_views
            .lock()
            .expect("extension custom view store poisoned")
            .get(token)
            .filter(|session| session.expires_at > now_ms() && session.label == webview_label)
            .cloned()
            .context("extension bridge session is invalid, expired, or spoofed")?;
        let request = match request {
            BridgeRequest::ViewReady => {
                return Ok(BridgeOutcome::ViewReady {
                    focus: session.focus_on_ready,
                });
            }
            BridgeRequest::ViewFailed { message } => {
                let message = message.trim();
                if message.is_empty() || message.len() > 500 {
                    bail!("extension view failure message is invalid");
                }
                telemetry::report_extension(
                    &session.telemetry,
                    Stage::CustomViewRuntime,
                    crate::failure::FailureCode::ExtensionFailed,
                    FailureState::default(),
                );
                return Ok(BridgeOutcome::ViewFailed(message.into()));
            }
            request => request,
        };
        match request {
            BridgeRequest::Https { request } => {
                let url =
                    url::Url::parse(&request.url).context("extension HTTPS URL is invalid")?;
                let permission = session
                    .http_permissions
                    .iter()
                    .find(|permission| {
                        url::Url::parse(&permission.origin)
                            .map(|declared| declared.origin() == url.origin())
                            .unwrap_or(false)
                    })
                    .context("extension HTTPS origin is not declared")?;
                let granted = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM extension_permission_grants WHERE extension_id=? AND package_sha256=? AND permission_kind='http' AND permission_value=?",
                )
                .bind(&session.extension_id)
                .bind(&session.package_sha256)
                .bind(&permission.origin)
                .fetch_one(&repo.pool)
                .await?;
                if granted != 1 {
                    bail!("extension HTTPS consent is missing for this package release");
                }
                let mut injected_headers = std::collections::BTreeMap::new();
                let mut injected_secrets = Vec::new();
                for credential in session.credential_permissions.iter().filter(|credential| {
                    credential
                        .http_origin
                        .eq_ignore_ascii_case(&permission.origin)
                }) {
                    let value =
                        match extension_credential_entry(&session.package_id, &credential.id)?
                            .get_password()
                        {
                            Ok(value) => value,
                            Err(keyring::Error::NoEntry) => continue,
                            Err(error) => return Err(error.into()),
                        };
                    injected_secrets.push(value.as_bytes().to_vec());
                    match credential.placement.as_str() {
                        "authorization_bearer" => {
                            injected_headers
                                .insert("authorization".into(), format!("Bearer {value}"));
                        }
                        "header" => {
                            injected_headers.insert(
                                credential
                                    .header_name
                                    .clone()
                                    .context("credential header name is missing")?,
                                value,
                            );
                        }
                        _ => bail!("unsupported credential injection placement"),
                    }
                }
                let response = super::broker::https(permission, request, injected_headers).await?;
                if contains_protected_secret(&response.body, &injected_secrets) {
                    bail!("extension HTTPS response reflected a protected credential");
                }
                Ok(BridgeOutcome::Https(response))
            }
            BridgeRequest::OpenExternal { url } => {
                let parsed =
                    url::Url::parse(&url).context("extension navigation URL is invalid")?;
                let origin = parsed.origin().ascii_serialization();
                if parsed.scheme() != "https"
                    || !session
                        .external_navigation_origins
                        .iter()
                        .any(|declared| declared.eq_ignore_ascii_case(&origin))
                {
                    bail!("extension navigation is outside its declared origins");
                }
                let granted = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM extension_permission_grants WHERE extension_id=? AND package_sha256=? AND permission_kind='external_navigation' AND permission_value=?",
                )
                .bind(&session.extension_id)
                .bind(&session.package_sha256)
                .bind(&origin)
                .fetch_one(&repo.pool)
                .await?;
                if granted != 1 {
                    bail!("extension navigation consent is missing for this package release");
                }
                Ok(BridgeOutcome::OpenExternal(url))
            }
            BridgeRequest::GenerationText { prompt } => {
                if !session
                    .providers
                    .iter()
                    .any(|value| value == "generation.text")
                {
                    bail!("extension did not declare generation.text");
                }
                if prompt.len() > 1024 * 1024 {
                    bail!("generation prompt exceeds 1 MiB");
                }
                Ok(BridgeOutcome::GenerationText(
                    crate::providers::generation::generate(repo, &prompt).await?,
                ))
            }
            BridgeRequest::SubmitOutput {
                mime_type,
                text,
                disposition,
            } => {
                if disposition != "copy"
                    || !session.effects.contains(&ActionEffect::Copy)
                    || text.len() > 10 * 1024 * 1024
                {
                    bail!("extension output is undeclared or exceeds host limits");
                }
                if mime_type != "text/plain" {
                    bail!("extension output MIME type is invalid");
                }
                Ok(BridgeOutcome::CopyText {
                    text,
                    clip_id: session.clip_id,
                })
            }
            BridgeRequest::ViewReady | BridgeRequest::ViewFailed { .. } => {
                unreachable!("view events return before capability handling")
            }
        }
    }

    pub async fn package_settings(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
    ) -> Result<serde_json::Value> {
        let (_, package) = self.package_for_settings(repo, package_id).await?;
        let rows = sqlx::query(
            "SELECT setting_id,value_json FROM extension_package_settings WHERE package_id=?",
        )
        .bind(package_id)
        .fetch_all(&repo.pool)
        .await?;
        let stored = rows
            .into_iter()
            .filter_map(|row| {
                let id: String = row.get(0);
                let value: String = row.get(1);
                serde_json::from_str(&value).ok().map(|value| (id, value))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        Ok(serde_json::Value::Object(
            package
                .manifest
                .settings
                .into_iter()
                .map(|setting| {
                    let value = stored
                        .get(&setting.id)
                        .cloned()
                        .filter(|value| setting_value_is_valid(&setting, value))
                        .unwrap_or(setting.default);
                    (setting.id, value)
                })
                .collect(),
        ))
    }

    pub async fn set_package_setting(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        setting_id: &str,
        value: serde_json::Value,
    ) -> Result<()> {
        let (_, package) = self.package_for_settings(repo, package_id).await?;
        let setting = package
            .manifest
            .settings
            .iter()
            .find(|setting| setting.id == setting_id)
            .context("extension setting is not declared")?;
        if !setting_value_is_valid(setting, &value) {
            bail!("extension setting value does not match its declaration");
        }
        let value_json = serde_json::to_string(&value)?;
        let mut tx = repo.pool.begin().await?;
        let other_bytes: i64 = sqlx::query_scalar("SELECT COALESCE(sum(length(value_json)),0) FROM extension_package_settings WHERE package_id=? AND setting_id<>?")
            .bind(package_id).bind(setting_id).fetch_one(&mut *tx).await?;
        if other_bytes + value_json.len() as i64 > 64 * 1024 {
            bail!("extension settings exceed 64 KiB");
        }
        let registry: bool = sqlx::query_scalar(
            "SELECT source='registry' FROM extension_installs WHERE package_id=?",
        )
        .bind(package_id)
        .fetch_one(&mut *tx)
        .await?;
        if registry && setting.portable {
            sqlx::query("INSERT OR IGNORE INTO sync_portable_extension_settings VALUES(?,?)")
                .bind(package_id)
                .bind(setting_id)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(
                "DELETE FROM sync_portable_extension_settings WHERE package_id=? AND setting_id=?",
            )
            .bind(package_id)
            .bind(setting_id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO extension_package_settings(package_id,setting_id,value_json,updated_at) VALUES(?,?,?,?) ON CONFLICT(package_id,setting_id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at")
            .bind(package_id).bind(setting_id).bind(value_json).bind(now_ms())
            .execute(&mut *tx).await?;
        sqlx::query("INSERT INTO extension_package_revisions(package_id,configuration_revision,updated_at) VALUES(?,1,?) ON CONFLICT(package_id) DO UPDATE SET configuration_revision=extension_package_revisions.configuration_revision+1,updated_at=excluded.updated_at")
            .bind(package_id).bind(now_ms()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Validate installed signed declarations before committing a portable import.
    /// Missing packages remain intent and are checked again when explicitly installed.
    pub async fn validate_portable_import(
        &self,
        repo: &HistoryRepository,
        records: &[crate::sync::SyncRemoteRecord],
    ) -> Result<()> {
        for record in records {
            if record.kind != "extension_setting" {
                continue;
            }
            let (package_id, setting_id) = record
                .key
                .split_once('/')
                .context("Invalid extension setting")?;
            let source: Option<String> =
                sqlx::query_scalar("SELECT source FROM extension_installs WHERE package_id=?")
                    .bind(package_id)
                    .fetch_optional(&repo.pool)
                    .await?;
            if source.as_deref() != Some("registry") {
                continue;
            }
            let (_, package) = self.package_for_settings(repo, package_id).await?;
            let declaration = package
                .manifest
                .settings
                .iter()
                .find(|setting| setting.id == setting_id && setting.portable)
                .context("Imported setting is not declared portable by its signed package")?;
            if !record.tombstone
                && !record
                    .payload
                    .as_ref()
                    .is_some_and(|value| setting_value_is_valid(declaration, value))
            {
                bail!("Imported extension setting does not match its signed declaration");
            }
        }
        Ok(())
    }

    pub async fn reconcile_configuration_sync(&self, repo: &HistoryRepository) -> Result<()> {
        let status = crate::sync::status(repo).await?;
        let effects=sqlx::query("SELECT * FROM sync_pending_effects ORDER BY CASE record_kind WHEN 'extension_intent' THEN 0 ELSE 1 END,record_key").fetch_all(&repo.pool).await?;
        for effect in effects {
            let current = crate::sync::status(repo).await?;
            let local_import = effect.get::<i64, _>("local_import") != 0;
            if !local_import && (!current.enabled || current.local_epoch != status.local_epoch) {
                continue;
            }
            let kind: String = effect.get("record_kind");
            let key: String = effect.get("record_key");
            let payload: Option<String> = effect.get("payload_json");
            let deleted = effect.get::<i64, _>("tombstone") != 0;
            let result:Result<()> = async {
                let value:serde_json::Value=payload.as_deref().map(serde_json::from_str).transpose()?.unwrap_or(serde_json::Value::Null);
                match kind.as_str() {
                    "extension_intent" => {
                        let installed:Option<String>=sqlx::query_scalar("SELECT source FROM extension_installs WHERE package_id=?").bind(&key).fetch_optional(&repo.pool).await?;
                        if installed.as_deref()==Some("developer") { bail!("Local developer package takes precedence; remove it to restore registry intent"); }
                        if deleted { if installed.is_some() {
                            crate::sync::set_applying_remote(repo,true).await?;
                            let changed=self.set_enabled(repo,&key,false).await;
                            crate::sync::set_applying_remote(repo,false).await?;
                            changed?;
                        } }
                        else {
                            if installed.is_none() {
                                if local_import { bail!("Install this package from Extensions, then retry the import effects"); }
                                let index=self.registry().await?;
                                let entry=index.packages.iter().filter(|p|p.package_id==key && !p.version.contains('-')).max_by(|a,b|version_cmp(&a.version,&b.version)).context("Package unavailable in the signed registry")?;
                                self.install_registry_guarded(repo,&key,&entry.version,Some(status.local_epoch)).await?;
                            }
                            crate::sync::set_applying_remote(repo,true).await?;
                            let changed=self.set_enabled(repo,&key,value["enabled"].as_bool().context("Invalid extension intent")?).await;
                            crate::sync::set_applying_remote(repo,false).await?;
                            changed?;
                        }
                    }
                    "extension_setting" => {
                        let (package_id,setting_id)=key.split_once('/').context("Invalid extension setting")?;
                        let (_,package)=self.package_for_settings(repo,package_id).await?;
                        let setting=package.manifest.settings.iter().find(|s|s.id==setting_id && s.portable).context("Setting is not declared portable by the signed package")?;
                        let source:String=sqlx::query_scalar("SELECT source FROM extension_installs WHERE package_id=?").bind(package_id).fetch_one(&repo.pool).await?;
                        if source!="registry" {bail!("Portable settings require a signed registry package");}
                        crate::sync::set_applying_remote(repo,true).await?;
                        let changed=self.set_package_setting(repo,package_id,setting_id,if deleted {setting.default.clone()} else {value}).await;
                        crate::sync::set_applying_remote(repo,false).await?;
                        changed?;
                    }
                    "shortcut" => {
                        if key.starts_with("core.") {
                            if !crate::sync::command_catalog(repo).await?.iter().any(|command| command.id == key) {bail!("Command unavailable in this application version");}
                            if deleted {
                                crate::sync::set_applying_remote(repo,true).await?;
                                let changed=sqlx::query("DELETE FROM config_command_shortcuts WHERE command_id=?").bind(&key).execute(&repo.pool).await;
                                crate::sync::set_applying_remote(repo,false).await?;
                                changed?;
                            }
                            else {
                                let accelerator=value.as_str().context("Invalid shortcut")?;
                                crate::sync::validate_shortcut_assignment(repo,&key,accelerator).await?;
                                let collision:i64=sqlx::query_scalar("SELECT count(*) FROM config_command_shortcuts WHERE lower(accelerator)=lower(?) AND command_id<>?").bind(accelerator).bind(&key).fetch_one(&repo.pool).await?;
                                if collision>0 {bail!("Shortcut conflicts with another command; choose a new binding");}
                                crate::sync::set_applying_remote(repo,true).await?;
                                let changed=sqlx::query("INSERT INTO config_command_shortcuts VALUES(?,?,?) ON CONFLICT(command_id) DO UPDATE SET accelerator=excluded.accelerator,updated_at=excluded.updated_at").bind(&key).bind(accelerator).bind(now_ms()).execute(&repo.pool).await;
                                crate::sync::set_applying_remote(repo,false).await?;
                                changed?;
                            }
                        } else {
                            if !deleted {crate::sync::validate_shortcut_assignment(repo,&key,value.as_str().context("Invalid shortcut")?).await?;}
                            let native=value.as_str().map(|s|s.replace("Primary+",if cfg!(target_os="macos") {"Cmd+"} else {"Ctrl+"}));
                            crate::sync::set_applying_remote(repo,true).await?;
                            let changed=self.set_action_shortcut(repo,&key,if deleted {None} else {native.as_deref()}).await;
                            crate::sync::set_applying_remote(repo,false).await?;
                            changed?;
                        }
                    }
                    _=>bail!("Unsupported configuration domain"),
                }
                Ok(())
            }.await;
            match result {
                Ok(()) => {
                    sqlx::query("DELETE FROM sync_pending_effects WHERE record_kind=? AND record_key=? AND payload_json IS ? AND tombstone=?").bind(&kind).bind(&key).bind(&payload).bind(deleted).execute(&repo.pool).await?;
                }
                Err(error) => {
                    let reason: String = error.to_string().chars().take(180).collect();
                    sqlx::query("UPDATE sync_pending_effects SET reason=? WHERE record_kind=? AND record_key=?").bind(reason).bind(&kind).bind(&key).execute(&repo.pool).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn credential_status(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
    ) -> Result<Vec<CredentialStatus>> {
        let (_, package) = self.package_for_settings(repo, package_id).await?;
        package
            .manifest
            .permissions
            .credentials
            .into_iter()
            .map(|credential| {
                let entry = extension_credential_entry(package_id, &credential.id)?;
                let configured = matches!(entry.get_password(), Ok(value) if !value.is_empty());
                Ok(CredentialStatus {
                    id: credential.id,
                    label: credential.label,
                    configured,
                })
            })
            .collect()
    }

    pub async fn set_credential(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        credential_id: &str,
        value: Option<&str>,
    ) -> Result<()> {
        let (_, package) = self.package_for_settings(repo, package_id).await?;
        if !package
            .manifest
            .permissions
            .credentials
            .iter()
            .any(|credential| credential.id == credential_id)
        {
            bail!("extension credential is not declared");
        }
        let entry = extension_credential_entry(package_id, credential_id)?;
        match value {
            Some(value) if !value.is_empty() && value.len() <= 8192 => entry.set_password(value)?,
            Some(_) => bail!("extension credential must be between 1 and 8192 bytes"),
            None => match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(error) => return Err(error.into()),
            },
        }
        Ok(())
    }

    async fn package_for_settings(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
    ) -> Result<(String, super::ExtensionPackage)> {
        let row = sqlx::query("SELECT id,relative_path FROM extension_installs WHERE package_id=?")
            .bind(package_id)
            .fetch_optional(&repo.pool)
            .await?
            .context("extension package is not installed")?;
        Ok((
            row.get(0),
            self.store
                .load(std::path::Path::new(&row.get::<String, _>(1)))?,
        ))
    }

    pub async fn set_action_shortcut(
        &self,
        repo: &HistoryRepository,
        action_id: &str,
        accelerator: Option<&str>,
    ) -> Result<()> {
        let contribution = self
            .contributions(repo, ContributionKind::Action)
            .await?
            .into_iter()
            .find(|item| item.id == action_id)
            .context("extension action is not installed and enabled")?;
        let mut tx = repo.pool.begin().await?;
        if let Some(accelerator) = accelerator {
            if accelerator.is_empty() || accelerator.len() > 80 {
                bail!("action shortcut is invalid");
            }
            let conflict = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM extension_action_shortcuts WHERE lower(accelerator)=lower(?) AND action_id<>?",
            )
            .bind(accelerator)
            .bind(action_id)
            .fetch_one(&mut *tx)
            .await?;
            if conflict != 0 {
                bail!("action shortcut conflicts with an existing assignment");
            }
            sqlx::query("INSERT INTO extension_action_shortcuts(extension_id,action_id,accelerator,updated_at) VALUES(?,?,?,?) ON CONFLICT(action_id) DO UPDATE SET accelerator=excluded.accelerator,updated_at=excluded.updated_at")
                .bind(&contribution.extension_id)
                .bind(action_id)
                .bind(accelerator)
                .bind(now_ms())
                .execute(&mut *tx)
                .await
                .context("action shortcut conflicts with an existing assignment")?;
        } else {
            sqlx::query("DELETE FROM extension_action_shortcuts WHERE action_id=?")
                .bind(action_id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(accelerator) = accelerator {
            let portable = accelerator.replace("CmdOrCtrl+", "Primary+").replace(
                if cfg!(target_os = "macos") {
                    "Cmd+"
                } else {
                    "Ctrl+"
                },
                "Primary+",
            );
            if crate::sync::contract::valid_shortcut(&portable) {
                sqlx::query("INSERT INTO config_command_shortcuts VALUES(?,?,?) ON CONFLICT(command_id) DO UPDATE SET accelerator=excluded.accelerator,updated_at=excluded.updated_at").bind(action_id).bind(portable).bind(now_ms()).execute(&mut *tx).await?;
            }
        } else {
            sqlx::query("DELETE FROM config_command_shortcuts WHERE command_id=?")
                .bind(action_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn action_shortcuts(
        &self,
        repo: &HistoryRepository,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let rows = sqlx::query("SELECT action_id,accelerator FROM extension_action_shortcuts")
            .fetch_all(&repo.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }

    fn contribution_icons(
        &self,
        contribution: &ActiveContribution,
    ) -> (Option<String>, Option<String>) {
        if contribution.declaration.icon.is_some()
            || contribution.declaration.icon_assets.is_some()
            || contribution.declaration.icon_asset.is_some()
        {
            return self.declared_contribution_icons(
                &contribution.package_relative_path,
                &contribution.declaration,
            );
        }
        self.package_identity_icons(
            &contribution.package_relative_path,
            contribution.package_icon_assets.as_ref(),
        )
    }

    fn declared_contribution_icons(
        &self,
        package_relative_path: &Path,
        declaration: &ManifestContribution,
    ) -> (Option<String>, Option<String>) {
        let asset = |path: &str| {
            self.store
                .package_asset(package_relative_path, path)
                .ok()
                .map(|bytes| format!("data:image/svg+xml;base64,{}", BASE64.encode(bytes)))
        };
        if let Some(icons) = &declaration.icon_assets {
            return (asset(&icons.light), asset(&icons.dark));
        }
        (declaration.icon_asset.as_deref().and_then(asset), None)
    }

    pub async fn apply_history_extension_icons<'a>(
        &self,
        repo: &HistoryRepository,
        summaries: impl IntoIterator<Item = &'a mut crate::history::ClipSummary>,
    ) {
        let mut summaries = summaries.into_iter().collect::<Vec<_>>();
        let wanted = summaries
            .iter()
            .filter_map(|summary| summary.history_renderer_id.clone())
            .collect::<std::collections::BTreeSet<_>>();
        if wanted.is_empty() {
            return;
        }
        let mut icons = HashMap::new();
        let Ok(contributions) = self.contributions(repo, ContributionKind::Renderer).await else {
            return;
        };
        for contribution in contributions
            .into_iter()
            .filter(|contribution| wanted.contains(&contribution.id))
        {
            let (light, dark) = self.contribution_icons(&contribution);
            let leading = if let Some(light) = light {
                Some(LeadingVisual::PackageIcon {
                    light,
                    dark,
                    scale_percent: (contribution.declaration.icon_scale * 100.0).round() as u16,
                })
            } else {
                contribution
                    .declaration
                    .icon
                    .map(|name| LeadingVisual::HostIcon { name })
            };
            if let Some(leading) = leading {
                icons.insert(contribution.id, leading);
            }
        }
        for summary in &mut summaries {
            if let Some(leading) = summary
                .history_renderer_id
                .as_ref()
                .and_then(|renderer_id| icons.get(renderer_id))
            {
                summary.history_preview.leading = leading.clone();
            }
        }
    }

    fn package_identity_icons(
        &self,
        package_relative_path: &Path,
        icons: Option<&super::manifest::ThemedIconAssets>,
    ) -> (Option<String>, Option<String>) {
        let asset = |path: &str| {
            self.store
                .package_asset(package_relative_path, path)
                .ok()
                .map(|bytes| format!("data:image/svg+xml;base64,{}", BASE64.encode(bytes)))
        };
        icons
            .map(|icons| (asset(&icons.light), asset(&icons.dark)))
            .unwrap_or_default()
    }

    async fn consent_required(
        &self,
        repo: &HistoryRepository,
        contribution: &ActiveContribution,
    ) -> Result<bool> {
        let needs_navigation = contribution
            .declaration
            .effects
            .contains(&ActionEffect::OpenHttpsUrl);
        let needs_http =
            !contribution.http_permissions.is_empty() || !contribution.write_permissions.is_empty();
        let needs_provider = !contribution.providers.is_empty();
        let package_permissions = self
            .store
            .load(&contribution.package_relative_path)?
            .manifest
            .permissions;
        let needs_source = package_permissions.source_application;
        let needs_state = package_permissions.package_state;
        if !needs_navigation && !needs_http && !needs_provider && !needs_source && !needs_state {
            return Ok(false);
        }
        if needs_navigation && contribution.external_navigation_origins.is_empty() {
            return Ok(true);
        }
        let rows = sqlx::query(
            "SELECT permission_kind,permission_value FROM extension_permission_grants WHERE extension_id=? AND package_sha256=?",
        )
        .bind(&contribution.extension_id)
        .bind(&contribution.sha256)
        .fetch_all(&repo.pool)
        .await?;
        let grants = rows
            .into_iter()
            .map(|row| (row.get::<String, _>(0), row.get::<String, _>(1)))
            .collect::<std::collections::BTreeSet<_>>();
        Ok(contribution
            .external_navigation_origins
            .iter()
            .any(|origin| !grants.contains(&("external_navigation".into(), origin.clone())))
            || contribution
                .http_permissions
                .iter()
                .any(|permission| !grants.contains(&("http".into(), permission.origin.clone())))
            || contribution.write_permissions.iter().any(|permission| {
                !grants.contains(&("external_write".into(), permission.origin.clone()))
            })
            || contribution
                .providers
                .iter()
                .any(|provider| !grants.contains(&("provider".into(), provider.clone())))
            || (needs_source
                && !grants.contains(&("source_application".into(), "normalized".into())))
            || (needs_state && !grants.contains(&("package_state".into(), "declared".into()))))
    }

    async fn runtime_broker_context(
        &self,
        repo: &HistoryRepository,
        contribution: &ActiveContribution,
    ) -> Result<super::runtime::RuntimeBrokerContext> {
        if self.consent_required(repo, contribution).await? {
            return Err(crate::failure::FailureCode::PermissionRequired
                .failure()
                .into());
        }
        let mut injected_headers = std::collections::BTreeMap::new();
        let mut protected_secrets = Vec::new();
        for credential in &contribution.credential_permissions {
            let value = match extension_credential_entry(&contribution.package_id, &credential.id)?
                .get_password()
            {
                Ok(value) => value,
                Err(keyring::Error::NoEntry) => continue,
                Err(error) => return Err(error.into()),
            };
            if !value.is_empty() {
                protected_secrets.push(value.as_bytes().to_vec());
            }
            let headers = injected_headers
                .entry(credential.http_origin.clone())
                .or_insert_with(std::collections::BTreeMap::new);
            match credential.placement.as_str() {
                "authorization_bearer" => {
                    headers.insert("authorization".into(), format!("Bearer {value}"));
                }
                "header" => {
                    headers.insert(
                        credential
                            .header_name
                            .clone()
                            .context("credential header name is missing")?,
                        value,
                    );
                }
                _ => bail!("unsupported credential injection placement"),
            }
        }
        Ok(super::runtime::RuntimeBrokerContext {
            repo: repo.clone(),
            http_permissions: contribution.http_permissions.clone(),
            write_permissions: contribution.write_permissions.clone(),
            extension_id: contribution.extension_id.clone(),
            package_sha256: contribution.sha256.clone(),
            injected_headers,
            protected_secrets,
            generation_allowed: contribution
                .providers
                .iter()
                .any(|provider| provider == "generation.text"),
            decision_allowed: contribution
                .providers
                .iter()
                .any(|provider| provider == "decision.text"),
            generation_cancellation:
                crate::providers::contracts::generation::GenerationCancellation::default(),
            invocation_failure: Default::default(),
            package_id: contribution.package_id.clone(),
            state_keys: self
                .store
                .load(&contribution.package_relative_path)?
                .manifest
                .state
                .into_iter()
                .map(|item| item.id)
                .collect(),
            state_schemas: self
                .store
                .load(&contribution.package_relative_path)?
                .manifest
                .state
                .into_iter()
                .map(|item| (item.id, item.schema))
                .collect(),
            state_allowed: self
                .store
                .load(&contribution.package_relative_path)?
                .manifest
                .permissions
                .package_state,
            staged_state: None,
        })
    }

    fn consume_invocation(
        &self,
        contribution: &ActiveContribution,
        action_id: &str,
        clip_id: &str,
        source_id: &str,
        facet_id: Option<&str>,
        token: &str,
    ) -> Result<()> {
        let invocation = self
            .invocations
            .lock()
            .expect("extension invocation store poisoned")
            .remove(token)
            .context("extension invocation token is invalid or already used")?;
        if invocation.expires_at <= now_ms()
            || invocation.package_sha256 != contribution.sha256
            || invocation.action_id != action_id
            || invocation.clip_id != clip_id
            || invocation.source_id != source_id
            || invocation.facet_id.as_deref() != facet_id
        {
            bail!("extension invocation token is expired or does not match this action scope");
        }
        Ok(())
    }

    async fn action_facet(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
        source_id: &str,
        facet_id: Option<&str>,
    ) -> Result<Option<crate::contributions::FacetDescriptor>> {
        Ok(if let Some(id) = facet_id {
            crate::contributions::facets(repo, clip_id)
                .await?
                .into_iter()
                .find(|facet| facet.id == id && facet.source_representation_id == source_id)
        } else {
            None
        })
    }

    async fn action_state(
        &self,
        repo: &HistoryRepository,
        contribution: &ActiveContribution,
        source: &CapturedRepresentation,
        facet: Option<crate::contributions::FacetDescriptor>,
    ) -> Result<ExtensionActionState> {
        if payload_bytes(source) > contribution.declaration.input_limit_bytes {
            return Ok(ExtensionActionState::Disabled(format_input_limit(
                contribution.declaration.input_limit_bytes,
            )));
        }
        if !providers_available(repo, &contribution.providers).await? {
            return Ok(ExtensionActionState::Disabled(
                "Text generation provider is not configured".into(),
            ));
        }
        self.prepare_contribution(contribution).await?;
        let state = self
            .runtime
            .action_state(
                &contribution.sha256,
                &contribution.local_id,
                representation(source.clone(), contribution.declaration.input_limit_bytes)?,
                facet.map(|facet| super::ExtensionFacet {
                    id: facet.id,
                    payload_json: serde_json::to_string(&facet.payload).unwrap_or_default(),
                }),
                self.package_settings(repo, &contribution.package_id)
                    .await?
                    .to_string(),
            )
            .await;
        match state {
            Ok(state) => Ok(state),
            Err(error) => {
                // Action-state is a discovery probe. A bounded failure may make
                // this action unavailable, but it must not disable unrelated
                // detectors, renderers, or actions from the same package.
                self.failure(repo, contribution, &error, false, Some(Stage::Availability))
                    .await?;
                Ok(ExtensionActionState::Disabled(
                    "Extension action state could not be evaluated".into(),
                ))
            }
        }
    }

    pub async fn renderer_views(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
        detail: &crate::history::ClipDetail,
        facets: &[crate::contributions::FacetDescriptor],
    ) -> Result<Vec<crate::contributions::ClipViewDescriptor>> {
        if crate::ai::privacy::restricted(repo, clip_id).await? {
            return Ok(Vec::new());
        }
        let renderers = self.contributions(repo, ContributionKind::Renderer).await?;
        let mut views = Vec::new();
        for representation in &detail.representations {
            let (source, _) = repo
                .source_representation(clip_id, &representation.id)
                .await?;
            for renderer in &renderers {
                if renderer.declaration.execution == ExecutionClass::CapabilityBacked
                    || !renderer
                        .declaration
                        .surfaces
                        .contains(&RenderSurface::Detail)
                    || payload_bytes(&source) > renderer.declaration.input_limit_bytes
                {
                    continue;
                }
                if accepts(&renderer.declaration, &source, None) {
                    let (icon_svg, icon_svg_dark) = self.contribution_icons(renderer);
                    views.push(crate::contributions::ClipViewDescriptor {
                        id: format!("{}:{}", renderer.id, representation.id),
                        renderer_id: renderer.id.clone(),
                        label: renderer.declaration.display_name.clone(),
                        source_id: representation.id.clone(),
                        mime_type: representation.canonical_mime_type.clone(),
                        capability_id: representation.capability_id.clone(),
                        facet_id: None,
                        icon_svg,
                        icon_svg_dark,
                        icon_scale: renderer.declaration.icon_scale,
                        is_original: false,
                        presentation_kind: if renderer
                            .declaration
                            .ui_surfaces
                            .contains(&UiSurface::Detail)
                        {
                            "extension_ui"
                        } else {
                            "extension"
                        }
                        .into(),
                        purpose: purpose_name(renderer.declaration.purpose).into(),
                        match_specificity: match_specificity(&renderer.declaration, &source, None),
                        placement: "alternate".into(),
                    });
                }
                for facet in facets
                    .iter()
                    .filter(|facet| facet.source_representation_id == representation.id)
                {
                    if accepts(&renderer.declaration, &source, Some(&facet.id)) {
                        let (icon_svg, icon_svg_dark) = self.contribution_icons(renderer);
                        views.push(crate::contributions::ClipViewDescriptor {
                            id: format!("{}:{}:{}", renderer.id, representation.id, facet.id),
                            renderer_id: renderer.id.clone(),
                            label: renderer.declaration.display_name.clone(),
                            source_id: representation.id.clone(),
                            mime_type: representation.canonical_mime_type.clone(),
                            capability_id: representation.capability_id.clone(),
                            facet_id: Some(facet.id.clone()),
                            icon_svg,
                            icon_svg_dark,
                            icon_scale: renderer.declaration.icon_scale,
                            is_original: false,
                            presentation_kind: if renderer
                                .declaration
                                .ui_surfaces
                                .contains(&UiSurface::Detail)
                            {
                                "extension_ui"
                            } else {
                                "extension"
                            }
                            .into(),
                            purpose: purpose_name(renderer.declaration.purpose).into(),
                            match_specificity: match_specificity(
                                &renderer.declaration,
                                &source,
                                Some(&facet.id),
                            ),
                            placement: "alternate".into(),
                        });
                    }
                }
            }
        }
        Ok(views)
    }

    pub async fn render(
        &self,
        repo: &HistoryRepository,
        renderer_id: &str,
        input: CapturedRepresentation,
        facet: Option<crate::contributions::FacetDescriptor>,
    ) -> Result<Option<RenderModel>> {
        let Some(contribution) = self
            .contributions(repo, ContributionKind::Renderer)
            .await?
            .into_iter()
            .find(|item| {
                item.id == renderer_id
                    && accepts(
                        &item.declaration,
                        &input,
                        facet.as_ref().map(|item| item.id.as_str()),
                    )
            })
        else {
            return Ok(None);
        };
        if contribution
            .declaration
            .ui_surfaces
            .contains(&UiSurface::Detail)
        {
            return Ok(Some(RenderModel::Text {
                text: String::new(),
            }));
        }
        let input = representation(input, contribution.declaration.input_limit_bytes)?;
        self.prepare_contribution(&contribution).await?;
        let result = self
            .runtime
            .render_detail(
                &contribution.sha256,
                &contribution.local_id,
                input,
                facet.map(|facet| super::ExtensionFacet {
                    id: facet.id,
                    payload_json: serde_json::to_string(&facet.payload).unwrap_or_default(),
                }),
            )
            .await;
        match result {
            Ok(model) => {
                self.success(repo, &contribution).await?;
                match render_model(model).map_err(|_| {
                    anyhow::Error::from(crate::failure::FailureCode::InvalidOutput.failure())
                }) {
                    Ok(model) => Ok(Some(model)),
                    Err(error) => {
                        telemetry::report_extension(
                            &contribution.telemetry,
                            Stage::DetailRendering,
                            crate::failure::OperationFailure::from_error(&error).code,
                            FailureState::default(),
                        );
                        Err(error)
                    }
                }
            }
            Err(error) => {
                self.failure(
                    repo,
                    &contribution,
                    &error,
                    true,
                    Some(Stage::DetailRendering),
                )
                .await?;
                Err(error)
            }
        }
    }

    async fn persist_install(
        &self,
        repo: &HistoryRepository,
        package: super::ExtensionPackage,
        source: InstallSource,
        registry_entry: Option<&RegistryPackage>,
    ) -> Result<ExtensionSummary> {
        self.invalidate_runtime_sessions();
        let id: Option<String> =
            sqlx::query_scalar("SELECT id FROM extension_installs WHERE package_id=?")
                .bind(&package.manifest.package_id)
                .fetch_optional(&repo.pool)
                .await?;
        let id = id.unwrap_or_else(new_id);
        let source_name = match source {
            InstallSource::Registry => "registry",
            InstallSource::Developer => "developer",
        };
        let now = now_ms();
        let mut transaction = repo.pool.begin().await?;
        sqlx::query("INSERT INTO extension_installs(id,package_id,version,api_version,source,sha256,relative_path,enabled,installed_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?) ON CONFLICT(package_id) DO UPDATE SET version=excluded.version,api_version=excluded.api_version,source=excluded.source,sha256=excluded.sha256,relative_path=excluded.relative_path,enabled=1,updated_at=excluded.updated_at")
            .bind(&id).bind(&package.manifest.package_id).bind(&package.manifest.version).bind(&package.manifest.api_version).bind(source_name).bind(&package.sha256).bind(package.relative_path.to_string_lossy().to_string()).bind(true).bind(now).bind(now).execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO extension_runtime_state(extension_id,status,updated_at) VALUES(?, 'ready', ?) ON CONFLICT(extension_id) DO UPDATE SET status='ready',updated_at=excluded.updated_at")
            .bind(&id).bind(now).execute(&mut *transaction).await?;
        sqlx::query("DELETE FROM extension_contribution_runtime_state WHERE extension_id=?")
            .bind(&id)
            .execute(&mut *transaction)
            .await?;
        // A package identity is stable but its bytes are not. Never carry a
        // data-egress approval across an update or developer replacement.
        sqlx::query("DELETE FROM extension_permission_grants WHERE extension_id=?")
            .bind(&id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("UPDATE extension_jobs SET status='cancelled',reason_code='extension_updated',completed_at=?,updated_at=?,claim_generation=claim_generation+1 WHERE package_id=? AND status IN ('pending','running','waiting_provider','waiting_write_review')")
            .bind(now).bind(now).bind(&package.manifest.package_id).execute(&mut *transaction).await?;
        sqlx::query("INSERT INTO extension_package_revisions(package_id,grant_revision,updated_at) VALUES(?,1,?) ON CONFLICT(package_id) DO UPDATE SET grant_revision=extension_package_revisions.grant_revision+1,updated_at=excluded.updated_at")
            .bind(&package.manifest.package_id).bind(now).execute(&mut *transaction).await?;
        // Reconcile references against the new declaration without changing accepted captures.
        let rules = sqlx::query("SELECT rule_id,activation_id,setup_kind,setup_ref FROM extension_automation_rules WHERE package_id=?")
            .bind(&package.manifest.package_id).fetch_all(&mut *transaction).await?;
        for row in rules {
            let rule_id: String = row.get(0);
            let activation_id: String = row.get(1);
            let setup_kind: String = row.get(2);
            let setup_ref: String = row.get(3);
            match resolve_setup_reference(
                &mut transaction,
                &package.manifest,
                &activation_id,
                &setup_kind,
                &setup_ref,
            )
            .await
            {
                Ok((parameters, label, view)) => {
                    sqlx::query("UPDATE extension_automation_rules SET parameters_json=?,setup_label=?,default_view=?,reason_code=NULL,revision=revision+1,updated_at=? WHERE package_id=? AND rule_id=?")
                        .bind(serde_json::to_string(&parameters)?).bind(label).bind(view).bind(now).bind(&package.manifest.package_id).bind(&rule_id).execute(&mut *transaction).await?;
                }
                Err(_) => {
                    sqlx::query("UPDATE extension_automation_rules SET enabled=0,reason_code='setup_unavailable',revision=revision+1,updated_at=? WHERE package_id=? AND rule_id=?")
                        .bind(now).bind(&package.manifest.package_id).bind(&rule_id).execute(&mut *transaction).await?;
                }
            }
        }
        if let Some(entry) = registry_entry {
            sqlx::query("INSERT INTO extension_registry_snapshots(package_id,version,metadata_json,recorded_at) VALUES(?,?,?,?) ON CONFLICT(package_id) DO UPDATE SET version=excluded.version,metadata_json=excluded.metadata_json,recorded_at=excluded.recorded_at")
                .bind(&package.manifest.package_id)
                .bind(&entry.version)
                .bind(serde_json::to_string(entry)?)
                .bind(now)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        let permission_fingerprint = permission_fingerprint(&package.manifest);
        let (icon_svg, icon_svg_dark) = self.package_identity_icons(
            &package.relative_path,
            package.manifest.icon_assets.as_ref(),
        );
        Ok(ExtensionSummary {
            package_id: package.manifest.package_id,
            version: package.manifest.version,
            display_name: package.manifest.display_name,
            description: package.manifest.description,
            icon_svg,
            icon_svg_dark,
            source,
            enabled: true,
            status: RuntimeStatus::Ready,
            http_origins: package
                .manifest
                .permissions
                .http
                .iter()
                .map(|permission| permission.origin.clone())
                .collect(),
            credential_labels: package
                .manifest
                .permissions
                .credentials
                .iter()
                .map(|permission| permission.label.clone())
                .collect(),
            unavailable_contributions: package
                .manifest
                .contributions
                .iter()
                .filter(|item| item.execution == ExecutionClass::CapabilityBacked)
                .map(|item| item.display_name.clone())
                .collect(),
            checksum: Some(package.sha256),
            external_navigation_origins: package
                .manifest
                .permissions
                .external_navigation
                .iter()
                .map(|permission| permission.origin.clone())
                .collect(),
            providers: package.manifest.permissions.providers,
            settings: package.manifest.settings,
            permission_fingerprint,
        })
    }

    async fn success(
        &self,
        repo: &HistoryRepository,
        contribution: &ActiveContribution,
    ) -> Result<()> {
        sqlx::query("INSERT INTO extension_contribution_runtime_state(extension_id,contribution_id,consecutive_failures,updated_at) VALUES(?,?,0,?) ON CONFLICT(extension_id,contribution_id) DO UPDATE SET consecutive_failures=0,last_error_code=NULL,last_error_message=NULL,last_failed_at=NULL,updated_at=excluded.updated_at")
            .bind(&contribution.extension_id).bind(&contribution.id).bind(now_ms()).execute(&repo.pool).await?;
        Ok(())
    }

    async fn persist_detection(
        &self,
        repo: &HistoryRepository,
        representation_id: &str,
        contribution: &ActiveContribution,
        facets: Vec<super::ExtensionFacet>,
        status: &str,
    ) -> Result<()> {
        let mut transaction = repo.pool.begin().await?;
        sqlx::query(
            "DELETE FROM content_clip_facets WHERE source_representation_id=? AND detector_id=?",
        )
        .bind(representation_id)
        .bind(&contribution.id)
        .execute(&mut *transaction)
        .await?;
        for facet in facets {
            if !contribution
                .declaration
                .emits_facet_ids
                .iter()
                .any(|id| id == &facet.id)
            {
                return Err(crate::failure::FailureCode::InvalidOutput.failure().into());
            }
            let payload: serde_json::Value = serde_json::from_str(&facet.payload_json)
                .map_err(|_| crate::failure::FailureCode::InvalidOutput.failure())?;
            if !payload.is_object()
                || payload
                    .get("schemaVersion")
                    .and_then(serde_json::Value::as_u64)
                    != Some(1)
            {
                return Err(crate::failure::FailureCode::InvalidOutput.failure().into());
            }
            let id = format!("{}.{}", contribution.package_id, facet.id);
            sqlx::query("INSERT INTO content_facet_definitions(id,owner_id,version,display_name) VALUES(?,?,?,?) ON CONFLICT(id) DO UPDATE SET version=excluded.version,display_name=excluded.display_name")
                .bind(&id).bind(&contribution.package_id).bind(&contribution.version).bind(&facet.id).execute(&mut *transaction).await?;
            sqlx::query("INSERT INTO content_clip_facets(clip_id,facet_id,source_representation_id,detector_id,detector_version,payload_json,created_at) SELECT clip_id,?,?,?,?,?,? FROM clip_representations WHERE id=?")
                .bind(&id).bind(representation_id).bind(&contribution.id).bind(&contribution.version).bind(serde_json::to_string(&payload)?).bind(now_ms()).bind(representation_id).execute(&mut *transaction).await?;
        }
        sqlx::query("INSERT INTO content_detection_jobs(id,representation_id,detector_id,detector_version,status,attempt_count,requested_at,completed_at) VALUES(?,?,?,?,?,1,?,?) ON CONFLICT(representation_id,detector_id) DO UPDATE SET detector_version=excluded.detector_version,status=excluded.status,attempt_count=1,last_error=NULL,completed_at=excluded.completed_at")
            .bind(new_id()).bind(representation_id).bind(&contribution.id).bind(&contribution.version).bind(status).bind(now_ms()).bind(now_ms()).execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn failure(
        &self,
        repo: &HistoryRepository,
        contribution: &ActiveContribution,
        error: &anyhow::Error,
        quarantine_after_repeated_failures: bool,
        report_stage: Option<Stage>,
    ) -> Result<FailureState> {
        let code = super::runtime::runtime_error_code(error);
        let now = now_ms();
        sqlx::query("INSERT INTO extension_contribution_runtime_state(extension_id,contribution_id,consecutive_failures,last_error_code,last_error_message,last_failed_at,updated_at) VALUES(?,?,1,?,?,?,?) ON CONFLICT(extension_id,contribution_id) DO UPDATE SET consecutive_failures=consecutive_failures+1,last_error_code=excluded.last_error_code,last_error_message=excluded.last_error_message,last_failed_at=excluded.last_failed_at,updated_at=excluded.updated_at")
            .bind(&contribution.extension_id).bind(&contribution.id).bind(code).bind("Extension execution failed").bind(now).bind(now).execute(&repo.pool).await?;
        let (failures, already_quarantined): (i64, bool) = sqlx::query_as("SELECT consecutive_failures,EXISTS(SELECT 1 FROM extension_runtime_state WHERE extension_id=? AND status='quarantined') FROM extension_contribution_runtime_state WHERE extension_id=? AND contribution_id=?")
            .bind(&contribution.extension_id).bind(&contribution.extension_id).bind(&contribution.id).fetch_one(&repo.pool).await?;
        let quarantine_now = should_quarantine(quarantine_after_repeated_failures, failures);
        let mut quarantine_transition = false;
        if quarantine_now {
            let mut transaction = repo.pool.begin().await?;
            quarantine_transition = sqlx::query("UPDATE extension_runtime_state SET status='quarantined',updated_at=? WHERE extension_id=? AND status<>'quarantined'").bind(now).bind(&contribution.extension_id).execute(&mut *transaction).await?.rows_affected() > 0;
            sqlx::query("DELETE FROM content_clip_facets WHERE detector_id LIKE ?")
                .bind(format!("{}/%", contribution.package_id))
                .execute(&mut *transaction)
                .await?;
            sqlx::query("DELETE FROM content_detection_jobs WHERE detector_id LIKE ?")
                .bind(format!("{}/%", contribution.package_id))
                .execute(&mut *transaction)
                .await?;
            transaction.commit().await?;
        }
        let state = FailureState {
            count: Some(failures),
            quarantined: already_quarantined || quarantine_now,
            quarantine_transition,
        };
        if let Some(stage) = report_stage {
            telemetry::report_extension(
                &contribution.telemetry,
                stage,
                crate::failure::OperationFailure::from_error(error).code,
                state,
            );
        }
        Ok(state)
    }

    async fn cleanup_unreferenced(&self, repo: &HistoryRepository) -> Result<()> {
        let roots: Vec<String> = sqlx::query_scalar("SELECT relative_path FROM extension_installs")
            .fetch_all(&repo.pool)
            .await?;
        let packages = self.store.packages_root();
        if !packages.exists() {
            return Ok(());
        }
        for package_id in fs::read_dir(&packages)? {
            let package_id = package_id?.path();
            if package_id.is_dir() {
                for version in fs::read_dir(&package_id)? {
                    let version = version?.path();
                    if version.is_dir() {
                        for hash in fs::read_dir(&version)? {
                            let hash = hash?.path();
                            let relative = hash
                                .strip_prefix(self.store.root())
                                .ok()
                                .map(|value| value.to_string_lossy().replace('\\', "/"));
                            if relative.as_ref().is_some_and(|value| {
                                !roots.iter().any(|root| root.replace('\\', "/") == *value)
                            }) {
                                fs::remove_dir_all(&hash)?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn enqueue_durable_transform(
        &self,
        repo: &HistoryRepository,
        mut request: super::EnqueueExtensionJob,
        background: bool,
    ) -> Result<super::ExtensionJobResult> {
        let contribution = self
            .contributions(repo, ContributionKind::Transformer)
            .await?
            .into_iter()
            .find(|item| item.id == request.transformer_id)
            .context("extension transformer is not installed and enabled")?;
        request.parameters = super::parameters::normalize(
            &contribution.declaration.parameter_schema,
            &contribution.declaration.parameter_ui,
            &request.parameters,
        )
        .map_err(|_| crate::failure::FailureCode::InvalidParameters.failure())?;
        request.result_controls = contribution.declaration.result_controls.clone();
        let settings_revision: i64 = sqlx::query_scalar("SELECT COALESCE((SELECT configuration_revision FROM extension_package_revisions WHERE package_id=?),0)")
            .bind(&contribution.package_id).fetch_one(&repo.pool).await?;
        request.settings_snapshot_json = self
            .package_settings(repo, &contribution.package_id)
            .await?
            .to_string();
        request.settings_snapshot_revision = Some(settings_revision);
        let detail = repo.detail(&request.clip_id).await?;
        request.inventory_json = serde_json::to_string(&format_inventory(&detail.representations))?;
        if let Some(setup_id) = request.setup_id.as_deref() {
            let row = sqlx::query("SELECT package_id,transformer_id,label,parameters_json,default_view FROM extension_transform_setups WHERE id=?")
                .bind(setup_id).fetch_optional(&repo.pool).await?
                .context("saved transform setup is unavailable")?;
            let stored_parameters: serde_json::Value =
                serde_json::from_str(&row.get::<String, _>(3))?;
            if row.get::<String, _>(0) != contribution.package_id
                || row.get::<String, _>(1) != contribution.id
                || stored_parameters != request.parameters
            {
                return Err(crate::failure::FailureCode::InvalidParameters
                    .failure()
                    .into());
            }
            request.display_label = Some(format!(
                "{} · {}",
                contribution.declaration.display_name,
                row.get::<String, _>(2)
            ));
            request.default_view = Some(row.get(4));
        } else {
            let matching_setup = contribution.declaration.setups.iter().find(|setup| {
                setup.parameters.as_object().is_some_and(|fixed| {
                    fixed
                        .iter()
                        .all(|(key, value)| request.parameters.get(key) == Some(value))
                })
            });
            if (!request.regenerate && !background) || request.display_label.is_none() {
                request.display_label = matching_setup
                    .map(|setup| {
                        format!(
                            "{} · {}",
                            contribution.declaration.display_name, setup.display_name
                        )
                    })
                    .or_else(|| Some(contribution.declaration.display_name.clone()));
            }
            if request.default_view.is_none() {
                request.default_view =
                    matching_setup
                        .and_then(|setup| setup.default_view)
                        .map(|view| match view {
                            super::ResultView::ResultOnly => "result_only".into(),
                            super::ResultView::Compare => "compare".into(),
                        });
            }
        }
        request
            .default_view
            .get_or_insert_with(|| match contribution.declaration.default_view {
                super::ResultView::ResultOnly => "result_only".into(),
                super::ResultView::Compare => "compare".into(),
            });
        let (source, _) = repo
            .source_representation(&request.clip_id, &request.source_id)
            .await?;
        if !accepts(&contribution.declaration, &source, None) {
            return Err(crate::failure::FailureCode::UnsupportedInput
                .failure()
                .into());
        }
        let input = representation(source, contribution.declaration.input_limit_bytes)?;
        self.prepare_contribution(&contribution).await?;
        let availability = self.runtime.assess(&contribution.sha256, &contribution.local_id,
            input,
            serde_json::json!({ "origin": if background { "background" } else { "manual" },
                "settings": serde_json::from_str::<serde_json::Value>(&request.settings_snapshot_json)?,
                "formats": serde_json::from_str::<serde_json::Value>(&request.inventory_json)?,
            }).to_string(), request.parameters.to_string()).await?;
        if !matches!(availability, super::OperationAvailability::Ready) {
            return Err(crate::failure::FailureCode::UnsupportedInput
                .failure()
                .into());
        }
        if !background && contribution.declaration.execution == ExecutionClass::CapabilityBacked {
            self.consume_invocation(
                &contribution,
                &request.transformer_id,
                &request.clip_id,
                &request.source_id,
                None,
                request
                    .invocation_token
                    .as_deref()
                    .ok_or_else(|| crate::failure::FailureCode::PermissionRequired.failure())?,
            )
            .map_err(|_| crate::failure::FailureCode::PermissionRequired.failure())?;
        }
        super::jobs::enqueue(
            repo,
            request,
            &contribution.package_id,
            &contribution.sha256,
            &contribution.version,
            if background { 1 } else { 0 },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_durable_transform(
        &self,
        repo: &HistoryRepository,
        job_id: &str,
        claim: i64,
        package_id: &str,
        package_sha256: &str,
        contribution_id: &str,
        source_id: &str,
        parameters: serde_json::Value,
        background: bool,
        cancellation: crate::providers::contracts::generation::GenerationCancellation,
        execution_telemetry: &mut Option<ExecutionTelemetry>,
    ) -> Result<super::jobs::DurableExecution> {
        let contribution = self
            .contributions(repo, ContributionKind::Transformer)
            .await?
            .into_iter()
            .find(|item| {
                item.package_id == package_id
                    && item.sha256 == package_sha256
                    && item.id == contribution_id
            })
            .ok_or_else(|| crate::failure::FailureCode::StaleContext.failure())?;
        *execution_telemetry = Some(ExecutionTelemetry {
            context: contribution.telemetry.clone(),
            state: FailureState::default(),
        });
        super::manifest::validate_parameters(
            &contribution.declaration.parameter_schema,
            &parameters,
        )
        .map_err(|_| crate::failure::FailureCode::InvalidParameters.failure())?;
        let source_clip_id: String =
            sqlx::query_scalar("SELECT source_clip_id FROM extension_jobs WHERE id=?")
                .bind(job_id)
                .fetch_one(&repo.pool)
                .await?;
        if background && crate::ai::privacy::restricted(repo, &source_clip_id).await? {
            return Err(crate::failure::FailureCode::PermissionRequired
                .failure()
                .into());
        }
        let (input, _) = repo
            .source_representation(&source_clip_id, source_id)
            .await?;
        if matches!(input.payload, CapturedPayload::Files(_)) {
            bail!("extension job source is unsupported");
        }
        if !accepts(&contribution.declaration, &input, None) {
            bail!("extension job source no longer matches transformer");
        }
        let app_row = sqlx::query(
            "SELECT app_platform,app_id,app_display_name,settings_json,inventory_json FROM extension_jobs WHERE id=?",
        )
        .bind(job_id)
        .fetch_optional(&repo.pool)
        .await?;
        let package_path: String =
            sqlx::query_scalar("SELECT relative_path FROM extension_installs WHERE package_id=?")
                .bind(package_id)
                .fetch_one(&repo.pool)
                .await?;
        let package = self.store.load(Path::new(&package_path))?;
        let source_allowed = package.manifest.permissions.source_application;
        let source_application = if source_allowed {
            app_row.as_ref().and_then(|row| {
                Some(serde_json::json!({
                    "platform": row.get::<Option<String>,_>(0)?,
                    "id": row.get::<Option<String>,_>(1)?,
                    "displayName": row.get::<Option<String>,_>(2)?,
                }))
            })
        } else {
            None
        };
        let settings: serde_json::Value =
            serde_json::from_str(&app_row.as_ref().context("job missing")?.get::<String, _>(3))?;
        let inventory: serde_json::Value =
            serde_json::from_str(&app_row.as_ref().context("job missing")?.get::<String, _>(4))?;
        let mut package_state = serde_json::Map::new();
        let mut existing_state = std::collections::BTreeMap::new();
        if package.manifest.permissions.package_state {
            for row in sqlx::query(
                "SELECT state_key,value_json FROM extension_package_state WHERE package_id=?",
            )
            .bind(package_id)
            .fetch_all(&repo.pool)
            .await?
            {
                let key: String = row.get(0);
                let value: String = row.get(1);
                package_state.insert(key.clone(), serde_json::from_str(&value)?);
                existing_state.insert(key, value);
            }
        }
        let context_json = serde_json::json!({
            "operationId": job_id,
            "origin": if background { "background" } else { "manual" },
            "sourceApplication": source_application,
            "settings": settings,
            "formats": inventory,
            "packageState": package_state,
        })
        .to_string();
        let mut broker = self.runtime_broker_context(repo, &contribution).await?;
        broker.generation_cancellation = cancellation;
        if crate::ai::privacy::restricted(repo, &source_clip_id).await? {
            broker.decision_allowed = false;
        }
        if contribution.declaration.execution == ExecutionClass::Local {
            broker.http_permissions.clear();
            broker.write_permissions.clear();
            broker.generation_allowed = false;
            broker.decision_allowed = false;
        }
        let state_schemas = broker.state_schemas.clone();
        let state_allowed = broker.state_allowed;
        let input = representation(input, contribution.declaration.input_limit_bytes)?;
        self.prepare_contribution(&contribution).await?;
        let result = super::flow::run(
            repo,
            &self.runtime,
            job_id,
            claim,
            &contribution.sha256,
            &contribution.local_id,
            input,
            context_json,
            serde_json::to_string(&parameters)?,
            broker,
        )
        .await;
        match result {
            Ok(result) => {
                self.success(repo, &contribution).await?;
                let state_writes: std::collections::BTreeMap<String, Option<String>> = result
                    .state_writes_json
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or_default();
                if !state_allowed && !state_writes.is_empty() {
                    return Err(crate::failure::FailureCode::PermissionRequired
                        .failure()
                        .into());
                }
                for (key, value) in &state_writes {
                    let schema = state_schemas
                        .get(key)
                        .context("package state key is undeclared")?;
                    if let Some(value) = value {
                        if value.len() > 8192 {
                            return Err(crate::failure::FailureCode::ResourceLimit
                                .failure()
                                .into());
                        }
                        super::manifest::validate_state_value(
                            schema,
                            &serde_json::from_str(value)?,
                        )?;
                        existing_state.insert(key.clone(), value.clone());
                    } else {
                        existing_state.remove(key);
                    }
                }
                if existing_state.len() > 64
                    || existing_state
                        .iter()
                        .map(|(key, value)| key.len() + value.len())
                        .sum::<usize>()
                        > 128 * 1024
                {
                    return Err(crate::failure::FailureCode::ResourceLimit.failure().into());
                }
                if result.view_json.as_ref().is_some_and(|view| {
                    view.len() > 16_384 || serde_json::from_str::<serde_json::Value>(view).is_err()
                }) {
                    return Err(crate::failure::FailureCode::InvalidOutput.failure().into());
                }
                Ok(super::jobs::DurableExecution {
                    output_ids: result
                        .outputs
                        .iter()
                        .map(|output| output.id.clone())
                        .collect(),
                    outputs: extension_outputs(result.outputs)
                        .map_err(|_| crate::failure::FailureCode::InvalidOutput.failure())?,
                    state_writes,
                    view_json: result.view_json,
                })
            }
            Err(error) => {
                if error
                    .downcast_ref::<super::flow::GuestExecutionError>()
                    .is_some()
                    && crate::failure::OperationFailure::from_error(&error)
                        .code
                        .is_guest_fault()
                {
                    let state = self
                        .failure(repo, &contribution, &error, true, None)
                        .await?;
                    if let Some(telemetry) = execution_telemetry {
                        telemetry.state = state;
                    }
                }
                Err(error)
            }
        }
    }

    pub async fn list_durable_results(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
    ) -> Result<Vec<super::ExtensionJobSummary>> {
        super::jobs::list(repo, clip_id).await
    }

    pub async fn cancel_durable_job(&self, repo: &HistoryRepository, job_id: &str) -> Result<()> {
        super::jobs::cancel(repo, job_id).await
    }

    pub async fn delete_durable_result(
        &self,
        repo: &HistoryRepository,
        job_id: &str,
    ) -> Result<()> {
        super::jobs::delete(repo, job_id).await
    }

    pub async fn promote_durable_result(
        &self,
        repo: &HistoryRepository,
        job_id: &str,
        request_id: &str,
    ) -> Result<String> {
        super::jobs::promote(repo, job_id, request_id).await
    }

    pub async fn automation_rules(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
    ) -> Result<(i64, Vec<super::ApplicationRule>)> {
        let revision: i64 = sqlx::query_scalar(
            "SELECT configuration_revision FROM extension_package_revisions WHERE package_id=?",
        )
        .bind(package_id)
        .fetch_optional(&repo.pool)
        .await?
        .unwrap_or(0);
        let rows = sqlx::query("SELECT rule_id,activation_id,app_platform,app_id,app_display_name,enabled,parameters_json,revision,setup_kind,setup_ref,setup_label,default_view,reason_code,condition_question,rule_order FROM extension_automation_rules WHERE package_id=? ORDER BY rule_order,rule_id")
            .bind(package_id).fetch_all(&repo.pool).await?;
        let rules = rows
            .into_iter()
            .map(|row| {
                Ok(super::ApplicationRule {
                    condition_question: row.get(13),
                    order: row.get(14),
                    id: row.get(0),
                    activation_id: row.get(1),
                    application: row.get::<Option<String>, _>(2).map(|platform| {
                        super::SourceApplication {
                            platform,
                            id: row.get(3),
                            display_name: row.get(4),
                        }
                    }),
                    enabled: row.get::<i64, _>(5) != 0,
                    parameters: serde_json::from_str(&row.get::<String, _>(6))?,
                    revision: row.get(7),
                    setup_kind: row.get(8),
                    setup_ref: row.get(9),
                    setup_label: row.get(10),
                    default_view: row.get(11),
                    reason_code: row.get(12),
                })
            })
            .collect::<Result<_>>()?;
        Ok((revision, rules))
    }

    pub async fn set_automation_rules(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        expected_revision: i64,
        mut rules: Vec<super::ApplicationRule>,
    ) -> Result<i64> {
        if rules.len() > 64 {
            bail!("extension automation rules exceed 64 entries");
        }
        let package_row = sqlx::query(
            "SELECT id,relative_path,sha256 FROM extension_installs WHERE package_id=?",
        )
        .bind(package_id)
        .fetch_optional(&repo.pool)
        .await?
        .context("extension is not installed")?;
        let package = self
            .store
            .load(Path::new(&package_row.get::<String, _>(1)))?;
        if !package.manifest.permissions.background_clip_created
            || !package.manifest.permissions.selected_input
        {
            bail!("automation requires declared background and selected input permissions");
        }
        let mut rule_ids = std::collections::BTreeSet::new();
        for rule in &rules {
            if !rule_ids.insert(&rule.id) {
                bail!("automation rule IDs must be unique");
            }
            if let Some(application) = &rule.application {
                valid_rule_application(application)?;
            }
            super::automation::validate_condition(rule.condition_question.as_deref())?;
            if rule.enabled
                && rule.condition_question.is_some()
                && !crate::ai::decision::available(repo).await?
            {
                bail!("missing_decision_preset");
            }
        }
        let mut tx = repo.pool.begin().await?;
        let current: i64 = sqlx::query_scalar(
            "SELECT configuration_revision FROM extension_package_revisions WHERE package_id=?",
        )
        .bind(package_id)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(0);
        if current != expected_revision {
            bail!("extension automation settings changed; reload and try again");
        }
        for rule in &mut rules {
            if rule.id.is_empty() || rule.id.len() > 120 {
                bail!("automation rule ID is invalid");
            }
            match resolve_rule_setup(&mut tx, &package.manifest, rule).await {
                Ok((parameters, label, view)) => {
                    rule.parameters = parameters;
                    rule.setup_label = label;
                    rule.default_view = view;
                    rule.reason_code = None;
                }
                Err(error) if rule.enabled => return Err(error),
                Err(_) => {
                    let old=sqlx::query("SELECT parameters_json,setup_label,default_view,reason_code FROM extension_automation_rules WHERE package_id=? AND rule_id=?")
                        .bind(package_id).bind(&rule.id).fetch_optional(&mut *tx).await?;
                    rule.parameters = old
                        .as_ref()
                        .map(|row| serde_json::from_str(&row.get::<String, _>(0)))
                        .transpose()?
                        .unwrap_or(serde_json::json!({}));
                    rule.setup_label = old
                        .as_ref()
                        .map(|row| row.get(1))
                        .unwrap_or_else(|| "Unavailable setup".into());
                    rule.default_view = old
                        .as_ref()
                        .map(|row| row.get(2))
                        .unwrap_or_else(|| "result_only".into());
                    rule.reason_code = old
                        .as_ref()
                        .and_then(|row| row.get::<Option<String>, _>(3))
                        .or_else(|| Some("setup_unavailable".into()));
                }
            }
        }
        let next = current + 1;
        sqlx::query("DELETE FROM extension_automation_rules WHERE package_id=?")
            .bind(package_id)
            .execute(&mut *tx)
            .await?;
        let has_enabled_rules = rules.iter().any(|rule| rule.enabled);
        for (position, rule) in rules.into_iter().enumerate() {
            sqlx::query("INSERT INTO extension_automation_rules(package_id,rule_id,activation_id,app_platform,app_id,app_display_name,enabled,parameters_json,setup_kind,setup_ref,setup_label,default_view,reason_code,revision,updated_at,condition_question,rule_order) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")
                .bind(package_id).bind(rule.id).bind(rule.activation_id).bind(rule.application.as_ref().map(|app| &app.platform)).bind(rule.application.as_ref().map(|app| &app.id)).bind(rule.application.as_ref().map(|app| &app.display_name)).bind(rule.enabled as i64).bind(serde_json::to_string(&rule.parameters)?).bind(rule.setup_kind).bind(rule.setup_ref).bind(rule.setup_label).bind(rule.default_view).bind(rule.reason_code).bind(next).bind(now_ms()).bind(rule.condition_question).bind(position as i64).execute(&mut *tx).await?;
        }
        if has_enabled_rules {
            for (kind, value) in [("background_clip_created", "clip.created")] {
                sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?,?,?,?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                    .bind(package_row.get::<String,_>(0)).bind(package_row.get::<String,_>(2))
                    .bind(kind).bind(value).bind(now_ms()).execute(&mut *tx).await?;
            }
            let mut grants = Vec::new();
            if package.manifest.permissions.source_application {
                grants.push(("source_application", "normalized".to_string()));
            }
            if package.manifest.permissions.package_state {
                grants.push(("package_state", "declared".into()));
            }
            grants.extend(
                package
                    .manifest
                    .permissions
                    .http
                    .iter()
                    .map(|permission| ("http", permission.origin.clone())),
            );
            grants.extend(
                package
                    .manifest
                    .permissions
                    .external_writes
                    .iter()
                    .map(|permission| ("external_write", permission.origin.clone())),
            );
            for (kind, value) in grants {
                sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?,?,?,?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                    .bind(package_row.get::<String,_>(0)).bind(package_row.get::<String,_>(2)).bind(kind).bind(value).bind(now_ms()).execute(&mut *tx).await?;
            }
            for provider in &package.manifest.permissions.providers {
                sqlx::query("INSERT INTO extension_permission_grants(extension_id,package_sha256,permission_kind,permission_value,granted_at) VALUES(?,?,?,?,?) ON CONFLICT DO UPDATE SET granted_at=excluded.granted_at")
                    .bind(package_row.get::<String,_>(0)).bind(package_row.get::<String,_>(2))
                    .bind("provider").bind(provider).bind(now_ms()).execute(&mut *tx).await?;
            }
        }
        sqlx::query("INSERT INTO extension_package_revisions(package_id,configuration_revision,grant_revision,updated_at) VALUES(?,?,1,?) ON CONFLICT(package_id) DO UPDATE SET configuration_revision=excluded.configuration_revision,updated_at=excluded.updated_at")
            .bind(package_id).bind(next).bind(now_ms()).execute(&mut *tx).await?;
        sqlx::query("UPDATE extension_jobs SET status='cancelled',reason_code='automation_rule_disabled',completed_at=?,updated_at=?,claim_generation=claim_generation+1 WHERE package_id=? AND automation_rule_id IS NOT NULL AND status IN ('pending','running','waiting_provider','waiting_write_review') AND NOT EXISTS(SELECT 1 FROM extension_jobs_with_enabled_automation a WHERE a.job_id=extension_jobs.id)")
            .bind(now_ms()).bind(now_ms()).bind(package_id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(next)
    }

    async fn automation_input(
        &self,
        repo: &HistoryRepository,
        event: &sqlx::sqlite::SqliteRow,
    ) -> Result<bool> {
        let (_, package) = self
            .package_for_settings(repo, event.get::<&str, _>("package_id"))
            .await?;
        let Some(activation) = package
            .manifest
            .activations
            .iter()
            .find(|a| a.id == event.get::<String, _>("activation_id"))
        else {
            return Ok(false);
        };
        let Some(transformer) = package
            .manifest
            .contributions
            .iter()
            .find(|t| t.id == activation.transformer_id)
        else {
            return Ok(false);
        };
        if !activation.applications.is_empty()
            && !activation.applications.iter().any(|app| {
                Some(&app.platform) == event.get::<Option<String>, _>("app_platform").as_ref()
                    && Some(&app.id) == event.get::<Option<String>, _>("app_id").as_ref()
            })
        {
            return Ok(false);
        }
        let clip_id: String = event.get("source_clip_id");
        let constrained = activation
            .matchers
            .iter()
            .chain(transformer.matchers.iter())
            .any(|m| !m.facet_ids.is_empty());
        if constrained {
            crate::contributions::detect_clip(repo, &clip_id).await?;
            self.detect_clip(repo, &clip_id).await?;
        }
        let clip = repo.detail(&clip_id).await?;
        for representation_detail in &clip.representations {
            let Ok((input, _)) = repo
                .source_representation(&clip_id, &representation_detail.id)
                .await
            else {
                continue;
            };
            let facets: Vec<String> = sqlx::query_scalar(
                "SELECT f.facet_id FROM content_clip_facets f JOIN content_detection_jobs j ON j.representation_id=f.source_representation_id AND j.detector_id=f.detector_id AND j.detector_version=f.detector_version AND j.status='completed' WHERE f.source_representation_id=?",
            )
            .bind(&representation_detail.id)
            .fetch_all(&repo.pool)
            .await?;
            if std::iter::once(None)
                .chain(facets.iter().map(|id| Some(id.as_str())))
                .any(|facet| {
                    activation
                        .matchers
                        .iter()
                        .any(|m| matcher_accepts(m, &input, facet))
                        && accepts(transformer, &input, facet)
                })
            {
                sqlx::query("UPDATE extension_activation_events SET source_representation_id=? WHERE event_id=? AND package_id=? AND activation_id=? AND evaluation_claim=? AND status='pending'")
                    .bind(&representation_detail.id).bind(event.get::<String,_>("event_id")).bind(event.get::<String,_>("package_id")).bind(event.get::<String,_>("activation_id")).bind(event.get::<i64,_>("evaluation_claim")).execute(&repo.pool).await?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn test_automation_rules(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        activation_id: &str,
        rules: Vec<super::ApplicationRule>,
        application: Option<super::SourceApplication>,
        text: String,
    ) -> Result<Vec<super::automation::RuleEvaluation>> {
        if rules.len() > 64 {
            bail!("automation_rule_limit");
        }
        if let Some(app) = &application {
            valid_rule_application(app)?;
        }
        let (_, package) = self.package_for_settings(repo, package_id).await?;
        let mut tx = repo.pool.begin().await?;
        let mut candidates = Vec::new();
        for rule in rules
            .iter()
            .filter(|r| r.enabled && r.activation_id == activation_id)
        {
            super::automation::validate_condition(rule.condition_question.as_deref())?;
            let (parameters, label, view) =
                resolve_rule_setup(&mut tx, &package.manifest, rule).await?;
            candidates.push(super::automation::Candidate {
                rule_id: rule.id.clone(),
                condition_question: rule.condition_question.clone(),
                order: rule.order,
                application: rule.application.clone(),
                parameters,
                setup_label: label,
                default_view: view,
            });
        }
        tx.rollback().await?;
        let candidates = super::automation::ordered(candidates, application.as_ref());
        ai_test_input(&text)?;
        Ok(super::automation::test_rules(repo, &text, &candidates).await)
    }

    pub async fn retry_automation(
        &self,
        repo: &HistoryRepository,
        package_id: &str,
        event_id: &str,
        activation_id: &str,
    ) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("UPDATE extension_activation_events SET status='pending',reason_code=NULL,lease_until=0,updated_at=? WHERE event_id=? AND package_id=? AND activation_id=? AND status='failed' RETURNING source_clip_id")
            .bind(now_ms()).bind(event_id).bind(package_id).bind(activation_id).fetch_optional(&repo.pool).await?)
    }

    pub async fn enqueue_capture_automations(
        &self,
        repo: &HistoryRepository,
        clip_id: &str,
    ) -> Result<Vec<String>> {
        // Let the worker run a queued transformer between condition evaluations.
        let limit = if clip_id.is_empty() { 1 } else { 100 };
        let events = sqlx::query("SELECT * FROM extension_activation_events WHERE status='pending' AND lease_until<=? AND (?='' OR source_clip_id=?) ORDER BY captured_at,event_id LIMIT ?")
            .bind(now_ms()).bind(clip_id).bind(clip_id).bind(limit).fetch_all(&repo.pool).await?;
        let mut processed = Vec::new();
        for event in events {
            let event_id: String = event.get("event_id");
            let package_id: String = event.get("package_id");
            let activation_id: String = event.get("activation_id");
            let source_clip_id: String = event.get("source_clip_id");
            let claimed=sqlx::query("UPDATE extension_activation_events SET evaluation_claim=evaluation_claim+1,lease_until=?,updated_at=? WHERE event_id=? AND package_id=? AND activation_id=? AND status='pending' AND lease_until<=?")
                .bind(now_ms()+180_000).bind(now_ms()).bind(&event_id).bind(&package_id).bind(&activation_id).bind(now_ms()).execute(&repo.pool).await?.rows_affected();
            if claimed == 0 {
                continue;
            }
            processed.push(source_clip_id.clone());
            let event=sqlx::query("SELECT * FROM extension_activation_events WHERE event_id=? AND package_id=? AND activation_id=?")
                .bind(&event_id).bind(&package_id).bind(&activation_id).fetch_one(&repo.pool).await?;
            let claim: i64 = event.get("evaluation_claim");
            let request_id = event
                .get::<Option<String>, _>("request_id")
                .unwrap_or_else(|| {
                    super::automation::request_id(&event_id, &package_id, &activation_id)
                });
            if sqlx::query_scalar::<_, String>("SELECT id FROM extension_jobs WHERE request_id=? UNION SELECT job_id FROM extension_automation_dispatches WHERE request_id=? LIMIT 1")
                .bind(&request_id).bind(&request_id)
                .fetch_optional(&repo.pool)
                .await?
                .is_some()
            {
                sqlx::query("UPDATE extension_activation_events SET status='completed',reason_code='scheduled',lease_until=0,updated_at=? WHERE event_id=? AND package_id=? AND activation_id=? AND evaluation_claim=? AND status='pending'")
                    .bind(now_ms()).bind(&event_id).bind(&package_id).bind(&activation_id).bind(claim).execute(&repo.pool).await?;
                continue;
            }

            let key = super::automation::EventKey {
                event: &event_id,
                package: &package_id,
                activation: &activation_id,
                claim,
            };
            let eligibility = match super::automation::live(repo, &key).await {
                Ok(()) => self.automation_input(repo, &event).await,
                Err(error) => Err(error),
            };
            if !matches!(eligibility, Ok(true)) {
                let (status, reason) = match &eligibility {
                    Ok(false) => ("skipped", "ineligible"),
                    Err(error) if error.to_string() == "automation_privacy_restricted" => {
                        ("skipped", "privacy_restricted")
                    }
                    Err(error) if error.to_string() == "automation_stale" => {
                        ("skipped", "stale_context")
                    }
                    _ => ("failed", "prepare_failed"),
                };
                sqlx::query("UPDATE extension_activation_events SET status=?,reason_code=?,lease_until=0,updated_at=? WHERE event_id=? AND package_id=? AND activation_id=? AND evaluation_claim=? AND status='pending'")
                    .bind(status).bind(reason).bind(now_ms()).bind(&event_id).bind(&package_id).bind(&activation_id).bind(claim).execute(&repo.pool).await?;
                continue;
            }
            let event=sqlx::query("SELECT * FROM extension_activation_events WHERE event_id=? AND package_id=? AND activation_id=?")
                .bind(&event_id).bind(&package_id).bind(&activation_id).fetch_one(&repo.pool).await?;
            let selected = super::automation::select_event(repo, &key, &event).await;
            let candidate = match selected {
                Ok(Some(candidate)) => candidate,
                outcome => {
                    let reason = match &outcome {
                        Ok(None) => "no_match",
                        Err(error) => super::automation::decision_reason(error),
                        Ok(Some(_)) => unreachable!("matching candidate handled above"),
                    };
                    let status = if matches!(
                        reason,
                        "no_match" | "no_text" | "privacy_restricted" | "stale_context"
                    ) {
                        "skipped"
                    } else {
                        "failed"
                    };
                    sqlx::query("UPDATE extension_activation_events SET status=?,reason_code=?,lease_until=0,updated_at=? WHERE event_id=? AND package_id=? AND activation_id=? AND evaluation_claim=? AND status='pending'")
                        .bind(status).bind(reason).bind(now_ms()).bind(&event_id).bind(&package_id).bind(&activation_id).bind(claim).execute(&repo.pool).await?;
                    continue;
                }
            };
            sqlx::query("UPDATE extension_activation_events SET rule_id=?,selected_rule_id=?,parameters_json=?,setup_label=?,default_view=?,updated_at=? WHERE event_id=? AND package_id=? AND activation_id=? AND evaluation_claim=? AND status='pending'")
                .bind(&candidate.rule_id).bind(&candidate.rule_id).bind(serde_json::to_string(&candidate.parameters)?).bind(&candidate.setup_label).bind(&candidate.default_view).bind(now_ms()).bind(&event_id).bind(&package_id).bind(&activation_id).bind(claim).execute(&repo.pool).await?;
            let event=sqlx::query("SELECT * FROM extension_activation_events WHERE event_id=? AND package_id=? AND activation_id=?")
                .bind(&event_id).bind(&package_id).bind(&activation_id).fetch_one(&repo.pool).await?;
            if crate::ai::privacy::restricted(repo, &source_clip_id).await? {
                sqlx::query("UPDATE extension_activation_events SET status='skipped',reason_code='privacy_restricted',updated_at=? WHERE event_id=? AND package_id=? AND activation_id=? AND evaluation_claim=?")
                    .bind(now_ms()).bind(&event_id).bind(&package_id).bind(&activation_id).bind(claim).execute(&repo.pool).await?;
                continue;
            }
            let application = event
                .get::<Option<String>, _>("app_platform")
                .map(|platform| super::SourceApplication {
                    platform,
                    id: event.get("app_id"),
                    display_name: event
                        .get::<Option<String>, _>("app_display_name")
                        .unwrap_or_else(|| "Application".into()),
                });
            let checksum: String = event.get("package_sha256");
            let _configuration_revision: i64 = event.get("configuration_revision");
            let grant_revision: i64 = event.get("grant_revision");
            let rule_id: String = event.get("rule_id");
            let parameters_json: String = event.get("parameters_json");
            let is_new_clip = event.get::<i64, _>("is_new_clip") != 0;
            let active = sqlx::query("SELECT i.relative_path,i.source FROM extension_installs i JOIN extension_runtime_state s ON s.extension_id=i.id JOIN extension_automation_rules r ON r.package_id=i.package_id LEFT JOIN extension_package_revisions p ON p.package_id=i.package_id WHERE i.package_id=? AND i.sha256=? AND i.enabled=1 AND s.status='ready' AND r.rule_id=? AND r.activation_id=? AND r.enabled=1 AND (r.app_platform IS NULL OR (r.app_platform=? AND r.app_id=?)) AND COALESCE(p.grant_revision,0)=? AND EXISTS(SELECT 1 FROM extension_permission_grants g WHERE g.extension_id=i.id AND g.package_sha256=i.sha256 AND g.permission_kind='background_clip_created' AND g.permission_value='clip.created')")
                .bind(&package_id).bind(&checksum).bind(&rule_id).bind(&activation_id)
                .bind(application.as_ref().map(|app| &app.platform)).bind(application.as_ref().map(|app| &app.id)).bind(grant_revision)
                .fetch_optional(&repo.pool).await?;
            let mut reason = "ineligible";
            if let Some(active) = active {
                if let Ok(package) = self.store.load(Path::new(&active.get::<String, _>(0))) {
                    if let Some(activation) = package
                        .manifest
                        .activations
                        .iter()
                        .find(|item| item.id == activation_id)
                    {
                        let app_matches = activation.applications.is_empty()
                            || activation.applications.iter().any(|selector| {
                                application.as_ref().is_some_and(|app| {
                                    selector.platform == app.platform && selector.id == app.id
                                })
                            });
                        if app_matches {
                            if let Some(transformer) = package
                                .manifest
                                .contributions
                                .iter()
                                .find(|item| item.id == activation.transformer_id)
                            {
                                if let Ok(clip) = repo.detail(&source_clip_id).await {
                                    let facet_constrained = activation
                                        .matchers
                                        .iter()
                                        .chain(transformer.matchers.iter())
                                        .any(|matcher| !matcher.facet_ids.is_empty());
                                    let mut detection_checked = false;
                                    for representation_detail in &clip.representations {
                                        let Ok((input, _)) = repo
                                            .source_representation(
                                                &source_clip_id,
                                                &representation_detail.id,
                                            )
                                            .await
                                        else {
                                            continue;
                                        };
                                        if facet_constrained && !detection_checked {
                                            detection_checked = true;
                                            if crate::contributions::detect_clip(
                                                repo,
                                                &source_clip_id,
                                            )
                                            .await
                                            .is_err()
                                                || self
                                                    .detect_clip(repo, &source_clip_id)
                                                    .await
                                                    .is_err()
                                            {
                                                reason = "detection_failed";
                                                break;
                                            }
                                        }
                                        let facet_ids: Vec<String> = if facet_constrained {
                                            sqlx::query_scalar("SELECT f.facet_id FROM content_clip_facets f JOIN content_detection_jobs j ON j.representation_id=f.source_representation_id AND j.detector_id=f.detector_id AND j.detector_version=f.detector_version AND j.status='completed' WHERE f.source_representation_id=?")
                                                .bind(&representation_detail.id)
                                                .fetch_all(&repo.pool)
                                                .await?
                                        } else {
                                            Vec::new()
                                        };
                                        let eligible = std::iter::once(None)
                                            .chain(facet_ids.iter().map(|id| Some(id.as_str())))
                                            .any(|facet_id| {
                                                activation.matchers.iter().any(|matcher| {
                                                    matcher_accepts(matcher, &input, facet_id)
                                                }) && accepts(transformer, &input, facet_id)
                                            });
                                        if !eligible {
                                            continue;
                                        }
                                        let context_json = serde_json::json!({
                                            "operationId": &event_id,
                                            "origin": "background",
                                            "isNewClip": is_new_clip,
                                            "settings": self.package_settings(repo, &package_id).await?,
                                            "formats": format_inventory(&clip.representations),
                                            "sourceApplication": if package.manifest.permissions.source_application { application.as_ref() } else { None },
                                        }).to_string();
                                        let Ok(prepared_input) =
                                            representation(input, transformer.input_limit_bytes)
                                        else {
                                            reason = "input_too_large";
                                            break;
                                        };
                                        if self
                                            .prepare_package(&package, &active.get::<String, _>(1))
                                            .await
                                            .is_err()
                                        {
                                            reason = "prepare_failed";
                                            break;
                                        }
                                        let assessed = self
                                            .runtime
                                            .assess(
                                                &checksum,
                                                &activation.transformer_id,
                                                prepared_input,
                                                context_json,
                                                parameters_json.clone(),
                                            )
                                            .await;
                                        let ready = match assessed {
                                            Ok(super::OperationAvailability::Ready) => true,
                                            Ok(
                                                super::OperationAvailability::Hidden
                                                | super::OperationAvailability::Disabled(_),
                                            ) => false,
                                            Err(_) => {
                                                reason = "prepare_failed";
                                                break;
                                            }
                                        };
                                        if !ready {
                                            reason = "guest_skipped";
                                            break;
                                        }
                                        let parameters: serde_json::Value =
                                            serde_json::from_str(&parameters_json)?;
                                        let request = super::EnqueueExtensionJob {
                                            clip_id: source_clip_id.clone(),
                                            source_id: representation_detail.id.clone(),
                                            transformer_id: package
                                                .manifest
                                                .qualified_contribution_id(
                                                    &activation.transformer_id,
                                                ),
                                            parameters,
                                            request_id: Some(request_id.clone()),
                                            regenerate: false,
                                            invocation_token: None,
                                            capture_application: application.clone(),
                                            automation_rule_id: Some(rule_id.clone()),
                                            settings_snapshot_json: String::new(),
                                            settings_snapshot_revision: None,
                                            inventory_json: String::new(),
                                            setup_id: None,
                                            display_label: Some(event.get("setup_label")),
                                            default_view: Some(event.get("default_view")),
                                            result_controls: Vec::new(),
                                        };
                                        super::automation::live(repo, &key).await?;
                                        if self
                                            .enqueue_durable_transform(repo, request, true)
                                            .await
                                            .is_ok()
                                        {
                                            reason = "scheduled";
                                        } else {
                                            reason = "enqueue_failed";
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            sqlx::query("UPDATE extension_activation_events SET status=?,reason_code=?,updated_at=?,lease_until=0 WHERE event_id=? AND package_id=? AND activation_id=? AND evaluation_claim=? AND status='pending'")
                .bind(match reason { "scheduled" => "completed", "prepare_failed" | "enqueue_failed" | "detection_failed" => "failed", _ => "skipped" })
                .bind(reason).bind(now_ms()).bind(&event_id).bind(&package_id).bind(&activation_id).bind(claim)
                .execute(&repo.pool).await?;
        }
        Ok(processed)
    }
}

fn ai_test_input(text: &str) -> Result<()> {
    crate::ai::decision::validate(&crate::ai::decision::DecisionRequest {
        text: text.into(),
        question: "Test automation".into(),
    })?;
    if crate::contributions::contains_secret(text) {
        bail!("automation_privacy_restricted");
    }
    Ok(())
}

fn setup_display_label(operation: &str, setup: &str) -> String {
    let label = format!("{operation} \u{b7} {setup}");
    let mut end = label.len().min(120);
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    label[..end].to_owned()
}

async fn resolve_rule_setup(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    manifest: &super::ExtensionManifest,
    rule: &super::ApplicationRule,
) -> Result<(serde_json::Value, String, String)> {
    resolve_setup_reference(
        tx,
        manifest,
        &rule.activation_id,
        &rule.setup_kind,
        &rule.setup_ref,
    )
    .await
}

async fn resolve_setup_reference(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    manifest: &super::ExtensionManifest,
    activation_id: &str,
    setup_kind: &str,
    setup_ref: &str,
) -> Result<(serde_json::Value, String, String)> {
    if setup_ref.is_empty() || setup_ref.len() > 120 {
        bail!("automation setup reference is invalid");
    }
    let activation = manifest
        .activations
        .iter()
        .find(|item| item.id == activation_id)
        .context("automation rule references an unknown activation")?;
    let transformer = manifest
        .contributions
        .iter()
        .find(|item| item.id == activation.transformer_id)
        .context("automation operation is unavailable")?;
    let (parameters, label, view) = match setup_kind {
        "builtin" => {
            let setup = transformer
                .setups
                .iter()
                .find(|item| item.id == setup_ref)
                .context("built-in setup is unavailable")?;
            (
                setup.parameters.clone(),
                setup.display_name.clone(),
                setup.default_view.unwrap_or(transformer.default_view),
            )
        }
        "saved" => {
            let row = sqlx::query("SELECT parameters_json,label,default_view FROM extension_transform_setups WHERE id=? AND package_id=? AND transformer_id=?")
                .bind(setup_ref).bind(&manifest.package_id).bind(manifest.qualified_contribution_id(&transformer.id)).fetch_optional(&mut **tx).await?.context("saved setup is unavailable; choose another setup")?;
            (
                serde_json::from_str(&row.get::<String, _>(0))?,
                row.get(1),
                if row.get::<String, _>(2) == "compare" {
                    super::ResultView::Compare
                } else {
                    super::ResultView::ResultOnly
                },
            )
        }
        _ => bail!("automation setup kind is invalid"),
    };
    let parameters = super::parameters::normalize(
        &transformer.parameter_schema,
        &transformer.parameter_ui,
        &parameters,
    )
    .context("complete this setup and save it before using automation")?;
    Ok((
        parameters,
        setup_display_label(&transformer.display_name, &label),
        match view {
            super::ResultView::Compare => "compare",
            super::ResultView::ResultOnly => "result_only",
        }
        .into(),
    ))
}

fn valid_rule_application(application: &super::SourceApplication) -> Result<()> {
    let prefix = match application.platform.as_str() {
        "windows" => "exe:",
        "macos" => "bundle:",
        "linux_x11" => "wmclass:",
        _ => bail!("automation application platform is invalid"),
    };
    if !application.id.starts_with(prefix)
        || application.id.len() > 256
        || application.display_name.is_empty()
        || application.display_name.len() > 256
        || application
            .id
            .chars()
            .chain(application.display_name.chars())
            .any(char::is_control)
    {
        bail!("automation application identity is invalid");
    }
    Ok(())
}

fn select_action_source(
    declaration: &ManifestContribution,
    active_source_id: &str,
    active_facet_id: Option<&str>,
    sources: &[(String, i64, i64, CapturedRepresentation)],
    facets: &[crate::contributions::FacetDescriptor],
) -> Option<(String, CapturedRepresentation, Option<String>)> {
    if let Some((id, _, _, source)) = sources.iter().find(|(id, _, _, source)| {
        id == active_source_id && accepts(declaration, source, active_facet_id)
    }) {
        return Some((
            id.clone(),
            source.clone(),
            active_facet_id.map(str::to_string),
        ));
    }

    sources
        .iter()
        .flat_map(|(id, capture_priority, ordinal, source)| {
            std::iter::once(None)
                .chain(
                    facets
                        .iter()
                        .filter(move |facet| facet.source_representation_id == *id)
                        .map(Some),
                )
                .filter_map(move |facet| {
                    let facet_id = facet.map(|facet| facet.id.as_str());
                    accepts(declaration, source, facet_id).then(|| {
                        (
                            Reverse(match_specificity(declaration, source, facet_id)),
                            *capture_priority,
                            *ordinal,
                            id,
                            source,
                            facet_id,
                        )
                    })
                })
        })
        .min_by_key(|(specificity, capture_priority, ordinal, _, _, _)| {
            (*specificity, *capture_priority, *ordinal)
        })
        .map(|(_, _, _, id, source, facet_id)| {
            (id.clone(), source.clone(), facet_id.map(str::to_string))
        })
}

fn accepts(
    declaration: &ManifestContribution,
    input: &CapturedRepresentation,
    facet_id: Option<&str>,
) -> bool {
    declaration.matchers.is_empty()
        || declaration
            .matchers
            .iter()
            .any(|matcher| matcher_accepts(matcher, input, facet_id))
}

fn matcher_accepts(
    matcher: &ContributionMatcher,
    input: &CapturedRepresentation,
    facet_id: Option<&str>,
) -> bool {
    let native = input.native_type.as_deref().unwrap_or_default();
    let capability = crate::clipboard::capabilities::resolve(&input.platform, None, native);
    (matcher.mime_types.is_empty()
        || input
            .canonical_mime_type
            .as_ref()
            .is_some_and(|mime| matcher.mime_types.iter().any(|value| value == mime)))
        && (matcher.format_keys.is_empty()
            || matcher
                .format_keys
                .iter()
                .any(|value| value == &input.format_key))
        && (matcher.capability_ids.is_empty()
            || capability.is_some_and(|capability| {
                matcher
                    .capability_ids
                    .iter()
                    .any(|value| value == &capability.id)
            }))
        && (matcher.format_families.is_empty()
            || capability.is_some_and(|capability| {
                matcher
                    .format_families
                    .iter()
                    .any(|value| value == &capability.family)
            }))
        && (matcher.facet_ids.is_empty()
            || facet_id.is_some_and(|id| matcher.facet_ids.iter().any(|value| value == id)))
        && (matcher.storage_kinds.is_empty()
            || matcher.storage_kinds.iter().any(|value| {
                matches!(
                    (&input.payload, value.as_str()),
                    (CapturedPayload::Text(_), "text")
                        | (CapturedPayload::Binary(_), "binary_asset")
                        | (CapturedPayload::Files(_), "file_list")
                )
            }))
}

fn match_specificity(
    declaration: &ManifestContribution,
    input: &CapturedRepresentation,
    facet_id: Option<&str>,
) -> i32 {
    declaration
        .matchers
        .iter()
        .filter(|matcher| matcher_accepts(matcher, input, facet_id))
        .map(|matcher| {
            if !matcher.facet_ids.is_empty() {
                500
            } else if !matcher.capability_ids.is_empty() {
                400
            } else if !matcher.format_keys.is_empty() {
                300
            } else if !matcher.format_families.is_empty() {
                200
            } else if !matcher.mime_types.is_empty() {
                100
            } else {
                50
            }
        })
        .max()
        .unwrap_or(0)
}

fn purpose_name(value: Option<ViewPurpose>) -> &'static str {
    match value.unwrap_or(ViewPurpose::Diagnostic) {
        ViewPurpose::Faithful => "faithful",
        ViewPurpose::Structured => "structured",
        ViewPurpose::Semantic => "semantic",
        ViewPurpose::Source => "source",
        ViewPurpose::Diagnostic => "diagnostic",
    }
}

fn surface_name(value: RenderSurface) -> &'static str {
    match value {
        RenderSurface::Detail => "detail",
        RenderSurface::Compact => "compact",
    }
}

fn execution_name(value: ExecutionClass) -> &'static str {
    match value {
        ExecutionClass::Local => "local",
        ExecutionClass::CapabilityBacked => "capability_backed",
    }
}

fn action_effect_name(value: ActionEffect) -> &'static str {
    match value {
        ActionEffect::Copy => "copy",
        ActionEffect::OpenHttpsUrl => "open_https_url",
        ActionEffect::Notification => "notification",
        ActionEffect::OpenDialog => "open_dialog",
        ActionEffect::ComposeEmail => "compose_email",
        ActionEffect::DialPhone => "dial_phone",
    }
}

fn contains_protected_secret(body: &[u8], secrets: &[Vec<u8>]) -> bool {
    secrets.iter().any(|secret| {
        !secret.is_empty()
            && body
                .windows(secret.len())
                .any(|candidate| candidate == secret)
    })
}

fn action_outcome(value: ExtensionActionResult) -> ActionOutcome {
    match value {
        ExtensionActionResult::OpenHttpsUrl(url) => ActionOutcome::OpenHttpsUrl(url),
        ExtensionActionResult::Notification { level, message } => {
            ActionOutcome::Notification { level, message }
        }
    }
}

fn validate_action_outcome(
    contribution: &ActiveContribution,
    outcome: &ActionOutcome,
) -> Result<()> {
    let effect = match outcome {
        ActionOutcome::OpenHttpsUrl(url) => {
            let parsed = url::Url::parse(url).context("action URL is invalid")?;
            if parsed.scheme() != "https" || parsed.host_str().is_none() || url.len() > 2048 {
                bail!("extension actions may open only bounded HTTPS URLs");
            }
            let requested_origin = parsed.origin().ascii_serialization();
            let permitted = contribution
                .external_navigation_origins
                .iter()
                .any(|origin| {
                    url::Url::parse(origin)
                        .map(|value| value.origin().ascii_serialization() == requested_origin)
                        .unwrap_or(false)
                });
            if !permitted {
                bail!("extension action requested an undeclared external navigation origin");
            }
            ActionEffect::OpenHttpsUrl
        }
        ActionOutcome::Notification { level, message } => {
            if !matches!(level.as_str(), "info" | "success" | "warning" | "error")
                || message.is_empty()
                || message.chars().count() > 512
            {
                bail!("extension notification is invalid");
            }
            ActionEffect::Notification
        }
        ActionOutcome::OpenDialog => ActionEffect::OpenDialog,
        ActionOutcome::ComposeEmail(address) => {
            validate_email_address(address)?;
            ActionEffect::ComposeEmail
        }
        ActionOutcome::DialPhone(number) => {
            validate_phone_number(number)?;
            ActionEffect::DialPhone
        }
    };
    if !contribution.declaration.effects.contains(&effect) {
        bail!("extension action requested an undeclared effect");
    }
    Ok(())
}

fn facet_string_value(
    facet: Option<&crate::contributions::FacetDescriptor>,
    pointer: &str,
) -> Result<String> {
    let value = facet
        .context("typed host action requires its bound facet")?
        .payload
        .pointer(pointer)
        .and_then(serde_json::Value::as_str)
        .context("typed host action facet value is missing or is not a string")?;
    if value.is_empty() || value.len() > 2_048 {
        bail!("typed host action facet value exceeds its limits");
    }
    Ok(value.to_owned())
}

fn validate_email_address(value: &str) -> Result<()> {
    let value = value.trim();
    let Some((local, domain)) = value.split_once('@') else {
        bail!("compose_email facet value is not a valid email address");
    };
    if value.len() > 320
        || local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || value.contains(['\r', '\n', ' ', '\t'])
    {
        bail!("compose_email facet value is not a valid email address");
    }
    Ok(())
}

fn validate_phone_number(value: &str) -> Result<()> {
    let value = value.trim();
    let digit_count = value.chars().filter(char::is_ascii_digit).count();
    if value.is_empty()
        || value.len() > 64
        || !(3..=15).contains(&digit_count)
        || !value.chars().all(|character| {
            character.is_ascii_digit() || matches!(character, '+' | '-' | '(' | ')' | ' ' | '.')
        })
    {
        bail!("dial_phone facet value is not a valid phone number");
    }
    Ok(())
}

fn format_inventory(
    representations: &[crate::history::RepresentationDetail],
) -> Vec<serde_json::Value> {
    representations
        .iter()
        .map(|item| {
            serde_json::json!({
                "formatKey": item.format_key,
                "mimeType": item.canonical_mime_type,
                "storageKind": item.storage_kind,
                "byteLength": item.byte_length,
                "capabilityId": item.capability_id,
                "formatFamily": item.format_family,
            })
        })
        .collect()
}

fn extension_outputs(
    outputs: Vec<super::ExtensionOutputRepresentation>,
) -> Result<Vec<CapturedRepresentation>> {
    let outputs = outputs
        .into_iter()
        .map(|output| {
            if output.mime_type.is_empty() || !output.format_key.starts_with("mime:") {
                bail!("extension output must use a MIME format key")
            }
            let payload = match output.content {
                ExtensionContent::Text(value) => CapturedPayload::Text(value),
                ExtensionContent::Binary(value) => CapturedPayload::Binary(value),
                ExtensionContent::Files(_) => bail!("extensions cannot emit file lists"),
            };
            Ok(CapturedRepresentation {
                format_key: output.format_key,
                canonical_mime_type: Some(output.mime_type),
                native_type: None,
                platform: platform().into(),
                capture_priority: 10,
                payload,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if outputs.len() > 8 || outputs.iter().map(payload_bytes).sum::<usize>() > MAX_OUTPUT_BYTES {
        bail!("extension output exceeds host limits");
    }
    Ok(outputs)
}

fn representation(
    value: CapturedRepresentation,
    input_limit_bytes: usize,
) -> Result<ExtensionRepresentation> {
    let content = match value.payload {
        CapturedPayload::Text(value) => ExtensionContent::Text(value),
        CapturedPayload::Binary(value) => ExtensionContent::Binary(value),
        CapturedPayload::Files(value) => ExtensionContent::Files(value),
    };
    let size = match &content {
        ExtensionContent::Text(value) => value.len(),
        ExtensionContent::Binary(value) => value.len(),
        ExtensionContent::Files(value) => value.iter().map(String::len).sum(),
    };
    if size > input_limit_bytes {
        return Err(crate::failure::FailureCode::InputLimit.failure().into());
    }
    Ok(ExtensionRepresentation {
        format_key: value.format_key,
        mime_type: value.canonical_mime_type,
        storage_kind: match content {
            ExtensionContent::Text(_) => "text",
            ExtensionContent::Binary(_) => "binary_asset",
            ExtensionContent::Files(_) => "file_list",
        }
        .into(),
        content,
    })
}

fn package_telemetry(
    package: &super::packages::ExtensionPackage,
    source: &str,
) -> ExtensionTelemetryContext {
    ExtensionTelemetryContext {
        package_id: package.manifest.package_id.clone(),
        package_name: package.manifest.display_name.clone(),
        package_version: package.manifest.version.clone(),
        package_sha256: package.sha256.clone(),
        installation_source: if source == "registry" {
            "registry"
        } else {
            "local"
        }
        .into(),
        contribution_id: String::new(),
        contribution_version: String::new(),
        contribution_kind: String::new(),
    }
}

fn extension_telemetry(
    package: &super::packages::ExtensionPackage,
    declaration: &ManifestContribution,
    source: &str,
) -> ExtensionTelemetryContext {
    ExtensionTelemetryContext {
        contribution_id: package.manifest.qualified_contribution_id(&declaration.id),
        contribution_version: declaration.version.clone(),
        contribution_kind: match declaration.kind {
            ContributionKind::Detector => "detector",
            ContributionKind::Renderer => "renderer",
            ContributionKind::Transformer => "transformer",
            ContributionKind::Action => "action",
        }
        .into(),
        ..package_telemetry(package, source)
    }
}

fn render_model(value: ExtensionRenderModel) -> Result<RenderModel> {
    Ok(match value {
        ExtensionRenderModel::Text(text) => RenderModel::Text { text },
        ExtensionRenderModel::Code { language, text } => RenderModel::Code { language, text },
        ExtensionRenderModel::Markdown(markdown) => RenderModel::Markdown { markdown },
        ExtensionRenderModel::Table { columns, rows } => RenderModel::Table { columns, rows },
        ExtensionRenderModel::Tree(value) => RenderModel::Tree {
            value: serde_json::from_str(&value).context("extension tree is not JSON")?,
        },
        ExtensionRenderModel::KeyValue(entries) => {
            validate_key_value(&entries)?;
            RenderModel::KeyValue { entries }
        }
        ExtensionRenderModel::Image => RenderModel::Error {
            message: "community image renderers must reference a host-owned preview artifact"
                .into(),
        },
        ExtensionRenderModel::Error(message) => RenderModel::Error {
            message: message.chars().take(512).collect(),
        },
    })
}

fn leading_visual(value: ExtensionLeadingVisual) -> Result<LeadingVisual> {
    Ok(match value {
        ExtensionLeadingVisual::None => LeadingVisual::None,
        ExtensionLeadingVisual::HostIcon(name) => {
            super::manifest::valid_host_icon(&name)?;
            LeadingVisual::HostIcon { name }
        }
        ExtensionLeadingVisual::Swatch {
            red,
            green,
            blue,
            alpha,
        } => LeadingVisual::Swatch {
            red,
            green,
            blue,
            alpha,
        },
        ExtensionLeadingVisual::InputThumbnail => LeadingVisual::InputThumbnail,
        ExtensionLeadingVisual::Monogram(text) => {
            if text.chars().count() == 0 || text.chars().count() > 2 {
                bail!("extension monogram must contain one or two characters");
            }
            LeadingVisual::Monogram { text }
        }
    })
}

fn validate_key_value(entries: &[(String, String)]) -> Result<()> {
    if entries.len() > 32
        || entries.iter().any(|(key, value)| {
            key.is_empty() || key.chars().count() > 80 || value.chars().count() > 500
        })
    {
        bail!("extension key/value model exceeds host limits");
    }
    Ok(())
}

fn validate_compact(
    value: super::ExtensionCompactModel,
    input: &CapturedRepresentation,
) -> Result<CompactPresentation> {
    if value
        .title
        .as_ref()
        .is_some_and(|text| text.chars().count() > 120)
        || value
            .subtitle
            .as_ref()
            .is_some_and(|text| text.chars().count() > 200)
        || value
            .badge
            .as_ref()
            .is_some_and(|text| text.chars().count() > 32)
        || value.accessibility_label.is_empty()
        || value.accessibility_label.chars().count() > 160
    {
        bail!("extension compact presentation exceeds host field limits");
    }
    if matches!(value.leading, ExtensionLeadingVisual::InputThumbnail)
        && !(matches!(input.payload, CapturedPayload::Binary(_))
            && input
                .canonical_mime_type
                .as_deref()
                .is_some_and(|mime| mime.starts_with("image/")))
    {
        bail!("input thumbnail requires a managed image representation");
    }
    Ok(CompactPresentation {
        leading: leading_visual(value.leading)?,
        title: value.title,
        subtitle: value.subtitle,
        badge: value.badge,
        accessibility_label: value.accessibility_label,
    })
}

fn apply_declared_compact_leading(
    model: &mut CompactPresentation,
    declared_host_icon: Option<LeadingVisual>,
    has_package_icon: bool,
) {
    if has_package_icon {
        model.leading = LeadingVisual::None;
    } else if let Some(leading) = declared_host_icon {
        model.leading = leading;
    }
}

fn platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux_x11"
    }
}

fn summary_from_manifest(
    manifest: super::ExtensionManifest,
    source: InstallSource,
    enabled: bool,
    status: RuntimeStatus,
) -> ExtensionSummary {
    let permission_fingerprint = permission_fingerprint(&manifest);
    ExtensionSummary {
        package_id: manifest.package_id,
        version: manifest.version,
        display_name: manifest.display_name,
        description: manifest.description,
        icon_svg: None,
        icon_svg_dark: None,
        source,
        enabled,
        status,
        http_origins: manifest
            .permissions
            .http
            .iter()
            .map(|permission| permission.origin.clone())
            .collect(),
        credential_labels: manifest
            .permissions
            .credentials
            .iter()
            .map(|permission| permission.label.clone())
            .collect(),
        unavailable_contributions: manifest
            .contributions
            .iter()
            .filter(|item| item.execution == ExecutionClass::CapabilityBacked)
            .map(|item| item.display_name.clone())
            .collect(),
        checksum: None,
        external_navigation_origins: manifest
            .permissions
            .external_navigation
            .iter()
            .map(|permission| permission.origin.clone())
            .collect(),
        providers: manifest.permissions.providers,
        settings: manifest.settings,
        permission_fingerprint,
    }
}

fn version_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    match (Version::parse(left), Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        _ => left.cmp(right),
    }
}

fn registry_from_summary(value: &ExtensionSummary) -> RegistryPackage {
    RegistryPackage {
        package_id: value.package_id.clone(),
        version: value.version.clone(),
        api_version: super::API_VERSION.into(),
        display_name: value.display_name.clone(),
        description: value.description.clone(),
        release_url: String::new(),
        sha256: value.checksum.clone().unwrap_or_default(),
        contributions: Vec::new(),
        http_origins: value.http_origins.clone(),
        external_navigation_origins: value.external_navigation_origins.clone(),
        credential_labels: value.credential_labels.clone(),
        providers: value.providers.clone(),
        publisher: None,
        categories: Vec::new(),
        tags: Vec::new(),
        published_at: None,
        updated_at: None,
        archive_size_bytes: None,
        license: None,
        homepage_url: None,
        repository_url: None,
        documentation_url: None,
        icon_assets: None,
        permission_fingerprint: Some(value.permission_fingerprint.clone()),
        portable_settings: Vec::new(),
    }
}
fn payload_bytes(value: &CapturedRepresentation) -> usize {
    match &value.payload {
        CapturedPayload::Text(value) => value.len(),
        CapturedPayload::Binary(value) => value.len(),
        CapturedPayload::Files(value) => value.iter().map(String::len).sum(),
    }
}

fn should_quarantine(quarantine_after_repeated_failures: bool, failures: i64) -> bool {
    quarantine_after_repeated_failures && failures >= 3
}

fn format_input_limit(limit: usize) -> String {
    if limit < 1024 {
        format!("Input exceeds this action's {limit} byte limit")
    } else if limit < 1024 * 1024 {
        format!("Input exceeds this action's {} KiB limit", limit / 1024)
    } else {
        format!(
            "Input exceeds this action's {} MiB limit",
            limit / (1024 * 1024)
        )
    }
}

fn setting_value_is_valid(setting: &super::ExtensionSetting, value: &serde_json::Value) -> bool {
    super::manifest::validate_setting_value(setting, value).is_ok()
}

fn extension_credential_entry(package_id: &str, credential_id: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(
        "com.infiniti.clipsx.extension",
        &format!("{package_id}:{credential_id}"),
    )
    .map_err(Into::into)
}

fn dialog_authorization_key(
    action_id: &str,
    clip_id: &str,
    source_id: &str,
    facet_id: Option<&str>,
) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}",
        action_id,
        clip_id,
        source_id,
        facet_id.unwrap_or_default()
    )
}

async fn download_release(entry: &RegistryPackage) -> Result<Vec<u8>> {
    super::packages::validate_release_url(&entry.release_url)?;
    let client = Client::builder()
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() >= RELEASE_REDIRECT_LIMIT {
                return attempt.error("too many package redirects");
            }
            if can_follow_release_redirect(attempt.url(), attempt.previous().len()) {
                attempt.follow()
            } else {
                attempt.error("package redirect leaves GitHub HTTPS hosts")
            }
        }))
        .build()?;
    let response = client
        .get(&entry.release_url)
        .send()
        .await?
        .error_for_status()?;
    let bytes = read_bounded_response(response, MAX_ARCHIVE_BYTES, "extension package").await?;
    if entry
        .archive_size_bytes
        .is_some_and(|expected| expected != bytes.len() as u64)
    {
        bail!("extension package download size does not match the reviewed registry");
    }
    Ok(bytes)
}

fn is_allowed_release_download_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| RELEASE_DOWNLOAD_HOSTS.contains(&host))
}

fn can_follow_release_redirect(url: &Url, previous_redirects: usize) -> bool {
    previous_redirects < RELEASE_REDIRECT_LIMIT && is_allowed_release_download_url(url)
}

fn registry_client() -> reqwest::Result<Client> {
    Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
}

async fn download_registry_file(
    client: &Client,
    url: &str,
    maximum_bytes: usize,
    description: &str,
) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("request {description}"))?;
    if !response.status().is_success() {
        bail!("{description} returned HTTP {}", response.status());
    }
    read_bounded_response(response, maximum_bytes, description)
        .await
        .with_context(|| format!("read {description}"))
}

async fn read_bounded_response(
    mut response: Response,
    maximum_bytes: usize,
    description: &str,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > maximum_bytes as u64)
    {
        bail!("{description} download exceeds its size limit");
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .unwrap_or_default()
            .min(maximum_bytes as u64) as usize,
    );
    while let Some(chunk) = response.chunk().await? {
        append_bounded_chunk(&mut bytes, &chunk, maximum_bytes, description)?;
    }
    Ok(bytes)
}

fn append_bounded_chunk(
    bytes: &mut Vec<u8>,
    chunk: &[u8],
    maximum_bytes: usize,
    description: &str,
) -> Result<()> {
    if chunk.len() > maximum_bytes.saturating_sub(bytes.len()) {
        bail!("{description} download exceeds its size limit");
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}

#[cfg(test)]
mod tests {
    async fn detection_fixture(
        ids: &[&str],
    ) -> (
        tempfile::TempDir,
        AppRoots,
        HistoryRepository,
        ExtensionService,
        String,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let roots = AppRoots {
            data: temp.path().join("data"),
            config: temp.path().join("config"),
        };
        crate::foundation::prepare(&roots).await.unwrap();
        let repo = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        let service = ExtensionService::new(&roots, &roots.data.join("extension-cache")).unwrap();
        let manifest: super::super::ExtensionManifest = serde_json::from_value(json!({
            "schemaVersion":3, "contractRevision":3, "apiVersion":"^3.2",
            "packageId":"example.startup", "version":"2.0.0", "displayName":"Startup fixture",
            "contributions": ids.iter().map(|id| json!({"id":id, "kind":"detector", "displayName":id, "emitsFacetIds":["fixture"], "matchers":[{"mimeTypes":["text/plain"]}]})).collect::<Vec<_>>()
        })).unwrap();
        manifest.validate().unwrap();
        let relative =
            std::path::PathBuf::from(format!("packages/example.startup/2.0.0/{}", "a".repeat(64)));
        let path = roots.extensions().join(&relative);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("clipsx-extension.toml"),
            toml::to_string(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(
            path.join("component.wasm"),
            super::super::test_component::bytes(),
        )
        .unwrap();
        let package = service.store.load(&relative).unwrap();
        service
            .persist_install(&repo, package, InstallSource::Developer, None)
            .await
            .unwrap();
        let (clip_id, _) = repo
            .capture(
                crate::history::CapturedSnapshot {
                    token: 1,
                    source_app_name: None,
                    source_app_id: None,
                    format_observations: vec![],
                    representations: ["text/plain", "text/html"]
                        .into_iter()
                        .map(|mime| CapturedRepresentation {
                            format_key: mime.into(),
                            canonical_mime_type: Some(mime.into()),
                            native_type: None,
                            platform: "windows".into(),
                            capture_priority: 1,
                            payload: CapturedPayload::Text("fixture".into()),
                        })
                        .collect(),
                },
                &crate::history::CaptureSettings::default(),
            )
            .await
            .unwrap();
        (temp, roots, repo, service, clip_id)
    }

    #[tokio::test]
    async fn mixed_representations_settle_once_and_restart_does_not_execute_guests() {
        let (_temp, roots, repo, service, _) = detection_fixture(&["detect", "unsupported"]).await;
        assert_eq!(service.redetect_outdated(&repo).await.unwrap(), 4);
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        let statuses: Vec<(String, i64)> = sqlx::query_as(
            "SELECT status,COUNT(*) FROM content_detection_jobs GROUP BY status ORDER BY status",
        )
        .fetch_all(&repo.pool)
        .await
        .unwrap();
        assert_eq!(
            statuses,
            vec![("completed".into(), 1), ("unsupported".into(), 3)]
        );
        repo.pool.close().await;
        let reopened = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        let service = ExtensionService::new(&roots, &roots.data.join("extension-cache")).unwrap();
        assert_eq!(service.redetect_outdated(&reopened).await.unwrap(), 0);
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(service.runtime.component(&"a".repeat(64)).is_none());
    }

    #[tokio::test]
    async fn detection_checks_each_version_and_preserves_explicit_force() {
        let (_temp, _, repo, service, clip) = detection_fixture(&["detect"]).await;
        assert_eq!(service.detect_clip(&repo, &clip).await.unwrap(), 2);
        assert_eq!(service.detect_clip(&repo, &clip).await.unwrap(), 0);
        assert_eq!(service.redetect_clip(&repo, &clip).await.unwrap(), 2);
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        let mut detectors = service
            .contributions(&repo, ContributionKind::Detector)
            .await
            .unwrap();
        detectors[0].version = "2.0.0".into();
        assert_eq!(
            service
                .detect_representations(&repo, &clip, &detectors, false)
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );
    }

    #[tokio::test]
    async fn unsupported_inputs_clear_old_facets_without_preparing_wasm() {
        let (_temp, _, repo, service, clip) = detection_fixture(&["detect"]).await;
        let mut detector = service
            .contributions(&repo, ContributionKind::Detector)
            .await
            .unwrap()
            .remove(0);
        detector.declaration.emits_facet_ids = vec!["fixture".into()];
        let representation: String = sqlx::query_scalar("SELECT id FROM clip_representations WHERE clip_id=? AND canonical_mime_type='text/plain'").bind(&clip).fetch_one(&repo.pool).await.unwrap();
        service
            .persist_detection(
                &repo,
                &representation,
                &detector,
                vec![super::super::ExtensionFacet {
                    id: "fixture".into(),
                    payload_json: r#"{"schemaVersion":1}"#.into(),
                }],
                "completed",
            )
            .await
            .unwrap();
        detector.version = "2.0.0".into();
        detector.declaration.input_limit_bytes = 1;
        assert_eq!(
            service
                .detect_representations(&repo, &clip, &[detector], false)
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM content_clip_facets")
                .fetch_one(&repo.pool)
                .await
                .unwrap(),
            0
        );
        assert!(service.runtime.component(&"a".repeat(64)).is_none());
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn stale_recovery_only_calls_the_unfinished_detector_and_keeps_failures_retryable() {
        let (_temp, _, repo, service, clip) = detection_fixture(&["detect", "trap"]).await;
        assert_eq!(service.detect_clip(&repo, &clip).await.unwrap(), 3);
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert_eq!(service.redetect_outdated(&repo).await.unwrap(), 0);
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );
        let failures: i64 = sqlx::query_scalar("SELECT consecutive_failures FROM extension_contribution_runtime_state WHERE contribution_id='example.startup/trap'").fetch_one(&repo.pool).await.unwrap();
        assert_eq!(failures, 2);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM content_detection_jobs WHERE detector_id='example.startup/trap' AND status='unsupported'").fetch_one(&repo.pool).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn contribution_and_setup_discovery_does_not_prepare_components() {
        let (_temp, _, repo, service, clip) = detection_fixture(&["detect"]).await;
        let contributions = service
            .contributions(&repo, ContributionKind::Detector)
            .await
            .unwrap();
        assert_eq!(contributions.len(), 1);
        assert!(service
            .list_transform_setups(&repo)
            .await
            .unwrap()
            .is_empty());
        let detail = repo.detail(&clip).await.unwrap();
        assert!(service
            .renderer_views(&repo, &clip, &detail, &[])
            .await
            .unwrap()
            .is_empty());
        assert!(service
            .runtime
            .component(&contributions[0].sha256)
            .is_none());
        assert_eq!(
            service
                .runtime
                .detection_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn oversized_render_input_is_rejected_before_component_preparation() {
        let (_temp, roots, repo, service, _) = detection_fixture(&["detect"]).await;
        let relative =
            std::path::PathBuf::from(format!("packages/example.startup/2.0.0/{}", "a".repeat(64)));
        let mut manifest = service.store.load(&relative).unwrap().manifest;
        let mut declaration = renderer(vec![ContributionMatcher {
            mime_types: vec!["text/plain".into()],
            ..Default::default()
        }]);
        declaration.input_limit_bytes = 1;
        manifest.contributions.push(declaration);
        manifest.validate().unwrap();
        fs::write(
            roots
                .extensions()
                .join(relative)
                .join("clipsx-extension.toml"),
            toml::to_string(&manifest).unwrap(),
        )
        .unwrap();
        let mut source = input();
        source.canonical_mime_type = Some("text/plain".into());
        let error = service
            .render(&repo, "example.startup/color-card", source, None)
            .await
            .unwrap_err();
        assert_eq!(
            crate::failure::OperationFailure::from_error(&error).code,
            crate::failure::FailureCode::InputLimit
        );
        assert!(service.runtime.component(&"a".repeat(64)).is_none());
    }

    fn telemetry_package() -> super::super::packages::ExtensionPackage {
        let manifest = serde_json::from_value(serde_json::json!({
            "schemaVersion": 3, "contractRevision": 3, "apiVersion": "^3.2",
            "packageId": "example.telemetry", "version": "2.0.0", "displayName": "Telemetry example",
            "contributions": [renderer(vec![ContributionMatcher { mime_types: vec!["text/plain".into()], ..Default::default() }])]
        })).unwrap();
        super::super::packages::ExtensionPackage {
            manifest,
            sha256: "a".repeat(64),
            relative_path: "private-path-sentinel".into(),
            component_path: None,
        }
    }

    #[test]
    fn metadata_snapshots_package_and_contribution_versions_independently() {
        let mut package = telemetry_package();
        package.manifest.validate().unwrap();
        let snapshot =
            extension_telemetry(&package, &package.manifest.contributions[0], "developer");
        package.manifest.version = "3.0.0".into();
        package.sha256 = "b".repeat(64);
        assert_eq!(snapshot.package_version, "2.0.0");
        assert_eq!(snapshot.contribution_version, "1.0.0");
        assert_eq!(snapshot.package_sha256, "a".repeat(64));
        assert_eq!(snapshot.installation_source, "local");
        assert!(package_telemetry(&package, "developer")
            .contribution_id
            .is_empty());
        assert_eq!(
            extension_telemetry(&package, &package.manifest.contributions[0], "registry")
                .installation_source,
            "registry"
        );
    }

    #[tokio::test]
    async fn custom_view_failures_require_the_original_unexpired_host_session() {
        let (temp, repo) = crate::sync::tests::repo().await;
        let roots = AppRoots {
            data: temp.path().join("data"),
            config: temp.path().join("config"),
        };
        let service = ExtensionService::new(&roots, &roots.data.join("extension-cache")).unwrap();
        let package = telemetry_package();
        let context =
            extension_telemetry(&package, &package.manifest.contributions[0], "developer");
        let token = "private-token-sentinel";
        service.custom_views.lock().unwrap().insert(
            token.into(),
            PendingCustomView {
                telemetry: context,
                label: "extension-test".into(),
                package_relative_path: package.relative_path,
                extension_id: "install-test".into(),
                package_id: package.manifest.package_id,
                package_sha256: package.sha256,
                clip_id: "private-clip-sentinel".into(),
                effects: vec![],
                http_permissions: vec![],
                credential_permissions: vec![],
                external_navigation_origins: vec![],
                providers: vec![],
                focus_on_ready: false,
                context_script: "private-content-sentinel".into(),
                expires_at: now_ms() + 60_000,
            },
        );
        let request = || BridgeRequest::ViewFailed {
            message: "private-content-sentinel".into(),
        };
        assert!(service
            .bridge_request(&repo, "main", token, request())
            .await
            .is_err());
        assert!(service
            .bridge_request(&repo, "extension-test", "spoofed-token", request())
            .await
            .is_err());
        assert!(matches!(
            service
                .bridge_request(&repo, "extension-test", token, request())
                .await
                .unwrap(),
            BridgeOutcome::ViewFailed(_)
        ));
        service
            .custom_views
            .lock()
            .unwrap()
            .get_mut(token)
            .unwrap()
            .expires_at = 0;
        assert!(service
            .bridge_request(&repo, "extension-test", token, request())
            .await
            .is_err());
    }

    #[tokio::test]
    #[ignore = "requires CLIPSX_TEST_EXTENSION_ARCHIVE pointing to the local Base64 archive"]
    async fn transformer_icons_inherit_package_identity_and_preserve_overrides() {
        let archive = std::env::var("CLIPSX_TEST_EXTENSION_ARCHIVE").unwrap();
        let temp = tempfile::tempdir().unwrap();
        let roots = AppRoots {
            data: temp.path().join("data"),
            config: temp.path().join("config"),
        };
        crate::foundation::prepare(&roots).await.unwrap();
        let repo = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        let service = ExtensionService::new(&roots, &roots.data.join("extension-cache")).unwrap();
        service.set_developer_mode(&repo, true).await.unwrap();
        service
            .install_local(&repo, Path::new(&archive))
            .await
            .unwrap();
        let mut items = service
            .contributions(&repo, ContributionKind::Transformer)
            .await
            .unwrap();
        let item = items
            .iter_mut()
            .find(|item| item.package_id == "infiniti.base64")
            .unwrap();
        assert!(item.declaration.icon.is_none());
        assert!(item.declaration.icon_assets.is_none());
        let (light, dark) = service.contribution_icons(item);
        assert!(light
            .as_deref()
            .is_some_and(|value| value.starts_with("data:image/svg+xml;base64,")));
        assert!(dark
            .as_deref()
            .is_some_and(|value| value.starts_with("data:image/svg+xml;base64,")));
        item.declaration.icon = Some("code".into());
        assert_eq!(service.contribution_icons(item), (None, None));
    }

    #[tokio::test]
    #[ignore = "requires CLIPSX_TEST_EXTENSION_ARCHIVE pointing to the local Rewrite archive"]
    async fn rewrite_saved_setup_rules_keep_accepted_capture_snapshots() {
        let archive = std::env::var("CLIPSX_TEST_EXTENSION_ARCHIVE").unwrap();
        let temp = tempfile::tempdir().unwrap();
        let roots = AppRoots {
            data: temp.path().join("data"),
            config: temp.path().join("config"),
        };
        crate::foundation::prepare(&roots).await.unwrap();
        let repo = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        let service = ExtensionService::new(&roots, &roots.data.join("extension-cache")).unwrap();
        service.set_developer_mode(&repo, true).await.unwrap();
        service
            .install_local(&repo, Path::new(&archive))
            .await
            .unwrap();
        let setup = service
            .save_transform_setup(
                &repo,
                None,
                None,
                "infiniti.rewrite/rewrite",
                "Technical",
                serde_json::json!({"preset":"custom", "custom_instruction":"Be concise"}),
                "compare",
            )
            .await
            .unwrap();
        let (revision, _) = service
            .automation_rules(&repo, "infiniti.rewrite")
            .await
            .unwrap();
        use crate::ai::{configuration, contracts::*};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = AiConnection {
            id: new_id(),
            name: "Fixture".into(),
            provider: AiProviderKind::Ollama,
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            enabled: true,
            options: AiConnectionOptions {
                organization: None,
                project: None,
            },
        };
        let preset = AiModelPreset {
            id: new_id(),
            name: "General".into(),
            connection_id: connection.id.clone(),
            model_id: "fixture".into(),
            purpose: AiModelPurpose::Decision,
            context_limit: 32768,
            output_limit: 4096,
            options: configuration::default_options(),
            capabilities: configuration::unknown_capabilities(),
        };
        configuration::import(
            &repo,
            AiConfiguration {
                version: 4,
                connections: vec![connection],
                presets: vec![preset.clone()],
                selections: AiSelections {
                    default_decision: Some(preset.id),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
        let router = axum::Router::new().route(
            "/v1/systemone",
            axum::routing::post(|bytes: axum::body::Bytes| async move {
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if body["questions"]
                    .to_string()
                    .contains("Should this fixture fail?")
                {
                    return "{}".to_owned();
                }
                let answers: serde_json::Map<String, serde_json::Value> = body["questions"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(|id| (id.clone(), serde_json::json!({"type":"noul","noul":0.9})))
                    .collect();
                serde_json::json!({"answers":answers}).to_string()
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let rule = super::super::ApplicationRule {
            condition_question: Some("Is this a draft?".into()),
            order: 0,
            id: "outlook-rule".into(),
            activation_id: "on-copy".into(),
            application: if std::env::var_os("CLIPSX_TEST_ALL_CLIPS").is_some() {
                None
            } else {
                Some(super::super::SourceApplication {
                    platform: "windows".into(),
                    id: "exe:outlook.exe".into(),
                    display_name: "Outlook".into(),
                })
            },
            enabled: true,
            setup_kind: "saved".into(),
            setup_ref: setup.id.clone(),
            setup_label: String::new(),
            default_view: "result_only".into(),
            reason_code: None,
            parameters: serde_json::json!({"forged":"ignored"}),
            revision: 0,
        };
        let mut second = rule.clone();
        second.id = "second-same-scope".into();
        second.condition_question = None;
        second.order = 1;
        second.setup_kind = "builtin".into();
        second.setup_ref = "business".into();
        let mut global = second.clone();
        global.id = "global-business".into();
        global.application = None;
        global.order = 2;
        let mut failed = global.clone();
        failed.id = "independent-failure".into();
        failed.order = 3;
        failed.condition_question = Some("Should this fixture fail?".into());
        service
            .set_automation_rules(
                &repo,
                "infiniti.rewrite",
                revision,
                vec![rule, second, global, failed],
            )
            .await
            .unwrap();
        let persisted = service
            .automation_rules(&repo, "infiniti.rewrite")
            .await
            .unwrap()
            .1;
        assert_eq!(persisted.len(), 4);
        assert_eq!(
            persisted.iter().map(|rule| rule.order).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        let capture = || crate::history::CapturedSnapshot {
            token: 1,
            source_app_name: Some("Outlook".into()),
            source_app_id: if std::env::var_os("CLIPSX_TEST_ALL_CLIPS").is_some() {
                None
            } else {
                Some("exe:outlook.exe".into())
            },
            format_observations: vec![],
            representations: vec![CapturedRepresentation {
                format_key: "mime:text/plain".into(),
                canonical_mime_type: Some("text/plain".into()),
                native_type: None,
                platform: "windows".into(),
                capture_priority: 1,
                payload: CapturedPayload::Text("Please review this change".into()),
            }],
        };
        let (clip, _) = repo
            .capture(capture(), &crate::history::CaptureSettings::default())
            .await
            .unwrap();
        service
            .save_transform_setup(
                &repo,
                Some(&setup.id),
                Some(setup.revision),
                "infiniti.rewrite/rewrite",
                "Technical v2",
                serde_json::json!({"preset":"custom", "custom_instruction":"Be detailed"}),
                "result_only",
            )
            .await
            .unwrap();
        assert!(service
            .save_transform_setup(
                &repo,
                Some(&setup.id),
                Some(setup.revision),
                "infiniti.rewrite/rewrite",
                "Stale",
                serde_json::json!({"preset":"business"}),
                "result_only"
            )
            .await
            .is_err());
        repo.capture(capture(), &crate::history::CaptureSettings::default())
            .await
            .unwrap();
        let snapshots = sqlx::query("SELECT parameters_json,setup_label,default_view,is_new_clip FROM extension_activation_events WHERE rule_id='outlook-rule' ORDER BY created_at,rowid").fetch_all(&repo.pool).await.unwrap();
        assert_eq!(snapshots.len(), 2);
        assert!(snapshots[0].get::<String, _>(0).contains("Be concise"));
        assert_eq!(snapshots[0].get::<String, _>(1), "Rewrite · Technical");
        assert_eq!(snapshots[0].get::<String, _>(2), "compare");
        assert_eq!(snapshots[1].get::<i64, _>(3), 0);
        assert!(snapshots[1].get::<String, _>(0).contains("Be detailed"));
        if std::env::var_os("CLIPSX_TEST_ALL_CLIPS").is_some() {
            // A later canonical observation must not replace an unknown captured source.
            sqlx::query("UPDATE clip_items SET source_app_platform='windows',source_app_id='exe:slack.exe',source_app_name='Slack' WHERE id=?").bind(&clip).execute(&repo.pool).await.unwrap();
        }
        let (first, concurrent) = tokio::join!(
            service.enqueue_capture_automations(&repo, &clip),
            service.enqueue_capture_automations(&repo, &clip)
        );
        first.unwrap();
        concurrent.unwrap();
        // Simulate a restart after enqueue but before the event status was committed.
        sqlx::query("UPDATE extension_activation_events SET status='pending',lease_until=0")
            .execute(&repo.pool)
            .await
            .unwrap();
        service
            .enqueue_capture_automations(&repo, &clip)
            .await
            .unwrap();
        let jobs = super::super::jobs::list(&repo, &clip).await.unwrap();
        assert_eq!(
            jobs.len(),
            3,
            "both saved setups run and identical Business attempts share one job"
        );
        let outcomes: Vec<(String, i64)> = sqlx::query_as("SELECT status,count(*) FROM extension_activation_events WHERE source_clip_id=? GROUP BY status ORDER BY status")
            .bind(&clip).fetch_all(&repo.pool).await.unwrap();
        assert_eq!(
            outcomes,
            vec![("completed".into(), 6), ("failed".into(), 2)]
        );
        let shared: i64 = sqlx::query_scalar("SELECT max(attempts) FROM (SELECT count(*) AS attempts FROM extension_automation_dispatches GROUP BY job_id)")
            .fetch_one(&repo.pool).await.unwrap();
        assert_eq!(shared, 4);
        assert!(repo.summary(&clip).await.unwrap().has_automation_failure);
        if std::env::var_os("CLIPSX_TEST_ALL_CLIPS").is_some() {
            let identified: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM extension_jobs WHERE source_clip_id=? AND app_id IS NOT NULL",
            )
            .bind(&clip)
            .fetch_one(&repo.pool)
            .await
            .unwrap();
            assert_eq!(
                identified, 0,
                "unknown capture identity must remain immutable"
            );
        }
        let old = jobs
            .iter()
            .find(|job| job.display_label == "Rewrite · Technical")
            .unwrap();
        assert_eq!(old.parameters["custom_instruction"], "Be concise");
        sqlx::query("UPDATE extension_jobs SET status='completed' WHERE id=?")
            .bind(&old.job_id)
            .execute(&repo.pool)
            .await
            .unwrap();
        service
            .delete_transform_setup(&repo, &setup.id)
            .await
            .unwrap();
        let (_, rules) = service
            .automation_rules(&repo, "infiniti.rewrite")
            .await
            .unwrap();
        assert!(!rules[0].enabled);
        assert_eq!(rules[0].reason_code.as_deref(), Some("setup_deleted"));
        let retained = super::super::jobs::list(&repo, &clip).await.unwrap();
        assert!(retained
            .iter()
            .any(|job| job.job_id == old.job_id && job.status == "completed"));
        assert!(retained.iter().any(|job| job.status == "cancelled"));
        let (revision, mut rules) = service
            .automation_rules(&repo, "infiniti.rewrite")
            .await
            .unwrap();
        for rule in &mut rules {
            rule.enabled = false;
        }
        service
            .set_automation_rules(&repo, "infiniti.rewrite", revision, rules)
            .await
            .unwrap();
        repo.capture(capture(), &crate::history::CaptureSettings::default())
            .await
            .unwrap();
        let event_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM extension_activation_events")
                .fetch_one(&repo.pool)
                .await
                .unwrap();
        assert_eq!(event_count, 8);
        let reopened = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        assert_eq!(
            service
                .automation_rules(&reopened, "infiniti.rewrite")
                .await
                .unwrap()
                .1[0]
                .setup_ref,
            setup.id
        );
        server.abort();
    }

    #[test]
    fn format_inventory_excludes_content_and_host_identifiers() {
        let representation: crate::history::RepresentationDetail = serde_json::from_value(serde_json::json!({
            "id":"opaque-source", "formatKey":"mime:text/plain", "canonicalMimeType":"text/plain",
            "nativeType":null, "storageKind":"text", "ordinal":0, "capturePriority":1,
            "byteLength":12, "textValue":"private-text", "fileReferences":["private-path"],
            "binaryFileId":"private-file", "sha256":"private-hash", "capabilityId":"text", "formatFamily":"text"
        })).unwrap();
        let inventory = super::format_inventory(&[representation]);
        let serialized = serde_json::to_string(&inventory).unwrap();
        assert_eq!(inventory[0]["byteLength"], 12);
        assert_eq!(inventory[0].as_object().unwrap().len(), 6);
        for secret in [
            "opaque-source",
            "private-text",
            "private-path",
            "private-file",
            "private-hash",
        ] {
            assert!(!serialized.contains(secret));
        }
    }
    use super::*;

    #[test]
    fn release_download_policy_accepts_only_known_github_https_hosts() {
        for value in [
            "https://github.com/azure06/clipsx-extensions/releases/download/v1/package.clipsx",
            "https://release-assets.githubusercontent.com/github-production-release-asset/package",
            "https://objects.githubusercontent.com/package",
            "https://github-releases.githubusercontent.com/package",
        ] {
            assert!(is_allowed_release_download_url(&Url::parse(value).unwrap()));
        }
        for value in [
            "http://release-assets.githubusercontent.com/package",
            "https://release-assets.githubusercontent.com.example.test/package",
            "https://example.test/package",
        ] {
            assert!(!is_allowed_release_download_url(
                &Url::parse(value).unwrap()
            ));
        }
        let github = Url::parse("https://github.com/package").unwrap();
        assert!(can_follow_release_redirect(
            &github,
            RELEASE_REDIRECT_LIMIT - 1
        ));
        assert!(!can_follow_release_redirect(
            &github,
            RELEASE_REDIRECT_LIMIT
        ));
    }

    #[test]
    fn bounded_download_rejects_the_chunk_that_crosses_the_limit() {
        let mut bytes = Vec::new();
        append_bounded_chunk(&mut bytes, b"1234", 5, "fixture").unwrap();
        assert!(append_bounded_chunk(&mut bytes, b"56", 5, "fixture").is_err());
        assert_eq!(bytes, b"1234");
    }

    #[test]
    fn action_state_probe_failures_never_quarantine_the_package() {
        assert!(!should_quarantine(false, 3));
        assert!(!should_quarantine(false, 300));
        assert!(!should_quarantine(true, 2));
        assert!(should_quarantine(true, 3));
    }

    #[test]
    fn small_action_limits_are_reported_without_rounding_to_zero() {
        assert_eq!(
            format_input_limit(2048),
            "Input exceeds this action's 2 KiB limit"
        );
    }

    #[tokio::test]
    async fn stale_detection_selects_only_missing_or_outdated_jobs() {
        let temp = tempfile::TempDir::new().unwrap();
        let roots = AppRoots {
            data: temp.path().join("data"),
            config: temp.path().join("config"),
        };
        crate::foundation::prepare(&roots).await.unwrap();
        let repo = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        let (clip_id, _) = repo
            .capture(
                crate::history::CapturedSnapshot {
                    token: 1,
                    source_app_name: None,
                    source_app_id: None,
                    format_observations: Vec::new(),
                    representations: vec![CapturedRepresentation {
                        format_key: "text/plain".into(),
                        canonical_mime_type: Some("text/plain".into()),
                        native_type: None,
                        platform: "windows".into(),
                        capture_priority: 1,
                        payload: CapturedPayload::Text("fixture".into()),
                    }],
                },
                &crate::history::CaptureSettings::default(),
            )
            .await
            .unwrap();
        let representation_id: String =
            sqlx::query_scalar("SELECT id FROM clip_representations WHERE clip_id=?")
                .bind(&clip_id)
                .fetch_one(&repo.pool)
                .await
                .unwrap();

        let missing = ExtensionService::outdated_clip_batch(
            &repo,
            "infiniti.fixture/detect",
            "1.0.0",
            None,
            100,
        )
        .await
        .unwrap();
        assert_eq!(missing.len(), 1);

        sqlx::query("INSERT INTO content_detection_jobs(id,representation_id,detector_id,detector_version,status,requested_at) VALUES(?,?,?,?, 'completed',?)")
            .bind(new_id())
            .bind(representation_id)
            .bind("infiniti.fixture/detect")
            .bind("1.0.0")
            .bind(now_ms())
            .execute(&repo.pool)
            .await
            .unwrap();
        assert!(ExtensionService::outdated_clip_batch(
            &repo,
            "infiniti.fixture/detect",
            "1.0.0",
            None,
            100,
        )
        .await
        .unwrap()
        .is_empty());
        assert_eq!(
            ExtensionService::outdated_clip_batch(
                &repo,
                "infiniti.fixture/detect",
                "2.0.0",
                None,
                100,
            )
            .await
            .unwrap()
            .len(),
            1
        );
    }

    fn input() -> CapturedRepresentation {
        CapturedRepresentation {
            format_key: "windows:HTML Format".into(),
            canonical_mime_type: Some("text/html".into()),
            native_type: Some("HTML Format".into()),
            platform: "windows".into(),
            capture_priority: 20,
            payload: CapturedPayload::Text("{\"color\":\"#ff0040\"}".into()),
        }
    }

    fn renderer(matchers: Vec<ContributionMatcher>) -> ManifestContribution {
        ManifestContribution {
            id: "color-card".into(),
            kind: ContributionKind::Renderer,
            display_name: "Color card".into(),
            version: "1.0.0".into(),
            matchers,
            emits_facet_ids: vec![],
            purpose: Some(ViewPurpose::Semantic),
            surfaces: vec![RenderSurface::Detail, RenderSurface::Compact],
            execution: ExecutionClass::Local,
            icon: Some("palette".into()),
            icon_asset: None,
            icon_assets: None,
            icon_scale: 1.0,
            placements: vec![],
            ui_surfaces: vec![],
            ui_entry: None,
            effects: vec![],
            handler: None,
            parameter_ui: vec![],
            setup_selector_parameter: None,
            parameter_schema: json!({}),
            input_limit_bytes: 1024 * 1024,
            setups: vec![],
            default_view: crate::extensions::ResultView::ResultOnly,
            result_controls: vec![],
        }
    }

    #[test]
    fn matcher_clauses_are_or_and_clause_fields_are_and() {
        let declaration = renderer(vec![
            ContributionMatcher {
                mime_types: vec!["text/html".into()],
                facet_ids: vec!["color".into()],
                ..Default::default()
            },
            ContributionMatcher {
                format_keys: vec!["mime:application/json".into()],
                ..Default::default()
            },
        ]);
        assert!(accepts(&declaration, &input(), Some("color")));
        assert!(!accepts(&declaration, &input(), Some("url")));
    }

    #[test]
    fn facet_scoped_transformer_requires_the_action_facet() {
        let mut declaration = renderer(vec![ContributionMatcher {
            facet_ids: vec!["infiniti.jwt-inspector.jwt".into()],
            ..Default::default()
        }]);
        declaration.kind = ContributionKind::Transformer;
        declaration.surfaces.clear();
        declaration.purpose = None;

        assert!(!accepts(&declaration, &input(), None));
        assert!(accepts(
            &declaration,
            &input(),
            Some("infiniti.jwt-inspector.jwt")
        ));
    }

    #[test]
    fn actions_fall_back_to_the_best_matching_clip_representation() {
        let declaration = renderer(vec![ContributionMatcher {
            mime_types: vec!["text/plain".into()],
            ..Default::default()
        }]);
        let plain_text = CapturedRepresentation {
            format_key: "mime:text/plain".into(),
            canonical_mime_type: Some("text/plain".into()),
            native_type: Some("Text".into()),
            platform: "windows".into(),
            capture_priority: 10,
            payload: CapturedPayload::Text("Visible text".into()),
        };
        let sources = vec![
            ("html".into(), 0, 0, input()),
            ("plain".into(), 10, 1, plain_text),
        ];

        let selected = select_action_source(&declaration, "html", None, &sources, &[]).unwrap();

        assert_eq!(selected.0, "plain");
        assert_eq!(
            selected.1.canonical_mime_type.as_deref(),
            Some("text/plain")
        );
        assert_eq!(selected.2, None);
    }

    #[test]
    fn actions_can_select_a_detected_facet_that_is_not_the_active_view() {
        let declaration = renderer(vec![ContributionMatcher {
            facet_ids: vec!["infiniti.base64.base64".into()],
            ..Default::default()
        }]);
        let sources = vec![("plain".into(), 10, 0, input())];
        let facets = vec![crate::contributions::FacetDescriptor {
            id: "infiniti.base64.base64".into(),
            display_name: "base64".into(),
            source_representation_id: "plain".into(),
            detector_id: "infiniti.base64/detect-base64".into(),
            detector_version: "1.6.0".into(),
            payload: json!({ "schemaVersion": 1 }),
        }];

        let selected =
            select_action_source(&declaration, "plain", None, &sources, &facets).unwrap();

        assert_eq!(selected.0, "plain");
        assert_eq!(selected.2.as_deref(), Some("infiniti.base64.base64"));
    }

    #[test]
    fn compact_models_are_bounded_and_thumbnail_is_host_owned() {
        let valid = validate_compact(
            super::super::ExtensionCompactModel {
                leading: ExtensionLeadingVisual::Swatch {
                    red: 255,
                    green: 0,
                    blue: 64,
                    alpha: 255,
                },
                title: Some("#FF0040".into()),
                subtitle: None,
                badge: Some("HEX".into()),
                accessibility_label: "Bright red color".into(),
            },
            &input(),
        );
        assert!(valid.is_ok());

        let invalid_thumbnail = validate_compact(
            super::super::ExtensionCompactModel {
                leading: ExtensionLeadingVisual::InputThumbnail,
                title: None,
                subtitle: None,
                badge: None,
                accessibility_label: "Preview".into(),
            },
            &input(),
        );
        assert!(invalid_thumbnail.is_err());
    }

    #[test]
    fn key_value_models_are_bounded() {
        let valid = render_model(ExtensionRenderModel::KeyValue(vec![(
            "Encoded".into(),
            "aGVsbG8=".into(),
        )]));
        assert!(valid.is_ok());

        let too_many = render_model(ExtensionRenderModel::KeyValue(
            (0..33)
                .map(|index| (format!("Field {index}"), "value".into()))
                .collect(),
        ));
        assert!(too_many.is_err());

        let too_long = render_model(ExtensionRenderModel::KeyValue(vec![(
            "Decoded".into(),
            "x".repeat(501),
        )]));
        assert!(too_long.is_err());
    }

    #[test]
    fn compact_storage_keeps_declared_package_icons_out_of_per_clip_json() {
        let icon = "data:image/svg+xml,".to_string() + &"x".repeat(3_000);
        let mut presentation = CompactPresentation {
            leading: LeadingVisual::Swatch {
                red: 1,
                green: 2,
                blue: 3,
                alpha: 255,
            },
            title: None,
            subtitle: None,
            badge: None,
            accessibility_label: "Extension view".into(),
        };

        apply_declared_compact_leading(&mut presentation, None, true);
        assert!(matches!(presentation.leading, LeadingVisual::None));
        let serialized = serde_json::to_string(&presentation).unwrap();
        assert!(serialized.len() <= 2048);
        assert!(!serialized.contains(&icon));
    }

    #[test]
    fn bridge_responses_do_not_reflect_secrets() {
        assert!(contains_protected_secret(
            b"authorization: secret-token",
            &[b"secret-token".to_vec()]
        ));
        assert!(!contains_protected_secret(
            b"ordinary response",
            &[b"secret-token".to_vec()]
        ));
    }
}
