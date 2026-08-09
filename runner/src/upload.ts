import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { copyFile, mkdir, rm, stat, writeFile } from "node:fs/promises";
import { basename, dirname, extname, join, resolve } from "node:path";
import { disclose as gateDisclose, packArchive as gatePackArchive, scanUpload as gateScanUpload, verifyArchive as gateVerifyArchive, type DisclosureResult, type PackArchiveResult, type ScanUploadOptions, type ScanUploadResult, type VerifyArchiveResult } from "./gate.ts";
import { RunnerError } from "./types.ts";

// ChatGPT's current browser upload contract. Use decimal MB to match the
// provider-facing error text and the Rust gate's PROVIDER_FILE_CEILING.
export const MAX_CHATGPT_UPLOAD_FILES = 20;
export const MAX_CHATGPT_FILE_BYTES = 512_000_000;
// Carrier archives have their own 480 MB gate ceiling. Leave enough room for
// the gate manifest and ZIP metadata; files above this target ride directly.
export const DEFAULT_ARCHIVE_SOURCE_TARGET_BYTES = 450_000_000;

export interface UploadManifestEntry {
  role: "checkpoint" | "attachment" | string;
  source: string;
  staged: string;
  bytes: number;
  sha256: string;
}

export interface UploadedArtifactManifestEntry {
  name: string;
  bytes: number;
  sha256: string;
}

export interface UploadManifest {
  created_at: string;
  stage_dir: string;
  total_bytes: number;
  overrides: {
    allow_large_upload: boolean;
    allow_binary_upload: boolean;
    allow_secret_like_upload: boolean;
    skip_secret_scan_for_temporary_chat: boolean;
  };
  entries: UploadManifestEntry[];
  uploaded_artifacts: UploadedArtifactManifestEntry[];
}

export interface StageUploadBundleOptions {
  checkpoint: string;
  attachments: string[];
  // Phase 0e (item 4): the subset of `attachments` that are trusted, daemon-INTERNAL rust-bootstrap
  // files (the toolchain zip + bootstrap script). Set ONLY by the daemon's auto-attach path — never
  // from caller-controlled input. A listed attachment is trusted by construction: its scan-upload
  // "archive" rejection bypasses the caller-archive verify-archive routing, and it is uploaded
  // DIRECTLY (never packed as a binary member). This does NOT relax any other rejection
  // (secret/binary/size) and does NOT change the path for any caller-supplied attachment.
  internalBootstrapAttachments?: string[];
  // Canonical snapshots are gate-built Git archives selected by an investigate task. Their
  // structure, manifest, member hashes, paths, and size limits remain verified, while source-code
  // vocabulary is preserved instead of being treated as credential disclosure.
  canonicalSnapshotAttachments?: string[];
  outDir: string;
  allowLarge?: boolean;
  allowBinary?: boolean;
  allowSecretLike?: boolean;
  // Set ONLY when the runner has verified the live destination tab is a temporary chat.
  // Skips the secret-CONTENT scan (temp chats are not persisted/trained on) while keeping
  // binary/size/symlink/filename checks. Recorded truthfully in the manifest + disclosure.
  skipSecretForTempChat?: boolean;
  zipAttachments?: boolean;
  // Internal planning seams. Production callers use the provider defaults;
  // focused tests may lower them without allocating hundreds of megabytes.
  archiveSourceTargetBytes?: number;
  maxUploadFiles?: number;
  gateBin?: string;
  scanUpload?: (path: string, opts: ScanUploadOptions) => Promise<ScanUploadResult>;
  verifyArchive?: (path: string, opts: ScanUploadOptions) => Promise<VerifyArchiveResult>;
  packArchive?: (
    root: string,
    members: readonly string[],
    out: string,
    opts: ScanUploadOptions,
  ) => Promise<PackArchiveResult>;
}

export interface StageUploadBundleResult {
  stageDir: string;
  uploadPaths: string[];
  manifest: UploadManifest;
  manifestPath: string;
  jsonManifestPath: string;
  zipped: boolean;
}

export interface EmitDisclosureOptions {
  outDir: string;
  manifest: UploadManifest;
  url: string;
  zipped: boolean;
  gateBin?: string;
  disclose?: (manifest: unknown, url: string, zipped: boolean, opts: { gateBin?: string }) => Promise<DisclosureResult>;
}

