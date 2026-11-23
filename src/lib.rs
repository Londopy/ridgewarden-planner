//! ridgewarden-planner: the live AREDN mesh as a graph, what breaks if any site or link
//! dies, terrain predictions calibrated against the links the mesh measures, which
//! candidate or hilltop would add the most redundancy, and GeoJSON and PDF exports.
//!
//! Runs next to a ridgewarden core and builds its view from the core's event feed: the
//! polls of every site with a core, and of the nodes the core crawls. It uses Link
//! Doctor's link analysis, so with the same `fresh_s` the two agree on what is up.

pub mod config;
pub mod fetch;
pub mod geo;
pub mod hills;
pub mod impact;
pub mod inflate;
pub mod itm;
pub mod map;
pub mod net;
pub mod paths;
pub mod pdf;
pub mod predict;
pub mod publish;
pub mod rank;
pub mod record;
pub mod replicas;
pub mod report;
pub mod resilience;
pub mod share;
pub mod terrain;
pub mod web;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use ridgewarden_client::core::Projection;
use ridgewarden_client::mesh::Mesh;
use ridgewarden_client::util::now_ms;
use ridgewarden_client::{CoreClient, open_db};
use ridgewarden_linkdoctor::history::{self, Notes};
use rusqlite::Connection;

use crate::config::Config;
use crate::net::Net;
use crate::predict::Calibration;
use crate::record::Measured;
use crate::terrain::Terrain;

/// Link Doctor's notes projection also creates the link history tables its analysis reads.
pub const PROJECTIONS: &[&dyn Projection] = &[&Mesh, &Notes, &replicas::Replicas, &share::Shared];

const VIEW_TTL: Duration = Duration::from_secs(30);

/// Everything the pages show, built together so they agree.
pub struct View {
    pub net: Net,
    pub measured: Vec<Measured>,
    pub cal: Calibration,
}

impl View {
    /// Analyze the mesh as seen from `here`.
    pub fn build(conn: &Connection, cfg: &Config, terrain: &Terrain, here: &str) -> Result<Self> {
        let (net, measured) = Self::read(conn, cfg, here)?;
        Ok(Self::predict(net, measured, cfg, terrain))
    }

    /// The database part of the analysis, so a shared connection can be let go before
    /// the slow part.
    fn read(conn: &Connection, cfg: &Config, here: &str) -> Result<(Net, Vec<Measured>)> {
        let now = now_ms();
        let net = Net::build(conn, now, cfg.fresh_ms(), here, &cfg.host_sites)?;
        let measured = record::measured(conn, now, &net.pos, cfg.radio.band_mhz)?;
        Ok((net, measured))
    }

    /// Predictions and calibration, which read terrain tiles and run ITM.
    fn predict(net: Net, measured: Vec<Measured>, cfg: &Config, terrain: &Terrain) -> Self {
        let cal = predict::calibrate(&net, &measured, terrain, cfg);
        Self { net, measured, cal }
    }
}

pub struct App {
    pub cfg: Config,
    pub core: CoreClient,
    pub db: Mutex<Connection>,
    pub terrain: Terrain,
    /// whether the core token was readable, so tiles and predictions can be published;
    /// without it the planner is read-only
    pub can_write: bool,
    /// shared tiles that turned out unusable, by blob root
    bad_tiles: Mutex<BTreeSet<String>>,
    /// how many scheduled downloads of each tile have failed since the planner started
    fetch_fails: Mutex<BTreeMap<(i32, i32), u32>>,
    /// the last analysis, reused for a short while so clicking around the map stays quick
    view: Mutex<Option<(Instant, Arc<View>)>>,
    here: Mutex<Option<String>>,
}

impl App {
    pub fn new(cfg: Config) -> Result<Self> {
        let (core, can_write) = match CoreClient::new(&cfg.core_url, Some(&cfg.token_file)) {
            Ok(c) => (c, true),
            Err(e) => {
                tracing::warn!(
                    "read-only: terrain tiles and predictions won't be shared with other sites: {e:#}"
                );
                (CoreClient::new(&cfg.core_url, None)?, false)
            }
        };
        let db = open_db(&cfg.db_path(), PROJECTIONS)?;
        db.execute_batch(publish::SCHEMA)?;
        Ok(Self {
            terrain: Terrain::new(&cfg.terrain_dir()),
            cfg,
            core,
            can_write,
            bad_tiles: Mutex::new(BTreeSet::new()),
            fetch_fails: Mutex::new(BTreeMap::new()),
            db: Mutex::new(db),
            view: Mutex::new(None),
            here: Mutex::new(None),
        })
    }

