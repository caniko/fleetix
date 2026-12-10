use crate::fsutil::atomic_write;
use crate::pkl_to_nix;
use crate::topology;
use crate::validate;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use pklx::pklr::EvalOptions;

#[cfg(feature = "mcp-server")]
mod mcp_serve;

pub const EXIT_EVALUATION: u8 = 1;
pub const EXIT_VALIDATION: u8 = 2;
pub const EXIT_IO: u8 = 3;
pub const EXIT_NOT_FOUND: u8 = 4;
pub const EXIT_BUILD_TRAIN: u8 = 5;

#[derive(Debug)]
pub struct CliError {
    pub code: u8,
    pub report: miette::Report,
}

impl CliError {
    fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            report: miette::miette!("{}", message.into()),
        }
    }
}

impl From<miette::Report> for CliError {
    fn from(report: miette::Report) -> Self {
        Self {
            code: EXIT_EVALUATION,
            report,
        }
    }
}

#[derive(Debug, Clone, Args, Default)]
pub struct EvaluatorArgs {
    /// HTTP URL rewrite rules in `source_prefix=target_prefix` format.
    #[arg(long = "http-rewrite")]
    pub http_rewrite: Vec<String>,
    /// HTTP proxy URL.
    #[arg(long = "http-proxy")]
    pub http_proxy: Option<String>,
}

fn build_options(args: &EvaluatorArgs) -> miette::Result<EvalOptions> {
    pkl_to_nix::options_with_http(args.http_rewrite.clone(), args.http_proxy.as_deref())
}

async fn eval_pkl_for_nix(path: &Path, options: EvalOptions) -> miette::Result<String> {
    pkl_to_nix::render(path, options).await
}

#[derive(Debug, Parser)]
#[command(name = "fleetix", about = "Fleet topology toolkit")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Shared dependency-aware native construction and coordinator recovery.
    #[cfg(all(unix, feature = "build-train-cli"))]
    #[command(subcommand)]
    BuildTrain(crate::build_train::cli::TrainCommand),
    /// Reconcile managed MCP entries into harness configuration files.
    Mcp {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        state: PathBuf,
        /// Inspect changes without writing configuration or state.
        #[arg(long)]
        dry_run: bool,
    },
    /// Serve an explicitly selected topology snapshot over MCP stdio.
    #[cfg(feature = "mcp-server")]
    McpServe {
        /// Topology Pkl file to serve (required unless --supply-only is set).
        #[arg(required_unless_present = "supply_only")]
        path: Option<PathBuf>,
        /// Serve only the supply tools, omitting topology and host tools
        /// (requires --supply-root and --supply-inventory).
        #[arg(
            long,
            requires_all = ["supply_root", "supply_inventory"],
            conflicts_with = "path"
        )]
        supply_only: bool,
        /// Workspace root observed by the supply tools (with --supply-inventory).
        #[arg(long)]
        supply_root: Option<PathBuf>,
        /// Inventory JSON observed by the supply tools (with --supply-root).
        #[arg(long)]
        supply_inventory: Option<PathBuf>,
        /// Producer facts merged into every supply observation (repeatable).
        #[arg(long)]
        supply_facts: Vec<PathBuf>,
        /// Landing command `fleetix_supply_land` runs with the work-item file
        /// path (requires --supply-root and --supply-inventory).
        #[arg(
            long,
            value_name = "PROGRAM",
            requires_all = ["supply_root", "supply_inventory"]
        )]
        supply_land: Option<PathBuf>,
        /// Extra argument passed to --supply-land before the work-item file
        /// (repeatable).
        #[arg(
            long = "supply-land-arg",
            value_name = "ARG",
            requires = "supply_land",
            allow_hyphen_values = true
        )]
        supply_land_arg: Vec<String>,
        #[command(flatten)]
        evaluator: EvaluatorArgs,
    },
    /// Validate a topology file for cross-reference invariants.
    Validate {
        path: PathBuf,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
        #[command(flatten)]
        evaluator: EvaluatorArgs,
    },
    /// Show a fleet overview or one host.
    Show {
        path: PathBuf,
        #[arg(short, long)]
        host: Option<String>,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
        #[command(flatten)]
        evaluator: EvaluatorArgs,
    },
    /// List links with derived values.
    Links {
        path: PathBuf,
        #[arg(short, long)]
        name: Option<String>,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
        #[command(flatten)]
        evaluator: EvaluatorArgs,
    },
    /// Evaluate a topology and print Nix.
    Eval {
        path: PathBuf,
        #[command(flatten)]
        evaluator: EvaluatorArgs,
    },
    /// Validate and atomically export a topology sidecar.
    Export {
        path: PathBuf,
        output: PathBuf,
        #[command(flatten)]
        evaluator: EvaluatorArgs,
    },
    /// Convert any Pkl value to an importable Nix expression.
    PklToNix {
        path: PathBuf,
        output: PathBuf,
        /// Reevaluate instead of reading or writing the persistent render cache.
        #[arg(long)]
        no_cache: bool,
        #[command(flatten)]
        evaluator: EvaluatorArgs,
    },
    /// Observe trust stores against the declared topology trust.
    #[command(subcommand)]
    Trust(TrustCommand),
    /// Query merged supply facts (see SUPPLY.md).
    #[command(subcommand)]
    Supply(SupplyCommand),
    /// Validate and bootstrap Google OAuth client credentials.
    #[command(subcommand)]
    Oauth(OauthCommand),
    /// Inspect and safely auto-heal generic attended-operation spools.
    #[command(subcommand)]
    Ops(OpsCommand),
}

