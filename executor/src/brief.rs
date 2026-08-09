pub const DEFAULT_TOOL_PREFIX: &str = "@GitHub @Google Drive\n\n";
pub const GITHUB_TOOL_PREFIX: &str = "@GitHub\n\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewBaseline {
    pub repository: String,
    pub branch: String,
    pub head: String,
    pub publication: String,
}
pub const GDRIVE_TOOL_PREFIX: &str = "@Google Drive\n\n";

fn with_default_tool_prefix(body: String) -> String {
    format!("{DEFAULT_TOOL_PREFIX}{body}")
}

pub const BRIEF_TEMPLATE: &str = "@GitHub @Google Drive\n\
\n\
# Implement: {topic}\n\
\n\
## User goal\n\
{task}\n\
\n\
## Non-goals / constraints\n\
{constraints}\n\
\n\
## Project context\n\
{context}\n\
\n\
## Files attached\n\
{files}\n\
\n\
## Validation expected\n\
{validation}\n\
\n\
## What ChatGPT Pro must do\n\
1. Read the attached source bundle and confirm the implementation plan before editing.\n\
2. Implement the requested change in your sandbox.\n\
3. Add or update focused tests where appropriate.\n\
4. Run the relevant tests/build/lint and report exact commands and outcomes.\n\
5. Deliver the implementation INLINE in the final chat answer as complete, apply-ready\n\
   unified diffs for EVERY changed file — the inline unified diff is THE authoritative\n\
   deliverable (patch-as-truth). The diff MUST apply against the EXACT attached file\n\
   versions: repo-relative `--- a/` / `+++ b/` headers, `diff --git` blocks, NO elided\n\
   hunks, no narrative inside hunks. CRITICAL — wrap the ENTIRE diff in ONE fenced ```diff block (a line with exactly ```diff, then the whole diff, then a closing line with exactly ```), and put NO diff line outside the fence: unfenced, the chat renderer turns leading +/- into list bullets and strips the +/-/space prefixes, corrupting the patch. For NEW files use `--- /dev/null` / `+++ b/<path>`;\n\
   for deletions `+++ /dev/null`. Hunk headers (`@@ -a,b +c,d @@`) should be correct;\n\
   they will be recomputed if needed, so never abbreviate or elide hunk bodies.\n\
6. Add a per-file sha256 table mapping each repo-relative path to the sha256 of its final\n\
   content — this table is an AUDIT cross-check only, NOT the source of truth.\n\
7. Self-check: confirm the diff applies to the attached versions and is inside ONE ```diff\n\
   fence, and list every changed file path OUTSIDE the fence so it can be cross-checked\n\
   against the `+++ b/<path>` headers inside the diff.\n\
8. Paste a concise final report: summary, validation evidence (exact commands + counts),\n\
   known limitations, and how to apply locally.\n";

pub const REVIEW_BRIEF_TEMPLATE: &str = "@GitHub @Google Drive\n\
\n\
# Review: {topic}\n\
\n\
## User goal\n\
{task}\n\
\n\
## Project context\n\
{context}\n\
\n\
## Files attached\n\
{files}\n\
\n\
## Local baseline preparation — expected behavior\n\
For a worktree-backed review, the local caller committed and pushed the clean baseline before\n\
dispatch, and the helper verified or repeated publication of that same HEAD before creating the\n\
git-tracked snapshot. That preparation is intentional and is not a Review-mode mutation.\n\
\n\
## What ChatGPT Pro must do\n\
1. Treat the stated baseline publication as caller-side setup, not as a defect. Report only a\n\
   wrong repository/branch/visibility, baseline divergence, or writes after review begins.\n\
2. Analyze / produce the requested text. Write the FULL output inline in your chat answer.\n\
3. Do NOT produce unified diffs, a sha256 table, or a zip, and do NOT edit files — the\n\
   caller can only read the chat text, not download files.\n";

