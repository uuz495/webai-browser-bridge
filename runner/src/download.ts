import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, readdir, readFile, rm, stat, lstat, writeFile } from "node:fs/promises";
import { basename, dirname, join, resolve } from "node:path";
import { appendWarning, writeDownloadsDebug, writeJsonAtomic } from "./contract.ts";
import { classifyDownload, type DownloadManifestEntry, type DownloadVerification } from "./gate.ts";
import { RunnerError } from "./types.ts";
import {
  ASSISTANT_MESSAGE_SELECTOR,
  BEHAVIOR_FILE_BUTTON_SELECTOR as BEHAVIOR_FILE_BUTTON_SELECTOR_REGISTRY,
  PER_FILE_DOWNLOAD_SELECTORS as PER_FILE_DOWNLOAD_SELECTORS_REGISTRY,
} from "./selectors.ts";

const INTERPRETER_DOWNLOAD_MARKER = "/interpreter/download";
const INTERPRETER_DOWNLOAD_PATH_RE = /^\/backend-api\/conversation\/[^/]+\/interpreter\/download$/;
const ESTUARY_CONTENT_PATH = "/backend-api/estuary/content";
const CHATGPT_HOST = "chatgpt.com";
const OAI_FILE_DOWNLOAD_HOST = "files.oaiusercontent.com";
const SANDBOX_MNT_DATA_PREFIX = "/mnt/data/";
const MAX_REDIRECTS = 6;
const MAX_SANDBOX_PATH_DECODE_PASSES = 4;

// First-party request headers the runner is allowed to replay onto its own
// out-of-band GETs to chatgpt.com. Playwright's APIRequestContext DOES share the
// browser context's cookies/session, so that is NOT the gap. The gap is that it
// does NOT replay the page's transient first-party request headers (e.g.
// chatgpt-project-id, x-csrf-token), so backend routing/authorization can 404
// without these implicit session/anti-CSRF headers that the real in-page fetch
// carries. We replay ONLY this allowlist (never blanket headers) and NEVER send
// any of them to files.oaiusercontent.com (third-party signed-URL host).
const FIRST_PARTY_REPLAY_HEADER_ALLOWLIST = new Set<string>([
  "authorization",
  "chatgpt-project-id",
  "openai-organization",
  "oai-language",
  "oai-device-id",
  "x-csrf-token",
  "x-requested-with",
]);

// Selector strings live in selectors.ts (single drift point). Re-exported here so
// existing importers/tests keep their original import path and this name.
export const BEHAVIOR_FILE_BUTTON_SELECTOR = BEHAVIOR_FILE_BUTTON_SELECTOR_REGISTRY;

const PER_FILE_DOWNLOAD_SELECTORS = PER_FILE_DOWNLOAD_SELECTORS_REGISTRY;

const DOWNLOAD_EARLY_FINAL_GRACE_MS = 8_000;
const DOWNLOAD_SETTLED_CLICK_MS = 4_000;
const DOWNLOAD_POLL_INTERVAL_MS = 500;
const DOWNLOAD_ABSORB_MS = 2_000;

export interface DownloadFetchDebugRecord {
  url: string;
  name: string;
  status: number | null;
  content_type: string | null;
  body_bytes: number | null;
  followed_pointer: boolean;
  had_token: boolean;
  saved: boolean;
  sha256?: string;
  saved_path?: string;
  error?: string;
  error_summary?: { status: number | null; code: string | null; message_prefix: string | null };
  pointer_url?: string;
  pointer_status?: number | null;
  [key: string]: unknown;
}

export interface DownloadVerificationDebugRecord {
  name: string;
  manifest_path: string;
  expected_sha256: string;
  actual_sha256: string | null;
  verified: boolean;
  saved: boolean;
  reason: string | null;
  verify_status?: DownloadVerification | "gate-error";
  saved_path?: string;
  source?: string;
  error?: string;
  [key: string]: unknown;
}

export interface DownloadMissRecord {
  name: string;
  expected_sha256?: string;
  actual_sha256?: string | null;
  reason: string;
  error?: string;
  [key: string]: unknown;
}

export interface CaptureInterpreterDownloadsResult {
  count: number;
  debug: DownloadFetchDebugRecord[];
}

export interface CaptureManifestVerifiedDownloadsResult {
  count: number;
  debug: DownloadVerificationDebugRecord[];
  misses: DownloadMissRecord[];
}

export interface FetchInterpreterDownloadBodyResult {
  body?: Buffer;
  debug: DownloadFetchDebugRecord;
}

export type FetchInterpreterDownloadBody = (
  page: any,
  url: string,
  auth: Record<string, string>,
  token: string | undefined,
  label: string,
  replayHeaders?: Record<string, string>,
) => Promise<FetchInterpreterDownloadBodyResult>;

export type ClassifyDownload = (
  expected: string,
  actual: string | null,
) => Promise<DownloadVerification>;

export interface CaptureManifestVerifiedDownloadsOptions {
  existingFiles?: string[];
  gateBin?: string;
  fetchBody?: FetchInterpreterDownloadBody;
  classify?: ClassifyDownload;
  replayHeaders?: Record<string, string>;
}

export interface SaveDownloadsOptions extends CaptureManifestVerifiedDownloadsOptions {
  captureSession?: DownloadCaptureSession;
  allowBrowserScope?: boolean;
  downloadsDir?: string;
  manifestEntries?: DownloadManifestEntry[];
  requireManifestVerification?: boolean;
  manifestGateError?: string;
  skipManifestVerification?: boolean;
}

interface SplitUrlResult {
  scheme: string;
  authority: string;
  host: string;
  path: string;
  query: string;
}

interface DownloadBehaviorHandle {
  rawDir: string;
  reset(): Promise<void>;
}

export function urlPathHasTraversal(path: string): boolean {
  const decoded = percentDecode(path || "", false).replace(/\\/g, "/");
  return decoded.includes("\0") || decoded.split("/").some((part) => part === "..");
}

export function isChatgptInterpreterDownloadUrl(url: string): boolean {
  return chatgptInterpreterDownloadRejectReason(url) === undefined;
}

export function isChatgptEstuaryContentUrl(url: string): boolean {
  const parsed = splitUrl(url);
  return Boolean(
    parsed &&
      parsed.scheme === "https" &&
      parsed.host === CHATGPT_HOST &&
      parsed.path === ESTUARY_CONTENT_PATH &&
      !urlPathHasTraversal(parsed.path),
  );
}

export function isFilesOaiusercontentDownloadUrl(url: string): boolean {
  const parsed = splitUrl(url);
  return Boolean(
    parsed &&
      parsed.scheme === "https" &&
      parsed.host === OAI_FILE_DOWNLOAD_HOST &&
      parsed.path !== "/" &&
      !urlPathHasTraversal(parsed.path),
  );
}

export function isFirstPartyChatgptHost(url: string): boolean {
  const parsed = splitUrl(url);
  return Boolean(parsed && parsed.scheme === "https" && parsed.host === CHATGPT_HOST);
}