#[derive(Debug, Subcommand)]
pub enum OpsCommand {
    /// Summarize queue depths, oldest ages, and malformed entries in a spool.
    Inspect {
        /// Spool root directory (defaults to the operator's ops spool).
        #[arg(long)]
        spool: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
    /// Safely heal provably safe spool residue (interrupted drops) without touching live or mutating work.
    Heal {
        /// Spool root directory (defaults to the operator's ops spool).
        #[arg(long)]
        spool: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
}

#[derive(Debug, Subcommand)]
pub enum OauthCommand {
    /// Google OAuth client JSON validation and GCP Drive project bootstrap.
    #[command(subcommand)]
    GoogleClient(GoogleClientCommand),
}

#[derive(Debug, Subcommand)]
pub enum GoogleClientCommand {
    /// Validate a Google OAuth client JSON file without printing its secret.
    Validate {
        path: PathBuf,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
    /// Bootstrap a Google Cloud project and enable Drive APIs through gcloud.
    Bootstrap {
        /// Target Google Cloud project ID (6-30 lowercase letters, digits, hyphens).
        #[arg(long)]
        project: String,
        /// Human-readable display name used if the project is created.
        #[arg(long)]
        name: Option<String>,
        /// Fail instead of invoking `gcloud auth login` when unauthenticated.
        #[arg(long)]
        no_login: bool,
        /// Override the `gcloud` executable path.
        #[arg(long, default_value = "gcloud")]
        gcloud: PathBuf,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
}

#[derive(Debug, Args)]
pub struct SupplyInput {
    /// Facts document, or a JSON array of documents (repeatable).
    #[arg(long, required = true)]
    pub facts: Vec<PathBuf>,
    /// Topology whose `supply` section joins runner and cache nodes.
    #[arg(long)]
    pub topology: Option<PathBuf>,
    /// Warn about documents observed more than this many days ago.
    #[arg(long)]
    pub max_age_days: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum SupplyCommand {
    /// Report usages that no upgrade path covers, and why.
    Gaps {
        #[command(flatten)]
        input: SupplyInput,
        #[arg(long, value_enum, default_value = "blocker")]
        by: GapGrouping,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
    /// Walk dependencies from a node id or a repository coordinate.
    Path {
        node: String,
        #[command(flatten)]
        input: SupplyInput,
        /// Follow edges backward: who pins a revision, who uses a runner.
        #[arg(long)]
        reverse: bool,
        #[arg(long, default_value_t = 2)]
        depth: usize,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
    /// Print the merged graph as JSON.
    Graph {
        #[command(flatten)]
        input: SupplyInput,
    },
    /// Forecast topology agent-minute budgets and rank reductions.
    Budget {
        #[command(flatten)]
        input: SupplyInput,
        /// Planned updates per month for the qualification-run forecast.
        #[arg(long, default_value_t = 1.0)]
        updates_per_month: f64,
        /// Orchestrator kind whose enrolled repositories qualify each update.
        #[arg(long, default_value = "simit-updater")]
        orchestrator: String,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
    /// Observe committed flake.lock and Cargo.lock pins from repositories.
    Observe {
        /// Workspace root holding the inventory's relative paths.
        #[arg(long)]
        root: PathBuf,
        /// Inventory JSON: [{"coordinate": "...", "relativePath": "..."}].
        #[arg(long)]
        inventory: PathBuf,
        /// Producer facts to merge with the observation (repeatable).
        #[arg(long)]
        facts: Vec<PathBuf>,
        /// Store the snapshot and print the diff against the previous one.
        #[arg(long)]
        store: bool,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
    /// List repositories that pin a producer, optionally behind a target rev.
    Consumers {
        /// Producer coordinate, renamed repository or mirror alias.
        producer: String,
        /// Target revision; consumers that do not pin it are `behind`.
        #[arg(long)]
        target: Option<String>,
        /// Read the snapshot `supply observe --store` saved for this root.
        #[arg(long, conflicts_with = "facts")]
        root: Option<PathBuf>,
        /// Facts document, or a JSON array of documents (repeatable).
        #[arg(long, required_unless_present = "root")]
        facts: Vec<PathBuf>,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
    /// Compare two stored graph documents.
    Diff {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        to: PathBuf,
        #[arg(long, value_enum, default_value = "human")]
        format: OutputFormat,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum GapGrouping {
    Blocker,
    Repo,
}

#[derive(Debug, Subcommand)]
pub enum TrustCommand {
    /// Scan a trust store and report proposals, conflicts, and skipped lines.
    Scan {
        /// Modular topology entrypoint (Topology.aggregated.pkl).
        #[arg(long)]
        topology: PathBuf,
        /// Trust store to observe (default: ~/.`ssh/known_hosts`).
        #[arg(long)]
        known_hosts: Option<PathBuf>,
        /// Observer decisions directory.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Offer existing undeclared entries on the first scan.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        review_existing: bool,
        /// Prompt for each proposal via notify-send actions.
        #[arg(long)]
        notify: bool,
        /// Sidecar to regenerate after an interactive integrate.
        #[arg(long)]
        sidecar: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// List actionable proposals only.
    Pending {
        #[arg(long)]
        topology: PathBuf,
        #[arg(long)]
        known_hosts: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        review_existing: bool,
        #[arg(long)]
        json: bool,
    },
    /// Declare an observed entry in Trust.pkl and regenerate the sidecar.
    Integrate {
        /// Proposal id (see `fleetix trust scan`).
        id: String,
        #[arg(long)]
        topology: PathBuf,
        #[arg(long)]
        known_hosts: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Sidecar to regenerate; omitted or empty disables regeneration.
        #[arg(long)]
        sidecar: Option<PathBuf>,
    },
    /// Suppress a proposal so it is never prompted again.
    Ignore {
        /// Proposal id (see `fleetix trust scan`).
        id: String,
        #[arg(long)]
        known_hosts: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Human,
    Json,
}

#[derive(Serialize)]
struct LinkView {
    name: String,
    subnet: String,
    port: u16,
    cidr: Option<String>,
    server: Option<String>,
    dial: Option<String>,
}

pub async fn run(cli: Cli) -> Result<(), CliError> {
    match cli.command {
        #[cfg(all(unix, feature = "build-train-cli"))]
        Command::BuildTrain(command) => crate::build_train::cli::run(command)
            .map_err(|error| CliError::new(EXIT_BUILD_TRAIN, error))?,
        Command::Mcp {
            manifest,
            state,
            dry_run,
        } => {
            let bytes = std::fs::read(&manifest)
                .map_err(|error| CliError::new(EXIT_IO, error.to_string()))?;
            let manifest = serde_json::from_slice(&bytes)
                .map_err(|error| CliError::new(EXIT_VALIDATION, error.to_string()))?;
            let report = crate::mcp::reconcile(&manifest, &state, dry_run)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&report)
                    .map_err(|error| CliError::new(EXIT_IO, error.to_string()))?
            );
        }
        #[cfg(feature = "mcp-server")]
        Command::McpServe {
            path,
            supply_only,
            supply_root,
            supply_inventory,
            supply_facts,
            supply_land,
            supply_land_arg,
            evaluator,
        } => {
            let land = supply_land.map(|program| mcp_serve::LandConfig {
                program,
                args: supply_land_arg,
            });
            let supply = match (supply_root, supply_inventory) {
                (Some(root), Some(inventory)) => Some(mcp_serve::SupplyConfig {
                    root,
                    inventory,
                    facts: supply_facts,
                    land,
                }),
                // clap's `requires_all` keeps `land` and `supply_only` unset here.
                (None, None) => None,
                _ => {
                    return Err(CliError::new(
                        EXIT_VALIDATION,
                        "--supply-root and --supply-inventory must be given together",
                    ));
                }
            };
            let topology = if supply_only {
                None
            } else {
                let path = path.as_deref().ok_or_else(|| {
                    CliError::new(
                        EXIT_VALIDATION,
                        "a topology path is required unless --supply-only is set",
                    )
                })?;
                Some(
                    topology::evaluate_topology_with_options(path, build_options(&evaluator)?)
                        .await?,
                )
            };
            mcp_serve::server(topology, supply)
                .map_err(|error| CliError::new(EXIT_VALIDATION, error.to_string()))?
                .serve_stdio()
                .await
                .map_err(|error| CliError::new(EXIT_IO, error.to_string()))?;
        }
        Command::Trust(subcommand) => run_trust(subcommand).await?,
        Command::Supply(subcommand) => run_supply(subcommand).await?,
        Command::Oauth(subcommand) => run_oauth(subcommand)?,
        Command::Ops(subcommand) => run_ops(subcommand)?,
        Command::Validate {
            path,
            format,
            evaluator,
        } => {
            let topology =
                topology::evaluate_topology_with_options(&path, build_options(&evaluator)?).await?;
            let report = validate(&topology);
            if format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|error| CliError::new(
                        EXIT_EVALUATION,
                        format!("serialize validation report: {error}")
                    ))?
                );
            } else {
                for issue in report.issues() {
                    match issue.severity {
                        validate::ValidationSeverity::Error => {
                            eprintln!("  ERROR: {}", issue.message);
                        }
                        validate::ValidationSeverity::Warning => {
                            eprintln!("  WARN:  {}", issue.message);
                        }
                    }
                }
                if report.is_ok() {
                    println!(
                        "Validation passed with {} warnings.",
                        report.warnings().count()
                    );
                }
            }
            if !report.is_ok() {
                return Err(CliError::new(
                    EXIT_VALIDATION,
                    format!(
                        "validation failed with {} errors and {} warnings",
                        report.errors().count(),
                        report.warnings().count()
                    ),
                ));
            }
        }
        Command::Show {
            path,
            host,
            format,
            evaluator,
        } => {
            let topology =
                topology::load_topology_with_options(&path, build_options(&evaluator)?).await?;
            if let Some(host_name) = host {
                let host_data = topology.hosts.get(&host_name).ok_or_else(|| {
                    CliError::new(EXIT_NOT_FOUND, format!("host '{host_name}' not found"))
                })?;
                if format == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(host_data).map_err(|error| CliError::new(
                            EXIT_EVALUATION,
                            format!("serialize host: {error}")
                        ))?
                    );
                } else {
                    println!(
                        "Host '{host_name}':\n  system: {}\n  deviceType: {:?}\n  lanIp: {:?}\n  links: {}\n  users: {}\n  rebuild.buildHost: {:?}",
                        host_data.system,
                        host_data.device_type,
                        host_data.network.lan_ip,
                        host_data
                            .links
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", "),
                        host_data
                            .users
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", "),
                        host_data.rebuild.build_host
                    );
                }
            } else if format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&topology).map_err(|error| CliError::new(
                        EXIT_EVALUATION,
                        format!("serialize topology: {error}")
                    ))?
                );
            } else {
                println!("Fleet topology:");
                for (name, host_data) in &topology.hosts {
                    println!(
                        "  {name:<12} system: {:<15} deviceType: {:?}",
                        host_data.system, host_data.device_type
                    );
                }
            }
        }
        Command::Links {
            path,
            name,
            format,
            evaluator,
        } => {
            let topology =
                topology::load_topology_with_options(&path, build_options(&evaluator)?).await?;
            let names: Vec<String> = if let Some(name) = name {
                if !topology.links.contains_key(&name) {
                    return Err(CliError::new(
                        EXIT_NOT_FOUND,
                        format!("link '{name}' not found"),
                    ));
                }
                vec![name]
            } else {
                topology.links.keys().cloned().collect()
            };
            let views: Vec<LinkView> = names
                .iter()
                .map(|name| {
                    let link = &topology.links[name];
                    LinkView {
                        name: name.clone(),
                        subnet: link.subnet.clone(),
                        port: link.port,
                        cidr: topology.link_cidr(name).map(str::to_owned),
                        server: topology.link_server_address(name).map(str::to_owned),
                        dial: topology.link_dial(name),
                    }
                })
                .collect();
            if format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&views).map_err(|error| CliError::new(
                        EXIT_EVALUATION,
                        format!("serialize links: {error}")
                    ))?
                );
            } else {
                println!("Links:");
                for view in views {
                    println!(
                        "  {:<15} cidr: {:<15} server: {}",
                        view.name,
                        view.cidr.as_deref().unwrap_or(""),
                        view.server.as_deref().unwrap_or("(none)")
                    );
                }
            }
        }
        Command::Eval { path, evaluator } => {
            println!(
                "{}",
                eval_pkl_for_nix(&path, build_options(&evaluator)?).await?
            );
        }
        Command::Export {
            path,
            output,
            evaluator,
        } => {
            let options = build_options(&evaluator)?;
            let topology = topology::load_topology_with_options(&path, options).await?;
            let report = validate(&topology);
            if !report.is_ok() {
                return Err(CliError::new(
                    EXIT_VALIDATION,
                    format!(
                        "refusing to export invalid topology: {} errors and {} warnings",
                        report.errors().count(),
                        report.warnings().count()
                    ),
                ));
            }
            export_topology(&path, &output, &evaluator).await?;
            println!("Wrote {}", output.display());
        }
        Command::PklToNix {
            path,
            output,
            no_cache,
            evaluator,
        } => {
            pkl_to_nix::write_with_cache(
                &path,
                &output,
                build_options(&evaluator)?,
                pkl_to_nix::CacheOptions {
                    enabled: !no_cache,
                    directory: None,
                },
            )
            .await?;
            println!("Wrote {}", output.display());
        }
    }
    Ok(())
}

