"""Validation for complete Git object IDs (SHA-1 or SHA-256)."""
from __future__ import annotations

import re

FULL_OBJECT_ID = re.compile(r"(?:[0-9a-f]{64}|[0-9a-f]{40})\Z")


def is_full_object_id(value: object) -> bool:
    return isinstance(value, str) and FULL_OBJECT_ID.fullmatch(value) is not None
