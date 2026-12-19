//! A probe's lifecycle and its company's data (D-116), for SQLite.
//!
//! - **Delete** ([`delete_probe`]): revoke the registration, keep its data,
//!   end its open incidents.
//! - **Purge** ([`purge_probe`]): revoke it and delete everything collected
//!   from it, keeping only the revoked registration (so its key stays refused).
//! - **Delete data** ([`delete_probe_data`], [`delete_company_data`]): delete
//!   what was collected, revoke nothing.
//!
//! Each runs in one transaction, so a failure leaves everything as it was.

use chrono::{DateTime, Utc};
use sqlx::{SqliteConnection, SqlitePool};

use super::incidents;
use crate::storage::{PROBE_ACTIVE, PROBE_REVOKED, StoredIncidentEvent};

/// Run `sql` with `id` bound to every `?1`.
async fn run(conn: &mut SqliteConnection, sql: &str, id: &str) -> sqlx::Result<()> {
    sqlx::query(sql).bind(id).execute(conn).await?;
    Ok(())
}

/// Delete what was collected from the probe: its reports with their results
/// and metrics (by cascade), its incidents with their events (by cascade),
/// and its history rollups.
async fn forget_collected(conn: &mut SqliteConnection, probe_id: &str) -> sqlx::Result<()> {
    run(
        conn,
        "DELETE FROM check_results WHERE report_id IN (SELECT id FROM reports WHERE probe_id = ?1)",
        probe_id,
    )
    .await?;
    run(conn, "DELETE FROM reports WHERE probe_id = ?1", probe_id).await?;
    run(conn, "DELETE FROM incidents WHERE probe_id = ?1", probe_id).await?;
    super::history::delete_of(conn, "probe_id", probe_id).await
}

/// Forget the alert state of the probe's checks and of the probe itself
/// ("stopped reporting"), so its next results start afresh instead of being
/// judged against incidents that no longer exist.
async fn forget_alert_state(conn: &mut SqliteConnection, probe_id: &str) -> sqlx::Result<()> {
    run(
        conn,
        "DELETE FROM alert_states
         WHERE resource_key IN (SELECT id FROM checks WHERE probe_id = ?1)
            OR resource_key = 'probe_expiry:' || COALESCE(
                   (SELECT company_id FROM probes WHERE id = ?1),
                   (SELECT company_id FROM probe_heartbeats WHERE probe_id = ?1)) || ':' || ?1",
        probe_id,
    )
    .await
}

/// Data management: delete what the probe sent so far. It stays enrolled,
/// keeps its checks and silences, and keeps reporting (D-116).
pub(super) async fn delete_probe_data(pool: &SqlitePool, probe_id: &str) -> anyhow::Result<()> {
    let mut tx = super::write_transaction(pool).await?;
    forget_collected(&mut tx, probe_id).await?;
    forget_alert_state(&mut tx, probe_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Data management: delete what was recorded for the company, whichever of
/// its probes sent it (data stays with the company it was stored under).
pub(super) async fn delete_company_data(pool: &SqlitePool, company_id: &str) -> anyhow::Result<()> {
    let mut tx = super::write_transaction(pool).await?;
    for sql in [
        "DELETE FROM check_results WHERE report_id IN (SELECT id FROM reports WHERE company_id = ?1)",
        "DELETE FROM reports WHERE company_id = ?1",
        "DELETE FROM incidents WHERE company_id = ?1",
        "DELETE FROM alert_states
         WHERE resource_key IN (SELECT k.id FROM checks k JOIN probes p ON p.id = k.probe_id
                                WHERE p.company_id = ?1)
            OR substr(resource_key, 1, length('probe_expiry:' || ?1 || ':'))
               = 'probe_expiry:' || ?1 || ':'",
    ] {
        run(&mut tx, sql, company_id).await?;
    }
    super::history::delete_of(&mut tx, "company_id", company_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Probe management: revoke an active probe and end its open incidents with
/// `ended` (at `ended.at`, not as recoveries). Its data stays. `false` if no
/// such active probe.
pub(super) async fn delete_probe(
    pool: &SqlitePool,
    probe_id: &str,
    ended: &StoredIncidentEvent,
) -> anyhow::Result<bool> {
    let mut tx = super::write_transaction(pool).await?;
    let revoked =
        sqlx::query("UPDATE probes SET state = ?, revoked_at = ? WHERE id = ? AND state = ?")
            .bind(PROBE_REVOKED)
            .bind(ended.at)
            .bind(probe_id)
            .bind(PROBE_ACTIVE)
            .execute(&mut *tx)
            .await?;
    if revoked.rows_affected() == 0 {
        return Ok(false);
    }
    let open: Vec<i64> = sqlx::query_scalar(
        "UPDATE incidents SET closed_at = ?, recovered = 0
         WHERE probe_id = ? AND closed_at IS NULL RETURNING id",
    )
    .bind(ended.at)
    .bind(probe_id)
    .fetch_all(&mut *tx)
    .await?;
    for id in open {
        incidents::insert_event(&mut tx, id, ended).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Probe management: revoke the probe (if it isn't already) and delete all
/// data collected from it, its checks with their silences, maintenance
/// windows and alert state, its heartbeat and commands. Only the revoked
/// registration stays (ID, name, company and site, enrollment and revocation
/// times), so the hub still knows its key and refuses it. `false` if no such
/// probe.
pub(super) async fn purge_probe(
    pool: &SqlitePool,
    probe_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let mut tx = super::write_transaction(pool).await?;
    let company: Option<String> = sqlx::query_scalar("SELECT company_id FROM probes WHERE id = ?")
        .bind(probe_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(company) = company else {
        return Ok(false);
    };
    forget_collected(&mut tx, probe_id).await?;
    forget_alert_state(&mut tx, probe_id).await?;
    // Silences and windows of the probe or of its checks: nothing left to apply to.
    for (table, kind) in [
        ("alert_silences", "scope_type"),
        ("maintenance_windows", "scope_kind"),
    ] {
        sqlx::query(&format!(
            "DELETE FROM {table} WHERE company_id = ?1
               AND (({kind} = 'probe' AND scope_id = ?2)
                 OR ({kind} = 'check' AND scope_id IN (SELECT id FROM checks WHERE probe_id = ?2)))"
        ))
        .bind(&company)
        .bind(probe_id)
        .execute(&mut *tx)
        .await?;
    }
    for sql in [
        "DELETE FROM probe_commands WHERE probe_id = ?1",
        "DELETE FROM checks WHERE probe_id = ?1",
        "DELETE FROM probe_heartbeats WHERE probe_id = ?1",
    ] {
        run(&mut tx, sql, probe_id).await?;
    }
    sqlx::query(
        "UPDATE probes SET state = ?, revoked_at = COALESCE(revoked_at, ?),
             hostname = NULL, os = NULL, arch = NULL, probe_version = NULL, token_id = NULL,
             config_revision = NULL, config_rejected_revision = NULL, config_error = NULL,
             update_failed_version = NULL, update_failed_error = NULL, update_canary = 0,
             pins_current = NULL, pins_next = NULL, health = NULL,
             inventory = NULL, inventory_at = NULL, discovery = NULL, discovery_at = NULL
         WHERE id = ?",
    )
    .bind(PROBE_REVOKED)
    .bind(now)
    .bind(probe_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}
