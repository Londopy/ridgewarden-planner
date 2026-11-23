use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use ridgewarden_client::CoreClient;
use ridgewarden_client::util::now_ms;
use ridgewarden_planner::config::{Config, EXAMPLE};
use ridgewarden_planner::fetch::{self, Fetcher, Outcome};
use ridgewarden_planner::net::positions;
use ridgewarden_planner::terrain::{Terrain, parse_name, tile_name};
use ridgewarden_planner::{App, View, share, spawn_loops, web};
use rusqlite::{Connection, OpenFlags};

#[derive(Parser)]
#[command(
    version,
    about = "Network planner for AREDN meshes (a ridgewarden app)"
)]
struct Cli {
    #[arg(
        long,
        short,
        global = true,
        default_value = "/etc/ridgewarden/planner.toml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a starter config
    Init,
    /// Follow the core and serve the planner pages
    Run,
    /// Elevation tiles for predictions
    #[command(subcommand)]
    Terrain(TerrainCmd),
    /// Print the report as plain text, or write it as a PDF
    Report {
        /// write the PDF report to this file instead
        #[arg(long)]
        pdf: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum TerrainCmd {
    /// Check .hgt tiles (gzipped or not), store them, and share them with other sites
    Import {
        /// files named for their south-west corner, like N35W121.hgt or N35W121.hgt.gz
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Download the tiles this mesh needs and share them with other sites
    Fetch {
        /// fetch these tiles (like N35W121) instead of working out what the mesh needs
        #[arg(long = "tile")]
        tiles: Vec<String>,
        /// only say which tiles would be fetched, and from where
        #[arg(long)]
        dry_run: bool,
    },
    /// List the tiles on this site's disk
    List,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ridgewarden_planner=info,ridgewarden_client=info".into()),
        )
        .init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init => {
            if cli.config.exists() {
                bail!(
                    "{} already exists; not overwriting it",
                    cli.config.display()
                );
            }
            if let Some(d) = cli.config.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&cli.config, EXAMPLE)?;
            println!("Wrote {}", cli.config.display());
            Ok(())
        }
        Cmd::Run => {
            let cfg = Config::load(&cli.config)?;
            tokio::runtime::Runtime::new()?.block_on(run(cfg))
        }
        Cmd::Terrain(TerrainCmd::List) => {
            let cfg = Config::load(&cli.config)?;
            let terrain = Terrain::new(&cfg.terrain_dir());
            let tiles = terrain.list()?;
            if tiles.is_empty() {
                println!("No terrain tiles in {}", cfg.terrain_dir().display());
            }
            for (lat, lon) in tiles {
                println!("{}", terrain.path_of(lat, lon).display());
            }
            Ok(())
        }
        Cmd::Terrain(TerrainCmd::Import { files }) => {
            let cfg = Config::load(&cli.config)?;
            tokio::runtime::Runtime::new()?.block_on(import(&cfg, &files))
        }
        Cmd::Report { pdf } => {
            let cfg = Config::load(&cli.config)?;
            tokio::runtime::Runtime::new()?.block_on(report(&cfg, pdf.as_deref()))
        }
        Cmd::Terrain(TerrainCmd::Fetch { tiles, dry_run }) => {
            let cfg = Config::load(&cli.config)?;
            tokio::runtime::Runtime::new()?.block_on(fetch(&cfg, &tiles, dry_run))
        }
    }
}

/// The report from the service's database, opened read-only, as seen from this site.
async fn report(cfg: &Config, pdf: Option<&Path>) -> Result<()> {
    let here = match CoreClient::new(&cfg.core_url, None)?.whoami().await {
        Ok(w) => w.node,
        Err(e) => {
            eprintln!(
                "The core didn't say which node this is ({e:#}); judging from the largest part of the mesh."
            );
            String::new()
        }
    };
    let conn = read_only(cfg)?;
    let terrain = Terrain::new(&cfg.terrain_dir());
    let v = View::build(&conn, cfg, &terrain, &here)?;
    let ranked = ridgewarden_planner::report::ranked(&v, cfg, &terrain);
    match pdf {
        Some(path) => {
            std::fs::write(path, ridgewarden_planner::report::pdf(&v, cfg, &ranked))
                .with_context(|| format!("writing {}", path.display()))?;
            println!("Wrote {}", path.display());
        }
        None => print!("{}", ridgewarden_planner::report::text(&v, cfg, &ranked)),
    }
    Ok(())
}

/// The service's database, read-only, so a command run as another user changes nothing.
fn read_only(cfg: &Config) -> Result<Connection> {
    let path = cfg.db_path();
    Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).with_context(|| {
        format!(
            "opening {}: run the service first so it learns about the mesh",
            path.display()
        )
    })
}

/// A core client that can write, from the token file.
fn with_token(cfg: &Config) -> Result<CoreClient> {
    CoreClient::new(&cfg.core_url, Some(&cfg.token_file))
}

