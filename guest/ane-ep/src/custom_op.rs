//! The Neural Engine for an ONNX Runtime older than 1.23, which cannot load a
//! plugin execution provider but has loaded custom operator libraries since
//! long before.
//!
//! `lighter_ane_wrap_file` turns a model into one node, `lighter.ane:Model`,
//! that names the model's file, with the original's inputs and outputs as its
//! own; `lighter_ane_wrap` makes one that carries the model itself, for a
//! model that is in no file, and costs the container ONNX Runtime's copies
//! of it. `RegisterCustomOps` (what `register_custom_ops_library` calls)
//! registers that op; its kernel sends the model to the host, bound to the
//! first run's shapes, and every run through it, exactly as the plugin
//! provider's fused node does (`crate::compute`). The host runs the whole
//! model, so nothing is split between the container and the host: the host's
//! own CPU provider takes what CoreML will not.
//!
//! The library asks for C API 16 on this path, the oldest with fallible
//! kernels (`KernelComputeV2`) and variadic inputs, so ONNX Runtime 1.16 on
//! loads it; the struct layout it reads is a prefix of 1.23's.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use core::sync::atomic::Ordering;

use crate::ort_sys::*;
use crate::model::{self, Refusal};
use crate::pb::Rope;
use crate::{api, compute, cstring, sys, Lock, Session, Source, API};

/// The C API this path asks for. Everything reachable from it (`compute`
/// included) must be in 1.16's table, whose 266 entries end at
/// `KernelContext_GetResource`: a runtime hands back a table only as long as
/// its own, and a call past the end jumps through whatever follows it, which
/// is how 1.22 crashed on `GetTensorSizeInBytes` (1.23). A test holds this.
const API_VERSION: u32 = 16;
const API_16_ENTRIES: usize = 266;
const DOMAIN: &[u8] = b"lighter.ane\0";
const OP: &[u8] = b"Model\0";
/// The attributes: the model, or its file's path and what was in it.
pub const MODEL: &[u8] = b"model\0";
const PATH: &[u8] = b"path\0";
const FINGERPRINT: &[u8] = b"fingerprint\0";

// ---------------- wrapping ----------------