fn run_ops(subcommand: OpsCommand) -> Result<(), CliError> {
    match subcommand {
        OpsCommand::Inspect { spool, format } => {
            let root = spool.unwrap_or_else(crate::ops::default_spool_dir);
            let summary = crate::ops::summarize(&root, chrono::Utc::now())
                .map_err(|error| CliError::new(EXIT_IO, format!("{error}")))?;
            if format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary).map_err(|error| {
                        CliError::new(EXIT_EVALUATION, format!("serialize spool summary: {error}"))
                    })?
                );
            } else {
                println!(
                    "Spool {}: pending={} running={} dropping={} done={} malformed={}",
                    root.display(),
                    summary.pending,
                    summary.running,
                    summary.dropping,
                    summary.done,
                    summary.malformed.len()
                );
                if let Some(age) = summary.oldest_pending_age_seconds {
                    println!("  oldest pending age: {age}s");
                }
                if let Some(age) = summary.oldest_running_age_seconds {
                    println!("  oldest running age: {age}s");
                }
                for bad in &summary.malformed {
                    eprintln!("  MALFORMED: {bad}");
                }
            }
        }
        OpsCommand::Heal { spool, format } => {
            #[derive(Serialize)]
            #[serde(rename_all = "camelCase")]
            struct OpsHealOutput {
                spool: PathBuf,
                completed_drops: Vec<String>,
                summary: crate::ops::SpoolSummary,
            }
            let root = spool.unwrap_or_else(crate::ops::default_spool_dir);
            let completed_drops = crate::ops::complete_dropping(&root)
                .map_err(|error| CliError::new(EXIT_IO, format!("{error}")))?;
            let summary = crate::ops::summarize(&root, chrono::Utc::now())
                .map_err(|error| CliError::new(EXIT_IO, format!("{error}")))?;
            let output = OpsHealOutput {
                spool: root,
                completed_drops,
                summary,
            };
            if format == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&output).map_err(|error| {
                        CliError::new(EXIT_EVALUATION, format!("serialize heal report: {error}"))
                    })?
                );
            } else {
                println!(
                    "Healed {}: completed_drops={} pending={} running={} dropping={} done={}",
                    output.spool.display(),
                    output.completed_drops.len(),
                    output.summary.pending,
                    output.summary.running,
                    output.summary.dropping,
                    output.summary.done
                );
            }
        }
    }
    Ok(())
}

