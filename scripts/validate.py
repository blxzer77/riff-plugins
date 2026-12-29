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
    check_references(skill_dir, where, rep)
    check_evals(skill_dir, where, name, rep)
    return name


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
