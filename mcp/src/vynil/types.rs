use chrono::{DateTime, Utc};
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ── Shared condition types ────────────────────────────────────────────────────

/// Kubernetes condition status values: "True", "False", "Unknown".
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
pub enum ConditionsStatus {
    #[default]
    #[serde(rename = "True")]
    True,
    #[serde(rename = "False")]
    False,
    #[serde(rename = "Unknown")]
    Unknown,
}

/// Unified condition type covering all instance kinds
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
pub enum InstanceConditionType {
    #[default]
    Ready,
    Installed,
    Backuped,
    Restored,
    AgentStarted,
    TofuInstalled,
    BeforeApplied,
    VitalApplied,
    ScalableApplied,
    InitFrom,
    ScheduleBackup,
    OtherApplied,
    RhaiApplied,
    PostApplied,
    CrdApplied,
    SystemApplied,
}

impl InstanceConditionType {
    /// Human-readable label for display in tool output.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Installed => "Installed",
            Self::Backuped => "Backuped",
            Self::Restored => "Restored",
            Self::AgentStarted => "AgentStarted",
            Self::TofuInstalled => "TofuInstalled",
            Self::BeforeApplied => "BeforeApplied",
            Self::VitalApplied => "VitalApplied",
            Self::ScalableApplied => "ScalableApplied",
            Self::InitFrom => "InitFrom",
            Self::ScheduleBackup => "ScheduleBackup",
            Self::OtherApplied => "OtherApplied",
            Self::RhaiApplied => "RhaiApplied",
            Self::PostApplied => "PostApplied",
            Self::CrdApplied => "CrdApplied",
            Self::SystemApplied => "SystemApplied",
        }
    }
}

/// Summarize a slice of conditions into a short status string.
/// Returns "Ready", "NOT READY — {detail}", or "Unknown".
#[must_use]
pub fn summarize_conditions(conditions: &[InstanceCondition]) -> String {
    if conditions.is_empty() {
        return "Unknown".into();
    }

    // Check for Ready=True
    for c in conditions {
        if c.condition_type == InstanceConditionType::Ready && c.status == ConditionsStatus::True {
            return "Ready".into();
        }
    }

    // Find first non-Ready condition that is False
    for c in conditions {
        if c.condition_type != InstanceConditionType::Ready && c.status == ConditionsStatus::False {
            return format!("NOT READY — {}: {}", c.condition_type.label(), c.message);
        }
    }

    // Ready is False but no other detail
    for c in conditions {
        if c.condition_type == InstanceConditionType::Ready && c.status == ConditionsStatus::False {
            return format!("NOT READY — {}", c.message);
        }
    }

    "Unknown".into()
}

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstanceCondition {
    pub last_transition_time: Option<DateTime<Utc>>,
    pub message: String,
    #[serde(rename = "type")]
    pub condition_type: InstanceConditionType,
    pub status: ConditionsStatus,
    pub generation: i64,
}

// ── JukeBox condition types (different from instances) ────────────────────────

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
pub enum JukeBoxConditionType {
    #[default]
    Ready,
    Updated,
}

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct JukeBoxCondition {
    pub last_transition_time: Option<DateTime<Utc>>,
    pub message: String,
    #[serde(rename = "type")]
    pub condition_type: JukeBoxConditionType,
    pub status: ConditionsStatus,
    pub generation: i64,
}

