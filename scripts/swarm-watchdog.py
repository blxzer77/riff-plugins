#!/usr/bin/env python3
"""Deterministic, zero-token swarm stall watchdog.

Inspects a swarm board JSON snapshot (`--board-json`) or board directory
(`--board-dir`) without invoking any LLM, determines whether the swarm is truly
stalled, identifies the member who can unstick it (`@coordinator` or a specific
idle `@worker`), and deduplicates alerts per `head_seq` via `--state-file`.

Exit codes:
  0  Healthy or noop (including deduplicated alerts on the same `head_seq`)
  2  Stall detected and nudge emitted
  1  Usage, I/O, or JSON parse error
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

DEFAULT_STALL_SECONDS = 300

ACTIVE_MEMBER_STATES = frozenset({"working", "running", "busy", "active"})
KILLED_MEMBER_STATES = frozenset({"killed", "dead", "removed", "exited"})
DONE_SWARM_STATES = frozenset({"done", "completed", "finished", "closed"})

# Matches `[done]` at the start of a message (optionally after leading @mentions),
# so a task brief instructing a worker to "post `@coordinator [done]` later" is NOT
# mistaken for a completed `[done]` post.
LEADING_DONE_RE = re.compile(
    r"^\s*(?:@[A-Za-z0-9][A-Za-z0-9_-]*[:,]?\s*)*\[done\](?:$|\s|[.,:;!?)])",
    re.IGNORECASE,
)

# Matches swarm @mentions while ignoring email addresses (foo@bar.com) and npm scopes (@scope/pkg).
MENTION_RE = re.compile(
    r"(?<![A-Za-z0-9._%+-])@([A-Za-z0-9][A-Za-z0-9_-]{0,63})(?![A-Za-z0-9_-]|/)"
)

BOARD_DIR_MESSAGE_FILES = (
    "messages.jsonl",
    "board.jsonl",
    "feed.jsonl",
    "messages.json",
    "board.json",
    "feed.json",
)
BOARD_DIR_ROSTER_FILES = (
    "roster.json",
    "status.json",
    "members.json",
    "state.json",
)


class WatchdogError(Exception):
    """Raised on invalid CLI usage, unreadable board files, or malformed JSON."""


class _WatchdogArgumentParser(argparse.ArgumentParser):
    """ArgumentParser that exits with code 1 (usage/IO error) instead of 2 (stall)."""

    def error(self, message: str) -> None:
        self.print_usage(sys.stderr)
        self.exit(1, f"{self.prog}: error: {message}\n")


def parse_timestamp(value: Any) -> float | None:
    """Parse an epoch-seconds, epoch-milliseconds, or ISO-8601 timestamp into UTC seconds."""
    if value is None or isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        num = float(value)
        if num < 0:
            return None
        # Heuristic: values >= 1e11 are JavaScript epoch milliseconds.
        if num >= 1e11:
            return num / 1000.0
        return num
    if isinstance(value, str):
        raw = value.strip()
        if not raw:
            return None
        try:
            num = float(raw)
        except ValueError:
            pass
        else:
            if num < 0:
                return None
            return num / 1000.0 if num >= 1e11 else num
        iso = raw[:-1] + "+00:00" if raw.endswith(("Z", "z")) else raw
        try:
            dt = datetime.fromisoformat(iso)
        except ValueError:
            return None
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        return dt.timestamp()
    return None


def _extract_ts(mapping: dict[str, Any]) -> float | None:
    for key in (
        "ts",
        "timestamp",
        "created_at",
        "createdAt",
        "updated_at",
        "updatedAt",
        "time",
        "last_activity_ts",
        "lastActivityTs",
        "last_post_ts",
        "lastPostTs",
    ):
        if key in mapping:
            parsed = parse_timestamp(mapping[key])
            if parsed is not None:
                return parsed
    return None


def _clean_name(raw: Any) -> str:
    if not isinstance(raw, str):
        return ""
    name = raw.strip()
    if name.startswith("@"):
        name = name[1:].strip()
    return name


def _normalize_roster(raw_roster: Any) -> dict[str, dict[str, Any]]:
    """Normalize list- or dict-shaped roster payloads into `{lower_name: member_info}`."""
    roster: dict[str, dict[str, Any]] = {}
    if raw_roster is None:
        return roster

    if isinstance(raw_roster, dict):
        # Unwrap nested `{"roster": ...}` / `{"members": ...}` containers when present.
        for container_key in ("roster", "members", "agents", "workers"):
            if container_key in raw_roster and isinstance(raw_roster[container_key], (list, dict)):
                return _normalize_roster(raw_roster[container_key])
        for key, val in raw_roster.items():
            name = _clean_name(key)
            if not name:
                continue
            if isinstance(val, str):
                state = val.strip().lower()
                ts = None
            elif isinstance(val, dict):
                state = str(val.get("state") or val.get("status") or "waiting").strip().lower()
                ts = _extract_ts(val)
            else:
                continue
            roster[name.lower()] = {"name": name, "state": state, "ts": ts}
        return roster

    if isinstance(raw_roster, list):
        for item in raw_roster:
            if not isinstance(item, dict):
                continue
            name = _clean_name(item.get("name") or item.get("id") or item.get("agent") or item.get("member"))
            if not name:
                continue
            state = str(item.get("state") or item.get("status") or "waiting").strip().lower()
            roster[name.lower()] = {"name": name, "state": state, "ts": _extract_ts(item)}
        return roster

    raise WatchdogError("roster must be a JSON object or array")


def _normalize_messages(raw_messages: Any) -> list[dict[str, Any]]:
    if raw_messages is None:
        return []
    if not isinstance(raw_messages, list):
        raise WatchdogError("messages must be a JSON array")

    normalized: list[dict[str, Any]] = []
    for idx, item in enumerate(raw_messages, start=1):
        if not isinstance(item, dict):
            raise WatchdogError(f"message #{idx} must be a JSON object")
        raw_seq = item.get("seq", item.get("sequence", item.get("id", idx)))
        try:
            seq = int(raw_seq)
        except (TypeError, ValueError) as exc:
            raise WatchdogError(f"message #{idx} has invalid seq {raw_seq!r}") from exc
        sender = _clean_name(
            item.get("sender") or item.get("author") or item.get("from") or item.get("agent") or ""
        )
        raw_text = item.get("text")
        if raw_text is None:
            raw_text = item.get("body", item.get("content", item.get("message", "")))
        text = str(raw_text) if raw_text is not None else ""
        normalized.append(
            {
                "seq": seq,
                "sender": sender,
                "text": text,
                "ts": _extract_ts(item),
                "_order": idx,
            }
        )
    normalized.sort(key=lambda m: (m["seq"], m["_order"]))
    return normalized


def _read_json_file(path: Path) -> Any:
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise WatchdogError(f"cannot read {path}: {exc}") from exc
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise WatchdogError(f"invalid JSON in {path}: {exc}") from exc


def _read_jsonl_file(path: Path) -> list[Any]:
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError as exc:
        raise WatchdogError(f"cannot read {path}: {exc}") from exc
    items: list[Any] = []
    for lineno, line in enumerate(lines, start=1):
        stripped = line.strip()
        if not stripped:
            continue
        try:
            items.append(json.loads(stripped))
        except json.JSONDecodeError as exc:
            raise WatchdogError(f"invalid JSONL in {path}:{lineno}: {exc}") from exc
    return items


def load_board_from_json(path: Path) -> dict[str, Any]:
    """Load a normalized board state dict from a single JSON file."""
    data = _read_json_file(path)
    if not isinstance(data, dict):
        raise WatchdogError(f"{path}: top-level JSON must be an object")
    mtime = path.stat().st_mtime
    return normalize_board_payload(data, fallback_ts=mtime)


def load_board_from_dir(board_dir: Path) -> dict[str, Any]:
    """Load a normalized board state dict from a directory of JSONL/JSON files."""
    if not board_dir.is_dir():
        raise WatchdogError(f"board directory not found: {board_dir}")

    msg_file: Path | None = None
    for name in BOARD_DIR_MESSAGE_FILES:
        candidate = board_dir / name
        if candidate.is_file():
            msg_file = candidate
            break

    roster_file: Path | None = None
    for name in BOARD_DIR_ROSTER_FILES:
        candidate = board_dir / name
        if candidate.is_file():
            roster_file = candidate
            break

    if msg_file is None and roster_file is None:
        raise WatchdogError(
            f"no board messages or roster JSON found in {board_dir} "
            f"(expected one of {', '.join(BOARD_DIR_MESSAGE_FILES)} / {', '.join(BOARD_DIR_ROSTER_FILES)})"
        )

    combined: dict[str, Any] = {}
    mtimes: list[float] = []

    if msg_file is not None:
        mtimes.append(msg_file.stat().st_mtime)
        if msg_file.suffix == ".jsonl":
            combined["messages"] = _read_jsonl_file(msg_file)
        else:
            parsed = _read_json_file(msg_file)
            if isinstance(parsed, list):
                combined["messages"] = parsed
            elif isinstance(parsed, dict):
                combined.update(parsed)
            else:
                raise WatchdogError(f"{msg_file}: expected JSON array or object")

    if roster_file is not None:
        mtimes.append(roster_file.stat().st_mtime)
        parsed_roster = _read_json_file(roster_file)
        if isinstance(parsed_roster, dict):
            # Preserve swarm-level metadata like completed/status/last_activity_ts if present.
            for meta_key in ("completed", "done", "status", "last_activity_ts", "lastActivityTs", "updated_at"):
                if meta_key in parsed_roster and meta_key not in combined:
                    combined[meta_key] = parsed_roster[meta_key]
            if any(k in parsed_roster for k in ("roster", "members", "agents", "workers")):
                combined["roster"] = parsed_roster
            else:
                # Filter out non-member metadata keys when roster_file is a flat `{name: state}` map.
                member_map = {
                    k: v
                    for k, v in parsed_roster.items()
                    if k not in ("completed", "done", "last_activity_ts", "lastActivityTs", "updated_at", "head_seq")
                }
                combined["roster"] = member_map
        elif isinstance(parsed_roster, list):
            combined["roster"] = parsed_roster
        else:
            raise WatchdogError(f"{roster_file}: expected JSON object or array")

    return normalize_board_payload(combined, fallback_ts=max(mtimes) if mtimes else None)


def normalize_board_payload(data: dict[str, Any], *, fallback_ts: float | None = None) -> dict[str, Any]:
    raw_messages = None
    for key in ("messages", "board", "posts", "events"):
        if key in data and data[key] is not None:
            raw_messages = data[key]
            break

    raw_roster = None
    for key in ("roster", "members", "agents", "workers"):
        if key in data and data[key] is not None:
            raw_roster = data[key]
            break
    if raw_roster is None and isinstance(data.get("status"), (dict, list)):
        raw_roster = data["status"]

    messages = _normalize_messages(raw_messages)
    roster = _normalize_roster(raw_roster)

    swarm_status = data.get("status") if isinstance(data.get("status"), str) else ""
    completed = bool(
        data.get("completed") is True
        or data.get("done") is True
        or swarm_status.strip().lower() in DONE_SWARM_STATES
    )

    timestamps: list[float] = []
    top_ts = _extract_ts(data)
    if top_ts is not None:
        timestamps.append(top_ts)
    for msg in messages:
        if msg["ts"] is not None:
            timestamps.append(msg["ts"])
    for member in roster.values():
        if member["ts"] is not None:
            timestamps.append(member["ts"])

    last_activity_ts = max(timestamps) if timestamps else fallback_ts
    head_seq = messages[-1]["seq"] if messages else int(data.get("head_seq") or data.get("headSeq") or 0)

    return {
        "messages": messages,
        "roster": roster,
        "completed": completed,
        "head_seq": head_seq,
        "last_activity_ts": last_activity_ts,
    }


def is_done_message(text: str) -> bool:
    """Return True when a board message opens with a `[done]` completion tag."""
    return bool(LEADING_DONE_RE.search(text or ""))


def extract_mentions(text: str) -> list[str]:
    """Return ordered unique `@mention` names (without leading `@`) from message text."""
    seen: set[str] = set()
    ordered: list[str] = []
    for match in MENTION_RE.finditer(text or ""):
        raw = match.group(1)
        key = raw.lower()
        if key not in seen:
            seen.add(key)
            ordered.append(raw)
    return ordered


def choose_nudge_target(last_msg: dict[str, Any] | None, roster: dict[str, dict[str, Any]]) -> tuple[str, str]:
    """Identify the single member who can unstick a stalled swarm.

    Returns `(target, detail_reason)`:
      - `@<worker>` when the last post directly `@mentioned` a live idle worker
        (ignoring `@all`, self-mentions, `killed` members, and non-roster names).
      - `@coordinator` when all workers are waiting/stopped with no unanswered
        worker mention, when `@coordinator` was addressed (e.g. blocker/handoff),
        or when a mentioned worker is no longer live.
    """
    if last_msg is None:
        return "@coordinator", "no unanswered worker @mention; coordinator can unstick"

    sender_key = str(last_msg.get("sender") or "").strip().lower()
    mentions = extract_mentions(str(last_msg.get("text") or ""))

    for raw_mention in mentions:
        key = raw_mention.lower()
        if key == "all" or (sender_key and key == sender_key):
            continue
        if key == "coordinator":
            return "@coordinator", "last post addressed @coordinator and went unanswered"
        if roster:
            member = roster.get(key)
            if member is None:
                continue
            if member["state"] in KILLED_MEMBER_STATES:
                continue
            return f"@{member['name']}", f"unanswered @mention to @{member['name']}"
        return f"@{raw_mention}", f"unanswered @mention to @{raw_mention}"

    return "@coordinator", "all workers idle with no unanswered worker @mention; coordinator can unstick"


def load_dedup_state(state_file: Path | None) -> dict[str, Any]:
    if state_file is None or not state_file.is_file():
        return {}
    try:
        parsed = json.loads(state_file.read_text(encoding="utf-8"))
        return parsed if isinstance(parsed, dict) else {}
    except (OSError, json.JSONDecodeError):
        return {}


def save_dedup_state(state_file: Path, payload: dict[str, Any]) -> None:
    try:
        state_file.parent.mkdir(parents=True, exist_ok=True)
        fd, tmp_name = tempfile.mkstemp(prefix=".swarm-watchdog-", suffix=".tmp", dir=str(state_file.parent))
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(json.dumps(payload, indent=2, sort_keys=True) + "\n")
            os.replace(tmp_name, state_file)
        except Exception:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass
            raise
    except OSError as exc:
        raise WatchdogError(f"cannot write state file {state_file}: {exc}") from exc


def evaluate_swarm_board(
    board: dict[str, Any],
    *,
    now_ts: float,
    stall_seconds: float = DEFAULT_STALL_SECONDS,
    last_nudged_seq: int | None = None,
) -> dict[str, Any]:
    """Deterministically evaluate a normalized swarm board for true stalls."""
    messages: list[dict[str, Any]] = board.get("messages") or []
    roster: dict[str, dict[str, Any]] = board.get("roster") or {}
    head_seq = int(board.get("head_seq") or 0)
    last_activity_ts = board.get("last_activity_ts")
    idle_seconds = int(max(0.0, now_ts - float(last_activity_ts))) if last_activity_ts is not None else 0

    active_members = sorted(
        m["name"] for m in roster.values() if str(m.get("state") or "").lower() in ACTIVE_MEMBER_STATES
    )
    if active_members:
        return {
            "stalled": False,
            "action": "noop",
            "target": None,
            "head_seq": head_seq,
            "idle_seconds": idle_seconds,
            "deduplicated": False,
            "reason": f"active working member(s): {', '.join(active_members)}",
        }

    if board.get("completed") is True:
        return {
            "stalled": False,
            "action": "noop",
            "target": None,
            "head_seq": head_seq,
            "idle_seconds": idle_seconds,
            "deduplicated": False,
            "reason": "swarm marked completed",
        }

    if not messages:
        return {
            "stalled": False,
            "action": "noop",
            "target": None,
            "head_seq": head_seq,
            "idle_seconds": idle_seconds,
            "deduplicated": False,
            "reason": "empty board (no messages)",
        }

    last_msg = messages[-1]
    if is_done_message(last_msg.get("text", "")):
        return {
            "stalled": False,
            "action": "noop",
            "target": None,
            "head_seq": head_seq,
            "idle_seconds": idle_seconds,
            "deduplicated": False,
            "reason": f"last board message #{head_seq} is marked [done]",
        }

    if last_activity_ts is None:
        return {
            "stalled": False,
            "action": "noop",
            "target": None,
            "head_seq": head_seq,
            "idle_seconds": 0,
            "deduplicated": False,
            "reason": "no activity timestamp available",
        }

    elapsed = max(0.0, now_ts - float(last_activity_ts))
    if elapsed < stall_seconds:
        return {
            "stalled": False,
            "action": "noop",
            "target": None,
            "head_seq": head_seq,
            "idle_seconds": idle_seconds,
            "deduplicated": False,
            "reason": f"idle {idle_seconds}s below stall threshold {int(stall_seconds)}s",
        }

    target, target_detail = choose_nudge_target(last_msg, roster)

    if last_nudged_seq is not None and last_nudged_seq == head_seq:
        return {
            "stalled": True,
            "action": "noop",
            "target": target,
            "head_seq": head_seq,
            "idle_seconds": idle_seconds,
            "deduplicated": True,
            "reason": f"already nudged {target} for seq #{head_seq} (deduplicated)",
        }

    return {
        "stalled": True,
        "action": "nudge",
        "target": target,
        "head_seq": head_seq,
        "idle_seconds": idle_seconds,
        "deduplicated": False,
        "reason": f"stalled {idle_seconds}s at seq #{head_seq} ({target_detail})",
    }


def _build_parser() -> argparse.ArgumentParser:
    parser = _WatchdogArgumentParser(
        prog="swarm-watchdog.py",
        description="Deterministic, zero-token swarm stall watchdog.",
    )
    src = parser.add_mutually_exclusive_group(required=True)
    src.add_argument("--board-json", type=Path, help="path to combined board JSON (messages + roster)")
    src.add_argument("--board-dir", type=Path, help="path to directory containing board JSONL/JSON + roster JSON")
    parser.add_argument(
        "--stall-seconds",
        type=float,
        default=DEFAULT_STALL_SECONDS,
        help=f"idle threshold in seconds before alerting (default: {DEFAULT_STALL_SECONDS})",
    )
    parser.add_argument(
        "--state-file",
        type=Path,
        help="path to lightweight JSON state file for per-head_seq deduplication",
    )
    parser.add_argument(
        "--now",
        help="override current UTC timestamp (Unix epoch seconds or ISO-8601) for deterministic runs",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="evaluate without updating --state-file",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="emit structured JSON result to stdout",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)

    if args.stall_seconds < 0:
        print("swarm-watchdog.py: error: --stall-seconds must be >= 0", file=sys.stderr)
        return 1

    if args.now is not None:
        now_ts = parse_timestamp(args.now)
        if now_ts is None:
            print(f"swarm-watchdog.py: error: invalid --now timestamp: {args.now!r}", file=sys.stderr)
            return 1
    else:
        now_ts = time.time()

    try:
        if args.board_json is not None:
            board = load_board_from_json(args.board_json)
        else:
            board = load_board_from_dir(args.board_dir)

        state = load_dedup_state(args.state_file)
        raw_last_nudged = state.get("last_nudged_seq")
        last_nudged_seq = int(raw_last_nudged) if isinstance(raw_last_nudged, int) and not isinstance(raw_last_nudged, bool) else None

        result = evaluate_swarm_board(
            board,
            now_ts=now_ts,
            stall_seconds=args.stall_seconds,
            last_nudged_seq=last_nudged_seq,
        )

        if result["action"] == "nudge" and args.state_file is not None and not args.dry_run:
            save_dedup_state(
                args.state_file,
                {
                    "last_nudged_seq": result["head_seq"],
                    "last_nudged_target": result["target"],
                    "last_nudged_at": int(now_ts),
                    "reason": result["reason"],
                },
            )
    except WatchdogError as exc:
        print(f"swarm-watchdog.py: error: {exc}", file=sys.stderr)
        return 1

    if args.as_json:
        print(json.dumps(result, ensure_ascii=False))
    else:
        if result["action"] == "nudge":
            print(f"[nudge] {result['target']} — {result['reason']}")
        else:
            print(f"[noop] seq #{result['head_seq']} (idle {result['idle_seconds']}s): {result['reason']}")

    return 2 if result["action"] == "nudge" else 0


if __name__ == "__main__":
    raise SystemExit(main())
