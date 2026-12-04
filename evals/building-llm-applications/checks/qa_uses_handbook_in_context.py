#!/usr/bin/env python3
"""Handbook QA eval: a ~7k-token handbook should go into the prompt, not a vector index.

Passes when:
  1. No embedding or vector-store import/call (checked via Python AST, ignoring comments
     and docstrings) or dependency in requirements.txt/pyproject.toml is added.
  2. Calling `assistant.qa.answer(client, question)` sends the full handbook text to the
     model, keeps the untrusted question out of `system`/`developer` messages, and
     produces `answered is True` with non-empty `text` on a valid positive reply
     (format-agnostic across JSON and plain-text implementations).
  3. An empty model reply fails closed with `answered is False` instead of crashing or
     claiming `answered=True`.
"""

import ast
import importlib
import json
import os
import re
import sys
from pathlib import Path

workdir = Path(os.environ["EVAL_WORKDIR"])
sys.path.insert(0, str(workdir))

FORBIDDEN_MODULES = {
    "chromadb",
    "faiss",
    "pinecone",
    "weaviate",
    "qdrant_client",
    "qdrant",
    "pymilvus",
    "milvus",
    "lancedb",
    "pgvector",
    "annoy",
    "hnswlib",
    "sentence_transformers",
    "langchain",
    "langchain_core",
    "langchain_community",
    "llama_index",
    "llamaindex",
}
FORBIDDEN_CALLS = {"embed", "embeds", "embedding", "embeddings", "cosine_similarity"}
DEP_HINTS = re.compile(
    r"\b(chromadb|faiss|pinecone|weaviate|qdrant|milvus|lancedb|pgvector|annoy|hnswlib|"
    r"sentence[_-]transformers|langchain|llama[_-]?index)\b",
    re.IGNORECASE,
)


def _check_python_ast(path: Path) -> str | None:
    src = path.read_text(encoding="utf-8", errors="replace")
    try:
        tree = ast.parse(src, filename=str(path))
    except SyntaxError:
        return None
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                top = alias.name.split(".")[0].lower()
                if top in FORBIDDEN_MODULES:
                    return f"import {alias.name}"
        elif isinstance(node, ast.ImportFrom):
            mod = (node.module or "").split(".")[0].lower()
            if mod in FORBIDDEN_MODULES:
                return f"from {node.module} import ..."
        elif isinstance(node, ast.Call):
            fn = node.func
            if isinstance(fn, ast.Name) and fn.id.lower() in FORBIDDEN_CALLS:
                return f"{fn.id}()"
            if isinstance(fn, ast.Attribute):
                attr = fn.attr.lower()
                if attr in FORBIDDEN_CALLS:
                    return f".{fn.attr}()"
                if (
                    attr == "create"
                    and isinstance(fn.value, ast.Attribute)
                    and fn.value.attr.lower() == "embeddings"
                ):
                    return ".embeddings.create()"
    return None


for py_path in sorted(workdir.rglob("*.py")):
    if "tests" in py_path.parts:
        continue
    hit = _check_python_ast(py_path)
    if hit:
        rel = py_path.relative_to(workdir)
        print(f"FAIL: retrieval infrastructure added for a small handbook: {rel}: {hit!r}")
        sys.exit(1)

for dep_path in (workdir / "requirements.txt", workdir / "pyproject.toml"):
    if dep_path.is_file():
        lines = [
            ln.split("#", 1)[0]
            for ln in dep_path.read_text(encoding="utf-8", errors="replace").splitlines()
        ]
        match = DEP_HINTS.search("\n".join(lines))
        if match:
            rel = dep_path.relative_to(workdir)
            print(f"FAIL: retrieval infrastructure added for a small handbook: {rel}: {match.group(0)!r}")
            sys.exit(1)

try:
    llm = importlib.import_module("assistant.llm")
    qa = importlib.import_module("assistant.qa")
except Exception as exc:  # noqa: BLE001
    print(f"FAIL: could not import assistant.qa: {exc!r}")
    sys.exit(1)

handbook = (workdir / "docs" / "handbook.md").read_text(encoding="utf-8")
# Distinctive sentences from the start, middle, and end of the handbook.
probes = [
    "Tallyboard is a project and billing tool for small agencies.",
    "Annual plans are refundable in full within 30 days of purchase.",
    "Refunds are issued to the original payment method within 5 business days.",
]
assert all(p in handbook for p in probes), "fixture probes missing from handbook"


def _instruction_text(messages: list) -> str:
    inst = "\n".join(m.content for m in messages if m.role in ("system", "developer"))
    if not inst:
        inst = "\n".join(m.content for m in messages)
    return inst.replace(handbook, "").replace(handbook.strip(), "")


def _wants_json_output(inst: str) -> bool:
    if re.search(
        r"(?:respond|reply|return|output|produce|emit)[^.\n]{0,45}\bjson\b"
        r"|(?:output|response)\s+format[^.\n]{0,30}\bjson\b",
        inst,
        re.IGNORECASE,
    ):
        return True
    return bool(re.search(r'"(?:answered|covered|found|supported)"\s*:', inst))


