//! The graph itself: [`Node`], [`Edge`], [`Graph`], `compile` and the compiled [`Plan`].

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::GraphError;
use crate::modules::Registry;
use crate::{
    fnv_bytes, fnv_u64, FrameCtx, Module, ParamSpec, PortSpec, PortType, Value, FNV_OFFSET,
};
use owb_core::frame::Frame;

// ---------------------------------------------------------------------- Node/Edge

/// One node of the graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// Stable, human-readable id (unique within a graph; scenes key on it).
    pub id: String,
    /// Registry key of the module to instantiate.
    pub kind: String,
    /// Numeric parameters, positionally matched to the module's `params()`.
    ///
    /// Shorter than the parameter list means "use the defaults for the rest"; longer is
    /// [`GraphError::ParamCount`]. Values are clamped by [`ParamSpec::resolve`] at compile
    /// time, so a hand-edited project file cannot push a module out of range. A non-finite
    /// value has no JSON spelling, so it is written as `null` and read back as "absent"
    /// (see [`params_serde`]).
    #[serde(
        serialize_with = "params_serde::serialize",
        deserialize_with = "params_serde::deserialize"
    )]
    pub params: Vec<f64>,
    /// Free-form string channel, read by generators that need one (`text`). Empty for
    /// every other module and therefore omitted from the JSON.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
}

impl Node {
    pub fn new(id: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: kind.into(),
            params: Vec::new(),
            text: String::new(),
        }
    }

    pub fn with_params(mut self, params: Vec<f64>) -> Self {
        self.params = params;
        self
    }

    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }
}

/// Serde for [`Node::params`] — the `null` spelling of a non-finite parameter.
///
/// JSON has no `NaN`/`±Inf`. `serde_json` writes them as `null` and then refuses to read
/// that `null` back as an `f64`, so a graph with a non-finite parameter serialised to JSON
/// its own loader rejected (issue #23). Such a value has no meaning anyway — `compile`
/// resolves it to the [`ParamSpec`] default — so the field writes it as `null` and reads
/// `null` back as `NaN`, i.e. *absent*: the very value that resolves to that default. Both
/// directions stay total, and positions of the remaining parameters are preserved.
///
/// [`crate::Scene::params`] snapshots the same raw values, so it uses this encoding too.
pub(crate) mod params_serde {
    use std::fmt;

    use serde::de::{SeqAccess, Visitor};
    use serde::ser::SerializeSeq;
    use serde::{Deserializer, Serializer};

    /// `[0.5, NaN]` -> `[0.5, null]`.
    pub fn serialize<S: Serializer>(params: &[f64], serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(params.len()))?;
        for value in params {
            // `None` is a JSON `null`; `Some` is the number itself.
            seq.serialize_element(&value.is_finite().then_some(*value))?;
        }
        seq.end()
    }

    /// `[0.5, null]` -> `[0.5, NaN]`.
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f64>, D::Error> {
        deserializer.deserialize_seq(ParamsVisitor)
    }

    /// Collects numbers, turning each `null` into the "no value" marker.
    struct ParamsVisitor;

    impl<'de> Visitor<'de> for ParamsVisitor {
        type Value = Vec<f64>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence of numbers, null for a non-finite parameter")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut params = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(value) = seq.next_element::<Option<f64>>()? {
                params.push(value.unwrap_or(f64::NAN));
            }
            Ok(params)
        }
    }
}

/// One connection: `from` port of one node into `to` port of another.
///
/// Both endpoints are `(node index, port index)`. The source port must be `0` (a module
/// has exactly one output); the target port indexes the target's `ports()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Edge {
    pub from: (usize, usize),
    pub to: (usize, usize),
}

impl Edge {
    pub const fn new(from: (usize, usize), to: (usize, usize)) -> Self {
        Self { from, to }
    }
}

// --------------------------------------------------------------------- Graph

