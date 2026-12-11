//! PageRank and degree metrics on file dependency graphs.
//!
//! Sparse PageRank and directed-edge degree counts.

use petgraph::Direction;
use petgraph::Graph;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

/// Result of a PageRank computation.
#[derive(Debug, Clone, Serialize)]
pub struct PageRankResult {
    /// Node → score (sums to ~1.0).
    pub scores: FxHashMap<String, f64>,
    /// Number of iterations executed.
    pub iterations: usize,
}

/// In-degree and out-degree for a node.
#[derive(Debug, Clone, Serialize)]
pub struct InOutDegree {
    pub in_degree: usize,
    pub out_degree: usize,
}

/// Build a `petgraph::Graph` from an adjacency list, skipping self-loops and
/// deduping parallel edges. Returns the graph and a sorted node list whose
/// position equals the corresponding `NodeIndex::index()`.
fn build_graph(
    adj: &FxHashMap<String, Vec<String>>,
) -> (Graph<(), ()>, Vec<String>, FxHashMap<String, NodeIndex>) {
    let mut nodes_set: FxHashSet<&str> = adj.keys().map(String::as_str).collect();
    for deps in adj.values() {
        for d in deps {
            nodes_set.insert(d.as_str());
        }
    }
    let mut nodes: Vec<String> = nodes_set.into_iter().map(String::from).collect();
    nodes.sort();

    let mut graph = Graph::<(), ()>::new();
    let mut idx: FxHashMap<String, NodeIndex> = FxHashMap::default();
    for n in &nodes {
        idx.insert(n.clone(), graph.add_node(()));
    }

    for (src, deps) in adj {
        let si = idx[src];
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        for dep in deps {
            if dep == src || !seen.insert(dep.as_str()) {
                continue;
            }
            if let Some(&di) = idx.get(dep) {
                graph.add_edge(si, di, ());
            }
        }
    }

    (graph, nodes, idx)
}

/// Compute in-degree and out-degree for every node in the adjacency list.
/// Self-loops are excluded, parallel edges deduped.
pub fn compute_in_out_degrees(
    adj: &FxHashMap<String, Vec<String>>,
) -> FxHashMap<String, InOutDegree> {
    let (graph, nodes, idx) = build_graph(adj);
    nodes
        .into_iter()
        .map(|n| {
            let i = idx[&n];
            let in_degree = graph.edges_directed(i, Direction::Incoming).count();
            let out_degree = graph.edges_directed(i, Direction::Outgoing).count();
            (
                n,
                InOutDegree {
                    in_degree,
                    out_degree,
                },
            )
        })
        .collect()
}

/// Compute PageRank on a directed graph.
///
/// - `adj`: adjacency list (source → [targets])
/// - `damping`: damping factor, typically 0.85
/// - `max_iter`: number of iterations to run
///
/// Self-loops and parallel edges are ignored. Each iteration redistributes
/// dangling-node mass and normalizes the scores.
pub fn compute_pagerank(
    adj: &FxHashMap<String, Vec<String>>,
    damping: f64,
    max_iter: usize,
    _tol: f64,
) -> anyhow::Result<PageRankResult> {
    use symslice_storage::cancellation::check;
    check()?;
    if adj.is_empty() {
        return Ok(PageRankResult {
            scores: FxHashMap::default(),
            iterations: 0,
        });
    }
    let (graph, nodes, idx) = build_graph(adj);
    assert!((0.0..=1.0).contains(&damping));
    let count = nodes.len();
    let degrees: Vec<_> = (0..count)
        .map(|i| graph.edges(NodeIndex::new(i)).count())
        .collect();
    let mut scores = vec![1.0 / count as f64; count];
    let mut next = vec![0.0; count];
    for _ in 0..max_iter {
        check()?;
        // Sum the uniform contribution first, then correct for real edges.
        let uniform = scores
            .iter()
            .zip(&degrees)
            .map(|(&score, &degree)| {
                if degree == 0 {
                    damping * score
                } else {
                    (1.0 - damping) * score
                }
            })
            .sum::<f64>()
            / count as f64;
        next.fill(uniform);
        for (i, &degree) in degrees.iter().enumerate() {
            if i % 256 == 0 {
                check()?;
            }
            if degree == 0 {
                continue;
            }
            let correction = scores[i] * (damping / degree as f64 - (1.0 - damping) / count as f64);
            for edge in graph.edges(NodeIndex::new(i)) {
                next[edge.target().index()] += correction;
            }
        }
        let total: f64 = next.iter().sum();
        for score in &mut next {
            *score /= total;
        }
        std::mem::swap(&mut scores, &mut next);
    }
    let scores = nodes
        .into_iter()
        .map(|n| {
            let i = idx[&n].index();
            (n, scores[i])
        })
        .collect();
    Ok(PageRankResult {
        scores,
        iterations: max_iter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_page_rank_preserves_scores_and_observes_cancellation() {
        let adj = FxHashMap::from_iter([
            (
                "a".into(),
                vec!["b".into(), "c".into(), "b".into(), "a".into()],
            ),
            ("b".into(), vec!["c".into()]),
            ("c".into(), vec!["a".into()]),
            ("d".into(), vec![]),
        ]);
        let (graph, nodes, _) = build_graph(&adj);
        let old = petgraph::algo::page_rank(&graph, 0.85_f64, 10);
        let new = compute_pagerank(&adj, 0.85, 10, 1e-6).unwrap();
        for (i, node) in nodes.iter().enumerate() {
            assert!((old[i] - new.scores[node]).abs() < 1e-12);
        }
        let _scope = symslice_storage::cancellation::enter(|| true);
        assert!(compute_pagerank(&adj, 0.85, 10, 1e-6).is_err());
    }
}
