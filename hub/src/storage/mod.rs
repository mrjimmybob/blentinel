#![cfg(feature = "ssr")]
//! Storage layer: the only way the rest of the hub reaches its database
//! (ENGINEERING.md §2.2, proposal 0011).
//!
//! Business code depends on the [`Storage`] traits, never on SQL or a driver.
//! Each backend implements them in its own dialect and must pass the shared
//! conformance suite (`hub/tests/storage_conformance.rs`). Today there is one
//! backend, embedded SQLite ([`SqliteStorage`]). Optional backends
//! (PostgreSQL, …) are future work (ROADMAP M7).
//!
//! The traits are split by area so each file of business code only needs the
//! part it uses; [`Storage`] bundles them for `AppState`.

pub mod sqlite;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use common::checks::{CheckId, CheckSpec, ConfigRejection};
use common::commands::CommandSpec;
use common::models::{StatusReport, UpdateFailure};

use crate::model::{
    AcmeSettings, AdminProbe, AlertAfter, AlertSilence, ArchiveMetadata, AuditEntry,
    BackupSchedule, ChannelKind, CommandState, CompanyDetail, CompanyInfo, CompanyProbe,
    CompanyScope, CompanyUpdatePolicy, DashboardCompany, DigestSettings, EnrollmentCodeInfo,
    Evaluation, IncidentEventKind, MailSecurity, MaintenanceWindow, MetricLimits, NewWindowRequest,
    ProbeDevice, ProbeInfo, Role, RolloutStage, RotationState, RouteRule, Scope, Status,
    TemplateCheck, Thresholds, UpdateCompanyRequest, UpdateSiteRequest, UptimeBucket, UserInfo,
};

pub use sqlite::SqliteStorage;

/// Open (creating and migrating if needed) the configured database. The one
/// place a backend is chosen: at startup and when a reload changes `db_path`.
pub async fn open(db_path: &std::path::Path) -> StorageResult<std::sync::Arc<dyn Storage>> {
    Ok(std::sync::Arc::new(SqliteStorage::open(db_path).await?))
}

/// Open an existing database read-only, without migrating it (`hub status`,
/// `hub doctor`: they must not change what they inspect).
pub async fn open_read_only(
    db_path: &std::path::Path,
) -> StorageResult<std::sync::Arc<dyn Storage>> {
    Ok(std::sync::Arc::new(
        SqliteStorage::open_read_only(db_path).await?,
    ))
}

/// Result type for storage operations. A single alias so typed errors
/// (ENGINEERING.md §2.5, ROADMAP M0-11) can be introduced in one place.
pub type StorageResult<T> = anyhow::Result<T>;

// ===========================================================================
// Backend-neutral types
// ===========================================================================

/// Result of [`ReportStore::save_report`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    Stored,
    /// The probe already has a report at or after this timestamp: a replay, a
    /// duplicate delivery, or an out-of-order report. Nothing was written.
    NotNewer,
}

/// Time window and bucket size for uptime history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UptimeRange {
    /// Last 24 hours, 15-minute buckets.
    #[default]
    Hours24,
    /// Last 7 days, 1-hour buckets.
    Days7,
    /// Last 30 days, 4-hour buckets.
    Days30,
    /// Everything retained, 1-day buckets.
    All,
}

impl UptimeRange {
    /// Parse the API's `?range=` value (`24h`, `7d`, `30d`, `all`). Anything
    /// else, including a missing value, means the default 24 hours.
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("7d") => UptimeRange::Days7,
            Some("30d") => UptimeRange::Days30,
            Some("all") => UptimeRange::All,
            _ => UptimeRange::Hours24,
        }
    }
}

/// Last alert decision recorded for an alert key (a check ID, its threshold key, a probe expiry key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertState {
    pub key: String,
    /// The confirmed status: what people were last told (or would have been).
    pub last_status: String,
    pub last_alert_sent_at: Option<DateTime<Utc>>,
    /// Results in a row that disagree with `last_status` (M3-02, D-63).
    pub streak: u32,
}

/// A user with the password hash, which only `service::users` may see.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredUser {
    pub info: UserInfo,
    /// argon2id PHC string.
    pub password_hash: String,
}

/// A user to create. `id` is chosen by the caller (random, `service::users`).
#[derive(Debug, Clone, PartialEq)]
pub struct NewUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    pub password_hash: String,
    pub role: Role,
    pub scope: CompanyScope,
    pub must_change_password: bool,
}

/// The editable fields of a user.
#[derive(Debug, Clone, PartialEq)]
pub struct UserUpdate {
    pub display_name: String,
    pub email: Option<String>,
    pub role: Role,
    pub scope: CompanyScope,
    pub is_active: bool,
}

/// A probe record (M2-01, D-47): who the probe is and where it belongs.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeRecord {
    /// Hex of its Ed25519 public key.
    pub id: String,
    pub name: String,
    pub company_id: String,
    pub site_id: String,
    /// `active` or `revoked`.
    pub state: String,
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub probe_version: Option<String>,
    pub enrolled_at: DateTime<Utc>,
    pub token_id: Option<String>,
    /// Seconds between two reports, sent to the probe with its checks (D-49).
    /// Kept when the probe enrolls again.
    pub interval_secs: u32,
    /// The config revision the probe last said it runs (`None`: none yet).
    /// Kept when the probe enrolls again, like its checks.
    pub config_revision: Option<String>,
    /// The last config the probe refused, and why.
    pub config_rejected: Option<ConfigRejection>,
    /// The last update the probe refused or rolled back (D-55).
    pub update_failed: Option<UpdateFailure>,
    /// It gets a release before the others (D-74). Kept when it enrolls
    /// again; [`RolloutStore::set_probe_canary`] sets it.
    pub canary: bool,
}

/// What a report says about what the probe runs ([`ProbeRecordStore::record_probe_state`]).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReportedState<'a> {
    pub config_revision: Option<&'a str>,
    pub config_rejected: Option<&'a ConfigRejection>,
    /// `None` (a v4 probe) keeps the version on record.
    pub probe_version: Option<&'a str>,
    pub update_failed: Option<&'a UpdateFailure>,
    /// The hub pins it holds (v7, D-61); `None` (a v6 probe) keeps the record.
    pub pins: Option<&'a common::models::PinDigests>,
    /// How the probe is doing (v8, D-73); `None` (a v7 probe) keeps the record.
    pub health: Option<&'a common::models::ProbeHealth>,
}

