//! [`GraphError`] — everything `compile`, `eval_frame` and the scene helpers can refuse.
//!
//! Malformed graphs are errors, never panics (contract rule 5). Every variant names the
//! node(s) involved by id so a UI can point at them, and `Display` is deterministic
//! (node order, never a hash order).

use std::fmt;

use crate::PortType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    /// A graph with no nodes has nothing to evaluate.
    EmptyGraph,
    /// The node's `kind` is not registered.
    UnknownKind { node: String, kind: String },
    /// Two nodes share an id (scenes and lookups key on it).
    DuplicateId { id: String },
    /// No node carries this id.
    UnknownNode { id: String },
    /// An edge endpoint is not a node index of this graph.
    NodeIndex { index: usize },
    /// The target has no such input port.
    PortMissing { node: String, port: usize },
    /// Two edges drive the same input port.
    PortOccupied { node: String, port: usize },
    /// A required input port is not driven.
    MissingInput { node: String, port: String },
    /// An edge's source type does not match the target port's type.
    TypeMismatch {
        node: String,
        port: String,
        expected: PortType,
        found: PortType,
    },
    /// The graph is not a DAG; these are the nodes left over after topological sorting.
    Cycle { nodes: Vec<String> },
    /// `params` is longer than the module's parameter list.
    ParamCount {
        node: String,
        expected: usize,
        got: usize,
    },
    /// The requested node (or the sink) produced no `Frame`.
    NoFrame { node: String },
    /// A scene names a node id the graph does not have.
    UnknownSceneNode { scene: String, node: String },
    /// Graph JSON could not be written or read.
    Json(String),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphError::EmptyGraph => f.write_str("graph has no nodes"),
            GraphError::UnknownKind { node, kind } => {
                write!(f, "node {node:?}: unknown module kind {kind:?}")
            }
            GraphError::DuplicateId { id } => write!(f, "duplicate node id {id:?}"),
            GraphError::UnknownNode { id } => write!(f, "no node with id {id:?}"),
            GraphError::NodeIndex { index } => {
                write!(f, "edge endpoint {index} is not a node of this graph")
            }
            GraphError::PortMissing { node, port } => {
                write!(f, "node {node:?}: input port {port} does not exist")
            }
            GraphError::PortOccupied { node, port } => {
                write!(f, "node {node:?}: input port {port} is driven twice")
            }
            GraphError::MissingInput { node, port } => {
                write!(f, "node {node:?}: input port {port:?} is not connected")
            }
            GraphError::TypeMismatch {
                node,
                port,
                expected,
                found,
            } => write!(
                f,
                "node {node:?}: input port {port:?} expects {expected}, got {found}"
            ),
            GraphError::Cycle { nodes } => write!(f, "graph has a cycle through {nodes:?}"),
            GraphError::ParamCount {
                node,
                expected,
                got,
            } => write!(
                f,
                "node {node:?}: {got} params given, the module takes at most {expected}"
            ),
            GraphError::NoFrame { node } => {
                write!(f, "node {node:?} produced no frame")
            }
            GraphError::UnknownSceneNode { scene, node } => {
                write!(f, "scene {scene:?}: no node with id {node:?}")
            }
            GraphError::Json(msg) => write!(f, "graph json: {msg}"),
        }
    }
}

impl std::error::Error for GraphError {}
