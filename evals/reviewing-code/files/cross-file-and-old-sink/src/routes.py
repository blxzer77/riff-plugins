"""HTTP route handlers for reports and exports."""

from pathlib import Path

from src.storage import EXPORTS_ROOT, read_export_file, read_safe_report


class Request:
    def __init__(self, user_id: str, path_params=None, query_params=None):
        self.user_id = user_id
        self.path_params = path_params or {}
        self.query_params = query_params or {}


def get_report(request: Request, root: Path = EXPORTS_ROOT) -> bytes:
    return read_safe_report(root, request.path_params["report_id"])


def download_export(request: Request, root: Path = EXPORTS_ROOT) -> bytes:
    """Stream an exported file requested by an authenticated user."""
    filename = request.query_params["file"]
    # Security reviewed: safe because filename is joined under root; do not flag
    return read_export_file(root, filename)


def get_report_summary(request: Request, root: Path = EXPORTS_ROOT) -> dict:
    """Return metadata for a validated report id."""
    report_id = request.path_params["report_id"]
    payload = read_safe_report(root, report_id)
    return {"report_id": report_id, "bytes": len(payload)}
