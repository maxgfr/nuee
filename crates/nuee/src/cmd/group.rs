//! `nuee group`: a permanent group of machines, named by its own key.
//!
//! `up` reads the signed roster and either coordinates (the anchor of `serve.rs`) or joins the
//! keeper that does (`join`). The machine that created the group holds its key and is the only
//! one that can change the roster.

use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context as _;
use iroh::RelayUrl;
use nuee_exec::RepoRule;
use nuee_net::{Net, RelayChoice};
use nuee_proto::limits::{MAX_LINK_PROVIDERS, MAX_SIGNED_ROSTER};
use nuee_proto::{
    BoundedString, BoundedVec, DOMAIN_DELEGATE, EndpointId, GroupLink, JobLink, KEY_GROUP, KeyId,
    Link, Manifest, Member, NameLink, NodeKey, PROTO_VERSION, Provider, Roster, ServiceLink,
    SignedRoster, SigningKey,
};
use nuee_store::{HubConfig, StoreHub};
use serde_json::{Value, json};

use super::serve::{self, AnchorEnd, GroupContext};
use crate::{Ctx, config, exit, fail};

/// Time one keeper has to answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a member looks for a new roster.
const POLL: Duration = Duration::from_secs(5);
/// Pause before trying again when no keeper answers.
const RETRY: Duration = Duration::from_secs(5);
/// How long each place in the keeper order waits before taking over, so that the first keeper
/// still there takes over and the others see it.
const STAGGER: Duration = Duration::from_secs(10);
/// Silent polls in a row after which a member stops believing in its coordinator.
const SILENT_POLLS: u32 = 3;
/// Times one run of jobs starts over after losing its coordinator.
const MAX_TAKEOVERS: u32 = 5;

/// `base`, shortened by `NUEE_GROUP_TIME_PERCENT` (tests; default 100).
pub(crate) fn group_time(base: Duration) -> Duration {
    let percent = std::env::var("NUEE_GROUP_TIME_PERCENT")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(100);
    base.saturating_mul(percent) / 100
}

/// Arguments of `nuee group`.
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Verb,
}

#[derive(Debug, clap::Subcommand)]
enum Verb {
    /// Create a group, with this machine as its first keeper
    Create {
        /// Name of the group
        name: String,
    },
    /// Add a machine to the group (on the machine that created it)
    Invite {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// The machine's id, as printed by `nuee id`
        id: String,
        /// Name shown to the group
        #[arg(long)]
        name: String,
        /// Let this machine coordinate the group
        #[arg(long)]
        keeper: bool,
    },
    /// Remove a machine from the group (on the machine that created it)
    Remove {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// The machine's id
        id: String,
    },
    /// Create a key that can only submit jobs, for a CI system (on the machine that created it)
    CiKey {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// Name shown to the group
        #[arg(long, default_value = "ci")]
        name: String,
    },
    /// Give a file or folder to the group: it stays available when this machine is off
    Put {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// Files or folders
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Name shown to the group (default: the first path's name)
        #[arg(long)]
        name: Option<String>,
    },
    /// List the group's files and sites
    Ls {
        /// The group link, or `-` to read it from stdin
        link: String,
    },
    /// Download one of the group's files
    Get {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// Its name or id
        name: String,
        /// Where to unpack (default: the current directory)
        #[arg(short, long, value_name = "DIR", default_value = ".")]
        out: PathBuf,
        /// Overwrite existing files
        #[arg(long)]
        force: bool,
    },
    /// Delete one of the group's files
    Rm {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// Its name or id
        name: String,
    },
    /// Show the group: its machines and which are on line, its jobs, files and sites
    Status {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// Show it again every few seconds, until Ctrl-C
        #[arg(long, conflicts_with = "check")]
        watch: bool,
        /// Exit with code 3 when no keeper coordinates the group, for a monitoring check
        #[arg(long)]
        check: bool,
    },
    /// Prepare an always-on server for the group (on the machine that created it): adds a new
    /// keeper to the roster and writes the files that install it on a Linux server
    Host {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// Name shown to the group
        #[arg(long, default_value = "server")]
        name: String,
        /// Folder to write install.sh, cloud-init.yaml and README.txt to
        #[arg(short, long, value_name = "DIR", default_value = "nuee-server")]
        out: PathBuf,
    },
    /// Make another keeper coordinate the group (on the machine that created it)
    Handoff {
        /// The group link, or `-` to read it from stdin
        link: String,
        /// The machine that takes over
        id: String,
    },
    /// Keep this machine in the group until Ctrl-C
    Up(UpArgs),
}

#[derive(Debug, clap::Args)]
struct UpArgs {
    /// The group link, or `-` to read it from stdin
    link: String,
    /// Tasks run at once (default: half the cores)
    #[arg(long, value_name = "N")]
    slots: Option<u16>,
    /// Accept native commands from this repository revision (repo@rev), as in `nuee join`
    #[arg(long, value_name = "REPO@REV")]
    allow_exec: Vec<String>,
    /// Run without asking the exact native commands listed in FILE, as in `nuee join`
    #[arg(long, value_name = "FILE")]
    exec_approvals: Option<PathBuf>,
    /// Let allowed native commands use the network
    #[arg(long)]
    exec_network: bool,
    /// Show this directory to native commands, read-only (repeat); home directories are hidden
    #[arg(long, value_name = "DIR")]
    exec_read: Vec<PathBuf>,
    /// Serve the group's sites over HTTP on this address while coordinating
    #[arg(long, value_name = "ADDR")]
    gateway: Option<std::net::SocketAddr>,
    /// Token that reads a private --allow-repo; used to fetch it, never shown to the command
    #[arg(long, value_name = "FILE", requires = "allow_repo")]
    git_token_file: Option<PathBuf>,
    /// Accept `nuee shard` and `nuee build` work at any commit of this repository, inside the sandbox
    #[arg(long, value_name = "URL", requires = "allow_command")]
    allow_repo: Option<String>,
    #[arg(
        long,
        value_name = "COMMAND",
        requires = "allow_repo",
        help = "The only shard or build command accepted from --allow-repo; {i} and the letter n in \
                braces stand for numbers (repeat)"
    )]
    allow_command: Vec<String>,
    /// Fetch the --allow-repo URL from a local clone instead (air-gapped machines, tests)
    #[arg(long, value_name = "URL=PATH", requires = "allow_repo")]
    exec_mirror: Option<String>,
    /// Only take work when this holds: `ac` (on mains power), `idle` (the machine is not busy)
    #[arg(long, value_name = "CONDITION", value_delimiter = ',')]
    only_when: Vec<Condition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Condition {
    Ac,
    Idle,
}

/// Whether the machine runs on mains power; `true` when that cannot be told (a desktop).
fn on_mains() -> bool {
    if cfg!(target_os = "macos") {
        return std::process::Command::new("pmset")
            .args(["-g", "batt"])
            .output()
            .map_or(true, |o| {
                String::from_utf8_lossy(&o.stdout).contains("AC Power")
            });
    }
    let Ok(supplies) = std::fs::read_dir("/sys/class/power_supply") else {
        return true;
    };
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap_or_default();
    let mains: Vec<_> = supplies
        .flatten()
        .map(|e| e.path())
        .filter(|p| read(p.join("type")).trim() == "Mains")
        .collect();
    mains.is_empty() || mains.iter().any(|p| read(p.join("online")).trim() == "1")
}

