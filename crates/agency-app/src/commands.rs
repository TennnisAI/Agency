use agency_core::git::{self, CommitFile, FileChange, FileDiff};
use agency_core::merge::MergeOutcome;
use agency_core::profile::AgentProfile;
use agency_core::registry::{Issue, IssuePatch, IssueStatus, Project, ReviewComment};
use agency_core::term::SessionStatus;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tauri::State;

use crate::popout::Stream;

use crate::state::{
    AgentTabSpawn, AppState, DiscardSummary, FilesConfigDto, KnowledgeConfigDto, McpImportResult,
    MergePreview, ProviderSettings, RaceAttempt, RestoredRun, RunInfo, RunScriptConfigDto,
    RunScriptStatusDto, RunSessionInfo,
};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalChunk {
    pub b64: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessDto {
    pub state: String,
    pub stageable: bool,
    pub dirty: bool,
    /// Why the dirty checkout cannot be committed from the setup dialog (a merge
    /// stopped on conflicts, say), or `None`. Only asked of a dirty checkout,
    /// the one case where the dialog offers "Commit now".
    pub blocked: Option<String>,
}

fn readiness_dto(r: agency_core::setup::RepoReadiness, path: &std::path::Path) -> ReadinessDto {
    use agency_core::setup::RepoReadiness::*;
    let dto = |state: &str, stageable, dirty| ReadinessDto {
        state: state.into(),
        stageable,
        dirty,
        blocked: None,
    };
    match r {
        Missing => dto("missing", false, false),
        NotARepo => dto("notARepo", false, false),
        NoCommits { stageable } => dto("noCommits", stageable, false),
        Ready { dirty } => ReadinessDto {
            // A probe that fails leaves "Commit now" on offer: the commit runs
            // the same check and reports the failure itself.
            blocked: if dirty {
                agency_core::setup::checkout_commit_blocker(path).ok().flatten()
            } else {
                None
            },
            ..dto("ready", false, dirty)
        },
    }
}

// NOTE on async: read-only / polled commands are `async fn` so Tauri runs them
// on the async runtime instead of the main thread — sync commands execute on
// the main thread, and these shell out to git or round-trip the terminal
// daemon, so they stacked up behind the 1-2s polls and stalled anything queued
// after them (IPC responses, tray, window chrome) for up to a second. Mutating
// commands stay sync on purpose: the main thread serializes them, which
// doubles as a lock against concurrent git index writes.
//
// A mutating command may go async once something else provides that mutual
// exclusion. The gates that stand in for the main thread, and what each covers:
//
//   worktree_gate  one at a time across the app: `create_run` and the
//                  teardowns, which add and remove git worktrees.
//   repo_gates     per project: the merge family, and every mutating `git_*`
//                  command pointed at that project's own checkout (a
//                  `project:<id>` target, a terminal, an agent with no worktree
//                  of its own). They all write the one index the merge moves.
//   spawn_gates    per session: `rerun`, `ensure_run_active` and `stop_run`,
//                  which kill and respawn a session the daemon registers by id.
//   loop_gate      one at a time across the app: every loop transition,
//                  including the driver's own spawns.
//
// A mutating command that writes no index and spawns nothing (`stop_loop`,
// settings, the registry-only commands) needs none of them.
#[tauri::command]
pub async fn list_projects(state: State<'_, AppState>) -> Result<Vec<Project>, String> {
    state.list_projects().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_project(
    state: State<'_, AppState>,
    name: String,
    repo_path: String,
) -> Result<Project, String> {
    state.add_project(&name, std::path::Path::new(&repo_path)).map_err(|e| e.to_string())
}

// ── workspace (the pinned notes/journal project) ────────────────────────────

#[tauri::command]
pub async fn get_workspace(state: State<'_, AppState>) -> Result<Option<Project>, String> {
    state.get_workspace().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn default_workspace_location(state: State<'_, AppState>) -> Result<String, String> {
    Ok(state.default_workspace_location().to_string_lossy().into_owned())
}

#[tauri::command]
pub fn create_workspace(
    state: State<'_, AppState>,
    path: String,
    use_git: bool,
) -> Result<Project, String> {
    state.create_workspace(std::path::Path::new(&path), use_git).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn move_workspace(state: State<'_, AppState>, new_path: String) -> Result<Project, String> {
    state.move_workspace(std::path::Path::new(&new_path)).map_err(|e| e.to_string())
}

// async (not sync): closing a project kills every agent's session, shell and
// extra tabs, one daemon round-trip each. On the main thread a busy project
// froze the window until the last kill came back (see the main-thread note
// above); `on_progress` names the agent it is stopping meanwhile.
#[tauri::command]
pub async fn close_project(
    state: State<'_, AppState>,
    id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .close_project_with_progress(&id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// async + progress for the same reason `discard_run` is, only more so: this is
// that teardown once per agent in the project — worktree removal and all — so
// it is the slowest one in the app. `delete_project_with_progress` takes the
// worktree_gate per run, standing in for the main-thread serialization it used
// to get for free.
#[tauri::command]
pub async fn delete_project(
    state: State<'_, AppState>,
    id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .delete_project_with_progress(&id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

/// Point a project at the folder its source moved to. Nothing on disk is
/// touched: this rewrites the recorded path and repairs the agents' worktree
/// links, which record absolute paths and so broke with the move.
///
/// async for the same reason `delete_project` above is: `repair()` shells out
/// to `git worktree list --porcelain` and then one `git worktree repair` over
/// every worktree path, with a `read_dir` and a `read_to_string` per
/// candidate. Sync, all of that ran on the main thread, so a project with many
/// agents — or a folder just remounted from a slow network volume — froze the
/// whole UI until it finished.
#[tauri::command]
pub async fn relocate_project(
    state: State<'_, AppState>,
    id: String,
    new_path: String,
) -> Result<Project, String> {
    state.relocate_project(&id, std::path::Path::new(&new_path)).map_err(|e| e.to_string())
}

/// Recolor a project's sidebar icon. `color` must be a palette accent name
/// (see `PROJECT_COLORS`); anything else is rejected by the registry.
#[tauri::command]
pub fn set_project_color(
    state: State<'_, AppState>,
    id: String,
    color: String,
) -> Result<(), String> {
    state.set_project_color(&id, &color).map_err(|e| e.to_string())
}

// async: creating a workspace shells out to `git worktree add`, which checks
// out the whole tree — seconds to minutes on a large repo. As a sync command
// that ran on the main thread and froze the entire UI until it finished. Async
// runs it on the async runtime, and progress streams back over `on_progress` so
// the UI shows the checkout advancing. `create_run_spec` holds `worktree_gate`
// to replace the main-thread serialization this used to rely on.
/// Validate a model id on its way in from the UI. Every command that starts an
/// agent goes through here, so nothing reaches an argv without being checked
/// once, in one place.
fn checked_model(model: Option<String>) -> Result<Option<String>, String> {
    match model {
        Some(m) => crate::agent_catalog::sanitize_model(&m),
        None => Ok(None),
    }
}

/// The same check for every attempt in a race. A bad id fails the whole race
/// rather than quietly dropping one attempt's model: a race whose attempts did
/// not run on the models asked for compares the wrong things.
fn checked_attempts(attempts: Vec<RaceAttempt>) -> Result<Vec<RaceAttempt>, String> {
    attempts
        .into_iter()
        .map(|a| {
            Ok(RaceAttempt {
                agent: a.agent,
                model: checked_model(a.model)?,
                custom_agent: a.custom_agent,
            })
        })
        .collect()
}

#[tauri::command]
pub async fn create_run(
    state: State<'_, AppState>,
    project_id: String,
    prompt: String,
    agent: String,
    model: Option<String>,
    custom_agent: Option<String>,
    base: String,
    merge_target: Option<String>,
    // Absent = the historical behaviour: cut a worktree. `false` runs the agent
    // in the project's own checkout on its current branch.
    worktree: Option<bool>,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<RunInfo, String> {
    let model = checked_model(model)?;
    state
        .create_run_as(
            &project_id,
            &prompt,
            &agent,
            model.as_deref(),
            custom_agent.as_deref(),
            &base,
            merge_target.as_deref(),
            worktree.unwrap_or(true),
            move |p| {
                let _ = on_progress.send(p);
            },
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_loop(
    state: State<'_, AppState>,
    project_id: String,
    prompt: String,
    agent: String,
    model: Option<String>,
    custom_agent: Option<String>,
    base: String,
    merge_target: Option<String>,
    check_command: String,
    max_attempts: u32,
    max_wall_secs: Option<u64>,
    max_tokens: Option<u64>,
) -> Result<RunInfo, String> {
    let model = checked_model(model)?;
    state
        .create_loop(
            &project_id,
            &prompt,
            &agent,
            model.as_deref(),
            custom_agent.as_deref(),
            &base,
            merge_target.as_deref(),
            &check_command,
            max_attempts,
            max_wall_secs,
            max_tokens,
        )
        .map_err(|e| e.to_string())
}

// async: this contends on `loop_gate`, which the watcher thread can hold across
// a multi-second daemon spawn. As a sync command it would block the main thread
// (freezing the UI) for that whole wait; async runs it on the async runtime. It
// writes no git index, so it doesn't need the main-thread serialization the
// note above relies on.
#[tauri::command]
pub async fn stop_loop(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.stop_loop(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_project_branches(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<agency_core::git::ProjectBranches, String> {
    state.list_project_branches(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_terminal(state: State<'_, AppState>, project_id: String) -> Result<RunInfo, String> {
    state.create_terminal(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn agent_installed(state: State<'_, AppState>, agent: String) -> Result<bool, String> {
    state.agent_installed(&agent).map_err(|e| e.to_string())
}

/// The Settings diagnostics rows: each enabled agent CLI's resolved path,
/// local `--version` and install method (see `agent_diag`). Reads the disk
/// and runs local binaries only; no network. On the blocking pool because the
/// version runs take ~1s each for the node-backed CLIs.
#[tauri::command]
pub async fn agent_cli_info(
    state: State<'_, AppState>,
) -> Result<Vec<crate::agent_diag::AgentCliInfo>, String> {
    let profiles: Vec<(String, String)> = state
        .list_profiles()
        .map_err(|e| e.to_string())?
        .into_iter()
        // The shell profile is the user's own shell, not an agent CLI; a
        // version row for it would be diagnostics about zsh.
        .filter(|p| p.name != crate::state::SHELL_AGENT)
        .map(|p| (p.name, p.command))
        .collect();
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return Ok(Vec::new());
    };
    tauri::async_runtime::spawn_blocking(move || crate::agent_diag::diagnose(&profiles, &home))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_install_terminal(
    state: State<'_, AppState>,
    project_id: String,
    agent: String,
    command: String,
) -> Result<RunInfo, String> {
    state.create_install_terminal(&project_id, &agent, &command).map_err(|e| e.to_string())
}

/// Ask to quit, through the same confirmation the native menu's Quit and the
/// tray use. For the platforms where the menu is drawn by the frontend
/// (Linux), whose Quit item has no native handler to route through.
#[tauri::command]
pub fn request_quit(app: tauri::AppHandle) {
    crate::lifecycle::request_quit(&app);
}

/// Quit for real, once the user has answered the styled in-app quit dialog
/// (see lifecycle::request_quit). `agents` is the answer's, from the prompt
/// the dialog was sent, so the frontend never decides what a button means.
#[tauri::command]
pub fn quit(app: tauri::AppHandle, agents: crate::lifecycle::Agents) {
    crate::lifecycle::quit(&app, agents);
}

/// Derive a short title for a run from its first prompt, and when the branch is
/// still the empty-prompt `agent/<id>` fallback, rename it to match (AGE-183).
/// No-ops if the run is already titled.
#[tauri::command]
pub fn set_run_title(
    state: State<'_, AppState>,
    id: String,
    first_prompt: String,
) -> Result<(), String> {
    state.apply_first_prompt(&id, &first_prompt).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_runs(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Vec<RunInfo>, String> {
    state.list_runs(&project_id).map_err(|e| e.to_string())
}

// async (not sync): tearing an agent down stops its session, waits on the
// terminal daemon and hands git a worktree that can be a whole dependency tree
// to unlink — seconds to tens of seconds. Sync ran that on the main thread, so
// the entire window froze with no repaint until it finished (see the
// main-thread note at the top of this file). `on_progress` streams the step it
// is on, the same channel shape clone and push report through.
#[tauri::command]
pub async fn discard_run(
    state: State<'_, AppState>,
    id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .discard_run_with_progress(&id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

/// Discard every archived run in a project at once. The UI confirms first; a
/// partial sweep still returns Ok so the caller can report what went and what
/// didn't (see AppState::discard_archived_runs). Async for the same reason
/// `discard_run` is, only more so — this is that teardown once per archived run.
#[tauri::command]
pub async fn discard_archived_runs(
    state: State<'_, AppState>,
    project_id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<DiscardSummary, String> {
    state
        .discard_archived_runs_with_progress(&project_id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// async for the same reason `ensure_run_active` is: stopping a looping run
// takes `loop_gate`, which the loop watcher can hold across a slow daemon
// spawn, and the kills themselves are daemon round-trips. It creates no
// worktree and writes no git index — the loop transition it does make is
// already covered by `loop_gate` — so it is safe off the main thread.
#[tauri::command]
pub async fn stop_run(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.stop_run(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn run_preview(
    state: State<'_, AppState>,
    id: String,
    lines: usize,
) -> Result<String, String> {
    state.run_preview(&id, lines).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn attach_run(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    id: String,
    cols: u16,
    rows: u16,
    on_chunk: Channel<TerminalChunk>,
) -> Result<(), String> {
    state
        // Attach at the frontend's real FitAddon dims so the daemon builds its
        // snapshot at the geometry xterm is already showing. Passing a placeholder
        // here made the snapshot paint at the wrong width, and the follow-up resize
        // then forced a reflow that stacked a second, mis-aligned frame ("decomposed"
        // output on switch-in).
        .attach_run(&id, cols.max(1), rows.max(1), move |bytes| {
            let _ = on_chunk.send(TerminalChunk { b64: STANDARD.encode(&bytes) });
        })
        .map_err(|e| e.to_string())?;
    reg.owners.lock().unwrap().attached(Stream::Agent(id), webview.label());
    Ok(())
}

// Only from the window holding the attach: see `popout::Owners`, which is what
// keeps a popped-out agent handed back to the main window from going blank there.
#[tauri::command]
pub fn detach_run(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    id: String,
) {
    if reg.owners.lock().unwrap().detach(&Stream::Agent(id.clone()), webview.label()) {
        state.detach_run(&id);
    }
}

#[tauri::command]
pub fn run_input(state: State<'_, AppState>, id: String, data: String) -> Result<(), String> {
    state.run_input(&id, data.as_bytes()).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn resize_run(
    state: State<'_, AppState>,
    id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    state.resize_run(&id, cols, rows).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn run_status(state: State<'_, AppState>, id: String) -> Result<SessionStatus, String> {
    state.run_status(&id).map_err(|e| e.to_string())
}

// async: a rerun is a kill plus a spawn, two daemon round-trips, and on the
// main thread the window sat still for both. `AppState::rerun` holds this
// session's `spawn_gates` entry, which is the mutual exclusion the main thread
// used to provide: without it two overlapping reruns would leave two agent
// processes with only the second one registered.
#[tauri::command]
pub async fn rerun(state: State<'_, AppState>, id: String) -> Result<RunInfo, String> {
    state.rerun(&id).map_err(|e| e.to_string())
}

// async: an active-loop run makes this take `loop_gate`, which the watcher can
// hold across a slow daemon spawn. Run off the main thread so waiting on the
// gate (or the session round-trip) can't freeze the UI. It creates no worktree
// and writes no git index — it only revives/keeps a daemon session — so it is
// safe off the main thread.
#[tauri::command]
pub async fn ensure_run_active(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.ensure_run_active(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_status(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<Vec<FileChange>, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    git::status(&wt).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_diff(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    staged: bool,
) -> Result<String, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    git::diff(&wt, &path, staged).map_err(|e| e.to_string())
}

// The mutating git commands below are async and go through `git_mutate` rather
// than `git_root`. Every one of them can be pointed at the project's own
// checkout (a `project:<id>` target, a terminal, an agent working without a
// worktree), and that is the checkout the merge family moves between branches,
// so `git_mutate` holds the project's gate for exactly those targets. An
// agent's private worktree has an index of its own and is written unguarded,
// the way it always was.
#[tauri::command]
pub async fn git_stage(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
) -> Result<(), String> {
    state.git_mutate(&task_id, |wt| git::stage(wt, &path)).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_unstage(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
) -> Result<(), String> {
    state.git_mutate(&task_id, |wt| git::unstage(wt, &path)).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_stage_all(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state.git_mutate(&task_id, agency_core::git::stage_all).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_unstage_all(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state.git_mutate(&task_id, agency_core::git::unstage_all).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_discard(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    untracked: bool,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::discard(wt, &path, untracked))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_discard_all(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state.git_mutate(&task_id, agency_core::git::discard_all).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_commit(
    state: State<'_, AppState>,
    task_id: String,
    message: String,
) -> Result<(), String> {
    state.git_mutate(&task_id, |wt| git::commit(wt, &message)).map_err(|e| e.to_string())
}

// async (not sync): a push round-trips the network for as long as the upload
// takes — seconds to minutes for a large changeset. A sync command runs on the
// main thread and froze the whole UI mid-push; async runs it off-thread and
// streams `--progress` to the panel so the user sees movement (like clone).
#[tauri::command]
pub async fn git_push(
    state: State<'_, AppState>,
    task_id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .push_run(&task_id, move |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// Stops the push (or the push half of a sync) running against this run's
// worktree by killing the git it is waiting on. Sync and trivial for the same
// reason as `cancel_clone`: it only flips a flag, and it has to be answered
// while the push it cancels still holds the async runtime. `git_push` then
// fails with "cancelled", which is the user's own doing and not a failure to
// report; nothing is cleaned up, since a killed push leaves origin unchanged.
#[tauri::command]
pub fn cancel_push(state: State<'_, AppState>, task_id: String) {
    state.cancel_push(&task_id);
}

// async, streamed: same as `git_push`, but reconciles both directions before
// pushing (VS Code-style "Sync Changes"). Returns `Diverged` when the branch
// can't fast-forward so the UI can offer to rebase instead of failing outright.
// Gated, unlike push: the pull half rewrites the working tree.
#[tauri::command]
pub async fn git_sync(
    state: State<'_, AppState>,
    task_id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<git::SyncOutcome, String> {
    state
        .sync_run(&task_id, move |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// What the sign-in prompt asks for when a push, pull or fetch is turned away
// for want of a credential: `None` when origin isn't an HTTP(S) remote, where a
// password can't help and the failure stays in the banner. async: it shells
// out to git, which must never run on the main thread.
#[tauri::command]
pub async fn git_auth_target(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<Option<agency_core::gitauth::AuthTarget>, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    Ok(agency_core::gitauth::target(&wt))
}

// Checks the credential against origin, then keeps it for the action the panel
// retries next. async: it round-trips the network.
#[tauri::command]
pub async fn git_sign_in(
    state: State<'_, AppState>,
    task_id: String,
    username: String,
    password: String,
) -> Result<(), String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    agency_core::gitauth::sign_in(&wt, username.trim(), &password).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_set_remote(
    state: State<'_, AppState>,
    task_id: String,
    url: String,
) -> Result<(), String> {
    state.git_mutate(&task_id, |wt| git::set_origin(wt, url.trim())).map_err(|e| e.to_string())
}

// async: both round-trip the network (fetch/pull), which must never run on the
// main thread — a slow or offline remote would freeze the UI otherwise. Only
// `pull` takes the checkout gate: a fetch writes refs, not the working tree, and
// gating it would park a merge behind a slow remote for nothing.
#[tauri::command]
pub async fn git_fetch(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    git::fetch(&wt).map_err(|e| e.to_string())
}

/// The fetch half of "refresh", done for the user instead of by them: the
/// Source Control panel calls this when it opens and when the window regains
/// focus, so ahead/behind is already current by the time it is read. Throttled
/// and backed off per project in `AppState` (shared with the background sweep),
/// which is why the panel can call it freely.
///
/// A worktree shares its project's object store and remote-tracking refs, so
/// this fetches the project once however many agents are running in it.
/// Deliberately quiet: it reports whether a fetch ran, and swallows the failure
/// otherwise. Nobody asked for this fetch, so a remote that is offline or
/// unauthenticated must not put an error banner over the panel — the manual
/// Fetch/⟲ action still surfaces those.
#[tauri::command]
pub async fn git_auto_fetch(state: State<'_, AppState>, task_id: String) -> Result<bool, String> {
    let project = state.project_of(&task_id).map_err(|e| e.to_string())?;
    match state.fetch_project_if_due(&project, crate::state::FETCH_ON_VIEW_AGE) {
        Ok(fetched) => Ok(fetched),
        Err(e) => {
            log::warn!("auto fetch for project {project}: {e}");
            Ok(false)
        }
    }
}

#[tauri::command]
pub async fn git_pull(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state.git_mutate(&task_id, git::pull).map_err(|e| e.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunBranches {
    /// Live current branch of the run's worktree (the "source").
    pub branch: String,
    /// Resolved merge target branch name (the "destination").
    pub base: String,
}

#[tauri::command]
pub async fn run_branches(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<RunBranches, String> {
    let (branch, base) = state.run_branches(&task_id).map_err(|e| e.to_string())?;
    Ok(RunBranches { branch, base })
}

#[tauri::command]
pub fn list_custom_agents(
    state: State<'_, AppState>,
    project_id: Option<String>,
) -> Result<crate::state::CustomAgents, String> {
    state.list_custom_agents(project_id.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_custom_agent(
    state: State<'_, AppState>,
    scope: String,
    project_id: Option<String>,
    id: Option<String>,
    name: String,
    description: String,
    instructions: String,
) -> Result<crate::state::CustomAgentInfo, String> {
    state
        .save_custom_agent(
            &scope,
            project_id.as_deref(),
            id.as_deref(),
            &name,
            &description,
            &instructions,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_custom_agent(
    state: State<'_, AppState>,
    scope: String,
    project_id: Option<String>,
    id: String,
) -> Result<(), String> {
    state.delete_custom_agent(&scope, project_id.as_deref(), &id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_profiles(state: State<'_, AppState>) -> Result<Vec<AgentProfile>, String> {
    state.list_profiles().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_profile(state: State<'_, AppState>, profile: AgentProfile) -> Result<(), String> {
    state.register_profile(profile).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_profile(state: State<'_, AppState>, name: String) -> Result<(), String> {
    state.delete_profile(&name).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn agent_onboarding_needed(state: State<'_, AppState>) -> Result<bool, String> {
    state.agent_onboarding_needed().map_err(|e| e.to_string())
}

/// What the model picker offers per agent (see `AppState::list_agent_models`).
#[tauri::command]
pub fn list_agent_models(
    state: State<'_, AppState>,
) -> Result<Vec<crate::state::AgentModelInfo>, String> {
    state.list_agent_models().map_err(|e| e.to_string())
}

/// Choose the model an agent's runs start on when none is picked for them (see
/// `AppState::set_agent_model`). What the Settings row writes, and nothing else.
#[tauri::command]
pub fn set_agent_model(
    state: State<'_, AppState>,
    agent: String,
    model: Option<String>,
) -> Result<(), String> {
    state.set_agent_model(&agent, model.as_deref()).map_err(|e| e.to_string())
}

/// Ask one agent's CLI what models it has (see `AppState::probe_agent_models`).
/// Async because it runs that CLI: the listing commands take about a second to
/// answer, and a sync command would spend that on the main thread with a menu
/// open in front of it.
///
/// `project_id` is the project the picker is open in, which decides where the
/// listing command runs for a CLI that reads config from its directory.
#[tauri::command]
pub async fn probe_agent_models(
    state: State<'_, AppState>,
    agent: String,
    project_id: Option<String>,
) -> Result<Vec<String>, String> {
    state.probe_agent_models(&agent, project_id.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_agent_catalog(
    state: State<'_, AppState>,
) -> Result<Vec<crate::agent_catalog::CatalogEntryInfo>, String> {
    state.list_agent_catalog().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn enable_agent_profiles(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<(), String> {
    state.enable_agent_profiles(&ids).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn complete_agent_onboarding(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<(), String> {
    state.complete_agent_onboarding(&ids).map_err(|e| e.to_string())
}

// async (not sync): these only read/write the settings KV, never the git index,
// so per the main-thread note above they must run on the async runtime. Keeping
// get_settings sync put it on the main thread right before the (sync) create_run
// on the "New Agent" path, stalling the spawn.
#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<ProviderSettings, String> {
    state.get_settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_settings(
    state: State<'_, AppState>,
    settings: ProviderSettings,
) -> Result<(), String> {
    state.save_settings(&settings).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn merge_preview(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<MergePreview, String> {
    state.merge_preview(&task_id).map_err(|e| e.to_string())
}

// async + progress: `git merge` runs in the project's shared primary checkout —
// a checkout of the base branch and then the merge itself, seconds each on a
// large repo — and on the main thread the window froze for all of it behind a
// modal that could only say "Merging…". The three merge commands hold that
// project's `repo_gates` entry, which is the mutual exclusion the main thread
// used to provide (see the note at the top of this file), and it is shared with
// every mutating `git_*` command pointed at the same checkout.
#[tauri::command]
pub async fn merge_task(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    task_id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<MergeOutcome, String> {
    let outcome = state
        .merge_task_with_progress(&task_id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())?;
    if let MergeOutcome::Conflicts { files } = &outcome {
        let settings = state.notif_settings().unwrap_or_default();
        // The OS's answer, not the webview's: a document blurred by a banner
        // or a panel is not the user having left (see `foreground`).
        let (reported, active) = state.ui_snapshot();
        let focused = crate::foreground::in_front(reported);
        let suppressed =
            crate::notifier::suppressed(&settings, focused, active.as_deref(), &task_id);
        if settings.merge_attention && !suppressed {
            use tauri_plugin_notification::NotificationExt;
            let _ = app
                .notification()
                .builder()
                .title("Merge needs attention")
                .body(format!("{} file(s) conflict", files.len()))
                .show();
        }
    }
    Ok(outcome)
}

// async: read-only, and polled every 3s by the source control panel for as long
// as it shows a worktree agent, merge or no merge. Exactly the shape the note at
// the top of this file says must stay off the main thread.
#[tauri::command]
pub async fn merge_status(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<agency_core::merge::MergeState, String> {
    state.merge_status(&task_id).map_err(|e| e.to_string())
}

// async + progress, under the same gate as `merge_task`: committing a resolved
// merge and putting the checkout back on its old branch both rewrite the
// working tree.
#[tauri::command]
pub async fn finish_merge_task(
    state: State<'_, AppState>,
    task_id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<MergeOutcome, String> {
    state
        .finish_merge_task_with_progress(&task_id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// async + progress, under the same gate: undoing a merge rewrites the working
// tree back, which is as slow as making it.
#[tauri::command]
pub async fn abort_merge_task(
    state: State<'_, AppState>,
    task_id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .abort_merge_task_with_progress(&task_id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// PR commands are async: each one shells out to `gh` (network calls that can
// take seconds) and must not block the main thread.

#[tauri::command]
pub async fn gh_readiness(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<agency_core::gh::GhReadiness, String> {
    state.gh_readiness(&project_id).map_err(|e| e.to_string())
}

/// gh install + auth state with no repo in play — used by the clone dialog to
/// guide the user toward signing in when a clone fails on authentication.
#[tauri::command]
pub async fn gh_auth_readiness() -> Result<agency_core::gh::GhReadiness, String> {
    Ok(agency_core::gh::GhCli::default().auth_readiness())
}

#[tauri::command]
pub async fn create_pr(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<agency_core::gh::PrInfo, String> {
    state.create_pr(&task_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pr_status(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<crate::state::PrStatus, String> {
    state.pr_status(&task_id).map_err(|e| e.to_string())
}

/// True if the text is in the agent's session already, false if it is queued
/// behind the turn the agent is in the middle of (see `crate::sendq`).
#[tauri::command]
pub async fn send_check_feedback(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<bool, String> {
    state.send_check_feedback(&task_id).map_err(|e| e.to_string())
}

// ── In-app PR review ────────────────────────────────────────────────────────

#[tauri::command]
pub async fn pr_detail(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
) -> Result<Option<agency_core::gh::PrDetail>, String> {
    state.pr_detail(&project_id, number).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pr_conflicts(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
) -> Result<crate::state::PrConflicts, String> {
    state.pr_conflicts(&project_id, number).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn gh_current_login(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<String, String> {
    state.gh_current_login(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pr_merge_methods(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<agency_core::gh::MergeMethods, String> {
    state.pr_merge_methods(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn merge_pr(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    method: String,
    delete_branch: bool,
) -> Result<agency_core::gh::PrMergeResult, String> {
    state.merge_pr(&project_id, number, &method, delete_branch).map_err(|e| e.to_string())
}

/// Merge the run's own open pull request on GitHub, pinned to the branch's
/// local tip.
#[tauri::command]
pub async fn merge_run_pr(
    state: State<'_, AppState>,
    task_id: String,
    method: String,
    delete_branch: bool,
) -> Result<agency_core::gh::PrMergeResult, String> {
    state.merge_run_pr(&task_id, &method, delete_branch).map_err(|e| e.to_string())
}

/// Bring the project's copy of the run's base up to origin's, by fast-forward
/// only. Async: it fetches first.
#[tauri::command]
pub async fn pull_run_base(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<agency_core::git::BranchPull, String> {
    state.pull_run_base(&task_id).map_err(|e| e.to_string())
}

/// Delete a merged run's branch from its remote. Best effort by contract: the
/// caller is a merge that has already landed, so a refusal here is a note, not
/// a failed merge.
#[tauri::command]
pub async fn delete_run_remote_branch(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<Vec<String>, String> {
    state.delete_run_remote_branch(&task_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pr_diff(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
) -> Result<Vec<agency_core::gh::PrFileDiff>, String> {
    state.pr_diff(&project_id, number).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pr_review_threads(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
) -> Result<Vec<agency_core::gh::ReviewThread>, String> {
    state.pr_review_threads(&project_id, number).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn submit_pr_review(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    event: String,
    body: Option<String>,
    comments: Vec<agency_core::gh::DraftComment>,
) -> Result<(), String> {
    state
        .submit_pr_review(&project_id, number, &event, body.as_deref(), &comments)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn reply_pr_comment(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    in_reply_to: u64,
    body: String,
) -> Result<(), String> {
    state.reply_pr_comment(&project_id, number, in_reply_to, &body).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn edit_pr(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    title: Option<String>,
    body: Option<String>,
) -> Result<(), String> {
    state.edit_pr(&project_id, number, title.as_deref(), body.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn edit_pr_comment(
    state: State<'_, AppState>,
    project_id: String,
    comment_id: u64,
    body: String,
) -> Result<(), String> {
    state.edit_pr_comment(&project_id, comment_id, &body).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn resolve_pr_thread(
    state: State<'_, AppState>,
    project_id: String,
    thread_id: String,
) -> Result<(), String> {
    state.resolve_pr_thread(&project_id, &thread_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn unresolve_pr_thread(
    state: State<'_, AppState>,
    project_id: String,
    thread_id: String,
) -> Result<(), String> {
    state.unresolve_pr_thread(&project_id, &thread_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pr_number_for_run(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<Option<u64>, String> {
    state.pr_number_for_run(&task_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn create_pr_from_branch(
    state: State<'_, AppState>,
    project_id: String,
    head: String,
    base: Option<String>,
    title: Option<String>,
    body: Option<String>,
) -> Result<agency_core::gh::PrInfo, String> {
    state
        .create_pr_from_branch(
            &project_id,
            &head,
            base.as_deref(),
            title.as_deref(),
            body.as_deref(),
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_race(
    state: State<'_, AppState>,
    project_id: String,
    prompt: String,
    attempts: Vec<RaceAttempt>,
    base: String,
    merge_target: Option<String>,
) -> Result<Vec<RunInfo>, String> {
    let attempts = checked_attempts(attempts)?;
    state
        .create_race(&project_id, &prompt, &attempts, &base, merge_target.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_gh_issues(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Vec<agency_core::gh::IssueItem>, String> {
    let repo = state.project_repo_path(&project_id).map_err(|e| e.to_string())?;
    agency_core::gh::GhCli::default().list_issues(&repo).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_gh_prs(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Vec<agency_core::gh::PrInfo>, String> {
    let repo = state.project_repo_path(&project_id).map_err(|e| e.to_string())?;
    agency_core::gh::GhCli::default().list_prs(&repo).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn create_run_from_issue(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    agent: String,
    model: Option<String>,
) -> Result<RunInfo, String> {
    let model = checked_model(model)?;
    state
        .create_run_from_issue(&project_id, number, &agent, model.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn create_run_from_pr(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    agent: String,
    model: Option<String>,
) -> Result<RunInfo, String> {
    let model = checked_model(model)?;
    state
        .create_run_from_pr(&project_id, number, &agent, model.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn create_pr_review_run(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    agent: String,
    model: Option<String>,
    post_comments: bool,
) -> Result<crate::state::PrAgentRun, String> {
    let model = checked_model(model)?;
    state
        .create_pr_review_run(&project_id, number, &agent, model.as_deref(), post_comments)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn create_pr_conflict_run(
    state: State<'_, AppState>,
    project_id: String,
    number: u64,
    agent: String,
    model: Option<String>,
) -> Result<crate::state::PrAgentRun, String> {
    let model = checked_model(model)?;
    state
        .create_pr_conflict_run(&project_id, number, &agent, model.as_deref())
        .map_err(|e| e.to_string())
}

// ── issues (the local tracker; GitHub issues are create_run_from_issue) ─────

#[tauri::command]
pub async fn list_issues(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Vec<Issue>, String> {
    state.list_issues(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_issue(
    state: State<'_, AppState>,
    project_id: String,
    title: String,
    body: String,
    status: IssueStatus,
) -> Result<Issue, String> {
    state.create_issue(&project_id, &title, &body, status).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_issue(
    state: State<'_, AppState>,
    id: String,
    patch: IssuePatch,
) -> Result<Issue, String> {
    state.update_issue(&id, &patch).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_issue(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.delete_issue(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_issue_sync_config(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<crate::state::IssueSyncDto, String> {
    state.issue_sync_config(&project_id).map_err(|e| e.to_string())
}

/// Write the backlog-sharing setting to the project's *local* config. The
/// tracked `agency.toml` is never written from here: that would leave the
/// user's checkout dirty, which is the condition untracking the issues existed
/// to avoid. See `docs/tracked-issues.md`.
#[tauri::command]
pub fn save_issue_sync_config(
    state: State<'_, AppState>,
    project_id: String,
    sync: bool,
    auto: bool,
    remote: String,
) -> Result<(), String> {
    state.save_issue_sync_config(&project_id, sync, auto, &remote).map_err(|e| e.to_string())
}

/// What `set_project_issue_key` would do, so the settings UI can say it
/// before the user commits: which files move, which are renumbered, and which
/// other projects already use the key.
#[tauri::command]
pub async fn preview_issue_key(
    state: State<'_, AppState>,
    project_id: String,
    key: String,
) -> Result<crate::state::IssueKeyPreview, String> {
    state.preview_issue_key(&project_id, &key).map_err(|e| e.to_string())
}

/// Move this project's tracker onto a different key prefix, renaming its issue
/// files and the references inside them. Returns what moved where.
///
/// Two projects may end up on one key deliberately — two checkouts of one repo
/// sharing one backlog — so this does not refuse a key another project uses.
///
/// async, like `sync_issues`: its first act is taking the sync gate, and a
/// scheduled pass holds that gate across a fetch and a push with no timeout.
/// As a plain `fn` this ran on the main thread, so committing a key while a
/// pass was in flight froze the window for as long as the remote took. The
/// gate and the registry lock are the mutual exclusion the NOTE above asks for.
#[tauri::command]
pub async fn set_project_issue_key(
    state: State<'_, AppState>,
    project_id: String,
    key: String,
) -> Result<agency_core::issuefs::RekeyPlan, String> {
    state.set_project_issue_key(&project_id, &key).map_err(|e| e.to_string())
}

/// Sync the backlog with the remote this project's config names.
///
/// `mode` is `merge` in the steady state. Two already-populated machines
/// syncing for the first time share no history, so `merge` fails there with a
/// message naming both counts, and the UI asks the user for `publish` (this
/// machine seeds the shared tracker) or `adopt` (the other way round).
///
/// async, streamed, for the same reason as `git_sync` right above: a pass
/// fetches and pushes, and as a plain `fn` tauri ran it on the main thread, so
/// every sync froze the window for as long as the remote took to answer.
#[tauri::command]
pub async fn sync_issues(
    state: State<'_, AppState>,
    project_id: String,
    mode: agency_core::issuesync::Mode,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<crate::state::SyncResult, String> {
    state
        .sync_issues(&project_id, mode, move |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// Comments live in the issue file and have more than one writer, so they are
// their own three calls rather than a field of `update_issue`: each one reads
// the file, applies just its change, and returns the issue as it now stands.
// `created_at` is the comment's id within its issue.

#[tauri::command]
pub fn add_issue_comment(
    state: State<'_, AppState>,
    issue_id: String,
    body: String,
) -> Result<Issue, String> {
    state.add_issue_comment(&issue_id, &body).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_issue_comment(
    state: State<'_, AppState>,
    issue_id: String,
    created_at: i64,
    body: String,
) -> Result<Issue, String> {
    state.update_issue_comment(&issue_id, created_at, &body).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_issue_comment(
    state: State<'_, AppState>,
    issue_id: String,
    created_at: i64,
) -> Result<Issue, String> {
    state.delete_issue_comment(&issue_id, created_at).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn start_issue_run(
    state: State<'_, AppState>,
    issue_id: String,
    agent: String,
    model: Option<String>,
    custom_agent: Option<String>,
    base: Option<String>,
    merge_target: Option<String>,
) -> Result<RunInfo, String> {
    let model = checked_model(model)?;
    state
        .start_issue_run(
            &issue_id,
            &agent,
            model.as_deref(),
            custom_agent.as_deref(),
            base.as_deref(),
            merge_target.as_deref(),
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn start_issue_race(
    state: State<'_, AppState>,
    issue_id: String,
    attempts: Vec<RaceAttempt>,
    base: Option<String>,
    merge_target: Option<String>,
) -> Result<Vec<RunInfo>, String> {
    let attempts = checked_attempts(attempts)?;
    state
        .start_issue_race(&issue_id, &attempts, base.as_deref(), merge_target.as_deref())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn start_issue_loop(
    state: State<'_, AppState>,
    issue_id: String,
    agent: String,
    model: Option<String>,
    custom_agent: Option<String>,
    check_command: String,
    max_attempts: u32,
    max_wall_secs: Option<u64>,
    max_tokens: Option<u64>,
    base: Option<String>,
    merge_target: Option<String>,
) -> Result<RunInfo, String> {
    let model = checked_model(model)?;
    state
        .start_issue_loop(
            &issue_id,
            &agent,
            model.as_deref(),
            custom_agent.as_deref(),
            &check_command,
            max_attempts,
            max_wall_secs,
            max_tokens,
            base.as_deref(),
            merge_target.as_deref(),
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_mcp_servers(
    state: State<'_, AppState>,
) -> Result<Vec<agency_core::mcp::McpServer>, String> {
    state.list_mcp_servers().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_mcp_servers(
    state: State<'_, AppState>,
    servers: Vec<agency_core::mcp::McpServer>,
) -> Result<(), String> {
    state.save_mcp_servers(&servers).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn import_mcp_json(
    state: State<'_, AppState>,
    text: String,
) -> Result<McpImportResult, String> {
    state.import_mcp_json(&text).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn authenticate_mcp_server(
    state: State<'_, AppState>,
    project_id: String,
    agent: String,
    name: String,
) -> Result<RunInfo, String> {
    state.authenticate_mcp_server(&project_id, &agent, &name).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn deauthenticate_mcp_server(
    state: State<'_, AppState>,
    agent: String,
    name: String,
) -> Result<(), String> {
    state.deauthenticate_mcp_server(&agent, &name).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_knowledge_config(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<KnowledgeConfigDto, String> {
    state.knowledge_config(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_knowledge_config(
    state: State<'_, AppState>,
    project_id: String,
    graph: bool,
    rebuild_on_merge: bool,
    serve_command: Option<String>,
    build_command: Option<String>,
) -> Result<(), String> {
    state
        .save_knowledge_config(&project_id, graph, rebuild_on_merge, serve_command, build_command)
        .map_err(|e| e.to_string())
}

/// Point a project's graph build at one of the backends `get_knowledge_config`
/// offers, optionally naming a model. Writes the build command; never starts a
/// build, because picking a model is not asking to spend on one.
#[tauri::command]
pub fn set_knowledge_backend(
    state: State<'_, AppState>,
    project_id: String,
    backend: String,
    model: String,
) -> Result<(), String> {
    state.set_knowledge_backend(&project_id, &backend, &model).map_err(|e| e.to_string())
}

/// Start a knowledge-graph build for a project. Returns as soon as the build is
/// running; progress and failure come back through `get_knowledge_config`.
#[tauri::command]
pub fn build_knowledge_graph(state: State<'_, AppState>, project_id: String) -> Result<(), String> {
    state.build_knowledge_graph(&project_id).map_err(|e| e.to_string())
}

/// Stop the knowledge-graph build running for a project. Errors when none is,
/// which the panel shows: the button is only offered while one runs, so being
/// told there is nothing to stop means the state on screen was already stale.
#[tauri::command]
pub fn stop_knowledge_build(state: State<'_, AppState>, project_id: String) -> Result<(), String> {
    state.stop_knowledge_build(&project_id).map_err(|e| e.to_string())
}

/// The Map's drill-down view of the project's knowledge graph. `null` is
/// "no graph built yet", which the tab words from the knowledge config; an
/// error means a graph exists but could not be read, and is shown as itself.
#[tauri::command]
pub fn knowledge_graph_view(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Option<agency_core::graphview::GraphView>, String> {
    state.knowledge_graph_view(&project_id).map_err(|e| e.to_string())
}

/// Open a terminal that installs the graphify tooling. Returns the run so the
/// UI can jump into it and watch the install.
#[tauri::command]
pub fn install_knowledge_tooling(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<RunInfo, String> {
    state.install_knowledge_tooling(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_files_config(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<FilesConfigDto, String> {
    state.files_config(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_files_config(
    state: State<'_, AppState>,
    project_id: String,
    copy: Vec<String>,
) -> Result<(), String> {
    state.save_files_config(&project_id, copy).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_dispatch_tools(state: State<'_, AppState>, project_id: String) -> Result<bool, String> {
    state.dispatch_tools(&project_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_dispatch_tools(
    state: State<'_, AppState>,
    project_id: String,
    on: bool,
) -> Result<(), String> {
    state.set_dispatch_tools(&project_id, on).map_err(|e| e.to_string())
}

/// "Fix with agent" on a conflicted merge: type the conflict into one of this
/// run's own agent sessions rather than spawning a separate resolver. True if
/// it went in now, false if it is queued behind that agent's current turn.
///
/// `session_id` is the agent tab to hand it to — a worktree can host several,
/// and the run's own is not usually the one whose context has anything to do
/// with the merge (AGE-184). Omitted, it goes to whichever session speaks for
/// the run.
#[tauri::command]
pub fn send_merge_conflict(
    state: State<'_, AppState>,
    task_id: String,
    session_id: Option<String>,
) -> Result<bool, String> {
    state.send_merge_conflict(&task_id, session_id.as_deref()).map_err(|e| e.to_string())
}

/// "Fix with a new agent": open a fresh agent tab in this run's worktree,
/// launched on the merge conflict. The alternative to picking one of the
/// agents already there, all of which may be mid-turn on something else
/// (AGE-199). `agent` defaults to the run's own profile.
#[tauri::command]
pub fn spawn_merge_conflict_agent(
    state: State<'_, AppState>,
    task_id: String,
    agent: Option<String>,
) -> Result<AgentTabSpawn, String> {
    state.spawn_merge_conflict_agent(&task_id, agent.as_deref()).map_err(|e| e.to_string())
}

/// "Review" in the agent header (AGE-279): open a fresh agent tab in this
/// run's worktree, launched on a review of its branch before it is merged.
/// `agent` defaults to the run's own profile.
#[tauri::command]
pub fn spawn_branch_review_agent(
    state: State<'_, AppState>,
    task_id: String,
    agent: Option<String>,
) -> Result<AgentTabSpawn, String> {
    state.spawn_branch_review_agent(&task_id, agent.as_deref()).map_err(|e| e.to_string())
}

/// "Fix with an agent" after a failed Rebase & Sync (AGE-245): start an agent
/// on the branch the git panel is showing, told what git said. `task_id` is
/// the panel's token, so the project checkout is covered as well as a run.
#[tauri::command]
pub async fn spawn_sync_fix_agent(
    state: State<'_, AppState>,
    task_id: String,
    agent: String,
    output: String,
) -> Result<crate::state::SyncFixAgent, String> {
    state.spawn_sync_fix_agent(&task_id, &agent, &output).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_parse_diff(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    staged: bool,
) -> Result<FileDiff, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    let raw = agency_core::git::diff(&wt, &path, staged).map_err(|e| e.to_string())?;
    Ok(agency_core::git::parse_diff(&raw))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobSideDto {
    pub b64: String,
    pub size: u64,
    pub too_large: bool,
}

/// Before/after bytes of one file, for changes a text diff can't render.
/// A side is null when the file doesn't exist there (added or deleted).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobSidesDto {
    pub mime: String,
    pub old: Option<BlobSideDto>,
    pub new: Option<BlobSideDto>,
}

fn blob_side_dto(side: git::BlobSide) -> BlobSideDto {
    BlobSideDto { b64: STANDARD.encode(&side.bytes), size: side.size, too_large: side.too_large }
}

/// The two sides of a binary file's change, so the diff viewer can show an image
/// before and after instead of "no textual changes". `hash` selects a commit
/// (against its first parent, or against `from` when given: a checkpoint);
/// without one, `staged` picks HEAD-vs-index or index-vs-working-tree, matching
/// `git_parse_diff`.
#[tauri::command]
pub async fn git_blob_sides(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    staged: bool,
    hash: Option<String>,
    from: Option<String>,
) -> Result<BlobSidesDto, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    let mode = match (hash, from) {
        (Some(to), Some(from)) => {
            // Both go into a `rev:path` argument; only an object id may.
            let is_oid = agency_core::checkpoint::is_oid;
            if !is_oid(&from) || !is_oid(&to) {
                return Err("checkpoints are compared by object id".into());
            }
            git::BlobMode::Between(from, to)
        }
        (Some(h), None) => git::BlobMode::Commit(h),
        (None, _) if staged => git::BlobMode::Staged,
        (None, _) => git::BlobMode::Unstaged,
    };
    let (old, new) = git::blob_sides(&wt, &path, &mode).map_err(|e| e.to_string())?;
    Ok(BlobSidesDto {
        mime: agency_core::files::mime_for(&path).to_string(),
        old: old.map(blob_side_dto),
        new: new.map(blob_side_dto),
    })
}

#[tauri::command]
pub async fn git_stage_hunk(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    hunk_index: usize,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::stage_hunk(wt, &path, hunk_index))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_unstage_hunk(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    hunk_index: usize,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::unstage_hunk(wt, &path, hunk_index))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_log_graph(
    state: State<'_, AppState>,
    task_id: String,
    limit: usize,
) -> Result<Vec<agency_core::git::HistoryItem>, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    agency_core::git::log_graph(&wt, limit).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_branch_info(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<agency_core::git::BranchInfo, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    agency_core::git::branch_info(&wt).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn inspect_repo(
    state: State<'_, AppState>,
    repo_path: String,
) -> Result<ReadinessDto, String> {
    let path = std::path::Path::new(&repo_path);
    Ok(readiness_dto(state.inspect_repo(path), path))
}

/// Whether a project's folder has gone from disk. One `stat`, so the UI can
/// poll it on every surface that would otherwise sit on a loading screen or a
/// git error, which is what a moved or deleted folder used to produce
/// (AGE-203). `inspect_repo` answers this too, but it shells out to git over
/// the whole tree and is far too heavy to ask on a timer.
#[tauri::command]
pub async fn folder_missing(repo_path: String) -> Result<bool, String> {
    Ok(agency_core::setup::folder_missing(std::path::Path::new(&repo_path)))
}

#[tauri::command]
pub fn init_repo(state: State<'_, AppState>, repo_path: String) -> Result<(), String> {
    state.init_repo(std::path::Path::new(&repo_path)).map_err(|e| e.to_string())
}

// Clones a remote repo into a new folder under `parent_dir` and returns the
// absolute path of the clone, ready to be added as a project. `on_progress`
// streams git's download progress to the dialog.
//
// async (not sync): a clone shells out to git for as long as the download takes
// — minutes for a large repo. A sync command runs on the main thread, which
// froze the whole UI mid-clone (see the main-thread note at the top of this
// file); async runs it on the async runtime instead.
#[tauri::command]
pub async fn clone_repo(
    state: State<'_, AppState>,
    url: String,
    parent_dir: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<String, String> {
    let dest = state
        .clone_repo(&url, std::path::Path::new(&parent_dir), move |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())?;
    Ok(dest.to_string_lossy().to_string())
}

// Stops the clone started by `clone_repo` for this url/parent pair by killing
// the git it is waiting on; the half-downloaded folder is deleted with it. Sync
// and trivial for the same reason as `cancel_repo_setup`: it only flips a flag,
// and it has to be answered while the clone it cancels is still running.
#[tauri::command]
pub fn cancel_clone(state: State<'_, AppState>, url: String, parent_dir: String) {
    state.cancel_clone(&url, std::path::Path::new(&parent_dir));
}

#[tauri::command]
pub async fn git_commit_files(
    state: State<'_, AppState>,
    task_id: String,
    hash: String,
) -> Result<Vec<CommitFile>, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    agency_core::git::commit_files(&wt, &hash).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_commit_diff(
    state: State<'_, AppState>,
    task_id: String,
    hash: String,
    path: String,
) -> Result<String, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    agency_core::git::commit_diff(&wt, &hash, &path).map_err(|e| e.to_string())
}

/// A run's workspace checkpoints, oldest first (AGE-140).
#[tauri::command]
pub async fn checkpoint_list(
    state: State<'_, AppState>,
    run_id: String,
) -> Result<Vec<agency_core::checkpoint::Checkpoint>, String> {
    state.list_checkpoints(&run_id).map_err(|e| e.to_string())
}

/// What changed from one checkpoint to the next.
#[tauri::command]
pub async fn checkpoint_files(
    state: State<'_, AppState>,
    run_id: String,
    from: String,
    to: String,
) -> Result<Vec<CommitFile>, String> {
    state.checkpoint_files(&run_id, &from, &to).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn checkpoint_diff(
    state: State<'_, AppState>,
    run_id: String,
    from: String,
    to: String,
    path: String,
) -> Result<String, String> {
    state.checkpoint_diff(&run_id, &from, &to, &path).map_err(|e| e.to_string())
}

/// What restoring a checkpoint would do, read before the confirm is shown.
#[tauri::command]
pub async fn checkpoint_preview(
    state: State<'_, AppState>,
    run_id: String,
    seq: u32,
) -> Result<agency_core::checkpoint::store::Preview, String> {
    state.checkpoint_preview(&run_id, seq).map_err(|e| e.to_string())
}

/// Put a run's files back to a checkpoint. Async: it snapshots the worktree
/// twice and writes files, which is too long to hold the main thread for.
#[tauri::command]
pub async fn checkpoint_restore(
    state: State<'_, AppState>,
    run_id: String,
    seq: u32,
) -> Result<agency_core::checkpoint::store::Restored, String> {
    state.restore_checkpoint(&run_id, seq).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_commit_amend(
    state: State<'_, AppState>,
    task_id: String,
    message: String,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::commit_amend(wt, &message))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_checkout_branch(
    state: State<'_, AppState>,
    task_id: String,
    name: String,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::checkout_branch(wt, &name))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_create_branch(
    state: State<'_, AppState>,
    task_id: String,
    name: String,
    from: Option<String>,
    checkout: bool,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| {
            agency_core::git::create_branch(wt, &name, from.as_deref(), checkout)
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_delete_branch(
    state: State<'_, AppState>,
    task_id: String,
    name: String,
    force: bool,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::delete_branch(wt, &name, force))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_list_branches(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<agency_core::git::ProjectBranches, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    agency_core::git::list_branches(&wt).map_err(|e| e.to_string())
}

// async: round-trips the network, must never block the main thread. Gated like
// `git_pull` (and unlike `git_push_force`): a rebase rewrites the working tree.
#[tauri::command]
pub async fn git_pull_rebase(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state.git_mutate(&task_id, agency_core::git::pull_rebase).map_err(|e| e.to_string())
}

// async and streamed, like `git_push`: a force push after a rebase re-uploads
// the whole branch, so it is the same long upload and reports on the same
// channel. `cancel_push` stops it too — it is registered under the same
// worktree key.
#[tauri::command]
pub async fn git_push_force(
    state: State<'_, AppState>,
    task_id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .push_force_run(&task_id, move |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_undo_last_commit(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<String, String> {
    state.git_mutate(&task_id, agency_core::git::undo_last_commit).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_reset_to(
    state: State<'_, AppState>,
    task_id: String,
    hash: String,
    mode: String,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::reset_to(wt, &hash, &mode))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_revert_commit(
    state: State<'_, AppState>,
    task_id: String,
    hash: String,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::revert_commit(wt, &hash))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_cherry_pick(
    state: State<'_, AppState>,
    task_id: String,
    hash: String,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::cherry_pick(wt, &hash))
        .map_err(|e| e.to_string())
}

// Read-only, so no gate and no thread of its own to fight for: it only lists
// what `stash push` left behind.
#[tauri::command]
pub async fn git_stash_list(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<Vec<agency_core::git::StashEntry>, String> {
    let wt = state.git_root(&task_id).map_err(|e| e.to_string())?;
    agency_core::git::stash_list(&wt).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_stash_push(
    state: State<'_, AppState>,
    task_id: String,
    message: Option<String>,
    include_untracked: bool,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| {
            agency_core::git::stash_push(wt, message.as_deref(), include_untracked)
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_stash_apply(
    state: State<'_, AppState>,
    task_id: String,
    index: usize,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::stash_apply(wt, index))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_stash_pop(
    state: State<'_, AppState>,
    task_id: String,
    index: usize,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::stash_pop(wt, index))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_stash_drop(
    state: State<'_, AppState>,
    task_id: String,
    index: usize,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::stash_drop(wt, index))
        .map_err(|e| e.to_string())
}

// async (not sync): the initial commit on a folder that isn't a repo yet means
// `git add -A` over every file in it — minutes for a large tree. A sync command
// runs on the main thread, which froze the whole UI with no feedback (see the
// main-thread note at the top of this file); async runs it off-thread and
// streams the staged-file count to the dialog (like clone).
#[tauri::command]
pub async fn commit_repo(
    state: State<'_, AppState>,
    repo_path: String,
    add_gitignore: bool,
    ignore_paths: Vec<String>,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .commit_repo(std::path::Path::new(&repo_path), add_gitignore, ignore_paths, move |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

// Stops the staging pass started by `commit_repo` for this folder. Sync and
// trivial on purpose: it only flips a flag, and it has to be answered while the
// command it cancels is still running.
#[tauri::command]
pub fn cancel_repo_setup(state: State<'_, AppState>, repo_path: String) {
    state.cancel_repo_setup(std::path::Path::new(&repo_path));
}

// Looks for files big enough that committing them is probably a mistake — model
// weights, datasets, video. Only ever called for a folder the setup dialog is
// already open over, so it costs nothing on the ordinary path of adding a
// project that is already a repository.
#[tauri::command]
pub async fn scan_large_files(
    repo_path: String,
) -> Result<agency_core::setup::LargeFileScan, String> {
    let path = std::path::PathBuf::from(repo_path);
    tauri::async_runtime::spawn_blocking(move || agency_core::setup::scan_large_files(&path))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_stage_lines(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    hunk_index: usize,
    lines: Vec<usize>,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::stage_lines(wt, &path, hunk_index, &lines))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_unstage_lines(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    hunk_index: usize,
    lines: Vec<usize>,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::unstage_lines(wt, &path, hunk_index, &lines))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_revert_lines(
    state: State<'_, AppState>,
    task_id: String,
    path: String,
    hunk_index: usize,
    lines: Vec<usize>,
) -> Result<(), String> {
    state
        .git_mutate(&task_id, |wt| agency_core::git::revert_lines(wt, &path, hunk_index, &lines))
        .map_err(|e| e.to_string())
}

// ── Run scripts ──────────────────────────────────────────────────────────────
//
// `target` is the workspace the scripts run in: a run id for an agent's
// workspace, or `project:<id>` for the project's own checkout. `script` is the
// entry's name in the project's run list.

#[tauri::command]
pub async fn run_script_config(
    state: State<'_, AppState>,
    target: String,
) -> Result<RunScriptConfigDto, String> {
    state.run_script_config(&target).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_run_scripts(
    state: State<'_, AppState>,
    target: String,
    scripts: Vec<agency_core::config::RunScript>,
) -> Result<(), String> {
    state.save_run_scripts(&target, scripts).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn start_run_script(
    state: State<'_, AppState>,
    target: String,
    script: String,
) -> Result<(), String> {
    state.start_run_script(&target, &script).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn stop_run_script(
    state: State<'_, AppState>,
    target: String,
    script: String,
) -> Result<(), String> {
    state.stop_run_script(&target, &script).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn run_scripts_status(
    state: State<'_, AppState>,
    target: String,
) -> Result<Vec<RunScriptStatusDto>, String> {
    state.run_scripts_status(&target).map_err(|e| e.to_string())
}

/// Whether anything is running in this workspace's run scripts, for the dot on
/// the project's Run tab. Agents carry the same flag on their `RunInfo`, so the
/// board doesn't need a call per agent.
#[tauri::command]
pub async fn run_scripts_live(state: State<'_, AppState>, target: String) -> Result<bool, String> {
    state.run_scripts_live(&target).map_err(|e| e.to_string())
}

/// Every run whose preview MCP server is up, for the app-level keeper that
/// hosts a hidden preview whenever the Run tab's own pane is not on screen —
/// without one, the dispatched agent's preview tools would only work while
/// the user happens to be looking at the Run tab (AGE-143).
#[tauri::command]
pub async fn preview_targets(
    state: State<'_, AppState>,
) -> Result<Vec<crate::state::PreviewTargetDto>, String> {
    Ok(state.preview_targets())
}

/// The Run tab reporting where its preview pane sits on screen (`None` when it
/// leaves). Feeds the crop of the native preview screenshot.
#[tauri::command]
pub fn set_preview_rect(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    run_id: String,
    rect: Option<crate::state::PreviewRect>,
) -> Result<(), String> {
    // The pane belongs to the window that reported it, and a clear only counts
    // from that window: see `popout::Stream::Preview`.
    let pane = Stream::Preview(run_id.clone());
    let mut owners = reg.owners.lock().unwrap();
    match rect {
        Some(_) => owners.attached(pane, webview.label()),
        None if !owners.detach(&pane, webview.label()) => return Ok(()),
        None => {}
    }
    state.set_preview_rect(&run_id, rect);
    Ok(())
}

#[tauri::command]
pub async fn run_script_preview(
    state: State<'_, AppState>,
    target: String,
    script: String,
    lines: usize,
) -> Result<String, String> {
    state.run_script_preview(&target, &script, lines).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn attach_run_script(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    target: String,
    script: String,
    cols: u16,
    rows: u16,
    on_chunk: Channel<TerminalChunk>,
) -> Result<(), String> {
    state
        // See attach_run: attach at the frontend's real FitAddon dims.
        .attach_run_script(&target, &script, cols.max(1), rows.max(1), move |bytes| {
            let _ = on_chunk.send(TerminalChunk { b64: STANDARD.encode(&bytes) });
        })
        .map_err(|e| e.to_string())?;
    reg.owners.lock().unwrap().attached(Stream::Script { target, script }, webview.label());
    Ok(())
}

#[tauri::command]
pub fn detach_run_script(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    target: String,
    script: String,
) {
    let stream = Stream::Script { target: target.clone(), script: script.clone() };
    if reg.owners.lock().unwrap().detach(&stream, webview.label()) {
        state.detach_run_script(&target, &script);
    }
}

#[tauri::command]
pub fn run_script_input(
    state: State<'_, AppState>,
    target: String,
    script: String,
    data: String,
) -> Result<(), String> {
    state.run_script_input(&target, &script, data.as_bytes()).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn resize_run_script(
    state: State<'_, AppState>,
    target: String,
    script: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    state.resize_run_script(&target, &script, cols, rows).map_err(|e| e.to_string())
}

// ── Companion shell (per-run interactive terminal in the run's worktree) ──────

#[tauri::command]
pub fn start_shell(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.start_shell(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn stop_shell(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.stop_shell(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn shell_status(state: State<'_, AppState>, id: String) -> Result<SessionStatus, String> {
    state.shell_status(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn shell_preview(
    state: State<'_, AppState>,
    id: String,
    lines: usize,
) -> Result<String, String> {
    state.shell_preview(&id, lines).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn attach_shell(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    id: String,
    cols: u16,
    rows: u16,
    on_chunk: Channel<TerminalChunk>,
) -> Result<(), String> {
    state
        // See attach_run: attach at the frontend's real FitAddon dims.
        .attach_shell(&id, cols.max(1), rows.max(1), move |bytes| {
            let _ = on_chunk.send(TerminalChunk { b64: STANDARD.encode(&bytes) });
        })
        .map_err(|e| e.to_string())?;
    reg.owners.lock().unwrap().attached(Stream::Shell(id), webview.label());
    Ok(())
}

#[tauri::command]
pub fn detach_shell(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    id: String,
) {
    if reg.owners.lock().unwrap().detach(&Stream::Shell(id.clone()), webview.label()) {
        state.detach_shell(&id);
    }
}

#[tauri::command]
pub fn shell_input(state: State<'_, AppState>, id: String, data: String) -> Result<(), String> {
    state.shell_input(&id, data.as_bytes()).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn resize_shell(
    state: State<'_, AppState>,
    id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    state.resize_shell(&id, cols, rows).map_err(|e| e.to_string())
}

// ── Extra agent sessions (additional agent tabs sharing a run's worktree) ─────
// The returned session ids are composite (`<run_id>--<n>`) and are accepted by
// the ordinary run-terminal commands (attach_run/run_input/resize_run/…).

#[tauri::command]
pub fn start_run_session(
    state: State<'_, AppState>,
    run_id: String,
    agent: Option<String>,
) -> Result<RunSessionInfo, String> {
    state.start_run_session(&run_id, agent.as_deref(), "").map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_run_sessions(
    state: State<'_, AppState>,
    run_id: String,
) -> Result<Vec<RunSessionInfo>, String> {
    state.run_sessions(&run_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn close_run_session(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.close_run_session(&id).map_err(|e| e.to_string())
}

/// Put back the run's own agent tab after it was closed (AGE-184), resuming
/// the conversation it had rather than starting a blank one.
#[tauri::command]
pub async fn reopen_run_agent(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.reopen_primary_session(&id).map_err(|e| e.to_string())
}

// async + progress for the same reason `discard_run` is: archiving auto-commits
// the worktree, may run the project's archive script, and then removes the
// worktree. On the main thread that froze the window until it was done.
#[tauri::command]
pub async fn archive_run(
    state: State<'_, AppState>,
    id: String,
    on_progress: Channel<agency_core::setup::CloneProgress>,
) -> Result<(), String> {
    state
        .archive_run_with_progress(&id, &mut |p| {
            let _ = on_progress.send(p);
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn restore_run(state: State<'_, AppState>, id: String) -> Result<RestoredRun, String> {
    state.restore_run_reporting(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_archived_runs(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Vec<RunInfo>, String> {
    state.list_archived_runs(&project_id).map_err(|e| e.to_string())
}

/// What archiving or deleting this run would remove. Read before either dialog
/// is shown, so the wording is about this branch rather than about the verb.
///
/// async, like its neighbours: it runs a handful of git probes, and on a repo
/// with a lot of remote refs `branch --remotes --contains` is not instant.
#[tauri::command]
pub async fn run_cleanup(
    state: State<'_, AppState>,
    id: String,
) -> Result<crate::state::RunCleanup, String> {
    state.run_cleanup(&id).map_err(|e| e.to_string())
}

/// The archived run's record, as markdown. `None` for a run archived before
/// records existed.
#[tauri::command]
pub async fn read_run_record(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<String>, String> {
    state.read_run_record(&id).map_err(|e| e.to_string())
}

/// The run's conversation, parsed from its agent's transcript. async: this
/// reads and parses what can be megabytes of JSONL.
#[tauri::command]
pub async fn read_run_conversation(
    state: State<'_, AppState>,
    id: String,
) -> Result<crate::state::ConversationInfo, String> {
    state.read_run_conversation(&id).map_err(|e| e.to_string())
}

/// Save the run's conversation as markdown where the user picks (AGE-278).
/// `Ok(None)` when they cancel the dialog.
///
/// The save dialog is shown from here rather than from the webview, so the
/// destination is whatever the user answered in a native dialog and never a
/// path the frontend names: the webview holds no permission to write files,
/// and this does not hand it one. async: the dialog blocks until answered,
/// and the read parses the whole transcript.
#[tauri::command]
pub async fn export_run_conversation(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let (markdown, name) = state.run_conversation_markdown(&id).map_err(|e| e.to_string())?;
    let picked = window
        .dialog()
        .file()
        .set_parent(&window)
        .set_title("Export conversation")
        .set_file_name(name)
        .add_filter("Markdown", &["md"])
        .blocking_save_file();
    let Some(path) = picked.and_then(|p| p.as_path().map(std::path::Path::to_path_buf)) else {
        return Ok(None);
    };
    std::fs::write(&path, markdown).map_err(|e| format!("writing {}: {e}", path.display()))?;
    Ok(Some(path.display().to_string()))
}

/// The archived runs a query matches in their summary, record or
/// conversation. async for the same reason as `read_run_conversation`: the
/// first search parses every archived run's transcript.
#[tauri::command]
pub async fn search_archived_runs(
    state: State<'_, AppState>,
    project_id: String,
    query: String,
) -> Result<Vec<crate::state::ArchiveHit>, String> {
    state.search_archived_runs(&project_id, &query).map_err(|e| e.to_string())
}

use crate::notifier::NotifSettings;

/// Sync the native menu's context-dependent items with the current selection:
/// `project` enables the project-gated items (New Agent/Terminal, Source), and
/// `focused_agent` enables the Agent menu.
///
/// async (not sync): this fires on every selection/focus change, and a sync
/// command would run on the main thread and queue behind the mutating git
/// commands (create_run/discard_run) that also live there — adding menu work to
/// the very path it shouldn't slow. As async it runs on the async runtime and
/// only the fast `set_context` closure touches the main thread (menu mutation is
/// main-thread-only on macOS).
#[tauri::command]
pub async fn set_menu_context(
    app: tauri::AppHandle,
    project: bool,
    focused_agent: bool,
    gitless: bool,
) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        crate::menu::set_context(&handle, project, focused_agent, gitless);
    });
}

/// The tools Agency shells out to (git, npm, gh): installed or not, and how
/// this machine would install each. Reads PATH and, on macOS, asks
/// `xcode-select` whether the stock git is real; no network.
#[tauri::command]
pub async fn tool_status() -> Result<Vec<crate::tools::ToolStatus>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let resolve =
            |b: &str| crate::agent_diag::resolve_on_path(b).map(|p| p.display().to_string());
        let platform =
            crate::tools::detect_platform(crate::tools::current_os(), |b| resolve(b).is_some());
        crate::tools::statuses(&platform, resolve, |tool, path| {
            tool != crate::tools::Tool::Git || crate::tools::git_works(path)
        })
    })
    .await
    .map_err(|e| e.to_string())
}

/// Install one of the tools in the background, by the plan `tool_status`
/// reported. Refused for a plan the app cannot run unattended; the UI shows
/// that plan's copyable line instead. Completion arrives as an
/// `install-finished` event carrying the job's status.
#[tauri::command]
pub async fn install_tool(
    app: tauri::AppHandle,
    installs: State<'_, crate::installer::Installs>,
    id: String,
) -> Result<(), String> {
    let tool = crate::tools::Tool::from_id(&id).ok_or_else(|| format!("unknown tool: {id}"))?;
    let platform = crate::tools::detect_platform(crate::tools::current_os(), |b| {
        crate::agent_diag::resolve_on_path(b).is_some()
    });
    let command = match crate::tools::install_plan(tool, &platform) {
        crate::tools::InstallPlan::Run { command, .. } => command,
        crate::tools::InstallPlan::Manual { .. } => {
            return Err(format!("{} has to be installed by hand on this machine", tool.label()));
        }
    };
    let key = format!("tool:{id}");
    // System package installs share a lane (one dpkg/rpm/pacman lock); a
    // stand-alone install (xcode-select) runs in a lane of its own.
    let lane = crate::tools::install_lane(tool, &platform).unwrap_or_else(|| key.clone());
    start_install(&app, &installs, &key, &lane, &command)
}

/// Install an agent CLI in the background from its catalog line (the same
/// string `create_install_terminal` takes). npm lines get the writable-prefix
/// wrapper from `tools::install_script`.
#[tauri::command]
pub async fn install_agent(
    app: tauri::AppHandle,
    installs: State<'_, crate::installer::Installs>,
    agent: String,
    command: String,
) -> Result<(), String> {
    let script = crate::tools::install_script(&command);
    let key = format!("agent:{agent}");
    // The lane keys off the original command: `install_script` has by now
    // rewritten an npm line into a prefix probe that no longer starts with
    // `npm`. npm globals share one lane (one prefix, one cache); a curl
    // installer runs in its own.
    let lane = crate::tools::agent_install_lane(&command).unwrap_or_else(|| key.clone());
    start_install(&app, &installs, &key, &lane, &script)
}

/// Every background install started this session, running or finished, so a
/// remounted onboarding step can pick its progress back up.
#[tauri::command]
pub fn list_installs(
    installs: State<'_, crate::installer::Installs>,
) -> Vec<crate::installer::JobStatus> {
    installs.list()
}

/// The commit identity a repository would use, for prefilling the identity
/// form when git reports it is missing.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitIdentity {
    pub name: Option<String>,
    pub email: Option<String>,
}

#[tauri::command]
pub fn get_git_identity(repo_path: String) -> GitIdentity {
    let (name, email) = agency_core::git::identity(std::path::Path::new(&repo_path));
    GitIdentity { name, email }
}

/// Set a repository's commit identity (local scope; never the user's global
/// git config). The walk-through for the "Author identity unknown" failure a
/// fresh git install produces on the first commit.
#[tauri::command]
pub fn set_git_identity(repo_path: String, name: String, email: String) -> Result<(), String> {
    agency_core::git::set_identity(std::path::Path::new(&repo_path), name.trim(), email.trim())
        .map_err(|e| e.to_string())
}

fn start_install(
    app: &tauri::AppHandle,
    installs: &crate::installer::Installs,
    key: &str,
    lane: &str,
    script: &str,
) -> Result<(), String> {
    use tauri::Emitter;
    log::info!("install {key} (lane {lane}): {script}");
    let handle = app.clone();
    installs.start(key, lane, &crate::pathenv::effective_path(), script, move |status| {
        // Whatever just landed may sit in a directory that was not on PATH
        // at startup; adopt it before the UI re-probes.
        for dir in crate::pathenv::adopt_new_dirs() {
            log::info!("PATH: adopted {} after {}", dir.display(), status.key);
        }
        log::info!("install {}: {:?} (exit {:?})", status.key, status.state, status.exit_code);
        let _ = handle.emit("install-finished", status);
    })
}

#[tauri::command]
pub fn set_ui_state(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    state: State<'_, AppState>,
    reg: State<'_, crate::popout::Registry>,
    focused: bool,
    active_run: Option<String>,
) {
    // Each window reports for itself, and the backend sees the summary: see
    // `popout::Watching` for what one shared pair cost once there were two.
    let (focused, active_run) =
        reg.watching.lock().unwrap().report(webview.label(), focused, active_run);
    // Coming back to the app opens the run whose notification arrived while
    // the user was away, via the same event the tray menu uses. A notification
    // posted while they were already here is left alone: only a click on it
    // means anything, and macOS reports that one for real (AGE-166, and see
    // notif_macos::on_notification_click).
    if let Some((project_id, run_id)) = state.set_ui_state(focused, active_run) {
        use tauri::Emitter;
        let _ = app.emit("tray-open-run", crate::tray::OpenRun { project_id, run_id });
    }
}

/// Ask GitHub whether a newer release exists. Async so the curl call never
/// blocks the UI thread; returns a report rather than failing when offline.
#[tauri::command]
pub async fn check_for_update(app: tauri::AppHandle) -> Result<crate::update::UpdateCheck, String> {
    let current = app.package_info().version.to_string();
    let kind = crate::update::current_kind();
    let check = tauri::async_runtime::spawn_blocking(move || crate::update::check(&current, kind))
        .await
        .map_err(|e| e.to_string())?;
    // Cache and announce it the way the background thread does, so the two
    // paths cannot leave the UI reading a stale answer from whichever ran last.
    use tauri::{Emitter, Manager};
    let state = app.state::<AppState>();
    let shown = state.record_update_check(check.clone());
    let _ = app.emit("update-checked", &shown);
    // The caller gets this check's own answer, error included: it is what the
    // dialog the user just opened has to show.
    Ok(check.with_install(&state.update_install()))
}

/// The last check's result without making a request, for a frontend that has
/// just mounted. `None` before the first check of this launch has landed.
#[tauri::command]
pub fn last_update_check(state: State<'_, AppState>) -> Option<crate::update::UpdateCheck> {
    state.last_update_check()
}

/// Download the new version, verify its signature, and put it in place.
///
/// Deliberately does not restart: `restart_app` is a separate call the user
/// makes when they are ready. An update that relaunched on its own would take
/// every running agent's terminal with it, which is exactly the failure the
/// passive-check-only design was avoiding before this existed (AGE-229).
///
/// Returns the version that was installed.
#[tauri::command]
pub async fn install_update(app: tauri::AppHandle) -> Result<String, String> {
    use tauri::Manager;

    let kind = crate::update::current_kind();
    if !kind.self_updating() {
        // The UI hides the button for these, so reaching here means the install
        // changed under us (an AppImage the user moved into /usr/bin) rather
        // than a user pressing something they shouldn't. This check is the only
        // gate: the webview has no updater permission of its own, so nothing
        // reaches the plugin except through this command.
        return Err("This copy of Agency is managed by something else, so it can't \
                    update itself. The update panel has the command for it."
            .to_string());
    }

    let state = app.state::<AppState>();
    if !state.begin_update_install() {
        return Err("An update is already downloading.".to_string());
    }
    // Announced at the start as well as the end: a dialog opened meanwhile,
    // and the Settings row, show the download rather than another Install.
    announce_update(&app);
    let outcome = download_update(&app).await;
    state.finish_update_install(&outcome);
    match &outcome {
        Ok(version) => log::info!("installed update {version}; waiting for the user to restart"),
        Err(e) => log::warn!("update install failed: {e}"),
    }
    // Until the restart the binary still reports the old version, so every
    // later check would offer this same release again. The install state
    // remembers it, and the UI hears now rather than at the next check hours
    // from now. The dialog that started this may be closed by now, so the
    // event is how anyone learns the outcome.
    announce_update(&app);
    outcome
}

/// Send the cached check, with the install folded in, to every listener.
fn announce_update(app: &tauri::AppHandle) {
    use tauri::{Emitter, Manager};
    if let Some(shown) = app.state::<AppState>().last_update_check() {
        let _ = app.emit("update-checked", &shown);
    }
}

/// The body of `install_update`, once the install is claimed: fetch the
/// manifest, download, verify, put in place. Returns the version installed.
async fn download_update(app: &tauri::AppHandle) -> Result<String, String> {
    use std::time::Duration;
    use tauri::{Emitter, Manager};
    use tauri_plugin_updater::{Error as UpdaterError, UpdaterExt};

    let mut update = app
        .updater_builder()
        .timeout(Duration::from_secs(crate::update::MANIFEST_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("The updater could not start: {e}"))?
        .check()
        .await
        .map_err(|e| match e {
            // release.yml builds no Intel Mac, so a copy built on one by hand
            // finds no entry in latest.json. The plugin's own wording ("the
            // platform `darwin-x86_64` was not found in the response `platforms`
            // object") reads like a broken release.
            UpdaterError::TargetNotFound(target) => {
                format!("This release has no build for this machine ({target}).")
            }
            UpdaterError::TargetsNotFound(targets) => {
                format!("This release has no build for this machine ({}).", targets.join(", "))
            }
            e => format!("Could not fetch the update: {e}"),
        })?
        .ok_or_else(|| "Agency is already up to date.".to_string())?;

    let version = update.version.clone();
    // The UI stops offering a staged release, but a dialog left open from
    // before the install still has the button, and the files are already there.
    if app.state::<AppState>().update_install().staged.as_deref() == Some(version.as_str()) {
        return Ok(version);
    }
    // The manifest's short cap carries over to the download, where it would cut
    // off any real artifact.
    update.timeout = Some(Duration::from_secs(crate::update::DOWNLOAD_TIMEOUT_SECS));

    let mut downloaded: u64 = 0;
    let app_for_progress = app.clone();
    update
        .download_and_install(
            move |chunk, total| {
                downloaded += chunk as u64;
                let _ =
                    app_for_progress.emit("update-progress", UpdateProgress { downloaded, total });
            },
            || {},
        )
        .await
        .map_err(|e| format!("The update could not be installed: {e}"))?;
    Ok(version)
}

/// Bytes in so far, and the total when the server declared one.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    downloaded: u64,
    total: Option<u64>,
}

/// How many sessions the terminal daemon is running right now, `None` when it
/// could not be asked. The restart prompt shows it for the same reason the
/// quit confirmation does: "restart" means something different with four
/// agents mid-turn than with none.
#[tauri::command]
pub fn running_sessions(state: State<'_, AppState>) -> Option<usize> {
    state.running_session_count()
}

/// Relaunch Agency, after the user has said the running agents can take it.
///
/// Agents live in the terminal daemon, which outlives the app, so they are
/// normally still there afterwards; a release that bumps the daemon's
/// `PROTOCOL_VERSION` is the exception, and `TermClient::connect_or_spawn`
/// replaces the old daemon and loses its sessions. The UI says so before
/// calling this whenever anything is running. Without a bump the old release's
/// daemon is replaced only if it hosts nothing, and otherwise kept until a
/// launch finds it idle or the user picks "Stop and quit". A "Leave running"
/// quit keeps it too (AGE-210), so someone who always leaves agents running can
/// go several releases on an old daemon build: a fix under `term/` that does not
/// bump the protocol reaches them only once their sessions are all gone.
///
/// It goes through `lifecycle::restart`, the same leave-them-running quit the
/// quit dialog offers, so an update never takes the path that kills them.
#[tauri::command]
pub fn restart_app(app: tauri::AppHandle) {
    crate::lifecycle::restart(&app);
}

#[tauri::command]
pub fn get_update_check_enabled(state: State<'_, AppState>) -> Result<bool, String> {
    state.update_check_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_update_check_enabled(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    state.set_update_check_enabled(enabled).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_notif_settings(state: State<'_, AppState>) -> Result<NotifSettings, String> {
    state.notif_settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_notif_settings(
    state: State<'_, AppState>,
    settings: NotifSettings,
) -> Result<(), String> {
    state.save_notif_settings(&settings).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_review_comment(
    state: State<'_, AppState>,
    run_id: String,
    path: String,
    line_start: u32,
    line_end: u32,
    body: String,
) -> Result<ReviewComment, String> {
    state.add_review_comment(&run_id, &path, line_start, line_end, &body).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_review_comments(
    state: State<'_, AppState>,
    run_id: String,
) -> Result<Vec<ReviewComment>, String> {
    state.list_review_comments(&run_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_review_comment(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.delete_review_comment(&id).map_err(|e| e.to_string())
}

/// True if the comments are in the agent's session already, false if they are
/// queued behind the turn it is in the middle of (see `crate::sendq`).
#[tauri::command]
pub fn send_review_comments(state: State<'_, AppState>, run_id: String) -> Result<bool, String> {
    state.send_review_comments(&run_id).map_err(|e| e.to_string())
}

/// What Agency is still holding for this run's sessions and has not typed in
/// yet, oldest first (see `crate::sendq`).
#[tauri::command]
pub fn list_queued_messages(
    state: State<'_, AppState>,
    run_id: String,
) -> Result<Vec<crate::state::QueuedMessageInfo>, String> {
    Ok(state.list_queued_messages(&run_id))
}

/// Drop one waiting message. False means it was delivered (or discarded) before
/// the click landed, so there was nothing left to drop.
#[tauri::command]
pub fn cancel_queued_message(
    state: State<'_, AppState>,
    session_id: String,
    text: String,
) -> Result<bool, String> {
    Ok(state.cancel_queued_message(&session_id, &text))
}

/// Selects which directory the file commands operate on: a run's worktree or a
/// project's main checkout.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FileRoot {
    Run { id: String },
    Project { id: String },
}

fn resolve_root(state: &AppState, root: &FileRoot) -> Result<std::path::PathBuf, String> {
    match root {
        FileRoot::Run { id } => state.worktree_path(id).map_err(|e| e.to_string()),
        FileRoot::Project { id } => state.project_repo_path(id).map_err(|e| e.to_string()),
    }
}

#[tauri::command]
pub async fn list_dir(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<Vec<agency_core::files::DirEntry>, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::list_dir(&base, &rel_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn read_file(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<agency_core::files::FileContents, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::read_file(&base, &rel_path).map_err(|e| e.to_string())
}

/// The change signature of a file, for an open editor tab's poll: it re-reads
/// the file only when this moves (AGE-228).
#[tauri::command]
pub async fn stat_file(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<agency_core::files::FileStat, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::stat_file(&base, &rel_path).map_err(|e| e.to_string())
}

/// Whether a file still holds conflict markers, for the conflict pane's "Mark
/// resolved" on a file it could not read into the UI: binary, or over the read
/// ceiling, which a conflicted lockfile routinely is. Everything the pane can
/// read it checks itself; this is the one case where it has nothing to check.
#[tauri::command]
pub async fn file_has_conflict_markers(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<bool, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::has_conflict_markers(&base, &rel_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn write_file(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
    contents: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::write_file(&base, &rel_path, &contents).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_file(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::create_file(&base, &rel_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_dir(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::create_dir(&base, &rel_path).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn rename_path(
    state: State<'_, AppState>,
    root: FileRoot,
    from: String,
    to: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::rename_path(&base, &from, &to).map_err(|e| e.to_string())
}

/// Copy a file or folder to another path inside the same root — the file tree's
/// copy/paste and option-drag. Folders copy recursively; the destination must
/// not exist (the caller picks a free name first).
#[tauri::command]
pub fn copy_path(
    state: State<'_, AppState>,
    root: FileRoot,
    from: String,
    to: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::copy_path(&base, &from, &to).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn trash_path(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::trash_path(&base, &rel_path).map_err(|e| e.to_string())
}

/// Append a file/dir to the root's `.gitignore`. Returns whether a new entry was
/// added (false = the path was already ignored) so the UI can toast accordingly.
#[tauri::command]
pub fn add_to_gitignore(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<bool, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::add_to_gitignore(&base, &rel_path).map_err(|e| e.to_string())
}

/// Absolute path of a file/dir within a root, for "Copy path".
#[tauri::command]
pub fn abs_path(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<String, String> {
    let base = resolve_root(&state, &root)?;
    let p = agency_core::files::abs_path(&base, &rel_path).map_err(|e| e.to_string())?;
    Ok(p.to_string_lossy().into_owned())
}

/// The file the user has in focus in Agency's editor, for the `editor_open_file`
/// MCP tool to answer with (AGE-200). `None` clears it: no file open, or a view
/// that has no file in it at all.
///
/// Reported by the frontend on every change of the active tab, and dropped on
/// the floor here whenever the user has not switched sharing on. The absolute
/// path is resolved now rather than at read time so a tool call is a lock and a
/// clone, and so a path that escapes its root is refused where every other file
/// command refuses it.
#[tauri::command]
pub fn set_open_file(state: State<'_, AppState>, open: Option<OpenFileArg>) -> Result<(), String> {
    let Some(open) = open.filter(|_| state.shares_open_file()) else {
        state.set_open_file(None);
        return Ok(());
    };
    // Anything that fails to resolve — a restored tab whose file has since been
    // deleted, a path that escapes its root — clears rather than leaves the
    // previous file standing. "I don't know what they have open" is the honest
    // answer to a path we cannot name.
    let resolved = resolve_root(&state, &open.root).and_then(|workspace| {
        let abs =
            agency_core::files::abs_path(&workspace, &open.path).map_err(|e| e.to_string())?;
        let (run_id, repo) = match &open.root {
            FileRoot::Run { id } => {
                (Some(id.clone()), state.run_repo_path(id).map_err(|e| e.to_string())?)
            }
            FileRoot::Project { id } => {
                (None, state.project_repo_path(id).map_err(|e| e.to_string())?)
            }
        };
        Ok(crate::state::OpenFileRef {
            repo,
            run_id,
            // The root the tree was browsed from, which for a run started
            // without a worktree is the checkout itself. Carried so the tool
            // can say which copy of the file this is without guessing from the
            // run id.
            workspace,
            rel_path: open.path.clone(),
            abs_path: abs.to_string_lossy().into_owned(),
        })
    });
    match resolved {
        Ok(open) => {
            state.set_open_file(Some(open));
            Ok(())
        }
        Err(e) => {
            state.set_open_file(None);
            Err(e)
        }
    }
}

/// One reported focus: which root, and the path within it.
#[derive(Deserialize)]
pub struct OpenFileArg {
    pub root: FileRoot,
    pub path: String,
}

/// Reveal a file/dir in the OS file manager (Finder / Explorer). Runs the
/// opener plugin from Rust, so the path is validated by `resolve_within` rather
/// than the plugin's static capability scope.
#[tauri::command]
pub fn reveal_path(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let base = resolve_root(&state, &root)?;
    let p = agency_core::files::abs_path(&base, &rel_path).map_err(|e| e.to_string())?;
    app.opener().reveal_item_in_dir(p).map_err(|e| e.to_string())
}

/// How many candidates one hovered terminal line may ask about. A line holds a
/// handful of path-shaped words at most; the cap keeps a pathological line
/// (minified JSON, a `find` dump wrapped into one logical line) from turning a
/// hover into hundreds of stat calls.
const MAX_LINK_CANDIDATES: usize = 32;

/// Which of `paths` — the path-shaped words on the terminal line under the
/// pointer — actually exist, so only those are underlined as links. Answers
/// positionally: `None` where nothing resolved.
#[tauri::command]
pub async fn resolve_term_paths(
    state: State<'_, AppState>,
    root: FileRoot,
    paths: Vec<String>,
) -> Result<Vec<Option<agency_core::files::LinkedPath>>, String> {
    let base = resolve_root(&state, &root)?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    Ok(paths
        .iter()
        .take(MAX_LINK_CANDIDATES)
        .map(|p| agency_core::files::resolve_printed_path(&base, p, home.as_deref()))
        .collect())
}

/// Hand a clicked terminal path to the OS: reveal a directory in the file
/// manager, open a file with its default app. Only for what the Files tab
/// can't show — anything inside the root opens in the app instead.
#[tauri::command]
pub fn open_term_path(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    root: FileRoot,
    path: String,
) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let base = resolve_root(&state, &root)?;
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let target = agency_core::files::resolve_printed_path(&base, &path, home.as_deref())
        .ok_or_else(|| format!("path does not exist: {path}"))?;
    if target.is_dir {
        app.opener().reveal_item_in_dir(&target.abs_path).map_err(|e| e.to_string())
    } else {
        app.opener().open_path(&target.abs_path, None::<&str>).map_err(|e| e.to_string())
    }
}

/// Rename a run: overwrite its display title unconditionally (unlike
/// set_run_title, which only fills an empty title from the first prompt). An
/// empty/whitespace title clears it, so the name falls back to prompt/branch.
#[tauri::command]
pub fn rename_run(state: State<'_, AppState>, id: String, title: String) -> Result<(), String> {
    state.store_run_title(&id, title.trim()).map_err(|e| e.to_string())
}

/// Pin a run to the end of its project's pinned runs, or unpin it.
#[tauri::command]
pub fn pin_run(state: State<'_, AppState>, id: String, pinned: bool) -> Result<(), String> {
    state.pin_run(&id, pinned).map_err(|e| e.to_string())
}

/// Drop pinned run `id` onto pinned run `over` (a drag on the grid or the
/// rail), returning the `(id, rank)` pairs written. Refused when either run is
/// not pinned.
#[tauri::command]
pub fn move_pinned_run(
    state: State<'_, AppState>,
    id: String,
    over: String,
) -> Result<Vec<(String, f64)>, String> {
    state.move_pinned_run(&id, &over).map_err(|e| e.to_string())
}

/// Rename a run's branch, in git and in the registry, and return the name that
/// was actually applied (the `agent/` prefix is kept whether or not the caller
/// typed it). Sync, like the other single-ref git commands: it moves one ref
/// and writes one row, with no checkout to wait on.
#[tauri::command]
pub fn rename_run_branch(
    state: State<'_, AppState>,
    id: String,
    branch: String,
) -> Result<String, String> {
    state.rename_run_branch(&id, &branch).map_err(|e| e.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BinaryContents {
    pub b64: String,
    pub mime: String,
    pub too_large: bool,
    #[serde(flatten)]
    pub stat: agency_core::files::FileStat,
}

/// Case-insensitive lookup of a project's top-level `docs` directory. Returns
/// the actual on-disk name (`"Docs"`, `"DOCS"`, ...) or None when absent, so the
/// Docs tab can offer to create one. `root` is the working tree to look in (the
/// Docs tab follows the selected agent's worktree, like Files); without one it
/// is the project's own checkout.
#[tauri::command]
pub async fn detect_docs_dir(
    state: State<'_, AppState>,
    project_id: String,
    root: Option<FileRoot>,
) -> Result<Option<String>, String> {
    // The workspace's *whole folder* is the vault — its docs root is the empty
    // relative path, not a `docs/` subfolder.
    if state.project_is_workspace(&project_id).map_err(|e| e.to_string())? {
        return Ok(Some(String::new()));
    }
    let base = match root {
        Some(root) => resolve_root(&state, &root)?,
        None => state.project_repo_path(&project_id).map_err(|e| e.to_string())?,
    };
    agency_core::files::find_dir_case_insensitive(&base, "docs").map_err(|e| e.to_string())
}

/// All markdown files under a root's docs directory in one call — powers the
/// Docs tab's link/tag/search index without N read_file round-trips per poll.
#[tauri::command]
pub async fn read_docs_corpus(
    state: State<'_, AppState>,
    root: FileRoot,
    docs_dir: String,
) -> Result<Vec<agency_core::files::DocFile>, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::read_markdown_corpus(&base, &docs_dir).map_err(|e| e.to_string())
}

/// Stat-only corpus pass: `(path, mtime, size)` per markdown file plus every
/// folder and every attachment, so the docs poll can detect change without
/// re-reading bodies and still see a folder that holds no notes yet — and the
/// images and PDFs sitting in it.
#[tauri::command]
pub async fn docs_corpus_stats(
    state: State<'_, AppState>,
    root: FileRoot,
    docs_dir: String,
) -> Result<agency_core::files::DocsScan, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::scan_markdown_stats(&base, &docs_dir).map_err(|e| e.to_string())
}

/// Read a named subset of the docs corpus — the poll's "these changed" list.
#[tauri::command]
pub async fn read_docs_files(
    state: State<'_, AppState>,
    root: FileRoot,
    docs_dir: String,
    paths: Vec<String>,
) -> Result<Vec<agency_core::files::DocFile>, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::read_markdown_files(&base, &docs_dir, &paths).map_err(|e| e.to_string())
}

/// Seed the workspace's Welcome guide if it was deleted and return its note
/// path. Backs the palette's "Workspace Guide" command; creation-time seeding
/// happens in create_workspace. An existing note is left alone apart from the
/// stale privacy claim, which `guide::repair_opening` rewrites in place. Sync:
/// it writes a file.
#[tauri::command]
pub fn ensure_workspace_guide(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<String, String> {
    let base = state.project_repo_path(&project_id).map_err(|e| e.to_string())?;
    agency_core::guide::ensure_guide(&base).map_err(|e| e.to_string())?;
    Ok(agency_core::guide::GUIDE_FILE.to_string())
}

/// Every checkbox task in a root's docs corpus (one-stop Phase 8) — same walk
/// as the corpus reads, but only task lines cross the IPC boundary. Async:
/// read-only and polled from Home.
#[tauri::command]
pub async fn scan_tasks(
    state: State<'_, AppState>,
    root: FileRoot,
    docs_dir: String,
) -> Result<Vec<agency_core::files::TaskHit>, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::scan_tasks(&base, &docs_dir).map_err(|e| e.to_string())
}

/// Flip one checkbox task in place (one-stop Phase 8). Sync like the other
/// mutating file commands; the core re-verifies the line before writing and
/// returns false when the caller's view was stale.
#[tauri::command]
pub fn toggle_task(
    state: State<'_, AppState>,
    root: FileRoot,
    docs_dir: String,
    rel_path: String,
    line: u32,
    checked: bool,
) -> Result<bool, String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::toggle_task(&base, &docs_dir, &rel_path, line, checked)
        .map_err(|e| e.to_string())
}

/// Content search under `dir` within a root (one-stop Phase 2). Hit paths come
/// back relative to `dir`. Async on purpose: a search must never wedge the
/// main thread — the core enforces hit/byte/time caps so it always returns.
#[tauri::command]
pub async fn search_files(
    state: State<'_, AppState>,
    root: FileRoot,
    dir: String,
    query: agency_core::search::SearchQuery,
) -> Result<Vec<agency_core::search::SearchHit>, String> {
    let base = resolve_root(&state, &root)?;
    let target = agency_core::files::abs_path(&base, &dir).map_err(|e| e.to_string())?;
    agency_core::search::search_files(&target, &query).map_err(|e| e.to_string())
}

/// Sorted relative file paths under `dir` within a root — quick-open's name
/// list (one-stop Phase 3). Same file set as the fallback search engine:
/// gitignore respected in repos, bounded walk elsewhere. Async like
/// search_files: listing a big tree must not wedge the IPC thread.
#[tauri::command]
pub async fn list_files(
    state: State<'_, AppState>,
    root: FileRoot,
    dir: String,
    max_files: usize,
) -> Result<Vec<String>, String> {
    let base = resolve_root(&state, &root)?;
    let target = agency_core::files::abs_path(&base, &dir).map_err(|e| e.to_string())?;
    Ok(agency_core::search::list_root_files(&target, max_files))
}

/// Write base64-decoded bytes to a new file (refuses to clobber). Used for
/// pasting images into docs notes.
#[tauri::command]
pub fn write_file_base64(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
    b64: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    let bytes = STANDARD.decode(b64.as_bytes()).map_err(|e| e.to_string())?;
    agency_core::files::write_file_bytes(&base, &rel_path, &bytes).map_err(|e| e.to_string())
}

/// Copy a file from outside the root into it (refuses to clobber). Used for
/// attaching dropped or picked files to an issue, where the UI holds a path
/// rather than the bytes.
#[tauri::command]
pub fn import_file(
    state: State<'_, AppState>,
    root: FileRoot,
    src_path: String,
    rel_path: String,
) -> Result<(), String> {
    let base = resolve_root(&state, &root)?;
    agency_core::files::import_file(&base, std::path::Path::new(&src_path), &rel_path)
        .map_err(|e| e.to_string())
}

/// Copy a file or a whole folder from outside the root into it (refuses to
/// clobber). Used by the Files and Docs trees for a Finder drop, which can be
/// either. Async, where `import_file` is not: a drop can run to 500 MB and a
/// folder to 20,000 entries, and a sync command runs on the main thread, so the copy
/// froze the window for as long as it took.
#[tauri::command]
pub async fn import_path(
    state: State<'_, AppState>,
    root: FileRoot,
    src_path: String,
    rel_path: String,
) -> Result<agency_core::files::Imported, String> {
    let base = resolve_root(&state, &root)?;
    tauri::async_runtime::spawn_blocking(move || {
        agency_core::files::import_path(&base, std::path::Path::new(&src_path), &rel_path)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Which of a Finder drop's paths are folders (following links, as the import
/// does), so the tree can pick a free name for each before importing it: a
/// folder has no extension to number in front of, and "v1.2" colliding should
/// become "v1.2 2", not "v1 2.2". Anything unreadable reports false and is left
/// for the import to refuse with a reason.
#[tauri::command]
pub fn dropped_folders(paths: Vec<String>) -> Vec<bool> {
    paths.iter().map(|p| std::fs::metadata(p).is_ok_and(|m| m.is_dir())).collect()
}

/// Raw file bytes as base64, for the file browser's image/PDF previews.
#[tauri::command]
pub async fn read_file_base64(
    state: State<'_, AppState>,
    root: FileRoot,
    rel_path: String,
) -> Result<BinaryContents, String> {
    let base = resolve_root(&state, &root)?;
    let f = agency_core::files::read_file_bytes(&base, &rel_path).map_err(|e| e.to_string())?;
    Ok(BinaryContents {
        b64: STANDARD.encode(&f.bytes),
        mime: f.mime.to_string(),
        too_large: f.too_large,
        stat: f.stat,
    })
}