    pub fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This site's node name, or "" before the core has polled it.
    pub async fn here(&self) -> String {
        if let Some(h) = self.here.lock().unwrap().clone() {
            return h;
        }
        let node = self.core.whoami().await.map(|w| w.node).unwrap_or_default();
        if !node.is_empty() {
            *self.here.lock().unwrap() = Some(node.clone());
        }
        node
    }

    /// The analysis of the whole mesh, at most `VIEW_TTL` old.
    pub fn view(&self, here: &str) -> Result<Arc<View>> {
        let mut cache = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = cache.as_ref()
            && at.elapsed() < VIEW_TTL
            && v.net.here == here
        {
            return Ok(v.clone());
        }
        let (net, measured) = View::read(&self.db(), &self.cfg, here)?;
        let v = Arc::new(View::predict(net, measured, &self.cfg, &self.terrain));
        *cache = Some((Instant::now(), v.clone()));
        Ok(v)
    }

    pub fn is_bad(&self, root: &str) -> bool {
        self.bad_tiles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(root)
    }

    pub fn mark_bad(&self, root: &str) {
        self.bad_tiles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.to_string());
    }

    /// Drop the cached analysis, after new terrain arrived.
    pub fn forget_view(&self) {
        *self.view.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// `App::view` off the async threads: building it scans the database and predicts every
/// measured link.
pub async fn view(app: &Arc<App>, here: &str) -> Result<Arc<View>> {
    let (a, h) = (app.clone(), here.to_string());
    tokio::task::spawn_blocking(move || a.view(&h)).await?
}

/// Follow the core's feed, keep the link history rolled up and pruned, and pick up
/// terrain other sites shared, forever.
pub fn spawn_loops(app: Arc<App>) {
    let a = app.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = ridgewarden_client::follow(&a.core, &a.db, PROJECTIONS).await {
                tracing::warn!("following the core: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
    let a = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(120)).await;
        loop {
            if let Err(e) = history::rollup(&a.db(), now_ms()) {
                tracing::warn!("rolling up link history: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    if app.cfg.terrain.fetch {
        let a = app.clone();
        tokio::spawn(async move {
            // positions arrive with the first polls; give them time
            tokio::time::sleep(Duration::from_secs(300)).await;
            loop {
                let wait = match download_round(&a).await {
                    Ok(true) => 6 * 3600,
                    // no positions yet: look again soon rather than in six hours
                    Ok(false) => 600,
                    Err(e) => {
                        tracing::warn!("downloading terrain: {e:#}");
                        6 * 3600
                    }
                };
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
        });
    }
    if !app.can_write {
        return;
    }
    let a = app.clone();
    tokio::spawn(async move {
        // let the feed catch up first, so predictions start from the full history
        tokio::time::sleep(Duration::from_secs(180)).await;
        loop {
            match publish_round(&a).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("{n} link predictions published"),
                Err(e) => tracing::warn!("publishing predictions: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(900)).await;
        }
    });
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            if let Err(e) = terrain_round(&app).await {
                tracing::warn!("sharing terrain: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    });
}

/// Take tiles other sites shared, and offer any tile here that never reached the mesh,
/// such as one whose share failed when it was downloaded.
async fn terrain_round(app: &Arc<App>) -> Result<()> {
    let here = app.here().await;
    let v = view(app, &here).await?;
    if app.cfg.terrain.fetch_shared && share::fetch_round(app, &v.net).await? > 0 {
        app.forget_view();
    }
    if !app.cfg.terrain.share {
        return Ok(());
    }
    let shared = share::shared(&app.db())?;
    let need = share::needed(&app.cfg, &v.net.pos);
    for t in share::unshared(&need, &app.terrain, &shared) {
        let name = terrain::tile_name(t.0, t.1);
        // one tile that can't be offered mustn't hold up the rest
        match share::offer(&app.core, &app.cfg.core_data_dir, &app.terrain, t).await {
            Ok(_) => tracing::info!("terrain tile {name} offered to the other sites"),
            Err(e) => tracing::warn!("offering terrain tile {name}: {e:#}"),
        }
    }
    Ok(())
}

async fn publish_round(app: &Arc<App>) -> Result<usize> {
    let here = app.here().await;
    let v = view(app, &here).await?;
    let due = publish::due(&app.db(), &v.cal, &app.cfg, now_ms())?;
    for d in &due {
        app.core.append(publish::KIND, publish::payload(d)).await?;
        publish::record(&app.db(), d, now_ms())?;
    }
    Ok(due.len())
}

/// Download the tiles this mesh needs that no site has, on a site set up to fetch.
/// Returns false while no site has a position, so there is nothing to work from yet.
async fn download_round(app: &Arc<App>) -> Result<bool> {
    let here = app.here().await;
    let v = view(app, &here).await?;
    let need = share::needed(&app.cfg, &v.net.pos);
    if need.is_empty() {
        return Ok(false);
    }
    if need.len() > app.cfg.terrain.max_tiles {
        tracing::warn!(
            "not downloading terrain: the mesh needs {} tiles, more than terrain.max_tiles ({}); \
             a site may be reporting a position far from the rest",
            need.len(),
            app.cfg.terrain.max_tiles
        );
        return Ok(true);
    }
    let tiles = to_download(app, &need)?;
    if tiles.is_empty() {
        return Ok(true);
    }
    let f = fetch::Fetcher::new(&app.cfg.terrain.source)?;
    let core = (app.cfg.terrain.share && app.can_write)
        .then_some((&app.core, app.cfg.core_data_dir.as_path()));
    let mut stored = 0;
    let mut log = |t: (i32, i32), outcome: &fetch::Outcome| {
        let name = terrain::tile_name(t.0, t.1);
        let mut fails = app.fetch_fails.lock().unwrap_or_else(|e| e.into_inner());
        match outcome {
            fetch::Outcome::Stored(Ok(())) => {
                stored += 1;
                fails.remove(&t);
                tracing::info!("terrain tile {name} downloaded and shared");
            }
            fetch::Outcome::Stored(Err(why)) => {
                stored += 1;
                fails.remove(&t);
                tracing::warn!("terrain tile {name} downloaded; not shared yet: {why}");
            }
            fetch::Outcome::Failed(why) => {
                *fails.entry(t).or_default() += 1;
                tracing::warn!("terrain tile {name}: {why}");
            }
            fetch::Outcome::Skipped => {
                tracing::warn!("terrain tile {name} not tried: the source can't be reached")
            }
        }
    };
    f.fetch_all(&tiles, &app.terrain, core, &mut log).await;
    if stored > 0 {
        app.forget_view();
    }
    Ok(true)
}

/// The tiles one scheduled round downloads: missing here, not on their way from another
/// site, and those that failed least first.
fn to_download(app: &App, need: &BTreeSet<(i32, i32)>) -> Result<Vec<(i32, i32)>> {
    let shared = share::arriving(&app.db(), &app.cfg.terrain, app.can_write, |root| {
        app.is_bad(root)
    })?;
    let fails = app.fetch_fails.lock().unwrap_or_else(|e| e.into_inner());
    Ok(fetch::wanted(
        need,
        &app.terrain,
        &shared,
        &fails,
        app.cfg.terrain.max_fetch,
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::share::{Shared, TILE};
    use ridgewarden_client::mesh::testing::Fake;
    use serde_json::json;

    /// A planner on a scratch folder with no core token, so read-only until a test says
    /// otherwise.
    pub fn app(dir: &std::path::Path) -> App {
        let mut cfg: Config = toml::from_str("").unwrap();
        cfg.data_dir = dir.join("data");
        cfg.token_file = dir.join("no-token");
        cfg.core_url = "http://127.0.0.1:9".into();
        App::new(cfg).unwrap()
    }

    /// Make the app show `net` without asking the core or reading the feed.
    pub fn showing(app: &App, net: Net) {
        *app.here.lock().unwrap() = Some(net.here.clone());
        let v = View::predict(net, vec![], &app.cfg, &app.terrain);
        *app.view.lock().unwrap() = Some((Instant::now(), Arc::new(v)));
    }

    #[test]
    fn the_service_fetches_what_it_cant_take_from_other_sites() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path());
        let mut l = Fake::new(vec![Box::new(Shared)]);
        let root = "a".repeat(64);
        l.add(
            TILE,
            json!({"name": "N35W121", "root": root, "size": 10}),
            crate::net::tests::NOW,
        );
        a.db = Mutex::new(l.conn);
        let need: BTreeSet<(i32, i32)> = [(35, -121), (36, -121)].into();
        assert_eq!(
            to_download(&a, &need).unwrap().len(),
            2,
            "without the token the shared tile can't be asked for"
        );
        a.can_write = true;
        assert_eq!(to_download(&a, &need).unwrap(), vec![(36, -121)]);
        a.mark_bad(&root);
        assert_eq!(
            to_download(&a, &need).unwrap().len(),
            2,
            "a shared copy that was unusable has to be fetched"
        );
        a.cfg.terrain.fetch_shared = false;
        a.bad_tiles.lock().unwrap().clear();
        assert_eq!(to_download(&a, &need).unwrap().len(), 2);
    }
}
