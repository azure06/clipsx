//! M5 community extension packages. Packages are untrusted component-model
//! WebAssembly and receive no ambient host capabilities.

pub(crate) mod automation;
mod broker;
mod catalog;
mod flow;
pub(crate) mod jobs;
mod manifest;
mod packages;
mod parameters;
pub use parameters::ParameterField;
pub(crate) mod runtime;
mod service;
#[cfg(test)]
mod test_component;

pub use broker::{BrokerHttpRequest, BrokerHttpResponse};

pub use jobs::{
    ApplicationRule, EnqueueExtensionJob, ExtensionJobResult, ExtensionJobSummary,
    SavedTransformSetup, SourceApplication,
};
#[allow(unused_imports)]
pub use manifest::{
    ActionEffect, ActionHandler, ActionPlacement, ActivationEvent, ApplicationSelector,
    ContributionKind, ContributionMatcher, ExecutionClass, ExtensionActivation, ExtensionManifest,
    ExtensionSetting, ExtensionStateKey, ManifestContribution, RenderSurface, ResultControl,
    ResultView, SettingScope, TransformerSetup, UiSurface, ViewPurpose,
};
#[allow(unused_imports)]
pub use packages::{
    permission_fingerprint, ExtensionPackage, ExtensionPackageStore, InstallSource,
    RegistryIconAsset, RegistryIconAssets, RegistryIndex, RegistryPackage, RegistryPublisher,
    RegistryRevocation,
};
#[allow(unused_imports)]
pub use runtime::{
    ExtensionActionResult, ExtensionActionState, ExtensionCompactModel, ExtensionContent,
    ExtensionFacet, ExtensionLeadingVisual, ExtensionOutputRepresentation, ExtensionRenderModel,
    ExtensionRepresentation, ExtensionRuntime, OperationAvailability, OperationComplete,
    OperationProgress, StepCall, StepKind,
};
pub use service::{
    ActionInvocation, ActionOutcome, BridgeOutcome, BridgeRequest, ContextActionDescriptor,
    CredentialStatus, CustomViewSession, ExtensionService,
};

use serde::{Deserialize, Serialize};

mod api_version;
pub use api_version::API_VERSION;
pub const OFFICIAL_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/azure06/clipsx-registry/main/index.json";
pub const OFFICIAL_REGISTRY_SIGNATURES_URL: &str =
    "https://raw.githubusercontent.com/azure06/clipsx-registry/main/index.signatures.json";
pub(crate) const BUILTIN_MERMAID_PACKAGE_ID: &str = "infiniti.mermaid";

pub(crate) fn ensure_installable_package(package_id: &str) -> anyhow::Result<()> {
    if package_id == BUILTIN_MERMAID_PACKAGE_ID {
        anyhow::bail!("Mermaid previews are built into ClipsX");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeStatus {
    Ready,
    Quarantined,
    Incompatible,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionSummary {
    pub package_id: String,
    pub version: String,
    pub display_name: String,
    pub description: String,
    pub icon_svg: Option<String>,
    pub icon_svg_dark: Option<String>,
    pub source: InstallSource,
    pub enabled: bool,
    pub status: RuntimeStatus,
    pub http_origins: Vec<String>,
    pub credential_labels: Vec<String>,
    pub unavailable_contributions: Vec<String>,
    pub checksum: Option<String>,
    pub external_navigation_origins: Vec<String>,
    pub providers: Vec<String>,
    pub settings: Vec<ExtensionSetting>,
    pub permission_fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCatalog {
    pub packages: Vec<ExtensionCatalogEntry>,
    pub registry: RegistryStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionCatalogEntry {
    pub package: RegistryPackage,
    pub installed: Option<ExtensionSummary>,
    pub update: Option<RegistryPackage>,
    pub auto_update_eligible: bool,
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryStatus {
    pub schema_version: Option<u32>,
    pub cached: bool,
    pub last_successful_check_at: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionPackageDetail {
    pub installed: Option<ExtensionSummary>,
    pub package: Option<RegistryPackage>,
    pub actions: Vec<ContextActionDescriptor>,
    pub activations: Vec<ExtensionActivation>,
    pub transformers: Vec<TransformerConfiguration>,
    pub automation_permissions: manifest::ExtensionPermissions,
    pub automation_consent_required: bool,
    pub settings: serde_json::Value,
    pub credentials: Vec<CredentialStatus>,
    pub update: Option<RegistryPackage>,
    pub auto_update_mode: String,
    pub auto_update_eligible: bool,
    pub grants_revoked_on_update: bool,
    pub diagnostics: Vec<String>,
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransformerConfiguration {
    pub id: String,
    pub local_id: String,
    pub label: String,
    pub parameter_schema: serde_json::Value,
    pub parameter_ui: Vec<ParameterField>,
    pub setup_selector_parameter: Option<String>,
    pub setups: Vec<TransformerSetup>,
    pub default_view: ResultView,
    pub provider_available: bool,
}
