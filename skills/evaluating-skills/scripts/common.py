"""Shared helpers for the eval scripts: skill metadata, evals.json, JSON I/O, git."""

from __future__ import annotations

import importlib.util
import json
import math
import re
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path
from types import SimpleNamespace

_KEY = re.compile(r"^([A-Za-z0-9_-]+):(?:\s+(.*)|\s*)$")


class HarnessError(RuntimeError):
    """A usage or input error that should stop the script with a clear message."""


def die(message: str, code: int = 2) -> None:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(code)


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def read_json(path: Path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def write_json(path: Path, data) -> None:
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def _split_frontmatter(text: str) -> tuple[list[str], int]:
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        raise HarnessError("SKILL.md does not start with '---' frontmatter")
    for end in range(1, len(lines)):
        if lines[end].strip() == "---":
            return lines, end
    raise HarnessError("SKILL.md frontmatter is not closed with '---'")


def _scalar(head: str, block: list[str]) -> str:
    head = head.strip()
    if head[:1] in (">", "|"):
        body = [line for line in block]
        indents = [len(l) - len(l.lstrip()) for l in body if l.strip()]
        cut = min(indents) if indents else 0
        body = [l[cut:] if l.strip() else "" for l in body]
        if head[0] == "|":
            return "\n".join(body).strip()
        paragraphs, current = [], []
        for line in body:
            if line:
                current.append(line.strip())
            elif current:
                paragraphs.append(" ".join(current))
                current = []
        if current:
            paragraphs.append(" ".join(current))
        return "\n".join(paragraphs).strip()
    if head.startswith('"'):
        joined = " ".join([head] + [l.strip() for l in block if l.strip()])
        try:
            return json.loads(joined)
        except json.JSONDecodeError:
            return joined.strip('"')
    if head.startswith("'"):
        joined = " ".join([head] + [l.strip() for l in block if l.strip()])
        return joined[1:-1].replace("''", "'") if joined.endswith("'") else joined[1:]
    return " ".join([head] + [l.strip() for l in block if l.strip()]).strip()


def read_frontmatter(skill_dir: Path) -> dict[str, str]:
    """Return `name` and `description` from SKILL.md (plain, quoted, `>` and `|` scalars)."""
    skill_md = Path(skill_dir) / "SKILL.md"
    if not skill_md.is_file():
        raise HarnessError(f"no SKILL.md in {skill_dir}")
    lines, end = _split_frontmatter(skill_md.read_text(encoding="utf-8"))
    body = lines[1:end]
    out: dict[str, str] = {}
    i = 0
    while i < len(body):
        match = _KEY.match(body[i])
        i += 1
        if not match:
            continue
        block = []
        while i < len(body) and (body[i][:1] in (" ", "\t") or not body[i].strip()):
            block.append(body[i])
            i += 1
        if match.group(1) in ("name", "description"):
            out[match.group(1)] = _scalar(match.group(2) or "", block)
    return out


def replace_description(skill_md: Path, description: str) -> None:
    """Rewrite the frontmatter `description` of one SKILL.md copy in place."""
    lines, end = _split_frontmatter(skill_md.read_text(encoding="utf-8"))
    out, i, replaced = lines[:1], 1, False
    while i < end:
        match = _KEY.match(lines[i])
        if match and match.group(1) == "description":
            out.append("description: " + json.dumps(description, ensure_ascii=False))
            replaced = True
            i += 1
            while i < end and (lines[i][:1] in (" ", "\t") or not lines[i].strip()):
                i += 1
            continue
        out.append(lines[i])
        i += 1
    if not replaced:
        out.append("description: " + json.dumps(description, ensure_ascii=False))
    out.extend(lines[end:])
    skill_md.write_text("\n".join(out) + "\n", encoding="utf-8")


def skill_name(skill_dir: Path) -> str:
    return read_frontmatter(skill_dir).get("name") or Path(skill_dir).resolve().name


def eval_dirname(ev: dict) -> str:
    return f"eval-{ev.get('name') or ev['id']}"


def evals_dir(skill_dir: Path) -> Path:
    skill_dir = Path(skill_dir).resolve()
    candidates = [
        Path.cwd().resolve() / "evals" / skill_dir.name,
        skill_dir.parent.parent / "evals" / skill_dir.name,
    ]
    for candidate in candidates:
        if candidate.is_dir():
            return candidate
    return candidates[0]


def load_evals(skill_dir: Path) -> list[dict]:
    path = evals_dir(skill_dir) / "evals.json"
    if not path.is_file():
        raise HarnessError(f"missing {path}")
    data = read_json(path)
    evals = data.get("evals") if isinstance(data, dict) else None
    if not isinstance(evals, list) or not evals:
        raise HarnessError(f"{path}: expected a non-empty 'evals' list")
    seen = set()
    for ev in evals:
        for key in ("id", "prompt", "expected_output"):
            if key not in ev:
                raise HarnessError(f"{path}: eval {ev.get('id', '?')} is missing '{key}'")
        dirname = eval_dirname(ev)
        if dirname in seen:
            raise HarnessError(f"{path}: duplicate eval directory name {dirname}")
        seen.add(dirname)
    return evals


def normalize_assertions(raw) -> list[dict]:
    out = []
    for index, item in enumerate(raw or [], 1):
        if isinstance(item, str):
            spec = {"text": item}
        elif isinstance(item, dict) and isinstance(item.get("text"), str):
            spec = dict(item)
        else:
            raise HarnessError(f"invalid assertion: {item!r}")
        assertion_id = spec.get("id") or f"assertion-{index}"
        if not isinstance(assertion_id, str) or not assertion_id:
            raise HarnessError(f"assertion {index}: id must be a non-empty string")
        if any(existing["id"] == assertion_id for existing in out):
            raise HarnessError(f"duplicate assertion id: {assertion_id}")
        spec["id"] = assertion_id
        out.append(spec)
    return out


def git(args: list[str], cwd: Path) -> str:
    # The agent under test reads this identity in `git log`; it must not say "eval".
    proc = subprocess.run(
        ["git", "-c", "user.name=dev", "-c", "user.email=dev@localhost",
         "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null",
         "-c", "core.fsmonitor=false", *args],
        cwd=cwd, capture_output=True, text=True, encoding="utf-8", errors="replace",
    )
    if proc.returncode != 0:
        raise HarnessError(f"git {' '.join(args)} failed in {cwd}: {proc.stderr.strip()}")
    return proc.stdout


def truncate(text: str, limit: int) -> tuple[str, bool]:
    if len(text) <= limit:
        return text, False
    return text[:limit], True


def is_within(path: Path, parent: Path) -> bool:
    try:
        Path(path).resolve().relative_to(Path(parent).resolve())
        return True
    except ValueError:
        return False


_STATS_CACHE = None


def load_stats_module():
    """Return `scripts/eval_lib/stats.py` when present in the repository, or a small
    stdlib fallback when `evaluating-skills` is installed standalone."""
    global _STATS_CACHE
    if _STATS_CACHE is not None:
        return _STATS_CACHE

    # 1. Try direct import if `scripts/` is already on sys.path.
    try:
        from eval_lib import stats as repo_stats  # type: ignore
        _STATS_CACHE = repo_stats
        return _STATS_CACHE
    except ImportError:
        pass

    # 2. Load from repo-relative `scripts/eval_lib/stats.py` if present.
    here = Path(__file__).resolve()
    if len(here.parents) >= 4:
        cand = here.parents[3] / "scripts" / "eval_lib" / "stats.py"
        if cand.is_file():
            spec = importlib.util.spec_from_file_location("_riff_eval_stats", cand)
            if spec and spec.loader:
                mod = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(mod)
                _STATS_CACHE = mod
                return _STATS_CACHE

    # 3. Minimal standalone fallback (Wilson CI + exact McNemar + wilcoxon_min_p).
    def _wilson_ci(successes: int, n: int, z: float = 1.959963984540054) -> tuple[float, float]:
        if n <= 0:
            return (0.0, 1.0)
        p = successes / n
        z2 = z * z
        denom = 1.0 + z2 / n
        center = (p + z2 / (2.0 * n)) / denom
        half = (z * math.sqrt((p * (1.0 - p) + z2 / (4.0 * n)) / n)) / denom
        return (0.0 if successes == 0 else max(0.0, center - half),
                1.0 if successes == n else min(1.0, center + half))

    def _wilson_pass_pow_k_ci(successes: int, n: int, k: int,
                              z: float = 1.959963984540054) -> tuple[float, float]:
        lo, hi = _wilson_ci(successes, n, z=z)
        return (lo ** k, hi ** k)

    def _exact_mcnemar_p(b: int, c: int) -> float:
        n = b + c
        if n <= 0:
            return 1.0
        k = min(b, c)
        log_half_n = -n * math.log(2.0)
        lgamma_n1 = math.lgamma(n + 1)
        tail = sum(math.exp(lgamma_n1 - math.lgamma(i + 1) - math.lgamma(n - i + 1) + log_half_n)
                   for i in range(k + 1))
        return min(1.0, 2.0 * tail)

    def _wilcoxon_min_p(n_tasks: int) -> float:
        return 1.0 if n_tasks <= 0 else min(1.0, 2.0 / (2 ** n_tasks))

    _stop_reasons = ("completed", "timeout", "context_limit", "turn_limit", "agent_error", "contaminated")
    _ctx_re = re.compile(
        r"maximum context length|context[_ ]length[_ ]exceeded|context window|"
        r"prompt is too long|exceeds.*context|too many tokens|max_context",
        re.IGNORECASE,
    )
    _turn_re = re.compile(
        r"max[_ ]turns?|turn[_ ]limit|maximum turns|step[_ ]limit|"
        r"max[_ ]steps|maximum iterations|iteration limit",
        re.IGNORECASE,
    )

    def _classify_stop_reason(timing: dict) -> str:
        explicit = timing.get("stop_reason")
        if isinstance(explicit, str) and explicit in _stop_reasons:
            return explicit
        if timing.get("timed_out"):
            return "timeout"
        err = timing.get("error")
        if err:
            s = str(err)
            if _ctx_re.search(s):
                return "context_limit"
            if _turn_re.search(s):
                return "turn_limit"
            return "agent_error"
        if timing.get("contaminated"):
            return "contaminated"
        return "completed"

    def _summarize_stop_reasons(reasons) -> dict[str, int]:
        out = {k: 0 for k in _stop_reasons}
        for reason in reasons:
            out[reason if reason in out else "agent_error"] += 1
        return out

    def _responsive_paired_summary(base_scores, cand_scores, *, tol: float = 1e-4) -> dict:
        import statistics as _statistics
        n = len(base_scores)
        floor_n = ceil_n = 0
        all_d, resp_d = [], []
        for b, c in zip(base_scores, cand_scores):
            bf, cf = float(b), float(c)
            d = cf - bf
            all_d.append(d)
            if bf <= tol and cf <= tol:
                floor_n += 1
            elif bf >= 1.0 - tol and cf >= 1.0 - tol:
                ceil_n += 1
            else:
                resp_d.append(d)
        r = len(resp_d)
        return {
            "total_paired": n,
            "responsive_count": r,
            "floor_tied_count": floor_n,
            "ceiling_tied_count": ceil_n,
            "responsive_ratio": round(r / n, 4) if n else None,
            "pooled_delta": round(_statistics.fmean(all_d), 4) if n else None,
            "responsive_delta": round(_statistics.fmean(resp_d), 4) if r else None,
        }

    _STATS_CACHE = SimpleNamespace(
        STOP_REASONS=_stop_reasons,
        wilson_ci=_wilson_ci,
        wilson_pass_pow_k_ci=_wilson_pass_pow_k_ci,
        exact_mcnemar_p=_exact_mcnemar_p,
        paired_bootstrap_bca=None,
        holm_bonferroni=None,
        pareto_dominance=None,
        wilcoxon_min_p=_wilcoxon_min_p,
        classify_stop_reason=_classify_stop_reason,
        summarize_stop_reasons=_summarize_stop_reasons,
        responsive_paired_summary=_responsive_paired_summary,
    )
    return _STATS_CACHE