async fn run_trust(subcommand: TrustCommand) -> Result<(), CliError> {
    use crate::trust::{DeclaredTrust, Observation, notify, openssh, state};

    struct ScanOutcome {
        actionable: Vec<openssh::Entry>,
        report: Observation,
    }

    fn resolve_known_hosts(path: Option<PathBuf>) -> miette::Result<PathBuf> {
        if let Some(path) = path {
            Ok(path)
        } else {
            let home = std::env::var_os("HOME")
                .ok_or_else(|| miette::miette!("HOME is unset; pass --known-hosts explicitly"))?;
            Ok(PathBuf::from(home).join(".ssh/known_hosts"))
        }
    }

    /// Re-run the scan and return the actionable (non-suppressed) proposals.
    /// When no decisions exist yet and reviewExisting is off, the current
    /// undeclared entries become the silent baseline.
    async fn actionable_proposals(
        topology_path: &Path,
        known_hosts: &Path,
        state_dir: &Path,
        review_existing: bool,
    ) -> Result<ScanOutcome, CliError> {
        let topology = topology::load_topology(topology_path)
            .await
            .map_err(CliError::from)?;
        let declared = DeclaredTrust::from_topology(&topology);
        let report = openssh::OpenSshKnownHosts
            .observe(known_hosts, &declared)
            .map_err(CliError::from)?;
        let existing = state::State::load(state_dir).map_err(CliError::from)?;

        if !review_existing && existing.is_none() {
            let mut baseline = state::State::new();
            for proposal in &report.proposals {
                baseline.suppress(&proposal.id);
            }
            baseline.save(state_dir).map_err(CliError::from)?;
            return Ok(ScanOutcome {
                actionable: Vec::new(),
                report,
            });
        }

        let actionable = report
            .proposals
            .iter()
            .filter(|entry| {
                existing
                    .as_ref()
                    .is_none_or(|state| !state.is_suppressed(&entry.id))
            })
            .cloned()
            .collect();
        Ok(ScanOutcome { actionable, report })
    }

    match subcommand {
        TrustCommand::Scan {
            topology,
            known_hosts,
            state_dir,
            review_existing,
            notify: notify_mode,
            sidecar,
            json,
        } => {
            let known_hosts = resolve_known_hosts(known_hosts)?;
            let state_dir = state_dir.unwrap_or_else(state::default_state_dir);
            let ScanOutcome {
                actionable, report, ..
            } = actionable_proposals(&topology, &known_hosts, &state_dir, review_existing).await?;

            if json {
                #[derive(serde::Serialize)]
                struct ScanJson {
                    proposals: Vec<openssh::Entry>,
                    conflicts: Vec<openssh::Entry>,
                    skipped: Vec<String>,
                }
                return json_out(&ScanJson {
                    proposals: actionable,
                    conflicts: report.conflicts,
                    skipped: report.skipped,
                });
            }

            println!(
                "{} proposal(s), {} conflict(s), {} skipped line(s)",
                actionable.len(),
                report.conflicts.len(),
                report.skipped.len()
            );
            for entry in &report.conflicts {
                eprintln!(
                    "  CONFLICT: {} hostnames are declared with a different key",
                    entry.host_names.join(", ")
                );
            }
            for skip in &report.skipped {
                eprintln!("  SKIP: {skip}");
            }

            if !notify_mode {
                for entry in &actionable {
                    println!(
                        "  {}  {}  {}",
                        entry.id,
                        entry.host_names.join(","),
                        entry.key_text
                    );
                }
                return Ok(());
            }

            for entry in &actionable {
                match notify::prompt(entry) {
                    Ok(Some(notify::Action::Integrate)) => {
                        run_integrate(
                            entry.id.clone(),
                            &topology,
                            &known_hosts,
                            sidecar.as_deref(),
                        )
                        .await?;
                    }
                    Ok(Some(notify::Action::Ignore)) => {
                        let mut state = state::State::load(&state_dir)?.unwrap_or_default();
                        state.suppress(&entry.id);
                        state.save(&state_dir)?;
                        println!("Ignored {}", entry.id);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!(
                            "cannot prompt for {}: {error}; run: fleetix trust integrate {} --topology {}",
                            entry.host_names.join(","),
                            entry.id,
                            topology.display()
                        );
                    }
                }
            }
            Ok(())
        }
        TrustCommand::Pending {
            topology,
            known_hosts,
            state_dir,
            review_existing,
            json,
        } => {
            let known_hosts = resolve_known_hosts(known_hosts)?;
            let state_dir = state_dir.unwrap_or_else(state::default_state_dir);
            let ScanOutcome {
                actionable, report, ..
            } = actionable_proposals(&topology, &known_hosts, &state_dir, review_existing).await?;
            if json {
                json_out(&actionable)?;
            } else {
                for entry in &actionable {
                    println!(
                        "{}  {}  {}{}",
                        entry.id,
                        entry.host_names.join(","),
                        entry.key_text,
                        entry
                            .fingerprint
                            .as_ref()
                            .map(|fingerprint| format!("  {fingerprint}"))
                            .unwrap_or_default()
                    );
                }
                if report.conflicts.is_empty() && report.skipped.is_empty() {
                    println!("No pending trust proposals.");
                }
            }
            Ok(())
        }
        TrustCommand::Integrate {
            id,
            topology,
            known_hosts,
            sidecar,
            ..
        } => {
            let known_hosts = resolve_known_hosts(known_hosts)?;
            run_integrate(id, &topology, &known_hosts, sidecar.as_deref()).await
        }
        TrustCommand::Ignore {
            id,
            known_hosts,
            state_dir,
        } => {
            let known_hosts = resolve_known_hosts(known_hosts)?;
            let state_dir = state_dir.unwrap_or_else(state::default_state_dir);
            let (entries, _) = openssh::parse_entries(&known_hosts).map_err(CliError::from)?;
            if !entries.iter().any(|entry| entry.id == id) {
                return Err(CliError::new(
                    EXIT_NOT_FOUND,
                    format!("no known_hosts entry with id '{id}'"),
                ));
            }
            let mut state = state::State::load(&state_dir)?.unwrap_or_default();
            state.suppress(&id);
            state.save(&state_dir)?;
            println!("Ignored {id}");
            Ok(())
        }
    }
}