fn bare(name: &'static [u8]) -> &'static [u8] {
    &name[..name.len() - 1]
}

/// The one-node model that carries `model`.
fn wrap(model: &[u8]) -> Result<Vec<u8>, Refusal> {
    Ok(model::parts(model)?.node(bare(DOMAIN), bare(OP), &[(bare(MODEL), model)])?.to_vec())
}

/// The one-node model that names the file `model` was read from.
fn wrap_file(model: &[u8], path: &[u8]) -> Result<Vec<u8>, Refusal> {
    let fingerprint = model::fingerprint(model);
    let attributes = [(bare(PATH), path), (bare(FINGERPRINT), fingerprint.as_bytes())];
    let node: Rope = model::parts(model)?.node(bare(DOMAIN), bare(OP), &attributes)?;
    Ok(node.to_vec())
}

unsafe fn give(wrapped: Result<Vec<u8>, Refusal>, out: *mut *mut u8, out_len: *mut usize) -> c_int {
    let wrapped = match wrapped {
        Ok(w) => w.into_boxed_slice(),
        Err(refusal) => return -(refusal as c_int),
    };
    unsafe {
        *out_len = wrapped.len();
        *out = Box::into_raw(wrapped) as *mut u8;
    }
    0
}

/// Wraps the ONNX model at `model` (`len` bytes) into `*out` (`*out_len`
/// bytes, freed with `lighter_ane_free`). Returns 0; -1 for bytes that are
/// not an ONNX model; -2 for a model whose weights are in external files.
#[no_mangle]
pub unsafe extern "C" fn lighter_ane_wrap(model: *const u8, len: usize, out: *mut *mut u8, out_len: *mut usize) -> c_int {
    unsafe { give(wrap(core::slice::from_raw_parts(model, len)), out, out_len) }
}

/// Wraps the ONNX model in the file at `path`, which is read again when the
/// model first runs, and must be there and the same. As `lighter_ane_wrap`,
/// and -3 for a file that cannot be read.
#[no_mangle]
pub unsafe extern "C" fn lighter_ane_wrap_file(path: *const c_char, out: *mut *mut u8, out_len: *mut usize) -> c_int {
    let path = unsafe { core::ffi::CStr::from_ptr(path) };
    let wrapped = sys::read_file(path.to_bytes_with_nul())
        .ok_or(Refusal::Unreadable)
        .and_then(|model| wrap_file(&model, path.to_bytes()));
    unsafe { give(wrapped, out, out_len) }
}

#[no_mangle]
pub unsafe extern "C" fn lighter_ane_free(p: *mut u8, len: usize) {
    drop(unsafe { Box::from_raw(ptr::slice_from_raw_parts_mut(p, len)) });
}

// ---------------- the op ----------------

/// A node's attributes, for as long as its kernel lives.
pub struct Attributes(*mut OrtKernelInfo);

impl Attributes {
    pub fn string(&self, name: &'static [u8]) -> Result<Vec<u8>, String> {
        let a = api();
        let get = |to: *mut c_char, size: &mut usize| {
            let st = unsafe { (a.KernelInfoGetAttribute_string.unwrap())(self.0, name.as_ptr() as *const c_char, to, size) };
            if st.is_null() {
                return Ok(());
            }
            unsafe { (a.ReleaseStatus.unwrap())(st) };
            Err(crate::text(format_args!("lighter.ane:Model has no attribute {}", String::from_utf8_lossy(bare(name)))))
        };
        let mut size = 0usize;
        get(ptr::null_mut(), &mut size)?;
        let mut value = alloc::vec![0u8; size];
        get(value.as_mut_ptr() as *mut c_char, &mut size)?;
        // The size counts a terminating NUL the attribute's bytes do not have.
        value.truncate(size.saturating_sub(1));
        Ok(value)
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { (api().ReleaseKernelInfo.unwrap())(self.0) }
    }
}

struct Kernel {
    lock: Lock,
    session: UnsafeCell<Session>,
}

unsafe extern "C" fn op_name(_: *const OrtCustomOp) -> *const c_char {
    OP.as_ptr() as *const c_char
}
unsafe extern "C" fn op_provider(_: *const OrtCustomOp) -> *const c_char {
    ptr::null()
}
unsafe extern "C" fn op_type(_: *const OrtCustomOp, _: usize) -> ONNXTensorElementDataType {
    ONNXTensorElementDataType_ONNX_TENSOR_ELEMENT_DATA_TYPE_UNDEFINED
}
unsafe extern "C" fn op_one(_: *const OrtCustomOp) -> usize {
    1
}
unsafe extern "C" fn op_variadic(_: *const OrtCustomOp, _: usize) -> OrtCustomOpInputOutputCharacteristic {
    OrtCustomOpInputOutputCharacteristic_INPUT_OUTPUT_VARIADIC
}
unsafe extern "C" fn op_memory(_: *const OrtCustomOp, _: usize) -> OrtMemType {
    OrtMemType_OrtMemTypeDefault
}
unsafe extern "C" fn op_min_arity(_: *const OrtCustomOp) -> c_int {
    1
}
unsafe extern "C" fn op_heterogeneous(_: *const OrtCustomOp) -> c_int {
    0
}

unsafe extern "C" fn op_create_kernel(_: *const OrtCustomOp, _: *const OrtApi, info: *const OrtKernelInfo, kernel: *mut *mut c_void) -> OrtStatusPtr {
    let mut own: *mut OrtKernelInfo = ptr::null_mut();
    ort_call!(CopyKernelInfo, info, &mut own);
    let node = Attributes(own);
    let source = match (node.string(PATH), node.string(FINGERPRINT)) {
        (Ok(path), Ok(fingerprint)) => Source::File { path: cstring(&path), fingerprint },
        _ => Source::Attribute(node),
    };
    let k = Box::new(Kernel { lock: Lock::new(), session: UnsafeCell::new(Session::new(source)) });
    unsafe { *kernel = Box::into_raw(k) as *mut c_void };
    ptr::null_mut()
}

unsafe extern "C" fn op_compute(kernel: *mut c_void, ctx: *mut OrtKernelContext) -> OrtStatusPtr {
    let k = unsafe { &*(kernel as *const Kernel) };
    unsafe { compute(&k.lock, &k.session, ctx) }
}

unsafe extern "C" fn op_destroy(kernel: *mut c_void) {
    drop(unsafe { Box::from_raw(kernel as *mut Kernel) });
}

/// What `SessionOptions.register_custom_ops_library` calls.
#[no_mangle]
pub unsafe extern "C" fn RegisterCustomOps(options: *mut OrtSessionOptions, base: *const OrtApiBase) -> OrtStatusPtr {
    let a = unsafe { ((*base).GetApi.unwrap())(API_VERSION) };
    if a.is_null() {
        return ptr::null_mut();
    }
    // A process that loaded the plugin provider already holds a newer table,
    // which serves everything this path calls.
    let _ = API.compare_exchange(ptr::null_mut(), a as *mut OrtApi, Ordering::AcqRel, Ordering::Acquire);
    let mut op: OrtCustomOp = unsafe { core::mem::zeroed() };
    op.version = API_VERSION;
    op.GetName = Some(op_name);
    op.GetExecutionProviderType = Some(op_provider);
    op.GetInputType = Some(op_type);
    op.GetInputTypeCount = Some(op_one);
    op.GetOutputType = Some(op_type);
    op.GetOutputTypeCount = Some(op_one);
    op.GetInputCharacteristic = Some(op_variadic);
    op.GetOutputCharacteristic = Some(op_variadic);
    op.GetInputMemoryType = Some(op_memory);
    op.GetVariadicInputMinArity = Some(op_min_arity);
    op.GetVariadicInputHomogeneity = Some(op_heterogeneous);
    op.GetVariadicOutputMinArity = Some(op_min_arity);
    op.GetVariadicOutputHomogeneity = Some(op_heterogeneous);
    op.CreateKernelV2 = Some(op_create_kernel);
    op.KernelComputeV2 = Some(op_compute);
    op.KernelDestroy = Some(op_destroy);
    // ONNX Runtime keeps pointers to the op and its domain for as long as
    // any session may use them: both live for the process.
    let op = Box::leak(Box::new(op));
    let mut domain: *mut OrtCustomOpDomain = ptr::null_mut();
    ort_call!(CreateCustomOpDomain, DOMAIN.as_ptr() as *const c_char, &mut domain);
    ort_call!(CustomOpDomain_Add, domain, op);
    ort_call!(AddCustomOpDomain, options, domain);
    ptr::null_mut()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb::{bytes_of, Pb, Reader, Value};

    fn value_info(name: &str, elem_type: i64, dims: &[i64]) -> Pb {
        let mut shape = Pb::new();
        for d in dims {
            let mut dim = Pb::new();
            dim.int(1, *d);
            shape.msg(1, dim);
        }
        let mut tensor = Pb::new();
        tensor.int(1, elem_type);
        tensor.msg(2, shape);
        let mut ty = Pb::new();
        ty.msg(1, tensor);
        let mut vi = Pb::new();
        vi.bytes(1, name.as_bytes());
        vi.msg(2, ty);
        vi
    }

    /// Two inputs (float and uint8), an initializer also listed as an input
    /// the way IR < 4 models list them, and two outputs.
    fn model(external: bool) -> Vec<u8> {
        let mut node = Pb::new();
        node.bytes(1, b"x");
        node.bytes(2, b"z");
        node.bytes(4, b"Identity");
        let mut weight = Pb::new();
        weight.packed_i64(1, &[2]);
        weight.int(2, 1);
        weight.bytes(8, b"w");
        if external {
            weight.int(14, 1);
        }
        let mut graph = Pb::new();
        graph.msg(1, node);
        graph.bytes(2, b"g");
        graph.msg(5, weight);
        graph.msg(11, value_info("x", 1, &[1, 3, 320, 320]));
        graph.msg(11, value_info("w", 1, &[2]));
        graph.msg(11, value_info("y", 2, &[4]));
        graph.msg(12, value_info("z", 1, &[1, 84, 2100]));
        graph.msg(12, value_info("n", 7, &[1]));
        let mut opset = Pb::new();
        opset.bytes(1, b"");
        opset.int(2, 17);
        let mut m = Pb::new();
        m.int(1, 8);
        m.msg(8, opset);
        m.msg(7, graph);
        m.0
    }

    fn strings(b: &[u8], number: u32) -> Vec<&[u8]> {
        Reader::new(b)
            .filter(|f| f.number == number)
            .filter_map(|f| match f.value {
                Value::Bytes(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_model_becomes_one_node_carrying_it() {
        let original = model(false);
        let wrapped = wrap(&original).unwrap();
        let graph = bytes_of(&wrapped, 7).unwrap();
        let nodes = strings(graph, 1);
        assert_eq!(nodes.len(), 1);
        let node = nodes[0];
        assert_eq!(bytes_of(node, 4), Some(&b"Model"[..]));
        assert_eq!(bytes_of(node, 7), Some(&b"lighter.ane"[..]));
        assert_eq!(strings(node, 1), [&b"x"[..], b"y"], "the initializer is not an input");
        assert_eq!(strings(node, 2), [&b"z"[..], b"n"]);
        let attr = bytes_of(node, 5).unwrap();
        assert_eq!(bytes_of(attr, 4), Some(&original[..]));
        let inputs: Vec<_> = strings(graph, 11).iter().map(|vi| bytes_of(vi, 1).unwrap()).collect();
        assert_eq!(inputs, [&b"x"[..], b"y"]);
        assert_eq!(strings(graph, 12).len(), 2);
        let domains: Vec<_> = strings(&wrapped, 8).iter().map(|o| bytes_of(o, 1).unwrap_or(b"")).collect();
        assert!(domains.contains(&&b"lighter.ane"[..]));
        let ir = Reader::new(&wrapped).find_map(|f| match f.value {
            Value::Varint(v) if f.number == 1 => Some(v),
            _ => None,
        });
        assert_eq!(ir, Some(8), "the model's ir_version is kept");
    }

    #[test]
    fn a_model_in_a_file_becomes_one_node_naming_it() {
        let original = model(false);
        let wrapped = wrap_file(&original, b"/models/a.onnx").unwrap();
        let graph = bytes_of(&wrapped, 7).unwrap();
        let attributes: Vec<_> = strings(strings(graph, 1)[0], 5)
            .iter()
            .map(|a| (bytes_of(a, 1).unwrap(), bytes_of(a, 4).unwrap()))
            .collect();
        let fingerprint = model::fingerprint(&original);
        assert_eq!(attributes, [(&b"path"[..], &b"/models/a.onnx"[..]), (b"fingerprint", fingerprint.as_bytes())]);
        assert_eq!(strings(graph, 11).len(), 2);
        assert_eq!(strings(graph, 12).len(), 2);
        let mut edited = original.clone();
        *edited.last_mut().unwrap() ^= 1;
        assert_ne!(model::fingerprint(&edited), fingerprint);
    }

    #[test]
    fn a_model_binds_its_inputs_to_a_runs_dims() {
        let original = model(false);
        let parts = model::parts(&original).unwrap();
        let inputs = parts.inputs().unwrap();
        let names: Vec<_> = inputs.iter().map(|i| (i.name.as_slice(), i.element_type)).collect();
        assert_eq!(names, [(&b"x"[..], 1), (&b"y"[..], 2)]);
        let bound = parts.bound(&inputs, &[vec![1, 3, 320, 320], vec![4]]);
        let whole = bound.to_vec();
        assert_eq!(whole.len(), bound.len());
        let graphs = strings(&whole, 7);
        assert!(strings(graphs[0], 11).is_empty(), "inputs come back only bound");
        assert_eq!(strings(graphs[0], 5), strings(bytes_of(&original, 7).unwrap(), 5));
        assert_eq!(strings(graphs[1], 11).len(), 2);
    }

    #[test]
    fn what_is_not_a_model_is_refused() {
        assert_eq!(wrap(b"").unwrap_err(), Refusal::NotOnnx);
        assert_eq!(wrap(b"not an onnx model at all").unwrap_err(), Refusal::NotOnnx);
        let mut truncated = model(false);
        truncated.truncate(truncated.len() - 3);
        assert_eq!(wrap(&truncated).unwrap_err(), Refusal::NotOnnx);
    }

    #[test]
    fn external_weights_are_refused() {
        assert_eq!(wrap(&model(true)).unwrap_err(), Refusal::ExternalData);
    }

    /// Every C API entry the custom-op path calls, read from the source, is
    /// inside 1.16's table.
    #[test]
    fn this_path_calls_only_what_api_16_has() {
        let bindings = include_str!("ort_sys.rs");
        let table = &bindings[bindings.find("pub struct OrtApi {").unwrap()..];
        let table = &table[..table.find("\n}\n").unwrap()];
        let fields: Vec<&str> = table
            .lines()
            .filter_map(|l| l.strip_prefix("    pub "))
            .filter_map(|l| l.split(':').next())
            .collect();
        let lib = include_str!("lib.rs");
        let compute = &lib[lib.find("unsafe fn compute(").unwrap()..];
        let compute = &compute[..compute.find("\n}\n").unwrap()];
        let fail = &lib[lib.find("fn fail(").unwrap()..];
        let fail = &fail[..fail.find("\n}\n").unwrap()];
        let this = include_str!("custom_op.rs");
        let this = &this[..this.find("#[cfg(test)]").unwrap()];
        let mut called = Vec::new();
        for src in [compute, fail, this] {
            for marker in ["ort_call!(", "a.", "(*a)."] {
                for (i, _) in src.match_indices(marker) {
                    let name: String = src[i + marker.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                    if name.starts_with(|c: char| c.is_ascii_uppercase()) {
                        called.push(name);
                    }
                }
            }
        }
        assert!(called.iter().any(|n| n == "GetTensorMutableData"), "the scan finds calls: {called:?}");
        for name in &called {
            let index = fields.iter().position(|f| f == name).unwrap_or_else(|| panic!("{name} is not in OrtApi"));
            assert!(index < API_16_ENTRIES, "{name} is entry {} of OrtApi; ONNX Runtime 1.16 has {API_16_ENTRIES}", index + 1);
        }
    }
}
