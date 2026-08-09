export const FALSE_GENERATING_FINALIZE_GRACE_S = 4;

export interface DomAnswerSnapshot {
  error?: unknown;
  has_stop?: unknown;
  assistant_after_count?: unknown;
  assistant_count?: unknown;
  composer_enabled?: unknown;
  send_ready?: unknown;
  download_control_count?: unknown;
}

export interface EffectiveGenerationStateInput {
  generating_signal: boolean;
  dom_complete: boolean;
  answer_chars: number;
  stable_polls_seen: number;
  stable_polls_required: number;
  mismatch_seconds: number;
  false_signal_grace_s?: number;
}

export interface EffectiveGenerationStateResult {
  generating: boolean;
  overrode_false_generating: boolean;
  selector_dom_mismatch: boolean;
  mismatch_seconds: number;
}

export interface ThinkingStallInput {
  generating: boolean;
  composer_enabled: boolean;
  stall_elapsed: boolean;
  reasks_used: number;
  max_reasks: number;
  deadline_remaining: number;
  interaction_failed?: boolean;
}

export type ThinkingStallAction = "wait" | "defer" | "reask" | "exhausted" | "timeout";

const PURE_ERROR_PHRASES = new Set([
  "something went wrong",
  "something went wrong, please try again",
  "something went wrong while generating the response",
  "a network error occurred",
  "network error occurred",
  "error in moderation",
  "please try again later",
  "please check your connection and try again",
  "please check your connection",
]);

const ERROR_RETRY_TAILS = new Set(["please try again", "please try again later", "try again", "try again later", "retry"]);

// Known ChatGPT error banners render as multi-sentence text whose clauses include
// a help-center URL (e.g. "...contact us through our help center at help.openai.com."),
// so the URL periods fragment the clause list and the every-clause rule below misses
// them. We treat an answer as a pure error when its FIRST clause is EXACTLY one of these
// openers (equality, not prefix) and the whole answer is short — so a real answer that
// merely BEGINS with these words ("Error in moderation handling is …") is NOT misclassified.
const ERROR_BANNER_OPENERS = [
  "a network error occurred",
  "network error occurred",
  "something went wrong",
  "error in moderation",
];
const ERROR_BANNER_MAX_LEN = 320;

export function domIndicatesAnswerComplete(snapshot: DomAnswerSnapshot, beforeAssistantCount = 0): boolean {
  if (!snapshot || typeof snapshot !== "object" || snapshot.error) return false;
  if (Boolean(snapshot.has_stop)) return false;

  let after = toInt(snapshot.assistant_after_count, 0);
  if (after <= 0) {
    after = Math.max(0, toInt(snapshot.assistant_count, 0) - toInt(beforeAssistantCount, 0));
  }
  if (after <= 0) return false;

  return Boolean(
    snapshot.composer_enabled || snapshot.send_ready || toInt(snapshot.download_control_count, 0) > 0,
  );
}

export function effectiveGenerationState(input: EffectiveGenerationStateInput): EffectiveGenerationStateResult {
  const stableSeen = toInt(input.stable_polls_seen, 0);
  const stableRequired = Math.max(1, toInt(input.stable_polls_required, 1));
  const mismatch = Math.max(0, toFiniteNumber(input.mismatch_seconds, 0));
  const grace = Math.max(0, toFiniteNumber(input.false_signal_grace_s, FALSE_GENERATING_FINALIZE_GRACE_S));
  const enoughStable = stableSeen >= stableRequired;
  const canOverride = Boolean(
    input.generating_signal &&
      input.dom_complete &&
      toInt(input.answer_chars, 0) > 0 &&
      enoughStable &&
      mismatch >= grace,
  );

  return {
    generating: canOverride ? false : Boolean(input.generating_signal),
    overrode_false_generating: canOverride,
    selector_dom_mismatch: Boolean(input.generating_signal && input.dom_complete),
    mismatch_seconds: mismatch,
  };
}

export function decideThinkingStallAction(input: ThinkingStallInput): ThinkingStallAction {
  const remaining = toFiniteNumber(input.deadline_remaining, 0);
  if (remaining <= 0) return "timeout";
  if (input.interaction_failed) return "defer";
  if (!input.stall_elapsed) return "wait";
  if (input.generating || !input.composer_enabled) return "defer";

  const used = Math.max(0, toInt(input.reasks_used, 0));
  const maxAllowed = Math.max(0, toInt(input.max_reasks, 0));
  if (used >= maxAllowed) return "exhausted";
  return "reask";
}

export function looksLikePureError(text: string): boolean {
  const normalized = normalizeErrorText(text);
  if (!normalized) return false;
  if (PURE_ERROR_PHRASES.has(normalized)) return true;

  const clauses = normalized
    .split(/[.!?]+/)
    .map((clause) => clause.trim())
    .filter(Boolean);

  // Banner: a short answer whose FIRST clause is EXACTLY a known opener (later clauses may be a
  // help-center URL that fragments the all-clause rule). Equality, not startsWith, so a real answer
  // that merely begins with these words is not misclassified.
  if (
    normalized.length <= ERROR_BANNER_MAX_LEN &&
    clauses.length > 0 &&
    ERROR_BANNER_OPENERS.includes(clauses[0])
  ) {
    return true;
  }

  if (clauses.length <= 1) return false;
  return clauses.every((clause) => PURE_ERROR_PHRASES.has(clause) || ERROR_RETRY_TAILS.has(clause));
}

function normalizeErrorText(text: string): string {
  return (text || "").toLowerCase().split(/\s+/).join(" ").trim().replace(/^[ .!?]+|[ .!?]+$/g, "");
}

function toInt(value: unknown, fallback: number): number {
  const parsed = typeof value === "number" ? value : Number(value);
  return Number.isFinite(parsed) ? Math.trunc(parsed) : fallback;
}

function toFiniteNumber(value: unknown, fallback: number): number {
  const parsed = typeof value === "number" ? value : Number(value);
  return Number.isFinite(parsed) ? parsed : fallback;
}