export function safeDownloadBasename(name: string | undefined | null): string | undefined {
  let raw = String(name ?? "")
    .trim()
    .replace(/^[`'"<>()\[\]]+|[`'"<>()\[\]]+$/g, "");
  if (!raw || raw.includes("\0")) return undefined;
  raw = percentDecode(raw, false).replace(/\\/g, "/");
  const base = raw.split("/").filter(Boolean).pop() ?? "";
  if (!base || base === "." || base === ".." || base.includes("/") || base.includes("\0")) return undefined;
  return Array.from(base).slice(0, 240).join("");
}

export function uniqueDownloadPath(downloadsDir: string, name: string | undefined | null): string {
  const safe = safeDownloadBasename(name) ?? "download";
  const first = join(downloadsDir, safe);
  if (!existsSync(first)) return first;

  const dot = safe.indexOf(".");
  const stem = dot >= 0 ? safe.slice(0, dot) : safe;
  const ext = dot >= 0 ? safe.slice(dot + 1) : "";
  for (let i = 2; ; i += 1) {
    const candidateName = dot >= 0 ? `${stem}-${i}.${ext}` : `${safe}-${i}`;
    const candidate = join(downloadsDir, candidateName);
    if (!existsSync(candidate)) return candidate;
  }
}

export async function chatgptAccessToken(page: any): Promise<string | undefined> {
  try {
    const response = await page.request.get("https://chatgpt.com/api/auth/session");
    if (!responseOk(response)) return undefined;
    const raw = await responseBodyBuffer(response);
    const parsed = JSON.parse(raw.toString("utf8")) as Record<string, unknown>;
    return typeof parsed.accessToken === "string" && parsed.accessToken.trim() ? parsed.accessToken : undefined;
  } catch {
    return undefined;
  }
}

export async function authedFirstPartyGet(
  page: any,
  url: string,
  auth: Record<string, string>,
  replayHeaders?: Record<string, string>,
): Promise<any> {
  let current = url;
  let response: any;
  for (let hop = 0; hop < MAX_REDIRECTS; hop += 1) {
    assertAllowedDownloadFetchUrl(current, hop === 0 ? "initial" : "redirect");
    // On the first-party chatgpt host send Bearer auth PLUS the allowlisted
    // session/anti-CSRF headers captured from the real in-page request. The
    // APIRequestContext shares the browser context cookies/session, but does NOT
    // replay the page's transient first-party headers (chatgpt-project-id,
    // x-csrf-token, etc.) that backend routing/authorization depends on — these
    // supply them. NEVER leak any of them to a redirected third-party signed-URL
    // host (files.oaiusercontent.com).
    const headers = isFirstPartyChatgptHost(current)
      ? mergeFirstPartyHeaders(auth, replayHeaders)
      : {};
    response = await page.request.get(current, { headers, maxRedirects: 0 });
    const status = responseStatus(response);
    if (status < 300 || status >= 400) return response;
    const location = responseHeader(response, "location");
    if (!location) return response;
    current = resolveUrl(location, current);
  }
  return response;
}

export async function fetchInterpreterDownloadBody(
  page: any,
  url: string,
  auth: Record<string, string>,
  token: string | undefined,
  label: string,
  replayHeaders?: Record<string, string>,
): Promise<FetchInterpreterDownloadBodyResult> {
  // F1: canonicalize the sandbox_path query param (repeatedly percent-decode to a
  // stable value, revalidate, rebuild the query) BEFORE the GET. Mixed/double
  // encodings of %2F have been observed; a canonical single-encoding keeps the
  // backend routing consistent. If canonicalization fails the original (already
  // validated by chatgptInterpreterDownloadRejectReason) URL is used unchanged.
  const fetchUrl = canonicalizeInterpreterDownloadUrl(url) ?? url;
  const name = interpreterDownloadManifestName(fetchUrl) ?? safeDownloadBasename(label) ?? "download";
  const debug: DownloadFetchDebugRecord = {
    url: redactSignedUrl(fetchUrl),
    name,
    status: null,
    content_type: null,
    body_bytes: null,
    followed_pointer: false,
    had_token: Boolean(token),
    saved: false,
  };

  const rejectReason = chatgptInterpreterDownloadRejectReason(fetchUrl);
  if (rejectReason) {
    debug.error = `interpreter/download URL rejected: ${rejectReason}`;
    return { debug };
  }

  try {
    let response = await authedFirstPartyGet(page, fetchUrl, auth, replayHeaders);
    debug.status = responseStatus(response);
    debug.content_type = responseHeader(response, "content-type");
    let body = await responseBodyBuffer(response);
    debug.body_bytes = body.length;

    // F2: parse the metadata JSON on EVERY status code (not only 2xx). The backend
    // returns a download_url/url pointer alongside non-2xx metadata in some flows;
    // following it (still host-guarded) recovers the bytes.
    let pointer = parseDownloadPointer(body, debug.content_type);

    // F4: a 401/403/404 with no pointer from the APIRequestContext means the
    // session-scoped headers were not enough. Retry ONCE via an in-page fetch from
    // the chatgpt origin with credentials:'include' (real browser cookies/session)
    // and the same allowlisted headers. Host-guarded: only the first-party URL.
    if (!pointer && isRetryableAuthStatus(debug.status) && isFirstPartyChatgptHost(fetchUrl)) {
      const fallback = await pageEvaluateFirstPartyGet(page, fetchUrl, mergeFirstPartyHeaders(auth, replayHeaders));
      if (fallback) {
        debug.fallback_used = "credentials-include";
        debug.fallback_status = fallback.status;
        if (fallback.status >= 200 && fallback.status < 300) {
          debug.status = fallback.status;
          debug.content_type = fallback.contentType;
          body = fallback.body;
          debug.body_bytes = body.length;
        }
        const fallbackPointer = parseDownloadPointer(fallback.body, fallback.contentType);
        if (fallbackPointer) pointer = fallbackPointer;
      }
    }

    if (pointer) {
      debug.followed_pointer = true;
      debug.pointer_url = redactSignedUrl(pointer);
      if (!isChatgptEstuaryContentUrl(pointer) && !isFilesOaiusercontentDownloadUrl(pointer)) {
        debug.error = "download_url pointer rejected by first-party/download host guard";
        return { debug };
      }
      const pointerResponse = isFirstPartyChatgptHost(pointer)
        ? await authedFirstPartyGet(page, pointer, auth, replayHeaders)
        : await unauthenticatedDownloadGet(page, pointer);
      debug.pointer_status = responseStatus(pointerResponse);
      debug.status = debug.pointer_status;
      debug.content_type = responseHeader(pointerResponse, "content-type");
      body = await responseBodyBuffer(pointerResponse);
      debug.body_bytes = body.length;
      if (debug.pointer_status < 200 || debug.pointer_status >= 300) {
        debug.error = `download_url pointer returned HTTP ${debug.pointer_status}`;
        debug.error_summary = redactedErrorSummary(debug.pointer_status, body, debug.content_type);
        return { debug };
      }
      return { body, debug };
    }

    // No pointer. Non-2xx with no recoverable pointer: record a REDACTED error
    // summary ({status, code, message_prefix}) instead of a bare "HTTP <n>" or the
    // raw signed-URL body.
    if (debug.status < 200 || debug.status >= 300) {
      debug.error = `interpreter/download returned HTTP ${debug.status}`;
      debug.error_summary = redactedErrorSummary(debug.status, body, debug.content_type);
      return { debug };
    }

    return { body, debug };
  } catch (err) {
    debug.error = errorMessage(err);
    return { debug };
  }
}

export async function captureInterpreterDownloads(
  page: any,
  urls: string[],
  downloadsDir: string,
  saved: string[],
  fetchBody: FetchInterpreterDownloadBody = fetchInterpreterDownloadBody,
  replayHeaders?: Record<string, string>,
): Promise<CaptureInterpreterDownloadsResult> {
  await mkdir(downloadsDir, { recursive: true });
  const debug: DownloadFetchDebugRecord[] = [];
  const seen = new Set<string>();
  const token = await chatgptAccessToken(page);
  const auth: Record<string, string> = token ? { Authorization: `Bearer ${token}` } : {};
  let count = 0;

  for (const url of urls) {
    if (seen.has(url)) continue;
    seen.add(url);
    const result = await fetchBody(page, url, auth, token, `download-${count + 1}`, replayHeaders);
    const record = result.debug;
    if (result.body !== undefined) {
      const actual = sha256Hex(result.body);
      record.sha256 = actual;
      const target = uniqueDownloadPath(downloadsDir, record.name || `download-${count + 1}`);
      await mkdir(dirname(target), { recursive: true });
      await writeFile(target, result.body);
      saved.push(target);
      record.saved = true;
      record.saved_path = target;
      count += 1;
    }
    debug.push(record);
  }

  return { count, debug };
}

export async function captureManifestVerifiedDownloads(
  page: any,
  urls: string[],
  downloadsDir: string,
  saved: string[],
  manifestEntries: DownloadManifestEntry[],
  options: CaptureManifestVerifiedDownloadsOptions = {},
): Promise<CaptureManifestVerifiedDownloadsResult> {
  await mkdir(downloadsDir, { recursive: true });
  const entriesByName = manifestEntryByName(manifestEntries);
  const entries = [...entriesByName.values()];
  const debug: DownloadVerificationDebugRecord[] = [];
  const misses: DownloadMissRecord[] = [];
  if (entries.length === 0) return { count: 0, debug, misses };

  const urlByName = new Map<string, string>();
  const seenUrls = new Set<string>();
  for (const url of urls) {
    if (seenUrls.has(url)) continue;
    seenUrls.add(url);
    const name = interpreterDownloadManifestName(url);
    if (name && entriesByName.has(name) && !urlByName.has(name)) urlByName.set(name, url);
  }

  const existingByName = await existingFilesByManifestName(options.existingFiles ?? [], entriesByName);
  const fetchBody = options.fetchBody ?? fetchInterpreterDownloadBody;
  const classify = options.classify ?? ((expected, actual) => classifyDownload(expected, actual, { gateBin: options.gateBin }));
  const token = urlByName.size > 0 ? await chatgptAccessToken(page) : undefined;
  const auth: Record<string, string> = token ? { Authorization: `Bearer ${token}` } : {};
  let count = 0;

  for (const entry of entries) {
    const record: DownloadVerificationDebugRecord = {
      name: entry.name,
      manifest_path: entry.path || entry.name,
      expected_sha256: entry.sha256,
      actual_sha256: null,
      verified: false,
      saved: false,
      reason: null,
    };

    let body: Buffer | undefined;
    const url = urlByName.get(entry.name);
    if (url) {
      const fetched = await fetchBody(page, url, auth, token, `download-${count + 1}`, options.replayHeaders);
      Object.assign(record, fetched.debug, {
        name: entry.name,
        manifest_path: entry.path || entry.name,
        expected_sha256: entry.sha256,
        actual_sha256: null,
        verified: false,
        saved: false,
      });
      body = fetched.body;
    } else {
      record.reason = "missing-url";
    }

    if (body !== undefined) {
      const kept = await verifyAndMaybeSaveBody(body, entry, record, downloadsDir, saved, classify);
      if (kept) {
        count += 1;
        debug.push(record);
        continue;
      }
      misses.push(missFromRecord(record, "sha256-mismatch"));
      debug.push(record);
      continue;
    }

    const existingPath = existingByName.get(entry.name);
    if (existingPath) {
      try {
        const existingBody = await readFile(existingPath);
        record.source = "early-captured-file";
        const kept = await verifyAndMaybeSaveBody(existingBody, entry, record, downloadsDir, saved, classify);
        if (kept) {
          count += 1;
          debug.push(record);
          continue;
        }
      } catch (err) {
        record.reason = record.reason ?? "existing-file-unreadable";
        record.error = `existing file unreadable: ${errorMessage(err)}`;
      }
    }

    if (!record.reason) record.reason = record.error ?? "missing";
    debug.push(record);
    misses.push(missFromRecord(record, record.reason));
  }

  return { count, debug, misses };
}

export async function mergeSavedDownloads(saved: string[], outDir: string, downloadsDir?: string): Promise<string[]> {
  const targetDir = await prepareDownloadsDestination(outDir, downloadsDir);
  const merged: string[] = [];
  for (const src of saved) {
    try {
      const fileStat = await stat(src);
      if (!fileStat.isFile()) continue;
      const target = uniqueDownloadPath(targetDir, basename(src));
      await writeFile(target, await readFile(src));
      merged.push(target);
    } catch {
      // Keep merging other files; diagnostics are written by the caller.
    }
  }
  return await dedupSavedByContent(merged);
}

export async function dedupSavedByContent(saved: string[]): Promise<string[]> {
  if (saved.length <= 1) return saved;
  const keptByHash = new Map<string, string>();
  const deduped: string[] = [];

  for (const path of saved) {
    let data: Buffer;
    try {
      data = await readFile(path);
    } catch {
      deduped.push(path);
      continue;
    }
    const key = `${data.length}:${sha256Hex(data)}`;
    const prior = keptByHash.get(key);
    if (prior) {
      try {
        const priorData = await readFile(prior);
        if (Buffer.compare(priorData, data) === 0) {
          await rm(path, { force: true });
          continue;
        }
      } catch {
        // Cannot byte-confirm; keep the file rather than risk data loss.
      }
    }
    keptByHash.set(key, path);
    deduped.push(path);
  }

  saved.splice(0, saved.length, ...deduped);
  return saved;
}

export async function saveDownloads(page: any, outDir: string, options: SaveDownloadsOptions = {}): Promise<string[]> {
  const absoluteOutDir = resolve(outDir);
  const downloadsDir = await prepareDownloadsDestination(absoluteOutDir, options.downloadsDir);
  const rawDir = join(absoluteOutDir, "attempt-downloads", "browser-downloads");
  await mkdir(rawDir, { recursive: true });
  const preExistingRaw = await dirNames(rawDir);
  const manifestEntries = [...manifestEntryByName(options.manifestEntries ?? []).values()];
  const verificationRequired = !options.skipManifestVerification && Boolean(options.requireManifestVerification || manifestEntries.length > 0);
  const nonFatalManifestWarningRequired =
    !options.skipManifestVerification && manifestEntries.length === 0 && Boolean(options.requireManifestVerification || options.manifestGateError);
  const saved: string[] = [];
  const rawSaved: string[] = [];
  let collectedInterpreterUrls: string[] = [];
  const debug: DownloadVerificationDebugRecord[] = [];
  const misses: DownloadMissRecord[] = [];
  const warnings: DownloadMissRecord[] = [];
  const diagnostics: Record<string, unknown> = {
    downloads_dir: downloadsDir,
    raw_downloads_dir: rawDir,
    manifest_entries: manifestEntries,
    manifest_gate_error: options.manifestGateError,
    verification_required: verificationRequired,
    interpreter_urls_seen: 0,
    interpreter_url_observations: [],
    interpreter_downloads: [],
    verification: debug,
    misses,
    warnings,
    saved,
  };

  let behavior: DownloadBehaviorHandle | undefined;
  const captureSession = options.captureSession;
  try {
    behavior = await setDownloadBehavior(page, rawDir, Boolean(options.allowBrowserScope), absoluteOutDir);
    if (captureSession) {
      await captureSession.captureFor(DOWNLOAD_EARLY_FINAL_GRACE_MS);
      rawSaved.push(...captureSession.saved);
    } else if (page) {
      const localSession = new DownloadCaptureSession(page, absoluteOutDir, rawDir);
      try {
        await localSession.start();
        await localSession.captureFor(DOWNLOAD_SETTLED_CLICK_MS);
        rawSaved.push(...localSession.saved);
        diagnostics.interpreter_url_observations = localSession.interpreterObservations;
        diagnostics.interpreter_response_observations = localSession.interpreterResponses;
        diagnostics.interpreter_downloads = localSession.interpreterDebug;
        diagnostics.click_attempts = localSession.clickDebug;
        diagnostics.interpreter_urls_seen = localSession.interpreterUrls.length;
        collectedInterpreterUrls = [...localSession.interpreterUrls];
      } finally {
        await localSession.close();
      }
    }

    const rawAbsorbed = await absorbNewFiles(rawDir, preExistingRaw, DOWNLOAD_ABSORB_MS);
    rawSaved.push(...rawAbsorbed);

    if (captureSession) {
      diagnostics.interpreter_url_observations = captureSession.interpreterObservations;
      diagnostics.interpreter_response_observations = captureSession.interpreterResponses;
      diagnostics.interpreter_downloads = captureSession.interpreterDebug;
      diagnostics.click_attempts = captureSession.clickDebug;
      diagnostics.interpreter_urls_seen = captureSession.interpreterUrls.length;
      collectedInterpreterUrls = [...captureSession.interpreterUrls];
    }

    const interpreterUrls = collectedInterpreterUrls;
    const replayHeaders = captureSession?.replayHeaders;
    if (verificationRequired && manifestEntries.length > 0) {
      const verified = await captureManifestVerifiedDownloads(page, interpreterUrls, downloadsDir, saved, manifestEntries, {
        ...options,
        existingFiles: rawSaved,
        replayHeaders,
      });
      debug.push(...verified.debug);
      misses.push(...completeDownloadManifestMisses(manifestEntries, verified.debug, verified.misses));
    } else {
      if (nonFatalManifestWarningRequired) {
        const warning = {
          name: "",
          expected_sha256: undefined,
          actual_sha256: null,
          reason: options.manifestGateError ? "manifest-gate-error" : "manifest-missing",
          error: options.manifestGateError,
        };
        warnings.push(warning);
        await appendWarning(
          absoluteOutDir,
          "download-manifest-warning",
          options.manifestGateError
            ? `Download manifest verification requested but no manifest entries were parsed: ${options.manifestGateError}`
            : "Download manifest verification requested but no manifest entries were parsed; treating as no downloads expected",
        );
      }
      saved.push(...(await mergeSavedDownloads(rawSaved, absoluteOutDir, downloadsDir)));
    }

    await dedupSavedByContent(saved);
    diagnostics.saved = saved;
    const summary = downloadsVerifiedSummary(manifestEntries.length, saved.length, misses, warnings);
    await writeDownloadsDebug(absoluteOutDir, diagnostics);
    await writeJsonAtomic(join(absoluteOutDir, "downloads-verified-summary.json"), summary);
    if (manifestEntries.length > 0 && misses.length > 0) {
      const missSummary = misses.map((miss) => `${miss.name || "<manifest>"}:${miss.reason}`).join(", ");
      await appendWarning(absoluteOutDir, "downloads-incomplete", missSummary);
      throw new RunnerError("downloads-incomplete", `Download manifest verification incomplete: ${missSummary}`);
    }
    return saved;
  } finally {
    try {
      await behavior?.reset();
    } finally {
      await captureSession?.close();
    }
  }
}

export class DownloadCaptureSession {
  readonly page: any;
  readonly outDir: string;
  readonly downloadsDir: string;
  readonly beforeAssistantCount: number;
  readonly saved: string[] = [];
  readonly interpreterUrls: string[] = [];
  readonly interpreterDebug: DownloadFetchDebugRecord[] = [];
  readonly interpreterObservations: Record<string, unknown>[] = [];
  readonly interpreterResponses: Record<string, unknown>[] = [];
  readonly clickDebug: Record<string, unknown>[] = [];
  readonly clickedKeys = new Set<string>();
  // F3: allowlisted first-party session/anti-CSRF headers observed on a real
  // /interpreter/download request, replayed onto our out-of-band first-party GETs.
  private capturedReplayHeaders: Record<string, string> = {};
  private readonly fetchedUrls = new Set<string>();
  clicksTotal = 0;
  perFileClicks = 0;
  private started = false;
  private closed = false;
  private readonly onRequestBound = (request: any): void => this.onRequest(request);
  private readonly onResponseBound = (response: any): void => this.onResponse(response);

  get replayHeaders(): Record<string, string> {
    return { ...this.capturedReplayHeaders };
  }

  constructor(page: any, outDir: string, downloadsDir: string, options: { beforeAssistantCount?: number } = {}) {
    this.page = page;
    this.outDir = resolve(outDir);
    this.downloadsDir = resolve(downloadsDir);
    this.beforeAssistantCount = Math.max(0, Math.trunc(options.beforeAssistantCount ?? 0));
  }

  async start(): Promise<void> {
    if (this.started || this.closed) return;
    await mkdir(this.downloadsDir, { recursive: true });
    try {
      this.page?.on?.("request", this.onRequestBound);
      // F5: also OBSERVE /interpreter/download RESPONSES for diagnostics. FIX D4
      // (honesty): this listener records only the response url + status + accepted
      // flag — it does NOT read or parse the response body, so it does NOT capture
      // the JSON pointer. (We deliberately do not consume the live response body
      // here: reading it is async, can throw, and risks interfering with the page's
      // own one-shot body consumption. The pointer is recovered by our guarded
      // out-of-band re-fetch in fetchInterpreterDownloadBody instead.)
      this.page?.on?.("response", this.onResponseBound);
      this.started = true;
    } catch {
      this.started = false;
    }
  }

  async poll(): Promise<number> {
    if (this.closed) return 0;
    if (!this.started) await this.start();
    const before = this.saved.length;
    const clicks = await this.clickEach(PER_FILE_DOWNLOAD_SELECTORS, 12);
    this.perFileClicks += clicks;
    this.clicksTotal += clicks;
    if (clicks > 0) await sleep(200);
    // FIX C: provoke-fallback. button.behavior-btn is intentionally NOT in the
    // normal CDP-download-expecting auto-click set (clicking it opens a preview, not
    // a download). But in real runs clicking it is what PROVOKES the frontend's
    // /interpreter/download request that the network observer captures — when the
    // click timed out, ZERO interpreter URLs were seen; when it succeeded, they
    // appeared. So if no interpreter URL has been observed yet, best-effort click the
    // newest assistant message's behavior-btn controls SOLELY to provoke that network
    // request. We swallow all click errors/timeouts and do NOT wait for or expect a
    // CDP download from this click; the existing observation + fetch path does the
    // rest. This is a network-request provoke, not a download trigger.
    if (this.interpreterUrls.length === 0) {
      await this.provokeInterpreterRequest();
    }
    const urls = this.interpreterUrls.filter((url, index, all) => all.indexOf(url) === index);
    const pending = urls.filter((url) => !this.fetchedUrls.has(url));
    if (pending.length > 0) {
      for (const url of pending) this.fetchedUrls.add(url);
      const captured = await captureInterpreterDownloads(
        this.page,
        pending,
        this.downloadsDir,
        this.saved,
        fetchInterpreterDownloadBody,
        this.replayHeaders,
      );
      this.interpreterDebug.push(...captured.debug);
      await dedupSavedByContent(this.saved);
    }
    return this.saved.length - before;
  }

  async captureFor(milliseconds: number, pollIntervalMs = DOWNLOAD_POLL_INTERVAL_MS): Promise<void> {
    const deadline = Date.now() + Math.max(0, milliseconds);
    while (!this.closed && Date.now() < deadline) {
      await this.poll();
      await sleep(pollIntervalMs);
    }
  }

  diagnosticSnapshot(reason?: string): Record<string, unknown> {
    return {
      reason,
      downloads_dir: this.downloadsDir,
      saved: [...this.saved],
      clicks_total: this.clicksTotal,
      per_file_clicks: this.perFileClicks,
      interpreter_urls_seen: this.interpreterUrls.length,
      interpreter_url_observations: [...this.interpreterObservations],
      interpreter_response_observations: [...this.interpreterResponses],
      interpreter_downloads: [...this.interpreterDebug],
      click_attempts: [...this.clickDebug],
      closed: this.closed,
    };
  }

  async writeDiagnosticSnapshot(reason?: string): Promise<void> {
    try {
      await writeJsonAtomic(join(this.outDir, "download-capture-live.json"), {
        ...this.diagnosticSnapshot(reason),
        at: new Date().toISOString(),
      });
    } catch {
      // Diagnostic durability must not mask the primary run.
    }
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    try {
      this.page?.removeListener?.("request", this.onRequestBound);
      this.page?.remove_listener?.("request", this.onRequestBound);
      this.page?.off?.("request", this.onRequestBound);
      this.page?.removeListener?.("response", this.onResponseBound);
      this.page?.remove_listener?.("response", this.onResponseBound);
      this.page?.off?.("response", this.onResponseBound);
    } catch {
      // Best effort listener cleanup.
    }
  }

  private onRequest(request: any): void {
    try {
      const url = String(request?.url?.() ?? request?.url ?? "");
      const observation = interpreterDownloadObservation(url);
      if (!observation) return;
      if (this.interpreterObservations.length < 200) this.interpreterObservations.push(observation);
      if (observation.accepted === true) {
        this.interpreterUrls.push(url);
        // F3 (D1): capture the allowlisted first-party session/anti-CSRF headers
        // from the real in-page /interpreter/download request so our out-of-band
        // GETs carry the same context. The APIRequestContext DOES share the
        // browser-context cookies/session; the gap is the page's transient
        // first-party headers (chatgpt-project-id / x-csrf-token), which is why we
        // replay them here.
        this.captureReplayHeaders(request, url);
      }
    } catch {
      // Request listeners must be non-throwing.
    }
  }

  private captureReplayHeaders(request: any, url: string): void {
    try {
      if (!isFirstPartyChatgptHost(url)) return;
      const headers = request?.headers?.();
      if (!headers || typeof headers !== "object") return;
      const allowed = pickAllowlistedFirstPartyHeaders(headers as Record<string, unknown>);
      // FIX D2: keep the LATEST observed value for each header (overwrite older
      // ones) so a rotating x-csrf-token / chatgpt-project-id uses the freshest
      // value from the most-recent real /interpreter/download request, not a stale
      // first-seen one. Authorization is owned by the token-derived auth dict, so
      // never overwrite/store it here.
      for (const [key, value] of Object.entries(allowed)) {
        if (key === "authorization") continue;
        this.capturedReplayHeaders[key] = value;
      }
    } catch {
      // Header capture is best-effort and must never throw.
    }
  }

  // F5 (FIX D4, honest): record url + status + accepted for an observed in-page
  // /interpreter/download RESPONSE, for diagnostics only. It does NOT read the body
  // and does NOT parse a JSON pointer — pointer recovery is done by the guarded
  // out-of-band re-fetch, not here. Companion to onRequest's URL capture.
  private onResponse(response: any): void {
    try {
      const url = String(response?.url?.() ?? response?.url ?? "");
      if (!url.includes(INTERPRETER_DOWNLOAD_MARKER)) return;
      const reason = chatgptInterpreterDownloadRejectReason(url);
      const status = responseStatus(response);
      const record: Record<string, unknown> = {
        url: redactSignedUrl(url),
        status,
        accepted: reason === undefined,
      };
      if (reason) record.reject_reason = reason;
      if (this.interpreterResponses.length < 200) this.interpreterResponses.push(record);
    } catch {
      // Response listeners must be non-throwing.
    }
  }

  private async clickEach(selectors: readonly string[], limit: number): Promise<number> {
    let clicks = 0;
    // Scope download clicks to the newest assistant message. The file ChatGPT was
    // asked to generate appears as a download control INSIDE its answer bubble.
    // Clicking every download control on the whole page also hits the user's
    // uploaded-file chips and any files the code interpreter echoes back — observed
    // live: a large upload caused unrelated 1–14MB files to be downloaded. Limiting
    // the search to the assistant turn captures only what the model produced.
    const scope = this.assistantClickScope();
    if (!scope) return 0;
    for (const selector of selectors) {
      if (clicks >= limit) break;
      let locator: any;
      let count = 0;
      try {
        locator = scope.locator?.(selector);
        count = Math.min(Number(await locator?.count?.()) || 0, limit - clicks);
      } catch {
        continue;
      }
      for (let index = 0; index < count && clicks < limit; index += 1) {
        const candidate = locator.nth?.(index) ?? locator;
        const key = await clickCandidateKey(candidate, selector, index);
        if (this.clickedKeys.has(key)) continue;
        this.clickedKeys.add(key);
        const record: Record<string, unknown> = { selector, index, clicked: false };
        try {
          const visible = await candidate.isVisible?.({ timeout: 250 }).catch?.(() => false);
          if (visible === false) {
            record.reason = "not-visible";
            this.clickDebug.push(record);
            continue;
          }
          const enabled = await candidate.isEnabled?.({ timeout: 250 }).catch?.(() => true);
          if (enabled === false) {
            record.reason = "not-enabled";
            this.clickDebug.push(record);
            continue;
          }
          await candidate.click?.({ timeout: 2_000 });
          record.clicked = true;
          clicks += 1;
          await sleep(250);
        } catch (err) {
          record.error = errorMessage(err);
        }
        this.clickDebug.push(record);
      }
    }
    return clicks;
  }

  // FIX C: provoke the frontend's /interpreter/download network request by
  // best-effort clicking visible button.behavior-btn controls in the NEWEST
  // assistant message. This is a SEPARATE fallback from the normal auto-click set:
  // behavior-btn stays OUT of PER_FILE_DOWNLOAD_SELECTORS (clicking it opens a
  // preview, not a CDP download). We click it ONLY to provoke the network request
  // the observer captures, never to wait for / expect a download from it. All
  // errors and timeouts are swallowed; capture relies on observation + fetch.
  private async provokeInterpreterRequest(): Promise<void> {
    const scope = this.assistantClickScope();
    if (!scope) return;
    let locator: any;
    let count = 0;
    try {
      locator = scope.locator?.(BEHAVIOR_FILE_BUTTON_SELECTOR);
      count = Math.min(Number(await locator?.count?.()) || 0, 12);
    } catch {
      return;
    }
    for (let index = 0; index < count; index += 1) {
      const candidate = locator.nth?.(index) ?? locator;
      const key = `behavior-btn-provoke:${await clickCandidateKey(candidate, BEHAVIOR_FILE_BUTTON_SELECTOR, index)}`;
      if (this.clickedKeys.has(key)) continue;
      this.clickedKeys.add(key);
      const record: Record<string, unknown> = { selector: BEHAVIOR_FILE_BUTTON_SELECTOR, index, provoke: true, clicked: false };
      try {
        const visible = await candidate.isVisible?.({ timeout: 250 }).catch?.(() => false);
        if (visible === false) {
          record.reason = "not-visible";
          this.clickDebug.push(record);
          continue;
        }
        // Provoke only: do NOT wait for or expect a CDP download from this click.
        await candidate.click?.({ timeout: 2_000 });
        record.clicked = true;
        await sleep(250);
      } catch (err) {
        // Swallow: a failed/timed-out provoke click must never abort capture.
        record.error = errorMessage(err);
      }
      this.clickDebug.push(record);
    }
  }

  // The newest assistant message bubble, used to scope download-control clicks to
  // what the model generated in its answer (not the user's uploaded-file chips or
  // interpreter-echoed files elsewhere on the page). Returns the last assistant
  // turn; if Playwright .last() is unavailable, falls back to the whole page so
  // capture still works (interpreter-URL capture remains the primary path anyway).
  private assistantClickScope(): any {
    try {
      const assistants = this.page?.locator?.(ASSISTANT_MESSAGE_SELECTOR);
      if (!assistants) return this.page;
      if (typeof assistants.last === "function") return assistants.last();
      return assistants;
    } catch {
      return this.page;
    }
  }
}

function chatgptInterpreterDownloadRejectReason(url: string | undefined | null): string | undefined {
  const parsed = splitUrl(String(url ?? ""));
  if (!parsed) return "invalid-url";
  if (parsed.scheme !== "https") return "non-https";
  if (parsed.host !== CHATGPT_HOST) return "non-chatgpt-host";
  if (urlPathHasTraversal(parsed.path)) return "path-traversal";
  if (!INTERPRETER_DOWNLOAD_PATH_RE.test(parsed.path)) return "path-mismatch";
  const sandboxPaths = queryValues(parsed.query, "sandbox_path");
  if (!sandboxPaths[0]) return "missing-sandbox-path";
  if (!sandboxPathFromHref(sandboxPaths[0])) return "invalid-sandbox-path";
  return undefined;
}

function interpreterDownloadObservation(url: string | undefined | null): Record<string, unknown> | undefined {
  const value = String(url ?? "");
  if (!value.includes(INTERPRETER_DOWNLOAD_MARKER)) return undefined;
  const reason = chatgptInterpreterDownloadRejectReason(value);
  const parsed = splitUrl(value);
  const observation: Record<string, unknown> = {
    url: redactSignedUrl(value),
    accepted: reason === undefined,
  };
  if (reason) observation.reject_reason = reason;
  if (parsed) {
    observation.host = parsed.host;
    observation.conversation_id = decodePathSegment(parsed.path.split("/")[3] ?? "").slice(0, 160);
    const params = new Map<string, string[]>();
    for (const [key, values] of queryEntries(parsed.query)) params.set(key, values);
    const messageId = params.get("message_id")?.[0] ?? "";
    const sandboxPath = params.get("sandbox_path")?.[0] ?? "";
    observation.message_id = messageId.slice(0, 160);
    observation.sandbox_path = sandboxPath.slice(0, 240);
    observation.has_message_id = Boolean(messageId);
    observation.has_sandbox_path = Boolean(sandboxPath);
  }
  return observation;
}

function interpreterDownloadManifestName(url: string): string | undefined {
  const parsed = splitUrl(url);
  if (!parsed) return undefined;
  const sandboxPath = queryValues(parsed.query, "sandbox_path")[0];
  return sandboxPath ? safeDownloadBasename(sandboxPath) : undefined;
}

function manifestEntryByName(entries: DownloadManifestEntry[]): Map<string, DownloadManifestEntry> {
  const out = new Map<string, DownloadManifestEntry>();
  for (const entry of entries) {
    const name = safeDownloadBasename(entry.name);
    const expected = String(entry.sha256 ?? "").trim().toLowerCase();
    if (!name || !/^[a-f0-9]{64}$/.test(expected) || out.has(name)) continue;
    out.set(name, {
      sha256: expected,
      path: entry.path || name,
      name,
    });
  }
  return out;
}

async function verifyAndMaybeSaveBody(
  body: Buffer,
  entry: DownloadManifestEntry,
  record: DownloadVerificationDebugRecord,
  downloadsDir: string,
  saved: string[],
  classify: ClassifyDownload,
): Promise<boolean> {
  const actual = sha256Hex(body);
  record.actual_sha256 = actual;
  let verdict: DownloadVerification;
  try {
    verdict = await classify(entry.sha256, actual);
  } catch (err) {
    record.verify_status = "gate-error";
    record.reason = "gate-error";
    record.error = errorMessage(err);
    return false;
  }
  record.verify_status = verdict;
  if (verdict !== "keep") {
    record.reason = verdict === "missing" ? "missing" : "sha256-mismatch";
    record.error = verdict === "mismatch" ? "download-verify-mismatch" : undefined;
    return false;
  }
  const target = uniqueDownloadPath(downloadsDir, entry.name);
  await writeFile(target, body);
  saved.push(target);
  record.saved = true;
  record.saved_path = target;
  record.verified = true;
  record.reason = record.source === "early-captured-file" ? "verified-existing" : "verified";
  return true;
}

function missFromRecord(record: DownloadVerificationDebugRecord, fallbackReason: string): DownloadMissRecord {
  return {
    name: record.name,
    expected_sha256: record.expected_sha256,
    actual_sha256: record.actual_sha256,
    reason: record.reason || fallbackReason,
    error: record.error,
  };
}

function completeDownloadManifestMisses(
  entries: DownloadManifestEntry[],
  verificationDebug: DownloadVerificationDebugRecord[],
  misses: DownloadMissRecord[],
): DownloadMissRecord[] {
  const completed = [...misses];
  const covered = new Set(completed.map((miss) => miss.name));
  const verified = new Set(verificationDebug.filter((record) => record.verified).map((record) => record.name));
  for (const entry of manifestEntryByName(entries).values()) {
    if (verified.has(entry.name) || covered.has(entry.name)) continue;
    completed.push({
      name: entry.name,
      expected_sha256: entry.sha256,
      actual_sha256: null,
      reason: "missing",
    });
  }
  return completed;
}

function downloadsVerifiedSummary(
  totalEntries: number,
  verified: number,
  misses: DownloadMissRecord[],
  warnings: DownloadMissRecord[] = [],
): Record<string, number> {
  const mismatch = misses.filter((miss) => miss.reason === "sha256-mismatch").length;
  const missing = Math.max(0, totalEntries - verified - mismatch);
  return {
    total: Math.max(0, totalEntries),
    verified: Math.max(0, verified),
    mismatch: Math.max(0, mismatch),
    missing,
    warnings: Math.max(0, warnings.length),
  };
}

async function existingFilesByManifestName(
  files: string[],
  entriesByName: Map<string, DownloadManifestEntry>,
): Promise<Map<string, string>> {
  const out = new Map<string, string>();
  for (const file of files) {
    try {
      const name = safeDownloadBasename(basename(file));
      if (!name || !entriesByName.has(name) || out.has(name)) continue;
      const fileStat = await stat(file);
      if (fileStat.isFile()) out.set(name, file);
    } catch {
      // Ignore unusable early captures.
    }
  }
  return out;
}

async function prepareDownloadsDestination(outDir: string, downloadsDir?: string): Promise<string> {
  const target = downloadsDir && downloadsDir.trim() ? resolve(downloadsDir) : join(resolve(outDir), "downloads");
  try {
    const linkStat = await lstat(target);
    if (linkStat.isSymbolicLink()) {
      throw new Error(`refusing to use explicit downloads dir because it is a symlink: ${target}`);
    }
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code !== "ENOENT") throw err;
  }
  await mkdir(target, { recursive: true });
  return target;
}

async function setDownloadBehavior(page: any, rawDir: string, allowBrowserScope: boolean, outDir: string): Promise<DownloadBehaviorHandle> {
  await mkdir(rawDir, { recursive: true });
  let session: any;
  try {
    const context = typeof page?.context === "function" ? page.context() : page?.context;
    session = await context?.newCDPSession?.(page);
    if (!session?.send) return { rawDir, reset: async () => undefined };
    await session.send("Page.setDownloadBehavior", { behavior: "allow", downloadPath: rawDir });
    if (allowBrowserScope) {
      await session.send("Browser.setDownloadBehavior", { behavior: "allow", downloadPath: rawDir });
    }
  } catch (err) {
    await appendWarning(outDir, "download-behavior", `failed to set Page.setDownloadBehavior: ${errorMessage(err)}`);
    return { rawDir, reset: async () => undefined };
  }

  return {
    rawDir,
    async reset(): Promise<void> {
      try {
        await session.send("Page.setDownloadBehavior", { behavior: "default" });
      } catch {
        // Best effort reset.
      }
      if (allowBrowserScope) {
        try {
          await session.send("Browser.setDownloadBehavior", { behavior: "default" });
        } catch {
          // Best effort reset.
        }
      }
      try {
        await session.detach?.();
      } catch {
        // Best effort detach.
      }
    },
  };
}

async function absorbNewFiles(dir: string, preExisting: Set<string>, timeoutMs: number): Promise<string[]> {
  const deadline = Date.now() + Math.max(0, timeoutMs);
  const out: string[] = [];
  while (Date.now() <= deadline) {
    const names = await dirNames(dir);
    const fresh = [...names].filter((name) => !preExisting.has(name));
    const inProgress = fresh.some((name) => name.endsWith(".crdownload"));
    const done = fresh.filter((name) => !name.endsWith(".crdownload"));
    if (done.length > 0 && !inProgress) {
      for (const name of done) out.push(join(dir, name));
      return out;
    }
    await sleep(250);
  }
  return out;
}

async function dirNames(dir: string): Promise<Set<string>> {
  try {
    return new Set(await readdir(dir));
  } catch {
    return new Set();
  }
}

async function unauthenticatedDownloadGet(page: any, url: string): Promise<any> {
  let current = url;
  let response: any;
  for (let hop = 0; hop < MAX_REDIRECTS; hop += 1) {
    assertAllowedDownloadFetchUrl(current, hop === 0 ? "initial" : "redirect");
    response = await page.request.get(current, { headers: {}, maxRedirects: 0 });
    const status = responseStatus(response);
    if (status < 300 || status >= 400) return response;
    const location = responseHeader(response, "location");
    if (!location) return response;
    current = resolveUrl(location, current);
  }
  return response;
}

function assertAllowedDownloadFetchUrl(url: string, hop: string): void {
  const parsed = splitUrl(url);
  if (!parsed) throw new Error(`refusing ${hop} download fetch for invalid URL`);
  if (urlPathHasTraversal(parsed.path)) throw new Error(`refusing ${hop} download fetch with path traversal`);
  if (!isFirstPartyChatgptHost(url) && !isFilesOaiusercontentDownloadUrl(url)) {
    throw new Error(`refusing ${hop} download fetch for non-first-party/non-download host`);
  }
}

function parseDownloadPointer(body: Buffer, contentType: string | null): string | undefined {
  const text = body.toString("utf8").trim();
  if (!text || (!String(contentType ?? "").toLowerCase().includes("json") && !text.startsWith("{"))) return undefined;
  try {
    const parsed = JSON.parse(text) as Record<string, unknown>;
    if (typeof parsed.download_url === "string" && parsed.download_url.trim()) return parsed.download_url;
    // F2: some metadata payloads use `url` instead of `download_url`. Accept it
    // too (the host guard at the call site still restricts where we follow it).
    if (typeof parsed.url === "string" && parsed.url.trim()) return parsed.url;
    return undefined;
  } catch {
    return undefined;
  }
}

// FIX D3: reject header values containing CR/LF or NUL — defense-in-depth against
// header injection (a malformed/poisoned captured value must never be replayed).
function isSafeHeaderValue(value: string): boolean {
  return !/[\r\n\0]/.test(value);
}

// F3: lowercase-keyed allowlist projection of request headers. Only keys in
// FIRST_PARTY_REPLAY_HEADER_ALLOWLIST survive, with string values. FIX D3: values
// carrying CR/LF/NUL are skipped (header-injection defense-in-depth).
function pickAllowlistedFirstPartyHeaders(headers: Record<string, unknown>): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [rawKey, rawValue] of Object.entries(headers)) {
    const key = String(rawKey).toLowerCase();
    if (!FIRST_PARTY_REPLAY_HEADER_ALLOWLIST.has(key)) continue;
    const value = Array.isArray(rawValue) ? String(rawValue[0] ?? "") : String(rawValue ?? "");
    if (value && isSafeHeaderValue(value)) out[key] = value;
  }
  return out;
}

