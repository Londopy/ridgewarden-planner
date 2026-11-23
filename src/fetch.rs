//! Downloading terrain tiles from the internet, at a site that has it: one tile at a time,
//! with a pause between them, retries that resume where a broken download stopped, and a
//! size cap. Every tile is checked before it is stored, then offered to the other sites
//! over the mesh, so the other sites get it from there instead of downloading it too.
//! Nothing is fetched unless the operator runs `terrain fetch` or sets
//! `[terrain] fetch = true`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, ETAG, HeaderValue, IF_RANGE, RANGE};
use ridgewarden_client::CoreClient;

use crate::share;
use crate::terrain::{Terrain, tile_name};

/// A gzipped 1 arc-second tile is well under this; anything bigger isn't a tile.
const MAX_BYTES: usize = 30_000_000;
/// After this many tiles in a row that couldn't even connect, the internet is gone.
const GIVE_UP_AFTER: usize = 3;

pub struct Fetcher {
    http: reqwest::Client,
    source: String,
    /// the wait before the first retry; each later one waits four times longer
    pub retry_delay: Duration,
    /// the pause between tiles, to go easy on the source
    pub pause: Duration,
    /// tries per tile before giving up on it
    pub attempts: u32,
    /// the longest one try may take, a slow trickle included
    pub deadline: Duration,
}

/// What became of one tile.
#[derive(Debug)]
pub enum Outcome {
    /// stored here; and shared with the other sites, or why not
    Stored(Result<(), String>),
    Failed(String),
    /// not tried: the tiles before it couldn't reach the source at all
    Skipped,
}

/// Whether an error came from not reaching the source at all.
fn unreachable(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<reqwest::Error>())
        .any(|r| r.is_connect() || r.is_timeout())
}

/// A transfer error, without the URL reqwest would put in it: the query may carry a key.
fn bare(e: reqwest::Error) -> anyhow::Error {
    anyhow::Error::new(e.without_url())
}

/// The first byte a 206 answer starts at and the whole file's size, from
/// "bytes 1000-1999/2000".
fn range(resp: &reqwest::Response) -> Option<(usize, Option<usize>)> {
    let v = resp.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    let (span, total) = v.strip_prefix("bytes ")?.split_once('/')?;
    let start = span.split('-').next()?.trim().parse().ok()?;
    Some((start, total.trim().parse().ok()))
}

/// A URL fit to show: no user name or password, query or fragment, any of which may
/// carry a key.
pub fn display(url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or("");
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = host.rsplit('@').next().unwrap_or(host);
            format!("{scheme}://{host}{path}")
        }
        None => url.to_string(),
    }
}

/// What one try at a download came to.
enum Step {
    Done,
    /// worth another try, resuming from what has arrived
    Again(anyhow::Error),
}

/// What a download has gathered so far, kept across tries.
#[derive(Default)]
struct Partial {
    buf: Vec<u8>,
    /// the file's size, when the server said
    total: Option<usize>,
    /// the server's tag for this version of the file, so a resume can't splice two versions
    etag: Option<HeaderValue>,
}

impl Fetcher {
    pub fn new(source: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .user_agent(concat!("ridgewarden-planner/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            http,
            source: source.to_string(),
            retry_delay: Duration::from_secs(5),
            pause: Duration::from_secs(2),
            attempts: 4,
            deadline: Duration::from_secs(20 * 60),
        })
    }

    pub fn url(&self, (lat, lon): (i32, i32)) -> String {
        let name = tile_name(lat, lon);
        self.source
            .replace("{dir}", &name[..3])
            .replace("{name}", &name)
    }

    /// The tile's URL for messages.
    pub fn shown(&self, tile: (i32, i32)) -> String {
        display(&self.url(tile))
    }

