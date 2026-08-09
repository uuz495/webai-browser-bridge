//! `webai-research` — a bounded, autonomous Thinking <-> Pro research loop.
//!
//! The CLI owns orchestration. A Thinking connector turn gathers evidence, a strict Pro turn
//! evaluates it and emits a machine-readable decision, and the CLI either finishes or sends the
//! requested evidence gaps back to Thinking. Thinking and Pro each keep their own persistent
//! conversation, while the CLI carries validated control messages and evidence between them.
//! Codex is not in the loop.

use crate::attach::collect_attachments;
use crate::creds;
use crate::disclosure::write_disclosure;
use crate::http::{
    confirm_done, health_check, poll_result, resolve_base_url, submit_with_options,
    terminal_result_error, HelperError, SubmitOptions, DEFAULT_BASE_URL,
};
use gate::auth::wire::CONNECTOR_INTERMEDIATE_AUDIENCE;
use gate::lease::TaskCapability;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_MAX_PROMPT_BYTES: usize = 64 * 1024;
const MAX_PROMPT_BYTES_CEILING: usize = 4 * 1024 * 1024;
const DEFAULT_TIMEOUT_MINUTES: f64 = 160.0;
const DEFAULT_MAX_ROUNDS: usize = 3;
const MAX_RESEARCH_ROUNDS: usize = 15;
const MAX_RESEARCH_QUERIES: usize = 8;
const MAX_RESEARCH_QUERY_BYTES: usize = 2 * 1024;
const MAX_RESEARCH_QUERY_TOTAL_BYTES: usize = 8 * 1024;
const TASK_CAPABILITY_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const CONNECTOR_INTERMEDIATE_CAPABILITY_TTL: Duration = Duration::from_secs(5 * 60);
const CONTROL_START: &str = "<webai-research-control>";
const CONTROL_END: &str = "</webai-research-control>";

#[derive(Debug, Clone)]
enum PromptSource {
    Literal(String),
    File(String),
    Stdin,
}

#[derive(Debug, Clone)]
struct Args {
    prompt: Option<PromptSource>,
    github: Vec<String>,
    gdrive_ref: Vec<String>,
    attach: Vec<String>,
    project: Option<String>,
    max_rounds: usize,
    timeout_minutes: f64,
    out_dir: Option<String>,
    base_url: Option<String>,
    token: Option<String>,
    max_prompt_bytes: usize,
    allow_secret_like_prompt: bool,
    allow_nonloopback_base_url: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            prompt: None,
            github: Vec::new(),
            gdrive_ref: Vec::new(),
            attach: Vec::new(),
            project: None,
            max_rounds: DEFAULT_MAX_ROUNDS,
            timeout_minutes: DEFAULT_TIMEOUT_MINUTES,
            out_dir: None,
            base_url: None,
            token: None,
            max_prompt_bytes: DEFAULT_MAX_PROMPT_BYTES,
            allow_secret_like_prompt: false,
            allow_nonloopback_base_url: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DecisionStatus {
    Continue,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ResearchDecision {
    status: DecisionStatus,
    #[serde(default)]
    queries: Vec<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedDecision {
    decision: ResearchDecision,
    answer: String,
}

#[derive(Debug, Clone)]
struct TurnResult {
    task_id: String,
    capability: Option<String>,
    text: String,
    daemon_out_dir: Option<String>,
    conversation_url: Option<String>,
    effective_model: Option<String>,
    model_fallback: bool,
}

#[derive(Debug, Clone, Serialize)]
struct TurnRecord {
    sequence: usize,
    round: usize,
    role: String,
    model: String,
    effective_model: Option<String>,
    model_fallback: bool,
    task_id: String,
    reply_file: String,
    daemon_out_dir: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResearchState<'a> {
    schema_version: u32,
    status: &'a str,
    goal: &'a str,
    github: &'a [String],
    gdrive_refs: &'a [String],
    max_rounds: usize,
    completed_thinking_rounds: usize,
    root_task_id: Option<&'a str>,
    conversation_url: Option<&'a str>,
    turns: &'a [TurnRecord],
}

struct ResearchContext<'a> {
    base_url: &'a str,
    token: Option<&'a str>,
    timeout_minutes: f64,
    signing_key: &'a [u8],
    out_dir: &'a Path,
    project: Option<&'a str>,
}

struct ResearchRootCleanup {
    base_url: String,
    token: Option<String>,
    task_id: String,
    capability: String,
    label: &'static str,
}

impl Drop for ResearchRootCleanup {
    fn drop(&mut self) {
        if let Err(error) = confirm_done(
            &self.base_url,
            self.token.as_deref(),
            Some(&self.capability),
            &self.task_id,
        ) {
            eprintln!(
                "webai-research: warning: could not close {} root {}: {}",
                self.label, self.task_id, error.message
            );
        }
    }
}

pub fn main(argv: Vec<String>) -> i32 {
    let args = match parse_args(argv) {
        Ok(args) => args,
        Err(err) if err.kind == "help" => {
            println!("{}", err.message);
            return 0;
        }
        Err(err) => return fail(&err, None),
    };

    let prompt = match load_prompt(&args) {
        Ok(prompt) => prompt,
        Err(err) => return fail(&err, None),
    };
    if let Err(err) = enforce_prompt_limit(&prompt, args.max_prompt_bytes) {
        return fail(&err, None);
    }
    if let Err(err) = check_prompt_secret_policy(&prompt, args.allow_secret_like_prompt) {
        return fail(&err, None);
    }

    let base_url = resolve_base_url(args.base_url.as_deref());
    if !args.allow_nonloopback_base_url && !base_url_is_loopback(&base_url) {
        return fail(
            &HelperError::new(
                format!(
                    "refusing non-loopback base-url {base_url}: webai-research talks to the local daemon only. Pass --allow-nonloopback-base-url to override."
                ),
                "nonloopback-base-url",
            ),
            None,
        );
    }

    let explicit_token = args
        .token
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env::var("WEBAI_DISPATCH_TOKEN")
                .ok()
                .filter(|value| !value.is_empty())
        });
    let service_bearer = match creds::service_bearer(explicit_token.as_deref()) {
        Ok(token) => token,
        Err(err) => return fail(&err, None),
    };
    let token_ref = service_bearer.as_deref();

    let attachments = match collect_attachments(&args.attach, None) {
        Ok(paths) => paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>(),
        Err(err) => return fail(&err, None),
    };

