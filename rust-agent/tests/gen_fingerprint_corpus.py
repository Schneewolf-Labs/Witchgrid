#!/usr/bin/python3
"""Seeded generator for tests/fingerprint_generated.json (raw profile JSON text).

Every profile launches the `fake` local declaration, so `binary` and
`local_service` stay "local"/"fake" (other values are refused before any row is
stored; see the Engine inventory row). Every other selected field is varied:
present, outer null, missing, empty, nested null/empty. Excluded fields are
mixed in. Text is emitted token by token so number spellings, escapes, unicode
(incl. astral plane) and key order are exactly what the generator chose.

Usage: gen_fingerprint_corpus.py OUT.json   (expectations are filled in by
`hemlock_parity.py FingerprintGeneratedRelease` with WITCHGRID_RECORD_GENERATED).
"""

import json
import random
import sys

SEED = 20261219
COUNT = 320
SELECTED = ("intent", "extra_flags", "model_alias", "default_model", "lora", "share_group", "context", "kv_type")
EXCLUDED = ("__version", "description", "notes", "vram_mb", "tags", "default_port_hint", "Binary", "intent ")

NUMBERS = (
    "0", "-0", "0.0", "-0.0", "1", "-1", "42", "1.5", "-2.25", "1e5", "1E5", "1e+5", "1e-7", "1E-07",
    "2.5e10", "-3.75E-3", "100000000000000", "1000000000000000", "10000000000000000",
    "9007199254740993", "-9007199254740993", "18446744073709551615", "1e21", "1e22", "123456789012345678",
    "0.1", "0.30000000000000004", "3.141592653589793", "1.7976931348623157e308", "5e-324", "1e-300",
    "12345.678e-2", "0e10", "-0e-10", "4096", "131072", "65536.0",
)

STRINGS = (
    "", "q4_0", "q8_0", "f16", "plain", "with space", "tab\\there", "line\\nbreak", "quote\\\"d",
    "back\\\\slash", "solidus\\/x", "\\u00e9t\\u00e9", "été", "日本語", "😀", "\\ud83d\\ude00", "𝄞 clef",
    "\\ud834\\udd1e", "mixed 😀 \\u2603 ☃", "\\u0001ctl", "\\u001f", "\\b\\f\\r", "zero-width\\u200b",
    "\\uffff", "\\uFEFF bom", "emoji‍joiner", "--flag=1", "-fa", "{not json}", "[x]", "null", "true",
)

KEYS = (
    "a", "b", "z", "A", "Z", "_", "0", "10", "9", "é", "日本", "😀", "\\u00e8", "key with space", "k\\\"q",
    "flash_attention", "kv_cache_k", "kv_cache_v", "context", "gpu_layers", "parallel_slots", "ab", "aB", "a_b",
)


def number(rng):
    return rng.choice(NUMBERS)


def string(rng):
    return '"' + rng.choice(STRINGS) + '"'


def scalar(rng):
    kind = rng.randrange(6)
    if kind == 0:
        return number(rng)
    if kind == 1:
        return rng.choice(("true", "false"))
    if kind == 2:
        return "null"
    return string(rng)


def value(rng, depth):
    kind = rng.randrange(8 if depth < 3 else 4)
    if kind < 4:
        return scalar(rng)
    if kind < 6:
        return array(rng, depth + 1)
    return obj(rng, depth + 1)


def array(rng, depth):
    return "[" + ",".join(value(rng, depth) for _ in range(rng.randrange(5))) + "]"


def obj(rng, depth):
    keys = rng.sample(KEYS, rng.randrange(6))
    return "{" + ",".join(f'"{k}":{value(rng, depth)}' for k in keys) + "}"


def field(rng, name):
    """Raw text for a selected field, or None to omit it."""
    roll = rng.random()
    if roll < 0.2:
        return None
    if roll < 0.3:
        return "null"
    if name == "intent":
        return "{}" if roll < 0.4 else obj(rng, 0)
    if name in ("extra_flags", "lora"):
        if roll < 0.4:
            return "[]"
        return "[" + ",".join(rng.choice((string(rng), string(rng), value(rng, 1)))
                              for _ in range(rng.randrange(1, 5))) + "]"
    if name == "context":
        return rng.choice((number(rng), string(rng), "true"))
    if name == "share_group":
        # A non-null share_group on a local profile exercises the release refusal.
        return string(rng) if roll < 0.35 else "null"
    return rng.choice((string(rng), string(rng), number(rng), obj(rng, 1)))


def profile(rng):
    members = ['"binary":"local"', '"local_service":"fake"']
    for name in SELECTED:
        text = field(rng, name)
        if text is not None:
            members.append(f'"{name}":{text}')
    for name in rng.sample(EXCLUDED, rng.randrange(3)):
        members.append(f'"{name}":{value(rng, 1)}')
    rng.shuffle(members)
    return "{" + ",".join(members) + "}"


def main(out):
    rng = random.Random(SEED)
    cases = []
    # Fixed outer shapes first, then the random corpus.
    fixed = (
        '{"binary":"local","local_service":"fake"}',
        '{"local_service":"fake","binary":"local","intent":{},"extra_flags":[]}',
        '{"binary":"local","local_service":"fake","intent":null,"extra_flags":null,"model_alias":null,'
        '"default_model":null,"lora":null,"share_group":null,"context":null,"kv_type":null}',
        '{"binary":"local","local_service":"fake","intent":{"a":null,"b":{},"c":[]},"extra_flags":[null,[],{}]}',
        '{"binary":"local","local_service":"fake","intent":{"z":1,"a":2,"é":3,"😀":4,"A":5,"_":6,"0":7}}',
    )
    for index, text in enumerate(fixed):
        cases.append({"name": f"fixed_{index:02d}", "profile_json": text})
    while len(cases) < COUNT:
        text = profile(rng)
        json.loads(text)  # the generator only emits valid JSON
        cases.append({"name": f"gen_{len(cases):03d}", "profile_json": text})
    with open(out, "w", encoding="utf-8") as handle:
        json.dump({"seed": SEED, "cases": cases}, handle, ensure_ascii=False, indent=1)
        handle.write("\n")


if __name__ == "__main__":
    main(sys.argv[1])