// F3: combine the token-derived Bearer auth dict with the captured allowlisted
// first-party headers. The auth dict (Authorization) wins; captured Authorization
// is never trusted to overwrite it. Result is only ever sent to first-party hosts.
function mergeFirstPartyHeaders(
  auth: Record<string, string>,
  replayHeaders?: Record<string, string>,
): Record<string, string> {
  const merged: Record<string, string> = {};
  if (replayHeaders) {
    for (const [key, value] of Object.entries(replayHeaders)) {
      if (key.toLowerCase() === "authorization") continue;
      if (value) merged[key] = value;
    }
  }
  for (const [key, value] of Object.entries(auth ?? {})) {
    if (value) merged[key] = value;
  }
  return merged;
}

function isRetryableAuthStatus(status: number | null): boolean {
  return status === 401 || status === 403 || status === 404;
}

// F1 (FIX A): canonicalize the sandbox_path query param of an interpreter/download
// URL CONSERVATIVELY. canonicalizeSandboxPath returns a substitute value ONLY when
// the input was genuinely double-encoded and a strict `/mnt/data/<basename>` repair
// was possible; otherwise undefined. Returns undefined here too (caller keeps the
// ORIGINAL URL unchanged) for the common, already-valid, single-encoded case —
// re-encoding via URLSearchParams is lossless for the decoded string when we do act.
function canonicalizeInterpreterDownloadUrl(url: string): string | undefined {
  const parsed = splitUrl(url);
  if (!parsed) return undefined;
  if (parsed.host !== CHATGPT_HOST || !INTERPRETER_DOWNLOAD_PATH_RE.test(parsed.path)) return undefined;
  const entries = queryEntries(parsed.query);
  const rawSandbox = entries.get("sandbox_path")?.[0];
  if (rawSandbox === undefined) return undefined;
  const canonical = canonicalizeSandboxPath(rawSandbox);
  if (canonical === undefined) return undefined;

  const search = new URLSearchParams();
  for (const [key, values] of entries) {
    for (const value of values) {
      search.append(key, key === "sandbox_path" ? canonical : value);
    }
  }
  const rebuilt = search.toString();
  return `${parsed.scheme}://${parsed.authority}${parsed.path}${rebuilt ? `?${rebuilt}` : ""}`;
}

