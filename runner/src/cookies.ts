import { join, resolve } from "node:path";
import { mkdir, writeFile } from "node:fs/promises";
import { appendWarning } from "./contract.ts";

// --- HTTP 431 cookie-bloat mitigation -------------------------------------------------
// chatgpt.com accumulates per-conversation `conv_key_*` cookies in the shared browser
// profile. Across many webai runs the Cookie request header grows without bound until it
// exceeds the server's header-size limit -> HTTP 431 "Request Header Fields Too Large"
// (observed live 2026-06-22 at ~14.4KB with 52 conv_key_* cookies). This module decides
// which cookies to drop to bring the header back under a safe threshold, NEVER touching
// authentication/session/Cloudflare cookies. The actual CDP delete + a mandatory pre-trim
// backup live in trimChatgptCookies() below.

export interface CookieLike {
  name: string;
  value: string;
  domain?: string;
  path?: string;
}

// Hard allowlist: these are never deletion candidates regardless of any other logic.
// Auth/session (next-auth), Cloudflare (cf_clearance/__cf_bm/__cflb/_cfuvid), and the
// __Host-/__Secure- prefixed cookies that carry login state.
const PROTECTED_EXACT = new Set<string>([
  "cf_clearance",
  "__cf_bm",
  "__cflb",
  "_cfuvid",
  "_puid",
  "_account_is_fedramp",
]);

function isProtected(name: string): boolean {
  if (PROTECTED_EXACT.has(name)) return true;
  if (name.startsWith("__Secure-")) return true; // includes __Secure-next-auth.session-token.*
  if (name.startsWith("__Host-")) return true;
  if (name.startsWith("oai")) return true; // oai-sc / oai-client-auth-info / __Secure-oai-* session bits
  return false;
}

// Cruft denylist: only these prefixes are eligible for deletion. Conservative on purpose —
// we delete the known runaway accumulator, not "everything not on the allowlist".
const CRUFT_PREFIXES = ["conv_key_"] as const;

function isCruft(name: string): boolean {
  if (isProtected(name)) return false;
  return CRUFT_PREFIXES.some((prefix) => name.startsWith(prefix));
}

export const DEFAULT_COOKIE_TRIM_THRESHOLD_BYTES = 8000;

// Byte size of the Cookie request header that these cookies would produce
// ("name=value" pairs joined by "; ").
export function cookieHeaderBytes(cookies: CookieLike[]): number {
  if (cookies.length === 0) return 0;
  return Buffer.byteLength(cookies.map((c) => `${c.name}=${c.value}`).join("; "), "utf8");
}

export interface TrimPlan {
  shouldTrim: boolean;
  beforeBytes: number;
  projectedBytes: number;
  deleteNames: string[];
  protectedCount: number;
  reason: "under-threshold" | "no-cruft" | "trim";
}

// Pure decision: given the current cookies + threshold, decide what to delete.
// - Only acts when the header exceeds the threshold (cheap-path: leave a small jar alone).
// - Deletes ONLY cruft (conv_key_*); never protected auth/session/CF cookies.
export function planCookieTrim(cookies: CookieLike[], thresholdBytes: number): TrimPlan {
  const beforeBytes = cookieHeaderBytes(cookies);
  const protectedCount = cookies.filter((c) => isProtected(c.name)).length;
  if (beforeBytes <= thresholdBytes) {
    return { shouldTrim: false, beforeBytes, projectedBytes: beforeBytes, deleteNames: [], protectedCount, reason: "under-threshold" };
  }
  const toDelete = cookies.filter((c) => isCruft(c.name));
  if (toDelete.length === 0) {
    // Over threshold but nothing safe to delete — do NOT touch protected cookies.
    return { shouldTrim: false, beforeBytes, projectedBytes: beforeBytes, deleteNames: [], protectedCount, reason: "no-cruft" };
  }
  const kept = cookies.filter((c) => !isCruft(c.name));
  return {
    shouldTrim: true,
    beforeBytes,
    projectedBytes: cookieHeaderBytes(kept),
    deleteNames: toDelete.map((c) => c.name),
    protectedCount,
    reason: "trim",
  };
}