/// The release being rolled out (D-74): canaries first, then every probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollout {
    pub version: String,
    pub approved_by: Option<String>,
    pub approved_at: DateTime<Utc>,
    pub stage: RolloutStage,
    /// Minutes to wait after every canary runs it, before every probe gets it.
    pub soak_minutes: u32,
    /// Since when every canary runs it (`None`: not all of them yet).
    pub canaries_ready_at: Option<DateTime<Utc>>,
    pub promoted_at: Option<DateTime<Utc>>,
    /// `None` with `promoted_at`: the hub promoted it.
    pub promoted_by: Option<String>,
    pub paused: Option<RolloutPaused>,
}

/// Why and since when a rollout offers nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutPaused {
    pub at: DateTime<Utc>,
    /// `None`: the hub (a canary didn't install the release).
    pub by: Option<String>,
    pub reason: String,
}

/// One change to the rollout of a version ([`RolloutStore::change_rollout`]).
/// Each applies only to the rollout of that version, in the state it
/// expects, so the hub's own changes and an admin's never undo each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolloutChange<'a> {
    /// Offer nothing; only if it isn't paused.
    Pause {
        by: Option<&'a str>,
        reason: &'a str,
    },
    /// Offer it again; only if it is paused.
    Resume,
    /// Every canary runs it since `at` (`None`: not all any more); only in
    /// the canary stage.
    CanariesReady(Option<DateTime<Utc>>),
    /// To every probe; only in the canary stage and (by the hub) not paused.
    Promote { by: Option<&'a str> },
}

impl ProbeRecord {
    pub fn is_active(&self) -> bool {
        self.state == PROBE_ACTIVE
    }
}

pub const PROBE_ACTIVE: &str = "active";
pub const PROBE_REVOKED: &str = "revoked";

/// A check's secrets as stored (D-86): each one's name to its value sealed
/// with the hub's data key (`crate::secrets::DataKey`). The names are
/// readable; the values only with the key.
pub type SealedSecrets = std::collections::BTreeMap<String, String>;

/// A check (M2-04, D-49): one thing one probe looks at.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckRecord {
    pub id: CheckId,
    pub probe_id: String,
    /// The probe's company (read from the probe record; ignored when saving).
    pub company_id: String,
    pub name: String,
    pub spec: CheckSpec,
    /// Disabled checks stay on the hub but aren't sent to the probe.
    pub enabled: bool,
    /// When it alerts (hub-only; not in the probe's config).
    pub alert_after: AlertAfter,
    /// Its own thresholds (hub-only, D-64).
    pub limits: MetricLimits,
    /// The check of the same probe it is behind (hub-only, D-68).
    pub depends_on: Option<CheckId>,
    /// What it needs that nobody may read back (D-86), sealed.
    pub secrets: SealedSecrets,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Username of whoever changed it last.
    pub updated_by: Option<String>,
}

/// A command for a probe (M2-06, D-56).
#[derive(Debug, Clone, PartialEq)]
pub struct CommandRecord {
    pub id: String,
    pub probe_id: String,
    /// The probe's company (read from the probe record; ignored when saving).
    pub company_id: String,
    pub spec: CommandSpec,
    /// Username of whoever queued it.
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Not sent after this.
    pub expires_at: DateTime<Utc>,
    /// As stored: never [`CommandState::Expired`], which is worked out on
    /// reading (`service::commands`).
    pub state: CommandState,
    pub delivered_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// The probe's message, or the hub's reason.
    pub result: Option<String>,
}

/// An enrollment code to store. The secret itself is never stored.
#[derive(Debug, Clone, PartialEq)]
pub struct NewEnrollmentToken {
    pub id: String,
    pub secret_hash: String,
    pub company_id: String,
    pub site_id: String,
    pub probe_name: Option<String>,
    pub created_by: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// How many probes may enroll with it; `None`: any number until it
    /// expires or is revoked.
    pub max_uses: Option<u32>,
}

/// Where a redeemed code enrolls its probe.
#[derive(Debug, Clone, PartialEq)]
pub struct RedeemedToken {
    pub company_id: String,
    pub site_id: String,
    pub probe_name: Option<String>,
}

/// A probe asking to enroll with a code (D-116), for
/// [`ProbeRecordStore::enroll_probe`].
#[derive(Debug, Clone, PartialEq)]
pub struct EnrollmentAttempt {
    pub token_id: String,
    pub secret_hash: String,
    pub probe_id: String,
    pub now: DateTime<Utc>,
}

/// What [`ProbeRecordStore::enroll_probe`] did. Every answer but `Enrolled`
/// leaves the code as it was.
#[derive(Debug, Clone, PartialEq)]
pub enum Enrollment {
    /// The new record, or the existing one updated in place in its company.
    Enrolled(Box<ProbeRecord>),
    /// Unknown, wrong secret, expired, used up or revoked: one answer on purpose.
    InvalidCode,
    /// The identity was deleted or purged; it never comes back.
    Revoked,
    /// The identity is active in another company than the code's.
    InAnotherCompany,
}

/// Builds the probe's record from the code it redeems, for
/// [`ProbeRecordStore::enroll_probe`]; the company and site it returns are
/// ignored (the code's are used).
pub type MakeProbeRecord<'a> = &'a (dyn Fn(&RedeemedToken) -> ProbeRecord + Send + Sync);

/// An audit entry to record (M1-06). `user_id`/`username` are `None` for
/// the hub itself or the server console.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewAuditEntry {
    pub at: DateTime<Utc>,
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub actor_ip: Option<String>,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub company_id: Option<String>,
    pub details: Option<String>,
}

/// Parsed filters for [`AuditStore::audit_entries`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuditFilter {
    pub username: Option<String>,
    pub action_prefix: Option<String>,
    pub target: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub before_id: Option<i64>,
    pub limit: u32,
}

/// A created archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveCreated {
    pub filename: String,
    pub size_mb: i64,
}

// ===========================================================================
// Traits
// ===========================================================================

/// Probe reports and the per-device results inside them.
#[async_trait]
pub trait ReportStore: Send + Sync {
    /// Store a report only if it is strictly newer than every report already
    /// stored for that probe (replay protection, D-28). Must be atomic.
    /// Store a report and the hub's verdict on each result (`evaluations`,
    /// in the order of `report.results`, D-64).
    async fn save_report(
        &self,
        report: &StatusReport,
        evaluations: &[Evaluation],
    ) -> StorageResult<SaveOutcome>;

    /// Devices from the probe's latest report, sorted by name.
    async fn probe_devices(&self, probe_id: &str) -> StorageResult<Vec<ProbeDevice>>;

    /// Up/down counts per time bucket for a company, relative to `now`.
    async fn company_uptime(
        &self,
        company_id: &str,
        range: UptimeRange,
        now: DateTime<Utc>,
    ) -> StorageResult<Vec<UptimeBucket>>;

    /// Timestamp of the newest stored report, if any. An archive's uptime is
    /// anchored here, because its data ends at (or before) its cutoff (D-26).
    async fn latest_report_at(&self) -> StorageResult<Option<DateTime<Utc>>>;

