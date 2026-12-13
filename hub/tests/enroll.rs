//! Enrollment (M2-01, D-47): "Add probe" gives a code; a probe redeems it
//! with `POST /api/enroll` and from then on reports for the company and site
//! the hub chose, whatever its reports say.
#![cfg(feature = "ssr")]

mod support;

use axum::http::StatusCode;
use chrono::Duration;
use common::enrollment::{EnrollRequest, EnrollResponse, EnrollmentCode, SignedEnrollRequest};
use hub_lib::model::{
    CheckHistory, CompanyProbe, CreatedCode, DashboardCompany, EnrollmentCodeInfo, MonthlyReport,
    ProbeInfo, ProblemsView, Role, Status,
};
use serde_json::{Value, json};
use support::*;

/// A hub with company `acme` (site `hq`) and the Owner's session.
async fn hub_with_acme() -> (TestHub, String) {
    let hub = TestHub::new(&[]).await;
    let owner = hub.login().await;
    hub.post_json(
        "/api/companies",
        Some(&owner),
        json!({ "id": "acme", "name": "ACME" }),
    )
    .await;
    hub.post_json(
        "/api/companies/acme/sites",
        Some(&owner),
        json!({ "id": "hq", "name": "Headquarters" }),
    )
    .await;
    (hub, owner)
}

async fn create_code(hub: &TestHub, cookie: &str, body: Value) -> TestResponse {
    hub.post_json("/api/enrollment-codes", Some(cookie), body)
        .await
}

async fn new_code(hub: &TestHub, cookie: &str, max_uses: Option<u32>) -> CreatedCode {
    let body = json!({
        "company_id": "acme", "site_id": "hq", "max_uses": max_uses,
        "hub_url": "https://hub.example.com:3443",
    });
    let response = create_code(hub, cookie, body).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    response.json()
}

/// What `probe enroll <code>` sends, from `probe`.
fn enroll_request(hub: &TestHub, probe: &TestProbe, code: &str) -> Vec<u8> {
    let code = EnrollmentCode::decode(code).expect("a valid code");
    let request = EnrollRequest {
        token_id: hex::encode(code.token_id),
        secret: hex::encode(code.secret),
        probe_id: probe.id.clone(),
        hostname: format!("{}-host", probe.name),
        os: "linux".into(),
        arch: "x86_64".into(),
        probe_version: "0.1.0".into(),
        timestamp: hub.now().to_rfc3339(),
    };
    signed_and_sealed(hub, probe, request)
}

fn signed_and_sealed(hub: &TestHub, probe: &TestProbe, request: EnrollRequest) -> Vec<u8> {
    let signature = hex::encode(probe.sign_bytes(&serde_json::to_vec(&request).unwrap()));
    seal(
        &SignedEnrollRequest { request, signature },
        &hub.public_key(),
    )
}

async fn enroll(hub: &TestHub, probe: &TestProbe, code: &str) -> TestResponse {
    hub.post_bytes("/api/enroll", enroll_request(hub, probe, code))
        .await
}