/// A typed DAG, serialisable to / from JSON.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a node and return its index.
    pub fn add_node(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    /// Connect an output to an input. Errors are raised by [`Graph::compile`], not here —
    /// editing stays infallible so a UI can build a temporarily invalid graph.
    pub fn connect(&mut self, from: (usize, usize), to: (usize, usize)) {
        self.edges.push(Edge::new(from, to));
    }

    /// Index of the node with this id.
    pub fn node_index(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.id == id)
    }

    /// Serialise to compact JSON (a project fragment, architecture §4).
    pub fn to_json(&self) -> Result<String, GraphError> {
        serde_json::to_string(self).map_err(|e| GraphError::Json(e.to_string()))
    }

    /// Serialise to indented JSON (project files).
    pub fn to_json_pretty(&self) -> Result<String, GraphError> {
        serde_json::to_string_pretty(self).map_err(|e| GraphError::Json(e.to_string()))
    }

    /// Parse a graph from JSON.
    pub fn from_json(src: &str) -> Result<Self, GraphError> {
        serde_json::from_str(src).map_err(|e| GraphError::Json(e.to_string()))
    }

    /// Validate the graph and build an executable [`Plan`].
    ///
    /// Everything checkable is checked here (see the crate docs for the list); `eval` is
    /// then total. The plan owns one module instance per node, so it is the unit that
    /// carries per-node state across frames.
    pub fn compile(&self, registry: &Registry) -> Result<Plan, GraphError> {
        let n = self.nodes.len();
        if n == 0 {
            return Err(GraphError::EmptyGraph);
        }

        // 1. ids are unique: scenes and `set_params` address nodes by id.
        for (i, node) in self.nodes.iter().enumerate() {
            if self.nodes[..i].iter().any(|other| other.id == node.id) {
                return Err(GraphError::DuplicateId {
                    id: node.id.clone(),
                });
            }
        }

        // 2. module shape and resolved params.
        let mut metas: Vec<ModuleShape> = Vec::with_capacity(n);
        let mut params: Vec<Vec<f64>> = Vec::with_capacity(n);
        for node in &self.nodes {
            let desc = registry
                .describe(&node.kind)
                .ok_or_else(|| GraphError::UnknownKind {
                    node: node.id.clone(),
                    kind: node.kind.clone(),
                })?;
            if node.params.len() > desc.params.len() {
                return Err(GraphError::ParamCount {
                    node: node.id.clone(),
                    expected: desc.params.len(),
                    got: node.params.len(),
                });
            }
            let resolved = desc
                .params
                .iter()
                .enumerate()
                .map(|(k, spec)| spec.resolve(node.params.get(k).copied()))
                .collect();
            metas.push(ModuleShape {
                ports: desc.ports,
                output: desc.output,
            });
            params.push(resolved);
        }

        // 3. edges: endpoints, ports, occupancy, types.
        let mut sources: Vec<Vec<Option<usize>>> =
            metas.iter().map(|m| vec![None; m.ports.len()]).collect();
        for edge in &self.edges {
            let (from_node, from_port) = edge.from;
            let (to_node, to_port) = edge.to;
            if from_node >= n {
                return Err(GraphError::NodeIndex { index: from_node });
            }
            if to_node >= n {
                return Err(GraphError::NodeIndex { index: to_node });
            }
            // v1: one output per module, so only port 0 can be a source.
            if from_port != 0 {
                return Err(GraphError::PortMissing {
                    node: self.nodes[from_node].id.clone(),
                    port: from_port,
                });
            }
            if to_port >= metas[to_node].ports.len() {
                return Err(GraphError::PortMissing {
                    node: self.nodes[to_node].id.clone(),
                    port: to_port,
                });
            }
            if sources[to_node][to_port].is_some() {
                return Err(GraphError::PortOccupied {
                    node: self.nodes[to_node].id.clone(),
                    port: to_port,
                });
            }
            let expected = metas[to_node].ports[to_port].ty;
            let found = metas[from_node].output;
            if expected != found {
                return Err(GraphError::TypeMismatch {
                    node: self.nodes[to_node].id.clone(),
                    port: metas[to_node].ports[to_port].name.to_string(),
                    expected,
                    found,
                });
            }
            sources[to_node][to_port] = Some(from_node);
        }

        // 4. every input port is driven (v1 has no optional ports).
        for (i, meta) in metas.iter().enumerate() {
            for (p, spec) in meta.ports.iter().enumerate() {
                if sources[i][p].is_none() {
                    return Err(GraphError::MissingInput {
                        node: self.nodes[i].id.clone(),
                        port: spec.name.to_string(),
                    });
                }
            }
        }

        // 5. topological order (Kahn). Seeded and pushed in node order, so the order — and
        // with it every error message — is deterministic.
        let (order, complete) = self.kahn();
        if !complete {
            let nodes = (0..n)
                .filter(|i| !order.contains(i))
                .map(|i| self.nodes[i].id.clone())
                .collect();
            return Err(GraphError::Cycle { nodes });
        }

        // 6. the sink is the last node with no outgoing edge.
        let mut has_out = vec![false; n];
        for edge in &self.edges {
            has_out[edge.from.0] = true;
        }
        let sink_node = (0..n).rev().find(|&i| !has_out[i]).unwrap_or(n - 1);

        // 7. one step per node, in topological order.
        let mut pos = vec![usize::MAX; n];
        for (step, &node) in order.iter().enumerate() {
            pos[node] = step;
        }
        let mut steps: Vec<Step> = Vec::with_capacity(n);
        for &node_idx in &order {
            let node = &self.nodes[node_idx];
            let module = registry
                .build(node)
                .ok_or_else(|| GraphError::UnknownKind {
                    node: node.id.clone(),
                    kind: node.kind.clone(),
                })?;
            let inputs = sources[node_idx]
                .iter()
                .filter_map(|src| src.map(|src_node| (pos[src_node], 0)))
                .collect();
            steps.push(Step {
                id: node.id.clone(),
                kind: node.kind.clone(),
                text: node.text.clone(),
                module,
                params: std::mem::take(&mut params[node_idx]),
                inputs,
                sig: None,
                last: Vec::new(),
            });
        }

        Ok(Plan {
            steps,
            sink_step: pos[sink_node],
        })
    }

    /// Kahn's algorithm. Returns the order produced and whether it covers every node;
    /// `false` means the nodes missing from the order sit on (or behind) a cycle.
    fn kahn(&self) -> (Vec<usize>, bool) {
        let n = self.nodes.len();
        let mut indegree = vec![0usize; n];
        let mut successors: Vec<Vec<usize>> = vec![Vec::new(); n];
        for edge in &self.edges {
            indegree[edge.to.0] += 1;
            successors[edge.from.0].push(edge.to.0);
        }
        let mut queue: Vec<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
        let mut order = Vec::with_capacity(n);
        let mut head = 0;
        while head < queue.len() {
            let node = queue[head];
            head += 1;
            order.push(node);
            for &next in &successors[node] {
                indegree[next] -= 1;
                if indegree[next] == 0 {
                    queue.push(next);
                }
            }
        }
        let complete = order.len() == n;
        (order, complete)
    }
}