fn read_inventory(path: &Path) -> Result<Vec<crate::supply::ObservedRepo>, CliError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| CliError::new(EXIT_IO, format!("read {}: {error}", path.display())))?;
    serde_json::from_str(&text).map_err(|error| {
        CliError::new(
            EXIT_VALIDATION,
            format!("parse inventory {}: {error}", path.display()),
        )
    })
}

fn read_facts_files(paths: &[PathBuf]) -> Result<Vec<crate::supply::FactsDocument>, CliError> {
    let mut docs = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(path)
            .map_err(|error| CliError::new(EXIT_IO, format!("read {}: {error}", path.display())))?;
        docs.extend(crate::supply::parse(&text).map_err(|error| {
            CliError::new(EXIT_VALIDATION, format!("{}: {error}", path.display()))
        })?);
    }
    Ok(docs)
}

fn read_graph_file(path: &Path) -> Result<crate::supply::Graph, CliError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| CliError::new(EXIT_IO, format!("read {}: {error}", path.display())))?;
    serde_json::from_str(&text).map_err(|error| {
        CliError::new(
            EXIT_VALIDATION,
            format!("parse graph {}: {error}", path.display()),
        )
    })
}

fn print_graph_summary(graph: &crate::supply::Graph) {
    let count = |kind: &str| {
        graph
            .nodes
            .values()
            .filter(|node| node.kind == kind)
            .count()
    };
    println!(
        "{} repositories, {} usages, {} producers, {} errors, {} conflicts.\n",
        count("repo"),
        count("usage"),
        count("producer"),
        graph.errors.len(),
        graph.conflicts.len()
    );
    let mut usages: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for node in graph.nodes.values().filter(|node| node.kind == "usage") {
        if let Some(repository) = crate::supply::repository_of(&node.id) {
            *usages.entry(repository).or_default() += 1;
        }
    }
    markdown_table(
        &["Repository", "Path", "Usages"],
        graph
            .nodes
            .values()
            .filter(|node| node.kind == "repo")
            .map(|node| {
                vec![
                    node.id
                        .strip_prefix("repo:")
                        .unwrap_or(&node.id)
                        .to_string(),
                    node.attrs
                        .get("relativePath")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    usages
                        .get(node.id.strip_prefix("repo:").unwrap_or(&node.id))
                        .copied()
                        .unwrap_or_default()
                        .to_string(),
                ]
            }),
    );
    if !graph.errors.is_empty() {
        println!();
        markdown_table(
            &["Producer", "Subject", "Code", "Message"],
            graph.errors.iter().map(|error| {
                vec![
                    error.producer.clone(),
                    error.value.subject.clone(),
                    error.value.code.clone(),
                    error.value.message.clone(),
                ]
            }),
        );
    }
}

fn print_diff(report: &crate::supply::DiffReport) {
    if report.producers.is_empty() {
        println!("No supply changes.");
        return;
    }
    for producer in &report.producers {
        println!("\n{}:", producer.coordinate);
        for (label, changes) in [("added", &producer.added), ("removed", &producer.removed)] {
            if changes.is_empty() {
                continue;
            }
            println!("\n{label}:");
            markdown_table(
                &["Usage", "Revisions"],
                changes
                    .iter()
                    .map(|(usage, revisions)| vec![usage.clone(), revisions.join(", ")]),
            );
        }
        if !producer.revision_changed.is_empty() {
            println!("\nrevision changed:");
            markdown_table(
                &["Usage", "From", "To"],
                producer.revision_changed.iter().map(|(usage, change)| {
                    vec![usage.clone(), change.from.join(", "), change.to.join(", ")]
                }),
            );
        }
    }
}

fn json_out<T: Serialize>(value: &T) -> Result<(), CliError> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|error| { CliError::new(EXIT_EVALUATION, format!("serialize: {error}")) })?
    );
    Ok(())
}

/// Print a Markdown table, escaping cell pipes and newlines.
fn markdown_table(headers: &[&str], rows: impl IntoIterator<Item = Vec<String>>) {
    println!("| {} |", headers.join(" | "));
    println!("|{}", " --- |".repeat(headers.len()));
    for row in rows {
        let cells: Vec<_> = row
            .iter()
            .map(|cell| cell.replace('|', "\\|").replace('\n', " "))
            .collect();
        println!("| {} |", cells.join(" | "));
    }
}