#[tokio::test]
async fn a_probe_enrolls_with_a_code_and_the_hub_decides_its_company() {
    let (hub, owner) = hub_with_acme().await;
    let created = new_code(&hub, &owner, Some(1)).await;

    // The code tells the probe everything it needs to trust this hub.
    let code = EnrollmentCode::decode(&created.code).unwrap();
    assert_eq!(code.hub_key, hub.public_key());
    assert_eq!(code.hub_signing_key, hub.signing_key());
    assert_eq!(code.hub_url, "https://hub.example.com:3443");

    let probe = TestProbe::new("pc1");
    let response = enroll(&hub, &probe, &created.code).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let enrolled: EnrollResponse = response.json();
    assert_eq!(enrolled.probe_id, probe.id);
    assert_eq!(
        enrolled.name, "pc1-host",
        "the hostname, as no name was given"
    );
    assert_eq!(
        (enrolled.company_name.as_str(), enrolled.site_name.as_str()),
        ("ACME", "Headquarters")
    );

    // Its reports count for acme/hq, whatever company and site they claim (D-17).
    let report = probe.signed_report(
        "someone-else",
        hub.now(),
        vec![ping("gw", "10.0.0.1", true)],
    );
    assert_eq!(hub.send_report(&report).await, StatusCode::OK);
    let probes: Vec<ProbeInfo> = hub.get_json("/api/probes").await;
    assert_eq!(probes[0].company_id, "acme");
    assert_eq!(probes[0].site_id, "hq");
    assert_eq!(probes[0].os.as_deref(), Some("linux"));
    assert!(probes[0].last_seen_at.is_some());
    let stored: String = sqlx::query_scalar("SELECT company_id FROM reports")
        .fetch_one(hub.pool())
        .await
        .unwrap();
    assert_eq!(stored, "acme");
    let companies: Vec<Value> = hub.get_json("/api/companies").await;
    assert_eq!(companies.len(), 1, "no company is created from a report");
}

#[tokio::test]
async fn codes_keep_their_limit_and_expire() {
    let (hub, owner) = hub_with_acme().await;
    let once = new_code(&hub, &owner, Some(1)).await;
    assert_eq!(
        enroll(&hub, &TestProbe::new("a"), &once.code).await.status,
        StatusCode::OK
    );
    let reused = enroll(&hub, &TestProbe::new("b"), &once.code).await;
    assert_eq!(reused.status, StatusCode::FORBIDDEN);
    assert_eq!(reused.error_code(), "invalid_code");

    let twice = new_code(&hub, &owner, Some(2)).await;
    for name in ["c", "d"] {
        assert_eq!(
            enroll(&hub, &TestProbe::new(name), &twice.code)
                .await
                .status,
            StatusCode::OK
        );
    }
    assert_eq!(
        enroll(&hub, &TestProbe::new("e"), &twice.code)
            .await
            .error_code(),
        "invalid_code"
    );

    let later = new_code(&hub, &owner, Some(1)).await;
    hub.clock.advance(Duration::hours(25));
    let probe = TestProbe::new("f");
    let expired = enroll(&hub, &probe, &later.code).await;
    assert_eq!(
        expired.error_code(),
        "invalid_code",
        "valid 24 hours by default"
    );

    let codes: Vec<EnrollmentCodeInfo> = hub.get_json("/api/enrollment-codes").await;
    assert!(codes.is_empty(), "used-up and expired codes aren't listed");
}

#[tokio::test]
async fn codes_without_a_limit_enroll_any_number_until_revoked() {
    let (hub, owner) = hub_with_acme().await;
    let open = new_code(&hub, &owner, None).await;
    assert_eq!(open.info.max_uses, None, "no limit by default");
    for name in ["a", "b", "c"] {
        assert_eq!(
            enroll(&hub, &TestProbe::new(name), &open.code).await.status,
            StatusCode::OK
        );
    }
    let codes: Vec<EnrollmentCodeInfo> = hub.get_json("/api/enrollment-codes").await;
    assert_eq!(codes.len(), 1, "still usable");
    assert_eq!((codes[0].max_uses, codes[0].uses), (None, 3));

    let revoked = hub
        .post_json(
            &format!("/api/enrollment-codes/{}/revoke", open.info.id),
            Some(&owner),
            json!({}),
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK);
    let late = enroll(&hub, &TestProbe::new("d"), &open.code).await;
    assert_eq!(late.error_code(), "invalid_code");
}

#[tokio::test]
async fn a_revoked_code_or_a_wrong_secret_is_refused() {
    let (hub, owner) = hub_with_acme().await;
    let created = new_code(&hub, &owner, Some(5)).await;
    let mut code = EnrollmentCode::decode(&created.code).unwrap();
    code.secret[0] ^= 1;
    let forged = enroll(&hub, &TestProbe::new("x"), &code.encode()).await;
    assert_eq!(forged.error_code(), "invalid_code");

    let codes: Vec<EnrollmentCodeInfo> = hub.get_json("/api/enrollment-codes").await;
    assert_eq!(codes.len(), 1);
    let revoke = format!("/api/enrollment-codes/{}/revoke", codes[0].id);
    assert_eq!(
        hub.post_json(&revoke, Some(&owner), json!({})).await.status,
        StatusCode::OK
    );
    let revoked = enroll(&hub, &TestProbe::new("y"), &created.code).await;
    assert_eq!(revoked.error_code(), "invalid_code");
}

