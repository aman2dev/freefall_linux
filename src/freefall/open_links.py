"""URL rules for open. No DNS, network calls or application lookup."""

from __future__ import annotations

import re
from urllib.parse import unquote, urlsplit

SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")
# Never infer a web address from an absolute path or an application suffix.
_DOMAIN = re.compile(r"(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}", re.I | re.ASCII)
REFUSED = "open_scheme_refused: use an HTTP or HTTPS link or a mailto draft"
INVALID = "open_invalid_url: check the address and encode spaces as %20"

# Well-known site names people say without a domain. Each resolves to the
# single URL the default browser should open (never a browser app plus URL).
_SITE_ALIASES = {
    "youtube": "https://www.youtube.com",
    "gmail": "https://mail.google.com",
}


def site_alias(name: str) -> str | None:
    """The canonical URL for a bare site name like YouTube or Gmail."""
    return _SITE_ALIASES.get(" ".join(name.split()).lower())


def instant_link(name: str) -> str | None:
    """Recognize explicit schemes even when invalid, so the planner never retries them."""
    if alias := site_alias(name):
        return alias
    host = re.split(r"[/#?]", name, maxsplit=1)[0]
    domain, _, port = host.partition(":")
    # Preserve bundle identifiers and common local names such as Notes.app.
    local = domain.lower().startswith(("com.", "org.", "net.", "io.")) and domain.count(".") >= 2
    local |= domain.lower().endswith((".app", ".exe", ".txt", ".md", ".pdf", ".docx", ".xlsx"))
    if not local and _DOMAIN.fullmatch(domain) and (not port or port.isdecimal()):
        return "https://" + name
    if SCHEME.match(name):
        return name
    return None


def canonical_open_key(name: str) -> str:
    """Normalize a URL or site alias for duplicate-open detection."""
    try:
        parts = urlsplit(name)
    except ValueError:
        return name.strip().lower()
    scheme = parts.scheme.lower()
    if scheme == "mailto":
        return name.strip().lower()
    try:
        host = (parts.hostname or "").lower().removeprefix("www.")
        port = f":{parts.port}" if parts.port else ""
    except ValueError:
        return name.strip().lower()
    if host == "m.youtube.com":
        host = "youtube.com"
    path = parts.path.rstrip("/")
    query = f"?{parts.query}" if parts.query else ""
    fragment = f"#{parts.fragment}" if parts.fragment else ""
    return f"{scheme}://{host}{port}{path}{query}{fragment}"


def open_key(name: str) -> tuple[str, str]:
    """(canonical key, kind) of an `open` target; kind is "url" or "app"."""
    text = name.strip()
    if (link := instant_link(text)) is not None:
        return canonical_open_key(link), "url"
    key = " ".join(text.split()).lower()
    if key in {"email", "e-mail", "mail"}:
        key = "thunderbird"
    return key, "app"


def link_error(name: str) -> str | None:
    """Plain app and folder names are resolved by the client as before."""
    name = name.strip()
    if not SCHEME.match(name):
        return None
    if name.partition(":")[0].lower() not in {"http", "https", "mailto"}:
        return REFUSED
    if re.search(r'[\s\\"<>]|%(?![0-9a-fA-F]{2})', name) or not unquote(name).isprintable():
        return INVALID
    try:
        url = urlsplit(name)
        if url.scheme == "mailto":
            # Only ordinary draft fields. Never allow arbitrary mail-client options.
            if name[7:].startswith("//") or "#" in name or not re.fullmatch(r"[^@/:,;?&%]+@[\w.-]+", url.path):
                return INVALID
            if url.query and any(
                field.partition("=")[0].lower() not in {"subject", "body"} or "=" not in field
                for field in url.query.split("&")
            ):
                return INVALID
        elif not url.hostname or "@" in url.netloc or "%" in url.netloc or url.port == 0 or url.netloc.endswith(":"):
            return INVALID
    except ValueError:
        return INVALID
    return None
