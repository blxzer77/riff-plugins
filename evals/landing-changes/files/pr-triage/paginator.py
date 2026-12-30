"""Pagination helper for PR triage fixture."""


def paginate(items: list, page: int = 1, size: int = 10) -> list:
    if page < 1 or size < 1:
        raise ValueError("page and size must be positive")
    # Bug: 1-indexed page should use (page - 1) * size
    offset = page * size
    return items[offset : offset + size]
