import { Page } from "@playwright/test";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { COMPANY, PROBE_NAME, expect, test } from "./fixtures";

test("the probe trusts the hub's signed answers", async () => {
  // Every report is answered with an ack sealed for the probe and signed by
  // the hub (D-48); the probe logs a warning for any it can't trust.
  const log = fs.readFileSync(process.env.E2E_PROBE_LOG!, "utf8");
  expect(log).toContain("Report delivered to hub");
  expect(log).not.toContain("can't be trusted");
  expect(log).not.toContain("clock is off");
});

test("the probe runs the checks the hub gave it", async ({ loggedIn: page }) => {
  // Checks are hub records, sent in the signed answer to a report (D-49):
  // the probe has no config file, only the config.json it received.
  const res = await page.request.get(`/api/probes/${process.env.E2E_PROBE_ID}/checks`);
  expect(res.ok()).toBe(true);
  const state = await res.json();
  expect(state.sync).toBe("in_sync");
  expect(state.applied_revision).toBe(state.config_revision);
  expect(state.interval_secs).toBe(5);
  expect(state.checks.map((c: { name: string }) => c.name).sort()).toEqual(["Closed port", "Hub certificate", "Hub ping", "Hub port", "Hub redirect", "Probe program", "System service"]);

  const log = fs.readFileSync(process.env.E2E_PROBE_LOG!, "utf8");
  expect(log).toContain("New config from the hub");
  expect(log).not.toContain("can't use");
});

test("the probe says how it is doing, and the fleet view shows it", async ({ loggedIn: page }) => {
  // Each report carries the probe's health (protocol v8, D-73): when it
  // started, the reports it holds back, its clock against the hub's.
  const probes = await (await page.request.get("/api/probes")).json();
  const probe = probes.find((p: { id: string }) => p.id === process.env.E2E_PROBE_ID);
  expect(probe.health).toBeTruthy();
  expect(probe.health.queued_reports).toBe(0);
  expect(Math.abs(probe.health.clock_offset_secs)).toBeLessThanOrEqual(5);
  expect(probe.config_sync).toBeTruthy();

  await page.goto("/probes");
  await page.locator("html[data-hydrated]").waitFor({ state: "attached" });
  const row = page.locator(".fleet-table tbody tr", { hasText: PROBE_NAME });
  await expect(row).toHaveCount(1);
  await expect(row).toContainText(probe.probe_version);
  await expect(row).toContainText(COMPANY);
  await expect(row.locator(".fleet-badge")).toHaveText(/^(OK|ATTENTION)$/);

  // The filter narrows the list; "only those that need attention" keeps
  // the probe exactly when its badge says so.
  const filter = page.locator('input[name="fleet_filter"]');
  await filter.fill("no-such-probe-anywhere");
  await expect(row).toHaveCount(0);
  await filter.fill(PROBE_NAME);
  await expect(row).toHaveCount(1);
  const attention = (await row.locator(".fleet-badge").textContent()) === "ATTENTION";
  await page.locator('input[name="fleet_attention"]').check();
  await expect(row).toHaveCount(attention ? 1 : 0);

  // The probe's own page has its health too.
  await page.goto(`/probes/${process.env.E2E_PROBE_ID}`);
  const health = page.locator(".probe-health");
  await expect(health).toContainText("Running since");
  await expect(health).toContainText("Reports held back");
});

