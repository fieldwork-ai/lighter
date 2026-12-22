# What wrapping a model leaves in the process: nothing. Needs no ONNX Runtime:
# the model is written by hand, a graph of one output and 64 MiB of weights.
import ctypes, os, sys
LIB = os.environ.get("LIGHTER_ANE_EP", "/usr/lib/lighter/liblighter_ane_ep.so")
MIB = 64

def varint(n):
    out = b""
    while n > 127:
        out += bytes([n & 127 | 128]); n >>= 7
    return out + bytes([n])

def field(number, value):
    return varint(number << 3 | 2) + varint(len(value)) + value

def held():
    for line in open("/proc/self/status"):
        if line.startswith("RssAnon"):
            return int(line.split()[1]) / 1024

graph = field(5, field(8, b"w") + field(9, bytes(MIB << 20))) + field(12, field(1, b"y"))
with open("/tmp/model.onnx", "wb") as f:
    f.write(field(7, graph))
del graph

lib = ctypes.CDLL(LIB)
P = ctypes.POINTER(ctypes.c_uint8)
lib.lighter_ane_free.argtypes = [P, ctypes.c_size_t]
lib.lighter_ane_wrap.argtypes = [ctypes.c_char_p, ctypes.c_size_t, ctypes.POINTER(P), ctypes.POINTER(ctypes.c_size_t)]
lib.lighter_ane_wrap_file.argtypes = [ctypes.c_char_p, ctypes.POINTER(P), ctypes.POINTER(ctypes.c_size_t)]
model = open("/tmp/model.onnx", "rb").read()
out, size = P(), ctypes.c_size_t()
kept = {}
for name, wrap in (
    ("bytes", lambda: lib.lighter_ane_wrap(model, len(model), ctypes.byref(out), ctypes.byref(size))),
    ("file", lambda: lib.lighter_ane_wrap_file(b"/tmp/model.onnx", ctypes.byref(out), ctypes.byref(size))),
):
    # Once first: the library's heap for small things is touched, and stays.
    for turn in range(4):
        if turn == 1:
            before = held()
        if wrap() != 0:
            sys.exit(f"the library would not wrap the model ({name})")
        node = size.value
        lib.lighter_ane_free(out, node)
    kept[name] = held() - before
    if name == "file" and node > 4096:
        sys.exit(f"a node that names its file is {node} bytes")
print(f"wrapping a {MIB} MiB model three times over keeps " + ", ".join(f"{v:.1f} MiB ({k})" for k, v in kept.items()))
sys.exit(0 if max(kept.values()) < 2 else 1)
