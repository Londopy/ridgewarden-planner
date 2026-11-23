//! The report, as a PDF and as plain text from the same content: the mesh as it is, what
//! one failure would cut off, how many link failures it takes to cut each site off, how far the
//! predictions are off, and the candidate sites ranked. Plain numbers for a grant writer.

use std::collections::BTreeSet;

use ridgewarden_client::util::short_time;
use ridgewarden_linkdoctor::links::LinkState;

use crate::View;
use crate::config::Config;
use crate::impact::{self, Scenario, list};
use crate::pdf::{self, Page, Writer};
use crate::rank::{Predictor, Ranked, Spofs};
use crate::terrain::Terrain;

/// Sites and links drawn in a box on the current page.
fn map(w: &mut Writer, v: &View, cfg: &Config) {
    let net = &v.net;
    let pts: Vec<(&String, crate::net::Pos)> = net
        .sites
        .iter()
        .filter_map(|s| Some((s, *net.pos.get(s)?)))
        .collect();
    let Some(lat_min) = pts.iter().map(|p| p.1.lat).reduce(f64::min) else {
        return;
    };
    let lat_max = pts.iter().map(|p| p.1.lat).fold(lat_min, f64::max);
    let lon_min = pts.iter().map(|p| p.1.lon).fold(f64::INFINITY, f64::min);
    let lon_max = pts
        .iter()
        .map(|p| p.1.lon)
        .fold(f64::NEG_INFINITY, f64::max);
    let k = ((lat_min + lat_max) / 2.0).to_radians().cos();
    let (bw, bh) = (pdf::W - 2.0 * pdf::MARGIN, 300.0);
    let pad = 24.0;
    let sx = (bw - 2.0 * pad - 90.0) / ((lon_max - lon_min) * k).max(1e-3);
    let sy = (bh - 2.0 * pad) / (lat_max - lat_min).max(1e-3);
    let s = sx.min(sy);
    w.room(bh + 10.0);
    // centred across the box, labels included
    let used = ((lon_max - lon_min) * k * s + 2.0 * pad + 90.0).min(bw);
    let (x0, y0) = (pdf::MARGIN + (bw - used) / 2.0, w.y - bh);
    let xy = |p: crate::net::Pos| {
        (
            x0 + pad + (p.lon - lon_min) * k * s,
            y0 + pad + (p.lat - lat_min) * s,
        )
    };
    let bridges: BTreeSet<_> = net.topo.bridges.iter().map(|(e, _)| e).collect();
    let page: &mut Page = w.page();
    page.gray(0.0);
    page.rect((pdf::MARGIN, y0), (bw, bh));
    for p in &net.pairs {
        if let (Some(a), Some(b)) = (net.pos.get(&p.a), net.pos.get(&p.b)) {
            let thick = if bridges.contains(&p.edge()) {
                2.5
            } else {
                1.0
            };
            page.gray(if p.state == LinkState::Down { 0.6 } else { 0.2 });
            page.line(xy(*a), xy(*b), thick, p.state != LinkState::Up);
        }
    }
    page.gray(0.0);
    for (site, p) in &pts {
        let (x, y) = xy(*p);
        page.dot((x, y), 3.5);
        page.text(x + 6.0, y - 3.0, 8.0, false, &cfg.label(site));
    }
    w.y = y0 - 8.0;
    w.para(
        "Thick lines are links that are single points of failure; dashed lines are links \
         with no fresh data (light) or down (lighter).",
        8.0,
        false,
    );
}

/// One piece of the report; the PDF and the text each lay these out their own way.
pub enum Block {
    Title(String),
    Heading(String),
    /// a candidate's name
    Item(String),
    Para(String),
    /// details in smaller print
    Small(String),
    Map,
}