// ── Shared Children / Published ───────────────────────────────────────────────

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Children {
    pub api_version: Option<String>,
    pub kind: String,
    pub name: String,
    pub namespace: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GlobalPublished {
    pub fqdn: String,
    pub port: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Published {
    pub key: String,
    pub tenant: Option<String>,
    pub service: Option<GlobalPublished>,
    pub definition: Option<Children>,
}

// ── InitFrom ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InitFrom {
    pub secret_name: Option<String>,
    pub sub_path: Option<String>,
    pub snapshot: String,
    pub version: Option<String>,
}

// ── JukeBox types ─────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JukeBoxDef {
    List(Vec<String>),
    Harbor {
        registry: String,
        project: String,
    },
    Gitlab {
        url: String,
        registry: String,
        project: String,
    },
    Script(String),
    Http {
        url: String,
        secret: Option<String>,
    },
    S3 {
        bucket: String,
        region: String,
        prefix: Option<String>,
        endpoint: Option<String>,
        secret: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Copy, Debug, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum JukeBoxMaturity {
    #[default]
    Stable,
    Beta,
    Alpha,
}

// ── VynilPackage types ────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum VynilPackageType {
    #[default]
    Tenant,
    System,
    Service,
}

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum VynilPackageFeature {
    #[default]
    Upgrade,
    Backup,
    Monitoring,
    HighAvailability,
    AutoConfig,
    AutoScaling,
    Deprecated,
}

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
pub enum StorageCapability {
    #[default]
    RWX,
    ROX,
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, Debug, JsonSchema)]
pub struct VynilPackageMeta {
    pub name: String,
    pub category: String,
    pub description: String,
    pub app_version: Option<String>,
    #[serde(rename = "type")]
    pub usage: VynilPackageType,
    pub features: Vec<VynilPackageFeature>,
    pub backup_affinity: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VynilPackageRequirement {
    CustomResourceDefinition(String),
    SystemService(String),
    TenantService(String),
    SystemPackage { category: String, name: String },
    TenantPackage { category: String, name: String },
    Prefly { script: String, name: String },
    ClusterVersion { major: u64, minor: u64 },
    StorageCapability(StorageCapability),
    MinimumPreviousVersion(String),
    VynilVersion(String),
    Cpu(f64),
    Memory(u64),
    Disk(u64),
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VynilPackageRecommandation {
    CustomResourceDefinition(String),
    SystemService(String),
    TenantService(String),
    SystemPackage { category: String, name: String },
    TenantPackage { category: String, name: String },
}

#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct VynilPackage {
    pub registry: String,
    pub image: String,
    pub tag: String,
    pub metadata: VynilPackageMeta,
    pub requirements: Vec<VynilPackageRequirement>,
    pub recommandations: Option<Vec<VynilPackageRecommandation>>,
    pub options: Option<BTreeMap<String, serde_json::Value>>,
    pub value_script: Option<String>,
}

// ── JukeBox CRD ───────────────────────────────────────────────────────────────

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    kind = "JukeBox",
    status = "JukeBoxStatus",
    group = "vynil.solidite.fr",
    version = "v1",
    namespaced = false
)]
pub struct JukeBoxSpec {
    pub source: Option<JukeBoxDef>,
    pub maturity: Option<JukeBoxMaturity>,
    pub pull_secret: Option<String>,
    pub schedule: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema, Default)]
pub struct JukeBoxStatus {
    pub conditions: Vec<JukeBoxCondition>,
    pub packages: Vec<VynilPackage>,
}

// ── TenantInstance CRD ────────────────────────────────────────────────────────

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    kind = "TenantInstance",
    status = "TenantInstanceStatus",
    group = "vynil.solidite.fr",
    version = "v1",
    namespaced = true
)]
pub struct TenantInstanceSpec {
    pub jukebox: String,
    pub category: String,
    pub package: String,
    pub init_from: Option<InitFrom>,
    pub options: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema, Default)]
pub struct TenantInstanceStatus {
    pub conditions: Vec<InstanceCondition>,
    pub tag: Option<String>,
    pub digest: Option<String>,
    pub tfstate: Option<String>,
    pub rhaistate: Option<String>,
    pub befores: Option<Vec<Children>>,
    pub vitals: Option<Vec<Children>>,
    pub scalables: Option<Vec<Children>>,
    pub others: Option<Vec<Children>>,
    pub posts: Option<Vec<Children>>,
    pub services: Option<Vec<Published>>,
}

// ── SystemInstance CRD ────────────────────────────────────────────────────────

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    kind = "SystemInstance",
    status = "SystemInstanceStatus",
    group = "vynil.solidite.fr",
    version = "v1",
    namespaced = true
)]
pub struct SystemInstanceSpec {
    pub jukebox: String,
    pub category: String,
    pub package: String,
    pub options: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema, Default)]
pub struct SystemInstanceStatus {
    pub conditions: Vec<InstanceCondition>,
    pub tag: Option<String>,
    pub digest: Option<String>,
    pub tfstate: Option<String>,
    pub rhaistate: Option<String>,
    pub systems: Option<Vec<Children>>,
    pub crds: Option<Vec<String>>,
}

// ── ServiceInstance CRD ───────────────────────────────────────────────────────

#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    kind = "ServiceInstance",
    status = "ServiceInstanceStatus",
    group = "vynil.solidite.fr",
    version = "v1",
    namespaced = true
)]
pub struct ServiceInstanceSpec {
    pub jukebox: String,
    pub category: String,
    pub package: String,
    pub init_from: Option<InitFrom>,
    pub options: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema, Default)]
pub struct ServiceInstanceStatus {
    pub conditions: Vec<InstanceCondition>,
    pub tag: Option<String>,
    pub digest: Option<String>,
    pub tfstate: Option<String>,
    pub rhaistate: Option<String>,
    pub befores: Option<Vec<Children>>,
    pub vitals: Option<Vec<Children>>,
    pub scalables: Option<Vec<Children>>,
    pub others: Option<Vec<Children>>,
    pub posts: Option<Vec<Children>>,
    pub crds: Option<Vec<String>>,
    pub services: Option<Vec<Published>>,
}

/// Job status as observed from the K8s API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Pending,
    Running,
    Complete,
    Failed,
}

