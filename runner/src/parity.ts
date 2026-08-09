import type { RunnerStatus, RunnerStatusName } from "./types.ts";

export type ChatGptEngineName = "python" | "rust_ts";

export interface DownloadFingerprint {
  name: string;
  sha256: string;
}

export interface GateOutcome {
  verdict?: string;
  claimed?: string | null;
}

export interface EngineOutcome {
  engine: ChatGptEngineName;
  status: RunnerStatus;
  replyText: string;
  downloads: DownloadFingerprint[];
  gate?: GateOutcome;
}

export interface CompareOutcomesOptions {
  /**
   * Minimum 0..1 reply similarity considered comparable by report notes and
   * the default parity bar. Exact reply equality is still reported separately.
   */
  similarityThreshold?: number;
}

export interface ParityBarOptions extends CompareOutcomesOptions {
  /** Require byte-for-byte reply equality instead of accepting similar replies. */
  requireExactReply?: boolean;
}

export interface ReplyDiff {
  equal: boolean;
  similarity?: number;
  aOnlyLen: number;
  bOnlyLen: number;
}

export interface DownloadsDiff {
  matched: string[];
  aOnly: string[];
  bOnly: string[];
  shaMismatches: Array<{ name: string; aSha: string; bSha: string }>;
}

export interface GateDiff {
  equal: boolean;
  a: GateOutcome | null;
  b: GateOutcome | null;
}

export interface TerminalStatusDiff {
  equal: boolean;
  a: RunnerStatusName;
  b: RunnerStatusName;
}

export interface ParityReport {
  identical: boolean;
  replyDiff: ReplyDiff;
  downloadsDiff: DownloadsDiff;
  gateDiff: GateDiff;
  terminalStatusDiff: TerminalStatusDiff;
  notes: string[];
}

export const DEFAULT_REPLY_SIMILARITY_THRESHOLD = 0.82;

export function compareOutcomes(
  a: EngineOutcome,
  b: EngineOutcome,
  opts: CompareOutcomesOptions = {},
): ParityReport {
  const similarityThreshold = normalizedThreshold(opts.similarityThreshold);
  const replyDiff = compareReplies(a.replyText, b.replyText);
  const { diff: downloadsDiff, notes: downloadNotes } = compareDownloads(a.downloads, b.downloads, a.engine, b.engine);
  const gateDiff = compareGate(a.gate, b.gate);
  const terminalStatusDiff: TerminalStatusDiff = {
    equal: a.status.status === b.status.status,
    a: a.status.status,
    b: b.status.status,
  };

  const notes: string[] = [];
  if (replyDiff.equal) {
    notes.push("reply text is byte-identical");
  } else if (normalizeWhitespace(a.replyText) === normalizeWhitespace(b.replyText)) {
    notes.push("reply text differs byte-for-byte but matches after whitespace normalization");
  } else if ((replyDiff.similarity ?? 0) >= similarityThreshold) {
    notes.push(
      `reply text differs but similarity ${formatRatio(replyDiff.similarity)} is at or above threshold ${formatRatio(
        similarityThreshold,
      )}`,
    );
  } else {
    notes.push(
      `reply text similarity ${formatRatio(replyDiff.similarity)} is below threshold ${formatRatio(similarityThreshold)}`,
    );
  }

  notes.push(...downloadNotes);
  notes.push(gateDiff.equal ? "model-trust gate decisions match" : "model-trust gate decisions differ");
  notes.push(
    terminalStatusDiff.equal
      ? `terminal runner status matches (${terminalStatusDiff.a})`
      : `terminal runner status differs (${a.engine}: ${terminalStatusDiff.a}, ${b.engine}: ${terminalStatusDiff.b})`,
  );

  const identical =
    replyDiff.equal &&
    downloadsEqual(downloadsDiff) &&
    gateDiff.equal &&
    terminalStatusDiff.equal;

  return {
    identical,
    replyDiff,
    downloadsDiff,
    gateDiff,
    terminalStatusDiff,
    notes,
  };
}

export function meetsParityBar(report: ParityReport, opts: ParityBarOptions = {}): boolean {
  const similarityThreshold = normalizedThreshold(opts.similarityThreshold);
  const replyComparable = opts.requireExactReply
    ? report.replyDiff.equal
    : report.replyDiff.equal || (report.replyDiff.similarity ?? 0) >= similarityThreshold;

  return (
    report.terminalStatusDiff.equal &&
    report.gateDiff.equal &&
    downloadsEqual(report.downloadsDiff) &&
    replyComparable
  );
}