/// The core client for sharing tiles, or None after saying why not.
fn sharing_core(cfg: &Config, token: Result<CoreClient>) -> Option<CoreClient> {
    if !cfg.terrain.share {
        println!("Tiles won't be shared with other sites: [terrain] share is off.");
        return None;
    }
    match token {
        Ok(c) => Some(c),
        Err(e) => {
            println!("Tiles won't be shared with other sites: {e:#}");
            None
        }
    }
}

/// The tiles to fetch: those named, or those the mesh needs that no site has yet. The
/// mesh's positions come from the service's database, opened read-only.
fn plan(
    cfg: &Config,
    terrain: &Terrain,
    named: &[String],
    can_write: bool,
) -> Result<Vec<(i32, i32)>> {
    if !named.is_empty() {
        return named
            .iter()
            .map(|n| parse_name(n).with_context(|| format!("{n:?} isn't a tile name like N35W121")))
            .collect();
    }
    let conn = read_only(cfg).context(
        "the mesh's area comes from the service's database; name tiles with --tile to skip it",
    )?;
    let located = positions(&conn, now_ms())?;
    if located.is_empty() && cfg.candidates.is_empty() {
        bail!(
            "no site has reported a position yet, so the mesh's area is unknown; name tiles with --tile"
        );
    }
    let need = share::needed(cfg, &located);
    let shared = share::arriving(&conn, &cfg.terrain, can_write, |_| false)?;
    let missing = fetch::wanted(&need, terrain, &shared, &BTreeMap::new(), usize::MAX);
    let want: Vec<(i32, i32)> = missing
        .iter()
        .take(cfg.terrain.max_fetch)
        .copied()
        .collect();
    println!(
        "The mesh needs {} tile{}; {} of them {} neither here nor shared by another site{}.",
        need.len(),
        if need.len() == 1 { "" } else { "s" },
        missing.len(),
        if missing.len() == 1 { "is" } else { "are" },
        if missing.len() > want.len() {
            format!(", fetching the first {} (terrain.max_fetch)", want.len())
        } else {
            String::new()
        }
    );
    Ok(want)
}

async fn fetch(cfg: &Config, named: &[String], dry_run: bool) -> Result<()> {
    let terrain = Terrain::new(&cfg.terrain_dir());
    let token = with_token(cfg);
    let tiles = plan(cfg, &terrain, named, token.is_ok())?;
    let f = Fetcher::new(&cfg.terrain.source)?;
    if dry_run {
        for t in &tiles {
            println!("Would fetch {}", f.shown(*t));
        }
        return Ok(());
    }
    let core = sharing_core(cfg, token);
    let mut failed = 0;
    let mut say = |t: (i32, i32), outcome: &Outcome| {
        let name = tile_name(t.0, t.1);
        match outcome {
            Outcome::Stored(Ok(())) => println!("{name}: fetched and shared with the other sites"),
            Outcome::Stored(Err(why)) => {
                println!("{name}: fetched; not shared yet: {why}")
            }
            Outcome::Failed(why) => {
                println!("{name}: {why}");
                failed += 1;
            }
            Outcome::Skipped => {
                println!("{name}: not tried, the source can't be reached");
                failed += 1;
            }
        }
    };
    f.fetch_all(
        &tiles,
        &terrain,
        core.as_ref().map(|c| (c, cfg.core_data_dir.as_path())),
        &mut say,
    )
    .await;
    if failed > 0 {
        bail!("{failed} of {} tiles failed", tiles.len());
    }
    Ok(())
}

/// Import every file it can, sharing each one; say what failed at the end.
async fn import(cfg: &Config, files: &[PathBuf]) -> Result<()> {
    let terrain = Terrain::new(&cfg.terrain_dir());
    let core = sharing_core(cfg, with_token(cfg));
    let mut failed = 0;
    for f in files {
        let tile = match terrain.import(f) {
            Ok(t) => t,
            Err(e) => {
                println!("Not imported: {e:#}");
                failed += 1;
                continue;
            }
        };
        let name = tile_name(tile.0, tile.1);
        println!("Imported {name}");
        let Some(core) = &core else { continue };
        match share::offer(core, &cfg.core_data_dir, &terrain, tile).await {
            Ok(_) => println!("Shared {name} with the other sites through the core"),
            Err(e) => {
                println!("{name} was imported here but not shared: {e:#}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {} files had a problem", files.len());
    }
    Ok(())
}

async fn run(cfg: Config) -> Result<()> {
    let listen = cfg.listen;
    let app = Arc::new(App::new(cfg)?);
    tracing::info!(
        "ridgewarden-planner {} following {}, pages on http://{listen}",
        env!("CARGO_PKG_VERSION"),
        app.core.base()
    );
    spawn_loops(app.clone());
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    axum::serve(listener, web::router(app))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