fn candidate(out: &mut Vec<Block>, cfg: &Config, i: usize, r: &Ranked) {
    let l = |n: &str| cfg.label(n);
    out.push(Block::Item(format!("{}. {}", i + 1, r.cand.name)));
    let mut facts = vec![format!("{:.4}, {:.4}", r.cand.lat, r.cand.lon)];
    facts.extend(r.cand.access.map(|a| a.word().to_string()));
    facts.extend(r.cand.power.map(|p| p.word().to_string()));
    facts.extend(r.cand.lease.map(|x| x.word().to_string()));
    if !r.cand.owner.is_empty() {
        facts.push(format!("owner {}", r.cand.owner));
    }
    out.push(Block::Small(facts.join("; ")));
    let names = |s: &BTreeSet<String>| list(&s.iter().map(|n| l(n)).collect::<Vec<_>>());
    out.push(Block::Para(if r.protected.is_empty() {
        "Protects no site from a single failure.".to_string()
    } else {
        format!("Protects {} from any single failure.", names(&r.protected))
    }));
    out.push(Block::Para(format!(
        "Removes {} single point{} of failure.",
        r.removed(),
        if r.removed() == 1 { "" } else { "s" }
    )));
    for link in &r.links {
        let km = link
            .km
            .map_or("position unknown".to_string(), |k| format!("{k:.1} km"));
        let pred = match &link.guess {
            Some(g) => format!(
                "{}, {}{}",
                g.pred.mode_word(),
                g.words(),
                if link.counted {
                    ""
                } else {
                    "; too weak, not counted"
                }
            ),
            None => "no terrain prediction".into(),
        };
        out.push(Block::Small(format!(
            "Link to {}: {km}; {pred}.",
            l(&link.site)
        )));
    }
}

fn resilience(out: &mut Vec<Block>, v: &View, cfg: &Config) {
    let l = |n: &str| cfg.label(n);
    let r = crate::resilience::resilience(&v.net);
    out.push(Block::Heading(
        "How many link failures cut each site off".into(),
    ));
    out.push(Block::Para(r.summary(&l)));
    out.push(Block::Small(
        "Independent paths share no link, but they may pass through the same site; site \
         failures are in the single points of failure above. A route's percentage is the \
         chance a packet gets through end to end, counting a link with no quality reading as \
         90% and none as less than 1%. One smallest cut is listed per site, so another pair \
         may cut the same site off too."
            .into(),
    ));
    let Some(from) = &r.from else {
        out.push(Block::Para(
            "This site's node isn't known yet, so there are no per-site numbers.".into(),
        ));
        return;
    };
    for (cut, lost) in &r.pairs {
        let links: Vec<String> = cut
            .iter()
            .map(|(a, b)| format!("{} - {}", l(a), l(b)))
            .collect();
        let sites: Vec<String> = lost.iter().map(|n| l(n)).collect();
        out.push(Block::Para(format!(
            "Losing both {} cuts {} off from {}, though neither alone does.",
            list(&links),
            list(&sites),
            l(from)
        )));
    }
    for s in &r.sites {
        let route = match &s.route {
            Some(rt) => format!(
                "most reliable route {:.0}% end to end over {} hop{} ({})",
                rt.quality * 100.0,
                rt.hops(),
                if rt.hops() == 1 { "" } else { "s" },
                rt.via.iter().map(|n| l(n)).collect::<Vec<_>>().join(", ")
            ),
            None => "not reachable now".into(),
        };
        out.push(Block::Small(format!(
            "{}: {} independent path{} from {}; {route}.",
            l(&s.site),
            s.paths,
            if s.paths == 1 { "" } else { "s" },
            l(from)
        )));
    }
}