    /// Delete data (D-116): every report (results and metrics), incident
    /// (with its timeline) and history rollup recorded for the company, and
    /// its checks' alert state. Revokes nothing: its probes keep their checks
    /// and silences and keep reporting, so history starts again.
    async fn delete_company_data(&self, company_id: &str) -> StorageResult<()>;

    /// Delete data (D-116) of one probe, as [`Self::delete_company_data`].
    async fn delete_probe_data(&self, probe_id: &str) -> StorageResult<()>;

    /// What is wrong now in `scope` (M6-03): each enabled check whose latest
    /// result isn't Up, of a probe still reporting; and each probe that
    /// stopped reporting, once, without its checks. Archived companies and
    /// revoked probes are left out. In no particular order.
    async fn current_problems(&self, scope: &CompanyScope) -> StorageResult<Vec<StoredProblem>>;
}

/// Something wrong now ([`ReportStore::current_problems`]).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredProblem {
    pub company_id: String,
    pub company_name: String,
    pub site_id: String,
    pub site_name: String,
    pub probe_id: String,
    pub probe_name: String,
    /// The probe's last report.
    pub last_seen_at: Option<DateTime<Utc>>,
    /// `None`: the probe stopped reporting.
    pub check: Option<ProblemCheck>,
}

/// A check's latest result that isn't Up.
#[derive(Debug, Clone, PartialEq)]
pub struct ProblemCheck {
    pub id: String,
    pub name: String,
    pub spec: CheckSpec,
    /// Down, Warning, or Unknown (behind a check that is down, D-68).
    pub status: Status,
    /// Why a threshold made it Warning or Down.
    pub reason: Option<String>,
    pub message: Option<String>,
    /// It came during a maintenance window (D-65).
    pub in_maintenance: bool,
}

/// Known probes, their liveness, and the views built from them.
#[async_trait]
pub trait ProbeStore: Send + Sync {
    /// Mark the probe active and seen at `now` (inserting it if new).
    async fn record_heartbeat(
        &self,
        probe_id: &str,
        company_id: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// Mark probes not seen for `timeout_secs` as expired. Returns only the
    /// probes that expired in this call, as `(probe_id, company_id)`.
    async fn expire_silent_probes(
        &self,
        timeout_secs: u64,
        now: DateTime<Utc>,
    ) -> StorageResult<Vec<(String, String)>>;

    /// One row per company in `scope` that has probes, with probe/device
    /// counts, severity and display name, by company ID. Archived companies
    /// are left out.
    async fn dashboard_companies(
        &self,
        scope: &CompanyScope,
    ) -> StorageResult<Vec<DashboardCompany>>;

    /// The company a probe reports for (its liveness record's, else its
    /// latest report's); `None` for an unknown probe.
    async fn probe_company(&self, probe_id: &str) -> StorageResult<Option<String>>;

    /// The company's probes, most recently seen first, named from their records
    /// (empty for a probe without one).
    async fn company_probes(&self, company_id: &str) -> StorageResult<Vec<CompanyProbe>>;

    /// Every known company ID, sorted.
    async fn company_ids(&self) -> StorageResult<Vec<String>>;

    /// Every known probe, by company then probe ID.
    async fn all_probes(&self) -> StorageResult<Vec<AdminProbe>>;
}

/// Alert decisions and silences.
#[async_trait]
pub trait AlertStore: Send + Sync {
    async fn alert_state(&self, key: &str) -> StorageResult<Option<AlertState>>;