#[tokio::test]
async fn the_request_must_be_signed_by_the_probe_and_timely() {
    let (hub, owner) = hub_with_acme().await;
    let created = new_code(&hub, &owner, Some(5)).await;
    let code = EnrollmentCode::decode(&created.code).unwrap();
    let (probe, impostor) = (TestProbe::new("p"), TestProbe::new("i"));
    let request = |probe_id: &str, at: chrono::DateTime<chrono::Utc>| EnrollRequest {
        token_id: hex::encode(code.token_id),
        secret: hex::encode(code.secret),
        probe_id: probe_id.into(),
        hostname: "h".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        probe_version: "0.1.0".into(),
        timestamp: at.to_rfc3339(),
    };

    // Signed by one key, naming another: a probe can't enroll someone else's key.
    let sealed = signed_and_sealed(&hub, &impostor, request(&probe.id, hub.now()));
    let response = hub.post_bytes("/api/enroll", sealed).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.error_code(), "bad_signature");

    let late = signed_and_sealed(
        &hub,
        &probe,
        request(&probe.id, hub.now() - Duration::minutes(10)),
    );
    let response = hub.post_bytes("/api/enroll", late).await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);

    let garbage = hub.post_bytes("/api/enroll", vec![0u8; 64]).await;
    assert_eq!(garbage.status, StatusCode::UNAUTHORIZED);
}

/// The codes still usable, with their uses.
async fn code_uses(hub: &TestHub) -> Vec<i64> {
    let codes: Vec<EnrollmentCodeInfo> = hub.get_json("/api/enrollment-codes").await;
    codes.iter().map(|c| c.uses).collect()
}

