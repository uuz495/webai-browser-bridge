export type RunnerStatusName =
  | "starting"
  | "waiting_for_extension"
  | "waiting"
  | "running"
  | "uploading"
  | "done"
  | "error"
  | "auth-required"
  | "attempt-error-retry"
  | "deferred";

// "implement" -> expects a downloadable patch manifest and Activity provenance.
// "review"     -> text-only review (no manifest) with the same Activity provenance check.
// "ask"        -> plain Q&A (no manifest) with the same Activity provenance check.
// "investigate"-> read-only Pro analysis. The text result is primary; a downloaded report is an
//                  optional convenience artifact whose SHA-256 is computed locally.
export type ChatGptTaskIntent = "implement" | "review" | "ask" | "investigate";
export type ChatGptResultRole = "final" | "connector-intermediate";
export type ChatGptActivityRequirement = "pro-thinking" | "thinking-evidence" | "not-required";

export interface ChatGptTask {
  provider: "chatgpt" | string;
  prompt: string;
  model?: string;
  model_profile?: string;
  model_regex?: string;
  result_role?: ChatGptResultRole | string;
  activity_requirement?: ChatGptActivityRequirement | string;
  intent?: ChatGptTaskIntent | string;
  mode?: ChatGptTaskIntent | string;
  // Optional CLI-selected ChatGPT Project name or canonical project URL.
  chatgpt_project?: string;
  /** Explicit Developer Mode App required by the daemon. Prompt text is UI syntax only. */
  required_app?: string;
  // Daemon-generated marker parsed from the investigate brief. The extension route uses this
  // exact safe basename to bind the downloaded report to the task.
  required_report_name?: string;
  max_model_retries?: number;
  retry_min_resubmit_seconds?: number;
  model_attempt?: number;
  model_max_attempts?: number;
  retry_mode?: "atlas_mini" | string;
  mini_retry_reconstructable?: boolean;
  global_submit_marker?: string;
  gate_bin?: string;
  attachments?: unknown[];
  // One daemon-issued provenance value per attachment. SubmitTaskRequest exposes no corresponding
  // field, so caller-controlled persistence/follow-up settings cannot promote an attachment.
  attachment_provenance?: unknown[];
  // Daemon-issued local fallback for a saved ChatGPT Files asset. It is not an attachment unless
  // the matching @ activation fails before submit, and callers cannot set it through Core's API.
  saved_file_fallback_attachment?: unknown;
  // Daemon-issued exact ChatGPT Files basename. The runner must not infer a trusted filename from
  // the caller-controlled prompt or accept UI-generated duplicate suffixes.
  saved_file_basename?: unknown;
  zip_attachments?: boolean;
  allow_large_upload?: boolean;
  allow_binary_upload?: boolean;
  allow_secret_like_upload?: boolean;
  secret_detection_enabled?: boolean;
  secret_scan_exempt_browser_profiles?: BrowserSecretScanProfile[];
  allow_browser_scope_downloads?: boolean;
  downloads_dir?: string;
  timeout_minutes?: number;
  extension_claim_timeout_seconds?: number;
  extension_submission_timeout_seconds?: number;
  // Operator-supplied, read-only recovery coordinates for an already-submitted
  // task whose provisional WEB tab did not survive MV3 suspension. These are
  // ignored unless the runner independently proves resumeSubmitted from the
  // prior timeout status and matching claim nonce.
  recovery_conversation_url?: string;
  recovery_user_turn_id?: string;
  think_stall_seconds?: number;
  url?: string;
  cdp_port?: number;
  browser_fallback_cdp_port?: number;
  browser_fallback_start_command?: string;
  browser_open_mode?: "auto" | "cdp_rest" | "atlas_native" | string;
  close_delay_seconds?: number;
  keep_open?: boolean;
  cookie_trim_enabled?: boolean;
  cookie_trim_threshold_bytes?: number;
  // Stage M (multi-turn follow-up). New runs bind the parent's kept-open tab to both the CDP browser
  // instance and target id; the nonce remains a legacy/discovery identity but may disappear when
  // ChatGPT navigates to its canonical /c/ URL. The canonical conversation URL is rechecked before
  // submission. The parent + Rust reaper retain lifecycle ownership.
  // The full secret/upload gate still runs on this run's prompt/attachments (unchanged gate path).
  parent_task_id?: string;
  reuse_tab_nonce?: string;
  // Optional account/profile affinity. Root tasks normally omit these and are assigned by the
  // shared worker pool. Follow-ups inherit the worker from parent_task_id.
  required_extension_worker_id?: string;
  required_chrome_profile_directory?: string;
  reuse_tab_id?: string;
  reuse_browser_instance_id?: string;
  parent_conversation_url?: string;
  parent_conversation_title?: string;
}