// F1 (FIX A): STRICT, NON-LOSSY validator for a sandbox_path value. Accepts ONLY
// an exact `/mnt/data/<basename>` where <basename> is a single path segment with
// no further `/`, no `\`, no NUL, no `.`/`..` traversal, and no still-encoded
// `%2F`/`%2f` separator. Unlike sandboxPathFromHref this does NOT trim trailing
// punctuation and does NOT byte-decode UTF-8, so it never corrupts a valid value
// (e.g. a literal `%`, a UTF-8 name, or a name ending in `.`/`;`).
function strictSandboxPath(value: string): string | undefined {
  const raw = String(value ?? "");
  if (!raw.startsWith(SANDBOX_MNT_DATA_PREFIX)) return undefined;
  if (raw.includes("\0") || raw.includes("\\")) return undefined;
  if (/%2f/i.test(raw)) return undefined; // still-encoded separator => not yet canonical
  const basename = raw.slice(SANDBOX_MNT_DATA_PREFIX.length);
  if (!basename || basename.includes("/")) return undefined;
  if (basename === "." || basename === "..") return undefined;
  return raw;
}

// F1 (FIX A): canonicalize a sandbox_path CONSERVATIVELY.
//
// ROOT INSIGHT: every real interpreter URL is SINGLE-encoded (%2F), which
// queryEntries already decoded ONCE before we see it here. The double-encoded
// (%252F) case was never actually observed. So:
//   1. If the once-decoded value is ALREADY strict-valid, return undefined — the
//      caller keeps the ORIGINAL URL unchanged (zero corruption for the common
//      case; literal `%`, UTF-8, and trailing punctuation all pass through).
//   2. Only if it is NOT strict-valid (e.g. still contains %2F => genuinely
//      double-encoded) do bounded extra percent-decode passes, accepting ONLY a
//      strict-valid `/mnt/data/<basename>` after each pass.
// Returns the canonical value to substitute ONLY when a genuine repair happened;
// otherwise undefined (no substitution).
function canonicalizeSandboxPath(rawDecodedOnce: string): string | undefined {
  let current = String(rawDecodedOnce ?? "");
  // Common/observed case: already a valid single-encoded path. Do not touch it.
  if (strictSandboxPath(current) !== undefined) return undefined;
  // Genuinely not strict-valid: try bounded extra decode passes (handles double
  // encoding). Accept ONLY when a pass yields a strict-valid canonical path.
  //
  // Round 2 BLOCKING fix: the repair pass MUST be UTF-8-aware. The byte-wise
  // percentDecode would turn a double-encoded %25C3%25A9 into the two Latin-1
  // chars \xC3\xA9, which URLSearchParams then re-UTF-8-encodes to %C3%83%C2%A9
  // (mojibake -> WRONG file). decodeURIComponent turns %C3%A9 into é, and
  // URLSearchParams serializes é back to %C3%A9 (correct). It fails closed
  // (returns undefined) on malformed percent-encoding.
  for (let pass = 0; pass < MAX_SANDBOX_PATH_DECODE_PASSES; pass += 1) {
    const next = percentDecodeUtf8Component(current);
    if (next === undefined || next === current) break;
    current = next;
    const strict = strictSandboxPath(current);
    if (strict !== undefined) return strict;
  }
  return undefined;
}