/// Identity + state of a particular run of a deterministically-named Job.
///
/// Vynil install/scan jobs always carry the same name, so a stale `Complete`
/// job from a previous reconcile is indistinguishable from a freshly triggered
/// one by name alone. Capturing the run identity (`uid` / `start_time` /
/// `completion_time`) lets the wait logic tell them apart and avoid returning a
/// false "already done" immediately after triggering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRun {
    pub status: JobStatus,
    pub uid: Option<String>,
    /// RFC3339 start/completion timestamps as reported by the K8s API. Kept as
    /// strings so this type stays decoupled from the API's time representation;
    /// only equality is needed to detect a fresh run.
    pub start_time: Option<String>,
    pub completion_time: Option<String>,
}

impl JobRun {
    /// True when this run has reached a terminal state (`Complete`/`Failed`)
    /// *and* is a fresh execution distinct from `baseline` — the run observed
    /// before the reconcile was triggered.
    ///
    /// Freshness holds when there was no baseline, or when any identity field
    /// (uid / start time / completion time) differs from it. This covers both
    /// the common case where the operator recreates the Job (new uid) and the
    /// rarer case where it reuses it (same uid, but a new completion time).
    #[must_use]
    pub fn is_fresh_terminal(&self, baseline: &Option<Self>) -> bool {
        if !matches!(self.status, JobStatus::Complete | JobStatus::Failed) {
            return false;
        }
        baseline.as_ref().is_none_or(|b| {
            b.uid != self.uid || b.start_time != self.start_time || b.completion_time != self.completion_time
        })
    }
}

/// Outcome of waiting for a fresh job run to reach a terminal state.
#[derive(Debug, PartialEq, Eq)]
pub enum JobWaitOutcome {
    Completed {
        elapsed_secs: u64,
    },
    /// First pod failure of the job. `job_uid` anchors log retrieval to that run.
    Failed {
        elapsed_secs: u64,
        job_uid: Option<String>,
    },
    TimedOut {
        elapsed_secs: u64,
    },
}

/// Outcome of waiting for an instance deletion to settle.
///
/// Deletion is confirmed when the object disappears from the API. If the teardown
/// job (same name as the install job) fails first, that is surfaced so its logs can
/// be reported instead of blocking until the timeout.
#[derive(Debug, PartialEq, Eq)]
pub enum DeleteWaitOutcome {
    Deleted {
        elapsed_secs: u64,
    },
    /// The teardown job failed (first pod failure). `job_uid` anchors log retrieval
    /// to that exact run, since the operator recreates the job in a retry loop.
    JobFailed {
        elapsed_secs: u64,
        job_uid: Option<String>,
    },
    TimedOut {
        elapsed_secs: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(status: JobStatus, uid: &str, start: Option<&str>, completion: Option<&str>) -> JobRun {
        JobRun {
            status,
            uid: Some(uid.into()),
            start_time: start.map(Into::into),
            completion_time: completion.map(Into::into),
        }
    }

    #[test]
    fn no_baseline_terminal_run_is_fresh() {
        let current = run(JobStatus::Complete, "a", Some("t10"), Some("t20"));
        assert!(current.is_fresh_terminal(&None));
    }

    #[test]
    fn no_baseline_running_run_is_not_fresh() {
        let current = run(JobStatus::Running, "a", Some("t10"), None);
        assert!(!current.is_fresh_terminal(&None));
    }

    #[test]
    fn identical_stale_complete_job_is_not_fresh() {
        // The "0s" bug: a leftover Complete job from a previous reconcile must
        // not be mistaken for the one we just triggered.
        let baseline = run(JobStatus::Complete, "a", Some("t10"), Some("t20"));
        let current = run(JobStatus::Complete, "a", Some("t10"), Some("t20"));
        assert!(!current.is_fresh_terminal(&Some(baseline)));
    }

    #[test]
    fn recreated_job_new_uid_is_fresh() {
        let baseline = run(JobStatus::Complete, "a", Some("t10"), Some("t20"));
        let current = run(JobStatus::Complete, "b", Some("t30"), Some("t40"));
        assert!(current.is_fresh_terminal(&Some(baseline)));
    }

    #[test]
    fn reused_job_new_completion_time_is_fresh() {
        // Same uid (operator reused the Job) but it ran again: completion advanced.
        let baseline = run(JobStatus::Complete, "a", Some("t10"), Some("t20"));
        let current = run(JobStatus::Complete, "a", Some("t10"), Some("t50"));
        assert!(current.is_fresh_terminal(&Some(baseline)));
    }

    #[test]
    fn fresh_but_still_running_is_not_terminal() {
        // New job started (different uid) but not finished yet — keep waiting.
        let baseline = run(JobStatus::Complete, "a", Some("t10"), Some("t20"));
        let current = run(JobStatus::Running, "b", Some("t30"), None);
        assert!(!current.is_fresh_terminal(&Some(baseline)));
    }

    #[test]
    fn fresh_failed_run_is_terminal() {
        let baseline = run(JobStatus::Complete, "a", Some("t10"), Some("t20"));
        let current = run(JobStatus::Failed, "b", Some("t30"), Some("t40"));
        assert!(current.is_fresh_terminal(&Some(baseline)));
    }
}
