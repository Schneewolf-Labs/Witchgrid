#!/usr/bin/python3
"""Write a tiny deterministic LoRA adapter GGUF for the tiny llama model that
rust-cp/tests/gen_tiny_llama.py generates (rust-agent/tests/real_shared_lora.py).

Offline: uses the installed `gguf` Python package (not on the isolated
interpreter's path, so its site-packages directory is passed in) and numpy.
Rank-4 f32 A/B pairs on every attention projection and the output head,
fixed seed per adapter name, `adapter.lora.alpha` = rank. Shapes follow
llama.cpp's adapter loader: for a base weight of ggml shape [n_in, n_out],
lora_a is [n_in, r] and lora_b is [r, n_out] (numpy: (r, n_in), (n_out, r)).
The output-head delta is large on purpose, so applying the adapter changes
greedy generation visibly. Same inputs, same bytes.

  /usr/bin/python3 -I gen_tiny_lora.py <gguf site-packages dir> <seed> <out.gguf>
"""

import sys

# Must match gen_tiny_llama.py.
N_EMBD = 64
N_LAYER = 2
RANK = 4


def n_vocab():
    # gen_tiny_llama.vocab() size, recomputed from its definition without
    # importing it (it lives in rust-cp/tests and is only run, not imported).
    words = ("hello hi there world witch grid node agent model serve token fast tiny small spell brew "
             "moon star night forest owl cat raven fire flame ember ash smoke stone river wind rain "
             "the a an and of to in is it you we they this that what how why yes no ok").split()
    pieces = ["▁"] + [chr(c) for c in range(ord("a"), ord("z") + 1)]
    pieces += ["▁" + chr(c) for c in range(ord("a"), ord("z") + 1)]
    pieces += [chr(c) for c in range(ord("A"), ord("Z") + 1)] + list(",.!?'-:;<>|_/0123456789")
    pieces += ["▁" + w for w in words]
    return 3 + 256 + len(dict.fromkeys(pieces))


def main(site_packages, seed, out):
    sys.path.append(site_packages)
    import gguf
    import numpy as np

    rng = np.random.RandomState(int(seed))
    writer = gguf.GGUFWriter(out, "llama")
    writer.add_type(gguf.GGUFType.ADAPTER)
    writer.add_string(gguf.Keys.Adapter.TYPE, "lora")
    writer.add_float32(gguf.Keys.Adapter.LORA_ALPHA, float(RANK))
    writer.add_name(f"Witchgrid Tiny LoRA {seed}")

    def pair(name, n_in, n_out, scale, *, zero_rows=0):
        a = (rng.standard_normal((RANK, n_in)) * scale).astype(np.float32)
        b = (rng.standard_normal((n_out, RANK)) * scale).astype(np.float32)
        b[:zero_rows] = 0.0
        writer.add_tensor(f"{name}.weight.lora_a", a)
        writer.add_tensor(f"{name}.weight.lora_b", b)

    for layer in range(N_LAYER):
        for proj in ("attn_q", "attn_k", "attn_v", "attn_output"):
            pair(f"blk.{layer}.{proj}", N_EMBD, N_EMBD, 0.3)
    # Like the base head: no delta on control/byte-fallback rows, so greedy
    # output stays word pieces (valid UTF-8).
    pair("output", N_EMBD, n_vocab(), 1.5, zero_rows=3 + 256)
    writer.write_header_to_file()
    writer.write_kv_data_to_file()
    writer.write_tensors_to_file()
    writer.close()


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    main(*sys.argv[1:])