    /// Download one tile, resuming a broken or short download with a Range request when
    /// the server allows it.
    pub async fn get(&self, tile: (i32, i32)) -> Result<Vec<u8>> {
        let shown = self.shown(tile);
        let mut part = Partial::default();
        let mut last = None;
        for attempt in 0..self.attempts {
            if attempt > 0 {
                tokio::time::sleep(self.retry_delay * 4u32.pow(attempt - 1)).await;
            }
            let step = tokio::time::timeout(self.deadline, self.attempt(tile, &shown, &mut part));
            match step.await {
                Ok(Ok(Step::Done)) => return Ok(part.buf),
                Ok(Ok(Step::Again(e))) => last = Some(e),
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    last = Some(anyhow!(
                        "{shown} took longer than {} minutes",
                        self.deadline.as_secs() / 60
                    ))
                }
            }
        }
        Err(last
            .unwrap_or_else(|| anyhow!("no answer"))
            .context(format!(
                "giving up on {shown} after {} tries",
                self.attempts
            )))
    }

    async fn attempt(&self, tile: (i32, i32), shown: &str, part: &mut Partial) -> Result<Step> {
        let mut req = self.http.get(self.url(tile));
        if !part.buf.is_empty() {
            req = req.header(RANGE, format!("bytes={}-", part.buf.len()));
            if let Some(tag) = &part.etag {
                req = req.header(IF_RANGE, tag.clone());
            }
        }
        let mut resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return Ok(Step::Again(bare(e))),
        };
        match resp.status() {
            StatusCode::NOT_FOUND => bail!("{shown} isn't there (404); check [terrain] source"),
            StatusCode::PARTIAL_CONTENT => match range(&resp) {
                Some((start, total)) if start == part.buf.len() => {
                    part.total = total.or(part.total);
                }
                _ => {
                    // the server can't continue from where we stopped: start over
                    part.buf.clear();
                    return Ok(Step::Again(anyhow!("{shown} couldn't resume the download")));
                }
            },
            StatusCode::RANGE_NOT_SATISFIABLE => {
                part.buf.clear();
                return Ok(Step::Again(anyhow!("{shown} couldn't resume the download")));
            }
            StatusCode::OK => {
                part.buf.clear();
                part.total = resp.content_length().map(|l| l as usize);
                part.etag = resp.headers().get(ETAG).cloned();
            }
            s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS => {
                return Ok(Step::Again(anyhow!("{shown} answered {s}")));
            }
            s => bail!("{shown} answered {s}"),
        }
        if let Some(len) = resp.content_length()
            && part.buf.len() + len as usize > MAX_BYTES
        {
            bail!("{shown} is {len} bytes, more than any tile");
        }
        loop {
            match resp.chunk().await {
                Ok(Some(c)) => {
                    part.buf.extend_from_slice(&c);
                    if part.buf.len() > MAX_BYTES {
                        bail!("{shown} is more than {MAX_BYTES} bytes, more than any tile");
                    }
                }
                Ok(None) => {
                    return Ok(match part.total {
                        Some(t) if part.buf.len() < t => Step::Again(anyhow!(
                            "{shown} stopped at {} of {t} bytes",
                            part.buf.len()
                        )),
                        _ => Step::Done,
                    });
                }
                Err(e) => return Ok(Step::Again(bare(e))),
            }
        }
    }

    /// Download, check and store each tile, then offer it to the other sites when `core`
    /// is given. `on_each` hears about each tile as it is done. Stops trying once several
    /// tiles in a row couldn't reach the source at all.
    pub async fn fetch_all(
        &self,
        tiles: &[(i32, i32)],
        terrain: &Terrain,
        core: Option<(&CoreClient, &Path)>,
        on_each: &mut (dyn FnMut((i32, i32), &Outcome) + Send),
    ) -> Vec<((i32, i32), Outcome)> {
        let mut out = vec![];
        let mut offline = 0;
        for (i, &tile) in tiles.iter().enumerate() {
            if offline >= GIVE_UP_AFTER {
                on_each(tile, &Outcome::Skipped);
                out.push((tile, Outcome::Skipped));
                continue;
            }
            if i > 0 {
                tokio::time::sleep(self.pause).await;
            }
            let outcome = match self.get(tile).await {
                Err(e) => {
                    offline = if unreachable(&e) { offline + 1 } else { 0 };
                    Outcome::Failed(format!("{e:#}"))
                }
                Ok(bytes) => {
                    offline = 0;
                    // unzipping and checking 26 MB takes a moment; keep it off the async threads
                    match tokio::task::block_in_place(|| terrain.store(tile.0, tile.1, &bytes)) {
                        Err(e) => {
                            Outcome::Failed(format!("the download isn't a usable tile: {e:#}"))
                        }
                        Ok(()) => Outcome::Stored(match core {
                            Some((c, dir)) => share::offer(c, dir, terrain, tile)
                                .await
                                .map(|_| ())
                                .map_err(|e| format!("{e:#}")),
                            None => Err("sharing is off or the core token isn't readable".into()),
                        }),
                    }
                }
            };
            on_each(tile, &outcome);
            out.push((tile, outcome));
        }
        out
    }
}