export interface BrowserSecretScanProfile {
  name: string;
  cdp_port: number;
  app_path: string;
  user_data_dir: string;
}

// Schema version of the typed retry contract embedded in a terminal-error status.json. Bump this
// whenever the shape/semantics of `RunnerRetryContract` change; the Rust daemon parses the version
// and only honors a version it understands (an unknown/missing version is treated as non-retryable,
// fail-closed). This is the SOLE machine-readable signal the daemon uses to decide retryability —
// it never string-matches the human-readable `error`/`message`.
export const RUNNER_RETRY_SCHEMA_VERSION = 1 as const;

// Typed retry contract. The runner is the only authority on whether a terminal error is safe to
// retry from the daemon: it sets `retryable: true` ONLY when it has PROVEN the failure is pre-submit
// with no active generation AND it has already torn down any owned tab/browser for that attempt.
// `phase` is the coarse lifecycle stage the failure occurred in; `submitted` is whether the prompt
// was ever submitted to the model in this attempt. The daemon re-gates on (phase, submitted) — it
// does NOT trust `retryable` alone — so a runner bug can only ever make the daemon retry LESS, not
// more.
export interface RunnerRetryContract {
  schema_version: number;
  phase: RunnerPhase | string;
  submitted: boolean;
  retryable: boolean;
  runner_pid?: number;
  owned_tab_nonce?: string;
}

// Coarse lifecycle phases for the typed contract. The daemon's conservative allowlist is keyed off
// these names; new pre-submit phases must be added to BOTH this union and the Rust allowlist before
// they can ever be retried.
export type RunnerPhase =
  | "cdp-probe" // CDP endpoint not reachable; no tab opened, nothing submitted.
  | "open-tab" // opening the owned tab via CDP REST; no submitted prompt.
  | "attach" // attaching Playwright to the owned tab; pre-submit.
  | "composer" // waiting for / typing into the composer; pre-submit.
  | "model-select" // selecting the model; pre-submit (handled by runner's own retries).
  | "upload" // uploading attachments; bytes may have left the machine.
  | "submit" // submitting the prompt.
  | "answer-wait" // waiting for the model's answer; generation is in flight.
  | "accept" // post-answer download/manifest/accept handling.
  | "auth" // login/challenge required.
  | "task" // bad task / config; pre-everything.
  | "unknown";

export interface RunnerResultObject {
  filename: string;
  media_type: string;
  size_bytes: number;
  sha256: string;
  assistant_turn_id: string;
  path: string;
}

export interface RunnerAppBindingEvidence {
  schema_version: 1;
  required_app: string;
  requested_apps: [string];
  selected_apps: [string];
  selection_verified: true;
  selection_evidence_sha256: string;
  assistant_turn_id: string;
}