pub fn build_brief(
    topic: &str,
    task: &str,
    contexts: &[String],
    validations: &[String],
    attach_rel: &[String],
) -> String {
    let context = if contexts.is_empty() {
        "(none provided)".to_string()
    } else {
        contexts
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let files = if attach_rel.is_empty() {
        "(none)".to_string()
    } else {
        attach_rel
            .iter()
            .map(|p| format!("- {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let validation = if validations.is_empty() {
        "(none specified)".to_string()
    } else {
        validations
            .iter()
            .map(|v| format!("- {v}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    with_default_tool_prefix(format!(
        "# Implement: {topic}\n\n\
## User goal\n\
{task}\n\n\
## Non-goals / constraints\n\
Do not change unrelated files. Keep existing style and conventions.\n\n\
## Project context\n\
{context}\n\n\
## Files attached\n\
{files}\n\n\
## Validation expected\n\
{validation}\n\n\
## What ChatGPT Pro must do\n\
1. Read the attached source bundle and confirm the implementation plan before editing.\n\
2. Implement the requested change in your sandbox.\n\
3. Add or update focused tests where appropriate.\n\
4. Run the relevant tests/build/lint and report exact commands and outcomes.\n\
5. Deliver the implementation INLINE in the final chat answer as complete, apply-ready\n\
   unified diffs for EVERY changed file — the inline unified diff is THE authoritative\n\
   deliverable (patch-as-truth). The diff MUST apply against the EXACT attached file\n\
   versions: repo-relative `--- a/` / `+++ b/` headers, `diff --git` blocks, NO elided\n\
   hunks, no narrative inside hunks. CRITICAL — wrap the ENTIRE diff in ONE fenced ```diff block (a line with exactly ```diff, then the whole diff, then a closing line with exactly ```), and put NO diff line outside the fence: unfenced, the chat renderer turns leading +/- into list bullets and strips the +/-/space prefixes, corrupting the patch. For NEW files use `--- /dev/null` / `+++ b/<path>`;\n\
   for deletions `+++ /dev/null`. Hunk headers (`@@ -a,b +c,d @@`) should be correct;\n\
   they will be recomputed if needed, so never abbreviate or elide hunk bodies.\n\
6. Add a per-file sha256 table mapping each repo-relative path to the sha256 of its final\n\
   content — this table is an AUDIT cross-check only, NOT the source of truth.\n\
7. Self-check: confirm the diff applies to the attached versions and is inside ONE ```diff\n\
   fence, and list every changed file path OUTSIDE the fence so it can be cross-checked\n\
   against the `+++ b/<path>` headers inside the diff.\n\
8. Paste a concise final report: summary, validation evidence (exact commands + counts),\n\
   known limitations, and how to apply locally.\n",
        topic = topic,
        task = task.trim(),
        context = context,
        files = files,
        validation = validation,
    ))
}

// This is the stable boundary shared by the CLI and brief tests; grouping it would add churn
// without simplifying the formatting logic.
#[allow(clippy::too_many_arguments)]
pub fn build_github_brief(
    topic: &str,
    task: &str,
    contexts: &[String],
    validations: &[String],
    attach_rel: &[String],
    github_url: Option<&str>,
    branch: &str,
    head: &str,
    default_org: &str,
) -> String {
    let context = if contexts.is_empty() {
        "(none provided)".to_string()
    } else {
        contexts
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let files = if attach_rel.is_empty() {
        "(none)".to_string()
    } else {
        attach_rel
            .iter()
            .map(|p| format!("- {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let validation = if validations.is_empty() {
        "(none specified)".to_string()
    } else {
        validations
            .iter()
            .map(|v| format!("- {v}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let repo = github_url.unwrap_or("(origin remote URL unavailable; use the uploaded snapshot)");

    with_default_tool_prefix(format!(
        "# Implement via GitHub: {topic}\n\n\
## User goal\n\
{task}\n\n\
## GitHub delivery target\n\
- Repository: {repo}\n\
- Branch to update: {branch}\n\
- Baseline commit already pushed by the local agent: {head}\n\
- If a repository ever needs to be created, do not try to create it yourself; the local agent creates it under https://github.com/{default_org} and pushes before asking you.\n\n\
## Project snapshot attached\n\
{files}\n\n\
## Project context\n\
{context}\n\n\
## Validation expected\n\
{validation}\n\n\
## What ChatGPT Pro must do\n\
1. Use the GitHub tool as the primary workspace. Open the repository/branch above and inspect the uploaded git-tracked snapshot only as a fallback or cross-check.\n\
2. Implement the requested change directly in GitHub on the same branch. Commit the changes to GitHub; do not return a patch for the local agent to apply.\n\
3. Add or update focused tests where appropriate.\n\
4. Run or reason through the relevant validation and report exact commands/outcomes. If a command cannot run in your environment, state that precisely.\n\
5. Do NOT create or attach a zip, do NOT provide a unified diff as the deliverable, and do NOT ask the local agent to apply files manually. The local agent will run `git pull --ff-only` after your GitHub commit.\n\
6. Final answer must be inline only: concise summary, GitHub commit SHA or branch state, changed file paths, validation evidence, and known limitations.\n",
        topic = topic,
        task = task.trim(),
        repo = repo,
        branch = branch,
        head = head,
        default_org = default_org,
        files = files,
        context = context,
        validation = validation,
    ))
}

// Stable two-stage handoff prompt. The first Pro turn intentionally has no connector
// mentions: current ChatGPT Pro cannot activate GitHub/Drive connectors.
#[allow(clippy::too_many_arguments)]
pub fn build_github_gdrive_handoff_brief(
    topic: &str,
    task: &str,
    contexts: &[String],
    validations: &[String],
    attach_rel: &[String],
    github_url: Option<&str>,
    branch: &str,
    head: &str,
    gdrive_refs: &[String],
) -> String {
    let context = render_bullets(contexts, "(none provided)");
    let files = render_bullets(attach_rel, "(none)");
    let validation = render_bullets(validations, "(none specified)");
    let drive = render_bullets(gdrive_refs, "(none)");
    let repo = github_url.unwrap_or("(origin URL unavailable; use the uploaded snapshot metadata)");
    format!(
        "# Sandbox implementation handoff: {topic}\n\n\
## User goal\n{task}\n\n\
## Repository baseline\n\
- Repository: {repo}\n\
- Branch: {branch}\n\
- Baseline commit: {head}\n\n\
## Uploaded files\n{files}\n\n\
## Google Drive references\n{drive}\n\n\
## Project context\n{context}\n\n\
## Validation expected\n{validation}\n\n\
## Required work\n\
1. Treat `git-tracked-project.zip`, either attached directly or prepared at `/mnt/data/git-tracked-project.zip` by the previous turn, as the exact source baseline. Inspect it and implement the user goal in your sandbox.\n\
2. Use any Drive-prefetched files already present under `/mnt/data` when the references above are non-empty. Do not attempt to use GitHub or Google Drive connectors in this turn.\n\
3. Add or update focused tests and run the relevant validation.\n\
4. Put a complete result archive at `/mnt/data/webai-result.zip`. It must contain the final repository-relative files needed by the next turn, without `.git`.\n\
5. Put machine-readable metadata at `/mnt/data/webai-handoff.json` with repository, branch, baseline_commit, changed_files, deleted_files, validations, summary, and result_archive fields.\n\
6. Reply inline with a concise implementation report and confirm both handoff paths. Do not commit to GitHub and do not return a unified diff.\n",
        topic = topic,
        task = task.trim(),
        repo = repo,
        branch = branch,
        head = head,
        files = files,
        drive = drive,
        context = context,
        validation = validation,
    )
}

pub fn build_github_gdrive_push_brief(
    github_url: Option<&str>,
    branch: &str,
    baseline_head: &str,
    gdrive_refs: &[String],
) -> String {
    let repo =
        github_url.unwrap_or("the GitHub repository identified in /mnt/data/webai-handoff.json");
    let drive = render_bullets(gdrive_refs, "(none)");
    format!(
        "{GITHUB_TOOL_PREFIX}# Publish the completed sandbox implementation\n\n\
Repository: {repo}\n\
Branch: {branch}\n\
Baseline commit: {baseline_head}\n\n\
Google Drive references available for non-repository inputs or backup storage:\n{drive}\n\n\
1. Read `/mnt/data/webai-handoff.json` and `/mnt/data/webai-result.zip` from this conversation's shared sandbox.\n\
2. Use the GitHub connector to open the repository and verify the target branch still matches the recorded baseline.\n\
3. Apply the completed files, including deletions listed in the handoff, then commit and push directly to the same branch. GitHub push is enabled for this account; do not run a capability preflight and do not substitute an inline patch.\n\
4. Use Google Drive only for referenced large non-repository files or as a backup when needed.\n\
5. Reply inline with the commit SHA, changed file paths, validation evidence, and any limitations. Do not attach a repository zip.\n",
    )
}

pub fn build_gdrive_prefetch_brief(
    github_url: Option<&str>,
    branch: &str,
    head: &str,
    gdrive_refs: &[String],
) -> String {
    let repo =
        github_url.unwrap_or("(repository URL is recorded in the attached project metadata)");
    let drive = render_bullets(gdrive_refs, "(none)");
    format!(
        "{GDRIVE_TOOL_PREFIX}# Prepare Google Drive inputs\n\n\
Repository: {repo}\n\
Branch: {branch}\n\
Baseline commit: {head}\n\n\
Google Drive files to fetch:\n{drive}\n\n\
1. Preserve the uploaded or previously prepared `/mnt/data/git-tracked-project.zip`; do not use GitHub in this turn.\n\
2. Use the Google Drive connector to locate and copy every listed Drive file into this conversation's shared `/mnt/data` workspace. Preserve filenames.\n\
3. Create `/mnt/data/webai-gdrive-prefetch.json` listing every Drive reference with its resolved item, local path, byte size, and status.\n\
4. Do not edit or commit the repository. Reply inline when the Drive inputs are ready for the next Pro turn.\n"
    )
}

pub fn build_github_prefetch_brief(github_url: Option<&str>, branch: &str, head: &str) -> String {
    let repo = github_url.unwrap_or("the repository identified by the pushed origin metadata");
    format!(
        "{GITHUB_TOOL_PREFIX}# Prepare the pushed GitHub baseline\n\n\
Repository: {repo}\n\
Branch: {branch}\n\
Baseline commit: {head}\n\n\
1. Use only the GitHub connector in this turn. Open the exact repository, branch, and baseline above.\n\
2. Materialize its git-tracked files, without `.git`, as `/mnt/data/git-tracked-project.zip` for the next Pro turn.\n\
3. Create `/mnt/data/webai-github-prefetch.json` with repository, branch, baseline commit, local path, byte size, and status.\n\
4. Do not edit or commit the repository. Reply inline when the exact baseline archive is ready.\n"
    )
}

fn render_bullets(values: &[String], empty: &str) -> String {
    if values.is_empty() {
        empty.to_string()
    } else {
        values
            .iter()
            .map(|value| format!("- {value}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Wrap a plain question for the `ask` intent. Unlike the review brief, this does not impose review
/// framing or request a model self-report; it just asks for a direct answer. The runner verifies
/// model provenance from browser evidence. Chat text remains primary, while safe Markdown and ZIP
/// files linked from the final answer can be downloaded automatically.
pub fn build_ask_brief(question: &str, contexts: &[String], attach_rel: &[String]) -> String {
    let context = if contexts.is_empty() {
        "(none provided)".to_string()
    } else {
        contexts
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let files = if attach_rel.is_empty() {
        "(none)".to_string()
    } else {
        attach_rel
            .iter()
            .map(|p| format!("- {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let question_body = question.trim();

    let brief = format!(
        "# Question

## Ask
{question_body}

## Project context
{context}

## Files attached
{files}

## What ChatGPT must do
1. Answer the question directly and completely in your chat reply. A short answer is fine
   if the question only needs a short answer.
2. Keep the complete answer in the chat reply. Do NOT produce unified diffs or edit repository
   files. If the task benefits from generated files, you may
   additionally create Markdown or ZIP files under /mnt/data and link them in the final reply using
   safe ASCII basenames. The caller automatically downloads linked .md and .zip files.
3. Only if you generate files, end the final reply with exactly one machine-readable artifact
   block listing every generated file. Do not add this block when no files were generated:
<webai-artifacts>
{{\"files\":[{{\"name\":\"report.md\",\"type\":\"markdown\"}},{{\"name\":\"bundle.zip\",\"type\":\"zip\"}}]}}
</webai-artifacts>
   Every listed file must also have a working task-bound download link in the same final reply.
",
        question_body = question_body,
        context = context,
        files = files,
    );
    with_default_tool_prefix(brief)
}

/// Build the explicit model-agnostic investigation contract. This route is intentionally different from a
/// plain `ask`: the uploaded canonical archive is the private-source boundary, Python and Web
/// Search are part of the requested method, all tests are read-only against a sandbox copy, and a
/// reproduction artifact is requested as a convenience. The text answer remains primary.
pub fn build_investigate_brief(question: &str, attach_rel: &[String], report_name: &str) -> String {
    let literature_scout = question.contains("WEBAI-INVESTIGATION-PROFILE: literature-scout");
    let fixed_literature_reader =
        question.contains("WEBAI-INVESTIGATION-PROFILE: fixed-literature-reader");
    let files = attach_rel
        .iter()
        .map(|path| format!("- {path}"))
        .collect::<Vec<_>>()
        .join("\n");
    let canonical_snapshot = attach_rel
        .first()
        .map(String::as_str)
        .unwrap_or("(missing canonical snapshot)");
    let artifact_instructions = if literature_scout {
        format!(
            "Create `{report_name}` as the lightweight Scout report. It must contain the bounded\n\
candidate search families, stable-ID/version deduplication notes, ranked metadata/abstract-level\n\
candidates, contrary or null candidates, unresolved acquisition questions, and the caller-requested\n\
`<codex-literature-scout>` JSON manifest. Do not include repository tests, project metrics, prediction\n\
or result analysis, full-text claims, Paper Cards, an acquisition bundle, or a Reader assignment."
        )
    } else if fixed_literature_reader {
        format!(
            "Create `{report_name}` as the fixed-packet Reader reproduction bundle. It must contain\n\
`REPORT.md`, `LITERATURE_READS.json`, one `papers/<paper-key>.md` Paper Card for every assigned paper,\n\
and compact identity/reproduction instructions for those exact attachments. Include only scripts or\n\
logs used to verify the assigned packet and bundle structure. Do not include repository tests,\n\
project metrics, prediction/result analysis, or scientific claims from unassigned sources."
        )
    } else if report_name.to_ascii_lowercase().ends_with(".zip") {
        format!(
            "Create `{report_name}` as a ZIP reproduction bundle. Prefer the canonical path\n\
`/mnt/data/{report_name}` when `/mnt/data` is writable. If the runtime reports that path is\n\
read-only, create the same basename in the writable conversation workspace and expose it as the\n\
downloadable artifact; do not treat the path fallback as a research blocker. The ZIP must contain:\n\
- `REPORT.md`: executive summary, evidence inventory, methods, findings ordered by materiality,\n\
  exact test commands and outcomes, web-source table, counterevidence, limitations, and next actions;\n\
- `README.md`: one-command reproduction instructions and expected outputs;\n\
- the actual scripts or notebooks used for every new calculation or test;\n\
- a dependency/environment specification;\n\
- compact machine-readable inputs or deterministic input-generation instructions;\n\
- machine-readable outputs and test logs supporting every new numerical claim.\n\
Do not include caches, build products, the uploaded snapshot wholesale, secrets, or unrelated files.\n\
Run the reproduction command in a fresh scratch directory before creating the final ZIP."
        )
    } else {
        format!(
            "Create `{report_name}` as a self-contained Markdown report. Prefer the canonical path\n\
`/mnt/data/{report_name}` when `/mnt/data` is writable. If the runtime reports that path is\n\
read-only, create the same basename in the writable conversation workspace and expose it as the\n\
downloadable artifact; do not treat the path fallback as a research blocker. The report must contain: executive\n\
summary, scope and evidence inventory, methods, findings ordered by materiality, exact read-only\n\
test commands and outcomes, web-source table, counterevidence, limitations, and prioritized next\n\
actions. Include enough citations and file paths for another researcher to reproduce every important\n\
claim."
        )
    };
    let method_instructions = if literature_scout {
        "1. Use the canonical snapshot only to inspect the reading ledger, existing Paper Cards, and\n\
   source index for stable-ID/version deduplication hints. Inventory the uploaded files without\n\
   inspecting project predictions, outputs, metrics, or result artifacts.\n\
2. Use Web Search and lightweight parsing only for stable identifiers, bibliographic metadata,\n\
   abstracts, access paths, and candidate ranking. Do not acquire or deep-read full texts.\n\
3. Do not run repository tests or project calculations. Do not construct a Reader packet or Paper\n\
   Cards. Keep every claim at metadata, abstract, or targeted-snippet level.\n\
4. Return the bounded candidate manifest requested by the Scout contract and stop. The local\n\
   Librarian and a separate fixed Reader own acquisition and full-text evidence."
            .to_string()
    } else if fixed_literature_reader {
        "1. Inventory the assigned local PDFs, UTF-8 text extractions, metadata records, reading\n\
   assignment, and reading ledger. Use the canonical snapshot only to verify those identities and\n\
   prior-read status; do not inspect project predictions, outputs, metrics, or result artifacts.\n\
2. Read only the assigned local paper packet. Web Search may be used only to resolve bibliographic\n\
   metadata for an assigned stable ID, never as scientific evidence or to add/substitute papers.\n\
3. Python and shell work are limited to attachment inventory, PDF/text identity checks, Paper Card\n\
   construction, and reproduction-bundle validation. Do not run repository tests or project\n\
   calculations.\n\
4. Build an evidence matrix per assigned paper covering mechanism, assumptions, inference unit,\n\
   exact section/page/figure/table evidence, strongest alternative, implementation facts,\n\
   contribution boundary, and concrete decision gain."
            .to_string()
    } else {
        "1. Use Python to inspect and unpack the canonical archive into a fresh disposable scratch directory.\n\
   Prefer a directory under `/mnt/data` when writable. If `/mnt/data` is read-only, use the writable\n\
   conversation workspace instead, preserve every uploaded input read-only, and record the fallback\n\
   path once without retrying the known-unwritable location. Use `.webai-archive-manifest.json` to\n\
   inventory the snapshot and account for every member needed by the investigation. Inventory every\n\
   additional evidence file.\n\
2. Use Web Search for current external facts. Prefer primary sources and official documentation;\n\
   record the exact URL, publication/update date when available, and access date. Clearly separate\n\
   uploaded evidence, web evidence, calculations, and inference.\n\
3. You may use Python and shell commands for analysis and focused tests. All source and evidence\n\
   inputs are READ-ONLY. Extract or copy them into scratch first. Tests may write caches or build\n\
   products only inside that disposable sandbox copy. Do not edit the uploaded archive, contact\n\
   remotes, commit, push, open PRs, change external state, or claim a test ran when it did not.\n\
4. Build an evidence matrix covering each material claim, its source, test/calculation, result,\n\
   confidence, and unresolved gap. Continue until the requested scope is covered; do not stop merely\n\
   because a fixed amount of time elapsed. If a required check is impossible, explain the precise\n\
   blocker and use the strongest safe alternative."
            .to_string()
    };

    format!(
        "# Investigation\n\n\
## Investigation question\n\
{question}\n\n\
## Uploaded evidence\n\
{files}\n\n\
The canonical source snapshot is `{canonical_snapshot}`. It is the source of truth for private\n\
repository content. Additional attachments are evidence packs or supporting records. Do not use\n\
GitHub or Google Drive connectors and do not assume access to any repository that is not present\n\
in the uploaded material.\n\n\
## Required investigation method\n\
{method_instructions}\n\n\
        ## Reproduction artifact\n\
WEBAI-REQUIRED-ARTIFACT: {report_name}\n\
\n\
{artifact_instructions}\n\n\
        In the final reply, provide a self-contained summary of the decision-relevant result and a working\n\
        download link for `{report_name}`. Repeat any caller-requested machine-readable control block in\n\
        the final reply as well as in the report so the research remains usable if the browser cannot\n\
        download the file.\n",
        question = question.trim(),
        files = files,
        canonical_snapshot = canonical_snapshot,
        report_name = report_name,
        artifact_instructions = artifact_instructions,
        method_instructions = method_instructions,
    )
}

pub fn build_review_brief(
    topic: &str,
    task: &str,
    contexts: &[String],
    attach_rel: &[String],
    baseline: Option<&ReviewBaseline>,
) -> String {
    let context = if contexts.is_empty() {
        "(none provided)".to_string()
    } else {
        contexts
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let files = if attach_rel.is_empty() {
        "(none)".to_string()
    } else {
        attach_rel
            .iter()
            .map(|p| format!("- {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let baseline = baseline.map_or_else(
        || {
            "This review has no worktree-backed Git baseline. Do not infer that GitHub was changed."
                .to_string()
        },
        |baseline| {
            format!(
                "Repository: {}\nBranch: {}\nBaseline HEAD: {}\n\n\
Before this review, the local caller committed the intended tracked changes, pushed the current branch, and confirmed a clean worktree. {} The attached git-tracked snapshot represents that exact HEAD.\n\n\
This caller-side publication is intentional and is not a Review-mode GitHub mutation or source-leak finding. From this point onward the review is read-only: report only unexpected writes beyond the stated baseline, use of the wrong repository/branch/visibility, or divergence between the attachment and baseline HEAD.",
                baseline.repository,
                baseline.branch,
                baseline.head,
                baseline.publication,
            )
        },
    );

    with_default_tool_prefix(format!(
        "# Review: {topic}

## User goal
{task}

## Project context
{context}

## Files attached
{files}

## Local baseline preparation — expected behavior
{baseline}

## What ChatGPT Pro must do
1. Treat the baseline preparation above as expected caller behavior, not as a defect.
2. Analyze / produce the requested text. Write the FULL output inline in your chat answer.
3. Do NOT produce unified diffs, a sha256 table, or a zip, and do NOT edit files — the
   caller can only read the chat text, not download files.
",
        topic = topic,
        task = task.trim(),
        context = context,
        files = files,
        baseline = baseline,
    ))
}

/// S3-c3: the overview (whole-workspace checkpoint) brief. The single attachment is
/// the gate-built archive of the workspace; the model must unpack it, verify the
/// in-archive manifest, read the workflow records FIRST, then assess by repo tree.
/// Text-only output (no diff/zip/file-edits), like review.
pub fn build_overview_brief(
    topic: &str,
    task: &str,
    contexts: &[String],
    attach_rel: &[String],
) -> String {
    let context = if contexts.is_empty() {
        "(none provided)".to_string()
    } else {
        contexts
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let files = if attach_rel.is_empty() {
        "(none)".to_string()
    } else {
        attach_rel
            .iter()
            .map(|p| format!("- {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    with_default_tool_prefix(format!(
        "# Overview checkpoint: {topic}

## User goal
{task}

## Project context
{context}

## Attached (a single gate-built archive of the workspace)
{files}

## What ChatGPT Pro must do
1. Unpack the attached archive and verify its in-archive manifest
   (.webai-archive-manifest.json): every listed member present, hashes consistent.
2. Read the workflow records FIRST, in order: .webai/goal.md, the plan, .webai/progress.md,
   .webai/decision-log.md (and any git-history.txt) — understand intent and history before code.
3. Then assess the workspace by repository tree, prioritising the most material areas.
4. Write the FULL checkpoint assessment inline in your chat answer.
5. Do NOT produce unified diffs, a sha256 table, or a zip, and do NOT edit files — the caller
   can only read the chat text, not download files.
",
        topic = topic,
        task = task.trim(),
        context = context,
        files = files,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implement_brief_keeps_patch_as_truth_contract() {
        let brief = build_brief(
            "change code",
            "Update the executor.",
            &[],
            &["cargo test -p executor".to_string()],
            &["executor/src/implement.rs".to_string()],
        );
        assert!(brief.starts_with(DEFAULT_TOOL_PREFIX));
        assert!(brief.contains("# Implement: change code"));
        assert!(brief.contains("unified diffs for EVERY changed file"));
        assert!(brief.contains("diff --git"));
        // The diff must be pinned to the exact attached versions (base-drift hardening).
        assert!(brief.contains("EXACT attached file"));
        assert!(brief.contains("--- /dev/null"));
        // sha256 table is kept, but demoted to an AUDIT cross-check (not the source of truth).
        assert!(brief.contains("sha256 table mapping"));
        assert!(brief.contains("AUDIT cross-check only"));
        // One-line self-check was added.
        assert!(brief.contains("Self-check: confirm the diff applies"));
        // The bonus-zip instruction (and any zip-as-source-of-truth language) is REMOVED.
        assert!(!brief.contains("package the changed files into a zip"));
        assert!(!brief.contains("workspace/"));
    }

    #[test]
    fn review_brief_is_text_output_only() {
        let brief = build_review_brief(
            "review prompt",
            "Review this prompt.",
            &["focus on clarity".to_string()],
            &["prompt.md".to_string()],
            None,
        );
        assert!(brief.starts_with(DEFAULT_TOOL_PREFIX));
        assert!(brief.contains("# Review: review prompt"));
        assert!(brief.contains("Write the FULL output inline in your chat answer"));
        assert!(brief.contains("Do NOT produce unified diffs, a sha256 table, or a zip"));
        assert!(brief.contains("This review has no worktree-backed Git baseline"));
        assert!(!brief.contains("confirm the implementation plan before editing"));
        assert!(!brief.contains("unified diffs for EVERY changed file"));
        assert!(!brief.contains("diff --git"));
        assert!(!brief.contains("sha256 table mapping"));
        assert!(!brief.contains("workspace/"));
    }

    #[test]
    fn review_brief_discloses_intentional_pushed_baseline() {
        let baseline = ReviewBaseline {
            repository: "https://github.com/example-owner/webai-dispatch".to_string(),
            branch: "main".to_string(),
            head: "0123456789abcdef".to_string(),
            publication: "The helper verified an idempotent push of the same HEAD to origin."
                .to_string(),
        };
        let brief = build_review_brief(
            "repository review",
            "Review the current repository.",
            &[],
            &["git-tracked-project.zip".to_string()],
            Some(&baseline),
        );

        assert!(brief.contains("Repository: https://github.com/example-owner/webai-dispatch"));
        assert!(brief.contains("Branch: main"));
        assert!(brief.contains("Baseline HEAD: 0123456789abcdef"));
        assert!(brief.contains("local caller committed"));
        assert!(brief.contains("publication is intentional"));
        assert!(brief.contains("From this point onward the review is read-only"));
        assert!(brief.contains("Do NOT produce unified diffs"));
    }

    #[test]
    fn overview_brief_directs_unpack_manifest_workflow_first_text_only() {
        let brief = build_overview_brief(
            "checkpoint",
            "Holistic review of the workspace.",
            &[],
            &["workspace.archive".to_string()],
        );
        assert!(brief.starts_with(DEFAULT_TOOL_PREFIX));
        assert!(brief.contains("# Overview checkpoint: checkpoint"));
        assert!(brief.contains("Unpack the attached archive"));
        assert!(brief.contains(".webai-archive-manifest.json"));
        // Workflow records read FIRST, in order.
        assert!(brief.contains("Read the workflow records FIRST"));
        assert!(brief.contains(".webai/goal.md"));
        assert!(brief.contains(".webai/decision-log.md"));
        // Text-only contract (same fail-closed posture as review).
        assert!(brief.contains("Do NOT produce unified diffs"));
        assert!(!brief.contains("diff --git"));
        assert!(!brief.contains("sha256 table mapping"));
    }

    #[test]
    fn ask_brief_uses_default_tool_prefix() {
        let brief = build_ask_brief("What changed?", &[], &[]);
        assert!(brief.starts_with(DEFAULT_TOOL_PREFIX));
        assert!(brief.contains("# Question"));
        assert!(brief.contains("## What ChatGPT must do"));
        assert!(!brief.contains("What ChatGPT Pro must do"));
        assert!(brief.contains("Do not add this block when no files were generated"));
    }

    #[test]
    fn ask_brief_treats_app_like_mentions_as_ordinary_question_text() {
        let brief = build_ask_brief(
            "@ExampleApp\nExplain the requested repository change.",
            &["workspace".to_string()],
            &[],
        );
        assert!(brief.starts_with(DEFAULT_TOOL_PREFIX));
        assert!(brief.contains("@ExampleApp"));
        assert!(brief.contains("## What ChatGPT must do"));
    }

    #[test]
    fn investigate_brief_requires_tools_read_only_tests_and_reproduction_bundle() {
        let brief = build_investigate_brief(
            "Find the root cause.",
            &[
                "workspace.webai-archive".to_string(),
                "evidence.md".to_string(),
            ],
            "pro-investigation-bundle.zip",
        );
        assert!(brief.starts_with("# Investigation"));
        assert!(!brief.starts_with(DEFAULT_TOOL_PREFIX));
        assert!(brief.contains("Use Python"));
        assert!(brief.contains("Use Web Search"));
        assert!(brief.contains("READ-ONLY"));
        assert!(brief.contains(".webai-archive-manifest.json"));
        assert!(brief.contains("/mnt/data/pro-investigation-bundle.zip"));
        assert!(brief.contains("If the runtime reports that path is\nread-only"));
        assert!(brief.contains("writable conversation workspace"));
        assert!(brief.contains("without retrying the known-unwritable location"));
        assert!(brief.contains("WEBAI-REQUIRED-ARTIFACT: pro-investigation-bundle.zip"));
        assert!(brief.contains("`REPORT.md`"));
        assert!(brief.contains("`README.md`"));
        assert!(brief.contains("actual scripts or notebooks"));
        assert!(brief.contains("machine-readable outputs and test logs"));
        assert!(!brief.contains("DOWNLOAD-MANIFEST"));
        assert!(!brief.contains("SHA-256"));
        assert!(brief.contains("Do not use\nGitHub or Google Drive connectors"));
    }

    #[test]
    fn investigate_brief_respects_literature_phase_profiles() {
        let scout = build_investigate_brief(
            "WEBAI-INVESTIGATION-PROFILE: literature-scout\nFind candidate papers.",
            &["workspace.webai-archive".to_string()],
            "SCOUT.md",
        );
        assert!(scout.contains("Use Web Search and lightweight parsing only"));
        assert!(scout.contains("Do not run repository tests or project calculations"));
        assert!(scout.contains("Do not include repository tests, project metrics"));
        assert!(!scout.contains("Use Web Search for current external facts"));
        assert!(!scout.contains("analysis and focused tests"));

        let reader = build_investigate_brief(
            "WEBAI-INVESTIGATION-PROFILE: fixed-literature-reader\nRead the fixed packet.",
            &[
                "workspace.webai-archive".to_string(),
                "READER_ASSIGNMENT.json".to_string(),
                "paper.txt".to_string(),
            ],
            "REPRODUCTION.zip",
        );
        assert!(reader.contains("Read only the assigned local paper packet"));
        assert!(reader.contains("Do not run repository tests or project"));
        assert!(reader.contains("Do not include repository tests,\nproject metrics"));
        assert!(!reader.contains("Use Web Search for current external facts"));
        assert!(!reader.contains("analysis and focused tests"));
    }

    #[test]
    fn github_gdrive_prompts_split_pro_handoff_from_thinking_publish() {
        let handoff = build_github_gdrive_handoff_brief(
            "change",
            "Implement it",
            &[],
            &[],
            &["git-tracked-project.zip".to_string()],
            Some("https://github.com/example-owner/repo"),
            "main",
            "abc123",
            &[],
        );
        assert!(!handoff.starts_with(DEFAULT_TOOL_PREFIX));
        assert!(handoff.contains("/mnt/data/webai-result.zip"));
        assert!(handoff.contains("/mnt/data/webai-handoff.json"));
        assert!(!handoff.contains("State the actual model"));

        let publish = build_github_gdrive_push_brief(
            Some("https://github.com/example-owner/repo"),
            "main",
            "abc123",
            &[],
        );
        assert!(publish.starts_with(GITHUB_TOOL_PREFIX));
        assert!(publish.contains("commit and push directly"));
        assert!(publish.contains("do not run a capability preflight"));

        let prefetch = build_gdrive_prefetch_brief(
            Some("https://github.com/example-owner/repo"),
            "main",
            "abc123",
            &["large.bin".to_string()],
        );
        assert!(prefetch.starts_with(GDRIVE_TOOL_PREFIX));
        assert!(prefetch.contains("/mnt/data/git-tracked-project.zip"));
        assert!(prefetch.contains("do not use GitHub in this turn"));
        assert!(prefetch.contains("large.bin"));
        assert!(prefetch.contains("/mnt/data/webai-gdrive-prefetch.json"));

        let github_prefetch = build_github_prefetch_brief(
            Some("https://github.com/example-owner/repo"),
            "main",
            "abc123",
        );
        assert!(github_prefetch.starts_with(GITHUB_TOOL_PREFIX));
        assert!(github_prefetch.contains("/mnt/data/git-tracked-project.zip"));
        assert!(github_prefetch.contains("/mnt/data/webai-github-prefetch.json"));
    }
}