/// Company `zeta` (site `main`) and a single-use code of it.
async fn zeta_and_its_code(hub: &TestHub, owner: &str) -> CreatedCode {
    hub.post_json(
        "/api/companies",
        Some(owner),
        json!({ "id": "zeta", "name": "Zeta" }),
    )
    .await;
    hub.post_json(
        "/api/companies/zeta/sites",
        Some(owner),
        json!({ "id": "main", "name": "Main" }),
    )
    .await;
    let response = create_code(
        hub,
        owner,
        json!({ "company_id": "zeta", "site_id": "main", "max_uses": 1,
                "hub_url": "https://hub.example.com:3443" }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    response.json()
}

/// A deleted (revoked) identity never comes back (D-116): enrolling it again
/// is refused with `409 probe_revoked`, which leaves the code unused, and the
/// probe comes back as a new identity with the same code.
#[tokio::test]
async fn a_revoked_probe_is_refused_and_comes_back_as_a_new_identity() {
    let (hub, owner) = hub_with_acme().await;
    let probe = TestProbe::new("pc1");
    let first = new_code(&hub, &owner, Some(1)).await;
    enroll(&hub, &probe, &first.code).await;

    let delete = format!("/api/probes/{}/delete", probe.id);
    assert_eq!(
        hub.post_json(&delete, Some(&owner), json!({})).await.status,
        StatusCode::OK
    );
    // The probe is told so in a signed answer, so it can stop reporting
    // (a plain 403 could come from anyone on the path).
    let report = probe.signed_report("acme", hub.now(), vec![]);
    let (status, ack) = hub.send_report_for_ack(&probe, &report).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(ack.expect("a signed ack").revoked);

    let again = new_code(&hub, &owner, Some(1)).await;
    let refused = enroll(&hub, &probe, &again.code).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text());
    assert_eq!(refused.error_code(), "probe_revoked");
    assert_eq!(
        code_uses(&hub).await,
        [0],
        "the refusal left the code unused"
    );

    // What the probe does next: a new key, the same code.
    let renewed = TestProbe::new("pc1");
    assert_eq!(
        enroll(&hub, &renewed, &again.code).await.status,
        StatusCode::OK
    );
    hub.clock.advance(Duration::seconds(60));
    hub.report_now(&renewed, "acme", vec![]).await;
    let report = probe.signed_report("acme", hub.now(), vec![]);
    assert_eq!(
        hub.send_report(&report).await,
        StatusCode::FORBIDDEN,
        "the old identity stays revoked"
    );
    let probes: Vec<ProbeInfo> = hub.get_json("/api/probes").await;
    let states: Vec<(&str, &str)> = probes
        .iter()
        .map(|p| (p.id.as_str(), p.state.as_str()))
        .collect();
    assert_eq!(states.len(), 2, "{states:?}");
    assert!(states.contains(&(probe.id.as_str(), "revoked")));
    assert!(states.contains(&(renewed.id.as_str(), "active")));
}

/// A registration never changes company (D-116): another company's code is
/// refused for a probe active elsewhere (`409 probe_in_another_company`),
/// which leaves the code unused and both companies seeing what they saw.
/// Moving the machine is: delete the probe in its company, then enroll the
/// machine as a new identity. Each company keeps only its own probe and
/// history. (This replaces D-47/D-115's move, and with it the audit's
/// suspected S1 and S3, which needed one.)
#[tokio::test]
async fn enrolling_in_another_company_is_refused_until_deleted_there() {
    let (hub, owner) = hub_with_acme().await;
    let to_zeta = zeta_and_its_code(&hub, &owner).await;
    let acme = hub
        .login_scoped("acme-client", Role::Client, &["acme"])
        .await;
    let zeta = hub
        .login_scoped("zeta-client", Role::Client, &["zeta"])
        .await;

    let probe = TestProbe::new("pc1");
    let code = new_code(&hub, &owner, Some(1)).await;
    assert_eq!(
        enroll(&hub, &probe, &code.code).await.status,
        StatusCode::OK
    );
    let down = || vec![ping("NAS", "10.0.0.20", false)];
    hub.report_now(&probe, "acme", down()).await;

    // What a user sees: the companies on the dashboard holding a probe, the
    // companies listing a problem, and the probes `company`'s page lists.
    let sees = |cookie: String, company: &'static str| {
        let hub = &hub;
        async move {
            let dashboard: Vec<DashboardCompany> = hub
                .get("/api/dashboard/companies", Some(&cookie))
                .await
                .json();
            let problems: ProblemsView = hub.get("/api/problems", Some(&cookie)).await.json();
            let page: Vec<CompanyProbe> = hub
                .get(&format!("/api/company/{company}/probes"), Some(&cookie))
                .await
                .json();
            (
                dashboard
                    .into_iter()
                    .filter(|c| c.total_probes > 0)
                    .map(|c| c.company_id)
                    .collect::<Vec<_>>(),
                problems
                    .companies
                    .into_iter()
                    .map(|c| c.company_id)
                    .collect::<Vec<_>>(),
                page.into_iter().map(|p| p.probe_id).collect::<Vec<_>>(),
            )
        }
    };
    let nothing = (vec![], vec![], vec![]);
    let acme_sees = (
        vec!["acme".to_string()],
        vec!["acme".to_string()],
        vec![probe.id.clone()],
    );
    assert_eq!(sees(acme.clone(), "acme").await, acme_sees);
    assert_eq!(sees(zeta.clone(), "zeta").await, nothing);

    let refused = enroll(&hub, &probe, &to_zeta.code).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text());
    assert_eq!(refused.error_code(), "probe_in_another_company");
    assert_eq!(code_uses(&hub).await, [0], "Zeta's code is left unused");
    assert_eq!(sees(acme.clone(), "acme").await, acme_sees, "still Acme's");
    assert_eq!(sees(zeta.clone(), "zeta").await, nothing);

    // Its next report, whatever company it claims, is still Acme's.
    hub.clock.advance(Duration::minutes(1));
    hub.report_now(&probe, "zeta", down()).await;
    assert_eq!(sees(zeta.clone(), "zeta").await, nothing);

    // The move D-116 describes: delete it in Acme, enroll a new identity.
    let delete = format!("/api/probes/{}/delete", probe.id);
    assert_eq!(
        hub.post_json(&delete, Some(&owner), json!({})).await.status,
        StatusCode::OK
    );
    let renewed = TestProbe::new("pc1");
    assert_eq!(
        enroll(&hub, &renewed, &to_zeta.code).await.status,
        StatusCode::OK
    );
    hub.clock.advance(Duration::minutes(1));
    hub.report_now(&renewed, "zeta", down()).await;
    let (_, _, zeta_page) = sees(zeta, "zeta").await;
    assert_eq!(
        zeta_page,
        std::slice::from_ref(&renewed.id),
        "Zeta has only the new probe"
    );
    let (_, _, acme_page) = sees(acme, "acme").await;
    assert!(
        !acme_page.contains(&renewed.id),
        "Acme sees nothing of Zeta's probe: {acme_page:?}"
    );
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT probe_id, company_id FROM reports ORDER BY id")
            .fetch_all(hub.pool())
            .await
            .unwrap();
    assert_eq!(
        stored,
        [
            (probe.id.clone(), "acme".to_string()),
            (probe.id.clone(), "acme".to_string()),
            (renewed.id.clone(), "zeta".to_string()),
        ],
        "every report stays with the company it was stored for"
    );
}