export interface RunnerStatus {
  status: RunnerStatusName;
  updated_at: string;
  out_dir: string;
  reply: string;
  downloads: string[];
  result_objects?: RunnerResultObject[];
  assistant_turn_id?: string;
  app_binding?: RunnerAppBindingEvidence;
  runner_pid: number;
  cleanup_complete?: boolean;
  model?: string;
  requested_model?: string;
  error_kind?: string;
  error?: string;
  message?: string;
  answer_chars?: number;
  keep_open?: boolean;
  conversation_url?: string;
  conversation_title?: string;
  not_before?: string;
  retry_mode?: string;
  next_model_attempt?: number;
  attempt?: number;
  max_attempts?: number;
  reason?: string;
  verdict?: "ok" | "suspect" | "reject" | "intermediate";
  result_role?: ChatGptResultRole;
  activity_verified?: boolean;
  activity_duration_seconds?: number;
  research_result?: "complete" | "incomplete";
  provenance?: "pro_verified" | "xhigh_verified" | "unverified" | "mismatch";
  artifact?: "downloaded" | "reconstructed_from_answer" | "unavailable" | "hash_failed";
  artifact_warning?: string;
  report_sha256?: string;
  conversation_verified?: boolean;
  conversation_verification_label?: string;
  requested_model_profile?: string;
  effective_model_profile?: string;
  model_fallback?: boolean;
  model_fallback_reason?: string;
  route_retry_count?: number;
  route_diagnostic_label?: string;
  execution_phase?: string;
  workflow_schema_version?: number;
  artifacts_verified?: boolean;
  answer_sha256?: string;
  artifact_manifest?: string;
  submitted?: boolean;
  prompt_verified?: boolean;
  submitted_at?: string;
  submission_evidence?: string;
  prompt_sha256?: string;
  prompt_sent?: boolean;
  submitted_user_turn_id?: string;
  conversation_created?: boolean;
  conversation_bound_at?: string;
  conversation_gate?: "not_created" | "claimed_pre_submit" | "prompt_sent" | "conversation_bound" | "terminal_verified";
  conversation_gate_evidence?: string;
  extension_worker_id?: string;
  chrome_profile_directory?: string;
  chatgpt_project_name?: string;
  chatgpt_project_url?: string;
  claimed_at?: string;
  elapsed_s?: number;
  opened_tab_id?: string;
  files?: string[];
  visible_uploads?: string[];
  missing_uploads?: string[];
  composer_upload_names?: string[];
  upload_manifest?: string;
  disclosure?: string;
  uploaded_files?: string[];
  // Typed retry contract; present on terminal-error statuses so the daemon can decide retryability
  // without inspecting human-readable text. Absent on success/non-terminal statuses.
  retry?: RunnerRetryContract;
}

export interface OpenedTabRecord {
  id: string;
  ckpt_nonce: string;
  owner_session_id: string;
  cdp_port: number;
  keep_open: boolean;
  close_delay_seconds: number;
  run_dir: string;
  target_url: string;
  created_at: string;
  browser_instance_id?: string;
  [key: string]: unknown;
}

export type OpenedTabWriteRecord = Omit<OpenedTabRecord, "id"> & { id?: string };

export interface RunnerStartReport {
  pid: number;
  out_dir: string;
  status: string;
}

// Carried alongside a thrown RunnerError so the terminal-error writer can emit the typed retry
// contract. `phase`/`submitted` are filled at the throw site (or defaulted from the error kind).
export interface RunnerErrorContext {
  phase?: RunnerPhase | string;
  submitted?: boolean;
  ownedTabNonce?: string;
}

export class RunnerError extends Error {
  readonly kind: string;
  readonly terminalStatus: "error" | "auth-required";
  // Phase the failure occurred in (coarse lifecycle stage). Used to build the typed retry contract.
  readonly phase: RunnerPhase | string;
  // Whether the prompt was ever submitted to the model in the failing attempt. Defaults from the
  // kind via `phaseImpliesSubmitted`; an explicit value at the throw site overrides it.
  readonly submitted: boolean;
  // Nonce of the owned tab for this attempt, if one was opened (then closed by the runner).
  readonly ownedTabNonce?: string;

  constructor(
    kind: string,
    message: string,
    terminalStatus: "error" | "auth-required" = "error",
    context: RunnerErrorContext = {},
  ) {
    super(message);
    this.name = "RunnerError";
    this.kind = kind;
    this.terminalStatus = terminalStatus;
    this.phase = context.phase ?? phaseForKind(kind);
    this.submitted = context.submitted ?? phaseImpliesSubmitted(this.phase);
    this.ownedTabNonce = context.ownedTabNonce;
  }