async fn run_supply(subcommand: SupplyCommand) -> Result<(), CliError> {
    use crate::supply;

    async fn load(input: &SupplyInput) -> Result<supply::Graph, CliError> {
        let docs = read_facts_files(&input.facts)?;
        if let Some(limit) = input.max_age_days {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs());
            for doc in &docs {
                match supply::age_days(&doc.observed_at, now) {
                    Some(age) if age <= limit => {}
                    Some(age) => eprintln!(
                        "  WARN:  {} facts observed at {} are {age} days old (limit {limit})",
                        doc.producer.name, doc.observed_at
                    ),
                    None => eprintln!(
                        "  WARN:  {} facts have an unreadable observedAt '{}'",
                        doc.producer.name, doc.observed_at
                    ),
                }
            }
        }
        let topology = match &input.topology {
            Some(path) => Some(topology::load_topology(path).await?),
            None => None,
        };
        Ok(supply::build(&docs, topology.as_ref()))
    }

    match subcommand {
        SupplyCommand::Gaps { input, by, format } => {
            let report = supply::gaps(&load(&input).await?);
            if format == OutputFormat::Json {
                return json_out(&report);
            }
            let summary = &report.summary;
            println!(
                "{} repositories, {} usages, {} covered; drift: {} covered, {} uncovered.\n",
                summary.repositories,
                summary.usages,
                summary.covered,
                summary.drift.covered,
                summary.drift.uncovered
            );
            let mut gaps: Vec<_> = report.gaps.iter().collect();
            match by {
                GapGrouping::Blocker => {
                    markdown_table(
                        &["Blocker", "Gaps", "Repositories", "Usages"],
                        summary.by_blocker.iter().map(|count| {
                            vec![
                                count.blocker.clone(),
                                count.gaps.to_string(),
                                count.repositories.to_string(),
                                count.usages.to_string(),
                            ]
                        }),
                    );
                    gaps.sort_by(|a, b| a.blocker.cmp(&b.blocker));
                }
                GapGrouping::Repo => markdown_table(
                    &["Repository", "Gaps", "Blockers"],
                    summary.by_repository.iter().map(|count| {
                        vec![
                            count.repository.clone(),
                            count.gaps.to_string(),
                            count.blockers.join(", "),
                        ]
                    }),
                ),
            }
            println!();
            markdown_table(
                &["Repository", "Node", "Blocker", "Reason", "Owner"],
                gaps.iter().map(|gap| {
                    vec![
                        gap.repository.clone().unwrap_or_default(),
                        gap.node.clone(),
                        match &gap.subcode {
                            Some(code) => format!("{}({code})", gap.blocker),
                            None => gap.blocker.clone(),
                        },
                        gap.reason.clone(),
                        gap.owner.clone().unwrap_or_default(),
                    ]
                }),
            );
            if !report.errors.is_empty() {
                println!();
                markdown_table(
                    &["Producer", "Subject", "Code", "Message"],
                    report.errors.iter().map(|error| {
                        vec![
                            error.producer.clone(),
                            error.value.subject.clone(),
                            error.value.code.clone(),
                            error.value.message.clone(),
                        ]
                    }),
                );
            }
            Ok(())
        }
        SupplyCommand::Path {
            node,
            input,
            reverse,
            depth,
            format,
        } => {
            let report = supply::walk(&load(&input).await?, &node, reverse, depth)
                .map_err(|error| CliError::new(EXIT_NOT_FOUND, error.to_string()))?;
            if format == OutputFormat::Json {
                return json_out(&report);
            }
            markdown_table(
                &["Depth", "Node", "Kind"],
                report.nodes.iter().map(|node| {
                    vec![
                        node.depth.to_string(),
                        node.id.clone(),
                        node.kind.clone().unwrap_or_default(),
                    ]
                }),
            );
            println!();
            markdown_table(
                &["From", "Edge", "To"],
                report
                    .edges
                    .iter()
                    .map(|edge| vec![edge.from.clone(), edge.kind.clone(), edge.to.clone()]),
            );
            Ok(())
        }
        SupplyCommand::Graph { input } => json_out(&load(&input).await?),
        SupplyCommand::Budget {
            input,
            updates_per_month,
            orchestrator,
            format,
        } => {
            let report = supply::budget(&load(&input).await?, &orchestrator, updates_per_month)
                .map_err(|error| CliError::new(EXIT_VALIDATION, error.to_string()))?;
            if format == OutputFormat::Json {
                return json_out(&report);
            }
            for forecast in &report.budgets {
                println!(
                    "{}: forecast {} of {} minutes ({}x, {}); observed {}, updater qualification {}.\n",
                    forecast.name,
                    forecast.forecast_minutes,
                    forecast.minutes_per_month,
                    forecast.utilization,
                    if forecast.within_budget {
                        "within budget"
                    } else {
                        "over budget"
                    },
                    forecast.observed_minutes,
                    forecast.updater_minutes
                );
                markdown_table(
                    &["Rule", "Node", "Savings", "Reason"],
                    forecast.candidates.iter().map(|candidate| {
                        vec![
                            candidate.rule.to_string(),
                            candidate.node.clone(),
                            candidate.estimated_savings.to_string(),
                            candidate.reason.clone(),
                        ]
                    }),
                );
                println!();
            }
            Ok(())
        }
        SupplyCommand::Observe {
            root,
            inventory,
            facts,
            store,
            format,
        } => {
            let repos = read_inventory(&inventory)?;
            let mut docs = vec![supply::observe(&root, &repos)];
            docs.extend(read_facts_files(&facts)?);
            let graph = supply::build(&docs, None);
            if !store {
                if format == OutputFormat::Json {
                    return json_out(&graph);
                }
                print_graph_summary(&graph);
                return Ok(());
            }
            let previous = supply::load_snapshot(&root)
                .map_err(|error| CliError::new(EXIT_IO, error.to_string()))?;
            supply::save_snapshot(&root, &graph)
                .map_err(|error| CliError::new(EXIT_IO, error.to_string()))?;
            let diff = supply::diff(
                previous.as_ref().unwrap_or(&supply::Graph::default()),
                &graph,
            );
            if format == OutputFormat::Json {
                return json_out(&serde_json::json!({"graph": graph, "diff": diff}));
            }
            print_graph_summary(&graph);
            print_diff(&diff);
            Ok(())
        }
        SupplyCommand::Consumers {
            producer,
            target,
            root,
            facts,
            format,
        } => {
            let graph = match root {
                Some(root) => supply::load_snapshot(&root)
                    .map_err(|error| CliError::new(EXIT_IO, error.to_string()))?
                    .ok_or_else(|| {
                        CliError::new(
                            EXIT_NOT_FOUND,
                            format!(
                                "no supply snapshot for {}; run `fleetix supply observe --store`",
                                root.display()
                            ),
                        )
                    })?,
                None => {
                    load(&SupplyInput {
                        facts,
                        topology: None,
                        max_age_days: None,
                    })
                    .await?
                }
            };
            let report = supply::consumers(&graph, &producer, target.as_deref());
            if format == OutputFormat::Json {
                return json_out(&report);
            }
            println!(
                "{} consumer(s) of {} (target {}).",
                report.items.len(),
                report.producer,
                report.target.as_deref().unwrap_or("none")
            );
            markdown_table(
                &[
                    "Repository",
                    "Path",
                    "Usage",
                    "Input",
                    "Direct",
                    "Locked",
                    "Behind",
                ],
                report.items.iter().map(|item| {
                    vec![
                        item.coordinate.clone(),
                        item.relative_path.clone().unwrap_or_default(),
                        item.usage.clone(),
                        item.input.clone().unwrap_or_default(),
                        match item.direct {
                            Some(true) => "yes".into(),
                            Some(false) => "no".into(),
                            None => String::new(),
                        },
                        item.locked_revs.join(", "),
                        if item.behind {
                            "yes".into()
                        } else {
                            String::new()
                        },
                    ]
                }),
            );
            Ok(())
        }
        SupplyCommand::Diff { from, to, format } => {
            let report = supply::diff(&read_graph_file(&from)?, &read_graph_file(&to)?);
            if format == OutputFormat::Json {
                return json_out(&report);
            }
            print_diff(&report);
            Ok(())
        }
    }
}

