use std::path::PathBuf;

use clap::{Parser, Subcommand};
use elastic_client::client::client_error_code;
use elastic_client::{AddOptions, ApiClient, ClientConfig, ElasticClient, LocalCache};
use elastic_core::{sha256_hex, BuildProfile, ClientMode, FetchMode, Target};
use serde_json::json;

#[derive(Debug, Parser)]
#[command(
    name = "elastic-client",
    about = "Client for the Elastic Build global build coordinator"
)]
struct Arguments {
    #[arg(long, global = true, default_value = "elastic-client.toml")]
    config: PathBuf,
    #[arg(long, global = true)]
    server: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Register this repo with the server and write the client config.
    Register {
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long, default_value = "native")]
        mode: String,
        #[arg(long)]
        callback_url: Option<String>,
        /// Host path of the repo when running inside local Docker.
        #[arg(long)]
        host_repo_path: Option<PathBuf>,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long)]
        heartbeat_secs: Option<u64>,
    },
    /// Send a single heartbeat.
    Heartbeat,
    /// Add a dependency, optionally uploading its source directory.
    Add {
        /// Package spec, for example `libfoo@1.2.3`.
        spec: String,
        /// Source directory to publish and build (required for --offline).
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        opt: Option<u8>,
        /// Build profile: release (default) or debug.
        #[arg(long, default_value = "release")]
        profile: String,
        #[arg(long)]
        os: Option<String>,
        #[arg(long)]
        arch: Option<String>,
        #[arg(long)]
        compiler: Option<String>,
        #[arg(long)]
        pin: bool,
        /// Only fetch/cache source, do not request a binary.
        #[arg(long)]
        source_only: bool,
        /// Only fetch/cache the binary.
        #[arg(long)]
        binary_only: bool,
        /// Compile locally without contacting the server.
        #[arg(long)]
        offline: bool,
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// Remove a dependency and report it to the server.
    Remove { spec: String },
    /// Fetch a dependency's source and binary into the local cache.
    Fetch {
        spec: String,
        #[arg(long)]
        opt: Option<u8>,
        /// Build profile: release (default) or debug.
        #[arg(long, default_value = "release")]
        profile: String,
        #[arg(long)]
        os: Option<String>,
        #[arg(long)]
        arch: Option<String>,
        #[arg(long)]
        compiler: Option<String>,
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
    /// List dependencies reported by the server for this client.
    List,
    /// Ask the server to scan this repository's dependency markers.
    Scan,
    /// Report that this client/repository was destroyed.
    Destroy,
    /// List the reverse-map file locations for an artifact.
    Locations { artifact_id: String },
    /// Report a local file (or directory) that still backs an artifact.
    ReportLocation {
        artifact_id: String,
        path: PathBuf,
        #[arg(long)]
        checksum: Option<String>,
    },
    /// Validate local file locations of an artifact on the server.
    ValidateLocations { artifact_id: String },
    /// Pin an artifact so it cannot be garbage collected.
    Pin { artifact_id: String },
    /// Remove a pin.
    Unpin { artifact_id: String },
    /// Run a fully local build and place the outputs in the local cache.
    LocalBuild {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        opt: Option<u8>,
        /// Build profile: release (default) or debug.
        #[arg(long, default_value = "release")]
        profile: String,
        #[arg(long)]
        os: Option<String>,
        #[arg(long)]
        arch: Option<String>,
        #[arg(long)]
        compiler: Option<String>,
    },
    /// Run the heartbeat + remote callback/scan daemon.
    Daemon {
        #[arg(long)]
        port: Option<u16>,
    },
    /// Show server status and monitor alerts.
    Status,
    /// Trigger server garbage collection.
    Gc {
        #[arg(long, default_value = "client-request")]
        reason: String,
    },
    /// Print the resolved client configuration.
    ShowConfig,
}

fn config_or_default(path: &PathBuf) -> anyhow::Result<Option<ClientConfig>> {
    ClientConfig::load(path)
}

fn require_config(path: &PathBuf) -> anyhow::Result<ClientConfig> {
    ClientConfig::load(path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "no client config at {}; run `elastic-client register` first",
            path.display()
        )
    })
}