// Write a backup of ALL chatgpt.com cookies before any deletion, so a trim is reversible.
// Returns the backup file path. Throws on failure — the caller MUST treat a failed backup
// as a hard stop and NOT delete anything (backup-before-delete discipline).
export async function backupCookies(outDir: string, cookies: CookieLike[]): Promise<string> {
  const dir = join(resolve(outDir), "cookie-backups");
  await mkdir(dir, { recursive: true, mode: 0o700 });
  // Stable, run-scoped name; if multiple trims happen in one run, the attempt suffix
  // (passed via outDir already being attempt-agnostic) keeps the latest full snapshot.
  const path = join(dir, "chatgpt-cookies-backup.json");
  const payload = JSON.stringify({ saved_at: new Date().toISOString(), count: cookies.length, cookies }, null, 2);
  await writeFile(path, payload, { encoding: "utf8", mode: 0o600 });
  return path;
}

export interface TrimCdp {
  // Network.getCookies({urls:["https://chatgpt.com/"]}) -> { cookies }
  getCookies(): Promise<CookieLike[]>;
  // Network.deleteCookies({name, domain?, path?, url?})
  deleteCookie(cookie: CookieLike): Promise<void>;
}

export interface TrimResult {
  trimmed: boolean;
  reason: TrimPlan["reason"] | "backup-failed" | "cdp-error" | "verify-mismatch";
  beforeBytes: number;
  afterBytes: number;
  deletedCount: number;
  backupPath?: string;
}

// Orchestrates a single trim pass against a CDP surface. Non-fatal by contract: any failure
// returns a result with trimmed:false and a reason; it never throws into the run path.
// Backup-before-delete is mandatory: if the backup fails, NOTHING is deleted.
export async function trimChatgptCookies(
  cdp: TrimCdp,
  outDir: string,
  thresholdBytes: number = DEFAULT_COOKIE_TRIM_THRESHOLD_BYTES,
): Promise<TrimResult> {
  let cookies: CookieLike[];
  try {
    cookies = await cdp.getCookies();
  } catch (err) {
    await appendWarning(outDir, "cookie-trim", `getCookies failed; skipping trim: ${errText(err)}`);
    return { trimmed: false, reason: "cdp-error", beforeBytes: 0, afterBytes: 0, deletedCount: 0 };
  }

  const plan = planCookieTrim(cookies, thresholdBytes);
  if (!plan.shouldTrim) {
    return { trimmed: false, reason: plan.reason, beforeBytes: plan.beforeBytes, afterBytes: plan.beforeBytes, deletedCount: 0 };
  }

  // MANDATORY backup before any deletion. Failure => abort the trim, delete nothing.
  let backupPath: string;
  try {
    backupPath = await backupCookies(outDir, cookies);
  } catch (err) {
    await appendWarning(outDir, "cookie-trim", `backup failed; refusing to delete any cookies: ${errText(err)}`);
    return { trimmed: false, reason: "backup-failed", beforeBytes: plan.beforeBytes, afterBytes: plan.beforeBytes, deletedCount: 0 };
  }

  const byName = new Map(cookies.map((c) => [c.name, c] as const));
  let deleted = 0;
  for (const name of plan.deleteNames) {
    const cookie = byName.get(name);
    if (!cookie) continue;
    try {
      await cdp.deleteCookie(cookie);
      deleted += 1;
    } catch {
      // best-effort per cookie; honest verify below reflects what actually went away
    }
  }

  // Honest verify by re-fetch (don't trust delete responses).
  let after: CookieLike[];
  try {
    after = await cdp.getCookies();
  } catch (err) {
    await appendWarning(outDir, "cookie-trim", `post-trim getCookies failed; deleted=${deleted}: ${errText(err)}`);
    return { trimmed: deleted > 0, reason: "verify-mismatch", beforeBytes: plan.beforeBytes, afterBytes: plan.beforeBytes, deletedCount: deleted, backupPath };
  }
  const afterBytes = cookieHeaderBytes(after);
  const protectedAfter = after.filter((c) => isProtected(c.name)).length;
  // Sanity: protected cookies must survive the trim.
  if (protectedAfter < plan.protectedCount) {
    await appendWarning(
      outDir,
      "cookie-trim",
      `protected cookie count dropped (${plan.protectedCount} -> ${protectedAfter}) after trim; backup at ${backupPath}`,
    );
  }
  return { trimmed: deleted > 0, reason: "trim", beforeBytes: plan.beforeBytes, afterBytes, deletedCount: deleted, backupPath };
}

function errText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}