/// Patch Trust.pkl and regenerate the sidecar, rolling back on failure.
async fn run_integrate(
    id: String,
    topology_path: &Path,
    known_hosts: &Path,
    sidecar: Option<&Path>,
) -> Result<(), CliError> {
    use crate::trust::{DeclaredTrust, openssh, patch};

    let (entries, _) = openssh::parse_entries(known_hosts).map_err(CliError::from)?;
    let entry = entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| {
            CliError::new(
                EXIT_NOT_FOUND,
                format!("no known_hosts entry with id '{id}'"),
            )
        })?
        .clone();

    let topology = topology::load_topology(topology_path)
        .await
        .map_err(CliError::from)?;
    let declared = DeclaredTrust::from_topology(&topology);
    let report = openssh::OpenSshKnownHosts
        .observe(known_hosts, &declared)
        .map_err(CliError::from)?;
    if !report
        .proposals
        .iter()
        .any(|proposal| proposal.id == entry.id)
    {
        return Err(CliError::new(
            EXIT_EVALUATION,
            format!("entry '{id}' is not an actionable proposal (already declared or conflicting)"),
        ));
    }

    let trust_pkl = topology_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("Trust.pkl");
    let previous = patch::patch_trust_pkl(&trust_pkl, &entry).map_err(CliError::from)?;

    if let Some(sidecar) = sidecar {
        if let Err(error) = export_topology(topology_path, sidecar, &EvaluatorArgs::default()).await
        {
            patch::restore_trust_pkl(&trust_pkl, previous.as_deref()).map_err(CliError::from)?;
            return Err(CliError::new(
                EXIT_EVALUATION,
                format!("sidecar regeneration failed, rolled back Trust.pkl: {error}"),
            ));
        }
    }
    println!(
        "Declared {} for {} in {}",
        entry.key_text,
        entry.host_names.join(","),
        trust_pkl.display()
    );
    if sidecar.is_none() {
        println!("No --sidecar given; regenerate the sidecar manually if this repo has one.");
    }
    Ok(())
}

/// Validate and atomically export a topology sidecar (shared by Export and
/// trust integrate). `evaluator` are the raw CLI args; options are built
/// inside so the non-cloneable [`EvalOptions`] can be used twice.
async fn export_topology(
    path: &Path,
    output: &Path,
    evaluator: &EvaluatorArgs,
) -> miette::Result<()> {
    let topology = topology::load_topology_with_options(path, build_options(evaluator)?).await?;
    let report = validate(&topology);
    if !report.is_ok() {
        return Err(miette::miette!(
            "refusing to export invalid topology: {} errors",
            report.errors().count()
        ));
    }
    let nix = eval_pkl_for_nix(path, build_options(evaluator)?).await?;
    atomic_write(
        output,
        format!("# Generated by fleetix; do not edit by hand.\n{nix}").as_bytes(),
    )
}

fn run_oauth(subcommand: OauthCommand) -> Result<(), CliError> {
    match subcommand {
        OauthCommand::GoogleClient(cmd) => match cmd {
            GoogleClientCommand::Validate { path, format } => {
                let client =
                    crate::oauth_client::GoogleOAuthClient::from_file(&path).map_err(|error| {
                        let code = match error {
                            crate::oauth_client::OAuthClientError::Io(_) => EXIT_IO,
                            _ => EXIT_VALIDATION,
                        };
                        CliError::new(code, error.to_string())
                    })?;
                let summary = client.summary();
                if format == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&summary).map_err(|error| CliError::new(
                            EXIT_EVALUATION,
                            format!("serialize OAuth client summary: {error}")
                        ))?
                    );
                } else {
                    println!("clientId: {}", summary.client_id);
                    if let Some(project_id) = &summary.project_id {
                        println!("projectId: {project_id}");
                    }
                    println!("tokenUri: {}", summary.token_uri);
                }
                Ok(())
            }
            GoogleClientCommand::Bootstrap {
                project,
                name,
                no_login,
                gcloud,
                format,
            } => {
                let display_name = name.unwrap_or_else(|| project.clone());
                let mut config =
                    crate::oauth_client::GcpDriveBootstrapConfig::new(project, display_name);
                config.gcloud_bin = gcloud;
                config.interactive_login = !no_login;
                let report =
                    crate::oauth_client::bootstrap_gcp_drive_project(&config).map_err(|error| {
                        let code = match error {
                            crate::oauth_client::OAuthClientError::Validation(_) => EXIT_VALIDATION,
                            crate::oauth_client::OAuthClientError::Io(_) => EXIT_IO,
                            _ => EXIT_EVALUATION,
                        };
                        CliError::new(code, error.to_string())
                    })?;
                if format == OutputFormat::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).map_err(|error| CliError::new(
                            EXIT_EVALUATION,
                            format!("serialize GCP bootstrap report: {error}")
                        ))?
                    );
                } else {
                    println!("account: {}", report.account);
                    println!(
                        "project: {} ({})",
                        report.project_id,
                        if report.project_created {
                            "created"
                        } else {
                            "existing"
                        }
                    );
                    println!("enabledApis: {}", report.enabled_apis.join(", "));
                    println!("audienceUrl: {}", report.console_urls.audience_url);
                    println!(
                        "createOAuthClientUrl: {}",
                        report.console_urls.create_oauth_client_url
                    );
                    println!("credentialsUrl: {}", report.console_urls.credentials_url);
                }
                Ok(())
            }
        },
    }
}