// F4: retry a first-party metadata GET from inside the page so the browser's real
// cookies/session ride along (credentials:'include'). Host-guarded by the caller.
// Returns undefined if the page cannot evaluate (e.g. test doubles without
// page.evaluate); the caller then keeps the original APIRequestContext response.
async function pageEvaluateFirstPartyGet(
  page: any,
  url: string,
  headers: Record<string, string>,
): Promise<{ status: number; contentType: string | null; body: Buffer } | undefined> {
  if (typeof page?.evaluate !== "function") return undefined;
  if (!isFirstPartyChatgptHost(url)) return undefined;
  try {
    const result = await page.evaluate(
      async (args: { url: string; headers: Record<string, string> }) => {
        const resp = await fetch(args.url, {
          method: "GET",
          credentials: "include",
          redirect: "follow",
          headers: args.headers,
        });
        const buf = await resp.arrayBuffer();
        const bytes = Array.from(new Uint8Array(buf));
        return {
          status: resp.status,
          contentType: resp.headers.get("content-type"),
          // FIX B: report the FINAL (post-redirect) URL. A credentialed
          // credentials:'include' fetch with redirect:'follow' could land off
          // chatgpt.com; the caller must NOT accept a third-party body.
          finalUrl: resp.url,
          bytes,
        };
      },
      { url, headers },
    );
    if (!result || typeof result.status !== "number") return undefined;
    // FIX B: discard the body unless the FINAL URL is still first-party chatgpt.
    // We only guarded the INITIAL url above; a redirect could have left the host.
    // If the final URL is missing or non-first-party, fall through (return
    // undefined) so the caller keeps the guarded APIRequestContext path instead of
    // accepting credentialed bytes/pointer from a third party. Treat a missing
    // finalUrl as non-first-party (fail closed).
    const finalUrl = typeof result.finalUrl === "string" ? result.finalUrl : "";
    if (!isFirstPartyChatgptHost(finalUrl)) return undefined;
    const bytes = Array.isArray(result.bytes) ? result.bytes : [];
    return {
      status: result.status,
      contentType: typeof result.contentType === "string" ? result.contentType : null,
      body: Buffer.from(bytes),
    };
  } catch {
    return undefined;
  }
}

