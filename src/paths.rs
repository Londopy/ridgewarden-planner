//! Path quality and edge connectivity over the live graph.
//!
//! Each link is weighted by -ln of its delivery ratio (the weaker end's link quality), so
//! adding weights along a path multiplies the ratios: the lightest path is the one most
//! likely to deliver end to end, and exp(-weight) is that likelihood. Edge connectivity
//! between two sites is the number of link-disjoint paths between them, found as a unit
//! max flow; the saturated links of that flow's minimum cut are the smallest set of links
//! whose loss together cuts the two apart.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ridgewarden_client::graph::{Edge, Graph, edge};
use ridgewarden_linkdoctor::links::{LinkState, PairView};

/// A link with no quality reading counts as this, a typical good RF link.
const UNMEASURED: f64 = 0.9;
/// Below this a link barely delivers anything; it keeps weights finite.
const FLOOR: f64 = 0.01;
/// Route weights this close count as equal, so rounding can't pick the longer route.
const TIE: f64 = 1e-9;

pub type Weights = BTreeMap<Edge, f64>;

/// -ln of each working link's delivery ratio.
pub fn weights(pairs: &[PairView]) -> Weights {
    pairs
        .iter()
        .filter(|p| p.state != LinkState::Down)
        .map(|p| {
            let ratio = p
                .quality()
                .map_or(UNMEASURED, |q| (q / 100.0).clamp(FLOOR, 1.0));
            (p.edge(), -ratio.ln())
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Route {
    /// the chance a packet gets through, 0 to 1: the product of the links' ratios
    pub quality: f64,
    /// sites along the way, from the start to the end
    pub via: Vec<String>,
}

impl Route {
    pub fn hops(&self) -> usize {
        self.via.len().saturating_sub(1)
    }
}

/// The most reliable route from `from` to every site it can reach, with some sites and
/// links taken out.
pub fn routes(
    g: &Graph,
    w: &Weights,
    from: &str,
    gone_nodes: &BTreeSet<String>,
    gone_edges: &BTreeSet<Edge>,
) -> BTreeMap<String, Route> {
    // (weight, hops): among equally reliable routes, the one with fewer hops
    let mut dist: BTreeMap<&str, (f64, usize)> = BTreeMap::new();
    let mut prev: BTreeMap<&str, &str> = BTreeMap::new();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    if !g.adj.contains_key(from) || gone_nodes.contains(from) {
        return BTreeMap::new();
    }
    dist.insert(from, (0.0, 0));
    // the mesh is tens of sites, so a plain scan for the nearest beats a heap's bookkeeping
    loop {
        let next = dist
            .iter()
            .filter(|(n, _)| !done.contains(*n))
            .min_by(|a, b| {
                if (a.1.0 - b.1.0).abs() <= TIE {
                    a.1.1.cmp(&b.1.1)
                } else {
                    a.1.0.total_cmp(&b.1.0)
                }
            })
            .map(|(&n, &d)| (n, d));
        let Some((u, (du, hu))) = next else { break };
        done.insert(u);
        for v in &g.adj[u] {
            let e = edge(u, v);
            if gone_nodes.contains(v) || gone_edges.contains(&e) || done.contains(v.as_str()) {
                continue;
            }
            let alt = (du + w.get(&e).copied().unwrap_or(-UNMEASURED.ln()), hu + 1);
            let better = dist
                .get(v.as_str())
                .is_none_or(|d| alt.0 < d.0 - TIE || (alt.0 <= d.0 + TIE && alt.1 < d.1));
            if better {
                dist.insert(v, alt);
                prev.insert(v, u);
            }
        }
    }
    dist.iter()
        .map(|(&n, &(d, _))| {
            let mut via = vec![n.to_string()];
            let mut at = n;
            while let Some(&p) = prev.get(at) {
                via.push(p.to_string());
                at = p;
            }
            via.reverse();
            (
                n.to_string(),
                Route {
                    quality: (-d).exp(),
                    via,
                },
            )
        })
        .collect()
}

/// How many link-disjoint paths join `s` and `t`, and a smallest set of links whose loss
/// together separates them.
pub fn edge_connectivity(g: &Graph, s: &str, t: &str) -> (usize, BTreeSet<Edge>) {
    let names: Vec<&String> = g.adj.keys().collect();
    let ix: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let (Some(&si), Some(&ti)) = (ix.get(s), ix.get(t)) else {
        return (0, BTreeSet::new());
    };
    if si == ti {
        return (0, BTreeSet::new());
    }
    let n = names.len();
    // each link is two arcs of capacity 1; flow[u][v] is what is sent from u to v
    let mut flow: Vec<BTreeMap<usize, i32>> = vec![BTreeMap::new(); n];
    let nbrs: Vec<Vec<usize>> = names
        .iter()
        .map(|u| g.adj[*u].iter().map(|v| ix[v.as_str()]).collect())
        .collect();
    let residual = |flow: &Vec<BTreeMap<usize, i32>>, u: usize, v: usize| {
        1 - flow[u].get(&v).copied().unwrap_or(0)
    };
    let mut total = 0;
    loop {
        let mut back = vec![usize::MAX; n];
        back[si] = si;
        let mut q = VecDeque::from([si]);
        while let Some(u) = q.pop_front() {
            for &v in &nbrs[u] {
                if back[v] == usize::MAX && residual(&flow, u, v) > 0 {
                    back[v] = u;
                    q.push_back(v);
                }
            }
        }
        if back[ti] == usize::MAX {
            // the sites still reachable in the residual graph are the source side of the cut
            let side: BTreeSet<usize> = (0..n).filter(|&i| back[i] != usize::MAX).collect();
            let cut = side
                .iter()
                .flat_map(|&u| nbrs[u].iter().map(move |&v| (u, v)))
                .filter(|(_, v)| !side.contains(v))
                .map(|(u, v)| edge(names[u], names[v]))
                .collect();
            return (total, cut);
        }
        let mut v = ti;
        while v != si {
            let u = back[v];
            *flow[u].entry(v).or_default() += 1;
            *flow[v].entry(u).or_default() -= 1;
            v = u;
        }
        total += 1;
    }
}

/// The fewest link failures that split the largest part of the mesh, and the sites
/// already outside it. A part with a single site has nothing to split: 0.
pub fn global_edge_connectivity(g: &Graph) -> (usize, BTreeSet<String>) {
    let comps = g.components(&BTreeSet::new(), &BTreeSet::new());
    let Some(main) = comps.first() else {
        return (0, BTreeSet::new());
    };
    let apart = comps[1..].iter().flatten().cloned().collect();
    let mut part = Graph::default();
    for u in main {
        part.add_node(u);
        for v in &g.adj[u] {
            part.add_edge(u, v);
        }
    }
    let mut nodes = main.iter();
    let k = nodes
        .next()
        .and_then(|s| nodes.map(|t| edge_connectivity(&part, s, t).0).min())
        .unwrap_or(0);
    (k, apart)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(links: &[(&str, &str)]) -> Graph {
        let mut g = Graph::default();
        for (a, b) in links {
            g.add_edge(a, b);
        }
        g
    }

    fn w(qs: &[(&str, &str, f64)]) -> Weights {
        qs.iter().map(|(a, b, q)| (edge(a, b), -q.ln())).collect()
    }

    #[test]
    fn the_most_reliable_route_can_be_longer() {
        // direct but poor (50%), or two hops at 90% each (81%)
        let g = graph(&[("a", "c"), ("a", "b"), ("b", "c")]);
        let wt = w(&[("a", "c", 0.5), ("a", "b", 0.9), ("b", "c", 0.9)]);
        let r = routes(&g, &wt, "a", &BTreeSet::new(), &BTreeSet::new());
        assert_eq!(r["c"].via, vec!["a", "b", "c"]);
        assert!((r["c"].quality - 0.81).abs() < 1e-9);
        assert_eq!(r["c"].hops(), 2);
        // with b gone, the poor direct link is all there is
        let r = routes(&g, &wt, "a", &["b".to_string()].into(), &BTreeSet::new());
        assert!((r["c"].quality - 0.5).abs() < 1e-9);
        assert!(!r.contains_key("b"));
    }

    #[test]
    fn counts_disjoint_paths_and_finds_the_cut() {
        // a ring a-b-c-d-a with a tail d-e: two ways from a to c, one to e
        let g = graph(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "a"), ("d", "e")]);
        let (k, cut) = edge_connectivity(&g, "a", "c");
        assert_eq!(k, 2);
        assert_eq!(cut.len(), 2);
        let (k, cut) = edge_connectivity(&g, "a", "e");
        assert_eq!(k, 1);
        assert_eq!(cut, [edge("d", "e")].into());
        assert_eq!(global_edge_connectivity(&g).0, 1);
        let ring = graph(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "a")]);
        assert_eq!(global_edge_connectivity(&ring).0, 2);
    }

    #[test]
    fn a_cut_really_separates() {
        // two hubs joined three ways: three link-disjoint paths
        let g = graph(&[
            ("s", "x"),
            ("s", "y"),
            ("s", "z"),
            ("x", "t"),
            ("y", "t"),
            ("z", "t"),
            ("x", "y"),
        ]);
        let (k, cut) = edge_connectivity(&g, "s", "t");
        assert_eq!(k, 3);
        let r = routes(&g, &Weights::new(), "s", &BTreeSet::new(), &cut);
        assert!(!r.contains_key("t"), "removing the cut separates s and t");
    }

    #[test]
    fn split_meshes_have_no_connectivity() {
        let g = graph(&[("a", "b"), ("c", "d")]);
        // the largest part is judged on its own; the rest is listed as apart
        let (k, apart) = global_edge_connectivity(&g);
        assert_eq!(k, 1);
        assert_eq!(apart, ["c".to_string(), "d".to_string()].into());
        let lone = graph(&[]);
        assert_eq!(global_edge_connectivity(&lone).0, 0);
        assert_eq!(edge_connectivity(&g, "a", "c").0, 0);
    }

    #[test]
    fn flow_reroutes_through_reverse_arcs() {
        // the shortest augmenting path s-a-b-t blocks a second path unless the flow can
        // be pushed back along a-b: two link-disjoint paths exist, s-a-z1-z2-t and s-x-y-b-t
        let g = graph(&[
            ("s", "a"),
            ("a", "b"),
            ("b", "t"),
            ("s", "x"),
            ("x", "y"),
            ("y", "b"),
            ("a", "z1"),
            ("z1", "z2"),
            ("z2", "t"),
        ]);
        assert_eq!(edge_connectivity(&g, "s", "t").0, 2);
    }

    #[test]
    fn rounding_doesnt_pick_the_longer_of_two_equal_routes() {
        // 50% x 90% and a direct 45% are the same chance, though their weights differ in
        // the last bit
        let g = graph(&[("a", "b"), ("b", "c"), ("a", "c")]);
        let wt = w(&[("a", "b", 0.5), ("b", "c", 0.9), ("a", "c", 0.45)]);
        let r = routes(&g, &wt, "a", &BTreeSet::new(), &BTreeSet::new());
        assert_eq!(r["c"].via, vec!["a", "c"]);
    }

    #[test]
    fn equally_reliable_routes_prefer_fewer_hops() {
        // every link perfect: the direct-ish route wins over the long way round
        let g = graph(&[("a", "z"), ("z", "d"), ("a", "b"), ("b", "c"), ("c", "d")]);
        let wt = w(&[
            ("a", "z", 1.0),
            ("z", "d", 1.0),
            ("a", "b", 1.0),
            ("b", "c", 1.0),
            ("c", "d", 1.0),
        ]);
        let r = routes(&g, &wt, "a", &BTreeSet::new(), &BTreeSet::new());
        assert_eq!(r["d"].hops(), 2);
    }

    #[test]
    fn link_weights_come_from_the_weaker_ends_quality() {
        let net = crate::net::tests::demo_net();
        let e = edge("tst-cuesta", "tst-lopez");
        assert!((net.weights[&e] - -(0.95f64).ln()).abs() < 1e-9);
        assert_eq!(net.weights.len(), net.pairs.len());
    }
}