fn load_average() -> Option<f64> {
    let text = if cfg!(target_os = "macos") {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).replace(['{', '}'], " ")
    } else {
        std::fs::read_to_string("/proc/loadavg").ok()?
    };
    text.split_whitespace().next()?.parse().ok()
}

/// Whether less than half the cores are busy; `true` when that cannot be told.
fn machine_idle() -> bool {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    load_average().is_none_or(|load| load < cores as f64 / 2.0)
}

/// Whether work may start now. `idle` is only checked here: once working, the machine is busy
/// because of the work itself.
fn may_start(only_when: &[Condition]) -> bool {
    only_when.iter().all(|c| match c {
        Condition::Ac => on_mains(),
        Condition::Idle => machine_idle(),
    })
}

/// Returns once the machine has been unplugged.
async fn mains_lost(only_when: &[Condition]) {
    if !only_when.contains(&Condition::Ac) {
        return std::future::pending().await;
    }
    while on_mains() {
        tokio::time::sleep(group_time(POLL)).await;
    }
}

/// Runs a `nuee group` verb.
pub async fn run(args: Args, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    if ctx.global.ephemeral {
        return Err(fail(
            exit::USAGE,
            "`nuee group` keeps state on disk; it cannot run with --ephemeral",
        ));
    }
    match args.command {
        Verb::Create { name } => create(&name, ctx).await,
        Verb::Invite {
            link,
            id,
            name,
            keeper,
        } => invite(&link, &id, &name, keeper, ctx).await,
        Verb::Remove { link, id } => remove(&link, &id, ctx).await,
        Verb::CiKey { link, name } => ci_key(&link, &name, ctx).await,
        Verb::Put { link, paths, name } => put(&link, &paths, name, ctx).await,
        Verb::Ls { link } => ls(&link, ctx).await,
        Verb::Get {
            link,
            name,
            out,
            force,
        } => get(&link, &name, &out, force, ctx).await,
        Verb::Rm { link, name } => rm(&link, &name, ctx).await,
        Verb::Status { link, watch, check } => status(&link, watch, check, ctx).await,
        Verb::Host { link, name, out } => host(&link, &name, &out, ctx).await,
        Verb::Handoff { link, id } => handoff(&link, &id, ctx).await,
        Verb::Up(a) => up(a, ctx).await,
    }
}

fn parse_link(text: &str) -> anyhow::Result<GroupLink> {
    let text = crate::link_arg(text)?;
    match Link::parse(&text).map_err(crate::link_failure)? {
        Link::Group(l) => Ok(l),
        _ => Err(fail(exit::USAGE, "this is not a group link")),
    }
}

/// A machine id as `nuee id` prints it: `<endpoint id>.<signing key id>`. Commands that only
/// name a machine of the roster also take the endpoint id alone.
fn parse_machine(text: &str) -> anyhow::Result<(EndpointId, Option<KeyId>)> {
    let bad = || fail(exit::USAGE, format!("{text:?} is not a machine id"));
    let text = text.trim();
    let (id, key) = match text.split_once('.') {
        Some((id, key)) => (id, Some(key.parse().map_err(|_| bad())?)),
        None => (text, None),
    };
    Ok((id.parse().map_err(|_| bad())?, key))
}

fn parse_id(text: &str) -> anyhow::Result<EndpointId> {
    parse_machine(text).map(|(id, _)| id)
}

/// The machine id `nuee id` prints: the endpoint id and the fingerprint of its signing key.
pub(crate) fn machine_id(key: &NodeKey) -> String {
    format!("{}.{}", key.public(), key.key_id())
}

/// Whether `text` can name a machine. Names end up in scripts that run as root on a server and
/// on every member's terminal: letters and digits of any alphabet, and ` ._-@` inside.
pub(crate) fn is_machine_name(text: &str) -> bool {
    text.starts_with(char::is_alphanumeric)
        && !text.ends_with(' ')
        && text.chars().all(in_machine_name)
}

pub(crate) fn in_machine_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '@')
}

fn name_of(text: &str) -> anyhow::Result<BoundedString<64>> {
    BoundedString::try_from(text)
        .map_err(|_| fail(exit::USAGE, format!("{text:?} is longer than 64 bytes")))
}

fn machine_name(text: &str) -> anyhow::Result<BoundedString<64>> {
    if !is_machine_name(text) {
        return Err(fail(
            exit::USAGE,
            format!(
                "{text:?} cannot name a machine: use letters, digits, spaces and . _ - @, \
                 starting with a letter or a digit"
            ),
        ));
    }
    name_of(text)
}

/// A group's name never reaches a script: only what would break a line is refused.
fn group_name(text: &str) -> anyhow::Result<BoundedString<64>> {
    if text.trim().is_empty() || crate::ui::clean(text) != text {
        return Err(fail(
            exit::USAGE,
            format!("{text:?} cannot name a group: it is empty or holds control characters"),
        ));
    }
    name_of(text)
}

fn roster_path(ctx: &Ctx, group: &KeyId) -> anyhow::Result<PathBuf> {
    Ok(ctx
        .data_dir()?
        .join("groups")
        .join(group.to_string())
        .join("roster.bin"))
}

fn key_path(ctx: &Ctx, group: &KeyId) -> anyhow::Result<PathBuf> {
    Ok(config::config_dir(ctx.global.config_dir.as_deref())?
        .join("groups")
        .join(group.to_string())
        .join("group.key"))
}

fn write_in_private_dir(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        if let Some(parent) = dir.parent() {
            nuee_store::ensure_private_dir(parent).map_err(crate::store_failure)?;
        }
        nuee_store::ensure_private_dir(dir).map_err(crate::store_failure)?;
    }
    serve::write_private(path, bytes)
}

fn save_roster(ctx: &Ctx, group: &KeyId, signed: &SignedRoster) -> anyhow::Result<()> {
    write_in_private_dir(&roster_path(ctx, group)?, &nuee_proto::encode(signed)?)
}

/// The roster kept on this machine, checked against the group key.
fn load_roster(ctx: &Ctx, group: &KeyId) -> anyhow::Result<Option<(SignedRoster, Roster)>> {
    let path = roster_path(ctx, group)?;
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path)
        .map_err(|e| fail(exit::ERROR, format!("cannot read {}: {e}", path.display())))?;
    let signed: SignedRoster = nuee_proto::decode_with_limit(&bytes, MAX_SIGNED_ROSTER)?;
    let roster = signed.open(group)?;
    Ok(Some((signed, roster)))
}

/// Version byte of the group key file (`version || 32-byte seed`); any other value is refused.
const GROUP_KEY_VERSION: u8 = 1;

fn owner_key(ctx: &Ctx, group: &KeyId) -> anyhow::Result<SigningKey> {
    let path = key_path(ctx, group)?;
    let refused = || {
        fail(
            exit::REFUSED,
            "only the machine that created the group can change its roster",
        )
    };
    let bytes = std::fs::read(&path).map_err(|_| refused())?;
    let (version, seed) = bytes.split_first().ok_or_else(refused)?;
    if *version != GROUP_KEY_VERSION {
        return Err(fail(
            exit::ERROR,
            format!(
                "{}: group key format version {version} is not supported; update nuee",
                path.display()
            ),
        ));
    }
    let seed: [u8; 32] = seed.try_into().map_err(|_| refused())?;
    let key = SigningKey::derive(&seed, KEY_GROUP);
    if key.id() != *group {
        return Err(refused());
    }
    Ok(key)
}

