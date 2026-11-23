//! How many link failures it takes to cut each site off: link-disjoint paths from here,
//! which may still pass through the same site, the smallest set
//! of links whose loss cuts it off, and the pairs of links that only cut sites off
//! together, which single-point-of-failure lists can't show.

use std::collections::{BTreeMap, BTreeSet};

use ridgewarden_client::graph::Edge;

use crate::impact::{cut_off, list};
use crate::net::Net;
use crate::paths::{Route, edge_connectivity, global_edge_connectivity, routes};

#[derive(Clone, Debug, PartialEq)]
pub struct SiteResilience {
    pub site: String,
    /// link-disjoint paths from here: this many link failures can cut it off, no fewer
    pub paths: usize,
    /// a smallest set of links whose loss together cuts it off
    pub cut: BTreeSet<Edge>,
    pub route: Option<Route>,
}

pub struct Resilience {
    /// the fewest link failures that split the largest part of the mesh
    pub mesh: usize,
    /// sites already outside that part
    pub apart: BTreeSet<String>,
    /// None when this site's node isn't known, so per-site numbers have no viewpoint
    pub from: Option<String>,
    pub sites: Vec<SiteResilience>,
    /// two links whose loss together cuts off these sites, though neither alone does
    pub pairs: Vec<(BTreeSet<Edge>, BTreeSet<String>)>,
}

pub fn resilience(net: &Net) -> Resilience {
    let g = &net.topo.graph;
    let (mesh, apart) = global_edge_connectivity(g);
    let Some(from) = net.anchor() else {
        return Resilience {
            mesh,
            apart,
            from: None,
            sites: vec![],
            pairs: vec![],
        };
    };
    let best = routes(g, &net.weights, from, &BTreeSet::new(), &BTreeSet::new());
    let mut sites: Vec<SiteResilience> = net
        .sites
        .iter()
        .filter(|s| s.as_str() != from)
        .map(|s| {
            let (paths, cut) = edge_connectivity(g, from, s);
            SiteResilience {
                site: s.clone(),
                paths,
                cut,
                route: best.get(s).cloned(),
            }
        })
        .collect();
    sites.sort_by(|a, b| {
        a.paths.cmp(&b.paths).then_with(|| {
            let q = |r: &SiteResilience| r.route.as_ref().map_or(0.0, |r| r.quality);
            q(a).total_cmp(&q(b))
        })
    });
    let mut by_cut: BTreeMap<BTreeSet<Edge>, BTreeSet<String>> = BTreeMap::new();
    for s in sites.iter().filter(|s| s.paths == 2) {
        if !by_cut.contains_key(&s.cut) {
            let lost = cut_off(g, &BTreeSet::new(), &s.cut, Some(from)).lost();
            by_cut.insert(s.cut.clone(), lost);
        }
    }
    Resilience {
        mesh,
        apart,
        from: Some(from.to_string()),
        sites,
        pairs: by_cut
            .into_iter()
            .filter(|(_, lost)| !lost.is_empty())
            .collect(),
    }
}

impl Resilience {
    /// The mesh's connectivity in words, naming `label`led sites already apart.
    pub fn summary(&self, label: &dyn Fn(&str) -> String) -> String {
        let mut s = match self.mesh {
            0 => "There is no link to fail yet.".to_string(),
            1 => "One link failure can split the mesh.".into(),
            2 => "Any single link failure leaves the mesh in one piece; two can split it.".into(),
            k => format!(
                "The mesh is {k}-edge-connected: any {} link failures leave it in one piece; {k} can split it.",
                k - 1
            ),
        };
        if !self.apart.is_empty() {
            let names: Vec<String> = self.apart.iter().map(|n| label(n)).collect();
            s.push_str(&format!(
                " That counts the largest part only: {} {} cut off already.",
                list(&names),
                if names.len() == 1 { "is" } else { "are" }
            ));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::tests::demo_net;
    use ridgewarden_client::graph::edge;

    fn with(mesh: usize, apart: &[&str]) -> Resilience {
        Resilience {
            mesh,
            apart: apart.iter().map(|s| s.to_string()).collect(),
            from: None,
            sites: vec![],
            pairs: vec![],
        }
    }

    #[test]
    fn summaries_say_how_many_failures_split_the_mesh() {
        let l = |n: &str| n.to_uppercase();
        assert_eq!(with(0, &[]).summary(&l), "There is no link to fail yet.");
        assert!(
            with(2, &[])
                .summary(&l)
                .starts_with("Any single link failure")
        );
        assert!(
            with(3, &[])
                .summary(&l)
                .contains("any 2 link failures leave it in one piece; 3")
        );
        assert!(
            with(1, &["x", "y"])
                .summary(&l)
                .ends_with("X and Y are cut off already.")
        );
    }

    #[test]
    fn counts_paths_from_here_and_finds_pairs_that_cut_together() {
        // seen from shack, everything hangs off the madonna - shack link: one path each
        let net = demo_net();
        let r = resilience(&net);
        assert_eq!(r.mesh, 1);
        assert!(r.sites.iter().all(|s| s.paths == 1));
        let lopez = r.sites.iter().find(|s| s.site == "tst-lopez").unwrap();
        assert_eq!(lopez.route.as_ref().unwrap().hops(), 3);

        // seen from cuesta, madonna is two links away from losing contact
        let mut net = demo_net();
        net.topo.anchor = Some("tst-cuesta".into());
        let r = resilience(&net);
        let madonna = r.sites.iter().find(|s| s.site == "tst-madonna").unwrap();
        assert_eq!(madonna.paths, 2);
        let pair = &r
            .pairs
            .iter()
            .find(|(cut, _)| cut.contains(&edge("tst-cuesta", "tst-madonna")))
            .unwrap();
        assert!(pair.1.contains("tst-shack"), "{pair:?}");
        assert_eq!(r.sites[0].paths, 1, "weakest first");
        assert!(r.summary(&|n| n.to_string()).contains("One link failure"));
    }
}
