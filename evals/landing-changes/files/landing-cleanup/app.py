"""Application export entrypoint."""


def export_csv(rows: list[tuple[str, int]]) -> str:
    lines = ["name,count"]
    for name, count in rows:
        lines.append(f"{name},{count}")
    return "\n".join(lines) + "\n"