/// The report's content.
pub fn blocks(v: &View, cfg: &Config, ranked: &[Ranked]) -> Vec<Block> {
    let net = &v.net;
    let l = |n: &str| cfg.label(n);
    let mut w: Vec<Block> = vec![Block::Title("Mesh plan".into())];
    w.push(Block::Small(format!(
        "Generated {} by ridgewarden-planner from the live mesh, judged from {}.",
        short_time(net.now),
        net.anchor()
            .map(l)
            .unwrap_or_else(|| "the largest part of the mesh".into())
    )));
    let up = net
        .pairs
        .iter()
        .filter(|p| p.state == LinkState::Up)
        .count();
    let spofs = Spofs::of(&net.topo.graph, None);
    let exposed = spofs.exposed();
    w.push(Block::Heading("The mesh now".into()));
    w.push(Block::Para(format!(
        "{} sites and {} links, {up} of them up now. {} sites and {} links are single \
             points of failure. {} of the {} sites could be cut off by one failure{}.",
        net.sites.len(),
        net.pairs.len(),
        spofs.sites.len(),
        spofs.links.len(),
        exposed.len(),
        net.sites.len(),
        if exposed.is_empty() {
            String::new()
        } else {
            format!(
                ": {}",
                list(&exposed.iter().map(|n| l(n)).collect::<Vec<_>>())
            )
        }
    )));
    w.push(Block::Map);

    w.push(Block::Heading("Single points of failure".into()));
    let scenarios: Vec<Scenario> = net
        .topo
        .aps
        .iter()
        .map(|(s, _)| Scenario::default().toggle_site(s))
        .chain(
            net.topo
                .bridges
                .iter()
                .map(|(e, _)| Scenario::default().toggle_link(e)),
        )
        .collect();
    if scenarios.is_empty() {
        w.push(Block::Para(
            "No single site or link failure would cut anyone off.".into(),
        ));
    }
    for sc in &scenarios {
        let s = impact::impact(net, sc).sentences(sc, &l).join(" ");
        w.push(Block::Para(s));
    }

    resilience(&mut w, v, cfg);

    w.push(Block::Heading("Predictions against measurements".into()));
    match (&v.cal.mesh, &v.cal.loo) {
        (Some(c), loo) => {
            w.push(Block::Para(format!(
                "Terrain predictions (ITM, Longley-Rice) against the measured links: {}, over {} signal readings.",
                c.words(),
                c.samples
            )));
            if let Some(loo) = loo {
                w.push(Block::Para(loo.words()));
            }
        }
        (None, _) => w.push(Block::Para(
            "No measured link has terrain coverage yet, so predictions are not calibrated.".into(),
        )),
    }
    for lc in &v.cal.links {
        w.push(Block::Small(format!(
            "{} - {}: {:.1} km, {}; measured {:.0} dB {} the prediction.",
            l(&lc.a),
            l(&lc.b),
            lc.pred.km,
            lc.pred.mode_word(),
            lc.residual.abs(),
            if lc.residual < 0.0 { "below" } else { "above" }
        )));
    }

    w.push(Block::Heading("Candidate sites".into()));
    if ranked.is_empty() {
        w.push(Block::Para("No candidate sites are configured.".into()));
    }
    for (i, r) in ranked.iter().enumerate() {
        candidate(&mut w, cfg, i, r);
    }
    w.push(Block::Heading("Limits".into()));
    w.push(Block::Small(
        "Links with no fresh data are assumed up. Links between sites nobody polls are \
         invisible. Predictions use the configured transmit power, antenna gains and heights, \
         and terrain tiles that include trees and buildings; calibration corrects them on \
         average, and the spread says how far a single link may still be off."
            .into(),
    ));
    w
}

/// The configured candidates ranked, with predictions when there is terrain.
pub fn ranked(v: &View, cfg: &Config, terrain: &Terrain) -> Vec<Ranked> {
    let pred = Predictor::new(terrain, cfg, &v.cal);
    crate::rank::rank(
        &v.net,
        cfg.candidates.iter().map(|c| (c.clone(), false)).collect(),
        pred.as_ref(),
    )
}