// F8: redact a (possibly signed) URL for debug records — keep scheme://host/path
// (path truncated) and DROP the query string so sig/ts/cid/se signed-URL
// parameters never land in diagnostics.
function redactSignedUrl(url: string): string {
  const parsed = splitUrl(url);
  if (!parsed) return truncate(String(url ?? ""), 120);
  const path = truncate(parsed.path, 200);
  const suffix = parsed.query ? "?<redacted>" : "";
  return `${parsed.scheme}://${parsed.host}${path}${suffix}`;
}

// F2: build a REDACTED error summary from a non-2xx metadata response. Parses a
// small JSON error envelope for {code,message} but NEVER dumps the full body or
// any signed URL — message is truncated to a short prefix.
function redactedErrorSummary(
  status: number | null,
  body: Buffer,
  contentType: string | null,
): { status: number | null; code: string | null; message_prefix: string | null } {
  let code: string | null = null;
  let messagePrefix: string | null = null;
  try {
    const text = body.toString("utf8").trim();
    if (text && (String(contentType ?? "").toLowerCase().includes("json") || text.startsWith("{"))) {
      const parsed = JSON.parse(text) as Record<string, unknown>;
      const detail = (parsed.error && typeof parsed.error === "object" ? (parsed.error as Record<string, unknown>) : parsed);
      const rawCode = detail.code ?? parsed.code;
      const rawMessage = detail.message ?? parsed.message ?? parsed.detail;
      if (rawCode != null) code = String(rawCode).slice(0, 80);
      if (rawMessage != null) messagePrefix = redactPlainText(String(rawMessage)).slice(0, 120);
    }
  } catch {
    // Non-JSON / unparseable body — record nothing beyond the status.
  }
  return { status, code, message_prefix: messagePrefix };
}