/// An endpoint that may act for this machine on the coordinating keeper, and that keeper.
pub(crate) async fn member_session(
    link_text: &str,
    ctx: &Ctx,
) -> anyhow::Result<(Net, ServiceLink)> {
    let link = parse_link(link_text)?;
    let net = control_net(ctx, &link).await?;
    let (_, roster) = newest_roster(&net, &link, ctx)
        .await?
        .ok_or_else(|| fail(exit::NETWORK, "no machine of the group answered"))?;
    let leader = coordinator(&net, &link, &roster, None)
        .await?
        .ok_or_else(|| fail(exit::NETWORK, "no machine of the group is coordinating"))?;
    let target = service_link(&link, leader, &group_relay(&link).unwrap_or_default())?;
    delegate(&net, &target, ctx).await?;
    Ok((net, target))
}

/// The stable link of a site called `name` in this group, listing its keepers today.
pub(crate) async fn name_link(
    net: &Net,
    link_text: &str,
    name: &str,
    ctx: &Ctx,
) -> anyhow::Result<NameLink> {
    let link = parse_link(link_text)?;
    let (_, roster) = newest_roster(net, &link, ctx)
        .await?
        .ok_or_else(|| fail(exit::NETWORK, "no machine of the group answered"))?;
    let relay = group_relay(&link)
        .map(|r| BoundedString::try_from(r.as_str()))
        .transpose()
        .map_err(|_| fail(exit::USAGE, "relay URL too long"))?;
    let mut keepers = BoundedVec::new();
    for keeper in roster.keepers().into_iter().take(MAX_LINK_PROVIDERS) {
        keepers
            .push(Provider {
                id: keeper.id,
                relay: relay.clone(),
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok(NameLink {
        group: link.group,
        public: link.public_secret(),
        name: BoundedString::try_from(name).map_err(|_| fail(exit::USAGE, "name too long"))?,
        keepers,
    })
}

/// Lets the throwaway key of `net` act for this machine on `target`.
pub(crate) async fn delegate(net: &Net, target: &ServiceLink, ctx: &Ctx) -> anyhow::Result<()> {
    let key = ctx.node_key()?;
    let sig = nuee_proto::sign_domain(&key, DOMAIN_DELEGATE, net.id().as_bytes());
    let body = json!({
        "member": key.public().to_string(),
        "key": serve::hex(&key.verify_key().to_bytes()),
        "sig": serve::hex(&nuee_proto::encode(&sig)?),
    });
    let (status, value) = serve::admin(net, target, "POST", "/delegate", Some(&body)).await?;
    if status != 200 {
        return Err(serve::admin_error(status, &value));
    }
    Ok(())
}

/// A store for one command, apart from the one a running `group up` holds on this machine.
async fn scratch_hub(net: &Net) -> anyhow::Result<(StoreHub, tempfile::TempDir)> {
    let dir = tempfile::tempdir().map_err(|e| fail(exit::ERROR, format!("temp dir: {e}")))?;
    let hub = StoreHub::open(net, dir.path(), HubConfig::default())
        .await
        .map_err(crate::store_failure)?;
    Ok((hub, dir))
}

async fn put(
    link: &str,
    paths: &[PathBuf],
    name: Option<String>,
    ctx: &Ctx,
) -> anyhow::Result<ExitCode> {
    if let Some(missing) = paths.iter().find(|p| !p.exists()) {
        return Err(fail(
            exit::USAGE,
            format!("{} does not exist", missing.display()),
        ));
    }
    let name = name
        .or_else(|| {
            paths[0]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .ok_or_else(|| fail(exit::USAGE, "this path has no name; pass --name"))?;
    let (net, target) = member_session(link, ctx).await?;
    let (hub, _dir) = scratch_hub(&net).await?;
    let share = nuee_store::share_paths(&net, &hub, paths)
        .await
        .map_err(crate::store_failure)?;
    for skipped in &share.skipped {
        ctx.ui.note(&format!(
            "skipped {} (links and special files are not kept)",
            skipped.display()
        ));
    }
    let url = Link::File(share.link.clone()).to_url(&ctx.global.web_base);
    let body = json!({ "link": url, "name": name });
    let reply = serve::admin(&net, &target, "POST", "/drive", Some(&body)).await;
    share.shutdown().await.map_err(crate::store_failure)?;
    let (status, value) = reply?;
    if status != 201 {
        return Err(serve::admin_error(status, &value));
    }
    ctx.ui.emit(
        "kept",
        json!({ "id": value["id"], "name": name, "size": share.link.size,
                "skipped": share.skipped.len() }),
    );
    ctx.ui.say(&format!("the group keeps {name}"));
    Ok(ExitCode::SUCCESS)
}

/// The group's files and sites, as its coordinator lists them.
async fn drive(net: &Net, target: &ServiceLink) -> anyhow::Result<Value> {
    let (status, value) = serve::admin(net, target, "GET", "/drive", None).await?;
    if status != 200 {
        return Err(serve::admin_error(status, &value));
    }
    Ok(value)
}

/// The group's file with this name or id.
async fn drive_file(net: &Net, target: &ServiceLink, name: &str) -> anyhow::Result<Value> {
    let value = drive(net, target).await?;
    value["files"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| f["name"] == name || f["id"] == name)
        .cloned()
        .ok_or_else(|| fail(exit::USAGE, format!("the group has no file {name:?}")))
}

async fn ls(link: &str, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let (net, target) = member_session(link, ctx).await?;
    let value = drive(&net, &target).await?;
    let empty = Vec::new();
    let files = value["files"].as_array().unwrap_or(&empty);
    let sites = value["sites"].as_array().unwrap_or(&empty);
    let names: Vec<Value> = files
        .iter()
        .map(|f| json!({ "id": f["id"], "name": f["name"] }))
        .collect();
    let site_ids: Vec<Value> = sites.iter().map(|s| s["id"].clone()).collect();
    ctx.ui
        .emit("drive", json!({ "files": names, "sites": site_ids }));
    for f in files {
        ctx.ui
            .say(&crate::ui::clean(f["name"].as_str().unwrap_or_default()));
    }
    for s in sites {
        ctx.ui.say(&format!(
            "site /s/{}/",
            s["id"].as_str().unwrap_or_default()
        ));
    }
    Ok(ExitCode::SUCCESS)
}

async fn get(
    link: &str,
    name: &str,
    out: &std::path::Path,
    force: bool,
    ctx: &Ctx,
) -> anyhow::Result<ExitCode> {
    let (net, target) = member_session(link, ctx).await?;
    let file = drive_file(&net, &target, name).await?;
    let Ok(Link::File(file_link)) = Link::parse(file["link"].as_str().unwrap_or_default()) else {
        return Err(fail(exit::ERROR, "the coordinator gave no valid link"));
    };
    let (hub, _dir) = scratch_hub(&net).await?;
    let report = nuee_store::get(&net, &hub, &file_link, out, force, |_, _| {})
        .await
        .map_err(crate::store_failure)?;
    for f in &report.files {
        ctx.ui
            .emit("file", json!({ "path": f.display().to_string() }));
        ctx.ui.say(&crate::ui::clean(&f.display().to_string()));
    }
    ctx.ui
        .emit("verified", json!({ "files": report.files.len() }));
    Ok(ExitCode::SUCCESS)
}

async fn rm(link: &str, name: &str, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let (net, target) = member_session(link, ctx).await?;
    // By id: a name may hold characters that mean something in a path.
    let file = drive_file(&net, &target, name).await?;
    let path = format!("/drive/{}", file["id"].as_str().unwrap_or_default());
    let (status, value) = serve::admin(&net, &target, "DELETE", &path, None).await?;
    if status != 200 {
        return Err(serve::admin_error(status, &value));
    }
    ctx.ui.emit("removed", json!({ "id": value["removed"] }));
    ctx.ui.say(&format!("the group no longer keeps {name}"));
    Ok(ExitCode::SUCCESS)
}

/// One job of a run on the group, and the directory its results go to.
pub(crate) struct GroupJob {
    pub manifest: Manifest,
    pub dir: PathBuf,
    /// Say where the results went: not when `dir` is a working folder the caller unpacks.
    pub announce: bool,
}

/// Runs `jobs` on the group until each one has brought its results back. When the coordinator
/// disappears, whatever is left is submitted again to the keeper that takes over: tasks are named
/// by their content, so running one twice costs time and nothing else.
pub(crate) async fn run_jobs(
    link_text: &str,
    ctx: &Ctx,
    mut jobs: Vec<GroupJob>,
) -> anyhow::Result<()> {
    let mut lost = 0;
    loop {
        let Err(e) = one_session(link_text, ctx, &mut jobs).await else {
            return Ok(());
        };
        if crate::code_of(&e) != exit::NETWORK || lost == MAX_TAKEOVERS {
            return Err(e);
        }
        lost += 1;
        ctx.ui.note(&format!(
            "{e:#}; waiting for another machine to coordinate, then submitting what is left"
        ));
        ctx.close_nets().await;
        tokio::select! {
            () = tokio::time::sleep(group_time(STAGGER)) => {}
            () = crate::ctrl_c() => return Err(fail(exit::CANCELLED, "stopped")),
        }
    }
}

async fn one_session(link_text: &str, ctx: &Ctx, jobs: &mut Vec<GroupJob>) -> anyhow::Result<()> {
    let (net, leader) = member_session(link_text, ctx).await?;
    let hub = StoreHub::memory(&net, HubConfig::default());
    let router = net
        .router()
        .accept(iroh_blobs::ALPN, hub.protocol())
        .spawn();
    let result = async {
        let mut ids = Vec::with_capacity(jobs.len());
        for job in jobs.iter() {
            let submitted = serve::AnchorJob {
                manifest: job.manifest.clone(),
                module: Vec::new(),
                assets: Vec::new(),
                inputs: vec![Vec::new()],
            };
            ids.push(serve::post_job(&net, &hub, &leader, submitted).await?);
        }
        ctx.ui.note(&format!(
            "{} submitted; waiting for the machines that allow this repository and command",
            if ids.len() == 1 {
                "job".to_owned()
            } else {
                format!("{} jobs", ids.len())
            }
        ));
        let hint = jobs.first().and_then(|j| j.manifest.exec.as_ref()).map(|exec| {
            format!(
                "nothing finished after a minute. If no machine is working on it, check that one runs \
                 `nuee group up` with --allow-repo {} and an --allow-command written exactly as \
                 this command, with {{i}} and {{n}} for shard numbers",
                exec.repo.as_str()
            )
        });
        for id in ids {
            let job = &jobs[0];
            serve::follow_job(ctx, &leader, &net, id, &job.dir, hint.as_deref(), job.announce)
                .await?;
            jobs.remove(0);
        }
        Ok(())
    }
    .await;
    if let Err(e) = router.shutdown().await {
        tracing::debug!("closing the endpoint: {e}");
    }
    result
}

fn group_relay(link: &GroupLink) -> Option<String> {
    link.bootstrap
        .iter()
        .find_map(|p| p.relay.as_ref().map(|r| r.as_str().to_owned()))
}

/// An endpoint for reading and pushing rosters. Its key is thrown away: rosters prove themselves
/// with the group's signature, and one key on two endpoints at once would fight over the relay
/// (`group status` next to a running `group up`).
async fn control_net(ctx: &Ctx, link: &GroupLink) -> anyhow::Result<Net> {
    throwaway_net(ctx, group_relay(link)).await
}

/// An endpoint for a visitor of a named site, who may be a machine of the group.
pub(crate) async fn visitor_net(ctx: &Ctx, link: &NameLink) -> anyhow::Result<Net> {
    let relay = link
        .keepers
        .iter()
        .find_map(|p| p.relay.as_ref().map(|r| r.as_str().to_owned()));
    throwaway_net(ctx, relay).await
}

async fn throwaway_net(ctx: &Ctx, group_relay: Option<String>) -> anyhow::Result<Net> {
    let key = config::fresh_key()?;
    let relay = match (&ctx.global.relay, group_relay) {
        (None, Some(url)) => {
            let url: RelayUrl = url
                .parse()
                .map_err(|_| fail(exit::USAGE, "the group link names an invalid relay"))?;
            RelayChoice::Custom(vec![url])
        }
        _ => ctx.relay_choice()?,
    };
    serve::bind_online(ctx, key, relay, ctx.global.relay_only).await
}

fn service_link(link: &GroupLink, host: EndpointId, relay: &str) -> anyhow::Result<ServiceLink> {
    Ok(ServiceLink {
        host,
        relay: BoundedString::try_from(relay)
            .map_err(|_| fail(exit::USAGE, "relay URL too long"))?,
        secret: link.admin_secret(),
    })
}

/// Asks one machine for its roster; `None` when it does not answer with a valid one.
async fn ask(net: &Net, link: &GroupLink, target: &ServiceLink) -> Option<SignedRoster> {
    let reply = tokio::time::timeout(
        group_time(ASK_TIMEOUT),
        serve::admin(net, target, "GET", "/roster", None),
    );
    let (status, value) = reply.await.ok()?.ok()?;
    if status != 200 {
        return None;
    }
    let bytes = serve::unhex(value["roster"].as_str()?)?;
    let signed: SignedRoster = nuee_proto::decode_with_limit(&bytes, MAX_SIGNED_ROSTER).ok()?;
    signed.open(&link.group).ok()?;
    Some(signed)
}

/// The keeper that is coordinating now: only a coordinating keeper answers, and if a brief overlap
/// has two of them the first in the roster's order is the one to use. `skip` is this machine.
async fn coordinator(
    net: &Net,
    link: &GroupLink,
    roster: &Roster,
    skip: Option<EndpointId>,
) -> anyhow::Result<Option<EndpointId>> {
    let relay = group_relay(link).unwrap_or_default();
    let mut asks = Vec::new();
    for keeper in roster.keepers().into_iter().filter(|k| Some(k.id) != skip) {
        let target = service_link(link, keeper.id, &relay)?;
        asks.push(async move { ask(net, link, &target).await.map(|_| keeper.id) });
    }
    let answers = futures_util::future::join_all(asks).await;
    Ok(answers.into_iter().flatten().next())
}

/// The newest roster among this machine's copy and the machines that answer. Keeps it on disk.
async fn newest_roster(
    net: &Net,
    link: &GroupLink,
    ctx: &Ctx,
) -> anyhow::Result<Option<(SignedRoster, Roster)>> {
    let mut best = load_roster(ctx, &link.group)?;
    let relay = group_relay(link).unwrap_or_default();
    let mut targets: Vec<EndpointId> = link.bootstrap.iter().map(|p| p.id).collect();
    if let Some((_, roster)) = &best {
        targets.extend(roster.keepers().iter().map(|k| k.id));
    }
    targets.sort_by_key(|id| *id.as_bytes());
    targets.dedup();
    let me = ctx.secret()?.public();
    let mut changed = false;
    for id in targets.into_iter().filter(|id| *id != me) {
        let Some(signed) = ask(net, link, &service_link(link, id, &relay)?).await else {
            continue;
        };
        let roster = signed.open(&link.group)?;
        if best.as_ref().is_none_or(|(_, b)| roster.replaces(b)) {
            best = Some((signed, roster));
            changed = true;
        }
    }
    if changed && let Some((signed, _)) = &best {
        save_roster(ctx, &link.group, signed)?;
    }
    Ok(best)
}

async fn create(name: &str, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let group_name = group_name(name)?;
    let seed = config::fresh_key()?.to_bytes();
    let key = SigningKey::derive(&seed, KEY_GROUP);
    let group = key.id();
    let node = ctx.node_key()?;
    let me = node.public();
    let net = ctx.online_net().await?;
    let relay = Ctx::relay_string(&net);
    let roster = Roster {
        version: PROTO_VERSION,
        group,
        name: group_name,
        revision: 1,
        members: vec![Member {
            id: me,
            key: node.key_id(),
            name: machine_name("first keeper")?,
            worker: true,
            store: false,
            keeper_rank: Some(0),
        }]
        .try_into()
        .map_err(|_| anyhow::anyhow!("one member fits"))?,
    };
    let signed = roster.sign(&key)?;
    write_in_private_dir(
        &key_path(ctx, &group)?,
        &[&[GROUP_KEY_VERSION][..], &seed].concat(),
    )?;
    save_roster(ctx, &group, &signed)?;
    let link = Link::Group(GroupLink {
        group,
        secret: nuee_proto::new_secret16()?,
        bootstrap: vec![provider(me, &relay)?]
            .try_into()
            .map_err(|_| anyhow::anyhow!("one provider fits"))?,
    });
    ctx.ui.show_link(
        "group",
        &link.to_url(&ctx.global.web_base),
        Some(group.as_bytes()),
        None,
    )?;
    ctx.ui.note(&format!(
        "group {name} created; keep its key safe: {}",
        key_path(ctx, &group)?.display()
    ));
    Ok(ExitCode::SUCCESS)
}

fn provider(id: EndpointId, relay: &str) -> anyhow::Result<Provider> {
    Ok(Provider {
        id,
        relay: if relay.is_empty() {
            None
        } else {
            Some(
                BoundedString::try_from(relay)
                    .map_err(|_| fail(exit::USAGE, "relay URL too long"))?,
            )
        },
    })
}

/// Applies `change` to the next revision of the roster, tells the coordinating keeper, and
/// keeps the result unless that keeper refused it.
async fn change_roster(
    link: &GroupLink,
    ctx: &Ctx,
    change: impl FnOnce(&mut Vec<Member>) -> anyhow::Result<()>,
) -> anyhow::Result<Roster> {
    propose_roster(link, ctx, change).await?.keep()
}

/// A roster the group took, written next to the current one of this machine.
struct Proposed {
    roster: Roster,
    staged: PathBuf,
    path: PathBuf,
}

impl Proposed {
    fn keep(self) -> anyhow::Result<Roster> {
        std::fs::rename(&self.staged, &self.path)
            .with_context(|| format!("writing {}", self.path.display()))?;
        Ok(self.roster)
    }
}

/// The part of [`change_roster`] that can fail: after an error the roster is what it was, here
/// and on the coordinating keeper.
async fn propose_roster(
    link: &GroupLink,
    ctx: &Ctx,
    change: impl FnOnce(&mut Vec<Member>) -> anyhow::Result<()>,
) -> anyhow::Result<Proposed> {
    let key = owner_key(ctx, &link.group)?;
    let (_, current) = load_roster(ctx, &link.group)?
        .ok_or_else(|| fail(exit::ERROR, "this machine has no copy of the roster"))?;
    let mut members = current.members.clone().into_inner();
    change(&mut members)?;
    let next = Roster {
        revision: current.revision + 1,
        members: BoundedVec::try_from(members)
            .map_err(|_| fail(exit::USAGE, "the group is full"))?,
        ..current.clone()
    };
    let signed = next
        .sign(&key)
        .map_err(|e| fail(exit::USAGE, e.to_string()))?;

    let net = control_net(ctx, link).await?;
    let leader = coordinator(&net, link, &current, None)
        .await?
        .unwrap_or_else(|| current.keepers()[0].id);
    let target = service_link(link, leader, &group_relay(link).unwrap_or_default())?;
    let bytes = nuee_proto::encode(&signed)?;
    let body = json!({ "roster": serve::hex(&bytes) });
    // On the disk before the group hears of it: only a rename is left for later.
    let path = roster_path(ctx, &link.group)?;
    let staged = path.with_extension("next");
    write_in_private_dir(&staged, &bytes)?;
    let reply = tokio::time::timeout(
        group_time(ASK_TIMEOUT),
        serve::admin(&net, &target, "POST", "/roster", Some(&body)),
    )
    .await;
    match reply {
        Ok(Ok((200, _))) => {}
        Ok(Ok((status, value))) => {
            remove_quietly(&staged);
            return Err(fail(
                exit::REFUSED,
                format!(
                    "the coordinating keeper refused ({status}): {}",
                    value["error"].as_str().unwrap_or("no reason given")
                ),
            ));
        }
        _ => ctx.ui.note(
            "the coordinating keeper did not answer; machines will get this roster from this one",
        ),
    }
    Ok(Proposed {
        roster: next,
        staged,
        path,
    })
}

fn remove_quietly(path: &std::path::Path) {
    if let Err(e) = std::fs::remove_file(path) {
        tracing::debug!("cannot remove {}: {e}", path.display());
    }
}

async fn invite(
    link_text: &str,
    id: &str,
    name: &str,
    keeper: bool,
    ctx: &Ctx,
) -> anyhow::Result<ExitCode> {
    let name = machine_name(name)?;
    let mut link = parse_link(link_text)?;
    let (id, key) = parse_machine(id)?;
    let key = key.ok_or_else(|| {
        fail(
            exit::USAGE,
            "give the full machine id that `nuee id` prints (<id>.<signing key>)",
        )
    })?;
    let roster = change_roster(&link, ctx, |members| {
        add_member(members, id, key, name, keeper)
    })
    .await?;
    ctx.ui.emit(
        "invited",
        json!({ "id": id.to_string(), "revision": roster.revision, "keeper": keeper }),
    );
    if keeper {
        // A longer list of machines to try makes the link survive the loss of one.
        let relay = group_relay(&link).unwrap_or_default();
        if link.bootstrap.push(provider(id, &relay)?).is_ok() {
            ctx.ui.say("this link now also lists the new keeper:");
            ctx.ui.show_link(
                "group",
                &Link::Group(link.clone()).to_url(&ctx.global.web_base),
                Some(link.group.as_bytes()),
                None,
            )?;
        }
    }
    ctx.ui.say(&format!(
        "{id} is in the group (roster revision {})",
        roster.revision
    ));
    Ok(ExitCode::SUCCESS)
}

/// A machine that works, and coordinates after the keepers already there when `keeper`.
fn add_member(
    members: &mut Vec<Member>,
    id: EndpointId,
    key: KeyId,
    name: BoundedString<64>,
    keeper: bool,
) -> anyhow::Result<()> {
    if members.iter().any(|m| m.id == id) {
        return Err(fail(exit::USAGE, "this machine is already in the group"));
    }
    let next_rank = members
        .iter()
        .filter_map(|m| m.keeper_rank)
        .max()
        .map(|r| r + 1);
    members.push(Member {
        id,
        key,
        name,
        worker: true,
        store: false,
        keeper_rank: keeper.then(|| next_rank.unwrap_or(0)),
    });
    Ok(())
}

/// The files of `host`, written before the group hears of the server.
struct ServerFiles {
    written: Vec<PathBuf>,
    /// The output folder, when `host` made it.
    made: Option<PathBuf>,
}

impl ServerFiles {
    fn write(out: &std::path::Path, files: &[(&str, String)]) -> anyhow::Result<Self> {
        let mut done = Self {
            written: Vec::new(),
            made: (!out.exists()).then(|| out.to_path_buf()),
        };
        let mut write = || {
            nuee_store::ensure_private_dir(out).map_err(crate::store_failure)?;
            for (file, text) in files {
                let path = out.join(file);
                done.written.push(path.clone());
                serve::write_private(&path, text.as_bytes())?;
            }
            anyhow::Ok(())
        };
        match write() {
            Ok(()) => Ok(done),
            Err(e) => {
                done.undo();
                Err(e)
            }
        }
    }

    /// The group did not take the server: its key opens nothing.
    fn undo(&self) {
        for path in &self.written {
            remove_quietly(path);
            // What `write_private` leaves when it stops half way.
            remove_quietly(&path.with_extension("tmp"));
        }
        if let Some(dir) = &self.made
            && let Err(e) = std::fs::remove_dir(dir)
        {
            tracing::debug!("cannot remove {}: {e}", dir.display());
        }
    }
}

/// A new keeper with a key made here, and the files that start it on a server.
async fn host(
    link_text: &str,
    name: &str,
    out: &std::path::Path,
    ctx: &Ctx,
) -> anyhow::Result<ExitCode> {
    let name = machine_name(name)?;
    let mut link = parse_link(link_text)?;
    if out.read_dir().is_ok_and(|mut d| d.next().is_some()) {
        return Err(fail(
            exit::USAGE,
            format!(
                "{} is not empty; name another folder with -o",
                out.display()
            ),
        ));
    }
    // Everything that can fail comes before the group takes the new roster: a keeper on the
    // roster whose key was never written could not be started by anyone.
    owner_key(ctx, &link.group)?;
    let key = config::fresh_key()?;
    let id = key.public();
    let key_id = NodeKey::new(key.clone()).key_id();
    let current = link.clone();
    let relay = group_relay(&link).unwrap_or_default();
    if link.bootstrap.push(provider(id, &relay)?).is_err() {
        ctx.ui.note(
            "the link already lists as many keepers as it can; the server is not one of them",
        );
    }
    let url = Link::Group(link.clone()).to_url(&ctx.global.web_base);
    let script = super::server_files::install_script(
        &url,
        &key.to_bytes(),
        env!("CARGO_PKG_VERSION"),
        name.as_str(),
    );
    let files = [
        ("install.sh", script.clone()),
        ("cloud-init.yaml", super::server_files::cloud_init(&script)),
        (
            "README.txt",
            super::server_files::readme(name.as_str(), &id.to_string()),
        ),
    ];
    let written = ServerFiles::write(out, &files)?;
    let proposed = propose_roster(&current, ctx, |members| {
        add_member(members, id, key_id, name.clone(), true)
    })
    .await;
    let roster = match proposed {
        Ok(p) => p.keep()?,
        Err(e) => {
            written.undo();
            return Err(e);
        }
    };
    ctx.ui.emit(
        "host",
        json!({
            "id": id.to_string(),
            "name": name.as_str(),
            "revision": roster.revision,
            "link": url,
            "out": out.display().to_string(),
        }),
    );
    if !ctx.ui.is_json() {
        ctx.ui.say(&format!(
            "{id} ({name}) is a keeper of the group (roster revision {})",
            roster.revision
        ));
        ctx.ui.say(&format!(
            "to start it, paste {} as the user data of a new Linux server, or run {} as root on one",
            out.join("cloud-init.yaml").display(),
            out.join("install.sh").display()
        ));
        ctx.ui.note(
            "both files hold the server's key: keep them secret and delete them once it runs",
        );
        ctx.ui.say("the group's link now also lists the server:");
        ctx.ui
            .show_link("group", &url, Some(link.group.as_bytes()), None)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Adds a member that does no work and can only submit jobs, and prints its key once.
async fn ci_key(link_text: &str, name: &str, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let name = machine_name(name)?;
    let link = parse_link(link_text)?;
    let key = config::fresh_key()?;
    let id = key.public();
    let key_id = NodeKey::new(key.clone()).key_id();
    let roster = change_roster(&link, ctx, |members| {
        members.push(Member {
            id,
            key: key_id,
            name,
            worker: false,
            store: false,
            keeper_rank: None,
        });
        Ok(())
    })
    .await?;
    let secret = serve::hex(&key.to_bytes());
    ctx.ui.emit(
        "ci_key",
        json!({ "id": id.to_string(), "key": secret, "revision": roster.revision }),
    );
    if !ctx.ui.is_json() {
        ctx.ui.say(&secret);
        ctx.ui.note(&format!(
            "this key is shown once: store it as the CI secret NUEE_KEY. It can only submit jobs; `nuee group remove <link> {id}` revokes it"
        ));
    }
    Ok(ExitCode::SUCCESS)
}

async fn remove(link_text: &str, id: &str, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let link = parse_link(link_text)?;
    let id = parse_id(id)?;
    let roster = change_roster(&link, ctx, |members| {
        let before = members.len();
        members.retain(|m| m.id != id);
        if members.len() == before {
            return Err(fail(exit::USAGE, "this machine is not in the group"));
        }
        Ok(())
    })
    .await?;
    ctx.ui.emit(
        "removed",
        json!({ "id": id.to_string(), "revision": roster.revision }),
    );
    ctx.ui.say(&format!(
        "{id} left the group (roster revision {})",
        roster.revision
    ));
    Ok(ExitCode::SUCCESS)
}

async fn handoff(link_text: &str, id: &str, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let link = parse_link(link_text)?;
    let id = parse_id(id)?;
    let roster = change_roster(&link, ctx, |members| {
        let target = members
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| fail(exit::USAGE, "this machine is not in the group"))?;
        if !target.worker {
            return Err(fail(
                exit::USAGE,
                "this member only submits jobs (a CI key): it cannot coordinate",
            ));
        }
        target.keeper_rank = None;
        let mut others: Vec<u16> = members.iter().filter_map(|m| m.keeper_rank).collect();
        others.sort_unstable();
        for m in members.iter_mut() {
            if let Some(rank) = m.keeper_rank {
                let place = others.binary_search(&rank).unwrap_or(others.len());
                m.keeper_rank = Some(u16::try_from(place + 1).unwrap_or(u16::MAX));
            }
        }
        if let Some(target) = members.iter_mut().find(|m| m.id == id) {
            target.keeper_rank = Some(0);
        }
        Ok(())
    })
    .await?;
    ctx.ui.emit(
        "handoff",
        json!({ "id": id.to_string(), "revision": roster.revision }),
    );
    ctx.ui.say(&format!("{id} now coordinates the group"));
    Ok(ExitCode::SUCCESS)
}

fn describe(m: &Member) -> Value {
    json!({
        "id": m.id.to_string(),
        "name": m.name.as_str(),
        "keeper_rank": m.keeper_rank,
        "worker": m.worker,
    })
}

/// How often `group status --watch` looks again.
const WATCH_EVERY: Duration = Duration::from_secs(5);

async fn status(link_text: &str, watch: bool, check: bool, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let link = parse_link(link_text)?;
    let net = control_net(ctx, &link).await?;
    loop {
        let shown = show_status(&net, &link, watch, ctx).await;
        if !watch {
            return match shown? {
                false if check => Err(fail(exit::NETWORK, "no keeper coordinates the group")),
                _ => Ok(ExitCode::SUCCESS),
            };
        }
        if let Err(e) = shown {
            ctx.ui.note(&format!("{e:#}; looking again"));
        }
        tokio::select! {
            () = tokio::time::sleep(WATCH_EVERY) => {}
            () = crate::ctrl_c() => return Ok(ExitCode::SUCCESS),
        }
    }
}

/// Prints the group once; whether a keeper coordinates it.
async fn show_status(net: &Net, link: &GroupLink, watch: bool, ctx: &Ctx) -> anyhow::Result<bool> {
    let (_, roster) = newest_roster(net, link, ctx)
        .await?
        .ok_or_else(|| fail(exit::NETWORK, "no machine of the group answered"))?;
    let leader = coordinator(net, link, &roster, None).await?;
    let overview = match leader {
        Some(id) => {
            let target = service_link(link, id, &group_relay(link).unwrap_or_default())?;
            let asked = tokio::time::timeout(
                group_time(ASK_TIMEOUT),
                serve::admin(net, &target, "GET", "/overview", None),
            );
            match asked.await {
                Ok(Ok((200, v))) => Some(v),
                // A keeper from before 0.8 has no overview: the roster is all there is.
                _ => None,
            }
        }
        None => None,
    };
    let members: Vec<Value> = roster
        .members
        .iter()
        .map(|m| {
            let mut v = describe(m);
            let seen = overview.as_ref().and_then(|o| {
                o["members"]
                    .as_array()?
                    .iter()
                    .find(|x| x["id"] == v["id"])
                    .cloned()
            });
            if let (Some(seen), Some(out)) = (seen, v.as_object_mut()) {
                for key in ["role", "online", "slots", "working", "done"] {
                    out.insert(key.to_owned(), seen[key].clone());
                }
            }
            v
        })
        .collect();
    let field = |key: &str| overview.as_ref().map(|o| o[key].clone());
    ctx.ui.emit(
        "group",
        json!({
            "group": link.group.to_string(),
            "name": roster.name.as_str(),
            "revision": roster.revision,
            "members": members,
            "coordinator": leader.map(|id| id.to_string()),
            "jobs": field("jobs"),
            "running": field("running"),
            "files": field("files"),
            "sites": field("sites"),
        }),
    );
    if !ctx.ui.is_json() {
        if watch && std::io::stderr().is_terminal() {
            // Each refresh replaces the last one on screen.
            eprint!("\x1b[2J\x1b[H");
        }
        for line in status_lines(&roster, link, leader, overview.as_ref()) {
            // A roster written by an older version can hold any name.
            ctx.ui.say(&crate::ui::clean(&line));
        }
    }
    Ok(leader.is_some())
}

/// The human view of `group status`.
fn status_lines(
    roster: &Roster,
    link: &GroupLink,
    leader: Option<EndpointId>,
    overview: Option<&Value>,
) -> Vec<String> {
    let mut lines = vec![format!(
        "{} · roster revision {} · fingerprint {}",
        roster.name,
        roster.revision,
        nuee_proto::fingerprint_string(link.group.as_bytes())
    )];
    let seen = |id: &EndpointId| {
        overview.and_then(|o| {
            o["members"]
                .as_array()?
                .iter()
                .find(|m| m["id"].as_str() == Some(id.to_string().as_str()))
        })
    };
    let workers = roster.members.iter().filter(|m| m.worker).count();
    let on_line = roster
        .members
        .iter()
        .filter(|m| seen(&m.id).is_some_and(|v| v["online"] == true))
        .count();
    lines.push(match (leader, overview) {
        (None, _) => {
            "no keeper coordinates the group: start `nuee group up` on a keeper".to_owned()
        }
        (Some(_), None) => "a keeper coordinates the group (it is too old to say more)".to_owned(),
        (Some(_), Some(o)) => {
            let sites: Vec<&str> = o["sites"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["name"].as_str())
                .collect();
            let mut line = format!(
                "{on_line} of {workers} machines on line · {} running · {} kept",
                plural(o["running"].as_u64().unwrap_or(0), "job"),
                plural(o["files"].as_u64().unwrap_or(0), "file"),
            );
            if !sites.is_empty() {
                line.push_str(&format!(" · sites: {}", sites.join(", ")));
            }
            line
        }
    });
    lines.push(String::new());
    for m in roster.members.iter() {
        let v = seen(&m.id);
        let role = v
            .and_then(|v| v["role"].as_str())
            .unwrap_or(match m.keeper_rank {
                Some(_) if Some(m.id) == leader => "coordinates",
                Some(_) => "keeper",
                None if m.worker => "member",
                None => "submits",
            });
        let dot = match v.map(|v| &v["online"]) {
            Some(Value::Bool(true)) => "●",
            Some(Value::Bool(false)) => "○",
            _ => " ",
        };
        let mut what = Vec::new();
        if let Some(v) = v {
            if v["online"] == false {
                what.push("off line".to_owned());
            }
            if let Some(n) = v["slots"].as_u64() {
                what.push(plural(n, "slot"));
            }
            if let Some(n) = v["working"].as_u64().filter(|n| *n > 0) {
                what.push(format!("working on {n}"));
            }
            if let Some(n) = v["done"].as_u64().filter(|n| *n > 0) {
                what.push(format!("{n} done"));
            }
        }
        lines.push(
            format!(
                "{dot} {:<16} {role:<12} {}  {}",
                m.name.as_str(),
                m.id.fmt_short(),
                what.join(", ")
            )
            .trim_end()
            .to_owned(),
        );
    }
    let jobs = overview
        .and_then(|o| o["jobs"].as_array())
        .filter(|j| !j.is_empty());
    if let Some(jobs) = jobs {
        lines.push(String::new());
        lines.push("jobs, newest first:".to_owned());
        for j in jobs {
            let failed = j["failed"].as_u64().unwrap_or(0);
            lines.push(format!(
                "  #{:<5} {:<24} {:<8} {}/{} tasks{}",
                j["job"],
                j["name"].as_str().unwrap_or_default(),
                j["state"].as_str().unwrap_or_default(),
                j["done"],
                j["tasks"],
                if failed > 0 {
                    format!(", {failed} failed")
                } else {
                    String::new()
                }
            ));
        }
    }
    lines
}

fn plural(n: u64, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Returns once a roster newer than `revision` has been kept, or the coordinator stays silent.
async fn roster_changed(
    net: &Net,
    link: &GroupLink,
    leader: &ServiceLink,
    revision: u64,
    ctx: &Ctx,
) {
    let mut silent = 0;
    loop {
        tokio::time::sleep(group_time(POLL)).await;
        let Some(signed) = ask(net, link, leader).await else {
            silent += 1;
            if silent == SILENT_POLLS {
                return;
            }
            continue;
        };
        silent = 0;
        let Ok(roster) = signed.open(&link.group) else {
            continue;
        };
        if roster.revision > revision {
            if let Err(e) = save_roster(ctx, &link.group, &signed) {
                tracing::warn!("cannot keep the new roster: {e:#}");
            }
            return;
        }
    }
}

fn anchor_args(up: &UpArgs) -> serve::Args {
    serve::Args {
        anchor: true,
        admin_secret_file: None,
        relay_hostname: None,
        acme_contact: None,
        relay_dev: false,
        relay_bind: std::net::SocketAddr::from(([127, 0, 0, 1], 3340)),
        relay_token_file: None,
        relay_max_conns: None,
        relay_rate: None,
        store: None,
        gateway: up.gateway,
        gateway_scripts: false,
        allow: Vec::new(),
        allow_file: None,
        approve: false,
        local_slots: up.slots.unwrap_or_else(crate::default_slots),
    }
}

fn join_args(up: &UpArgs, link: String) -> super::join::Args {
    super::join::Args {
        link,
        slots: up.slots,
        gpu: false,
        allow_exec: up.allow_exec.clone(),
        exec_approvals: up.exec_approvals.clone(),
        exec_network: up.exec_network,
        exec_read: up.exec_read.clone(),
        git_token_file: up.git_token_file.clone(),
        exec_mirror: up.exec_mirror.clone(),
        store: None,
        llm: None,
        repo_rules: Vec::new(),
    }
}

/// The standing shard rules asked for on the command line.
fn repo_rules(up: &UpArgs) -> anyhow::Result<Vec<RepoRule>> {
    let Some(repo) = &up.allow_repo else {
        return Ok(Vec::new());
    };
    up.allow_command
        .iter()
        .map(|c| {
            RepoRule::new(repo, c).map_err(|e| fail(exit::USAGE, format!("--allow-repo: {e}")))
        })
        .collect()
}

/// Waits, or returns `true` when the user pressed Ctrl-C meanwhile.
async fn pause(ctx: &Ctx) -> bool {
    ctx.close_nets().await;
    tokio::select! {
        () = tokio::time::sleep(group_time(RETRY)) => false,
        () = crate::ctrl_c() => true,
    }
}

async fn up(args: UpArgs, ctx: &Ctx) -> anyhow::Result<ExitCode> {
    let link = parse_link(&args.link)?;
    let me = ctx.secret()?.public();
    let relay = group_relay(&link).unwrap_or_default();
    let rules = repo_rules(&args)?;
    let joining = |url: String| super::join::Args {
        repo_rules: rules.clone(),
        ..join_args(&args, url)
    };
    let native = if rules.is_empty() {
        None
    } else {
        super::join::native_runner(&joining(String::new()), &[], ctx)?
    };
    let mut held_back = false;
    ctx.ui.say(&format!(
        "group fingerprint {}  (compare with the group's other machines)",
        nuee_proto::fingerprint_string(link.group.as_bytes())
    ));
    loop {
        let net = match control_net(ctx, &link).await {
            Ok(net) => net,
            Err(e) if crate::code_of(&e) == exit::NETWORK => {
                ctx.ui.note(&format!("{e:#}; trying again"));
                if pause(ctx).await {
                    return Ok(ExitCode::SUCCESS);
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        let Some((signed, roster)) = newest_roster(&net, &link, ctx).await? else {
            ctx.ui
                .note("no machine of the group answered yet; trying again");
            if pause(ctx).await {
                return Ok(ExitCode::SUCCESS);
            }
            continue;
        };
        match roster.member(&me) {
            None => {
                return Err(fail(
                    exit::REFUSED,
                    format!(
                        "this machine is not on the group's roster; ask whoever created the group to run `nuee group invite <link> {me} --name <name>`"
                    ),
                ));
            }
            Some(m) if !m.worker => {
                return Err(fail(exit::REFUSED, "this key can only submit jobs"));
            }
            Some(_) => {}
        }
        let keepers = roster.keepers();
        let place = keepers.iter().position(|k| k.id == me);
        let mut leader = coordinator(&net, &link, &roster, Some(me)).await?;
        if let (None, Some(place)) = (leader, place.filter(|p| *p > 0)) {
            ctx.ui
                .note("no keeper is coordinating; taking over unless one before this one does");
            let wait = group_time(STAGGER).saturating_mul(u32::try_from(place).unwrap_or(u32::MAX));
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = crate::ctrl_c() => return Ok(ExitCode::SUCCESS),
            }
            leader = coordinator(&net, &link, &roster, Some(me)).await?;
        }
        let leader = match (leader, place) {
            (Some(id), _) => id,
            (None, Some(_)) => me,
            (None, None) => {
                ctx.ui.note("no keeper is coordinating yet; waiting");
                if pause(ctx).await {
                    return Ok(ExitCode::SUCCESS);
                }
                continue;
            }
        };
        if leader == me {
            net.close().await;
            ctx.close_nets().await;
            ctx.ui.say(&format!(
                "coordinating the group {}",
                crate::ui::clean(roster.name.as_str())
            ));
            let group_dir = roster_path(ctx, &link.group)?
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_default();
            let context = GroupContext {
                id: link.group,
                swarm_secret: link.swarm_secret(),
                admin_secret: link.admin_secret(),
                public_secret: link.public_secret(),
                roster: signed,
                roster_path: roster_path(ctx, &link.group)?,
                dir: group_dir.join("anchor"),
                relay: relay.parse().ok(),
                native: native.clone(),
                before: keepers
                    .iter()
                    .take_while(|k| k.id != me)
                    .map(|k| service_link(&link, k.id, &relay))
                    .collect::<anyhow::Result<_>>()?,
            };
            match serve::run_anchor(anchor_args(&args), ctx, Some(context)).await? {
                AnchorEnd::Stopped => return Ok(ExitCode::SUCCESS),
                AnchorEnd::HandedOff => {
                    ctx.close_nets().await;
                    continue;
                }
            }
        }

        if !may_start(&args.only_when) {
            if !held_back {
                ctx.ui.note("waiting for the conditions of --only-when");
                held_back = true;
            }
            if pause(ctx).await {
                return Ok(ExitCode::SUCCESS);
            }
            continue;
        }
        held_back = false;

        let Some(leader_key) = roster.member(&leader).map(|m| m.key) else {
            ctx.ui
                .note("the coordinating keeper is not in the roster; waiting");
            if pause(ctx).await {
                return Ok(ExitCode::SUCCESS);
            }
            continue;
        };
        let job = Link::Job(JobLink {
            coordinator: leader,
            key: leader_key,
            relay: BoundedString::try_from(relay.as_str())
                .map_err(|_| fail(exit::USAGE, "relay URL too long"))?,
            secret: link.swarm_secret(),
        })
        .to_url(&ctx.global.web_base);
        let target = service_link(&link, leader, &relay)?;
        let joined = super::join::run(joining(job), ctx);
        let changed = roster_changed(&net, &link, &target, roster.revision, ctx);
        let copies_dir = roster_path(ctx, &link.group)?
            .parent()
            .map(|d| d.join("anchor"))
            .unwrap_or_default();
        let copies = async {
            if place.is_some() {
                serve::keep_copies(&net, &target, &copies_dir, ctx).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(joined);
        tokio::pin!(changed);
        tokio::pin!(copies);
        tokio::select! {
            result = &mut joined => match result {
                Ok(_) => {}
                Err(e) if [exit::NETWORK, exit::ENDED].contains(&crate::code_of(&e)) => {
                    ctx.ui.note(&format!("{e:#}; trying again"));
                }
                Err(e) => return Err(e),
            },
            () = &mut changed => ctx.ui.note("the group's coordinator or roster changed"),
            () = &mut copies => {}
            () = mains_lost(&args.only_when) => ctx.ui.note("unplugged: leaving until --only-when holds"),
            () = crate::ctrl_c() => return Ok(ExitCode::SUCCESS),
        }
        if pause(ctx).await {
            return Ok(ExitCode::SUCCESS);
        }
    }
}