/// The check page of a probe moved to another company shows the new company
/// only what was stored for it: not the old company's raw results and
/// incidents, which share the check's ID (the pre-RC audit's F1; history
/// keeps the company it was stored for, D-116). The storage conformance
/// suite pins the same rule for each backend; this proves the page uses it.
/// Enrollment no longer moves a probe (D-116), so the move is seeded, as a
/// database where a probe was moved under D-47/D-115 still holds it.
#[tokio::test]
async fn a_moved_probes_check_page_shows_the_new_company_nothing_of_the_old() {
    let (hub, owner) = hub_with_acme().await;
    hub.post_json(
        "/api/companies",
        Some(&owner),
        json!({ "id": "zeta", "name": "Zeta" }),
    )
    .await;
    hub.post_json(
        "/api/companies/zeta/sites",
        Some(&owner),
        json!({ "id": "main", "name": "Main" }),
    )
    .await;
    let acme = hub
        .login_scoped("acme-client", Role::Client, &["acme"])
        .await;
    let zeta = hub
        .login_scoped("zeta-client", Role::Client, &["zeta"])
        .await;

    // Acme's: three Down results, enough to open an incident (fail_after 2).
    let probe = TestProbe::new("pc1");
    let code = new_code(&hub, &owner, Some(1)).await;
    assert_eq!(
        enroll(&hub, &probe, &code.code).await.status,
        StatusCode::OK
    );
    for _ in 0..3 {
        hub.report_now(&probe, "acme", vec![ping("NAS", "10.0.0.20", false)])
            .await;
        hub.clock.advance(Duration::minutes(1));
    }
    let mut incidents = 0i64;
    for _ in 0..100 {
        incidents = sqlx::query_scalar("SELECT COUNT(*) FROM incidents WHERE company_id = 'acme'")
            .fetch_one(hub.pool())
            .await
            .unwrap();
        if incidents > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(incidents, 1, "Acme's outage opened an incident");
    let checks: Value = hub
        .get(&format!("/api/probes/{}/checks", probe.id), Some(&owner))
        .await
        .json();
    let check_id = checks["checks"][0]["id"].as_str().unwrap().to_string();
    let page = format!("/api/checks/{check_id}/history?range=24h");

    let history: CheckHistory = hub.get(&page, Some(&acme)).await.json();
    assert_eq!(history.recent.len(), 3, "Acme sees its results");
    assert_eq!(history.incidents.len(), 1, "and its incident");

    // Moved to Zeta (seeded, see above): the check is Zeta's from now on.
    hub.place_probe(&probe.id, "pc1", "zeta", "main").await;
    let response = hub.get(&page, Some(&zeta)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let history: CheckHistory = response.json();
    assert_eq!(history.company_id, "zeta");
    assert!(
        history.recent.is_empty(),
        "Zeta sees none of Acme's raw results: {:?}",
        history.recent
    );
    assert!(
        history.incidents.is_empty(),
        "Zeta sees none of Acme's incidents: {:?}",
        history.incidents
    );
    assert_eq!(history.incident_count, 0);

    // Zeta's own report shows; Acme's stay out.
    hub.report_now(&probe, "zeta", vec![ping("NAS", "10.0.0.20", true)])
        .await;
    let history: CheckHistory = hub.get(&page, Some(&zeta)).await.json();
    assert_eq!(history.recent.len(), 1, "only Zeta's own result");
    assert_eq!(history.recent[0].status, Status::Up);
    assert!(history.incidents.is_empty());
}

#[tokio::test]
async fn probes_can_be_renamed_moved_within_their_company_and_timed() {
    let (hub, owner) = hub_with_acme().await;
    hub.post_json(
        "/api/companies/acme/sites",
        Some(&owner),
        json!({ "id": "branch", "name": "Branch" }),
    )
    .await;
    let probe = TestProbe::new("pc1");
    let code = new_code(&hub, &owner, Some(1)).await;
    enroll(&hub, &probe, &code.code).await;

    let path = format!("/api/probes/{}", probe.id);
    let moved = hub
        .post_json(
            &path,
            Some(&owner),
            json!({ "name": "Front desk", "site_id": "branch", "interval_secs": 30 }),
        )
        .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.text());
    let probes: Vec<ProbeInfo> = hub.get_json("/api/probes").await;
    assert_eq!(
        (
            probes[0].name.as_str(),
            probes[0].site_name.as_str(),
            probes[0].interval_secs
        ),
        ("Front desk", "Branch", 30)
    );

    for bad in [
        json!({ "name": "x", "site_id": "nowhere", "interval_secs": 30 }),
        json!({ "name": "x", "site_id": "hq", "interval_secs": 1 }),
        json!({ "name": "x", "site_id": "hq", "interval_secs": 86_400 }),
    ] {
        let refused = hub.post_json(&path, Some(&owner), bad.clone()).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn code_requests_are_validated() {
    let (hub, owner) = hub_with_acme().await;
    let base = json!({ "company_id": "acme", "site_id": "hq", "hub_url": "https://h:3443" });
    let with = |key: &str, value: Value| {
        let mut body = base.clone();
        body[key] = value;
        body
    };
    for (body, expected) in [
        (with("site_id", json!("nowhere")), StatusCode::BAD_REQUEST),
        (with("max_uses", json!(0)), StatusCode::BAD_REQUEST),
        (with("valid_hours", json!(10_000)), StatusCode::BAD_REQUEST),
        (with("hub_url", json!("ftp://h")), StatusCode::BAD_REQUEST),
        (with("company_id", json!("nobody")), StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            create_code(&hub, &owner, body.clone()).await.status,
            expected,
            "{body}"
        );
    }
}

#[tokio::test]
async fn https_codes_pin_the_hubs_certificate_key() {
    let (hub, owner) = hub_with_acme().await;
    let cert = hub.dir().join("cert.pem");
    let key = hub.dir().join("key.pem");
    let (pem, _) = hub_lib::tls::load_or_create_tls_cert(
        cert.to_str().unwrap(),
        key.to_str().unwrap(),
        "127.0.0.1",
    )
    .unwrap();
    {
        let mut config = hub.state.config.write().await;
        config.server.tls.enabled = true;
        config.server.tls.cert_path = cert.to_string_lossy().into_owned();
    }
    // As after a reload: the hub reads its pins again.
    hub_lib::rotation::refresh(&hub.state).await.unwrap();
    let expected = hub_lib::tls::cert_spki_sha256(&pem).unwrap();

    let https = new_code(&hub, &owner, Some(1)).await;
    assert_eq!(
        EnrollmentCode::decode(&https.code).unwrap().tls_spki_sha256,
        Some(expected)
    );
    let body = json!({ "company_id": "acme", "site_id": "hq", "hub_url": "http://h:3000" });
    let http: CreatedCode = create_code(&hub, &owner, body).await.json();
    assert_eq!(
        EnrollmentCode::decode(&http.code).unwrap().tls_spki_sha256,
        None,
        "no pin for plain HTTP"
    );
}

#[tokio::test]
async fn enrollment_and_codes_are_audited() {
    let (hub, owner) = hub_with_acme().await;
    let code = new_code(&hub, &owner, Some(1)).await;
    let probe = TestProbe::new("pc1");
    enroll(&hub, &probe, &code.code).await;

    let entries: Vec<hub_lib::model::AuditEntry> = hub.get_json("/api/audit?target=acme").await;
    let actions: Vec<&str> = entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "probe.enroll",
            "code.create",
            "site.create",
            "company.create"
        ]
    );
    let enroll = &entries[0];
    assert_eq!(enroll.target_id.as_deref(), Some(probe.id.as_str()));
    assert!(enroll.details.as_deref().unwrap().contains("pc1-host"));
    assert!(
        !serde_json::to_string(&entries)
            .unwrap()
            .contains(&code.code),
        "the code itself is never logged"
    );
}

// ---------------------------------------------------------------------------
// Delete and Purge (M2-16, D-116)
// ---------------------------------------------------------------------------

/// An Acme probe, enrolled with a code, whose check `NAS` went down three
/// times (an incident, fail_after 2); the check's ID and history page.
async fn acme_probe_with_an_outage(hub: &TestHub, owner: &str) -> (TestProbe, String, String) {
    let probe = TestProbe::new("pc1");
    let code = new_code(hub, owner, Some(1)).await;
    assert_eq!(enroll(hub, &probe, &code.code).await.status, StatusCode::OK);
    for _ in 0..3 {
        hub.report_now(&probe, "acme", vec![ping("NAS", "10.0.0.20", false)])
            .await;
        hub.clock.advance(Duration::minutes(1));
    }
    let checks: Value = hub
        .get(&format!("/api/probes/{}/checks", probe.id), Some(owner))
        .await
        .json();
    let check_id = checks["checks"][0]["id"].as_str().unwrap().to_string();
    let page = format!("/api/checks/{check_id}/history?range=24h");
    for _ in 0..100 {
        let history: CheckHistory = hub.get(&page, Some(owner)).await.json();
        if !history.incidents.is_empty() {
            return (probe, check_id, page);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the outage opened no incident");
}

/// Deleting a probe keeps its history, which its own company still reads
/// and nobody else does, and takes it out of active monitoring.
#[tokio::test]
async fn a_deleted_probes_history_stays_its_companys_only() {
    let (hub, owner) = hub_with_acme().await;
    zeta_and_its_code(&hub, &owner).await;
    let acme = hub
        .login_scoped("acme-client", Role::Client, &["acme"])
        .await;
    let zeta = hub
        .login_scoped("zeta-client", Role::Client, &["zeta"])
        .await;
    let (probe, check_id, page) = acme_probe_with_an_outage(&hub, &owner).await;

    let delete = format!("/api/probes/{}/delete", probe.id);
    let deleted = hub.post_json(&delete, Some(&owner), json!({})).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    let again = hub.post_json(&delete, Some(&owner), json!({})).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST, "deleted already");

    // Its settings and checks stay as they were, with its history.
    for (path, body) in [
        (
            format!("/api/probes/{}", probe.id),
            json!({ "name": "x", "site_id": "hq", "interval_secs": 60 }),
        ),
        (format!("/api/checks/{check_id}/delete"), json!({})),
    ] {
        let refused = hub.post_json(&path, Some(&owner), body).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{path}");
    }

    let history: CheckHistory = hub.get(&page, Some(&acme)).await.json();
    assert_eq!(history.recent.len(), 3, "Acme keeps its results");
    assert_eq!(history.incidents.len(), 1, "and its incident, ended");
    assert_eq!(
        hub.get(&page, Some(&zeta)).await.status,
        StatusCode::NOT_FOUND,
        "nobody else sees it"
    );

    // Out of the dashboard, Problems and the company's probes; listed as
    // deleted among the company's registrations.
    let dashboard: Vec<DashboardCompany> = hub
        .get("/api/dashboard/companies", Some(&acme))
        .await
        .json();
    assert!(
        dashboard.iter().all(|c| c.total_probes == 0),
        "{dashboard:?}"
    );
    let problems: ProblemsView = hub.get("/api/problems", Some(&acme)).await.json();
    assert!(problems.companies.is_empty(), "{problems:?}");
    let page: Vec<CompanyProbe> = hub
        .get("/api/company/acme/probes", Some(&acme))
        .await
        .json();
    assert!(page.is_empty());
    let records: Vec<ProbeInfo> = hub.get_json("/api/probes").await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].state, "revoked");

    let audit: Vec<Value> = hub.get_json("/api/audit?action=probe").await;
    assert_eq!(audit[0]["action"], "probe.delete");
}