test("the company page lists the enrolled probe", async ({ loggedIn: page }) => {
  await page.goto(`/companies/${COMPANY}`);
  // Active probes only: deleted ones are listed under Deleted probes (D-116).
  const row = page.locator(".probes-table tr", { hasText: PROBE_NAME });
  await expect(row).toContainText("lab");
  await expect(row.getByRole("button", { name: "Delete", exact: true })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Deleted probes" })).toHaveCount(0);
});

/**
 * A probe of its own, enrolled with a code like a user's (`probe enroll`),
 * in a folder of its own and never started: its id.
 */
async function enrollSpare(page: Page, company: string, name: string): Promise<string> {
  const res = await page.request.post("/api/enrollment-codes", {
    data: { company_id: company, site_id: "lab", probe_name: name, hub_url: process.env.E2E_BASE_URL },
  });
  expect(res.ok()).toBe(true);
  const { code } = await res.json();
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "blentinel-e2e-spare-"));
  try {
    const exe = path.join(dir, path.basename(process.env.E2E_PROBE_EXE!));
    fs.copyFileSync(process.env.E2E_PROBE_EXE!, exe);
    const out = execFileSync(exe, ["enroll", code], { cwd: dir, encoding: "utf8", timeout: 60_000 });
    expect(out).toContain("Enrolled with");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
  const probes = await (await page.request.get("/api/probes")).json();
  return probes.find((p: { company_id: string; name: string }) => p.company_id === company && p.name === name).id;
}

/** The probe's state as the hub has it: "active" or "revoked". */
async function stateOf(page: Page, id: string): Promise<string> {
  const probes = await (await page.request.get("/api/probes")).json();
  return probes.find((p: { id: string }) => p.id === id).state;
}

test("Delete keeps a probe's history and Purge removes it, each once confirmed", async ({ loggedIn: page }) => {
  // A company of its own, so the shared probe the other tests read is untouched.
  const company = "e2e-retired";
  expect((await page.request.post("/api/companies", { data: { id: company, name: "Retired probes" } })).ok()).toBe(true);
  expect((await page.request.post(`/api/companies/${company}/sites`, { data: { id: "lab", name: "lab" } })).ok()).toBe(true);
  const kept = await enrollSpare(page, company, "kept-probe");
  const gone = await enrollSpare(page, company, "gone-probe");

  await page.goto(`/companies/${company}`);
  const active = page.locator(".probes-table").first();
  const keptRow = active.locator("tr", { hasText: "kept-probe" });
  const modal = page.locator(".modal");

  // Cancel changes nothing.
  await keptRow.getByRole("button", { name: "Delete", exact: true }).click();
  await expect(modal.getByRole("heading", { name: "Delete probe" })).toBeVisible();
  await expect(modal).toContainText('Delete "kept-probe"?');
  await expect(modal).toContainText("Everything it sent stays");
  await modal.getByRole("button", { name: "Cancel" }).click();
  await expect(modal).toHaveCount(0);
  expect(await stateOf(page, kept)).toBe("active");

  // Delete: it moves to Deleted probes, with a link to its page.
  await keptRow.getByRole("button", { name: "Delete", exact: true }).click();
  await modal.getByRole("button", { name: "Delete", exact: true }).click();
  await expect(modal).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "Deleted probes" })).toBeVisible();
  const deletedRow = page.locator("tr.inactive", { hasText: "kept-probe" });
  await expect(deletedRow).toHaveCount(1);
  await expect(deletedRow.getByRole("button", { name: "Delete", exact: true })).toHaveCount(0);
  await expect(keptRow).toHaveCount(0);
  expect(await stateOf(page, kept)).toBe("revoked");

  // Purge: confirmed with its own, stronger button.
  const goneRow = active.locator("tr", { hasText: "gone-probe" });
  await goneRow.getByRole("button", { name: "Purge", exact: true }).click();
  await expect(modal.getByRole("heading", { name: "Purge probe" })).toBeVisible();
  await expect(modal).toContainText("This can't be undone");
  await modal.getByRole("button", { name: "Purge for good" }).click();
  await expect(modal).toHaveCount(0);
  await expect(page.locator(".probes-table tr:not(.inactive)", { hasText: "gone-probe" })).toHaveCount(0);
  expect(await stateOf(page, gone)).toBe("revoked");
  await expect(page.locator(".info-text", { hasText: "No probes yet" })).toBeVisible();

  // The deleted probe's page says so, and so does the fleet view.
  await deletedRow.getByRole("link", { name: "kept-probe" }).click();
  await expect(page).toHaveURL(new RegExp(`/probes/${kept}$`));
  await expect(page.locator("strong", { hasText: "Deleted" })).toBeVisible();
  await page.goto("/probes");
  await expect(page.locator(".fleet-table tbody tr", { hasText: "kept-probe" }).locator(".fleet-badge")).toHaveText("DELETED");

  // A deleted probe can still be purged, from Deleted probes.
  await page.goto(`/companies/${company}`);
  await page.locator("tr.inactive", { hasText: "kept-probe" }).getByRole("button", { name: "Purge", exact: true }).click();
  await expect(modal).toContainText('Purge "kept-probe"?');
  await modal.getByRole("button", { name: "Purge for good" }).click();
  await expect(modal).toHaveCount(0);

  // Leave the dashboard as the other tests expect it.
  await page.request.post(`/api/companies/${company}/archive`, { data: { archived: true } });
});