export function formatParitySummary(
  a: EngineOutcome,
  b: EngineOutcome,
  report: ParityReport,
  opts: ParityBarOptions = {},
): string {
  const passed = meetsParityBar(report, opts);
  const similarityThreshold = normalizedThreshold(opts.similarityThreshold);
  const lines = [
    `Parity bar: ${passed ? "PASS" : "FAIL"}${opts.requireExactReply ? " (strict reply mode)" : ""}`,
    `Engines: ${a.engine} vs ${b.engine}`,
    `Terminal status: ${report.terminalStatusDiff.a} vs ${report.terminalStatusDiff.b} (${statusWord(
      report.terminalStatusDiff.equal,
    )})`,
    `Gate: ${formatGate(report.gateDiff.a)} vs ${formatGate(report.gateDiff.b)} (${statusWord(report.gateDiff.equal)})`,
    `Downloads: ${report.downloadsDiff.matched.length} matched, ${report.downloadsDiff.aOnly.length} ${a.engine}-only, ${
      report.downloadsDiff.bOnly.length
    } ${b.engine}-only, ${report.downloadsDiff.shaMismatches.length} sha mismatch(es)`,
    `Reply: exact=${report.replyDiff.equal}, similarity=${formatRatio(
      report.replyDiff.similarity,
    )}, threshold=${formatRatio(similarityThreshold)}, changed chars ${a.engine}=${report.replyDiff.aOnlyLen}, ${b.engine}=${
      report.replyDiff.bOnlyLen
    }`,
  ];

  if (report.notes.length > 0) {
    lines.push("Notes:");
    for (const note of report.notes) lines.push(`- ${note}`);
  }
  return lines.join("\n");
}

function compareReplies(a: string, b: string): ReplyDiff {
  const equal = a === b;
  const unmatched = unmatchedLengths(a, b);
  return {
    equal,
    similarity: equal ? 1 : replySimilarity(a, b),
    aOnlyLen: unmatched.aOnlyLen,
    bOnlyLen: unmatched.bOnlyLen,
  };
}

function compareDownloads(
  aDownloads: DownloadFingerprint[],
  bDownloads: DownloadFingerprint[],
  aEngine: ChatGptEngineName,
  bEngine: ChatGptEngineName,
): { diff: DownloadsDiff; notes: string[] } {
  const aMap = downloadMap(aDownloads);
  const bMap = downloadMap(bDownloads);
  const names = [...new Set([...aMap.items.keys(), ...bMap.items.keys()])].sort(localeCompare);
  const matched: string[] = [];
  const aOnly: string[] = [];
  const bOnly: string[] = [];
  const shaMismatches: Array<{ name: string; aSha: string; bSha: string }> = [];

  for (const name of names) {
    const aSha = aMap.items.get(name);
    const bSha = bMap.items.get(name);
    if (aSha === undefined && bSha !== undefined) {
      bOnly.push(name);
    } else if (aSha !== undefined && bSha === undefined) {
      aOnly.push(name);
    } else if (aSha !== undefined && bSha !== undefined && aSha === bSha) {
      matched.push(name);
    } else if (aSha !== undefined && bSha !== undefined) {
      shaMismatches.push({ name, aSha, bSha });
    }
  }

  const notes: string[] = [];
  if (aMap.duplicates.length > 0) {
    notes.push(`${aEngine} outcome has duplicate download name(s): ${aMap.duplicates.join(", ")}`);
  }
  if (bMap.duplicates.length > 0) {
    notes.push(`${bEngine} outcome has duplicate download name(s): ${bMap.duplicates.join(", ")}`);
  }
  if (aOnly.length === 0 && bOnly.length === 0 && shaMismatches.length === 0) {
    notes.push("download fingerprints match by name and sha256");
  } else {
    if (aOnly.length > 0) notes.push(`${aEngine}-only download(s): ${aOnly.join(", ")}`);
    if (bOnly.length > 0) notes.push(`${bEngine}-only download(s): ${bOnly.join(", ")}`);
    if (shaMismatches.length > 0) {
      notes.push(`download sha256 mismatch(es): ${shaMismatches.map((item) => item.name).join(", ")}`);
    }
  }

  return { diff: { matched, aOnly, bOnly, shaMismatches }, notes };
}

function compareGate(a: GateOutcome | undefined, b: GateOutcome | undefined): GateDiff {
  const normalizedA = normalizeGate(a);
  const normalizedB = normalizeGate(b);
  return {
    equal: stableStringify(normalizedA) === stableStringify(normalizedB),
    a: normalizedA,
    b: normalizedB,
  };
}

function normalizeGate(value: GateOutcome | undefined): GateOutcome | null {
  if (value === undefined || value === null) return null;
  const normalized: GateOutcome = {};
  if (value.verdict !== undefined) normalized.verdict = value.verdict;
  if (value.claimed !== undefined) normalized.claimed = value.claimed;
  return Object.keys(normalized).length === 0 ? null : normalized;
}

function downloadsEqual(diff: DownloadsDiff): boolean {
  return diff.aOnly.length === 0 && diff.bOnly.length === 0 && diff.shaMismatches.length === 0;
}