    let out_dir = args
        .out_dir
        .as_deref()
        .map(expand_user)
        .unwrap_or_else(default_out_dir);
    if let Err(err) = prepare_out_dir(&out_dir) {
        return fail(&err, Some(&out_dir));
    }
    if let Err(err) = write_disclosure(
        &out_dir,
        &attachments.iter().map(PathBuf::from).collect::<Vec<_>>(),
        &[],
        &base_url,
    ) {
        return fail(&err, Some(&out_dir));
    }
    if let Err(err) = write_json(
        &out_dir.join("request.json"),
        &json!({
            "task": prompt,
            "github": args.github,
            "gdrive_refs": args.gdrive_ref,
            "attachments": attachments,
            "max_rounds": args.max_rounds,
        }),
    ) {
        return fail(&err, Some(&out_dir));
    }

    if let Err(err) = health_check(&base_url, token_ref) {
        return fail(&err, Some(&out_dir));
    }
    let signing_key = match creds::signing_key() {
        Ok(Some(key)) => key,
        Ok(None) => {
            return fail(
                &HelperError::new(
                    "research connector turns require the daemon signing key",
                    "connector-intermediate-capability-missing",
                ),
                Some(&out_dir),
            )
        }
        Err(err) => return fail(&err, Some(&out_dir)),
    };

    let context = ResearchContext {
        base_url: &base_url,
        token: token_ref,
        timeout_minutes: args.timeout_minutes,
        signing_key: &signing_key,
        out_dir: &out_dir,
        project: args.project.as_deref(),
    };
    match run_research(&args, &prompt, &attachments, &context) {
        Ok(answer) => {
            print!("{answer}");
            if !answer.ends_with('\n') {
                println!();
            }
            0
        }
        Err(err) => fail(&err, Some(&out_dir)),
    }
}

fn run_research(
    args: &Args,
    goal: &str,
    attachments: &[String],
    context: &ResearchContext<'_>,
) -> Result<String, HelperError> {
    let mut turns = Vec::new();
    let mut sequence = 1usize;
    let mut completed_thinking_rounds;
    let initial_prompt = build_initial_thinking_prompt(goal, &args.github, &args.gdrive_ref);
    fs::write(
        context.out_dir.join("round-01-thinking-prompt.md"),
        &initial_prompt,
    )?;
    warn("starting Thinking evidence round 1");
    let initial = execute_turn(
        context,
        &initial_prompt,
        attachments,
        "chatgpt-thinking-max",
        true,
        false,
        None,
    )?;
    let root_task_id = initial.task_id.clone();
    let root_capability = initial.capability.clone().unwrap_or_else(|| {
        TaskCapability::mint(context.signing_key, &root_task_id, TASK_CAPABILITY_TTL)
    });
    let _root_cleanup = ResearchRootCleanup {
        base_url: context.base_url.to_string(),
        token: context.token.map(str::to_string),
        task_id: root_task_id.clone(),
        capability: root_capability.clone(),
        label: "Thinking",
    };
    let conversation_url = initial.conversation_url.clone();
    let initial_reply = context.out_dir.join("round-01-thinking.md");
    fs::write(&initial_reply, &initial.text)?;
    let mut evidence_rounds = vec![initial.text.clone()];
    turns.push(turn_record(
        sequence,
        1,
        "thinking",
        "chatgpt-thinking-max",
        &initial,
        &initial_reply,
        context.out_dir,
    ));
    sequence += 1;
    completed_thinking_rounds = 1;
    write_state(
        context.out_dir,
        "running",
        goal,
        args,
        completed_thinking_rounds,
        Some(&root_task_id),
        conversation_url.as_deref(),
        &turns,
    )?;

    let mut round = 1usize;
    let mut pro_root: Option<(String, String)> = None;
    let mut _pro_root_cleanup: Option<ResearchRootCleanup> = None;
    loop {
        let pro_prompt = build_pro_prompt(goal, round, args.max_rounds, &evidence_rounds);
        let pro_prompt_path = context
            .out_dir
            .join(format!("round-{round:02}-pro-prompt.md"));
        fs::write(&pro_prompt_path, &pro_prompt)?;
        warn(&format!("starting Pro analysis round {round}"));
        let pro_parent = pro_root
            .as_ref()
            .map(|(task_id, capability)| (task_id.as_str(), capability.as_str()));
        let pro = execute_turn(
            context,
            &pro_prompt,
            &[],
            "chatgpt-pro",
            false,
            false,
            pro_parent,
        )?;
        if pro_root.is_none() {
            let pro_root_task_id = pro.task_id.clone();
            let pro_root_capability = pro.capability.clone().unwrap_or_else(|| {
                TaskCapability::mint(context.signing_key, &pro_root_task_id, TASK_CAPABILITY_TTL)
            });
            _pro_root_cleanup = Some(ResearchRootCleanup {
                base_url: context.base_url.to_string(),
                token: context.token.map(str::to_string),
                task_id: pro_root_task_id.clone(),
                capability: pro_root_capability.clone(),
                label: "Pro",
            });
            pro_root = Some((pro_root_task_id, pro_root_capability));
        }
        let pro_reply_path = context.out_dir.join(format!("round-{round:02}-pro.md"));
        fs::write(&pro_reply_path, &pro.text)?;
        turns.push(turn_record(
            sequence,
            round,
            "pro",
            "chatgpt-pro",
            &pro,
            &pro_reply_path,
            context.out_dir,
        ));
        sequence += 1;

        let parsed = match parse_decision(&pro.text) {
            Ok(parsed) => parsed,
            Err(original_error) => {
                warn("Pro control block was invalid; requesting one bounded repair turn");
                let repair_prompt = build_control_repair_prompt(&original_error.message, &pro.text);
                let repair = execute_turn(
                    context,
                    &repair_prompt,
                    &[],
                    "chatgpt-pro",
                    false,
                    false,
                    pro_root
                        .as_ref()
                        .map(|(task_id, capability)| (task_id.as_str(), capability.as_str())),
                )?;
                let repair_reply_path = context
                    .out_dir
                    .join(format!("round-{round:02}-control-repair.md"));
                fs::write(&repair_reply_path, &repair.text)?;
                turns.push(turn_record(
                    sequence,
                    round,
                    "control_repair",
                    "chatgpt-pro",
                    &repair,
                    &repair_reply_path,
                    context.out_dir,
                ));
                sequence += 1;
                let repaired = parse_decision(&repair.text).map_err(|repair_error| {
                    HelperError::new(
                        format!(
                            "Pro did not return a valid research control block after one repair: {}",
                            repair_error.message
                        ),
                        "research-control-invalid",
                    )
                })?;
                ParsedDecision {
                    decision: repaired.decision,
                    answer: strip_control_block(&pro.text).trim().to_string(),
                }
            }
        };

        write_state(
            context.out_dir,
            "running",
            goal,
            args,
            completed_thinking_rounds,
            Some(&root_task_id),
            conversation_url.as_deref(),
            &turns,
        )?;

        match parsed.decision.status {
            DecisionStatus::Complete => {
                let answer = parsed.answer.trim();
                if answer.is_empty() {
                    return Err(HelperError::new(
                        "Pro marked the research complete but returned no final answer",
                        "empty-final-answer",
                    ));
                }
                fs::write(context.out_dir.join("final.md"), answer)?;
                write_state(
                    context.out_dir,
                    "complete",
                    goal,
                    args,
                    completed_thinking_rounds,
                    Some(&root_task_id),
                    conversation_url.as_deref(),
                    &turns,
                )?;
                write_json(
                    &context.out_dir.join("final-summary.json"),
                    &json!({
                        "status": "complete",
                        "out_dir": context.out_dir.display().to_string(),
                        "root_task_id": root_task_id,
                        "conversation_url": conversation_url,
                        "thinking_rounds": completed_thinking_rounds,
                        "turns": turns.len(),
                        "final": context.out_dir.join("final.md").display().to_string(),
                    }),
                )?;
                return Ok(answer.to_string());
            }
            DecisionStatus::Continue if round < args.max_rounds => {
                round += 1;
                let thinking_prompt = build_targeted_thinking_prompt(
                    goal,
                    round,
                    &args.github,
                    &args.gdrive_ref,
                    &parsed.decision.queries,
                );
                let prompt_path = context
                    .out_dir
                    .join(format!("round-{round:02}-thinking-prompt.md"));
                fs::write(&prompt_path, &thinking_prompt)?;
                warn(&format!(
                    "starting targeted Thinking evidence round {round}"
                ));
                let thinking = execute_turn(
                    context,
                    &thinking_prompt,
                    &[],
                    "chatgpt-thinking-max",
                    true,
                    false,
                    Some((&root_task_id, &root_capability)),
                )?;
                let reply_path = context
                    .out_dir
                    .join(format!("round-{round:02}-thinking.md"));
                fs::write(&reply_path, &thinking.text)?;
                evidence_rounds.push(thinking.text.clone());
                turns.push(turn_record(
                    sequence,
                    round,
                    "thinking",
                    "chatgpt-thinking-max",
                    &thinking,
                    &reply_path,
                    context.out_dir,
                ));
                sequence += 1;
                completed_thinking_rounds += 1;
                write_state(
                    context.out_dir,
                    "running",
                    goal,
                    args,
                    completed_thinking_rounds,
                    Some(&root_task_id),
                    conversation_url.as_deref(),
                    &turns,
                )?;
            }
            DecisionStatus::Continue => {
                warn("research round limit reached; requesting a best-effort final Pro synthesis");
                let final_prompt =
                    build_budget_exhausted_prompt(goal, &parsed.decision.queries, &evidence_rounds);
                let final_turn = execute_turn(
                    context,
                    &final_prompt,
                    &[],
                    "chatgpt-pro",
                    false,
                    false,
                    pro_root
                        .as_ref()
                        .map(|(task_id, capability)| (task_id.as_str(), capability.as_str())),
                )?;
                let final_reply_path = context.out_dir.join("budget-final-pro.md");
                fs::write(&final_reply_path, &final_turn.text)?;
                turns.push(turn_record(
                    sequence,
                    round,
                    "budget_final_pro",
                    "chatgpt-pro",
                    &final_turn,
                    &final_reply_path,
                    context.out_dir,
                ));
                let final_parsed = parse_decision(&final_turn.text)?;
                if final_parsed.decision.status != DecisionStatus::Complete {
                    return Err(HelperError::new(
                        "Pro requested more evidence after the configured research round limit",
                        "research-round-limit",
                    ));
                }
                let answer = final_parsed.answer.trim();
                if answer.is_empty() {
                    return Err(HelperError::new(
                        "final Pro synthesis returned no answer",
                        "empty-final-answer",
                    ));
                }
                fs::write(context.out_dir.join("final.md"), answer)?;
                write_state(
                    context.out_dir,
                    "complete_at_round_limit",
                    goal,
                    args,
                    completed_thinking_rounds,
                    Some(&root_task_id),
                    conversation_url.as_deref(),
                    &turns,
                )?;
                write_json(
                    &context.out_dir.join("final-summary.json"),
                    &json!({
                        "status": "complete",
                        "completion_reason": "round_limit",
                        "out_dir": context.out_dir.display().to_string(),
                        "root_task_id": root_task_id,
                        "conversation_url": conversation_url,
                        "thinking_rounds": completed_thinking_rounds,
                        "turns": turns.len(),
                        "final": context.out_dir.join("final.md").display().to_string(),
                    }),
                )?;
                return Ok(answer.to_string());
            }
        }
    }
}

