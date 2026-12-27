//! [`Scene`] — a named snapshot of every node's parameters (architecture §16.2).
//!
//! A scene is the *parameter set* of a graph, not its topology: it says "these knobs, at
//! these values". Recall is therefore total over a graph of the same shape and an error on
//! an unknown node id, so a stale scene cannot silently half-apply.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::GraphError;
use crate::graph::{Graph, Plan};

/// A named snapshot of node parameters, keyed by node id (`BTreeMap`, so the JSON is
/// stable and diffable).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub name: String,
    /// The same raw values `Node::params` holds, in the same encoding: a non-finite
    /// parameter is written as `null` and read back as "absent" (see
    /// [`crate::graph::params_serde`]), so a scene captured from a graph with a non-finite
    /// parameter round-trips too.
    #[serde(
        serialize_with = "params_map_serde::serialize",
        deserialize_with = "params_map_serde::deserialize"
    )]
    pub params: BTreeMap<String, Vec<f64>>,
}

/// Serde for [`Scene::params`]: a map of parameter vectors in the [`Node`] encoding.
///
/// A scene snapshots `Graph::nodes` verbatim, so it can hold the same non-finite values;
/// without this it wrote `null` in a form its own loader refused, exactly like `Node`
/// before issue #23.
mod params_map_serde {
    use std::collections::BTreeMap;

    use serde::ser::{Serialize, SerializeMap, Serializer};
    use serde::{Deserialize, Deserializer};

    use crate::graph::params_serde;

    /// A borrowed parameter vector, in the shared encoding.
    struct ParamVec<'a>(&'a [f64]);

    impl Serialize for ParamVec<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            params_serde::serialize(self.0, serializer)
        }
    }

    /// An owned parameter vector, in the shared encoding.
    struct OwnedParams(Vec<f64>);

    impl<'de> Deserialize<'de> for OwnedParams {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            params_serde::deserialize(deserializer).map(Self)
        }
    }

    pub fn serialize<S: Serializer>(
        params: &BTreeMap<String, Vec<f64>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(params.len()))?;
        for (node_id, values) in params {
            map.serialize_entry(node_id, &ParamVec(values))?;
        }
        map.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, Vec<f64>>, D::Error> {
        let raw = BTreeMap::<String, OwnedParams>::deserialize(deserializer)?;
        Ok(raw
            .into_iter()
            .map(|(node_id, values)| (node_id, values.0))
            .collect())
    }
}