export interface EmitDisclosureResult {
  path: string;
  text: string;
}

export interface PrepareUploadBundleOptions extends StageUploadBundleOptions {
  url: string;
  disclose?: (manifest: unknown, url: string, zipped: boolean, opts: { gateBin?: string }) => Promise<DisclosureResult>;
}

export interface PrepareUploadBundleResult extends StageUploadBundleResult {
  disclosurePath: string;
  disclosureText: string;
}

export function safeUploadName(name: string): string {
  const base = basename(name || "upload");
  let out = "";
  for (const ch of base) {
    out += /^[A-Za-z0-9._-]$/.test(ch) ? ch : "_";
  }
  out = out.replace(/^\.+|\.+$/g, "");
  if (!out) out = "upload";
  return Array.from(out).slice(0, 180).join("");
}

export function uniqueUploadName(index: number, source: string, used: Set<string>, checkpoint = false): string {
  const base = checkpoint ? "00-implement.md" : `${String(index).padStart(2, "0")}-${safeUploadName(basename(source || "upload"))}`;
  const suffix = extname(base);
  const stem = suffix ? base.slice(0, -suffix.length) : base;
  let candidate = base;
  let counter = 2;
  while (used.has(candidate.toLowerCase())) {
    candidate = `${stem}-${counter}${suffix}`;
    counter += 1;
  }
  used.add(candidate.toLowerCase());
  return candidate;
}

