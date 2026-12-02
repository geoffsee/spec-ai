//! Task dependency networks.
//!
//! A job may depend on jobs that already exist in the same session, so
//! single submissions can never form a cycle. Whole graphs can be submitted
//! at once with local keys; they are validated (unknown keys, duplicates,
//! cycles) before any node is admitted and then admitted in topological
//! order.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use thiserror::Error;

use crate::contract::{DependencyCondition, JobRecord, JobSubmission};
use crate::state::JobState;

/// An edge to another node in the same graph submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    /// Key of the node that must finish first.
    pub key: String,
    /// Condition under which the edge is satisfied.
    #[serde(default)]
    pub condition: DependencyCondition,
}

/// One node of a graph submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobGraphNode {
    /// Key unique within the graph.
    pub key: String,
    /// The job. Its `depends_on` may reference existing jobs.
    pub submission: JobSubmission,
    /// Edges to other nodes of this graph.
    #[serde(default)]
    pub after: Vec<GraphEdge>,
}

/// A whole dependency network submitted atomically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobGraphSubmission {
    /// Nodes.
    pub nodes: Vec<JobGraphNode>,
}

/// Graph validation failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GraphError {
    /// The graph has no nodes.
    #[error("graph has no nodes")]
    Empty,
    /// The graph has more nodes than allowed.
    #[error("graph has {0} nodes; the limit is {1}")]
    TooLarge(usize, usize),
    /// Two nodes share a key.
    #[error("duplicate node key '{0}'")]
    DuplicateKey(String),
    /// An edge names a key that is not in the graph.
    #[error("node '{0}' depends on unknown key '{1}'")]
    UnknownKey(String, String),
    /// The graph contains a cycle through these keys.
    #[error("dependency cycle through {0:?}")]
    Cycle(Vec<String>),
}

/// Returns node indices in an order where every node follows its
/// dependencies. Ties keep submission order.
pub fn topological_order(
    graph: &JobGraphSubmission,
    max_nodes: usize,
) -> Result<Vec<usize>, GraphError> {
    if graph.nodes.is_empty() {
        return Err(GraphError::Empty);
    }
    if graph.nodes.len() > max_nodes {
        return Err(GraphError::TooLarge(graph.nodes.len(), max_nodes));
    }
    let mut index = BTreeMap::new();
    for (i, node) in graph.nodes.iter().enumerate() {
        if index.insert(node.key.as_str(), i).is_some() {
            return Err(GraphError::DuplicateKey(node.key.clone()));
        }
    }
    let mut indegree = vec![0usize; graph.nodes.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); graph.nodes.len()];
    for (i, node) in graph.nodes.iter().enumerate() {
        for edge in &node.after {
            let Some(&j) = index.get(edge.key.as_str()) else {
                return Err(GraphError::UnknownKey(node.key.clone(), edge.key.clone()));
            };
            indegree[i] += 1;
            dependents[j].push(i);
        }
    }
    let mut ready: VecDeque<usize> = (0..graph.nodes.len())
        .filter(|&i| indegree[i] == 0)
        .collect();
    let mut order = Vec::with_capacity(graph.nodes.len());
    while let Some(i) = ready.pop_front() {
        order.push(i);
        for &d in &dependents[i] {
            indegree[d] -= 1;
            if indegree[d] == 0 {
                ready.push_back(d);
            }
        }
    }
    if order.len() != graph.nodes.len() {
        let mut cycle: Vec<String> = (0..graph.nodes.len())
            .filter(|&i| indegree[i] > 0)
            .map(|i| graph.nodes[i].key.clone())
            .collect();
        cycle.sort();
        return Err(GraphError::Cycle(cycle));
    }
    Ok(order)
}

/// Whether a dependency edge is satisfied, pending, or can never be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeStatus {
    /// Condition met.
    Satisfied,
    /// Dependency still running or queued.
    Pending,
    /// Dependency finished without meeting the condition.
    Unsatisfiable,
}

/// Evaluates one edge against the dependency's current record.
pub fn edge_status(condition: DependencyCondition, dependency: &JobRecord) -> EdgeStatus {
    if !dependency.state.is_terminal() {
        return EdgeStatus::Pending;
    }
    match condition {
        DependencyCondition::Completed => EdgeStatus::Satisfied,
        DependencyCondition::Succeeded if dependency.state == JobState::Succeeded => {
            EdgeStatus::Satisfied
        },
        DependencyCondition::Succeeded => EdgeStatus::Unsatisfiable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::*;

    fn node(key: &str, after: &[&str]) -> JobGraphNode {
        JobGraphNode {
            key: key.into(),
            submission: JobSubmission::new(
                Owner {
                    session_id: "s".into(),
                    run_id: None,
                    parent_job: None,
                },
                JobPayload::Process(ProcessTask {
                    program: "true".into(),
                    args: vec![],
                    shell: false,
                    cwd: None,
                    env: Default::default(),
                }),
            ),
            after: after
                .iter()
                .map(|k| GraphEdge {
                    key: k.to_string(),
                    condition: DependencyCondition::Succeeded,
                })
                .collect(),
        }
    }

    #[test]
    fn test_topological_order_respects_edges_and_submission_order() {
        let g = JobGraphSubmission {
            nodes: vec![
                node("test", &["build"]),
                node("build", &["fetch"]),
                node("fetch", &[]),
                node("lint", &["fetch"]),
            ],
        };
        let order: Vec<&str> = topological_order(&g, 16)
            .unwrap()
            .into_iter()
            .map(|i| g.nodes[i].key.as_str())
            .collect();
        assert_eq!(order, vec!["fetch", "build", "lint", "test"]);
    }

    #[test]
    fn test_cycles_duplicates_and_unknown_keys_are_rejected() {
        let cyc = JobGraphSubmission {
            nodes: vec![
                node("a", &["c"]),
                node("b", &["a"]),
                node("c", &["b"]),
                node("d", &[]),
            ],
        };
        assert_eq!(
            topological_order(&cyc, 16),
            Err(GraphError::Cycle(vec!["a".into(), "b".into(), "c".into()]))
        );
        let selfloop = JobGraphSubmission {
            nodes: vec![node("a", &["a"])],
        };
        assert!(matches!(
            topological_order(&selfloop, 16),
            Err(GraphError::Cycle(_))
        ));
        let dup = JobGraphSubmission {
            nodes: vec![node("a", &[]), node("a", &[])],
        };
        assert_eq!(
            topological_order(&dup, 16),
            Err(GraphError::DuplicateKey("a".into()))
        );
        let unknown = JobGraphSubmission {
            nodes: vec![node("a", &["zz"])],
        };
        assert_eq!(
            topological_order(&unknown, 16),
            Err(GraphError::UnknownKey("a".into(), "zz".into()))
        );
        assert_eq!(
            topological_order(&JobGraphSubmission { nodes: vec![] }, 16),
            Err(GraphError::Empty)
        );
        let big = JobGraphSubmission {
            nodes: (0..3).map(|i| node(&i.to_string(), &[])).collect(),
        };
        assert_eq!(topological_order(&big, 2), Err(GraphError::TooLarge(3, 2)));
    }
}