    /// Record the confirmed status and the streak of results against it;
    /// `alert_sent` also stamps `last_alert_sent_at = now`.
    async fn upsert_alert_state(
        &self,
        key: &str,
        status: &str,
        streak: u32,
        alert_sent: bool,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// Change the status of an *existing* alert state; no-op if absent or unchanged.
    async fn set_alert_status_if_present(&self, key: &str, status: &str) -> StorageResult<()>;

    /// Create or replace the silence of `scope` in `company_id`; returns its ID.
    async fn create_silence(
        &self,
        company_id: &str,
        scope: &Scope,
        reason: &str,
        expires_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> StorageResult<i64>;

    /// Silences that have not expired at `now`.
    async fn active_silences(&self, now: DateTime<Utc>) -> StorageResult<Vec<AlertSilence>>;

    /// Is a check (`check_id`) of a probe at a site of `company_id`, or the
    /// probe itself (`check_id` `None`), silenced at `now`, by any scope
    /// that covers it (D-65)?
    async fn is_silenced(
        &self,
        company_id: &str,
        site_id: &str,
        probe_id: &str,
        check_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<bool>;

    async fn delete_silence(&self, silence_id: i64) -> StorageResult<()>;

    /// Remove the silence of a check, if any.
    async fn clear_check_silence(&self, check_id: &CheckId) -> StorageResult<()>;
}

/// Users and their login sessions (proposal 0001). Usernames are unique
/// regardless of case. Sessions are keyed by the SHA-256 of the cookie value;
/// the raw value is never stored.
#[async_trait]
pub trait UserStore: Send + Sync {
    /// Fails if the username is taken (case-insensitive).
    async fn create_user(&self, user: &NewUser, now: DateTime<Utc>) -> StorageResult<()>;

    async fn user(&self, id: &str) -> StorageResult<Option<StoredUser>>;

    /// Case-insensitive lookup.
    async fn user_by_username(&self, username: &str) -> StorageResult<Option<StoredUser>>;

    /// Every user, by username.
    async fn users(&self) -> StorageResult<Vec<UserInfo>>;

    /// Number of users (0 means the hub still needs its setup wizard).
    async fn user_count(&self) -> StorageResult<u64>;

    /// Number of active Owners.
    async fn active_owner_count(&self) -> StorageResult<u64>;

    /// Replace the editable fields (and the assigned companies).
    async fn update_user(&self, id: &str, update: &UserUpdate) -> StorageResult<()>;

    async fn set_password(
        &self,
        id: &str,
        password_hash: &str,
        must_change_password: bool,
    ) -> StorageResult<()>;

    async fn record_login(&self, id: &str, now: DateTime<Utc>) -> StorageResult<()>;

    /// Start a session that ends at `expires_at` at the latest.
    async fn create_session(
        &self,
        id_hash: &str,
        user_id: &str,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// The user of a live session, marking it used at `now`. `None` if the
    /// session doesn't exist, has passed its absolute expiry, has been idle
    /// longer than `idle_timeout`, or its user is deactivated.
    async fn resume_session(
        &self,
        id_hash: &str,
        now: DateTime<Utc>,
        idle_timeout: chrono::Duration,
    ) -> StorageResult<Option<StoredUser>>;

    async fn delete_session(&self, id_hash: &str) -> StorageResult<()>;

    /// Log a user out everywhere, except the session `keep` if given.
    async fn delete_user_sessions(&self, user_id: &str, keep: Option<&str>) -> StorageResult<()>;

    /// Remove sessions that can no longer be resumed; returns how many.
    async fn delete_dead_sessions(
        &self,
        now: DateTime<Utc>,
        idle_timeout: chrono::Duration,
    ) -> StorageResult<u64>;
}

/// Companies and their sites as records (proposal 0002 §4.1, D-44). Keyed by
/// the text probes send (`company_id`, `site`), which never changes.
#[async_trait]
pub trait CompanyStore: Send + Sync {
    /// Create a company (marked reviewed). `false` if the ID is taken.
    async fn create_company(&self, id: &str, name: &str, now: DateTime<Utc>)
    -> StorageResult<bool>;

    /// Create a site of an existing company. `false` if the ID is taken
    /// there (or the company doesn't exist).
    async fn create_site(
        &self,
        company_id: &str,
        id: &str,
        name: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<bool>;

    /// Every company in `scope`, archived ones included, by display name.
    async fn companies(&self, scope: &CompanyScope) -> StorageResult<Vec<CompanyInfo>>;

    /// A company and its sites (by display name).
    async fn company(&self, id: &str) -> StorageResult<Option<CompanyDetail>>;

    /// Replace the editable fields and mark the company reviewed. `false` if no such company.
    async fn update_company(
        &self,
        id: &str,
        fields: &UpdateCompanyRequest,
        now: DateTime<Utc>,
    ) -> StorageResult<bool>;

    /// Archive or unarchive (also marks it reviewed). `false` if no such company.
    async fn set_company_archived(
        &self,
        id: &str,
        archived: bool,
        now: DateTime<Utc>,
    ) -> StorageResult<bool>;

    /// Allow or forbid network discovery for the company's probes (D-101).
    /// `false` if no such company.
    async fn set_company_discovery(&self, id: &str, allowed: bool) -> StorageResult<bool>;

    /// Replace a site's editable fields and mark it reviewed. `false` if no such site.
    async fn update_site(
        &self,
        company_id: &str,
        site_id: &str,
        fields: &UpdateSiteRequest,
        now: DateTime<Utc>,
    ) -> StorageResult<bool>;
}

/// Probe records and enrollment codes (M2-01, D-47).
#[async_trait]
pub trait ProbeRecordStore: Send + Sync {
    async fn probe_record(&self, id: &str) -> StorageResult<Option<ProbeRecord>>;

    /// Insert the probe, or replace its record as given, company and state
    /// included. A replaced record keeps its interval and config state, like
    /// its checks. Not for enrollment, which never moves or revives a probe
    /// ([`Self::enroll_probe`]): for seeding a hub, as the tests do.
    async fn save_probe_record(&self, record: &ProbeRecord) -> StorageResult<()>;

    /// Enroll a probe with a code, in one transaction (D-116): use the code
    /// once, and create the probe's record in the code's company and site
    /// (`make` builds it), or update its record in place if it is already
    /// active **in that company** (site from the code, name, enrollment; its
    /// checks, interval and config state stay). A revoked identity or one
    /// active in another company is refused, and a refusal, like any error,
    /// leaves the code unused. Two probes racing for a code's last use can't
    /// both win.
    async fn enroll_probe(
        &self,
        attempt: &EnrollmentAttempt,
        make: MakeProbeRecord<'_>,
    ) -> StorageResult<Enrollment>;

    /// Probes in `scope` (revoked ones too), with company and site names and
    /// their last report, by company then name.
    async fn probe_records(&self, scope: &CompanyScope) -> StorageResult<Vec<ProbeInfo>>;

    /// Rename, move within its company, set its report interval. `false` if
    /// no such probe or site.
    async fn update_probe_record(
        &self,
        id: &str,
        name: &str,
        site_id: &str,
        interval_secs: u32,
    ) -> StorageResult<bool>;

    /// What the probe said in its latest report about what it runs: config
    /// (D-49), version and failed update (D-55).
    async fn record_probe_state(&self, id: &str, state: &ReportedState<'_>) -> StorageResult<()>;

    /// What the probe said its machine is made of, in a report made at
    /// `at` (D-85). Replaces the last one.
    async fn record_probe_inventory(
        &self,
        id: &str,
        inventory: &common::inventory::Inventory,
        at: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// The probe's latest inventory and when it was reported; `None` before
    /// its first.
    async fn probe_inventory(
        &self,
        id: &str,
    ) -> StorageResult<Option<(common::inventory::Inventory, DateTime<Utc>)>>;

    /// What the probe found on its network, in a report made at `at`
    /// (D-101). Replaces the last one.
    async fn record_probe_discovery(
        &self,
        id: &str,
        discovery: &common::discovery::Discovery,
        at: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// What the probe last found on its network and when it was reported;
    /// `None` before its first sweep.
    async fn probe_discovery(
        &self,
        id: &str,
    ) -> StorageResult<Option<(common::discovery::Discovery, DateTime<Utc>)>>;

    /// Delete the probe (D-116), in one transaction: revoke it at `ended.at`,
    /// for good, and end each of its open incidents there with `ended`, not
    /// as a recovery. Everything it sent stays, owned by its company.
    /// `false` if no such active probe.
    async fn delete_probe(&self, id: &str, ended: &StoredIncidentEvent) -> StorageResult<bool>;

    /// Purge the probe (D-116), in one transaction: revoke it at `now` (if it
    /// isn't yet) and delete all data collected from it (reports, results,
    /// metrics, incidents, rollups), its checks with their silences,
    /// maintenance windows and alert state, its heartbeat and commands, and
    /// what it said about itself (inventory, discovery, health). The revoked
    /// record stays, so its key is still refused. `false` if no such probe.
    async fn purge_probe(&self, id: &str, now: DateTime<Utc>) -> StorageResult<bool>;

    async fn create_enrollment_token(
        &self,
        token: &NewEnrollmentToken,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// Codes in `scope` that can still be used at `now`, newest first.
    async fn enrollment_tokens(
        &self,
        scope: &CompanyScope,
        now: DateTime<Utc>,
    ) -> StorageResult<Vec<EnrollmentCodeInfo>>;

    /// A code's company, to check who may revoke it.
    async fn enrollment_token_company(&self, id: &str) -> StorageResult<Option<String>>;

    /// Revoke a code. `false` if no such code.
    async fn revoke_enrollment_token(&self, id: &str, now: DateTime<Utc>) -> StorageResult<bool>;
}

/// Checks as hub records (M2-04, D-49).
#[async_trait]
pub trait CheckStore: Send + Sync {
    /// The probe's checks, disabled ones too, by name.
    async fn probe_checks(&self, probe_id: &str) -> StorageResult<Vec<CheckRecord>>;

    async fn check(&self, id: &CheckId) -> StorageResult<Option<CheckRecord>>;

    async fn create_check(&self, check: &CheckRecord) -> StorageResult<()>;

    /// Replace name, spec, enabled, alert_after, limits, secrets and the `updated_*` fields. `false` if no such check.
    async fn update_check(&self, check: &CheckRecord) -> StorageResult<bool>;

    /// `false` if no such check. Its results stay in the history.
    async fn delete_check(&self, id: &CheckId) -> StorageResult<bool>;
}

/// A check template someone saved (M5-12, D-85): hub-wide, a named set of
/// checks.
#[derive(Debug, Clone, PartialEq)]
pub struct TemplateRecord {
    /// Random hex.
    pub id: String,
    /// Unique, whatever its case.
    pub name: String,
    pub description: String,
    pub checks: Vec<TemplateCheck>,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<String>,
}

/// Saved check templates (M5-12, D-85).
#[async_trait]
pub trait TemplateStore: Send + Sync {
    /// Every saved template, by name.
    async fn templates(&self) -> StorageResult<Vec<TemplateRecord>>;

    async fn template(&self, id: &str) -> StorageResult<Option<TemplateRecord>>;

    /// `false`: a template already has that name (whatever its case).
    async fn create_template(&self, template: &TemplateRecord) -> StorageResult<bool>;

    /// `false` if no such template.
    async fn delete_template(&self, id: &str) -> StorageResult<bool>;
}

/// Commands for probes (M2-06, D-56). A command is `Queued`, then
/// `Delivered` once sent, then `Succeeded` or `Failed` when its result
/// arrives; only a queued one can be `Cancelled`.
#[async_trait]
pub trait CommandStore: Send + Sync {
    async fn create_command(&self, command: &CommandRecord) -> StorageResult<()>;

    async fn command(&self, id: &str) -> StorageResult<Option<CommandRecord>>;

    /// The probe's commands, newest first, at most `limit`.
    async fn probe_commands(&self, probe_id: &str, limit: u32)
    -> StorageResult<Vec<CommandRecord>>;

    /// The probe's queued or delivered commands that haven't expired at
    /// `now`, oldest first, at most `limit`.
    async fn pending_commands(
        &self,
        probe_id: &str,
        now: DateTime<Utc>,
        limit: u32,
    ) -> StorageResult<Vec<CommandRecord>>;

    /// Mark queued commands delivered at `now`; others are left alone.
    async fn mark_commands_delivered(
        &self,
        ids: &[String],
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// Record the outcome (`Succeeded` or `Failed`) of a queued or delivered
    /// command of `probe_id`. `false` if it isn't one.
    async fn complete_command(
        &self,
        probe_id: &str,
        id: &str,
        state: CommandState,
        result: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<bool>;

    /// Cancel a queued command. `false` if it isn't one.
    async fn cancel_command(&self, id: &str, now: DateTime<Utc>) -> StorageResult<bool>;
}

/// Who did what (M1-06, D-46). Append-only: entries are never changed.
#[async_trait]
pub trait AuditStore: Send + Sync {
    async fn append_audit(&self, entry: &NewAuditEntry) -> StorageResult<()>;

    /// Matching entries, newest first, at most `filter.limit`.
    async fn audit_entries(&self, filter: &AuditFilter) -> StorageResult<Vec<AuditEntry>>;
}

/// Size management and archives. Archiving is backend-specific by nature
/// (SQLite copies and prunes its file); D-20 may retire it once rollups exist.
#[async_trait]
pub trait ArchiveStore: Send + Sync {
    /// Current size of the database, in whole MB.
    async fn size_mb(&self) -> StorageResult<u64>;

    /// Archives created so far, newest first.
    async fn archives(&self) -> StorageResult<Vec<ArchiveMetadata>>;

    /// Move reports older than `cutoff` into a new archive under `archive_dir`.
    /// The archive also keeps the liveness record of every probe it has
    /// reports for, with `last_seen_at` capped at that probe's last archived
    /// report, so probes that are still reporting appear in it too (D-26).
    async fn create_archive(
        &self,
        archive_dir: &str,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> StorageResult<ArchiveCreated>;

    /// Open an archive read-only as a storage of its own (`None` if no such archive).
    async fn open_archive(
        &self,
        archive_dir: &str,
        archive_id: i64,
    ) -> StorageResult<Option<Box<dyn Storage>>>;

    /// Write a consistent copy of the whole database to `path` (a new file),
    /// while the hub keeps running (`hub backup`, M2-08).
    async fn backup_to(&self, path: &std::path::Path) -> StorageResult<()>;

    /// The newest schema migration applied to this database.
    async fn schema_version(&self) -> StorageResult<i64>;

    /// The database's own consistency check: `Err` with what's wrong.
    async fn check_integrity(&self) -> StorageResult<Result<(), String>>;

    /// Close every connection, so the file can be moved or replaced (a
    /// failed upgrade puts the database back, D-60). Unusable afterwards.
    async fn close(&self);
}

/// A rotation of the hub's certificate and/or key (M2-13, D-61).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationRecord {
    pub id: i64,
    pub rotates_tls: bool,
    pub rotates_key: bool,
    pub window_days: u32,
    pub started_by: Option<String>,
    pub started_at: DateTime<Utc>,
    pub deadline_at: DateTime<Utc>,
    pub state: RotationState,
    /// `None` with `ended_at`: the hub switched by itself.
    pub ended_by: Option<String>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The deadline passed and the hub said so (once).
    pub deadline_warned: bool,
}

/// A rotation to record ([`RotationStore::start_rotation`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRotation {
    pub rotates_tls: bool,
    pub rotates_key: bool,
    pub window_days: u32,
    pub started_by: Option<String>,
    pub started_at: DateTime<Utc>,
    pub deadline_at: DateTime<Utc>,
}

/// What an active probe last said it pins (v7): digests, `None` before its
/// first v7 report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbePins {
    pub probe_id: String,
    pub current: Option<String>,
    pub next: Option<String>,
}

/// Rotations of the hub's certificate and key (D-61). The keys are files.
#[async_trait]
pub trait RotationStore: Send + Sync {
    /// The latest `limit` rotations, newest first.
    async fn rotations(&self, limit: u32) -> StorageResult<Vec<RotationRecord>>;

    /// Record a new rotation, `announcing`. Returns its ID.
    async fn start_rotation(&self, rotation: &NewRotation) -> StorageResult<i64>;

    /// End an `announcing` rotation as `state`; `false` if it wasn't announcing.
    async fn end_rotation(
        &self,
        id: i64,
        state: RotationState,
        ended_by: Option<&str>,
        at: DateTime<Utc>,
    ) -> StorageResult<bool>;

    async fn mark_rotation_warned(&self, id: i64) -> StorageResult<()>;

    /// The pins of every active (not revoked) probe.
    async fn active_probe_pins(&self) -> StorageResult<Vec<ProbePins>>;
}

/// The last scheduled backup (D-60).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRun {
    pub ran_at: DateTime<Utc>,
    /// `None`: it worked.
    pub error: Option<String>,
}

/// When the hub backs itself up (M2-12, D-60). The files are on disk.
#[async_trait]
pub trait BackupStore: Send + Sync {
    /// The schedule set on the admin page; `None`: never set (the default applies).
    async fn backup_schedule(&self) -> StorageResult<Option<BackupSchedule>>;

    async fn set_backup_schedule(
        &self,
        schedule: &BackupSchedule,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    async fn last_backup_run(&self) -> StorageResult<Option<BackupRun>>;

    async fn record_backup_run(&self, run: &BackupRun) -> StorageResult<()>;
}

/// How the hub's last request for a certificate went (M2-14, D-62).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcmeStatus {
    pub last_attempt_at: DateTime<Utc>,
    /// `None`: it worked.
    pub last_error: Option<String>,
    /// Failed attempts in a row (0 after one that worked): retries back off.
    pub failures: u32,
    /// The last time a certificate was issued.
    pub last_issued_at: Option<DateTime<Utc>>,
}

/// The hub's certificate from an ACME authority (M2-14, D-62). The
/// certificate and the account key are files.
#[async_trait]
pub trait AcmeStore: Send + Sync {
    /// The settings set on the admin page; `None`: never set (off).
    async fn acme_settings(&self) -> StorageResult<Option<AcmeSettings>>;

    async fn set_acme_settings(
        &self,
        settings: &AcmeSettings,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// `None`: the hub never asked.
    async fn acme_status(&self) -> StorageResult<Option<AcmeStatus>>;

    /// Record an attempt at `at`: `error` `None` means a certificate was
    /// issued (failures go back to 0), otherwise failures count up.
    async fn record_acme_attempt(
        &self,
        at: DateTime<Utc>,
        error: Option<&str>,
    ) -> StorageResult<()>;
}

/// Thresholds above the check (D-64): the hub's default, a company's, a
/// site's. Not set: [`Thresholds::default`] (nothing; the level above decides).
#[async_trait]
pub trait ThresholdStore: Send + Sync {
    /// The hub's default; `None`: never set (the built-in one applies).
    async fn threshold_defaults(&self) -> StorageResult<Option<Thresholds>>;

    async fn set_threshold_defaults(
        &self,
        thresholds: &Thresholds,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    async fn company_thresholds(&self, company_id: &str) -> StorageResult<Thresholds>;

    /// `false` if no such company.
    async fn set_company_thresholds(
        &self,
        company_id: &str,
        thresholds: &Thresholds,
    ) -> StorageResult<bool>;

    async fn site_thresholds(&self, company_id: &str, site_id: &str) -> StorageResult<Thresholds>;

    /// `false` if no such site.
    async fn set_site_thresholds(
        &self,
        company_id: &str,
        site_id: &str,
        thresholds: &Thresholds,
    ) -> StorageResult<bool>;
}

/// The hub's alert settings as stored: the mail server's password sealed
/// (`crate::secrets`, D-66).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAlertSettings {
    pub hub_url: String,
    pub smtp_server: String,
    pub smtp_port: u16,
    pub smtp_security: MailSecurity,
    pub smtp_username: String,
    pub smtp_from: String,
    pub smtp_password_sealed: Option<String>,
}

/// An alert channel as stored: its secret sealed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredChannel {
    pub id: i64,
    pub name: String,
    pub kind: ChannelKind,
    pub enabled: bool,
    pub target: String,
    pub secret_sealed: Option<String>,
    pub last_delivery_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

/// Alert settings, channels and routing rules (M3-03, D-66).
#[async_trait]
pub trait ChannelStore: Send + Sync {
    /// `None`: never set.
    async fn alert_settings(&self) -> StorageResult<Option<StoredAlertSettings>>;

    async fn set_alert_settings(
        &self,
        settings: &StoredAlertSettings,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// Every channel, by name.
    async fn channels(&self) -> StorageResult<Vec<StoredChannel>>;

    async fn channel(&self, id: i64) -> StorageResult<Option<StoredChannel>>;

    /// Record a new channel (its `id` and delivery fields are ignored); its ID.
    async fn create_channel(
        &self,
        channel: &StoredChannel,
        now: DateTime<Utc>,
    ) -> StorageResult<i64>;

    /// Replace name, kind, enabled, target and secret. `false` if no such channel.
    async fn update_channel(&self, channel: &StoredChannel) -> StorageResult<bool>;

    async fn delete_channel(&self, id: i64) -> StorageResult<bool>;

    /// How the last delivery went (`error` `None`: it worked).
    async fn record_delivery(
        &self,
        id: i64,
        at: DateTime<Utc>,
        error: Option<&str>,
    ) -> StorageResult<()>;

    /// The daily digest's settings and the local date it last went out
    /// (D-71); `None`: never set.
    async fn digest_settings(&self) -> StorageResult<Option<(DigestSettings, Option<String>)>>;

    /// Save the digest's settings (its last date stays).
    async fn set_digest_settings(
        &self,
        settings: &DigestSettings,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// The digest went out on local `date` (`YYYY-MM-DD`). `false` if it had
    /// already for that date, or there are no settings.
    async fn record_digest_sent(&self, date: &str) -> StorageResult<bool>;

    /// The routing rules, in order.
    async fn route_rules(&self) -> StorageResult<Vec<RouteRule>>;

    /// Replace every rule, in this order.
    async fn set_route_rules(&self, rules: &[RouteRule]) -> StorageResult<()>;
}

/// An incident as stored (M3-05, D-67): the names as they were when it opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIncident {
    pub id: i64,
    pub company_id: String,
    pub company_name: String,
    pub site_id: String,
    pub site_name: String,
    pub probe_id: String,
    pub probe_name: String,
    /// `None`: the probe stopped reporting.
    pub check_id: Option<String>,
    pub check_name: Option<String>,
    /// The worst it got.
    pub severity: Status,
    pub status: Status,
    pub opened_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub acknowledged_by: Option<String>,
    pub acknowledged_at: Option<DateTime<Utc>>,
    /// Its first alert was sent (`false`: it opened silenced, D-69).
    pub announced: bool,
    /// Reminders sent, and when the last one went (D-69).
    pub reminders: u32,
    pub last_reminded_at: Option<DateTime<Utc>>,
    /// When it was escalated (once).
    pub escalated_at: Option<DateTime<Utc>>,
    /// `false`: it ended because its probe or check was deleted (D-116). It
    /// counts as downtime up to then, but not in MTTR. `true` while open.
    pub recovered: bool,
}

/// One line of an incident's timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIncidentEvent {
    pub at: DateTime<Utc>,
    pub kind: IncidentEventKind,
    /// `None`: the hub.
    pub username: Option<String>,
    pub text: String,
}

/// Incidents and their timelines (M3-05, D-67).
#[async_trait]
pub trait IncidentStore: Send + Sync {
    /// Record a new incident (its `id`, closing and acknowledgement are
    /// ignored) with its first event; its ID. Fails if one is open for the
    /// same check (or probe) already.
    async fn open_incident(
        &self,
        incident: &StoredIncident,
        opened: &StoredIncidentEvent,
    ) -> StorageResult<i64>;

    /// The open incident of a check, or (`check_id` `None`) of the probe itself.
    async fn open_incident_of(
        &self,
        probe_id: &str,
        check_id: Option<&str>,
    ) -> StorageResult<Option<StoredIncident>>;

    async fn incident(&self, id: i64) -> StorageResult<Option<StoredIncident>>;

    /// Incidents in `scope`, newest first: open ones (`Some(true)`), closed
    /// ones, or all; at most `limit`.
    async fn incidents(
        &self,
        scope: &CompanyScope,
        open: Option<bool>,
        limit: u32,
    ) -> StorageResult<Vec<StoredIncident>>;

    /// A check's incidents stored for `company_id` that were open at some
    /// time in `[from, to)` (opened before `to`, and still open or closed at
    /// or after `from`), oldest first. History keeps the company it was
    /// stored for (D-116), so another company's are never returned.
    async fn check_incidents(
        &self,
        company_id: &str,
        check_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StorageResult<Vec<StoredIncident>>;

    /// A company's incidents (of checks and of probes) open at some time in
    /// `[from, to)`, as [`IncidentStore::check_incidents`].
    async fn company_incidents(
        &self,
        company_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StorageResult<Vec<StoredIncident>>;

    /// Its timeline, oldest first.
    async fn incident_events(&self, id: i64) -> StorageResult<Vec<StoredIncidentEvent>>;

    /// Add `event` to the timeline.
    async fn add_incident_event(&self, id: i64, event: &StoredIncidentEvent) -> StorageResult<()>;

    /// It is `status` now (and that is its severity, if worse), with `event`.
    async fn change_incident(
        &self,
        id: i64,
        status: Status,
        event: &StoredIncidentEvent,
    ) -> StorageResult<()>;

    /// Close it at `event.at`, with `event`: a recovery, or (`recovered`
    /// `false`) the end of what it was about. `false` if it was closed already.
    async fn close_incident(
        &self,
        id: i64,
        event: &StoredIncidentEvent,
        recovered: bool,
    ) -> StorageResult<bool>;

    /// Acknowledge it by `event.username` at `event.at`, with `event`.
    /// `false` if it is closed or acknowledged already.
    async fn acknowledge_incident(
        &self,
        id: i64,
        event: &StoredIncidentEvent,
    ) -> StorageResult<bool>;

    /// Open incidents nobody acknowledged whose first alert was sent: the
    /// ones to remind about or escalate (D-69).
    async fn unacknowledged_incidents(&self) -> StorageResult<Vec<StoredIncident>>;

    /// A reminder went at `event.at`, with `event`.
    async fn record_reminder(&self, id: i64, event: &StoredIncidentEvent) -> StorageResult<()>;

    /// It was escalated at `event.at`, with `event`. `false` if it was already.
    async fn record_escalation(&self, id: i64, event: &StoredIncidentEvent) -> StorageResult<bool>;
}

/// The managed probe rollout (M4-01, D-74): the release being rolled out,
/// the canary probes, and each company's update policy.
#[async_trait]
pub trait RolloutStore: Send + Sync {
    /// The release being rolled out, if any.
    async fn rollout(&self) -> StorageResult<Option<Rollout>>;

    /// Start rolling out a release (replacing the rollout there was), or
    /// none (`None`: no updates).
    async fn set_rollout(&self, rollout: Option<&Rollout>) -> StorageResult<()>;

    /// Change the rollout of `version` at `at`. `false` if it isn't being
    /// rolled out, or isn't in the state the change expects.
    async fn change_rollout(
        &self,
        version: &str,
        change: &RolloutChange<'_>,
        at: DateTime<Utc>,
    ) -> StorageResult<bool>;

    /// Make a probe a canary, or not. `false` if no such probe.
    async fn set_probe_canary(&self, probe_id: &str, canary: bool) -> StorageResult<bool>;

    /// A company's update policy (the default if it has none set).
    async fn company_update_policy(&self, company_id: &str) -> StorageResult<CompanyUpdatePolicy>;

    /// Every company's policy that isn't the default, by company ID.
    async fn company_update_policies(&self) -> StorageResult<Vec<(String, CompanyUpdatePolicy)>>;

    /// Set a company's policy (the default forgets it).
    async fn set_company_update_policy(
        &self,
        company_id: &str,
        policy: &CompanyUpdatePolicy,
        by: Option<&str>,
        at: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// The time zone of a site (`None`: no such site).
    async fn site_timezone(&self, company_id: &str, site_id: &str)
    -> StorageResult<Option<String>>;

    /// Every site's time zone: (company ID, site ID, time zone).
    async fn site_timezones(&self) -> StorageResult<Vec<(String, String, String)>>;
}

/// The admin page's check for a newer hub release (M4-04, D-75).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpgradeCheck {
    /// Off by default: the hub contacts no outside server unless asked to.
    pub enabled: bool,
    pub checked_at: Option<DateTime<Utc>>,
    /// The release the last check found.
    pub latest_version: Option<String>,
    /// Why the last check failed, if it did.
    pub error: Option<String>,
}

/// Hub upgrades (M4-04, D-75).
#[async_trait]
pub trait UpgradeStore: Send + Sync {
    async fn upgrade_check(&self) -> StorageResult<UpgradeCheck>;

    /// Turn the daily check on or off.
    async fn set_upgrade_check_enabled(
        &self,
        enabled: bool,
        by: Option<&str>,
        at: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// What a check at `at` found: a release (`latest`), or why it failed.
    async fn record_upgrade_check(
        &self,
        at: DateTime<Utc>,
        latest: Option<&str>,
        error: Option<&str>,
    ) -> StorageResult<()>;
}

/// Maintenance windows (M3-04, D-65).
#[async_trait]
pub trait MaintenanceStore: Send + Sync {
    /// A company's windows, oldest first.
    async fn maintenance_windows(&self, company_id: &str) -> StorageResult<Vec<MaintenanceWindow>>;

    async fn maintenance_window(&self, id: i64) -> StorageResult<Option<MaintenanceWindow>>;

    /// Record a window; returns its ID.
    async fn create_maintenance_window(
        &self,
        company_id: &str,
        window: &NewWindowRequest,
        created_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<i64>;

    /// `false` if no such window.
    async fn delete_maintenance_window(&self, id: i64) -> StorageResult<bool>;
}

/// The newest schema version this hub knows (its last migration). A database
/// with a newer one was made by a newer hub.
pub fn latest_schema_version() -> i64 {
    sqlite::latest_schema_version()
}

/// The bucket widths of the history rollups (proposal 0007 §2, D-111).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollupWidth {
    /// Kept `HistoryRetention::five_minute_days`.
    FiveMinutes,
    /// Kept `HistoryRetention::hourly_days`.
    Hourly,
    /// Kept forever.
    Daily,
}

impl RollupWidth {
    /// Finest first.
    pub const ALL: [RollupWidth; 3] = [Self::FiveMinutes, Self::Hourly, Self::Daily];

    pub fn seconds(self) -> i64 {
        match self {
            Self::FiveMinutes => 300,
            Self::Hourly => 3600,
            Self::Daily => 86_400,
        }
    }
}

/// Shared with the check page, which sums and colours them.
pub use crate::model::StatusCounts;

/// One raw result of a check, with when its report was made.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredResult {
    pub at: DateTime<Utc>,
    pub status: Status,
    pub reason: Option<String>,
    pub message: Option<String>,
    pub latency_ms: Option<i64>,
    pub in_maintenance: bool,
    pub metrics: Vec<common::checks::Metric>,
}

/// A check's results in one rollup bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckBucket {
    pub start: DateTime<Utc>,
    pub counts: StatusCounts,
    pub latency_min_ms: Option<i64>,
    pub latency_max_ms: Option<i64>,
    /// Over the results that had a latency.
    pub latency_avg_ms: Option<f64>,
}

/// One metric of a check in one rollup bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricBucket {
    pub start: DateTime<Utc>,
    pub key: String,
    /// The latest unit seen in the bucket.
    pub unit: String,
    pub min: f64,
    pub max: f64,
    pub avg: f64,
}

/// One check's results over a period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckTotals {
    pub check_id: String,
    pub probe_id: String,
    pub counts: StatusCounts,
}

/// Shared with the admin page's form, which checks it the same way.
pub use crate::model::HistoryRetention;

/// What is older than these goes ([`HistoryStore::prune_history`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryCutoffs {
    pub raw: DateTime<Utc>,
    pub five_minutes: DateTime<Utc>,
    pub hourly: DateTime<Utc>,
}

/// What [`HistoryStore::prune_history`] deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrunedHistory {
    pub reports: u64,
    pub five_minute_buckets: u64,
    pub hourly_buckets: u64,
}

/// History beyond the raw results (proposal 0007 §2, D-111).
///
/// Storing a report also adds its results to the 5-minute, hourly and daily
/// rollups, in the same transaction ([`ReportStore::save_report`]), so the
/// rollups always equal an aggregation of every result ever stored, including
/// those since pruned. Rollups are kept under the company the report was
/// stored under: a probe moved to another company leaves its history behind.
/// Deleting a company's or probe's data deletes its rollups too; archiving
/// keeps them.
#[async_trait]
pub trait HistoryStore: Send + Sync {
    /// A check's buckets of `width` under `company_id` that overlap
    /// `[from, to)`, oldest first.
    async fn check_history(
        &self,
        company_id: &str,
        check_id: &str,
        width: RollupWidth,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StorageResult<Vec<CheckBucket>>;

    /// A check's metric buckets, as [`HistoryStore::check_history`]; by key,
    /// then oldest first.
    async fn metric_history(
        &self,
        company_id: &str,
        check_id: &str,
        width: RollupWidth,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StorageResult<Vec<MetricBucket>>;

    /// Each check's totals over the company's buckets of `width` that overlap
    /// `[from, to)`, by check ID.
    async fn company_check_totals(
        &self,
        company_id: &str,
        width: RollupWidth,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> StorageResult<Vec<CheckTotals>>;

    /// A check's newest raw results stored for `company_id` (their report's
    /// company, D-116), newest first, at most `limit`.
    async fn check_results(
        &self,
        company_id: &str,
        check_id: &str,
        limit: u32,
    ) -> StorageResult<Vec<StoredResult>>;

    /// The saved retention, or the default if none was saved.
    async fn history_retention(&self) -> StorageResult<HistoryRetention>;

    async fn set_history_retention(
        &self,
        retention: &HistoryRetention,
        updated_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<()>;

    /// Delete reports (with their results) from before `cutoffs.raw`, except
    /// each probe's newest, and rollup buckets that started before their
    /// tier's cutoff. Daily rollups stay.
    async fn prune_history(&self, cutoffs: &HistoryCutoffs) -> StorageResult<PrunedHistory>;
}

/// Everything the hub needs from a storage backend.
pub trait Storage:
    ReportStore
    + ProbeStore
    + AlertStore
    + UserStore
    + CompanyStore
    + ProbeRecordStore
    + CheckStore
    + TemplateStore
    + CommandStore
    + AuditStore
    + ArchiveStore
    + BackupStore
    + RotationStore
    + AcmeStore
    + ThresholdStore
    + MaintenanceStore
    + ChannelStore
    + IncidentStore
    + RolloutStore
    + UpgradeStore
    + HistoryStore
{
}

impl<
    T: ReportStore
        + ProbeStore
        + AlertStore
        + UserStore
        + CompanyStore
        + ProbeRecordStore
        + CheckStore
        + TemplateStore
        + CommandStore
        + AuditStore
        + ArchiveStore
        + BackupStore
        + RotationStore
        + AcmeStore
        + ThresholdStore
        + MaintenanceStore
        + ChannelStore
        + IncidentStore
        + RolloutStore
        + UpgradeStore
        + HistoryStore,
> Storage for T
{
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_range_parses_known_values_and_defaults_to_24h() {
        assert_eq!(UptimeRange::parse(Some("7d")), UptimeRange::Days7);
        assert_eq!(UptimeRange::parse(Some("30d")), UptimeRange::Days30);
        assert_eq!(UptimeRange::parse(Some("all")), UptimeRange::All);
        assert_eq!(UptimeRange::parse(Some("24h")), UptimeRange::Hours24);
        assert_eq!(UptimeRange::parse(Some("fortnight")), UptimeRange::Hours24);
        assert_eq!(UptimeRange::parse(None), UptimeRange::Hours24);
    }
}