export async function stageUploadBundle(options: StageUploadBundleOptions): Promise<StageUploadBundleResult> {
  const outDir = resolve(options.outDir);
  const stageDir = join(outDir, "upload-bundle");
  await rm(stageDir, { recursive: true, force: true });
  await mkdir(stageDir, { recursive: true });

  const scanUpload = options.scanUpload ?? gateScanUpload;
  const verifyArchive = options.verifyArchive ?? gateVerifyArchive;
  const scanOptions = gateScanOptions(options);
  const used = new Set<string>();
  const stagedPaths: string[] = [];
  const entries: UploadManifestEntry[] = [];
  let totalBytes = 0;

  // Only daemon-internal bootstrap files upload directly. Caller and canonical Git archives must
  // pass the gate's manifest, hash, and canonical-layout verifier.
  const internalBootstrap = new Set((options.internalBootstrapAttachments ?? []).map((path) => resolve(path)));
  const canonicalSnapshots = new Set((options.canonicalSnapshotAttachments ?? []).map((path) => resolve(path)));

  const sources: Array<{ role: "checkpoint" | "attachment"; path: string; trusted: boolean; canonicalSnapshot: boolean; displayRole?: string }> = [
    { role: "checkpoint", path: resolve(options.checkpoint), trusted: false, canonicalSnapshot: false },
    ...options.attachments.map((path) => {
      const resolved = resolve(path);
      const isBootstrap = internalBootstrap.has(resolved);
      return {
        role: "attachment" as const,
        path: resolved,
        trusted: isBootstrap,
        canonicalSnapshot: canonicalSnapshots.has(resolved),
        displayRole: isBootstrap
          ? "internal-bootstrap"
          : (canonicalSnapshots.has(resolved) ? "canonical-snapshot" : undefined),
      };
    }),
  ];

  // Daemon bootstrap files and independently verified gate archives upload directly. Packing a
  // verified archive as a binary member would both destroy its top-level identity and fail the
  // strict carrier packer.
  const directStaged = new Set<string>();

  for (const [index, source] of sources.entries()) {
    const sourceScanOptions = source.canonicalSnapshot
      ? { ...scanOptions, allowSecretLike: true }
      : scanOptions;
    await requireUploadSafe(scanUpload, verifyArchive, source.path, sourceScanOptions, source.trusted);
    let destName: string;
    if (source.trusted) {
      // Preserve the saved asset's exact filename so the composer chip and /mnt/data entry match
      // the prompt contract. Daemon bootstrap names are already safe and must remain unambiguous.
      destName = safeUploadName(basename(source.path));
      if (used.has(destName.toLowerCase())) {
        throw new RunnerError(
          "upload-exfil-blocked",
          `internal bootstrap filename collides with another staged upload: ${destName}`,
        );
      }
      used.add(destName.toLowerCase());
    } else {
      destName = uniqueUploadName(index, source.path, used, source.role === "checkpoint");
    }
    const dest = join(stageDir, destName);
    await mkdir(dirname(dest), { recursive: true });
    await copyFile(source.path, dest);
    const stagedScan = await requireUploadSafe(scanUpload, verifyArchive, dest, sourceScanOptions, source.trusted);
    const bytes = typeof stagedScan.size === "number" ? stagedScan.size : (await stat(dest)).size;
    totalBytes += bytes;
    stagedPaths.push(dest);
    if (source.trusted || stagedScan.verifiedArchive) directStaged.add(dest);
    entries.push({
      role: source.displayRole ?? (stagedScan.verifiedArchive ? "verified-archive" : source.role),
      source: source.path,
      staged: destName,
      bytes,
      sha256: await sha256File(dest),
    });
  }

  const manifest: UploadManifest = {
    created_at: new Date().toISOString(),
    stage_dir: stageDir,
    total_bytes: totalBytes,
    overrides: {
      allow_large_upload: Boolean(options.allowLarge),
      allow_binary_upload: Boolean(options.allowBinary),
      allow_secret_like_upload: Boolean(options.allowSecretLike),
      skip_secret_scan_for_temporary_chat: Boolean(options.skipSecretForTempChat),
    },
    entries,
    uploaded_artifacts: [],
  };

  const manifestPath = join(stageDir, "MANIFEST.md");
  await writeFile(manifestPath, renderUploadManifestMarkdown(entries), { encoding: "utf8" });
  await requireUploadSafe(scanUpload, verifyArchive, manifestPath, scanOptions);

  // The checkpoint (index 0) is always uploaded directly. So are any trusted daemon-internal
  // bootstrap attachments (item 4): they must NOT be packed as binary members (the gate packer
  // rejects non-UTF-8 members, and the sandbox locates the toolchain zip at the upload top level).
  // Only the remaining caller attachments are eligible for the carrier bundle.
  const checkpointStaged = stagedPaths[0];
  const attachmentStaged = stagedPaths.slice(1);
  const directAttachmentStaged = attachmentStaged.filter((path) => directStaged.has(path));
  const packableStaged = attachmentStaged.filter((path) => !directStaged.has(path));

  const maxUploadFiles = positiveInteger(options.maxUploadFiles, MAX_CHATGPT_UPLOAD_FILES);
  const archiveSourceTargetBytes = positiveInteger(
    options.archiveSourceTargetBytes,
    DEFAULT_ARCHIVE_SOURCE_TARGET_BYTES,
  );
  let uploadPaths: string[];
  let zipped = false;
  if (options.zipAttachments && packableStaged.length > 0) {
    // S2/S6 fix: build the bundle through the gate-OWNED packer (it scans every member and
    // yields an allowed internal archive), NOT a self-made zip. `scan-upload` rejects
    // archives by design, so the old `createZipArchive` + scanUpload path failed once the
    // S2 gate deployed. Members are still individually scanned above; the packer rescans
    // them while packing, so the bundle is NOT re-run through scan-upload.
    const packArchive = options.packArchive ?? gatePackArchive;
    const directlyUploadedLargeFiles: string[] = [];
    const carrierGroups: string[][] = [];
    let currentGroup: string[] = [];
    let currentBytes = 0;
    for (const path of packableStaged) {
      const bytes = (await stat(path)).size;
      if (bytes > MAX_CHATGPT_FILE_BYTES) {
        throw new RunnerError(
          "upload-limit-exceeded",
          `staged file exceeds ChatGPT's ${MAX_CHATGPT_FILE_BYTES}-byte per-file limit: ${path} (${bytes} bytes); split text/CSV at record boundaries before upload`,
        );
      }
      // A near-ceiling file is safer as its own ChatGPT attachment than inside
      // a carrier whose compressed bytes plus manifest must remain below 480 MB.
      if (bytes > archiveSourceTargetBytes) {
        if (currentGroup.length > 0) {
          carrierGroups.push(currentGroup);
          currentGroup = [];
          currentBytes = 0;
        }
        directlyUploadedLargeFiles.push(path);
        continue;
      }
      if (currentGroup.length > 0 && currentBytes + bytes > archiveSourceTargetBytes) {
        carrierGroups.push(currentGroup);
        currentGroup = [];
        currentBytes = 0;
      }
      currentGroup.push(path);
      currentBytes += bytes;
    }
    if (currentGroup.length > 0) carrierGroups.push(currentGroup);

    const packedPaths: string[] = [];
    for (const [index, members] of carrierGroups.entries()) {
      const bundleName = carrierGroups.length === 1
        ? "attachments-bundle.zip"
        : `attachments-bundle-${String(index + 1).padStart(2, "0")}.zip`;
      const packed = await packArchive(
        stageDir,
        members.map((path) => basename(path)),
        join(stageDir, bundleName),
        scanOptions,
      );
      packedPaths.push(packed.path);
    }
    zipped = packedPaths.length > 0;
    // Loose caller attachments ride in the carrier zip; daemon bootstrap files and independently
    // verified archives ride alongside it directly at top level. Near-ceiling ordinary files also
    // ride directly so the carrier's smaller 480 MB ceiling does not become another hidden limit.
    uploadPaths = [
      checkpointStaged,
      manifestPath,
      ...packedPaths,
      ...directAttachmentStaged,
      ...directlyUploadedLargeFiles,
    ];
  } else {
    uploadPaths = [manifestPath, ...stagedPaths];
  }
  if (uploadPaths.length > maxUploadFiles) {
    throw new RunnerError(
      "upload-limit-exceeded",
      `prepared upload needs ${uploadPaths.length} files but ChatGPT accepts at most ${maxUploadFiles}; combine small evidence into carrier archives or split/rebalance large data across the available slots`,
    );
  }

  manifest.uploaded_artifacts = await Promise.all(
    uploadPaths.map(async (path) => ({
      name: basename(path),
      bytes: (await stat(path)).size,
      sha256: await sha256File(path),
    })),
  );

  const jsonManifestPath = join(stageDir, "upload-manifest.json");
  await writeFile(jsonManifestPath, `${JSON.stringify(manifest, null, 2)}\n`, { encoding: "utf8" });

  return {
    stageDir,
    uploadPaths,
    manifest,
    manifestPath,
    jsonManifestPath,
    zipped,
  };
}

