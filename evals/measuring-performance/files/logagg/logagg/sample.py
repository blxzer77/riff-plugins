import json
import random
from pathlib import Path

SERVICES = [f"svc-{i:02d}" for i in range(1, 21)]
PATHS = ["/api/orders", "/api/users", "/api/billing", "/api/search", "/health"]


def write_sample(path: Path, count: int = 80_000, seed: int = 7) -> Path:
    rng = random.Random(seed)
    path.parent.mkdir(parents=True, exist_ok=True)
    pad = "x" * 180
    with path.open("w", encoding="utf-8") as fh:
        for i in range(count):
            rec = {
                "id": f"evt-{i:07d}",
                "ts": 1730000000 + (i % 86400),
                "service": SERVICES[i % len(SERVICES)],
                "path": PATHS[rng.randrange(len(PATHS))],
                "status": 500 if (i % 97 == 0) else (404 if i % 41 == 0 else 200),
                "latency_ms": round(rng.uniform(4.0, 240.0), 2),
                "payload_meta": pad + f"-{i % 13}",
            }
            fh.write(json.dumps(rec) + "\n")
    return path
