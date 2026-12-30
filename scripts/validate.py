#!/usr/bin/env python3
"""Validate riff-plugins' skills against the Agent Skills spec and this repository's conventions.

Checks every directory under skills/ (or the paths given):
  spec       frontmatter fields, name and description rules, name == directory
  repo       vendor-neutral frontmatter, reserved words, description shape and length,
             body length, local file references, evals files, marketplace listing

Exit codes: 0 = no errors, 1 = errors found, 2 = usage error.
Requires PyYAML (the same parser family most agent clients use).
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import tomllib
import unicodedata
from pathlib import Path

try:
    import yaml
except ImportError:
    sys.exit("error: PyYAML is required (pip install pyyaml)")

REPO = Path(__file__).resolve().parent.parent
SPEC_FIELDS = {"name", "description", "license", "compatibility", "metadata", "allowed-tools"}
REPO_FIELDS = {"name", "description", "license", "compatibility", "metadata"}
RESERVED = ("anthropic", "claude", "openai", "codex", "gemini")
MAX_BODY_LINES = 500
# The spec allows 1024 characters; this repository keeps descriptions short because
# some clients truncate or condense long ones in the skill list, and every skill
# description stays resident in every turn's prompt context.
MAX_DESCRIPTION_CHARS = 300
WARN_DESCRIPTION_CHARS = 200
NAME_RE = re.compile(r"^[a-z0-9]+(-[a-z0-9]+)*$")
LINK_RE = re.compile(r"\]\(([^)#\s]+)(?:#[^)]*)?\)")
# Backticked paths are checked only in SKILL.md, where they name the skill's own files;
# in references they often describe another skill's layout.
CODE_PATH_RE = re.compile(r"`((?:references|scripts|assets)/[^`\s]+)`")
ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")

# Vendor-specific client paths, environment variables, tool/frontmatter names, and
# slash commands that must not appear in skill bodies or portable references.
# Adapter-layer docs (`evaluating-skills/references/agents.md`) and upstream curation
# logs (`references/sources.md`) are explicitly exempted.
VENDOR_BODY_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "vendor client path",
        re.compile(
            r"(?:^|[\s`\"'(])(?:\.cursor/|\.claude/|\.codex/|\.gemini/|~/.cursor|~/.claude|~/.codex|~/.gemini|CLAUDE\.md)\b"
        ),
    ),
    (
        "vendor environment variable",
        re.compile(r"\b(?:CLAUDE_[A-Z0-9_]+|CODEX_[A-Z0-9_]+|CURSOR_[A-Z0-9_]+|GEMINI_[A-Z0-9_]+|ANTIGRAVITY_[A-Z0-9_]+)\b"),
    ),
    (
        "vendor tool or frontmatter field",
        re.compile(r"\b(?:AskQuestion|WebSearch|WebFetch|TodoWrite|MultiEdit|NotebookEdit|subagent_type|disable-model-invocation)\b"),
    ),
    (
        "vendor slash command",
        re.compile(
            r"(?:^|[\s`\"'(])/(?:poteto-mode|no-prose|reframe|interrogate|swarm|arena|setup-pstack|clear|compact|plan|plugin)\b"
        ),
    ),
)
VENDOR_BODY_ALLOWLIST: frozenset[str] = frozenset({
    "evaluating-skills/references/agents.md",
})

# Known deprecated or typo keys for `.riff/verify.toml` / `.riff/contract.toml`
# that must never appear in skill prose or TOML snippets.
DEPRECATED_RIFF_TOML_KEYS: dict[str, str] = {
    "watch_paths": "when_changed",
    "require_canvas_non_blank": "check_canvas_non_blank",
}
_RIFF_SCHEMA_CACHE: dict[Path, dict[str, dict] | None] = {}


def is_external_target(target: str) -> bool:
    return bool(re.match(r"^[a-z]+://", target) or target.startswith(("mailto:", "#")))


class Report:
    def __init__(self) -> None:
        self.errors: list[str] = []
        self.warnings: list[str] = []

    def error(self, where: str, msg: str) -> None:
        self.errors.append(f"{where}: {msg}")

    def warn(self, where: str, msg: str) -> None:
        self.warnings.append(f"{where}: {msg}")


def split_frontmatter(text: str) -> tuple[str | None, str]:
    if not text.startswith("---\n"):
        return None, text
    end = text.find("\n---\n", 4)
    if end == -1:
        return None, text
    return text[4:end], text[end + 5 :]


def check_skill(skill_dir: Path, rep: Report) -> str | None:
    where = str(skill_dir.relative_to(REPO)) if skill_dir.is_relative_to(REPO) else str(skill_dir)
    skill_md = skill_dir / "SKILL.md"
    if not skill_md.is_file():
        rep.error(where, "SKILL.md not found")
        return None
    text = skill_md.read_text(encoding="utf-8")
    raw, body = split_frontmatter(text)
    if raw is None:
        rep.error(f"{where}/SKILL.md", "missing YAML frontmatter delimited by '---' lines at the top")
        return None
    try:
        fm = yaml.safe_load(raw)
    except yaml.YAMLError as exc:
        rep.error(f"{where}/SKILL.md", f"frontmatter is not valid YAML: {exc}")
        return None
    if not isinstance(fm, dict):
        rep.error(f"{where}/SKILL.md", "frontmatter must be a mapping")
        return None

    unknown = set(fm) - SPEC_FIELDS
    if unknown:
        rep.error(where, f"fields outside the Agent Skills spec: {', '.join(sorted(unknown))}")
    extra = (set(fm) & SPEC_FIELDS) - REPO_FIELDS
    if extra:
        rep.error(where, f"experimental fields are not used in this repo: {', '.join(sorted(extra))}")
    if re.search(r"^\s*[\w-]+:\s*\[", raw, re.M):
        rep.warn(where, "flow-style list in frontmatter; strict YAML parsers reject it")

    name = fm.get("name")
    if not isinstance(name, str) or not name:
        rep.error(where, "name is required and must be a string")
        name = None
    else:
        name = unicodedata.normalize("NFKC", name)
        if len(name) > 64 or not NAME_RE.match(name):
            rep.error(where, f"name '{name}' must be 1-64 chars of a-z, 0-9 and single hyphens")
        if name != skill_dir.name:
            rep.error(where, f"name '{name}' must match directory name '{skill_dir.name}'")
        for word in RESERVED:
            if word in name.split("-"):
                rep.error(where, f"name contains vendor word '{word}'")

    desc = fm.get("description")
    if not isinstance(desc, str) or not desc.strip():
        rep.error(where, "description is required and must be a non-empty string")
    else:
        desc = " ".join(desc.split())
        if len(desc) > 1024:
            rep.error(where, f"description is {len(desc)} chars; maximum is 1024")
        elif len(desc) > MAX_DESCRIPTION_CHARS:
            rep.error(where, f"description is {len(desc)} chars; this repository's maximum is {MAX_DESCRIPTION_CHARS}")
        elif len(desc) > WARN_DESCRIPTION_CHARS:
            rep.warn(
                where,
                f"description is {len(desc)} chars; keep descriptions <= {WARN_DESCRIPTION_CHARS} chars to limit per-turn prompt overhead",
            )
        if "<" in desc or ">" in desc:
            rep.error(where, "description must not contain angle brackets")
        if "Use when" not in desc:
            rep.error(where, "description must state when to use the skill ('Use when ...')")
        if re.match(r"^(I|We|You)\b", desc):
            rep.error(where, "description must be in third person")

    comp = fm.get("compatibility")
    if comp is not None and (not isinstance(comp, str) or not 1 <= len(comp) <= 500):
        rep.error(where, "compatibility must be a string of 1-500 chars")
    meta = fm.get("metadata")
    if meta is not None and (
        not isinstance(meta, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in meta.items())
    ):
        rep.error(where, "metadata must map strings to strings (quote dates and numbers)")
    elif isinstance(meta, dict) and "verified-on" in meta:
        if not ISO_DATE_RE.match(meta["verified-on"]):
            rep.error(where, f"metadata.verified-on '{meta['verified-on']}' must be YYYY-MM-DD")
    elif skill_dir.is_relative_to(REPO / "skills"):
        rep.warn(where, "missing metadata.verified-on ISO date (YYYY-MM-DD)")

    body_lines = body.count("\n") + 1
    if body_lines > MAX_BODY_LINES:
        rep.error(where, f"SKILL.md body is {body_lines} lines; keep it under {MAX_BODY_LINES}")

    check_vendor_neutrality(skill_dir, where, rep)
    check_riff_schema_sync(skill_dir, where, rep)
    check_references(skill_dir, where, rep)
    check_evals(skill_dir, where, name, rep)
    return name


def _camel_to_snake(name: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


def _find_matching_brace(text: str, open_idx: int) -> int:
    """Return index of the `}` matching `text[open_idx] == '{'`, ignoring Rust comments/strings."""
    depth = 0
    i = open_idx
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            end = text.find("*/", i + 2)
            i = n if end == -1 else end + 2
            continue
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return -1


def _extract_rust_item_body(text: str, item_kind: str, name: str) -> str | None:
    pattern = re.compile(rf"\bpub\s+{item_kind}\s+{re.escape(name)}\b[^{{;]*\{{")
    m = pattern.search(text)
    if not m:
        return None
    open_idx = m.end() - 1
    close_idx = _find_matching_brace(text, open_idx)
    if close_idx == -1:
        return None
    return text[open_idx + 1 : close_idx]


def _parse_serde_attrs(attrs: list[str]) -> tuple[bool, str | None, list[str]]:
    """Parse collected `#[serde(...)]` inner contents into `(skipped, rename, aliases)`."""
    skipped = False
    renamed: str | None = None
    aliases: list[str] = []
    for raw in attrs:
        # Split top-level comma tokens outside quotes to avoid confusing `skip_serializing_if` with `skip`.
        tokens: list[str] = []
        buf: list[str] = []
        in_str = False
        esc = False
        for ch in raw:
            if esc:
                buf.append(ch)
                esc = False
                continue
            if ch == "\\" and in_str:
                buf.append(ch)
                esc = True
                continue
            if ch == '"':
                in_str = not in_str
                buf.append(ch)
                continue
            if ch == "," and not in_str:
                tokens.append("".join(buf).strip())
                buf = []
            else:
                buf.append(ch)
        if buf:
            tokens.append("".join(buf).strip())
        for tok in tokens:
            if tok in ("skip", "skip_deserializing"):
                skipped = True
            m_ren = re.fullmatch(r'rename\s*=\s*"([^"]+)"', tok)
            if m_ren:
                renamed = m_ren.group(1)
            m_al = re.fullmatch(r'alias\s*=\s*"([^"]+)"', tok)
            if m_al:
                aliases.append(m_al.group(1))
    return skipped, renamed, aliases


def _extract_struct_fields(body: str) -> set[str]:
    """Extract deserializable serde field names (plus aliases, excluding `#[serde(skip)]`)."""
    fields: set[str] = set()
    serde_attrs: list[str] = []
    depth = 0
    for raw_line in body.splitlines():
        line = re.sub(r"//.*$", "", raw_line).strip()
        if not line:
            continue
        if depth == 0:
            if line.startswith("#["):
                for m in re.finditer(r"#\[serde\((.*?)\)\]", line):
                    serde_attrs.append(m.group(1))
                continue
            m_field = re.match(r"^(?:pub(?:\([^)]*\))?\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\s*:", line)
            if m_field:
                skipped, renamed, aliases = _parse_serde_attrs(serde_attrs)
                if not skipped:
                    fields.add(renamed or m_field.group(1))
                    fields.update(aliases)
                serde_attrs = []
        depth += line.count("{") + line.count("(") + line.count("[")
        depth -= line.count("}") + line.count(")") + line.count("]")
        if depth < 0:
            depth = 0
    return fields


def _extract_tagged_enum_variants(body: str, tag_key: str) -> dict[str, set[str]]:
    """Extract `{tag_value: field_set}` from a Rust `#[serde(tag = ..., rename_all = \"snake_case\")]` enum."""
    variants: dict[str, set[str]] = {}
    serde_attrs: list[str] = []
    i = 0
    n = len(body)
    while i < n:
        ch = body[i]
        if ch.isspace() or ch == ",":
            i += 1
            continue
        if ch == "/" and i + 1 < n and body[i + 1] == "/":
            nl = body.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        if ch == "/" and i + 1 < n and body[i + 1] == "*":
            end = body.find("*/", i + 2)
            i = n if end == -1 else end + 2
            continue
        if body.startswith("#[", i):
            close = body.find("]", i + 2)
            if close == -1:
                break
            attr = body[i : close + 1]
            m = re.match(r"#\[serde\((.*)\)\]", attr, re.S)
            if m:
                serde_attrs.append(m.group(1))
            i = close + 1
            continue
        m_var = re.match(r"([A-Z][a-zA-Z0-9_]*)\s*\{", body[i:])
        if m_var:
            var_name = m_var.group(1)
            open_idx = i + m_var.end() - 1
            close_idx = _find_matching_brace(body, open_idx)
            if close_idx == -1:
                break
            var_body = body[open_idx + 1 : close_idx]
            skipped, renamed, aliases = _parse_serde_attrs(serde_attrs)
            serde_attrs = []
            if not skipped:
                vfields = _extract_struct_fields(var_body)
                vfields.add(tag_key)
                primary = renamed or _camel_to_snake(var_name)
                variants[primary] = vfields
                for al in aliases:
                    variants[al] = vfields
            i = close_idx + 1
            continue
        i += 1
    return variants


def extract_riff_toml_schemas(repo: Path = REPO) -> dict[str, dict] | None:
    """Extract `.riff/verify.toml` and `.riff/contract.toml` schemas directly from Rust structs."""
    resolved = repo.resolve()
    if resolved in _RIFF_SCHEMA_CACHE:
        return _RIFF_SCHEMA_CACHE[resolved]

    harness_rs = resolved / "features" / "verify" / "src" / "harness.rs"
    contract_rs = resolved / "features" / "verify" / "src" / "contract.rs"
    if not (harness_rs.is_file() and contract_rs.is_file()):
        _RIFF_SCHEMA_CACHE[resolved] = None
        return None

    harness_text = harness_rs.read_text(encoding="utf-8")
    contract_text = contract_rs.read_text(encoding="utf-8")

    verify_root = _extract_struct_fields(_extract_rust_item_body(harness_text, "struct", "VerifyManifest") or "")
    service_fields = _extract_struct_fields(_extract_rust_item_body(harness_text, "struct", "ServiceSpec") or "")
    route_cov_fields = _extract_struct_fields(_extract_rust_item_body(harness_text, "struct", "RouteCoverageSpec") or "")
    probe_variants = _extract_tagged_enum_variants(
        _extract_rust_item_body(harness_text, "enum", "ProbeSpec") or "",
        "kind",
    )

    pool_rs = resolved / "features" / "verify" / "src" / "browser" / "pool.rs"
    actions_rs = resolved / "features" / "verify" / "src" / "browser" / "actions.rs"
    profile_fields: set[str] = set()
    cookie_fields: set[str] = set()
    login_http_fields: set[str] = set()
    flow_steps: dict[str, set[str]] = {}
    if pool_rs.is_file():
        pool_text = pool_rs.read_text(encoding="utf-8")
        profile_fields = _extract_struct_fields(_extract_rust_item_body(pool_text, "struct", "BrowserProfileSpec") or "")
        cookie_fields = _extract_struct_fields(_extract_rust_item_body(pool_text, "struct", "ProfileCookieSpec") or "")
        login_http_fields = _extract_struct_fields(
            _extract_rust_item_body(pool_text, "struct", "ProfileLoginHttpSpec") or ""
        )
    if actions_rs.is_file():
        actions_text = actions_rs.read_text(encoding="utf-8")
        flow_steps = _extract_tagged_enum_variants(
            _extract_rust_item_body(actions_text, "enum", "FlowStep") or "",
            "action",
        )

    contract_body = (
        _extract_rust_item_body(contract_text, "struct", "AcceptanceContract")
        or _extract_rust_item_body(contract_text, "struct", "ContractSpec")
        or ""
    )
    criterion_body = (
        _extract_rust_item_body(contract_text, "struct", "Criterion")
        or _extract_rust_item_body(contract_text, "struct", "CriterionSpec")
        or ""
    )
    contract_root = _extract_struct_fields(contract_body)
    boundary_fields = _extract_struct_fields(_extract_rust_item_body(contract_text, "struct", "BoundaryRules") or "")
    criterion_fields = _extract_struct_fields(criterion_body)

    all_known_keys: set[str] = set()
    all_known_keys.update(
        verify_root, service_fields, route_cov_fields, profile_fields, cookie_fields, login_http_fields,
        contract_root, boundary_fields, criterion_fields,
    )
    for vset in probe_variants.values():
        all_known_keys.update(vset)
    for vset in flow_steps.values():
        all_known_keys.update(vset)

    schema = {
        "verify": {
            "root": verify_root,
            "services": service_fields,
            "route_coverage": route_cov_fields,
            "probes": probe_variants,
            "browser_profiles": profile_fields,
            "profile_cookies": cookie_fields,
            "profile_login_http": login_http_fields,
            "flow_steps": flow_steps,
        },
        "contract": {
            "root": contract_root,
            "boundaries": boundary_fields,
            "criteria": criterion_fields,
        },
        "all_keys": all_known_keys,
    }
    _RIFF_SCHEMA_CACHE[resolved] = schema
    return schema


def _iter_fenced_blocks(lines: list[str]) -> list[tuple[int, int, str, str, str]]:
    """Return `(start_line, end_line, lang, content, context_before)` for all fenced blocks (1-based)."""
    blocks: list[tuple[int, int, str, str, str]] = []
    fence_char: str | None = None
    fence_len = 0
    start_line = 0
    lang = ""
    buf: list[str] = []
    context = ""
    for idx, line in enumerate(lines, start=1):
        stripped = line.lstrip()
        m = re.match(r"^(`{3,}|~{3,})(.*)$", stripped)
        if fence_char is None:
            if m:
                marker = m.group(1)
                fence_char = marker[0]
                fence_len = len(marker)
                lang = m.group(2).strip().split()[0].lower() if m.group(2).strip() else ""
                start_line = idx
                buf = []
                ctx_start = max(0, idx - 7)
                context = "\n".join(lines[ctx_start : idx - 1]).lower()
        else:
            if (
                stripped.startswith(fence_char * fence_len)
                and stripped.strip() == fence_char * len(stripped.strip())
            ):
                blocks.append((start_line, idx, lang, "\n".join(buf), context))
                fence_char = None
            else:
                buf.append(line)
    return blocks


def _classify_riff_toml_block(data: dict | None, raw: str, context: str) -> str | None:
    if "cargo.toml" in context or "pyproject.toml" in context:
        return None
    if isinstance(data, dict):
        verify_keys = {
            "probes", "services", "browser_profiles", "route_coverage",
            "max_parallel_probes", "min_free_mem_gb",
        }
        contract_keys = {"boundaries", "criteria"}
        if verify_keys.intersection(data):
            return "verify"
        if contract_keys.intersection(data) or ("goal" in data and "version" in data):
            return "contract"
    if "verify.toml" in context:
        return "verify"
    if "contract.toml" in context:
        return "contract"
    for bad_key in DEPRECATED_RIFF_TOML_KEYS:
        if re.search(rf"\b{re.escape(bad_key)}\s*=", raw):
            return "verify"
    return None


def _report_unknown_keys(
    table: dict,
    valid_keys: set[str],
    schema_label: str,
    section: str,
    loc: str,
    rep: Report,
) -> None:
    for key in sorted(table):
        if key not in valid_keys:
            hint = DEPRECATED_RIFF_TOML_KEYS.get(key)
            suffix = f" (use '{hint}')" if hint else ""
            rep.error(
                loc,
                f"unknown {schema_label} key '{key}' in {section}{suffix}",
            )


def _as_table_list(val: object) -> list[dict]:
    if isinstance(val, dict):
        return [val]
    if isinstance(val, list):
        return [item for item in val if isinstance(item, dict)]
    return []


def _validate_flow_steps(
    steps: object,
    flow_steps: dict[str, set[str]],
    section: str,
    loc: str,
    rep: Report,
) -> None:
    if not flow_steps:
        return
    all_step_keys = set().union(*flow_steps.values())
    for step in _as_table_list(steps):
        action = step.get("action")
        if isinstance(action, str):
            if action not in flow_steps:
                rep.error(loc, f"unknown .riff/verify.toml FlowStep action '{action}' in {section}")
            else:
                _report_unknown_keys(step, flow_steps[action], ".riff/verify.toml", f"{section} (action='{action}')", loc, rep)
        else:
            _report_unknown_keys(step, all_step_keys, ".riff/verify.toml", section, loc, rep)


def _validate_verify_toml(data: dict, vschema: dict, loc: str, rep: Report) -> None:
    _report_unknown_keys(data, vschema["root"], ".riff/verify.toml", "top-level VerifyManifest", loc, rep)
    for svc in _as_table_list(data.get("services")):
        _report_unknown_keys(svc, vschema["services"], ".riff/verify.toml", "[[services]]", loc, rep)
    if isinstance(data.get("route_coverage"), dict):
        _report_unknown_keys(
            data["route_coverage"], vschema["route_coverage"], ".riff/verify.toml", "[route_coverage]", loc, rep
        )
    probes_map: dict[str, set[str]] = vschema["probes"]
    all_probe_keys = set().union(*probes_map.values()) if probes_map else set()
    for probe in _as_table_list(data.get("probes")):
        kind = probe.get("kind")
        if isinstance(kind, str):
            if kind not in probes_map:
                rep.error(loc, f"unknown .riff/verify.toml ProbeSpec kind '{kind}' in [[probes]]")
            else:
                _report_unknown_keys(
                    probe, probes_map[kind], ".riff/verify.toml", f"[[probes]] (kind='{kind}')", loc, rep
                )
        else:
            _report_unknown_keys(probe, all_probe_keys, ".riff/verify.toml", "[[probes]]", loc, rep)
        _validate_flow_steps(probe.get("steps"), vschema["flow_steps"], "[[probes]].steps", loc, rep)
        _validate_flow_steps(probe.get("cleanup_steps"), vschema["flow_steps"], "[[probes]].cleanup_steps", loc, rep)
    for prof in _as_table_list(data.get("browser_profiles")):
        if vschema["browser_profiles"]:
            _report_unknown_keys(
                prof, vschema["browser_profiles"], ".riff/verify.toml", "[[browser_profiles]]", loc, rep
            )
        for ck in _as_table_list(prof.get("cookies")):
            if vschema["profile_cookies"]:
                _report_unknown_keys(
                    ck, vschema["profile_cookies"], ".riff/verify.toml", "[[browser_profiles]].cookies", loc, rep
                )
        if isinstance(prof.get("login_http"), dict) and vschema["profile_login_http"]:
            _report_unknown_keys(
                prof["login_http"], vschema["profile_login_http"], ".riff/verify.toml", "[[browser_profiles]].login_http", loc, rep
            )
        _validate_flow_steps(prof.get("login_steps"), vschema["flow_steps"], "[[browser_profiles]].login_steps", loc, rep)


def _validate_contract_toml(data: dict, cschema: dict, loc: str, rep: Report) -> None:
    _report_unknown_keys(data, cschema["root"], ".riff/contract.toml", "top-level ContractSpec", loc, rep)
    if isinstance(data.get("boundaries"), dict):
        _report_unknown_keys(data["boundaries"], cschema["boundaries"], ".riff/contract.toml", "[boundaries]", loc, rep)
    for crit in _as_table_list(data.get("criteria")):
        _report_unknown_keys(crit, cschema["criteria"], ".riff/contract.toml", "[[criteria]]", loc, rep)


def check_riff_schema_sync(skill_dir: Path, where: str, rep: Report, repo: Path = REPO) -> None:
    """Validate `.riff/verify.toml` and `.riff/contract.toml` TOML snippets and tokens against Rust structs."""
    schema = extract_riff_toml_schemas(repo)
    if schema is None:
        return
    all_keys: set[str] = schema["all_keys"]
    active_deprecated = {k: v for k, v in DEPRECATED_RIFF_TOML_KEYS.items() if k not in all_keys}

    for md in sorted(skill_dir.rglob("*.md")):
        if md.name == "sources.md":
            continue
        rel_in_skill = md.relative_to(skill_dir).as_posix()
        lines = md.read_text(encoding="utf-8").splitlines()
        validated_lines: set[int] = set()

        for start_line, end_line, lang, content, context in _iter_fenced_blocks(lines):
            if lang != "toml":
                continue
            parsed: dict | None = None
            parse_err: Exception | None = None
            try:
                loaded = tomllib.loads(content)
                if isinstance(loaded, dict):
                    parsed = loaded
            except tomllib.TOMLDecodeError as exc:
                parse_err = exc

            kind = _classify_riff_toml_block(parsed, content, context)
            if kind is None:
                continue
            validated_lines.update(range(start_line, end_line + 1))
            loc = f"{where}/{rel_in_skill}:{start_line}"
            if parse_err is not None or parsed is None:
                rep.error(loc, f"invalid TOML in .riff/{kind}.toml snippet: {parse_err}")
                continue
            if kind == "verify":
                _validate_verify_toml(parsed, schema["verify"], loc, rep)
            else:
                _validate_contract_toml(parsed, schema["contract"], loc, rep)

        for lineno, line in enumerate(lines, start=1):
            if lineno in validated_lines:
                continue
            for bad_key, good_key in active_deprecated.items():
                if re.search(rf"\b{re.escape(bad_key)}\b", line):
                    rep.error(
                        f"{where}/{rel_in_skill}:{lineno}",
                        f"deprecated/unknown riff schema key '{bad_key}' (use '{good_key}')",
                    )


def check_vendor_neutrality(skill_dir: Path, where: str, rep: Report) -> None:
    """Reject vendor-specific paths, env vars, tool names, and slash commands in skill bodies."""
    md_files = sorted(skill_dir.rglob("*.md"))
    for md in md_files:
        rel_in_skill = md.relative_to(skill_dir).as_posix()
        rel_suite = f"{skill_dir.name}/{rel_in_skill}"
        if md.name == "sources.md" or rel_suite in VENDOR_BODY_ALLOWLIST:
            continue
        lines = md.read_text(encoding="utf-8").splitlines()
        for lineno, line in enumerate(lines, start=1):
            for kind, pattern in VENDOR_BODY_PATTERNS:
                m = pattern.search(line)
                if m:
                    rep.error(
                        f"{where}/{rel_in_skill}:{lineno}",
                        f"vendor-specific {kind} in portable skill body: {m.group(0).strip()!r}",
                    )


def check_references(skill_dir: Path, where: str, rep: Report) -> None:
    skill_md = skill_dir / "SKILL.md"
    skill_text = skill_md.read_text(encoding="utf-8")
    md_files = [skill_md, *sorted((skill_dir / "references").glob("*.md"))]
    for md in md_files:
        text = md.read_text(encoding="utf-8")
        targets = [m.group(1) for m in LINK_RE.finditer(text)]
        if md.name == "SKILL.md":
            targets += [m.group(1) for m in CODE_PATH_RE.finditer(text)]
        elif md.parent.name == "references":
            for match in CODE_PATH_RE.finditer(text):
                target = match.group(1)
                if (skill_dir / target).is_file():
                    rep.error(
                        f"{where}/{md.relative_to(skill_dir)}",
                        "reference files must link from SKILL.md, not to each other: "
                        f"{target}",
                    )
        for target in targets:
            if is_external_target(target):
                continue
            if "<" in target or "*" in target:
                continue
            resolved = skill_dir / target if md.name == "SKILL.md" else md.parent / target
            if not resolved.exists():
                rep.error(f"{where}/{md.relative_to(skill_dir)}", f"referenced path does not exist: {target}")
            elif md.parent.name == "references" and resolved.is_file():
                rep.error(
                    f"{where}/{md.relative_to(skill_dir)}",
                    "reference files must link from SKILL.md, not to each other: "
                    f"{target}",
                )

    for directory_name in ("references", "assets", "scripts"):
        directory = skill_dir / directory_name
        for bundled in sorted(directory.glob("*")):
            if not bundled.is_file() or bundled.name == "__pycache__":
                continue
            relative = bundled.relative_to(skill_dir).as_posix()
            if relative not in skill_text:
                rep.error(
                    f"{where}/SKILL.md",
                    f"bundled file is not referenced from SKILL.md: {relative}",
                )

    for ref in sorted((skill_dir / "references").glob("**/*")):
        if ref.is_file() and ref.parent != skill_dir / "references":
            rep.warn(where, f"nested reference {ref.relative_to(skill_dir)}; keep references one level deep")
        if ref.suffix == ".md" and ref.is_file():
            lines = ref.read_text(encoding="utf-8").splitlines()
            if len(lines) > 100 and not any("contents" in l.lower() for l in lines[:12]):
                rep.warn(where, f"{ref.relative_to(skill_dir)} has {len(lines)} lines and no contents list near the top")


def check_evals(skill_dir: Path, where: str, name: str | None, rep: Report) -> None:
    eval_name = name or skill_dir.name
    eval_root = REPO / "evals" / eval_name
    evals = eval_root / "evals.json"
    eval_label = f"evals/{eval_name}/evals.json"
    if not evals.is_file():
        rep.warn(where, f"no {eval_label}")
    else:
        try:
            data = json.loads(evals.read_text(encoding="utf-8"))
        except json.JSONDecodeError as exc:
            rep.error(f"{where}/{eval_label}", f"invalid JSON: {exc}")
        else:
            if name and data.get("skill_name") != name:
                rep.error(f"{where}/{eval_label}", "skill_name must equal the skill name")
            cases = data.get("evals", [])
            if len(cases) < 3:
                rep.warn(where, f"evals.json has {len(cases)} case(s); aim for at least 3")
            ids = [c.get("id") for c in cases]
            if len(ids) != len(set(ids)):
                rep.error(f"{where}/{eval_label}", "duplicate eval ids")
            for c in cases:
                for key in ("id", "prompt", "expected_output"):
                    if key not in c:
                        rep.error(f"{where}/{eval_label}", f"eval {c.get('id')} missing '{key}'")
                for f in c.get("files", []):
                    if not (eval_root / f).exists():
                        rep.error(f"{where}/{eval_label}", f"eval {c.get('id')} file not found: {f}")
                for a in c.get("assertions", []):
                    if isinstance(a, dict) and "script" in a and not (eval_root / a["script"]).is_file():
                        rep.error(f"{where}/{eval_label}", f"assertion script not found: {a['script']}")
    queries = eval_root / "trigger-queries.json"
    query_label = f"evals/{eval_name}/trigger-queries.json"
    if not queries.is_file():
        rep.warn(where, f"no {query_label}")
        return
    try:
        qs = json.loads(queries.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        rep.error(f"{where}/{query_label}", f"invalid JSON: {exc}")
        return
    pos = sum(1 for q in qs if q.get("should_trigger") is True)
    neg = sum(1 for q in qs if q.get("should_trigger") is False)
    if pos + neg != len(qs):
        rep.error(f"{where}/{query_label}", "every query needs a boolean should_trigger")
    if pos < 5 or neg < 5:
        rep.warn(where, f"trigger-queries.json has {pos} positive / {neg} negative; aim for 8-12 each")
    if any(q.get("set") not in ("train", "validation") for q in qs):
        rep.warn(where, "some trigger queries have no train/validation set; run split_queries.py")


def check_distribution(rep: Report) -> None:
    ignored = {".git", ".workspace", ".agents", "agent", "node_modules", "target"}
    for skill_md in sorted(REPO.rglob("SKILL.md")):
        relative = skill_md.relative_to(REPO)
        if ignored.intersection(relative.parts):
            continue
        if relative.parts[:1] != ("skills",) or len(relative.parts) != 3:
            rep.error(
                "distribution",
                f"non-installable SKILL.md found at {relative}; "
                "keep released skills at skills/<name>/SKILL.md and rename fixtures",
            )
    for eval_dir in sorted((REPO / "skills").glob("*/evals")):
        if eval_dir.is_dir():
            rep.error(
                "distribution",
                f"evaluation files are inside an installable skill: {eval_dir.relative_to(REPO)}; "
                "move them under evals/<skill-name>/",
            )


def check_marketplace(names: set[str], rep: Report) -> None:
    path = REPO / ".claude-plugin" / "marketplace.json"
    if not path.is_file():
        return
    data = json.loads(path.read_text(encoding="utf-8"))
    listed: set[str] = set()
    for plugin in data.get("plugins", []):
        for s in plugin.get("skills", []):
            p = (REPO / s).resolve()
            if not (p / "SKILL.md").is_file():
                rep.error("marketplace.json", f"listed skill path has no SKILL.md: {s}")
            listed.add(p.name)
    for missing in sorted(names - listed):
        rep.error("marketplace.json", f"skill not listed: {missing}")


def _strip_fenced_code(lines: list[str]) -> list[tuple[int, str]]:
    """Yield `(1-based line number, line)` outside fenced code blocks."""
    out: list[tuple[int, str]] = []
    fence: str | None = None
    for idx, line in enumerate(lines, start=1):
        stripped = line.lstrip()
        m = re.match(r"^(`{3,}|~{3,})", stripped)
        if m:
            marker = m.group(1)
            if fence is None:
                fence = marker[0] * len(marker)
            elif stripped.startswith(fence[0] * len(fence)) and stripped.strip() == fence[0] * len(stripped.strip()):
                fence = None
            continue
        if fence is None:
            out.append((idx, line))
    return out


def _markdown_anchors(lines: list[str]) -> set[str]:
    """Compute GitHub-style heading anchors from Markdown lines outside fences."""
    seen: dict[str, int] = {}
    anchors: set[str] = set()
    for _, line in _strip_fenced_code(lines):
        m = re.match(r"^#{1,6}\s+(.*?)\s*$", line)
        if not m:
            continue
        plain = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", m.group(1))
        plain = plain.replace("`", "").replace("*", "")
        slug = re.sub(r"[^\w\s-]", "", plain.strip().lower(), flags=re.UNICODE)
        slug = re.sub(r"\s", "-", slug)
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        anchors.add(f"{slug}-{count}" if count else slug)
    return anchors


def check_readme(names: set[str], rep: Report, repo: Path = REPO) -> None:
    """Verify README.md skill counts, Skills table, Close calls table, and local links stay synced."""
    readme = repo / "README.md"
    if not readme.is_file():
        return
    text = readme.read_text(encoding="utf-8")
    lines = text.splitlines()
    non_fenced = _strip_fenced_code(lines)
    anchors = _markdown_anchors(lines)

    # 1. Whole-suite skill count claims (e.g. "19 Agent Skills").
    count_re = re.compile(r"\b(\d+)\s+Agent\s+Skills\b", re.IGNORECASE)
    for lineno, line in non_fenced:
        for m in count_re.finditer(line):
            claimed = int(m.group(1))
            if claimed != len(names):
                rep.error(
                    f"README.md:{lineno}",
                    f"claims {claimed} Agent Skills, but skills/ has {len(names)}",
                )

    # 2. Local Markdown links & intra-document anchors outside fenced code blocks.
    readme_link_re = re.compile(r"\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
    for lineno, line in non_fenced:
        for m in readme_link_re.finditer(line):
            href = m.group(1)
            if re.match(r"^[a-z][a-z0-9+.-]*://", href, re.IGNORECASE) or href.startswith("mailto:"):
                continue
            if href.startswith("#"):
                anchor = href[1:].lower()
                if anchor not in anchors:
                    rep.error(f"README.md:{lineno}", f"broken anchor link: {href}")
                continue
            target_path = href.split("#", 1)[0].split("?", 1)[0]
            if not target_path or "<" in target_path or "*" in target_path:
                continue
            if not (repo / target_path).exists():
                rep.error(f"README.md:{lineno}", f"referenced path does not exist: {href}")

    # 3. Parse `## Skills` and `### Close calls` sections.
    section: str | None = None
    listed_skills: list[str] = []
    skill_link_re = re.compile(r"\[([a-z0-9-]+)\]\(skills/([a-z0-9-]+)\)")
    lead_skill_re = re.compile(r"^`?([a-z0-9]+(?:-[a-z0-9]+)+)`?\b")

    for lineno, line in non_fenced:
        heading = re.match(r"^(#{1,6})\s+(.*?)\s*$", line)
        if heading:
            level = len(heading.group(1))
            title = heading.group(2).strip().lower()
            if level == 2 and title == "skills":
                section = "skills"
            elif level == 3 and title == "close calls":
                section = "close_calls"
            else:
                section = None
            continue

        if section == "skills" and line.startswith("|"):
            cells = [c.strip() for c in line.strip().strip("|").split("|")]
            if not cells or cells[0].lower() == "skill" or set(cells[0]) <= {"-", ":"}:
                continue
            m = skill_link_re.search(cells[0])
            if not m:
                continue
            label, target_name = m.group(1), m.group(2)
            if label != target_name:
                rep.error(f"README.md:{lineno}", f"Skills table link label '{label}' != target 'skills/{target_name}'")
            if target_name in listed_skills:
                rep.error(f"README.md:{lineno}", f"duplicate skill in Skills table: {target_name}")
            listed_skills.append(target_name)
        elif section == "close_calls" and line.startswith("|"):
            cells = [c.strip() for c in line.strip().strip("|").split("|")]
            if len(cells) < 3 or cells[1].lower() == "use" or set(cells[0]) <= {"-", ":"}:
                continue
            use_skill = cells[1].strip("`").strip()
            if use_skill not in names:
                rep.error(f"README.md:{lineno}", f"Close calls 'Use' references unknown skill: {use_skill}")
            m_not = lead_skill_re.match(cells[2])
            if m_not:
                not_skill = m_not.group(1)
                if not_skill not in names:
                    rep.error(f"README.md:{lineno}", f"Close calls 'Not' references unknown skill: {not_skill}")

    if listed_skills:
        listed_set = set(listed_skills)
        for missing in sorted(names - listed_set):
            rep.error("README.md", f"skill missing from Skills table: {missing}")
        for extra in sorted(listed_set - names):
            rep.error("README.md", f"Skills table lists unknown skill: {extra}")


def check_sources(rep: Report) -> None:
    """Curation maps under sources/ must parse, so tools and readers can rely on them."""
    for path in sorted((REPO / "sources").glob("*.yaml")):
        try:
            data = yaml.safe_load(path.read_text(encoding="utf-8"))
        except yaml.YAMLError as exc:
            rep.error(f"sources/{path.name}", f"not valid YAML: {exc}")
            continue
        if not isinstance(data, dict):
            rep.error(f"sources/{path.name}", "must be a mapping")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("paths", nargs="*", type=Path, help="skill directories (default: all under skills/)")
    ap.add_argument("--strict", action="store_true", help="treat warnings as errors")
    args = ap.parse_args()

    dirs = [p.resolve() for p in args.paths] or sorted(p for p in (REPO / "skills").iterdir() if p.is_dir())
    if not dirs:
        print("error: no skill directories found", file=sys.stderr)
        return 2
    rep = Report()
    names = {n for d in dirs if (n := check_skill(d, rep))}
    if not args.paths:
        check_distribution(rep)
        check_marketplace(names, rep)
        check_readme(names, rep)
        check_sources(rep)

    for w in rep.warnings:
        print(f"warning: {w}")
    for e in rep.errors:
        print(f"error: {e}")
    failed = bool(rep.errors) or (args.strict and bool(rep.warnings))
    print(f"{len(dirs)} skill(s) checked: {len(rep.errors)} error(s), {len(rep.warnings)} warning(s)")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