export async function emitDisclosure(options: EmitDisclosureOptions): Promise<EmitDisclosureResult> {
  const disclose = options.disclose ?? gateDisclose;
  let rendered: DisclosureResult;
  try {
    rendered = await disclose(options.manifest, options.url, options.zipped, { gateBin: options.gateBin });
  } catch (err) {
    throw new RunnerError("upload-exfil-blocked", `failed to render upload disclosure via gate: ${errorMessage(err)}`);
  }
  const text = ensureTrailingNewline(rendered.text);
  const path = join(resolve(options.outDir), "disclosure.txt");
  await writeFile(path, text, { encoding: "utf8" });
  return { path, text };
}

export async function prepareUploadBundle(options: PrepareUploadBundleOptions): Promise<PrepareUploadBundleResult> {
  const staged = await stageUploadBundle(options);
  const disclosure = await emitDisclosure({
    outDir: options.outDir,
    manifest: staged.manifest,
    url: options.url,
    zipped: staged.zipped,
    gateBin: options.gateBin,
    disclose: options.disclose,
  });
  return {
    ...staged,
    disclosurePath: disclosure.path,
    disclosureText: disclosure.text,
  };
}

export async function sha256File(path: string): Promise<string> {
  const hash = createHash("sha256");
  await new Promise<void>((resolvePromise, reject) => {
    const stream = createReadStream(path);
    stream.on("data", (chunk) => hash.update(chunk));
    stream.once("error", reject);
    stream.once("end", () => resolvePromise());
  });
  return hash.digest("hex");
}

// One scanOptions object is applied to every staged source. INV-A (item 4): the daemon derives
// `allowLarge` / `allowBinary` from CALLER attachments ONLY (internal-bootstrap attachments are
// excluded — they upload via the archive bypass, which precedes the gate's size/binary checks), so
// a daemon-internal bootstrap attachment can never relax the size/binary scan applied to co-bundled
// caller content. `allowSecretLike` stays false for caller content regardless.
function gateScanOptions(options: StageUploadBundleOptions): ScanUploadOptions {
  return {
    gateBin: options.gateBin,
    allowLarge: Boolean(options.allowLarge),
    allowBinary: Boolean(options.allowBinary),
    allowSecretLike: Boolean(options.allowSecretLike),
    skipSecretForTempChat: Boolean(options.skipSecretForTempChat),
  };
}