impl Scene {
    /// An empty scene.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            params: BTreeMap::new(),
        }
    }

    /// Snapshot every node's raw `params` in `graph`.
    pub fn capture(name: impl Into<String>, graph: &Graph) -> Self {
        Self {
            name: name.into(),
            params: graph
                .nodes
                .iter()
                .map(|node| (node.id.clone(), node.params.clone()))
                .collect(),
        }
    }

    /// The params this scene remembers for `node_id`.
    pub fn get(&self, node_id: &str) -> Option<&Vec<f64>> {
        self.params.get(node_id)
    }

    /// Write the snapshot into `graph`; returns how many nodes were updated.
    ///
    /// Every entry must name a node of the graph ([`GraphError::UnknownSceneNode`]) — a
    /// scene captured from another graph is a mistake, not a partial recall. Node ids the
    /// scene does not mention are left untouched.
    pub fn apply(&self, graph: &mut Graph) -> Result<usize, GraphError> {
        // Check first, mutate second: a failing scene changes nothing.
        for node_id in self.params.keys() {
            if graph.node_index(node_id).is_none() {
                return Err(GraphError::UnknownSceneNode {
                    scene: self.name.clone(),
                    node: node_id.clone(),
                });
            }
        }
        let mut updated = 0;
        for node in &mut graph.nodes {
            if let Some(params) = self.params.get(&node.id) {
                node.params = params.clone();
                updated += 1;
            }
        }
        Ok(updated)
    }

    /// Recall into a compiled plan — no recompile, no re-wiring: the affected nodes (and
    /// everything downstream of them) are re-evaluated on the next frame.
    ///
    /// Every entry is checked first (the node exists, the parameter count fits) and written
    /// only once all of them are known to be good, so a failing recall leaves the plan
    /// untouched — the same rule [`Scene::apply`] follows for a graph (issue #20).
    pub fn apply_to_plan(&self, plan: &mut Plan) -> Result<usize, GraphError> {
        // Check first, mutate second: a failing scene changes nothing.
        for (node_id, params) in &self.params {
            plan.resolve_params(node_id, params)
                .map_err(|err| self.plan_error(node_id, err))?;
        }
        for (node_id, params) in &self.params {
            plan.set_params(node_id, params)
                .map_err(|err| self.plan_error(node_id, err))?;
        }
        Ok(self.params.len())
    }

    /// [`GraphError::UnknownNode`] in scene terms; every other error passes through.
    fn plan_error(&self, node_id: &str, err: GraphError) -> GraphError {
        match err {
            GraphError::UnknownNode { .. } => GraphError::UnknownSceneNode {
                scene: self.name.clone(),
                node: node_id.to_string(),
            },
            other => other,
        }
    }

    /// JSON form (a project file holds a `Vec<Scene>` next to the graph).
    pub fn to_json(&self) -> Result<String, GraphError> {
        serde_json::to_string(self).map_err(|e| GraphError::Json(e.to_string()))
    }

    /// Parse a scene from JSON.
    pub fn from_json(src: &str) -> Result<Self, GraphError> {
        serde_json::from_str(src).map_err(|e| GraphError::Json(e.to_string()))
    }
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Node;
    use crate::modules::Registry;

    /// `text -> fit -> scan`, the acceptance chain, with `fit` at a known margin.
    fn compiled_plan() -> Plan {
        let mut graph = Graph::new();
        let t = graph.add_node(Node::new("text", "text").with_text("A"));
        let f = graph.add_node(Node::new("fit", "fit").with_params(vec![0.3]));
        let s = graph.add_node(Node::new("scan", "scan"));
        graph.connect((t, 0), (f, 0));
        graph.connect((f, 0), (s, 0));
        graph
            .compile(&Registry::builtin())
            .expect("the acceptance chain compiles")
    }

    /// A scene that fails half-way must leave the plan exactly as it was — the same rule
    /// [`Scene::apply`] follows for a graph.
    #[test]
    fn issue_20_apply_to_plan_changes_nothing_on_error() {
        let mut plan = compiled_plan();
        assert_eq!(plan.params("fit"), Some(&[0.3][..]));

        // Unknown node: `"fit"` sorts before `"zzz"`, so a half-applying loop would have
        // written the new margin before it reached the entry that fails.
        let mut foreign = Scene::new("bad");
        foreign.params.insert("fit".to_string(), vec![0.05]);
        foreign.params.insert("zzz".to_string(), vec![0.5]);
        assert_eq!(
            foreign.apply_to_plan(&mut plan).unwrap_err(),
            GraphError::UnknownSceneNode {
                scene: "bad".to_string(),
                node: "zzz".to_string(),
            }
        );
        assert_eq!(
            plan.params("fit"),
            Some(&[0.3][..]),
            "a failed recall must not apply the nodes before the bad one"
        );

        // Bad parameter count: `"fit"` again sorts before `"scan"`.
        let mut too_many = Scene::new("too-many");
        too_many.params.insert("fit".to_string(), vec![0.05]);
        too_many.params.insert("scan".to_string(), vec![0.0; 9]);
        match too_many.apply_to_plan(&mut plan).unwrap_err() {
            GraphError::ParamCount {
                node,
                expected,
                got,
            } => assert_eq!((node.as_str(), expected, got), ("scan", 5, 9)),
            other => panic!("expected ParamCount, got {other:?}"),
        }
        assert_eq!(
            plan.params("fit"),
            Some(&[0.3][..]),
            "a param-count error must not apply the earlier nodes either"
        );

        // The pre-check is not a blanket refusal: a good scene still applies.
        let mut good = Scene::new("good");
        good.params.insert("fit".to_string(), vec![0.05]);
        assert_eq!(good.apply_to_plan(&mut plan).unwrap(), 1);
        assert_eq!(plan.params("fit"), Some(&[0.05][..]));
    }
}