fn parse_spec(spec: &str) -> anyhow::Result<(String, String)> {
    let (name, version) = spec
        .rsplit_once('@')
        .ok_or_else(|| anyhow::anyhow!("package spec must be name@version, got {spec}"))?;
    if name.is_empty() || version.is_empty() {
        anyhow::bail!("package spec must be name@version, got {spec}");
    }
    Ok((name.to_string(), version.to_string()))
}

fn parse_profile(value: &str) -> anyhow::Result<BuildProfile> {
    BuildProfile::parse(value)
        .ok_or_else(|| anyhow::anyhow!("unknown profile {value}; use debug or release"))
}

fn target_from(os: Option<String>, arch: Option<String>, compiler: Option<String>) -> Target {
    let local = Target::local();
    Target::new(
        os.unwrap_or(local.os),
        arch.unwrap_or(local.arch),
        compiler.unwrap_or(local.compiler_version),
    )
}

fn fetch_mode(source_only: bool, binary_only: bool) -> anyhow::Result<FetchMode> {
    if source_only && binary_only {
        anyhow::bail!("--source-only and --binary-only are mutually exclusive");
    }
    Ok(if source_only {
        FetchMode::Source
    } else if binary_only {
        FetchMode::Binary
    } else {
        FetchMode::Both
    })
}