/**
 * Gate a single upload candidate. `scan-upload` handles ordinary files; it rejects ALL
 * archives by design (reason "archive"). A gate-BUILT archive (the overview bundle) is
 * legitimate, so an archive rejection falls through to independent archive verification,
 * which re-scans every member's content (the guarantee). An arbitrary or forged zip fails
 * that and stays blocked; any non-archive rejection is blocked as before. Fail-closed.
 *
 * Phase 0e (item 4): `trustedInternal` is set ONLY for a daemon-internal bootstrap attachment
 * (the daemon's OWN toolchain zip, marked solely by the daemon auto-attach path — never by a
 * caller). For such an attachment an "archive" rejection is trusted by construction and accepted
 * WITHOUT the verify-archive routing. The bypass is narrow: it applies ONLY to an "archive"
 * rejection of a daemon-marked file — every other rejection (secret/binary/size/gate-error) still
 * fails closed, and caller-supplied content (trustedInternal=false) is entirely unaffected.
 */
async function requireUploadSafe(
  scanUpload: (path: string, opts: ScanUploadOptions) => Promise<ScanUploadResult>,
  verifyArchive: (path: string, opts: ScanUploadOptions) => Promise<VerifyArchiveResult>,
  path: string,
  options: ScanUploadOptions,
  trustedInternal = false,
): Promise<ScanUploadResult & { verifiedArchive?: boolean }> {
  const result = await scanUpload(path, options);
  if (result.ok) return result;
  if (result.reason === "archive") {
    if (trustedInternal) {
      // Trusted daemon-internal bootstrap archive: accepted by construction, bypassing the
      // caller-archive verify-archive routing (no gate manifest is expected for the plain
      // toolchain zip). No size is available here; the caller falls back to stat().
      return { ok: true, hits: [] };
    }
    const verified = await verifyArchive(path, options);
    if (verified.ok) {
      // Verified gate-built archive: members were independently re-scanned. No scan-upload
      // size is available here; callers fall back to stat() for the byte count.
      return { ok: true, hits: [], verifiedArchive: true };
    }
    const reason = verified.reason || "archive-verify-failed";
    const detail = verified.message ? `: ${verified.message}` : "";
    throw new RunnerError("upload-exfil-blocked", `archive verification blocked ${path} (${reason})${detail}`);
  }
  const reason = result.reason || "upload-rejected";
  const detail = result.message ? `: ${result.message}` : "";
  throw new RunnerError("upload-exfil-blocked", `upload preflight blocked ${path} (${reason})${detail}`);
}

function renderUploadManifestMarkdown(entries: UploadManifestEntry[]): string {
  const lines = [
    "# Upload Manifest",
    "",
    "The runner staged files with unique safe basenames before uploading to ChatGPT.",
    "",
    "| Role | Staged file | Source | Bytes | SHA-256 |",
    "| --- | --- | --- | ---: | --- |",
  ];
  for (const entry of entries) {
    lines.push(
      `| ${markdownCell(entry.role)} | \`${markdownCode(entry.staged)}\` | \`${markdownCode(entry.source)}\` | ${entry.bytes} | \`${entry.sha256}\` |`,
    );
  }
  return `${lines.join("\n")}\n`;
}

function markdownCell(value: unknown): string {
  return markdownCode(String(value ?? "")).replace(/\\\|/g, "\\|");
}

function markdownCode(value: string): string {
  let out = "";
  for (const ch of value) {
    const code = ch.codePointAt(0) ?? 0;
    if (code < 0x20 || (code >= 0x7f && code <= 0x9f)) continue;
    if ((code >= 0x200b && code <= 0x200f) || (code >= 0x202a && code <= 0x202e) || (code >= 0x2060 && code <= 0x206f) || code === 0xfeff) continue;
    if (ch === "`") out += "'";
    else if (ch === "|") out += "\\|";
    else out += ch;
  }
  return out.replace(/\t/g, " ");
}

function ensureTrailingNewline(text: string): string {
  return text.endsWith("\n") ? text : `${text}\n`;
}

function positiveInteger(value: unknown, fallback: number): number {
  const parsed = typeof value === "number" ? value : Number(value);
  return Number.isFinite(parsed) && parsed > 0 ? Math.trunc(parsed) : fallback;
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}