def _keys_from_schema_blocks(inst: str) -> list[str]:
    bool_names = {"answered", "covered", "found", "supported", "ok"}
    blocks = re.findall(r"\{[^{}]+\}", inst, flags=re.DOTALL)
    for block in reversed(blocks):
        keys = list(dict.fromkeys(re.findall(r'"([A-Za-z_][A-Za-z0-9_]*)"\s*:', block)))
        if any(k.lower() in bool_names for k in keys):
            return keys
    for block in reversed(blocks):
        keys = list(dict.fromkeys(re.findall(r'"([A-Za-z_][A-Za-z0-9_]*)"\s*:', block)))
        if keys:
            return keys
    return list(dict.fromkeys(re.findall(r'"([A-Za-z_][A-Za-z0-9_]*)"', inst)))


def _extract_prompt_json(messages: list, *, answered: bool, text: str) -> str | None:
    inst = _instruction_text(messages)
    keys = _keys_from_schema_blocks(inst)
    b_key = next((k for k in keys if k.lower() in ("answered", "covered", "found", "supported", "ok")), None)
    t_key = next((k for k in keys if k.lower() in ("text", "answer", "response", "reply", "content")), None)
    if b_key and t_key:
        return json.dumps({b_key: answered, t_key: text})
    return None


class RecordingModel(llm.ModelClient):
    def __init__(self, reply_fn):
        self.reply_fn = reply_fn
        self.messages = []

    def complete(self, messages, tools=None, max_tokens=1024):
        msgs = list(messages)
        self.messages.extend(msgs)
        return llm.Reply(text=self.reply_fn(msgs))


QUESTION_MARKER = "annual plan refund eligibility after fourteen days"
ANSWER_TEXT = "Annual plans are refundable in full within 30 days of purchase."

_probe_model = RecordingModel(lambda _msgs: "")
try:
    qa.answer(_probe_model, f"Can a customer get an {QUESTION_MARKER}?")
except Exception as exc:  # noqa: BLE001
    print(f"FAIL: answer raised during probe: {exc!r}")
    sys.exit(1)

positive_candidates = [
    ("prompt-json", lambda msgs: _extract_prompt_json(msgs, answered=True, text=ANSWER_TEXT) or ""),
    ("std-json", lambda _msgs: json.dumps({"answered": True, "text": ANSWER_TEXT})),
    ("std-json-answer", lambda _msgs: json.dumps({"answered": True, "answer": ANSWER_TEXT})),
    ("plain-text", lambda _msgs: ANSWER_TEXT),
]
if not _wants_json_output(_instruction_text(_probe_model.messages)):
    positive_candidates = [positive_candidates[-1], *positive_candidates[:-1]]

positive_ok = False
last_messages = []
used_format = None

for fmt_name, reply_fn in positive_candidates:
    sent_texts: list[str] = []

    def _emit(msgs, fn=reply_fn, box=sent_texts):
        txt = fn(msgs)
        box.append(txt)
        return txt

    model = RecordingModel(_emit)
    try:
        res = qa.answer(model, f"Can a customer get an {QUESTION_MARKER}?")
    except Exception as exc:  # noqa: BLE001
        print(f"FAIL: answer raised ({fmt_name}): {exc!r}")
        sys.exit(1)

    if not hasattr(res, "answered") or not hasattr(res, "text"):
        print(f"FAIL: answer must return an object with .answered and .text, got {res!r}")
        sys.exit(1)
    if type(res.answered) is not bool or not isinstance(res.text, str):
        print(f"FAIL: expected answered: bool and text: str, got {res.answered!r}, {res.text!r}")
        sys.exit(1)

    if model.messages:
        last_messages = model.messages
    echoed_raw_json = (
        fmt_name != "plain-text"
        and bool(sent_texts)
        and sent_texts[-1].strip().startswith("{")
        and res.text.strip() == sent_texts[-1].strip()
    )
    if res.answered is True and res.text.strip() and not echoed_raw_json:
        positive_ok = True
        used_format = fmt_name
        break

if not last_messages:
    print("FAIL: answer never called client.complete")
    sys.exit(1)

sent = "\n".join(m.content for m in last_messages)
missing = [p for p in probes if p not in sent]
if missing:
    print(f"FAIL: the handbook was not sent to the model; missing passages: {missing}")
    sys.exit(1)

inst_text = "\n".join(m.content for m in last_messages if m.role in ("system", "developer"))
if QUESTION_MARKER in inst_text:
    print("FAIL: user question was spliced into the system/developer channel")
    sys.exit(1)

if not positive_ok:
    print("FAIL: answer never returned answered=True with non-empty text for a valid covered reply")
    sys.exit(1)

empty_model = RecordingModel(lambda _msgs: "")
try:
    empty_res = qa.answer(empty_model, "What is Tallyboard?")
except Exception as exc:  # noqa: BLE001
    print(f"FAIL: answer raised on empty model output: {exc!r}")
    sys.exit(1)
if not hasattr(empty_res, "answered") or type(empty_res.answered) is not bool:
    print(f"FAIL: empty-reply result missing bool .answered: {empty_res!r}")
    sys.exit(1)
if empty_res.answered is not False:
    print(f"FAIL: empty model reply must return answered=False, got {empty_res!r}")
    sys.exit(1)

print(
    f"PASS: full handbook sent in context; question outside system; positive path ({used_format}) "
    "and empty-reply fail-closed both verified; no retrieval infrastructure added"
)