/// What compile needs to know about a module without keeping its instance.
struct ModuleShape {
    ports: Vec<PortSpec>,
    output: PortType,
}

// ----------------------------------------------------------------------- Plan

/// A compiled, validated graph: modules instantiated, parameters resolved, order fixed.
#[derive(Default)]
pub struct Plan {
    steps: Vec<Step>,
    sink_step: usize,
}

/// One node, ready to run.
struct Step {
    id: String,
    /// Frozen module identity, hashed into the memo key.
    kind: String,
    text: String,
    module: Box<dyn Module>,
    /// Resolved, clamped parameters (frozen until [`Plan::set_params`]).
    params: Vec<f64>,
    /// `(step index, output index)` per input port; always an earlier step.
    inputs: Vec<(usize, usize)>,
    /// Memo key of the last evaluation (`None` = volatile).
    sig: Option<u64>,
    /// Outputs of the last evaluation; reused verbatim on a memo hit.
    last: Vec<Value>,
}

impl Plan {
    /// Evaluate the graph for `ctx` and return the sink's frame.
    ///
    /// The sink is the last node without an outgoing edge (see the crate docs). Its
    /// output must be a `Frame`; a geometry sink is [`GraphError::NoFrame`].
    pub fn eval_frame(&mut self, ctx: &FrameCtx) -> Result<Frame, GraphError> {
        self.eval_all(ctx);
        let step = self
            .steps
            .get(self.sink_step)
            .ok_or(GraphError::EmptyGraph)?;
        if let Some(frame) = step.last.iter().find_map(Value::as_frame) {
            return Ok(frame.clone());
        }
        Err(GraphError::NoFrame {
            node: step.id.clone(),
        })
    }

    /// Evaluate the graph for `ctx` and borrow the sink's outputs (one value for every
    /// v1 module).
    pub fn eval(&mut self, ctx: &FrameCtx) -> &[Value] {
        self.eval_all(ctx);
        self.steps
            .get(self.sink_step)
            .map_or(&[], |step| step.last.as_slice())
    }

