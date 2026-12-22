//! An ONNX model as bytes: taken apart, bound to a run's shapes for the host,
//! and wrapped into the one node that stands for it (`custom_op`).

use alloc::string::String;
use alloc::vec::Vec;

use crate::pb::{bytes_of, Pb, Reader, Rope, Value};

/// Why a model cannot be wrapped: the library's functions return these
/// negated.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(i32)]
pub enum Refusal {
    NotOnnx = 1,
    /// Weights kept in files beside the model, which the host cannot see.
    ExternalData = 2,
    /// The model's file cannot be read.
    Unreadable = 3,
}

/// An input a caller feeds. Its dims come from the run.
pub struct Input {
    pub name: Vec<u8>,
    pub element_type: u32,
}

pub struct Parts<'a> {
    /// ModelProto fields other than the graph, as they were.
    model_rest: Vec<&'a [u8]>,
    /// GraphProto fields other than its inputs, as they were.
    graph_rest: Vec<&'a [u8]>,
    /// The inputs a caller feeds (initializers listed as inputs are not).
    inputs: Vec<&'a [u8]>,
    outputs: Vec<&'a [u8]>,
}

pub fn parts(model: &[u8]) -> Result<Parts<'_>, Refusal> {
    let mut model_rest = Vec::new();
    let mut graph = None;
    let mut read = 0;
    for f in Reader::new(model) {
        read += f.raw.len();
        match (f.number, f.value) {
            (7, Value::Bytes(g)) => graph = Some(g),
            _ => model_rest.push(f.raw),
        }
    }
    // A reader stops at the first thing that is not protobuf, so bytes left
    // over mean these were never a model.
    let graph = graph.filter(|_| read == model.len()).ok_or(Refusal::NotOnnx)?;
    let tensors: Vec<&[u8]> = Reader::new(graph)
        .filter(|f| f.number == 5)
        .filter_map(|f| match f.value {
            Value::Bytes(t) => Some(t),
            _ => None,
        })
        .collect();
    // TensorProto.data_location (14) is EXTERNAL (1).
    if tensors.iter().any(|t| Reader::new(t).any(|f| f.number == 14 && matches!(f.value, Value::Varint(1)))) {
        return Err(Refusal::ExternalData);
    }
    let initializers: Vec<&[u8]> = tensors.iter().filter_map(|t| bytes_of(t, 8)).collect();
    let (mut graph_rest, mut inputs, mut outputs) = (Vec::new(), Vec::new(), Vec::new());
    for f in Reader::new(graph) {
        match (f.number, &f.value) {
            (11, Value::Bytes(vi)) => {
                if !bytes_of(vi, 1).is_some_and(|n| initializers.contains(&n)) {
                    inputs.push(*vi);
                }
            }
            (12, Value::Bytes(vi)) => {
                outputs.push(*vi);
                graph_rest.push(f.raw);
            }
            _ => graph_rest.push(f.raw),
        }
    }
    if outputs.is_empty() {
        return Err(Refusal::NotOnnx);
    }
    Ok(Parts { model_rest, graph_rest, inputs, outputs })
}

impl<'a> Parts<'a> {
    /// The inputs' names and element types, from their ValueInfoProtos.
    pub fn inputs(&self) -> Option<Vec<Input>> {
        self.inputs
            .iter()
            .map(|vi| {
                let tensor = bytes_of(bytes_of(vi, 2)?, 1)?;
                let element_type = Reader::new(tensor).find_map(|f| match f.value {
                    Value::Varint(t) if f.number == 1 => Some(t as u32),
                    _ => None,
                })?;
                Some(Input { name: bytes_of(vi, 1)?.to_vec(), element_type })
            })
            .collect()
    }

    /// The model with its inputs carrying a run's concrete dims. Protobuf
    /// lets a message's fields be split across several length-delimited
    /// occurrences, and a merge concatenates them, so a second field 7
    /// holding only the inputs is a valid continuation of the graph.
    pub fn bound(&self, inputs: &[Input], dims: &[Vec<i64>]) -> Rope<'a> {
        let mut bound = Pb::new();
        for (input, d) in inputs.iter().zip(dims) {
            let mut vi = Pb::new();
            vi.bytes(1, &input.name);
            let mut shape = Pb::new();
            for v in d {
                let mut dim = Pb::new();
                dim.int(1, *v);
                shape.msg(1, dim);
            }
            let mut tensor = Pb::new();
            tensor.int(1, input.element_type as i64);
            tensor.msg(2, shape);
            let mut ty = Pb::new();
            ty.msg(1, tensor);
            vi.msg(2, ty);
            bound.msg(11, vi);
        }
        let mut model = Rope::new();
        self.model_rest.iter().for_each(|f| model.raw(f));
        let mut graph = Rope::new();
        self.graph_rest.iter().for_each(|f| graph.raw(f));
        model.msg(7, graph);
        let mut tail = Rope::new();
        tail.fields(bound);
        model.msg(7, tail);
        model
    }

    /// The model whose only node is `op` of `domain`, with this one's inputs
    /// and outputs and the string attributes given.
    pub fn node(&self, domain: &'a [u8], op: &'a [u8], attributes: &[(&'a [u8], &'a [u8])]) -> Result<Rope<'a>, Refusal> {
        let mut node = Rope::new();
        for vi in &self.inputs {
            node.bytes(1, bytes_of(vi, 1).ok_or(Refusal::NotOnnx)?);
        }
        for vi in &self.outputs {
            node.bytes(2, bytes_of(vi, 1).ok_or(Refusal::NotOnnx)?);
        }
        node.bytes(3, b"lighter_ane");
        node.bytes(4, op);
        for (name, value) in attributes {
            let mut attribute = Rope::new();
            attribute.bytes(1, name);
            attribute.bytes(4, value);
            let mut kind = Pb::new();
            kind.int(20, 3); // AttributeProto.STRING
            attribute.fields(kind);
            node.msg(5, attribute);
        }
        node.bytes(7, domain);
        let mut graph = Rope::new();
        graph.msg(1, node);
        graph.bytes(2, b"lighter_ane");
        self.inputs.iter().for_each(|vi| graph.bytes(11, vi));
        self.outputs.iter().for_each(|vi| graph.bytes(12, vi));
        let mut model = Rope::new();
        self.model_rest.iter().for_each(|f| model.raw(f));
        let mut opset = Rope::new();
        opset.bytes(1, domain);
        let mut version = Pb::new();
        version.int(2, 1);
        opset.fields(version);
        model.msg(8, opset);
        model.msg(7, graph);
        Ok(model)
    }
}

/// What tells one model file from another, or from itself after an edit: a
/// name for the bytes, not a security property. As text, for an attribute.
pub fn fingerprint(model: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in model.chunks(8) {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        h ^= u64::from_le_bytes(word);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    crate::text(format_args!("{:016x}", h ^ model.len() as u64))
}