  // Build the typed retry contract this error advertises to the daemon. The runner asserts
  // `retryable: true` ONLY for kinds it has proven are pre-submit / no-active-generation AND for
  // which it has already torn down any owned tab. The daemon re-gates on (phase, submitted), so a
  // wrong `retryable` here can only make the daemon retry less, never more.
  retryContract(runnerPid: number): RunnerRetryContract {
    const submitted = this.submitted;
    const retryable = !submitted && RETRYABLE_PRE_SUBMIT_KINDS.has(this.kind);
    return {
      schema_version: RUNNER_RETRY_SCHEMA_VERSION,
      phase: this.phase,
      submitted,
      retryable,
      runner_pid: runnerPid,
      ...(this.ownedTabNonce ? { owned_tab_nonce: this.ownedTabNonce } : {}),
    };
  }
}

// The ONLY error kinds the runner is willing to advertise as daemon-retryable. Each is a proven
// pre-submit failure for which the runner has already closed any owned tab before the error
// surfaces (so no orphan tab / no in-flight generation remains):
//   - cdp-unavailable: CDP endpoint not reachable; no tab opened, nothing submitted.
//   - browser-identity-unavailable: CDP has no stable browser id; no tab opened, nothing submitted.
//   - browser-busy:    shared browser busy during attach; tab opened then closed; pre-submit.
//   - composer-timeout: composer never became usable; tab opened then closed; pre-submit.
//   - composer-input-failed: visible composer could not be focused/filled; nothing submitted.
//   - extension-detached: the MV3 command port detached and task-bound evidence proves no submit.
//   - account-rate-limited: the send click was explicitly rejected and no user turn hydrated.
// Everything else (auth, Activity provenance, upload-*, submit-failed, response/timeout,
// downloads, bad-task) is intentionally absent and therefore non-retryable here. Activity-based
// Pro retries are represented by the durable deferred status instead.
export const RETRYABLE_PRE_SUBMIT_KINDS: ReadonlySet<string> = new Set([
  "cdp-unavailable",
  "browser-identity-unavailable",
  "browser-busy",
  "composer-timeout",
  "composer-input-failed",
  "extension-detached",
  "account-rate-limited",
]);

// Map an error kind to its coarse lifecycle phase when the throw site did not specify one. This is
// a conservative best-effort default; the actual retry decision is governed by submitted + the
// allowlist above, both re-checked by the daemon.
export function phaseForKind(kind: string): RunnerPhase | string {
  switch (kind) {
    case "cdp-unavailable":
    case "browser-identity-unavailable":
      return "cdp-probe";
    case "browser-busy":
      return "attach";
    case "composer-timeout":
    case "composer-input-failed":
    case "extension-detached":
    case "account-rate-limited":
      return "composer";
    case "model-picker-failed":
    case "model-selection-failed":
    case "model-unavailable":
      return "model-select";
    case "upload-failed":
    case "upload-timeout":
    case "upload-zip-failed":
    case "upload-exfil-blocked":
    case "temp-chat-skip-invalid":
      return "upload";
    case "composer-submit-failed":
      return "submit";
    case "chatgpt-response-error":
    case "timeout":
      return "answer-wait";
    case "pro-activity-reject":
    case "pro-model-reject":
    case "pro-duration-reject":
    case "downloads-error":
      return "accept";
    case "auth-required":
      return "auth";
    case "bad-task":
      return "task";
    default:
      return "unknown";
  }
}

// Whether reaching a given phase implies the prompt was already submitted to the model. Used as the
// default `submitted` when a throw site does not state it explicitly. Pre-submit phases are false;
// `submit`/`answer-wait`/`accept` are true (the prompt has left the composer).
export function phaseImpliesSubmitted(phase: RunnerPhase | string): boolean {
  return phase === "submit" || phase === "answer-wait" || phase === "accept";
}

export function asPositiveInteger(value: unknown, fallback: number): number {
  const parsed = typeof value === "number" ? value : Number(value);
  return Number.isInteger(parsed) && parsed > 0 ? parsed : fallback;
}

export function asBoolean(value: unknown, fallback: boolean): boolean {
  if (typeof value === "boolean") return value;
  if (typeof value === "string") {
    const normalized = value.trim().toLowerCase();
    if (["1", "true", "yes", "y", "on"].includes(normalized)) return true;
    if (["0", "false", "no", "n", "off"].includes(normalized)) return false;
  }
  return fallback;
}