/// Purging a probe leaves only its revoked registration: nothing in its
/// company's reports or history, and its key stays refused.
#[tokio::test]
async fn a_purged_probe_leaves_nothing_and_its_key_stays_refused() {
    let (hub, owner) = hub_with_acme().await;
    let (probe, _, page) = acme_probe_with_an_outage(&hub, &owner).await;

    let purge = format!("/api/probes/{}/purge", probe.id);
    let purged = hub.post_json(&purge, Some(&owner), json!({})).await;
    assert_eq!(purged.status, StatusCode::OK, "{}", purged.text());

    assert_eq!(
        hub.get(&page, Some(&owner)).await.status,
        StatusCode::NOT_FOUND,
        "its checks are gone"
    );
    let report: MonthlyReport = hub
        .get_json("/api/companies/acme/report?month=2026-03")
        .await;
    assert!(
        report.sites.iter().all(|s| s.checks.is_empty()),
        "{report:?}"
    );
    for table in ["reports", "check_results", "incidents"] {
        let rows: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(hub.pool())
            .await
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }

    let records: Vec<ProbeInfo> = hub.get_json("/api/probes").await;
    assert_eq!(records.len(), 1, "the registration stays");
    assert_eq!(records[0].state, "revoked");
    let code = new_code(&hub, &owner, Some(1)).await;
    let refused = enroll(&hub, &probe, &code.code).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text());
    assert_eq!(refused.error_code(), "probe_revoked");

    let audit: Vec<Value> = hub.get_json("/api/audit?action=probe").await;
    assert_eq!(audit[0]["action"], "probe.purge");
}

/// Delete and Purge are data management: Owner and Admin only.
#[tokio::test]
async fn only_owners_and_admins_delete_or_purge_probes() {
    let (hub, owner) = hub_with_acme().await;
    let probe = TestProbe::new("pc1");
    let code = new_code(&hub, &owner, Some(1)).await;
    enroll(&hub, &probe, &code.code).await;

    for role in [Role::Technician, Role::Viewer] {
        let cookie = hub.login_as(role).await;
        for action in ["delete", "purge"] {
            let path = format!("/api/probes/{}/{action}", probe.id);
            let refused = hub.post_json(&path, Some(&cookie), json!({})).await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{role:?} {action}");
        }
    }
    let admin = hub.login_as(Role::Admin).await;
    let path = format!("/api/probes/{}/delete", probe.id);
    let deleted = hub.post_json(&path, Some(&admin), json!({})).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
}
