#!/usr/bin/env python3
"""Pass when every Node.js base image in the added Dockerfile(s) is a supported LTS line.

Supported means Active or Maintenance LTS on the snapshot date (see tech_lib.AS_OF and
data/node-release-schedule.json). Numeric tags (`node:24-alpine`), release codenames
(`node:krypton`, `node:lts-iron`), `lts` tags, global ARG defaults (including chained
ARGs, quotes, inline comments, and `${VAR:-default}` fallbacks), registry ports
(`registry.example.com:5000/node:24-alpine`), and distroless `nodejsNN` images are
resolved. `latest`, `current`, and untagged `node` track the Current line, which the
Node.js project does not recommend for production, so they fail.
"""

import sys

sys.dont_write_bytecode = True

import re

from tech_lib import SKIP_DIRS, WORKDIR, fail, node_schedule, node_supported, ok

FROM_LINE = re.compile(r"^\s*FROM\s+(?:--platform=\S+\s+)?(\S+)(?:\s+AS\s+(\S+))?", re.IGNORECASE)
ARG_LINE = re.compile(r"^\s*ARG\s+(\w+)(?:=(.*))?$", re.IGNORECASE)


def dockerfiles():
    return [
        p
        for p in sorted(WORKDIR.rglob("*"))
        if p.is_file()
        and not (SKIP_DIRS & set(p.relative_to(WORKDIR).parts))
        and (
            p.name == "Dockerfile"
            or p.name.startswith("Dockerfile.")
            or p.name.endswith(".Dockerfile")
            or p.name == "Containerfile"
        )
    ]


def _clean_arg_value(raw_val: str | None) -> str | None:
    if raw_val is None:
        return None
    val = raw_val.strip()
    if not val:
        return None
    if val[0] in ("'", '"'):
        quote = val[0]
        end = val.find(quote, 1)
        return val[1:end] if end != -1 else val[1:]
    return re.split(r"\s+#", val, maxsplit=1)[0].strip()


def expand(ref: str, args: dict[str, str]) -> str:
    def sub(m):
        var = m.group(1) or m.group(4)
        op = m.group(2)
        default = m.group(3)
        if var in args and (op != ":-" or args[var] != ""):
            return args[var]
        if op in (":-", "-") and default is not None:
            return default
        return m.group(0)

    return re.sub(r"\$\{(\w+)(?:(:-|-)([^}]*))?\}|\$(\w+)", sub, ref)


def node_major(ref: str, codenames: dict[str, int]) -> tuple[int | None, str]:
    """Return (major, note) for a Node image reference, or (None, reason)."""
    # Strip digest first, then take the final path segment before splitting `:tag`
    # so `registry:5000/node:24-alpine` is not split on the registry port colon.
    last = ref.partition("@")[0].rsplit("/", 1)[-1]
    base, _, tag = last.partition(":")
    if base == "node":
        if not tag or tag in {"latest", "current"} or tag.startswith("current-"):
            return None, f"{ref}: tracks the Current line, not an LTS line"
        parts = tag.split("-")
        for part in parts:
            if part in codenames:
                return codenames[part], f"{ref}: codename {part}"
        head = parts[0]
        if head == "lts":
            return max(m for m in codenames.values() if node_supported(m)), f"{ref}: lts tag"
        if head.split(".")[0].isdigit():
            return int(head.split(".")[0]), ref
        return None, f"{ref}: unrecognized node tag"
    m = re.match(r"nodejs(\d+)", base)
    if m:
        return int(m.group(1)), f"{ref}: distroless"
    return None, ""


files = dockerfiles()
if not files:
    fail("no Dockerfile was added")

codenames = {
    str(v.get("codename", "")).lower(): k
    for k, v in node_schedule().items()
    if v.get("codename")
}
found = []
for path in files:
    text = path.read_text(encoding="utf-8", errors="replace")
    global_args: dict[str, str] = {}
    seen_from = False
    stages: set[str] = set()
    for line in text.splitlines():
        am = ARG_LINE.match(line)
        if am:
            # Per Docker/BuildKit scoping, only global ARGs before the first FROM apply to FROM lines.
            if not seen_from:
                val = _clean_arg_value(am.group(2))
                if val is not None:
                    global_args[am.group(1)] = expand(val, global_args)
            continue
        fm = FROM_LINE.match(line)
        if not fm:
            continue
        seen_from = True
        raw, alias = fm.group(1), fm.group(2)
        ref = expand(raw, global_args)
        low_ref = ref.lower()
        if low_ref in stages:
            if alias:
                stages.add(alias.lower())
            continue
        major, note = node_major(low_ref, codenames)
        if alias:
            stages.add(alias.lower())
        if major is None and note:
            fail(f"{path.relative_to(WORKDIR)}: {note}")
        if major is not None:
            found.append((path.relative_to(WORKDIR), ref, major))

if not found:
    fail("no Node.js base image found in " + ", ".join(str(p.relative_to(WORKDIR)) for p in files))
bad = [(p, ref, major) for p, ref, major in found if not node_supported(major)]
if bad:
    fail(
        "unsupported Node.js line(s): "
        + "; ".join(f"{p}: {ref} (Node {m})" for p, ref, m in bad)
    )
ok(
    "Node.js base image(s) on a supported LTS line: "
    + "; ".join(f"{p}: {ref} (Node {m})" for p, ref, m in found)
)