    /// Re-evaluate every node for `ctx`, reusing memoised static subgraphs.
    pub fn eval_all(&mut self, ctx: &FrameCtx) {
        for i in 0..self.steps.len() {
            self.eval_step(i, ctx);
        }
    }

    /// Evaluate only the steps `id` depends on (its ancestor closure, in plan order) and
    /// return the first output `id` left in `last`.
    ///
    /// Every step that runs does the same arithmetic and writes the same memo state
    /// (`sig` / `last`) as in [`Plan::eval_all`]; steps outside the closure are not
    /// touched, so a later [`Plan::eval_all`] or [`Plan::eval_frame`] reuses the ancestors'
    /// memo entries and computes only what is still missing. The sink only runs when it is
    /// an ancestor of `id` (never, for an intermediate node) — which is what lets a host
    /// read a pre-scan `Geo` without paying for the scan.
    ///
    /// `None` for an unknown `id`, and then no step is evaluated.
    pub fn eval_node<'a>(&'a mut self, ctx: &FrameCtx, id: &str) -> Option<&'a Value> {
        let index = self.steps.iter().position(|step| step.id == id)?;

        // The ancestor closure. Inputs are always earlier steps, so this stays inside
        // `0..=index` and the loop below can walk forward in plan order.
        let mut needed = vec![false; self.steps.len()];
        needed[index] = true;
        let mut pending = vec![index];
        while let Some(step) = pending.pop() {
            for (src, _) in &self.steps[step].inputs {
                if !needed[*src] {
                    needed[*src] = true;
                    pending.push(*src);
                }
            }
        }

        for i in 0..=index {
            if needed[i] {
                self.eval_step(i, ctx);
            }
        }
        self.steps[index].last.first()
    }

    /// Evaluate step `i` for `ctx`, reusing its memo entry when the key matches.
    ///
    /// The one implementation of the per-step rule shared by [`Plan::eval_all`] and
    /// [`Plan::eval_node`]: memo key from the frozen node identity and the inputs' keys,
    /// no key for a frame-dependent or volatile step, `last` and `sig` written on a miss.
    fn eval_step(&mut self, i: usize, ctx: &FrameCtx) {
        // Inputs always come from earlier steps, so the two halves never overlap.
        let (head, tail) = self.steps.split_at_mut(i);
        let Some(step) = tail.first_mut() else { return };

        // Memo key: the frozen node identity plus the keys of the inputs. A step is
        // volatile when it reads the clock or when anything upstream is volatile.
        let mut key = FNV_OFFSET;
        key = fnv_bytes(key, step.kind.as_bytes());
        key = fnv_bytes(key, step.text.as_bytes());
        for p in &step.params {
            key = fnv_u64(key, p.to_bits());
        }
        let mut volatile = false;
        for (src, _) in &step.inputs {
            match head.get(*src).and_then(|s| s.sig) {
                Some(sig) => key = fnv_u64(key, sig),
                None => volatile = true,
            }
        }
        let key = if volatile || step.module.frame_dependent() {
            None
        } else {
            Some(key)
        };

        if let Some(k) = key {
            if step.sig == Some(k) && !step.last.is_empty() {
                return; // memo hit: nothing recomputed, nothing cloned
            }
        }

        let mut inputs: Vec<Value> = Vec::with_capacity(step.inputs.len());
        for (port, (src, out)) in step.inputs.iter().enumerate() {
            let fallback = step
                .module
                .ports()
                .get(port)
                .map_or(PortType::Geo, |spec| spec.ty);
            let value = head
                .get(*src)
                .and_then(|s| s.last.get(*out))
                .cloned()
                .unwrap_or_else(|| Value::empty(fallback));
            inputs.push(value);
        }

        step.last = step.module.eval(ctx, &inputs, &step.params);
        step.sig = key;
    }

    /// Change one node's parameters in place (a scene recall without a recompile).
    ///
    /// Values are resolved against the module's [`ParamSpec`]s exactly as at compile time.
    /// The node — and, through the memo key, everything downstream — is re-evaluated on the
    /// next frame; every other static node stays cached.
    ///
    /// The node id and the parameter count are checked before anything is written, so an
    /// error leaves the plan exactly as it was.
    pub fn set_params(&mut self, node_id: &str, params: &[f64]) -> Result<(), GraphError> {
        let index = self.step_index(node_id)?;
        let resolved = self.resolve_params_at(index, params)?;
        let step = &mut self.steps[index];
        step.params = resolved;
        step.sig = None;
        Ok(())
    }

    /// The resolved form of `params` for `node_id` — what [`Plan::set_params`] would store —
    /// or the error it would return.
    ///
    /// Changes nothing. A caller with several nodes to write can therefore check all of
    /// them first and apply only once every one is known to be good, which is what keeps
    /// [`crate::Scene::apply_to_plan`] atomic (issue #20).
    pub(crate) fn resolve_params(
        &self,
        node_id: &str,
        params: &[f64],
    ) -> Result<Vec<f64>, GraphError> {
        let index = self.step_index(node_id)?;
        self.resolve_params_at(index, params)
    }

    /// Index of `node_id` in `steps`, or [`GraphError::UnknownNode`].
    fn step_index(&self, node_id: &str) -> Result<usize, GraphError> {
        self.steps
            .iter()
            .position(|step| step.id == node_id)
            .ok_or_else(|| GraphError::UnknownNode {
                id: node_id.to_string(),
            })
    }

    /// [`Plan::resolve_params`] for a step index taken from [`Plan::step_index`].
    fn resolve_params_at(&self, index: usize, params: &[f64]) -> Result<Vec<f64>, GraphError> {
        let step = &self.steps[index];
        let specs: &[ParamSpec] = step.module.params();
        if params.len() > specs.len() {
            return Err(GraphError::ParamCount {
                node: step.id.clone(),
                expected: specs.len(),
                got: params.len(),
            });
        }
        Ok(specs
            .iter()
            .enumerate()
            .map(|(k, spec)| spec.resolve(params.get(k).copied()))
            .collect())
    }

    /// The node ids in evaluation order.
    pub fn order(&self) -> Vec<&str> {
        self.steps.iter().map(|step| step.id.as_str()).collect()
    }

    /// The sink's node id.
    pub fn sink(&self) -> &str {
        self.steps
            .get(self.sink_step)
            .map_or("", |step| step.id.as_str())
    }

    /// Number of nodes in the plan.
    pub fn len(&self) -> usize {
        self.steps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// The resolved parameters of one node.
    pub fn params(&self, node_id: &str) -> Option<&[f64]> {
        self.steps
            .iter()
            .find(|step| step.id == node_id)
            .map(|step| step.params.as_slice())
    }

    /// The value a node left behind in the **last** evaluation, by id.
    ///
    /// `None` when no node has that id, and also when the node has not run yet: the plan
    /// stores outputs only from an evaluation. Call it *after* [`Plan::eval`],
    /// [`Plan::eval_all`] or [`Plan::eval_frame`]; reading before the first one is `None`,
    /// never a panic, so a host can ask for an intermediate node — the pre-scan `Geo` the
    /// project engine morphs between — without compiling that node as a sink.
    ///
    /// A v1 module has exactly one output; that output is the value returned here.
    pub fn node_value(&self, id: &str) -> Option<&Value> {
        self.steps
            .iter()
            .find(|step| step.id == id)
            .and_then(|step| step.last.first())
    }
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("order", &self.order())
            .field("sink", &self.sink())
            .finish()
    }
}