// Strip anything URL-shaped (incl. signed query strings) out of a short message
// prefix so a server error string that echoes a URL cannot leak a signature.
function redactPlainText(text: string): string {
  return text.replace(/https?:\/\/\S+/gi, "<redacted-url>");
}

function responseOk(response: any): boolean {
  const ok = typeof response?.ok === "function" ? response.ok() : response?.ok;
  if (typeof ok === "boolean") return ok;
  const status = responseStatus(response);
  return status >= 200 && status < 300;
}

function responseStatus(response: any): number {
  const status = typeof response?.status === "function" ? response.status() : response?.status;
  return typeof status === "number" && Number.isFinite(status) ? status : 0;
}

function responseHeader(response: any, name: string): string | null {
  const headers = typeof response?.headers === "function" ? response.headers() : response?.headers;
  if (!headers || typeof headers !== "object") return null;
  const lower = name.toLowerCase();
  for (const [key, value] of Object.entries(headers as Record<string, unknown>)) {
    if (key.toLowerCase() === lower) return Array.isArray(value) ? String(value[0] ?? "") : String(value ?? "");
  }
  return null;
}

async function responseBodyBuffer(response: any): Promise<Buffer> {
  if (typeof response?.body === "function") {
    const body = await response.body();
    return Buffer.isBuffer(body) ? body : Buffer.from(body ?? "");
  }
  if (Buffer.isBuffer(response?.body)) return response.body;
  if (typeof response?.body === "string") return Buffer.from(response.body, "utf8");
  if (response?.body instanceof Uint8Array) return Buffer.from(response.body);
  if (typeof response?.text === "function") return Buffer.from(await response.text(), "utf8");
  return Buffer.alloc(0);
}