/// Tiles this mesh needs that are neither here nor shared by another site, at most `max`,
/// those that failed fewest times first so a tile that never downloads can't hold up the rest.
pub fn wanted(
    need: &BTreeSet<(i32, i32)>,
    terrain: &Terrain,
    shared: &BTreeMap<(i32, i32), share::SharedTile>,
    fails: &BTreeMap<(i32, i32), u32>,
    max: usize,
) -> Vec<(i32, i32)> {
    let mut out: Vec<(i32, i32)> = need
        .iter()
        .filter(|t| !terrain.has(t.0, t.1) && !shared.contains_key(t))
        .copied()
        .collect();
    out.sort_by_key(|t| fails.get(t).copied().unwrap_or(0));
    out.truncate(max);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// What the test server does with the nth request for a path.
    type Script = Arc<dyn Fn(&str, usize, &str) -> Vec<u8> + Send + Sync>;

    /// A bare HTTP/1.1 server, so the tests can send broken responses on purpose.
    async fn serve(script: Script) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let script = script.clone();
                let n = count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut req = vec![0u8; 4096];
                    let k = s.read(&mut req).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req[..k]).to_string();
                    let path = req.split(' ').nth(1).unwrap_or("").to_string();
                    let _ = s.write_all(&script(&path, n, &req)).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        format!("http://{addr}/skadi/{{dir}}/{{name}}.hgt.gz")
    }

    fn response(status: &str, body: &[u8], declared: usize) -> Vec<u8> {
        let mut r =
            format!("HTTP/1.1 {status}\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n")
                .into_bytes();
        r.extend_from_slice(body);
        r
    }

    fn tile_gz() -> Vec<u8> {
        std::fs::read("tests/data/n36w121.hgt.gz").unwrap()
    }

    fn fetcher(url: &str) -> Fetcher {
        let mut f = Fetcher::new(url).unwrap();
        f.retry_delay = Duration::from_millis(10);
        f.pause = Duration::from_millis(1);
        f
    }

    #[test]
    fn wants_only_tiles_nobody_has_up_to_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let terrain = Terrain::new(dir.path());
        terrain
            .store(35, -121, &crate::terrain::tests::synthetic(|_, _| 10))
            .unwrap();
        let shared: BTreeMap<(i32, i32), share::SharedTile> = [(
            (35, -122),
            share::SharedTile {
                root: "a".repeat(64),
                size: 1,
                call: "N0CALL".into(),
            },
        )]
        .into();
        let need: BTreeSet<(i32, i32)> = [(35, -121), (35, -122), (36, -121), (36, -122)].into();
        let none = BTreeMap::new();
        assert_eq!(
            wanted(&need, &terrain, &shared, &none, 10),
            vec![(36, -122), (36, -121)]
        );
        assert_eq!(wanted(&need, &terrain, &shared, &none, 1).len(), 1);
        let fails = [((36, -122), 2)].into();
        assert_eq!(
            wanted(&need, &terrain, &shared, &fails, 1),
            vec![(36, -121)],
            "a tile that keeps failing goes to the back"
        );
    }

    #[test]
    fn urls_follow_the_skadi_layout() {
        let f = Fetcher::new(&crate::config::TerrainCfg::default().source).unwrap();
        assert_eq!(
            f.url((35, -121)),
            "https://s3.amazonaws.com/elevation-tiles-prod/skadi/N35/N35W121.hgt.gz"
        );
        assert!(f.url((-1, 5)).ends_with("/S01/S01E005.hgt.gz"));
    }

    fn partial(body: &[u8], start: usize, total: usize) -> Vec<u8> {
        let mut r = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{total}\r\nConnection: close\r\n\r\n",
            body.len(),
            total - 1
        )
        .into_bytes();
        r.extend_from_slice(body);
        r
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetches_checks_stores_and_reports_each_tile() {
        let gz = tile_gz();
        let url = serve(Arc::new(move |path, _, _| match path {
            "/skadi/N35/N35W121.hgt.gz" => response("200 OK", &gz, gz.len()),
            "/skadi/N36/N36W121.hgt.gz" => response("200 OK", &gz[..gz.len() / 2], gz.len() / 2),
            "/skadi/N37/N37W121.hgt.gz" => response("200 OK", b"<html>oops</html>", 17),
            _ => response("404 Not Found", b"", 0),
        }))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let terrain = Terrain::new(dir.path());
        let mut heard = vec![];
        let got = fetcher(&url)
            .fetch_all(
                &[(35, -121), (36, -121), (37, -121), (38, -121)],
                &terrain,
                None,
                &mut |t, _| heard.push(t),
            )
            .await;
        assert_eq!(heard.len(), 4, "told about each tile as it went");
        assert!(
            matches!(got[0].1, Outcome::Stored(Err(_))),
            "stored, not shared"
        );
        assert!(terrain.has(35, -121));
        assert!(
            matches!(&got[1].1, Outcome::Failed(e) if e.contains("usable")),
            "{:?}",
            got[1]
        );
        assert!(matches!(got[2].1, Outcome::Failed(_)), "{:?}", got[2]);
        assert!(
            matches!(&got[3].1, Outcome::Failed(e) if e.contains("404")),
            "{:?}",
            got[3]
        );
        assert_eq!(
            terrain.list().unwrap(),
            [(35, -121)].into(),
            "nothing bad was stored"
        );
    }

    #[tokio::test]
    async fn a_broken_download_resumes_where_it_stopped() {
        let gz = tile_gz();
        let half = gz.len() / 2;
        let ranges = Arc::new(std::sync::Mutex::new(vec![]));
        let seen = ranges.clone();
        let url = serve(Arc::new(move |_, n, req| {
            if n == 0 {
                // promises the whole file, sends half, hangs up
                response("200 OK", &gz[..half], gz.len())
            } else {
                let range = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .unwrap_or("")
                    .to_string();
                seen.lock().unwrap().push(range);
                partial(&gz[half..], half, gz.len())
            }
        }))
        .await;
        let got = fetcher(&url).get((35, -121)).await.unwrap();
        assert_eq!(got, tile_gz());
        assert_eq!(
            ranges.lock().unwrap()[0].to_ascii_lowercase(),
            format!("range: bytes={half}-")
        );
    }

    #[tokio::test]
    async fn a_range_the_server_cant_serve_starts_over() {
        let gz = tile_gz();
        let half = gz.len() / 2;
        let url = serve(Arc::new(move |_, n, _| match n {
            0 => response("200 OK", &gz[..half], gz.len()),
            1 => response("416 Range Not Satisfiable", b"", 0),
            _ => response("200 OK", &gz, gz.len()),
        }))
        .await;
        assert_eq!(fetcher(&url).get((35, -121)).await.unwrap(), tile_gz());
    }

    #[test]
    fn messages_leave_out_anything_that_may_hold_a_key() {
        let f = Fetcher::new("https://user:pw@mirror.example/{name}.hgt.gz?key=secret#k").unwrap();
        assert_eq!(f.shown((35, -121)), "https://mirror.example/N35W121.hgt.gz");
        assert!(f.url((35, -121)).ends_with("?key=secret#k"));
        assert_eq!(
            display("https://a@b@mirror.example"),
            "https://mirror.example"
        );
        assert_eq!(
            display("/srv/tiles/{name}.hgt.gz"),
            "/srv/tiles/{name}.hgt.gz"
        );
    }

    #[tokio::test]
    async fn failures_dont_repeat_the_key() {
        let port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut f = fetcher(&format!(
            "http://127.0.0.1:{port}/{{name}}.hgt.gz?key=SECRET"
        ));
        f.attempts = 1;
        let refused = f.get((35, -121)).await.unwrap_err();
        let url = serve(Arc::new(|_, _, _| response("200 OK", b"cut", 1000))).await;
        let mut f = fetcher(&format!("{url}?key=SECRET"));
        f.attempts = 1;
        let cut = f.get((35, -121)).await.unwrap_err();
        for e in [refused, cut] {
            for text in [format!("{e:#}"), format!("{e:?}")] {
                assert!(!text.contains("key=") && !text.contains("SECRET"), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn a_resume_that_ends_short_carries_on() {
        let gz = tile_gz();
        let (half, three) = (gz.len() / 2, gz.len() * 3 / 4);
        let reqs = Arc::new(std::sync::Mutex::new(vec![]));
        let seen = reqs.clone();
        let url = serve(Arc::new(move |_, n, req| {
            seen.lock().unwrap().push(req.to_ascii_lowercase());
            match n {
                0 => {
                    let mut r = format!(
                        "HTTP/1.1 200 OK
Content-Length: {}
ETag: \"v1\"
Connection: close

",
                        gz.len()
                    )
                    .into_bytes();
                    r.extend_from_slice(&gz[..half]);
                    r
                }
                // a clean body that stops a quarter short of the total it names
                1 => partial(&gz[half..three], half, gz.len()),
                _ => partial(&gz[three..], three, gz.len()),
            }
        }))
        .await;
        assert_eq!(fetcher(&url).get((35, -121)).await.unwrap(), tile_gz());
        let reqs = reqs.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[1].contains("if-range: \"v1\""), "{}", reqs[1]);
        assert!(
            reqs[2].contains(&format!("range: bytes={three}-")),
            "{}",
            reqs[2]
        );
    }

    #[tokio::test]
    async fn a_file_with_no_length_is_capped_while_it_streams() {
        let url = serve(Arc::new(|_, _, _| {
            let mut r = b"HTTP/1.1 200 OK
Connection: close

"
            .to_vec();
            r.resize(r.len() + 31_000_000, b'x');
            r
        }))
        .await;
        let e = fetcher(&url).get((35, -121)).await.unwrap_err();
        assert!(e.to_string().contains("more than any tile"), "{e:#}");
    }

    #[tokio::test]
    async fn a_try_that_hangs_runs_out_of_time() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = vec![];
            while let Ok((s, _)) = l.accept().await {
                held.push(s);
            }
        });
        let mut f = fetcher(&format!("http://{addr}/{{name}}.hgt.gz"));
        f.deadline = Duration::from_millis(100);
        f.attempts = 2;
        let e = f.get((35, -121)).await.unwrap_err();
        assert!(format!("{e:#}").contains("took longer"), "{e:#}");
    }

    #[tokio::test]
    async fn a_resume_from_the_wrong_place_starts_over() {
        let gz = tile_gz();
        let half = gz.len() / 2;
        let url = serve(Arc::new(move |_, n, _| match n {
            0 => response("200 OK", &gz[..half], gz.len()),
            // answers the range request from byte 0 instead
            1 => partial(&gz, 0, gz.len()),
            _ => response("200 OK", &gz, gz.len()),
        }))
        .await;
        assert_eq!(fetcher(&url).get((35, -121)).await.unwrap(), tile_gz());
    }

    #[tokio::test]
    async fn retries_server_errors_gives_up_and_refuses_oversized_files() {
        let gz = tile_gz();
        let url = serve(Arc::new(move |path, n, _| match path {
            "/skadi/N35/N35W121.hgt.gz" if n == 0 => response("503 Service Unavailable", b"", 0),
            "/skadi/N35/N35W121.hgt.gz" => response("200 OK", &gz, gz.len()),
            "/skadi/N37/N37W121.hgt.gz" => response("503 Service Unavailable", b"", 0),
            _ => response("200 OK", b"", 100_000_000),
        }))
        .await;
        let f = fetcher(&url);
        assert_eq!(f.get((35, -121)).await.unwrap(), tile_gz());
        let e = f.get((36, -121)).await.unwrap_err();
        assert!(e.to_string().contains("more than any tile"), "{e:#}");
        let e = f.get((37, -121)).await.unwrap_err();
        assert!(format!("{e:#}").contains("after 4 tries"), "{e:#}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stops_trying_when_the_source_cant_be_reached() {
        // a port nothing listens on
        let port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut f = fetcher(&format!("http://127.0.0.1:{port}/{{name}}.hgt.gz"));
        // a refused connection takes a couple of seconds on some systems
        f.attempts = 1;
        let dir = tempfile::tempdir().unwrap();
        let tiles: Vec<(i32, i32)> = (30..36).map(|lat| (lat, -121)).collect();
        let got = f
            .fetch_all(&tiles, &Terrain::new(dir.path()), None, &mut |_, _| {})
            .await;
        assert!(
            got[..GIVE_UP_AFTER]
                .iter()
                .all(|(_, o)| matches!(o, Outcome::Failed(_)))
        );
        assert!(
            got[GIVE_UP_AFTER..]
                .iter()
                .all(|(_, o)| matches!(o, Outcome::Skipped))
        );
    }
}
