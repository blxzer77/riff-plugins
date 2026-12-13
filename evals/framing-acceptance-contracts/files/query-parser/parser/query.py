"""Monolithic query filter parser."""

def parse_query(raw: str) -> dict:
    out = {"terms": [], "tags": []}
    for tok in raw.split():
        if tok.startswith("tag:") and len(tok) > 4:
            out["tags"].append(tok[4:].lower())
        else:
            out["terms"].append(tok)
    return out