function splitUrl(rawUrl: string): SplitUrlResult | undefined {
  const raw = String(rawUrl ?? "").trim();
  const schemeEnd = raw.indexOf("://");
  if (schemeEnd <= 0) return undefined;
  const scheme = raw.slice(0, schemeEnd).toLowerCase();
  const rest = raw.slice(schemeEnd + 3);
  const firstSpecial = findFirstIndex(rest, ["/", "?", "#"]);
  const authority = firstSpecial >= 0 ? rest.slice(0, firstSpecial) : rest;
  if (!authority) return undefined;
  const suffix = firstSpecial >= 0 ? rest.slice(firstSpecial) : "/";
  const withoutFragment = suffix.split("#", 1)[0] || (suffix.startsWith("?") ? suffix : "/");
  let path = "/";
  let query = "";
  if (withoutFragment.startsWith("?")) {
    query = withoutFragment.slice(1);
  } else {
    const q = withoutFragment.indexOf("?");
    path = q >= 0 ? withoutFragment.slice(0, q) || "/" : withoutFragment || "/";
    query = q >= 0 ? withoutFragment.slice(q + 1) : "";
  }
  return { scheme, authority, host: hostWithoutPort(authority), path, query };
}

function hostWithoutPort(authority: string): string {
  const noUserInfo = authority.split("@").pop() ?? authority;
  if (noUserInfo.startsWith("[") && noUserInfo.includes("]")) return noUserInfo.slice(1, noUserInfo.indexOf("]")).toLowerCase();
  const colon = noUserInfo.lastIndexOf(":");
  if (colon > 0 && /^[0-9]+$/.test(noUserInfo.slice(colon + 1)) && !noUserInfo.slice(0, colon).includes(":")) {
    return noUserInfo.slice(0, colon).toLowerCase();
  }
  return noUserInfo.toLowerCase();
}

function queryValues(query: string, wantedKey: string): string[] {
  return queryEntries(query).get(wantedKey) ?? [];
}

function queryEntries(query: string): Map<string, string[]> {
  const out = new Map<string, string[]>();
  if (!query) return out;
  for (const pair of query.split("&")) {
    const eq = pair.indexOf("=");
    const rawKey = eq >= 0 ? pair.slice(0, eq) : pair;
    const rawValue = eq >= 0 ? pair.slice(eq + 1) : "";
    const key = percentDecode(rawKey, true);
    const value = percentDecode(rawValue, true);
    const values = out.get(key) ?? [];
    values.push(value);
    out.set(key, values);
  }
  return out;
}

function sandboxPathFromHref(href: string): string | undefined {
  let raw = String(href ?? "")
    .trim()
    .replace(/^[`'"<>()\[\]]+|[`'"<>()\[\].,;:]+$/g, "");
  if (!raw || raw.includes("\0")) return undefined;
  if (raw.startsWith("sandbox:")) {
    raw = raw.slice("sandbox:".length);
    if (raw.startsWith("//")) return undefined;
  }
  const path = percentDecode(raw, false).replace(/\\/g, "/");
  if (!path.startsWith(SANDBOX_MNT_DATA_PREFIX) || path.endsWith("/") || urlPathHasTraversal(path)) return undefined;
  const name = safeDownloadBasename(path);
  if (!name || path !== `${SANDBOX_MNT_DATA_PREFIX}${name}`) return undefined;
  return path;
}

function percentDecode(input: string, plusAsSpace: boolean): string {
  const value = plusAsSpace ? input.replace(/\+/g, " ") : input;
  return value.replace(/%([0-9a-fA-F]{2})/g, (_match, hex: string) => String.fromCharCode(Number.parseInt(hex, 16)));
}

// UTF-8-aware percent decode used ONLY by the sandbox_path repair loop. Unlike the
// byte-wise percentDecode above, decodeURIComponent treats %C3%A9 as the single
// codepoint é (so URLSearchParams re-encodes it losslessly back to %C3%A9 rather
// than mojibaking it). Returns undefined on malformed percent-encoding (fail closed).
function percentDecodeUtf8Component(input: string): string | undefined {
  try {
    return decodeURIComponent(input);
  } catch {
    return undefined;
  }
}

function decodePathSegment(input: string): string {
  return percentDecode(input, false);
}

function findFirstIndex(value: string, needles: string[]): number {
  let best = -1;
  for (const needle of needles) {
    const idx = value.indexOf(needle);
    if (idx >= 0 && (best < 0 || idx < best)) best = idx;
  }
  return best;
}

function resolveUrl(location: string, base: string): string {
  try {
    return new URL(location, base).toString();
  } catch {
    return location;
  }
}

async function clickCandidateKey(candidate: any, selector: string, index: number): Promise<string> {
  try {
    const text = await candidate.innerText?.({ timeout: 250 }).catch?.(() => "");
    const box = await candidate.boundingBox?.().catch?.(() => undefined);
    return JSON.stringify({ selector, index, text: String(text ?? "").slice(0, 80), box });
  } catch {
    return `${selector}:${index}`;
  }
}

function sha256Hex(data: Buffer): string {
  return createHash("sha256").update(data).digest("hex");
}

function truncate(value: string, max: number): string {
  return value.length <= max ? value : `${value.slice(0, max)}…`;
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolveSleep) => setTimeout(resolveSleep, ms));
}