fn print(value: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let arguments = Arguments::parse();
    let config_path = arguments.config.clone();
    match arguments.command {
        Command::Register {
            client_id,
            repo,
            mode,
            callback_url,
            host_repo_path,
            cache_dir,
            heartbeat_secs,
        } => {
            let existing = config_or_default(&config_path)?;
            let server = arguments
                .server
                .clone()
                .or_else(|| existing.as_ref().map(|config| config.server.clone()))
                .ok_or_else(|| {
                    anyhow::anyhow!("--server is required for the first registration")
                })?;
            let repo = repo
                .or_else(|| existing.as_ref().map(|config| config.repo_path.clone()))
                .unwrap_or(std::env::current_dir()?);
            let repo = repo.canonicalize().unwrap_or(repo);
            let client_id = client_id
                .or_else(|| existing.as_ref().map(|config| config.client_id.clone()))
                .unwrap_or_else(|| {
                    let checksum = sha256_hex(repo.display().to_string().as_bytes());
                    format!("client-{}", &checksum[..10])
                });
            let mode = ClientMode::parse(&mode).ok_or_else(|| {
                anyhow::anyhow!("unknown mode {mode}; use native, docker or remote")
            })?;
            if mode == ClientMode::Remote && callback_url.is_none() {
                anyhow::bail!(
                    "remote mode requires --callback-url pointing at `elastic-client daemon`"
                );
            }
            let config = ClientConfig {
                server,
                client_id,
                repo_path: repo,
                mode,
                callback_url: callback_url.or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|config| config.callback_url.clone())
                }),
                host_repo_path: host_repo_path.or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|config| config.host_repo_path.clone())
                }),
                cache_dir: cache_dir.or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|config| config.cache_dir.clone())
                }),
                heartbeat_secs: heartbeat_secs.unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|config| config.heartbeat_secs)
                        .unwrap_or(30)
                }),
            };
            let client = ElasticClient::new(config.clone())?;
            let registered = client.register().await?;
            config.save(&config_path)?;
            println!(
                "registered {} with {}; config written to {}",
                registered.client_id,
                client.api.base(),
                config_path.display()
            );
            print(&registered)?;
        }
        Command::Heartbeat => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            print(&client.heartbeat().await?)?;
        }
        Command::Add {
            spec,
            source,
            opt,
            profile,
            os,
            arch,
            compiler,
            pin,
            source_only,
            binary_only,
            offline,
            timeout,
        } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let (name, version) = parse_spec(&spec)?;
            let options = AddOptions {
                profile: parse_profile(&profile)?,
                optimization: opt,
                target: Some(target_from(os, arch, compiler)),
                pin,
                fetch: fetch_mode(source_only, binary_only)?,
                timeout_secs: timeout,
            };
            let client = ElasticClient::new(config)?;
            if offline {
                let source = source
                    .ok_or_else(|| anyhow::anyhow!("--offline requires --source <directory>"))?;
                let build = client.add_local(&name, &version, &source, &options)?;
                print(&json!({
                    "offline": true,
                    "module_checksum": build.module_checksum,
                    "source_artifact_id": build.source_artifact_id,
                    "binary_artifact_id": build.binary_artifact_id,
                    "cache_hit": build.cache_hit,
                    "profile": build.profile,
                    "optimization": build.optimization,
                    "target": build.target,
                }))?;
            } else {
                match client
                    .add(&name, &version, source.as_deref(), &options)
                    .await
                {
                    Ok(result) => print(&json!({
                        "dependency": result.dependency,
                        "cached_artifacts": result.downloaded,
                        "marker": result.marker,
                    }))?,
                    Err(err)
                        if client_error_code(&err) == Some("not_found")
                            || err.to_string().contains("does not exist") =>
                    {
                        anyhow::bail!(
                            "{err}\nhint: pass --source <dir> to publish the package source first"
                        );
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Command::Remove { spec } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let (name, version) = parse_spec(&spec)?;
            let client = ElasticClient::new(config)?;
            let removed = client.remove(&name, &version).await?;
            print(&json!({ "removed_refs": removed, "name": name, "version": version }))?;
        }
        Command::Fetch {
            spec,
            opt,
            profile,
            os,
            arch,
            compiler,
            timeout,
        } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let (name, version) = parse_spec(&spec)?;
            let options = AddOptions {
                profile: parse_profile(&profile)?,
                optimization: opt,
                target: Some(target_from(os, arch, compiler)),
                pin: false,
                fetch: FetchMode::Both,
                timeout_secs: timeout,
            };
            let client = ElasticClient::new(config)?;
            let result = client.fetch(&name, &version, &options).await?;
            print(&json!({
                "dependency": result.dependency,
                "cached_artifacts": result.downloaded,
            }))?;
        }
        Command::List => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            print(&client.list().await?)?;
        }
        Command::Scan => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            print(&client.scan().await?)?;
        }
        Command::Destroy => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            print(&client.destroy().await?)?;
        }
        Command::Locations { artifact_id } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            print(&client.locations(&artifact_id).await?)?;
        }
        Command::ReportLocation {
            artifact_id,
            path,
            checksum,
        } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            let checksum = match checksum {
                Some(checksum) => Some(checksum),
                None if path.is_dir() => Some(elastic_core::compute_module_checksum(&path)?),
                None if path.is_file() => Some(elastic_core::compute_file_checksum(&path)?),
                None => None,
            };
            print(
                &client
                    .report_location(&artifact_id, &path, checksum)
                    .await?,
            )?;
        }
        Command::ValidateLocations { artifact_id } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let api = ApiClient::new(config.server);
            print(&api.validate_locations(&artifact_id).await?)?;
        }
        Command::Pin { artifact_id } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            print(&client.pin(&artifact_id).await?)?;
        }
        Command::Unpin { artifact_id } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let client = ElasticClient::new(config)?;
            print(&client.unpin(&artifact_id).await?)?;
        }
        Command::LocalBuild {
            source,
            opt,
            profile,
            os,
            arch,
            compiler,
        } => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let cache = LocalCache::open(config.cache_root())?;
            let target = target_from(os, arch, compiler);
            let build =
                cache.build_local(&source, parse_profile(&profile)?, opt.unwrap_or(3), target)?;
            print(&build)?;
        }
        Command::Daemon { port } => {
            let config = require_config(&config_path)?;
            let port = port
                .or_else(|| {
                    config.callback_url.as_ref().and_then(|url| {
                        url.trim_end_matches('/')
                            .rsplit_once(':')
                            .and_then(|(_, port)| port.parse().ok())
                    })
                })
                .unwrap_or(8787);
            elastic_client::daemon::run_daemon(config, port).await?;
        }
        Command::Status => {
            let mut config = require_config(&config_path)?;
            if let Some(server) = arguments.server {
                config.server = server;
            }
            let api = ApiClient::new(config.server);
            print(&api.monitor().await?)?;
        }
        Command::Gc { reason } => {
            let config = require_config(&config_path)?;
            let api = ApiClient::new(config.server);
            print(&api.gc(&reason).await?)?;
        }
        Command::ShowConfig => {
            let config = require_config(&config_path)?;
            print(&config)?;
        }
    }
    Ok(())
}