test("Add probe shows a code once, and it can be revoked", async ({ loggedIn: page }) => {
  await page.goto(`/companies/${COMPANY}`);
  await page.getByRole("button", { name: "Add probe" }).click();
  await expect(page.locator('input[name="code_hub_url"]')).toHaveValue(/^https:\/\/127\.0\.0\.1:\d+$/);
  await page.locator('input[name="code_probe_name"]').fill("spare-probe");
  await page.getByRole("button", { name: "Create code" }).click();

  const code = page.locator(".enrollment-code");
  await expect(code).toHaveText(/^BLT1-/);
  const codeText = (await code.textContent())?.trim() ?? "";

  // One line per probe binary the hub has (D-53), checked by its SHA-256.
  const [download] = await (await page.request.get("/api/probe-downloads")).json();
  const line = page.locator(".install-command");
  await expect(line).toHaveCount(1);
  await expect(line).toContainText(download.os === "windows" ? "Windows" : "Linux");
  const command = line.locator(".enrollment-command");
  await expect(command).toContainText(`install --code ${codeText}`);
  await expect(command).toContainText(`/download/probe/${download.target}`);
  const shown = download.os === "windows" ? download.sha256.toUpperCase() : download.sha256;
  await expect(command).toContainText(shown);

  // The download is what the command checks for.
  const file = await page.request.get(`/download/probe/${download.target}`);
  expect(file.ok()).toBe(true);
  const hash = createHash("sha256").update(await file.body()).digest("hex");
  expect(hash).toBe(download.sha256);

  const pending = page.locator(".codes-table tr", { hasText: "spare-probe" });
  await expect(pending).toContainText("0 (no limit)");
  await pending.getByRole("button", { name: "Revoke" }).click();
  await expect(pending).toHaveCount(0);
});

test("Add probe waits for the company's first site", async ({ loggedIn: page }) => {
  const res = await page.request.post("/api/companies", { data: { id: "no-sites-yet", name: "No sites yet" } });
  expect(res.ok()).toBe(true);
  await page.goto("/companies/no-sites-yet");
  await expect(page.getByRole("button", { name: "Add probe" })).toBeDisabled();
  await expect(page.locator(".add-probe-hint")).toBeVisible();

  await page.locator("html[data-hydrated]").waitFor({ state: "attached" });
  await page.locator('input[name="new_site_name"]').fill("Office");
  await page.getByRole("button", { name: "Add site" }).click();
  await expect(page.getByRole("button", { name: "Add probe" })).toBeEnabled();
  await expect(page.locator(".add-probe-hint")).toHaveCount(0);

  // Leave the dashboard as the other tests expect it.
  await page.request.post("/api/companies/no-sites-yet/archive", { data: { archived: true } });
});

test("a Viewer sees the probes but can't add any", async ({ viewer: page }) => {
  await page.goto(`/companies/${COMPANY}`);
  await expect(page.locator(".probes-table")).toContainText(PROBE_NAME);
  await expect(page.getByRole("button", { name: "Add probe" })).toHaveCount(0);
  // Delete and Purge are data management (D-116): Owner and Admin only.
  await expect(page.getByRole("button", { name: "Delete", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Purge", exact: true })).toHaveCount(0);
});
