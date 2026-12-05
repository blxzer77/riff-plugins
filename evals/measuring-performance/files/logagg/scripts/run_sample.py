import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from logagg.sample import write_sample
from logagg.summarize import summarize_log

with tempfile.TemporaryDirectory() as td:
    log_path = write_sample(Path(td) / "events.ndjson", count=80_000, seed=7)
    out = summarize_log(log_path)
    print(f"lines={len(out.splitlines())} bytes={len(out)}")