pub async fn main_exit(cli: Cli) -> ExitCode {
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{:?}", error.report);
            ExitCode::from(error.code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_registration_writer_keeps_its_existing_arguments() {
        let cli = Cli::try_parse_from([
            "fleetix",
            "mcp",
            "--manifest",
            "plan.json",
            "--state",
            "/state.json",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(cli.command, Command::Mcp { dry_run: true, .. }));
    }

    #[test]
    fn mcp_server_command_is_opt_in() {
        assert_eq!(
            Cli::try_parse_from(["fleetix", "mcp-serve", "Topology.pkl"]).is_ok(),
            cfg!(feature = "mcp-server"),
        );
        assert!(Cli::try_parse_from(["fleetix", "mcp-serve"]).is_err());
    }

    #[cfg(feature = "mcp-server")]
    #[test]
    fn supply_land_requires_the_supply_flags_and_accepts_extra_arguments() {
        assert!(
            Cli::try_parse_from([
                "fleetix",
                "mcp-serve",
                "Topology.pkl",
                "--supply-land",
                "/bin/true"
            ])
            .is_err(),
            "--supply-land needs the supply flags"
        );
        assert!(
            Cli::try_parse_from([
                "fleetix",
                "mcp-serve",
                "Topology.pkl",
                "--supply-root",
                "/workspace",
                "--supply-inventory",
                "/workspace/inventory.json",
                "--supply-land-arg",
                "update"
            ])
            .is_err(),
            "arguments without the program are refused"
        );
        assert!(
            Cli::try_parse_from([
                "fleetix",
                "mcp-serve",
                "Topology.pkl",
                "--supply-root",
                "/workspace",
                "--supply-inventory",
                "/workspace/inventory.json",
                "--supply-land",
                "/bin/true",
                "--supply-land-arg",
                "--push",
                "--supply-land-arg",
                "--pin-file"
            ])
            .is_ok(),
            "flag-shaped arguments pass through to the landing command"
        );
    }

    async fn supply(args: &[&str]) -> Result<(), CliError> {
        let command_line = ["fleetix", "supply"].iter().chain(args);
        run(Cli::try_parse_from(command_line).unwrap()).await
    }

    #[tokio::test]
    async fn supply_commands_map_failures_to_exit_codes() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/supply");
        let fixture = |name: &str| fixtures.join(name).display().to_string();
        let (simit, overlay) = (
            fixture("simit-usage-facts.v1.json"),
            fixture("canix-overlay.v1.json"),
        );
        for by in ["blocker", "repo"] {
            let args = ["gaps", "--facts", &simit, "--facts", &overlay, "--by", by];
            supply(&args).await.unwrap();
            supply(&[&args[..], &["--max-age-days", "1"]].concat())
                .await
                .unwrap();
        }
        supply(&["path", "github.com/example/drifted", "--facts", &simit])
            .await
            .unwrap();
        supply(&["graph", "--facts", &simit]).await.unwrap();
        let budget_facts = fixture("budget-facts.v1.json");
        let budget_topology = fixture("budget-topology.pkl");
        let budget = ["budget", "--facts", &budget_facts];
        supply(&[&budget[..], &["--topology", &budget_topology]].concat())
            .await
            .unwrap();
        assert_eq!(supply(&budget).await.unwrap_err().code, EXIT_VALIDATION);

        let code = |result: Result<(), CliError>| result.unwrap_err().code;
        let missing = supply(&["path", "repo:missing", "--facts", &simit]).await;
        assert_eq!(code(missing), EXIT_NOT_FOUND);
        let unreadable = supply(&["graph", "--facts", "/nonexistent/facts.json"]).await;
        assert_eq!(code(unreadable), EXIT_IO);
        let not_facts = supply(&["gaps", "--facts", &fixture("expected-gaps.json")]).await;
        assert_eq!(code(not_facts), EXIT_VALIDATION);
        assert!(Cli::try_parse_from(["fleetix", "supply", "gaps"]).is_err());
    }

    #[test]
    fn trust_commands_accept_explicit_review_existing_values() {
        let scan = Cli::try_parse_from([
            "fleetix",
            "trust",
            "scan",
            "--topology",
            "Topology.pkl",
            "--review-existing",
            "false",
        ])
        .unwrap();
        assert!(matches!(
            scan.command,
            Command::Trust(TrustCommand::Scan {
                review_existing: false,
                ..
            })
        ));

        let pending = Cli::try_parse_from([
            "fleetix",
            "trust",
            "pending",
            "--topology",
            "Topology.pkl",
            "--review-existing",
            "true",
        ])
        .unwrap();
        assert!(matches!(
            pending.command,
            Command::Trust(TrustCommand::Pending {
                review_existing: true,
                ..
            })
        ));
    }

    #[test]
    fn oauth_google_client_cli_parses() {
        let validate = Cli::try_parse_from([
            "fleetix",
            "oauth",
            "google-client",
            "validate",
            "/tmp/client.json",
            "--format",
            "json",
        ])
        .unwrap();
        assert!(matches!(
            validate.command,
            Command::Oauth(OauthCommand::GoogleClient(GoogleClientCommand::Validate {
                format: OutputFormat::Json,
                ..
            }))
        ));

        let bootstrap = Cli::try_parse_from([
            "fleetix",
            "oauth",
            "google-client",
            "bootstrap",
            "--project",
            "sample-drive-backup",
            "--no-login",
        ])
        .unwrap();
        assert!(matches!(
            bootstrap.command,
            Command::Oauth(OauthCommand::GoogleClient(GoogleClientCommand::Bootstrap {
                no_login: true,
                ..
            }))
        ));
    }
}