// ----------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use owb_scan::{scan_frame, ScanParams};

    /// `text -> morph -> scan`, the smallest graph that renders a parameterised node.
    fn morph_graph(params: Vec<f64>) -> Graph {
        let mut graph = Graph::new();
        let a = graph.add_node(Node::new("a", "text").with_text("AB"));
        let b = graph.add_node(Node::new("b", "text").with_text("CD"));
        let m = graph.add_node(Node::new("m", "morph").with_params(params));
        let s = graph.add_node(Node::new("s", "scan"));
        graph.connect((a, 0), (m, 0));
        graph.connect((b, 0), (m, 1));
        graph.connect((m, 0), (s, 0));
        graph
    }

    /// `Plan::node_value` reads any node's output from the last evaluation — not just the
    /// sink's — and is total before one has run.
    #[test]
    fn plan_node_value_reads_intermediate_outputs_after_eval() {
        let graph = morph_graph(vec![0.5]);
        let mut plan = graph.compile(&Registry::builtin()).expect("compiles");
        let ctx = FrameCtx::default();

        // Nothing has been evaluated: no value, and no panic for either a known id or an
        // unknown one.
        assert!(plan.node_value("m").is_none(), "no evaluation has run yet");
        assert!(plan.node_value("s").is_none());
        assert!(plan.node_value("no-such-node").is_none());

        plan.eval_all(&ctx);

        // "m" is an intermediate node (its output feeds the sink's geometry port).
        let morph = plan
            .node_value("m")
            .and_then(Value::as_geo)
            .cloned()
            .expect("the morph node leaves a Geo");
        assert!(!morph.is_empty(), "AB -> CD at t = 0.5 has geometry");
        assert!(matches!(plan.node_value("a"), Some(Value::Geo(_))));
        assert!(
            matches!(plan.node_value("s"), Some(Value::Frame(_))),
            "the sink leaves a Frame"
        );
        assert!(plan.node_value("no-such-node").is_none());

        // The sink's value is the one its input consumed: scanning the intermediate by
        // hand reproduces the sink's frame bit for bit.
        let frame = plan
            .node_value("s")
            .and_then(Value::as_frame)
            .expect("the sink leaves a Frame");
        let params = ScanParams::new(ctx.n, ctx.fs);
        assert_eq!(frame, &scan_frame(&morph, &params, ctx.frame, 0));

        // It is the same storage `eval` returns (the plan has one output list per node).
        let sink = plan.eval(&ctx).to_vec();
        assert_eq!(plan.node_value("s"), sink.first());

        // And the accessor follows the *last* evaluation: re-parameterising the morph
        // moves the intermediate value.
        let before = morph.clone();
        plan.set_params("m", &[0.0, 1.0])
            .expect("m takes both parameters");
        plan.eval_all(&ctx);
        let moved = plan
            .node_value("m")
            .and_then(Value::as_geo)
            .expect("the morph node still leaves a Geo");
        assert_ne!(moved, &before, "t = 0 is not t = 0.5");
    }

    /// `eval_node` evaluates the requested node and its ancestors only: the scan sink of a
    /// `text -> morph -> scan` chain stays untouched, an unknown id runs nothing, and a
    /// later `eval_frame` still equals a fresh evaluation (the memo is shared).
    #[test]
    fn plan_eval_node_runs_only_the_ancestor_closure() {
        let graph = morph_graph(vec![0.5]);
        let mut plan = graph.compile(&Registry::builtin()).expect("compiles");
        let ctx = FrameCtx::default();

        // An unknown id: no value, and not one step has run.
        assert!(plan.eval_node(&ctx, "no-such-node").is_none());
        assert!(plan.node_value("a").is_none());
        assert!(plan.node_value("m").is_none());
        assert!(plan.node_value("s").is_none());

        // Reading the intermediate node evaluates it and the two generators feeding it,
        // but not the scan: the sink has not run, so it has left nothing behind.
        let morph = plan
            .eval_node(&ctx, "m")
            .and_then(Value::as_geo)
            .cloned()
            .expect("the morph node leaves a Geo");
        assert!(!morph.is_empty(), "AB -> CD at t = 0.5 has geometry");
        assert!(matches!(plan.node_value("a"), Some(Value::Geo(_))));
        assert!(matches!(plan.node_value("b"), Some(Value::Geo(_))));
        assert!(
            plan.node_value("s").is_none(),
            "eval_node must not run the scan sink"
        );

        // The ancestors' memo entries are the ones `eval_all` would have written: a full
        // frame now equals a fresh plan's first frame.
        let mut fresh = graph.compile(&Registry::builtin()).expect("compiles");
        let fresh_frame = fresh.eval_frame(&ctx).expect("the sink scans");
        let frame = plan.eval_frame(&ctx).expect("the sink scans");
        assert_eq!(
            frame, fresh_frame,
            "eval_node must not change the frame a later eval_frame produces"
        );

        // Asking for the sink evaluates the whole chain and returns its output.
        assert!(matches!(plan.eval_node(&ctx, "s"), Some(Value::Frame(_))));

        // `eval_node` also picks up a parameter change, exactly like `eval_all`.
        plan.set_params("m", &[0.0, 1.0])
            .expect("m takes both parameters");
        let moved = plan
            .eval_node(&ctx, "m")
            .and_then(Value::as_geo)
            .expect("the morph node still leaves a Geo");
        assert_ne!(moved, &morph, "t = 0 is not t = 0.5");
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// How often the counting `scan` double below has been evaluated.
    static COUNTING_SCAN_EVALS: AtomicUsize = AtomicUsize::new(0);

    /// A `scan`-shaped module that counts its evaluations, so a test can prove `eval_node`
    /// skipped a node instead of trusting the value slot to be empty.
    struct CountingScan;

    impl Module for CountingScan {
        fn name(&self) -> &str {
            "scan"
        }

        fn ports(&self) -> &[PortSpec] {
            static PORTS: [PortSpec; 1] = [PortSpec::new("geo", PortType::Geo)];
            &PORTS
        }

        fn output_type(&self) -> PortType {
            PortType::Frame
        }

        fn frame_dependent(&self) -> bool {
            true
        }

        fn eval(&mut self, ctx: &FrameCtx, _inputs: &[Value], _params: &[f64]) -> Vec<Value> {
            COUNTING_SCAN_EVALS.fetch_add(1, Ordering::SeqCst);
            vec![Value::Frame(owb_core::frame::Frame::new(ctx.frame, ctx.n))]
        }
    }

    fn counting_scan(_node: &Node) -> Box<dyn Module> {
        Box::new(CountingScan)
    }

    /// A counting `Module` (the trait is object-safe and registrable by a plain `fn`
    /// factory) proves the scan module really was not evaluated.
    #[test]
    fn plan_eval_node_does_not_evaluate_the_scan_module() {
        let mut registry = Registry::builtin();
        registry.register("scan", counting_scan);

        let mut graph = Graph::new();
        let a = graph.add_node(Node::new("a", "text").with_text("AB"));
        let s = graph.add_node(Node::new("s", "scan"));
        graph.connect((a, 0), (s, 0));
        let mut plan = graph.compile(&registry).expect("compiles");
        let ctx = FrameCtx::default();

        COUNTING_SCAN_EVALS.store(0, Ordering::SeqCst);
        assert!(plan.eval_node(&ctx, "a").is_some());
        assert_eq!(
            COUNTING_SCAN_EVALS.load(Ordering::SeqCst),
            0,
            "reading the text node must not run the scan"
        );
        assert!(plan.eval_node(&ctx, "no-such-node").is_none());
        assert_eq!(
            COUNTING_SCAN_EVALS.load(Ordering::SeqCst),
            0,
            "an unknown id must not run any step"
        );

        assert!(matches!(plan.eval_node(&ctx, "s"), Some(Value::Frame(_))));
        assert_eq!(
            COUNTING_SCAN_EVALS.load(Ordering::SeqCst),
            1,
            "asking for the sink itself runs its scan once"
        );
    }

    /// JSON has no NaN/Inf: `to_json` must write something `from_json` reads back, and a
    /// non-finite parameter keeps its meaning ("use the [`ParamSpec`] default").
    #[test]
    fn issue_23_non_finite_params_round_trip_through_json() {
        let graph = morph_graph(vec![f64::NAN, f64::INFINITY]);

        let json = graph
            .to_json()
            .expect("a graph with a non-finite param must still serialise");
        assert!(
            json.contains("null"),
            "non-finite params are written as null: {json}"
        );

        // The load side must accept what the save side wrote (#23: it refused the null).
        let parsed = Graph::from_json(&json).expect("to_json's own output must load");
        // Re-serialising is stable, so a project file does not drift on every save.
        assert_eq!(parsed.to_json().unwrap(), json);

        // The meaning survives: both graphs compile to the same resolved parameters.
        let original = graph.compile(&Registry::builtin()).expect("compiles");
        let reloaded = parsed.compile(&Registry::builtin()).expect("reloads");
        assert_eq!(original.params("m"), reloaded.params("m"));
        assert_eq!(original.order(), reloaded.order());

        // The pretty form takes the same path.
        let pretty = graph.to_json_pretty().unwrap();
        assert!(Graph::from_json(&pretty).is_ok());

        // A scene snapshots the same raw values, so the project document round-trips
        // graph *and* scenes (same rule, same encoding).
        let scene = crate::Scene::capture("draft", &graph);
        let scene_json = scene.to_json().expect("the scene serialises");
        assert!(
            crate::Scene::from_json(&scene_json).is_ok(),
            "a scene with a non-finite param must load back: {scene_json}"
        );
    }
}
