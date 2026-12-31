use std::collections::HashMap;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};

const SNAPSHOT_KINDS: [&str; 3] = ["synthetic", "native", "code"];
const NODE_FIELDS: usize = 6;

#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Frame {
    pub name: String,
    pub url: String,
    pub line: u32,
}

impl Frame {
    fn json(&self) -> Value {
        json!({
            "functionName": self.name,
            "scriptId": "0",
            "url": self.url,
            "lineNumber": self.line.saturating_sub(1),
            "columnNumber": 0
        })
    }
}

#[derive(Default)]
struct Node {
    frame: Frame,
    own: u64,
    children: Vec<usize>,
}

pub struct Tree {
    nodes: Vec<Node>,
    known: HashMap<(usize, Frame), usize>,
}

#[derive(Serialize)]
struct Site {
    #[serde(rename = "functionName")]
    name: String,
    url: String,
    line: u32,
    column: u32,
    bytes: u64,
    hits: u32,
}

impl Tree {
    pub fn new() -> Self {
        let frame = Frame { name: String::from("(root)"), ..Frame::default() };
        Self { nodes: vec![Node { frame, ..Node::default() }], known: HashMap::new() }
    }

    pub fn add(&mut self, stack: impl IntoIterator<Item = Frame>, weight: u64) {
        let mut at = 0;
        for frame in stack {
            let next = self.nodes.len();
            let found = *self.known.entry((at, frame.clone())).or_insert(next);
            if found == next {
                self.nodes.push(Node { frame, ..Node::default() });
                self.nodes[at].children.push(next);
            }
            at = found;
        }
        self.nodes[at].own += weight;
    }

    pub fn cpu_profile(&self, started_ms: i64, ended_ms: i64) -> Value {
        let (start, end) = (started_ms * 1000, ended_ms * 1000);
        let total: u64 = self.nodes.iter().map(|node| node.own).sum();
        let delta = (end - start) / i64::try_from(total).unwrap_or(i64::MAX).max(1);
        let ids = |indexes: &[usize]| indexes.iter().map(|index| index + 1).collect::<Vec<_>>();
        let nodes: Vec<Value> = (1..)
            .zip(&self.nodes)
            .map(|(id, node)| {
                json!({"id": id, "callFrame": node.frame.json(), "hitCount": node.own, "children": ids(&node.children)})
            })
            .collect();
        let samples: Vec<usize> =
            (1..).zip(&self.nodes).flat_map(|(id, node)| (0..node.own).map(move |_| id)).collect();
        let deltas = vec![delta; samples.len()];
        json!({"nodes": nodes, "startTime": start, "endTime": end, "samples": samples, "timeDeltas": deltas})
    }

    fn branch(&self, index: usize) -> Value {
        let node = &self.nodes[index];
        let children: Vec<Value> = node.children.iter().map(|child| self.branch(*child)).collect();
        json!({"callFrame": node.frame.json(), "selfSize": node.own, "id": index + 1, "children": children})
    }

    pub fn sampling_profile(&self) -> Value {
        let samples: Vec<Value> = (1..)
            .zip(&self.nodes)
            .filter(|(_, node)| node.own > 0)
            .map(|(id, node)| json!({"size": node.own, "nodeId": id, "ordinal": id}))
            .collect();
        json!({"head": self.branch(0), "samples": samples})
    }

    pub fn top_sites(&self) -> Value {
        let mut sites: IndexMap<&Frame, (u64, u32)> = IndexMap::new();
        for node in self.nodes.iter().filter(|node| node.own > 0) {
            let site = sites.entry(&node.frame).or_default();
            *site = (site.0 + node.own, site.1 + 1);
        }
        sites.sort_by(|_, a, _, b| b.0.cmp(&a.0));
        let shown = |text: &str, other: &str| if text.is_empty() { other.to_owned() } else { text.to_owned() };
        let sites = sites.into_iter().map(|(frame, (bytes, hits))| Site {
            name: shown(&frame.name, "(anonymous)"),
            url: shown(&frame.url, "(internal)"),
            line: frame.line.max(1),
            column: 1,
            bytes,
            hits,
        });
        serde_json::to_value(sites.collect::<Vec<_>>()).unwrap_or_default()
    }

    pub fn heap_snapshot(&self) -> Value {
        let mut strings: IndexMap<String, usize> = IndexMap::new();
        let mut text = |value: &str| {
            let next = strings.len();
            *strings.entry(value.to_owned()).or_insert(next)
        };
        let edge = text("child");
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for (index, node) in self.nodes.iter().enumerate() {
            let kind = usize::from(index > 0);
            nodes.push(json!([kind, text(&node.frame.name), index * 2 + 1, node.own, node.children.len(), 0]));
            edges.extend(node.children.iter().flat_map(|child| [0, edge, child * NODE_FIELDS]));
        }
        let nodes: Vec<Value> =
            nodes.into_iter().flat_map(|node| node.as_array().cloned().unwrap_or_default()).collect();
        let strings: Vec<String> = strings.into_keys().collect();
        json!({
            "snapshot": {
                "meta": {
                    "node_fields": ["type", "name", "id", "self_size", "edge_count", "detachedness"],
                    "node_types": [SNAPSHOT_KINDS, "string", "number", "number", "number", "number"],
                    "edge_fields": ["type", "name_or_index", "to_node"],
                    "edge_types": [["property"], "string_or_number", "node"],
                    "trace_function_info_fields": [],
                    "trace_node_fields": [],
                    "sample_fields": [],
                    "location_fields": []
                },
                "node_count": self.nodes.len(),
                "edge_count": edges.len() / 3,
                "trace_function_count": 0
            },
            "nodes": nodes,
            "edges": edges,
            "trace_function_infos": [],
            "trace_tree": [],
            "samples": [],
            "locations": [],
            "strings": strings
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Tree {
        let frame = |name: &str| Frame { name: name.to_owned(), ..Frame::default() };
        let mut tree = Tree::new();
        tree.add([frame("main"), frame("play")], 3);
        tree.add([frame("main"), frame("load")], 1);
        tree.add([frame("main"), frame("load"), frame("play")], 2);
        tree
    }

    #[test]
    fn a_cpu_profile_has_one_sample_for_each_hit() {
        let profile = tree().cpu_profile(1000, 1006);
        assert_eq!(profile["samples"], json!([3, 3, 3, 4, 5, 5]));
        assert_eq!(profile["timeDeltas"], json!([1000, 1000, 1000, 1000, 1000, 1000]));
        assert_eq!(profile["nodes"][1]["children"], json!([3, 4]));
    }

    #[test]
    fn sites_are_added_up_over_their_callers() {
        let sites = tree().top_sites();
        assert_eq!(
            (&sites[0]["functionName"], &sites[0]["bytes"], &sites[0]["hits"]),
            (&json!("play"), &json!(5), &json!(2))
        );
        assert_eq!((&sites[1]["functionName"], &sites[1]["bytes"]), (&json!("load"), &json!(1)));
    }

    #[test]
    fn a_heap_snapshot_is_a_flat_graph() {
        let snapshot = tree().heap_snapshot();
        assert_eq!(snapshot["nodes"].as_array().map(Vec::len), Some(5 * NODE_FIELDS));
        assert_eq!(snapshot["edges"], json!([0, 0, 6, 0, 0, 12, 0, 0, 18, 0, 0, 24]));
        assert_eq!(snapshot["strings"], json!(["child", "(root)", "main", "play", "load"]));
    }
}