function downloadMap(downloads: DownloadFingerprint[]): { items: Map<string, string>; duplicates: string[] } {
  const items = new Map<string, string>();
  const seen = new Set<string>();
  const duplicates = new Set<string>();
  for (const item of downloads) {
    if (seen.has(item.name)) duplicates.add(item.name);
    seen.add(item.name);
    items.set(item.name, item.sha256);
  }
  return { items, duplicates: [...duplicates].sort(localeCompare) };
}

function replySimilarity(a: string, b: string): number {
  const normalizedA = normalizeWhitespace(a);
  const normalizedB = normalizeWhitespace(b);
  if (normalizedA === normalizedB) return 1;
  if (normalizedA.length === 0 || normalizedB.length === 0) return 0;
  return roundRatio(Math.max(lineBagSimilarity(a, b), bigramDiceSimilarity(normalizedA, normalizedB)));
}

function normalizeWhitespace(value: string): string {
  return value.replace(/\s+/g, " ").trim();
}

function lineBagSimilarity(a: string, b: string): number {
  const aLines = normalizedLines(a);
  const bLines = normalizedLines(b);
  if (aLines.length === 0 || bLines.length === 0) return 0;
  const counts = new Map<string, number>();
  for (const line of aLines) counts.set(line, (counts.get(line) ?? 0) + 1);
  let shared = 0;
  for (const line of bLines) {
    const count = counts.get(line) ?? 0;
    if (count > 0) {
      shared += 1;
      counts.set(line, count - 1);
    }
  }
  return (2 * shared) / (aLines.length + bLines.length);
}

function normalizedLines(value: string): string[] {
  return value
    .split(/\r?\n/u)
    .map((line) => normalizeWhitespace(line))
    .filter((line) => line.length > 0);
}

function bigramDiceSimilarity(a: string, b: string): number {
  if (a === b) return 1;
  if (a.length < 2 || b.length < 2) return a === b ? 1 : 0;
  const aCounts = bigramCounts(a);
  const bCounts = bigramCounts(b);
  let shared = 0;
  for (const [bigram, aCount] of aCounts) {
    shared += Math.min(aCount, bCounts.get(bigram) ?? 0);
  }
  return (2 * shared) / (a.length - 1 + b.length - 1);
}

function bigramCounts(value: string): Map<string, number> {
  const counts = new Map<string, number>();
  for (let index = 0; index < value.length - 1; index += 1) {
    const bigram = value.slice(index, index + 2);
    counts.set(bigram, (counts.get(bigram) ?? 0) + 1);
  }
  return counts;
}

function unmatchedLengths(a: string, b: string): { aOnlyLen: number; bOnlyLen: number } {
  let prefix = 0;
  while (prefix < a.length && prefix < b.length && a[prefix] === b[prefix]) prefix += 1;

  let aEnd = a.length - 1;
  let bEnd = b.length - 1;
  while (aEnd >= prefix && bEnd >= prefix && a[aEnd] === b[bEnd]) {
    aEnd -= 1;
    bEnd -= 1;
  }

  return {
    aOnlyLen: Math.max(0, aEnd - prefix + 1),
    bOnlyLen: Math.max(0, bEnd - prefix + 1),
  };
}

function stableStringify(value: unknown): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map((item) => stableStringify(item)).join(",")}]`;
  const entries = Object.entries(value as Record<string, unknown>)
    .filter(([, item]) => item !== undefined)
    .sort(([left], [right]) => localeCompare(left, right));
  return `{${entries.map(([key, item]) => `${JSON.stringify(key)}:${stableStringify(item)}`).join(",")}}`;
}

function normalizedThreshold(value: number | undefined): number {
  const threshold = value ?? DEFAULT_REPLY_SIMILARITY_THRESHOLD;
  if (!Number.isFinite(threshold) || threshold < 0 || threshold > 1) {
    throw new RangeError(`similarity threshold must be a finite number between 0 and 1; got ${String(value)}`);
  }
  return threshold;
}

function roundRatio(value: number): number {
  return Math.round(value * 10_000) / 10_000;
}

function formatRatio(value: number | undefined): string {
  if (value === undefined) return "n/a";
  return roundRatio(value).toFixed(4);
}

function formatGate(value: GateOutcome | null): string {
  if (value === null) return "none";
  const parts: string[] = [];
  if (value.verdict !== undefined) parts.push(`verdict=${value.verdict}`);
  if (value.claimed !== undefined) parts.push(`claimed=${String(value.claimed)}`);
  return parts.length > 0 ? parts.join("/") : "none";
}

function statusWord(equal: boolean): string {
  return equal ? "equal" : "different";
}

function localeCompare(a: string, b: string): number {
  return a.localeCompare(b, "en");
}