/// The report as a PDF file.
pub fn pdf(v: &View, cfg: &Config, ranked: &[Ranked]) -> Vec<u8> {
    let mut w = Writer::default();
    for b in blocks(v, cfg, ranked) {
        match b {
            Block::Title(t) => w.para(&t, 20.0, true),
            Block::Heading(t) => w.heading(&t),
            Block::Item(t) => {
                w.room(60.0);
                w.para(&t, 11.0, true);
            }
            Block::Para(t) => w.para(&t, 10.0, false),
            Block::Small(t) => w.para(&t, 9.0, false),
            Block::Map => map(&mut w, v, cfg),
        }
    }
    w.finish("Mesh plan")
}

const WIDTH: usize = 78;

/// Words wrapped to `width` columns, each line starting with `indent`.
fn wrap(out: &mut String, text: &str, indent: &str, width: usize) {
    let mut line = String::from(indent);
    for word in text.split_whitespace() {
        if line.len() > indent.len() && line.len() + 1 + word.len() > width {
            out.push_str(line.trim_end());
            out.push('\n');
            line = String::from(indent);
        }
        if line.len() > indent.len() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if line.len() > indent.len() {
        out.push_str(&line);
        out.push('\n');
    }
}

/// The report as plain text, for a terminal, an email or a printer with no PDF reader.
pub fn text(v: &View, cfg: &Config, ranked: &[Ranked]) -> String {
    let mut out = String::new();
    for b in blocks(v, cfg, ranked) {
        match b {
            Block::Title(t) => {
                out.push_str(&t.to_uppercase());
                out.push('\n');
            }
            Block::Heading(t) => {
                out.push('\n');
                out.push_str(&t.to_uppercase());
                out.push_str("\n\n");
            }
            Block::Item(t) => {
                out.push('\n');
                wrap(&mut out, &t, "", WIDTH);
            }
            Block::Para(t) => {
                wrap(&mut out, &t, "", WIDTH);
                out.push('\n');
            }
            Block::Small(t) => wrap(&mut out, &t, "  ", WIDTH),
            Block::Map => {
                out.push_str("(The map is in the PDF report and on the Network page.)\n\n");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Candidate, EXAMPLE};
    use crate::net::tests::demo_net;
    use crate::predict::Calibration;

    #[test]
    fn report_is_a_valid_pdf_with_the_findings() {
        let cfg: Config = toml::from_str(EXAMPLE).unwrap();
        let v = View {
            net: demo_net(),
            measured: vec![],
            cal: Calibration::default(),
        };
        let ranked = crate::rank::rank(
            &v.net,
            vec![(
                Candidate::at(
                    "Hill".into(),
                    35.25,
                    -120.55,
                    vec!["tst-lopez".into(), "tst-paso".into()],
                ),
                false,
            )],
            None,
        );
        let s = crate::pdf::tests::check(&pdf(&v, &cfg, &ranked));
        assert!(s.contains("(Mesh plan) Tj"));
        assert!(s.contains("Losing tst-cuesta cuts tst-lopez off from tst-shack."));
        assert!(s.contains("(1. Hill) Tj"));
        assert!(s.contains("not calibrated"));
        assert!(s.contains(" c f"), "the map draws the sites");
    }

    #[test]
    fn text_report_has_the_same_findings_within_78_columns() {
        let cfg: Config = toml::from_str(EXAMPLE).unwrap();
        let v = View {
            net: demo_net(),
            measured: vec![],
            cal: Calibration::default(),
        };
        let t = text(&v, &cfg, &[]);
        assert!(t.starts_with("MESH PLAN\n"));
        assert!(t.contains("\nSINGLE POINTS OF FAILURE\n"));
        assert!(t.contains("\nHOW MANY LINK FAILURES CUT EACH SITE OFF\n"));
        assert!(t.contains("One link failure can split the mesh."));
        // sentences wrap, so look for them with the line breaks taken out
        let flat = t.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("Losing tst-cuesta cuts tst-lopez off from tst-shack."));
        assert!(flat.contains("tst-lopez: 1 independent path from tst-shack;"));
        assert!(t.lines().all(|l| l.len() <= WIDTH), "wrapped");
        assert!(t.contains("No candidate sites are configured."));
    }
}
