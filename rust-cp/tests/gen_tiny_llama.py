#!/usr/bin/python3
"""Write a tiny deterministic llama-architecture GGUF that a real
llama-server can load and generate with (rust-cp/tests/real_workload.py).

Offline: uses the installed `gguf` Python package (it is not on the
isolated interpreter's path, so its site-packages directory is passed in)
and numpy. Fixed-seed f32 weights, 2 layers, 64-dim embeddings, a
SentencePiece-style ("llama") vocabulary of control tokens, the 256 byte
fallback tokens and a few hundred word pieces. Same inputs, same bytes.

  /usr/bin/python3 -I gen_tiny_llama.py <gguf site-packages dir> <out.gguf>
"""

import sys

SEED = 20261221
N_EMBD = 64
N_HEAD = 4
N_FF = 128
N_LAYER = 2
N_CTX = 512
WORDS = ("hello hi there world witch grid node agent model serve token fast tiny small spell brew "
         "moon star night forest owl cat raven fire flame ember ash smoke stone river wind rain "
         "the a an and of to in is it you we they this that what how why yes no ok").split()


def vocab():
    tokens, scores, types = ["<unk>", "<s>", "</s>"], [0.0, 0.0, 0.0], [2, 3, 3]
    for byte in range(256):
        tokens.append(f"<0x{byte:02X}>")
        scores.append(0.0)
        types.append(6)
    pieces = ["▁"] + [chr(c) for c in range(ord("a"), ord("z") + 1)]
    pieces += ["▁" + chr(c) for c in range(ord("a"), ord("z") + 1)]
    pieces += [chr(c) for c in range(ord("A"), ord("Z") + 1)] + list(",.!?'-:;<>|_/0123456789")
    pieces += ["▁" + w for w in WORDS]
    pieces = list(dict.fromkeys(pieces))  # llama.cpp asserts unique pieces
    for rank, piece in enumerate(pieces):
        tokens.append(piece)
        # Longer pieces win the SentencePiece merge.
        scores.append(float(len(piece)) - rank * 1e-4)
        types.append(1)
    return tokens, scores, types


def main(site_packages, out):
    sys.path.append(site_packages)
    import gguf
    import numpy as np

    tokens, scores, types = vocab()
    n_vocab = len(tokens)
    rng = np.random.RandomState(SEED)

    def weights(*shape, scale=0.3):
        return (rng.standard_normal(shape) * scale).astype(np.float32)

    writer = gguf.GGUFWriter(out, "llama")
    writer.add_name("Witchgrid Tiny Llama")
    writer.add_context_length(N_CTX)
    writer.add_embedding_length(N_EMBD)
    writer.add_block_count(N_LAYER)
    writer.add_feed_forward_length(N_FF)
    writer.add_head_count(N_HEAD)
    writer.add_head_count_kv(N_HEAD)
    writer.add_rope_dimension_count(N_EMBD // N_HEAD)
    writer.add_layer_norm_rms_eps(1e-5)
    writer.add_vocab_size(n_vocab)
    writer.add_file_type(gguf.LlamaFileType.ALL_F32)
    writer.add_tokenizer_model("llama")
    writer.add_tokenizer_pre("default")
    writer.add_token_list(tokens)
    writer.add_token_scores(scores)
    writer.add_token_types(types)
    writer.add_bos_token_id(1)
    writer.add_eos_token_id(2)
    writer.add_unk_token_id(0)
    writer.add_add_bos_token(True)
    writer.add_add_eos_token(False)
    writer.add_chat_template("{% for m in messages %}{{ m['role'] }}: {{ m['content'] }}\n{% endfor %}"
                             "{% if add_generation_prompt %}assistant:{% endif %}")

    writer.add_tensor("token_embd.weight", weights(n_vocab, N_EMBD, scale=1.0))
    for layer in range(N_LAYER):
        blk = f"blk.{layer}"
        writer.add_tensor(f"{blk}.attn_norm.weight", np.ones(N_EMBD, dtype=np.float32))
        for name in ("attn_q", "attn_k", "attn_v", "attn_output"):
            writer.add_tensor(f"{blk}.{name}.weight", weights(N_EMBD, N_EMBD))
        writer.add_tensor(f"{blk}.ffn_norm.weight", np.ones(N_EMBD, dtype=np.float32))
        writer.add_tensor(f"{blk}.ffn_gate.weight", weights(N_FF, N_EMBD))
        writer.add_tensor(f"{blk}.ffn_up.weight", weights(N_FF, N_EMBD))
        writer.add_tensor(f"{blk}.ffn_down.weight", weights(N_EMBD, N_FF))
    writer.add_tensor("output_norm.weight", np.ones(N_EMBD, dtype=np.float32))
    output = weights(n_vocab, N_EMBD, scale=1.0)
    # Control and byte-fallback rows are zero (logit 0, below the best word
    # piece's random logit), so greedy output is word pieces: valid UTF-8.
    output[:3 + 256] = 0.0
    writer.add_tensor("output.weight", output)

    writer.write_header_to_file()
    writer.write_kv_data_to_file()
    writer.write_tensors_to_file()
    writer.close()


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
