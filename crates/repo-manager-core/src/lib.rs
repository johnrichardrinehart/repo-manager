use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use directories::BaseDirs;
use log::{debug, warn};
use prost::Message;
use repo_help_derive::{HelpGroup, HelpTemplate};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use url::Url;

const DEFAULT_DETECT_RELATED: bool = true;
const DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED: bool = true;
const DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED: bool = true;
const CURRENT_CONFIG_VERSION: u32 = 1;
const RPC_PROTOCOL_VERSION: u32 = 1;
const BACKGROUND_FETCH_MIN_WAKE_SECONDS: u64 = 1;
const BACKGROUND_FETCH_MAX_WAKE_SECONDS: u64 = 300;
/// Longest one background `git fetch` may run. Git's SSH transport has no
/// timeout of its own, and ssh without ServerAlive options waits forever on a
/// connection whose other end is gone, for example after the machine slept.
/// The background pass fetches one repository at a time, so without a bound
/// one such fetch stops every later one.
const BACKGROUND_FETCH_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a timed-out fetch gets after SIGTERM, so that Git can remove its
/// lock files and temporary packs, before SIGKILL.
const BACKGROUND_FETCH_TERM_GRACE: Duration = Duration::from_secs(10);
const DEFAULT_TMP_REF_GRACE_PERIOD_SECONDS: u64 = 30 * 24 * 60 * 60;
const REPO_VIEW_METADATA_FILE: &str = ".repo-manager-view.json";
const REPO_VIEW_METADATA_VERSION: u32 = 2;
const CONFIG_SCHEMA_V1: &str = include_str!("../schemas/config/v1/schema.json");
const NON_BARE_TRACKING_REASON: &str =
    "checkout is non-bare and will be converted to a bare repository when tracked";

pub mod api {
    include!(concat!(env!("OUT_DIR"), "/repo_manager.v1.rs"));
}

#[derive(Debug, Parser)]
#[command(
    name = "repo",
    version,
    disable_help_subcommand = true,
    about = "Manage local Git repository placement, metadata, forks, worktrees, and old-path aliases",
    long_about = "Manage local Git repositories using a stable locator model: <authority>/<remote-path>.\n\nCanonical repositories and forks live under <root>/clones. Development worktrees live under <root>/dev-worktrees.\n\nWhen --config is omitted, repo-manager layers config from each $XDG_CONFIG_DIRS entry before the user config from $XDG_CONFIG_HOME. Environment variables and explicit CLI options override persisted config."
)]
pub struct Cli {
    #[command(flatten)]
    config: ConfigArgs,

    #[arg(
        long,
        global = true,
        value_name = "DIR",
        help = "Run repository-context commands as if started from DIR"
    )]
    dir: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        help = "Print command results as machine-readable JSON"
    )]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Default, Args)]
struct ConfigArgs {
    #[arg(
        long,
        env = "REPO_MANAGER_CONFIG",
        value_name = "PATH",
        help = "Config file path (default: $XDG_CONFIG_HOME/repo-manager/config.json)",
        long_help = "Config file path to load. When omitted, repo-manager layers /repo-manager/config.json from each $XDG_CONFIG_DIRS entry, then $XDG_CONFIG_HOME/repo-manager/config.json or ~/.config/repo-manager/config.json when XDG_CONFIG_HOME is unset."
    )]
    config: Option<PathBuf>,

    #[arg(
        long,
        env = "REPO_MANAGER_STATE",
        value_name = "PATH",
        help = "SQLite metadata database path (default: $XDG_STATE_HOME/repo-manager/repos.sqlite)",
        long_help = "SQLite metadata database path. Defaults to $XDG_STATE_HOME/repo-manager/repos.sqlite, or ~/.local/state/repo-manager/repos.sqlite when XDG_STATE_HOME is unset."
    )]
    state: Option<PathBuf>,

    #[arg(
        long,
        env = "REPO_MANAGER_CACHE_ROOT",
        value_name = "DIR",
        help = "XDG cache directory for disposable forge metadata (default: $XDG_CACHE_HOME/repo-manager)",
        long_help = "XDG cache directory for disposable forge metadata such as GitHub repository API responses. Defaults to $XDG_CACHE_HOME/repo-manager, or ~/.cache/repo-manager when XDG_CACHE_HOME is unset."
    )]
    cache_root: Option<PathBuf>,

    #[arg(
        long,
        env = "REPO_MANAGER_ROOT",
        value_name = "DIR",
        help = "Repo-manager root directory (default: ~/code)",
        long_help = "Repo-manager root directory. Canonical repositories and forks live under <root>/clones; development worktrees live under <root>/dev-worktrees. Defaults to ~/code."
    )]
    root: Option<PathBuf>,

    #[arg(
        long,
        env = "REPO_MANAGER_RPC_URL",
        value_name = "URL",
        help = "Unix-domain RPC endpoint for repository lifecycle events (default: user runtime socket)",
        long_help = "Unix-domain RPC endpoint for repository lifecycle events. Defaults to unix://$XDG_RUNTIME_DIR/repo-manager/socket when XDG_RUNTIME_DIR is set."
    )]
    rpc_url: Option<String>,

    #[arg(
        long,
        env = "REPO_MANAGER_CLIENT_ID",
        value_name = "UUID",
        help = "Stable client identifier sent with repository lifecycle RPC events"
    )]
    client_id: Option<String>,

    #[arg(
        long,
        env = "REPO_MANAGER_ASSUME_ORIGIN_AS_CANONICAL",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Treat origin as canonical during manage without prompting"
    )]
    assume_origin_as_canonical: Option<bool>,

    #[arg(
        long,
        env = "REPO_MANAGER_AUTO_CREATE_REMOTE",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Create remote repositories during `repo create` by default"
    )]
    auto_create_remote: Option<bool>,

    #[arg(
        long,
        env = "REPO_MANAGER_WORKTREE_USE_RELATIVE_PATHS",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Link Git worktrees with relative paths so a shared root resolves under any mount prefix (default: true)"
    )]
    worktree_use_relative_paths: Option<bool>,
}

#[derive(Debug, Parser)]
#[command(
    name = "repod",
    version,
    about = "Run the repo-manager RPC daemon",
    long_about = "Run the repo-manager RPC daemon.\n\nThe daemon receives repository lifecycle events from clients over a Unix domain socket. When related-history detection is configured, clone completion and manage requests make the daemon scan the client-provided event root for other Git repositories, compare commit history, and record pending relationship decisions."
)]
struct RepodCli {
    #[command(flatten)]
    config: DaemonConfigArgs,

    #[command(flatten)]
    daemon: DaemonArgs,
}

#[derive(Debug, Clone, Default, Args)]
struct DaemonConfigArgs {
    #[arg(
        long,
        env = "REPO_MANAGER_CONFIG",
        value_name = "PATH",
        help = "Config file path (default: $XDG_CONFIG_HOME/repo-manager/config.json)",
        long_help = "Config file path to load. When omitted, repo-manager layers /repo-manager/config.json from each $XDG_CONFIG_DIRS entry, then $XDG_CONFIG_HOME/repo-manager/config.json or ~/.config/repo-manager/config.json when XDG_CONFIG_HOME is unset."
    )]
    config: Option<PathBuf>,

    #[arg(
        long,
        env = "REPO_MANAGER_STATE",
        value_name = "PATH",
        help = "SQLite metadata database path (default: $XDG_STATE_HOME/repo-manager/repos.sqlite)",
        long_help = "SQLite metadata database path. Defaults to $XDG_STATE_HOME/repo-manager/repos.sqlite, or ~/.local/state/repo-manager/repos.sqlite when XDG_STATE_HOME is unset."
    )]
    state: Option<PathBuf>,

    #[arg(
        long,
        env = "REPO_MANAGER_RPC_URL",
        value_name = "URL",
        help = "Unix-domain RPC endpoint for repository lifecycle events (default: user runtime socket)",
        long_help = "Unix-domain RPC endpoint for repository lifecycle events. Defaults to unix://$XDG_RUNTIME_DIR/repo-manager/socket when XDG_RUNTIME_DIR is set."
    )]
    rpc_url: Option<String>,

    #[arg(
        long,
        env = "REPO_MANAGER_DETECT_RELATED",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Enable shared-history review after clone completion and manage requests (default: true)"
    )]
    detect_related: Option<bool>,

    #[arg(
        long,
        env = "REPO_MANAGER_CLONE_START_TTL_MINUTES",
        value_name = "MINUTES",
        help = "TTL for in-progress clone events (default: 60)"
    )]
    clone_start_ttl_minutes: Option<u64>,

    #[arg(
        long,
        env = "REPO_MANAGER_RPC_RATE_LIMIT_PER_SECOND",
        value_name = "N",
        help = "RPC receive rate limit per client (default: 1; 0 disables)"
    )]
    rpc_rate_limit_per_second: Option<u32>,

    #[arg(
        long,
        env = "REPO_MANAGER_BACKGROUND_FETCH_MINIMUM_INTERVAL_SECONDS",
        value_name = "SECONDS",
        help = "Minimum interval between background fetches per tracked clone; disabled when unset"
    )]
    background_fetch_minimum_interval_seconds: Option<u64>,

    #[arg(
        long,
        env = "REPO_MANAGER_KEEP_DEFAULT_BRANCH_UPDATED",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Fast-forward fork default branches locally to match canonical default branches (default: true)"
    )]
    keep_default_branch_updated: Option<bool>,

    #[arg(
        long,
        env = "REPO_MANAGER_KEEP_DEFAULT_BRANCHES_ALIGNED",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Update fork default branch names locally when the canonical default branch changes (default: true)"
    )]
    keep_default_branches_aligned: Option<bool>,
}

#[derive(Debug, Subcommand, HelpTemplate)]
enum Commands {
    #[command(flatten, next_help_heading = "Setup")]
    Setup(SetupCommands),
    #[command(flatten, next_help_heading = "Repository operations")]
    RepositoryOperations(RepositoryOperationCommands),
    #[command(flatten, next_help_heading = "Organizational Changes")]
    OrganizationalChanges(OrganizationalChangeCommands),
    #[command(flatten, next_help_heading = "Organizational Analysis")]
    OrganizationalAnalysis(OrganizationalAnalysisCommands),
    #[command(flatten, next_help_heading = "Daemon")]
    Daemon(DaemonCommands),
}

#[derive(Debug, Subcommand, HelpGroup)]
#[help_group(title = "Setup")]
enum SetupCommands {
    #[command(
        about = "Persist common repo-manager settings to a config file",
        long_about = "Persist common repo-manager settings to a config file.\n\nValues written by setup are loaded on future runs from the selected file. Environment variables and top-level CLI options still override persisted config at runtime."
    )]
    Setup(SetupArgs),
}

#[derive(Debug, Subcommand, HelpGroup)]
#[help_group(title = "Repository operations")]
enum RepositoryOperationCommands {
    #[command(about = "Clone a repository into the managed clone root")]
    Clone(CloneArgs),
    #[command(
        about = "Create a remote repository and clone it into the managed clone root",
        long_about = "Create a remote repository on GitHub, SourceHut, or a configured Forgejo host, then clone it into the managed clone root.\n\nThe forge backend is inferred for github.com and git.sr.ht. Other authorities must be listed under `forges` in repo-manager config. The command fails if the remote repository already exists or if the target path already exists locally."
    )]
    Create(CreateArgs),
    #[command(about = "Fetch a managed repository or namespace-backed fork view")]
    Fetch(FetchArgs),
    #[command(about = "List or create branches for a managed repository or fork view")]
    Branch(BranchArgs),
    #[command(
        about = "Register an existing checkout under the managed clone root",
        long_about = "Register an existing Git checkout under the managed clone root without cloning it.\n\nUse this for a repository that already exists on disk. The command resolves the Git worktree root, chooses a canonical URL from its remotes or an interactive prompt, moves the checkout into its managed locator path when needed, records it in repo-manager metadata, and asks repod to review repositories under the clone root for shared Git history."
    )]
    Manage(ManageArgs),
    #[command(about = "Create or register a fork view for a canonical repository or fork parent")]
    Fork(ForkArgs),
    #[command(
        about = "Find missing tracked checkouts, unmanaged clone-root repos, and unmaterialized fork/mirror worktrees",
        long_about = "Find missing checkout paths, Git repositories under the clone root that are absent from repo-manager metadata, and incomplete fork/mirror worktree relationships.\n\nrepo-manager checks repositories and relationships recorded in its SQLite database, then scans the managed clone root for out-of-band checkouts whose origin remote can be parsed as a locator.\n\nBy default, this command is read-only. With --repair, it removes safe stale metadata rows, records repairable unmanaged clone-root checkouts, updates metadata for moved managed checkouts, and converts repairable fork/mirror checkouts into Git worktrees of their canonical checkouts."
    )]
    Check(CheckArgs),
    #[command(
        hide = true,
        about = "Deprecated alias for `repo check --repair`",
        long_about = "Deprecated alias for `repo check --repair`."
    )]
    Repair(DeprecatedRepairArgs),
    #[command(about = "Manage development worktrees under the managed dev-worktree root")]
    Worktree(WorktreeCommand),
    #[command(about = "Inspect or clean temporary Git refs")]
    Refs(RefsCommand),
    #[command(
        name = "repos",
        visible_alias = "repositories",
        about = "Inspect or change managed repository relationship metadata"
    )]
    Repos(ReposCommand),
}

#[derive(Debug, Subcommand, HelpGroup)]
#[help_group(title = "Organizational Changes")]
enum OrganizationalChangeCommands {
    // Move and successor are intentionally separate concepts. A move is the
    // same hosted repository at a new locator; a successor records that the
    // canonical source continued elsewhere after the old source stopped being
    // the canonical place to use. Successors do not alias paths or merge
    // repository records.
    #[command(
        about = "Same repo, new locator (e.g. renamed/transferred GitHub repo)",
        long_about = "Record and apply a move for the same hosted repository at a new locator.\n\nUse this when the same repository was renamed, transferred, or otherwise kept its hosted repository record but changed locator. `repo move` moves the real directory, records historical locators, updates remotes, and makes old paths aliases of the current path.\n\nIf NEW_URL is a full URL (with a scheme such as https:// or ssh://, or scp style such as git@host:owner/repo), origin is set to exactly that URL. If NEW_URL is a bare locator such as github.com/owner/repo, origin keeps its URL form and only the locator changes; without an origin, the URL form of `repo clone` is used. Other remotes and push URLs that name the old repository keep their own URL form and get the new locator.\n\nDo not use this for canonicalization changes where the old source was archived, source-closed, deleted, or resumed elsewhere as a distinct repository. Use `repo successor set` for that."
    )]
    Move(MoveArgs),
    // Reconcile operates only on repositories already known to the metadata DB.
    // Arbitrary local-directory inventory is intentionally out of scope.
    #[command(
        about = "Apply URL/path changes for managed repos (e.g. forge redirect or origin drift)",
        long_about = "Detect managed repositories whose locator changed by probing supported forge metadata first, then by comparing the configured origin URL with the stored current locator.\n\nGitHub repository redirects are probed through the GitHub repository API. When drift is found, reconcile applies the same move behavior as `repo move`: it moves the real directory, records the new current locator, updates origin, and creates historical alias symlinks."
    )]
    Reconcile,
    #[command(
        about = "Canonicalization change (e.g. old source archived/source-closed/deleted)",
        long_about = "Record a canonicalization change without treating it as a repository move.\n\nUse this when the old source was archived, source-closed, deleted, or otherwise stopped being the canonical source, and development resumed under a different organization or repository. Successors are metadata only: they do not move the old checkout, do not create alias symlinks, and do not merge the old and new repository records.\n\nUse `repo move` instead for a rename, transfer, or locator change of the same hosted repository."
    )]
    Successor(SuccessorCommand),
}

#[derive(Debug, Subcommand, HelpGroup)]
#[help_group(title = "Organizational Analysis")]
enum OrganizationalAnalysisCommands {
    // Aliases are old locator paths created by moves. They are not shell
    // aliases and not alternate remotes.
    #[command(
        about = "Show old paths that symlink to the current moved repo path",
        long_about = "Show historical locator paths and old-path symlinks for a repository after moves.\n\nThese aliases are filesystem paths created by `repo move` or `repo reconcile`; they are not shell aliases and not Git remotes."
    )]
    Aliases(AliasesCommand),
    #[command(
        about = "Review repositories with shared Git history",
        long_about = "List and resolve shared-history candidates.\n\nThese are suggestions only: shared Git objects can mean mirrors, forks, moved repositories, vendor trees, or unrelated repositories with common ancestry."
    )]
    Related(RelatedCommand),
}

#[derive(Debug, Subcommand, HelpGroup)]
#[help_group(title = "Daemon")]
enum DaemonCommands {
    #[command(about = "Interact with the repo-manager daemon")]
    Daemon(DaemonCommand),
}

#[derive(Debug, Args)]
struct SetupArgs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Config file to write (default: same path as top-level --config)"
    )]
    file: Option<PathBuf>,

    #[arg(long, value_name = "PATH", help = "Persist the metadata database path")]
    state: Option<PathBuf>,

    #[arg(
        long,
        value_name = "DIR",
        help = "Persist the XDG cache directory for disposable forge metadata"
    )]
    cache_root: Option<PathBuf>,

    #[arg(
        long,
        value_name = "DIR",
        help = "Persist the repo-manager root directory"
    )]
    root: Option<PathBuf>,

    #[arg(
        long,
        value_name = "URL",
        help = "Persist the repository lifecycle RPC endpoint"
    )]
    rpc_url: Option<String>,

    #[arg(
        long,
        value_name = "UUID",
        help = "Persist a stable client identifier (default: generate one)"
    )]
    client_id: Option<String>,

    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Persist origin-as-canonical behavior for `repo manage`"
    )]
    assume_origin_as_canonical: Option<bool>,

    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Persist whether `repo create` creates a remote before cloning"
    )]
    auto_create_remote: Option<bool>,

    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Persist whether Git worktrees use relative path references (default: true)"
    )]
    worktree_use_relative_paths: Option<bool>,
}

#[derive(Debug, Args)]
struct DaemonArgs {
    #[arg(
        long,
        value_name = "URL",
        help = "Unix-domain RPC endpoint to listen on (default: configured RPC endpoint)"
    )]
    listen: Option<String>,
}

#[derive(Debug, Args)]
struct CloneArgs {
    #[arg(
        value_name = "URL",
        help = "Git URL or locator to clone",
        long_help = "Git URL or locator to clone. The URL is normalized into <authority>/<remote-path> and placed under the clone root."
    )]
    url: String,
}

#[derive(Debug, Args)]
struct CreateArgs {
    #[arg(
        value_name = "URL",
        help = "Git URL or locator for the repository to create",
        long_help = "Git URL or locator for the repository to create. The URL is normalized into <authority>/<remote-path>, created on the corresponding forge, and cloned under the clone root."
    )]
    url: String,

    #[arg(
        long,
        conflicts_with = "public",
        help = "Create the remote repository as private"
    )]
    private: bool,

    #[arg(
        long,
        conflicts_with = "private",
        help = "Create the remote repository as public"
    )]
    public: bool,

    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        overrides_with = "no_auto_create_remote",
        help = "Create the remote repository before cloning"
    )]
    auto_create_remote: Option<bool>,

    #[arg(
        long,
        overrides_with = "auto_create_remote",
        help = "Only create the local managed checkout; do not create a remote repository"
    )]
    no_auto_create_remote: bool,
}

#[derive(Debug, Args)]
struct FetchArgs {
    #[arg(
        value_name = "REMOTE",
        default_value = "origin",
        help = "Remote to fetch (default: origin)"
    )]
    remote: String,
}

#[derive(Debug, Args)]
struct BranchArgs {
    #[arg(
        value_name = "BRANCH",
        help = "Branch to create; omit to list branches"
    )]
    branch: Option<String>,

    #[arg(
        value_name = "START_POINT",
        help = "Optional start point for a newly created branch"
    )]
    start_point: Option<String>,
}

#[derive(Debug, Args)]
struct ManageArgs {
    #[arg(
        value_name = "PATH",
        default_value = ".",
        help = "Existing Git checkout path or subdirectory to register"
    )]
    path: PathBuf,

    #[arg(long, help = "Treat origin as canonical without prompting")]
    assume_origin_as_canonical: bool,
}

#[derive(Debug, Args)]
struct ForkArgs {
    #[arg(
        value_name = "FORK_URL",
        help = "Git URL or locator for the fork repository"
    )]
    fork_url: String,

    #[arg(
        long,
        value_name = "CANONICAL_URL",
        help = "Immediate parent or canonical upstream Git URL or locator for this fork"
    )]
    canonical: String,

    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Per-fork override for keeping the fork's default branch fast-forwarded to canonical"
    )]
    keep_default_branch_updated: Option<bool>,

    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        help = "Per-fork override for aligning the fork's default branch name with canonical"
    )]
    keep_default_branches_aligned: Option<bool>,
}

#[derive(Debug, Args)]
struct CheckArgs {
    #[arg(
        long,
        help = "Open an editor-backed repair plan for stale metadata, unmanaged checkouts, repository formats, and fork/mirror structure"
    )]
    repair: bool,

    #[arg(
        long,
        help = "Print a read-only JSON inventory of tracked repositories, discovered Git directories, and background fetch state"
    )]
    dump: bool,
}

#[derive(Debug, Args)]
struct DeprecatedRepairArgs {
    #[arg(long, help = "Deprecated; `repo check` is read-only by default")]
    check: bool,
}

#[derive(Debug, Args)]
struct MoveArgs {
    #[arg(
        value_name = "REPO_REF",
        help = "Existing same-hosted-repository URL, current locator, or historical locator"
    )]
    repo_ref: String,
    #[arg(
        value_name = "NEW_URL",
        help = "New Git URL or locator for the same hosted repository. A full URL (with a scheme, or scp style) becomes origin exactly; a bare locator keeps origin's URL form"
    )]
    new_url: String,
}

#[derive(Debug, Subcommand)]
enum WorktreeSubcommand {
    #[command(about = "Create a development worktree under the managed dev-worktree root")]
    Add(WorktreeAddArgs),
    #[command(about = "Remove empty worktree directories below each authority")]
    Clean,
}

#[derive(Debug, Args)]
struct WorktreeCommand {
    #[command(subcommand)]
    command: WorktreeSubcommand,
}

#[derive(Debug, Subcommand)]
enum RefsSubcommand {
    #[command(
        name = "gc",
        about = "Remove old temporary refs that stable refs already preserve"
    )]
    Gc(RefsGcArgs),
}

#[derive(Debug, Args)]
struct RefsCommand {
    #[command(subcommand)]
    command: RefsSubcommand,
}

#[derive(Debug, Clone, Args)]
struct RefsGcArgs {
    #[arg(
        long,
        default_value_t = DEFAULT_TMP_REF_GRACE_PERIOD_SECONDS,
        value_name = "SECONDS",
        help = "Keep temporary refs newer than this grace period"
    )]
    grace_period_seconds: u64,

    #[arg(long, help = "List removable refs without deleting them")]
    dry_run: bool,

    #[arg(
        long,
        help = "Delete old temporary refs whose commits are unreachable from stable refs"
    )]
    prune_unreachable: bool,
}

#[derive(Debug, Clone, Args)]
struct WorktreeAddArgs {
    #[arg(
        value_name = "REPO_OR_NAME",
        help = "Canonical repository URL/locator, or worktree name when --dir selects a repository"
    )]
    repo_or_name: String,
    #[arg(
        value_name = "NAME_OR_START_POINT",
        help = "Worktree name, or optional start point when --dir selects a repository"
    )]
    name_or_start_point: Option<String>,
    #[arg(
        value_name = "START_POINT",
        help = "Optional Git start point: branch, tag, SHA, remote branch, or commit-ish"
    )]
    start_point: Option<String>,

    #[arg(
        short = 'b',
        long,
        value_name = "BRANCH",
        help = "Create and check out a new branch in the worktree"
    )]
    branch: Option<String>,

    #[arg(long, help = "Create the worktree detached at the start point")]
    detach: bool,

    #[arg(long, help = "Pass --force to git worktree add")]
    force: bool,

    #[arg(
        long,
        help = "After creating the worktree, hard-reset it to START_POINT"
    )]
    reset: bool,
}

#[derive(Debug, Subcommand)]
enum ReposSubcommand {
    #[command(
        name = "set-type",
        about = "Change a managed repository relationship type",
        long_about = "Change a managed repository relationship type.\n\nREPO_PATH is the root-relative path shown as `id` in `repo check --dump`, such as clones/github.com/example/repo. Absolute managed paths are also accepted.\n\nChanging to fork or mirror requires --canonical. The value may be the immediate fork/mirror parent or the ultimate canonical repository: another dumped repo path, a managed locator, or a Git URL/locator. If the parent is itself a fork/mirror, repo-manager records that immediate parent while materializing the new repository against the ultimate canonical bare repository."
    )]
    SetType(RepoSetTypeArgs),

    #[command(
        name = "set-fork-policy",
        about = "Configure default-branch update and alignment policy for a fork",
        long_about = "Configure per-fork overrides for keeping a fork's default branch fast-forwarded to its canonical repository (`keep-default-branch-updated`) and aligning its default branch name when canonical's default branch changes (`keep-default-branches-aligned`).\n\nAccepts `true`, `false`, or `default` (to inherit the global config default, which is `true`)."
    )]
    SetForkPolicy(RepoSetForkPolicyArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ForkPolicyValue {
    True,
    False,
    Default,
}

impl ForkPolicyValue {
    fn to_override(self) -> Option<bool> {
        match self {
            Self::True => Some(true),
            Self::False => Some(false),
            Self::Default => None,
        }
    }
}

#[derive(Debug, Args)]
struct RepoSetForkPolicyArgs {
    #[arg(
        value_name = "REPO_PATH",
        help = "Root-relative or absolute managed fork repository path"
    )]
    repo_path: PathBuf,

    #[arg(
        long,
        value_enum,
        value_name = "true|false|default",
        help = "Keep the fork's local default branch fast-forwarded to canonical"
    )]
    keep_default_branch_updated: Option<ForkPolicyValue>,

    #[arg(
        long,
        value_enum,
        value_name = "true|false|default",
        help = "Align the fork's local default branch name with canonical"
    )]
    keep_default_branches_aligned: Option<ForkPolicyValue>,
}

#[derive(Debug, Args)]
struct ReposCommand {
    #[command(subcommand)]
    command: ReposSubcommand,
}

#[derive(Debug, Args)]
struct RepoSetTypeArgs {
    #[arg(
        value_name = "REPO_PATH",
        help = "Root-relative or absolute managed repository path"
    )]
    repo_path: PathBuf,

    #[arg(
        value_name = "TYPE",
        help = "Repository type: canonical, fork, or mirror"
    )]
    repo_type: String,

    #[arg(
        long,
        value_name = "CANONICAL",
        help = "Immediate parent or canonical repository path, URL, or locator required for fork/mirror"
    )]
    canonical: Option<String>,
}

#[derive(Debug, Subcommand)]
enum SuccessorSubcommand {
    #[command(
        about = "Record canonical source continuation without treating it as a move",
        long_about = "Record that the canonical source for a project continued at a different repository without treating that change as a rename or transfer.\n\nThis is for cases where the old source was archived, source-closed, deleted, or otherwise ceased to be the source to use. It records metadata only and deliberately does not move paths or create aliases."
    )]
    Set(SuccessorSetArgs),
}

#[derive(Debug, Args)]
struct SuccessorCommand {
    #[command(subcommand)]
    command: SuccessorSubcommand,
}

#[derive(Debug, Args)]
struct SuccessorSetArgs {
    #[arg(
        value_name = "OLD_REF",
        help = "Old source URL or locator that stopped being canonical"
    )]
    old_ref: String,
    #[arg(
        value_name = "NEW_URL",
        help = "New canonical source URL or locator, not a rename target"
    )]
    new_url: String,
}

#[derive(Debug, Subcommand)]
enum AliasesSubcommand {
    #[command(
        about = "List old locator paths/symlinks for a moved repository",
        long_about = "List old locator paths and symlinks for a repository after same-identity moves.\n\nExample: after `github.com/old/repo` moves to `github.com/new/repo`, aliases list shows the old path that points directly to the current real path."
    )]
    List(RepoRef),
}

#[derive(Debug, Args)]
struct AliasesCommand {
    #[command(subcommand)]
    command: AliasesSubcommand,
}

#[derive(Debug, Subcommand)]
enum RelatedSubcommand {
    #[command(about = "List unresolved shared-history suggestions")]
    List(RelatedListArgs),
    #[command(
        about = "Resolve a shared-history suggestion",
        long_about = "Resolve a shared-history suggestion with an explicit relationship.\n\n`repo related list` labels the two repositories of each suggestion A (first line) and B (second line). KIND is read as a statement about A and B, such as \"A is a fork of B\" or \"A was succeeded by B\". Pass --reverse to swap the roles: \"B is a fork of A\". To change a resolved suggestion, pass --replace (or confirm when asked): its resolution is undone first, as `repo related unresolve` does.\n\nEvery kind except unrelated restructures the checkouts. The parent (B, or A with --reverse) is stored in the related set's canonical repository, which keeps the only bare Git directory: B itself, or the repository B is already stored in when B is a fork, mirror or predecessor view. That repository is marked canonical. When a third repository of the related set is already canonical, resolving fails until B's own relationship to it is resolved.\n\n  fork, mirror  A becomes a fork or mirror namespace view inside the canonical Git directory.\n  successor     A becomes a predecessor namespace view inside the canonical Git directory and is recorded as `repo successor set A B` would.\n  moved         A is folded into B: B keeps A's branches, A's dev worktrees move under B, and A's old path becomes an alias symlink to B, like `repo move`.\n\nRepositories stored in A's Git directory (its own forks, mirrors and predecessors) move with it, and A's dev worktrees are re-created against the new Git directory, so they must be clean. To mark a repository canonical before any suggestion is resolved, use `repo repos set-type <PATH> canonical`."
    )]
    Resolve(RelatedResolveArgs),
    #[command(
        about = "Undo a resolution and reopen its suggestion",
        long_about = "Undo the resolution of a suggestion and reopen it.\n\nA fork, mirror or predecessor view becomes a standalone bare repository at its own path again, rebuilt from its namespace in the canonical repository; views stored through it and the worktrees of both move with it, and the namespace is removed from the canonical repository only after the copy is verified. A moved repository is split back out: it is rebuilt at its old path from refs/repo-manager/moved/<locator>/, its worktrees move back, and it is its own repository again. An unrelated suggestion simply reopens. Worktrees that move must be clean. The canonical repository stays marked canonical.\n\nIDs come from `repo related list --all`."
    )]
    Unresolve(RelatedUnresolveArgs),
    #[command(
        about = "Relate any two managed repositories",
        long_about = "Relate two managed repositories as \"A <KIND> B\" without waiting for a shared-history suggestion, e.g. `repo related set github.com/me/tool fork github.com/org/tool`. A and B are locators, URLs or managed paths. The pair is recorded as a suggestion and resolved like `repo related resolve`; when the pair is already resolved, pass --replace (or confirm when asked) to undo that first."
    )]
    Set(RelatedSetArgs),
}

#[derive(Debug, Args)]
struct RelatedListArgs {
    #[arg(long, help = "Also list resolved suggestions and how to undo them")]
    all: bool,
}

#[derive(Debug, Args)]
struct RelatedUnresolveArgs {
    #[arg(
        value_name = "ID",
        help = "Resolved suggestion ID from `repo related list --all`"
    )]
    id: i64,
}

#[derive(Debug, Args)]
struct RelatedSetArgs {
    #[arg(value_name = "A", help = "Repository the relationship is about")]
    subject: String,

    #[arg(value_name = "KIND", help = "How A relates to B")]
    kind: RelatedKind,

    #[arg(value_name = "B", help = "Repository A relates to")]
    object: String,

    #[arg(long, help = "Undo an existing resolution of the pair first")]
    replace: bool,
}

#[derive(Debug, Args)]
struct RelatedCommand {
    #[command(subcommand)]
    command: RelatedSubcommand,
}

#[derive(Debug, Subcommand)]
enum DaemonSubcommand {
    #[command(about = "Check whether repod is reachable")]
    Ping,
}

#[derive(Debug, Args)]
struct DaemonCommand {
    #[command(subcommand)]
    command: DaemonSubcommand,
}

#[derive(Debug, Args)]
struct RelatedResolveArgs {
    #[arg(value_name = "ID", help = "Suggestion ID from `repo related list`")]
    id: i64,

    #[arg(value_name = "KIND", help = "How A relates to B (see possible values)")]
    kind: RelatedKind,

    #[arg(
        long,
        help = "Swap A and B, e.g. `fork --reverse` means B is a fork of A (not valid with unrelated)"
    )]
    reverse: bool,

    #[arg(long, help = "Undo the suggestion's existing resolution first")]
    replace: bool,
}

/// How repository A of a shared-history suggestion relates to repository B.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelatedKind {
    Fork,
    Mirror,
    Moved,
    Successor,
    Unrelated,
}

impl RelatedKind {
    const ALL: [Self; 5] = [
        Self::Fork,
        Self::Mirror,
        Self::Moved,
        Self::Successor,
        Self::Unrelated,
    ];

    fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Fork => "fork",
            Self::Mirror => "mirror",
            Self::Moved => "moved",
            Self::Successor => "successor",
            Self::Unrelated => "unrelated",
        }
    }

    /// Every kind but `unrelated` distinguishes A from B, accepts `--reverse`
    /// and restructures the checkouts.
    fn is_directional(self) -> bool {
        self != Self::Unrelated
    }

    /// The namespace view the subject becomes inside the canonical Git
    /// directory, if it becomes one.
    fn view_relationship(self) -> Option<&'static str> {
        match self {
            Self::Fork => Some("fork"),
            Self::Mirror => Some("mirror"),
            Self::Successor => Some("predecessor"),
            Self::Moved | Self::Unrelated => None,
        }
    }

    /// The relationship as a sentence about `subject` and `object`.
    fn statement(self, subject: &str, object: &str) -> String {
        match self {
            Self::Fork => format!("{subject} is a fork of {object}"),
            Self::Mirror => format!("{subject} is a mirror of {object}"),
            Self::Moved => format!("{subject} moved to {object}"),
            Self::Successor => format!("{subject} was succeeded by {object}"),
            Self::Unrelated => format!("{subject} and {object} are unrelated"),
        }
    }

    /// One-line meaning in terms of the A and B labels from `repo related list`.
    fn description(self) -> &'static str {
        match self {
            Self::Fork => "A is a fork of B; A becomes a fork view stored with B",
            Self::Mirror => "A is a mirror of B; A becomes a mirror view stored with B",
            Self::Moved => "A moved to B; A is folded into B and its path becomes an alias of B",
            Self::Successor => "A was succeeded by B; A becomes a predecessor view stored with B",
            Self::Unrelated => "A and B are unrelated; dismiss the suggestion (no direction)",
        }
    }
}

impl clap::ValueEnum for RelatedKind {
    fn value_variants<'a>() -> &'a [Self] {
        &Self::ALL
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.as_str()).help(self.description()))
    }
}

#[derive(Debug, Args)]
struct RepoRef {
    #[arg(
        value_name = "REPO_REF",
        help = "Repository URL, current locator, or historical locator"
    )]
    repo_ref: String,
}

#[derive(Debug, Clone)]
struct Config {
    config_path: PathBuf,
    state: PathBuf,
    cache_root: PathBuf,
    root: PathBuf,
    clone_root: PathBuf,
    dev_worktree_root: PathBuf,
    rpc_url: String,
    client_id: String,
    assume_origin_as_canonical: bool,
    auto_create_remote: bool,
    worktree_use_relative_paths: bool,
    create_default_visibility: RepoVisibility,
    forges: HashMap<String, ForgeConfig>,
    identities: IdentityMap,
    background_fetch_minimum_interval_seconds: Option<u64>,
    keep_default_branch_updated: bool,
    keep_default_branches_aligned: bool,
}

#[derive(Debug, Clone)]
struct DaemonConfig {
    state: PathBuf,
    detect_related: bool,
    clone_start_ttl_minutes: u64,
    rpc_rate_limit_per_second: u32,
    background_fetch_minimum_interval_seconds: Option<u64>,
    keep_default_branch_updated: bool,
    keep_default_branches_aligned: bool,
    identities: IdentityMap,
}

#[derive(Debug, Clone, Copy)]
struct Output {
    json: bool,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct FileConfig {
    #[serde(alias = "config-version")]
    config_version: Option<u32>,
    state: Option<PathBuf>,
    cache_root: Option<PathBuf>,
    root: Option<PathBuf>,
    rpc_url: Option<String>,
    client_id: Option<String>,
    assume_origin_as_canonical: Option<bool>,
    #[serde(alias = "auto-create-remote")]
    auto_create_remote: Option<bool>,
    #[serde(alias = "worktree-use-relative-paths")]
    worktree_use_relative_paths: Option<bool>,
    detect_related: Option<bool>,
    clone_start_ttl_minutes: Option<u64>,
    rpc_rate_limit_per_second: Option<u32>,
    #[serde(alias = "background-fetch-minimum-interval-seconds")]
    background_fetch_minimum_interval_seconds: Option<u64>,
    #[serde(
        alias = "keep-default-branch-updated",
        skip_serializing_if = "Option::is_none"
    )]
    keep_default_branch_updated: Option<bool>,
    #[serde(
        alias = "keep-default-branches-aligned",
        skip_serializing_if = "Option::is_none"
    )]
    keep_default_branches_aligned: Option<bool>,
    #[serde(alias = "create-default-visibility")]
    create_default_visibility: Option<RepoVisibility>,
    forges: Option<HashMap<String, ForgeConfig>>,
    identities: Option<IdentityMap>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RepoVisibility {
    #[default]
    Private,
    Public,
}

impl RepoVisibility {
    fn is_private(self) -> bool {
        matches!(self, Self::Private)
    }

    fn sourcehut(self) -> &'static str {
        match self {
            Self::Private => "PRIVATE",
            Self::Public => "PUBLIC",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct ForgeConfig {
    backend: ForgeBackend,
    #[serde(alias = "token-env")]
    token_env: Option<String>,
    #[serde(alias = "api-base-url")]
    api_base_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ForgeBackend {
    Github,
    Sourcehut,
    Forgejo,
}

/// Git identity settings keyed by locator prefix.
///
/// Keys are `<authority>`, `<authority>/<owner>`, `<authority>/<owner>/<repo>`,
/// or any deeper `/`-separated prefix of a locator key. Resolution walks the
/// prefixes of a locator from least to most specific; every field set on a
/// more specific entry overrides the same field from a less specific one, so
/// an owner entry that only sets `signing-key` still inherits the authority's
/// `ssh-identity-file`.
type IdentityMap = BTreeMap<String, IdentityConfig>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct IdentityConfig {
    #[serde(alias = "ssh_identity_file", skip_serializing_if = "Option::is_none")]
    ssh_identity_file: Option<PathBuf>,
    #[serde(alias = "signing_key", skip_serializing_if = "Option::is_none")]
    signing_key: Option<String>,
    #[serde(alias = "signing_format", skip_serializing_if = "Option::is_none")]
    signing_format: Option<SigningFormat>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum SigningFormat {
    Openpgp,
    Ssh,
    X509,
}

impl SigningFormat {
    fn git_value(self) -> &'static str {
        match self {
            Self::Openpgp => "openpgp",
            Self::Ssh => "ssh",
            Self::X509 => "x509",
        }
    }
}

/// The identity a locator resolves to after layering every matching prefix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RepoIdentity {
    ssh_identity_file: Option<PathBuf>,
    signing_key: Option<String>,
    signing_format: Option<SigningFormat>,
}

#[derive(Debug, Serialize)]
struct ReconcileReport {
    action: &'static str,
    planned_moves: Vec<ReconcileMove>,
    skipped: Vec<ReconcileSkip>,
}

#[derive(Debug, Serialize)]
struct ReconcileMove {
    repo_id: i64,
    repo_path: PathBuf,
    evidence: String,
    plan: MovePlan,
    remotes: Vec<RemoteRewrite>,
}

/// The result of `repo move`: the applied plan and the remotes it retargeted.
#[derive(Debug, Serialize)]
struct MoveReport {
    #[serde(flatten)]
    plan: MovePlan,
    remotes: Vec<RemoteRewrite>,
}

/// A Git remote that a move pointed at the new locator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RemoteRewrite {
    remote: String,
    /// The locator the remote pointed at before the move; `None` when its URL
    /// was not a supported Git locator.
    old_locator: Option<Locator>,
    new_locator: Locator,
}

#[derive(Debug, Serialize)]
struct ReconcileSkip {
    repo_id: i64,
    repo_path: PathBuf,
    reason: String,
}

#[derive(Debug, Serialize)]
struct RepairReport {
    action: &'static str,
    check: bool,
    repository_formats: Vec<RepairRepositoryFormat>,
    stale_paths: Vec<RepairStalePath>,
    untracked_checkouts: Vec<RepairUntrackedCheckout>,
    relationships: Vec<RepairRelationship>,
    identities: Vec<RepairIdentity>,
    skipped: Vec<RepairSkip>,
    backups: Vec<RepairBackup>,
}

#[derive(Debug, Serialize)]
struct CheckDump {
    action: &'static str,
    generated_at_epoch_seconds: i64,
    roots: CheckDumpRoots,
    tracked_repositories: Vec<TrackedRepositoryDump>,
    git_directories: Vec<GitDirectoryDump>,
}

#[derive(Debug, Serialize)]
struct CheckDumpRoots {
    clone_root: PathBuf,
    dev_worktree_root: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct ManagedRepositoryDump {
    id: String,
    #[serde(skip)]
    db_id: i64,
    #[serde(rename = "type")]
    repo_type: String,
    fork_depth: usize,
    locator: Locator,
    path: PathBuf,
    checkout_kind: String,
    parent: Option<RepositoryRelationEndpoint>,
    canonical: Option<RepositoryRelationEndpoint>,
    dependents: Vec<RepositoryRelationEndpoint>,
}

#[derive(Debug, Clone, Serialize)]
struct RepositoryRelationEndpoint {
    id: String,
    locator: Locator,
    path: PathBuf,
    relationship: String,
}

#[derive(Debug, Serialize)]
struct RepoTypeChangeResult {
    action: &'static str,
    id: String,
    previous_type: String,
    new_type: String,
    repository: ManagedRepositoryDump,
    shared_git_dir: Option<SharedGitDirResolution>,
}

#[derive(Debug, Serialize)]
struct RepoForkPolicyResult {
    action: &'static str,
    id: String,
    locator: Locator,
    path: PathBuf,
    default_branch: String,
    keep_default_branch_updated: bool,
    keep_default_branches_aligned: bool,
    keep_default_branch_updated_override: Option<bool>,
    keep_default_branches_aligned_override: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct ForkPolicyDump {
    default_branch: String,
    keep_default_branch_updated: bool,
    keep_default_branches_aligned: bool,
}

#[derive(Debug, Serialize)]
struct TrackedRepositoryDump {
    id: String,
    #[serde(rename = "type")]
    repo_type: String,
    fork_depth: usize,
    locator: Locator,
    path: PathBuf,
    exists: bool,
    checkout_kind: String,
    parent: Option<RepositoryRelationEndpoint>,
    canonical: Option<RepositoryRelationEndpoint>,
    dependents: Vec<RepositoryRelationEndpoint>,
    background_fetch: Option<BackgroundFetchState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fork_policy: Option<ForkPolicyDump>,
}

#[derive(Debug, Clone, Serialize)]
struct BackgroundFetchState {
    last_fetch_at: Option<i64>,
    last_changed_at: Option<i64>,
    learned_interval_seconds: i64,
    last_status: Option<String>,
    last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct GitDirectoryDump {
    id: Option<String>,
    path: PathBuf,
    kind: Option<String>,
    repository: Option<String>,
    repository_type: Option<String>,
    namespace: Option<String>,
    locator: Option<Locator>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct GitDirectoryRepositoryLink {
    id: String,
    repo_type: String,
    locator: Locator,
    namespace: Option<String>,
    worktree_source: PathBuf,
}

#[derive(Debug, Clone)]
struct GitDirectoryLink {
    id: Option<String>,
    repository: Option<GitDirectoryRepositoryLink>,
}

#[derive(Debug, Clone, Serialize)]
struct RepairStalePath {
    repo_id: i64,
    locator: Locator,
    path: PathBuf,
    status: RepairStalePathStatus,
    reasons: Vec<String>,
    #[serde(rename = "blocking_checkouts")]
    blocking_dependents: Vec<RepairStaleDependent>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RepairStalePathStatus {
    NeedsPrune,
    Pruned,
    Blocked,
}

#[derive(Debug, Clone, Serialize)]
struct RepairStaleDependent {
    relationship: String,
    locator: Locator,
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct RepairUntrackedCheckout {
    locator: Option<Locator>,
    path: PathBuf,
    status: RepairUntrackedCheckoutStatus,
    reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RepairRepositoryFormat {
    repo_id: i64,
    locator: Locator,
    path: PathBuf,
    status: RepairRepositoryFormatStatus,
    reasons: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RepairRepositoryFormatStatus {
    NeedsBareConversion,
    ConvertedToBare,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RepairUntrackedCheckoutStatus {
    NeedsTracking,
    Tracked,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
struct RepairIdentity {
    repo_id: i64,
    locator: Locator,
    path: PathBuf,
    scope: IdentityScope,
    status: RepairIdentityStatus,
    reasons: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RepairIdentityStatus {
    NeedsUpdate,
    Updated,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
struct RepairRelationship {
    relationship: String,
    #[serde(rename = "checkout_locator")]
    dependent_locator: Locator,
    #[serde(rename = "canonical_locator")]
    controlling_locator: Locator,
    #[serde(rename = "checkout_path")]
    dependent_path: PathBuf,
    #[serde(rename = "canonical_path")]
    controlling_path: PathBuf,
    status: RepairStatus,
    reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_git_dir: Option<SharedGitDirResolution>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RepairStatus {
    Ok,
    NeedsRepair,
    Repaired,
}

#[derive(Debug, Clone, Serialize)]
struct RepairSkip {
    relationship: String,
    #[serde(rename = "checkout_locator")]
    dependent_locator: Locator,
    #[serde(rename = "canonical_locator")]
    controlling_locator: Locator,
    reason: String,
}

#[derive(Debug, Clone)]
enum RpcEvent {
    Started(CloneStartedEvent),
    Finished(CloneFinishedEvent),
    Cancelled(CloneCancelledEvent),
    ManageRequested(ManageRequestedEvent),
}

#[derive(Debug, Clone)]
struct CloneStartedEvent {
    client_id: String,
    url: String,
    locator: Locator,
    path: PathBuf,
    scan_root: PathBuf,
}

#[derive(Debug, Clone)]
struct CloneFinishedEvent {
    client_id: String,
    url: String,
    locator: Locator,
    path: PathBuf,
    success: bool,
    scan_root: PathBuf,
}

#[derive(Debug, Clone)]
struct CloneCancelledEvent {
    client_id: String,
    url: String,
    locator: Locator,
    path: PathBuf,
    reason: String,
    scan_root: PathBuf,
}

#[derive(Debug, Clone)]
struct ManageRequestedEvent {
    client_id: String,
    url: String,
    locator: Locator,
    path: PathBuf,
    scan_root: PathBuf,
}

impl RpcEvent {
    fn to_proto(&self) -> api::CloneEvent {
        use api::clone_event::Event;

        let event = match self {
            Self::Started(event) => Event::Started(api::CloneStarted {
                client_id: event.client_id.clone(),
                url: event.url.clone(),
                locator: Some(locator_to_proto(&event.locator)),
                path: event.path.display().to_string(),
                scan_root: event.scan_root.display().to_string(),
            }),
            Self::Finished(event) => Event::Finished(api::CloneFinished {
                client_id: event.client_id.clone(),
                url: event.url.clone(),
                locator: Some(locator_to_proto(&event.locator)),
                path: event.path.display().to_string(),
                success: event.success,
                scan_root: event.scan_root.display().to_string(),
            }),
            Self::Cancelled(event) => Event::Cancelled(api::CloneCancelled {
                client_id: event.client_id.clone(),
                url: event.url.clone(),
                locator: Some(locator_to_proto(&event.locator)),
                path: event.path.display().to_string(),
                reason: event.reason.clone(),
                scan_root: event.scan_root.display().to_string(),
            }),
            Self::ManageRequested(event) => Event::ManageRequested(api::ManageRequested {
                client_id: event.client_id.clone(),
                url: event.url.clone(),
                locator: Some(locator_to_proto(&event.locator)),
                path: event.path.display().to_string(),
                scan_root: event.scan_root.display().to_string(),
            }),
        };

        api::CloneEvent {
            protocol_version: RPC_PROTOCOL_VERSION,
            event: Some(event),
        }
    }

    fn from_proto(message: api::CloneEvent) -> Result<Self> {
        use api::clone_event::Event;

        validate_rpc_protocol_version(message.protocol_version)?;

        match message
            .event
            .context("RPC clone event is missing event payload")?
        {
            Event::Started(event) => Ok(Self::Started(CloneStartedEvent {
                client_id: required_proto_string("client_id", event.client_id)?,
                url: required_proto_string("url", event.url)?,
                locator: locator_from_proto(event.locator)?,
                path: required_proto_path("path", event.path)?,
                scan_root: required_proto_path("scan_root", event.scan_root)?,
            })),
            Event::Finished(event) => Ok(Self::Finished(CloneFinishedEvent {
                client_id: required_proto_string("client_id", event.client_id)?,
                url: required_proto_string("url", event.url)?,
                locator: locator_from_proto(event.locator)?,
                path: required_proto_path("path", event.path)?,
                success: event.success,
                scan_root: required_proto_path("scan_root", event.scan_root)?,
            })),
            Event::Cancelled(event) => Ok(Self::Cancelled(CloneCancelledEvent {
                client_id: required_proto_string("client_id", event.client_id)?,
                url: required_proto_string("url", event.url)?,
                locator: locator_from_proto(event.locator)?,
                path: required_proto_path("path", event.path)?,
                reason: required_proto_string("reason", event.reason)?,
                scan_root: required_proto_path("scan_root", event.scan_root)?,
            })),
            Event::ManageRequested(event) => Ok(Self::ManageRequested(ManageRequestedEvent {
                client_id: required_proto_string("client_id", event.client_id)?,
                url: required_proto_string("url", event.url)?,
                locator: locator_from_proto(event.locator)?,
                path: required_proto_path("path", event.path)?,
                scan_root: required_proto_path("scan_root", event.scan_root)?,
            })),
        }
    }

    fn client_id(&self) -> &str {
        match self {
            Self::Started(event) => &event.client_id,
            Self::Finished(event) => &event.client_id,
            Self::Cancelled(event) => &event.client_id,
            Self::ManageRequested(event) => &event.client_id,
        }
    }

    fn event_name(&self) -> &'static str {
        match self {
            Self::Started(_) => "clone_started",
            Self::Finished(_) => "clone_finished",
            Self::Cancelled(_) => "clone_cancelled",
            Self::ManageRequested(_) => "manage_requested",
        }
    }
}

fn locator_to_proto(locator: &Locator) -> api::Locator {
    api::Locator {
        authority: locator.authority.clone(),
        remote_path: locator.remote_path.clone(),
    }
}

fn locator_from_proto(locator: Option<api::Locator>) -> Result<Locator> {
    let locator = locator.context("RPC clone event is missing locator")?;
    Locator::new(locator.authority, locator.remote_path)
}

fn validate_rpc_protocol_version(client_version: u32) -> Result<()> {
    if client_version != RPC_PROTOCOL_VERSION {
        bail!(
            "RPC protocol version mismatch: daemon supports v{}, client sent v{}",
            RPC_PROTOCOL_VERSION,
            client_version
        );
    }
    Ok(())
}

fn required_proto_path(field: &str, value: String) -> Result<PathBuf> {
    Ok(PathBuf::from(required_proto_string(field, value)?))
}

fn required_proto_string(field: &str, value: String) -> Result<String> {
    if value.is_empty() {
        bail!("RPC clone event is missing required field `{field}`");
    }
    Ok(value)
}

#[derive(Debug, Clone, Serialize)]
struct CloneResult {
    action: &'static str,
    locator: Locator,
    path: PathBuf,
    worktree_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct CreateResult {
    action: &'static str,
    locator: Locator,
    path: PathBuf,
    remote_created: bool,
    backend: Option<ForgeBackend>,
    visibility: Option<RepoVisibility>,
    clone: CloneResult,
}

#[derive(Debug, Clone, Serialize)]
struct ManageResult {
    action: &'static str,
    locator: Locator,
    canonical_url: String,
    relationship: &'static str,
    path: PathBuf,
    moved_from: Option<PathBuf>,
    worktree_path: Option<PathBuf>,
    history_review_requested: bool,
}

#[derive(Debug, Clone, Serialize)]
struct ForkResult {
    action: &'static str,
    fork_locator: Locator,
    parent_locator: Locator,
    parent_path: PathBuf,
    canonical_locator: Locator,
    fork_path: PathBuf,
    canonical_path: PathBuf,
    refs_prefix: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct RepoViewMetadata {
    version: u32,
    relationship: String,
    locator: Locator,
    path: PathBuf,
    canonical_locator: Locator,
    canonical_path: PathBuf,
    refs_prefix: String,
    origin_url: String,
    default_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keep_default_branch_updated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keep_default_branches_aligned: Option<bool>,
}

#[derive(Debug, Clone)]
enum RepoContext {
    Managed(ManagedRepoRecord),
    View(RepoViewMetadata),
}

#[derive(Debug, Clone, Serialize)]
struct FetchResult {
    action: &'static str,
    locator: Locator,
    path: PathBuf,
    remote: String,
    refs_prefix: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RefGcRetained {
    name: String,
    reason: String,
}

#[derive(Debug, Clone, Serialize)]
struct RefGcResult {
    action: &'static str,
    path: PathBuf,
    grace_period_seconds: u64,
    dry_run: bool,
    prune_unreachable: bool,
    deleted: Vec<String>,
    retained: Vec<RefGcRetained>,
}

#[derive(Debug, Clone, Serialize)]
struct BranchResult {
    action: &'static str,
    locator: Locator,
    path: PathBuf,
    refs_prefix: Option<String>,
    branches: Vec<String>,
    created: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SetupResult {
    action: &'static str,
    config_path: PathBuf,
    config: FileConfig,
    note: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct DaemonPingResult {
    action: &'static str,
    rpc_url: String,
    reachable: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SuccessorResult {
    action: &'static str,
    old_ref: String,
    new_locator: Locator,
    new_path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedSuggestion {
    id: i64,
    repo_id: i64,
    repo_locator: Locator,
    repo_path: PathBuf,
    related_repo_id: i64,
    related_locator: Locator,
    related_path: PathBuf,
    shared_refs: Vec<String>,
    resolution: Option<String>,
}

#[derive(Debug, Clone)]
struct SharedGitDirRelationship {
    relationship: String,
    dependent_repo_id: i64,
    dependent_locator: Locator,
    dependent_path: PathBuf,
    controlling_repo_id: i64,
    controlling_locator: Locator,
    controlling_path: PathBuf,
}

#[derive(Debug, Clone)]
struct RepositoryRelationshipSummary {
    relationship: String,
    parent_locator: Locator,
    parent_path: PathBuf,
    canonical_repo_id: i64,
    canonical_locator: Locator,
    canonical_path: PathBuf,
    depth: usize,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedListReport {
    action: &'static str,
    unresolved_count: usize,
    suggestions: Vec<RelatedSuggestionReport>,
    kinds: Vec<RelatedKindReport>,
    /// Resolved suggestions, listed with `--all`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resolved: Vec<RelatedResolvedReport>,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedResolvedReport {
    id: i64,
    resolution: String,
    statement: String,
    unresolve_command: String,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedKindReport {
    kind: &'static str,
    directional: bool,
    description: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedSuggestionReport {
    id: i64,
    repositories: [RelatedRepositoryReport; 2],
    evidence: RelatedEvidenceReport,
    resolution: Option<String>,
    resolve_command: String,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedRepositoryReport {
    /// "A" for the first repository of a suggestion, "B" for the second.
    label: &'static str,
    repo_id: i64,
    locator: Locator,
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedEvidenceReport {
    summary: String,
    details: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedResolution {
    action: &'static str,
    id: i64,
    resolution: String,
    /// Whether `--reverse` swapped A and B, making B the subject.
    reversed: bool,
    /// The recorded relationship as a sentence, subject first.
    statement: String,
    repositories: [RelatedRepositoryReport; 2],
    /// How the checkouts were restructured; absent for `unrelated`.
    #[serde(skip_serializing_if = "Option::is_none")]
    restructure: Option<RelatedRestructure>,
}

#[derive(Debug, Clone, Serialize)]
struct SharedGitDirResolution {
    #[serde(rename = "checkout_locator")]
    dependent_locator: Locator,
    #[serde(rename = "canonical_locator")]
    controlling_locator: Locator,
    #[serde(rename = "checkout_path")]
    dependent_path: PathBuf,
    #[serde(rename = "canonical_path")]
    controlling_path: PathBuf,
    #[serde(rename = "relationship_remote")]
    dependent_remote: String,
    #[serde(rename = "relationship_url")]
    dependent_url: String,
    local_branch: String,
    remote_branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Locator {
    pub authority: String,
    pub remote_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangeFlags {
    pub authority_changed: bool,
    pub remote_path_changed: bool,
    pub path_prefix_changed: bool,
    pub leaf_name_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MovePlan {
    pub old_locator: Locator,
    pub new_locator: Locator,
    pub old_path: PathBuf,
    pub new_path: PathBuf,
    pub flags: ChangeFlags,
    pub aliases: Vec<AliasPlan>,
    /// Where this repository's development worktrees live, when the move relocates
    /// them. `None` when the locator maps to the same worktree directory.
    pub worktrees: Option<WorktreeMovePlan>,
}

/// The development-worktree directory a move relocates alongside the clone.
///
/// Worktrees are keyed by the same locator as the clone but live under a different
/// root, so a locator change moves two directories, not one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreeMovePlan {
    pub old_path: PathBuf,
    pub new_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AliasPlan {
    pub alias_path: PathBuf,
    pub target_path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
struct WorktreeCleanReport {
    action: &'static str,
    root: PathBuf,
    removed: Vec<PathBuf>,
    blocked: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreeCleanState {
    Empty,
    Protected,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreePlan {
    pub canonical_locator: Locator,
    pub canonical_path: PathBuf,
    pub worktree_path: PathBuf,
    pub git_args: Vec<String>,
}

/// How the branch checked out in a new canonical worktree relates to origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorktreeUpstream {
    /// `origin/<branch>` exists and the local branch now tracks it.
    Tracking { branch: String, upstream: String },
    /// Origin has no such branch; no upstream was configured, so nothing
    /// is published until the user pushes explicitly.
    LocalOnly { branch: String },
    /// No branch is checked out.
    Detached,
}

#[derive(Debug, Serialize)]
struct WorktreeAddResult<'a> {
    #[serde(flatten)]
    plan: &'a WorktreePlan,
    #[serde(skip_serializing_if = "Option::is_none")]
    upstream: Option<&'a WorktreeUpstream>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WorktreeAddOptions<'a> {
    pub start_point: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub detach: bool,
    pub force: bool,
    pub relative_paths: bool,
}

pub struct HelpCommand {
    pub name: &'static str,
    pub about: &'static str,
}

pub struct HelpCommandGroup {
    pub heading: &'static str,
    pub commands: Vec<HelpCommand>,
}

pub trait HelpGroup {
    fn help_group() -> HelpCommandGroup;
}

pub trait HelpTemplate {
    fn help_template() -> String;
}

pub fn render_help_template(groups: Vec<HelpCommandGroup>) -> String {
    let mut template = "{about-with-newline}\n{usage-heading} {usage}\n\n".to_string();
    template.push_str(&styled_heading("Command groups:"));
    template.push('\n');

    for group in groups {
        let command_name_width = group
            .commands
            .iter()
            .map(|command| command.name.len())
            .max()
            .unwrap_or(0);
        template.push_str("  ");
        template.push_str(&styled_heading(&format!("{}:", group.heading)));
        template.push('\n');
        for command in group.commands {
            let padded_name = format!("{:<width$}", command.name, width = command_name_width);
            template.push_str("    ");
            template.push_str(&styled_command(&padded_name));
            template.push_str("  ");
            template.push_str(command.about);
            template.push('\n');
        }
        template.push('\n');
    }

    template.push_str(&styled_heading("Options:"));
    template.push('\n');
    template.push_str("{options}");
    template
}

fn styled_heading(text: &str) -> String {
    styled(anstyle::Style::new().bold().underline(), text)
}

fn styled_command(text: &str) -> String {
    styled(anstyle::Style::new().bold(), text)
}

fn styled(style: anstyle::Style, text: &str) -> String {
    format!("{style}{text}{}", style.render_reset())
}

pub fn run() -> Result<()> {
    let _ = env_logger::try_init();
    let cli = parse_cli();
    let config = Config::from_cli(&cli)?;
    let output = Output { json: cli.json };

    match cli.command {
        Commands::Setup(command) => match command {
            SetupCommands::Setup(args) => setup_config(&config, &output, args),
        },
        Commands::RepositoryOperations(command) => match command {
            RepositoryOperationCommands::Clone(args) => {
                let db = Store::open(&config.state)?;
                clone_repo(&config, &db, &output, &args.url)
            }
            RepositoryOperationCommands::Create(args) => {
                let db = Store::open(&config.state)?;
                create_repo(&config, &db, &output, args)
            }
            RepositoryOperationCommands::Fetch(args) => {
                let db = Store::open(&config.state)?;
                fetch_repo(&config, &db, &output, cli.dir.as_deref(), args)
            }
            RepositoryOperationCommands::Branch(args) => {
                let db = Store::open(&config.state)?;
                branch_repo(&config, &db, &output, cli.dir.as_deref(), args)
            }
            RepositoryOperationCommands::Manage(args) => {
                let db = Store::open(&config.state)?;
                manage_repo(&config, &db, &output, args)
            }
            RepositoryOperationCommands::Fork(args) => {
                let db = Store::open(&config.state)?;
                fork_repo_with_policy(
                    &config,
                    &db,
                    &output,
                    &args.fork_url,
                    &args.canonical,
                    args.keep_default_branch_updated,
                    args.keep_default_branches_aligned,
                )
            }
            RepositoryOperationCommands::Check(args) => {
                let db = Store::open(&config.state)?;
                if args.dump {
                    if args.repair {
                        bail!(
                            "repo check --dump is read-only and cannot be combined with --repair"
                        );
                    }
                    dump_check(&config, &db)
                } else if args.repair && !output.json {
                    repair_repos_interactive(&config, &db, &output)
                } else {
                    repair_repos(&config, &db, &output, !args.repair)
                }
            }
            RepositoryOperationCommands::Repair(args) => {
                let db = Store::open(&config.state)?;
                repair_repos(&config, &db, &output, args.check)
            }
            RepositoryOperationCommands::Worktree(command) => match command.command {
                WorktreeSubcommand::Add(args) => {
                    let db = Store::open(&config.state)?;
                    add_worktree(&config, &db, &output, cli.dir.as_deref(), args)
                }
                WorktreeSubcommand::Clean => {
                    let db = Store::open(&config.state)?;
                    clean_worktree_directories(&config, &db, &output)
                }
            },
            RepositoryOperationCommands::Refs(command) => {
                let db = Store::open(&config.state)?;
                match command.command {
                    RefsSubcommand::Gc(args) => {
                        refs_gc(&config, &db, &output, cli.dir.as_deref(), args)
                    }
                }
            }
            RepositoryOperationCommands::Repos(command) => {
                let db = Store::open(&config.state)?;
                match command.command {
                    ReposSubcommand::SetType(args) => repos_set_type(&config, &db, &output, args),
                    ReposSubcommand::SetForkPolicy(args) => {
                        repos_set_fork_policy(&config, &db, &output, args)
                    }
                }
            }
        },
        Commands::OrganizationalChanges(command) => match command {
            OrganizationalChangeCommands::Move(args) => {
                let db = Store::open(&config.state)?;
                move_repo(&config, &db, &output, &args.repo_ref, &args.new_url)
            }
            OrganizationalChangeCommands::Reconcile => {
                let db = Store::open(&config.state)?;
                reconcile(&config, &db, &output)
            }
            OrganizationalChangeCommands::Successor(command) => match command.command {
                SuccessorSubcommand::Set(args) => {
                    let db = Store::open(&config.state)?;
                    successor_set(&config, &db, &output, &args.old_ref, &args.new_url)
                }
            },
        },
        Commands::OrganizationalAnalysis(command) => match command {
            OrganizationalAnalysisCommands::Aliases(command) => match command.command {
                AliasesSubcommand::List(args) => {
                    let db = Store::open(&config.state)?;
                    warn_pending_related(&db)?;
                    aliases_list(&db, &output, &args.repo_ref)
                }
            },
            OrganizationalAnalysisCommands::Related(command) => {
                let db = Store::open(&config.state)?;
                match command.command {
                    RelatedSubcommand::List(args) => related_list(&db, &output, args.all),
                    RelatedSubcommand::Resolve(args) => related_resolve(
                        &config,
                        &db,
                        &output,
                        args.id,
                        args.kind,
                        args.reverse,
                        args.replace,
                    ),
                    RelatedSubcommand::Unresolve(args) => {
                        related_unresolve(&config, &db, &output, args.id)
                    }
                    RelatedSubcommand::Set(args) => related_set(
                        &config,
                        &db,
                        &output,
                        &args.subject,
                        args.kind,
                        &args.object,
                        args.replace,
                    ),
                }
            }
        },
        Commands::Daemon(command) => match command {
            DaemonCommands::Daemon(command) => match command.command {
                DaemonSubcommand::Ping => daemon_ping(&config, &output),
            },
        },
    }
}

pub fn run_repod() -> Result<()> {
    let _ = env_logger::try_init();
    reject_sudo_repod()?;
    let cli = RepodCli::parse();
    let (config, rpc_url) = DaemonConfig::from_args(&cli.config)?;
    run_daemon(&config, &rpc_url, cli.daemon)
}

fn reject_sudo_repod() -> Result<()> {
    if env::var_os("SUDO_USER").is_some() {
        bail!(
            "repod is a user daemon; run it without sudo so it uses the same config, state DB, and notification bus as repo"
        );
    }
    Ok(())
}

fn parse_cli() -> Cli {
    let matches = Cli::command()
        .help_template(<Commands as HelpTemplate>::help_template())
        .get_matches();
    Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
}

impl Config {
    fn from_cli(cli: &Cli) -> Result<Self> {
        Self::from_args(&cli.config)
    }

    fn from_args(args: &ConfigArgs) -> Result<Self> {
        let (config_path, file_config) = match &args.config {
            Some(config_path) => (config_path.clone(), FileConfig::load(config_path)?),
            None => {
                let config_path = default_config_path()?;
                let file_config = FileConfig::load_xdg_layered(&config_path)?;
                (config_path, file_config)
            }
        };
        let state = args
            .state
            .clone()
            .or(file_config.state)
            .unwrap_or(default_state_path()?);
        let cache_root = args
            .cache_root
            .clone()
            .or(file_config.cache_root)
            .unwrap_or(default_cache_root()?);
        let root = args
            .root
            .clone()
            .or(file_config.root)
            .unwrap_or(default_root()?);
        let clone_root = clone_root_for(&root);
        let dev_worktree_root = dev_worktree_root_for(&root);
        let rpc_url = args
            .rpc_url
            .clone()
            .or(file_config.rpc_url)
            .unwrap_or_else(default_rpc_url);
        let client_id = args
            .client_id
            .clone()
            .or(file_config.client_id)
            .map_or_else(generate_client_id, validate_client_id)?;
        let assume_origin_as_canonical = args
            .assume_origin_as_canonical
            .or(file_config.assume_origin_as_canonical)
            .unwrap_or(false);
        let auto_create_remote = args
            .auto_create_remote
            .or(file_config.auto_create_remote)
            .unwrap_or(true);
        // Relative links are the default because the managed tree is not
        // guaranteed a single absolute path: the same root exported from a
        // host into a guest sits under different prefixes on each side, and an
        // absolute link written on one is dead on the other. Older Git ignores
        // the setting rather than failing, so opting out is only needed where
        // repositories must stay readable by Git older than 2.48, which rejects
        // the extensions.relativeWorktrees marker newer Git writes.
        let worktree_use_relative_paths = args
            .worktree_use_relative_paths
            .or(file_config.worktree_use_relative_paths)
            .unwrap_or(true);
        let create_default_visibility = file_config.create_default_visibility.unwrap_or_default();
        let forges = file_config.forges.unwrap_or_default();
        let identities = normalize_identities(file_config.identities.unwrap_or_default())?;
        let background_fetch_minimum_interval_seconds =
            file_config.background_fetch_minimum_interval_seconds;
        let keep_default_branch_updated = file_config
            .keep_default_branch_updated
            .unwrap_or(DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED);
        let keep_default_branches_aligned = file_config
            .keep_default_branches_aligned
            .unwrap_or(DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED);
        Ok(Self {
            config_path,
            state,
            cache_root,
            root,
            clone_root,
            dev_worktree_root,
            rpc_url,
            client_id,
            assume_origin_as_canonical,
            auto_create_remote,
            worktree_use_relative_paths,
            create_default_visibility,
            forges,
            identities,
            background_fetch_minimum_interval_seconds,
            keep_default_branch_updated,
            keep_default_branches_aligned,
        })
    }
}

impl FileConfig {
    fn load_xdg_layered(user_config_path: &Path) -> Result<Self> {
        let mut config = Self::default();
        for path in xdg_config_dir_paths() {
            config.merge(Self::load(&path)?);
        }
        config.merge(Self::load(user_config_path)?);
        Ok(config)
    }

    fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let json: serde_json::Value = serde_json::from_str(&content)
            .with_context(|| format!("parsing {}", path.display()))?;
        validate_config_json(&json)
            .map_err(|error| anyhow!("validating {}: {error}", path.display()))?;
        // Clone-root repositories are always bare. The key stays valid in the
        // v1 schema so configs written before the cutover keep loading; only an
        // explicit opt-out is refused, since it can no longer be honored.
        if json
            .get("clone_as_bare")
            .or_else(|| json.get("clone-as-bare"))
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        {
            bail!(
                "{}: clone_as_bare=false is not supported; clone-root repositories are always bare",
                path.display()
            );
        }
        serde_json::from_value(json).with_context(|| format!("parsing {}", path.display()))
    }

    fn merge(&mut self, other: Self) {
        self.config_version = other.config_version.or(self.config_version);
        self.state = other.state.or_else(|| self.state.take());
        self.cache_root = other.cache_root.or_else(|| self.cache_root.take());
        self.root = other.root.or_else(|| self.root.take());
        self.rpc_url = other.rpc_url.or_else(|| self.rpc_url.take());
        self.client_id = other.client_id.or_else(|| self.client_id.take());
        self.assume_origin_as_canonical = other
            .assume_origin_as_canonical
            .or(self.assume_origin_as_canonical);
        self.auto_create_remote = other.auto_create_remote.or(self.auto_create_remote);
        self.worktree_use_relative_paths = other
            .worktree_use_relative_paths
            .or(self.worktree_use_relative_paths);
        self.detect_related = other.detect_related.or(self.detect_related);
        self.clone_start_ttl_minutes = other
            .clone_start_ttl_minutes
            .or(self.clone_start_ttl_minutes);
        self.rpc_rate_limit_per_second = other
            .rpc_rate_limit_per_second
            .or(self.rpc_rate_limit_per_second);
        self.background_fetch_minimum_interval_seconds = other
            .background_fetch_minimum_interval_seconds
            .or(self.background_fetch_minimum_interval_seconds);
        self.keep_default_branch_updated = other
            .keep_default_branch_updated
            .or(self.keep_default_branch_updated);
        self.keep_default_branches_aligned = other
            .keep_default_branches_aligned
            .or(self.keep_default_branches_aligned);
        self.create_default_visibility = other
            .create_default_visibility
            .or(self.create_default_visibility);
        if let Some(other_forges) = other.forges {
            let forges = self.forges.get_or_insert_with(HashMap::new);
            forges.extend(other_forges);
        }
        if let Some(other_identities) = other.identities {
            let identities = self.identities.get_or_insert_with(BTreeMap::new);
            identities.extend(other_identities);
        }
    }

    fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating config directory {}", parent.display()))?;
        }
        let content = serde_json::to_string_pretty(self)?;
        fs::write(path, format!("{content}\n"))
            .with_context(|| format!("writing {}", path.display()))
    }
}

fn validate_config_json(config: &serde_json::Value) -> Result<()> {
    let version = config
        .get("config_version")
        .or_else(|| config.get("config-version"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::from(CURRENT_CONFIG_VERSION));
    let schema = match version {
        1 => CONFIG_SCHEMA_V1,
        unsupported => {
            bail!("unsupported repo-manager config version {unsupported}; supported versions: 1")
        }
    };
    let schema: serde_json::Value =
        serde_json::from_str(schema).context("parsing repo-manager config JSON Schema")?;
    let validator =
        jsonschema::validator_for(&schema).context("compiling repo-manager config JSON Schema")?;
    let errors = validator
        .iter_errors(config)
        .map(|error| error.to_string())
        .collect::<Vec<_>>();
    if errors.is_empty() {
        Ok(())
    } else {
        bail!(
            "repo-manager config does not match schema v{version}: {}",
            errors.join("; ")
        )
    }
}

impl DaemonConfig {
    fn from_args(args: &DaemonConfigArgs) -> Result<(Self, String)> {
        let (_config_path, file_config) = match &args.config {
            Some(config_path) => (config_path.clone(), FileConfig::load(config_path)?),
            None => {
                let config_path = default_config_path()?;
                let file_config = FileConfig::load_xdg_layered(&config_path)?;
                (config_path, file_config)
            }
        };
        let state = args
            .state
            .clone()
            .or(file_config.state)
            .unwrap_or(default_state_path()?);
        let rpc_url = args
            .rpc_url
            .clone()
            .or(file_config.rpc_url)
            .unwrap_or_else(default_rpc_url);
        let detect_related = args
            .detect_related
            .or(file_config.detect_related)
            .unwrap_or(DEFAULT_DETECT_RELATED);
        let clone_start_ttl_minutes = args
            .clone_start_ttl_minutes
            .or(file_config.clone_start_ttl_minutes)
            .unwrap_or(60);
        let rpc_rate_limit_per_second = args
            .rpc_rate_limit_per_second
            .or(file_config.rpc_rate_limit_per_second)
            .unwrap_or(1);
        let background_fetch_minimum_interval_seconds = args
            .background_fetch_minimum_interval_seconds
            .or(file_config.background_fetch_minimum_interval_seconds);
        let keep_default_branch_updated = args
            .keep_default_branch_updated
            .or(file_config.keep_default_branch_updated)
            .unwrap_or(DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED);
        let keep_default_branches_aligned = args
            .keep_default_branches_aligned
            .or(file_config.keep_default_branches_aligned)
            .unwrap_or(DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED);
        let identities = normalize_identities(file_config.identities.unwrap_or_default())?;

        Ok((
            Self {
                state,
                detect_related,
                clone_start_ttl_minutes,
                rpc_rate_limit_per_second,
                background_fetch_minimum_interval_seconds,
                keep_default_branch_updated,
                keep_default_branches_aligned,
                identities,
            },
            rpc_url,
        ))
    }
}

fn setup_config(config: &Config, output: &Output, args: SetupArgs) -> Result<()> {
    let config_path = args.file.unwrap_or_else(|| config.config_path.clone());
    let file_config = FileConfig {
        config_version: Some(CURRENT_CONFIG_VERSION),
        state: Some(args.state.unwrap_or_else(|| config.state.clone())),
        cache_root: Some(args.cache_root.unwrap_or_else(|| config.cache_root.clone())),
        root: Some(args.root.unwrap_or_else(|| config.root.clone())),
        rpc_url: Some(args.rpc_url.unwrap_or_else(|| config.rpc_url.clone())),
        client_id: Some(args.client_id.unwrap_or_else(|| config.client_id.clone())),
        assume_origin_as_canonical: args
            .assume_origin_as_canonical
            .or(Some(config.assume_origin_as_canonical)),
        auto_create_remote: args.auto_create_remote.or(Some(config.auto_create_remote)),
        worktree_use_relative_paths: args
            .worktree_use_relative_paths
            .or(Some(config.worktree_use_relative_paths)),
        detect_related: None,
        clone_start_ttl_minutes: None,
        rpc_rate_limit_per_second: None,
        background_fetch_minimum_interval_seconds: None,
        keep_default_branch_updated: Some(config.keep_default_branch_updated),
        keep_default_branches_aligned: Some(config.keep_default_branches_aligned),
        create_default_visibility: Some(config.create_default_visibility),
        forges: (!config.forges.is_empty()).then(|| config.forges.clone()),
        identities: (!config.identities.is_empty()).then(|| config.identities.clone()),
    };
    file_config.save(&config_path)?;
    let result = SetupResult {
        action: "setup",
        config_path,
        config: file_config,
        note: "Environment variables and top-level CLI options override these persisted values at runtime.",
    };
    output_setup(output, &result)
}

fn home_dir() -> Result<PathBuf> {
    Ok(base_dirs()?.home_dir().to_path_buf())
}

fn base_dirs() -> Result<BaseDirs> {
    BaseDirs::new().ok_or_else(|| anyhow!("could not determine XDG base directories"))
}

fn default_config_path() -> Result<PathBuf> {
    Ok(base_dirs()?.config_dir().join("repo-manager/config.json"))
}

fn xdg_config_dir_paths() -> Vec<PathBuf> {
    let dirs = env::var_os("XDG_CONFIG_DIRS")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    env::split_paths(&dirs)
        .map(|path| path.join("repo-manager/config.json"))
        .collect()
}

fn default_state_path() -> Result<PathBuf> {
    let base_dirs = base_dirs()?;
    let state_dir = base_dirs
        .state_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| base_dirs.home_dir().join(".local/state"));
    Ok(state_dir.join("repo-manager/repos.sqlite"))
}

fn default_cache_root() -> Result<PathBuf> {
    Ok(base_dirs()?.cache_dir().join("repo-manager"))
}

fn default_root() -> Result<PathBuf> {
    Ok(home_dir()?.join("code"))
}

fn clone_root_for(root: &Path) -> PathBuf {
    root.join("clones")
}

fn dev_worktree_root_for(root: &Path) -> PathBuf {
    root.join("dev-worktrees")
}

fn default_rpc_url() -> String {
    let socket_path = env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let user = env::var("USER").unwrap_or_else(|_| "unknown".to_string());
            env::temp_dir().join(format!("repo-manager-{user}"))
        })
        .join("repo-manager/socket");
    format!("unix://{}", socket_path.display())
}

fn generate_client_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).context("generating client UUID")?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format_uuid(bytes))
}

fn validate_client_id(value: String) -> Result<String> {
    if is_uuid_like(&value) {
        Ok(value)
    } else {
        bail!("client ID must be a UUID: {value}")
    }
}

fn is_uuid_like(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, byte) in bytes.iter().enumerate() {
        match idx {
            8 | 13 | 18 | 23 => {
                if *byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn format_uuid(bytes: [u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

impl Locator {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            bail!("repository locator is empty");
        }

        if input.contains("://") {
            return Self::parse_url(input);
        }

        if let Some((authority, remote_path)) = parse_scp_like(input) {
            return Self::new(authority, remote_path);
        }

        let (authority, remote_path) = input
            .split_once('/')
            .ok_or_else(|| anyhow!("expected URL, scp-style URL, or <authority>/<remote-path>"))?;
        Self::new(authority, remote_path)
    }

    fn parse_url(input: &str) -> Result<Self> {
        let url = Url::parse(input).with_context(|| format!("invalid Git URL: {input}"))?;
        let host = url
            .host_str()
            .or_else(|| (url.scheme() == "file").then_some("localhost"))
            .ok_or_else(|| anyhow!("URL does not include an authority: {input}"))?;
        let authority = match url.port() {
            Some(port) => format!("{}:{port}", host.to_ascii_lowercase()),
            None => host.to_ascii_lowercase(),
        };
        Self::new(authority, url.path())
    }

    fn new(authority: impl Into<String>, remote_path: impl AsRef<str>) -> Result<Self> {
        let authority = authority
            .into()
            .trim()
            .trim_end_matches('/')
            .to_ascii_lowercase();
        if authority.is_empty() || authority.contains('/') {
            bail!("invalid authority: {authority:?}");
        }

        let mut remote_path = remote_path.as_ref().trim().trim_matches('/').to_string();
        while remote_path.ends_with('/') {
            remote_path.pop();
        }
        if let Some(stripped) = remote_path.strip_suffix(".git") {
            remote_path = stripped.to_string();
        }
        validate_remote_path(&remote_path)?;

        Ok(Self {
            authority,
            remote_path,
        })
    }

    pub fn key(&self) -> String {
        format!("{}/{}", self.authority, self.remote_path)
    }
}

/// Whether `input` is a full Git URL, with a scheme or in scp style, rather
/// than a bare `<authority>/<remote-path>` locator.
fn is_explicit_git_url(input: &str) -> bool {
    let input = input.trim();
    input.contains("://") || parse_scp_like(input).is_some()
}

/// Resolve a repository reference the way Git does. Anything Git treats as a
/// remote URL, including `url.<base>.insteadOf` aliases, goes to Git exactly as
/// given; its locator comes from the URL Git expands it to. Only a bare
/// `<authority>/<remote-path>` locator gets repo-manager's default remote URL.
fn resolve_remote_reference(input: &str) -> Result<(Locator, String)> {
    let input = input.trim();
    let expanded = git_expanded_url(Path::new("/"), input)?;
    if expanded != input || is_explicit_git_url(input) {
        return Ok((Locator::parse(&expanded)?, input.to_string()));
    }
    let locator = Locator::parse(input)?;
    let url = remote_url_for_locator(None, &locator);
    Ok((locator, url))
}

/// The URL Git uses for `url` from `cwd`, after its `insteadOf` rewrites.
/// Git prints it without contacting the remote.
fn git_expanded_url(cwd: &Path, url: &str) -> Result<String> {
    let output = git_command(cwd)
        .args(["ls-remote", "--get-url", url])
        .output()
        .with_context(|| format!("asking Git for the URL of {url}"))?;
    if !output.status.success() {
        bail!(
            "git ls-remote --get-url {url} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let expanded = String::from_utf8(output.stdout).context("Git URL is not UTF-8")?;
    Ok(expanded.trim().to_string())
}

fn parse_scp_like(input: &str) -> Option<(&str, &str)> {
    if input.contains("://") {
        return None;
    }
    let (left, right) = input.split_once(':')?;
    if left.is_empty() || right.is_empty() || left.contains('/') {
        return None;
    }
    let authority = left.rsplit_once('@').map_or(left, |(_, host)| host);
    Some((authority, right))
}

fn validate_remote_path(remote_path: &str) -> Result<()> {
    if remote_path.is_empty() {
        bail!("remote path is empty");
    }
    for component in remote_path.split('/') {
        match component {
            "" | "." | ".." => bail!("remote path contains unsafe component: {remote_path}"),
            _ => {}
        }
    }
    Ok(())
}

pub fn locator_path(root: &Path, locator: &Locator) -> PathBuf {
    locator
        .remote_path
        .split('/')
        .fold(root.join(&locator.authority), |path, part| path.join(part))
}

/// Lowercase the authority segment of every identity prefix so keys compare
/// equal to `Locator::key()`, which always lowercases the authority.
fn normalize_identities(identities: IdentityMap) -> Result<IdentityMap> {
    let mut normalized = BTreeMap::new();
    for (key, identity) in identities {
        let normalized_key = match key.split_once('/') {
            Some((authority, remote_path)) => {
                format!("{}/{remote_path}", authority.to_ascii_lowercase())
            }
            None => key.to_ascii_lowercase(),
        };
        if normalized
            .insert(normalized_key.clone(), identity)
            .is_some()
        {
            bail!("identity prefix {normalized_key:?} is configured more than once");
        }
    }
    Ok(normalized)
}

/// Layer every identity prefix that matches `locator`, least specific first.
fn resolve_identity(identities: &IdentityMap, locator: &Locator) -> RepoIdentity {
    let mut identity = RepoIdentity::default();
    if identities.is_empty() {
        return identity;
    }
    let key = locator.key();
    let boundaries = key
        .match_indices('/')
        .map(|(index, _)| index)
        .chain(std::iter::once(key.len()));
    for end in boundaries {
        let Some(layer) = identities.get(&key[..end]) else {
            continue;
        };
        if layer.ssh_identity_file.is_some() {
            identity.ssh_identity_file = layer.ssh_identity_file.clone();
        }
        if layer.signing_key.is_some() {
            identity.signing_key = layer.signing_key.clone();
        }
        if layer.signing_format.is_some() {
            identity.signing_format = layer.signing_format;
        }
    }
    identity
}

const IDENTITY_SIGNING_GIT_KEYS: [&str; 4] = [
    "user.signingKey",
    "gpg.format",
    "commit.gpgsign",
    "tag.gpgsign",
];

/// Repository Git configuration a locator's identity requires.
///
/// Returns `(key, value)` pairs; `None` means the key must be absent at this
/// scope so Git falls back to the next one. A key group is only owned, and so
/// only ever written or removed, when at least one identity entry configures
/// it: users who only configure SSH identities keep their signing setup, and
/// an empty `identities` map never touches repositories at all.
fn identity_git_settings(
    identities: &IdentityMap,
    locator: &Locator,
) -> Result<Vec<(&'static str, Option<String>)>> {
    let owns_ssh = identities
        .values()
        .any(|identity| identity.ssh_identity_file.is_some());
    let owns_signing = identities
        .values()
        .any(|identity| identity.signing_key.is_some());
    let identity = resolve_identity(identities, locator);
    let mut settings = Vec::new();
    if owns_ssh {
        let command = identity
            .ssh_identity_file
            .as_deref()
            .map(ssh_command_for_identity_file)
            .transpose()?;
        settings.push(("core.sshCommand", command));
    }
    if owns_signing {
        match identity.signing_key.as_deref() {
            Some(key) => {
                let format = identity
                    .signing_format
                    .or_else(|| infer_signing_format(key));
                settings.push(("user.signingKey", Some(key.to_string())));
                settings.push((
                    "gpg.format",
                    format.map(|format| format.git_value().to_string()),
                ));
                settings.push(("commit.gpgsign", Some("true".to_string())));
                settings.push(("tag.gpgsign", Some("true".to_string())));
            }
            None => settings.extend(IDENTITY_SIGNING_GIT_KEYS.into_iter().map(|key| (key, None))),
        }
    }
    Ok(settings)
}

/// SSH command Git should use for network operations against `locator`
/// before a repository exists locally (`GIT_SSH_COMMAND`).
fn identity_ssh_command(identities: &IdentityMap, locator: &Locator) -> Result<Option<String>> {
    resolve_identity(identities, locator)
        .ssh_identity_file
        .as_deref()
        .map(ssh_command_for_identity_file)
        .transpose()
}

/// Paths are written as configured, `~` included: the managed tree can be
/// shared between hosts whose home directories differ, and both ssh (`-i`)
/// and Git (`user.signingKey`) expand `~` themselves.
fn ssh_command_for_identity_file(identity_file: &Path) -> Result<String> {
    let path = identity_file.to_str().ok_or_else(|| {
        anyhow!(
            "SSH identity file path is not valid UTF-8: {}",
            identity_file.display()
        )
    })?;
    // IdentitiesOnly stops the agent from offering other keys first, which
    // otherwise authenticates as whichever account owns the agent's first key.
    Ok(format!(
        "ssh -o IdentitiesOnly=yes -i {}",
        shell_quote_path(path)
    ))
}

/// Quote only when the shell would otherwise split or interpret the path;
/// quoting a `~` path would stop ssh from expanding it.
fn shell_quote_path(path: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "~/._-+@%:,".contains(c);
    if !path.is_empty() && path.chars().all(safe) {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// SSH signing keys are file paths or literal `key::ssh-… AAAA…` values;
/// OpenPGP key ids and X.509 identities look like neither.
fn infer_signing_format(signing_key: &str) -> Option<SigningFormat> {
    let ssh_like = signing_key.starts_with("key::")
        || signing_key.starts_with("ssh-")
        || signing_key.starts_with("sk-ssh-")
        || signing_key.starts_with("sk-ecdsa-")
        || signing_key.starts_with("ecdsa-sha2-")
        || signing_key.ends_with(".pub")
        || signing_key.starts_with("~/")
        || signing_key.starts_with('/')
        || signing_key.starts_with("./");
    ssh_like.then_some(SigningFormat::Ssh)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum IdentityScope {
    /// The repository's own config, shared by every worktree of its Git dir.
    Repository,
    /// `config.worktree` of one linked worktree, for dependents such as
    /// forks that share a canonical Git dir but push somewhere else.
    Worktree,
}

impl IdentityScope {
    /// Scope selector for both reads and writes. Reads must be scoped too:
    /// an unscoped `git config --get` also sees global includes, which would
    /// report identity config Git already resolves the same way as drift.
    fn git_args(self) -> &'static [&'static str] {
        match self {
            Self::Repository => &["--local"],
            Self::Worktree => &["--worktree"],
        }
    }
}

/// Pick the scope identity config belongs in for a managed path, or `None`
/// for namespace views, which are not Git directories (their worktrees get
/// worktree-scoped config when created).
fn identity_scope_for_path(path: &Path) -> Result<Option<IdentityScope>> {
    if read_repo_view_metadata(path)?.is_some() {
        return Ok(None);
    }
    let git_dir = comparable_path(&git_dir(path)?);
    let common_dir = comparable_path(&git_common_dir(path)?);
    Ok(Some(if git_dir == common_dir {
        IdentityScope::Repository
    } else {
        IdentityScope::Worktree
    }))
}

fn apply_repo_identity(
    identities: &IdentityMap,
    locator: &Locator,
    repo_path: &Path,
) -> Result<()> {
    apply_identity(identities, locator, repo_path, IdentityScope::Repository)
}

fn apply_worktree_identity(
    identities: &IdentityMap,
    locator: &Locator,
    worktree_path: &Path,
) -> Result<()> {
    apply_identity(identities, locator, worktree_path, IdentityScope::Worktree)
}

/// Apply identity config to a managed path whose layout is only known at
/// runtime: a standalone repository, a linked worktree, or a view. Paths that
/// do not exist yet (deferred canonical repositories) have nothing to hold it.
fn apply_identity_for_layout(
    identities: &IdentityMap,
    locator: &Locator,
    path: &Path,
) -> Result<()> {
    if identities.is_empty() || !path.exists() {
        return Ok(());
    }
    match identity_scope_for_path(path)? {
        Some(scope) => apply_identity(identities, locator, path, scope),
        None => Ok(()),
    }
}

fn apply_identity(
    identities: &IdentityMap,
    locator: &Locator,
    path: &Path,
    scope: IdentityScope,
) -> Result<()> {
    let settings = identity_git_settings(identities, locator)?;
    if settings.is_empty() {
        return Ok(());
    }
    if scope == IdentityScope::Worktree {
        ensure_worktree_config_extension(path)?;
    }
    for (key, value) in settings {
        set_or_unset_git_config(path, scope, key, value.as_deref())?;
    }
    Ok(())
}

/// Reasons a managed path's Git config differs from its identity.
fn identity_drift(
    identities: &IdentityMap,
    locator: &Locator,
    path: &Path,
    scope: IdentityScope,
) -> Result<Vec<String>> {
    let mut reasons = Vec::new();
    for (key, expected) in identity_git_settings(identities, locator)? {
        let actual = read_git_config(path, scope, key)?;
        if actual == expected {
            continue;
        }
        reasons.push(match (actual, expected) {
            (None, Some(expected)) => format!("{key} is unset; identity config sets `{expected}`"),
            (Some(actual), None) => format!("{key} is `{actual}`; identity config leaves it unset"),
            (Some(actual), Some(expected)) => {
                format!("{key} is `{actual}`; identity config sets `{expected}`")
            }
            (None, None) => unreachable!("equal values were skipped"),
        });
    }
    Ok(reasons)
}

fn read_git_config(cwd: &Path, scope: IdentityScope, key: &str) -> Result<Option<String>> {
    let output = git_command(cwd)
        .arg("config")
        .args(scope.git_args())
        .args(["--get", key])
        .output()
        .with_context(|| format!("reading {key} in {}", cwd.display()))?;
    if !output.status.success() {
        return Ok(None);
    }
    let value = String::from_utf8(output.stdout)
        .with_context(|| format!("{key} in {} is not valid UTF-8", cwd.display()))?;
    Ok(Some(value.trim_end_matches('\n').to_string()))
}

fn set_or_unset_git_config(
    cwd: &Path,
    scope: IdentityScope,
    key: &str,
    value: Option<&str>,
) -> Result<()> {
    let mut command = git_command(cwd);
    command.arg("config").args(scope.git_args());
    match value {
        Some(value) => command.arg(key).arg(value),
        None => command.args(["--unset", key]),
    };
    let status = command
        .status()
        .with_context(|| format!("configuring {key} in {}", cwd.display()))?;
    // `git config --unset` exits 5 when the key is already absent.
    if status.success() || (value.is_none() && status.code() == Some(5)) {
        return Ok(());
    }
    bail!("git config {key} failed with status {status}")
}

/// Enable `extensions.worktreeConfig` for the repository owning a linked
/// worktree so `git config --worktree` has somewhere to write. Bare
/// repositories must carry `core.bare` in the main worktree config once the
/// extension is on, otherwise every linked worktree reads as bare.
fn ensure_worktree_config_extension(worktree_path: &Path) -> Result<()> {
    if read_git_config(
        worktree_path,
        IdentityScope::Repository,
        "extensions.worktreeConfig",
    )?
    .is_some_and(|value| value == "true")
    {
        return Ok(());
    }
    let common_dir = git_common_dir(worktree_path)?;
    let common_config = common_dir.join("config");
    let bare = Command::new("git")
        .args(["config", "--file"])
        .arg(&common_config)
        .args(["--bool", "--get", "core.bare"])
        .output()
        .with_context(|| format!("reading core.bare in {}", common_config.display()))?;
    let bare = bare.status.success() && String::from_utf8_lossy(&bare.stdout).trim() == "true";
    if bare {
        let main_worktree_config = common_dir.join("config.worktree");
        set_git_config_value(&main_worktree_config, "core.bare", "true")?;
        unset_git_config_value(&main_worktree_config, "core.worktree")?;
    }
    set_git_config_value(&common_config, "extensions.worktreeConfig", "true")?;
    if bare {
        unset_git_config_value(&common_config, "core.bare")?;
        unset_git_config_value(&common_config, "core.worktree")?;
    }
    Ok(())
}

pub fn plan_move(
    clone_root: &Path,
    dev_worktree_root: &Path,
    old_locator: Locator,
    new_locator: Locator,
    historical_locators: &[Locator],
) -> MovePlan {
    let old_path = locator_path(clone_root, &old_locator);
    let new_path = locator_path(clone_root, &new_locator);
    let old_worktree_path = locator_path(dev_worktree_root, &old_locator);
    let new_worktree_path = locator_path(dev_worktree_root, &new_locator);
    let flags = ChangeFlags {
        authority_changed: old_locator.authority != new_locator.authority,
        remote_path_changed: old_locator.remote_path != new_locator.remote_path,
        path_prefix_changed: path_prefix(&old_locator.remote_path)
            != path_prefix(&new_locator.remote_path),
        leaf_name_changed: path_leaf(&old_locator.remote_path)
            != path_leaf(&new_locator.remote_path),
    };

    let mut seen = BTreeSet::new();
    let aliases = historical_locators
        .iter()
        .chain(std::iter::once(&old_locator))
        .map(|locator| locator_path(clone_root, locator))
        .filter(|path| path != &new_path)
        .filter(|path| seen.insert(path.clone()))
        .map(|alias_path| AliasPlan {
            alias_path,
            target_path: new_path.clone(),
        })
        .collect();

    let worktrees = (old_worktree_path != new_worktree_path).then_some(WorktreeMovePlan {
        old_path: old_worktree_path,
        new_path: new_worktree_path,
    });

    MovePlan {
        old_locator,
        new_locator,
        old_path,
        new_path,
        flags,
        aliases,
        worktrees,
    }
}

fn path_prefix(remote_path: &str) -> String {
    remote_path
        .rsplit_once('/')
        .map_or(String::new(), |(prefix, _)| prefix.to_string())
}

fn path_leaf(remote_path: &str) -> String {
    remote_path
        .rsplit_once('/')
        .map_or(remote_path.to_string(), |(_, leaf)| leaf.to_string())
}

fn git_worktree_add_args(relative_paths: bool) -> Vec<String> {
    let relative_paths_value = if relative_paths { "true" } else { "false" };
    let mut args = vec![
        "-c".to_string(),
        format!("worktree.useRelativePaths={relative_paths_value}"),
        "worktree".to_string(),
        "add".to_string(),
    ];
    if relative_paths {
        args.push("--relative-paths".to_string());
    }
    args
}

pub fn plan_worktree_add(
    clone_root: &Path,
    worktree_root: &Path,
    canonical_locator: Locator,
    name: &str,
    options: WorktreeAddOptions<'_>,
) -> Result<WorktreePlan> {
    validate_worktree_name(name)?;
    let canonical_path = locator_path(clone_root, &canonical_locator);
    let worktree_path = locator_path(worktree_root, &canonical_locator).join(name);
    let mut git_args = git_worktree_add_args(options.relative_paths);
    if options.force {
        git_args.push("--force".to_string());
    }
    if let Some(branch) = options.branch {
        git_args.push("-b".to_string());
        git_args.push(branch.to_string());
    }
    if options.detach {
        git_args.push("--detach".to_string());
    }
    git_args.push(worktree_path.display().to_string());
    if let Some(start_point) = options.start_point {
        git_args.push(start_point.to_string());
    }
    Ok(WorktreePlan {
        canonical_locator,
        canonical_path,
        worktree_path,
        git_args,
    })
}

fn validate_worktree_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        bail!("invalid worktree name: {name:?}");
    }
    Ok(())
}

struct Store {
    conn: Connection,
}

#[derive(Debug, Clone)]
struct RepoRecord {
    id: i64,
    current: Locator,
}

#[derive(Debug, Clone)]
struct ManagedRepoRecord {
    id: i64,
    current: Locator,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct RelationshipParent {
    parent: ManagedRepoRecord,
    storage: ManagedRepoRecord,
}

#[derive(Debug, Clone)]
struct BackgroundFetchCandidate {
    repo_id: i64,
    locator: Locator,
    path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitRemote {
    name: String,
    url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManageRelationship {
    Canonical,
    Fork,
    Mirror,
}

impl ManageRelationship {
    fn as_str(self) -> &'static str {
        match self {
            ManageRelationship::Canonical => "canonical",
            ManageRelationship::Fork => "fork",
            ManageRelationship::Mirror => "mirror",
        }
    }
}

#[derive(Debug)]
struct ManageChoice {
    checkout_url: String,
    canonical_url: String,
    relationship: ManageRelationship,
}

fn ensure_empty_legacy_repo(
    tx: &rusqlite::Transaction<'_>,
    id: i64,
    allowed_fork_parent: Option<i64>,
) -> Result<()> {
    let referenced: i64 = tx.query_row(
        "SELECT
           (SELECT COUNT(*) FROM aliases WHERE repo_id = ?1)
         + (SELECT COUNT(*) FROM events WHERE repo_id = ?1)
         + (SELECT COUNT(*) FROM background_fetch WHERE repo_id = ?1)
         + (SELECT COUNT(*) FROM forks WHERE canonical_repo_id = ?1)
         + (SELECT COUNT(*) FROM forks
            WHERE fork_repo_id = ?1 AND (?2 IS NULL OR canonical_repo_id != ?2))
         + (SELECT COUNT(*) FROM related_history WHERE repo_id = ?1 OR related_repo_id = ?1)
         + (SELECT COUNT(*) FROM locators
            JOIN repos ON repos.id = locators.repo_id
            WHERE locators.repo_id = ?1
              AND (locators.authority != repos.current_authority
                   OR locators.remote_path != repos.current_remote_path))",
        params![id, allowed_fork_parent],
        |row| row.get(0),
    )?;
    if referenced != 0 {
        bail!("repository {id} has independent metadata; refusing shared-path migration");
    }
    Ok(())
}

impl Store {
    fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating state directory {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        self.conn.execute_batch(
            "
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS repos (
              id INTEGER PRIMARY KEY,
              identity TEXT NOT NULL UNIQUE,
              current_authority TEXT NOT NULL,
              current_remote_path TEXT NOT NULL,
              current_path TEXT NOT NULL,
              path_key TEXT NOT NULL DEFAULT '',
              canonical_identity TEXT,
              created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
              updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS locators (
              id INTEGER PRIMARY KEY,
              repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
              authority TEXT NOT NULL,
              remote_path TEXT NOT NULL,
              path TEXT NOT NULL,
              is_current INTEGER NOT NULL DEFAULT 0,
              first_seen_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
              last_seen_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
              UNIQUE(repo_id, authority, remote_path)
            );

            CREATE TABLE IF NOT EXISTS aliases (
              id INTEGER PRIMARY KEY,
              repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
              alias_path TEXT NOT NULL UNIQUE,
              target_path TEXT NOT NULL,
              created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS forks (
              fork_repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
              canonical_repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
              created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
              PRIMARY KEY(fork_repo_id, canonical_repo_id)
            );

            CREATE TABLE IF NOT EXISTS successors (
              old_ref TEXT PRIMARY KEY,
              new_authority TEXT NOT NULL,
              new_remote_path TEXT NOT NULL,
              created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS events (
              id INTEGER PRIMARY KEY,
              repo_id INTEGER REFERENCES repos(id) ON DELETE SET NULL,
              kind TEXT NOT NULL,
              payload_json TEXT NOT NULL,
              created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS related_history (
              id INTEGER PRIMARY KEY,
              repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
              related_repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
              shared_refs_json TEXT NOT NULL,
              resolution TEXT,
              created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
              resolved_at TEXT,
              UNIQUE(repo_id, related_repo_id)
            );

            CREATE TABLE IF NOT EXISTS canonical_repos (
              repo_id INTEGER PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
              marked_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS related_moves (
              id INTEGER PRIMARY KEY,
              into_repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
              from_authority TEXT NOT NULL,
              from_remote_path TEXT NOT NULL,
              from_path TEXT NOT NULL,
              details_json TEXT NOT NULL,
              created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS background_fetch (
              repo_id INTEGER PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
              last_fetch_at INTEGER,
              last_changed_at INTEGER,
              learned_interval_seconds INTEGER NOT NULL,
              last_status TEXT,
              last_error TEXT
            );

            DROP TABLE IF EXISTS worktrees;
            ",
        )?;
        self.migrate_repository_paths()?;
        self.backfill_related_moves()
    }

    /// Give every repository a comparable path key and make it unique. A
    /// managed filesystem path has exactly one repository identity. Older
    /// databases may hold a fork or a stale rename record at its canonical
    /// repository's path; remove such a record only when it carries no
    /// independent metadata, and refuse to open the store otherwise.
    fn migrate_repository_paths(&mut self) -> Result<()> {
        let has_path_key = {
            let mut columns = self.conn.prepare("PRAGMA table_info(repos)")?;
            columns
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .iter()
                .any(|column| column == "path_key")
        };
        if !has_path_key {
            self.conn
                .execute_batch("ALTER TABLE repos ADD COLUMN path_key TEXT NOT NULL DEFAULT ''")?;
        }

        let tx = self.conn.transaction()?;
        let unset = {
            let mut stmt = tx.prepare("SELECT id, current_path FROM repos WHERE path_key = ''")?;
            stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (id, path) in unset {
            tx.execute(
                "UPDATE repos SET path_key = ?2 WHERE id = ?1",
                params![id, comparable_path(Path::new(&path)).display().to_string()],
            )?;
        }

        let shared_paths = {
            let mut stmt =
                tx.prepare("SELECT path_key FROM repos GROUP BY path_key HAVING COUNT(*) > 1")?;
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for path_key in shared_paths {
            let rows = {
                let mut stmt = tx.prepare(
                    "SELECT id, identity, current_authority || '/' || current_remote_path, canonical_identity
                     FROM repos WHERE path_key = ?1 ORDER BY id",
                )?;
                stmt.query_map(params![path_key], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let canonical = rows
                .iter()
                .filter(|row| row.3.is_none())
                .collect::<Vec<_>>();
            if canonical.len() == 1 {
                // A fork recorded at its canonical repository's path.
                let owner = canonical[0];
                for dependent in rows.iter().filter(|row| row.0 != owner.0) {
                    let fork_count: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM forks WHERE fork_repo_id = ?1 AND canonical_repo_id = ?2",
                        params![dependent.0, owner.0],
                        |row| row.get(0),
                    )?;
                    if dependent.3.as_deref() != Some(owner.2.as_str()) || fork_count != 1 {
                        bail!("ambiguous repository identities at {path_key}; refusing migration");
                    }
                    ensure_empty_legacy_repo(&tx, dependent.0, Some(owner.0))?;
                    tx.execute("DELETE FROM repos WHERE id = ?1", params![dependent.0])?;
                }
            } else if canonical.len() == 2
                && rows.len() == 2
                && rows[0].2 == rows[1].2
                && rows.iter().any(|row| row.1 != row.2)
                && rows.iter().any(|row| row.1 == row.2)
            {
                // A renamed repository and a second record for its new name:
                // keep the original record under the new identity.
                let previous = rows.iter().find(|row| row.1 != row.2).unwrap();
                let redundant = rows.iter().find(|row| row.1 == row.2).unwrap();
                ensure_empty_legacy_repo(&tx, redundant.0, None)?;
                tx.execute("DELETE FROM repos WHERE id = ?1", params![redundant.0])?;
                tx.execute(
                    "UPDATE repos SET identity = ?2 WHERE id = ?1",
                    params![previous.0, previous.2],
                )?;
                tx.execute(
                    "UPDATE repos SET canonical_identity = ?2 WHERE canonical_identity = ?1",
                    params![previous.1, previous.2],
                )?;
            } else {
                bail!("ambiguous repository identities at {path_key}; refusing migration");
            }
        }
        tx.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS repos_path_key_unique ON repos(path_key)",
        )?;
        tx.commit()?;
        Ok(())
    }

    fn upsert_repo(
        &self,
        locator: &Locator,
        path: &Path,
        canonical_identity: Option<&str>,
    ) -> Result<i64> {
        let path_key = comparable_path(path).display().to_string();
        let owner: Option<String> = self
            .conn
            .query_row(
                "SELECT identity FROM repos WHERE path_key = ?1 AND identity != ?2",
                params![path_key, locator.key()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(owner) = owner {
            bail!(
                "repository path {} is already owned by {owner}",
                path.display()
            );
        }
        self.conn.execute(
            "
            INSERT INTO repos (identity, current_authority, current_remote_path, current_path, path_key, canonical_identity)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(identity) DO UPDATE SET
              current_authority = excluded.current_authority,
              current_remote_path = excluded.current_remote_path,
              current_path = excluded.current_path,
              path_key = excluded.path_key,
              canonical_identity = COALESCE(excluded.canonical_identity, repos.canonical_identity),
              updated_at = CURRENT_TIMESTAMP
            ",
            params![
                locator.key(),
                locator.authority,
                locator.remote_path,
                path.display().to_string(),
                path_key,
                canonical_identity
            ],
        )?;
        let repo_id: i64 = self.conn.query_row(
            "SELECT id FROM repos WHERE identity = ?1",
            params![locator.key()],
            |row| row.get(0),
        )?;
        self.record_locator(repo_id, locator, path, true)?;
        Ok(repo_id)
    }

    fn record_locator(
        &self,
        repo_id: i64,
        locator: &Locator,
        path: &Path,
        current: bool,
    ) -> Result<()> {
        if current {
            self.conn.execute(
                "UPDATE locators SET is_current = 0 WHERE repo_id = ?1",
                params![repo_id],
            )?;
        }
        self.conn.execute(
            "
            INSERT INTO locators (repo_id, authority, remote_path, path, is_current)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(repo_id, authority, remote_path) DO UPDATE SET
              path = excluded.path,
              is_current = excluded.is_current,
              last_seen_at = CURRENT_TIMESTAMP
            ",
            params![
                repo_id,
                locator.authority,
                locator.remote_path,
                path.display().to_string(),
                i64::from(current)
            ],
        )?;
        Ok(())
    }

    fn find_repo(&self, repo_ref: &str) -> Result<Option<RepoRecord>> {
        let locator = Locator::parse(repo_ref)?;
        self.conn
            .query_row(
                "
                SELECT repos.id, repos.current_authority, repos.current_remote_path
                FROM repos
                JOIN locators ON locators.repo_id = repos.id
                WHERE (locators.authority = ?1 AND locators.remote_path = ?2)
                   OR repos.identity = ?3
                LIMIT 1
                ",
                params![locator.authority, locator.remote_path, locator.key()],
                |row| {
                    Ok(RepoRecord {
                        id: row.get(0)?,
                        current: Locator {
                            authority: row.get(1)?,
                            remote_path: row.get(2)?,
                        },
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    fn current_repos(&self) -> Result<Vec<ManagedRepoRecord>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT id, current_authority, current_remote_path, current_path
            FROM repos
            ORDER BY current_authority, current_remote_path
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ManagedRepoRecord {
                id: row.get(0)?,
                current: Locator {
                    authority: row.get(1)?,
                    remote_path: row.get(2)?,
                },
                path: PathBuf::from(row.get::<_, String>(3)?),
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn repo_by_path(&self, path: &Path) -> Result<Option<ManagedRepoRecord>> {
        self.conn
            .query_row(
                "
                SELECT id, current_authority, current_remote_path, current_path
                FROM repos
                WHERE current_path = ?1
                LIMIT 1
                ",
                params![path.display().to_string()],
                |row| {
                    Ok(ManagedRepoRecord {
                        id: row.get(0)?,
                        current: Locator {
                            authority: row.get(1)?,
                            remote_path: row.get(2)?,
                        },
                        path: PathBuf::from(row.get::<_, String>(3)?),
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    fn repo_by_id(&self, repo_id: i64) -> Result<Option<ManagedRepoRecord>> {
        self.conn
            .query_row(
                "
                SELECT id, current_authority, current_remote_path, current_path
                FROM repos
                WHERE id = ?1
                LIMIT 1
                ",
                params![repo_id],
                |row| {
                    Ok(ManagedRepoRecord {
                        id: row.get(0)?,
                        current: Locator {
                            authority: row.get(1)?,
                            remote_path: row.get(2)?,
                        },
                        path: PathBuf::from(row.get::<_, String>(3)?),
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    fn background_fetch_candidates(
        &self,
        now_epoch_seconds: i64,
        minimum_interval_seconds: u64,
    ) -> Result<Vec<BackgroundFetchCandidate>> {
        let minimum_interval_seconds = minimum_interval_seconds.max(1) as i64;
        let mut stmt = self.conn.prepare(
            "
            SELECT
              repos.id,
              repos.current_authority,
              repos.current_remote_path,
              repos.current_path
            FROM repos
            LEFT JOIN background_fetch ON background_fetch.repo_id = repos.id
            WHERE background_fetch.last_fetch_at IS NULL
               OR ?1 - background_fetch.last_fetch_at >=
                  MAX(background_fetch.learned_interval_seconds, ?2)
            ORDER BY repos.current_authority, repos.current_remote_path
            ",
        )?;
        let rows = stmt.query_map(
            params![now_epoch_seconds, minimum_interval_seconds],
            |row| {
                Ok(BackgroundFetchCandidate {
                    repo_id: row.get(0)?,
                    locator: Locator {
                        authority: row.get(1)?,
                        remote_path: row.get(2)?,
                    },
                    path: PathBuf::from(row.get::<_, String>(3)?),
                })
            },
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn record_background_fetch(
        &self,
        repo_id: i64,
        now_epoch_seconds: i64,
        minimum_interval_seconds: u64,
        changed: bool,
        error: Option<&str>,
    ) -> Result<()> {
        let minimum_interval_seconds = minimum_interval_seconds.max(1) as i64;
        let existing: Option<(Option<i64>, i64)> = self
            .conn
            .query_row(
                "SELECT last_changed_at, learned_interval_seconds FROM background_fetch WHERE repo_id = ?1",
                params![repo_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let previous_interval = existing
            .as_ref()
            .map(|(_, interval)| (*interval).max(minimum_interval_seconds))
            .unwrap_or(minimum_interval_seconds);
        let learned_interval = if changed {
            minimum_interval_seconds
        } else {
            previous_interval
                .saturating_mul(2)
                .min(minimum_interval_seconds.saturating_mul(24))
                .max(minimum_interval_seconds)
        };
        let last_changed_at = if changed {
            Some(now_epoch_seconds)
        } else {
            existing.and_then(|(last_changed_at, _)| last_changed_at)
        };
        let status = if error.is_some() {
            "error"
        } else if changed {
            "changed"
        } else {
            "unchanged"
        };
        self.conn.execute(
            "
            INSERT INTO background_fetch (
              repo_id,
              last_fetch_at,
              last_changed_at,
              learned_interval_seconds,
              last_status,
              last_error
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(repo_id) DO UPDATE SET
              last_fetch_at = excluded.last_fetch_at,
              last_changed_at = COALESCE(excluded.last_changed_at, background_fetch.last_changed_at),
              learned_interval_seconds = excluded.learned_interval_seconds,
              last_status = excluded.last_status,
              last_error = excluded.last_error
            ",
            params![
                repo_id,
                now_epoch_seconds,
                last_changed_at,
                learned_interval,
                status,
                error,
            ],
        )?;
        Ok(())
    }

    fn background_fetch_state_by_repo_id(&self) -> Result<HashMap<i64, BackgroundFetchState>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT
              repo_id,
              last_fetch_at,
              last_changed_at,
              learned_interval_seconds,
              last_status,
              last_error
            FROM background_fetch
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                BackgroundFetchState {
                    last_fetch_at: row.get(1)?,
                    last_changed_at: row.get(2)?,
                    learned_interval_seconds: row.get(3)?,
                    last_status: row.get(4)?,
                    last_error: row.get(5)?,
                },
            ))
        })?;
        rows.collect::<std::result::Result<HashMap<_, _>, _>>()
            .map_err(Into::into)
    }

    fn delete_repo(&self, repo_id: i64) -> Result<()> {
        let changed = self
            .conn
            .execute("DELETE FROM repos WHERE id = ?1", params![repo_id])?;
        if changed == 0 {
            bail!("unknown repository id: {repo_id}");
        }
        Ok(())
    }

    fn historical_locators(&self, repo_id: i64) -> Result<Vec<Locator>> {
        let mut stmt = self.conn.prepare(
            "SELECT authority, remote_path FROM locators WHERE repo_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![repo_id], |row| {
            Ok(Locator {
                authority: row.get(0)?,
                remote_path: row.get(1)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn apply_move_metadata(&self, repo_id: i64, plan: &MovePlan) -> Result<()> {
        // The record takes the new identity; the old locator stays reachable
        // through the locators table. A second record for the new name would
        // claim the same path.
        self.conn.execute(
            "
            UPDATE repos SET
              identity = ?2,
              current_authority = ?3,
              current_remote_path = ?4,
              current_path = ?5,
              path_key = ?6,
              updated_at = CURRENT_TIMESTAMP
            WHERE id = ?1
            ",
            params![
                repo_id,
                plan.new_locator.key(),
                plan.new_locator.authority,
                plan.new_locator.remote_path,
                plan.new_path.display().to_string(),
                comparable_path(&plan.new_path).display().to_string(),
            ],
        )?;
        self.conn.execute(
            "UPDATE repos SET canonical_identity = ?2 WHERE canonical_identity = ?1",
            params![plan.old_locator.key(), plan.new_locator.key()],
        )?;
        self.record_locator(repo_id, &plan.old_locator, &plan.old_path, false)?;
        self.record_locator(repo_id, &plan.new_locator, &plan.new_path, true)?;
        for alias in &plan.aliases {
            self.conn.execute(
                "
                INSERT INTO aliases (repo_id, alias_path, target_path)
                VALUES (?1, ?2, ?3)
                ON CONFLICT(alias_path) DO UPDATE SET target_path = excluded.target_path
                ",
                params![
                    repo_id,
                    alias.alias_path.display().to_string(),
                    alias.target_path.display().to_string()
                ],
            )?;
        }
        self.conn.execute(
            "INSERT INTO events (repo_id, kind, payload_json) VALUES (?1, 'move', ?2)",
            params![repo_id, serde_json::to_string(plan)?],
        )?;
        Ok(())
    }

    fn record_fork(&self, fork_repo_id: i64, canonical_repo_id: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO forks (fork_repo_id, canonical_repo_id) VALUES (?1, ?2)",
            params![fork_repo_id, canonical_repo_id],
        )?;
        Ok(())
    }

    fn record_dependent_relationship(
        &self,
        dependent_repo_id: i64,
        parent_repo_id: i64,
        relationship: &str,
    ) -> Result<()> {
        match relationship {
            "fork" => self.record_fork(dependent_repo_id, parent_repo_id),
            "mirror" => self.record_resolved_related(dependent_repo_id, parent_repo_id, "mirror"),
            _ => bail!("invalid dependent relationship: {relationship}"),
        }
    }

    fn clear_dependent_relationships(&self, repo_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM forks WHERE fork_repo_id = ?1",
            params![repo_id],
        )?;
        self.conn.execute(
            "DELETE FROM related_history WHERE repo_id = ?1 AND resolution IN ('fork', 'mirror', 'successor')",
            params![repo_id],
        )?;
        self.conn.execute(
            "UPDATE repos SET canonical_identity = NULL, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            params![repo_id],
        )?;
        Ok(())
    }

    fn ensure_no_dependents(&self, repo_id: i64) -> Result<()> {
        let fork_dependents: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM forks WHERE canonical_repo_id = ?1",
            params![repo_id],
            |row| row.get(0),
        )?;
        let mirror_dependents: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM related_history WHERE related_repo_id = ?1 AND resolution IN ('fork', 'mirror', 'successor')",
            params![repo_id],
            |row| row.get(0),
        )?;
        if fork_dependents + mirror_dependents > 0 {
            bail!("repository is canonical for existing fork/mirror/predecessor checkout(s)");
        }
        Ok(())
    }

    fn record_successor(&self, old_ref: &str, new_locator: &Locator) -> Result<()> {
        self.conn.execute(
            "
            INSERT INTO successors (old_ref, new_authority, new_remote_path)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(old_ref) DO UPDATE SET
              new_authority = excluded.new_authority,
              new_remote_path = excluded.new_remote_path
            ",
            params![old_ref, new_locator.authority, new_locator.remote_path],
        )?;
        Ok(())
    }

    fn aliases(&self, repo_ref: &str) -> Result<Vec<AliasPlan>> {
        let Some(record) = self.find_repo(repo_ref)? else {
            bail!("unknown repository: {repo_ref}");
        };
        let mut stmt = self.conn.prepare(
            "SELECT alias_path, target_path FROM aliases WHERE repo_id = ?1 ORDER BY alias_path",
        )?;
        let rows = stmt.query_map(params![record.id], |row| {
            Ok(AliasPlan {
                alias_path: PathBuf::from(row.get::<_, String>(0)?),
                target_path: PathBuf::from(row.get::<_, String>(1)?),
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn record_related_history(
        &self,
        repo_id: i64,
        related_repo_id: i64,
        shared_refs: &[String],
    ) -> Result<()> {
        if repo_id == related_repo_id {
            return Ok(());
        }
        // A resolved row is stored with its subject first (see
        // `resolve_related`), so an existing pair may be in either order.
        let shared_refs_json = serde_json::to_string(shared_refs)?;
        let updated = self.conn.execute(
            "
            UPDATE related_history SET shared_refs_json = ?3
            WHERE (repo_id = ?1 AND related_repo_id = ?2)
               OR (repo_id = ?2 AND related_repo_id = ?1)
            ",
            params![repo_id, related_repo_id, shared_refs_json],
        )?;
        if updated > 0 {
            return Ok(());
        }
        let (repo_id, related_repo_id) = if repo_id < related_repo_id {
            (repo_id, related_repo_id)
        } else {
            (related_repo_id, repo_id)
        };
        self.conn.execute(
            "
            INSERT INTO related_history (id, repo_id, related_repo_id, shared_refs_json)
            VALUES (?1, ?2, ?3, ?4)
            ",
            params![
                self.next_related_id()?,
                repo_id,
                related_repo_id,
                shared_refs_json
            ],
        )?;
        Ok(())
    }

    fn record_resolved_related(
        &self,
        dependent_repo_id: i64,
        controlling_repo_id: i64,
        resolution: &str,
    ) -> Result<()> {
        // Reuse the pair's row in whichever order it was stored, re-oriented
        // so the dependent comes first.
        let updated = self.conn.execute(
            "
            UPDATE related_history
            SET repo_id = ?1, related_repo_id = ?2, resolution = ?3, resolved_at = CURRENT_TIMESTAMP
            WHERE (repo_id = ?1 AND related_repo_id = ?2)
               OR (repo_id = ?2 AND related_repo_id = ?1)
            ",
            params![dependent_repo_id, controlling_repo_id, resolution],
        )?;
        if updated == 0 {
            self.conn.execute(
                "
                INSERT INTO related_history (id, repo_id, related_repo_id, shared_refs_json, resolution, resolved_at)
                VALUES (?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP)
                ",
                params![
                    self.next_related_id()?,
                    dependent_repo_id,
                    controlling_repo_id,
                    "[]",
                    resolution
                ],
            )?;
        }
        Ok(())
    }

    /// The next id for a related-history row. Moves keep their suggestion's
    /// id after its row is gone, so ids are allocated above both tables and
    /// never reused.
    fn next_related_id(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "
            SELECT MAX(
              COALESCE((SELECT MAX(id) FROM related_history), 0),
              COALESCE((SELECT MAX(id) FROM related_moves), 0)
            ) + 1
            ",
            [],
            |row| row.get(0),
        )?)
    }

    /// Record moves resolved before related_moves existed, from the events
    /// they logged. Their original suggestion id is unknown, so each gets a
    /// fresh id.
    fn backfill_related_moves(&mut self) -> Result<()> {
        let events = {
            let mut stmt = self.conn.prepare(
                "SELECT repo_id, payload_json FROM events WHERE kind = 'related-moved' AND repo_id IS NOT NULL ORDER BY id",
            )?;
            stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (into_repo_id, payload) in events {
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&payload) else {
                continue;
            };
            let (Some(from), Some(from_path)) = (
                payload.get("from").and_then(|value| value.as_str()),
                payload.get("from_path").and_then(|value| value.as_str()),
            ) else {
                continue;
            };
            let Ok(from) = Locator::parse(from) else {
                continue;
            };
            let known: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM related_moves WHERE from_authority = ?1 AND from_remote_path = ?2)",
                params![from.authority, from.remote_path],
                |row| row.get(0),
            )?;
            let into_exists: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM repos WHERE id = ?1)",
                params![into_repo_id],
                |row| row.get(0),
            )?;
            if known || !into_exists {
                continue;
            }
            let id = self.next_related_id()?;
            self.conn.execute(
                "
                INSERT INTO related_moves (id, into_repo_id, from_authority, from_remote_path, from_path, details_json)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ",
                params![
                    id,
                    into_repo_id,
                    from.authority,
                    from.remote_path,
                    from_path,
                    serde_json::to_string(&MovedDetails::default())?
                ],
            )?;
        }
        Ok(())
    }

    fn related_moves(&self) -> Result<Vec<RelatedMoveRecord>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT related_moves.id, related_moves.from_authority, related_moves.from_remote_path,
                   related_moves.from_path, related_moves.details_json,
                   repos.id, repos.current_authority, repos.current_remote_path, repos.current_path
            FROM related_moves JOIN repos ON repos.id = related_moves.into_repo_id
            ORDER BY related_moves.id
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                Locator {
                    authority: row.get(1)?,
                    remote_path: row.get(2)?,
                },
                PathBuf::from(row.get::<_, String>(3)?),
                row.get::<_, String>(4)?,
                ManagedRepoRecord {
                    id: row.get(5)?,
                    current: Locator {
                        authority: row.get(6)?,
                        remote_path: row.get(7)?,
                    },
                    path: PathBuf::from(row.get::<_, String>(8)?),
                },
            ))
        })?;
        rows.map(|row| {
            let (id, from, from_path, details, into) = row?;
            Ok(RelatedMoveRecord {
                id,
                from,
                from_path,
                details: serde_json::from_str(&details).unwrap_or_default(),
                into,
            })
        })
        .collect()
    }

    fn related_move(&self, id: i64) -> Result<Option<RelatedMoveRecord>> {
        Ok(self
            .related_moves()?
            .into_iter()
            .find(|record| record.id == id))
    }

    /// Clear the resolution of suggestion `id`, reopening it.
    fn unresolve_related(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE related_history SET resolution = NULL, resolved_at = NULL WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    fn delete_successor(&self, old_ref: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM successors WHERE old_ref = ?1",
            params![old_ref],
        )?;
        Ok(())
    }

    fn related_pair_id(&self, first: i64, second: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "
                SELECT id FROM related_history
                WHERE (repo_id = ?1 AND related_repo_id = ?2) OR (repo_id = ?2 AND related_repo_id = ?1)
                ",
                params![first, second],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn delete_forks_of(&self, fork_repo_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM forks WHERE fork_repo_id = ?1",
            params![fork_repo_id],
        )?;
        Ok(())
    }

    fn set_canonical_identity(&self, repo_id: i64, storage: Option<&Locator>) -> Result<()> {
        self.conn.execute(
            "UPDATE repos SET canonical_identity = ?2, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            params![repo_id, storage.map(Locator::key)],
        )?;
        Ok(())
    }

    /// Undo [`Store::merge_moved_repo`] for `record`: `from` becomes its own
    /// repository at `path` again, no longer a historical locator or alias of
    /// the repository it moved into, and the suggestion reopens under the
    /// move's id. Returns the new repository id.
    fn split_moved_repo(&self, record: &RelatedMoveRecord, path: &Path) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM locators WHERE repo_id = ?1 AND authority = ?2 AND remote_path = ?3",
            params![
                record.into.id,
                record.from.authority,
                record.from.remote_path
            ],
        )?;
        tx.execute(
            "DELETE FROM aliases WHERE repo_id = ?1 AND alias_path = ?2",
            params![record.into.id, record.from_path.display().to_string()],
        )?;
        tx.execute(
            "DELETE FROM related_moves WHERE id = ?1",
            params![record.id],
        )?;
        let repo_id = self.upsert_repo(&record.from, path, None)?;
        tx.execute(
            "
            INSERT INTO related_history (id, repo_id, related_repo_id, shared_refs_json)
            VALUES (?1, ?2, ?3, ?4)
            ",
            params![
                record.id,
                repo_id,
                record.into.id,
                serde_json::to_string(&record.details.shared_refs)?
            ],
        )?;
        tx.execute(
            "INSERT INTO events (repo_id, kind, payload_json) VALUES (?1, 'related-split', ?2)",
            params![
                repo_id,
                serde_json::json!({
                    "from": record.from.key(),
                    "into": record.into.current.key(),
                })
                .to_string()
            ],
        )?;
        tx.commit()?;
        Ok(repo_id)
    }

    fn pending_related_count(&self) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM related_history WHERE resolution IS NULL",
                [],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    fn related_suggestions(&self, unresolved_only: bool) -> Result<Vec<RelatedSuggestion>> {
        let filter = if unresolved_only {
            "WHERE related_history.resolution IS NULL"
        } else {
            ""
        };
        let mut stmt = self.conn.prepare(&format!(
            "
            SELECT
              related_history.id,
              repo.id,
              repo.current_authority,
              repo.current_remote_path,
              repo.current_path,
              related.id,
              related.current_authority,
              related.current_remote_path,
              related.current_path,
              related_history.shared_refs_json,
              related_history.resolution
            FROM related_history
            JOIN repos repo ON repo.id = related_history.repo_id
            JOIN repos related ON related.id = related_history.related_repo_id
            {filter}
            ORDER BY related_history.id
            "
        ))?;
        let rows = stmt.query_map([], |row| {
            let shared_refs_json: String = row.get(9)?;
            let shared_refs = serde_json::from_str(&shared_refs_json).unwrap_or_default();
            Ok(RelatedSuggestion {
                id: row.get(0)?,
                repo_id: row.get(1)?,
                repo_locator: Locator {
                    authority: row.get(2)?,
                    remote_path: row.get(3)?,
                },
                repo_path: PathBuf::from(row.get::<_, String>(4)?),
                related_repo_id: row.get(5)?,
                related_locator: Locator {
                    authority: row.get(6)?,
                    remote_path: row.get(7)?,
                },
                related_path: PathBuf::from(row.get::<_, String>(8)?),
                shared_refs,
                resolution: row.get(10)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn related_suggestion(&self, id: i64) -> Result<RelatedSuggestion> {
        self.related_suggestions(false)?
            .into_iter()
            .find(|suggestion| suggestion.id == id)
            .ok_or_else(|| anyhow!("unknown related-history suggestion: {id}"))
    }

    fn shared_git_dir_relationships(&self) -> Result<Vec<SharedGitDirRelationship>> {
        let mut relationships = Vec::new();
        let mut seen = HashSet::new();
        for suggestion in self.related_suggestions(false)? {
            let Some(resolution) = suggestion.resolution.as_deref() else {
                continue;
            };
            // A successor row reads "repo_id was succeeded by related_repo_id":
            // the old repository is stored as a predecessor view.
            let relationship = match resolution {
                "fork" | "mirror" => resolution,
                "successor" => "predecessor",
                _ => continue,
            };
            let key = (
                relationship.to_string(),
                suggestion.repo_id,
                suggestion.related_repo_id,
            );
            if seen.insert(key) {
                relationships.push(SharedGitDirRelationship {
                    relationship: relationship.to_string(),
                    dependent_repo_id: suggestion.repo_id,
                    dependent_locator: suggestion.repo_locator,
                    dependent_path: suggestion.repo_path,
                    controlling_repo_id: suggestion.related_repo_id,
                    controlling_locator: suggestion.related_locator,
                    controlling_path: suggestion.related_path,
                });
            }
        }

        let mut stmt = self.conn.prepare(
            "
            SELECT
              fork.id,
              fork.current_authority,
              fork.current_remote_path,
              fork.current_path,
              canonical.id,
              canonical.current_authority,
              canonical.current_remote_path,
              canonical.current_path
            FROM forks
            JOIN repos fork ON fork.id = forks.fork_repo_id
            JOIN repos canonical ON canonical.id = forks.canonical_repo_id
            ORDER BY fork.current_authority, fork.current_remote_path
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SharedGitDirRelationship {
                relationship: "fork".to_string(),
                dependent_repo_id: row.get(0)?,
                dependent_locator: Locator {
                    authority: row.get(1)?,
                    remote_path: row.get(2)?,
                },
                dependent_path: PathBuf::from(row.get::<_, String>(3)?),
                controlling_repo_id: row.get(4)?,
                controlling_locator: Locator {
                    authority: row.get(5)?,
                    remote_path: row.get(6)?,
                },
                controlling_path: PathBuf::from(row.get::<_, String>(7)?),
            })
        })?;
        for relationship in rows {
            let relationship = relationship?;
            let key = (
                relationship.relationship.clone(),
                relationship.dependent_repo_id,
                relationship.controlling_repo_id,
            );
            if seen.insert(key) {
                relationships.push(relationship);
            }
        }

        Ok(relationships)
    }

    /// Resolve suggestion `id` as "`subject_id` <resolution> `object_id`".
    /// The row is re-oriented so `repo_id` is the subject, which is how
    /// fork and mirror rows name their dependent.
    fn resolve_related(
        &self,
        id: i64,
        resolution: &str,
        subject_id: i64,
        object_id: i64,
    ) -> Result<()> {
        let changed = self
            .conn
            .execute(
                "
                UPDATE related_history
                SET resolution = ?2, resolved_at = CURRENT_TIMESTAMP,
                    repo_id = ?3, related_repo_id = ?4
                WHERE id = ?1
                  AND ((repo_id = ?3 AND related_repo_id = ?4)
                    OR (repo_id = ?4 AND related_repo_id = ?3))
                ",
                params![id, resolution, subject_id, object_id],
            )
            .with_context(|| format!("recording resolution of suggestion #{id}"))?;
        if changed == 0 {
            bail!(
                "unknown related-history suggestion #{id} for repositories {subject_id} and {object_id}"
            );
        }
        Ok(())
    }

    /// The related set containing `seeds`: repositories joined by shared
    /// history that was not dismissed as unrelated, or by a recorded fork.
    fn related_set(&self, seeds: &[i64]) -> Result<HashSet<i64>> {
        let mut edges = {
            let mut stmt = self.conn.prepare(
                "
                SELECT repo_id, related_repo_id FROM related_history
                WHERE resolution IS NULL OR resolution != 'unrelated'
                ",
            )?;
            stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut stmt = self
            .conn
            .prepare("SELECT fork_repo_id, canonical_repo_id FROM forks")?;
        edges.extend(
            stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );

        let mut members = seeds.iter().copied().collect::<HashSet<_>>();
        let mut grew = true;
        while grew {
            grew = false;
            for (left, right) in &edges {
                if members.contains(left) != members.contains(right) {
                    members.insert(*left);
                    members.insert(*right);
                    grew = true;
                }
            }
        }
        Ok(members)
    }

    /// Canonical repositories among `members`: those marked canonical, and
    /// those that store fork, mirror or predecessor views without being
    /// stored in another repository themselves.
    fn canonical_repos_in(&self, members: &HashSet<i64>) -> Result<BTreeSet<i64>> {
        let mut canonical = BTreeSet::new();
        let mut stmt = self.conn.prepare("SELECT repo_id FROM canonical_repos")?;
        for repo_id in stmt.query_map([], |row| row.get::<_, i64>(0))? {
            let repo_id = repo_id?;
            if members.contains(&repo_id) {
                canonical.insert(repo_id);
            }
        }
        let relationships = self.shared_git_dir_relationships()?;
        let dependents = relationships
            .iter()
            .map(|relationship| relationship.dependent_repo_id)
            .collect::<HashSet<_>>();
        for relationship in &relationships {
            let root = relationship.controlling_repo_id;
            if members.contains(&root) && !dependents.contains(&root) {
                canonical.insert(root);
            }
        }
        Ok(canonical)
    }

    fn mark_canonical(&self, repo_id: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO canonical_repos (repo_id) VALUES (?1)",
            params![repo_id],
        )?;
        Ok(())
    }

    fn unmark_canonical(&self, repo_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM canonical_repos WHERE repo_id = ?1",
            params![repo_id],
        )?;
        Ok(())
    }

    /// Point every storage reference to `old_storage` at `new_storage`, for
    /// repositories whose views now live in another bare repository.
    fn rename_canonical_identity(
        &self,
        old_storage: &Locator,
        new_storage: &Locator,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE repos SET canonical_identity = ?2, updated_at = CURRENT_TIMESTAMP WHERE canonical_identity = ?1",
            params![old_storage.key(), new_storage.key()],
        )?;
        Ok(())
    }

    /// Fold repository `from` into `into` after `from` moved to `into`'s
    /// locator: `from`'s locators become historical locators of `into`, its
    /// path an alias of `into`'s path, and its relationships `into`'s. Rows
    /// that would relate `into` to itself or duplicate one of its pairs are
    /// dropped with `from`.
    fn merge_moved_repo(
        &self,
        suggestion_id: i64,
        from: &ManagedRepoRecord,
        into: &ManagedRepoRecord,
        details: &MovedDetails,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        // The move stays listed (and undoable) under the suggestion's id.
        tx.execute(
            "
            INSERT INTO related_moves (id, into_repo_id, from_authority, from_remote_path, from_path, details_json)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ",
            params![
                suggestion_id,
                into.id,
                from.current.authority,
                from.current.remote_path,
                from.path.display().to_string(),
                serde_json::to_string(details)?
            ],
        )?;
        tx.execute(
            "UPDATE OR IGNORE locators SET repo_id = ?2, is_current = 0 WHERE repo_id = ?1",
            params![from.id, into.id],
        )?;
        tx.execute(
            "UPDATE aliases SET repo_id = ?2, target_path = ?3 WHERE repo_id = ?1",
            params![from.id, into.id, into.path.display().to_string()],
        )?;
        tx.execute(
            "
            INSERT INTO aliases (repo_id, alias_path, target_path) VALUES (?1, ?2, ?3)
            ON CONFLICT(alias_path) DO UPDATE SET
              repo_id = excluded.repo_id,
              target_path = excluded.target_path
            ",
            params![
                into.id,
                from.path.display().to_string(),
                into.path.display().to_string()
            ],
        )?;
        tx.execute(
            "UPDATE OR IGNORE forks SET canonical_repo_id = ?2 WHERE canonical_repo_id = ?1",
            params![from.id, into.id],
        )?;
        tx.execute(
            "UPDATE OR IGNORE forks SET fork_repo_id = ?2 WHERE fork_repo_id = ?1",
            params![from.id, into.id],
        )?;
        tx.execute(
            "DELETE FROM forks WHERE fork_repo_id = canonical_repo_id",
            [],
        )?;
        tx.execute(
            "
            DELETE FROM related_history
            WHERE (repo_id = ?1 AND related_repo_id = ?2) OR (repo_id = ?2 AND related_repo_id = ?1)
            ",
            params![from.id, into.id],
        )?;
        tx.execute(
            "
            UPDATE related_history SET repo_id = ?2
            WHERE repo_id = ?1 AND NOT EXISTS (
              SELECT 1 FROM related_history other
              WHERE (other.repo_id = ?2 AND other.related_repo_id = related_history.related_repo_id)
                 OR (other.repo_id = related_history.related_repo_id AND other.related_repo_id = ?2)
            )
            ",
            params![from.id, into.id],
        )?;
        tx.execute(
            "
            UPDATE related_history SET related_repo_id = ?2
            WHERE related_repo_id = ?1 AND NOT EXISTS (
              SELECT 1 FROM related_history other
              WHERE (other.repo_id = ?2 AND other.related_repo_id = related_history.repo_id)
                 OR (other.repo_id = related_history.repo_id AND other.related_repo_id = ?2)
            )
            ",
            params![from.id, into.id],
        )?;
        tx.execute(
            "UPDATE repos SET canonical_identity = ?2 WHERE canonical_identity = ?1",
            params![from.current.key(), into.current.key()],
        )?;
        tx.execute(
            "INSERT INTO events (repo_id, kind, payload_json) VALUES (?1, 'related-moved', ?2)",
            params![
                into.id,
                serde_json::json!({
                    "from": from.current.key(),
                    "from_path": from.path,
                    "into": into.current.key(),
                    "into_path": into.path,
                })
                .to_string()
            ],
        )?;
        tx.execute("DELETE FROM repos WHERE id = ?1", params![from.id])?;
        tx.commit()?;
        Ok(())
    }
}

fn clone_repo(config: &Config, db: &Store, output: &Output, url: &str) -> Result<()> {
    let result = clone_repo_inner(config, db, url)?;
    output_clone(output, &result)
}

fn clone_repo_inner(config: &Config, db: &Store, url: &str) -> Result<CloneResult> {
    warn_pending_related(db)?;
    let (locator, remote_url) = resolve_remote_reference(url)?;
    let url = remote_url.as_str();
    let path = locator_path(&config.clone_root, &locator);
    fs::create_dir_all(path.parent().context("clone path has no parent")?)?;
    send_rpc_event_best_effort(
        &config.rpc_url,
        &RpcEvent::Started(CloneStartedEvent {
            client_id: config.client_id.clone(),
            url: url.to_string(),
            locator: locator.clone(),
            path: path.clone(),
            scan_root: config.clone_root.clone(),
        }),
    );
    let lifecycle = CloneLifecycle {
        rpc_url: config.rpc_url.clone(),
        client_id: config.client_id.clone(),
        url: url.to_string(),
        locator: locator.clone(),
        path: path.clone(),
        scan_root: config.clone_root.clone(),
    };
    let ssh_command = identity_ssh_command(&config.identities, &locator)?;
    let ssh_command = ssh_command.as_deref();
    let clone_result = run_clone_command_with_cancellation(
        git_clone_command(url, &path, true, ssh_command),
        "git clone",
        &lifecycle,
    )
    .and_then(CloneCommandOutcome::into_result);
    if let Err(error) = clone_result {
        send_rpc_event_best_effort(
            &config.rpc_url,
            &RpcEvent::Finished(CloneFinishedEvent {
                client_id: config.client_id.clone(),
                url: url.to_string(),
                locator,
                path,
                success: false,
                scan_root: config.clone_root.clone(),
            }),
        );
        return Err(error);
    }
    ensure_remote(&path, "origin", url)?;
    keep_only_default_branch(&path)?;
    ensure_origin_tracking_refs(&path)?;
    apply_repo_identity(&config.identities, &locator, &path)?;
    let repo_id = db.upsert_repo(&locator, &path, None)?;
    // The clone is the repository's first fetch: record it so the repository
    // is fully managed now rather than after the daemon's next pass.
    if let Some(minimum_interval_seconds) = config.background_fetch_minimum_interval_seconds {
        db.record_background_fetch(
            repo_id,
            epoch_seconds()?,
            minimum_interval_seconds,
            true,
            None,
        )?;
    }
    let worktree_path = init_default_branch_worktree(config, &locator, &path, url)?;
    send_rpc_event_best_effort(
        &config.rpc_url,
        &RpcEvent::Finished(CloneFinishedEvent {
            client_id: config.client_id.clone(),
            url: url.to_string(),
            locator: locator.clone(),
            path: path.clone(),
            success: true,
            scan_root: config.clone_root.clone(),
        }),
    );
    Ok(CloneResult {
        action: "clone",
        locator,
        path,
        worktree_path,
    })
}

fn create_repo(config: &Config, db: &Store, output: &Output, args: CreateArgs) -> Result<()> {
    let (locator, remote_url) = resolve_remote_reference(&args.url)?;
    let path = locator_path(&config.clone_root, &locator);
    if path.exists() {
        bail!("target path already exists: {}", path.display());
    }
    let auto_create_remote = create_auto_remote(config, &args);
    let (backend, visibility, clone) = if auto_create_remote {
        let visibility = create_visibility(config, &args);
        let forge = resolve_create_forge(config, &locator)?;
        create_remote_repository(&forge, &locator, visibility)?;
        let clone = clone_repo_inner(config, db, &args.url)?;
        (Some(forge.backend), Some(visibility), clone)
    } else {
        let clone = create_local_repo_inner(config, db, &locator, &path, &remote_url)?;
        (None, None, clone)
    };
    output_create(
        output,
        &CreateResult {
            action: "create",
            locator,
            path,
            remote_created: auto_create_remote,
            backend,
            visibility,
            clone,
        },
    )
}

fn create_auto_remote(config: &Config, args: &CreateArgs) -> bool {
    if args.no_auto_create_remote {
        false
    } else {
        args.auto_create_remote.unwrap_or(config.auto_create_remote)
    }
}

fn create_local_repo_inner(
    config: &Config,
    db: &Store,
    locator: &Locator,
    path: &Path,
    url: &str,
) -> Result<CloneResult> {
    warn_pending_related(db)?;
    fs::create_dir_all(path.parent().context("create path has no parent")?)?;
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    run_git_in(path, ["init", "--bare"])?;
    let remote_url = url.to_string();
    run_git_in(path, ["remote", "add", "origin", remote_url.as_str()])?;
    let branch = git_output(
        path,
        ["symbolic-ref", "--short", "HEAD"],
        "reading initial branch",
    )?;
    configure_branch_upstream(path, branch.trim(), "origin")?;
    apply_repo_identity(&config.identities, locator, path)?;
    db.upsert_repo(locator, path, None)?;
    send_rpc_event_best_effort(
        &config.rpc_url,
        &RpcEvent::Finished(CloneFinishedEvent {
            client_id: config.client_id.clone(),
            url: remote_url,
            locator: locator.clone(),
            path: path.to_path_buf(),
            success: true,
            scan_root: config.clone_root.clone(),
        }),
    );
    Ok(CloneResult {
        action: "clone",
        locator: locator.clone(),
        path: path.to_path_buf(),
        // A freshly initialized repository has an unborn branch, so there is
        // nothing for a worktree to check out yet.
        worktree_path: None,
    })
}

fn create_visibility(config: &Config, args: &CreateArgs) -> RepoVisibility {
    if args.private {
        RepoVisibility::Private
    } else if args.public {
        RepoVisibility::Public
    } else {
        config.create_default_visibility
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CreateForge {
    backend: ForgeBackend,
    token_envs: Vec<String>,
    api_base_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteRepoParts {
    owner: String,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HttpRequestPlan {
    method: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    body: String,
}

fn resolve_create_forge(config: &Config, locator: &Locator) -> Result<CreateForge> {
    if let Some(forge) = config.forges.get(&locator.authority) {
        return Ok(CreateForge {
            backend: forge.backend,
            token_envs: vec![
                forge
                    .token_env
                    .clone()
                    .unwrap_or_else(|| default_token_env(forge.backend).to_string()),
            ],
            api_base_url: forge
                .api_base_url
                .clone()
                .unwrap_or_else(|| default_api_base_url(forge.backend, &locator.authority)),
        });
    }

    match locator.authority.as_str() {
        "github.com" => Ok(CreateForge {
            backend: ForgeBackend::Github,
            token_envs: vec!["GITHUB_TOKEN".to_string()],
            api_base_url: "https://api.github.com".to_string(),
        }),
        "git.sr.ht" => Ok(CreateForge {
            backend: ForgeBackend::Sourcehut,
            token_envs: vec!["SOURCEHUT_TOKEN".to_string(), "SRHT_TOKEN".to_string()],
            api_base_url: "https://git.sr.ht/query".to_string(),
        }),
        authority => bail!(
            "no forge backend configured for {}; add it under `forges` in repo-manager config",
            authority
        ),
    }
}

fn default_token_env(backend: ForgeBackend) -> &'static str {
    match backend {
        ForgeBackend::Github => "GITHUB_TOKEN",
        ForgeBackend::Sourcehut => "SOURCEHUT_TOKEN",
        ForgeBackend::Forgejo => "FORGEJO_TOKEN",
    }
}

fn default_api_base_url(backend: ForgeBackend, authority: &str) -> String {
    match backend {
        ForgeBackend::Github => "https://api.github.com".to_string(),
        ForgeBackend::Sourcehut => format!("https://{authority}/query"),
        ForgeBackend::Forgejo => format!("https://{authority}"),
    }
}

fn create_remote_repository(
    forge: &CreateForge,
    locator: &Locator,
    visibility: RepoVisibility,
) -> Result<()> {
    let token = read_forge_token(&forge.token_envs)?;
    match forge.backend {
        ForgeBackend::Github => create_rest_repository(forge, locator, visibility, &token, true),
        ForgeBackend::Forgejo => create_rest_repository(forge, locator, visibility, &token, false),
        ForgeBackend::Sourcehut => create_sourcehut_repository(forge, locator, visibility, &token),
    }
}

fn read_forge_token(token_envs: &[String]) -> Result<String> {
    for token_env in token_envs {
        if let Ok(token) = env::var(token_env)
            && !token.trim().is_empty()
        {
            return Ok(token);
        }
    }
    bail!("missing forge token; set one of: {}", token_envs.join(", "))
}

fn create_rest_repository(
    forge: &CreateForge,
    locator: &Locator,
    visibility: RepoVisibility,
    token: &str,
    github: bool,
) -> Result<()> {
    let parts = parse_owner_repo(locator)?;
    let user = rest_authenticated_user(forge, token, github)?;
    let exists_response =
        curl_http_json(&rest_repository_get_request(forge, &parts, token, github))?;
    match exists_response.status {
        200 => bail!("remote repository already exists: {}", locator.key()),
        404 => {}
        status => bail!(
            "checking remote repository existence failed with HTTP {status}: {}",
            trim_http_body(&exists_response.body)
        ),
    }
    let request = rest_repository_create_request(forge, &parts, visibility, token, &user, github);
    let response = curl_http_json(&request)?;
    if response.status != 201 {
        bail!(
            "creating remote repository failed with HTTP {}: {}",
            response.status,
            trim_http_body(&response.body)
        );
    }
    Ok(())
}

fn rest_authenticated_user(forge: &CreateForge, token: &str, github: bool) -> Result<String> {
    let response = curl_http_json(&rest_authenticated_user_request(forge, token, github))?;
    if response.status != 200 {
        bail!(
            "reading authenticated forge user failed with HTTP {}: {}",
            response.status,
            trim_http_body(&response.body)
        );
    }
    let json: serde_json::Value =
        serde_json::from_str(&response.body).context("parsing authenticated user response")?;
    json.get("login")
        .and_then(|value| value.as_str())
        .filter(|login| !login.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("authenticated user response did not include `login`"))
}

fn create_sourcehut_repository(
    forge: &CreateForge,
    locator: &Locator,
    visibility: RepoVisibility,
    token: &str,
) -> Result<()> {
    let parts = parse_sourcehut_repo(locator)?;
    let user_response = curl_http_json(&sourcehut_me_request(forge, token))?;
    ensure_sourcehut_success(&user_response, "reading authenticated SourceHut user")?;
    let user = sourcehut_username(&user_response.body)?;
    if user != parts.owner {
        bail!(
            "SourceHut can only create repositories for the authenticated user `{user}`, got `{}`",
            parts.owner
        );
    }

    let exists_response =
        curl_http_json(&sourcehut_repository_by_path_request(forge, token, locator))?;
    ensure_sourcehut_success(&exists_response, "checking remote repository existence")?;
    if sourcehut_repository_exists(&exists_response.body)? {
        bail!("remote repository already exists: {}", locator.key());
    }

    let create_response = curl_http_json(&sourcehut_create_request(
        forge,
        token,
        &parts.name,
        visibility,
    ))?;
    ensure_sourcehut_success(&create_response, "creating SourceHut repository")
}

fn parse_owner_repo(locator: &Locator) -> Result<RemoteRepoParts> {
    let mut parts = locator.remote_path.split('/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        bail!(
            "repository URL for {} must have exactly <owner>/<repo>",
            locator.authority
        );
    }
    Ok(RemoteRepoParts {
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

fn parse_sourcehut_repo(locator: &Locator) -> Result<RemoteRepoParts> {
    let parts = parse_owner_repo(locator)?;
    let owner = parts.owner.strip_prefix('~').ok_or_else(|| {
        anyhow!(
            "SourceHut repository path must be ~<user>/<repo>, got {}",
            locator.key()
        )
    })?;
    Ok(RemoteRepoParts {
        owner: owner.to_string(),
        name: parts.name,
    })
}

fn rest_authenticated_user_request(
    forge: &CreateForge,
    token: &str,
    github: bool,
) -> HttpRequestPlan {
    HttpRequestPlan {
        method: "GET",
        url: if github {
            format!("{}/user", forge.api_base_url.trim_end_matches('/'))
        } else {
            format!("{}/api/v1/user", forge.api_base_url.trim_end_matches('/'))
        },
        headers: rest_headers(token, github, false),
        body: None,
    }
}

fn rest_repository_get_request(
    forge: &CreateForge,
    parts: &RemoteRepoParts,
    token: &str,
    github: bool,
) -> HttpRequestPlan {
    HttpRequestPlan {
        method: "GET",
        url: if github {
            format!(
                "{}/repos/{}/{}",
                forge.api_base_url.trim_end_matches('/'),
                parts.owner,
                parts.name
            )
        } else {
            format!(
                "{}/api/v1/repos/{}/{}",
                forge.api_base_url.trim_end_matches('/'),
                parts.owner,
                parts.name
            )
        },
        headers: rest_headers(token, github, false),
        body: None,
    }
}

fn rest_repository_create_request(
    forge: &CreateForge,
    parts: &RemoteRepoParts,
    visibility: RepoVisibility,
    token: &str,
    authenticated_user: &str,
    github: bool,
) -> HttpRequestPlan {
    let user_repo = parts.owner.eq_ignore_ascii_case(authenticated_user);
    let url = if github {
        if user_repo {
            format!("{}/user/repos", forge.api_base_url.trim_end_matches('/'))
        } else {
            format!(
                "{}/orgs/{}/repos",
                forge.api_base_url.trim_end_matches('/'),
                parts.owner
            )
        }
    } else if user_repo {
        format!(
            "{}/api/v1/user/repos",
            forge.api_base_url.trim_end_matches('/')
        )
    } else {
        format!(
            "{}/api/v1/orgs/{}/repos",
            forge.api_base_url.trim_end_matches('/'),
            parts.owner
        )
    };
    HttpRequestPlan {
        method: "POST",
        url,
        headers: rest_headers(token, github, true),
        body: Some(
            serde_json::json!({
                "name": parts.name,
                "private": visibility.is_private()
            })
            .to_string(),
        ),
    }
}

fn rest_headers(token: &str, github: bool, json_body: bool) -> Vec<(String, String)> {
    let mut headers = if github {
        vec![
            (
                "Accept".to_string(),
                "application/vnd.github+json".to_string(),
            ),
            ("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string()),
            ("User-Agent".to_string(), "repo-manager".to_string()),
            ("Authorization".to_string(), format!("Bearer {token}")),
        ]
    } else {
        vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("Authorization".to_string(), format!("token {token}")),
        ]
    };
    if json_body {
        headers.push(("Content-Type".to_string(), "application/json".to_string()));
    }
    headers
}

fn sourcehut_me_request(forge: &CreateForge, token: &str) -> HttpRequestPlan {
    sourcehut_graphql_request(
        forge,
        token,
        "query me { me { username canonicalName } }",
        serde_json::json!({}),
    )
}

fn sourcehut_repository_by_path_request(
    forge: &CreateForge,
    token: &str,
    locator: &Locator,
) -> HttpRequestPlan {
    sourcehut_graphql_request(
        forge,
        token,
        "query repositoryByDiskPath($path: String!) { repositoryByDiskPath(path: $path) { id name } }",
        serde_json::json!({ "path": locator.remote_path }),
    )
}

fn sourcehut_create_request(
    forge: &CreateForge,
    token: &str,
    name: &str,
    visibility: RepoVisibility,
) -> HttpRequestPlan {
    sourcehut_graphql_request(
        forge,
        token,
        "mutation createRepository($name: String!, $visibility: Visibility!) { createRepository(name: $name, visibility: $visibility) { id name visibility } }",
        serde_json::json!({ "name": name, "visibility": visibility.sourcehut() }),
    )
}

fn sourcehut_graphql_request(
    forge: &CreateForge,
    token: &str,
    query: &str,
    variables: serde_json::Value,
) -> HttpRequestPlan {
    HttpRequestPlan {
        method: "POST",
        url: forge.api_base_url.clone(),
        headers: vec![
            ("Authorization".to_string(), format!("Bearer {token}")),
            ("Content-Type".to_string(), "application/json".to_string()),
        ],
        body: Some(
            serde_json::json!({
                "query": query,
                "variables": variables,
            })
            .to_string(),
        ),
    }
}

fn ensure_sourcehut_success(response: &HttpResponse, action: &str) -> Result<()> {
    if response.status != 200 {
        bail!(
            "{action} failed with HTTP {}: {}",
            response.status,
            trim_http_body(&response.body)
        );
    }
    let json: serde_json::Value =
        serde_json::from_str(&response.body).with_context(|| format!("{action}: parsing JSON"))?;
    if let Some(errors) = json.get("errors") {
        bail!("{action} failed: {errors}");
    }
    Ok(())
}

fn sourcehut_username(body: &str) -> Result<String> {
    let json: serde_json::Value = serde_json::from_str(body).context("parsing SourceHut user")?;
    json.pointer("/data/me/username")
        .or_else(|| json.pointer("/data/me/canonicalName"))
        .and_then(|value| value.as_str())
        .map(|value| value.trim_start_matches('~').to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("SourceHut user response did not include username"))
}

fn sourcehut_repository_exists(body: &str) -> Result<bool> {
    let json: serde_json::Value =
        serde_json::from_str(body).context("parsing SourceHut repository lookup")?;
    Ok(!json
        .pointer("/data/repositoryByDiskPath")
        .unwrap_or(&serde_json::Value::Null)
        .is_null())
}

fn curl_http_json(request: &HttpRequestPlan) -> Result<HttpResponse> {
    let mut command = Command::new("curl");
    command.args(["-sS", "-L", "-X", request.method]);
    for (name, value) in &request.headers {
        command.arg("-H").arg(format!("{name}: {value}"));
    }
    if let Some(body) = &request.body {
        command.arg("-d").arg(body);
    }
    command.args(["-w", "\nrepo-manager-http-status:%{http_code}"]);
    command.arg(&request.url);
    let output = command
        .output()
        .with_context(|| format!("requesting {}", request.url))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "curl failed with status {}: {}",
            output.status,
            stderr.trim()
        );
    }
    let stdout = String::from_utf8(output.stdout).context("HTTP response is not UTF-8")?;
    let Some((body, status)) = stdout.rsplit_once("\nrepo-manager-http-status:") else {
        bail!("curl response did not include HTTP status marker");
    };
    Ok(HttpResponse {
        status: status.trim().parse().context("parsing HTTP status")?,
        body: body.to_string(),
    })
}

fn trim_http_body(body: &str) -> String {
    let body = body.trim();
    let mut chars = body.chars();
    let trimmed = chars.by_ref().take(500).collect::<String>();
    if chars.next().is_some() {
        format!("{trimmed}...")
    } else {
        body.to_string()
    }
}

/// Bring an existing checkout under management.
///
/// The clone root holds only bare repositories and namespace views, so the
/// checkout itself cannot stay there: a canonical checkout becomes the bare
/// repository, a fork or mirror checkout is folded into its canonical
/// repository's namespace as a view. Either way the working tree is replaced
/// by a development worktree for the branch that was checked out, which is
/// why the checkout must be clean: nothing uncommitted survives the swap.
fn manage_repo(config: &Config, db: &Store, output: &Output, args: ManageArgs) -> Result<()> {
    warn_pending_related(db)?;
    let original_root = git_worktree_root(&args.path)?;
    ensure_clean_checkout(&original_root)?;
    let branch = git_output_optional(
        &original_root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
        "reading checked-out branch",
    )?
    .map(|branch| branch.trim().to_string())
    .filter(|branch| !branch.is_empty());
    let remotes = git_remotes(&original_root)?;
    let assume_origin_as_canonical =
        args.assume_origin_as_canonical || config.assume_origin_as_canonical;
    let choice = choose_manage_choice(&remotes, assume_origin_as_canonical)?;
    let checkout_locator = Locator::parse(&choice.checkout_url)?;
    let canonical_locator = Locator::parse(&choice.canonical_url)?;
    let (repo_root, moved_from) =
        move_repo_into_managed_path(config, &original_root, &checkout_locator)?;
    let (worktree_path, history_review_requested) =
        if choice.relationship == ManageRelationship::Canonical {
            manage_canonical_checkout(config, db, &canonical_locator, &repo_root)?;
            let worktree_path = init_default_branch_worktree(
                config,
                &checkout_locator,
                &repo_root,
                &choice.checkout_url,
            )?;
            let history_review_requested = request_daemon_history_review(
                config,
                &checkout_locator,
                &repo_root,
                &choice.canonical_url,
            );
            (worktree_path, history_review_requested)
        } else {
            let mut view = manage_dependent_checkout(
                config,
                db,
                &checkout_locator,
                &repo_root,
                &canonical_locator,
                &choice.canonical_url,
                choice.relationship,
            )?;
            let worktree_path = match branch {
                Some(branch) => Some(
                    create_repo_view_worktree(
                        config,
                        &mut view,
                        &branch,
                        Some(&branch),
                        None,
                        false,
                        false,
                        false,
                    )?
                    .worktree_path,
                ),
                None => None,
            };
            // The relationship is already known; there is nothing for the daemon
            // to infer, and a view is not a Git directory it could scan.
            (worktree_path, false)
        };
    output_manage(
        output,
        &ManageResult {
            action: "manage",
            locator: checkout_locator,
            canonical_url: choice.canonical_url,
            relationship: choice.relationship.as_str(),
            path: repo_root,
            moved_from,
            worktree_path,
            history_review_requested,
        },
    )
}

/// Turn a canonical checkout already sitting at its clone-root path into the
/// bare repository and record it. Other Git remotes on the checkout stay Git
/// remotes: the path belongs to the canonical repository alone, and a fork
/// needs its own path and view.
fn manage_canonical_checkout(
    config: &Config,
    db: &Store,
    canonical_locator: &Locator,
    repo_root: &Path,
) -> Result<()> {
    if !is_bare_repository(repo_root)? {
        convert_standalone_checkout_to_bare_repository(repo_root)?;
    }
    ensure_origin_tracking_refs(repo_root)?;
    apply_repo_identity(&config.identities, canonical_locator, repo_root)?;
    db.upsert_repo(canonical_locator, repo_root, None)?;
    Ok(())
}

/// Fold a fork or mirror checkout into its canonical repository's namespace.
/// The canonical bare repository is cloned first when it does not exist yet;
/// the checkout's refs are fetched into the namespace and the checkout, which
/// is clean, is removed so the view can take its place without a backup copy.
fn manage_dependent_checkout(
    config: &Config,
    db: &Store,
    checkout_locator: &Locator,
    repo_root: &Path,
    canonical_locator: &Locator,
    canonical_url: &str,
    relationship: ManageRelationship,
) -> Result<RepoViewMetadata> {
    let canonical_path = locator_path(&config.clone_root, canonical_locator);
    if comparable_path(&canonical_path) == comparable_path(repo_root) {
        bail!(
            "{} checkout resolves to the same managed path as its canonical repository: {}",
            relationship.as_str(),
            repo_root.display()
        );
    }
    ensure_canonical_bare_repo(
        &config.identities,
        canonical_locator,
        &canonical_path,
        canonical_url,
    )?;
    ensure_origin_tracking_refs(&canonical_path)?;
    fetch_existing_dependent_into_namespace(
        &canonical_path,
        repo_root,
        relationship.as_str(),
        checkout_locator,
    )?;
    fs::remove_dir_all(repo_root)
        .with_context(|| format!("removing managed checkout {}", repo_root.display()))?;
    materialize_related_view(
        db,
        checkout_locator,
        repo_root,
        canonical_locator,
        &canonical_path,
        relationship.as_str(),
        &config.identities,
    )?;
    read_repo_view_metadata(repo_root)?.ok_or_else(|| {
        anyhow!(
            "{} view was not written at {}",
            relationship.as_str(),
            repo_root.display()
        )
    })
}

fn choose_manage_choice(
    remotes: &[GitRemote],
    assume_origin_as_canonical: bool,
) -> Result<ManageChoice> {
    let origin = remotes.iter().find(|remote| remote.name == "origin");
    if let Some(origin) = origin
        && (assume_origin_as_canonical || confirm_origin_as_canonical(origin)?)
    {
        return Ok(ManageChoice {
            checkout_url: origin.url.clone(),
            canonical_url: origin.url.clone(),
            relationship: ManageRelationship::Canonical,
        });
    }
    let canonical_choice = prompt_canonical_url(remotes)?;
    match canonical_choice {
        CanonicalPromptAnswer::Remote(canonical_url) => {
            let Some(origin) = origin else {
                return Ok(ManageChoice {
                    checkout_url: canonical_url.clone(),
                    canonical_url,
                    relationship: ManageRelationship::Canonical,
                });
            };
            if canonical_url == origin.url {
                return Ok(ManageChoice {
                    checkout_url: origin.url.clone(),
                    canonical_url,
                    relationship: ManageRelationship::Canonical,
                });
            }
            Ok(ManageChoice {
                checkout_url: origin.url.clone(),
                canonical_url,
                relationship: prompt_dependent_relationship()?,
            })
        }
        CanonicalPromptAnswer::NoCanonicalRemote => {
            let checkout_url = match origin {
                Some(origin) => origin.url.clone(),
                None => prompt_checkout_url(remotes)?,
            };
            let relationship = prompt_dependent_relationship()?;
            let canonical_url = prompt_required_url("canonical URL")?;
            Ok(ManageChoice {
                checkout_url,
                canonical_url,
                relationship,
            })
        }
        CanonicalPromptAnswer::Invalid => unreachable!("prompt returns only valid selections"),
    }
}

fn confirm_origin_as_canonical(origin: &GitRemote) -> Result<bool> {
    loop {
        eprint!("Use origin as canonical? [{}] [Y/n] ", origin.url);
        io::stderr().flush().context("flushing prompt")?;
        let answer = read_prompt_line()?;
        match answer.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => eprintln!("enter y or n"),
        }
    }
}

fn prompt_canonical_url(remotes: &[GitRemote]) -> Result<CanonicalPromptAnswer> {
    if remotes.is_empty() {
        return Ok(CanonicalPromptAnswer::NoCanonicalRemote);
    }
    eprintln!("Select the canonical remote:");
    for (index, remote) in remotes.iter().enumerate() {
        eprintln!("  {}. {} {}", index + 1, remote.name, remote.url);
    }
    eprintln!("  skip. Canonical is not configured as a remote");
    eprintln!("  Or paste a canonical URL directly.");

    loop {
        eprint!("canonical remote [1-{}], URL, or skip: ", remotes.len());
        io::stderr().flush().context("flushing prompt")?;
        let answer = read_prompt_line()?;
        match parse_canonical_prompt_answer(&answer, remotes) {
            answer @ (CanonicalPromptAnswer::Remote(_)
            | CanonicalPromptAnswer::NoCanonicalRemote) => {
                return Ok(answer);
            }
            CanonicalPromptAnswer::Invalid => {
                eprintln!(
                    "enter a number from 1 to {}, a canonical URL, or skip",
                    remotes.len()
                );
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CanonicalPromptAnswer {
    Remote(String),
    NoCanonicalRemote,
    Invalid,
}

fn parse_canonical_prompt_answer(answer: &str, remotes: &[GitRemote]) -> CanonicalPromptAnswer {
    let answer = answer.trim();
    if answer.eq_ignore_ascii_case("skip") || answer.eq_ignore_ascii_case("none") {
        return CanonicalPromptAnswer::NoCanonicalRemote;
    }
    if let Ok(index) = answer.parse::<usize>() {
        if (1..=remotes.len()).contains(&index) {
            return CanonicalPromptAnswer::Remote(remotes[index - 1].url.clone());
        }
        return CanonicalPromptAnswer::Invalid;
    }
    if !answer.is_empty() && Locator::parse(answer).is_ok() {
        return CanonicalPromptAnswer::Remote(answer.to_string());
    }
    CanonicalPromptAnswer::Invalid
}

fn prompt_required_url(label: &str) -> Result<String> {
    loop {
        eprint!("{label}: ");
        io::stderr().flush().context("flushing prompt")?;
        let answer = read_prompt_line()?;
        let url = answer.trim();
        if !url.is_empty() {
            return Ok(url.to_string());
        }
        eprintln!("{label} is required");
    }
}

fn prompt_checkout_url(remotes: &[GitRemote]) -> Result<String> {
    if remotes.is_empty() {
        return prompt_required_url("checkout URL");
    }
    eprintln!("Select the remote that identifies this checkout:");
    for (index, remote) in remotes.iter().enumerate() {
        eprintln!("  {}. {} {}", index + 1, remote.name, remote.url);
    }
    eprintln!("  Or paste a checkout URL directly.");

    loop {
        eprint!("checkout remote [1-{}] or URL: ", remotes.len());
        io::stderr().flush().context("flushing prompt")?;
        let answer = read_prompt_line()?;
        match parse_checkout_prompt_answer(&answer, remotes) {
            Some(url) => return Ok(url),
            None => eprintln!(
                "enter a number from 1 to {} or a checkout URL",
                remotes.len()
            ),
        }
    }
}

fn parse_checkout_prompt_answer(answer: &str, remotes: &[GitRemote]) -> Option<String> {
    let answer = answer.trim();
    if let Ok(index) = answer.parse::<usize>()
        && (1..=remotes.len()).contains(&index)
    {
        return Some(remotes[index - 1].url.clone());
    }
    (!answer.is_empty() && Locator::parse(answer).is_ok()).then(|| answer.to_string())
}

fn prompt_dependent_relationship() -> Result<ManageRelationship> {
    eprintln!(
        "This checkout is not canonical. Select its relationship to the canonical repository:"
    );
    eprintln!("  1. fork");
    eprintln!("  2. mirror");
    loop {
        eprint!("relationship [1-2, fork, or mirror]: ");
        io::stderr().flush().context("flushing prompt")?;
        let answer = read_prompt_line()?;
        match parse_dependent_relationship_answer(&answer) {
            Some(relationship) => return Ok(relationship),
            None => eprintln!("enter fork or mirror"),
        }
    }
}

fn parse_dependent_relationship_answer(answer: &str) -> Option<ManageRelationship> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "1" | "f" | "fork" => Some(ManageRelationship::Fork),
        "2" | "m" | "mirror" => Some(ManageRelationship::Mirror),
        _ => None,
    }
}

fn read_prompt_line() -> Result<String> {
    let mut answer = String::new();
    let bytes_read = io::stdin()
        .read_line(&mut answer)
        .context("reading prompt response")?;
    if bytes_read == 0 {
        bail!("prompt response ended before a canonical URL was selected");
    }
    Ok(answer)
}

fn move_repo_into_managed_path(
    config: &Config,
    repo_root: &Path,
    locator: &Locator,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let expected_path = locator_path(&config.clone_root, locator);
    if comparable_path(repo_root) == comparable_path(&expected_path) {
        return Ok((repo_root.to_path_buf(), None));
    }
    if expected_path.exists() {
        bail!(
            "managed path for {} already exists: {}",
            locator.key(),
            expected_path.display()
        );
    }
    if expected_path.starts_with(repo_root) {
        bail!(
            "cannot move {} into its own subtree at {}",
            repo_root.display(),
            expected_path.display()
        );
    }
    fs::create_dir_all(
        expected_path
            .parent()
            .context("managed repository path has no parent")?,
    )
    .with_context(|| {
        format!(
            "creating managed repository parent for {}",
            expected_path.display()
        )
    })?;
    fs::rename(repo_root, &expected_path).with_context(|| {
        format!(
            "moving existing checkout {} to {}",
            repo_root.display(),
            expected_path.display()
        )
    })?;
    if let Some(parent) = repo_root.parent() {
        prune_empty_parent_dirs(parent, &config.root)?;
    }
    Ok((expected_path, Some(repo_root.to_path_buf())))
}

fn prune_empty_parent_dirs(start: &Path, stop_at: &Path) -> Result<()> {
    let stop_at = comparable_path(stop_at);
    let mut current = start.to_path_buf();
    while path_is_under(&current, &stop_at) && comparable_path(&current) != stop_at {
        match fs::remove_dir(&current) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                break;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("removing empty parent directory {}", current.display())
                });
            }
        }
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
    Ok(())
}

fn request_daemon_history_review(
    config: &Config,
    locator: &Locator,
    path: &Path,
    canonical_url: &str,
) -> bool {
    send_rpc_event_best_effort(
        &config.rpc_url,
        &RpcEvent::ManageRequested(ManageRequestedEvent {
            client_id: config.client_id.clone(),
            url: canonical_url.to_string(),
            locator: locator.clone(),
            path: path.to_path_buf(),
            scan_root: config.clone_root.clone(),
        }),
    )
}

fn git_worktree_root(path: &Path) -> Result<PathBuf> {
    let output = git_command(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .with_context(|| format!("resolving Git worktree root from {}", path.display()))?;
    if !output.status.success() {
        bail!("not a Git working tree: {}", path.display());
    }
    let root = String::from_utf8(output.stdout).context("Git worktree root is not UTF-8")?;
    Ok(PathBuf::from(root.trim()))
}

fn git_clone_command(url: &str, path: &Path, bare: bool, ssh_command: Option<&str>) -> Command {
    let mut command = Command::new("git");
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .arg("clone");
    set_git_ssh_command(&mut command, ssh_command);
    if bare {
        command.arg("--bare");
    }
    command.arg(url).arg(path);
    command
}

/// Network operations that run before a repository exists locally, or from a
/// repository whose config belongs to a different locator, take the identity's
/// SSH command through the environment, which overrides `core.sshCommand`.
fn set_git_ssh_command(command: &mut Command, ssh_command: Option<&str>) {
    if let Some(ssh_command) = ssh_command {
        command.env("GIT_SSH_COMMAND", ssh_command);
    }
}

fn run_git_clone(url: &str, path: &Path, bare: bool, ssh_command: Option<&str>) -> Result<()> {
    let status = git_clone_command(url, path, bare, ssh_command)
        .status()
        .with_context(|| format!("cloning {url} to {}", path.display()))?;
    if !status.success() {
        bail!("git clone failed with status {status}");
    }
    Ok(())
}

#[derive(Debug)]
struct CloneLifecycle {
    rpc_url: String,
    client_id: String,
    url: String,
    locator: Locator,
    path: PathBuf,
    scan_root: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloneCommandOutcome {
    Success,
    Failed,
}

impl CloneCommandOutcome {
    fn into_result(self) -> Result<()> {
        match self {
            Self::Success => Ok(()),
            Self::Failed => bail!("clone command failed"),
        }
    }
}

fn run_clone_command_with_cancellation(
    mut command: Command,
    label: &str,
    lifecycle: &CloneLifecycle,
) -> Result<CloneCommandOutcome> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal_ids = register_clone_cancel_signals(Arc::clone(&cancelled))?;
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {label}"))?;
    let outcome = loop {
        if cancelled.load(Ordering::Relaxed) {
            send_clone_cancelled(lifecycle, "client received termination signal");
            let _ = child.kill();
            let _ = child.wait();
            break Err(anyhow!("{label} cancelled by signal"));
        }
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting for {label}"))?
        {
            break Ok(if status.success() {
                CloneCommandOutcome::Success
            } else {
                CloneCommandOutcome::Failed
            });
        }
        thread::sleep(Duration::from_millis(100));
    };
    unregister_clone_cancel_signals(signal_ids);
    outcome
}

fn register_clone_cancel_signals(cancelled: Arc<AtomicBool>) -> Result<Vec<signal_hook::SigId>> {
    let signals = [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ];
    signals
        .into_iter()
        .map(|signal| {
            signal_hook::flag::register(signal, Arc::clone(&cancelled))
                .with_context(|| format!("registering signal handler for {signal}"))
        })
        .collect()
}

fn unregister_clone_cancel_signals(signal_ids: Vec<signal_hook::SigId>) {
    for signal_id in signal_ids {
        signal_hook::low_level::unregister(signal_id);
    }
}

fn send_clone_cancelled(lifecycle: &CloneLifecycle, reason: &str) {
    send_rpc_event_best_effort(
        &lifecycle.rpc_url,
        &RpcEvent::Cancelled(CloneCancelledEvent {
            client_id: lifecycle.client_id.clone(),
            url: lifecycle.url.clone(),
            locator: lifecycle.locator.clone(),
            path: lifecycle.path.clone(),
            reason: reason.to_string(),
            scan_root: lifecycle.scan_root.clone(),
        }),
    );
}

#[cfg(test)]
fn fork_repo(
    config: &Config,
    db: &Store,
    output: &Output,
    fork_url: &str,
    canonical_url: &str,
) -> Result<()> {
    fork_repo_with_policy(config, db, output, fork_url, canonical_url, None, None)
}

fn fork_repo_with_policy(
    config: &Config,
    db: &Store,
    output: &Output,
    fork_url: &str,
    canonical_url: &str,
    keep_default_branch_updated: Option<bool>,
    keep_default_branches_aligned: Option<bool>,
) -> Result<()> {
    warn_pending_related(db)?;
    let (fork_locator, fork_remote_url) = resolve_remote_reference(fork_url)?;
    let fork_url = fork_remote_url.as_str();
    let parent = ensure_type_change_parent(config, db, canonical_url)?;
    if parent.parent.current == fork_locator {
        bail!("repository cannot be its own parent repository");
    }
    if parent.storage.current == fork_locator {
        bail!("repository cannot depend on one of its own descendants");
    }
    let parent_locator = parent.parent.current.clone();
    let parent_path = parent.parent.path.clone();
    let canonical_locator = parent.storage.current.clone();
    let fork_path = locator_path(&config.clone_root, &fork_locator);
    let canonical_path = parent.storage.path.clone();
    fs::create_dir_all(fork_path.parent().context("fork path has no parent")?)?;
    let fork_ssh_command = identity_ssh_command(&config.identities, &fork_locator)?;
    ensure_managed_canonical_is_bare(&parent.storage)?;
    let mut view = materialize_namespace_view(
        &fork_locator,
        &fork_path,
        &canonical_locator,
        &canonical_path,
        "fork",
        fork_url,
        fork_ssh_command.as_deref(),
    )?;
    if keep_default_branch_updated.is_some() || keep_default_branches_aligned.is_some() {
        view.keep_default_branch_updated = keep_default_branch_updated;
        view.keep_default_branches_aligned = keep_default_branches_aligned;
        write_repo_view_metadata(&view)?;
    }
    let _ = sync_fork_default_branch(
        &mut view,
        config.keep_default_branch_updated,
        config.keep_default_branches_aligned,
        fork_ssh_command.as_deref(),
        None,
    )?;
    db.upsert_repo(&canonical_locator, &canonical_path, None)?;
    let fork_id = db.upsert_repo(&fork_locator, &fork_path, Some(&canonical_locator.key()))?;
    db.record_dependent_relationship(fork_id, parent.parent.id, "fork")?;
    output_fork(
        output,
        &ForkResult {
            action: "fork",
            fork_locator,
            parent_locator,
            parent_path,
            canonical_locator,
            fork_path,
            canonical_path,
            refs_prefix: view.refs_prefix,
        },
    )
}

fn ensure_canonical_bare_repo(
    identities: &IdentityMap,
    locator: &Locator,
    path: &Path,
    url: &str,
) -> Result<()> {
    fs::create_dir_all(path.parent().context("canonical path has no parent")?)?;
    if path.exists() {
        ensure_bare_repository(path)?;
        ensure_remote(path, "origin", url)?;
    } else {
        let ssh_command = identity_ssh_command(identities, locator)?;
        run_git_clone(url, path, true, ssh_command.as_deref())?;
        keep_only_default_branch(path)?;
    }
    apply_repo_identity(identities, locator, path)
}

/// Turn the local branches of a fresh `git clone --bare` into remote-tracking
/// refs, keeping only the default branch that HEAD names.
///
/// A bare clone copies every upstream branch to `refs/heads/*` and records no
/// fetch refspec. Those copies have no upstream configured, so once a branch
/// is deleted upstream nothing marks its copy as gone and the copy keeps the
/// deleted history alive. Moving them to `refs/remotes/origin/*`, under the
/// standard refspec, lets `git fetch --prune` drop them like in any clone.
fn keep_only_default_branch(path: &Path) -> Result<()> {
    ensure_tracking_refspec(path, "origin")?;
    let head = git_output_optional(path, ["symbolic-ref", "--quiet", "HEAD"], "reading HEAD")?
        .map(|head| head.trim().to_string());
    let branches = git_output(
        path,
        [
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads/",
        ],
        "listing branches",
    )?;
    let mut updates = String::new();
    for (oid, refname) in branches.lines().filter_map(|line| line.split_once(' ')) {
        let Some(name) = refname.strip_prefix("refs/heads/") else {
            continue;
        };
        writeln!(updates, "create refs/remotes/origin/{name} {oid}")?;
        if head.as_deref() != Some(refname) {
            writeln!(updates, "delete {refname} {oid}")?;
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    let mut child = git_command(path)
        .args(["update-ref", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("moving cloned branches in {}", path.display()))?;
    child
        .stdin
        .take()
        .context("git update-ref has no stdin")?
        .write_all(updates.as_bytes())?;
    let status = child.wait()?;
    if !status.success() {
        bail!("git update-ref failed with status {status}");
    }
    if let Some(default) = head
        .as_deref()
        .and_then(|head| head.strip_prefix("refs/heads/"))
    {
        run_git_in(
            path,
            [
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                &format!("refs/remotes/origin/{default}"),
            ],
        )?;
    }
    Ok(())
}

fn materialize_namespace_view(
    locator: &Locator,
    path: &Path,
    canonical_locator: &Locator,
    canonical_path: &Path,
    relationship: &str,
    origin_url: &str,
    ssh_command: Option<&str>,
) -> Result<RepoViewMetadata> {
    ensure_bare_repository(canonical_path)?;
    // A predecessor's origin may be archived or deleted: its refs already
    // came from the old checkout, so an unreachable origin is not an error.
    let origin_optional = relationship == "predecessor";
    let remote_default = match remote_default_branch_from_url(origin_url, ssh_command) {
        Ok(branch) => branch,
        Err(error) if origin_optional => {
            warn!("could not query {origin_url} for its default branch: {error:#}");
            None
        }
        Err(error) => return Err(error),
    };
    let default_branch = remote_default
        .or_else(|| origin_optional.then(|| local_head_branch(path)).flatten())
        .unwrap_or_else(|| "main".into());
    let refs_prefix = repo_view_refs_prefix(relationship, locator);
    let view = RepoViewMetadata {
        version: REPO_VIEW_METADATA_VERSION,
        relationship: relationship.to_string(),
        locator: locator.clone(),
        path: path.to_path_buf(),
        canonical_locator: canonical_locator.clone(),
        canonical_path: canonical_path.to_path_buf(),
        refs_prefix,
        origin_url: origin_url.to_string(),
        default_branch,
        keep_default_branch_updated: None,
        keep_default_branches_aligned: None,
    };

    if path.exists() && read_repo_view_metadata(path)?.is_none() {
        let backup_path = unique_backup_path(path)?;
        fs::rename(path, &backup_path).with_context(|| {
            format!(
                "moving existing dependent checkout {} to {}",
                path.display(),
                backup_path.display()
            )
        })?;
    }
    fs::create_dir_all(path).with_context(|| format!("creating repo view {}", path.display()))?;
    write_repo_view_metadata(&view)?;
    match fetch_repo_view(&view, "origin", ssh_command) {
        Ok(()) => {}
        Err(error) if origin_optional => {
            warn!(
                "could not fetch {} for predecessor {}: {error:#}",
                view.origin_url,
                locator.key()
            );
        }
        Err(error) => return Err(error),
    }
    if relationship == "fork" {
        let _ = mirror_canonical_origin_refs_into_view(&view);
    }
    ensure_repo_view_default_branch(&view)?;
    Ok(view)
}

fn repo_view_git_namespace(relationship: &str, locator: &Locator) -> String {
    let plural = match relationship {
        "mirror" => "mirrors",
        "predecessor" => "predecessors",
        "moved" => "moved",
        _ => "forks",
    };
    format!(
        "repo-manager-{plural}-{}",
        sanitize_remote_name(&locator.key())
    )
}

fn repo_view_refs_prefix(relationship: &str, locator: &Locator) -> String {
    format!(
        "refs/namespaces/{}/refs",
        repo_view_git_namespace(relationship, locator)
    )
}

fn git_namespace_for_refs_prefix(refs_prefix: &str) -> Option<String> {
    let inner = refs_prefix
        .strip_prefix("refs/namespaces/")?
        .strip_suffix("/refs")?;
    let mut parts = Vec::new();
    for part in inner.split("/refs/namespaces/") {
        if part.is_empty() || part.contains('/') {
            return None;
        }
        parts.push(part);
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn git_supports_local_namespace_config() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| probe_git_local_namespace_config().unwrap_or(false))
}

fn probe_git_local_namespace_config() -> Result<bool> {
    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let root = env::temp_dir().join(format!(
        "repo-manager-ns-probe-{}-{}",
        std::process::id(),
        generate_client_id()?
    ));
    fs::create_dir_all(&root)?;
    let _cleanup = CleanupDir(root.clone());
    let bare = root.join("probe.git");
    let status = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .env_remove("GIT_NAMESPACE")
        .args(["init", "--bare"])
        .arg(&bare)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Ok(false);
    }
    let tree = git_dir_output(
        &bare,
        ["hash-object", "-t", "tree", "/dev/null"],
        "empty tree",
    )?;
    let commit_out = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .env("GIT_NAMESPACE", "")
        .env("GIT_AUTHOR_NAME", "probe")
        .env("GIT_AUTHOR_EMAIL", "probe@example.com")
        .env("GIT_COMMITTER_NAME", "probe")
        .env("GIT_COMMITTER_EMAIL", "probe@example.com")
        .arg("--git-dir")
        .arg(&bare)
        .args(["commit-tree", tree.trim(), "-m", "probe"])
        .output()?;
    if !commit_out.status.success() {
        return Ok(false);
    }
    let oid = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string();
    git_dir_update_ref(&bare, "refs/namespaces/probe/refs/heads/main", &oid)?;
    run_git_in(&bare, ["config", "extensions.worktreeConfig", "true"])?;
    set_git_config_value(&bare.join("config.worktree"), "core.namespace", "probe")?;
    let check = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .env_remove("GIT_NAMESPACE")
        .arg("--git-dir")
        .arg(&bare)
        .args(["rev-parse", "--verify", "refs/heads/main"])
        .output()?;
    Ok(check.status.success() && String::from_utf8_lossy(&check.stdout).trim() == oid)
}

fn worktree_configured_namespace(worktree_path: &Path) -> Option<String> {
    let git_dir = worktree_git_dir(worktree_path).ok()?;
    let config_path = git_dir.join("config.worktree");
    if !config_path.exists() {
        return None;
    }
    let output = Command::new("git")
        .args(["config", "--file"])
        .arg(&config_path)
        .args(["--get", "core.namespace"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
}

fn migrate_repo_view_to_git_namespace(
    view: &mut RepoViewMetadata,
    default_keep_updated: bool,
) -> Result<String> {
    if let Some(ns) = git_namespace_for_refs_prefix(&view.refs_prefix) {
        return Ok(ns);
    }
    let ns = repo_view_git_namespace(&view.relationship, &view.locator);
    let new_prefix = format!("refs/namespaces/{ns}/refs");
    let old_prefix = view.refs_prefix.clone();
    let old_refs = refs_under(&view.canonical_path, &old_prefix)?;
    for (refname, oid) in &old_refs {
        let Some(rest) = refname.strip_prefix(&format!("{old_prefix}/")) else {
            continue;
        };
        let mapped_rest = if view.relationship == "fork" {
            if let Some(branch) = rest.strip_prefix("remotes/origin/") {
                format!("remotes/fork/{branch}")
            } else {
                rest.to_string()
            }
        } else {
            rest.to_string()
        };
        let new_ref = format!("{new_prefix}/{mapped_rest}");
        if !git_dir_ref_exists(&view.canonical_path, &new_ref)? {
            git_dir_update_ref(&view.canonical_path, &new_ref, oid)?;
        }
    }

    let old_heads = format!("{old_prefix}/heads/");
    let use_local_ns = git_supports_local_namespace_config();
    let canonical_default = canonical_default_branch_local(&view.canonical_path);
    let effective_update = view
        .keep_default_branch_updated
        .unwrap_or(default_keep_updated);
    if let Ok(worktrees) = linked_worktrees(&view.canonical_path) {
        for wt in worktrees {
            let Some(branch_ref) = wt.branch() else {
                continue;
            };
            let Some(branch_name) = branch_ref.strip_prefix(&old_heads) else {
                continue;
            };
            let _ = configure_worktree_config(&view.canonical_path, true);
            let _ = run_git_in(
                &wt.path,
                ["config", "--worktree", "core.namespace", ns.as_str()],
            );
            let new_head_ref = if use_local_ns {
                format!("refs/heads/{branch_name}")
            } else {
                format!("{new_prefix}/heads/{branch_name}")
            };
            let _ = set_worktree_head(&wt.path, &new_head_ref);
            let _ = configure_repo_view_worktree_remote_for_branch(
                view,
                &wt.path,
                branch_name,
                use_local_ns,
                effective_update,
                canonical_default.as_deref(),
            );
        }
    }

    view.refs_prefix = new_prefix;
    view.version = REPO_VIEW_METADATA_VERSION;
    write_repo_view_metadata(view)?;
    if !old_refs.is_empty() {
        let names = old_refs
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        let _ = delete_refs(&view.canonical_path, &names);
    }
    Ok(ns)
}

/// The branch HEAD names in the checkout or bare repository at `path`.
fn local_head_branch(path: &Path) -> Option<String> {
    if !path.exists() || read_repo_view_metadata(path).ok().flatten().is_some() {
        return None;
    }
    let output = git_command(path)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|branch| !branch.is_empty())
}

fn write_repo_view_metadata(view: &RepoViewMetadata) -> Result<()> {
    fs::create_dir_all(&view.path)
        .with_context(|| format!("creating repo view {}", view.path.display()))?;
    let path = view.path.join(REPO_VIEW_METADATA_FILE);
    let json = serde_json::to_string_pretty(view)?;
    fs::write(&path, json).with_context(|| format!("writing {}", path.display()))
}

fn read_repo_view_metadata(path: &Path) -> Result<Option<RepoViewMetadata>> {
    let metadata_path = path.join(REPO_VIEW_METADATA_FILE);
    if !metadata_path.exists() {
        return Ok(None);
    }
    let view: RepoViewMetadata = serde_json::from_str(
        &fs::read_to_string(&metadata_path)
            .with_context(|| format!("reading {}", metadata_path.display()))?,
    )
    .with_context(|| format!("parsing {}", metadata_path.display()))?;
    // Version 1 views use `refs/repo-manager/` prefixes and version 2 views use
    // `refs/namespaces/` prefixes. Both record their prefix, which readers use.
    if view.version != 1 && view.version != REPO_VIEW_METADATA_VERSION {
        bail!(
            "unsupported repo-manager view version {} in {}",
            view.version,
            metadata_path.display()
        );
    }
    Ok(Some(view))
}

fn repo_view_remote_name(view: &RepoViewMetadata) -> &'static str {
    if view.relationship == "fork" {
        "fork"
    } else {
        "origin"
    }
}

/// Fetch a view's origin into its namespace inside the canonical bare
/// repository. The canonical repository's `core.sshCommand` belongs to the
/// canonical locator, so the view's own SSH command comes via the environment.
fn fetch_repo_view(view: &RepoViewMetadata, remote: &str, ssh_command: Option<&str>) -> Result<()> {
    fetch_repo_view_with_timeout(view, remote, ssh_command, None)
}

fn fetch_repo_view_with_timeout(
    view: &RepoViewMetadata,
    remote: &str,
    ssh_command: Option<&str>,
    timeout: Option<Duration>,
) -> Result<()> {
    if remote != "origin" && !(view.relationship == "fork" && remote == "fork") {
        bail!(
            "repo-manager namespace views currently support only `origin`{}, got `{remote}`",
            if view.relationship == "fork" {
                " or `fork`"
            } else {
                ""
            }
        );
    }
    let remote_ns = repo_view_remote_name(view);
    let heads_refspec = format!("+refs/heads/*:{}/remotes/{remote_ns}/*", view.refs_prefix);
    let tags_refspec = format!("+refs/tags/*:{}/tags/*", view.refs_prefix);
    let mut command = git_dir_command(&view.canonical_path);
    set_git_ssh_command(&mut command, ssh_command);
    command
        .args(["fetch", "--prune", "--no-tags", &view.origin_url])
        .arg(heads_refspec)
        .arg(tags_refspec);
    if let Some(timeout) = timeout {
        run_command_with_timeout(
            command,
            &format!(
                "fetching {} into namespace {}",
                view.origin_url, view.refs_prefix
            ),
            timeout,
            BACKGROUND_FETCH_TERM_GRACE,
        )
    } else {
        let status = command.status().with_context(|| {
            format!(
                "fetching {} into namespace {}",
                view.origin_url, view.refs_prefix
            )
        })?;
        if !status.success() {
            bail!("git fetch failed with status {status}");
        }
        Ok(())
    }
}

fn mirror_canonical_origin_refs_into_view(view: &RepoViewMetadata) -> Result<()> {
    if view.relationship != "fork" {
        return Ok(());
    }
    let canonical_refs = refs_under(&view.canonical_path, "refs/remotes/origin")?;
    let target_prefix = format!("{}/remotes/origin", view.refs_prefix);
    let mut keep = HashSet::new();
    for (refname, oid) in &canonical_refs {
        let Some(rest) = refname.strip_prefix("refs/remotes/origin/") else {
            continue;
        };
        if rest == "HEAD" {
            continue;
        }
        let target_ref = format!("{target_prefix}/{rest}");
        git_dir_update_ref(&view.canonical_path, &target_ref, oid)?;
        keep.insert(target_ref);
    }
    let existing = refs_under(&view.canonical_path, &target_prefix)?;
    let stale = existing
        .into_iter()
        .filter_map(|(name, _)| {
            if name == format!("{target_prefix}/HEAD") || keep.contains(&name) {
                None
            } else {
                Some(name)
            }
        })
        .collect::<Vec<_>>();
    if !stale.is_empty() {
        let _ = delete_refs(&view.canonical_path, &stale);
    }
    if let Some(canon_default) = canonical_default_branch_local(&view.canonical_path)
        && git_dir_ref_exists(
            &view.canonical_path,
            &format!("{target_prefix}/{canon_default}"),
        )?
    {
        let _ = git_dir_command(&view.canonical_path)
            .args([
                "symbolic-ref",
                &format!("{target_prefix}/HEAD"),
                &format!("{target_prefix}/{canon_default}"),
            ])
            .status();
    }
    Ok(())
}

fn ensure_repo_view_default_branch(view: &RepoViewMetadata) -> Result<()> {
    let remote_ns = repo_view_remote_name(view);
    let primary_remote_ref = format!(
        "{}/remotes/{remote_ns}/{}",
        view.refs_prefix, view.default_branch
    );
    let fallback_remote_ref = format!(
        "{}/remotes/origin/{}",
        view.refs_prefix, view.default_branch
    );
    let local_ref = format!("{}/heads/{}", view.refs_prefix, view.default_branch);
    if !git_dir_ref_exists(&view.canonical_path, &local_ref)? {
        let remote_ref = if git_dir_ref_exists(&view.canonical_path, &primary_remote_ref)? {
            Some(primary_remote_ref)
        } else if git_dir_ref_exists(&view.canonical_path, &fallback_remote_ref)? {
            Some(fallback_remote_ref)
        } else {
            None
        };
        if let Some(remote_ref) = remote_ref {
            let target = git_dir_output(
                &view.canonical_path,
                ["rev-parse", &remote_ref],
                "resolving repo view default branch",
            )?;
            git_dir_update_ref(&view.canonical_path, &local_ref, target.trim())?;
        }
    }
    Ok(())
}

fn canonical_default_branch_local(canonical_path: &Path) -> Option<String> {
    if let Ok(output) = git_dir_command(canonical_path)
        .args(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
        .output()
        && output.status.success()
    {
        let target = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if let Some(branch) = target.strip_prefix("refs/remotes/origin/")
            && !branch.is_empty()
        {
            return Some(branch.to_string());
        }
    }
    local_head_branch(canonical_path)
}

fn refresh_canonical_origin_head(
    canonical_path: &Path,
    timeout: Option<Duration>,
) -> Result<Option<String>> {
    let Some(origin_url) = git_remote_url(canonical_path, "origin")? else {
        return Ok(canonical_default_branch_local(canonical_path));
    };
    let ssh_command = git_output_optional(
        canonical_path,
        ["config", "--get", "core.sshCommand"],
        "reading core.sshCommand",
    )?
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty());
    let detected = match remote_default_branch_from_url_with_timeout(
        &origin_url,
        ssh_command.as_deref(),
        timeout,
    ) {
        Ok(branch) => branch,
        Err(error) => {
            debug!(
                "could not query origin default branch for {}: {error:#}",
                canonical_path.display()
            );
            None
        }
    };
    if let Some(ref branch) = detected {
        let remote_ref = format!("refs/remotes/origin/{branch}");
        if git_dir_ref_exists(canonical_path, &remote_ref)? {
            let _ = git_dir_command(canonical_path)
                .args(["symbolic-ref", "refs/remotes/origin/HEAD", &remote_ref])
                .status();
        }
        return Ok(detected);
    }
    Ok(canonical_default_branch_local(canonical_path))
}

fn canonical_default_branch_oid(canonical_path: &Path, branch: &str) -> Result<Option<String>> {
    for candidate in [
        format!("refs/remotes/origin/{branch}"),
        format!("refs/heads/{branch}"),
    ] {
        if git_dir_ref_exists(canonical_path, &candidate)? {
            let oid = git_dir_output(
                canonical_path,
                ["rev-parse", &candidate],
                "resolving canonical default branch commit",
            )?;
            return Ok(Some(oid.trim().to_string()));
        }
    }
    Ok(None)
}

fn git_dir_is_ancestor(git_dir: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let status = git_dir_command(git_dir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .with_context(|| format!("checking ancestry in {}", git_dir.display()))?;
    Ok(status.success())
}

fn worktree_has_in_progress_operation(worktree_path: &Path) -> bool {
    let Ok(git_dir) = worktree_git_dir(worktree_path) else {
        return true;
    };
    [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists())
}

fn is_worktree_clean_for_sync(worktree_path: &Path) -> bool {
    if worktree_has_in_progress_operation(worktree_path) {
        return false;
    }
    let Ok(output) = git_command(worktree_path)
        .args(["status", "--porcelain=v1", "--untracked-files=no"])
        .output()
    else {
        return false;
    };
    output.status.success() && String::from_utf8_lossy(&output.stdout).trim().is_empty()
}

fn fork_worktrees_on_branch(view: &RepoViewMetadata, branch: &str) -> Result<Vec<PathBuf>> {
    let view_ns = git_namespace_for_refs_prefix(&view.refs_prefix);
    let namespaced_head = format!("{}/heads/{branch}", view.refs_prefix);
    let logical_head = format!("refs/heads/{branch}");
    let mut matches = Vec::new();
    for wt in linked_worktrees(&view.canonical_path)? {
        let Some(wt_branch) = wt.branch() else {
            continue;
        };
        if wt_branch == namespaced_head {
            matches.push(wt.path);
            continue;
        }
        if wt_branch == logical_head
            && let Some(ref ns) = view_ns
            && worktree_configured_namespace(&wt.path).as_deref() == Some(ns.as_str())
        {
            matches.push(wt.path);
        }
    }
    Ok(matches)
}

fn fast_forward_fork_worktree(
    view: &RepoViewMetadata,
    worktree_path: &Path,
    branch: &str,
    from_oid: &str,
    to_oid: &str,
) -> Result<bool> {
    if !is_worktree_clean_for_sync(worktree_path) {
        warn!(
            "skipping default-branch fast-forward for dirty worktree {}",
            worktree_path.display()
        );
        return Ok(false);
    }
    let use_local_ns = git_supports_local_namespace_config()
        && worktree_configured_namespace(worktree_path).is_some();
    if use_local_ns {
        let status = git_command(worktree_path)
            .args(["merge", "--ff-only", "--quiet", to_oid])
            .status()
            .with_context(|| {
                format!(
                    "fast-forwarding worktree {} to {to_oid}",
                    worktree_path.display()
                )
            })?;
        Ok(status.success())
    } else {
        let status = git_command(worktree_path)
            .args(["read-tree", "-m", "-u", from_oid, to_oid])
            .status()
            .with_context(|| {
                format!(
                    "updating worktree {} from {from_oid} to {to_oid}",
                    worktree_path.display()
                )
            })?;
        if !status.success() {
            return Ok(false);
        }
        let local_ref = format!("{}/heads/{branch}", view.refs_prefix);
        git_dir_update_ref(&view.canonical_path, &local_ref, to_oid)?;
        Ok(true)
    }
}

fn sync_fork_default_branch(
    view: &mut RepoViewMetadata,
    default_keep_updated: bool,
    default_keep_aligned: bool,
    fork_ssh_command: Option<&str>,
    timeout: Option<Duration>,
) -> Result<bool> {
    if view.relationship != "fork" {
        return Ok(false);
    }
    let _ = mirror_canonical_origin_refs_into_view(view);
    let align = view
        .keep_default_branches_aligned
        .unwrap_or(default_keep_aligned);
    let update = view
        .keep_default_branch_updated
        .unwrap_or(default_keep_updated);

    let canon_default = canonical_default_branch_local(&view.canonical_path).or_else(|| {
        refresh_canonical_origin_head(&view.canonical_path, timeout)
            .ok()
            .flatten()
    });
    let mut changed = false;

    if align {
        if let Some(ref canon_branch) = canon_default
            && view.default_branch != *canon_branch
        {
            let old_default = view.default_branch.clone();
            let old_worktrees = fork_worktrees_on_branch(view, &old_default)?;
            let new_local_ref = format!("{}/heads/{canon_branch}", view.refs_prefix);
            if !git_dir_ref_exists(&view.canonical_path, &new_local_ref)? {
                let target_oid = if update {
                    canonical_default_branch_oid(&view.canonical_path, canon_branch)?
                } else {
                    None
                }
                .or_else(|| {
                    let fork_remote_ref =
                        format!("{}/remotes/fork/{canon_branch}", view.refs_prefix);
                    git_dir_ref_exists(&view.canonical_path, &fork_remote_ref)
                        .ok()
                        .filter(|exists| *exists)
                        .and_then(|_| {
                            git_dir_output(
                                &view.canonical_path,
                                ["rev-parse", &fork_remote_ref],
                                "fork remote default",
                            )
                            .ok()
                            .map(|s| s.trim().to_string())
                        })
                })
                .or_else(|| {
                    let old_local_ref = format!("{}/heads/{old_default}", view.refs_prefix);
                    git_dir_ref_exists(&view.canonical_path, &old_local_ref)
                        .ok()
                        .filter(|exists| *exists)
                        .and_then(|_| {
                            git_dir_output(
                                &view.canonical_path,
                                ["rev-parse", &old_local_ref],
                                "old fork default",
                            )
                            .ok()
                            .map(|s| s.trim().to_string())
                        })
                });
                if let Some(oid) = target_oid {
                    git_dir_update_ref(&view.canonical_path, &new_local_ref, &oid)?;
                }
            }
            view.default_branch = canon_branch.clone();
            write_repo_view_metadata(view)?;
            changed = true;

            let use_local_ns = git_supports_local_namespace_config();
            for wt_path in old_worktrees {
                if !is_worktree_clean_for_sync(&wt_path) {
                    warn!(
                        "fork {} default branch aligned to {}, but worktree {} is dirty; leaving it on {}",
                        view.locator.key(),
                        canon_branch,
                        wt_path.display(),
                        old_default
                    );
                    continue;
                }
                if git_dir_ref_exists(&view.canonical_path, &new_local_ref)? {
                    let target_head =
                        if use_local_ns && worktree_configured_namespace(&wt_path).is_some() {
                            format!("refs/heads/{canon_branch}")
                        } else {
                            new_local_ref.clone()
                        };
                    let new_oid = git_dir_output(
                        &view.canonical_path,
                        ["rev-parse", &new_local_ref],
                        "reading aligned default branch commit",
                    )?;
                    let old_oid =
                        git_output(&wt_path, ["rev-parse", "HEAD"], "reading worktree HEAD")?;
                    let read_ok = if old_oid.trim() == new_oid.trim() {
                        true
                    } else {
                        git_command(&wt_path)
                            .args(["read-tree", "-m", "-u", old_oid.trim(), new_oid.trim()])
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false)
                    };
                    if read_ok {
                        let _ = set_worktree_head(&wt_path, &target_head);
                        let _ = configure_repo_view_worktree_remote_for_branch(
                            view,
                            &wt_path,
                            canon_branch,
                            use_local_ns && worktree_configured_namespace(&wt_path).is_some(),
                            update,
                            Some(canon_branch.as_str()),
                        );
                    }
                }
            }
        }
    } else if let Ok(Some(fork_remote_default)) =
        remote_default_branch_from_url_with_timeout(&view.origin_url, fork_ssh_command, timeout)
        && view.default_branch != fork_remote_default
    {
        view.default_branch = fork_remote_default;
        write_repo_view_metadata(view)?;
        changed = true;
    }

    if update {
        let target_branch = canon_default
            .as_deref()
            .unwrap_or(view.default_branch.as_str());
        if let Some(canon_oid) = canonical_default_branch_oid(&view.canonical_path, target_branch)?
        {
            let fork_default = view.default_branch.clone();
            let fork_local_ref = format!("{}/heads/{fork_default}", view.refs_prefix);
            if !git_dir_ref_exists(&view.canonical_path, &fork_local_ref)? {
                git_dir_update_ref(&view.canonical_path, &fork_local_ref, &canon_oid)?;
                changed = true;
            } else {
                let fork_oid = git_dir_output(
                    &view.canonical_path,
                    ["rev-parse", &fork_local_ref],
                    "reading fork default branch commit",
                )?
                .trim()
                .to_string();
                if fork_oid != canon_oid {
                    if git_dir_is_ancestor(&view.canonical_path, &fork_oid, &canon_oid)? {
                        let checked_out = fork_worktrees_on_branch(view, &fork_default)?;
                        if checked_out.is_empty() {
                            git_dir_update_ref(&view.canonical_path, &fork_local_ref, &canon_oid)?;
                            changed = true;
                        } else {
                            let all_clean = checked_out
                                .iter()
                                .all(|wt_path| is_worktree_clean_for_sync(wt_path));
                            if all_clean {
                                for wt_path in &checked_out {
                                    if fast_forward_fork_worktree(
                                        view,
                                        wt_path,
                                        &fork_default,
                                        &fork_oid,
                                        &canon_oid,
                                    )? {
                                        changed = true;
                                    }
                                }
                            } else {
                                warn!(
                                    "skipping default-branch fast-forward for fork {} because a worktree on {} has uncommitted changes",
                                    view.locator.key(),
                                    fork_default
                                );
                            }
                        }
                    } else {
                        debug!(
                            "fork {} default branch {} ({}) has diverged from canonical {} ({}); skipping fast-forward",
                            view.locator.key(),
                            fork_default,
                            fork_oid,
                            target_branch,
                            canon_oid
                        );
                    }
                }
            }
        }
    }

    Ok(changed)
}

fn remote_default_branch_from_url(url: &str, ssh_command: Option<&str>) -> Result<Option<String>> {
    remote_default_branch_from_url_with_timeout(url, ssh_command, None)
}

fn remote_default_branch_from_url_with_timeout(
    url: &str,
    ssh_command: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Option<String>> {
    let mut command = Command::new("git");
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .env_remove("GIT_NAMESPACE");
    set_git_ssh_command(&mut command, ssh_command);
    command.args(["ls-remote", "--symref", url, "HEAD"]);
    let output = if let Some(timeout) = timeout {
        command_output_with_timeout(
            command,
            &format!("reading remote default branch for {url}"),
            timeout,
            BACKGROUND_FETCH_TERM_GRACE,
        )?
    } else {
        command
            .output()
            .with_context(|| format!("reading remote default branch for {url}"))?
    };
    if !output.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8(output.stdout).context("git ls-remote output is not UTF-8")?;
    Ok(stdout.lines().find_map(|line| {
        let rest = line.strip_prefix("ref: refs/heads/")?;
        let (branch, head) = rest.split_once('\t')?;
        (head == "HEAD").then(|| branch.to_string())
    }))
}

fn command_output_with_timeout(
    mut command: Command,
    label: &str,
    timeout: Duration,
    grace: Duration,
) -> Result<std::process::Output> {
    const POLL: Duration = Duration::from_millis(100);
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {label}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        if child
            .try_wait()
            .with_context(|| format!("waiting for {label}"))?
            .is_some()
        {
            return child
                .wait_with_output()
                .with_context(|| format!("collecting output for {label}"));
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            unsafe {
                libc::killpg(child.id() as libc::pid_t, libc::SIGTERM);
            }
            let grace_deadline = Instant::now() + grace;
            while Instant::now() < grace_deadline {
                if child.try_wait()?.is_some() {
                    bail!("{label} timed out after {}s", timeout.as_secs());
                }
                thread::sleep(POLL);
            }
            #[cfg(unix)]
            unsafe {
                libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            bail!("{label} timed out after {}s", timeout.as_secs());
        }
        thread::sleep(POLL);
    }
}

fn repo_context(config: &Config, db: &Store, dir: Option<&Path>) -> Result<RepoContext> {
    let dir = match dir {
        Some(dir) => dir.to_path_buf(),
        None => env::current_dir().context("reading current directory")?,
    };
    let dir = if dir.exists() {
        comparable_path(&dir)
    } else {
        dir
    };
    if let Some(view) = read_repo_view_metadata(&dir)? {
        return Ok(RepoContext::View(view));
    }
    if let Some(repo) = db.repo_by_path(&dir)? {
        return Ok(RepoContext::Managed(repo));
    }
    if path_is_under(&dir, &config.clone_root)
        && let Some(locator) = repo_locator_from_origin(&dir)?
        && let Some(repo) = db.find_repo(&locator.key())?
    {
        return Ok(RepoContext::Managed(ManagedRepoRecord {
            id: repo.id,
            current: repo.current,
            path: dir,
        }));
    }
    if !path_is_under(&dir, &config.clone_root)
        && let Some(clone_path) = clone_path_for_worktree(config, &dir)?
    {
        return repo_context(config, db, Some(&clone_path));
    }
    bail!(
        "could not resolve repo context for {}; pass --dir pointing at a managed repo, repo-manager view, or one of their worktrees",
        dir.display()
    )
}

/// The clone-root entry a development worktree belongs to. A worktree at
/// `<dev-worktree-root>/<locator>/<name>` belongs to `<clone-root>/<locator>`,
/// which is a fork or mirror view rather than the canonical repository whose
/// Git directory the worktree shares. Any other worktree belongs to the
/// clone-root repository that holds its Git directory.
fn clone_path_for_worktree(config: &Config, dir: &Path) -> Result<Option<PathBuf>> {
    let Some(toplevel) = git_output_optional(
        dir,
        ["rev-parse", "--show-toplevel"],
        "finding worktree root",
    )?
    else {
        return Ok(None);
    };
    let toplevel = comparable_path(Path::new(toplevel.trim()));
    if let Ok(relative) = toplevel.strip_prefix(comparable_path(&config.dev_worktree_root))
        && let Some(locator_dir) = relative.parent()
        && !locator_dir.as_os_str().is_empty()
    {
        let clone_path = config.clone_root.join(locator_dir);
        if clone_path.exists() {
            return Ok(Some(clone_path));
        }
    }
    let Some(common_dir) = git_output_optional(
        dir,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "finding worktree Git directory",
    )?
    else {
        return Ok(None);
    };
    let common_dir = PathBuf::from(common_dir.trim());
    Ok(path_is_under(&common_dir, &config.clone_root).then_some(common_dir))
}

fn refs_gc(
    config: &Config,
    db: &Store,
    output: &Output,
    dir: Option<&Path>,
    args: RefsGcArgs,
) -> Result<()> {
    let context = repo_context(config, db, dir)?;
    let path = match &context {
        RepoContext::Managed(repo) => repo.path.as_path(),
        RepoContext::View(view) => view.canonical_path.as_path(),
    };
    let result = gc_tmp_refs(path, &args)?;
    output_ref_gc(output, &result)
}

fn gc_tmp_refs(path: &Path, args: &RefsGcArgs) -> Result<RefGcResult> {
    let refs = git_output(
        path,
        [
            "for-each-ref",
            "--format=%(refname) %(objectname) %(creatordate:unix)",
            "refs/tmp",
        ],
        "listing temporary refs",
    )?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("reading current time")?
        .as_secs();
    let mut deleted = Vec::new();
    let mut retained = Vec::new();

    for line in refs.lines().filter(|line| !line.trim().is_empty()) {
        let mut fields = line.split_whitespace();
        let name = fields
            .next()
            .with_context(|| format!("parsing temporary ref listing: {line:?}"))?;
        let object = fields
            .next()
            .with_context(|| format!("parsing temporary ref listing: {line:?}"))?;
        let created_at = fields.next().and_then(|value| value.parse::<u64>().ok());

        let Some(created_at) = created_at else {
            retained.push(RefGcRetained {
                name: name.to_string(),
                reason: "missing target timestamp".to_string(),
            });
            continue;
        };
        let age = now.saturating_sub(created_at);
        if age < args.grace_period_seconds {
            retained.push(RefGcRetained {
                name: name.to_string(),
                reason: format!("younger than {} seconds", args.grace_period_seconds),
            });
            continue;
        }

        let stable_refs = git_output(
            path,
            ["for-each-ref", "--contains", object, "--format=%(refname)"],
            "checking temporary ref reachability",
        )?;
        let reachable = stable_refs
            .lines()
            .any(|refname| !refname.starts_with("refs/tmp/"));
        if !reachable && !args.prune_unreachable {
            retained.push(RefGcRetained {
                name: name.to_string(),
                reason: "target is not reachable from a stable ref".to_string(),
            });
            continue;
        }

        if !args.dry_run {
            delete_git_ref(path, name, object)?;
        }
        deleted.push(name.to_string());
    }

    Ok(RefGcResult {
        action: "refs-gc",
        path: path.to_path_buf(),
        grace_period_seconds: args.grace_period_seconds,
        dry_run: args.dry_run,
        prune_unreachable: args.prune_unreachable,
        deleted,
        retained,
    })
}

fn delete_git_ref(cwd: &Path, refname: &str, expected: &str) -> Result<()> {
    let status = git_command(cwd)
        .args(["update-ref", "-d", refname, expected])
        .status()
        .with_context(|| format!("deleting Git ref {refname} in {}", cwd.display()))?;
    if !status.success() {
        bail!("deleting Git ref {refname} failed with status {status}");
    }
    Ok(())
}

fn fetch_repo(
    config: &Config,
    db: &Store,
    output: &Output,
    dir: Option<&Path>,
    args: FetchArgs,
) -> Result<()> {
    let context = repo_context(config, db, dir)?;
    match context {
        RepoContext::View(mut view) => {
            let _ =
                migrate_repo_view_to_git_namespace(&mut view, config.keep_default_branch_updated)?;
            let ssh_command = identity_ssh_command(&config.identities, &view.locator)?;
            fetch_repo_view(&view, &args.remote, ssh_command.as_deref())?;
            if view.relationship == "fork" {
                let _ = fetch_remote_updating_refs(&view.canonical_path, "origin", None);
                let _ = refresh_canonical_origin_head(&view.canonical_path, None);
                let _ = sync_fork_default_branch(
                    &mut view,
                    config.keep_default_branch_updated,
                    config.keep_default_branches_aligned,
                    ssh_command.as_deref(),
                    None,
                )?;
            }
            ensure_repo_view_default_branch(&view)?;
            output_fetch(
                output,
                &FetchResult {
                    action: "fetch",
                    locator: view.locator,
                    path: view.path,
                    remote: args.remote,
                    refs_prefix: Some(view.refs_prefix),
                },
            )
        }
        RepoContext::Managed(repo) => {
            fetch_remote_updating_refs(&repo.path, &args.remote, None)?;
            if args.remote == "origin" {
                let _ = refresh_canonical_origin_head(&repo.path, None);
            }
            output_fetch(
                output,
                &FetchResult {
                    action: "fetch",
                    locator: repo.current,
                    path: repo.path,
                    remote: args.remote,
                    refs_prefix: None,
                },
            )
        }
    }
}

fn branch_repo(
    config: &Config,
    db: &Store,
    output: &Output,
    dir: Option<&Path>,
    args: BranchArgs,
) -> Result<()> {
    let context = repo_context(config, db, dir)?;
    match context {
        RepoContext::View(view) => branch_repo_view(output, &view, args),
        RepoContext::Managed(repo) => branch_managed(output, &repo, args),
    }
}

fn branch_repo_view(output: &Output, view: &RepoViewMetadata, args: BranchArgs) -> Result<()> {
    let created = if let Some(branch) = args.branch {
        let start_ref = resolve_repo_view_start_ref(view, args.start_point.as_deref())?;
        let target = git_dir_output(
            &view.canonical_path,
            ["rev-parse", &start_ref],
            "resolving branch start point",
        )?;
        let branch_ref = format!("{}/heads/{branch}", view.refs_prefix);
        git_dir_update_ref(&view.canonical_path, &branch_ref, target.trim())?;
        Some(branch)
    } else {
        None
    };
    let branches = repo_view_branches(view)?;
    output_branch(
        output,
        &BranchResult {
            action: "branch",
            locator: view.locator.clone(),
            path: view.path.clone(),
            refs_prefix: Some(view.refs_prefix.clone()),
            branches,
            created,
        },
    )
}

fn branch_managed(output: &Output, repo: &ManagedRepoRecord, args: BranchArgs) -> Result<()> {
    let created = if let Some(branch) = args.branch {
        let mut command = git_command(&repo.path);
        command.arg("branch").arg(&branch);
        if let Some(start_point) = args.start_point {
            command.arg(start_point);
        }
        let status = command
            .status()
            .with_context(|| format!("creating branch in {}", repo.path.display()))?;
        if !status.success() {
            bail!("git branch failed with status {status}");
        }
        Some(branch)
    } else {
        None
    };
    let branches = git_lines(
        &repo.path,
        ["branch", "--list", "--format=%(refname:short)"],
        "listing branches",
    )?;
    output_branch(
        output,
        &BranchResult {
            action: "branch",
            locator: repo.current.clone(),
            path: repo.path.clone(),
            refs_prefix: None,
            branches,
            created,
        },
    )
}

fn repo_view_branches(view: &RepoViewMetadata) -> Result<Vec<String>> {
    let prefix = format!("{}/heads", view.refs_prefix);
    let output = git_dir_output(
        &view.canonical_path,
        ["for-each-ref", "--format=%(refname)", &prefix],
        "listing repo view branches",
    )?;
    Ok(output
        .lines()
        .filter_map(|line| line.strip_prefix(&(prefix.clone() + "/")))
        .map(str::to_string)
        .collect())
}

fn resolve_repo_view_start_ref(
    view: &RepoViewMetadata,
    start_point: Option<&str>,
) -> Result<String> {
    let candidates = match start_point {
        Some(start_point) => {
            let mut candidates = vec![format!("{}/heads/{start_point}", view.refs_prefix)];
            if let Some(branch) = start_point.strip_prefix("fork/") {
                candidates.push(format!("{}/remotes/fork/{branch}", view.refs_prefix));
            } else if let Some(branch) = start_point.strip_prefix("origin/") {
                candidates.push(format!("{}/remotes/fork/{branch}", view.refs_prefix));
                candidates.push(format!("{}/remotes/origin/{branch}", view.refs_prefix));
            } else {
                candidates.push(format!("{}/remotes/fork/{start_point}", view.refs_prefix));
                candidates.push(format!("{}/remotes/origin/{start_point}", view.refs_prefix));
            }
            candidates.push(start_point.to_string());
            candidates
        }
        None => vec![
            format!("{}/heads/{}", view.refs_prefix, view.default_branch),
            format!("{}/remotes/fork/{}", view.refs_prefix, view.default_branch),
            format!(
                "{}/remotes/origin/{}",
                view.refs_prefix, view.default_branch
            ),
        ],
    };
    for candidate in candidates {
        if git_dir_command(&view.canonical_path)
            .args(["rev-parse", "--verify", &candidate])
            .output()
            .with_context(|| format!("checking start point {candidate}"))?
            .status
            .success()
        {
            return Ok(candidate);
        }
    }
    bail!("could not resolve repo view start point")
}

fn dump_check(config: &Config, db: &Store) -> Result<()> {
    print_json(&check_dump_report(config, db)?)
}

fn check_dump_report(config: &Config, db: &Store) -> Result<CheckDump> {
    let background_fetch = db.background_fetch_state_by_repo_id()?;
    let current_repos = managed_repository_dumps(config, db)?;
    let mut tracked_by_path = HashMap::new();
    let mut tracked_repositories = Vec::new();

    for repo in &current_repos {
        let view = read_repo_view_metadata(&repo.path)?;
        tracked_by_path.insert(
            comparable_path(&repo.path),
            GitDirectoryLink {
                id: Some(repo.id.clone()),
                repository: Some(GitDirectoryRepositoryLink {
                    id: repo.id.clone(),
                    repo_type: repo.repo_type.clone(),
                    locator: repo.locator.clone(),
                    namespace: view.as_ref().map(|view| view.refs_prefix.clone()),
                    worktree_source: view
                        .map(|view| view.canonical_path)
                        .unwrap_or_else(|| repo.path.clone()),
                }),
            },
        );
    }

    for repo in current_repos {
        let exists = repo.path.exists();
        let checkout_kind = if exists {
            git_directory_kind(&repo.path).unwrap_or_else(|_| "unknown".to_string())
        } else {
            "missing".to_string()
        };
        let fork_policy = if exists && repo.repo_type == "fork" {
            read_repo_view_metadata(&repo.path)
                .ok()
                .flatten()
                .map(|view| ForkPolicyDump {
                    default_branch: view.default_branch.clone(),
                    keep_default_branch_updated: view
                        .keep_default_branch_updated
                        .unwrap_or(config.keep_default_branch_updated),
                    keep_default_branches_aligned: view
                        .keep_default_branches_aligned
                        .unwrap_or(config.keep_default_branches_aligned),
                })
        } else {
            None
        };
        tracked_repositories.push(TrackedRepositoryDump {
            id: repo.id,
            repo_type: repo.repo_type,
            fork_depth: repo.fork_depth,
            locator: repo.locator,
            path: repo.path,
            exists,
            checkout_kind,
            parent: repo.parent,
            canonical: repo.canonical,
            dependents: repo.dependents,
            background_fetch: background_fetch.get(&repo.db_id).cloned(),
            fork_policy,
        });
    }

    let linked_worktree_links = linked_worktree_directory_links(config, &tracked_by_path)?;
    let mut git_directory_paths = discover_git_repositories(&config.clone_root)?;
    git_directory_paths.extend(discover_git_repositories(&config.dev_worktree_root)?);
    git_directory_paths.extend(linked_worktree_links.keys().cloned());
    git_directory_paths.sort();
    git_directory_paths.dedup_by(|left, right| comparable_path(left) == comparable_path(right));

    let git_directories = git_directory_paths
        .into_iter()
        .map(|path| git_directory_dump(config, path, &tracked_by_path, &linked_worktree_links))
        .collect::<Result<Vec<_>>>()?;
    Ok(CheckDump {
        action: "check-dump",
        generated_at_epoch_seconds: epoch_seconds()?,
        roots: CheckDumpRoots {
            clone_root: config.clone_root.clone(),
            dev_worktree_root: config.dev_worktree_root.clone(),
        },
        tracked_repositories,
        git_directories,
    })
}

fn linked_worktree_directory_links(
    config: &Config,
    tracked_by_path: &HashMap<PathBuf, GitDirectoryLink>,
) -> Result<HashMap<PathBuf, GitDirectoryLink>> {
    let mut candidates_by_source: HashMap<PathBuf, Vec<GitDirectoryRepositoryLink>> =
        HashMap::new();
    for link in tracked_by_path.values() {
        let Some(repository) = &link.repository else {
            continue;
        };
        let candidates = candidates_by_source
            .entry(comparable_path(&repository.worktree_source))
            .or_default();
        if !candidates
            .iter()
            .any(|candidate| candidate.id == repository.id)
        {
            candidates.push(repository.clone());
        }
    }

    let mut links = HashMap::new();
    for (source, mut candidates) in candidates_by_source {
        if !source.exists() {
            continue;
        }
        let Ok(worktrees) = linked_worktree_paths(&source) else {
            continue;
        };
        candidates.sort_by(|left, right| left.id.cmp(&right.id));
        for worktree_path in worktrees {
            let path = comparable_path(&worktree_path);
            if tracked_by_path.contains_key(&path) {
                continue;
            }
            let repository = worktree_repository_link(config, &path, &candidates)?;
            links.insert(
                path,
                GitDirectoryLink {
                    id: None,
                    repository,
                },
            );
        }
    }
    Ok(links)
}

fn worktree_repository_link(
    config: &Config,
    worktree_path: &Path,
    candidates: &[GitDirectoryRepositoryLink],
) -> Result<Option<GitDirectoryRepositoryLink>> {
    let head = git_output_optional(
        worktree_path,
        ["symbolic-ref", "--quiet", "HEAD"],
        "reading linked worktree HEAD",
    )?;
    if let Some(head) = head {
        let head = head.trim();
        if let Some(repository) = candidates
            .iter()
            .filter_map(|candidate| {
                candidate.namespace.as_deref().and_then(|namespace| {
                    head.starts_with(&format!("{namespace}/heads/"))
                        .then_some((namespace.len(), candidate))
                })
            })
            .max_by_key(|(namespace_len, _)| *namespace_len)
            .map(|(_, candidate)| candidate)
        {
            return Ok(Some(repository.clone()));
        }
    }

    if let Some(repository) = candidates
        .iter()
        .filter_map(|candidate| {
            let root = locator_path(&config.dev_worktree_root, &candidate.locator);
            path_is_under(worktree_path, &root).then_some((root.components().count(), candidate))
        })
        .max_by_key(|(component_count, _)| *component_count)
        .map(|(_, candidate)| candidate)
    {
        return Ok(Some(repository.clone()));
    }

    Ok(candidates
        .iter()
        .find(|candidate| candidate.repo_type == "canonical")
        .or_else(|| candidates.first())
        .cloned())
}

fn git_directory_dump(
    config: &Config,
    path: PathBuf,
    tracked_by_path: &HashMap<PathBuf, GitDirectoryLink>,
    linked_worktree_links: &HashMap<PathBuf, GitDirectoryLink>,
) -> Result<GitDirectoryDump> {
    let comparable = comparable_path(&path);
    let link = tracked_by_path
        .get(&comparable)
        .or_else(|| linked_worktree_links.get(&comparable));
    let view = read_repo_view_metadata(&path)?;
    let locator = match (link.and_then(|link| link.repository.as_ref()), &view) {
        (Some(repository), _) => Some(repository.locator.clone()),
        (None, Some(view)) => Some(view.locator.clone()),
        (None, None) => repo_locator_from_origin(&path)?,
    };
    let (kind, error) = match git_directory_kind(&path) {
        Ok(kind) => (Some(kind), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let repository = link.and_then(|link| link.repository.as_ref());
    Ok(GitDirectoryDump {
        id: link.and_then(|link| link.id.clone()).or_else(|| {
            path_is_under(&path, &config.root).then(|| repository_path_id(config, &path))
        }),
        path,
        kind,
        repository: repository.map(|repo| repo.id.clone()),
        repository_type: repository.map(|repo| repo.repo_type.clone()),
        namespace: repository.and_then(|repo| repo.namespace.clone()),
        locator,
        error,
    })
}

fn git_directory_kind(path: &Path) -> Result<String> {
    if read_repo_view_metadata(path)?.is_some() {
        return Ok("repo-manager-view".to_string());
    }
    if is_bare_repository(path)? {
        return Ok("bare".to_string());
    }
    if is_git_worktree(path)? {
        return Ok("worktree".to_string());
    }
    Ok("non-bare".to_string())
}

fn is_git_worktree(path: &Path) -> Result<bool> {
    if !path.join(".git").is_file() {
        return Ok(false);
    }
    let git_dir = git_dir(path)?;
    let common_dir = git_common_dir(path)?;
    Ok(comparable_path(&git_dir) != comparable_path(&common_dir))
}

fn managed_repository_dumps(config: &Config, db: &Store) -> Result<Vec<ManagedRepositoryDump>> {
    let repos = db.current_repos()?;
    let relationships = db.shared_git_dir_relationships()?;
    let summaries = relationship_summaries(&relationships)?;
    let mut dependents_by_parent: HashMap<i64, Vec<&SharedGitDirRelationship>> = HashMap::new();
    for relationship in &relationships {
        dependents_by_parent
            .entry(relationship.controlling_repo_id)
            .or_default()
            .push(relationship);
    }

    Ok(repos
        .into_iter()
        .map(|repo| {
            let summary = summaries.get(&repo.id);
            let parent = summary.map(|summary| {
                relationship_endpoint(
                    config,
                    summary.parent_locator.clone(),
                    summary.parent_path.clone(),
                    summary.relationship.clone(),
                )
            });
            let canonical = summary.map(|summary| {
                relationship_endpoint(
                    config,
                    summary.canonical_locator.clone(),
                    summary.canonical_path.clone(),
                    summary.relationship.clone(),
                )
            });
            let repo_type = summary
                .map(|summary| summary.relationship.clone())
                .unwrap_or_else(|| "canonical".to_string());
            let dependents = dependents_by_parent
                .get(&repo.id)
                .into_iter()
                .flat_map(|relationships| relationships.iter())
                .map(|relationship| {
                    relationship_endpoint(
                        config,
                        relationship.dependent_locator.clone(),
                        relationship.dependent_path.clone(),
                        relationship.relationship.clone(),
                    )
                })
                .collect();
            ManagedRepositoryDump {
                id: repository_path_id(config, &repo.path),
                db_id: repo.id,
                repo_type,
                fork_depth: summary.map(|summary| summary.depth).unwrap_or(0),
                locator: repo.current,
                checkout_kind: if repo.path.exists() {
                    git_directory_kind(&repo.path).unwrap_or_else(|_| "unknown".to_string())
                } else {
                    "missing".to_string()
                },
                path: repo.path,
                parent,
                canonical,
                dependents,
            }
        })
        .collect())
}

fn relationship_summaries(
    relationships: &[SharedGitDirRelationship],
) -> Result<HashMap<i64, RepositoryRelationshipSummary>> {
    let mut direct_by_dependent = HashMap::new();
    for relationship in relationships {
        if direct_by_dependent
            .insert(relationship.dependent_repo_id, relationship)
            .is_some()
        {
            bail!(
                "repository has multiple fork/mirror parents: {}",
                relationship.dependent_locator.key()
            );
        }
    }

    let mut summaries = HashMap::new();
    for relationship in relationships {
        let mut seen = HashSet::new();
        seen.insert(relationship.dependent_repo_id);
        let mut depth = 1;
        let mut canonical_repo_id = relationship.controlling_repo_id;
        let mut canonical_locator = relationship.controlling_locator.clone();
        let mut canonical_path = relationship.controlling_path.clone();

        while let Some(parent_relationship) = direct_by_dependent.get(&canonical_repo_id) {
            if !seen.insert(canonical_repo_id) {
                bail!(
                    "fork/mirror relationship cycle involving {}",
                    parent_relationship.dependent_locator.key()
                );
            }
            depth += 1;
            canonical_repo_id = parent_relationship.controlling_repo_id;
            canonical_locator = parent_relationship.controlling_locator.clone();
            canonical_path = parent_relationship.controlling_path.clone();
        }

        summaries.insert(
            relationship.dependent_repo_id,
            RepositoryRelationshipSummary {
                relationship: relationship.relationship.clone(),
                parent_locator: relationship.controlling_locator.clone(),
                parent_path: relationship.controlling_path.clone(),
                canonical_repo_id,
                canonical_locator,
                canonical_path,
                depth,
            },
        );
    }
    Ok(summaries)
}

fn relationship_endpoint(
    config: &Config,
    locator: Locator,
    path: PathBuf,
    relationship: String,
) -> RepositoryRelationEndpoint {
    RepositoryRelationEndpoint {
        id: repository_path_id(config, &path),
        locator,
        path,
        relationship,
    }
}

fn repository_path_id(config: &Config, path: &Path) -> String {
    path.strip_prefix(&config.root)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn managed_repo_by_path_id(
    config: &Config,
    db: &Store,
    repo_path: &Path,
) -> Result<ManagedRepoRecord> {
    let expected_path = if repo_path.is_absolute() {
        repo_path.to_path_buf()
    } else {
        config.root.join(repo_path)
    };
    db.current_repos()?
        .into_iter()
        .find(|repo| comparable_path(&repo.path) == comparable_path(&expected_path))
        .ok_or_else(|| anyhow!("unknown managed repository path: {}", repo_path.display()))
}

fn repos_set_fork_policy(
    config: &Config,
    db: &Store,
    output: &Output,
    args: RepoSetForkPolicyArgs,
) -> Result<()> {
    if args.keep_default_branch_updated.is_none() && args.keep_default_branches_aligned.is_none() {
        bail!(
            "specify at least one of --keep-default-branch-updated or --keep-default-branches-aligned"
        );
    }
    let repo = managed_repo_by_path_id(config, db, &args.repo_path)?;
    let Some(mut view) = read_repo_view_metadata(&repo.path)? else {
        bail!(
            "repository {} is not a fork view; fork policy applies only to fork views",
            repo.path.display()
        );
    };
    if view.relationship != "fork" {
        bail!(
            "repository {} has relationship `{}`, not `fork`",
            repo.path.display(),
            view.relationship
        );
    }
    if let Some(val) = args.keep_default_branch_updated {
        view.keep_default_branch_updated = val.to_override();
    }
    if let Some(val) = args.keep_default_branches_aligned {
        view.keep_default_branches_aligned = val.to_override();
    }
    write_repo_view_metadata(&view)?;

    let effective_update = view
        .keep_default_branch_updated
        .unwrap_or(config.keep_default_branch_updated);
    let effective_align = view
        .keep_default_branches_aligned
        .unwrap_or(config.keep_default_branches_aligned);
    let use_local_ns = git_supports_local_namespace_config();
    let canonical_default = canonical_default_branch_local(&view.canonical_path);
    for wt_path in fork_worktrees_on_branch(&view, &view.default_branch)? {
        let wt_uses_local_ns = use_local_ns && worktree_configured_namespace(&wt_path).is_some();
        let _ = configure_repo_view_worktree_remote_for_branch(
            &view,
            &wt_path,
            &view.default_branch,
            wt_uses_local_ns,
            effective_update,
            canonical_default.as_deref(),
        );
    }

    let result = RepoForkPolicyResult {
        action: "repos-set-fork-policy",
        id: repository_path_id(config, &repo.path),
        locator: view.locator,
        path: view.path,
        default_branch: view.default_branch,
        keep_default_branch_updated: effective_update,
        keep_default_branches_aligned: effective_align,
        keep_default_branch_updated_override: view.keep_default_branch_updated,
        keep_default_branches_aligned_override: view.keep_default_branches_aligned,
    };
    if output.json {
        return print_json(&result);
    }
    println!(
        "updated fork policy for {}: keep-default-branch-updated={}, keep-default-branches-aligned={} (default branch: {})",
        result.id,
        result.keep_default_branch_updated,
        result.keep_default_branches_aligned,
        result.default_branch
    );
    Ok(())
}

fn repos_set_type(
    config: &Config,
    db: &Store,
    output: &Output,
    args: RepoSetTypeArgs,
) -> Result<()> {
    let repo_type = args.repo_type.trim().to_ascii_lowercase();
    if !matches!(repo_type.as_str(), "canonical" | "fork" | "mirror") {
        bail!(
            "invalid repository type: {}; expected canonical, fork, or mirror",
            args.repo_type
        );
    }
    let repo = managed_repo_by_path_id(config, db, &args.repo_path)?;
    let before = managed_repository_dumps(config, db)?
        .into_iter()
        .find(|entry| comparable_path(&entry.path) == comparable_path(&repo.path))
        .ok_or_else(|| anyhow!("managed repository disappeared while changing type"))?;
    db.ensure_no_dependents(repo.id)?;

    let shared_git_dir = match repo_type.as_str() {
        "canonical" => {
            if read_repo_view_metadata(&repo.path)?.is_some() {
                bail!(
                    "cannot mark repo-manager namespace view as canonical without a canonical checkout: {}",
                    repo.path.display()
                );
            }
            if args.canonical.is_some() {
                bail!("--canonical is only valid when setting type to fork or mirror");
            }
            ensure_sole_canonical(db, &[repo.id], repo.id, repo.id)?;
            db.clear_dependent_relationships(repo.id)?;
            db.mark_canonical(repo.id)?;
            None
        }
        "fork" | "mirror" => {
            let canonical_ref = args.canonical.as_deref().ok_or_else(|| {
                anyhow!("--canonical is required when setting type to {repo_type}")
            })?;
            let parent = ensure_type_change_parent(config, db, canonical_ref)?;
            if parent.parent.id == repo.id {
                bail!("repository cannot be its own parent repository");
            }
            if parent.storage.id == repo.id {
                bail!("repository cannot depend on one of its own descendants");
            }
            ensure_sole_canonical(
                db,
                &[repo.id, parent.storage.id],
                parent.storage.id,
                repo.id,
            )?;
            db.clear_dependent_relationships(repo.id)?;
            db.unmark_canonical(repo.id)?;
            db.mark_canonical(parent.storage.id)?;
            let resolution = materialize_related_view(
                db,
                &repo.current,
                &repo.path,
                &parent.storage.current,
                &parent.storage.path,
                &repo_type,
                &config.identities,
            )?;
            if parent.parent.id != parent.storage.id {
                let repo_id = db.upsert_repo(
                    &repo.current,
                    &repo.path,
                    Some(&parent.storage.current.key()),
                )?;
                db.clear_dependent_relationships(repo_id)?;
                db.record_dependent_relationship(repo_id, parent.parent.id, &repo_type)?;
            }
            Some(resolution)
        }
        _ => unreachable!(),
    };

    let after_repo = managed_repo_by_path_id(config, db, &args.repo_path).or_else(|_| {
        db.repo_by_id(repo.id)?
            .ok_or_else(|| anyhow!("repository disappeared"))
    })?;
    let after = managed_repository_dumps(config, db)?
        .into_iter()
        .find(|entry| comparable_path(&entry.path) == comparable_path(&after_repo.path))
        .ok_or_else(|| anyhow!("managed repository disappeared after changing type"))?;
    let result = RepoTypeChangeResult {
        action: "repo-set-type",
        id: after.id.clone(),
        previous_type: before.repo_type,
        new_type: after.repo_type.clone(),
        repository: after,
        shared_git_dir,
    };
    output_repo_type_change(output, &result)
}

/// Refuse to make `canonical_id` the canonical repository of the related
/// set containing `members` while a different repository already is one,
/// ignoring `subject_id`, whose own role is being changed.
fn ensure_sole_canonical(
    db: &Store,
    members: &[i64],
    canonical_id: i64,
    subject_id: i64,
) -> Result<()> {
    let set = db.related_set(members)?;
    if let Some(other) = db
        .canonical_repos_in(&set)?
        .into_iter()
        .find(|repo_id| *repo_id != canonical_id && *repo_id != subject_id)
    {
        let other = db
            .repo_by_id(other)?
            .map_or_else(|| format!("repository {other}"), |repo| repo.current.key());
        bail!(
            "{other} is already the canonical repository of this related set; a related set has exactly one canonical repository"
        );
    }
    Ok(())
}

fn ensure_type_change_parent(
    config: &Config,
    db: &Store,
    parent_ref: &str,
) -> Result<RelationshipParent> {
    if let Ok(repo) = managed_repo_by_path_id(config, db, Path::new(parent_ref)) {
        return resolve_relationship_parent_storage(db, repo);
    }
    if let Ok(Some(record)) = db.find_repo(parent_ref)
        && let Some(repo) = db.repo_by_id(record.id)?
    {
        return resolve_relationship_parent_storage(db, repo);
    }
    if let Some(path) = existing_path_reference(config, parent_ref) {
        if let Some(view) = read_repo_view_metadata(&path)? {
            let repo_id = db.upsert_repo(
                &view.locator,
                &view.path,
                Some(&view.canonical_locator.key()),
            )?;
            let parent = ManagedRepoRecord {
                id: repo_id,
                current: view.locator,
                path: view.path,
            };
            let storage_id = db.upsert_repo(&view.canonical_locator, &view.canonical_path, None)?;
            let storage = ManagedRepoRecord {
                id: storage_id,
                current: view.canonical_locator,
                path: view.canonical_path,
            };
            ensure_managed_canonical_is_bare(&storage)?;
            return Ok(RelationshipParent { parent, storage });
        }
        if !is_git_repository_path(&path) {
            bail!("parent path is not a Git repository: {}", path.display());
        }
        let locator = repo_locator_from_origin(&path)?.ok_or_else(|| {
            anyhow!(
                "parent path has no locator-compatible origin remote: {}",
                path.display()
            )
        })?;
        let repo_id = db.upsert_repo(&locator, &path, None)?;
        let repo = ManagedRepoRecord {
            id: repo_id,
            current: locator,
            path,
        };
        return resolve_relationship_parent_storage(db, repo);
    }

    let (locator, url) = resolve_remote_reference(parent_ref)?;
    let path = locator_path(&config.clone_root, &locator);
    ensure_canonical_bare_repo(&config.identities, &locator, &path, &url)?;
    let repo_id = db.upsert_repo(&locator, &path, None)?;
    let parent = ManagedRepoRecord {
        id: repo_id,
        current: locator,
        path,
    };
    Ok(RelationshipParent {
        parent: parent.clone(),
        storage: parent,
    })
}

fn resolve_relationship_parent_storage(
    db: &Store,
    parent: ManagedRepoRecord,
) -> Result<RelationshipParent> {
    if let Some(view) = read_repo_view_metadata(&parent.path)? {
        let storage_id = db.upsert_repo(&view.canonical_locator, &view.canonical_path, None)?;
        let storage = ManagedRepoRecord {
            id: storage_id,
            current: view.canonical_locator,
            path: view.canonical_path,
        };
        ensure_managed_canonical_is_bare(&storage)?;
        return Ok(RelationshipParent { parent, storage });
    }

    let summaries = relationship_summaries(&db.shared_git_dir_relationships()?)?;
    if let Some(summary) = summaries.get(&parent.id) {
        let storage = ManagedRepoRecord {
            id: db
                .find_repo(&summary.canonical_locator.key())?
                .map(|record| record.id)
                .unwrap_or(summary.canonical_repo_id),
            current: summary.canonical_locator.clone(),
            path: summary.canonical_path.clone(),
        };
        ensure_managed_canonical_is_bare(&storage)?;
        return Ok(RelationshipParent { parent, storage });
    }

    ensure_managed_canonical_is_bare(&parent)?;
    Ok(RelationshipParent {
        parent: parent.clone(),
        storage: parent,
    })
}

fn existing_path_reference(config: &Config, value: &str) -> Option<PathBuf> {
    let path = Path::new(value);
    if path.is_absolute() {
        return path.exists().then(|| path.to_path_buf());
    }
    let path = config.root.join(path);
    path.exists().then_some(path)
}

fn ensure_managed_canonical_is_bare(repo: &ManagedRepoRecord) -> Result<()> {
    if read_repo_view_metadata(&repo.path)?.is_some() {
        bail!(
            "canonical repository cannot be a repo-manager namespace view: {}",
            repo.path.display()
        );
    }
    if repo.path.exists() && !is_bare_repository(&repo.path)? {
        convert_standalone_checkout_to_bare_repository(&repo.path)?;
    }
    ensure_bare_repository(&repo.path)
}

fn repair_repos(config: &Config, db: &Store, output: &Output, check: bool) -> Result<()> {
    let report = build_repair_report(config, db, check)?;
    output_repair(output, &report)?;
    if check && repair_report_needs_repair(&report) {
        bail!("repo check found repairable issues; run `repo check --repair`");
    }
    Ok(())
}

fn repair_repos_interactive(config: &Config, db: &Store, output: &Output) -> Result<()> {
    let check_report = build_repair_report(config, db, true)?;
    if !repair_report_needs_repair(&check_report) {
        output_repair(output, &check_report)?;
        return Ok(());
    }

    let operations = repair_operations_from_report(&check_report);
    let plan_path = write_repair_plan_file(&operations)?;
    open_repair_plan_in_editor(&plan_path)?;
    let selected = parse_repair_plan_file(&plan_path, &operations)?;
    let _ = fs::remove_file(&plan_path);

    println!(
        "selected {} repair operation(s), skipped {}",
        selected.len(),
        operations.len().saturating_sub(selected.len())
    );
    if selected.is_empty() {
        return Ok(());
    }

    let report = apply_repair_operations(config, db, &operations, &selected)?;
    output_repair(output, &report)
}

#[derive(Debug, Clone)]
struct RepairOperation {
    id: usize,
    summary: String,
    kind: RepairOperationKind,
}

#[derive(Debug, Clone)]
enum RepairOperationKind {
    PruneStale(RepairStalePath),
    ConvertRepositoryFormat(RepairRepositoryFormat),
    TrackUnmanagedCheckout(RepairUntrackedCheckout),
    RepairRelationship(Box<RepairRelationship>),
    ApplyIdentity(RepairIdentity),
    RemoveBackup(RepairBackup),
}

fn repair_operations_from_report(report: &RepairReport) -> Vec<RepairOperation> {
    let mut operations = Vec::new();
    let mut next_id = 1;

    for stale in &report.stale_paths {
        if !matches!(stale.status, RepairStalePathStatus::NeedsPrune) {
            continue;
        }
        operations.push(RepairOperation {
            id: next_id,
            summary: format!("prune stale managed path {}", stale.locator.key()),
            kind: RepairOperationKind::PruneStale(stale.clone()),
        });
        next_id += 1;
    }

    let mut format_groups: BTreeMap<PathBuf, Vec<&RepairRepositoryFormat>> = BTreeMap::new();
    for format in &report.repository_formats {
        if matches!(
            format.status,
            RepairRepositoryFormatStatus::NeedsBareConversion
        ) {
            format_groups
                .entry(format.path.clone())
                .or_default()
                .push(format);
        }
    }
    for (path, formats) in format_groups {
        let Some(first) = formats.first() else {
            continue;
        };
        operations.push(RepairOperation {
            id: next_id,
            summary: format!("convert clone-root repository to bare {}", path.display()),
            kind: RepairOperationKind::ConvertRepositoryFormat((*first).clone()),
        });
        next_id += 1;
    }

    for checkout in &report.untracked_checkouts {
        if !matches!(
            checkout.status,
            RepairUntrackedCheckoutStatus::NeedsTracking
        ) {
            continue;
        }
        let Some(locator) = &checkout.locator else {
            continue;
        };
        operations.push(RepairOperation {
            id: next_id,
            summary: format!("track unmanaged clone-root checkout {}", locator.key()),
            kind: RepairOperationKind::TrackUnmanagedCheckout(checkout.clone()),
        });
        next_id += 1;
    }

    for relationship in &report.relationships {
        if !matches!(relationship.status, RepairStatus::NeedsRepair) {
            continue;
        }
        operations.push(RepairOperation {
            id: next_id,
            summary: format!(
                "repair {} {} -> {}",
                relationship.relationship,
                relationship.dependent_locator.key(),
                relationship.controlling_locator.key()
            ),
            kind: RepairOperationKind::RepairRelationship(Box::new(relationship.clone())),
        });
        next_id += 1;
    }

    for identity in &report.identities {
        if !matches!(identity.status, RepairIdentityStatus::NeedsUpdate) {
            continue;
        }
        operations.push(RepairOperation {
            id: next_id,
            summary: format!("apply identity config to {}", identity.locator.key()),
            kind: RepairOperationKind::ApplyIdentity(identity.clone()),
        });
        next_id += 1;
    }

    for backup in &report.backups {
        if backup.status != RepairBackupStatus::Preserved {
            continue;
        }
        operations.push(RepairOperation {
            id: next_id,
            summary: format!("remove fully preserved backup {}", backup.path.display()),
            kind: RepairOperationKind::RemoveBackup(backup.clone()),
        });
        next_id += 1;
    }

    operations
}

fn write_repair_plan_file(operations: &[RepairOperation]) -> Result<PathBuf> {
    let plan_path = env::temp_dir().join(format!(
        "repo-manager-repair-plan-{}.txt",
        std::process::id()
    ));
    let text = format_repair_plan(operations);
    fs::write(&plan_path, text)
        .with_context(|| format!("writing repair plan {}", plan_path.display()))?;
    Ok(plan_path)
}

fn format_repair_plan(operations: &[RepairOperation]) -> String {
    let mut text = String::new();
    writeln!(text, "# repo-manager repair plan").unwrap();
    writeln!(text, "#").unwrap();
    writeln!(
        text,
        "# Leave `pick` to apply an operation. Change `pick` to `drop`,"
    )
    .unwrap();
    writeln!(
        text,
        "# or delete an operation line, to skip that operation."
    )
    .unwrap();
    writeln!(text, "# Lines beginning with `#` are ignored.").unwrap();
    writeln!(text).unwrap();
    for operation in operations {
        writeln!(text, "pick {} {}", operation.id, operation.summary).unwrap();
    }
    text
}

fn open_repair_plan_in_editor(plan_path: &Path) -> Result<()> {
    let editor = env::var("VISUAL")
        .or_else(|_| env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let mut parts = editor.split_whitespace();
    let program = parts.next().filter(|part| !part.is_empty()).unwrap_or("vi");
    let mut command = Command::new(program);
    command.args(parts);
    command.arg(plan_path);
    let status = command
        .status()
        .with_context(|| format!("opening repair plan with editor `{editor}`"))?;
    if !status.success() {
        bail!("repair plan editor exited with status {status}");
    }
    Ok(())
}

fn parse_repair_plan_file(
    plan_path: &Path,
    operations: &[RepairOperation],
) -> Result<HashSet<usize>> {
    let contents = fs::read_to_string(plan_path)
        .with_context(|| format!("reading edited repair plan {}", plan_path.display()))?;
    parse_repair_plan(&contents, operations)
}

fn parse_repair_plan(contents: &str, operations: &[RepairOperation]) -> Result<HashSet<usize>> {
    let valid_ids = operations
        .iter()
        .map(|operation| operation.id)
        .collect::<HashSet<_>>();
    let mut selected = HashSet::new();
    let mut seen = HashSet::new();
    for (line_idx, line) in contents.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let command = parts
            .next()
            .ok_or_else(|| anyhow!("empty repair plan line {}", line_idx + 1))?;
        let id_text = parts.next().ok_or_else(|| {
            anyhow!(
                "repair plan line {} is missing an operation id",
                line_idx + 1
            )
        })?;
        let id = id_text.parse::<usize>().with_context(|| {
            format!(
                "repair plan line {} has invalid operation id `{id_text}`",
                line_idx + 1
            )
        })?;
        if !valid_ids.contains(&id) {
            bail!(
                "repair plan line {} references unknown operation id {id}",
                line_idx + 1
            );
        }
        if !seen.insert(id) {
            bail!(
                "repair plan line {} repeats operation id {id}",
                line_idx + 1
            );
        }
        match command {
            "pick" | "p" | "apply" => {
                selected.insert(id);
            }
            "drop" | "d" | "skip" | "s" => {}
            _ => bail!(
                "repair plan line {} has unknown command `{command}`; use `pick` or `drop`",
                line_idx + 1
            ),
        }
    }
    Ok(selected)
}

fn apply_repair_operations(
    config: &Config,
    db: &Store,
    operations: &[RepairOperation],
    selected: &HashSet<usize>,
) -> Result<RepairReport> {
    let mut report = RepairReport {
        action: "check",
        check: false,
        repository_formats: Vec::new(),
        stale_paths: Vec::new(),
        untracked_checkouts: Vec::new(),
        relationships: Vec::new(),
        identities: Vec::new(),
        skipped: Vec::new(),
        backups: Vec::new(),
    };

    for operation in operations {
        if !selected.contains(&operation.id) {
            continue;
        }
        match &operation.kind {
            RepairOperationKind::PruneStale(stale) => {
                db.delete_repo(stale.repo_id)?;
                report.stale_paths.push(RepairStalePath {
                    repo_id: stale.repo_id,
                    locator: stale.locator.clone(),
                    path: stale.path.clone(),
                    status: RepairStalePathStatus::Pruned,
                    reasons: vec!["removed stale managed checkout metadata".to_string()],
                    blocking_dependents: Vec::new(),
                });
            }
            RepairOperationKind::ConvertRepositoryFormat(format) => {
                let repo = ManagedRepoRecord {
                    id: format.repo_id,
                    current: format.locator.clone(),
                    path: format.path.clone(),
                };
                report
                    .repository_formats
                    .push(convert_repo_format_to_bare(&repo));
            }
            RepairOperationKind::TrackUnmanagedCheckout(checkout) => {
                if let Some(locator) = &checkout.locator {
                    let repo_id = db.upsert_repo(locator, &checkout.path, None)?;
                    report.untracked_checkouts.push(RepairUntrackedCheckout {
                        locator: Some(locator.clone()),
                        path: checkout.path.clone(),
                        status: RepairUntrackedCheckoutStatus::Tracked,
                        reasons: vec![
                            "recorded previously unmanaged clone-root checkout".to_string(),
                        ],
                    });
                    // A checkout is admitted to the clone root only in the
                    // layout the root requires, so tracking converts it too.
                    if !is_bare_repository(&checkout.path)? {
                        report.repository_formats.push(convert_repo_format_to_bare(
                            &ManagedRepoRecord {
                                id: repo_id,
                                current: locator.clone(),
                                path: checkout.path.clone(),
                            },
                        ));
                    }
                } else {
                    report.untracked_checkouts.push(RepairUntrackedCheckout {
                        locator: None,
                        path: checkout.path.clone(),
                        status: RepairUntrackedCheckoutStatus::Skipped,
                        reasons: vec![
                            "origin remote is missing or is not a parseable repository locator"
                                .to_string(),
                        ],
                    });
                }
            }
            RepairOperationKind::RepairRelationship(relationship) => {
                // The check reports views against their storage root; only a
                // direct fork or mirror of that root is recorded again here.
                let summaries =
                    relationship_summaries(&db.shared_git_dir_relationships()?).unwrap_or_default();
                let depth = db
                    .find_repo(&relationship.dependent_locator.key())?
                    .and_then(|record| summaries.get(&record.id))
                    .map_or(1, |summary| summary.depth);
                let record_relationship =
                    depth == 1 && matches!(relationship.relationship.as_str(), "fork" | "mirror");
                match materialize_view_in_storage(
                    db,
                    &relationship.dependent_locator,
                    &relationship.dependent_path,
                    &relationship.controlling_locator,
                    &relationship.controlling_path,
                    &relationship.relationship,
                    &config.identities,
                    record_relationship,
                ) {
                    Ok(shared_git_dir) => report.relationships.push(RepairRelationship {
                        relationship: relationship.relationship.clone(),
                        dependent_locator: relationship.dependent_locator.clone(),
                        controlling_locator: relationship.controlling_locator.clone(),
                        dependent_path: relationship.dependent_path.clone(),
                        controlling_path: relationship.controlling_path.clone(),
                        status: RepairStatus::Repaired,
                        reasons: relationship.reasons.clone(),
                        shared_git_dir: Some(shared_git_dir),
                    }),
                    Err(error) => report.skipped.push(RepairSkip {
                        relationship: relationship.relationship.clone(),
                        dependent_locator: relationship.dependent_locator.clone(),
                        controlling_locator: relationship.controlling_locator.clone(),
                        reason: error.to_string(),
                    }),
                }
            }
            RepairOperationKind::ApplyIdentity(identity) => {
                report
                    .identities
                    .push(apply_identity_repair(&config.identities, identity));
            }
            RepairOperationKind::RemoveBackup(backup) => {
                report.backups.push(remove_replaced_backup(backup)?);
            }
        }
    }

    Ok(report)
}

/// Name prefix of a checkout moved aside by [`unique_backup_path`].
const REPLACED_BACKUP_PREFIX: &str = ".repo-manager-replaced-";

#[derive(Debug, Clone, Serialize)]
struct RepairBackup {
    path: PathBuf,
    /// The managed path the backup was moved aside from.
    replaced_path: PathBuf,
    /// The repository now holding the backup's contents.
    storage_path: PathBuf,
    refs: usize,
    status: RepairBackupStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RepairBackupStatus {
    /// Everything in the backup is in `storage_path`; it can be removed.
    Preserved,
    Removed,
}

/// Directories under `root` that [`unique_backup_path`] moved a checkout
/// aside to. Repositories, views and aliases are not descended into.
fn find_replaced_backups(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![(root.to_path_buf(), 0_usize)];
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(REPLACED_BACKUP_PREFIX)
            {
                found.push(path);
                continue;
            }
            let opaque = path.join("HEAD").exists()
                || path.join(".git").exists()
                || path.join(REPO_VIEW_METADATA_FILE).exists();
            if depth < 8 && !opaque {
                pending.push((path, depth + 1));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The path `backup` was moved aside from: the sibling named by the leaf
/// in `.repo-manager-replaced-<leaf>-<pid>-<index>`.
fn replaced_path_of_backup(backup: &Path) -> Option<PathBuf> {
    let name = backup
        .file_name()?
        .to_str()?
        .strip_prefix(REPLACED_BACKUP_PREFIX)?;
    let mut parts = name.rsplitn(3, '-');
    let index = parts.next()?;
    let pid = parts.next()?;
    let leaf = parts.next()?;
    (index.parse::<u32>().is_ok() && pid.parse::<u32>().is_ok() && !leaf.is_empty())
        .then(|| backup.with_file_name(leaf))
}

/// The repository that took over what was at `replaced`: the storage of the
/// view now there, the target of a `moved` alias, or the repository itself.
fn backup_storage(replaced: &Path) -> std::result::Result<PathBuf, String> {
    let metadata = fs::symlink_metadata(replaced)
        .map_err(|_| format!("{} no longer exists", replaced.display()))?;
    if metadata.file_type().is_symlink() {
        return fs::canonicalize(replaced)
            .map_err(|error| format!("alias {} is broken: {error}", replaced.display()));
    }
    match read_repo_view_metadata(replaced) {
        Ok(Some(view)) => Ok(view.canonical_path),
        Ok(None) if is_git_repository_path(replaced) => Ok(replaced.to_path_buf()),
        Ok(None) => Err(format!(
            "{} is neither a repository, a view, nor an alias",
            replaced.display()
        )),
        Err(error) => Err(format!("{error:#}")),
    }
}

/// Whether `object` exists in `repo` and, when it is or names a commit,
/// is reachable from one of `repo`'s refs.
fn object_preserved_in(repo: &Path, object: &str) -> Result<bool> {
    let exists = git_command(repo)
        .args(["cat-file", "-e", object])
        .stderr(std::process::Stdio::null())
        .status()
        .with_context(|| format!("looking up {object} in {}", repo.display()))?
        .success();
    if !exists {
        return Ok(false);
    }
    let peeled = git_command(repo)
        .args([
            "rev-parse",
            "-q",
            "--verify",
            &format!("{object}^{{commit}}"),
        ])
        .output()
        .with_context(|| format!("peeling {object} in {}", repo.display()))?;
    if !peeled.status.success() {
        return Ok(true);
    }
    let commit = String::from_utf8_lossy(&peeled.stdout).trim().to_string();
    let unreachable = git_output(
        repo,
        ["rev-list", "-n", "1", commit.as_str(), "--not", "--all"],
        "checking reachability",
    )?;
    Ok(unreachable.trim().is_empty())
}

/// Verify that nothing in `backup` would be lost by deleting it. Returns
/// the backup and every piece of information found missing elsewhere.
fn verify_replaced_backup(backup: &Path) -> Result<(RepairBackup, Vec<String>)> {
    let mut problems = Vec::new();
    let mut report = RepairBackup {
        path: backup.to_path_buf(),
        replaced_path: PathBuf::new(),
        storage_path: PathBuf::new(),
        refs: 0,
        status: RepairBackupStatus::Preserved,
    };
    let Some(replaced) = replaced_path_of_backup(backup) else {
        problems.push("its name does not identify the path it replaced".to_string());
        return Ok((report, problems));
    };
    report.replaced_path = replaced.clone();
    let storage = match backup_storage(&replaced) {
        Ok(storage) => storage,
        Err(problem) => {
            problems.push(problem);
            return Ok((report, problems));
        }
    };
    report.storage_path = storage.clone();
    if !is_git_repository_path(backup) {
        problems.push("it is not a Git repository, so its contents cannot be verified".into());
        return Ok((report, problems));
    }

    let bare = is_bare_repository(backup)?;
    if !bare {
        let status = git_output(
            backup,
            ["status", "--porcelain=v1", "--untracked-files=all"],
            "checking backup cleanliness",
        )?;
        for line in status.lines() {
            problems.push(format!("uncommitted change: {line}"));
        }
    }
    for worktree in linked_worktrees(backup)? {
        problems.push(format!(
            "worktree {} still uses it",
            worktree.path.display()
        ));
    }

    let refs = git_output(
        backup,
        ["for-each-ref", "--format=%(objectname) %(refname)"],
        "listing backup refs",
    )?;
    let mut objects = refs
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(object, refname)| (object.to_string(), refname.to_string()))
        .collect::<Vec<_>>();
    report.refs = objects.len();
    if !bare && let Ok(head) = git_output(backup, ["rev-parse", "-q", "--verify", "HEAD"], "HEAD") {
        objects.push((head.trim().to_string(), "HEAD".to_string()));
    }
    for (object, refname) in objects {
        if !object_preserved_in(&storage, &object)? {
            problems.push(format!(
                "{refname} ({}) is not reachable in {}",
                short_hash(&object),
                storage.display()
            ));
        }
    }
    Ok((report, problems))
}

/// Verify every replaced backup under the clone root, failing with every
/// missing piece of information when any backup is not fully preserved.
fn preserved_replaced_backups(config: &Config) -> Result<Vec<RepairBackup>> {
    let mut preserved = Vec::new();
    let mut message = String::new();
    for path in find_replaced_backups(&config.clone_root)? {
        let (backup, problems) = verify_replaced_backup(&path)?;
        if problems.is_empty() {
            preserved.push(backup);
            continue;
        }
        writeln!(message, "  {}", path.display()).unwrap();
        for problem in problems {
            writeln!(message, "    - {problem}").unwrap();
        }
    }
    if !message.is_empty() {
        bail!(
            "replaced checkout backup(s) hold information that is not in the repository that replaced them:\n{message}Recover what is missing (for example `git -C <repository> fetch <backup> <ref>:<ref>`) or delete the backup by hand; `repo check` stops until then."
        );
    }
    Ok(preserved)
}

/// Re-verify `backup` and delete it; refuses when anything would be lost.
fn remove_replaced_backup(backup: &RepairBackup) -> Result<RepairBackup> {
    let (mut current, problems) = verify_replaced_backup(&backup.path)?;
    if !problems.is_empty() {
        bail!(
            "refusing to remove {}: {}",
            backup.path.display(),
            problems.join("; ")
        );
    }
    fs::remove_dir_all(&backup.path)
        .with_context(|| format!("removing {}", backup.path.display()))?;
    current.status = RepairBackupStatus::Removed;
    Ok(current)
}

fn build_repair_report(config: &Config, db: &Store, check: bool) -> Result<RepairReport> {
    // Hard-fail before anything else when a backup holds lost information.
    let backups = preserved_replaced_backups(config)?;
    let current_repos = db.current_repos()?;
    let mut current_by_locator = HashMap::new();
    let mut current_paths = HashSet::new();
    for repo in &current_repos {
        current_by_locator.insert(repo.current.key(), repo.clone());
        current_paths.insert(comparable_path(&repo.path));
    }

    let mut untracked_checkouts = Vec::new();
    let mut relocated_locator_keys = HashSet::new();
    for checkout_path in discover_git_repositories(&config.clone_root)? {
        if current_paths.contains(&comparable_path(&checkout_path)) {
            continue;
        }
        if backups
            .iter()
            .any(|backup| comparable_path(&backup.path) == comparable_path(&checkout_path))
        {
            continue;
        }

        let Some(locator) = repo_locator_from_origin(&checkout_path)? else {
            untracked_checkouts.push(RepairUntrackedCheckout {
                locator: None,
                path: checkout_path,
                status: RepairUntrackedCheckoutStatus::Skipped,
                reasons: vec![
                    "origin remote is missing or is not a parseable repository locator".to_string(),
                ],
            });
            continue;
        };

        let locator_key = locator.key();
        if let Some(current) = current_by_locator.get(&locator_key) {
            if current.path.exists() {
                untracked_checkouts.push(RepairUntrackedCheckout {
                    locator: Some(locator),
                    path: checkout_path,
                    status: RepairUntrackedCheckoutStatus::Skipped,
                    reasons: vec![format!(
                        "locator is already tracked at existing path {}",
                        current.path.display()
                    )],
                });
                continue;
            }

            relocated_locator_keys.insert(locator_key);
            if check {
                let mut reasons = vec![format!(
                    "matches stale managed locator previously recorded at {}",
                    current.path.display()
                )];
                if !is_bare_repository(&checkout_path)? {
                    reasons.push(NON_BARE_TRACKING_REASON.to_string());
                }
                untracked_checkouts.push(RepairUntrackedCheckout {
                    locator: Some(locator),
                    path: checkout_path,
                    status: RepairUntrackedCheckoutStatus::NeedsTracking,
                    reasons,
                });
            } else {
                db.upsert_repo(&locator, &checkout_path, None)?;
                untracked_checkouts.push(RepairUntrackedCheckout {
                    locator: Some(locator),
                    path: checkout_path,
                    status: RepairUntrackedCheckoutStatus::Tracked,
                    reasons: vec![format!(
                        "updated stale managed locator previously recorded at {}",
                        current.path.display()
                    )],
                });
            }
            continue;
        }

        if check {
            let mut reasons = vec![
                "checkout is under the managed clone root but absent from metadata".to_string(),
            ];
            if !is_bare_repository(&checkout_path)? {
                reasons.push(NON_BARE_TRACKING_REASON.to_string());
            }
            untracked_checkouts.push(RepairUntrackedCheckout {
                locator: Some(locator),
                path: checkout_path,
                status: RepairUntrackedCheckoutStatus::NeedsTracking,
                reasons,
            });
        } else {
            db.upsert_repo(&locator, &checkout_path, None)?;
            untracked_checkouts.push(RepairUntrackedCheckout {
                locator: Some(locator),
                path: checkout_path,
                status: RepairUntrackedCheckoutStatus::Tracked,
                reasons: vec!["recorded previously unmanaged clone-root checkout".to_string()],
            });
        }
    }

    // Checkouts tracked just above are managed now and must meet the same
    // format rules in this pass, not the next one.
    let current_repos = if check {
        current_repos
    } else {
        db.current_repos()?
    };

    let relationship_snapshot = db.shared_git_dir_relationships()?;
    let relationship_dependent_repo_ids = relationship_snapshot
        .iter()
        .map(|relationship| relationship.dependent_repo_id)
        .collect::<HashSet<_>>();
    // Every managed repository under the clone root is a bare repository or a
    // namespace view. A checkout that shares its canonical repository's Git
    // dir is a legacy dependent layout; relationship repair replaces it with a
    // view, so it is not reported twice.
    let mut repository_formats = Vec::new();
    for repo in &current_repos {
        if !repo.path.exists() || !path_is_under(&repo.path, &config.clone_root) {
            continue;
        }
        if read_repo_view_metadata(&repo.path)?.is_some() {
            continue;
        }
        match is_bare_repository(&repo.path) {
            Ok(true) => {}
            Ok(false) => {
                if relationship_dependent_repo_ids.contains(&repo.id)
                    && checkout_uses_shared_git_dir(&repo.path)
                {
                    continue;
                }
                if check {
                    repository_formats.push(bare_conversion_needed(repo));
                } else {
                    repository_formats.push(convert_repo_format_to_bare(repo));
                }
            }
            Err(error) => repository_formats.push(RepairRepositoryFormat {
                repo_id: repo.id,
                locator: repo.current.clone(),
                path: repo.path.clone(),
                status: RepairRepositoryFormatStatus::Skipped,
                reasons: vec![error.to_string()],
            }),
        }
    }

    let identities = identity_repair_entries(&config.identities, &current_repos, check)?;

    let mut stale_paths = Vec::new();
    let mut stale_repo_ids = HashSet::new();
    for repo in current_repos {
        if relocated_locator_keys.contains(&repo.current.key()) {
            continue;
        }
        if !repo.path.exists() {
            stale_repo_ids.insert(repo.id);
            let blocking_dependents = relationship_snapshot
                .iter()
                .filter(|relationship| {
                    relationship.controlling_repo_id == repo.id
                        && relationship.dependent_path.exists()
                })
                .map(|relationship| RepairStaleDependent {
                    relationship: relationship.relationship.clone(),
                    locator: relationship.dependent_locator.clone(),
                    path: relationship.dependent_path.clone(),
                })
                .collect::<Vec<_>>();
            let mut reasons = vec!["recorded checkout path does not exist".to_string()];
            let status = if blocking_dependents.is_empty() {
                if check {
                    RepairStalePathStatus::NeedsPrune
                } else {
                    db.delete_repo(repo.id)?;
                    RepairStalePathStatus::Pruned
                }
            } else {
                for dependent in &blocking_dependents {
                    reasons.push(format!(
                        "stale checkout is canonical for existing {} checkout {}; choose a new canonical before pruning this row",
                        dependent.relationship,
                        dependent.locator.key()
                    ));
                }
                RepairStalePathStatus::Blocked
            };
            stale_paths.push(RepairStalePath {
                repo_id: repo.id,
                locator: repo.current,
                path: repo.path,
                status,
                reasons,
                blocking_dependents,
            });
        }
    }

    let mut relationships = Vec::new();
    let mut skipped = Vec::new();
    let relationship_source = if check {
        relationship_snapshot
    } else {
        db.shared_git_dir_relationships()?
    };
    // A view is stored in its chain's root repository, not in its direct
    // parent when that parent is itself a view: check and repair it there.
    let summaries = relationship_summaries(&relationship_source).unwrap_or_default();
    for mut relationship in relationship_source {
        // Only a direct fork or mirror of its storage is recorded by the
        // repair itself; deeper views and predecessors keep their own rows.
        let mut record_relationship =
            matches!(relationship.relationship.as_str(), "fork" | "mirror");
        if let Some(summary) = summaries.get(&relationship.dependent_repo_id)
            && summary.canonical_repo_id != relationship.controlling_repo_id
        {
            relationship.controlling_repo_id = summary.canonical_repo_id;
            relationship.controlling_locator = summary.canonical_locator.clone();
            relationship.controlling_path = summary.canonical_path.clone();
            record_relationship = false;
        }
        if stale_repo_ids.contains(&relationship.dependent_repo_id)
            || stale_repo_ids.contains(&relationship.controlling_repo_id)
        {
            continue;
        }
        if !relationship.dependent_path.exists() {
            let reason = format!(
                "{} checkout does not exist: {}",
                relationship.relationship,
                relationship.dependent_path.display()
            );
            skipped.push(RepairSkip {
                relationship: relationship.relationship,
                dependent_locator: relationship.dependent_locator,
                controlling_locator: relationship.controlling_locator,
                reason,
            });
            continue;
        }
        if !relationship.controlling_path.exists() {
            skipped.push(RepairSkip {
                relationship: relationship.relationship,
                dependent_locator: relationship.dependent_locator,
                controlling_locator: relationship.controlling_locator,
                reason: format!(
                    "canonical checkout does not exist: {}",
                    relationship.controlling_path.display()
                ),
            });
            continue;
        }

        let repair_reasons = match shared_git_dir_relationship_repair_reasons(&relationship) {
            Ok(repair_reasons) => repair_reasons,
            Err(error) => {
                skipped.push(RepairSkip {
                    relationship: relationship.relationship,
                    dependent_locator: relationship.dependent_locator,
                    controlling_locator: relationship.controlling_locator,
                    reason: error.to_string(),
                });
                continue;
            }
        };

        if repair_reasons.is_empty() {
            relationships.push(RepairRelationship {
                relationship: relationship.relationship,
                dependent_locator: relationship.dependent_locator,
                controlling_locator: relationship.controlling_locator,
                dependent_path: relationship.dependent_path,
                controlling_path: relationship.controlling_path,
                status: RepairStatus::Ok,
                reasons: Vec::new(),
                shared_git_dir: None,
            });
            continue;
        }

        if check {
            relationships.push(RepairRelationship {
                relationship: relationship.relationship,
                dependent_locator: relationship.dependent_locator,
                controlling_locator: relationship.controlling_locator,
                dependent_path: relationship.dependent_path,
                controlling_path: relationship.controlling_path,
                status: RepairStatus::NeedsRepair,
                reasons: repair_reasons,
                shared_git_dir: None,
            });
            continue;
        }

        match materialize_view_in_storage(
            db,
            &relationship.dependent_locator,
            &relationship.dependent_path,
            &relationship.controlling_locator,
            &relationship.controlling_path,
            &relationship.relationship,
            &config.identities,
            record_relationship,
        ) {
            Ok(shared_git_dir) => relationships.push(RepairRelationship {
                relationship: relationship.relationship,
                dependent_locator: relationship.dependent_locator,
                controlling_locator: relationship.controlling_locator,
                dependent_path: relationship.dependent_path,
                controlling_path: relationship.controlling_path,
                status: RepairStatus::Repaired,
                reasons: repair_reasons,
                shared_git_dir: Some(shared_git_dir),
            }),
            Err(error) => skipped.push(RepairSkip {
                relationship: relationship.relationship,
                dependent_locator: relationship.dependent_locator,
                controlling_locator: relationship.controlling_locator,
                reason: error.to_string(),
            }),
        }
    }

    Ok(RepairReport {
        action: "check",
        check,
        repository_formats,
        stale_paths,
        untracked_checkouts,
        relationships,
        identities,
        skipped,
        backups,
    })
}

fn repair_report_needs_repair(report: &RepairReport) -> bool {
    report
        .backups
        .iter()
        .any(|backup| backup.status == RepairBackupStatus::Preserved)
        || report.repository_formats.iter().any(|format| {
            matches!(
                format.status,
                RepairRepositoryFormatStatus::NeedsBareConversion
            )
        })
        || report
            .stale_paths
            .iter()
            .any(|stale| matches!(stale.status, RepairStalePathStatus::NeedsPrune))
        || report.untracked_checkouts.iter().any(|checkout| {
            matches!(
                checkout.status,
                RepairUntrackedCheckoutStatus::NeedsTracking
            )
        })
        || report
            .relationships
            .iter()
            .any(|relationship| matches!(relationship.status, RepairStatus::NeedsRepair))
        || report
            .identities
            .iter()
            .any(|identity| matches!(identity.status, RepairIdentityStatus::NeedsUpdate))
}

/// Managed paths whose Git config disagrees with their locator's identity.
/// In check mode they are reported; otherwise they are updated in place.
fn identity_repair_entries(
    identities: &IdentityMap,
    repos: &[ManagedRepoRecord],
    check: bool,
) -> Result<Vec<RepairIdentity>> {
    let mut entries = Vec::new();
    if identities.is_empty() {
        return Ok(entries);
    }
    for repo in repos {
        if !repo.path.exists() {
            continue;
        }
        let scope = match identity_scope_for_path(&repo.path) {
            Ok(Some(scope)) => scope,
            Ok(None) => continue,
            Err(error) => {
                entries.push(RepairIdentity {
                    repo_id: repo.id,
                    locator: repo.current.clone(),
                    path: repo.path.clone(),
                    scope: IdentityScope::Repository,
                    status: RepairIdentityStatus::Skipped,
                    reasons: vec![error.to_string()],
                });
                continue;
            }
        };
        let reasons = identity_drift(identities, &repo.current, &repo.path, scope)?;
        if reasons.is_empty() {
            continue;
        }
        let entry = RepairIdentity {
            repo_id: repo.id,
            locator: repo.current.clone(),
            path: repo.path.clone(),
            scope,
            status: RepairIdentityStatus::NeedsUpdate,
            reasons,
        };
        entries.push(if check {
            entry
        } else {
            apply_identity_repair(identities, &entry)
        });
    }
    Ok(entries)
}

fn apply_identity_repair(identities: &IdentityMap, entry: &RepairIdentity) -> RepairIdentity {
    let (status, reasons) =
        match apply_identity(identities, &entry.locator, &entry.path, entry.scope) {
            Ok(()) => (RepairIdentityStatus::Updated, entry.reasons.clone()),
            Err(error) => (RepairIdentityStatus::Skipped, vec![error.to_string()]),
        };
    RepairIdentity {
        repo_id: entry.repo_id,
        locator: entry.locator.clone(),
        path: entry.path.clone(),
        scope: entry.scope,
        status,
        reasons,
    }
}

fn checkout_uses_shared_git_dir(path: &Path) -> bool {
    let expected_git_dir = path.join(".git");
    git_dir(path)
        .map(|actual| comparable_path(&actual) != comparable_path(&expected_git_dir))
        .unwrap_or(false)
}

fn bare_conversion_needed(repo: &ManagedRepoRecord) -> RepairRepositoryFormat {
    RepairRepositoryFormat {
        repo_id: repo.id,
        locator: repo.current.clone(),
        path: repo.path.clone(),
        status: RepairRepositoryFormatStatus::NeedsBareConversion,
        reasons: vec!["managed clone-root repository is non-bare".to_string()],
    }
}

fn convert_repo_format_to_bare(repo: &ManagedRepoRecord) -> RepairRepositoryFormat {
    match convert_standalone_checkout_to_bare_repository(&repo.path) {
        Ok(()) => RepairRepositoryFormat {
            repo_id: repo.id,
            locator: repo.current.clone(),
            path: repo.path.clone(),
            status: RepairRepositoryFormatStatus::ConvertedToBare,
            reasons: vec![
                "converted clean managed clone-root checkout to a bare repository".to_string(),
            ],
        },
        Err(error) => RepairRepositoryFormat {
            repo_id: repo.id,
            locator: repo.current.clone(),
            path: repo.path.clone(),
            status: RepairRepositoryFormatStatus::Skipped,
            reasons: vec![error.to_string()],
        },
    }
}

fn shared_git_dir_relationship_repair_reasons(
    relationship: &SharedGitDirRelationship,
) -> Result<Vec<String>> {
    let mut reasons = Vec::new();
    let controlling_origin = git_origin_url(&relationship.controlling_path)?;
    let dependent_url = remote_url_for_locator(
        controlling_origin.as_deref(),
        &relationship.dependent_locator,
    );
    if let Some(view) = read_repo_view_metadata(&relationship.dependent_path)? {
        if comparable_path(&view.canonical_path) != comparable_path(&relationship.controlling_path)
        {
            reasons.push(format!(
                "{} view points at canonical {}, expected {}",
                relationship.relationship,
                view.canonical_path.display(),
                relationship.controlling_path.display()
            ));
        }
        if view.origin_url != dependent_url {
            reasons.push(format!(
                "{} view origin is {}, expected {dependent_url}",
                relationship.relationship, view.origin_url,
            ));
        }
        return Ok(reasons);
    }
    reasons.push(format!(
        "{} checkout is not a repo-manager namespace view: {}",
        relationship.relationship,
        relationship.dependent_path.display()
    ));
    if !is_bare_repository(&relationship.controlling_path)? {
        reasons.push(format!(
            "canonical repository is non-bare: {}",
            relationship.controlling_path.display()
        ));
    }
    if !is_bare_repository(&relationship.dependent_path)? {
        reasons.push(format!(
            "{} checkout is non-bare: {}",
            relationship.relationship,
            relationship.dependent_path.display()
        ));
    }
    Ok(reasons)
}

fn clean_worktree_directories(config: &Config, db: &Store, output: &Output) -> Result<()> {
    let protected = check_dump_report(config, db)?
        .git_directories
        .into_iter()
        .filter(|entry| entry.kind.as_deref() == Some("worktree"))
        .map(|entry| comparable_path(&entry.path))
        .collect::<HashSet<_>>();
    let mut removed = Vec::new();
    let mut blocked = Vec::new();
    prune_empty_worktree_directories(
        &config.dev_worktree_root,
        0,
        &protected,
        &mut removed,
        &mut blocked,
    )?;
    removed.sort();
    blocked.sort();
    let report = WorktreeCleanReport {
        action: "worktree-clean",
        root: config.dev_worktree_root.clone(),
        removed,
        blocked,
    };
    if output.json {
        print_json(&report)?;
    } else {
        for path in &report.removed {
            println!("removed {}", path.display());
        }
        for path in &report.blocked {
            eprintln!("blocked by unexpected contents: {}", path.display());
        }
        if report.removed.is_empty() && report.blocked.is_empty() {
            println!("no empty worktree directories found");
        }
    }
    if !report.blocked.is_empty() {
        bail!(
            "could not prune {} worktree directory subtree(s)",
            report.blocked.len()
        );
    }
    Ok(())
}

fn prune_empty_worktree_directories(
    path: &Path,
    depth: usize,
    protected: &HashSet<PathBuf>,
    removed: &mut Vec<PathBuf>,
    blocked: &mut Vec<PathBuf>,
) -> Result<WorktreeCleanState> {
    if !path.exists() {
        return Ok(WorktreeCleanState::Empty);
    }
    if protected.contains(&comparable_path(path)) {
        return Ok(WorktreeCleanState::Protected);
    }

    let mut state = WorktreeCleanState::Empty;
    let mut directly_blocked = false;
    for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
        let entry = entry.with_context(|| format!("reading entry in {}", path.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type for {}", entry.path().display()))?;
        if file_type.is_dir() {
            match prune_empty_worktree_directories(
                &entry.path(),
                depth + 1,
                protected,
                removed,
                blocked,
            )? {
                WorktreeCleanState::Empty => {}
                WorktreeCleanState::Protected => {
                    if state == WorktreeCleanState::Empty {
                        state = WorktreeCleanState::Protected;
                    }
                }
                WorktreeCleanState::Blocked => state = WorktreeCleanState::Blocked,
            }
        } else {
            directly_blocked = true;
            state = WorktreeCleanState::Blocked;
        }
    }

    if state == WorktreeCleanState::Empty && depth >= 2 {
        fs::remove_dir(path)
            .with_context(|| format!("removing empty directory {}", path.display()))?;
        removed.push(path.to_path_buf());
        return Ok(WorktreeCleanState::Empty);
    }
    if directly_blocked {
        blocked.push(path.to_path_buf());
    }
    Ok(state)
}

fn add_worktree(
    config: &Config,
    db: &Store,
    output: &Output,
    dir: Option<&Path>,
    args: WorktreeAddArgs,
) -> Result<()> {
    warn_pending_related(db)?;
    if let Some(context) = worktree_context(config, db, dir, &args)? {
        return match context {
            RepoContext::Managed(repo) => add_managed_context_worktree(config, output, &repo, args),
            RepoContext::View(view) => add_repo_view_worktree(config, output, &view, args),
        };
    }
    let canonical_url = args.repo_or_name.clone();
    let name = args.name_or_start_point.as_deref().ok_or_else(|| {
        anyhow!("worktree name is required unless cwd or --dir selects a repository")
    })?;
    let locator = Locator::parse(&canonical_url)?;
    if let Some(mut view) = read_repo_view_metadata(&locator_path(&config.clone_root, &locator))? {
        let plan = create_repo_view_worktree(
            config,
            &mut view,
            name,
            args.start_point.as_deref(),
            args.branch.as_deref(),
            args.detach,
            args.force,
            args.reset,
        )?;
        return output_worktree(output, &plan, None);
    }
    let plan = plan_worktree_add(
        &config.clone_root,
        &config.dev_worktree_root,
        locator,
        name,
        WorktreeAddOptions {
            start_point: args.start_point.as_deref(),
            branch: args.branch.as_deref(),
            detach: args.detach,
            force: args.force,
            relative_paths: config.worktree_use_relative_paths,
        },
    )?;
    fs::create_dir_all(
        plan.worktree_path
            .parent()
            .context("worktree path has no parent")?,
    )?;
    ensure_origin_tracking_refs(&plan.canonical_path)?;
    let arg_refs: Vec<&str> = plan.git_args.iter().map(String::as_str).collect();
    run_git_in(&plan.canonical_path, arg_refs)?;
    configure_worktree_config(&plan.canonical_path, config.worktree_use_relative_paths)?;
    let upstream = configure_worktree_upstream(&plan.worktree_path)?;
    if args.reset {
        let start = args
            .start_point
            .as_deref()
            .ok_or_else(|| anyhow!("--reset requires a start point"))?;
        run_git_in(&plan.worktree_path, ["reset", "--hard", start])?;
    }
    db.upsert_repo(&plan.canonical_locator, &plan.canonical_path, None)?;
    output_worktree(output, &plan, Some(&upstream))
}

fn worktree_context(
    config: &Config,
    db: &Store,
    dir: Option<&Path>,
    args: &WorktreeAddArgs,
) -> Result<Option<RepoContext>> {
    if dir.is_some() {
        return repo_context(config, db, dir).map(Some);
    }
    if Locator::parse(&args.repo_or_name).is_ok() {
        return Ok(None);
    }
    match repo_context(config, db, None) {
        Ok(context) => Ok(Some(context)),
        Err(_) => Ok(None),
    }
}

fn add_managed_context_worktree(
    config: &Config,
    output: &Output,
    repo: &ManagedRepoRecord,
    args: WorktreeAddArgs,
) -> Result<()> {
    let name = args.repo_or_name;
    let start_point = args
        .name_or_start_point
        .as_deref()
        .or(args.start_point.as_deref());
    validate_worktree_name(&name)?;
    let worktree_path = locator_path(&config.dev_worktree_root, &repo.current).join(&name);
    fs::create_dir_all(
        worktree_path
            .parent()
            .context("worktree path has no parent")?,
    )?;
    let mut git_args = git_worktree_add_args(config.worktree_use_relative_paths);
    if args.force {
        git_args.push("--force".to_string());
    }
    if let Some(branch) = args.branch.as_deref() {
        git_args.push("-b".to_string());
        git_args.push(branch.to_string());
    }
    if args.detach {
        git_args.push("--detach".to_string());
    }
    git_args.push(worktree_path.display().to_string());
    if let Some(start_point) = start_point {
        git_args.push(start_point.to_string());
    }
    ensure_origin_tracking_refs(&repo.path)?;
    let arg_refs: Vec<&str> = git_args.iter().map(String::as_str).collect();
    run_git_in(&repo.path, arg_refs)?;
    configure_worktree_config(&repo.path, config.worktree_use_relative_paths)?;
    let upstream = configure_worktree_upstream(&worktree_path)?;
    if args.reset {
        let start = start_point.ok_or_else(|| anyhow!("--reset requires a start point"))?;
        run_git_in(&worktree_path, ["reset", "--hard", start])?;
    }
    output_worktree(
        output,
        &WorktreePlan {
            canonical_locator: repo.current.clone(),
            canonical_path: repo.path.clone(),
            worktree_path,
            git_args,
        },
        Some(&upstream),
    )
}

fn add_repo_view_worktree(
    config: &Config,
    output: &Output,
    view: &RepoViewMetadata,
    args: WorktreeAddArgs,
) -> Result<()> {
    let mut view = view.clone();
    let start_point = args
        .name_or_start_point
        .as_deref()
        .or(args.start_point.as_deref());
    let plan = create_repo_view_worktree(
        config,
        &mut view,
        &args.repo_or_name,
        start_point,
        args.branch.as_deref(),
        args.detach,
        args.force,
        args.reset,
    )?;
    output_worktree(output, &plan, None)
}

/// Check out a view under the dev-worktree root. A start point inside the
/// view's own branch namespace, or `--branch`, gives the worktree a branch
/// HEAD and a fork-safe push target; anything else leaves it detached.
#[allow(clippy::too_many_arguments)]
fn create_repo_view_worktree(
    config: &Config,
    view: &mut RepoViewMetadata,
    name: &str,
    start_point: Option<&str>,
    branch: Option<&str>,
    detach: bool,
    force: bool,
    reset: bool,
) -> Result<WorktreePlan> {
    let ns = migrate_repo_view_to_git_namespace(view, config.keep_default_branch_updated)?;
    if view.relationship == "fork" {
        let _ = mirror_canonical_origin_refs_into_view(view);
    }
    let start_ref = resolve_repo_view_start_ref(view, start_point)?;
    let target_oid = git_dir_output(
        &view.canonical_path,
        ["rev-parse", &start_ref],
        "resolving worktree branch start point",
    )?
    .trim()
    .to_string();
    let use_local_ns = git_supports_local_namespace_config();

    let logical_branch = if detach {
        None
    } else if let Some(branch) = branch {
        if use_local_ns {
            let namespaced_branch_ref = format!("{}/heads/{branch}", view.refs_prefix);
            git_dir_update_ref(&view.canonical_path, &namespaced_branch_ref, &target_oid)?;
        } else {
            let branch_ref = format!("refs/heads/{branch}");
            git_dir_update_ref(&view.canonical_path, &branch_ref, &target_oid)?;
        }
        Some(branch.to_string())
    } else if start_point.is_none() {
        let default_ref = format!("{}/heads/{}", view.refs_prefix, view.default_branch);
        if !git_dir_ref_exists(&view.canonical_path, &default_ref)? {
            git_dir_update_ref(&view.canonical_path, &default_ref, &target_oid)?;
        }
        Some(view.default_branch.clone())
    } else {
        start_ref
            .strip_prefix(&format!("{}/heads/", view.refs_prefix))
            .map(str::to_string)
    };

    let worktree_path = locator_path(&config.dev_worktree_root, &view.locator).join(name);
    fs::create_dir_all(
        worktree_path
            .parent()
            .context("worktree path has no parent")?,
    )?;
    let mut git_args = git_worktree_add_args(config.worktree_use_relative_paths);
    if force {
        git_args.push("--force".to_string());
    }
    git_args.push("--detach".to_string());
    git_args.push(worktree_path.display().to_string());
    git_args.push(target_oid.clone());
    let mut command = git_dir_command(&view.canonical_path);
    command.args(&git_args);
    let status = command
        .status()
        .with_context(|| format!("creating worktree {}", worktree_path.display()))?;
    if !status.success() {
        bail!("git worktree add failed with status {status}");
    }
    configure_worktree_config(&view.canonical_path, config.worktree_use_relative_paths)?;
    run_git_in(
        &worktree_path,
        ["config", "--worktree", "core.namespace", ns.as_str()],
    )?;
    if let Some(ref branch_name) = logical_branch {
        let head_ref = if use_local_ns || branch.is_some() {
            format!("refs/heads/{branch_name}")
        } else {
            format!("{}/heads/{branch_name}", view.refs_prefix)
        };
        set_worktree_head(&worktree_path, &head_ref)?;
        let effective_update = view
            .keep_default_branch_updated
            .unwrap_or(config.keep_default_branch_updated);
        let canonical_default = canonical_default_branch_local(&view.canonical_path);
        configure_repo_view_worktree_remote_for_branch(
            view,
            &worktree_path,
            branch_name,
            use_local_ns,
            effective_update,
            canonical_default.as_deref(),
        )?;
    }
    apply_worktree_identity(&config.identities, &view.locator, &worktree_path)?;
    if reset {
        run_git_in(&worktree_path, ["reset", "--hard", target_oid.as_str()])?;
    }
    Ok(WorktreePlan {
        canonical_locator: view.locator.clone(),
        canonical_path: view.canonical_path.clone(),
        worktree_path,
        git_args,
    })
}

fn configure_repo_view_worktree_remote_for_branch(
    view: &RepoViewMetadata,
    worktree_path: &Path,
    branch: &str,
    use_local_ns: bool,
    keep_default_branch_updated: bool,
    canonical_default: Option<&str>,
) -> Result<()> {
    // Use a distinct remote name. Reusing `origin` would combine the
    // canonical repository's URL with the worktree-local URL because remote
    // URLs are multi-valued, causing one `git push` to update both repos.
    run_git_in(
        worktree_path,
        ["config", "--worktree", "remote.fork.url", &view.origin_url],
    )?;
    run_git_in(
        worktree_path,
        [
            "config",
            "--worktree",
            "remote.fork.fetch",
            "+refs/heads/*:refs/remotes/fork/*",
        ],
    )?;
    run_git_in(
        worktree_path,
        ["config", "--worktree", "remote.pushDefault", "fork"],
    )?;
    if use_local_ns {
        let _ = git_command(worktree_path)
            .args(["config", "--worktree", "--unset-all", "remote.fork.push"])
            .status();
        let branch_remote_key = format!("branch.{branch}.remote");
        let branch_merge_key = format!("branch.{branch}.merge");
        if view.relationship == "fork"
            && branch == view.default_branch
            && keep_default_branch_updated
        {
            let upstream_branch = canonical_default.unwrap_or(branch);
            run_git_in(
                worktree_path,
                ["config", "--worktree", &branch_remote_key, "origin"],
            )?;
            run_git_in(
                worktree_path,
                [
                    "config",
                    "--worktree",
                    &branch_merge_key,
                    &format!("refs/heads/{upstream_branch}"),
                ],
            )?;
        } else {
            run_git_in(
                worktree_path,
                ["config", "--worktree", &branch_remote_key, "fork"],
            )?;
            run_git_in(
                worktree_path,
                [
                    "config",
                    "--worktree",
                    &branch_merge_key,
                    &format!("refs/heads/{branch}"),
                ],
            )?;
        }
    } else {
        run_git_in(
            worktree_path,
            [
                "config",
                "--worktree",
                "remote.fork.push",
                &format!("HEAD:refs/heads/{branch}"),
            ],
        )?;
    }
    Ok(())
}

fn configure_worktree_config(canonical_path: &Path, relative_paths: bool) -> Result<()> {
    let bare = is_bare_repository(canonical_path)?;
    let common_dir_raw = git_output(
        canonical_path,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "resolving Git common directory",
    )?;
    let common_dir = PathBuf::from(common_dir_raw.trim());
    let common_config = common_dir.join("config");
    let main_worktree_config = common_dir.join("config.worktree");
    if bare {
        set_git_config_value(&main_worktree_config, "core.bare", "true")?;
        unset_git_config_value(&main_worktree_config, "core.worktree")?;
    }
    run_git_in(
        canonical_path,
        ["config", "extensions.worktreeConfig", "true"],
    )?;
    if bare {
        unset_git_config_value(&common_config, "core.bare")?;
        unset_git_config_value(&common_config, "core.worktree")?;
    }
    configure_worktree_path_references(canonical_path, relative_paths)?;
    Ok(())
}

fn configure_worktree_path_references(canonical_path: &Path, relative_paths: bool) -> Result<()> {
    run_git_in(
        canonical_path,
        [
            "config",
            "worktree.useRelativePaths",
            if relative_paths { "true" } else { "false" },
        ],
    )
}

/// The admin directory a linked worktree's `.git` file points at.
fn worktree_git_dir(worktree_path: &Path) -> Result<PathBuf> {
    let git_file = fs::read_to_string(worktree_path.join(".git"))
        .with_context(|| format!("reading {}", worktree_path.join(".git").display()))?;
    let git_dir = git_file
        .trim()
        .strip_prefix("gitdir: ")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("worktree .git file is not a gitdir pointer"))?;
    Ok(if git_dir.is_absolute() {
        git_dir
    } else {
        worktree_path.join(git_dir)
    })
}

fn set_worktree_head(worktree_path: &Path, refname: &str) -> Result<()> {
    let git_dir = worktree_git_dir(worktree_path)?;
    fs::write(git_dir.join("HEAD"), format!("ref: {refname}\n"))
        .with_context(|| format!("writing {}", git_dir.join("HEAD").display()))
}

fn move_repo(
    config: &Config,
    db: &Store,
    output: &Output,
    repo_ref: &str,
    new_url: &str,
) -> Result<()> {
    warn_pending_related(db)?;
    let new_locator = Locator::parse(new_url)?;
    let (repo_id, old_locator, historical) = match db.find_repo(repo_ref)? {
        Some(record) => {
            let historical = db.historical_locators(record.id)?;
            (record.id, record.current, historical)
        }
        None => {
            let old_locator = Locator::parse(repo_ref)?;
            let old_path = locator_path(&config.clone_root, &old_locator);
            let repo_id = db.upsert_repo(&old_locator, &old_path, None)?;
            (repo_id, old_locator.clone(), vec![old_locator])
        }
    };
    let plan = plan_move(
        &config.clone_root,
        &config.dev_worktree_root,
        old_locator,
        new_locator,
        &historical,
    );
    apply_filesystem_move(&plan)?;
    let remotes = retarget_moved_remotes(
        &plan.new_path,
        &moved_from(historical, &plan),
        &plan.new_locator,
        is_explicit_git_url(new_url).then_some(new_url),
    )?;
    apply_identity_for_layout(&config.identities, &plan.new_locator, &plan.new_path)?;
    db.apply_move_metadata(repo_id, &plan)?;
    output_move(output, &MoveReport { plan, remotes })
}

fn reconcile(config: &Config, db: &Store, output: &Output) -> Result<()> {
    warn_pending_related(db)?;
    let report = reconcile_repos(config, db)?;
    output_reconcile(output, &report)
}

fn reconcile_repos(config: &Config, db: &Store) -> Result<ReconcileReport> {
    let mut planned_moves = Vec::new();
    let mut skipped = Vec::new();

    for repo in db.current_repos()? {
        if !repo.path.exists() {
            skipped.push(ReconcileSkip {
                repo_id: repo.id,
                repo_path: repo.path,
                reason: "current path does not exist".to_string(),
            });
            continue;
        }

        let origin_url = git_origin_url(&repo.path)?;

        if let Some(forge_locator) = github_redirect_locator(&config.cache_root, &repo.current)?
            && forge_locator != repo.current
        {
            let historical = db.historical_locators(repo.id)?;
            let plan = plan_move(
                &config.clone_root,
                &config.dev_worktree_root,
                repo.current.clone(),
                forge_locator,
                &historical,
            );
            apply_filesystem_move(&plan)?;
            let remotes = retarget_moved_remotes(
                &plan.new_path,
                &moved_from(historical, &plan),
                &plan.new_locator,
                None,
            )?;
            apply_identity_for_layout(&config.identities, &plan.new_locator, &plan.new_path)?;
            db.apply_move_metadata(repo.id, &plan)?;
            planned_moves.push(ReconcileMove {
                repo_id: repo.id,
                repo_path: repo.path,
                evidence: "github-api".to_string(),
                plan,
                remotes,
            });
            continue;
        }

        let Some(origin_url) = origin_url else {
            skipped.push(ReconcileSkip {
                repo_id: repo.id,
                repo_path: repo.path,
                reason: "origin remote is not configured".to_string(),
            });
            continue;
        };

        let origin_locator = match Locator::parse(&origin_url) {
            Ok(locator) => locator,
            Err(error) => {
                skipped.push(ReconcileSkip {
                    repo_id: repo.id,
                    repo_path: repo.path,
                    reason: format!("origin URL is not a supported Git locator: {error}"),
                });
                continue;
            }
        };

        if origin_locator == repo.current {
            continue;
        }

        let historical = db.historical_locators(repo.id)?;
        let plan = plan_move(
            &config.clone_root,
            &config.dev_worktree_root,
            repo.current.clone(),
            origin_locator,
            &historical,
        );
        apply_filesystem_move(&plan)?;
        let remotes = retarget_moved_remotes(
            &plan.new_path,
            &moved_from(historical, &plan),
            &plan.new_locator,
            None,
        )?;
        apply_identity_for_layout(&config.identities, &plan.new_locator, &plan.new_path)?;
        db.apply_move_metadata(repo.id, &plan)?;
        planned_moves.push(ReconcileMove {
            repo_id: repo.id,
            repo_path: repo.path,
            evidence: format!("origin-url:{origin_url}"),
            plan,
            remotes,
        });
    }

    Ok(ReconcileReport {
        action: "reconcile",
        planned_moves,
        skipped,
    })
}

fn successor_set(
    config: &Config,
    db: &Store,
    output: &Output,
    old_ref: &str,
    new_url: &str,
) -> Result<()> {
    warn_pending_related(db)?;
    let new_locator = Locator::parse(new_url)?;
    db.record_successor(old_ref, &new_locator)?;
    output_successor(
        output,
        &SuccessorResult {
            action: "successor-set",
            old_ref: old_ref.to_string(),
            new_path: locator_path(&config.clone_root, &new_locator),
            new_locator,
        },
    )
}

fn aliases_list(db: &Store, output: &Output, repo_ref: &str) -> Result<()> {
    output_aliases(output, &db.aliases(repo_ref)?)
}

fn related_list(db: &Store, output: &Output, all: bool) -> Result<()> {
    let mut report = related_list_report(&db.related_suggestions(true)?);
    if all {
        let mut resolved = db
            .related_suggestions(false)?
            .into_iter()
            .filter_map(|suggestion| {
                let resolution = suggestion.resolution.clone()?;
                Some(RelatedResolvedReport {
                    id: suggestion.id,
                    statement: resolution_statement(&resolution, &suggestion),
                    unresolve_command: format!("repo related unresolve {}", suggestion.id),
                    resolution,
                })
            })
            .collect::<Vec<_>>();
        resolved.extend(
            db.related_moves()?
                .into_iter()
                .map(|record| RelatedResolvedReport {
                    id: record.id,
                    resolution: "moved".to_string(),
                    statement: RelatedKind::Moved
                        .statement(&record.from.key(), &record.into.current.key()),
                    unresolve_command: format!("repo related unresolve {}", record.id),
                }),
        );
        resolved.sort_by_key(|resolved| resolved.id);
        report.resolved = resolved;
    }
    output_related(output, &report)
}

/// Relate two managed repositories as "subject <kind> object", recording
/// the pair as a suggestion first when it has none.
fn related_set(
    config: &Config,
    db: &Store,
    output: &Output,
    subject_ref: &str,
    kind: RelatedKind,
    object_ref: &str,
    replace: bool,
) -> Result<()> {
    let subject = managed_repo_by_reference(config, db, subject_ref)?;
    let object = managed_repo_by_reference(config, db, object_ref)?;
    if subject.id == object.id {
        bail!(
            "{subject_ref} and {object_ref} are the same repository ({}); if one moved into the other, undo that move first",
            subject.current.key()
        );
    }
    let id = match db.related_pair_id(subject.id, object.id)? {
        Some(id) => id,
        None => {
            let evidence = shared_root_evidence_between(&subject.path, &object.path)
                .ok()
                .filter(|evidence| !evidence.is_empty())
                .unwrap_or_else(|| vec!["recorded with repo related set".to_string()]);
            db.record_related_history(subject.id, object.id, &evidence)?;
            db.related_pair_id(subject.id, object.id)?
                .context("recording the pair failed")?
        }
    };
    let suggestion = db.related_suggestion(id)?;
    let reverse = kind.is_directional() && suggestion.repo_id != subject.id;
    related_resolve(config, db, output, id, kind, reverse, replace)
}

/// A managed repository named by locator, URL, historical locator or path.
fn managed_repo_by_reference(
    config: &Config,
    db: &Store,
    reference: &str,
) -> Result<ManagedRepoRecord> {
    if let Some(record) = db.find_repo(reference)?
        && let Some(repo) = db.repo_by_id(record.id)?
    {
        return Ok(repo);
    }
    managed_repo_by_path_id(config, db, Path::new(reference))
        .map_err(|_| anyhow!("{reference} is not a managed repository"))
}

fn related_resolve(
    config: &Config,
    db: &Store,
    output: &Output,
    id: i64,
    kind: RelatedKind,
    reverse: bool,
    replace: bool,
) -> Result<()> {
    let interactive = can_prompt(output);
    if let Some(statement) = resolved_statement(db, id)? {
        let confirmed = replace
            || (interactive
                && prompt_yes_no(&format!(
                    "#{id} is resolved: {statement}. Undo it and resolve it again?"
                ))?);
        if !confirmed {
            bail!(
                "related-history suggestion #{id} is already resolved: {statement}; pass --replace to undo it and resolve it again, or run `repo related unresolve {id}`"
            );
        }
        let undone = unresolve_related_suggestion(config, db, id)?;
        if !output.json {
            eprintln!("undid #{id}: {}", undone.statement);
        }
    }
    let mut resolve_conflict = |conflict: &WorktreeConflict,
                                check_name: &dyn Fn(&str) -> Result<PathBuf>|
     -> Result<WorktreeConflictChoice> {
        if interactive {
            prompt_worktree_conflict(conflict, check_name)
        } else {
            bail!(
                "cannot move worktree {} to {}: the destination exists; run the command in a terminal to rename or drop it",
                conflict.worktree.path.display(),
                conflict.destination.display()
            )
        }
    };
    related_resolve_with(config, db, output, id, kind, reverse, &mut resolve_conflict)
}

/// Whether a person can answer prompts: stdin is a terminal and the output
/// is not meant for a program. Never in tests.
fn can_prompt(output: &Output) -> bool {
    !cfg!(test) && !output.json && io::stdin().is_terminal()
}

/// [`related_resolve`] with `resolve_conflict` deciding what happens to a
/// worktree whose new location is taken.
fn related_resolve_with(
    config: &Config,
    db: &Store,
    output: &Output,
    id: i64,
    kind: RelatedKind,
    reverse: bool,
    resolve_conflict: &mut WorktreeConflictResolver<'_>,
) -> Result<()> {
    if reverse && !kind.is_directional() {
        bail!("{} has no direction; drop --reverse", kind.as_str());
    }
    let suggestion = db.related_suggestion(id)?;
    if let Some(resolution) = &suggestion.resolution {
        bail!("related-history suggestion #{id} is already resolved as {resolution}");
    }
    let repositories = related_repository_reports(&suggestion);
    let [a, b] = &repositories;
    let (subject, object) = if reverse { (b, a) } else { (a, b) };
    let statement = kind.statement(&subject.locator.key(), &object.locator.key());

    let restructure = if kind.is_directional() {
        Some(restructure_related(
            config,
            db,
            id,
            kind,
            subject,
            object,
            resolve_conflict,
        )?)
    } else {
        db.resolve_related(id, kind.as_str(), subject.repo_id, object.repo_id)?;
        None
    };

    output_related_resolution(
        output,
        &RelatedResolution {
            action: "related-resolve",
            id,
            resolution: kind.as_str().to_string(),
            reversed: reverse,
            statement,
            restructure,
            repositories,
        },
    )
}

/// Store `subject` with `object` according to `kind`: `object`'s storage
/// root becomes (or stays) the related set's canonical bare repository,
/// everything stored in or checked out from `subject` moves into it, and
/// `subject` becomes a namespace view there or, for `moved`, an alias of
/// `object`.
fn restructure_related(
    config: &Config,
    db: &Store,
    id: i64,
    kind: RelatedKind,
    subject: &RelatedRepositoryReport,
    object: &RelatedRepositoryReport,
    resolve_conflict: &mut WorktreeConflictResolver<'_>,
) -> Result<RelatedRestructure> {
    let subject_key = subject.locator.key();
    let object_key = object.locator.key();
    let summaries = relationship_summaries(&db.shared_git_dir_relationships()?)?;
    if let Some(summary) = summaries.get(&subject.repo_id) {
        bail!(
            "{subject_key} is already a {} of {}; a repository has one parent",
            summary.relationship,
            summary.parent_locator.key()
        );
    }
    if read_repo_view_metadata(&subject.path)?.is_some() {
        bail!(
            "{subject_key} is a namespace view without a recorded parent; run `repo check --repair` first"
        );
    }
    let root_id = summaries
        .get(&object.repo_id)
        .map_or(object.repo_id, |summary| summary.canonical_repo_id);
    if root_id == subject.repo_id {
        bail!("{object_key} is stored in {subject_key}, so {subject_key} cannot be stored with it");
    }
    if kind == RelatedKind::Moved
        && let Some(summary) = summaries.get(&object.repo_id)
    {
        bail!(
            "{object_key} is a {} view stored in {}; a repository can only move to a canonical repository",
            summary.relationship,
            summary.canonical_locator.key()
        );
    }
    let storage = db
        .repo_by_id(root_id)?
        .ok_or_else(|| anyhow!("repository {root_id} disappeared"))?;
    let members = db.related_set(&[subject.repo_id, object.repo_id])?;
    if let Some(other) = db
        .canonical_repos_in(&members)?
        .into_iter()
        .find(|repo_id| *repo_id != root_id && *repo_id != subject.repo_id)
    {
        let other = db
            .repo_by_id(other)?
            .map_or_else(|| format!("repository {other}"), |repo| repo.current.key());
        bail!(
            "{other} is already the canonical repository of this related set, but {} is not stored in it; resolve how {object_key} relates to {other} first",
            storage.current.key()
        );
    }
    let subject_record = db
        .repo_by_id(subject.repo_id)?
        .ok_or_else(|| anyhow!("repository {subject_key} disappeared"))?;

    // Plan every worktree before changing anything.
    let worktrees = if subject.path.exists() {
        linked_worktrees(&subject.path)?
    } else {
        Vec::new()
    };
    for worktree in &worktrees {
        ensure_clean_checkout(&worktree.path)?;
    }
    let subject_worktree_root = locator_path(&config.dev_worktree_root, &subject.locator);
    let worktree_paths = worktrees
        .iter()
        .map(
            |worktree| match worktree.path.strip_prefix(&subject_worktree_root) {
                Ok(relative) if kind == RelatedKind::Moved => {
                    locator_path(&config.dev_worktree_root, &object.locator).join(relative)
                }
                _ => worktree.path.clone(),
            },
        )
        .collect::<Vec<_>>();
    // A moved worktree keeps its name under the new locator; when that name
    // is taken, ask whether to rename or drop it before changing anything.
    let mut worktree_paths = worktree_paths;
    let mut dropped = vec![false; worktrees.len()];
    for index in 0..worktrees.len() {
        let worktree = &worktrees[index];
        let path = worktree_paths[index].clone();
        let taken = |candidate: &Path, paths: &[PathBuf]| {
            fs::symlink_metadata(candidate).is_ok()
                || paths
                    .iter()
                    .enumerate()
                    .any(|(other, taken)| other != index && taken == candidate)
        };
        if path == worktree.path || !taken(&path, &worktree_paths) {
            continue;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let owner = subject
            .locator
            .remote_path
            .split('/')
            .next()
            .unwrap_or("moved");
        let conflict = WorktreeConflict {
            worktree: worktree.clone(),
            destination: path.clone(),
            default_name: format!("{name}-{owner}"),
            branch_note: worktree.branch().and_then(|refname| refname.strip_prefix("refs/heads/")).map(|branch| {
                format!(
                    "branch {branch} stays in {object_key}, or under {}/heads/{branch} if {object_key} already has one",
                    repo_view_refs_prefix("moved", &subject.locator)
                )
            }),
        };
        let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let check_name = |candidate: &str| -> Result<PathBuf> {
            validate_worktree_name(candidate)?;
            let candidate = parent.join(candidate);
            if taken(&candidate, &worktree_paths) {
                bail!("{} already exists", candidate.display());
            }
            Ok(candidate)
        };
        match resolve_conflict(&conflict, &check_name)? {
            WorktreeConflictChoice::Rename(name) => {
                let renamed = check_name(&name)?;
                worktree_paths[index] = renamed;
            }
            WorktreeConflictChoice::Drop => dropped[index] = true,
            WorktreeConflictChoice::Abort => {
                bail!("aborted; nothing was changed");
            }
        }
    }
    // Worktrees of views stored in the subject may sit on a plain branch of
    // the subject's Git directory; that branch moves to the canonical one.
    let mut view_branches = Vec::new();
    if kind != RelatedKind::Moved {
        for worktree in &worktrees {
            let Some(refname) = worktree.branch() else {
                continue;
            };
            if worktree.path.starts_with(&subject_worktree_root)
                || !refname.starts_with("refs/heads/")
                || worktree_configured_namespace(&worktree.path).is_some()
            {
                continue;
            }
            let target = git_output(&subject.path, ["rev-parse", refname], "resolving branch")?;
            let target = target.trim().to_string();
            if storage.path.exists() && git_dir_ref_exists(&storage.path, refname)? {
                let existing =
                    git_dir_output(&storage.path, ["rev-parse", refname], "resolving branch")?;
                if existing.trim() != target {
                    bail!(
                        "worktree {} is on {refname}, which {} also has at another commit; rename the branch first",
                        worktree.path.display(),
                        storage.current.key()
                    );
                }
            }
            view_branches.push((refname.to_string(), target));
        }
    }

    ensure_managed_canonical_is_bare(&storage)?;
    if !worktrees.is_empty() {
        // Relinked worktrees get worktree-scoped config below.
        configure_worktree_config(&storage.path, config.worktree_use_relative_paths)?;
    }
    let rehomed_views = if subject.path.exists() {
        rehome_stored_views(db, &subject_record, &storage)?
    } else {
        Vec::new()
    };

    let mut restructure = RelatedRestructure {
        canonical_locator: storage.current.clone(),
        canonical_path: storage.path.clone(),
        view: None,
        successor: None,
        moved: None,
        rehomed_views,
        worktrees: Vec::new(),
    };

    if kind == RelatedKind::Moved {
        let (imported, namespaced) = if subject.path.exists() {
            fold_moved_refs(&subject.path, &storage.path, &subject.locator)?
        } else {
            (Vec::new(), Vec::new())
        };
        let moved_prefix = repo_view_refs_prefix("moved", &subject.locator);
        for ((worktree, path), dropped) in worktrees.iter().zip(&worktree_paths).zip(&dropped) {
            if *dropped {
                // Its branch already came along with the moved refs.
                let target = worktree.path.display().to_string();
                run_git_in(&subject.path, ["worktree", "remove", target.as_str()])?;
                restructure
                    .worktrees
                    .push(RelinkedWorktree::dropped(&worktree.path));
                continue;
            }
            let head = worktree
                .branch()
                .map(|refname| match refname.strip_prefix("refs/heads/") {
                    Some(branch) if namespaced.iter().any(|kept| kept == branch) => {
                        format!("{moved_prefix}/heads/{branch}")
                    }
                    _ => refname.to_string(),
                });
            relink_worktree(&storage.path, worktree, path, head.as_deref())?;
            apply_worktree_identity(&config.identities, &object.locator, path)?;
            restructure
                .worktrees
                .push(RelinkedWorktree::new(path, head));
        }
        let backup_path = if fs::symlink_metadata(&subject.path).is_ok() {
            let backup_path = unique_backup_path(&subject.path)?;
            fs::rename(&subject.path, &backup_path).with_context(|| {
                format!(
                    "moving {} aside to {}",
                    subject.path.display(),
                    backup_path.display()
                )
            })?;
            Some(backup_path)
        } else {
            None
        };
        if let Some(parent) = subject.path.parent() {
            fs::create_dir_all(parent)?;
        }
        symlink_dir(&storage.path, &subject.path)?;
        remove_empty_dirs(&subject_worktree_root, &config.dev_worktree_root);
        let details = MovedDetails {
            shared_refs: db.related_suggestion(id)?.shared_refs,
            imported_branches: imported.clone(),
            worktrees: worktrees
                .iter()
                .zip(&worktree_paths)
                .zip(&dropped)
                .filter(|(_, dropped)| !**dropped)
                .map(|((worktree, path), _)| (worktree.path.clone(), path.clone()))
                .collect(),
        };
        db.merge_moved_repo(id, &subject_record, &storage, &details)?;
        restructure.moved = Some(MovedFold {
            alias_path: subject.path.clone(),
            alias_target: storage.path.clone(),
            backup_path,
            imported_branches: imported,
            namespaced_branches: namespaced,
        });
    } else {
        let relationship = kind
            .view_relationship()
            .expect("directional kinds other than moved have a view");
        let prefix = repo_view_refs_prefix(relationship, &subject.locator);
        for (refname, target) in &view_branches {
            git_dir_update_ref(&storage.path, refname, target)?;
        }
        let mut own_worktrees = Vec::new();
        for (worktree, path) in worktrees.iter().zip(&worktree_paths) {
            let own = worktree.path.starts_with(&subject_worktree_root);
            let head = worktree
                .branch()
                .map(|refname| match refname.strip_prefix("refs/heads/") {
                    Some(branch) if own => format!("{prefix}/heads/{branch}"),
                    _ => refname.to_string(),
                });
            relink_worktree(&storage.path, worktree, path, head.as_deref())?;
            if own {
                own_worktrees.push((path.clone(), head.clone()));
            }
            restructure
                .worktrees
                .push(RelinkedWorktree::new(path, head));
        }
        let view = materialize_view_in_storage(
            db,
            &subject.locator,
            &subject.path,
            &storage.current,
            &storage.path,
            relationship,
            &config.identities,
            false,
        )?;
        let metadata = read_repo_view_metadata(&subject.path)?
            .ok_or_else(|| anyhow!("{subject_key} view metadata is missing"))?;
        let use_local_ns = git_supports_local_namespace_config();
        let ns = git_namespace_for_refs_prefix(&metadata.refs_prefix);
        let canonical_default = canonical_default_branch_local(&metadata.canonical_path);
        let effective_update = metadata
            .keep_default_branch_updated
            .unwrap_or(config.keep_default_branch_updated);
        for (path, head) in &own_worktrees {
            if let Some(ref ns) = ns {
                let _ = run_git_in(
                    path,
                    ["config", "--worktree", "core.namespace", ns.as_str()],
                );
            }
            if let Some(head) = head {
                let branch = head
                    .strip_prefix("refs/heads/")
                    .or_else(|| head.strip_prefix(&format!("{}/heads/", metadata.refs_prefix)))
                    .unwrap_or(head.as_str());
                if use_local_ns && ns.is_some() {
                    let _ = set_worktree_head(path, &format!("refs/heads/{branch}"));
                }
                configure_repo_view_worktree_remote_for_branch(
                    &metadata,
                    path,
                    branch,
                    use_local_ns && ns.is_some(),
                    effective_update,
                    canonical_default.as_deref(),
                )?;
            }
            apply_worktree_identity(&config.identities, &subject.locator, path)?;
        }
        db.unmark_canonical(subject.repo_id)?;
        if kind == RelatedKind::Fork {
            db.record_fork(subject.repo_id, object.repo_id)?;
        }
        db.resolve_related(id, kind.as_str(), subject.repo_id, object.repo_id)?;
        if kind == RelatedKind::Successor {
            db.record_successor(&subject_key, &object.locator)?;
            restructure.successor = Some(SuccessorRecord {
                old_ref: subject_key.clone(),
                new_locator: object.locator.clone(),
            });
        }
        restructure.view = Some(view);
    }

    if !worktrees.is_empty() {
        configure_worktree_config(&storage.path, config.worktree_use_relative_paths)?;
    }
    db.mark_canonical(storage.id)?;
    Ok(restructure)
}

/// What `moved` did, kept so the move can be undone.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MovedDetails {
    #[serde(default)]
    shared_refs: Vec<String>,
    /// Branches created in the target from the moved repository.
    #[serde(default)]
    imported_branches: Vec<String>,
    /// Worktrees moved from the old repository: `(from, to)` paths.
    #[serde(default)]
    worktrees: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug, Clone)]
struct RelatedMoveRecord {
    id: i64,
    from: Locator,
    from_path: PathBuf,
    details: MovedDetails,
    into: ManagedRepoRecord,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedUnresolution {
    action: &'static str,
    id: i64,
    /// The resolution that was undone.
    previous: String,
    statement: String,
    /// Where a standalone repository was rebuilt, if one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    restored_path: Option<PathBuf>,
    /// Views stored through the restored repository that moved with it.
    carried_views: Vec<Locator>,
    worktrees: Vec<RelinkedWorktree>,
    notes: Vec<String>,
}

impl RelatedUnresolution {
    fn new(id: i64, previous: &str, statement: String) -> Self {
        Self {
            action: "related-unresolve",
            id,
            previous: previous.to_string(),
            statement,
            restored_path: None,
            carried_views: Vec::new(),
            worktrees: Vec::new(),
            notes: Vec::new(),
        }
    }
}

fn related_unresolve(config: &Config, db: &Store, output: &Output, id: i64) -> Result<()> {
    let report = unresolve_related_suggestion(config, db, id)?;
    output_related_unresolution(output, &report)
}

/// The statement for resolved suggestion or move `id`, if it is resolved.
fn resolved_statement(db: &Store, id: i64) -> Result<Option<String>> {
    if let Some(record) = db.related_move(id)? {
        return Ok(Some(
            RelatedKind::Moved.statement(&record.from.key(), &record.into.current.key()),
        ));
    }
    let suggestion = db.related_suggestion(id)?;
    Ok(suggestion
        .resolution
        .as_deref()
        .map(|resolution| resolution_statement(resolution, &suggestion)))
}

/// A resolved row reads "repo_id <resolution> related_repo_id".
fn resolution_statement(resolution: &str, suggestion: &RelatedSuggestion) -> String {
    let (subject, object) = (
        suggestion.repo_locator.key(),
        suggestion.related_locator.key(),
    );
    match RelatedKind::parse(resolution) {
        Some(kind) => kind.statement(&subject, &object),
        None => format!("{subject} {resolution} {object}"),
    }
}

/// Undo the resolution of `id`, restoring the repositories it restructured,
/// and reopen the suggestion.
fn unresolve_related_suggestion(
    config: &Config,
    db: &Store,
    id: i64,
) -> Result<RelatedUnresolution> {
    if let Some(record) = db.related_move(id)? {
        return split_moved_repository(config, db, &record);
    }
    let suggestion = db.related_suggestion(id)?;
    let Some(resolution) = suggestion.resolution.clone() else {
        bail!("related-history suggestion #{id} is not resolved");
    };
    let mut report = RelatedUnresolution::new(
        id,
        &resolution,
        resolution_statement(&resolution, &suggestion),
    );
    if matches!(resolution.as_str(), "fork" | "mirror" | "successor") {
        detach_related_view(config, db, &suggestion, &resolution, &mut report)?;
    }
    db.unresolve_related(id)?;
    Ok(report)
}

/// Turn the view `suggestion.repo_*` back into a standalone bare repository
/// at its own path, rebuilt from its namespace in the canonical repository.
/// Views stored through it, and the worktrees of both, move with it.
fn detach_related_view(
    config: &Config,
    db: &Store,
    suggestion: &RelatedSuggestion,
    resolution: &str,
    report: &mut RelatedUnresolution,
) -> Result<()> {
    let subject_id = suggestion.repo_id;
    let subject_locator = &suggestion.repo_locator;
    let subject_path = &suggestion.repo_path;
    let subject_key = subject_locator.key();
    let forget_relationship = || -> Result<()> {
        match resolution {
            "fork" => db.delete_forks_of(subject_id),
            "successor" => db.delete_successor(&subject_key),
            _ => Ok(()),
        }
    };
    let Some(view) = read_repo_view_metadata(subject_path)? else {
        forget_relationship()?;
        report.notes.push(format!(
            "{subject_key} is not a namespace view, so only the relationship was removed"
        ));
        return Ok(());
    };
    let storage = view.canonical_path.clone();

    // Views whose parent chain passes through the subject are stored with it.
    let relationships = db.shared_git_dir_relationships()?;
    let parents = relationships
        .iter()
        .map(|relationship| {
            (
                relationship.dependent_repo_id,
                relationship.controlling_repo_id,
            )
        })
        .collect::<HashMap<_, _>>();
    let mut carried = Vec::new();
    for relationship in &relationships {
        let dependent = relationship.dependent_repo_id;
        if dependent == subject_id || carried.iter().any(|(id, _)| *id == dependent) {
            continue;
        }
        let mut seen = HashSet::new();
        let mut cursor = parents.get(&dependent).copied();
        let mut through_subject = false;
        while let Some(parent) = cursor {
            if parent == subject_id {
                through_subject = true;
                break;
            }
            if !seen.insert(parent) {
                break;
            }
            cursor = parents.get(&parent).copied();
        }
        if through_subject
            && let Some(carried_view) = read_repo_view_metadata(&relationship.dependent_path)?
        {
            carried.push((dependent, carried_view));
        }
    }
    let carried_prefixes = carried
        .iter()
        .map(|(_, carried_view)| carried_view.refs_prefix.clone())
        .collect::<Vec<_>>();
    let carried_roots = carried
        .iter()
        .map(|(_, carried_view)| locator_path(&config.dev_worktree_root, &carried_view.locator))
        .collect::<Vec<_>>();
    let own_root = locator_path(&config.dev_worktree_root, subject_locator);
    let own_heads = format!("{}/heads/", view.refs_prefix);
    let own_ns = git_namespace_for_refs_prefix(&view.refs_prefix);
    let within = |refname: &str, prefix: &str| refname.starts_with(&format!("{prefix}/"));

    // Plan the worktrees before changing anything.
    let mut moving = Vec::new();
    let mut plain_branches = Vec::new();
    for worktree in linked_worktrees(&storage)? {
        let branch = worktree.branch().map(str::to_string);
        let wt_ns = worktree_configured_namespace(&worktree.path);
        let own = worktree.path.starts_with(&own_root)
            || branch
                .as_deref()
                .is_some_and(|refname| within(refname, &view.refs_prefix))
            || (own_ns.is_some() && wt_ns == own_ns);
        let carried_worktree = carried_roots
            .iter()
            .any(|root| worktree.path.starts_with(root))
            || branch.as_deref().is_some_and(|refname| {
                carried_prefixes
                    .iter()
                    .any(|prefix| within(refname, prefix))
            });
        if !own && !carried_worktree {
            continue;
        }
        ensure_clean_checkout(&worktree.path)?;
        let head = match branch.as_deref() {
            Some(refname) if refname.starts_with(&own_heads) => Some(format!(
                "refs/heads/{}",
                refname.trim_start_matches(&own_heads)
            )),
            Some(refname) if refname.starts_with("refs/heads/") => {
                if wt_ns.is_some() {
                    Some(refname.to_string())
                } else {
                    // A view worktree made with --branch sits on a plain branch
                    // of the canonical repository; that branch comes along.
                    let namespaced =
                        format!("{own_heads}{}", refname.trim_start_matches("refs/heads/"));
                    if !git_dir_ref_exists(&storage, &namespaced)? {
                        if !plain_branches.iter().any(|plain| plain == refname) {
                            plain_branches.push(refname.to_string());
                        }
                    } else if git_dir_output(
                        &storage,
                        ["rev-parse", &namespaced],
                        "resolving branch",
                    )? != git_dir_output(
                        &storage,
                        ["rev-parse", refname],
                        "resolving branch",
                    )? {
                        bail!(
                            "worktree {} is on {refname}, which differs from {subject_key}'s own branch of that name; rename one first",
                            worktree.path.display()
                        );
                    }
                    Some(refname.to_string())
                }
            }
            other => other.map(str::to_string),
        };
        moving.push((worktree, head, own));
    }

    // Rebuild the repository beside the view and verify it before swapping.
    let remote_ns = repo_view_remote_name(&view);
    let mut refspecs = vec![
        format!("+{}/heads/*:refs/heads/*", view.refs_prefix),
        format!(
            "+{}/remotes/{remote_ns}/*:refs/remotes/origin/*",
            view.refs_prefix
        ),
        format!("+{}/tags/*:refs/tags/*", view.refs_prefix),
    ];
    refspecs.extend(
        carried_prefixes
            .iter()
            .map(|prefix| format!("+{prefix}/*:{prefix}/*")),
    );
    refspecs.extend(
        plain_branches
            .iter()
            .map(|refname| format!("+{refname}:{refname}")),
    );
    let expected_remote_prefix = format!("remotes/{remote_ns}/");
    let mut expected = refs_under(&storage, &view.refs_prefix)?
        .into_iter()
        .filter_map(|(refname, target)| {
            let rest = refname.strip_prefix(&format!("{}/", view.refs_prefix))?;
            let mapped = if let Some(branch) = rest.strip_prefix("heads/") {
                format!("refs/heads/{branch}")
            } else if let Some(remote) = rest.strip_prefix(&expected_remote_prefix) {
                format!("refs/remotes/origin/{remote}")
            } else if let Some(tag) = rest.strip_prefix("tags/") {
                format!("refs/tags/{tag}")
            } else {
                return None;
            };
            Some((mapped, target))
        })
        .collect::<Vec<_>>();
    for prefix in &carried_prefixes {
        expected.extend(refs_under(&storage, prefix)?);
    }
    let restoring = rebuild_repository(
        subject_path,
        &storage,
        &refspecs,
        &expected,
        &view.origin_url,
        &view.default_branch,
    )?;

    // Swap the rebuilt repository in for the view directory.
    replace_with(subject_path, &restoring, report)?;
    if !moving.is_empty() {
        configure_worktree_config(subject_path, config.worktree_use_relative_paths)?;
    }
    for (worktree, head, own) in &moving {
        relink_worktree(subject_path, worktree, &worktree.path, head.as_deref())?;
        if *own {
            let _ = run_git_in(
                &worktree.path,
                ["config", "--worktree", "--remove-section", "remote.fork"],
            );
            let _ = run_git_in(
                &worktree.path,
                ["config", "--worktree", "--unset-all", "core.namespace"],
            );
            let _ = run_git_in(
                &worktree.path,
                ["config", "--worktree", "--unset-all", "remote.pushDefault"],
            );
            apply_worktree_identity(&config.identities, subject_locator, &worktree.path)?;
        }
        report
            .worktrees
            .push(RelinkedWorktree::new(&worktree.path, head.clone()));
    }
    if !moving.is_empty() {
        configure_worktree_config(subject_path, config.worktree_use_relative_paths)?;
    }

    for (repo_id, mut carried_view) in carried {
        carried_view.canonical_locator = subject_locator.clone();
        carried_view.canonical_path = subject_path.clone();
        write_repo_view_metadata(&carried_view)?;
        db.set_canonical_identity(repo_id, Some(subject_locator))?;
        report.carried_views.push(carried_view.locator);
    }
    db.set_canonical_identity(subject_id, None)?;
    forget_relationship()?;

    // Only now drop the copied namespaces from the canonical repository.
    let mut stale = refs_under(&storage, &view.refs_prefix)?;
    for prefix in &carried_prefixes {
        stale.extend(refs_under(&storage, prefix)?);
    }
    delete_refs(
        &storage,
        &stale
            .into_iter()
            .map(|(refname, _)| refname)
            .collect::<Vec<_>>(),
    )?;
    report.restored_path = Some(subject_path.clone());
    Ok(())
}

/// Undo a `moved` resolution: rebuild the moved repository at its old path
/// from `refs/repo-manager/moved/<from>/`, move its worktrees back, and make
/// it its own repository again.
fn split_moved_repository(
    config: &Config,
    db: &Store,
    record: &RelatedMoveRecord,
) -> Result<RelatedUnresolution> {
    let into = &record.into;
    let from_key = record.from.key();
    let into_key = into.current.key();
    let mut report = RelatedUnresolution::new(
        record.id,
        "moved",
        RelatedKind::Moved.statement(&from_key, &into_key),
    );
    let prefix = repo_view_refs_prefix("moved", &record.from);
    let stored = refs_under(&into.path, &prefix)?;
    if stored.is_empty() {
        bail!(
            "{into_key} keeps nothing of {from_key} under {prefix}, so it cannot be split back out"
        );
    }
    match fs::symlink_metadata(&record.from_path) {
        Ok(metadata) if !metadata.file_type().is_symlink() => bail!(
            "{} exists and is not the alias of {into_key}; move it away first",
            record.from_path.display()
        ),
        _ => {}
    }

    // Worktrees that came from the moved repository: recorded by the move,
    // or (for older moves) still on one of its namespaced branches.
    let recorded = record
        .details
        .worktrees
        .iter()
        .map(|(from, to)| (to.clone(), from.clone()))
        .collect::<HashMap<_, _>>();
    let from_root = locator_path(&config.dev_worktree_root, &record.from);
    let into_root = locator_path(&config.dev_worktree_root, &into.current);
    let moved_heads = format!("{prefix}/heads/");
    let mut moving = Vec::new();
    let mut plain_branches = Vec::new();
    for worktree in linked_worktrees(&into.path)? {
        let branch = worktree.branch().map(str::to_string);
        let target = if let Some(original) = recorded.get(&worktree.path) {
            original.clone()
        } else if branch
            .as_deref()
            .is_some_and(|refname| refname.starts_with(&format!("{prefix}/")))
        {
            match worktree.path.strip_prefix(&into_root) {
                Ok(relative) => from_root.join(relative),
                Err(_) => worktree.path.clone(),
            }
        } else {
            continue;
        };
        ensure_clean_checkout(&worktree.path)?;
        if target != worktree.path && fs::symlink_metadata(&target).is_ok() {
            bail!(
                "cannot move worktree {} back to {}: the destination exists",
                worktree.path.display(),
                target.display()
            );
        }
        let head = match branch.as_deref() {
            Some(refname) if refname.starts_with(&moved_heads) => Some(format!(
                "refs/heads/{}",
                refname.trim_start_matches(&moved_heads)
            )),
            Some(refname) if refname.starts_with("refs/heads/") => {
                if !plain_branches.iter().any(|plain| plain == refname) {
                    plain_branches.push(refname.to_string());
                }
                Some(refname.to_string())
            }
            other => other.map(str::to_string),
        };
        moving.push((worktree, target, head));
    }

    let mut refspecs = vec![
        format!("+{prefix}/heads/*:refs/heads/*"),
        format!("+{prefix}/remotes/origin/*:refs/remotes/origin/*"),
        format!("+{prefix}/tags/*:refs/tags/*"),
    ];
    for refname in &plain_branches {
        // The returning worktree's current branch wins over the copy kept
        // in the namespace at move time.
        refspecs.push(format!(
            "^{moved_heads}{}",
            refname.trim_start_matches("refs/heads/")
        ));
        refspecs.push(format!("+{refname}:{refname}"));
    }
    let expected = stored
        .iter()
        .filter_map(|(refname, target)| {
            let rest = refname.strip_prefix(&format!("{prefix}/"))?;
            let mapped = if let Some(branch) = rest.strip_prefix("heads/") {
                // Plain branches checked out by returning worktrees win.
                if plain_branches.contains(&format!("refs/heads/{branch}")) {
                    return None;
                }
                format!("refs/heads/{branch}")
            } else if let Some(remote) = rest.strip_prefix("remotes/origin/") {
                format!("refs/remotes/origin/{remote}")
            } else if let Some(tag) = rest.strip_prefix("tags/") {
                format!("refs/tags/{tag}")
            } else {
                return None;
            };
            Some((mapped, target.clone()))
        })
        .collect::<Vec<_>>();
    let origin_url = remote_url_for_locator(git_origin_url(&into.path)?.as_deref(), &record.from);
    let default_branch = local_head_branch(&into.path).unwrap_or_else(|| "main".into());
    let restoring = rebuild_repository(
        &record.from_path,
        &into.path,
        &refspecs,
        &expected,
        &origin_url,
        &default_branch,
    )?;

    if fs::symlink_metadata(&record.from_path).is_ok() {
        fs::remove_file(&record.from_path)
            .with_context(|| format!("removing alias {}", record.from_path.display()))?;
    }
    fs::rename(&restoring, &record.from_path).with_context(|| {
        format!(
            "moving rebuilt repository into {}",
            record.from_path.display()
        )
    })?;
    if !moving.is_empty() {
        configure_worktree_config(&record.from_path, config.worktree_use_relative_paths)?;
    }
    for (worktree, target, head) in &moving {
        relink_worktree(&record.from_path, worktree, target, head.as_deref())?;
        apply_worktree_identity(&config.identities, &record.from, target)?;
        report
            .worktrees
            .push(RelinkedWorktree::new(target, head.clone()));
    }
    if !moving.is_empty() {
        configure_worktree_config(&record.from_path, config.worktree_use_relative_paths)?;
        remove_empty_dirs(&into_root, &config.dev_worktree_root);
    }

    db.split_moved_repo(record, &record.from_path)?;
    delete_refs(
        &into.path,
        &stored
            .into_iter()
            .map(|(refname, _)| refname)
            .collect::<Vec<_>>(),
    )?;
    if !record.details.imported_branches.is_empty() {
        report.notes.push(format!(
            "branches the move created in {into_key} stay there: {}",
            record.details.imported_branches.join(", ")
        ));
    }
    if record.details.worktrees.is_empty() && moving.is_empty() {
        report.notes.push(format!(
            "no worktree of {into_key} came from {from_key}; any that did and now sits on a plain branch stays"
        ));
    }
    report.restored_path = Some(record.from_path.clone());
    Ok(report)
}

/// Refs under `prefix/` in `git_dir` as `(refname, object)`.
fn refs_under(git_dir: &Path, prefix: &str) -> Result<Vec<(String, String)>> {
    let output = git_output(
        git_dir,
        [
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            &format!("{prefix}/"),
        ],
        "listing refs",
    )?;
    Ok(output
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(refname, object)| (refname.to_string(), object.to_string()))
        .collect())
}

fn delete_refs(git_dir: &Path, refnames: &[String]) -> Result<()> {
    if refnames.is_empty() {
        return Ok(());
    }
    let mut child = git_dir_command(git_dir)
        .args(["update-ref", "--no-deref", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("deleting refs in {}", git_dir.display()))?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .context("opening git update-ref stdin")?;
        for refname in refnames {
            writeln!(stdin, "delete {refname}")?;
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("git update-ref --stdin failed with status {status}");
    }
    Ok(())
}

/// Build a bare repository next to `path` from `refspecs` fetched out of
/// `source`, check that every `(refname, object)` in `expected` arrived,
/// and point it at `origin_url`. Returns the new repository's path; on any
/// failure it is removed and nothing else has changed.
fn rebuild_repository(
    path: &Path,
    source: &Path,
    refspecs: &[String],
    expected: &[(String, String)],
    origin_url: &str,
    default_branch: &str,
) -> Result<PathBuf> {
    let parent = path.parent().context("repository path has no parent")?;
    let leaf = path
        .file_name()
        .context("repository path has no name")?
        .to_string_lossy();
    let restoring = parent.join(format!(
        ".repo-manager-restoring-{leaf}-{}",
        std::process::id()
    ));
    if fs::symlink_metadata(&restoring).is_ok() {
        fs::remove_dir_all(&restoring)?;
    }
    fs::create_dir_all(parent)?;
    let result = (|| -> Result<()> {
        let restoring_arg = restoring.display().to_string();
        run_git_in(
            parent,
            ["init", "--bare", "--quiet", restoring_arg.as_str()],
        )?;
        let status = git_dir_command(&restoring)
            .args(["fetch", "--quiet", "--no-tags"])
            .arg(source)
            .args(refspecs)
            .status()
            .with_context(|| format!("copying refs from {}", source.display()))?;
        if !status.success() {
            bail!(
                "git fetch from {} failed with status {status}",
                source.display()
            );
        }
        for (refname, object) in expected {
            let copied = git_dir_output(
                &restoring,
                ["rev-parse", "-q", "--verify", refname],
                "verifying copy",
            )
            .unwrap_or_default();
            if copied.trim() != object {
                bail!("{refname} did not arrive intact from {}", source.display());
            }
        }
        run_git_in(&restoring, ["config", "remote.origin.url", origin_url])?;
        run_git_in(
            &restoring,
            [
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        )?;
        let head = format!("refs/heads/{default_branch}");
        let head = if git_dir_ref_exists(&restoring, &head)? {
            Some(head)
        } else {
            refs_under(&restoring, "refs/heads")?
                .into_iter()
                .next()
                .map(|(refname, _)| refname)
        };
        if let Some(head) = head {
            run_git_in(&restoring, ["symbolic-ref", "HEAD", head.as_str()])?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&restoring);
        return Err(error);
    }
    Ok(restoring)
}

/// Put the rebuilt repository `restoring` at `path`, where a view
/// directory is. A view holding anything besides its metadata is kept as a
/// replaced-checkout backup.
fn replace_with(path: &Path, restoring: &Path, report: &mut RelatedUnresolution) -> Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        let only_metadata = fs::read_dir(path)?
            .filter_map(|entry| entry.ok())
            .all(|entry| entry.file_name() == REPO_VIEW_METADATA_FILE);
        if only_metadata {
            fs::remove_dir_all(path)?;
        } else {
            let backup = unique_backup_path(path)?;
            fs::rename(path, &backup)?;
            report.notes.push(format!(
                "the view directory held more than its metadata; kept at {}",
                backup.display()
            ));
        }
    }
    fs::rename(restoring, path)
        .with_context(|| format!("moving rebuilt repository into {}", path.display()))
}

fn prompt_yes_no(question: &str) -> Result<bool> {
    loop {
        eprint!("{question} [y/N]: ");
        io::stderr().flush().context("flushing prompt")?;
        match read_prompt_line()?.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "" | "n" | "no" => return Ok(false),
            _ => eprintln!("enter y or n"),
        }
    }
}

fn output_related_unresolution(output: &Output, report: &RelatedUnresolution) -> Result<()> {
    if output.json {
        return print_json(report);
    }
    println!(
        "unresolved #{}: {} (was {})",
        report.id, report.statement, report.previous
    );
    if let Some(path) = &report.restored_path {
        println!("restored standalone repository: {}", path.display());
    }
    for view in &report.carried_views {
        println!("moved stored view with it: {}", view.key());
    }
    for worktree in &report.worktrees {
        match &worktree.head {
            Some(head) => println!("worktree {} -> {head}", worktree.path.display()),
            None => println!("worktree {} (detached)", worktree.path.display()),
        }
    }
    for note in &report.notes {
        println!("note: {note}");
    }
    println!("the suggestion is open again; see `repo related list`");
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct SuccessorRecord {
    old_ref: String,
    new_locator: Locator,
}

#[derive(Debug, Clone, Serialize)]
struct RelatedRestructure {
    /// The related set's canonical repository, holding the only bare Git
    /// directory.
    canonical_locator: Locator,
    canonical_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    view: Option<SharedGitDirResolution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    successor: Option<SuccessorRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    moved: Option<MovedFold>,
    /// Views that were stored in the subject's Git directory and now live
    /// in the canonical repository.
    rehomed_views: Vec<Locator>,
    worktrees: Vec<RelinkedWorktree>,
}

#[derive(Debug, Clone, Serialize)]
struct MovedFold {
    alias_path: PathBuf,
    alias_target: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup_path: Option<PathBuf>,
    /// Branches of the moved repository created in the canonical one.
    imported_branches: Vec<String>,
    /// Branches the canonical repository already had; the moved
    /// repository's versions stay under its `refs/repo-manager/moved/`
    /// namespace.
    namespaced_branches: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RelinkedWorktree {
    path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    /// The worktree was removed instead of moved; its branch was kept.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dropped: bool,
}

impl RelinkedWorktree {
    fn new(path: &Path, head: Option<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            head,
            dropped: false,
        }
    }

    fn dropped(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            head: None,
            dropped: true,
        }
    }
}

/// A moved worktree whose destination is already taken.
#[derive(Debug, Clone)]
struct WorktreeConflict {
    worktree: LinkedWorktree,
    destination: PathBuf,
    /// Suggested new name: the old name plus the old owner.
    default_name: String,
    /// Where the worktree's branch ends up if the worktree is dropped.
    branch_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorktreeConflictChoice {
    /// Move the worktree to this sibling name instead.
    Rename(String),
    /// Remove the (clean) worktree; its branch is kept.
    Drop,
    Abort,
}

/// Decides a [`WorktreeConflict`]; the second argument validates a rename
/// and returns the resulting path.
type WorktreeConflictResolver<'a> = dyn FnMut(&WorktreeConflict, &dyn Fn(&str) -> Result<PathBuf>) -> Result<WorktreeConflictChoice>
    + 'a;

fn prompt_worktree_conflict(
    conflict: &WorktreeConflict,
    check_name: &dyn Fn(&str) -> Result<PathBuf>,
) -> Result<WorktreeConflictChoice> {
    let source = &conflict.worktree.path;
    let branch = conflict
        .worktree
        .branch()
        .map_or_else(|| "detached".to_string(), |refname| refname.to_string());
    eprintln!();
    eprintln!("worktree {} ({branch}) would move to", source.display());
    eprintln!(
        "  {}, which already exists.",
        conflict.destination.display()
    );
    eprintln!("  1. rename: move it next to that worktree under another name");
    match &conflict.branch_note {
        Some(note) => eprintln!("  2. drop: remove this worktree; {note}"),
        None => eprintln!("  2. drop: remove this worktree"),
    }
    eprintln!("  3. abort: change nothing");
    loop {
        eprint!("choice [1-3, rename, drop, abort]: ");
        io::stderr().flush().context("flushing prompt")?;
        match parse_worktree_conflict_answer(&read_prompt_line()?) {
            Some(WorktreeConflictChoice::Rename(_)) => loop {
                eprint!("new name [{}]: ", conflict.default_name);
                io::stderr().flush().context("flushing prompt")?;
                let answer = read_prompt_line()?;
                let name = match answer.trim() {
                    "" => conflict.default_name.clone(),
                    name => name.to_string(),
                };
                match check_name(&name) {
                    Ok(_) => return Ok(WorktreeConflictChoice::Rename(name)),
                    Err(error) => eprintln!("{error:#}"),
                }
            },
            Some(choice) => return Ok(choice),
            None => eprintln!("enter rename, drop, or abort"),
        }
    }
}

fn parse_worktree_conflict_answer(answer: &str) -> Option<WorktreeConflictChoice> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "1" | "r" | "rename" => Some(WorktreeConflictChoice::Rename(String::new())),
        "2" | "d" | "drop" => Some(WorktreeConflictChoice::Drop),
        "3" | "a" | "abort" => Some(WorktreeConflictChoice::Abort),
        _ => None,
    }
}

/// A linked worktree of a repository and the ref its HEAD names, if any.
#[derive(Debug, Clone)]
struct LinkedWorktree {
    path: PathBuf,
    branch: Option<String>,
}

impl LinkedWorktree {
    fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }
}

/// Linked worktrees of the repository at `repo_path`, excluding its main
/// worktree (or bare directory) and worktrees whose directory is gone.
fn linked_worktrees(repo_path: &Path) -> Result<Vec<LinkedWorktree>> {
    let output = git_output(
        repo_path,
        ["worktree", "list", "--porcelain"],
        "listing Git worktrees",
    )?;
    let mut worktrees = Vec::new();
    for block in output.split("\n\n").skip(1) {
        let mut path = None;
        let mut branch = None;
        let mut prunable = false;
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(value));
            } else if let Some(value) = line.strip_prefix("branch ") {
                branch = Some(value.to_string());
            } else if line.starts_with("prunable") {
                prunable = true;
            }
        }
        if let Some(path) = path
            && !prunable
        {
            worktrees.push(LinkedWorktree { path, branch });
        }
    }
    Ok(worktrees)
}

/// Re-attach `worktree` to the bare repository `git_dir` at `new_path`,
/// keeping its directory, index and worktree config: the administrative
/// directory moves into `git_dir/worktrees/`, HEAD is pointed at `head` when
/// given, and `git worktree repair` rewrites the links.
fn relink_worktree(
    git_dir: &Path,
    worktree: &LinkedWorktree,
    new_path: &Path,
    head: Option<&str>,
) -> Result<()> {
    // Resolve now: a relative admin path goes through the worktree directory.
    let old_admin = worktree_git_dir(&worktree.path)?;
    let old_admin = fs::canonicalize(&old_admin)
        .with_context(|| format!("resolving worktree admin dir {}", old_admin.display()))?;
    if new_path != worktree.path {
        if let Some(parent) = new_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&worktree.path, new_path).with_context(|| {
            format!(
                "moving worktree {} to {}",
                worktree.path.display(),
                new_path.display()
            )
        })?;
    }
    let name = old_admin
        .file_name()
        .ok_or_else(|| anyhow!("worktree admin dir has no name: {}", old_admin.display()))?
        .to_string_lossy()
        .into_owned();
    let admin_root = git_dir.join("worktrees");
    fs::create_dir_all(&admin_root)?;
    let mut new_admin = admin_root.join(&name);
    let mut suffix = 1;
    while fs::symlink_metadata(&new_admin).is_ok() {
        new_admin = admin_root.join(format!("{name}{suffix}"));
        suffix += 1;
    }
    fs::rename(&old_admin, &new_admin).with_context(|| {
        format!(
            "moving worktree admin dir {} to {}",
            old_admin.display(),
            new_admin.display()
        )
    })?;
    if let Some(head) = head {
        fs::write(new_admin.join("HEAD"), format!("ref: {head}\n"))?;
    }
    fs::write(
        new_path.join(".git"),
        format!("gitdir: {}\n", new_admin.display()),
    )?;
    fs::write(
        new_admin.join("gitdir"),
        format!("{}\n", new_path.join(".git").display()),
    )?;
    // `repair` reports every link it rewrites on stderr; that is expected here.
    let output = git_dir_command(git_dir)
        .args(["worktree", "repair"])
        .arg(new_path)
        .output()
        .with_context(|| format!("repairing worktree {}", new_path.display()))?;
    if !output.status.success() {
        bail!(
            "git worktree repair failed with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Move every namespace stored in `from`'s Git directory into `to`, the
/// bare repository that becomes their storage, and point the views at it.
/// Returns the locators of the moved views.
fn rehome_stored_views(
    db: &Store,
    from: &ManagedRepoRecord,
    to: &ManagedRepoRecord,
) -> Result<Vec<Locator>> {
    let stored_legacy = git_output(
        &from.path,
        ["for-each-ref", "--count=1", "refs/repo-manager/"],
        "listing stored namespaces",
    )?;
    let stored_namespaces = git_output(
        &from.path,
        ["for-each-ref", "--count=1", "refs/namespaces/"],
        "listing stored git namespaces",
    )?;
    if !stored_legacy.trim().is_empty() || !stored_namespaces.trim().is_empty() {
        let mut command = git_dir_command(&to.path);
        command
            .args(["fetch", "--no-tags", "--update-head-ok"])
            .arg(&from.path);
        if !stored_legacy.trim().is_empty() {
            command.arg("+refs/repo-manager/*:refs/repo-manager/*");
        }
        if !stored_namespaces.trim().is_empty() {
            command.arg("+refs/namespaces/*:refs/namespaces/*");
        }
        let status = command.status().with_context(|| {
            format!(
                "fetching stored namespaces from {} into {}",
                from.path.display(),
                to.path.display()
            )
        })?;
        if !status.success() {
            bail!("git fetch of stored namespaces failed with status {status}");
        }
    }

    let mut rehomed = Vec::new();
    for relationship in db.shared_git_dir_relationships()? {
        let Some(mut view) = read_repo_view_metadata(&relationship.dependent_path)? else {
            continue;
        };
        if comparable_path(&view.canonical_path) != comparable_path(&from.path)
            || rehomed.contains(&view.locator)
        {
            continue;
        }
        view.canonical_locator = to.current.clone();
        view.canonical_path = to.path.clone();
        write_repo_view_metadata(&view)?;
        rehomed.push(view.locator);
    }
    db.rename_canonical_identity(&from.current, &to.current)?;
    Ok(rehomed)
}

/// Bring the branches of `moved_path`, the old checkout of the repository
/// now at `canonical_path`, into the canonical repository. Every branch and
/// tag is kept under the `moved` namespace; branches the canonical
/// repository lacks are also created there. Returns `(imported, kept)`
/// branch names.
fn fold_moved_refs(
    moved_path: &Path,
    canonical_path: &Path,
    moved_locator: &Locator,
) -> Result<(Vec<String>, Vec<String>)> {
    let prefix = repo_view_refs_prefix("moved", moved_locator);
    let status = git_dir_command(canonical_path)
        .args(["fetch", "--no-tags"])
        .arg(moved_path)
        .arg(format!("+refs/heads/*:{prefix}/heads/*"))
        .arg(format!("+refs/remotes/origin/*:{prefix}/remotes/origin/*"))
        .arg(format!("+refs/tags/*:{prefix}/tags/*"))
        .status()
        .with_context(|| {
            format!(
                "fetching {} into {}",
                moved_path.display(),
                canonical_path.display()
            )
        })?;
    if !status.success() {
        bail!("git fetch from moved checkout failed with status {status}");
    }
    let heads_prefix = format!("{prefix}/heads/");
    let refs = git_dir_output(
        canonical_path,
        [
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            &heads_prefix,
        ],
        "listing moved branches",
    )?;
    let mut imported = Vec::new();
    let mut kept = Vec::new();
    for line in refs.lines() {
        let Some((refname, target)) = line.split_once(' ') else {
            continue;
        };
        let Some(branch) = refname.strip_prefix(&heads_prefix) else {
            continue;
        };
        let local = format!("refs/heads/{branch}");
        if git_dir_ref_exists(canonical_path, &local)? {
            kept.push(branch.to_string());
        } else {
            git_dir_update_ref(canonical_path, &local, target)?;
            imported.push(branch.to_string());
        }
    }
    Ok((imported, kept))
}

/// Remove `path` and its parents below `root` while they are empty
/// directories.
fn remove_empty_dirs(path: &Path, root: &Path) {
    let mut current = Some(path);
    while let Some(dir) = current {
        if !dir.starts_with(root) || dir == root || fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

/// Attach a fork or mirror to its canonical bare repository as a namespace
/// view: the dependent's refs live under `refs/repo-manager/<kind>s/<locator>/`
/// inside the canonical Git dir and the dependent path holds only the view
/// metadata. An existing standalone checkout at the dependent path has its
/// refs fetched into the namespace first and is then moved aside.
fn materialize_related_view(
    db: &Store,
    dependent_locator: &Locator,
    dependent_path: &Path,
    controlling_locator: &Locator,
    controlling_path: &Path,
    relationship: &str,
    identities: &IdentityMap,
) -> Result<SharedGitDirResolution> {
    materialize_view_in_storage(
        db,
        dependent_locator,
        dependent_path,
        controlling_locator,
        controlling_path,
        relationship,
        identities,
        true,
    )
}

/// [`materialize_related_view`], recording the dependent's relationship to
/// the storage repository only when `record_relationship` is set; callers
/// that relate the dependent to another parent record that themselves.
#[allow(clippy::too_many_arguments)]
fn materialize_view_in_storage(
    db: &Store,
    dependent_locator: &Locator,
    dependent_path: &Path,
    controlling_locator: &Locator,
    controlling_path: &Path,
    relationship: &str,
    identities: &IdentityMap,
    record_relationship: bool,
) -> Result<SharedGitDirResolution> {
    // Check before touching Git: a view written at the canonical path would
    // replace the canonical repository.
    if comparable_path(dependent_path) == comparable_path(controlling_path) {
        bail!(
            "dependent {} and canonical {} share the same checkout path {}; assign a distinct dependent path before repairing",
            dependent_locator.key(),
            controlling_locator.key(),
            controlling_path.display()
        );
    }
    if !controlling_path.exists() {
        bail!(
            "canonical bare repository does not exist: {}",
            controlling_path.display()
        );
    }
    if read_repo_view_metadata(controlling_path)?.is_some() {
        bail!(
            "canonical repository cannot be a repo-manager namespace view: {}",
            controlling_path.display()
        );
    }
    if !is_bare_repository(controlling_path)? {
        convert_standalone_checkout_to_bare_repository(controlling_path)?;
    }

    let controlling_origin = git_origin_url(controlling_path)?;
    let controlling_url =
        remote_url_for_locator(controlling_origin.as_deref(), controlling_locator);
    ensure_remote(controlling_path, "origin", &controlling_url)?;
    apply_repo_identity(identities, controlling_locator, controlling_path)?;
    let dependent_url = remote_url_for_locator(controlling_origin.as_deref(), dependent_locator);
    if dependent_path.exists() && read_repo_view_metadata(dependent_path)?.is_none() {
        fetch_existing_dependent_into_namespace(
            controlling_path,
            dependent_path,
            relationship,
            dependent_locator,
        )?;
    }
    let view = materialize_namespace_view(
        dependent_locator,
        dependent_path,
        controlling_locator,
        controlling_path,
        relationship,
        &dependent_url,
        identity_ssh_command(identities, dependent_locator)?.as_deref(),
    )?;
    let local_branch = format!("{}/heads/{}", view.refs_prefix, view.default_branch);
    let remote_ns = repo_view_remote_name(&view);
    let remote_branch = format!(
        "{}/remotes/{remote_ns}/{}",
        view.refs_prefix, view.default_branch
    );

    let controlling_id = db.upsert_repo(controlling_locator, controlling_path, None)?;
    let dependent_id = db.upsert_repo(
        dependent_locator,
        dependent_path,
        Some(&controlling_locator.key()),
    )?;
    if record_relationship {
        if relationship == "fork" {
            db.record_fork(dependent_id, controlling_id)?;
        } else {
            db.record_resolved_related(dependent_id, controlling_id, relationship)?;
        }
    }

    Ok(SharedGitDirResolution {
        dependent_locator: dependent_locator.clone(),
        controlling_locator: controlling_locator.clone(),
        dependent_path: dependent_path.to_path_buf(),
        controlling_path: controlling_path.to_path_buf(),
        dependent_remote: "origin".to_string(),
        dependent_url,
        local_branch,
        remote_branch,
    })
}

fn fetch_existing_dependent_into_namespace(
    controlling_path: &Path,
    dependent_path: &Path,
    relationship: &str,
    dependent_locator: &Locator,
) -> Result<()> {
    let refs_prefix = repo_view_refs_prefix(relationship, dependent_locator);
    let remote_ns = if relationship == "fork" {
        "fork"
    } else {
        "origin"
    };
    let heads_refspec = format!("+refs/heads/*:{refs_prefix}/heads/*");
    let remote_heads_refspec =
        format!("+refs/remotes/origin/*:{refs_prefix}/remotes/{remote_ns}/*");
    let tags_refspec = format!("+refs/tags/*:{refs_prefix}/tags/*");
    // A relinked worktree may already have one of these refs as HEAD.
    let status = git_dir_command(controlling_path)
        .args(["fetch", "--no-tags", "--update-head-ok"])
        .arg(dependent_path)
        .arg(heads_refspec)
        .arg(remote_heads_refspec)
        .arg(tags_refspec)
        .status()
        .with_context(|| {
            format!(
                "fetching existing dependent refs from {} into {}",
                dependent_path.display(),
                controlling_path.display()
            )
        })?;
    if !status.success() {
        bail!("git fetch from existing dependent failed with status {status}");
    }
    Ok(())
}

fn ensure_clean_checkout(path: &Path) -> Result<()> {
    let status = git_output(
        path,
        ["status", "--porcelain=v1", "--untracked-files=all"],
        "checking checkout cleanliness",
    )?;
    if !status.trim().is_empty() {
        bail!(
            "checkout has uncommitted or untracked changes and cannot be converted safely: {}",
            path.display()
        );
    }
    Ok(())
}

fn convert_standalone_checkout_to_bare_repository(path: &Path) -> Result<()> {
    ensure_clean_checkout(path)?;
    let expected_git_dir = path.join(".git");
    let actual_git_dir = git_dir(path)?;
    if comparable_path(&actual_git_dir) != comparable_path(&expected_git_dir)
        || !expected_git_dir.is_dir()
    {
        bail!(
            "checkout uses a shared Git directory and cannot be converted as a standalone repository: {}",
            path.display()
        );
    }

    let linked_worktrees = linked_worktree_paths(path)?
        .into_iter()
        .filter(|worktree_path| comparable_path(worktree_path) != comparable_path(path))
        .collect::<Vec<_>>();
    let backup_path = unique_backup_path(path)?;
    fs::rename(path, &backup_path).with_context(|| {
        format!(
            "moving existing checkout {} to {}",
            path.display(),
            backup_path.display()
        )
    })?;

    let backup_git_dir = backup_path.join(".git");
    if let Err(error) = fs::rename(&backup_git_dir, path).with_context(|| {
        format!(
            "moving Git directory {} to bare repository {}",
            backup_git_dir.display(),
            path.display()
        )
    }) {
        let _ = fs::rename(&backup_path, path);
        return Err(error);
    }

    let configure_result = (|| -> Result<()> {
        set_git_config_value(&path.join("config"), "core.bare", "true")?;
        unset_git_config_value(&path.join("config"), "core.worktree")?;
        for worktree_path in linked_worktrees {
            let worktree_arg = worktree_path.display().to_string();
            run_git_in(path, ["worktree", "repair", worktree_arg.as_str()])?;
        }
        Ok(())
    })();
    if let Err(error) = configure_result {
        let _ = fs::rename(path, &backup_git_dir);
        let _ = fs::rename(&backup_path, path);
        return Err(error);
    }

    fs::remove_dir_all(&backup_path)
        .with_context(|| format!("removing replaced checkout {}", backup_path.display()))?;
    Ok(())
}

fn unique_backup_path(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().context("fork path has no parent")?;
    let leaf = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("fork path has no UTF-8 leaf name")?;
    for index in 0..1000 {
        let candidate = parent.join(format!(
            ".repo-manager-replaced-{leaf}-{}-{index}",
            std::process::id()
        ));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    bail!("could not allocate backup path for {}", path.display())
}

fn warn_pending_related(db: &Store) -> Result<()> {
    let count = db.pending_related_count()?;
    if count > 0 {
        eprintln!(
            "repo-manager: {count} unresolved shared-history suggestion(s); run `repo related list`"
        );
    }
    Ok(())
}

#[derive(Debug)]
struct RateLimiter {
    min_interval: Option<Duration>,
    last_seen: HashMap<String, Instant>,
}

impl RateLimiter {
    fn new(requests_per_second: u32) -> Self {
        let min_interval = (requests_per_second > 0)
            .then(|| Duration::from_secs_f64(1.0 / f64::from(requests_per_second)));
        Self {
            min_interval,
            last_seen: HashMap::new(),
        }
    }

    fn allow(&mut self, key: &str) -> bool {
        let Some(min_interval) = self.min_interval else {
            return true;
        };
        let now = Instant::now();
        match self.last_seen.get(key) {
            Some(last_seen) if now.duration_since(*last_seen) < min_interval => false,
            _ => {
                self.last_seen.insert(key.to_string(), now);
                true
            }
        }
    }
}

#[derive(Debug)]
struct DaemonState {
    rate_limiter: Mutex<RateLimiter>,
    clone_starts: Mutex<HashMap<String, InProgressClone>>,
    clone_start_ttl: Duration,
}

impl DaemonState {
    fn new(rate_limit_per_second: u32, clone_start_ttl_minutes: u64) -> Self {
        Self {
            rate_limiter: Mutex::new(RateLimiter::new(rate_limit_per_second)),
            clone_starts: Mutex::new(HashMap::new()),
            clone_start_ttl: Duration::from_secs(clone_start_ttl_minutes.saturating_mul(60)),
        }
    }
}

#[derive(Debug)]
struct InProgressClone {
    event: CloneStartedEvent,
    started_at: Instant,
}

fn parse_rpc_endpoint(input: &str) -> Result<PathBuf> {
    let url = Url::parse(input).with_context(|| format!("invalid RPC endpoint URL: {input}"))?;
    match url.scheme() {
        "unix" => {
            let path = PathBuf::from(url.path());
            if path.as_os_str().is_empty() {
                bail!("unix RPC endpoint requires a socket path");
            }
            Ok(path)
        }
        scheme => bail!("unsupported RPC endpoint scheme: {scheme}; expected unix"),
    }
}

fn check_daemon_reachable(endpoint: &str) -> Result<()> {
    let path = parse_rpc_endpoint(endpoint)?;
    #[cfg(unix)]
    {
        UnixStream::connect(&path)
            .with_context(|| format!("connecting to repo-manager daemon at {endpoint}"))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        bail!("unix RPC endpoints are not supported on this platform")
    }
}

fn daemon_ping(config: &Config, output: &Output) -> Result<()> {
    check_daemon_reachable(&config.rpc_url)?;
    output_daemon_ping(
        output,
        &DaemonPingResult {
            action: "daemon-ping",
            rpc_url: config.rpc_url.clone(),
            reachable: true,
        },
    )
}

fn send_rpc_event(endpoint: &str, event: &RpcEvent) -> Result<()> {
    let mut message = Vec::new();
    event
        .to_proto()
        .encode_length_delimited(&mut message)
        .context("encoding RPC clone event")?;
    let path = parse_rpc_endpoint(endpoint)?;
    #[cfg(unix)]
    {
        let mut stream = UnixStream::connect(path)?;
        stream.write_all(&message)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        bail!("unix RPC endpoints are not supported on this platform")
    }
}

fn send_rpc_event_best_effort(endpoint: &str, event: &RpcEvent) -> bool {
    match send_rpc_event(endpoint, event) {
        Ok(()) => {
            debug!("sent RPC event to {endpoint}: {event:?}");
            true
        }
        Err(error) => {
            warn!("could not send RPC event to {endpoint}: {error:#}");
            false
        }
    }
}

fn run_daemon(config: &DaemonConfig, rpc_url: &str, args: DaemonArgs) -> Result<()> {
    let path = parse_rpc_endpoint(args.listen.as_deref().unwrap_or(rpc_url))?;
    let daemon_state = Arc::new(DaemonState::new(
        config.rpc_rate_limit_per_second,
        config.clone_start_ttl_minutes,
    ));
    spawn_clone_ttl_cleanup(Arc::clone(&daemon_state));
    if let Some(minimum_interval_seconds) = config.background_fetch_minimum_interval_seconds {
        spawn_background_fetch(config.clone(), minimum_interval_seconds);
    }
    run_unix_daemon(config, &path, daemon_state)
}

fn spawn_background_fetch(config: DaemonConfig, minimum_interval_seconds: u64) {
    thread::spawn(move || {
        let sleep_for = Duration::from_secs(minimum_interval_seconds.clamp(
            BACKGROUND_FETCH_MIN_WAKE_SECONDS,
            BACKGROUND_FETCH_MAX_WAKE_SECONDS,
        ));
        loop {
            if let Err(error) = background_fetch_once(&config, minimum_interval_seconds) {
                warn!("background fetch pass failed: {error:#}");
            }
            thread::sleep(sleep_for);
        }
    });
}

fn background_fetch_once(config: &DaemonConfig, minimum_interval_seconds: u64) -> Result<usize> {
    let store = Store::open(&config.state)?;
    let now = epoch_seconds()?;
    let candidates = store.background_fetch_candidates(now, minimum_interval_seconds)?;
    let mut fetched = 0;
    for candidate in candidates {
        if !candidate.path.exists() {
            store.record_background_fetch(
                candidate.repo_id,
                now,
                minimum_interval_seconds,
                false,
                Some("tracked repository path does not exist"),
            )?;
            continue;
        }
        match background_fetch_repo(config, &store, &candidate.path) {
            Ok(changed) => {
                store.record_background_fetch(
                    candidate.repo_id,
                    epoch_seconds()?,
                    minimum_interval_seconds,
                    changed,
                    None,
                )?;
                fetched += 1;
                debug!(
                    "background fetched {} changed={changed}",
                    candidate.locator.key()
                );
            }
            Err(error) => {
                warn!(
                    "background fetch failed for {} at {}: {error:#}",
                    candidate.locator.key(),
                    candidate.path.display()
                );
                store.record_background_fetch(
                    candidate.repo_id,
                    epoch_seconds()?,
                    minimum_interval_seconds,
                    false,
                    Some(&error.to_string()),
                )?;
            }
        }
    }
    Ok(fetched)
}

fn background_fetch_repo(config: &DaemonConfig, store: &Store, path: &Path) -> Result<bool> {
    if let Some(mut view) = read_repo_view_metadata(path)? {
        let _ = migrate_repo_view_to_git_namespace(&mut view, config.keep_default_branch_updated)?;
        let before = git_ref_fingerprint_under(&view.canonical_path, &view.refs_prefix)?;
        let ssh_command = identity_ssh_command(&config.identities, &view.locator)?;
        fetch_repo_view_with_timeout(
            &view,
            "origin",
            ssh_command.as_deref(),
            Some(BACKGROUND_FETCH_TIMEOUT),
        )?;
        let synced = if view.relationship == "fork" {
            sync_fork_default_branch(
                &mut view,
                config.keep_default_branch_updated,
                config.keep_default_branches_aligned,
                ssh_command.as_deref(),
                Some(BACKGROUND_FETCH_TIMEOUT),
            )?
        } else {
            false
        };
        ensure_repo_view_default_branch(&view)?;
        let after = git_ref_fingerprint_under(&view.canonical_path, &view.refs_prefix)?;
        return Ok(synced || before != after);
    }

    let before = git_ref_fingerprint(path)?;
    if is_bare_repository(path)? {
        background_fetch_bare_repo(path)?;
        let _ = refresh_canonical_origin_head(path, Some(BACKGROUND_FETCH_TIMEOUT));
    } else {
        run_git_in_with_timeout(
            path,
            ["fetch", "--all", "--prune"],
            Some(BACKGROUND_FETCH_TIMEOUT),
        )?;
    }
    let after = git_ref_fingerprint(path)?;
    sync_dependent_fork_views(config, store, path)?;
    Ok(before != after)
}

fn sync_dependent_fork_views(
    config: &DaemonConfig,
    store: &Store,
    canonical_path: &Path,
) -> Result<()> {
    let canonical_cmp = comparable_path(canonical_path);
    for relationship in store.shared_git_dir_relationships()? {
        if relationship.relationship != "fork" {
            continue;
        }
        let Ok(Some(mut view)) = read_repo_view_metadata(&relationship.dependent_path) else {
            continue;
        };
        if comparable_path(&view.canonical_path) != canonical_cmp {
            continue;
        }
        if let Err(error) =
            migrate_repo_view_to_git_namespace(&mut view, config.keep_default_branch_updated)
        {
            warn!(
                "could not migrate fork view {} to git namespace: {error:#}",
                view.locator.key()
            );
            continue;
        }
        let ssh_command = identity_ssh_command(&config.identities, &view.locator)
            .ok()
            .flatten();
        if let Err(error) = sync_fork_default_branch(
            &mut view,
            config.keep_default_branch_updated,
            config.keep_default_branches_aligned,
            ssh_command.as_deref(),
            Some(BACKGROUND_FETCH_TIMEOUT),
        ) {
            warn!(
                "could not sync fork view {} from canonical {}: {error:#}",
                view.locator.key(),
                canonical_path.display()
            );
        }
    }
    Ok(())
}

fn git_ref_fingerprint_under(git_dir: &Path, prefix: &str) -> Result<String> {
    git_dir_output(
        git_dir,
        ["for-each-ref", "--format=%(refname) %(objectname)", prefix],
        "reading view refs",
    )
}

fn background_fetch_bare_repo(path: &Path) -> Result<()> {
    for remote in git_remotes(path)? {
        fetch_remote_updating_refs(path, &remote.name, Some(BACKGROUND_FETCH_TIMEOUT))?;
    }
    Ok(())
}

/// Fetch `remote` into `path`, updating remote-tracking refs when the repository is bare.
/// With `timeout`, a fetch that runs longer is stopped and reported as failed
/// (see `run_git_in_with_timeout`).
///
/// `git clone --bare` records no `remote.origin.fetch` refspec, unlike
/// `--mirror`, so a plain `git fetch origin` in a bare repository advances only
/// FETCH_HEAD and no `refs/remotes/origin/*` ever exists. Ensure the standard
/// refspec before fetching so `origin` behaves as in a non-bare clone:
/// `refs/remotes/origin/*` tracks upstream and `refs/heads/*` stay local
/// branches owned by the worktrees. Fetching straight into `refs/heads/*`
/// would be refused for any branch checked out in a worktree and would clobber
/// unpushed local commits elsewhere.
fn fetch_remote_updating_refs(path: &Path, remote: &str, timeout: Option<Duration>) -> Result<()> {
    if !is_bare_repository(path)? {
        return run_git_in_with_timeout(path, ["fetch", "--prune", remote], timeout);
    }
    if remote == "origin" {
        ensure_tracking_refspec(path, remote)?;
        run_git_in_with_timeout(path, ["fetch", "--prune", remote], timeout)
    } else {
        let heads_refspec = format!("+refs/heads/*:refs/remotes/{remote}/*");
        let tags_refspec = format!("+refs/tags/*:refs/repo-manager/remotes/{remote}/tags/*");
        run_git_in_with_timeout(
            path,
            ["fetch", "--prune", remote, &heads_refspec, &tags_refspec],
            timeout,
        )
    }
}

/// Ensure `remote` fetches into `refs/remotes/<remote>/*`.
///
/// Writes the refspec a non-bare clone records for its origin. Returns whether
/// it was added; a repository without that remote is left untouched, since a
/// refspec with no URL would only break the next fetch.
fn ensure_tracking_refspec(cwd: &Path, remote: &str) -> Result<bool> {
    if git_remote_url(cwd, remote)?.is_none() {
        return Ok(false);
    }
    let key = format!("remote.{remote}.fetch");
    if git_output_optional(
        cwd,
        ["config", "--get-all", key.as_str()],
        "reading fetch refspec",
    )?
    .is_some()
    {
        return Ok(false);
    }
    let refspec = format!("+refs/heads/*:refs/remotes/{remote}/*");
    run_git_in(cwd, ["config", "--add", key.as_str(), refspec.as_str()])?;
    Ok(true)
}

/// Ensure `origin` has remote-tracking branches before a worktree is created.
///
/// A bare clone made without the refspec has no `refs/remotes/origin/*`, so
/// fetch once after adding it. This lets `git worktree add <path> <branch>`
/// resolve a branch that exists only upstream to `origin/<branch>` instead of
/// failing, and gives the checked-out branch an upstream to track.
fn ensure_origin_tracking_refs(canonical_path: &Path) -> Result<()> {
    if ensure_tracking_refspec(canonical_path, "origin")? {
        run_git_in(canonical_path, ["fetch", "--prune", "origin"])?;
    }
    Ok(())
}

/// Point `branch` at `remote`'s branch of the same name.
///
/// Written as config rather than `branch --set-upstream-to` because the remote
/// branch need not exist yet: a branch created locally gains its tracking ref
/// on first push, and `push.default=simple` then pushes to this upstream.
fn configure_branch_upstream(cwd: &Path, branch: &str, remote: &str) -> Result<()> {
    run_git_in(cwd, ["config", &format!("branch.{branch}.remote"), remote])?;
    run_git_in(
        cwd,
        [
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{branch}"),
        ],
    )
}

/// Track `origin/<branch>` from the branch checked out in a canonical worktree.
///
/// Git sets an upstream itself only when the branch is created from a
/// remote-tracking start point. A pre-existing local branch (every branch of a
/// bare clone) gets none, so set it explicitly when the same-named branch
/// exists on origin. A branch origin does not have is left without an
/// upstream on purpose: configuring one would make a plain `git push` create
/// the remote branch, and publishing is the user's call (`git push -u`).
fn configure_worktree_upstream(worktree_path: &Path) -> Result<WorktreeUpstream> {
    let Some(branch) = git_output_optional(
        worktree_path,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
        "reading worktree branch",
    )?
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty()) else {
        return Ok(WorktreeUpstream::Detached);
    };
    if !git_ref_exists(worktree_path, &format!("refs/remotes/origin/{branch}"))? {
        return Ok(WorktreeUpstream::LocalOnly { branch });
    }
    configure_branch_upstream(worktree_path, &branch, "origin")?;
    let upstream = format!("origin/{branch}");
    Ok(WorktreeUpstream::Tracking { branch, upstream })
}

/// Initialize the default-branch worktree for a freshly cloned repository.
///
/// A bare clone has no working tree of its own, so without this a clone leaves
/// nothing to edit and every repository needs a manual `repo worktree add`
/// before it is usable. Non-bare clones already have a working tree, and an
/// empty remote has no branch to check out; both return `None`.
fn init_default_branch_worktree(
    config: &Config,
    locator: &Locator,
    canonical_path: &Path,
    url: &str,
) -> Result<Option<PathBuf>> {
    if !is_bare_repository(canonical_path)? {
        return Ok(None);
    }
    let ssh_command = identity_ssh_command(&config.identities, locator)?;
    let Some(branch) = default_branch_for_clone(canonical_path, url, ssh_command.as_deref())?
    else {
        return Ok(None);
    };
    let worktree_path = locator_path(&config.dev_worktree_root, locator).join(&branch);
    if worktree_path.exists() {
        return Ok(Some(worktree_path));
    }
    fs::create_dir_all(
        worktree_path
            .parent()
            .context("worktree path has no parent")?,
    )?;
    let mut worktree_args = git_worktree_add_args(config.worktree_use_relative_paths);
    worktree_args.push(worktree_path.display().to_string());
    worktree_args.push(branch.clone());
    let worktree_arg_refs = worktree_args.iter().map(String::as_str);
    run_git_in(canonical_path, worktree_arg_refs)?;
    configure_worktree_config(canonical_path, config.worktree_use_relative_paths)?;
    configure_worktree_upstream(&worktree_path)?;
    Ok(Some(worktree_path))
}

/// Resolve the branch a fresh clone should check out.
///
/// The clone's own HEAD is authoritative, but it can name a branch that does
/// not exist locally, so fall back to the remote's advertised default and
/// finally give up rather than failing the clone.
fn default_branch_for_clone(
    path: &Path,
    url: &str,
    ssh_command: Option<&str>,
) -> Result<Option<String>> {
    let head = git_output_optional(
        path,
        ["symbolic-ref", "--short", "HEAD"],
        "reading clone HEAD",
    )?
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty());
    if let Some(branch) = head
        && git_ref_exists(path, &format!("refs/heads/{branch}"))?
    {
        return Ok(Some(branch));
    }
    if let Some(branch) = remote_default_branch_from_url(url, ssh_command)?
        && git_ref_exists(path, &format!("refs/heads/{branch}"))?
    {
        return Ok(Some(branch));
    }
    Ok(None)
}

fn git_ref_fingerprint(path: &Path) -> Result<String> {
    git_output(
        path,
        [
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
        "reading Git refs",
    )
}

fn epoch_seconds() -> Result<i64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?;
    Ok(duration.as_secs().min(i64::MAX as u64) as i64)
}

fn spawn_clone_ttl_cleanup(daemon_state: Arc<DaemonState>) {
    thread::spawn(move || {
        let sleep_for = daemon_state
            .clone_start_ttl
            .min(Duration::from_secs(60))
            .max(Duration::from_secs(1));
        loop {
            thread::sleep(sleep_for);
            if let Err(error) = prune_expired_clone_starts(&daemon_state) {
                warn!("could not prune expired clone-start events: {error:#}");
            }
        }
    });
}

fn prune_expired_clone_starts(daemon_state: &DaemonState) -> Result<usize> {
    let ttl = daemon_state.clone_start_ttl;
    let now = Instant::now();
    let mut clone_starts = daemon_state
        .clone_starts
        .lock()
        .map_err(|_| anyhow!("daemon clone-start lock poisoned"))?;
    let before = clone_starts.len();
    clone_starts.retain(|_key, clone| {
        let keep = now.duration_since(clone.started_at) < ttl;
        if !keep {
            debug!(
                "clone-start event expired for client {}: {} -> {}",
                clone.event.client_id,
                clone.event.locator.key(),
                clone.event.path.display()
            );
        }
        keep
    });
    let pruned = before - clone_starts.len();
    if pruned > 0 {
        debug!("pruned {pruned} expired clone-start event(s)");
    }
    Ok(pruned)
}

#[cfg(unix)]
fn run_unix_daemon(
    config: &DaemonConfig,
    path: &Path,
    daemon_state: Arc<DaemonState>,
) -> Result<()> {
    if path.exists() {
        fs::remove_file(path)
            .with_context(|| format!("removing stale RPC socket {}", path.display()))?;
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating RPC socket directory {}", parent.display()))?;
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("listening on {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting RPC socket permissions on {}", path.display()))?;
    println!("repo-manager daemon listening on unix://{}", path.display());
    for stream in listener.incoming() {
        let stream = stream.context("accepting unix RPC connection")?;
        let peer = unix_peer_description(&stream, path);
        let config = config.clone();
        let daemon_state = Arc::clone(&daemon_state);
        thread::spawn(move || {
            if let Err(error) = handle_rpc_stream(&config, stream, peer, daemon_state) {
                eprintln!("repo-manager daemon: {error:#}");
            }
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn run_unix_daemon(
    _config: &DaemonConfig,
    _path: &Path,
    _daemon_state: Arc<DaemonState>,
) -> Result<()> {
    bail!("unix RPC endpoints are not supported on this platform")
}

fn handle_rpc_stream<R: Read>(
    config: &DaemonConfig,
    mut stream: R,
    peer: String,
    daemon_state: Arc<DaemonState>,
) -> Result<()> {
    let mut message = Vec::new();
    stream
        .read_to_end(&mut message)
        .with_context(|| format!("reading RPC message from {peer}"))?;
    if message.is_empty() {
        return Ok(());
    }
    debug!("received RPC message from {peer}: {} bytes", message.len());
    let event = decode_rpc_event(&message)?;
    if allow_rpc_event(&daemon_state, &event, &peer)? {
        handle_rpc_event(config, &daemon_state, event)?;
    }

    Ok(())
}

fn decode_rpc_event(message: &[u8]) -> Result<RpcEvent> {
    let event = api::CloneEvent::decode_length_delimited(message).context("decoding RPC event")?;
    RpcEvent::from_proto(event)
}

fn allow_rpc_event(daemon_state: &DaemonState, event: &RpcEvent, peer: &str) -> Result<bool> {
    let mut limiter = daemon_state
        .rate_limiter
        .lock()
        .map_err(|_| anyhow!("RPC rate limiter lock poisoned"))?;
    let key = format!("{}:{}", event.client_id(), event.event_name());
    let allowed = limiter.allow(&key);
    if !allowed {
        warn!(
            "rate limited RPC message from client {} ({peer})",
            event.client_id()
        );
    }
    Ok(allowed)
}

#[cfg(unix)]
fn unix_peer_description(stream: &UnixStream, socket_path: &Path) -> String {
    let addr = stream
        .peer_addr()
        .ok()
        .and_then(|addr| addr.as_pathname().map(|path| path.display().to_string()))
        .unwrap_or_else(|| "unnamed-peer".to_string());
    format!("unix://{} peer={addr}", socket_path.display())
}

fn handle_rpc_event(
    config: &DaemonConfig,
    daemon_state: &DaemonState,
    event: RpcEvent,
) -> Result<()> {
    prune_expired_clone_starts(daemon_state)?;
    match event {
        RpcEvent::Started(event) => {
            debug!(
                "clone started from client {}: {} -> {} scan_root={}",
                event.client_id,
                event.locator.key(),
                event.path.display(),
                event.scan_root.display()
            );
            daemon_state
                .clone_starts
                .lock()
                .map_err(|_| anyhow!("daemon clone-start lock poisoned"))?
                .insert(
                    clone_event_key(&event.client_id, &event.locator, &event.path),
                    InProgressClone {
                        event,
                        started_at: Instant::now(),
                    },
                );
            Ok(())
        }
        RpcEvent::Finished(event) => {
            debug!(
                "clone finished from client {}: {} -> {} success={} scan_root={}",
                event.client_id,
                event.locator.key(),
                event.path.display(),
                event.success,
                event.scan_root.display()
            );
            let started = daemon_state
                .clone_starts
                .lock()
                .map_err(|_| anyhow!("daemon clone-start lock poisoned"))?
                .remove(&clone_event_key(
                    &event.client_id,
                    &event.locator,
                    &event.path,
                ));
            if event.success && config.detect_related && started.is_some() {
                review_related_history(config, &event.locator, &event.path, &event.scan_root)?;
            } else if event.success && config.detect_related {
                debug!(
                    "skipping related-history review for {} because no matching clone-start event was observed",
                    event.locator.key()
                );
            } else if event.success {
                debug!(
                    "skipping related-history review for {} because shared-history detection is disabled",
                    event.locator.key()
                );
            }
            Ok(())
        }
        RpcEvent::Cancelled(event) => {
            debug!(
                "clone cancelled from client {}: {} -> {} reason={} scan_root={}",
                event.client_id,
                event.locator.key(),
                event.path.display(),
                event.reason,
                event.scan_root.display()
            );
            daemon_state
                .clone_starts
                .lock()
                .map_err(|_| anyhow!("daemon clone-start lock poisoned"))?
                .remove(&clone_event_key(
                    &event.client_id,
                    &event.locator,
                    &event.path,
                ));
            Ok(())
        }
        RpcEvent::ManageRequested(event) => {
            debug!(
                "manage requested from client {}: {} -> {} scan_root={}",
                event.client_id,
                event.locator.key(),
                event.path.display(),
                event.scan_root.display()
            );
            if config.detect_related {
                review_related_history(config, &event.locator, &event.path, &event.scan_root)
            } else {
                debug!(
                    "skipping related-history review for {} because shared-history detection is disabled",
                    event.locator.key()
                );
                Ok(())
            }
        }
    }
}

fn clone_event_key(client_id: &str, locator: &Locator, path: &Path) -> String {
    format!("{}\n{}\n{}", client_id, locator.key(), path.display())
}

fn review_related_history(
    config: &DaemonConfig,
    locator: &Locator,
    path: &Path,
    scan_root: &Path,
) -> Result<()> {
    debug!(
        "reviewing related history for {} under client scan root {}",
        locator.key(),
        scan_root.display()
    );
    let store = Store::open(&config.state)?;
    let count = detect_related_history_under_code(&store, locator, path, scan_root)?;
    debug!(
        "related-history review for {} found {} candidate(s)",
        locator.key(),
        count
    );
    if count > 0 {
        notify_related_history(count, locator);
    }
    Ok(())
}

fn detect_related_history_under_code(
    store: &Store,
    locator: &Locator,
    path: &Path,
    scan_root: &Path,
) -> Result<usize> {
    let current_id = store.upsert_repo(locator, path, None)?;
    let current_roots = git_root_commits(path)?.into_iter().collect::<HashSet<_>>();
    if current_roots.is_empty() {
        return Ok(0);
    }
    let current_path = comparable_path(path);
    let mut detected = 0;

    for other_path in discover_git_repositories(scan_root)? {
        if comparable_path(&other_path) == current_path {
            continue;
        }
        let shared = shared_root_evidence(&current_roots, &other_path)?;
        if shared.is_empty() {
            continue;
        }
        let Some(other_locator) = repo_locator_from_origin(&other_path)? else {
            debug!(
                "skipping shared-history candidate without parseable origin: {}",
                other_path.display()
            );
            continue;
        };
        let other_id = store.upsert_repo(&other_locator, &other_path, None)?;
        store.record_related_history(current_id, other_id, &shared)?;
        detected += 1;
    }

    Ok(detected)
}

fn discover_git_repositories(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut repos = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        if is_git_repository_path(&path) {
            repos.push(path);
            continue;
        }
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) => {
                debug!(
                    "skipping unreadable scan directory {}: {error}",
                    path.display()
                );
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() || file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            if should_prune_scan_dir(&name) {
                continue;
            }
            stack.push(entry.path());
        }
    }
    repos.sort();
    Ok(repos)
}

fn is_git_repository_path(path: &Path) -> bool {
    path.join(REPO_VIEW_METADATA_FILE).is_file()
        || path.join(".git").exists()
        || (path.join("HEAD").is_file()
            && path.join("objects").is_dir()
            && path.join("refs").is_dir())
}

fn should_prune_scan_dir(name: &std::ffi::OsStr) -> bool {
    // A replaced-checkout backup is not a repository to manage or compare:
    // registering it would create a second record for a locator that now
    // belongs to its replacement. `repo check` verifies backups separately.
    name.to_str().is_some_and(|name| {
        matches!(name, ".git" | ".direnv" | ".jj" | "target" | "node_modules")
            || name.starts_with(REPLACED_BACKUP_PREFIX)
    })
}

fn repo_locator_from_origin(path: &Path) -> Result<Option<Locator>> {
    if let Some(view) = read_repo_view_metadata(path)? {
        return Ok(Some(view.locator));
    }
    let Some(origin) = git_origin_url(path)? else {
        return Ok(None);
    };
    let origin = git_expanded_url(path, &origin)?;
    match Locator::parse(&origin) {
        Ok(locator) => Ok(Some(locator)),
        Err(error) => {
            debug!(
                "origin for {} is not a locator-compatible Git URL: {error:#}",
                path.display()
            );
            Ok(None)
        }
    }
}

fn comparable_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn path_is_under(path: &Path, root: &Path) -> bool {
    comparable_path(path).starts_with(comparable_path(root))
}

fn git_root_commits(path: &Path) -> Result<Vec<String>> {
    git_lines(
        path,
        ["rev-list", "--max-parents=0", "--all"],
        "reading Git root commits",
    )
}

fn git_lines<const N: usize>(path: &Path, args: [&str; N], action: &str) -> Result<Vec<String>> {
    let output = git_command(path)
        .args(args)
        .output()
        .with_context(|| format!("{action} in {}", path.display()))?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let stdout = String::from_utf8(output.stdout).context("Git commits contain invalid UTF-8")?;
    Ok(stdout.lines().map(str::to_string).collect())
}

fn shared_root_evidence(current_roots: &HashSet<String>, other_path: &Path) -> Result<Vec<String>> {
    Ok(git_root_commits(other_path)?
        .into_iter()
        .filter(|object| current_roots.contains(object))
        .take(3)
        .map(|object| format!("shared root commit {}", short_hash(&object)))
        .collect())
}

fn short_hash(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}

#[cfg(not(test))]
fn notify_related_history(count: usize, locator: &Locator) {
    let body = format!(
        "{} shares Git history with {count} managed repo(s). Run `repo related list`.",
        locator.key()
    );
    match Command::new("notify-send")
        .arg("repo-manager")
        .arg(&body)
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => debug!("notify-send exited with {status}"),
        Err(error) => debug!("could not run notify-send: {error}"),
    }
}

#[cfg(test)]
fn notify_related_history(_count: usize, _locator: &Locator) {}

fn apply_filesystem_move(plan: &MovePlan) -> Result<()> {
    // Every precondition is checked before anything is renamed: a move touches
    // two directories and a failure between them would leave a clone and its
    // worktrees disagreeing about where they live.
    if read_repo_view_metadata(&plan.old_path)?.is_some() {
        bail!(
            "{} is a fork or mirror view; moving views is not supported",
            plan.old_path.display()
        );
    }
    let move_clone = plan.old_path != plan.new_path && plan.old_path.exists();
    if move_clone && plan.new_path.exists() {
        bail!(
            "cannot move {} to {}: destination already exists",
            plan.old_path.display(),
            plan.new_path.display()
        );
    }
    let move_worktrees = plan
        .worktrees
        .as_ref()
        .filter(|worktrees| worktrees.old_path.exists());
    if let Some(worktrees) = move_worktrees
        && worktrees.new_path.exists()
    {
        bail!(
            "cannot move worktrees {} to {}: destination already exists",
            worktrees.old_path.display(),
            worktrees.new_path.display()
        );
    }

    if move_clone {
        fs::create_dir_all(plan.new_path.parent().context("new path has no parent")?)?;
        fs::rename(&plan.old_path, &plan.new_path).with_context(|| {
            format!(
                "moving {} to {}",
                plan.old_path.display(),
                plan.new_path.display()
            )
        })?;
    }
    if let Some(worktrees) = move_worktrees {
        fs::create_dir_all(
            worktrees
                .new_path
                .parent()
                .context("new worktree path has no parent")?,
        )?;
        fs::rename(&worktrees.old_path, &worktrees.new_path).with_context(|| {
            format!(
                "moving worktrees {} to {}",
                worktrees.old_path.display(),
                worktrees.new_path.display()
            )
        })?;
        // A linked worktree and its clone record each other by path, in both
        // directions. Renaming either end leaves those pointers dangling, so Git has
        // to be told: without this, `git status` inside a moved worktree fails outright.
        repair_worktrees(&plan.new_path, &worktrees.new_path)?;
    }

    for alias in &plan.aliases {
        if alias.alias_path == alias.target_path {
            continue;
        }
        if alias.alias_path.exists() || alias.alias_path.is_symlink() {
            if alias.alias_path.is_dir() && !alias.alias_path.is_symlink() {
                continue;
            }
            fs::remove_file(&alias.alias_path)
                .with_context(|| format!("removing old alias {}", alias.alias_path.display()))?;
        }
        fs::create_dir_all(
            alias
                .alias_path
                .parent()
                .context("alias path has no parent")?,
        )?;
        symlink_dir(&alias.target_path, &alias.alias_path)?;
    }
    Ok(())
}

#[cfg(unix)]
fn symlink_dir(target: &Path, alias: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, alias)
        .with_context(|| format!("symlinking {} -> {}", alias.display(), target.display()))
}

#[cfg(windows)]
fn symlink_dir(target: &Path, alias: &Path) -> Result<()> {
    std::os::windows::fs::symlink_dir(target, alias)
        .with_context(|| format!("symlinking {} -> {}", alias.display(), target.display()))
}

/// Re-point Git at every worktree beneath `worktree_root` after a move.
///
/// `git worktree repair` rewrites the gitdir pointers each end holds for the other,
/// honoring `worktree.useRelativePaths`. A repository with no worktrees is the
/// common case and does nothing.
fn repair_worktrees(clone_path: &Path, worktree_root: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(worktree_root) else {
        return Ok(());
    };

    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // A linked worktree always has a `.git` file pointing at its admin directory.
        if path.join(".git").is_file() {
            paths.push(path);
        }
    }

    if paths.is_empty() {
        return Ok(());
    }

    let mut args: Vec<std::ffi::OsString> = vec!["worktree".into(), "repair".into()];
    args.extend(paths.iter().map(|path| path.clone().into_os_string()));
    run_git_in(clone_path, args)?;

    // Git derives a linked worktree's location from the gitdir pointer, so
    // `core.worktree` in its per-worktree config is redundant at best. Left over
    // from an older layout, it is an absolute path to the old location and every
    // Git command inside the moved worktree fails with `Invalid path <old location>`
    // even though both pointers are correct. Dropping it, rather than rewriting it,
    // also keeps the tree free of host-specific absolute paths. It is edited through
    // the config file because `git config --worktree` runs inside the worktree and
    // is refused while the stale value is still there.
    for path in &paths {
        let worktree_config = worktree_git_dir(path)?.join("config.worktree");
        if worktree_config.is_file() {
            unset_git_config_value(&worktree_config, "core.worktree")?;
        }
    }

    Ok(())
}

/// Every locator a moved repository was known by: its history and the locator
/// the move left.
fn moved_from(historical: Vec<Locator>, plan: &MovePlan) -> Vec<Locator> {
    let mut locators = historical;
    locators.push(plan.old_locator.clone());
    locators
}

/// Point the remotes of a moved repository at its new locator.
///
/// Every `url` and `pushurl` that names one of `moved_from` is rewritten in
/// its own URL form, so an SSH remote stays SSH and keeps the host alias that
/// `insteadOf` rules and SSH configuration select keys by. Remotes that name
/// another repository, such as forks and upstreams, are left alone.
///
/// `origin` always ends at the new locator. `explicit_origin_url`, a URL the
/// user typed, is used exactly. Without it, `origin` keeps its own URL form,
/// or, if it is missing, gets the form `repo clone` uses for a bare locator.
fn retarget_moved_remotes(
    cwd: &Path,
    moved_from: &[Locator],
    new_locator: &Locator,
    explicit_origin_url: Option<&str>,
) -> Result<Vec<RemoteRewrite>> {
    let original_origin_url = git_origin_url(cwd)?;
    let mut rewrites: Vec<RemoteRewrite> = Vec::new();
    for (key, url) in git_remote_url_entries(cwd)? {
        let Ok(locator) = Locator::parse(&url) else {
            continue;
        };
        if &locator == new_locator || !moved_from.contains(&locator) {
            continue;
        }
        let new_url = remote_url_for_locator(Some(&url), new_locator);
        run_git_in(
            cwd,
            [
                "config",
                "--local",
                "--fixed-value",
                "--replace-all",
                &key.config_key(),
                &new_url,
                &url,
            ],
        )?;
        if !rewrites.iter().any(|rewrite| rewrite.remote == key.remote) {
            rewrites.push(RemoteRewrite {
                remote: key.remote,
                old_locator: Some(locator),
                new_locator: new_locator.clone(),
            });
        }
    }

    let origin_url = git_origin_url(cwd)?;
    let target_origin_url = match (explicit_origin_url, origin_url.as_deref()) {
        (Some(explicit), _) => explicit.to_string(),
        (None, Some(current)) if Locator::parse(current).ok().as_ref() == Some(new_locator) => {
            current.to_string()
        }
        (None, current) => remote_url_for_locator(current, new_locator),
    };
    if origin_url.as_deref() != Some(target_origin_url.as_str()) {
        ensure_remote(cwd, "origin", &target_origin_url)?;
        if original_origin_url.is_some()
            && !rewrites.iter().any(|rewrite| rewrite.remote == "origin")
        {
            rewrites.push(RemoteRewrite {
                remote: "origin".to_string(),
                old_locator: original_origin_url
                    .as_deref()
                    .and_then(|url| Locator::parse(url).ok()),
                new_locator: new_locator.clone(),
            });
        }
    }
    Ok(rewrites)
}

/// One `remote.<name>.url` or `remote.<name>.pushurl` key.
struct RemoteUrlKey {
    remote: String,
    variable: &'static str,
}

impl RemoteUrlKey {
    fn config_key(&self) -> String {
        format!("remote.{}.{}", self.remote, self.variable)
    }
}

/// Every URL and push URL in the repository's own config, one entry per value.
fn git_remote_url_entries(cwd: &Path) -> Result<Vec<(RemoteUrlKey, String)>> {
    let Some(stdout) = git_output_optional(
        cwd,
        [
            "config",
            "--local",
            "--get-regexp",
            r"^remote\..*\.(url|pushurl)$",
        ],
        "reading Git remote URLs",
    )?
    else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    for line in stdout.lines() {
        let Some((key, url)) = line.split_once(' ') else {
            continue;
        };
        let Some((remote, variable)) = key
            .strip_prefix("remote.")
            .and_then(|key| key.rsplit_once('.'))
        else {
            continue;
        };
        let variable = match variable {
            "url" => "url",
            "pushurl" => "pushurl",
            _ => continue,
        };
        let url = url.trim();
        if remote.is_empty() || url.is_empty() {
            continue;
        }
        entries.push((
            RemoteUrlKey {
                remote: remote.to_string(),
                variable,
            },
            url.to_string(),
        ));
    }
    Ok(entries)
}

fn ensure_remote(cwd: &Path, name: &str, url: &str) -> Result<()> {
    if git_remote_url(cwd, name)?.is_some() {
        run_git_in(cwd, ["remote", "set-url", name, url])
    } else {
        run_git_in(cwd, ["remote", "add", name, url])
    }
}

fn sanitize_remote_name(value: &str) -> String {
    let mut sanitized = String::with_capacity(value.len());
    let mut previous_was_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_') {
            sanitized.push(ch);
            previous_was_dash = false;
        } else if !previous_was_dash {
            sanitized.push('-');
            previous_was_dash = true;
        }
    }
    sanitized.trim_matches('-').to_string()
}

fn remote_url_for_locator(existing_url: Option<&str>, locator: &Locator) -> String {
    if let Some(existing_url) = existing_url {
        let trimmed = existing_url.trim();
        let suffix = if trimmed.trim_end_matches('/').ends_with(".git") {
            ".git"
        } else {
            ""
        };

        if let Some((prefix, _)) = trimmed.split_once(':')
            && parse_scp_like(trimmed).is_some()
        {
            return format!("{prefix}:{}{suffix}", locator.remote_path);
        }

        if let Ok(mut url) = Url::parse(trimmed)
            && url.scheme() == "file"
        {
            url.set_path(&format!("/{}{}", locator.remote_path, suffix));
            return url.to_string();
        }

        if let Ok(mut url) = Url::parse(trimmed)
            && matches!(url.scheme(), "git" | "http" | "https" | "ssh")
        {
            let (host, port) = split_authority_port(&locator.authority);
            if url.set_host(Some(host)).is_ok() && url.set_port(port).is_ok() {
                url.set_path(&format!("/{}{}", locator.remote_path, suffix));
                return url.to_string();
            }
        }
    }

    if split_authority_port(&locator.authority).1.is_some() {
        format!("ssh://git@{}/{}", locator.authority, locator.remote_path)
    } else {
        format!("git@{}:{}", locator.authority, locator.remote_path)
    }
}

fn split_authority_port(authority: &str) -> (&str, Option<u16>) {
    if let Some((host, port)) = authority.rsplit_once(':')
        && let Ok(port) = port.parse()
    {
        return (host, Some(port));
    }
    (authority, None)
}

fn run_git_in<I, S>(cwd: &Path, args: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let status = git_command(cwd)
        .args(args)
        .status()
        .with_context(|| format!("running git in {}", cwd.display()))?;
    if !status.success() {
        bail!("git command failed with status {status}");
    }
    Ok(())
}

/// Run `git -C cwd args`. With `timeout`, stop it if it runs longer.
fn run_git_in_with_timeout<I, S>(cwd: &Path, args: I, timeout: Option<Duration>) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let Some(timeout) = timeout else {
        return run_git_in(cwd, args);
    };
    let mut command = git_command(cwd);
    command.args(args);
    run_command_with_timeout(
        command,
        &format!("git in {}", cwd.display()),
        timeout,
        BACKGROUND_FETCH_TERM_GRACE,
    )
}

/// Run `command` and wait at most `timeout` for it to finish.
///
/// The command runs in a process group of its own. On timeout the whole group
/// gets SIGTERM, then SIGKILL once `grace` has passed: `git fetch` runs `ssh`
/// as a child, and stopping only Git would leave ssh holding the connection.
fn run_command_with_timeout(
    mut command: Command,
    label: &str,
    timeout: Duration,
    grace: Duration,
) -> Result<()> {
    const POLL: Duration = Duration::from_millis(100);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {label}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting for {label}"))?
        {
            if !status.success() {
                bail!("{label} failed with status {status}");
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(POLL);
    }
    signal_child_group(&mut child, Signal::Terminate);
    let grace_deadline = Instant::now() + grace;
    while Instant::now() < grace_deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        thread::sleep(POLL);
    }
    // Also after the leader exited: other members of its group, such as ssh,
    // may still run.
    signal_child_group(&mut child, Signal::Kill);
    let _ = child.wait();
    bail!(
        "{label} did not finish within {} seconds and was stopped",
        timeout.as_secs()
    )
}

#[derive(Clone, Copy)]
enum Signal {
    Terminate,
    Kill,
}

/// Send `signal` to the process group that `child` leads (see
/// `run_command_with_timeout`). A group without members is not an error.
#[cfg(unix)]
fn signal_child_group(child: &mut std::process::Child, signal: Signal) {
    let signal = match signal {
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    let Ok(group) = libc::pid_t::try_from(child.id()) else {
        return;
    };
    // SAFETY: kill(2) takes plain integers and touches no memory of ours. The
    // negative pid names the group that `process_group(0)` made for the child.
    unsafe {
        libc::kill(-group, signal);
    }
}

#[cfg(not(unix))]
fn signal_child_group(child: &mut std::process::Child, _signal: Signal) {
    let _ = child.kill();
}

fn git_output<const N: usize>(cwd: &Path, args: [&str; N], action: &str) -> Result<String> {
    let output = git_command(cwd)
        .args(args)
        .output()
        .with_context(|| format!("{action} in {}", cwd.display()))?;
    if !output.status.success() {
        bail!("{action} failed with status {}", output.status);
    }
    String::from_utf8(output.stdout).with_context(|| format!("{action} output is not UTF-8"))
}

fn git_output_optional<const N: usize>(
    cwd: &Path,
    args: [&str; N],
    action: &str,
) -> Result<Option<String>> {
    let output = git_command(cwd)
        .args(args)
        .output()
        .with_context(|| format!("{action} in {}", cwd.display()))?;
    if !output.status.success() {
        return Ok(None);
    }
    String::from_utf8(output.stdout)
        .map(Some)
        .with_context(|| format!("{action} output is not UTF-8"))
}

fn git_ref_exists(cwd: &Path, refname: &str) -> Result<bool> {
    let status = git_command(cwd)
        .args(["show-ref", "--verify", "--quiet", refname])
        .status()
        .with_context(|| format!("checking Git ref {refname} in {}", cwd.display()))?;
    Ok(status.success())
}

fn git_dir_ref_exists(git_dir: &Path, refname: &str) -> Result<bool> {
    let status = git_dir_command(git_dir)
        .args(["show-ref", "--verify", "--quiet", refname])
        .status()
        .with_context(|| format!("checking Git ref {refname} in {}", git_dir.display()))?;
    Ok(status.success())
}

fn git_dir_update_ref(git_dir: &Path, refname: &str, target: &str) -> Result<()> {
    let status = git_dir_command(git_dir)
        .args(["update-ref", refname, target])
        .status()
        .with_context(|| format!("updating Git ref {refname} in {}", git_dir.display()))?;
    if !status.success() {
        bail!("git update-ref failed with status {status}");
    }
    Ok(())
}

fn git_dir_output<const N: usize>(git_dir: &Path, args: [&str; N], action: &str) -> Result<String> {
    let output = git_dir_command(git_dir)
        .args(args)
        .output()
        .with_context(|| format!("{action} in {}", git_dir.display()))?;
    if !output.status.success() {
        bail!("{action} failed with status {}", output.status);
    }
    String::from_utf8(output.stdout).with_context(|| format!("{action} output is not UTF-8"))
}

fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .env_remove("GIT_NAMESPACE")
        .arg("-C")
        .arg(cwd);
    command
}

fn git_dir_command(git_dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_PREFIX")
        .env("GIT_NAMESPACE", "")
        .arg("--git-dir")
        .arg(git_dir);
    command
}

fn set_git_config_value(config_path: &Path, key: &str, value: &str) -> Result<()> {
    let status = Command::new("git")
        .args(["config", "--file"])
        .arg(config_path)
        .arg(key)
        .arg(value)
        .status()
        .with_context(|| format!("setting {key} in {}", config_path.display()))?;
    if !status.success() {
        bail!("git config failed with status {status}");
    }
    Ok(())
}

fn unset_git_config_value(config_path: &Path, key: &str) -> Result<()> {
    let status = Command::new("git")
        .args(["config", "--file"])
        .arg(config_path)
        .args(["--unset", key])
        .status()
        .with_context(|| format!("unsetting {key} in {}", config_path.display()))?;
    if status.success() {
        return Ok(());
    }
    Ok(())
}

fn git_dir(cwd: &Path) -> Result<PathBuf> {
    let git_dir = git_output(cwd, ["rev-parse", "--git-dir"], "reading Git dir")?;
    let path = PathBuf::from(git_dir.trim());
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(cwd.join(path))
    }
}

fn git_common_dir(cwd: &Path) -> Result<PathBuf> {
    let common_dir = git_output(
        cwd,
        ["rev-parse", "--git-common-dir"],
        "reading Git common dir",
    )?;
    let common_dir = PathBuf::from(common_dir.trim());
    if common_dir.is_absolute() {
        Ok(common_dir)
    } else {
        Ok(cwd.join(common_dir))
    }
}

fn linked_worktree_paths(cwd: &Path) -> Result<Vec<PathBuf>> {
    let output = git_command(cwd)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .with_context(|| format!("listing Git worktrees in {}", cwd.display()))?;
    if !output.status.success() {
        bail!("listing Git worktrees failed with status {}", output.status);
    }
    let stdout = String::from_utf8(output.stdout).context("Git worktree output is not UTF-8")?;
    Ok(stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect())
}

fn is_bare_repository(path: &Path) -> Result<bool> {
    let output = git_command(path)
        .args(["rev-parse", "--is-bare-repository"])
        .output()
        .with_context(|| format!("checking whether {} is bare", path.display()))?;
    if !output.status.success() {
        return Ok(false);
    }
    let value = String::from_utf8(output.stdout).context("Git bare status is not UTF-8")?;
    Ok(value.trim() == "true")
}

fn ensure_bare_repository(path: &Path) -> Result<()> {
    if is_bare_repository(path)? {
        Ok(())
    } else {
        bail!("repository is not bare: {}", path.display())
    }
}

fn github_redirect_locator(cache_root: &Path, locator: &Locator) -> Result<Option<Locator>> {
    if locator.authority != "github.com" {
        return Ok(None);
    }
    let parts: Vec<&str> = locator.remote_path.split('/').collect();
    if parts.len() != 2 {
        return Ok(None);
    }
    if let Some(locator) = read_cached_github_locator(cache_root, locator)? {
        return Ok(Some(locator));
    }
    let api_url = format!("https://api.github.com/repos/{}/{}", parts[0], parts[1]);
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: repo-manager",
            &api_url,
        ])
        .output();
    let Ok(output) = output else {
        return Ok(None);
    };
    if !output.status.success() {
        return Ok(None);
    }
    let body = String::from_utf8(output.stdout).context("GitHub API response is not UTF-8")?;
    write_cached_github_response(cache_root, locator, &body)?;
    github_locator_from_api_json(&body)
}

fn read_cached_github_locator(cache_root: &Path, locator: &Locator) -> Result<Option<Locator>> {
    let path = github_cache_path(cache_root, locator);
    if !path.exists() {
        return Ok(None);
    }
    let body = match fs::read_to_string(&path) {
        Ok(body) => body,
        Err(_) => return Ok(None),
    };
    Ok(github_locator_from_api_json(&body).ok().flatten())
}

fn write_cached_github_response(cache_root: &Path, locator: &Locator, body: &str) -> Result<()> {
    let path = github_cache_path(cache_root, locator);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating cache directory {}", parent.display()))?;
    }
    fs::write(&path, body).with_context(|| format!("writing cache file {}", path.display()))
}

fn github_cache_path(cache_root: &Path, locator: &Locator) -> PathBuf {
    let mut path = cache_root.join("github.com");
    let mut parts: Vec<&str> = locator.remote_path.split('/').collect();
    if let Some(leaf) = parts.pop() {
        for part in parts {
            path = path.join(part);
        }
        path.join(format!("{leaf}.json"))
    } else {
        path.join("unknown.json")
    }
}

fn github_locator_from_api_json(body: &str) -> Result<Option<Locator>> {
    let json: serde_json::Value = serde_json::from_str(body).context("parsing GitHub API JSON")?;
    let Some(full_name) = json.get("full_name").and_then(|value| value.as_str()) else {
        return Ok(None);
    };
    Ok(Some(Locator::new("github.com", full_name)?))
}

fn git_origin_url(cwd: &Path) -> Result<Option<String>> {
    git_remote_url(cwd, "origin")
}

fn git_remotes(cwd: &Path) -> Result<Vec<GitRemote>> {
    let output = git_command(cwd)
        .args(["config", "--get-regexp", r"^remote\..*\.url$"])
        .output()
        .with_context(|| format!("reading Git remotes in {}", cwd.display()))?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let stdout = String::from_utf8(output.stdout).context("Git remote output is not UTF-8")?;
    let mut remotes = Vec::new();
    for line in stdout.lines() {
        let Some((key, url)) = line.split_once(' ') else {
            continue;
        };
        let Some(name) = key
            .strip_prefix("remote.")
            .and_then(|key| key.strip_suffix(".url"))
        else {
            continue;
        };
        let url = url.trim();
        if !name.is_empty() && !url.is_empty() {
            remotes.push(GitRemote {
                name: name.to_string(),
                url: url.to_string(),
            });
        }
    }
    remotes.sort_by(|first, second| first.name.cmp(&second.name));
    Ok(remotes)
}

fn git_remote_url(cwd: &Path, name: &str) -> Result<Option<String>> {
    let output = git_command(cwd)
        .args(["config", "--get"])
        .arg(format!("remote.{name}.url"))
        .output()
        .with_context(|| format!("reading {name} remote URL in {}", cwd.display()))?;
    if !output.status.success() {
        return Ok(None);
    }
    let url = String::from_utf8(output.stdout)
        .context("origin URL contains invalid UTF-8")?
        .trim()
        .to_string();
    Ok((!url.is_empty()).then_some(url))
}

fn output_setup(output: &Output, result: &SetupResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!("saved config: {}", result.config_path.display());
    println!("{}", result.note);
    Ok(())
}

fn output_daemon_ping(output: &Output, result: &DaemonPingResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!("repod reachable: {}", result.rpc_url);
    Ok(())
}

fn output_clone(output: &Output, result: &CloneResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!(
        "cloned {} -> {}",
        result.locator.key(),
        result.path.display()
    );
    if let Some(worktree_path) = &result.worktree_path {
        println!(
            "initialized worktree {} -> {}",
            result.locator.key(),
            worktree_path.display()
        );
    }
    Ok(())
}

fn output_create(output: &Output, result: &CreateResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    if !result.remote_created {
        println!(
            "created local repository {} -> {}",
            result.locator.key(),
            result.path.display()
        );
        return Ok(());
    }
    println!(
        "created {} {} repository {} -> {}",
        match result.visibility {
            Some(RepoVisibility::Private) => "private",
            Some(RepoVisibility::Public) => "public",
            None => "unknown-visibility",
        },
        match result.backend {
            Some(ForgeBackend::Github) => "GitHub",
            Some(ForgeBackend::Sourcehut) => "SourceHut",
            Some(ForgeBackend::Forgejo) => "Forgejo",
            None => "remote",
        },
        result.locator.key(),
        result.path.display()
    );
    Ok(())
}

fn output_manage(output: &Output, result: &ManageResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!(
        "managed {} -> {}",
        result.locator.key(),
        result.path.display()
    );
    if let Some(moved_from) = &result.moved_from {
        println!("moved from: {}", moved_from.display());
    }
    match &result.worktree_path {
        Some(worktree_path) => println!("working tree: {}", worktree_path.display()),
        None => println!("no branch was checked out; add a worktree with `repo worktree add`"),
    }
    if result.history_review_requested {
        println!("shared-history review requested via daemon");
    } else {
        println!("shared-history review not requested; daemon unavailable");
    }
    Ok(())
}

fn output_fork(output: &Output, result: &ForkResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!(
        "created fork view {} -> {}",
        result.fork_locator.key(),
        result.fork_path.display()
    );
    println!(
        "fork refs live under {} in {}",
        result.refs_prefix,
        result.canonical_path.display()
    );
    if result.parent_locator != result.canonical_locator {
        println!("parent: {}", result.parent_locator.key());
        println!("canonical storage: {}", result.canonical_locator.key());
    }
    Ok(())
}

fn output_worktree(
    output: &Output,
    plan: &WorktreePlan,
    upstream: Option<&WorktreeUpstream>,
) -> Result<()> {
    if output.json {
        return print_json(&WorktreeAddResult { plan, upstream });
    }
    println!(
        "created worktree {} -> {}",
        plan.canonical_locator.key(),
        plan.worktree_path.display()
    );
    match upstream {
        Some(WorktreeUpstream::Tracking { branch, upstream }) => {
            println!("branch {branch} tracks {upstream}");
        }
        Some(WorktreeUpstream::LocalOnly { branch }) => {
            println!(
                "branch {branch} is local only: origin has no {branch}; publish with `git push -u origin {branch}`"
            );
        }
        Some(WorktreeUpstream::Detached) => println!("detached HEAD; no branch to track"),
        None => {}
    }
    Ok(())
}

fn output_move(output: &Output, report: &MoveReport) -> Result<()> {
    if output.json {
        return print_json(report);
    }
    let plan = &report.plan;
    println!(
        "moved {} -> {}",
        plan.old_locator.key(),
        plan.new_locator.key()
    );
    println!("current path: {}", plan.new_path.display());
    if let Some(worktrees) = &plan.worktrees {
        println!(
            "worktrees: {} -> {}",
            worktrees.old_path.display(),
            worktrees.new_path.display()
        );
    }
    for alias in &plan.aliases {
        println!(
            "alias: {} -> {}",
            alias.alias_path.display(),
            alias.target_path.display()
        );
    }
    print_remote_rewrites(&report.remotes);
    Ok(())
}

fn print_remote_rewrites(rewrites: &[RemoteRewrite]) {
    for rewrite in rewrites {
        let old = rewrite
            .old_locator
            .as_ref()
            .map_or_else(|| "unrecognized URL".to_string(), Locator::key);
        println!(
            "remote {}: {old} -> {}",
            rewrite.remote,
            rewrite.new_locator.key()
        );
    }
}

fn output_fetch(output: &Output, result: &FetchResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!("fetched {} for {}", result.remote, result.locator.key());
    if let Some(refs_prefix) = &result.refs_prefix {
        println!("refs: {refs_prefix}");
    }
    Ok(())
}

fn output_ref_gc(output: &Output, result: &RefGcResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    let action = if result.dry_run {
        "would remove"
    } else {
        "removed"
    };
    println!(
        "{action} {} temporary ref(s) in {}",
        result.deleted.len(),
        result.path.display()
    );
    for name in &result.deleted {
        println!("  {name}");
    }
    for retained in &result.retained {
        println!("kept {}: {}", retained.name, retained.reason);
    }
    Ok(())
}

fn output_branch(output: &Output, result: &BranchResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    if let Some(created) = &result.created {
        println!("created branch {created}");
    }
    for branch in &result.branches {
        println!("{branch}");
    }
    Ok(())
}

fn output_reconcile(output: &Output, report: &ReconcileReport) -> Result<()> {
    if output.json {
        return print_json(report);
    }
    println!("applied {} move(s)", report.planned_moves.len());
    for planned in &report.planned_moves {
        print_remote_rewrites(&planned.remotes);
    }
    if !report.skipped.is_empty() {
        println!("skipped {} repo(s)", report.skipped.len());
    }
    Ok(())
}

fn output_successor(output: &Output, result: &SuccessorResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!(
        "recorded successor: {} -> {}",
        result.old_ref,
        result.new_locator.key()
    );
    Ok(())
}

fn output_aliases(output: &Output, aliases: &[AliasPlan]) -> Result<()> {
    if output.json {
        return print_json(&aliases);
    }
    if aliases.is_empty() {
        println!("no aliases");
        return Ok(());
    }
    for alias in aliases {
        println!(
            "{} -> {}",
            alias.alias_path.display(),
            alias.target_path.display()
        );
    }
    Ok(())
}

fn output_repair(output: &Output, report: &RepairReport) -> Result<()> {
    if output.json {
        return print_json(report);
    }
    print!("{}", format_repair_report(report));
    Ok(())
}

fn format_repair_report(report: &RepairReport) -> String {
    let mut text = String::new();
    let needs_repair = report
        .relationships
        .iter()
        .filter(|relationship| matches!(relationship.status, RepairStatus::NeedsRepair))
        .count();
    let repaired = report
        .relationships
        .iter()
        .filter(|relationship| matches!(relationship.status, RepairStatus::Repaired))
        .count();
    let format_needs_conversion = report
        .repository_formats
        .iter()
        .filter(|format| {
            matches!(
                format.status,
                RepairRepositoryFormatStatus::NeedsBareConversion
            )
        })
        .count();
    let format_converted = report
        .repository_formats
        .iter()
        .filter(|format| matches!(format.status, RepairRepositoryFormatStatus::ConvertedToBare))
        .count();
    let format_skipped = report
        .repository_formats
        .iter()
        .filter(|format| matches!(format.status, RepairRepositoryFormatStatus::Skipped))
        .count();
    let stale_needs_prune = report
        .stale_paths
        .iter()
        .filter(|stale| matches!(stale.status, RepairStalePathStatus::NeedsPrune))
        .count();
    let stale_pruned = report
        .stale_paths
        .iter()
        .filter(|stale| matches!(stale.status, RepairStalePathStatus::Pruned))
        .count();
    let stale_blocked = report
        .stale_paths
        .iter()
        .filter(|stale| matches!(stale.status, RepairStalePathStatus::Blocked))
        .count();
    let untracked_needs_tracking = report
        .untracked_checkouts
        .iter()
        .filter(|checkout| {
            matches!(
                checkout.status,
                RepairUntrackedCheckoutStatus::NeedsTracking
            )
        })
        .count();
    let untracked_tracked = report
        .untracked_checkouts
        .iter()
        .filter(|checkout| matches!(checkout.status, RepairUntrackedCheckoutStatus::Tracked))
        .count();
    let identity_needs_update = report
        .identities
        .iter()
        .filter(|identity| matches!(identity.status, RepairIdentityStatus::NeedsUpdate))
        .count();
    let identity_updated = report
        .identities
        .iter()
        .filter(|identity| matches!(identity.status, RepairIdentityStatus::Updated))
        .count();
    let identity_skipped = report
        .identities
        .iter()
        .filter(|identity| matches!(identity.status, RepairIdentityStatus::Skipped))
        .count();
    let untracked_skipped = report
        .untracked_checkouts
        .iter()
        .filter(|checkout| matches!(checkout.status, RepairUntrackedCheckoutStatus::Skipped))
        .count();
    writeln!(
        text,
        "checked {} managed relationship(s)",
        report.relationships.len() + report.skipped.len()
    )
    .unwrap();
    if report.check {
        writeln!(text, "{needs_repair} relationship(s) need repair").unwrap();
        writeln!(
            text,
            "{format_needs_conversion} repository format(s) need conversion"
        )
        .unwrap();
        writeln!(text, "{stale_needs_prune} stale path(s) need pruning").unwrap();
        writeln!(
            text,
            "{untracked_needs_tracking} unmanaged checkout(s) need tracking"
        )
        .unwrap();
        writeln!(
            text,
            "{identity_needs_update} repository identity config(s) need updating"
        )
        .unwrap();
    } else {
        writeln!(text, "repaired {repaired} relationship(s)").unwrap();
        writeln!(text, "converted {format_converted} repository format(s)").unwrap();
        writeln!(text, "pruned {stale_pruned} stale managed path(s)").unwrap();
        writeln!(text, "tracked {untracked_tracked} unmanaged checkout(s)").unwrap();
        writeln!(
            text,
            "updated {identity_updated} repository identity config(s)"
        )
        .unwrap();
    }
    if identity_skipped > 0 {
        writeln!(
            text,
            "{identity_skipped} repository identity config(s) skipped"
        )
        .unwrap();
    }
    if format_skipped > 0 {
        writeln!(
            text,
            "{format_skipped} repository format conversion(s) skipped"
        )
        .unwrap();
    }
    if stale_blocked > 0 {
        writeln!(
            text,
            "{stale_blocked} stale path(s) blocked by existing fork/mirror checkout(s)"
        )
        .unwrap();
    }
    if untracked_skipped > 0 {
        writeln!(text, "{untracked_skipped} unmanaged checkout(s) skipped").unwrap();
    }
    let backups_preserved = report
        .backups
        .iter()
        .filter(|backup| backup.status == RepairBackupStatus::Preserved)
        .count();
    let backups_removed = report.backups.len() - backups_preserved;
    if backups_preserved > 0 {
        writeln!(
            text,
            "{backups_preserved} replaced checkout backup(s) fully preserved, can be removed"
        )
        .unwrap();
    }
    if backups_removed > 0 {
        writeln!(
            text,
            "{backups_removed} replaced checkout backup(s) removed"
        )
        .unwrap();
    }

    let mut issue_number = 1;
    if !report.stale_paths.is_empty() {
        writeln!(
            text,
            "\nstale managed path(s): {}",
            report.stale_paths.len()
        )
        .unwrap();
        for stale in &report.stale_paths {
            let status = match stale.status {
                RepairStalePathStatus::NeedsPrune => "needs prune",
                RepairStalePathStatus::Pruned => "pruned",
                RepairStalePathStatus::Blocked => "blocked",
            };
            writeln!(text, "  [{issue_number}] {status}: {}", stale.locator.key(),).unwrap();
            writeln!(text, "      path: {}", stale.path.display()).unwrap();
            write_reasons(
                &mut text,
                &stale.reasons,
                &["recorded checkout path does not exist"],
            );
            for dependent in &stale.blocking_dependents {
                writeln!(
                    text,
                    "      blocks {}: {} {}",
                    dependent.relationship,
                    dependent.locator.key(),
                    dependent.path.display()
                )
                .unwrap();
            }
            issue_number += 1;
        }
    }
    if !report.repository_formats.is_empty() {
        let grouped_formats = grouped_repository_formats(&report.repository_formats);
        writeln!(
            text,
            "\nmanaged repository format issue(s): {}",
            grouped_formats.len()
        )
        .unwrap();
        for format in grouped_formats {
            let status = match format.status {
                RepairRepositoryFormatStatus::NeedsBareConversion => "needs bare conversion",
                RepairRepositoryFormatStatus::ConvertedToBare => "converted to bare",
                RepairRepositoryFormatStatus::Skipped => "skipped",
            };
            writeln!(
                text,
                "  [{issue_number}] {status}: {}",
                format.path.display()
            )
            .unwrap();
            writeln!(text, "      locator(s): {}", format.locators.join(", ")).unwrap();
            write_reasons(
                &mut text,
                &format.reasons,
                &["managed clone-root repository is non-bare"],
            );
            issue_number += 1;
        }
    }
    if !report.untracked_checkouts.is_empty() {
        writeln!(
            text,
            "\nunmanaged clone-root checkout(s): {}",
            report.untracked_checkouts.len()
        )
        .unwrap();
        for checkout in &report.untracked_checkouts {
            let status = match checkout.status {
                RepairUntrackedCheckoutStatus::NeedsTracking => "needs tracking",
                RepairUntrackedCheckoutStatus::Tracked => "tracked",
                RepairUntrackedCheckoutStatus::Skipped => "skipped",
            };
            let locator = checkout
                .locator
                .as_ref()
                .map(Locator::key)
                .unwrap_or_else(|| "<unknown>".to_string());
            writeln!(text, "  [{issue_number}] {status}: {locator}").unwrap();
            writeln!(text, "      path: {}", checkout.path.display()).unwrap();
            write_reasons(&mut text, &checkout.reasons, &[]);
            issue_number += 1;
        }
    }
    let relationship_issues = report
        .relationships
        .iter()
        .filter(|relationship| !matches!(relationship.status, RepairStatus::Ok))
        .collect::<Vec<_>>();
    if !relationship_issues.is_empty() {
        writeln!(
            text,
            "\nrelationship issue(s): {}",
            relationship_issues.len()
        )
        .unwrap();
        for relationship in relationship_issues {
            let status = match relationship.status {
                RepairStatus::Ok => "ok",
                RepairStatus::NeedsRepair => "needs repair",
                RepairStatus::Repaired => "repaired",
            };
            writeln!(
                text,
                "  [{issue_number}] {status}: {} {} -> {}",
                relationship.relationship,
                relationship.dependent_locator.key(),
                relationship.controlling_locator.key()
            )
            .unwrap();
            write_reasons(
                &mut text,
                &summarized_relationship_reasons(relationship),
                &[],
            );
            issue_number += 1;
        }
    }
    if !report.identities.is_empty() {
        writeln!(
            text,
            "\nrepository identity config issue(s): {}",
            report.identities.len()
        )
        .unwrap();
        for identity in &report.identities {
            let status = match identity.status {
                RepairIdentityStatus::NeedsUpdate => "needs update",
                RepairIdentityStatus::Updated => "updated",
                RepairIdentityStatus::Skipped => "skipped",
            };
            let scope = match identity.scope {
                IdentityScope::Repository => "repository",
                IdentityScope::Worktree => "worktree",
            };
            writeln!(
                text,
                "  [{issue_number}] {status}: {} ({scope} config)",
                identity.locator.key()
            )
            .unwrap();
            writeln!(text, "      path: {}", identity.path.display()).unwrap();
            write_reasons(&mut text, &identity.reasons, &[]);
            issue_number += 1;
        }
    }
    if !report.skipped.is_empty() {
        writeln!(text, "\nskipped relationship(s): {}", report.skipped.len()).unwrap();
        for skipped in &report.skipped {
            writeln!(
                text,
                "  [{issue_number}] {} {} -> {}",
                skipped.relationship,
                skipped.dependent_locator.key(),
                skipped.controlling_locator.key()
            )
            .unwrap();
            writeln!(text, "      reason: {}", skipped.reason).unwrap();
            issue_number += 1;
        }
    }

    if !report.backups.is_empty() {
        writeln!(
            text,
            "\nreplaced checkout backup(s): {}",
            report.backups.len()
        )
        .unwrap();
        for backup in &report.backups {
            let status = match backup.status {
                RepairBackupStatus::Preserved => "fully preserved",
                RepairBackupStatus::Removed => "removed",
            };
            writeln!(
                text,
                "  [{issue_number}] {status}: {}",
                backup.path.display()
            )
            .unwrap();
            writeln!(text, "      replaced: {}", backup.replaced_path.display()).unwrap();
            writeln!(
                text,
                "      all {} ref(s) reachable in {}",
                backup.refs,
                backup.storage_path.display()
            )
            .unwrap();
            issue_number += 1;
        }
    }

    text
}

#[derive(Debug)]
struct GroupedRepositoryFormat {
    path: PathBuf,
    status: RepairRepositoryFormatStatus,
    locators: Vec<String>,
    reasons: Vec<String>,
}

fn grouped_repository_formats(formats: &[RepairRepositoryFormat]) -> Vec<GroupedRepositoryFormat> {
    let mut grouped: BTreeMap<(PathBuf, RepairRepositoryFormatStatus), GroupedRepositoryFormat> =
        BTreeMap::new();
    for format in formats {
        let key = (format.path.clone(), format.status);
        let entry = grouped
            .entry(key)
            .or_insert_with(|| GroupedRepositoryFormat {
                path: format.path.clone(),
                status: format.status,
                locators: Vec::new(),
                reasons: Vec::new(),
            });
        entry.locators.push(format.locator.key());
        for reason in &format.reasons {
            if !entry.reasons.contains(reason) {
                entry.reasons.push(reason.clone());
            }
        }
    }
    grouped.into_values().collect()
}

fn write_reasons(text: &mut String, reasons: &[String], omitted: &[&str]) {
    for reason in reasons {
        if omitted.iter().any(|omitted| *omitted == reason) {
            continue;
        }
        writeln!(text, "      reason: {reason}").unwrap();
    }
}

fn summarized_relationship_reasons(relationship: &RepairRelationship) -> Vec<String> {
    let mut summarized = Vec::new();
    let mut canonical_non_bare = false;
    let mut dependent_non_bare = false;

    for reason in &relationship.reasons {
        if reason.starts_with("canonical repository is non-bare:") {
            canonical_non_bare = true;
        } else if reason.contains(" checkout is non-bare:") {
            dependent_non_bare = true;
        } else if !summarized.contains(reason) {
            summarized.push(reason.clone());
        }
    }

    match (canonical_non_bare, dependent_non_bare) {
        (true, true) => summarized.push(format!(
            "canonical and {} repositories are non-bare",
            relationship.relationship
        )),
        (true, false) => summarized.push("canonical repository is non-bare".to_string()),
        (false, true) => summarized.push(format!(
            "{} repository is non-bare",
            relationship.relationship
        )),
        (false, false) => {}
    }

    summarized
}

fn output_related(output: &Output, report: &RelatedListReport) -> Result<()> {
    if output.json {
        return print_json(report);
    }
    if !report.resolved.is_empty() {
        println!("resolved: {}", report.resolved.len());
        for resolved in &report.resolved {
            println!();
            println!("#{}  {}", resolved.id, resolved.statement);
            println!("    undo:     {}", resolved.unresolve_command);
        }
        println!();
    }
    if report.suggestions.is_empty() {
        println!("no unresolved shared-history suggestions");
        return Ok(());
    }
    println!(
        "unresolved shared-history suggestions: {}",
        report.unresolved_count
    );
    for suggestion in &report.suggestions {
        let [a, b] = &suggestion.repositories;
        println!();
        println!("#{}  {}: {}", suggestion.id, a.label, a.locator.key());
        println!("    {}: {}", b.label, b.locator.key());
        println!("    evidence: {}", suggestion.evidence.summary);
        println!("    resolve:  {}", suggestion.resolve_command);
    }
    println!();
    println!("<kind> says how A relates to B (add --reverse to swap A and B):");
    for kind in &report.kinds {
        println!("  {:<10} {}", kind.kind, kind.description);
    }
    Ok(())
}

fn related_list_report(suggestions: &[RelatedSuggestion]) -> RelatedListReport {
    RelatedListReport {
        action: "related-list",
        unresolved_count: suggestions.len(),
        suggestions: suggestions
            .iter()
            .map(|suggestion| RelatedSuggestionReport {
                id: suggestion.id,
                repositories: related_repository_reports(suggestion),
                evidence: related_evidence_report(suggestion),
                resolution: suggestion.resolution.clone(),
                resolve_command: format!("repo related resolve {} <kind>", suggestion.id),
            })
            .collect(),
        resolved: Vec::new(),
        kinds: RelatedKind::ALL
            .iter()
            .map(|kind| RelatedKindReport {
                kind: kind.as_str(),
                directional: kind.is_directional(),
                description: kind.description(),
            })
            .collect(),
    }
}

/// The two repositories of a suggestion, labelled A (the stored repository)
/// and B (the related repository). Fork and mirror resolutions read as
/// "A is a fork/mirror of B".
fn related_repository_reports(suggestion: &RelatedSuggestion) -> [RelatedRepositoryReport; 2] {
    [
        RelatedRepositoryReport {
            label: "A",
            repo_id: suggestion.repo_id,
            locator: suggestion.repo_locator.clone(),
            path: suggestion.repo_path.clone(),
        },
        RelatedRepositoryReport {
            label: "B",
            repo_id: suggestion.related_repo_id,
            locator: suggestion.related_locator.clone(),
            path: suggestion.related_path.clone(),
        },
    ]
}

fn related_evidence_report(suggestion: &RelatedSuggestion) -> RelatedEvidenceReport {
    let details = shared_root_evidence_between(&suggestion.repo_path, &suggestion.related_path)
        .inspect_err(|error| debug!("could not check shared root evidence: {error:#}"))
        .ok()
        .filter(|evidence| !evidence.is_empty())
        .or_else(|| legacy_shared_root_evidence(&suggestion.shared_refs))
        .unwrap_or_default();

    RelatedEvidenceReport {
        summary: summarize_shared_history_evidence(&details),
        details,
    }
}

fn shared_root_evidence_between(first_path: &Path, second_path: &Path) -> Result<Vec<String>> {
    let first_roots = git_root_commits(first_path)?
        .into_iter()
        .collect::<HashSet<_>>();
    Ok(git_root_commits(second_path)?
        .into_iter()
        .filter(|object| first_roots.contains(object))
        .take(3)
        .map(|object| format!("shared root commit {}", short_hash(&object)))
        .collect())
}

fn legacy_shared_root_evidence(shared_refs: &[String]) -> Option<Vec<String>> {
    let root_prefix = "shared root commit ";
    shared_refs
        .iter()
        .all(|evidence| evidence.starts_with(root_prefix))
        .then(|| shared_refs.to_vec())
}

fn summarize_shared_history_evidence(shared_refs: &[String]) -> String {
    if shared_refs.is_empty() {
        return "unknown".to_string();
    }
    shared_refs.join(", ")
}

fn output_related_resolution(output: &Output, resolution: &RelatedResolution) -> Result<()> {
    if output.json {
        return print_json(resolution);
    }
    println!(
        "resolved shared-history suggestion #{}: {}",
        resolution.id, resolution.statement
    );
    let Some(restructure) = &resolution.restructure else {
        println!("no checkout changed");
        return Ok(());
    };
    println!(
        "canonical repository: {} ({})",
        restructure.canonical_locator.key(),
        restructure.canonical_path.display()
    );
    if let Some(view) = &restructure.view {
        println!(
            "{} is now a namespace view stored in {}",
            view.dependent_locator.key(),
            view.controlling_locator.key()
        );
        println!(
            "view origin: {} -> {}",
            view.dependent_remote, view.dependent_url
        );
        println!(
            "namespace branch: {} -> {}",
            view.local_branch, view.remote_branch
        );
    }
    if let Some(successor) = &restructure.successor {
        println!(
            "recorded successor: {} -> {}",
            successor.old_ref,
            successor.new_locator.key()
        );
    }
    if let Some(moved) = &restructure.moved {
        println!(
            "alias: {} -> {}",
            moved.alias_path.display(),
            moved.alias_target.display()
        );
        if let Some(backup) = &moved.backup_path {
            println!("old checkout moved aside to {}", backup.display());
        }
        if !moved.imported_branches.is_empty() {
            println!("imported branches: {}", moved.imported_branches.join(", "));
        }
        if !moved.namespaced_branches.is_empty() {
            println!(
                "branches already present, old versions kept under refs/repo-manager/moved/: {}",
                moved.namespaced_branches.join(", ")
            );
        }
    }
    for view in &restructure.rehomed_views {
        println!("moved stored view: {}", view.key());
    }
    for worktree in &restructure.worktrees {
        if worktree.dropped {
            println!(
                "worktree {} removed; its branch was kept",
                worktree.path.display()
            );
            continue;
        }
        match &worktree.head {
            Some(head) => println!("worktree {} -> {head}", worktree.path.display()),
            None => println!("worktree {} (detached)", worktree.path.display()),
        }
    }
    Ok(())
}

fn output_repo_type_change(output: &Output, result: &RepoTypeChangeResult) -> Result<()> {
    if output.json {
        return print_json(result);
    }
    println!(
        "{}: {} -> {}",
        result.id, result.previous_type, result.new_type
    );
    if let Some(canonical) = &result.repository.canonical {
        if let Some(parent) = &result.repository.parent
            && parent.id != canonical.id
        {
            println!("parent: {}", parent.id);
        }
        println!("canonical: {}", canonical.id);
    }
    if let Some(shared_git_dir) = &result.shared_git_dir {
        println!(
            "materialized {} namespace: {}",
            result.new_type, shared_git_dir.local_branch
        );
    }
    Ok(())
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};

    #[test]
    fn top_level_help_uses_grouped_commands_without_duplicate_command_section() {
        let mut command = Cli::command().help_template(<Commands as HelpTemplate>::help_template());
        let help = command.render_help().to_string();

        assert!(help.contains("Command groups:"));
        assert!(help.contains("Repository operations:"));
        assert!(help.contains("check"));
        assert!(!help.contains("repair"));
        assert!(help.contains("Organizational Changes:"));
        assert!(help.contains("Organizational Analysis:"));
        assert!(help.contains("Daemon:"));
        assert!(help.contains("Options:"));
        assert!(!help.contains("\nCommands:\n"));
        assert!(!help.contains("\n    audit"));
        assert!(help.find("Command groups:") < help.find("Options:"));
    }

    #[test]
    fn repo_top_level_help_advertises_daemon_ping_without_repod_controls() {
        let mut command = Cli::command().help_template(<Commands as HelpTemplate>::help_template());
        let help = command.render_help().to_string();

        assert!(help.contains("Daemon:"));
        assert!(help.contains("daemon"));
        assert!(!help.contains("--detect-related"));
        assert!(!help.contains("--clone-start-ttl-minutes"));
        assert!(!help.contains("--rpc-rate-limit-per-second"));
        assert!(help.contains("--root"));
        assert!(!help.contains("--clone-root"));
        assert!(!help.contains("--worktree-root"));
    }

    #[test]
    fn repo_daemon_help_exposes_ping_without_repod_controls() {
        let mut command = Cli::command();
        let daemon = command.find_subcommand_mut("daemon").unwrap();
        let help = daemon.render_long_help().to_string();

        assert!(help.contains("ping"));
        assert!(!help.contains("--detect-related"));
        assert!(!help.contains("--clone-start-ttl-minutes"));
        assert!(!help.contains("--rpc-rate-limit-per-second"));
    }

    #[test]
    fn dir_is_global_for_repository_context_commands() {
        let cli = Cli::try_parse_from([
            "repo",
            "--dir",
            "/tmp/example-view",
            "worktree",
            "add",
            "topic-worktree",
            "topic",
        ])
        .unwrap();

        assert_eq!(cli.dir, Some(PathBuf::from("/tmp/example-view")));
        match cli.command {
            Commands::RepositoryOperations(RepositoryOperationCommands::Worktree(command)) => {
                match command.command {
                    WorktreeSubcommand::Add(args) => {
                        assert_eq!(args.repo_or_name, "topic-worktree");
                        assert_eq!(args.name_or_start_point.as_deref(), Some("topic"));
                    }
                    WorktreeSubcommand::Clean => panic!("unexpected clean command"),
                }
            }
            command => panic!("unexpected command: {command:?}"),
        }
    }

    #[test]
    fn manage_help_uses_canonical_prompt_options() {
        let mut command = Cli::command();
        let manage = command.find_subcommand_mut("manage").unwrap();
        let help = manage.render_long_help().to_string();

        assert!(help.contains("--assume-origin-as-canonical"));
        assert!(!help.contains("--locator"));
        assert!(!help.contains("origin or --locator"));
    }

    #[test]
    fn related_resolve_help_explains_a_and_b_roles() {
        let mut command = Cli::command();
        let resolve = command
            .find_subcommand_mut("related")
            .unwrap()
            .find_subcommand_mut("resolve")
            .unwrap();
        let help = resolve.render_long_help().to_string();

        assert!(help.contains("A (first line) and B (second line)"));
        for kind in RelatedKind::ALL {
            assert!(help.contains(kind.description()), "missing {kind:?}");
        }
    }

    #[test]
    fn related_resolve_parses_known_kinds_and_rejects_others() {
        let cli =
            Cli::try_parse_from(["repo", "related", "resolve", "3", "fork", "--reverse"]).unwrap();
        match cli.command {
            Commands::OrganizationalAnalysis(OrganizationalAnalysisCommands::Related(command)) => {
                match command.command {
                    RelatedSubcommand::Resolve(args) => {
                        assert_eq!(args.id, 3);
                        assert_eq!(args.kind, RelatedKind::Fork);
                        assert!(args.reverse);
                    }
                    other => panic!("unexpected related command: {other:?}"),
                }
            }
            command => panic!("unexpected command: {command:?}"),
        }
        assert!(Cli::try_parse_from(["repo", "related", "resolve", "3", "upstream"]).is_err());
    }

    #[test]
    fn canonical_prompt_accepts_direct_url_or_number() {
        let remotes = vec![GitRemote {
            name: "origin".to_string(),
            url: "https://github.com/johnrichardrinehart/neovim".to_string(),
        }];

        assert_eq!(
            parse_canonical_prompt_answer("1", &remotes),
            CanonicalPromptAnswer::Remote(
                "https://github.com/johnrichardrinehart/neovim".to_string()
            )
        );
        assert_eq!(
            parse_canonical_prompt_answer("https://github.com/neovim/neovim", &remotes),
            CanonicalPromptAnswer::Remote("https://github.com/neovim/neovim".to_string())
        );
        assert_eq!(
            parse_canonical_prompt_answer("git@github.com:neovim/neovim.git", &remotes),
            CanonicalPromptAnswer::Remote("git@github.com:neovim/neovim.git".to_string())
        );
    }

    #[test]
    fn canonical_prompt_rejects_zero_and_unknown_text() {
        let remotes = vec![GitRemote {
            name: "origin".to_string(),
            url: "https://github.com/johnrichardrinehart/neovim".to_string(),
        }];

        assert_eq!(
            parse_canonical_prompt_answer("0", &remotes),
            CanonicalPromptAnswer::Invalid
        );
        assert_eq!(
            parse_canonical_prompt_answer("origin", &remotes),
            CanonicalPromptAnswer::Invalid
        );
        assert_eq!(
            parse_canonical_prompt_answer("skip", &remotes),
            CanonicalPromptAnswer::NoCanonicalRemote
        );
        assert_eq!(
            parse_canonical_prompt_answer("none", &remotes),
            CanonicalPromptAnswer::NoCanonicalRemote
        );
    }

    #[test]
    fn dependent_relationship_prompt_accepts_fork_and_mirror_aliases() {
        assert_eq!(
            parse_dependent_relationship_answer("fork"),
            Some(ManageRelationship::Fork)
        );
        assert_eq!(
            parse_dependent_relationship_answer("1"),
            Some(ManageRelationship::Fork)
        );
        assert_eq!(
            parse_dependent_relationship_answer("mirror"),
            Some(ManageRelationship::Mirror)
        );
        assert_eq!(
            parse_dependent_relationship_answer("2"),
            Some(ManageRelationship::Mirror)
        );
        assert_eq!(parse_dependent_relationship_answer("canonical"), None);
    }

    #[test]
    fn repod_help_keeps_daemon_controls() {
        let help = RepodCli::command().render_help().to_string();

        assert!(help.contains("--detect-related"));
        assert!(help.contains("--clone-start-ttl-minutes"));
        assert!(help.contains("--rpc-rate-limit-per-second"));
    }

    #[cfg(unix)]
    #[test]
    fn command_with_timeout_stops_the_whole_process_group() {
        // A shell that never finishes, with a background child standing in for
        // the ssh that `git fetch` runs: it writes the marker one second in,
        // unless the timeout stopped the group, not just the shell.
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("survived");
        let mut command = Command::new("sh");
        command
            .args(["-c", "(sleep 1; echo alive > \"$1\") & sleep 30", "sh"])
            .arg(&marker);

        let started = Instant::now();
        let error = run_command_with_timeout(
            command,
            "hung command",
            Duration::from_millis(200),
            Duration::from_millis(200),
        )
        .unwrap_err();

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the runner waited {:?}",
            started.elapsed()
        );
        assert!(
            error.to_string().contains("did not finish"),
            "unexpected error: {error:#}"
        );
        thread::sleep(Duration::from_secs(2));
        assert!(
            !marker.exists(),
            "a member of the process group outlived the timeout"
        );
    }

    #[test]
    fn command_with_timeout_reports_the_exit_status() {
        let run = |program: &str| {
            run_command_with_timeout(
                Command::new(program),
                program,
                Duration::from_secs(30),
                Duration::from_secs(1),
            )
        };
        run("true").unwrap();
        let error = run("false").unwrap_err();
        assert!(
            error.to_string().contains("failed with status"),
            "unexpected error: {error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_ping_accepts_listening_unix_socket() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("repo-manager.sock");
        let _listener = UnixListener::bind(&socket).unwrap();

        check_daemon_reachable(&format!("unix://{}", socket.display())).unwrap();
    }

    #[test]
    fn normalizes_common_git_urls() {
        let cases = [
            (
                "https://github.com/torvalds/linux.git",
                "github.com",
                "torvalds/linux",
            ),
            (
                "git@github.com:johnrichardrinehart/forgeproxy.git",
                "github.com",
                "johnrichardrinehart/forgeproxy",
            ),
            (
                "ssh://git@git.sr.ht/~sircmpwn/scdoc/",
                "git.sr.ht",
                "~sircmpwn/scdoc",
            ),
            (
                "ssh://git@example.com:2222/deep/path/repo.git",
                "example.com:2222",
                "deep/path/repo",
            ),
            (
                "git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git",
                "git.kernel.org",
                "pub/scm/linux/kernel/git/torvalds/linux",
            ),
        ];

        for (input, authority, remote_path) in cases {
            let locator = Locator::parse(input).unwrap();
            assert_eq!(locator.authority, authority);
            assert_eq!(locator.remote_path, remote_path);
        }
    }

    #[test]
    fn rejects_unsafe_remote_paths() {
        assert!(Locator::parse("github.com/../repo").is_err());
        assert!(Locator::parse("github.com/org/./repo").is_err());
    }

    #[test]
    fn create_resolves_builtin_and_configured_forges() {
        let config = test_config(Path::new("/tmp/repo-manager-test"));
        let github = resolve_create_forge(
            &config,
            &Locator::parse("https://github.com/example/project.git").unwrap(),
        )
        .unwrap();
        assert_eq!(github.backend, ForgeBackend::Github);
        assert_eq!(github.token_envs, vec!["GITHUB_TOKEN"]);
        assert_eq!(github.api_base_url, "https://api.github.com");

        let sourcehut = resolve_create_forge(
            &config,
            &Locator::parse("https://git.sr.ht/~me/tool").unwrap(),
        )
        .unwrap();
        assert_eq!(sourcehut.backend, ForgeBackend::Sourcehut);
        assert_eq!(
            sourcehut.token_envs,
            vec!["SOURCEHUT_TOKEN".to_string(), "SRHT_TOKEN".to_string()]
        );
        assert_eq!(sourcehut.api_base_url, "https://git.sr.ht/query");

        let mut configured = config;
        configured.forges.insert(
            "git.example.test".to_string(),
            ForgeConfig {
                backend: ForgeBackend::Forgejo,
                token_env: Some("EXAMPLE_FORGE_TOKEN".to_string()),
                api_base_url: Some("https://git.example.test/api-root".to_string()),
            },
        );
        let forge = resolve_create_forge(
            &configured,
            &Locator::parse("https://git.example.test/me/tool.git").unwrap(),
        )
        .unwrap();
        assert_eq!(forge.backend, ForgeBackend::Forgejo);
        assert_eq!(forge.token_envs, vec!["EXAMPLE_FORGE_TOKEN"]);
        assert_eq!(forge.api_base_url, "https://git.example.test/api-root");

        assert!(
            resolve_create_forge(
                &configured,
                &Locator::parse("https://git.unconfigured.test/me/tool.git").unwrap(),
            )
            .is_err()
        );
    }

    #[test]
    fn create_visibility_prefers_cli_flags_over_config_default() {
        let mut config = test_config(Path::new("/tmp/repo-manager-test"));
        config.create_default_visibility = RepoVisibility::Public;
        assert_eq!(
            create_visibility(
                &config,
                &CreateArgs {
                    url: "github.com/me/tool".to_string(),
                    private: false,
                    public: false,
                    auto_create_remote: None,
                    no_auto_create_remote: false,
                }
            ),
            RepoVisibility::Public
        );
        assert_eq!(
            create_visibility(
                &config,
                &CreateArgs {
                    url: "github.com/me/tool".to_string(),
                    private: true,
                    public: false,
                    auto_create_remote: None,
                    no_auto_create_remote: false,
                }
            ),
            RepoVisibility::Private
        );
    }

    #[test]
    fn create_auto_remote_prefers_cli_flags_over_config_default() {
        let mut config = test_config(Path::new("/tmp/repo-manager-test"));
        config.auto_create_remote = false;
        let mut args = CreateArgs {
            url: "github.com/me/tool".to_string(),
            private: false,
            public: false,
            auto_create_remote: None,
            no_auto_create_remote: false,
        };
        assert!(!create_auto_remote(&config, &args));
        args.auto_create_remote = Some(true);
        assert!(create_auto_remote(&config, &args));
        args.no_auto_create_remote = true;
        assert!(!create_auto_remote(&config, &args));
    }

    #[test]
    fn create_without_remote_initializes_local_managed_repo() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();

        create_repo(
            &config,
            &store,
            &Output { json: true },
            CreateArgs {
                url: "example.test/me/tool".to_string(),
                private: false,
                public: false,
                auto_create_remote: None,
                no_auto_create_remote: true,
            },
        )
        .unwrap();

        let path = config.clone_root.join("example.test/me/tool");
        assert!(is_bare_repository(&path).unwrap());
        assert_eq!(
            git_origin_url(&path).unwrap().as_deref(),
            Some("git@example.test:me/tool")
        );
        assert!(store.find_repo("example.test/me/tool").unwrap().is_some());
    }

    #[test]
    fn locally_created_repositories_support_first_push_without_upstream_setup() {
        for (input, expected_origin) in [
            ("git.sr.ht/~alice/project", "git@git.sr.ht:~alice/project"),
            (
                "git.example.test/alice/project",
                "git@git.example.test:alice/project",
            ),
            (
                "ssh://git@git.example.test:2222/alice/project",
                "ssh://git@git.example.test:2222/alice/project",
            ),
            (
                "ssh://git@git.sr.ht/~alice/project",
                "ssh://git@git.sr.ht/~alice/project",
            ),
            (
                "https://example.test/alice/project",
                "https://example.test/alice/project",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let config = test_config(dir.path());
            let store = Store::open(&config.state).unwrap();
            create_repo(
                &config,
                &store,
                &Output { json: true },
                CreateArgs {
                    url: input.to_string(),
                    private: false,
                    public: false,
                    auto_create_remote: None,
                    no_auto_create_remote: true,
                },
            )
            .unwrap();
            let locator = Locator::parse(input).unwrap();
            let path = locator_path(&config.clone_root, &locator);
            assert_eq!(
                git_origin_url(&path).unwrap().as_deref(),
                Some(expected_origin)
            );

            let remote = dir.path().join("remote");
            fs::create_dir_all(&remote).unwrap();
            run_git_in(&remote, ["init", "--bare"]).unwrap();
            // The repository is bare, so the first commit is made with plumbing
            // on the unborn branch, as a worktree of it would.
            let branch = git_output(&path, ["symbolic-ref", "HEAD"], "reading branch").unwrap();
            let tree = git_output(&path, ["mktree"], "writing empty tree").unwrap();
            let commit = git_output(
                &path,
                [
                    "-c",
                    "user.name=repo-manager",
                    "-c",
                    "user.email=repo-manager@example.com",
                    "commit-tree",
                    tree.trim(),
                    "-m",
                    "initial",
                ],
                "writing initial commit",
            )
            .unwrap();
            run_git_in(&path, ["update-ref", branch.trim(), commit.trim()]).unwrap();
            // Only the expected transport can reach the local stand-in. No network
            // protocol is allowed, and automatic upstream setup cannot mask a bug.
            let rewrite = format!(
                "url.{}.insteadOf={expected_origin}",
                file_url_for_path(&remote)
            );
            run_git_in(
                &path,
                [
                    "-c",
                    &rewrite,
                    "-c",
                    "protocol.allow=never",
                    "-c",
                    "protocol.file.allow=always",
                    "-c",
                    "push.default=simple",
                    "-c",
                    "push.autoSetupRemote=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "push",
                ],
            )
            .unwrap();
            let head = git_output(&path, ["rev-parse", "HEAD"], "reading commit").unwrap();
            assert_eq!(
                git_output(
                    &remote,
                    ["rev-parse", branch.trim()],
                    "reading pushed commit"
                )
                .unwrap(),
                head
            );
            assert_eq!(
                git_output(&path, ["rev-parse", "@{upstream}"], "reading upstream").unwrap(),
                head
            );
        }
    }

    #[test]
    fn create_refuses_existing_local_target_before_remote_calls() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let path = config.clone_root.join("github.com/example/project");
        fs::create_dir_all(&path).unwrap();

        let error = create_repo(
            &config,
            &store,
            &Output { json: true },
            CreateArgs {
                url: "https://github.com/example/project.git".to_string(),
                private: false,
                public: false,
                auto_create_remote: None,
                no_auto_create_remote: true,
            },
        )
        .unwrap_err();

        assert!(error.to_string().contains("target path already exists"));
    }

    #[test]
    fn create_builds_rest_and_sourcehut_requests() {
        let github = CreateForge {
            backend: ForgeBackend::Github,
            token_envs: vec!["GITHUB_TOKEN".to_string()],
            api_base_url: "https://api.github.com".to_string(),
        };
        let parts = RemoteRepoParts {
            owner: "org".to_string(),
            name: "tool".to_string(),
        };
        let github_request = rest_repository_create_request(
            &github,
            &parts,
            RepoVisibility::Public,
            "tok",
            "me",
            true,
        );
        assert_eq!(github_request.method, "POST");
        assert_eq!(github_request.url, "https://api.github.com/orgs/org/repos");
        assert!(
            github_request
                .headers
                .contains(&("Authorization".to_string(), "Bearer tok".to_string()))
        );
        let github_body: serde_json::Value =
            serde_json::from_str(github_request.body.as_deref().unwrap()).unwrap();
        assert_eq!(github_body["name"], "tool");
        assert_eq!(github_body["private"], false);

        let forgejo = CreateForge {
            backend: ForgeBackend::Forgejo,
            token_envs: vec!["FORGEJO_TOKEN".to_string()],
            api_base_url: "https://git.example.test".to_string(),
        };
        let forgejo_request = rest_authenticated_user_request(&forgejo, "tok", false);
        assert_eq!(forgejo_request.url, "https://git.example.test/api/v1/user");
        assert!(
            forgejo_request
                .headers
                .contains(&("Authorization".to_string(), "token tok".to_string()))
        );

        let sourcehut = CreateForge {
            backend: ForgeBackend::Sourcehut,
            token_envs: vec!["SOURCEHUT_TOKEN".to_string()],
            api_base_url: "https://git.sr.ht/query".to_string(),
        };
        let sourcehut_request =
            sourcehut_create_request(&sourcehut, "tok", "tool", RepoVisibility::Private);
        assert_eq!(sourcehut_request.method, "POST");
        assert_eq!(sourcehut_request.url, "https://git.sr.ht/query");
        let sourcehut_body: serde_json::Value =
            serde_json::from_str(sourcehut_request.body.as_deref().unwrap()).unwrap();
        assert_eq!(sourcehut_body["variables"]["name"], "tool");
        assert_eq!(sourcehut_body["variables"]["visibility"], "PRIVATE");
    }

    #[test]
    fn sourcehut_create_requires_tilde_owner_paths() {
        let locator = Locator::parse("https://git.sr.ht/~john/tool").unwrap();
        assert_eq!(
            parse_sourcehut_repo(&locator).unwrap(),
            RemoteRepoParts {
                owner: "john".to_string(),
                name: "tool".to_string()
            }
        );
        assert!(
            parse_sourcehut_repo(&Locator::parse("https://git.sr.ht/john/tool").unwrap()).is_err()
        );
    }

    #[test]
    fn derives_locator_paths_from_full_remote_path() {
        let root = Path::new("/tmp/clones");
        let locator =
            Locator::parse("git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git").unwrap();
        assert_eq!(
            locator_path(root, &locator),
            PathBuf::from("/tmp/clones/git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux")
        );
    }

    #[test]
    fn move_flags_identify_authority_prefix_and_leaf_changes() {
        let old = Locator::parse("github.com/org/repo").unwrap();
        let new = Locator::parse("codeberg.org/new-org/new-repo").unwrap();
        let plan = plan_move(
            Path::new("/tmp/clones"),
            Path::new("/tmp/dev-worktrees"),
            old,
            new,
            &[],
        );
        assert!(plan.flags.authority_changed);
        assert!(plan.flags.remote_path_changed);
        assert!(plan.flags.path_prefix_changed);
        assert!(plan.flags.leaf_name_changed);
    }

    #[test]
    fn aliases_for_repeated_churn_point_to_latest_path() {
        let first = Locator::parse("github.com/old/repo").unwrap();
        let second = Locator::parse("github.com/new/repo").unwrap();
        let third = Locator::parse("git.example.com/newer/project").unwrap();
        let plan = plan_move(
            Path::new("/tmp/clones"),
            Path::new("/tmp/dev-worktrees"),
            second.clone(),
            third.clone(),
            &[first.clone(), second],
        );
        let latest = locator_path(Path::new("/tmp/clones"), &third);
        assert_eq!(plan.aliases.len(), 2);
        assert!(plan.aliases.iter().all(|alias| alias.target_path == latest));
        assert!(
            plan.aliases
                .iter()
                .any(|alias| alias.alias_path == Path::new("/tmp/clones/github.com/old/repo"))
        );
    }

    #[test]
    fn move_plan_relocates_the_worktree_directory() {
        let old = Locator::parse("github.com/old-owner/old-name").unwrap();
        let new = Locator::parse("github.com/new-owner/new-name").unwrap();
        let plan = plan_move(
            Path::new("/tmp/clones"),
            Path::new("/tmp/dev-worktrees"),
            old,
            new,
            &[],
        );
        let worktrees = plan
            .worktrees
            .expect("a locator change must relocate the worktree directory");
        assert_eq!(
            worktrees.old_path,
            Path::new("/tmp/dev-worktrees/github.com/old-owner/old-name")
        );
        assert_eq!(
            worktrees.new_path,
            Path::new("/tmp/dev-worktrees/github.com/new-owner/new-name")
        );
    }

    #[test]
    fn move_plan_leaves_worktrees_alone_when_the_locator_does_not_move() {
        let same = Locator::parse("github.com/owner/name").unwrap();
        let plan = plan_move(
            Path::new("/tmp/clones"),
            Path::new("/tmp/dev-worktrees"),
            same.clone(),
            same,
            &[],
        );
        assert!(plan.worktrees.is_none());
    }

    #[test]
    fn move_relocates_worktrees_and_leaves_git_working_inside_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        // The production default: links must survive a move as relative paths.
        config.worktree_use_relative_paths = true;
        let store = Store::open(&config.state).unwrap();

        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        fs::write(seed.join("README.md"), "seed\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();

        let old_locator = Locator::parse("github.com/old-owner/old-name").unwrap();
        let clone_path = locator_path(&config.clone_root, &old_locator);
        clone_local_repo(&seed, &clone_path);
        run_git_in(
            &clone_path,
            [
                "remote",
                "set-url",
                "origin",
                "ssh://git@github.com/old-owner/old-name",
            ],
        )
        .unwrap();
        store.upsert_repo(&old_locator, &clone_path, None).unwrap();

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&clone_path),
            WorktreeAddArgs {
                repo_or_name: "topic".to_string(),
                name_or_start_point: None,
                start_point: None,
                branch: Some("topic".to_string()),
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();

        let old_worktree = locator_path(&config.dev_worktree_root, &old_locator).join("topic");
        assert!(
            old_worktree.is_dir(),
            "worktree should exist before the move"
        );
        // An older layout left an absolute `core.worktree` in the worktree's own
        // config; it must not survive the move pointing at the old location.
        let worktree_config = worktree_git_dir(&old_worktree)
            .unwrap()
            .join("config.worktree");
        set_git_config_value(
            &worktree_config,
            "core.worktree",
            old_worktree.to_str().unwrap(),
        )
        .unwrap();

        // A destination that is already occupied refuses the whole move before
        // either directory is renamed.
        let new_locator = Locator::parse("github.com/new-owner/new-name").unwrap();
        let occupied = locator_path(&config.dev_worktree_root, &new_locator);
        fs::create_dir_all(&occupied).unwrap();
        let error = move_repo(
            &config,
            &store,
            &Output { json: true },
            "github.com/old-owner/old-name",
            "ssh://git@github.com/new-owner/new-name",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("destination already exists"), "{error}");
        assert!(clone_path.is_dir(), "clone must not have moved: {error}");
        assert!(old_worktree.is_dir());
        fs::remove_dir(&occupied).unwrap();

        move_repo(
            &config,
            &store,
            &Output { json: true },
            "github.com/old-owner/old-name",
            "ssh://git@github.com/new-owner/new-name",
        )
        .unwrap();

        let new_worktree = locator_path(&config.dev_worktree_root, &new_locator).join("topic");
        assert!(
            new_worktree.is_dir(),
            "the worktree should have followed the clone to the new locator"
        );
        assert!(
            !old_worktree.exists(),
            "the worktree should not be left behind at the old locator"
        );

        // The point of the repair: both ends of the gitdir pointer were rewritten, so
        // ordinary Git commands still work inside the relocated worktree. Without it
        // this call fails with a dangling gitdir.
        let toplevel = git_output(
            &new_worktree,
            ["rev-parse", "--show-toplevel"],
            "reading relocated worktree root",
        )
        .unwrap();
        assert_eq!(
            fs::canonicalize(toplevel.trim()).unwrap(),
            fs::canonicalize(&new_worktree).unwrap()
        );
        // Relative links stay relative, so the tree keeps resolving from a host
        // that mounts it under another prefix.
        let pointer = fs::read_to_string(new_worktree.join(".git")).unwrap();
        assert!(
            pointer.starts_with("gitdir: ../"),
            "expected a relative gitdir pointer, got {pointer:?}"
        );
        assert!(
            read_git_config(&new_worktree, IdentityScope::Worktree, "core.worktree")
                .unwrap()
                .is_none(),
            "stale core.worktree must be dropped"
        );
    }

    #[test]
    fn worktree_add_generates_git_like_start_point_args() {
        let locator = Locator::parse("github.com/torvalds/linux").unwrap();
        let plan = plan_worktree_add(
            Path::new("/tmp/clones"),
            Path::new("/tmp/dev-worktrees"),
            locator,
            "topic",
            WorktreeAddOptions {
                start_point: Some("origin/master"),
                branch: Some("topic-branch"),
                detach: false,
                force: true,
                relative_paths: true,
            },
        )
        .unwrap();
        assert_eq!(
            plan.git_args,
            vec![
                "-c",
                "worktree.useRelativePaths=true",
                "worktree",
                "add",
                "--relative-paths",
                "--force",
                "-b",
                "topic-branch",
                "/tmp/dev-worktrees/github.com/torvalds/linux/topic",
                "origin/master",
            ]
        );
    }

    #[test]
    fn repair_plan_parser_accepts_pick_drop_and_deleted_lines() {
        let operations = vec![
            test_repair_operation(1, "one"),
            test_repair_operation(2, "two"),
            test_repair_operation(3, "three"),
        ];

        let selected = parse_repair_plan(
            "# comment\npick 1 one\ndrop 2 two\np 3 three\n",
            &operations,
        )
        .unwrap();

        assert!(selected.contains(&1));
        assert!(!selected.contains(&2));
        assert!(selected.contains(&3));
        assert_eq!(selected.len(), 2);
        assert!(parse_repair_plan("pick 4 unknown\n", &operations).is_err());
        assert!(parse_repair_plan("pick 1 one\npick 1 duplicate\n", &operations).is_err());
    }

    #[test]
    fn repair_plan_formatter_uses_one_line_per_operation() {
        let operations = vec![
            test_repair_operation(1, "one"),
            test_repair_operation(2, "two"),
        ];

        let text = format_repair_plan(&operations);
        let operation_lines = text
            .lines()
            .filter(|line| line.starts_with("pick "))
            .collect::<Vec<_>>();

        assert_eq!(operation_lines, vec!["pick 1 one", "pick 2 two"]);
        assert!(!text.contains("#   path:"));
        assert!(!text.contains("#   reason:"));
        assert!(!text.contains("#   locator(s):"));
    }

    #[test]
    fn repair_report_output_numbers_and_groups_redundant_format_issues() {
        let shared_path = PathBuf::from("/tmp/clones/github.com/upstream/project");
        let report = RepairReport {
            action: "check",
            check: true,
            stale_paths: vec![RepairStalePath {
                repo_id: 1,
                locator: Locator::parse("example.com/missing").unwrap(),
                path: PathBuf::from("/tmp/clones/example.com/missing"),
                status: RepairStalePathStatus::NeedsPrune,
                reasons: vec!["recorded checkout path does not exist".to_string()],
                blocking_dependents: Vec::new(),
            }],
            repository_formats: vec![
                RepairRepositoryFormat {
                    repo_id: 2,
                    locator: Locator::parse("github.com/upstream/project").unwrap(),
                    path: shared_path.clone(),
                    status: RepairRepositoryFormatStatus::NeedsBareConversion,
                    reasons: vec![
                        "managed clone-root repository is non-bare"
                            .to_string(),
                    ],
                },
                RepairRepositoryFormat {
                    repo_id: 3,
                    locator: Locator::parse("github.com/fork/project").unwrap(),
                    path: shared_path,
                    status: RepairRepositoryFormatStatus::NeedsBareConversion,
                    reasons: vec![
                        "managed clone-root repository is non-bare"
                            .to_string(),
                    ],
                },
            ],
            untracked_checkouts: Vec::new(),
            relationships: vec![RepairRelationship {
                relationship: "fork".to_string(),
                dependent_locator: Locator::parse("github.com/fork/project").unwrap(),
                controlling_locator: Locator::parse("github.com/upstream/project").unwrap(),
                dependent_path: PathBuf::from("/tmp/clones/github.com/fork/project"),
                controlling_path: PathBuf::from("/tmp/clones/github.com/upstream/project"),
                status: RepairStatus::NeedsRepair,
                reasons: vec![
                    "canonical repository is non-bare: /tmp/clones/github.com/upstream/project"
                        .to_string(),
                    "fork checkout is non-bare: /tmp/clones/github.com/fork/project".to_string(),
                    "fork checkout is not a repo-manager namespace view: /tmp/clones/github.com/fork/project"
                        .to_string(),
                ],
                shared_git_dir: None,
            }],
            identities: Vec::new(),
            skipped: Vec::new(),
            backups: Vec::new(),
        };

        let text = format_repair_report(&report);

        assert!(text.contains("[1] needs prune: example.com/missing"));
        assert!(
            text.contains("[2] needs bare conversion: /tmp/clones/github.com/upstream/project")
        );
        assert!(text.contains("locator(s): github.com/upstream/project, github.com/fork/project"));
        assert!(text.contains(
            "[3] needs repair: fork github.com/fork/project -> github.com/upstream/project"
        ));
        assert!(text.contains("canonical and fork repositories are non-bare"));
        assert_eq!(
            text.matches("managed clone-root repository is non-bare")
                .count(),
            0
        );
    }

    fn test_repair_operation(id: usize, summary: &str) -> RepairOperation {
        RepairOperation {
            id,
            summary: summary.to_string(),
            kind: RepairOperationKind::PruneStale(RepairStalePath {
                repo_id: id as i64,
                locator: Locator::parse(&format!("example.com/{summary}")).unwrap(),
                path: PathBuf::from(format!("/tmp/{summary}")),
                status: RepairStalePathStatus::NeedsPrune,
                reasons: Vec::new(),
                blocking_dependents: Vec::new(),
            }),
        }
    }

    #[test]
    fn relocated_origin_urls_preserve_existing_style_when_possible() {
        let locator = Locator::parse("github.com/new-owner/new-name").unwrap();
        assert_eq!(
            remote_url_for_locator(Some("https://github.com/old-owner/old-name.git"), &locator),
            "https://github.com/new-owner/new-name.git"
        );
        assert_eq!(
            remote_url_for_locator(Some("git@github.com:old-owner/old-name.git"), &locator),
            "git@github.com:new-owner/new-name.git"
        );
        assert_eq!(
            remote_url_for_locator(Some("git@github.com:/old-owner/old-name.git"), &locator),
            "git@github.com:new-owner/new-name.git"
        );
        assert_eq!(
            remote_url_for_locator(
                Some("ssh://git@github.com/old-owner/old-name.git"),
                &locator
            ),
            "ssh://git@github.com/new-owner/new-name.git"
        );
    }

    #[test]
    fn store_records_successor_without_rename_alias() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("repos.sqlite")).unwrap();
        store
            .record_successor(
                "github.com/old/project",
                &Locator::parse("github.com/new/project").unwrap(),
            )
            .unwrap();
        assert!(store.find_repo("github.com/old/project").unwrap().is_none());
    }

    #[test]
    fn move_keeps_one_repository_identity_for_old_and_new_locator() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("repos.sqlite")).unwrap();
        let old = Locator::parse("github.com/example/old").unwrap();
        let new = Locator::parse("github.com/example/new").unwrap();
        let clone_root = dir.path().join("clones");
        let old_path = locator_path(&clone_root, &old);
        let id = store.upsert_repo(&old, &old_path, None).unwrap();

        let plan = plan_move(
            &clone_root,
            &dir.path().join("dev-worktrees"),
            old.clone(),
            new.clone(),
            std::slice::from_ref(&old),
        );
        store.apply_move_metadata(id, &plan).unwrap();

        assert_eq!(store.find_repo(&old.key()).unwrap().unwrap().id, id);
        assert_eq!(store.find_repo(&new.key()).unwrap().unwrap().id, id);
        assert_eq!(store.current_repos().unwrap().len(), 1);
        assert_eq!(store.current_repos().unwrap()[0].path, plan.new_path);
        assert_eq!(store.upsert_repo(&new, &plan.new_path, None).unwrap(), id);
    }

    #[test]
    fn repository_path_has_one_owner_even_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("repos.sqlite")).unwrap();
        let canonical = Locator::parse("github.com/example/canonical").unwrap();
        let fork = Locator::parse("github.com/example/fork").unwrap();
        let path = dir.path().join("canonical");
        let alias = dir.path().join("alias");
        fs::create_dir(&path).unwrap();
        std::os::unix::fs::symlink(&path, &alias).unwrap();

        store.upsert_repo(&canonical, &path, None).unwrap();
        assert!(
            store
                .upsert_repo(&fork, &path, Some(&canonical.key()))
                .unwrap_err()
                .to_string()
                .contains("already owned")
        );
        assert!(store.upsert_repo(&fork, &alias, None).is_err());
        assert_eq!(store.current_repos().unwrap().len(), 1);
        assert!(store.find_repo(&fork.key()).unwrap().is_none());
    }

    #[test]
    fn rows_written_without_a_path_key_get_one_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("repos.sqlite");
        let store = Store::open(&state).unwrap();
        let first = Locator::parse("github.com/example/first").unwrap();
        store
            .upsert_repo(&first, &dir.path().join("first"), None)
            .unwrap();
        // An older binary inserts without the column, leaving the default.
        store
            .conn
            .execute(
                "INSERT INTO repos (identity, current_authority, current_remote_path, current_path)
                 VALUES ('github.com/example/second', 'github.com', 'example/second', ?1)",
                params![dir.path().join("second").display().to_string()],
            )
            .unwrap();
        drop(store);

        let reopened = Store::open(&state).unwrap();
        let empty: i64 = reopened
            .conn
            .query_row(
                "SELECT COUNT(*) FROM repos WHERE path_key = ''",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(empty, 0);
        let third = Locator::parse("github.com/example/third").unwrap();
        reopened
            .upsert_repo(&third, &dir.path().join("third"), None)
            .unwrap();
        assert_eq!(reopened.current_repos().unwrap().len(), 3);
    }

    #[test]
    fn legacy_shared_paths_keep_canonical_and_historical_locator() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("repos.sqlite");
        let store = Store::open(&state).unwrap();
        let canonical = Locator::parse("github.com/example/canonical").unwrap();
        let fork = Locator::parse("github.com/example/fork").unwrap();
        let old = Locator::parse("github.com/example/old-name").unwrap();
        let renamed = Locator::parse("github.com/example/new-name").unwrap();
        let canonical_path = dir.path().join("canonical");
        let renamed_path = dir.path().join("renamed");
        let canonical_id = store
            .upsert_repo(&canonical, &canonical_path, None)
            .unwrap();
        let old_id = store.upsert_repo(&old, &renamed_path, None).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO aliases (repo_id, alias_path, target_path) VALUES (?1, ?2, ?3)",
                params![
                    old_id,
                    dir.path().join("old-name").display().to_string(),
                    renamed_path.display().to_string()
                ],
            )
            .unwrap();
        store
            .conn
            .execute_batch(
                "DROP INDEX repos_path_key_unique; ALTER TABLE repos DROP COLUMN path_key",
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO repos (identity, current_authority, current_remote_path, current_path, canonical_identity)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    fork.key(),
                    fork.authority,
                    fork.remote_path,
                    canonical_path.display().to_string(),
                    canonical.key()
                ],
            )
            .unwrap();
        let fork_id = store.conn.last_insert_rowid();
        store
            .record_locator(fork_id, &fork, &canonical_path, true)
            .unwrap();
        store.record_fork(fork_id, canonical_id).unwrap();
        store
            .conn
            .execute(
                "UPDATE repos SET current_authority = ?2, current_remote_path = ?3 WHERE id = ?1",
                params![old_id, renamed.authority, renamed.remote_path],
            )
            .unwrap();
        store
            .record_locator(old_id, &renamed, &renamed_path, true)
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO repos (identity, current_authority, current_remote_path, current_path)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    renamed.key(),
                    renamed.authority,
                    renamed.remote_path,
                    renamed_path.display().to_string()
                ],
            )
            .unwrap();
        let redundant_id = store.conn.last_insert_rowid();
        store
            .record_locator(redundant_id, &renamed, &renamed_path, true)
            .unwrap();
        drop(store);

        let migrated = Store::open(&state).unwrap();
        assert_eq!(migrated.current_repos().unwrap().len(), 2);
        assert_eq!(migrated.find_repo(&old.key()).unwrap().unwrap().id, old_id);
        assert_eq!(
            migrated.find_repo(&renamed.key()).unwrap().unwrap().id,
            old_id
        );
        assert_eq!(migrated.aliases(&old.key()).unwrap().len(), 1);
        assert!(migrated.find_repo(&fork.key()).unwrap().is_none());
        assert!(migrated.shared_git_dir_relationships().unwrap().is_empty());
        assert!(
            migrated
                .upsert_repo(&fork, &canonical_path, Some(&canonical.key()))
                .is_err()
        );
    }

    #[test]
    fn ambiguous_legacy_path_ownership_fails_without_removing_records() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("repos.sqlite");
        let store = Store::open(&state).unwrap();
        let first = Locator::parse("github.com/example/first").unwrap();
        let second = Locator::parse("github.com/example/second").unwrap();
        let shared = dir.path().join("shared");
        store.upsert_repo(&first, &shared, None).unwrap();
        store
            .conn
            .execute_batch(
                "DROP INDEX repos_path_key_unique; ALTER TABLE repos DROP COLUMN path_key",
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO repos (identity, current_authority, current_remote_path, current_path)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    second.key(),
                    second.authority,
                    second.remote_path,
                    shared.display().to_string()
                ],
            )
            .unwrap();
        drop(store);

        let error = Store::open(&state).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("ambiguous repository identities")
        );
        let conn = Connection::open(&state).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM repos", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn clone_repo_honors_bare_clone_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "bare clone\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let url = file_url_for_path(&seed);
        let locator = Locator::parse(&url).unwrap();
        let clone_path = locator_path(&config.clone_root, &locator);

        clone_repo(&config, &store, &Output { json: true }, &url).unwrap();

        assert!(is_bare_repository(&clone_path).unwrap());
        assert!(!clone_path.join(".git").exists());
        assert!(store.find_repo(&locator.key()).unwrap().is_some());
    }

    #[test]
    fn clone_repo_records_first_background_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.background_fetch_minimum_interval_seconds = Some(60);
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let url = file_url_for_path(&seed);
        let locator = Locator::parse(&url).unwrap();

        clone_repo(&config, &store, &Output { json: true }, &url).unwrap();

        let now = epoch_seconds().unwrap();
        let candidates = store.background_fetch_candidates(now, 60).unwrap();
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.locator != locator),
            "a fresh clone must not wait for the daemon's first fetch"
        );
        let (last_fetch_at, status): (Option<i64>, String) = store
            .conn
            .query_row(
                "SELECT last_fetch_at, last_status FROM background_fetch",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(last_fetch_at.is_some_and(|at| now - at < 60));
        assert_eq!(status, "changed");
    }

    #[test]
    fn fork_repo_honors_bare_clone_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_seed = dir.path().join("canonical-seed");
        let fork_seed = dir.path().join("fork-seed");
        fs::create_dir_all(&canonical_seed).unwrap();
        run_git_in(&canonical_seed, ["init"]).unwrap();
        run_git_in(&canonical_seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "canonical\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&canonical_seed, &fork_seed);
        fs::write(fork_seed.join("fork.txt"), "fork\n").unwrap();
        run_git_in(&fork_seed, ["add", "."]).unwrap();
        run_git_in(
            &fork_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "fork",
            ],
        )
        .unwrap();
        let canonical_url = file_url_for_path(&canonical_seed);
        let fork_url = file_url_for_path(&fork_seed);
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_locator = Locator::parse(&fork_url).unwrap();
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        fs::create_dir_all(canonical_path.parent().unwrap()).unwrap();
        run_git_clone(&canonical_url, &canonical_path, true, None).unwrap();
        store
            .upsert_repo(&canonical_locator, &canonical_path, None)
            .unwrap();

        fork_repo(
            &config,
            &store,
            &Output { json: true },
            &fork_url,
            &canonical_url,
        )
        .unwrap();

        let view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        assert_eq!(view.locator, fork_locator);
        assert_eq!(view.canonical_locator, canonical_locator);
        assert_eq!(view.canonical_path, canonical_path);
        assert!(
            git_dir_ref_exists(
                &view.canonical_path,
                &format!("{}/remotes/fork/main", view.refs_prefix)
            )
            .unwrap()
        );
        assert!(!fork_path.join("objects").exists());
        assert!(!fork_path.join(".git").exists());
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM forks", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn remote_references_go_to_git_as_given_except_bare_locators() {
        let (locator, url) = resolve_remote_reference("git.example.test/owner/name").unwrap();
        assert_eq!(
            locator,
            Locator::parse("git.example.test/owner/name").unwrap()
        );
        assert_eq!(url, "git@git.example.test:owner/name");

        for input in [
            "git@git.example.test:owner/name",
            "ssh://git@git.example.test/owner/name.git",
            "https://git.example.test/owner/name.git",
        ] {
            let (locator, url) = resolve_remote_reference(input).unwrap();
            assert_eq!(locator, Locator::parse(input).unwrap());
            assert_eq!(url, input);
        }
    }

    #[test]
    fn worktree_context_resolves_to_the_clone_root_entry_it_belongs_to() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_seed = dir.path().join("canonical-seed");
        let fork_seed = dir.path().join("fork-seed");
        fs::create_dir_all(&canonical_seed).unwrap();
        run_git_in(&canonical_seed, ["init"]).unwrap();
        run_git_in(&canonical_seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "canonical\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&canonical_seed, &fork_seed);
        let canonical_url = file_url_for_path(&canonical_seed);
        let fork_url = file_url_for_path(&fork_seed);
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_locator = Locator::parse(&fork_url).unwrap();
        clone_repo(&config, &store, &Output { json: true }, &canonical_url).unwrap();
        fork_repo(
            &config,
            &store,
            &Output { json: true },
            &fork_url,
            &canonical_url,
        )
        .unwrap();
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let mut view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        let fork_worktree =
            create_repo_view_worktree(&config, &mut view, "dev", None, None, false, false, false)
                .unwrap()
                .worktree_path;
        let nested = fork_worktree.join("nested");
        fs::create_dir_all(&nested).unwrap();

        match repo_context(&config, &store, Some(&nested)).unwrap() {
            RepoContext::View(view) => assert_eq!(view.locator, fork_locator),
            RepoContext::Managed(repo) => {
                panic!("fork worktree resolved to {}", repo.current.key())
            }
        }

        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        let outside = dir.path().join("outside-worktree");
        run_git_in(
            &canonical_path,
            [
                "worktree",
                "add",
                "--detach",
                outside.to_str().unwrap(),
                "main",
            ],
        )
        .unwrap();
        match repo_context(&config, &store, Some(&outside)).unwrap() {
            RepoContext::Managed(repo) => assert_eq!(repo.current, canonical_locator),
            RepoContext::View(view) => panic!("worktree resolved to view {}", view.locator.key()),
        }
    }

    #[test]
    fn namespace_view_fetch_branch_and_worktree_use_canonical_storage() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_seed = dir.path().join("canonical-seed");
        let fork_seed = dir.path().join("fork-seed");
        fs::create_dir_all(&canonical_seed).unwrap();
        run_git_in(&canonical_seed, ["init"]).unwrap();
        run_git_in(&canonical_seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "canonical\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&canonical_seed, &fork_seed);
        fs::write(fork_seed.join("fork.txt"), "fork\n").unwrap();
        run_git_in(&fork_seed, ["add", "."]).unwrap();
        run_git_in(
            &fork_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "fork",
            ],
        )
        .unwrap();
        let canonical_url = file_url_for_path(&canonical_seed);
        let fork_url = file_url_for_path(&fork_seed);
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_locator = Locator::parse(&fork_url).unwrap();
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        let fork_path = locator_path(&config.clone_root, &fork_locator);

        fork_repo(
            &config,
            &store,
            &Output { json: true },
            &fork_url,
            &canonical_url,
        )
        .unwrap();
        let view = read_repo_view_metadata(&fork_path).unwrap().unwrap();

        fs::write(fork_seed.join("fork2.txt"), "fork2\n").unwrap();
        run_git_in(&fork_seed, ["add", "."]).unwrap();
        run_git_in(
            &fork_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "fork2",
            ],
        )
        .unwrap();
        fetch_repo(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            FetchArgs {
                remote: "origin".to_string(),
            },
        )
        .unwrap();
        let fetched = git_dir_output(
            &canonical_path,
            [
                "rev-parse",
                &format!("{}/remotes/fork/main", view.refs_prefix),
            ],
            "reading fetched fork ref",
        )
        .unwrap();
        assert_eq!(
            fetched.trim(),
            git_output(&fork_seed, ["rev-parse", "HEAD"], "reading fork head")
                .unwrap()
                .trim()
        );

        branch_repo(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            BranchArgs {
                branch: Some("topic".to_string()),
                start_point: Some("origin/main".to_string()),
            },
        )
        .unwrap();
        let topic_ref = format!("{}/heads/topic", view.refs_prefix);
        assert!(git_dir_ref_exists(&canonical_path, &topic_ref).unwrap());

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            WorktreeAddArgs {
                repo_or_name: "topic-worktree".to_string(),
                name_or_start_point: Some("topic".to_string()),
                start_point: None,
                branch: None,
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();
        let worktree_path =
            locator_path(&config.dev_worktree_root, &fork_locator).join("topic-worktree");
        let git_dir = fs::read_to_string(worktree_path.join(".git"))
            .unwrap()
            .trim()
            .strip_prefix("gitdir: ")
            .map(PathBuf::from)
            .unwrap();
        let git_dir = if git_dir.is_absolute() {
            git_dir
        } else {
            worktree_path.join(git_dir)
        };
        let expected_head = if git_supports_local_namespace_config() {
            "ref: refs/heads/topic\n".to_string()
        } else {
            format!("ref: {topic_ref}\n")
        };
        assert_eq!(
            fs::read_to_string(git_dir.join("HEAD")).unwrap(),
            expected_head
        );
        assert_eq!(
            git_remote_url(&worktree_path, "fork").unwrap(),
            Some(fork_url)
        );
        fs::write(worktree_path.join("topic.txt"), "topic\n").unwrap();
        run_git_in(&worktree_path, ["add", "topic.txt"]).unwrap();
        run_git_in(
            &worktree_path,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "topic",
            ],
        )
        .unwrap();
        run_git_in(&worktree_path, ["push"]).unwrap();
        assert!(!canonical_seed.join(".git/refs/heads/topic").exists());
        assert_eq!(
            git_output(
                &fork_seed,
                ["rev-parse", "refs/heads/topic"],
                "reading pushed topic"
            )
            .unwrap()
            .trim(),
            git_output(
                &worktree_path,
                ["rev-parse", "HEAD"],
                "reading worktree head"
            )
            .unwrap()
            .trim()
        );

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            WorktreeAddArgs {
                repo_or_name: "review-worktree".to_string(),
                name_or_start_point: Some("origin/main".to_string()),
                start_point: None,
                branch: Some("review".to_string()),
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();
        let review_worktree_path =
            locator_path(&config.dev_worktree_root, &fork_locator).join("review-worktree");
        assert_eq!(
            git_output(
                &review_worktree_path,
                ["symbolic-ref", "HEAD"],
                "reading explicit worktree branch"
            )
            .unwrap()
            .trim(),
            "refs/heads/review"
        );
        assert!(
            git_output(
                &review_worktree_path,
                ["rev-parse", "--verify", "refs/heads/review"],
                "resolving explicit worktree branch"
            )
            .is_ok()
        );

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            WorktreeAddArgs {
                repo_or_name: "detached-worktree".to_string(),
                name_or_start_point: Some("origin/main".to_string()),
                start_point: None,
                branch: None,
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();
        let detached_worktree_path =
            locator_path(&config.dev_worktree_root, &fork_locator).join("detached-worktree");
        assert_eq!(
            git_output(
                &detached_worktree_path,
                ["branch", "--show-current"],
                "reading detached worktree branch"
            )
            .unwrap()
            .trim(),
            ""
        );

        let dump = check_dump_report(&config, &store).unwrap();
        let worktree = dump
            .git_directories
            .iter()
            .find(|entry| entry.path == worktree_path)
            .unwrap();
        assert_eq!(
            worktree.repository.as_deref(),
            Some(repository_path_id(&config, &fork_path).as_str())
        );
        assert_eq!(worktree.repository_type.as_deref(), Some("fork"));
        assert_eq!(
            worktree.namespace.as_deref(),
            Some(view.refs_prefix.as_str())
        );
        let detached_worktree = dump
            .git_directories
            .iter()
            .find(|entry| entry.path == detached_worktree_path)
            .unwrap();
        assert_eq!(
            detached_worktree.repository.as_deref(),
            Some(repository_path_id(&config, &fork_path).as_str())
        );
        assert_eq!(detached_worktree.repository_type.as_deref(), Some("fork"));
        assert_eq!(
            detached_worktree.namespace.as_deref(),
            Some(view.refs_prefix.as_str())
        );

        assert!(!fork_path.join("objects").exists());
    }

    #[test]
    fn manage_moves_existing_repo_from_subdirectory_and_registers_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let seed = dir.path().join("seed");
        let current_path = dir.path().join("imports/current");
        let managed_path = config.clone_root.join("example.com/current");
        let other_path = config.clone_root.join("example.com/other");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        fs::write(seed.join("README.md"), "shared history\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &current_path);
        clone_local_repo(&seed, &other_path);
        run_git_in(
            &current_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/current.git",
            ],
        )
        .unwrap();
        run_git_in(
            &current_path,
            [
                "remote",
                "add",
                "upstream",
                "https://example.com/upstream.git",
            ],
        )
        .unwrap();
        run_git_in(
            &other_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/other.git",
            ],
        )
        .unwrap();
        let nested = current_path.join("nested");
        fs::create_dir_all(&nested).unwrap();

        let store = Store::open(&config.state).unwrap();
        manage_repo(
            &config,
            &store,
            &Output { json: true },
            ManageArgs {
                path: nested,
                assume_origin_as_canonical: true,
            },
        )
        .unwrap();

        assert!(!current_path.exists());
        assert!(managed_path.exists());
        // The checkout became the bare repository and its branch moved to a
        // development worktree.
        assert!(is_bare_repository(&managed_path).unwrap());
        let branch = git_output(
            &managed_path,
            ["symbolic-ref", "--short", "HEAD"],
            "reading HEAD",
        )
        .unwrap()
        .trim()
        .to_string();
        let worktree_path = config
            .dev_worktree_root
            .join("example.com/current")
            .join(&branch);
        assert_eq!(
            fs::read_to_string(worktree_path.join("README.md")).unwrap(),
            "shared history\n"
        );
        assert!(store.find_repo("example.com/current").unwrap().is_some());
        assert!(store.find_repo("example.com/upstream").unwrap().is_none());
        assert!(store.shared_git_dir_relationships().unwrap().is_empty());
        assert!(store.related_suggestions(true).unwrap().is_empty());
    }

    #[test]
    fn manage_moves_checkout_when_path_locator_differs_from_origin() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let repo_path = config.clone_root.join("wrong/place");
        let managed_path = config.clone_root.join("example.com/right");
        fs::create_dir_all(&repo_path).unwrap();
        run_git_in(&repo_path, ["init"]).unwrap();
        run_git_in(
            &repo_path,
            ["remote", "add", "origin", "https://example.com/right.git"],
        )
        .unwrap();
        let store = Store::open(&config.state).unwrap();

        manage_repo(
            &config,
            &store,
            &Output { json: true },
            ManageArgs {
                path: repo_path,
                assume_origin_as_canonical: true,
            },
        )
        .unwrap();

        assert!(managed_path.exists());
        assert!(store.find_repo("example.com/right").unwrap().is_some());
    }

    #[test]
    fn manage_prunes_empty_source_parent_directories_under_root() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let source_path = config.root.join("repos/codeberg.org/dnkl/fuzzel");
        let managed_path = config.clone_root.join("codeberg.org/dnkl/fuzzel");
        fs::create_dir_all(&source_path).unwrap();
        run_git_in(&source_path, ["init"]).unwrap();
        run_git_in(
            &source_path,
            [
                "remote",
                "add",
                "origin",
                "https://codeberg.org/dnkl/fuzzel.git",
            ],
        )
        .unwrap();
        let store = Store::open(&config.state).unwrap();

        manage_repo(
            &config,
            &store,
            &Output { json: true },
            ManageArgs {
                path: source_path.clone(),
                assume_origin_as_canonical: true,
            },
        )
        .unwrap();

        assert!(managed_path.exists());
        assert!(!source_path.exists());
        assert!(!config.root.join("repos/codeberg.org").exists());
        assert!(config.root.exists());
        assert!(
            store
                .find_repo("codeberg.org/dnkl/fuzzel")
                .unwrap()
                .is_some()
        );
    }

    /// Seed a canonical repository with one commit on `main` and a fork of it
    /// with one more commit; returns `(canonical_seed, fork_seed)`.
    fn seed_canonical_and_fork(dir: &Path) -> (PathBuf, PathBuf) {
        let canonical_seed = dir.join("canonical-seed");
        let fork_seed = dir.join("fork-seed");
        fs::create_dir_all(&canonical_seed).unwrap();
        run_git_in(&canonical_seed, ["init", "-b", "main"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "canonical\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&canonical_seed, &fork_seed);
        fs::write(fork_seed.join("fork.txt"), "fork\n").unwrap();
        run_git_in(&fork_seed, ["add", "."]).unwrap();
        run_git_in(
            &fork_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "fork",
            ],
        )
        .unwrap();
        (canonical_seed, fork_seed)
    }

    #[test]
    fn manage_folds_dependent_checkout_into_canonical_view_with_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let (canonical_seed, fork_seed) = seed_canonical_and_fork(dir.path());
        let fork_url = format!("file://localhost{}", fork_seed.display());
        let canonical_url = format!("file://localhost{}", canonical_seed.display());
        let fork_locator = Locator::parse(&fork_url).unwrap();
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        // A checkout already at its locator path, on a branch only it knows.
        clone_local_repo(&fork_seed, &fork_path);
        run_git_in(&fork_path, ["checkout", "-b", "topic"]).unwrap();
        fs::write(fork_path.join("topic.txt"), "topic\n").unwrap();
        run_git_in(&fork_path, ["add", "."]).unwrap();
        run_git_in(
            &fork_path,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "topic",
            ],
        )
        .unwrap();
        let topic_commit = git_output(&fork_path, ["rev-parse", "HEAD"], "reading topic").unwrap();

        let mut view = manage_dependent_checkout(
            &config,
            &store,
            &fork_locator,
            &fork_path,
            &canonical_locator,
            &canonical_url,
            ManageRelationship::Fork,
        )
        .unwrap();
        let worktree = create_repo_view_worktree(
            &config,
            &mut view,
            "topic",
            Some("topic"),
            None,
            false,
            false,
            false,
        )
        .unwrap();

        // The canonical repository was cloned bare; the fork path is a view,
        // not a checkout; nothing under the clone root has a working tree.
        assert!(is_bare_repository(&canonical_path).unwrap());
        assert!(read_repo_view_metadata(&fork_path).unwrap().is_some());
        assert!(!fork_path.join(".git").exists());
        assert!(!fork_path.join("fork.txt").exists());
        // The unpushed branch survived in the fork's namespace and is what
        // the development worktree has checked out.
        let namespace_topic = format!("{}/heads/topic", view.refs_prefix);
        assert!(git_dir_ref_exists(&canonical_path, &namespace_topic).unwrap());
        assert_eq!(
            worktree.worktree_path,
            locator_path(&config.dev_worktree_root, &fork_locator).join("topic")
        );
        assert_eq!(
            git_output(
                &worktree.worktree_path,
                ["rev-parse", "HEAD"],
                "reading worktree"
            )
            .unwrap(),
            topic_commit
        );
        assert_eq!(
            fs::read_to_string(worktree.worktree_path.join("topic.txt")).unwrap(),
            "topic\n"
        );
        // The relationship is recorded against the canonical storage.
        let relationships = store.shared_git_dir_relationships().unwrap();
        assert_eq!(relationships.len(), 1);
        assert_eq!(relationships[0].relationship, "fork");
        assert_eq!(relationships[0].dependent_locator, fork_locator);
        assert_eq!(relationships[0].controlling_path, canonical_path);
    }

    #[test]
    fn manage_refuses_a_dirty_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let (canonical_seed, _) = seed_canonical_and_fork(dir.path());
        let checkout = dir.path().join("checkout");
        clone_local_repo(&canonical_seed, &checkout);
        run_git_in(
            &checkout,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/dirty.git",
            ],
        )
        .unwrap();
        fs::write(checkout.join("README.md"), "edited\n").unwrap();

        let error = manage_repo(
            &config,
            &store,
            &Output { json: true },
            ManageArgs {
                path: checkout.clone(),
                assume_origin_as_canonical: true,
            },
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("uncommitted or untracked changes"),
            "{error}"
        );
        assert!(
            checkout.join(".git").is_dir(),
            "checkout must be left in place"
        );
        assert!(!config.clone_root.join("example.com/dirty").exists());
        assert!(store.find_repo("example.com/dirty").unwrap().is_none());
    }

    #[test]
    fn manage_rejects_unlocatable_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let repo_path = dir.path().join("outside");
        fs::create_dir_all(&repo_path).unwrap();
        run_git_in(&repo_path, ["init"]).unwrap();
        let store = Store::open(&config.state).unwrap();

        let error = manage_repo(
            &config,
            &store,
            &Output { json: true },
            ManageArgs {
                path: repo_path,
                assume_origin_as_canonical: true,
            },
        )
        .unwrap_err();

        assert!(error.to_string().contains("prompt response ended"));
    }

    #[test]
    fn reconcile_applies_origin_locator_drift() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("code");
        let clone_root = clone_root_for(&root);
        let dev_worktree_root = dev_worktree_root_for(&root);
        let old_locator = Locator::parse("example.com/old/project").unwrap();
        let repo_path = locator_path(&clone_root, &old_locator);
        fs::create_dir_all(&repo_path).unwrap();
        run_git_in(&repo_path, ["init"]).unwrap();
        run_git_in(
            &repo_path,
            [
                "remote",
                "add",
                "origin",
                "https://github.com/new/project.git",
            ],
        )
        .unwrap();

        let store = Store::open(&dir.path().join("repos.sqlite")).unwrap();
        store.upsert_repo(&old_locator, &repo_path, None).unwrap();
        let config = Config {
            config_path: dir.path().join("config.json"),
            state: dir.path().join("repos.sqlite"),
            cache_root: dir.path().join("cache"),
            root,
            clone_root,
            dev_worktree_root,
            rpc_url: test_rpc_url(dir.path()),
            client_id: generate_client_id().unwrap(),
            assume_origin_as_canonical: false,
            auto_create_remote: true,
            worktree_use_relative_paths: false,
            create_default_visibility: RepoVisibility::Private,
            forges: HashMap::new(),
            identities: BTreeMap::new(),
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED,
            keep_default_branches_aligned: DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED,
        };

        let report = reconcile_repos(&config, &store).unwrap();
        assert_eq!(report.planned_moves.len(), 1);
        assert_eq!(
            report.planned_moves[0].plan.new_locator,
            Locator::parse("github.com/new/project").unwrap()
        );
        assert!(report.skipped.is_empty());
    }

    #[test]
    fn reconcile_updates_origin_for_forge_redirect() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("code");
        let clone_root = clone_root_for(&root);
        let dev_worktree_root = dev_worktree_root_for(&root);
        let old_locator = Locator::parse("github.com/old-owner/old-name").unwrap();
        let new_locator = Locator::parse("github.com/new-owner/new-name").unwrap();
        let old_path = locator_path(&clone_root, &old_locator);
        let new_path = locator_path(&clone_root, &new_locator);
        fs::create_dir_all(&old_path).unwrap();
        run_git_in(&old_path, ["init"]).unwrap();
        run_git_in(
            &old_path,
            [
                "remote",
                "add",
                "origin",
                "https://github.com/old-owner/old-name.git",
            ],
        )
        .unwrap();

        let cache_root = dir.path().join("cache");
        write_cached_github_response(
            &cache_root,
            &old_locator,
            r#"{"full_name":"new-owner/new-name"}"#,
        )
        .unwrap();
        let store = Store::open(&dir.path().join("repos.sqlite")).unwrap();
        store.upsert_repo(&old_locator, &old_path, None).unwrap();
        let config = Config {
            config_path: dir.path().join("config.json"),
            state: dir.path().join("repos.sqlite"),
            cache_root,
            root,
            clone_root,
            dev_worktree_root,
            rpc_url: test_rpc_url(dir.path()),
            client_id: generate_client_id().unwrap(),
            assume_origin_as_canonical: false,
            auto_create_remote: true,
            worktree_use_relative_paths: false,
            create_default_visibility: RepoVisibility::Private,
            forges: HashMap::new(),
            identities: BTreeMap::new(),
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED,
            keep_default_branches_aligned: DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED,
        };

        let report = reconcile_repos(&config, &store).unwrap();
        assert_eq!(report.planned_moves.len(), 1);
        assert!(new_path.exists());
        assert_eq!(
            git_origin_url(&new_path).unwrap().unwrap(),
            "https://github.com/new-owner/new-name.git"
        );
    }

    fn init_tracked_repo(config: &Config, store: &Store, locator: &str, origin: &str) -> PathBuf {
        let locator = Locator::parse(locator).unwrap();
        let path = locator_path(&config.clone_root, &locator);
        fs::create_dir_all(&path).unwrap();
        run_git_in(&path, ["init"]).unwrap();
        run_git_in(&path, ["remote", "add", "origin", origin]).unwrap();
        store.upsert_repo(&locator, &path, None).unwrap();
        path
    }

    fn git_config_all(cwd: &Path, key: &str) -> Vec<String> {
        git_output_optional(cwd, ["config", "--get-all", key], "reading test config")
            .unwrap()
            .map(|values| values.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn move_for_test(config: &Config, store: &Store, repo_ref: &str, new_url: &str) {
        move_repo(config, store, &Output { json: true }, repo_ref, new_url).unwrap();
    }

    #[test]
    fn move_to_a_bare_locator_keeps_scp_style_origin() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "git@github.com:OldOwner/repo.git",
        );

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "github.com/NewOwner/repo",
        );

        let new_path = locator_path(
            &config.clone_root,
            &Locator::parse("github.com/NewOwner/repo").unwrap(),
        );
        assert_eq!(
            git_origin_url(&new_path).unwrap().unwrap(),
            "git@github.com:NewOwner/repo.git"
        );
    }

    #[test]
    fn move_to_a_bare_locator_keeps_ssh_url_origin() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "ssh://git@github.com/OldOwner/repo",
        );

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "github.com/NewOwner/repo",
        );

        let new_path = locator_path(
            &config.clone_root,
            &Locator::parse("github.com/NewOwner/repo").unwrap(),
        );
        assert_eq!(
            git_origin_url(&new_path).unwrap().unwrap(),
            "ssh://git@github.com/NewOwner/repo"
        );
    }

    #[test]
    fn move_to_an_https_url_sets_exactly_that_origin() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "git@github.com:OldOwner/repo.git",
        );

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "https://github.com/Org/repo",
        );

        let new_path = locator_path(
            &config.clone_root,
            &Locator::parse("github.com/Org/repo").unwrap(),
        );
        assert_eq!(
            git_config_all(&new_path, "remote.origin.url"),
            ["https://github.com/Org/repo"]
        );
    }

    #[test]
    fn move_to_an_scp_style_url_sets_exactly_that_origin() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "https://github.com/OldOwner/repo.git",
        );

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "git@github-work:Org/repo",
        );

        // The host alias is not the locator's authority, so the move lands at
        // the alias's locator; origin is still exactly the typed URL.
        let new_path = locator_path(
            &config.clone_root,
            &Locator::parse("git@github-work:Org/repo").unwrap(),
        );
        assert_eq!(
            git_config_all(&new_path, "remote.origin.url"),
            ["git@github-work:Org/repo"]
        );
    }

    #[test]
    fn move_without_origin_uses_a_typed_url_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let old_path = init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "git@github.com:OldOwner/repo.git",
        );
        run_git_in(&old_path, ["remote", "remove", "origin"]).unwrap();

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "https://github.com/NewOwner/repo",
        );

        let new_path = locator_path(
            &config.clone_root,
            &Locator::parse("github.com/NewOwner/repo").unwrap(),
        );
        assert_eq!(
            git_origin_url(&new_path).unwrap().unwrap(),
            "https://github.com/NewOwner/repo"
        );
    }

    #[test]
    fn move_without_origin_to_a_bare_locator_uses_the_clone_url_form() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let old_path = init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "git@github.com:OldOwner/repo.git",
        );
        run_git_in(&old_path, ["remote", "remove", "origin"]).unwrap();

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "github.com/NewOwner/repo",
        );

        let new_locator = Locator::parse("github.com/NewOwner/repo").unwrap();
        let new_path = locator_path(&config.clone_root, &new_locator);
        assert_eq!(
            git_origin_url(&new_path).unwrap().unwrap(),
            remote_url_for_locator(Some("github.com/NewOwner/repo"), &new_locator)
        );
        assert_eq!(
            git_origin_url(&new_path).unwrap().unwrap(),
            "git@github.com:NewOwner/repo"
        );
    }

    #[test]
    fn move_retargets_every_remote_of_the_moved_repository_only() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        init_tracked_repo(
            &config,
            &store,
            "github.com/first/repo",
            "git@github.com:first/repo.git",
        );
        move_for_test(
            &config,
            &store,
            "github.com/first/repo",
            "git@github.com:OldOwner/repo.git",
        );

        let old_path = locator_path(
            &config.clone_root,
            &Locator::parse("github.com/OldOwner/repo").unwrap(),
        );
        // Another remote for the same repository in another URL form.
        run_git_in(
            &old_path,
            [
                "remote",
                "add",
                "work",
                "https://github.com/OldOwner/repo.git/",
            ],
        )
        .unwrap();
        // A remote that still names a locator this repository had before.
        run_git_in(
            &old_path,
            ["remote", "add", "legacy", "ssh://git@github.com/first/repo"],
        )
        .unwrap();
        // A different repository.
        run_git_in(
            &old_path,
            [
                "remote",
                "add",
                "upstream",
                "git@github.com:someone/repo.git",
            ],
        )
        .unwrap();

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "github.com/NewOwner/repo",
        );

        let new_path = locator_path(
            &config.clone_root,
            &Locator::parse("github.com/NewOwner/repo").unwrap(),
        );

        assert_eq!(
            git_config_all(&new_path, "remote.origin.url"),
            ["git@github.com:NewOwner/repo.git"]
        );
        assert_eq!(
            git_config_all(&new_path, "remote.work.url"),
            ["https://github.com/NewOwner/repo.git"]
        );
        assert_eq!(
            git_config_all(&new_path, "remote.legacy.url"),
            ["ssh://git@github.com/NewOwner/repo"]
        );
        assert_eq!(
            git_config_all(&new_path, "remote.upstream.url"),
            ["git@github.com:someone/repo.git"]
        );
    }

    #[test]
    fn move_reports_retargeted_remotes() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let old_path = init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "git@github.com:OldOwner/repo.git",
        );
        run_git_in(
            &old_path,
            ["remote", "add", "work", "https://github.com/OldOwner/repo"],
        )
        .unwrap();
        run_git_in(
            &old_path,
            ["remote", "add", "upstream", "https://github.com/other/repo"],
        )
        .unwrap();

        let old_locator = Locator::parse("github.com/OldOwner/repo").unwrap();
        let new_locator = Locator::parse("github.com/NewOwner/repo").unwrap();
        let plan = plan_move(
            &config.clone_root,
            &config.dev_worktree_root,
            old_locator.clone(),
            new_locator.clone(),
            &[],
        );
        apply_filesystem_move(&plan).unwrap();
        let remotes = retarget_moved_remotes(
            &plan.new_path,
            std::slice::from_ref(&old_locator),
            &new_locator,
            None,
        )
        .unwrap();

        let rewrite = |remote: &str| RemoteRewrite {
            remote: remote.to_string(),
            old_locator: Some(old_locator.clone()),
            new_locator: new_locator.clone(),
        };
        assert_eq!(remotes, [rewrite("origin"), rewrite("work")]);
        let json = serde_json::to_value(MoveReport { plan, remotes }).unwrap();
        assert_eq!(json["new_locator"]["remote_path"], "NewOwner/repo");
        assert_eq!(json["remotes"][1]["remote"], "work");
        assert_eq!(
            json["remotes"][1]["old_locator"]["remote_path"],
            "OldOwner/repo"
        );
    }

    #[test]
    fn move_retargets_push_urls_of_the_moved_repository() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let old_path = init_tracked_repo(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "https://github.com/OldOwner/repo",
        );
        run_git_in(
            &old_path,
            [
                "remote",
                "set-url",
                "--add",
                "--push",
                "origin",
                "git@github.com:OldOwner/repo.git",
            ],
        )
        .unwrap();
        run_git_in(
            &old_path,
            [
                "remote",
                "set-url",
                "--add",
                "--push",
                "origin",
                "git@github.com:backup/repo.git",
            ],
        )
        .unwrap();

        move_for_test(
            &config,
            &store,
            "github.com/OldOwner/repo",
            "github.com/NewOwner/repo",
        );

        let new_path = locator_path(
            &config.clone_root,
            &Locator::parse("github.com/NewOwner/repo").unwrap(),
        );
        assert_eq!(
            git_config_all(&new_path, "remote.origin.url"),
            ["https://github.com/NewOwner/repo"]
        );
        assert_eq!(
            git_config_all(&new_path, "remote.origin.pushurl"),
            [
                "git@github.com:NewOwner/repo.git",
                "git@github.com:backup/repo.git"
            ]
        );
    }

    #[test]
    fn reconcile_retargets_other_remotes_of_the_moved_repository() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let old_path = init_tracked_repo(
            &config,
            &store,
            "example.com/old/project",
            "https://github.com/new/project.git",
        );
        run_git_in(
            &old_path,
            [
                "remote",
                "add",
                "mirror",
                "ssh://git@example.com/old/project.git",
            ],
        )
        .unwrap();
        run_git_in(
            &old_path,
            [
                "remote",
                "add",
                "upstream",
                "https://example.com/other/project",
            ],
        )
        .unwrap();

        let report = reconcile_repos(&config, &store).unwrap();

        assert_eq!(report.planned_moves.len(), 1);
        let new_locator = Locator::parse("github.com/new/project").unwrap();
        assert_eq!(
            report.planned_moves[0].remotes,
            [RemoteRewrite {
                remote: "mirror".to_string(),
                old_locator: Some(Locator::parse("example.com/old/project").unwrap()),
                new_locator: new_locator.clone(),
            }]
        );
        let new_path = locator_path(&config.clone_root, &new_locator);
        assert_eq!(
            git_config_all(&new_path, "remote.origin.url"),
            ["https://github.com/new/project.git"]
        );
        assert_eq!(
            git_config_all(&new_path, "remote.mirror.url"),
            ["ssh://git@github.com/new/project.git"]
        );
        assert_eq!(
            git_config_all(&new_path, "remote.upstream.url"),
            ["https://example.com/other/project"]
        );
    }

    #[test]
    fn parses_github_api_full_name_as_locator() {
        let locator =
            github_locator_from_api_json(r#"{"id":123,"full_name":"new-owner/new-name"}"#)
                .unwrap()
                .unwrap();
        assert_eq!(
            locator,
            Locator::parse("github.com/new-owner/new-name").unwrap()
        );
    }

    #[test]
    fn worktree_relative_paths_default_on_when_unset_and_off_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config/config.json");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "root": dir.path().join("code"),
                    "state": dir.path().join("state.sqlite"),
                    "cache_root": dir.path().join("cache"),
                    "client_id": "00000000-0000-4000-8000-000000000003",
                })
            ),
        )
        .unwrap();
        let cli_with = |worktree_use_relative_paths: Option<bool>| Cli {
            config: ConfigArgs {
                config: Some(config_path.clone()),
                state: None,
                cache_root: None,
                root: None,
                rpc_url: None,
                client_id: None,
                assume_origin_as_canonical: None,
                auto_create_remote: None,
                worktree_use_relative_paths,
            },
            dir: None,
            json: false,
            command: Commands::Setup(SetupCommands::Setup(SetupArgs {
                file: None,
                state: None,
                cache_root: None,
                root: None,
                rpc_url: None,
                client_id: None,
                assume_origin_as_canonical: None,
                auto_create_remote: None,
                worktree_use_relative_paths: None,
            })),
        };

        assert!(
            Config::from_cli(&cli_with(None))
                .unwrap()
                .worktree_use_relative_paths
        );
        assert!(
            !Config::from_cli(&cli_with(Some(false)))
                .unwrap()
                .worktree_use_relative_paths
        );
    }

    #[test]
    fn file_config_loads_and_cli_values_override_it() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config/config.json");
        let content = serde_json::json!({
            "state": dir.path().join("state/from-file.sqlite"),
            "cache_root": dir.path().join("cache/from-file"),
            "root": dir.path().join("code/from-file"),
            "rpc_url": "unix:///tmp/repo-manager-from-file.sock",
            "client_id": "00000000-0000-4000-8000-000000000001",
            "assume_origin_as_canonical": false,
            "auto-create-remote": false,
            "clone-as-bare": true,
            "worktree-use-relative-paths": true,
            "detect_related": true,
            "clone_start_ttl_minutes": 45,
            "rpc_rate_limit_per_second": 7,
            "background-fetch-minimum-interval-seconds": 3600,
            "create_default_visibility": "public",
            "forges": {
                "git.example.test": {
                    "backend": "forgejo",
                    "token-env": "EXAMPLE_FORGE_TOKEN",
                    "api-base-url": "https://git.example.test"
                }
            }
        });
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(&config_path, format!("{content}\n")).unwrap();
        let _expected = FileConfig {
            config_version: None,
            state: Some(dir.path().join("state/from-file.sqlite")),
            cache_root: Some(dir.path().join("cache/from-file")),
            root: Some(dir.path().join("code/from-file")),
            rpc_url: Some("unix:///tmp/repo-manager-from-file.sock".to_string()),
            client_id: Some("00000000-0000-4000-8000-000000000001".to_string()),
            assume_origin_as_canonical: Some(false),
            auto_create_remote: Some(false),
            worktree_use_relative_paths: Some(true),
            detect_related: Some(true),
            clone_start_ttl_minutes: Some(45),
            rpc_rate_limit_per_second: Some(7),
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: None,
            keep_default_branches_aligned: None,
            create_default_visibility: Some(RepoVisibility::Public),
            forges: Some(HashMap::from([(
                "git.example.test".to_string(),
                ForgeConfig {
                    backend: ForgeBackend::Forgejo,
                    token_env: Some("EXAMPLE_FORGE_TOKEN".to_string()),
                    api_base_url: Some("https://git.example.test".to_string()),
                },
            )])),
            identities: None,
        };

        let cli = Cli {
            config: ConfigArgs {
                config: Some(config_path.clone()),
                state: None,
                cache_root: Some(dir.path().join("cache/from-cli")),
                root: Some(dir.path().join("code/from-cli")),
                rpc_url: Some("unix:///tmp/repo-manager-from-cli.sock".to_string()),
                client_id: Some("00000000-0000-4000-8000-000000000002".to_string()),
                assume_origin_as_canonical: Some(true),
                auto_create_remote: Some(true),
                worktree_use_relative_paths: Some(false),
            },
            dir: None,
            json: false,
            command: Commands::Setup(SetupCommands::Setup(SetupArgs {
                file: None,
                state: None,
                cache_root: None,
                root: None,
                rpc_url: None,
                client_id: None,
                assume_origin_as_canonical: None,
                auto_create_remote: None,
                worktree_use_relative_paths: None,
            })),
        };
        let config = Config::from_cli(&cli).unwrap();

        assert_eq!(config.config_path, config_path);
        assert_eq!(config.state, dir.path().join("state/from-file.sqlite"));
        assert_eq!(config.cache_root, dir.path().join("cache/from-cli"));
        assert_eq!(config.root, dir.path().join("code/from-cli"));
        assert_eq!(config.clone_root, dir.path().join("code/from-cli/clones"));
        assert_eq!(
            config.dev_worktree_root,
            dir.path().join("code/from-cli/dev-worktrees")
        );
        assert_eq!(config.rpc_url, "unix:///tmp/repo-manager-from-cli.sock");
        assert_eq!(config.client_id, "00000000-0000-4000-8000-000000000002");
        assert!(config.assume_origin_as_canonical);
        assert!(config.auto_create_remote);
        assert!(!config.worktree_use_relative_paths);
        assert_eq!(config.create_default_visibility, RepoVisibility::Public);
        assert_eq!(
            config
                .forges
                .get("git.example.test")
                .and_then(|forge| forge.token_env.as_deref()),
            Some("EXAMPLE_FORGE_TOKEN")
        );
        let (_daemon_config, _rpc_url) = DaemonConfig::from_args(&DaemonConfigArgs {
            config: Some(config_path),
            state: None,
            rpc_url: None,
            detect_related: None,
            clone_start_ttl_minutes: None,
            rpc_rate_limit_per_second: None,
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: None,
            keep_default_branches_aligned: None,
        })
        .unwrap();
        assert_eq!(
            _daemon_config.background_fetch_minimum_interval_seconds,
            Some(3600)
        );
    }

    #[test]
    fn config_schema_v1_accepts_compatibility_fixtures() {
        let schema: serde_json::Value = serde_json::from_str(CONFIG_SCHEMA_V1).unwrap();
        jsonschema::validator_for(&schema).unwrap();

        let fixtures = [
            serde_json::json!({}),
            serde_json::json!({
                "root": "/home/test/code",
                "state": "/home/test/.local/state/repo-manager/repos.sqlite",
                "detect_related": true
            }),
            serde_json::json!({
                "config_version": 1,
                "clone_as_bare": true,
                "background_fetch_minimum_interval_seconds": 3600,
                "worktree_use_relative_paths": true
            }),
            serde_json::json!({
                "config-version": 1,
                "clone-as-bare": true,
                "background-fetch-minimum-interval-seconds": 3600,
                "worktree-use-relative-paths": true
            }),
            serde_json::json!({
                "config_version": null,
                "clone_as_bare": null,
                "background_fetch_minimum_interval_seconds": null,
                "worktree_use_relative_paths": null
            }),
            serde_json::json!({
                "config_version": 1,
                "create_default_visibility": "public",
                "forges": {
                    "git.example.test": {
                        "backend": "forgejo",
                        "token_env": "EXAMPLE_FORGE_TOKEN",
                        "api_base_url": "https://git.example.test"
                    }
                }
            }),
        ];

        for fixture in fixtures {
            validate_config_json(&fixture).unwrap();
        }
    }

    #[test]
    fn config_schema_rejects_breaking_or_unknown_config_shapes() {
        assert!(validate_config_json(&serde_json::json!({ "config_version": 2 })).is_err());
        assert!(validate_config_json(&serde_json::json!({ "unknown": true })).is_err());
        assert!(
            validate_config_json(
                &serde_json::json!({ "background_fetch_minimum_interval_seconds": -1 })
            )
            .is_err()
        );
        assert!(
            validate_config_json(&serde_json::json!({ "create_default_visibility": "protected" }))
                .is_err()
        );
        assert!(
            validate_config_json(
                &serde_json::json!({ "forges": { "git.example.test": { "backend": "unknown" } } })
            )
            .is_err()
        );
    }

    fn identity(ssh: Option<&str>, signing: Option<&str>) -> IdentityConfig {
        IdentityConfig {
            ssh_identity_file: ssh.map(PathBuf::from),
            signing_key: signing.map(str::to_string),
            signing_format: None,
        }
    }

    #[test]
    fn identities_layer_from_authority_to_repository_prefix() {
        let identities = normalize_identities(BTreeMap::from([
            (
                "GitHub.com".to_string(),
                identity(Some("/keys/work.pub"), Some("/keys/work.pub")),
            ),
            (
                "github.com/personal".to_string(),
                identity(Some("/keys/personal.pub"), None),
            ),
            (
                "github.com/personal/pgp-repo".to_string(),
                identity(None, Some("ABCDEF0123456789")),
            ),
        ]))
        .unwrap();

        let work = resolve_identity(
            &identities,
            &Locator::parse("github.com/work/tool").unwrap(),
        );
        assert_eq!(
            work.ssh_identity_file,
            Some(PathBuf::from("/keys/work.pub"))
        );
        assert_eq!(work.signing_key.as_deref(), Some("/keys/work.pub"));

        // The owner layer overrides the SSH key and inherits the signing key.
        let personal = resolve_identity(
            &identities,
            &Locator::parse("github.com/personal/app").unwrap(),
        );
        assert_eq!(
            personal.ssh_identity_file,
            Some(PathBuf::from("/keys/personal.pub"))
        );
        assert_eq!(personal.signing_key.as_deref(), Some("/keys/work.pub"));

        // The repository layer overrides only the signing key; the format
        // follows the key shape.
        let pgp_locator = Locator::parse("git@github.com:personal/pgp-repo.git").unwrap();
        let pgp = resolve_identity(&identities, &pgp_locator);
        assert_eq!(
            pgp.ssh_identity_file,
            Some(PathBuf::from("/keys/personal.pub"))
        );
        assert_eq!(pgp.signing_key.as_deref(), Some("ABCDEF0123456789"));
        let settings = identity_git_settings(&identities, &pgp_locator).unwrap();
        assert_eq!(
            settings,
            vec![
                (
                    "core.sshCommand",
                    Some("ssh -o IdentitiesOnly=yes -i /keys/personal.pub".to_string())
                ),
                ("user.signingKey", Some("ABCDEF0123456789".to_string())),
                ("gpg.format", None),
                ("commit.gpgsign", Some("true".to_string())),
                ("tag.gpgsign", Some("true".to_string())),
            ]
        );
        let ssh_signed = identity_git_settings(
            &identities,
            &Locator::parse("github.com/work/tool").unwrap(),
        )
        .unwrap();
        assert!(ssh_signed.contains(&("gpg.format", Some("ssh".to_string()))));

        // An unrelated forge resolves to nothing, so owned keys are unset.
        let other = identity_git_settings(&identities, &Locator::parse("git.sr.ht/~me/x").unwrap())
            .unwrap();
        assert_eq!(
            other,
            vec![
                ("core.sshCommand", None),
                ("user.signingKey", None),
                ("gpg.format", None),
                ("commit.gpgsign", None),
                ("tag.gpgsign", None),
            ]
        );

        // Only configured key groups are owned; signing config is untouched
        // when no identity mentions a signing key.
        let ssh_only = BTreeMap::from([("github.com".to_string(), identity(Some("/k.pub"), None))]);
        let settings =
            identity_git_settings(&ssh_only, &Locator::parse("example.com/a/b").unwrap()).unwrap();
        assert_eq!(settings, vec![("core.sshCommand", None)]);
        assert!(
            identity_git_settings(&BTreeMap::new(), &pgp_locator)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn config_schema_validates_identity_prefixes() {
        assert!(
            validate_config_json(&serde_json::json!({
                "identities": {
                    "github.com": { "ssh-identity-file": "~/.ssh/a.pub" },
                    "github.com/owner": { "signing_key": "~/.ssh/b.pub", "signing-format": "ssh" },
                    "github.com/owner/repo": { "signing-key": "0123ABCD" }
                }
            }))
            .is_ok()
        );
        for prefix in [
            "/github.com",
            "github.com/",
            "github.com//owner",
            "git hub.com",
        ] {
            assert!(
                validate_config_json(&serde_json::json!({
                    "identities": { prefix: { "ssh-identity-file": "/k.pub" } }
                }))
                .is_err(),
                "{prefix:?} should be rejected"
            );
        }
        assert!(
            validate_config_json(&serde_json::json!({
                "identities": { "github.com": { "signing-format": "pgp" } }
            }))
            .is_err()
        );
    }

    #[test]
    fn identity_config_is_applied_per_scope_and_drift_is_repairable() {
        let dir = tempfile::tempdir().unwrap();
        let canonical_locator = Locator::parse("github.com/upstream/project").unwrap();
        let fork_locator = Locator::parse("github.com/me/project").unwrap();
        let canonical_path = dir.path().join("clones/github.com/upstream/project");
        let fork_path = dir.path().join("clones/github.com/me/project");
        fs::create_dir_all(&canonical_path).unwrap();
        run_git_in(&canonical_path, ["init", "-b", "main"]).unwrap();
        fs::write(canonical_path.join("README.md"), "seed\n").unwrap();
        run_git_in(&canonical_path, ["add", "."]).unwrap();
        run_git_in(
            &canonical_path,
            [
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        run_git_in(
            &canonical_path,
            [
                "worktree",
                "add",
                "-b",
                "fork-main",
                fork_path.to_str().unwrap(),
            ],
        )
        .unwrap();

        let mut identities = BTreeMap::from([
            (
                "github.com".to_string(),
                identity(Some("/keys/upstream.pub"), Some("/keys/upstream.pub")),
            ),
            (
                "github.com/me".to_string(),
                identity(Some("/keys/me.pub"), None),
            ),
        ]);
        apply_repo_identity(&identities, &canonical_locator, &canonical_path).unwrap();
        apply_worktree_identity(&identities, &fork_locator, &fork_path).unwrap();

        let repo_ssh = read_git_config(
            &canonical_path,
            IdentityScope::Repository,
            "core.sshCommand",
        )
        .unwrap();
        assert_eq!(
            repo_ssh.as_deref(),
            Some("ssh -o IdentitiesOnly=yes -i /keys/upstream.pub")
        );
        assert_eq!(
            read_git_config(&canonical_path, IdentityScope::Repository, "gpg.format")
                .unwrap()
                .as_deref(),
            Some("ssh")
        );
        assert_eq!(
            read_git_config(&canonical_path, IdentityScope::Repository, "commit.gpgsign")
                .unwrap()
                .as_deref(),
            Some("true")
        );
        // The fork worktree sees its own SSH command and inherits the signing key.
        assert_eq!(
            git_output(
                &fork_path,
                ["config", "core.sshCommand"],
                "reading fork ssh"
            )
            .unwrap()
            .trim(),
            "ssh -o IdentitiesOnly=yes -i /keys/me.pub"
        );
        assert_eq!(
            git_output(
                &fork_path,
                ["config", "user.signingKey"],
                "reading fork signing key"
            )
            .unwrap()
            .trim(),
            "/keys/upstream.pub"
        );
        // The canonical repository and its other worktrees are unaffected.
        assert_eq!(
            repo_ssh,
            read_git_config(
                &canonical_path,
                IdentityScope::Repository,
                "core.sshCommand"
            )
            .unwrap()
        );
        assert!(
            identity_drift(
                &identities,
                &canonical_locator,
                &canonical_path,
                IdentityScope::Repository
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            identity_drift(
                &identities,
                &fork_locator,
                &fork_path,
                IdentityScope::Worktree
            )
            .unwrap()
            .is_empty()
        );

        // Reconfiguring the owner shows drift, and repair applies it.
        identities.insert(
            "github.com/me".to_string(),
            identity(Some("/keys/me-rotated.pub"), None),
        );
        let repos = vec![
            ManagedRepoRecord {
                id: 1,
                current: canonical_locator.clone(),
                path: canonical_path.clone(),
            },
            ManagedRepoRecord {
                id: 2,
                current: fork_locator.clone(),
                path: fork_path.clone(),
            },
        ];
        let checked = identity_repair_entries(&identities, &repos, true).unwrap();
        assert_eq!(checked.len(), 1);
        assert_eq!(checked[0].repo_id, 2);
        assert_eq!(checked[0].scope, IdentityScope::Worktree);
        assert_eq!(checked[0].status, RepairIdentityStatus::NeedsUpdate);
        assert_eq!(
            checked[0].reasons,
            vec![
                "core.sshCommand is `ssh -o IdentitiesOnly=yes -i /keys/me.pub`; identity config sets `ssh -o IdentitiesOnly=yes -i /keys/me-rotated.pub`"
            ]
        );
        let repaired = identity_repair_entries(&identities, &repos, false).unwrap();
        assert_eq!(repaired[0].status, RepairIdentityStatus::Updated);
        assert!(
            identity_repair_entries(&identities, &repos, true)
                .unwrap()
                .is_empty()
        );

        // Dropping every signing key releases the signing group: the values
        // repo-manager wrote are removed, falling back to global Git config.
        let ssh_only = BTreeMap::from([(
            "github.com".to_string(),
            identity(Some("/keys/upstream.pub"), None),
        )]);
        apply_repo_identity(&ssh_only, &canonical_locator, &canonical_path).unwrap();
        assert_eq!(
            read_git_config(&canonical_path, IdentityScope::Repository, "commit.gpgsign")
                .unwrap()
                .as_deref(),
            Some("true"),
            "unowned groups must not be touched"
        );
        let signing_elsewhere =
            BTreeMap::from([("git.sr.ht".to_string(), identity(None, Some("ABCD")))]);
        apply_repo_identity(&signing_elsewhere, &canonical_locator, &canonical_path).unwrap();
        assert!(
            read_git_config(&canonical_path, IdentityScope::Repository, "commit.gpgsign")
                .unwrap()
                .is_none()
        );
        assert!(
            read_git_config(
                &canonical_path,
                IdentityScope::Repository,
                "user.signingKey"
            )
            .unwrap()
            .is_none()
        );
        assert!(
            read_git_config(
                &canonical_path,
                IdentityScope::Repository,
                "core.sshCommand"
            )
            .unwrap()
            .is_some(),
            "ssh group is unowned by a signing-only map"
        );
    }

    #[test]
    fn config_accepts_legacy_clone_as_bare_true_and_rejects_false() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.json");
        fs::write(&legacy, r#"{"config_version":1,"clone-as-bare":true}"#).unwrap();
        FileConfig::load(&legacy).unwrap();

        let opt_out = dir.path().join("opt-out.json");
        fs::write(&opt_out, r#"{"config_version":1,"clone_as_bare":false}"#).unwrap();
        let error = FileConfig::load(&opt_out).unwrap_err().to_string();
        assert!(
            error.contains("clone_as_bare=false is not supported"),
            "{error}"
        );
    }

    #[test]
    fn repod_rejects_invalid_versioned_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        fs::write(&config_path, r#"{"config_version":2}"#).unwrap();

        let error = DaemonConfig::from_args(&DaemonConfigArgs {
            config: Some(config_path),
            state: None,
            rpc_url: None,
            detect_related: None,
            clone_start_ttl_minutes: None,
            rpc_rate_limit_per_second: None,
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: None,
            keep_default_branches_aligned: None,
        })
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("unsupported repo-manager config version 2")
        );
    }

    #[test]
    fn daemon_shared_history_detection_defaults_to_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("missing/config.json");
        let (daemon_config, _rpc_url) = DaemonConfig::from_args(&DaemonConfigArgs {
            config: Some(config_path),
            state: None,
            rpc_url: None,
            detect_related: None,
            clone_start_ttl_minutes: None,
            rpc_rate_limit_per_second: None,
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: None,
            keep_default_branches_aligned: None,
        })
        .unwrap();

        assert!(daemon_config.detect_related);
    }

    #[test]
    fn setup_can_write_an_explicit_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            config_path: dir.path().join("default/config.json"),
            state: dir.path().join("state/repos.sqlite"),
            cache_root: dir.path().join("cache"),
            root: dir.path().join("code"),
            clone_root: dir.path().join("code/clones"),
            dev_worktree_root: dir.path().join("code/dev-worktrees"),
            rpc_url: test_rpc_url(dir.path()),
            client_id: "00000000-0000-4000-8000-000000000003".to_string(),
            assume_origin_as_canonical: false,
            auto_create_remote: true,
            worktree_use_relative_paths: false,
            create_default_visibility: RepoVisibility::Private,
            forges: HashMap::new(),
            identities: BTreeMap::new(),
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED,
            keep_default_branches_aligned: DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED,
        };
        let explicit_file = dir.path().join("custom/repo-config.json");

        setup_config(
            &config,
            &Output { json: true },
            SetupArgs {
                file: Some(explicit_file.clone()),
                state: None,
                cache_root: None,
                root: Some(dir.path().join("custom-root")),
                rpc_url: Some("unix:///tmp/repo-manager-explicit.sock".to_string()),
                client_id: Some("00000000-0000-4000-8000-000000000004".to_string()),
                assume_origin_as_canonical: Some(true),
                auto_create_remote: Some(false),
                worktree_use_relative_paths: Some(true),
            },
        )
        .unwrap();

        assert!(!config.config_path.exists());
        let saved = FileConfig::load(&explicit_file).unwrap();
        assert_eq!(saved.config_version, Some(CURRENT_CONFIG_VERSION));
        assert_eq!(saved.state, Some(config.state));
        assert_eq!(saved.cache_root, Some(config.cache_root));
        assert_eq!(saved.root, Some(dir.path().join("custom-root")));
        assert_eq!(
            saved.rpc_url,
            Some("unix:///tmp/repo-manager-explicit.sock".to_string())
        );
        assert_eq!(
            saved.client_id,
            Some("00000000-0000-4000-8000-000000000004".to_string())
        );
        assert_eq!(saved.assume_origin_as_canonical, Some(true));
        assert_eq!(saved.auto_create_remote, Some(false));
        assert_eq!(saved.worktree_use_relative_paths, Some(true));
        assert_eq!(saved.detect_related, None);
        assert_eq!(saved.clone_start_ttl_minutes, None);
        assert_eq!(saved.rpc_rate_limit_per_second, None);
        assert_eq!(
            saved.create_default_visibility,
            Some(RepoVisibility::Private)
        );
        assert_eq!(saved.forges, None);
    }

    #[test]
    fn file_config_merge_lets_later_layers_override_earlier_ones() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = FileConfig {
            config_version: None,
            state: Some(dir.path().join("state/base.sqlite")),
            cache_root: Some(dir.path().join("cache/base")),
            root: None,
            rpc_url: Some("unix:///run/base.sock".to_string()),
            client_id: None,
            assume_origin_as_canonical: Some(false),
            auto_create_remote: Some(true),
            worktree_use_relative_paths: Some(false),
            detect_related: Some(false),
            clone_start_ttl_minutes: Some(60),
            rpc_rate_limit_per_second: Some(1),
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: None,
            keep_default_branches_aligned: None,
            create_default_visibility: None,
            forges: None,
            identities: None,
        };

        base.merge(FileConfig {
            config_version: Some(CURRENT_CONFIG_VERSION),
            state: None,
            cache_root: Some(dir.path().join("cache/user")),
            root: Some(dir.path().join("code/user")),
            rpc_url: None,
            client_id: Some("00000000-0000-4000-8000-000000000005".to_string()),
            assume_origin_as_canonical: Some(true),
            auto_create_remote: Some(false),
            worktree_use_relative_paths: Some(true),
            detect_related: Some(true),
            clone_start_ttl_minutes: Some(10),
            rpc_rate_limit_per_second: Some(9),
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: None,
            keep_default_branches_aligned: None,
            create_default_visibility: None,
            forges: None,
            identities: None,
        });

        assert_eq!(base.state, Some(dir.path().join("state/base.sqlite")));
        assert_eq!(base.cache_root, Some(dir.path().join("cache/user")));
        assert_eq!(base.root, Some(dir.path().join("code/user")));
        assert_eq!(base.rpc_url, Some("unix:///run/base.sock".to_string()));
        assert_eq!(base.auto_create_remote, Some(false));
        assert_eq!(base.worktree_use_relative_paths, Some(true));
        assert_eq!(base.clone_start_ttl_minutes, Some(10));
        assert_eq!(
            base.client_id,
            Some("00000000-0000-4000-8000-000000000005".to_string())
        );
        assert_eq!(base.assume_origin_as_canonical, Some(true));
        assert_eq!(base.detect_related, Some(true));
        assert_eq!(base.rpc_rate_limit_per_second, Some(9));
    }

    #[test]
    fn rate_limiter_defaults_to_one_request_per_second_per_client() {
        let mut limiter = RateLimiter::new(1);

        assert!(limiter.allow("client-a"));
        assert!(!limiter.allow("client-a"));
        assert!(limiter.allow("client-b"));
    }

    #[test]
    fn rate_limiter_can_be_disabled() {
        let mut limiter = RateLimiter::new(0);

        assert!(limiter.allow("client-a"));
        assert!(limiter.allow("client-a"));
    }

    #[test]
    fn rpc_endpoints_are_unix_only() {
        assert_eq!(
            parse_rpc_endpoint("unix:///tmp/repo-manager.sock").unwrap(),
            PathBuf::from("/tmp/repo-manager.sock")
        );
        assert!(parse_rpc_endpoint("tcp://127.0.0.1:47321").is_err());
        assert!(parse_rpc_endpoint("udp://127.0.0.1:47321").is_err());
    }

    #[test]
    fn daemon_cancellation_removes_matching_clone_start() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let daemon_config = test_daemon_config(dir.path());
        let daemon_state = DaemonState::new(0, 60);
        let locator = Locator::parse("example.com/current").unwrap();
        let path = dir.path().join("code/clones/example.com/current");

        handle_rpc_event(
            &daemon_config,
            &daemon_state,
            RpcEvent::Started(CloneStartedEvent {
                client_id: config.client_id.clone(),
                url: "https://example.com/current.git".to_string(),
                locator: locator.clone(),
                path: path.clone(),
                scan_root: config.clone_root.clone(),
            }),
        )
        .unwrap();
        assert_eq!(daemon_state.clone_starts.lock().unwrap().len(), 1);

        handle_rpc_event(
            &daemon_config,
            &daemon_state,
            RpcEvent::Cancelled(CloneCancelledEvent {
                client_id: config.client_id.clone(),
                url: "https://example.com/current.git".to_string(),
                locator,
                path,
                reason: "test cancellation".to_string(),
                scan_root: config.clone_root.clone(),
            }),
        )
        .unwrap();
        assert!(daemon_state.clone_starts.lock().unwrap().is_empty());
    }

    #[test]
    fn daemon_ttl_prunes_stale_clone_starts() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let daemon_config = test_daemon_config(dir.path());
        let daemon_state = DaemonState::new(0, 0);
        let locator = Locator::parse("example.com/current").unwrap();
        let path = dir.path().join("code/clones/example.com/current");

        handle_rpc_event(
            &daemon_config,
            &daemon_state,
            RpcEvent::Started(CloneStartedEvent {
                client_id: config.client_id.clone(),
                url: "https://example.com/current.git".to_string(),
                locator,
                path,
                scan_root: config.clone_root.clone(),
            }),
        )
        .unwrap();

        let pruned = prune_expired_clone_starts(&daemon_state).unwrap();
        assert_eq!(pruned, 1);
        assert!(daemon_state.clone_starts.lock().unwrap().is_empty());
    }

    #[test]
    fn daemon_reviews_client_scan_root_after_matching_clone_start_and_finish() {
        let dir = tempfile::tempdir().unwrap();
        let code_root = dir.path().join("code");
        let seed = dir.path().join("seed");
        let current_path = code_root.join("clones/example.com/current");
        let other_path = code_root.join("repos/example.com/other");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        fs::write(seed.join("README.md"), "shared history\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &current_path);
        clone_local_repo(&seed, &other_path);
        run_git_in(
            &current_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/current.git",
            ],
        )
        .unwrap();
        run_git_in(
            &other_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/other.git",
            ],
        )
        .unwrap();

        let state_path = dir.path().join("repos.sqlite");
        let client_id = "00000000-0000-4000-8000-000000000006".to_string();
        let daemon_config = DaemonConfig {
            state: state_path.clone(),
            detect_related: true,
            clone_start_ttl_minutes: 60,
            rpc_rate_limit_per_second: 0,
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED,
            keep_default_branches_aligned: DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED,
            identities: BTreeMap::new(),
        };
        let daemon_state = DaemonState::new(0, 60);
        let locator = Locator::parse("example.com/current").unwrap();
        let start = CloneStartedEvent {
            client_id: client_id.clone(),
            url: "https://example.com/current.git".to_string(),
            locator: locator.clone(),
            path: current_path.clone(),
            scan_root: code_root.clone(),
        };
        handle_rpc_event(&daemon_config, &daemon_state, RpcEvent::Started(start)).unwrap();
        handle_rpc_event(
            &daemon_config,
            &daemon_state,
            RpcEvent::Finished(CloneFinishedEvent {
                client_id: client_id.clone(),
                url: "https://example.com/current.git".to_string(),
                locator,
                path: current_path,
                success: true,
                scan_root: code_root,
            }),
        )
        .unwrap();

        let store = Store::open(&state_path).unwrap();
        let suggestions = store.related_suggestions(true).unwrap();
        assert_eq!(suggestions.len(), 1);
        assert!(
            suggestions[0].repo_locator.key() == "example.com/current"
                || suggestions[0].related_locator.key() == "example.com/current"
        );
        assert!(
            suggestions[0].repo_locator.key() == "example.com/other"
                || suggestions[0].related_locator.key() == "example.com/other"
        );
        assert!(
            suggestions[0]
                .shared_refs
                .iter()
                .any(|evidence| evidence.starts_with("shared root commit "))
        );
    }

    #[test]
    fn daemon_reviews_manage_request_without_clone_start() {
        let dir = tempfile::tempdir().unwrap();
        let clone_root = dir.path().join("clones");
        let seed = dir.path().join("seed");
        let current_path = clone_root.join("example.com/current");
        let other_path = clone_root.join("example.com/other");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        fs::write(seed.join("README.md"), "shared history\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &current_path);
        clone_local_repo(&seed, &other_path);
        run_git_in(
            &current_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/current.git",
            ],
        )
        .unwrap();
        run_git_in(
            &other_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/other.git",
            ],
        )
        .unwrap();

        let state_path = dir.path().join("repos.sqlite");
        let daemon_config = DaemonConfig {
            state: state_path.clone(),
            detect_related: true,
            clone_start_ttl_minutes: 60,
            rpc_rate_limit_per_second: 0,
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED,
            keep_default_branches_aligned: DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED,
            identities: BTreeMap::new(),
        };
        let daemon_state = DaemonState::new(0, 60);
        handle_rpc_event(
            &daemon_config,
            &daemon_state,
            RpcEvent::ManageRequested(ManageRequestedEvent {
                client_id: "00000000-0000-4000-8000-000000000088".to_string(),
                url: "https://example.com/current.git".to_string(),
                locator: Locator::parse("example.com/current").unwrap(),
                path: current_path,
                scan_root: clone_root,
            }),
        )
        .unwrap();

        let store = Store::open(&state_path).unwrap();
        let suggestions = store.related_suggestions(true).unwrap();
        assert_eq!(suggestions.len(), 1);
    }

    #[test]
    fn background_fetch_records_changes_and_respects_learned_interval() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        let locator = Locator::parse("example.com/background/repo").unwrap();
        let clone_path = dir.path().join("clones/example.com/background/repo");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "initial\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        fs::create_dir_all(clone_path.parent().unwrap()).unwrap();
        run_git_clone(&file_url_for_path(&seed), &clone_path, true, None).unwrap();
        let repo_id = store.upsert_repo(&locator, &clone_path, None).unwrap();

        fs::write(seed.join("README.md"), "updated\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "update",
            ],
        )
        .unwrap();

        assert_eq!(background_fetch_once(&config, 60).unwrap(), 1);
        let (status, interval): (String, i64) = store
            .conn
            .query_row(
                "SELECT last_status, learned_interval_seconds FROM background_fetch WHERE repo_id = ?1",
                params![repo_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "changed");
        assert_eq!(interval, 60);
        assert_eq!(background_fetch_once(&config, 60).unwrap(), 0);
    }

    #[test]
    fn check_dump_reports_tracked_untracked_bare_and_fetch_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "dump\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();

        let tracked_locator = Locator::parse("example.com/tracked/repo").unwrap();
        let tracked_path = locator_path(&config.clone_root, &tracked_locator);
        fs::create_dir_all(tracked_path.parent().unwrap()).unwrap();
        run_git_clone(&file_url_for_path(&seed), &tracked_path, true, None).unwrap();
        let tracked_id = store
            .upsert_repo(&tracked_locator, &tracked_path, None)
            .unwrap();
        store
            .record_background_fetch(tracked_id, 1234, 60, true, None)
            .unwrap();

        let untracked_path = config.clone_root.join("example.com/untracked/repo");
        clone_local_repo(&seed, &untracked_path);
        run_git_in(
            &untracked_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/untracked/repo.git",
            ],
        )
        .unwrap();

        let dump = check_dump_report(&config, &store).unwrap();

        let tracked = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.id == "clones/example.com/tracked/repo")
            .unwrap();
        assert_eq!(tracked.locator, tracked_locator);
        assert_eq!(tracked.repo_type, "canonical");
        assert_eq!(tracked.checkout_kind, "bare");
        assert_eq!(
            tracked
                .background_fetch
                .as_ref()
                .unwrap()
                .learned_interval_seconds,
            60
        );

        assert!(dump.git_directories.iter().any(|entry| {
            entry.path == tracked_path
                && entry.repository.as_deref() == Some("clones/example.com/tracked/repo")
                && entry.repository_type.as_deref() == Some("canonical")
                && entry.kind.as_deref() == Some("bare")
        }));
        assert!(dump.git_directories.iter().any(|entry| {
            entry.path == untracked_path
                && entry.repository.is_none()
                && entry.repository_type.is_none()
                && entry.kind.as_deref() == Some("non-bare")
                && entry.locator == Some(Locator::parse("example.com/untracked/repo").unwrap())
        }));
    }

    #[test]
    fn worktree_clean_prunes_empty_directories_below_authorities() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dev-worktrees");
        let authority = root.join("github.com");
        let empty_repo = authority.join("empty-owner/empty-repo");
        let live_repo = authority.join("live-owner/live-repo/main");
        let hidden_repo = authority.join("hidden-owner/hidden-repo");
        let symlink_repo = authority.join("symlink-owner/symlink-repo");
        fs::create_dir_all(&empty_repo).unwrap();
        fs::create_dir_all(&live_repo).unwrap();
        fs::create_dir_all(&hidden_repo).unwrap();
        fs::create_dir_all(&symlink_repo).unwrap();
        fs::write(hidden_repo.join(".keep"), "keep\n").unwrap();
        std::os::unix::fs::symlink("missing", symlink_repo.join("link")).unwrap();

        let protected = HashSet::from([comparable_path(&live_repo)]);
        let mut removed = Vec::new();
        let mut blocked = Vec::new();
        prune_empty_worktree_directories(&root, 0, &protected, &mut removed, &mut blocked).unwrap();

        assert!(!empty_repo.exists());
        assert!(!authority.join("empty-owner").exists());
        assert!(live_repo.exists());
        assert!(hidden_repo.exists());
        assert!(symlink_repo.exists());
        assert!(authority.exists());
        assert!(root.exists());
        assert_eq!(removed.len(), 2);
        assert_eq!(blocked.len(), 2);
        assert!(blocked.contains(&hidden_repo));
        assert!(blocked.contains(&symlink_repo));
    }

    #[test]
    fn worktree_clean_fails_when_unexpected_contents_block_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let blocked = config.dev_worktree_root.join("github.com/owner/repo");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join(".keep"), "keep\n").unwrap();

        let error = clean_worktree_directories(&config, &store, &Output { json: false })
            .unwrap_err()
            .to_string();

        assert_eq!(error, "could not prune 1 worktree directory subtree(s)");
        assert!(blocked.join(".keep").exists());
    }

    #[test]
    fn repo_worktree_add_delegates_lifecycle_to_git() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let legacy_store = Connection::open(&config.state).unwrap();
        legacy_store
            .execute("CREATE TABLE worktrees (path TEXT)", [])
            .unwrap();
        drop(legacy_store);
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "worktree\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let locator = Locator::parse("example.com/worktree/repo").unwrap();
        let repo_path = locator_path(&config.clone_root, &locator);
        clone_local_repo(&seed, &repo_path);
        run_git_in(
            &repo_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/worktree/repo.git",
            ],
        )
        .unwrap();
        store.upsert_repo(&locator, &repo_path, None).unwrap();

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&repo_path),
            WorktreeAddArgs {
                repo_or_name: "managed-topic".to_string(),
                name_or_start_point: None,
                start_point: None,
                branch: Some("managed-topic".to_string()),
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();

        let worktree_path = locator_path(&config.dev_worktree_root, &locator).join("managed-topic");
        let dump = check_dump_report(&config, &store).unwrap();
        let worktree = dump
            .git_directories
            .iter()
            .find(|entry| entry.path == worktree_path)
            .unwrap();
        assert_eq!(
            worktree.id.as_deref(),
            Some("dev-worktrees/example.com/worktree/repo/managed-topic")
        );
        assert_eq!(worktree.kind.as_deref(), Some("worktree"));
        assert_eq!(
            worktree.repository.as_deref(),
            Some("clones/example.com/worktree/repo")
        );
        assert_eq!(worktree.repository_type.as_deref(), Some("canonical"));
        let worktree_table_count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'worktrees'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(worktree_table_count, 0);

        run_git_in(
            &repo_path,
            ["worktree", "remove", worktree_path.to_str().unwrap()],
        )
        .unwrap();
        let dump = check_dump_report(&config, &store).unwrap();
        assert!(
            dump.git_directories
                .iter()
                .all(|entry| entry.path != worktree_path)
        );
    }

    #[test]
    fn relative_worktree_paths_survive_shared_root_prefix_changes() {
        let dir = tempfile::tempdir().unwrap();
        let host_prefix = dir.path().join("host");
        let guest_prefix = dir.path().join("guest");
        let mut config = test_config(&host_prefix);
        config.worktree_use_relative_paths = true;
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "portable worktree\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let locator = Locator::parse("example.com/portable/repo").unwrap();
        let repo_path = locator_path(&config.clone_root, &locator);
        clone_local_repo(&seed, &repo_path);
        store.upsert_repo(&locator, &repo_path, None).unwrap();

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&repo_path),
            WorktreeAddArgs {
                repo_or_name: "portable-topic".to_string(),
                name_or_start_point: None,
                start_point: None,
                branch: Some("portable-topic".to_string()),
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();

        let worktree_path =
            locator_path(&config.dev_worktree_root, &locator).join("portable-topic");
        let git_dir_reference = fs::read_to_string(worktree_path.join(".git")).unwrap();
        let git_dir_reference = git_dir_reference
            .trim()
            .strip_prefix("gitdir: ")
            .map(Path::new)
            .unwrap();
        assert!(git_dir_reference.is_relative());
        assert_eq!(
            git_output(
                &repo_path,
                ["config", "--bool", "worktree.useRelativePaths"],
                "reading relative worktree configuration"
            )
            .unwrap()
            .trim(),
            "true"
        );

        drop(store);
        fs::rename(&host_prefix, &guest_prefix).unwrap();
        let guest_worktree = guest_prefix.join(worktree_path.strip_prefix(&host_prefix).unwrap());
        assert_eq!(
            git_output(
                &guest_worktree,
                ["status", "--porcelain"],
                "using worktree after shared root prefix change"
            )
            .unwrap(),
            ""
        );
    }

    #[test]
    fn repo_worktree_add_preserves_bare_canonical_repository() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "worktree\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let locator = Locator::parse("example.com/bare/repo").unwrap();
        let repo_path = locator_path(&config.clone_root, &locator);
        fs::create_dir_all(repo_path.parent().unwrap()).unwrap();
        run_git_clone(seed.to_str().unwrap(), &repo_path, true, None).unwrap();

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            None,
            WorktreeAddArgs {
                repo_or_name: "example.com/bare/repo".to_string(),
                name_or_start_point: Some("topic".to_string()),
                start_point: Some("main".to_string()),
                branch: Some("topic".to_string()),
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();

        let worktree_path = locator_path(&config.dev_worktree_root, &locator).join("topic");
        assert_eq!(
            git_output(
                &worktree_path,
                ["rev-parse", "--is-inside-work-tree"],
                "checking linked worktree"
            )
            .unwrap()
            .trim(),
            "true"
        );
        assert_eq!(
            git_output(
                &worktree_path,
                ["rev-parse", "--show-toplevel"],
                "reading linked worktree root"
            )
            .unwrap()
            .trim(),
            worktree_path.to_str().unwrap()
        );
        let worktrees = git_output(
            &worktree_path,
            ["worktree", "list", "--porcelain"],
            "listing worktrees from the linked worktree",
        )
        .unwrap();
        let canonical = worktrees.split("\n\n").next().unwrap();
        assert!(canonical.lines().any(|line| line == "bare"));
        run_git_in(&worktree_path, ["switch", "main"]).unwrap();
        assert_eq!(
            git_output(
                &worktree_path,
                ["branch", "--show-current"],
                "reading switched branch",
            )
            .unwrap()
            .trim(),
            "main"
        );
    }

    fn seed_commit(seed: &Path, file: &str, content: &str, message: &str) {
        fs::write(seed.join(file), content).unwrap();
        run_git_in(seed, ["add", "."]).unwrap();
        run_git_in(
            seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                message,
            ],
        )
        .unwrap();
    }

    fn upstream_of(worktree: &Path, branch: &str) -> Option<String> {
        git_output_optional(
            worktree,
            [
                "rev-parse",
                "--abbrev-ref",
                &format!("{branch}@{{upstream}}"),
            ],
            "reading upstream",
        )
        .unwrap()
        .map(|value| value.trim().to_string())
    }

    #[test]
    fn bare_clone_default_worktree_tracks_origin_branch() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        seed_commit(&seed, "README.md", "tracking\n", "initial");
        let url = file_url_for_path(&seed);
        let locator = Locator::parse(&url).unwrap();

        clone_repo(&config, &store, &Output { json: true }, &url).unwrap();

        let clone_path = locator_path(&config.clone_root, &locator);
        let worktree_path = locator_path(&config.dev_worktree_root, &locator).join("main");
        assert!(git_ref_exists(&clone_path, "refs/remotes/origin/main").unwrap());
        assert_eq!(
            upstream_of(&worktree_path, "main").as_deref(),
            Some("origin/main")
        );
        run_git_in(&worktree_path, ["reset", "--hard", "origin/main"]).unwrap();
    }

    #[test]
    fn worktree_add_tracks_origin_only_for_branches_origin_has() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        seed_commit(&seed, "README.md", "worktree\n", "initial");
        let locator = Locator::parse("example.com/bare/repo").unwrap();
        let repo_path = locator_path(&config.clone_root, &locator);
        fs::create_dir_all(repo_path.parent().unwrap()).unwrap();
        // A bare clone made before repo-manager wrote fetch refspecs: no
        // remote-tracking refs at all.
        run_git_clone(seed.to_str().unwrap(), &repo_path, true, None).unwrap();
        assert!(!git_ref_exists(&repo_path, "refs/remotes/origin/main").unwrap());
        // A branch that exists only upstream, pushed after the clone.
        run_git_in(&seed, ["checkout", "-b", "feature"]).unwrap();
        seed_commit(&seed, "feature.txt", "feature\n", "feature");
        let add = |name: &str, branch: Option<&str>, start: Option<&str>| {
            add_worktree(
                &config,
                &store,
                &Output { json: true },
                None,
                WorktreeAddArgs {
                    repo_or_name: "example.com/bare/repo".to_string(),
                    name_or_start_point: Some(name.to_string()),
                    start_point: start.map(str::to_string),
                    branch: branch.map(str::to_string),
                    detach: false,
                    force: false,
                    reset: false,
                },
            )
            .unwrap();
            locator_path(&config.dev_worktree_root, &locator).join(name)
        };

        let feature = add("feature", None, Some("feature"));
        let local = add("local", Some("local"), Some("main"));

        assert_eq!(
            upstream_of(&feature, "feature").as_deref(),
            Some("origin/feature")
        );
        assert_eq!(
            configure_worktree_upstream(&feature).unwrap(),
            WorktreeUpstream::Tracking {
                branch: "feature".to_string(),
                upstream: "origin/feature".to_string(),
            }
        );
        assert_eq!(upstream_of(&local, "local"), None);
        assert!(
            git_output_optional(&local, ["config", "branch.local.remote"], "reading remote")
                .unwrap()
                .is_none(),
            "a branch origin lacks must not be pre-wired to push there"
        );
        assert_eq!(
            configure_worktree_upstream(&local).unwrap(),
            WorktreeUpstream::LocalOnly {
                branch: "local".to_string()
            }
        );
    }

    #[test]
    fn clone_keeps_only_default_branch_and_tracks_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init", "-q", "-b", "main"]).unwrap();
        seed_commit(&seed, "README.md", "one\n", "one");
        run_git_in(&seed, ["checkout", "-q", "-b", "topic"]).unwrap();
        seed_commit(&seed, "topic.txt", "one\n", "topic");
        run_git_in(&seed, ["checkout", "-q", "main"]).unwrap();
        let url = file_url_for_path(&seed);
        let locator = Locator::parse(&url).unwrap();
        clone_repo(&config, &store, &Output { json: true }, &url).unwrap();
        let clone_path = locator_path(&config.clone_root, &locator);

        let heads = git_output(
            &clone_path,
            ["for-each-ref", "--format=%(refname)", "refs/heads/"],
            "branches",
        )
        .unwrap();
        assert_eq!(heads.trim(), "refs/heads/main");
        assert!(git_ref_exists(&clone_path, "refs/remotes/origin/main").unwrap());
        assert!(git_ref_exists(&clone_path, "refs/remotes/origin/topic").unwrap());

        // Deleted upstream, the branch leaves no ref behind.
        run_git_in(&seed, ["branch", "-q", "-D", "topic"]).unwrap();
        run_git_in(&clone_path, ["fetch", "-q", "--prune", "origin"]).unwrap();
        assert!(!git_ref_exists(&clone_path, "refs/remotes/origin/topic").unwrap());
        let refs =
            git_output(&clone_path, ["for-each-ref", "--format=%(refname)"], "refs").unwrap();
        assert!(!refs.contains("topic"), "{refs}");
    }

    #[test]
    fn bare_fetch_advances_tracking_ref_not_checked_out_branch() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        seed_commit(&seed, "README.md", "one\n", "one");
        let url = file_url_for_path(&seed);
        let locator = Locator::parse(&url).unwrap();
        clone_repo(&config, &store, &Output { json: true }, &url).unwrap();
        let clone_path = locator_path(&config.clone_root, &locator);
        let before = git_output(&clone_path, ["rev-parse", "refs/heads/main"], "main").unwrap();
        seed_commit(&seed, "README.md", "two\n", "two");
        let upstream_tip = git_output(&seed, ["rev-parse", "HEAD"], "seed tip").unwrap();

        fetch_remote_updating_refs(&clone_path, "origin", None).unwrap();

        assert_eq!(
            git_output(
                &clone_path,
                ["rev-parse", "refs/remotes/origin/main"],
                "origin/main"
            )
            .unwrap(),
            upstream_tip
        );
        assert_eq!(
            git_output(&clone_path, ["rev-parse", "refs/heads/main"], "main").unwrap(),
            before,
            "local main is owned by its worktree and must not be force-updated"
        );
    }

    #[test]
    fn check_dump_derives_git_worktrees_even_outside_roots() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "raw worktree\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let locator = Locator::parse("example.com/raw/repo").unwrap();
        let repo_path = locator_path(&config.clone_root, &locator);
        clone_local_repo(&seed, &repo_path);
        run_git_in(
            &repo_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/raw/repo.git",
            ],
        )
        .unwrap();
        store.upsert_repo(&locator, &repo_path, None).unwrap();
        let raw_worktree_path = dir.path().join("outside-raw-worktree");
        run_git_in(
            &repo_path,
            [
                "worktree",
                "add",
                "--detach",
                raw_worktree_path.to_str().unwrap(),
                "HEAD",
            ],
        )
        .unwrap();

        let dump = check_dump_report(&config, &store).unwrap();
        let raw_worktree = dump
            .git_directories
            .iter()
            .find(|entry| entry.path == raw_worktree_path)
            .unwrap();
        assert_eq!(raw_worktree.id, None);
        assert_eq!(raw_worktree.kind.as_deref(), Some("worktree"));
        assert_eq!(
            raw_worktree.repository.as_deref(),
            Some("clones/example.com/raw/repo")
        );
        assert_eq!(raw_worktree.repository_type.as_deref(), Some("canonical"));
    }

    #[test]
    fn related_report_prefers_shared_root_evidence_for_legacy_rows() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        let first_path = dir.path().join("clones/example.com/first");
        let second_path = dir.path().join("clones/example.com/second");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        fs::write(seed.join("README.md"), "shared history\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &first_path);
        clone_local_repo(&seed, &second_path);

        let first_locator = Locator::parse("example.com/first").unwrap();
        let second_locator = Locator::parse("example.com/second").unwrap();
        let legacy = RelatedSuggestion {
            id: 7,
            repo_id: 1,
            repo_locator: first_locator.clone(),
            repo_path: first_path,
            related_repo_id: 2,
            related_locator: second_locator,
            related_path: second_path,
            shared_refs: vec!["shared commit aaaaaaaaaaaa".to_string()],
            resolution: None,
        };

        let report = related_list_report(&[legacy]);

        assert!(
            report.suggestions[0]
                .evidence
                .summary
                .starts_with("shared root commit ")
        );
        assert!(
            report.suggestions[0]
                .evidence
                .details
                .iter()
                .all(|evidence| evidence.starts_with("shared root commit "))
        );
    }

    #[test]
    fn related_report_does_not_use_legacy_non_root_evidence() {
        let legacy = RelatedSuggestion {
            id: 7,
            repo_id: 1,
            repo_locator: Locator::parse("example.com/first").unwrap(),
            repo_path: PathBuf::from("/missing/first"),
            related_repo_id: 2,
            related_locator: Locator::parse("example.com/second").unwrap(),
            related_path: PathBuf::from("/missing/second"),
            shared_refs: vec!["shared commit aaaaaaaaaaaa".to_string()],
            resolution: None,
        };

        let report = related_list_report(&[legacy]);

        assert_eq!(report.suggestions[0].evidence.summary, "unknown");
        assert!(report.suggestions[0].evidence.details.is_empty());
        let [a, b] = &report.suggestions[0].repositories;
        assert_eq!(
            (a.label, a.locator.key()),
            ("A", "example.com/first".into())
        );
        assert_eq!(
            (b.label, b.locator.key()),
            ("B", "example.com/second".into())
        );
        let directional: Vec<_> = report
            .kinds
            .iter()
            .filter(|kind| kind.directional)
            .map(|kind| kind.kind)
            .collect();
        assert_eq!(directional, ["fork", "mirror", "moved", "successor"]);
    }

    #[test]
    fn rpc_clone_event_round_trips_through_protobuf() {
        let events = [
            RpcEvent::Finished(CloneFinishedEvent {
                client_id: "00000000-0000-4000-8000-000000000007".to_string(),
                url: "https://example.com/current.git".to_string(),
                locator: Locator::parse("example.com/current").unwrap(),
                path: PathBuf::from("/tmp/client/clones/example.com/current"),
                success: true,
                scan_root: PathBuf::from("/tmp/client/clones"),
            }),
            RpcEvent::ManageRequested(ManageRequestedEvent {
                client_id: "00000000-0000-4000-8000-000000000008".to_string(),
                url: "https://example.com/managed.git".to_string(),
                locator: Locator::parse("example.com/managed").unwrap(),
                path: PathBuf::from("/tmp/client/clones/example.com/managed"),
                scan_root: PathBuf::from("/tmp/client/clones"),
            }),
        ];

        for event in events {
            let mut message = Vec::new();
            event
                .to_proto()
                .encode_length_delimited(&mut message)
                .unwrap();
            assert_eq!(event.to_proto().protocol_version, RPC_PROTOCOL_VERSION);

            let decoded = decode_rpc_event(&message).unwrap();

            match decoded {
                RpcEvent::Finished(decoded) => {
                    assert_eq!(decoded.client_id, "00000000-0000-4000-8000-000000000007");
                    assert_eq!(
                        decoded.locator,
                        Locator::parse("example.com/current").unwrap()
                    );
                    assert_eq!(
                        decoded.path,
                        PathBuf::from("/tmp/client/clones/example.com/current")
                    );
                    assert!(decoded.success);
                    assert_eq!(decoded.scan_root, PathBuf::from("/tmp/client/clones"));
                }
                RpcEvent::ManageRequested(decoded) => {
                    assert_eq!(decoded.client_id, "00000000-0000-4000-8000-000000000008");
                    assert_eq!(
                        decoded.locator,
                        Locator::parse("example.com/managed").unwrap()
                    );
                    assert_eq!(
                        decoded.path,
                        PathBuf::from("/tmp/client/clones/example.com/managed")
                    );
                    assert_eq!(decoded.scan_root, PathBuf::from("/tmp/client/clones"));
                }
                other => panic!("unexpected decoded event: {other:?}"),
            }
        }
    }

    #[test]
    fn rpc_clone_event_rejects_protocol_version_mismatch() {
        let event = RpcEvent::Finished(CloneFinishedEvent {
            client_id: "00000000-0000-4000-8000-000000000007".to_string(),
            url: "https://example.com/current.git".to_string(),
            locator: Locator::parse("example.com/current").unwrap(),
            path: PathBuf::from("/tmp/client/clones/example.com/current"),
            success: true,
            scan_root: PathBuf::from("/tmp/client/clones"),
        });
        for unsupported_version in [0, RPC_PROTOCOL_VERSION + 1] {
            let mut proto = event.to_proto();
            proto.protocol_version = unsupported_version;
            let mut message = Vec::new();
            proto.encode_length_delimited(&mut message).unwrap();

            let error = decode_rpc_event(&message).unwrap_err();

            assert!(error.to_string().contains("RPC protocol version mismatch"));
        }
    }

    // Tests run under git hooks too, where git exports GIT_DIR for the real
    // repository; a bare `git` here would act on that instead of the tempdir.
    fn clone_local_repo(seed: &Path, destination: &Path) {
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        run_git_clone(seed.to_str().unwrap(), destination, false, None).unwrap();
    }

    fn file_url_for_path(path: &Path) -> String {
        format!("file://localhost{}", path.display())
    }

    fn test_rpc_url(root: &Path) -> String {
        format!("unix://{}", root.join("repo-manager-test.sock").display())
    }

    fn test_config(root: &Path) -> Config {
        Config {
            config_path: root.join("config.json"),
            state: root.join("repos.sqlite"),
            cache_root: root.join("cache"),
            root: root.join("code"),
            clone_root: root.join("code/clones"),
            dev_worktree_root: root.join("code/dev-worktrees"),
            rpc_url: test_rpc_url(root),
            client_id: "00000000-0000-4000-8000-000000000099".to_string(),
            assume_origin_as_canonical: false,
            auto_create_remote: true,
            worktree_use_relative_paths: false,
            create_default_visibility: RepoVisibility::Private,
            forges: HashMap::new(),
            identities: BTreeMap::new(),
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED,
            keep_default_branches_aligned: DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED,
        }
    }

    fn test_daemon_config(root: &Path) -> DaemonConfig {
        DaemonConfig {
            state: root.join("repos.sqlite"),
            detect_related: true,
            clone_start_ttl_minutes: 60,
            rpc_rate_limit_per_second: 0,
            background_fetch_minimum_interval_seconds: None,
            keep_default_branch_updated: DEFAULT_KEEP_DEFAULT_BRANCH_UPDATED,
            keep_default_branches_aligned: DEFAULT_KEEP_DEFAULT_BRANCHES_ALIGNED,
            identities: BTreeMap::new(),
        }
    }

    #[test]
    fn gc_tmp_refs_removes_redundant_old_refs_and_keeps_unique_refs() {
        let dir = tempfile::tempdir().unwrap();
        run_git_in(dir.path(), ["init"]).unwrap();
        run_git_in(
            dir.path(),
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "stable",
            ],
        )
        .unwrap();
        let stable = git_output(dir.path(), ["rev-parse", "HEAD"], "reading stable HEAD")
            .unwrap()
            .trim()
            .to_string();
        run_git_in(dir.path(), ["update-ref", "refs/tmp/redundant", &stable]).unwrap();
        run_git_in(dir.path(), ["checkout", "-b", "orphan-source"]).unwrap();
        run_git_in(
            dir.path(),
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "orphan",
            ],
        )
        .unwrap();
        let orphan = git_output(dir.path(), ["rev-parse", "HEAD"], "reading orphan HEAD")
            .unwrap()
            .trim()
            .to_string();
        run_git_in(dir.path(), ["checkout", "-"]).unwrap();
        run_git_in(dir.path(), ["update-ref", "-d", "refs/heads/orphan-source"]).unwrap();
        run_git_in(dir.path(), ["update-ref", "refs/tmp/orphan", &orphan]).unwrap();

        let args = RefsGcArgs {
            grace_period_seconds: 0,
            dry_run: false,
            prune_unreachable: false,
        };
        let result = gc_tmp_refs(dir.path(), &args).unwrap();
        assert_eq!(result.deleted, vec!["refs/tmp/redundant"]);
        assert_eq!(result.retained.len(), 1);
        assert_eq!(result.retained[0].name, "refs/tmp/orphan");
        assert!(!git_ref_exists(dir.path(), "refs/tmp/redundant").unwrap());
        assert!(git_ref_exists(dir.path(), "refs/tmp/orphan").unwrap());
    }

    #[test]
    fn test_config_uses_isolated_state_and_rpc_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());

        assert_eq!(config.state, dir.path().join("repos.sqlite"));
        assert_eq!(config.rpc_url, test_rpc_url(dir.path()));
        assert_ne!(config.rpc_url, default_rpc_url());
    }

    #[test]
    fn related_history_suggestions_are_persisted_until_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("repos.sqlite")).unwrap();
        let first_locator = Locator::parse("github.com/example/first").unwrap();
        let second_locator = Locator::parse("github.com/example/second").unwrap();
        let first_path = dir.path().join("clones/github.com/example/first");
        let second_path = dir.path().join("clones/github.com/example/second");
        let first_id = store
            .upsert_repo(&first_locator, &first_path, None)
            .unwrap();
        let second_id = store
            .upsert_repo(&second_locator, &second_path, None)
            .unwrap();

        store
            .record_related_history(first_id, second_id, &["abcdef123456 main".to_string()])
            .unwrap();

        let suggestions = store.related_suggestions(true).unwrap();
        assert_eq!(suggestions.len(), 1);
        assert_eq!(store.pending_related_count().unwrap(), 1);

        store
            .resolve_related(suggestions[0].id, "mirror", first_id, second_id)
            .unwrap();

        assert_eq!(store.pending_related_count().unwrap(), 0);
        assert!(store.related_suggestions(true).unwrap().is_empty());
    }

    /// Register `names` as repositories `github.com/example/<name>` (no
    /// checkouts) and return their ids in order.
    fn example_repos(store: &Store, dir: &Path, names: &[&str]) -> Vec<i64> {
        names
            .iter()
            .map(|name| {
                let locator = Locator::parse(&format!("github.com/example/{name}")).unwrap();
                let path = dir.join("clones/github.com/example").join(name);
                store.upsert_repo(&locator, &path, None).unwrap()
            })
            .collect()
    }

    fn suggestion_between(store: &Store, first: i64, second: i64) -> i64 {
        store
            .record_related_history(first, second, &["shared root commit abc".to_string()])
            .unwrap();
        store
            .related_suggestions(false)
            .unwrap()
            .into_iter()
            .find(|s| {
                (s.repo_id, s.related_repo_id) == (first, second)
                    || (s.repo_id, s.related_repo_id) == (second, first)
            })
            .unwrap()
            .id
    }

    fn commit_all(path: &Path, message: &str) {
        run_git_in(path, ["add", "."]).unwrap();
        run_git_in(
            path,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                message,
            ],
        )
        .unwrap();
    }

    /// Standalone checkouts under the clone root for `names`, each cloned
    /// from its own local stand-in origin; all share a root commit and each
    /// adds one commit on `main`. Shared history is recorded between every
    /// pair. Returns `(locator, path, repo_id)` in order.
    fn related_seeded_checkouts(
        config: &Config,
        store: &Store,
        dir: &Path,
        names: &[&str],
    ) -> Vec<(Locator, PathBuf, i64)> {
        let root_seed = dir.join("root-seed");
        fs::create_dir_all(&root_seed).unwrap();
        run_git_in(&root_seed, ["init", "-b", "main"]).unwrap();
        fs::write(root_seed.join("README.md"), "root\n").unwrap();
        commit_all(&root_seed, "root");
        let repos = names
            .iter()
            .map(|name| {
                let seed = dir.join(format!("{name}-seed"));
                clone_local_repo(&root_seed, &seed);
                fs::write(seed.join(format!("{name}.txt")), format!("{name}\n")).unwrap();
                commit_all(&seed, name);
                let url = file_url_for_path(&seed);
                let locator = Locator::parse(&url).unwrap();
                let path = locator_path(&config.clone_root, &locator);
                clone_local_repo(&seed, &path);
                run_git_in(&path, ["remote", "set-url", "origin", url.as_str()]).unwrap();
                let id = store.upsert_repo(&locator, &path, None).unwrap();
                (locator, path, id)
            })
            .collect::<Vec<_>>();
        for (index, (_, _, first)) in repos.iter().enumerate() {
            for (_, _, second) in &repos[index + 1..] {
                store
                    .record_related_history(*first, *second, &["shared root commit abc".into()])
                    .unwrap();
            }
        }
        repos
    }

    fn add_branch_worktree(
        config: &Config,
        repo: &Path,
        locator: &Locator,
        branch: &str,
    ) -> PathBuf {
        let path = locator_path(&config.dev_worktree_root, locator).join(branch);
        run_git_in(
            repo,
            ["worktree", "add", "-b", branch, path.to_str().unwrap()],
        )
        .unwrap();
        path
    }

    fn resolve_pair(
        config: &Config,
        store: &Store,
        subject: i64,
        object: i64,
        kind: RelatedKind,
    ) -> Result<()> {
        let id = suggestion_between(store, subject, object);
        let suggestion = store.related_suggestion(id).unwrap();
        related_resolve(
            config,
            store,
            &Output { json: true },
            id,
            kind,
            suggestion.repo_id != subject,
            false,
        )
    }

    fn canonical_path_of(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap()
    }

    #[test]
    fn successor_chain_stores_every_predecessor_in_the_latest_repository() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir.path(), &["a", "b", "c"]);
        let (a_locator, a_path, a) = repos[0].clone();
        let (b_locator, b_path, b) = repos[1].clone();
        let (c_locator, c_path, c) = repos[2].clone();
        let topic = add_branch_worktree(&config, &a_path, &a_locator, "topic");

        // A was succeeded by B: A is stored in B.
        resolve_pair(&config, &store, a, b, RelatedKind::Successor).unwrap();
        assert!(is_bare_repository(&b_path).unwrap());
        let a_view = read_repo_view_metadata(&a_path).unwrap().unwrap();
        assert_eq!(a_view.relationship, "predecessor");
        assert_eq!(a_view.canonical_path, b_path);

        // B was succeeded by C: B and everything stored in it move to C.
        resolve_pair(&config, &store, b, c, RelatedKind::Successor).unwrap();
        assert!(is_bare_repository(&c_path).unwrap());
        let a_view = read_repo_view_metadata(&a_path).unwrap().unwrap();
        let b_view = read_repo_view_metadata(&b_path).unwrap().unwrap();
        assert_eq!(a_view.canonical_path, c_path);
        assert_eq!(
            (b_view.relationship.as_str(), &b_view.canonical_path),
            ("predecessor", &c_path)
        );
        let a_prefix = repo_view_refs_prefix("predecessor", &a_locator);
        let b_prefix = repo_view_refs_prefix("predecessor", &b_locator);
        assert!(git_dir_ref_exists(&c_path, &format!("{a_prefix}/heads/main")).unwrap());
        assert!(git_dir_ref_exists(&c_path, &format!("{a_prefix}/heads/topic")).unwrap());
        assert!(git_dir_ref_exists(&c_path, &format!("{b_prefix}/heads/main")).unwrap());

        // A's worktree followed its branch into C and is still clean.
        let head = git_output(&topic, ["symbolic-ref", "HEAD"], "reading HEAD").unwrap();
        let expected_head = if git_supports_local_namespace_config() {
            "refs/heads/topic".to_string()
        } else {
            format!("{a_prefix}/heads/topic")
        };
        assert_eq!(head.trim(), expected_head);
        let common = git_output(&topic, ["rev-parse", "--git-common-dir"], "common dir").unwrap();
        assert_eq!(
            canonical_path_of(&topic.join(common.trim())),
            canonical_path_of(&c_path)
        );
        assert!(fs::read_to_string(topic.join("a.txt")).is_ok());
        let status = git_output(&topic, ["status", "--porcelain"], "status").unwrap();
        assert!(status.trim().is_empty(), "{status}");

        // C is the related set's only canonical repository; A's parent is B.
        let members = store.related_set(&[a]).unwrap();
        assert_eq!(
            store.canonical_repos_in(&members).unwrap(),
            BTreeSet::from([c])
        );
        let summaries =
            relationship_summaries(&store.shared_git_dir_relationships().unwrap()).unwrap();
        assert_eq!(summaries[&a].parent_locator, b_locator);
        assert_eq!(summaries[&a].canonical_locator, c_locator);
        let successors: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM successors", [], |row| row.get(0))
            .unwrap();
        assert_eq!(successors, 2);
        // The daemon seeing an oriented pair again must not reopen it.
        suggestion_between(&store, b, a);
        assert_eq!(
            store.pending_related_count().unwrap(),
            1,
            "only a/c stays open"
        );
    }

    #[test]
    fn replaced_backup_names_identify_the_replaced_path() {
        assert_eq!(
            replaced_path_of_backup(Path::new(
                "/c/github.com/o/.repo-manager-replaced-test-infrastructure-3851990-0"
            )),
            Some(PathBuf::from("/c/github.com/o/test-infrastructure"))
        );
        assert_eq!(
            replaced_path_of_backup(Path::new("/c/.repo-manager-replaced-x-y-z")),
            None
        );
        assert_eq!(replaced_path_of_backup(Path::new("/c/project")), None);
    }

    /// A successor resolution leaves the old checkout as a backup.
    fn successor_with_backup(dir: &Path) -> (Config, Store, PathBuf, PathBuf) {
        let config = test_config(dir);
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir, &["old", "new"]);
        resolve_pair(
            &config,
            &store,
            repos[0].2,
            repos[1].2,
            RelatedKind::Successor,
        )
        .unwrap();
        let backups = find_replaced_backups(&config.clone_root).unwrap();
        assert_eq!(backups.len(), 1, "{backups:?}");
        (config, store, backups[0].clone(), repos[1].1.clone())
    }

    #[test]
    fn preserved_backup_is_reported_and_removed_by_repair() {
        let dir = tempfile::tempdir().unwrap();
        let (config, store, backup, new_path) = successor_with_backup(dir.path());

        let report = build_repair_report(&config, &store, true).unwrap();
        assert_eq!(report.backups.len(), 1);
        assert_eq!(report.backups[0].status, RepairBackupStatus::Preserved);
        assert_eq!(report.backups[0].storage_path, new_path);
        assert!(
            report.untracked_checkouts.is_empty(),
            "{:?}",
            report.untracked_checkouts
        );
        assert!(repair_report_needs_repair(&report));

        let operations = repair_operations_from_report(&report);
        let selected = operations
            .iter()
            .filter(|operation| matches!(operation.kind, RepairOperationKind::RemoveBackup(_)))
            .map(|operation| operation.id)
            .collect::<HashSet<_>>();
        assert_eq!(selected.len(), 1);
        let applied = apply_repair_operations(&config, &store, &operations, &selected).unwrap();
        assert_eq!(applied.backups[0].status, RepairBackupStatus::Removed);
        assert!(!backup.exists());
        let report = build_repair_report(&config, &store, true).unwrap();
        assert!(report.backups.is_empty());
    }

    #[test]
    fn backup_with_missing_information_hard_fails_check_and_removal() {
        let dir = tempfile::tempdir().unwrap();
        let (config, store, backup, _) = successor_with_backup(dir.path());
        let preserved = verify_replaced_backup(&backup).unwrap().0;

        // A commit made in the backup after the resolution exists nowhere else.
        fs::write(backup.join("late.txt"), "late\n").unwrap();
        commit_all(&backup, "late");
        fs::write(backup.join("scratch.txt"), "scratch\n").unwrap();

        let error = build_repair_report(&config, &store, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains(&backup.display().to_string()), "{error}");
        assert!(error.contains("refs/heads/main"), "{error}");
        assert!(error.contains("HEAD ("), "{error}");
        assert!(
            error.contains("uncommitted change: ?? scratch.txt"),
            "{error}"
        );
        assert!(build_repair_report(&config, &store, false).is_err());

        // A removal planned earlier re-verifies and refuses.
        let error = remove_replaced_backup(&preserved).unwrap_err().to_string();
        assert!(error.contains("refusing to remove"), "{error}");
        assert!(backup.join("late.txt").exists());
    }

    fn refs_of(path: &Path) -> BTreeMap<String, String> {
        git_output(
            path,
            ["for-each-ref", "--format=%(refname) %(objectname)"],
            "refs",
        )
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(refname, object)| (refname.to_string(), object.to_string()))
        .collect()
    }

    fn head_of(worktree: &Path) -> String {
        git_output(worktree, ["symbolic-ref", "HEAD"], "HEAD")
            .unwrap()
            .trim()
            .to_string()
    }

    fn common_dir_of(worktree: &Path) -> PathBuf {
        let common = git_output(worktree, ["rev-parse", "--git-common-dir"], "common").unwrap();
        canonical_path_of(&worktree.join(common.trim()))
    }

    #[test]
    fn unresolving_a_fork_restores_the_standalone_repository() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir.path(), &["fork", "upstream"]);
        let (fork_locator, fork_path, fork) = repos[0].clone();
        let (_, upstream_path, upstream) = repos[1].clone();
        let topic = add_branch_worktree(&config, &fork_path, &fork_locator, "topic");
        let before = refs_of(&fork_path)
            .into_iter()
            .filter(|(refname, _)| refname.starts_with("refs/heads/"))
            .collect::<BTreeMap<_, _>>();

        resolve_pair(&config, &store, fork, upstream, RelatedKind::Fork).unwrap();
        let id = suggestion_between(&store, fork, upstream);
        let report = unresolve_related_suggestion(&config, &store, id).unwrap();
        assert_eq!(report.previous, "fork");

        assert!(read_repo_view_metadata(&fork_path).unwrap().is_none());
        assert!(is_bare_repository(&fork_path).unwrap());
        let after = refs_of(&fork_path);
        for (refname, object) in &before {
            assert_eq!(after.get(refname), Some(object), "{refname}");
        }
        assert_eq!(head_of(&topic), "refs/heads/topic");
        assert_eq!(common_dir_of(&topic), canonical_path_of(&fork_path));
        let status = git_output(&topic, ["status", "--porcelain"], "status").unwrap();
        assert!(status.trim().is_empty(), "{status}");
        let prefix = repo_view_refs_prefix("fork", &fork_locator);
        assert!(refs_under(&upstream_path, &prefix).unwrap().is_empty());
        assert_eq!(store.pending_related_count().unwrap(), 1);
        assert!(
            relationship_summaries(&store.shared_git_dir_relationships().unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(
            build_repair_report(&config, &store, true)
                .unwrap()
                .relationships
                .is_empty()
        );

        // It can be resolved again, the other way around this time.
        resolve_pair(&config, &store, upstream, fork, RelatedKind::Mirror).unwrap();
        let upstream_view = read_repo_view_metadata(&upstream_path).unwrap().unwrap();
        assert_eq!(upstream_view.canonical_path, fork_path);
    }

    #[test]
    fn unresolving_inside_a_successor_chain_carries_the_older_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir.path(), &["a", "b", "c"]);
        let (a_locator, a_path, a) = repos[0].clone();
        let (b_locator, b_path, b) = repos[1].clone();
        let (_, c_path, c) = repos[2].clone();
        let topic = add_branch_worktree(&config, &a_path, &a_locator, "topic");
        resolve_pair(&config, &store, a, b, RelatedKind::Successor).unwrap();
        resolve_pair(&config, &store, b, c, RelatedKind::Successor).unwrap();

        let bc = suggestion_between(&store, b, c);
        let report = unresolve_related_suggestion(&config, &store, bc).unwrap();
        assert_eq!(report.carried_views, vec![a_locator.clone()]);

        // B is a repository again, and A (its predecessor) is stored in it.
        assert!(is_bare_repository(&b_path).unwrap());
        let a_view = read_repo_view_metadata(&a_path).unwrap().unwrap();
        assert_eq!(a_view.canonical_path, b_path);
        let a_prefix = repo_view_refs_prefix("predecessor", &a_locator);
        assert!(!refs_under(&b_path, &a_prefix).unwrap().is_empty());
        assert_eq!(common_dir_of(&topic), canonical_path_of(&b_path));
        let expected_head = if git_supports_local_namespace_config() {
            "refs/heads/topic".to_string()
        } else {
            format!("{a_prefix}/heads/topic")
        };
        assert_eq!(head_of(&topic), expected_head);
        // C keeps nothing of A or B.
        assert!(refs_under(&c_path, &a_prefix).unwrap().is_empty());
        let b_prefix = repo_view_refs_prefix("predecessor", &b_locator);
        assert!(refs_under(&c_path, &b_prefix).unwrap().is_empty());
        let summaries =
            relationship_summaries(&store.shared_git_dir_relationships().unwrap()).unwrap();
        assert_eq!(summaries[&a].canonical_locator, b_locator);
        assert!(!summaries.contains_key(&b));
        let successors: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM successors", [], |row| row.get(0))
            .unwrap();
        assert_eq!(successors, 1);
    }

    #[test]
    fn unresolving_a_move_splits_the_repository_back_out() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir.path(), &["old", "new"]);
        let (old_locator, old_path, old) = repos[0].clone();
        let (new_locator, new_path, new) = repos[1].clone();
        let old_topic = add_branch_worktree(&config, &old_path, &old_locator, "topic");
        let old_main = refs_of(&old_path)["refs/heads/main"].clone();
        let id = suggestion_between(&store, old, new);
        resolve_pair(&config, &store, old, new, RelatedKind::Moved).unwrap();
        assert_eq!(
            store
                .related_move(id)
                .unwrap()
                .unwrap()
                .details
                .worktrees
                .len(),
            1
        );

        assert_eq!(store.pending_related_count().unwrap(), 0);
        related_list(&store, &Output { json: true }, true).unwrap();

        let undone = unresolve_related_suggestion(&config, &store, id).unwrap();
        assert_eq!(undone.previous, "moved");
        assert!(fs::symlink_metadata(&old_path).unwrap().is_dir());
        assert!(is_bare_repository(&old_path).unwrap());
        assert_eq!(refs_of(&old_path)["refs/heads/main"], old_main);
        assert_eq!(head_of(&old_topic), "refs/heads/topic");
        assert_eq!(common_dir_of(&old_topic), canonical_path_of(&old_path));
        assert!(
            !locator_path(&config.dev_worktree_root, &new_locator)
                .join("topic")
                .exists()
        );

        let record = store.find_repo(&old_locator.key()).unwrap().unwrap();
        assert_ne!(record.id, new);
        assert_eq!(record.current, old_locator);
        assert!(store.related_move(id).unwrap().is_none());
        let reopened = store.related_suggestion(id).unwrap();
        assert!(reopened.resolution.is_none());
        assert_eq!(reopened.repo_locator, old_locator);
        let moved_prefix = repo_view_refs_prefix("moved", &old_locator);
        assert!(refs_under(&new_path, &moved_prefix).unwrap().is_empty());
        assert!(
            build_repair_report(&config, &store, true)
                .unwrap()
                .stale_paths
                .is_empty()
        );

        // And it can be moved again.
        resolve_pair(&config, &store, record.id, new, RelatedKind::Moved).unwrap();
        assert_eq!(fs::read_link(&old_path).unwrap(), new_path);
    }

    #[test]
    fn replace_and_set_rewrite_the_relationship() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir.path(), &["mine", "theirs"]);
        let (mine_locator, mine_path, mine) = repos[0].clone();
        let (theirs_locator, _, theirs) = repos[1].clone();
        let id = suggestion_between(&store, mine, theirs);
        let output = Output { json: true };

        related_resolve(
            &config,
            &store,
            &output,
            id,
            RelatedKind::Fork,
            false,
            false,
        )
        .unwrap();
        let error = related_resolve(
            &config,
            &store,
            &output,
            id,
            RelatedKind::Mirror,
            false,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("pass --replace"), "{error}");
        related_resolve(
            &config,
            &store,
            &output,
            id,
            RelatedKind::Mirror,
            false,
            true,
        )
        .unwrap();
        assert_eq!(
            read_repo_view_metadata(&mine_path)
                .unwrap()
                .unwrap()
                .relationship,
            "mirror"
        );

        // `set` addresses the pair by its repositories, in either order.
        related_set(
            &config,
            &store,
            &output,
            &theirs_locator.key(),
            RelatedKind::Fork,
            &mine_locator.key(),
            true,
        )
        .unwrap();
        let suggestion = store.related_suggestion(id).unwrap();
        assert_eq!(suggestion.resolution.as_deref(), Some("fork"));
        assert_eq!(suggestion.repo_locator, theirs_locator);

        // A pair without a suggestion is recorded first.
        store
            .conn
            .execute("DELETE FROM related_history", [])
            .unwrap();
        related_set(
            &config,
            &store,
            &output,
            &mine_locator.key(),
            RelatedKind::Unrelated,
            &theirs_locator.key(),
            false,
        )
        .unwrap();
        let id = store.related_pair_id(mine, theirs).unwrap().unwrap();
        assert_eq!(
            store.related_suggestion(id).unwrap().resolution.as_deref(),
            Some("unrelated")
        );
    }

    #[test]
    fn moves_logged_before_related_moves_are_backfilled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repos.sqlite");
        let into = {
            let store = Store::open(&path).unwrap();
            let into = example_repos(&store, dir.path(), &["new"])[0];
            store
                .conn
                .execute(
                    "INSERT INTO events (repo_id, kind, payload_json) VALUES (?1, 'related-moved', ?2)",
                    params![
                        into,
                        serde_json::json!({
                            "from": "github.com/example/old",
                            "from_path": "/clones/github.com/example/old",
                        })
                        .to_string()
                    ],
                )
                .unwrap();
            store.conn.execute("DELETE FROM related_moves", []).unwrap();
            into
        };
        let store = Store::open(&path).unwrap();
        let moves = store.related_moves().unwrap();
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].into.id, into);
        assert_eq!(moves[0].from.key(), "github.com/example/old");
        // Reopening does not duplicate it, and new ids do not collide.
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.related_moves().unwrap().len(), 1);
        assert!(store.next_related_id().unwrap() > moves[0].id);
    }

    #[test]
    fn moved_folds_the_old_repository_into_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir.path(), &["old", "new"]);
        let (old_locator, old_path, old) = repos[0].clone();
        let (new_locator, new_path, new) = repos[1].clone();
        let old_topic = add_branch_worktree(&config, &old_path, &old_locator, "topic");

        resolve_pair(&config, &store, old, new, RelatedKind::Moved).unwrap();

        assert!(is_bare_repository(&new_path).unwrap());
        assert_eq!(fs::read_link(&old_path).unwrap(), new_path);
        // `topic` is new to the canonical repository; its `main` wins and
        // the old `main` is kept in the moved namespace.
        let moved_prefix = repo_view_refs_prefix("moved", &old_locator);
        assert!(git_dir_ref_exists(&new_path, "refs/heads/topic").unwrap());
        assert!(git_dir_ref_exists(&new_path, &format!("{moved_prefix}/heads/main")).unwrap());
        let new_main = git_dir_output(&new_path, ["rev-parse", "refs/heads/main"], "main").unwrap();
        let new_seed_main =
            git_output(&dir.path().join("new-seed"), ["rev-parse", "HEAD"], "seed").unwrap();
        assert_eq!(new_main.trim(), new_seed_main.trim());

        let topic = locator_path(&config.dev_worktree_root, &new_locator).join("topic");
        assert!(!old_topic.exists());
        let head = git_output(&topic, ["symbolic-ref", "HEAD"], "reading HEAD").unwrap();
        assert_eq!(head.trim(), "refs/heads/topic");
        let common = git_output(&topic, ["rev-parse", "--git-common-dir"], "common dir").unwrap();
        assert_eq!(
            canonical_path_of(&topic.join(common.trim())),
            canonical_path_of(&new_path)
        );

        // The old locator now names the new repository.
        let record = store.find_repo(&old_locator.key()).unwrap().unwrap();
        assert_eq!((record.id, &record.current), (new, &new_locator));
        assert_eq!(store.pending_related_count().unwrap(), 0);
        assert!(store.repo_by_id(old).unwrap().is_none());
        // The daemon's shared-history scan must not register the backup of
        // the old checkout as a repository of its own.
        let backups = find_replaced_backups(&config.clone_root).unwrap();
        assert_eq!(backups.len(), 1);
        assert!(
            !discover_git_repositories(&config.clone_root)
                .unwrap()
                .contains(&backups[0])
        );
        detect_related_history_under_code(&store, &new_locator, &new_path, &config.clone_root)
            .unwrap();
        assert_eq!(store.current_repos().unwrap().len(), 1);
        let report = build_repair_report(&config, &store, true).unwrap();
        assert!(report.stale_paths.is_empty(), "{:?}", report.stale_paths);
        assert_eq!(report.backups.len(), 1);
    }

    /// Resolve "old moved to new" where both have a `topic` worktree, with
    /// `choice` deciding the conflict. Returns the repos and the conflicts
    /// that were offered.
    #[allow(clippy::type_complexity)]
    fn resolve_moved_with_conflict(
        dir: &Path,
        choice: WorktreeConflictChoice,
    ) -> (
        Config,
        Store,
        (Locator, PathBuf, i64),
        (Locator, PathBuf, i64),
        Result<()>,
        Vec<WorktreeConflict>,
    ) {
        let config = test_config(dir);
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir, &["old", "new"]);
        let (old_locator, old_path, old) = repos[0].clone();
        let (new_locator, new_path, new) = repos[1].clone();
        add_branch_worktree(&config, &old_path, &old_locator, "topic");
        add_branch_worktree(&config, &new_path, &new_locator, "topic");
        let id = suggestion_between(&store, old, new);
        let mut offered = Vec::new();
        let mut resolver = |conflict: &WorktreeConflict,
                            check_name: &dyn Fn(&str) -> Result<PathBuf>|
         -> Result<WorktreeConflictChoice> {
            offered.push(conflict.clone());
            assert!(check_name("topic").is_err(), "a taken name is rejected");
            Ok(choice.clone())
        };
        let result = related_resolve_with(
            &config,
            &store,
            &Output { json: true },
            id,
            RelatedKind::Moved,
            false,
            &mut resolver,
        );
        (
            config,
            store,
            repos[0].clone(),
            repos[1].clone(),
            result,
            offered,
        )
    }

    #[test]
    fn moved_worktree_conflict_can_be_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _store, (old_locator, _, _), (new_locator, new_path, _), result, offered) =
            resolve_moved_with_conflict(
                dir.path(),
                WorktreeConflictChoice::Rename("topic-old".into()),
            );
        result.unwrap();
        assert_eq!(offered.len(), 1);
        let new_root = locator_path(&config.dev_worktree_root, &new_locator);
        assert_eq!(offered[0].destination, new_root.join("topic"));

        // The new repository's `topic` is untouched; the old one sits beside
        // it on the old branch, kept in the moved namespace.
        let kept = new_root.join("topic");
        let head = git_output(&kept, ["symbolic-ref", "HEAD"], "HEAD").unwrap();
        assert_eq!(head.trim(), "refs/heads/topic");
        let renamed = new_root.join("topic-old");
        let head = git_output(&renamed, ["symbolic-ref", "HEAD"], "HEAD").unwrap();
        let moved_prefix = repo_view_refs_prefix("moved", &old_locator);
        assert_eq!(head.trim(), format!("{moved_prefix}/heads/topic"));
        let common = git_output(&renamed, ["rev-parse", "--git-common-dir"], "common").unwrap();
        assert_eq!(
            canonical_path_of(&renamed.join(common.trim())),
            canonical_path_of(&new_path)
        );
        assert!(renamed.join("old.txt").exists());
    }

    #[test]
    fn moved_worktree_conflict_can_be_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _store, (old_locator, _, _), (_, new_path, _), result, _) =
            resolve_moved_with_conflict(dir.path(), WorktreeConflictChoice::Drop);
        result.unwrap();
        let old_topic = locator_path(&config.dev_worktree_root, &old_locator).join("topic");
        assert!(!old_topic.exists());
        let moved_prefix = repo_view_refs_prefix("moved", &old_locator);
        assert!(git_dir_ref_exists(&new_path, &format!("{moved_prefix}/heads/topic")).unwrap());
        let worktrees = linked_worktrees(&new_path).unwrap();
        assert_eq!(worktrees.len(), 1, "{worktrees:?}");
    }

    #[test]
    fn moved_worktree_conflict_abort_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (config, store, (old_locator, old_path, _), (_, new_path, _), result, _) =
            resolve_moved_with_conflict(dir.path(), WorktreeConflictChoice::Abort);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("nothing was changed")
        );
        assert!(!is_bare_repository(&new_path).unwrap());
        assert!(fs::symlink_metadata(&old_path).unwrap().is_dir());
        let old_topic = locator_path(&config.dev_worktree_root, &old_locator).join("topic");
        assert!(old_topic.join(".git").exists());
        assert_eq!(store.pending_related_count().unwrap(), 1);
    }

    #[test]
    fn worktree_conflict_answers_parse() {
        assert_eq!(
            parse_worktree_conflict_answer("1"),
            Some(WorktreeConflictChoice::Rename(String::new()))
        );
        assert_eq!(
            parse_worktree_conflict_answer(" Drop\n"),
            Some(WorktreeConflictChoice::Drop)
        );
        assert_eq!(
            parse_worktree_conflict_answer("a"),
            Some(WorktreeConflictChoice::Abort)
        );
        assert_eq!(parse_worktree_conflict_answer("keep"), None);
    }

    #[test]
    fn fork_of_a_fork_is_stored_in_the_root_and_passes_check() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let repos = related_seeded_checkouts(&config, &store, dir.path(), &["a", "b", "c"]);
        let (_, a_path, a) = repos[0].clone();
        let (b_locator, _, b) = repos[1].clone();
        let (c_locator, c_path, c) = repos[2].clone();

        resolve_pair(&config, &store, b, c, RelatedKind::Fork).unwrap();
        resolve_pair(&config, &store, a, b, RelatedKind::Fork).unwrap();

        let a_view = read_repo_view_metadata(&a_path).unwrap().unwrap();
        assert_eq!(a_view.canonical_path, c_path);
        let summaries =
            relationship_summaries(&store.shared_git_dir_relationships().unwrap()).unwrap();
        assert_eq!(summaries[&a].parent_locator, b_locator);
        assert_eq!(summaries[&a].canonical_locator, c_locator);
        assert_eq!(summaries[&a].depth, 2);

        let report = build_repair_report(&config, &store, true).unwrap();
        assert!(
            report
                .relationships
                .iter()
                .all(|relationship| relationship.status == RepairStatus::Ok),
            "{:?}",
            report.relationships
        );
        let members = store.related_set(&[a]).unwrap();
        assert_eq!(
            store.canonical_repos_in(&members).unwrap(),
            BTreeSet::from([c])
        );
    }

    #[test]
    fn resolving_fails_while_a_third_repository_is_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let ids = example_repos(&store, dir.path(), &["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        suggestion_between(&store, a, b);
        suggestion_between(&store, b, c);
        store.mark_canonical(c).unwrap();

        for kind in [
            RelatedKind::Fork,
            RelatedKind::Mirror,
            RelatedKind::Moved,
            RelatedKind::Successor,
        ] {
            let error = resolve_pair(&config, &store, a, b, kind)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("github.com/example/c is already the canonical repository"),
                "{error}"
            );
        }
        assert_eq!(store.pending_related_count().unwrap(), 2);
        // Marking another canonical in the same set is refused as well.
        let error = ensure_sole_canonical(&store, &[a], a, a).unwrap_err();
        assert!(
            error.to_string().contains("github.com/example/c"),
            "{error}"
        );
        ensure_sole_canonical(&store, &[a], c, a).unwrap();
    }

    #[test]
    fn related_resolve_rejects_reversed_unrelated_and_resolved_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let ids = example_repos(&store, dir.path(), &["a", "b"]);
        let id = suggestion_between(&store, ids[0], ids[1]);
        let resolve = |kind, reverse| {
            related_resolve(
                &config,
                &store,
                &Output { json: true },
                id,
                kind,
                reverse,
                false,
            )
        };

        let error = resolve(RelatedKind::Unrelated, true).unwrap_err();
        assert!(error.to_string().contains("has no direction"), "{error}");
        resolve(RelatedKind::Unrelated, false).unwrap();
        let error = resolve(RelatedKind::Moved, false).unwrap_err();
        assert!(
            error.to_string().contains("is already resolved: github.com/example/a and github.com/example/b are unrelated; pass --replace"),
            "{error}"
        );
    }

    /// Two standalone checkouts under the clone root whose shared history
    /// the daemon flagged; `origin` of each is a local stand-in so the view
    /// fetch needs no network. Returns `(dependent_path, controlling_path,
    /// dependent_locator, controlling_locator, dependent_url, suggestion_id)`.
    #[allow(clippy::type_complexity)]
    fn related_checkouts(
        config: &Config,
        store: &Store,
        dir: &Path,
    ) -> (PathBuf, PathBuf, Locator, Locator, String, i64) {
        let (canonical_seed, fork_seed) = seed_canonical_and_fork(dir);
        let dependent_url = file_url_for_path(&fork_seed);
        let controlling_url = file_url_for_path(&canonical_seed);
        let dependent_locator = Locator::parse(&dependent_url).unwrap();
        let controlling_locator = Locator::parse(&controlling_url).unwrap();
        let dependent_path = locator_path(&config.clone_root, &dependent_locator);
        let controlling_path = locator_path(&config.clone_root, &controlling_locator);
        clone_local_repo(&fork_seed, &dependent_path);
        clone_local_repo(&canonical_seed, &controlling_path);
        run_git_in(
            &dependent_path,
            ["remote", "set-url", "origin", dependent_url.as_str()],
        )
        .unwrap();
        run_git_in(
            &controlling_path,
            ["remote", "set-url", "origin", controlling_url.as_str()],
        )
        .unwrap();
        let dependent_id = store
            .upsert_repo(&dependent_locator, &dependent_path, None)
            .unwrap();
        let controlling_id = store
            .upsert_repo(&controlling_locator, &controlling_path, None)
            .unwrap();
        store
            .record_related_history(
                dependent_id,
                controlling_id,
                &["shared root commit abc".to_string()],
            )
            .unwrap();
        let suggestion = store.related_suggestions(true).unwrap().remove(0);
        assert_eq!(suggestion.repo_locator, dependent_locator);
        assert_eq!(suggestion.related_locator, controlling_locator);
        (
            dependent_path,
            controlling_path,
            dependent_locator,
            controlling_locator,
            dependent_url,
            suggestion.id,
        )
    }

    #[test]
    fn resolving_related_fork_folds_first_repo_into_bare_second_as_view() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let (fork_path, canonical_path, fork_locator, canonical_locator, fork_url, suggestion_id) =
            related_checkouts(&config, &store, dir.path());
        let fork_head = git_output(&fork_path, ["rev-parse", "HEAD"], "reading fork HEAD")
            .unwrap()
            .trim()
            .to_string();

        related_resolve(
            &config,
            &store,
            &Output { json: true },
            suggestion_id,
            RelatedKind::Fork,
            false,
            false,
        )
        .unwrap();

        assert_eq!(store.pending_related_count().unwrap(), 0);
        // The canonical checkout was converted in place; the fork checkout is
        // gone and its commit lives on in the namespace.
        assert!(is_bare_repository(&canonical_path).unwrap());
        let view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        assert_eq!(view.locator, fork_locator);
        assert_eq!(view.canonical_locator, canonical_locator);
        assert_eq!(
            view.origin_url,
            remote_url_for_locator(Some(&fork_url), &fork_locator)
        );
        assert!(!fork_path.join(".git").exists());
        assert_eq!(
            git_dir_output(
                &canonical_path,
                ["rev-parse", &format!("{}/heads/main", view.refs_prefix)],
                "reading namespace branch",
            )
            .unwrap()
            .trim(),
            fork_head
        );
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM forks", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn reversed_related_fork_folds_second_repo_into_bare_first_as_view() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let (fork_path, canonical_path, fork_locator, canonical_locator, _, suggestion_id) =
            related_checkouts(&config, &store, dir.path());
        // List the canonical repository as A and the fork as B.
        store
            .conn
            .execute(
                "UPDATE related_history SET repo_id = related_repo_id, related_repo_id = repo_id WHERE id = ?1",
                params![suggestion_id],
            )
            .unwrap();
        let suggestion = store.related_suggestion(suggestion_id).unwrap();
        assert_eq!(suggestion.repo_locator, canonical_locator);

        // "B is a fork of A".
        related_resolve(
            &config,
            &store,
            &Output { json: true },
            suggestion_id,
            RelatedKind::Fork,
            true,
            false,
        )
        .unwrap();

        assert_eq!(store.pending_related_count().unwrap(), 0);
        assert!(is_bare_repository(&canonical_path).unwrap());
        let view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        assert_eq!(view.locator, fork_locator);
        assert_eq!(view.canonical_locator, canonical_locator);
        let suggestion = store.related_suggestion(suggestion_id).unwrap();
        assert_eq!(suggestion.repo_locator, fork_locator);
        assert_eq!(suggestion.related_locator, canonical_locator);
        assert_eq!(suggestion.resolution.as_deref(), Some("fork"));
    }

    #[test]
    fn repair_rejects_dependent_at_canonical_path_without_replacing_repository() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_locator = Locator::parse("github.com/example/canonical").unwrap();
        let dependent_locator = Locator::parse("github.com/example/fork").unwrap();
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        fs::create_dir_all(canonical_path.parent().unwrap()).unwrap();
        run_git_in(
            dir.path(),
            ["init", "--bare", canonical_path.to_str().unwrap()],
        )
        .unwrap();

        let error = materialize_related_view(
            &store,
            &dependent_locator,
            &canonical_path,
            &canonical_locator,
            &canonical_path,
            "fork",
            &config.identities,
        )
        .unwrap_err();

        assert!(error.to_string().contains("share the same checkout path"));
        assert!(is_bare_repository(&canonical_path).unwrap());
        assert!(read_repo_view_metadata(&canonical_path).unwrap().is_none());
    }

    #[test]
    fn version_two_view_metadata_is_read_with_its_recorded_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let view_path = dir.path().join("mirror");
        fs::create_dir(&view_path).unwrap();
        let refs_prefix = "refs/namespaces/repo-manager/mirrors/example.com-mirror/refs";
        fs::write(
            view_path.join(REPO_VIEW_METADATA_FILE),
            serde_json::json!({
                "version": 2,
                "relationship": "mirror",
                "locator": Locator::parse("example.com/mirror").unwrap(),
                "path": view_path,
                "canonical_locator": Locator::parse("example.com/canonical").unwrap(),
                "canonical_path": dir.path().join("canonical"),
                "refs_prefix": refs_prefix,
                "origin_url": "https://example.com/mirror",
                "default_branch": "main",
            })
            .to_string(),
        )
        .unwrap();

        let view = read_repo_view_metadata(&view_path).unwrap().unwrap();
        assert_eq!(view.refs_prefix, refs_prefix);

        let mut unknown = view;
        unknown.version = 3;
        write_repo_view_metadata(&unknown).unwrap();
        assert!(read_repo_view_metadata(&view_path).is_err());
    }

    #[test]
    fn repair_replaces_standalone_fork_checkout_with_view() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        let fork_remote = dir.path().join("fork-remote");
        let canonical_remote = dir.path().join("canonical-remote");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "shared history\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &fork_remote);
        clone_local_repo(&seed, &canonical_remote);
        let fork_url = file_url_for_path(&fork_remote);
        let canonical_url = file_url_for_path(&canonical_remote);
        let fork_locator = Locator::parse(&fork_url).unwrap();
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        clone_local_repo(&fork_remote, &fork_path);
        clone_local_repo(&canonical_remote, &canonical_path);
        run_git_in(
            &fork_path,
            ["remote", "set-url", "origin", fork_url.as_str()],
        )
        .unwrap();
        run_git_in(
            &canonical_path,
            ["remote", "set-url", "origin", canonical_url.as_str()],
        )
        .unwrap();
        let fork_id = store.upsert_repo(&fork_locator, &fork_path, None).unwrap();
        let canonical_id = store
            .upsert_repo(&canonical_locator, &canonical_path, None)
            .unwrap();
        store
            .record_related_history(
                fork_id,
                canonical_id,
                &["shared root commit abc".to_string()],
            )
            .unwrap();
        let suggestion_id = store.related_suggestions(true).unwrap()[0].id;
        store
            .resolve_related(suggestion_id, "fork", fork_id, canonical_id)
            .unwrap();

        // Two standalone checkouts under the clone root violate the bare-only
        // layout on their own and the fork also needs folding into canonical.
        assert!(repair_repos(&config, &store, &Output { json: true }, true).is_err());
        repair_repos(&config, &store, &Output { json: true }, false).unwrap();

        assert!(is_bare_repository(&canonical_path).unwrap());
        let view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        assert_eq!(view.locator, fork_locator);
        assert_eq!(view.canonical_locator, canonical_locator);
        assert_eq!(
            view.origin_url,
            remote_url_for_locator(Some(&canonical_url), &view.locator)
        );
        assert_eq!(
            comparable_path(&view.canonical_path),
            comparable_path(&canonical_path)
        );
        assert!(
            git_dir_ref_exists(
                &canonical_path,
                &format!("{}/remotes/origin/main", view.refs_prefix)
            )
            .unwrap()
        );
        assert!(!fork_path.join("objects").exists());
        assert!(!fork_path.join(".git").exists());
    }

    #[test]
    fn repair_prunes_stale_repo_rows_without_existing_dependents() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let stale_locator = Locator::parse("github.com/example/stale").unwrap();
        let stale_path = locator_path(&config.clone_root, &stale_locator);
        let repo_id = store
            .upsert_repo(&stale_locator, &stale_path, None)
            .unwrap();

        assert!(repair_repos(&config, &store, &Output { json: true }, true).is_err());
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM repos WHERE id = ?1",
                    params![repo_id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );

        repair_repos(&config, &store, &Output { json: true }, false).unwrap();
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM repos WHERE id = ?1",
                    params![repo_id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM locators WHERE repo_id = ?1",
                    params![repo_id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn repair_tracks_unmanaged_clone_root_checkout_with_parseable_origin() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        let locator = Locator::parse("example.com/manual/repo").unwrap();
        let checkout_path = locator_path(&config.clone_root, &locator);
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "manual checkout\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &checkout_path);
        run_git_in(
            &checkout_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/manual/repo.git",
            ],
        )
        .unwrap();

        assert!(repair_repos(&config, &store, &Output { json: true }, true).is_err());
        assert!(
            store
                .find_repo("example.com/manual/repo")
                .unwrap()
                .is_none()
        );

        repair_repos(&config, &store, &Output { json: true }, false).unwrap();
        let record = store.find_repo("example.com/manual/repo").unwrap().unwrap();
        assert_eq!(record.current, locator);
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT current_path FROM repos WHERE id = ?1",
                    params![record.id],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            checkout_path.display().to_string()
        );
    }

    #[test]
    fn repair_converts_tracked_clone_root_checkout_to_bare_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        let locator = Locator::parse("example.com/plain/repo").unwrap();
        let checkout_path = locator_path(&config.clone_root, &locator);
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "plain checkout\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &checkout_path);
        run_git_in(
            &checkout_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/plain/repo.git",
            ],
        )
        .unwrap();
        store.upsert_repo(&locator, &checkout_path, None).unwrap();

        assert!(!is_bare_repository(&checkout_path).unwrap());
        assert!(repair_repos(&config, &store, &Output { json: true }, true).is_err());

        repair_repos(&config, &store, &Output { json: true }, false).unwrap();

        assert!(is_bare_repository(&checkout_path).unwrap());
        assert!(!checkout_path.join("README.md").exists());
        assert_eq!(
            git_remote_url(&checkout_path, "origin").unwrap(),
            Some("https://example.com/plain/repo.git".to_string())
        );
    }

    #[test]
    fn repair_updates_metadata_for_out_of_band_moved_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        let locator = Locator::parse("example.com/moved/repo").unwrap();
        let old_path = locator_path(&config.clone_root, &locator);
        let moved_path = config.clone_root.join("example.com/moved-out-of-band/repo");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "moved checkout\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &old_path);
        run_git_in(
            &old_path,
            [
                "remote",
                "set-url",
                "origin",
                "https://example.com/moved/repo.git",
            ],
        )
        .unwrap();
        let repo_id = store.upsert_repo(&locator, &old_path, None).unwrap();
        fs::create_dir_all(moved_path.parent().unwrap()).unwrap();
        fs::rename(&old_path, &moved_path).unwrap();

        repair_repos(&config, &store, &Output { json: true }, false).unwrap();

        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT current_path FROM repos WHERE id = ?1",
                    params![repo_id],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            moved_path.display().to_string()
        );
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM repos", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn repair_blocks_pruning_stale_controlling_repo_with_existing_dependent() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let fork_locator = Locator::parse("github.com/example/fork").unwrap();
        let canonical_locator = Locator::parse("github.com/example/canonical").unwrap();
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        fs::create_dir_all(&fork_path).unwrap();
        let fork_id = store.upsert_repo(&fork_locator, &fork_path, None).unwrap();
        let canonical_id = store
            .upsert_repo(&canonical_locator, &canonical_path, None)
            .unwrap();
        store.record_fork(fork_id, canonical_id).unwrap();

        repair_repos(&config, &store, &Output { json: true }, false).unwrap();

        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM repos WHERE id = ?1",
                    params![canonical_id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM forks", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn check_dump_reports_root_relative_ids_and_relationship_types() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_locator = Locator::parse("example.com/project/canonical").unwrap();
        let fork_locator = Locator::parse("example.com/project/fork").unwrap();
        let mirror_locator = Locator::parse("example.com/project/mirror").unwrap();
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let mirror_path = locator_path(&config.clone_root, &mirror_locator);
        let canonical_id = store
            .upsert_repo(&canonical_locator, &canonical_path, None)
            .unwrap();
        let fork_id = store.upsert_repo(&fork_locator, &fork_path, None).unwrap();
        let mirror_id = store
            .upsert_repo(&mirror_locator, &mirror_path, None)
            .unwrap();
        store.record_fork(fork_id, canonical_id).unwrap();
        store
            .record_resolved_related(mirror_id, canonical_id, "mirror")
            .unwrap();

        let dump = check_dump_report(&config, &store).unwrap();
        let canonical_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == canonical_locator)
            .unwrap();
        let fork_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == fork_locator)
            .unwrap();
        let mirror_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == mirror_locator)
            .unwrap();

        assert_eq!(canonical_entry.id, "clones/example.com/project/canonical");
        assert_eq!(canonical_entry.repo_type, "canonical");
        assert_eq!(canonical_entry.fork_depth, 0);
        assert_eq!(fork_entry.id, "clones/example.com/project/fork");
        assert_eq!(fork_entry.repo_type, "fork");
        assert_eq!(fork_entry.fork_depth, 1);
        assert_eq!(fork_entry.parent.as_ref().unwrap().id, canonical_entry.id);
        assert_eq!(
            fork_entry.canonical.as_ref().unwrap().id,
            canonical_entry.id
        );
        assert_eq!(mirror_entry.id, "clones/example.com/project/mirror");
        assert_eq!(mirror_entry.repo_type, "mirror");
        assert_eq!(mirror_entry.fork_depth, 1);
        assert_eq!(mirror_entry.parent.as_ref().unwrap().id, canonical_entry.id);
        assert_eq!(
            mirror_entry.canonical.as_ref().unwrap().id,
            canonical_entry.id
        );
        assert_eq!(canonical_entry.dependents.len(), 2);
        assert!(
            canonical_entry
                .dependents
                .iter()
                .any(|dependent| dependent.id == fork_entry.id && dependent.relationship == "fork")
        );
        assert!(
            canonical_entry
                .dependents
                .iter()
                .any(|dependent| dependent.id == mirror_entry.id
                    && dependent.relationship == "mirror")
        );
    }

    #[test]
    fn check_dump_resolves_transitive_fork_parent_and_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let upstream_locator = Locator::parse("example.com/project/upstream").unwrap();
        let fork_locator = Locator::parse("example.com/project/fork").unwrap();
        let fork_of_fork_locator = Locator::parse("example.com/project/fork-of-fork").unwrap();
        let upstream_path = locator_path(&config.clone_root, &upstream_locator);
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let fork_of_fork_path = locator_path(&config.clone_root, &fork_of_fork_locator);
        let upstream_id = store
            .upsert_repo(&upstream_locator, &upstream_path, None)
            .unwrap();
        let fork_id = store
            .upsert_repo(&fork_locator, &fork_path, Some(&upstream_locator.key()))
            .unwrap();
        let fork_of_fork_id = store
            .upsert_repo(
                &fork_of_fork_locator,
                &fork_of_fork_path,
                Some(&upstream_locator.key()),
            )
            .unwrap();
        store.record_fork(fork_id, upstream_id).unwrap();
        store.record_fork(fork_of_fork_id, fork_id).unwrap();

        let dump = check_dump_report(&config, &store).unwrap();
        let upstream_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == upstream_locator)
            .unwrap();
        let fork_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == fork_locator)
            .unwrap();
        let fork_of_fork_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == fork_of_fork_locator)
            .unwrap();

        assert_eq!(upstream_entry.repo_type, "canonical");
        assert_eq!(upstream_entry.fork_depth, 0);
        assert_eq!(upstream_entry.dependents.len(), 1);
        assert_eq!(upstream_entry.dependents[0].id, fork_entry.id);

        assert_eq!(fork_entry.repo_type, "fork");
        assert_eq!(fork_entry.fork_depth, 1);
        assert_eq!(fork_entry.parent.as_ref().unwrap().id, upstream_entry.id);
        assert_eq!(fork_entry.canonical.as_ref().unwrap().id, upstream_entry.id);
        assert_eq!(fork_entry.dependents.len(), 1);
        assert_eq!(fork_entry.dependents[0].id, fork_of_fork_entry.id);

        assert_eq!(fork_of_fork_entry.repo_type, "fork");
        assert_eq!(fork_of_fork_entry.fork_depth, 2);
        assert_eq!(
            fork_of_fork_entry.parent.as_ref().unwrap().id,
            fork_entry.id
        );
        assert_eq!(
            fork_of_fork_entry.canonical.as_ref().unwrap().id,
            upstream_entry.id
        );
        assert!(fork_of_fork_entry.dependents.is_empty());
    }

    #[test]
    fn repos_set_type_materializes_mirror_namespace_from_path_id() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        let mirror_remote = dir.path().join("mirror-remote");
        let canonical_remote = dir.path().join("canonical-remote");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "shared history\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &mirror_remote);
        clone_local_repo(&seed, &canonical_remote);
        let mirror_url = file_url_for_path(&mirror_remote);
        let canonical_url = file_url_for_path(&canonical_remote);
        let mirror_locator = Locator::parse(&mirror_url).unwrap();
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let mirror_path = locator_path(&config.clone_root, &mirror_locator);
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        clone_local_repo(&mirror_remote, &mirror_path);
        clone_local_repo(&canonical_remote, &canonical_path);
        run_git_in(&mirror_path, ["remote", "set-url", "origin", &mirror_url]).unwrap();
        run_git_in(
            &canonical_path,
            ["remote", "set-url", "origin", &canonical_url],
        )
        .unwrap();
        store
            .upsert_repo(&mirror_locator, &mirror_path, None)
            .unwrap();

        repos_set_type(
            &config,
            &store,
            &Output { json: true },
            RepoSetTypeArgs {
                repo_path: PathBuf::from(repository_path_id(&config, &mirror_path)),
                repo_type: "mirror".to_string(),
                canonical: Some(repository_path_id(&config, &canonical_path)),
            },
        )
        .unwrap();

        assert!(is_bare_repository(&canonical_path).unwrap());
        let view = read_repo_view_metadata(&mirror_path).unwrap().unwrap();
        assert_eq!(view.relationship, "mirror");
        assert_eq!(view.locator, mirror_locator);
        assert_eq!(view.canonical_locator, canonical_locator);
        assert_eq!(
            comparable_path(&view.canonical_path),
            comparable_path(&canonical_path)
        );

        let dump = check_dump_report(&config, &store).unwrap();
        let mirror_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == mirror_locator)
            .unwrap();
        assert_eq!(mirror_entry.repo_type, "mirror");
        assert_eq!(
            mirror_entry.canonical.as_ref().unwrap().id,
            repository_path_id(&config, &canonical_path)
        );
        assert!(!mirror_path.join("objects").exists());
        assert!(!mirror_path.join(".git").exists());
    }

    #[test]
    fn repos_set_type_accepts_fork_parent_and_flattens_storage_to_canonical() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let seed = dir.path().join("seed");
        let canonical_remote = dir.path().join("canonical-remote");
        let fork_remote = dir.path().join("fork-remote");
        let child_remote = dir.path().join("child-remote");
        fs::create_dir_all(&seed).unwrap();
        run_git_in(&seed, ["init"]).unwrap();
        run_git_in(&seed, ["checkout", "-b", "main"]).unwrap();
        fs::write(seed.join("README.md"), "shared history\n").unwrap();
        run_git_in(&seed, ["add", "."]).unwrap();
        run_git_in(
            &seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        clone_local_repo(&seed, &canonical_remote);
        clone_local_repo(&seed, &fork_remote);
        clone_local_repo(&seed, &child_remote);
        let canonical_url = file_url_for_path(&canonical_remote);
        let fork_url = file_url_for_path(&fork_remote);
        let child_url = file_url_for_path(&child_remote);
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_locator = Locator::parse(&fork_url).unwrap();
        let child_locator = Locator::parse(&child_url).unwrap();
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let child_path = locator_path(&config.clone_root, &child_locator);
        clone_local_repo(&canonical_remote, &canonical_path);
        clone_local_repo(&fork_remote, &fork_path);
        clone_local_repo(&child_remote, &child_path);
        run_git_in(
            &canonical_path,
            ["remote", "set-url", "origin", &canonical_url],
        )
        .unwrap();
        run_git_in(&fork_path, ["remote", "set-url", "origin", &fork_url]).unwrap();
        run_git_in(&child_path, ["remote", "set-url", "origin", &child_url]).unwrap();
        store.upsert_repo(&fork_locator, &fork_path, None).unwrap();
        store
            .upsert_repo(&child_locator, &child_path, None)
            .unwrap();

        repos_set_type(
            &config,
            &store,
            &Output { json: true },
            RepoSetTypeArgs {
                repo_path: PathBuf::from(repository_path_id(&config, &fork_path)),
                repo_type: "fork".to_string(),
                canonical: Some(repository_path_id(&config, &canonical_path)),
            },
        )
        .unwrap();
        repos_set_type(
            &config,
            &store,
            &Output { json: true },
            RepoSetTypeArgs {
                repo_path: PathBuf::from(repository_path_id(&config, &child_path)),
                repo_type: "fork".to_string(),
                canonical: Some(repository_path_id(&config, &fork_path)),
            },
        )
        .unwrap();

        let fork_view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        let child_view = read_repo_view_metadata(&child_path).unwrap().unwrap();
        assert_eq!(fork_view.canonical_locator, canonical_locator);
        assert_eq!(child_view.canonical_locator, canonical_locator);
        assert_eq!(
            comparable_path(&child_view.canonical_path),
            comparable_path(&canonical_path)
        );

        let dump = check_dump_report(&config, &store).unwrap();
        let canonical_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == canonical_locator)
            .unwrap();
        let fork_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == fork_locator)
            .unwrap();
        let child_entry = dump
            .tracked_repositories
            .iter()
            .find(|repo| repo.locator == child_locator)
            .unwrap();
        assert_eq!(fork_entry.parent.as_ref().unwrap().id, canonical_entry.id);
        assert_eq!(
            fork_entry.canonical.as_ref().unwrap().id,
            canonical_entry.id
        );
        assert_eq!(child_entry.parent.as_ref().unwrap().id, fork_entry.id);
        assert_eq!(
            child_entry.canonical.as_ref().unwrap().id,
            canonical_entry.id
        );
        assert_eq!(child_entry.fork_depth, 2);
    }

    #[test]
    fn resolving_related_mirror_creates_view_without_fork_row() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let (mirror_path, controlling_path, mirror_locator, controlling_locator, _, suggestion_id) =
            related_checkouts(&config, &store, dir.path());

        related_resolve(
            &config,
            &store,
            &Output { json: true },
            suggestion_id,
            RelatedKind::Mirror,
            false,
            false,
        )
        .unwrap();

        assert_eq!(store.pending_related_count().unwrap(), 0);
        assert!(is_bare_repository(&controlling_path).unwrap());
        let view = read_repo_view_metadata(&mirror_path).unwrap().unwrap();
        assert_eq!(view.relationship, "mirror");
        assert_eq!(view.locator, mirror_locator);
        assert_eq!(view.canonical_locator, controlling_locator);
        assert!(
            view.refs_prefix
                .starts_with("refs/namespaces/repo-manager-mirrors-")
        );
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM forks", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let relationships = store.shared_git_dir_relationships().unwrap();
        assert_eq!(relationships.len(), 1);
        assert_eq!(relationships[0].relationship, "mirror");
    }

    #[test]
    fn github_api_responses_are_cached_under_cache_root() {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let locator = Locator::parse("github.com/old-owner/old-name").unwrap();
        write_cached_github_response(
            &cache_root,
            &locator,
            r#"{"full_name":"new-owner/new-name"}"#,
        )
        .unwrap();

        assert_eq!(
            github_cache_path(&cache_root, &locator),
            cache_root.join("github.com/old-owner/old-name.json")
        );
        assert_eq!(
            read_cached_github_locator(&cache_root, &locator)
                .unwrap()
                .unwrap(),
            Locator::parse("github.com/new-owner/new-name").unwrap()
        );
    }

    #[test]
    fn background_fetch_updates_fork_default_branch_and_respects_policy_and_dirtiness() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let daemon_config = test_daemon_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_seed = dir.path().join("canonical-seed");
        let fork_seed = dir.path().join("fork-seed");
        fs::create_dir_all(&canonical_seed).unwrap();
        run_git_in(&canonical_seed, ["init"]).unwrap();
        run_git_in(&canonical_seed, ["checkout", "-b", "master"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "v1\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "v1",
            ],
        )
        .unwrap();
        clone_local_repo(&canonical_seed, &fork_seed);

        let canonical_url = file_url_for_path(&canonical_seed);
        let fork_url = file_url_for_path(&fork_seed);
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_locator = Locator::parse(&fork_url).unwrap();
        clone_repo(&config, &store, &Output { json: true }, &canonical_url).unwrap();
        fork_repo(
            &config,
            &store,
            &Output { json: true },
            &fork_url,
            &canonical_url,
        )
        .unwrap();
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            WorktreeAddArgs {
                repo_or_name: "master".to_string(),
                name_or_start_point: None,
                start_point: None,
                branch: None,
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();
        let fork_wt = locator_path(&config.dev_worktree_root, &fork_locator).join("master");

        // Advance canonical upstream while fork remote stays behind.
        fs::write(canonical_seed.join("README.md"), "v2\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "v2",
            ],
        )
        .unwrap();
        let v2 = git_output(&canonical_seed, ["rev-parse", "HEAD"], "v2")
            .unwrap()
            .trim()
            .to_string();

        // Background fetch of canonical syncs the clean fork default worktree.
        background_fetch_repo(&daemon_config, &store, &canonical_path).unwrap();
        let view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        assert_eq!(
            git_dir_output(
                &canonical_path,
                ["rev-parse", &format!("{}/heads/master", view.refs_prefix)],
                "fork master ref",
            )
            .unwrap()
            .trim(),
            v2
        );
        assert_eq!(
            fs::read_to_string(fork_wt.join("README.md")).unwrap(),
            "v2\n"
        );

        // Dirty worktree is NOT overwritten when canonical advances again.
        fs::write(fork_wt.join("README.md"), "local-edit\n").unwrap();
        fs::write(canonical_seed.join("README.md"), "v3\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "v3",
            ],
        )
        .unwrap();
        let v3 = git_output(&canonical_seed, ["rev-parse", "HEAD"], "v3")
            .unwrap()
            .trim()
            .to_string();
        background_fetch_repo(&daemon_config, &store, &canonical_path).unwrap();
        assert_eq!(
            git_dir_output(
                &canonical_path,
                ["rev-parse", &format!("{}/heads/master", view.refs_prefix)],
                "fork master ref stays v2 while dirty",
            )
            .unwrap()
            .trim(),
            v2
        );
        assert_eq!(
            fs::read_to_string(fork_wt.join("README.md")).unwrap(),
            "local-edit\n"
        );

        // Clean up worktree, disable keep-default-branch-updated per-fork, verify it stays at v2.
        run_git_in(&fork_wt, ["checkout", "--", "README.md"]).unwrap();
        repos_set_fork_policy(
            &config,
            &store,
            &Output { json: true },
            RepoSetForkPolicyArgs {
                repo_path: fork_path.clone(),
                keep_default_branch_updated: Some(ForkPolicyValue::False),
                keep_default_branches_aligned: None,
            },
        )
        .unwrap();
        background_fetch_repo(&daemon_config, &store, &fork_path).unwrap();
        assert_eq!(
            git_dir_output(
                &canonical_path,
                ["rev-parse", &format!("{}/heads/master", view.refs_prefix)],
                "fork master ref respects disabled policy",
            )
            .unwrap()
            .trim(),
            v2
        );

        // Re-enable policy -> fast-forwards cleanly to v3.
        repos_set_fork_policy(
            &config,
            &store,
            &Output { json: true },
            RepoSetForkPolicyArgs {
                repo_path: fork_path.clone(),
                keep_default_branch_updated: Some(ForkPolicyValue::Default),
                keep_default_branches_aligned: None,
            },
        )
        .unwrap();
        background_fetch_repo(&daemon_config, &store, &fork_path).unwrap();
        assert_eq!(
            git_dir_output(
                &canonical_path,
                ["rev-parse", &format!("{}/heads/master", view.refs_prefix)],
                "fork master ref advances to v3",
            )
            .unwrap()
            .trim(),
            v3
        );
        assert_eq!(
            fs::read_to_string(fork_wt.join("README.md")).unwrap(),
            "v3\n"
        );
    }

    #[test]
    fn background_fetch_aligns_fork_default_branch_when_canonical_changes_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let daemon_config = test_daemon_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_seed = dir.path().join("canonical-seed");
        let fork_seed = dir.path().join("fork-seed");
        fs::create_dir_all(&canonical_seed).unwrap();
        run_git_in(&canonical_seed, ["init"]).unwrap();
        run_git_in(&canonical_seed, ["checkout", "-b", "master"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "v1\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "v1",
            ],
        )
        .unwrap();
        clone_local_repo(&canonical_seed, &fork_seed);

        let canonical_url = file_url_for_path(&canonical_seed);
        let fork_url = file_url_for_path(&fork_seed);
        let canonical_locator = Locator::parse(&canonical_url).unwrap();
        let fork_locator = Locator::parse(&fork_url).unwrap();
        clone_repo(&config, &store, &Output { json: true }, &canonical_url).unwrap();
        fork_repo(
            &config,
            &store,
            &Output { json: true },
            &fork_url,
            &canonical_url,
        )
        .unwrap();
        let fork_path = locator_path(&config.clone_root, &fork_locator);
        let canonical_path = locator_path(&config.clone_root, &canonical_locator);

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            WorktreeAddArgs {
                repo_or_name: "master".to_string(),
                name_or_start_point: None,
                start_point: None,
                branch: None,
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();
        let fork_wt = locator_path(&config.dev_worktree_root, &fork_locator).join("master");

        // Canonical renames default branch from master -> main and adds a commit.
        run_git_in(&canonical_seed, ["branch", "-m", "master", "main"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "on-main\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "on-main",
            ],
        )
        .unwrap();
        let main_oid = git_output(&canonical_seed, ["rev-parse", "HEAD"], "main oid")
            .unwrap()
            .trim()
            .to_string();

        background_fetch_repo(&daemon_config, &store, &canonical_path).unwrap();

        let view = read_repo_view_metadata(&fork_path).unwrap().unwrap();
        assert_eq!(view.default_branch, "main");
        assert_eq!(
            git_dir_output(
                &canonical_path,
                ["rev-parse", &format!("{}/heads/main", view.refs_prefix)],
                "aligned fork main ref",
            )
            .unwrap()
            .trim(),
            main_oid
        );
        assert_eq!(
            fs::read_to_string(fork_wt.join("README.md")).unwrap(),
            "on-main\n"
        );
        if git_supports_local_namespace_config() {
            assert_eq!(
                git_output(&fork_wt, ["branch", "--show-current"], "aligned branch")
                    .unwrap()
                    .trim(),
                "main"
            );
        }
    }

    #[test]
    fn fork_default_worktree_supports_native_git_pull_when_local_namespace_git_available() {
        if !git_supports_local_namespace_config() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let store = Store::open(&config.state).unwrap();
        let canonical_seed = dir.path().join("canonical-seed");
        let fork_seed = dir.path().join("fork-seed");
        fs::create_dir_all(&canonical_seed).unwrap();
        run_git_in(&canonical_seed, ["init"]).unwrap();
        run_git_in(&canonical_seed, ["checkout", "-b", "master"]).unwrap();
        fs::write(canonical_seed.join("README.md"), "v1\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "v1",
            ],
        )
        .unwrap();
        clone_local_repo(&canonical_seed, &fork_seed);

        let canonical_url = file_url_for_path(&canonical_seed);
        let fork_url = file_url_for_path(&fork_seed);
        let fork_locator = Locator::parse(&fork_url).unwrap();
        clone_repo(&config, &store, &Output { json: true }, &canonical_url).unwrap();
        fork_repo(
            &config,
            &store,
            &Output { json: true },
            &fork_url,
            &canonical_url,
        )
        .unwrap();
        let fork_path = locator_path(&config.clone_root, &fork_locator);

        add_worktree(
            &config,
            &store,
            &Output { json: true },
            Some(&fork_path),
            WorktreeAddArgs {
                repo_or_name: "master".to_string(),
                name_or_start_point: None,
                start_point: None,
                branch: None,
                detach: false,
                force: false,
                reset: false,
            },
        )
        .unwrap();
        let fork_wt = locator_path(&config.dev_worktree_root, &fork_locator).join("master");
        assert_eq!(
            git_output(&fork_wt, ["branch", "--show-current"], "fork branch")
                .unwrap()
                .trim(),
            "master"
        );

        // Advance canonical upstream and verify plain `git pull` (`gl`) works natively!
        fs::write(canonical_seed.join("README.md"), "v2-upstream\n").unwrap();
        run_git_in(&canonical_seed, ["add", "."]).unwrap();
        run_git_in(
            &canonical_seed,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "v2-upstream",
            ],
        )
        .unwrap();
        let v2 = git_output(&canonical_seed, ["rev-parse", "HEAD"], "v2")
            .unwrap()
            .trim()
            .to_string();

        run_git_in(&fork_wt, ["pull", "--rebase"]).unwrap();
        assert_eq!(
            git_output(&fork_wt, ["rev-parse", "HEAD"], "pulled head")
                .unwrap()
                .trim(),
            v2
        );
        assert_eq!(
            fs::read_to_string(fork_wt.join("README.md")).unwrap(),
            "v2-upstream\n"
        );
    }

    #[test]
    fn configure_worktree_config_uses_git_common_dir_for_dot_git_bare_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("legacy-repo");
        fs::create_dir_all(&repo).unwrap();
        run_git_in(&repo, ["init"]).unwrap();
        run_git_in(&repo, ["checkout", "-b", "main"]).unwrap();
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        run_git_in(&repo, ["add", "."]).unwrap();
        run_git_in(
            &repo,
            [
                "-c",
                "user.name=repo-manager",
                "-c",
                "user.email=repo-manager@example.com",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        run_git_in(&repo, ["config", "core.bare", "true"]).unwrap();
        let wt = dir.path().join("wt-main");
        run_git_in(
            &repo,
            [
                "worktree",
                "add",
                wt.to_str().unwrap(),
                "-b",
                "topic",
                "main",
            ],
        )
        .unwrap();

        configure_worktree_config(&repo, true).unwrap();

        assert!(!repo.join("config.worktree").exists());
        assert!(repo.join(".git/config.worktree").exists());
        let shared = fs::read_to_string(repo.join(".git/config")).unwrap();
        assert!(!shared.contains("bare = true"));
        let status = git_output(&wt, ["status", "--porcelain"], "worktree status").unwrap();
        assert!(status.trim().is_empty());
    }
}