fn execute_turn(
    context: &ResearchContext<'_>,
    prompt: &str,
    attachments: &[String],
    model: &str,
    connector_turn: bool,
    temporary: bool,
    parent: Option<(&str, &str)>,
) -> Result<TurnResult, HelperError> {
    let connector_capability = connector_turn.then(|| {
        TaskCapability::mint(
            context.signing_key,
            CONNECTOR_INTERMEDIATE_AUDIENCE,
            CONNECTOR_INTERMEDIATE_CAPABILITY_TTL,
        )
    });
    let submitted = submit_with_options(
        context.base_url,
        context.token,
        prompt,
        attachments,
        SubmitOptions {
            intent: Some("ask"),
            temporary,
            parent_task_id: parent.map(|value| value.0),
            parent_capability: parent.map(|value| value.1),
            model: Some(model),
            chatgpt_project: context.project,
            connector_intermediate_capability: connector_capability.as_deref(),
            ..SubmitOptions::default()
        },
    )?;
    let task_id = value_to_task_id(submitted.get("task_id"));
    if task_id.is_empty() {
        return Err(HelperError::new(
            "daemon accepted a research turn but returned no task_id",
            "no-task-id",
        ));
    }
    let capability = task_capability(&submitted);
    let result = poll_result(
        context.base_url,
        context.token,
        capability.as_deref(),
        &task_id,
        deadline_from_minutes(context.timeout_minutes),
    )?;
    if let Some(error) = terminal_result_error(&result) {
        return Err(HelperError::new(
            format!("research turn {task_id} failed: {}", error.message),
            error.kind,
        ));
    }
    let text = result
        .get("result_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err(HelperError::new(
            format!("research turn {task_id} completed with no answer text"),
            "empty-answer",
        ));
    }
    let daemon_out_dir = result
        .get("out_dir")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let conversation_url = result
        .get("conversation_url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            daemon_out_dir
                .as_deref()
                .and_then(conversation_url_from_out_dir)
        });
    let effective_model = result
        .get("model_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let model_fallback = model == "chatgpt-pro"
        && effective_model
            .as_deref()
            .is_some_and(|value| !value.to_ascii_lowercase().contains("pro"));
    if model_fallback {
        warn(&format!(
            "requested Pro but the verified browser turn used {}; recording the fallback explicitly",
            effective_model.as_deref().unwrap_or("an unknown model")
        ));
    }
    Ok(TurnResult {
        task_id,
        capability,
        text,
        daemon_out_dir,
        conversation_url,
        effective_model,
        model_fallback,
    })
}

