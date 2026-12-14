use super::*;
use crate::core::protocol::cri::RelationSpec;
/// The first dispatched agent carries the durable binding for this run.
/// Old epochs are retained, including when a daemon restarts its worker.
pub(super) fn pinned<'a>(s: &'a RunSnapshot, name: &str) -> Option<&'a str> {
    s.agents
        .iter()
        .filter(|a| a.spec.initial_input.is_some())
        .filter_map(|a| a.spec.relation.as_ref())
        .flat_map(|r| &r.allowed_targets)
        .filter_map(|t| t.split_once('='))
        .find_map(|(key, url)| (key == name).then_some(url))
}
pub(super) fn relation(s: &RunSnapshot, c: &ClusterView, w: &Worker, a: &Agent) -> RelationSpec {
    let mut rel = RelationSpec {
        parent: w.spec.controller_id.clone(),
        upstream: w.spec.depends_on.clone(),
        downstream: vec![],
        allowed_targets: a
            .spec
            .granted_tools
            .iter()
            .filter(|t| {
                !t.contains('=')
                    && *t != "*"
                    && (w.spec.permissions.allowed_tools.contains("*")
                        || w.spec.permissions.allowed_tools.contains(*t))
            })
            .cloned()
            .collect(),
    };
    if let Some(n) = s.nodes.iter().find(|n| n.meta.id == w.spec.node_id) {
        for edge in &s.run.spec.edges {
            if edge.to.contains(&n.spec.name) {
                rel.upstream.extend(edge.from.iter().cloned());
            }
            if edge.from.contains(&n.spec.name) {
                rel.downstream.extend(edge.to.iter().cloned());
            }
        }
    }
    for name in &s.run.spec.policy.uses {
        if let Some(url) = pinned(s, name).or_else(|| c.services.get(name).map(String::as_str)) {
            rel.allowed_targets.push(format!("{name}={url}"));
        }
    }
    rel
}
