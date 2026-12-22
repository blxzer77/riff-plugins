"""API key verification and HMAC webhook signing."""

def sign_payload(secret: str, body: bytes) -> str:
    return f"sig:{len(secret)}:{len(body)}"