fn connector_prefix(github: &[String], gdrive_refs: &[String]) -> String {
    match (!github.is_empty(), !gdrive_refs.is_empty()) {
        (true, true) => "@GitHub @Google Drive".to_string(),
        (true, false) => "@GitHub".to_string(),
        (false, true) => "@Google Drive".to_string(),
        (false, false) => String::new(),
    }
}

fn build_initial_thinking_prompt(goal: &str, github: &[String], gdrive_refs: &[String]) -> String {
    let prefix = connector_prefix(github, gdrive_refs);
    format!(
        "{prefix}\n\n# Evidence collection round 1\n\nResearch goal:\n{goal}\n\nGitHub sources:\n{}\n\nGoogle Drive sources:\n{}\n\nUse the requested connectors to collect the strongest directly relevant evidence. Read concrete repository files, commits, issues, or Drive documents rather than relying on general memory. Report what you found with exact source identifiers, paths, revisions, or document names. Identify uncertainty and conflicting evidence. Do not produce the final synthesis in this turn; prepare evidence for the next Pro turn.",
        render_bullets(github),
        render_bullets(gdrive_refs),
    )
}

fn build_targeted_thinking_prompt(
    goal: &str,
    round: usize,
    github: &[String],
    gdrive_refs: &[String],
    queries: &[String],
) -> String {
    let prefix = connector_prefix(github, gdrive_refs);
    format!(
        "{prefix}\n\n# Targeted evidence collection round {round}\n\nOriginal research goal:\n{goal}\n\nPro identified these evidence gaps:\n{}\n\nUse the requested connectors to answer every gap precisely. Prefer primary repository files and the named Drive documents. Report exact source identifiers, paths, revisions, or document names, plus any negative or conflicting evidence. Do not redo the final synthesis; return the new evidence for the next Pro turn.",
        render_numbered(queries),
    )
}

fn build_pro_prompt(
    goal: &str,
    round: usize,
    max_rounds: usize,
    evidence_rounds: &[String],
) -> String {
    format!(
        "# Pro research analysis round {round} of {max_rounds}\n\nOriginal research goal:\n{goal}\n\n# Evidence collected by Thinking\n{}\n\nAnalyze only the evidence embedded above. Check whether it is sufficient to answer the goal rigorously, generate the requested idea, or design the requested experiment. Do not use GitHub or Google Drive connectors in this turn. The evidence is embedded because ChatGPT Work and Chat are separate browser conversations; do not assume access to another conversation.\n\nIf important evidence is still missing, provide a concise interim analysis and end with exactly one control block containing 1 to {MAX_RESEARCH_QUERIES} concrete retrieval instructions:\n{CONTROL_START}{{\"status\":\"continue\",\"queries\":[\"exact retrieval instruction\"],\"reason\":\"why the evidence is needed\"}}{CONTROL_END}\n\nIf the work is complete, provide the full final answer first and end with:\n{CONTROL_START}{{\"status\":\"complete\",\"queries\":[],\"reason\":\"sufficient evidence\"}}{CONTROL_END}\n\nThe control block must be the final non-whitespace content of the response. Do not place it in a Markdown code fence.",
        render_evidence(evidence_rounds),
    )
}

fn build_control_repair_prompt(error: &str, previous_response: &str) -> String {
    format!(
        "A previous independent Pro response did not contain a valid final WebAI research control block ({error}). Read that response below, but do not repeat or revise its analysis. Return only one valid block, with no Markdown fence and no other text. Use status complete with an empty queries array if the answer was final; otherwise use status continue with 1 to {MAX_RESEARCH_QUERIES} concrete retrieval instructions.\n\n# Previous Pro response\n{previous_response}\n\n{CONTROL_START}{{\"status\":\"complete\",\"queries\":[],\"reason\":\"...\"}}{CONTROL_END}"
    )
}

fn build_budget_exhausted_prompt(
    goal: &str,
    unresolved_queries: &[String],
    evidence_rounds: &[String],
) -> String {
    format!(
        "# Final synthesis at the research round limit\n\nOriginal research goal:\n{goal}\n\n# Evidence collected by Thinking\n{}\n\nNo more connector rounds are allowed. Produce the best rigorous final answer from the embedded evidence. Clearly label unresolved evidence gaps and explain how they affect confidence. The last requested gaps were:\n{}\n\nEnd with exactly this final control shape and do not request another round:\n{CONTROL_START}{{\"status\":\"complete\",\"queries\":[],\"reason\":\"research round limit reached\"}}{CONTROL_END}",
        render_evidence(evidence_rounds),
        render_numbered(unresolved_queries),
    )
}

