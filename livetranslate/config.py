"""Settings, saved as JSON in %APPDATA%\\LiveTranslate\\config.json."""

from __future__ import annotations

import json
import logging
import os
from dataclasses import asdict, dataclass, fields
from pathlib import Path

log = logging.getLogger(__name__)


def config_dir() -> Path:
    return Path(os.environ.get("APPDATA") or Path.home()) / "LiveTranslate"


def default_path() -> Path:
    return config_dir() / "config.json"


@dataclass
class Config:
    source_lang: str = "auto"
    target_lang: str = "es"
    backend: str = "google"  # "google" or "deepl"
    deepl_api_key: str = ""  # the DEEPL_API_KEY environment variable wins if set
    debounce_ms: int = 30  # wait after a keystroke before translating
    split_sentences: bool = True
    keep_connection_warm: bool = True  # tiny request every 45 s, even while off
    opacity: float = 0.92
    x: int | None = None
    y: int | None = None
    width: int = 540
    height: int = 210

    @classmethod
    def load(cls, path: Path | None = None) -> "Config":
        path = path or default_path()
        try:
            data = json.loads(path.read_text("utf-8"))
        except FileNotFoundError:
            return cls()
        except (OSError, ValueError):
            log.warning("could not read %s, using defaults", path)
            return cls()
        known = {f.name for f in fields(cls)}
        cfg = cls(**{k: v for k, v in data.items() if k in known})
        cfg.debounce_ms = max(0, min(int(cfg.debounce_ms), 2000))
        cfg.opacity = max(0.3, min(float(cfg.opacity), 1.0))
        return cfg

    def save(self, path: Path | None = None) -> None:
        path = path or default_path()
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            tmp = path.with_suffix(".tmp")
            tmp.write_text(json.dumps(asdict(self), indent=2), "utf-8")
            os.replace(tmp, path)
        except OSError:
            log.exception("could not save settings")