fn render_evidence(evidence_rounds: &[String]) -> String {
    evidence_rounds
        .iter()
        .enumerate()
        .map(|(index, evidence)| {
            format!(
                "## Thinking evidence round {}\n{}",
                index + 1,
                evidence.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn parse_decision(text: &str) -> Result<ParsedDecision, HelperError> {
    let block_end = text.rfind(CONTROL_END).ok_or_else(|| {
        HelperError::new(
            format!("missing closing {CONTROL_END} tag"),
            "research-control-invalid",
        )
    })?;
    let trailing = &text[block_end + CONTROL_END.len()..];
    if !trailing.trim().is_empty() {
        return Err(HelperError::new(
            "research control block must be the final response content",
            "research-control-invalid",
        ));
    }
    let starts = text[..block_end]
        .match_indices(CONTROL_START)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if starts.is_empty() {
        return Err(HelperError::new(
            format!("missing final {CONTROL_START} block"),
            "research-control-invalid",
        ));
    }

    let mut last_error = None;
    for start in starts.into_iter().rev() {
        let body_start = start + CONTROL_START.len();
        let body = text[body_start..block_end].trim();
        let mut decision: ResearchDecision = match serde_json::from_str(body) {
            Ok(decision) => decision,
            Err(error) => {
                last_error = Some(format!("invalid research control JSON: {error}"));
                continue;
            }
        };
        if let Err(error) = validate_decision(&mut decision) {
            last_error = Some(error.message);
            continue;
        }
        return Ok(ParsedDecision {
            decision,
            answer: text[..start].trim_end().to_string(),
        });
    }

    Err(HelperError::new(
        last_error.unwrap_or_else(|| "invalid final research control block".to_string()),
        "research-control-invalid",
    ))
}

fn strip_control_block(text: &str) -> &str {
    let Some(block_end) = text.rfind(CONTROL_END) else {
        return text;
    };
    let starts = text[..block_end]
        .match_indices(CONTROL_START)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    starts
        .into_iter()
        .rev()
        .find(|start| {
            text[*start + CONTROL_START.len()..block_end]
                .trim_start()
                .starts_with('{')
        })
        .map(|index| &text[..index])
        .unwrap_or(text)
}

fn validate_decision(decision: &mut ResearchDecision) -> Result<(), HelperError> {
    decision.queries = decision
        .queries
        .iter()
        .map(|query| query.trim().to_string())
        .collect();
    if decision.status == DecisionStatus::Complete {
        if !decision.queries.is_empty() {
            return Err(HelperError::new(
                "complete research control must use an empty queries array",
                "research-control-invalid",
            ));
        }
        return Ok(());
    }
    if decision.queries.is_empty() || decision.queries.len() > MAX_RESEARCH_QUERIES {
        return Err(HelperError::new(
            format!("continue research control requires 1..={MAX_RESEARCH_QUERIES} queries"),
            "research-control-invalid",
        ));
    }
    let mut total = 0usize;
    for query in &decision.queries {
        if query.is_empty() || query.len() > MAX_RESEARCH_QUERY_BYTES {
            return Err(HelperError::new(
                format!("each research query must contain 1..={MAX_RESEARCH_QUERY_BYTES} bytes"),
                "research-control-invalid",
            ));
        }
        total = total.saturating_add(query.len());
    }
    if total > MAX_RESEARCH_QUERY_TOTAL_BYTES {
        return Err(HelperError::new(
            format!("research query set exceeds {MAX_RESEARCH_QUERY_TOTAL_BYTES} bytes"),
            "research-control-invalid",
        ));
    }
    Ok(())
}

fn render_bullets(values: &[String]) -> String {
    if values.is_empty() {
        "(none)".to_string()
    } else {
        values
            .iter()
            .map(|value| format!("- {value}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn render_numbered(values: &[String]) -> String {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| format!("{}. {value}", index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

fn turn_record(
    sequence: usize,
    round: usize,
    role: &str,
    model: &str,
    turn: &TurnResult,
    reply_path: &Path,
    out_dir: &Path,
) -> TurnRecord {
    TurnRecord {
        sequence,
        round,
        role: role.to_string(),
        model: model.to_string(),
        effective_model: turn.effective_model.clone(),
        model_fallback: turn.model_fallback,
        task_id: turn.task_id.clone(),
        reply_file: reply_path
            .strip_prefix(out_dir)
            .unwrap_or(reply_path)
            .display()
            .to_string(),
        daemon_out_dir: turn.daemon_out_dir.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_state(
    out_dir: &Path,
    status: &str,
    goal: &str,
    args: &Args,
    completed_thinking_rounds: usize,
    root_task_id: Option<&str>,
    conversation_url: Option<&str>,
    turns: &[TurnRecord],
) -> Result<(), HelperError> {
    write_json(
        &out_dir.join("research-state.json"),
        &ResearchState {
            schema_version: 1,
            status,
            goal,
            github: &args.github,
            gdrive_refs: &args.gdrive_ref,
            max_rounds: args.max_rounds,
            completed_thinking_rounds,
            root_task_id,
            conversation_url,
            turns,
        },
    )
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), HelperError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    fs::write(path, bytes).map_err(HelperError::from)
}

fn prepare_out_dir(path: &Path) -> Result<(), HelperError> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn default_out_dir() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let base = crate::home::data_dir()
        .unwrap_or_else(env::temp_dir)
        .join("research");
    base.join(format!("research-{stamp}-{}", std::process::id()))
}

fn conversation_url_from_out_dir(path: &str) -> Option<String> {
    fs::read_to_string(Path::new(path).join("conversation-url.txt"))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn task_capability(value: &Value) -> Option<String> {
    value
        .get("capability")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn value_to_task_id(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn parse_args(argv: Vec<String>) -> Result<Args, HelperError> {
    let mut args = Args::default();
    let mut positional = Vec::new();
    let mut it = argv.into_iter();
    while let Some(raw_arg) = it.next() {
        let (arg, mut inline) = if raw_arg.starts_with("--") && raw_arg.contains('=') {
            let (flag, value) = raw_arg.split_once('=').expect("contains '='");
            (flag.to_string(), Some(value.to_string()))
        } else {
            (raw_arg, None)
        };
        match arg.as_str() {
            "--task" => {
                let value = value_for(&mut it, &mut inline, "--task")?;
                args.prompt = Some(prompt_source_from_task(&value)?);
            }
            "--github" => args
                .github
                .push(value_for(&mut it, &mut inline, "--github")?),
            "--gdrive-ref" => {
                args.gdrive_ref
                    .push(value_for(&mut it, &mut inline, "--gdrive-ref")?)
            }
            "--attach" => args
                .attach
                .push(value_for(&mut it, &mut inline, "--attach")?),
            "--project" => args.project = Some(value_for(&mut it, &mut inline, "--project")?),
            "--max-rounds" => {
                let raw = value_for(&mut it, &mut inline, "--max-rounds")?;
                args.max_rounds = raw.parse::<usize>().map_err(|_| {
                    HelperError::new(format!("invalid --max-rounds value: {raw}"), "bad-args")
                })?;
            }
            "--timeout-minutes" => {
                let raw = value_for(&mut it, &mut inline, "--timeout-minutes")?;
                args.timeout_minutes = raw.parse::<f64>().map_err(|_| {
                    HelperError::new(
                        format!("invalid --timeout-minutes value: {raw}"),
                        "bad-args",
                    )
                })?;
            }
            "--out-dir" => args.out_dir = Some(value_for(&mut it, &mut inline, "--out-dir")?),
            "--base-url" => args.base_url = Some(value_for(&mut it, &mut inline, "--base-url")?),
            "--token" => args.token = Some(value_for(&mut it, &mut inline, "--token")?),
            "--max-prompt-bytes" => {
                let raw = value_for(&mut it, &mut inline, "--max-prompt-bytes")?;
                args.max_prompt_bytes = raw.parse::<usize>().map_err(|_| {
                    HelperError::new(
                        format!("invalid --max-prompt-bytes value: {raw}"),
                        "bad-args",
                    )
                })?;
            }
            "--allow-secret-like-prompt" => {
                reject_inline(&inline, "--allow-secret-like-prompt")?;
                args.allow_secret_like_prompt = true;
            }
            "--allow-nonloopback-base-url" => {
                reject_inline(&inline, "--allow-nonloopback-base-url")?;
                args.allow_nonloopback_base_url = true;
            }
            "-h" | "--help" => return Err(HelperError::new(usage(), "help")),
            other if other.starts_with('-') && other != "-" => {
                return Err(HelperError::new(
                    format!("unknown argument: {other}\n{}", usage()),
                    "bad-args",
                ))
            }
            _ => positional.push(arg),
        }
    }
    if !positional.is_empty() {
        if args.prompt.is_some() {
            return Err(HelperError::new(
                "provide the research task via --task OR positionally, not both",
                "bad-args",
            ));
        }
        args.prompt = Some(PromptSource::Literal(positional.join(" ")));
    }
    if args.prompt.is_none() {
        return Err(HelperError::new(
            format!("no research task provided\n{}", usage()),
            "bad-args",
        ));
    }
    if args.github.is_empty() && args.gdrive_ref.is_empty() {
        return Err(HelperError::new(
            "webai-research requires at least one --github or --gdrive-ref source",
            "bad-args",
        ));
    }
    if !(1..=MAX_RESEARCH_ROUNDS).contains(&args.max_rounds) {
        return Err(HelperError::new(
            format!("--max-rounds must be in 1..={MAX_RESEARCH_ROUNDS}"),
            "bad-args",
        ));
    }
    if !args.timeout_minutes.is_finite()
        || args.timeout_minutes <= 0.0
        || args.timeout_minutes > 525_600.0
    {
        return Err(HelperError::new(
            "--timeout-minutes must satisfy 0 < N <= 525600",
            "bad-args",
        ));
    }
    if args.max_prompt_bytes == 0 || args.max_prompt_bytes > MAX_PROMPT_BYTES_CEILING {
        return Err(HelperError::new(
            format!("--max-prompt-bytes must be in 1..={MAX_PROMPT_BYTES_CEILING}"),
            "bad-args",
        ));
    }
    if args
        .github
        .iter()
        .chain(args.gdrive_ref.iter())
        .any(|source| source.trim().is_empty())
    {
        return Err(HelperError::new(
            "research source values must not be empty",
            "bad-args",
        ));
    }
    Ok(args)
}

fn load_prompt(args: &Args) -> Result<String, HelperError> {
    let source = args.prompt.as_ref().ok_or_else(|| {
        HelperError::new(
            format!("no research task provided\n{}", usage()),
            "bad-args",
        )
    })?;
    let raw = match source {
        PromptSource::Literal(text) => text.clone(),
        PromptSource::File(path) => {
            let path = expand_user(path);
            let file = fs::File::open(&path).map_err(|error| {
                HelperError::new(
                    format!("could not read --task file {}: {error}", path.display()),
                    "bad-args",
                )
            })?;
            read_bounded(file, args.max_prompt_bytes)?
        }
        PromptSource::Stdin => read_bounded(std::io::stdin().lock(), args.max_prompt_bytes)?,
    };
    if raw.trim().is_empty() {
        return Err(HelperError::new("research task is empty", "bad-args"));
    }
    Ok(raw)
}

fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> Result<String, HelperError> {
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| HelperError::new(error.to_string(), "bad-args"))?;
    if bytes.len() > max_bytes {
        return Err(HelperError::new(
            format!("research task exceeds --max-prompt-bytes {max_bytes}"),
            "prompt-too-large",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| HelperError::new("research task is not valid UTF-8", "bad-args"))
}

fn prompt_source_from_task(raw: &str) -> Result<PromptSource, HelperError> {
    if raw == "-" {
        return Ok(PromptSource::Stdin);
    }
    if let Some(literal) = raw.strip_prefix("@@") {
        return Ok(PromptSource::Literal(format!("@{literal}")));
    }
    if let Some(path) = raw.strip_prefix('@') {
        if path.is_empty() {
            return Err(HelperError::new(
                "--task @ requires a file path; use @@ for a literal @",
                "bad-args",
            ));
        }
        return Ok(PromptSource::File(path.to_string()));
    }
    Ok(PromptSource::Literal(raw.to_string()))
}

fn enforce_prompt_limit(prompt: &str, max_bytes: usize) -> Result<(), HelperError> {
    if prompt.len() > max_bytes {
        return Err(HelperError::new(
            format!("research task exceeds --max-prompt-bytes {max_bytes}"),
            "prompt-too-large",
        ));
    }
    Ok(())
}

fn check_prompt_secret_policy(_prompt: &str, _allow: bool) -> Result<(), HelperError> {
    Ok(())
}

fn value_for<I>(it: &mut I, inline: &mut Option<String>, flag: &str) -> Result<String, HelperError>
where
    I: Iterator<Item = String>,
{
    if let Some(value) = inline.take() {
        return Ok(value);
    }
    it.next().ok_or_else(|| {
        HelperError::new(format!("missing value for {flag}\n{}", usage()), "bad-args")
    })
}

fn reject_inline(inline: &Option<String>, flag: &str) -> Result<(), HelperError> {
    if inline.is_some() {
        return Err(HelperError::new(
            format!("{flag} takes no value\n{}", usage()),
            "bad-args",
        ));
    }
    Ok(())
}

fn usage() -> String {
    format!(
        "Usage: webai-research <task | --task <text|@file|-|@@literal>> [--github <repo> ...] [--gdrive-ref <name-or-url> ...] [--project <name-or-url>] [--attach <file> ...] [--max-rounds N] [--timeout-minutes N] [--out-dir <dir>] [--base-url <url>] [--token <token>] [--max-prompt-bytes N] [--allow-secret-like-prompt] [--allow-nonloopback-base-url]\nDefault base-url: {DEFAULT_BASE_URL}. Default max rounds: {DEFAULT_MAX_ROUNDS}; maximum: {MAX_RESEARCH_ROUNDS}. At least one --github or --gdrive-ref is required. --project overrides the Chrome profile's default ChatGPT Project route. --timeout-minutes applies to each Thinking or Pro turn."
    )
}

fn deadline_from_minutes(minutes: f64) -> Instant {
    let seconds = (minutes * 60.0).min(315_360_000.0);
    Instant::now()
        .checked_add(Duration::from_secs_f64(seconds))
        .unwrap_or_else(Instant::now)
}

fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = crate::home::home_dir() {
            return home;
        }
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = crate::home::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn base_url_is_loopback(base_url: &str) -> bool {
    let after_scheme = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        let Some((inner, rest)) = stripped.split_once(']') else {
            return false;
        };
        if !(rest.is_empty()
            || (rest.starts_with(':')
                && rest.len() > 1
                && rest[1..]
                    .chars()
                    .all(|character| character.is_ascii_digit())))
        {
            return false;
        }
        inner
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port))
                if port.chars().all(|character| character.is_ascii_digit())
                    && !host.contains(':') =>
            {
                host
            }
            _ => host_port,
        }
    };
    let host = host.trim().to_ascii_lowercase();
    host == "localhost"
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
        || host
            .parse::<std::net::Ipv6Addr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

fn warn(message: &str) {
    eprintln!("webai-research: {message}");
}

fn fail(err: &HelperError, out_dir: Option<&Path>) -> i32 {
    if let Some(out_dir) = out_dir {
        let _ = write_json(
            &out_dir.join("final-summary.json"),
            &json!({
                "status": "error",
                "error_kind": err.kind,
                "error_message": err.message,
                "out_dir": out_dir.display().to_string(),
            }),
        );
    }
    eprintln!("webai-research error [{}]: {}", err.kind, err.message);
    2
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    fn argv(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn args_require_a_connector_source_and_bound_rounds() {
        let error = parse_args(argv(&["--task", "research this"])).unwrap_err();
        assert_eq!(error.kind, "bad-args");
        assert!(error
            .message
            .contains("at least one --github or --gdrive-ref"));

        let args = parse_args(argv(&[
            "--task",
            "research this",
            "--github",
            "owner/repo",
            "--gdrive-ref",
            "experiment notes",
            "--max-rounds",
            "4",
        ]))
        .unwrap();
        assert_eq!(args.github, vec!["owner/repo"]);
        assert_eq!(args.gdrive_ref, vec!["experiment notes"]);
        assert_eq!(args.max_rounds, 4);

        let args = parse_args(argv(&[
            "--task",
            "research this",
            "--github",
            "owner/repo",
            "--max-rounds",
            "15",
        ]))
        .unwrap();
        assert_eq!(args.max_rounds, 15);

        let error = parse_args(argv(&[
            "--task",
            "research this",
            "--github",
            "owner/repo",
            "--max-rounds",
            "0",
        ]))
        .unwrap_err();
        assert!(error.message.contains("--max-rounds"));

        let error = parse_args(argv(&[
            "--task",
            "research this",
            "--github",
            "owner/repo",
            "--max-rounds",
            "16",
        ]))
        .unwrap_err();
        assert!(error.message.contains("1..=15"));
    }

    #[test]
    fn initial_prompt_activates_only_requested_connectors() {
        let github = build_initial_thinking_prompt("goal", &["owner/repo".to_string()], &[]);
        assert!(github.starts_with("@GitHub\n"));
        assert!(!github.starts_with("@GitHub @Google Drive"));

        let both = build_initial_thinking_prompt(
            "goal",
            &["owner/repo".to_string()],
            &["notes".to_string()],
        );
        assert!(both.starts_with("@GitHub @Google Drive\n"));
        assert!(both.contains("owner/repo"));
        assert!(both.contains("notes"));
    }

    #[test]
    fn complete_control_returns_clean_final_answer() {
        let response = format!(
            "Final synthesis.\n\n{CONTROL_START}{{\"status\":\"complete\",\"queries\":[],\"reason\":\"enough\"}}{CONTROL_END}\n"
        );
        let parsed = parse_decision(&response).unwrap();
        assert_eq!(parsed.decision.status, DecisionStatus::Complete);
        assert_eq!(parsed.answer, "Final synthesis.");
    }

    #[test]
    fn continue_control_returns_bounded_targeted_queries() {
        let response = format!(
            "Interim.\n{CONTROL_START}{{\"status\":\"continue\",\"queries\":[\" read src/a.rs \",\"find ablation notes\"],\"reason\":\"gap\"}}{CONTROL_END}"
        );
        let parsed = parse_decision(&response).unwrap();
        assert_eq!(parsed.decision.status, DecisionStatus::Continue);
        assert_eq!(
            parsed.decision.queries,
            vec!["read src/a.rs", "find ablation notes"]
        );
        let next = build_targeted_thinking_prompt(
            "goal",
            2,
            &["owner/repo".to_string()],
            &[],
            &parsed.decision.queries,
        );
        assert!(next.contains("1. read src/a.rs"));
        assert!(next.contains("2. find ablation notes"));
    }

    #[test]
    fn control_parser_ignores_control_tag_text_inside_a_query() {
        let response = format!(
            "Interim.\n{CONTROL_START}{{\"status\":\"continue\",\"queries\":[\"Inspect parsing of the {CONTROL_START} block in research.rs\"],\"reason\":\"gap\"}}{CONTROL_END}"
        );
        let parsed = parse_decision(&response).unwrap();
        assert_eq!(parsed.decision.status, DecisionStatus::Continue);
        assert_eq!(
            parsed.decision.queries,
            vec![format!(
                "Inspect parsing of the {CONTROL_START} block in research.rs"
            )]
        );
        assert_eq!(parsed.answer, "Interim.");
    }

    #[test]
    fn invalid_control_fails_closed() {
        let missing = parse_decision("answer without control").unwrap_err();
        assert_eq!(missing.kind, "research-control-invalid");

        let trailing = format!(
            "answer{CONTROL_START}{{\"status\":\"complete\",\"queries\":[]}}{CONTROL_END}oops"
        );
        assert!(parse_decision(&trailing).is_err());

        let empty_continue =
            format!("answer{CONTROL_START}{{\"status\":\"continue\",\"queries\":[]}}{CONTROL_END}");
        assert!(parse_decision(&empty_continue).is_err());
    }

    #[test]
    fn round_limit_prompt_forces_best_effort_completion() {
        let prompt = build_budget_exhausted_prompt(
            "goal",
            &["missing source".to_string()],
            &["primary evidence".to_string()],
        );
        assert!(prompt.contains("No more connector rounds are allowed"));
        assert!(prompt.contains("unresolved evidence gaps"));
        assert!(prompt.contains("primary evidence"));
        assert!(prompt.contains("\"status\":\"complete\""));
    }

    #[test]
    fn loopback_parser_is_fail_closed() {
        assert!(base_url_is_loopback("http://127.0.0.1:8765"));
        assert!(base_url_is_loopback("http://[::1]:8765"));
        assert!(!base_url_is_loopback("https://example.com"));
        assert!(!base_url_is_loopback("http://[::1]evil.example"));
    }

    #[test]
    fn autonomous_loop_embeds_thinking_evidence_in_separate_chat_pro() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured = Arc::clone(&requests);
        let final_reply = format!(
            "Final evidence-backed answer.\n{CONTROL_START}{{\"status\":\"complete\",\"queries\":[],\"reason\":\"enough\"}}{CONTROL_END}"
        );
        let responses = vec![
            json!({"task_id":"root-thinking","capability":"root-cap"}).to_string(),
            json!({
                "task_id":"root-thinking",
                "status":"done",
                "result_text":"initial evidence",
                "out_dir":null,
                "conversation_url":"https://chatgpt.com/c/research-test"
            })
            .to_string(),
            json!({"task_id":"pro-1","capability":"pro-cap"}).to_string(),
            json!({
                "task_id":"pro-1",
                "status":"done",
                "result_text":final_reply,
                "model_id":"Extra High",
                "out_dir":null,
                "conversation_url":"https://chatgpt.com/c/research-test"
            })
            .to_string(),
        ];
        let server = std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_http_request(&mut stream);
                captured.lock().unwrap().push(request);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    response.len(),
                    response,
                )
                .unwrap();
            }
        });

        let out_dir = env::temp_dir().join(format!(
            "webai-research-loop-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&out_dir).unwrap();
        let args = Args {
            github: vec!["owner/repo".to_string()],
            max_rounds: 3,
            timeout_minutes: 1.0,
            ..Args::default()
        };
        let signing_key = [7u8; 32];
        let base_url = format!("http://{address}");
        let context = ResearchContext {
            base_url: &base_url,
            token: None,
            timeout_minutes: 1.0,
            signing_key: &signing_key,
            out_dir: &out_dir,
            project: None,
        };
        let answer = run_research(&args, "research goal", &[], &context).unwrap();
        server.join().unwrap();

        assert_eq!(answer, "Final evidence-backed answer.");
        assert_eq!(
            fs::read_to_string(out_dir.join("final.md")).unwrap(),
            answer
        );
        let state: Value =
            serde_json::from_str(&fs::read_to_string(out_dir.join("research-state.json")).unwrap())
                .unwrap();
        assert_eq!(state["status"], "complete");
        assert_eq!(state["completed_thinking_rounds"], 1);
        assert_eq!(state["turns"][1]["model"], "chatgpt-pro");
        assert_eq!(state["turns"][1]["effective_model"], "Extra High");
        assert_eq!(state["turns"][1]["model_fallback"], true);

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let root_body = request_json_body(&requests[0]);
        assert_eq!(root_body["model"], "chatgpt-thinking-max");
        assert_eq!(root_body["intent"], "ask");
        assert!(root_body.get("parent_task_id").is_none());
        assert!(root_body["prompt"]
            .as_str()
            .unwrap()
            .starts_with("@GitHub\n"));
        let pro_body = request_json_body(&requests[2]);
        assert_eq!(pro_body["model"], "chatgpt-pro");
        assert!(pro_body.get("parent_task_id").is_none());
        assert_eq!(pro_body["one_shot"], false);
        assert_eq!(pro_body["expects_followup"], true);
        assert!(pro_body["prompt"]
            .as_str()
            .unwrap()
            .contains("initial evidence"));
        assert!(pro_body["prompt"].as_str().unwrap().contains(CONTROL_START));

        let _ = fs::remove_dir_all(out_dir);
    }

    #[test]
    fn autonomous_loop_forwards_pro_gaps_back_to_thinking() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured = Arc::clone(&requests);
        let continue_reply = format!(
            "Need one implementation detail.\n{CONTROL_START}{{\"status\":\"continue\",\"queries\":[\"Read src/gap.rs and identify the exact invariant\"],\"reason\":\"missing invariant\"}}{CONTROL_END}"
        );
        let complete_reply = format!(
            "Final answer after targeted retrieval.\n{CONTROL_START}{{\"status\":\"complete\",\"queries\":[],\"reason\":\"enough\"}}{CONTROL_END}"
        );
        let responses = vec![
            json!({"task_id":"root-thinking","capability":"root-cap"}).to_string(),
            json!({"task_id":"root-thinking","status":"done","result_text":"initial evidence","out_dir":null}).to_string(),
            json!({"task_id":"pro-1","capability":"pro-1-cap"}).to_string(),
            json!({"task_id":"pro-1","status":"done","result_text":continue_reply,"out_dir":null}).to_string(),
            json!({"task_id":"thinking-2","capability":"thinking-2-cap"}).to_string(),
            json!({"task_id":"thinking-2","status":"done","result_text":"targeted invariant evidence","out_dir":null}).to_string(),
            json!({"task_id":"pro-2","capability":"pro-2-cap"}).to_string(),
            json!({"task_id":"pro-2","status":"done","result_text":complete_reply,"out_dir":null}).to_string(),
        ];
        let server = std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_http_request(&mut stream);
                captured.lock().unwrap().push(request);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    response.len(),
                    response,
                )
                .unwrap();
            }
        });

        let out_dir = env::temp_dir().join(format!(
            "webai-research-gap-loop-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&out_dir).unwrap();
        let args = Args {
            github: vec!["owner/repo".to_string()],
            max_rounds: 3,
            timeout_minutes: 1.0,
            ..Args::default()
        };
        let signing_key = [9u8; 32];
        let base_url = format!("http://{address}");
        let context = ResearchContext {
            base_url: &base_url,
            token: None,
            timeout_minutes: 1.0,
            signing_key: &signing_key,
            out_dir: &out_dir,
            project: None,
        };
        let answer = run_research(&args, "research goal", &[], &context).unwrap();
        server.join().unwrap();

        assert_eq!(answer, "Final answer after targeted retrieval.");
        let state: Value =
            serde_json::from_str(&fs::read_to_string(out_dir.join("research-state.json")).unwrap())
                .unwrap();
        assert_eq!(state["completed_thinking_rounds"], 2);
        assert_eq!(state["turns"].as_array().unwrap().len(), 4);

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        let targeted = request_json_body(&requests[4]);
        assert_eq!(targeted["model"], "chatgpt-thinking-max");
        assert_eq!(targeted["parent_task_id"], "root-thinking");
        assert!(targeted["prompt"]
            .as_str()
            .unwrap()
            .contains("Read src/gap.rs and identify the exact invariant"));
        let final_pro = request_json_body(&requests[6]);
        assert_eq!(final_pro["model"], "chatgpt-pro");
        assert_eq!(final_pro["parent_task_id"], "pro-1");
        assert_eq!(final_pro["one_shot"], false);
        assert_eq!(final_pro["expects_followup"], true);
        assert!(requests[6]
            .to_ascii_lowercase()
            .contains("x-webai-task-capability: pro-1-cap"));
        let final_prompt = final_pro["prompt"].as_str().unwrap();
        assert!(final_prompt.contains("initial evidence"));
        assert!(final_prompt.contains("targeted invariant evidence"));

        let _ = fs::remove_dir_all(out_dir);
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end + 4]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")?
                        .trim()
                        .parse::<usize>()
                        .ok()
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + 4 + content_length {
                break;
            }
        }
        String::from_utf8(bytes).unwrap()
    }

    fn request_json_body(request: &str) -> Value {
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    }
}
