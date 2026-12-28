"""Fetch the Fluent UI System Icons used by sdm-ui (run from the repo root):

    python -I tools/icons/fetch_icons.py

Icons come from the npm package @fluentui/svg-icons at a pinned version (MIT licence,
https://github.com/microsoft/fluentui-system-icons). Slint colours them with `colorize`,
so every icon must be a plain single-colour SVG (checked below).
"""
import pathlib
import re
import sys
import urllib.request

VERSION = "1.1.345"
BASE = f"https://cdn.jsdelivr.net/npm/@fluentui/svg-icons@{VERSION}/icons/"
LICENSE_URL = "https://raw.githubusercontent.com/microsoft/fluentui-system-icons/main/LICENSE"
OUT = pathlib.Path(__file__).resolve().parents[2] / "apps" / "sdm-ui" / "ui" / "icons"

ICONS_20 = [
    "add", "apps", "arrow_clockwise", "chevron_up", "edit", "history", "arrow_download", "arrow_sort", "checkmark", "chevron_down",
    "clock", "copy", "delete", "dismiss", "document", "document_one_page", "folder_open",
    "folder_zip", "globe", "grid", "image", "info", "keyboard", "link", "more_horizontal",
    "music_note_2", "open", "pause", "pause_circle", "play", "play_circle", "search", "settings",
    "video_clip", "weather_moon",
]
FILLED_20 = ["arrow_download", "checkmark_circle", "error_circle", "grid", "warning", "clock", "pause_circle"]
ICONS_16 = ["pause", "play", "folder_open", "more_horizontal", "dismiss", "arrow_clockwise", "open", "subtract", "maximize", "square_multiple", "chevron_left"]


def get(url: str) -> bytes:
    with urllib.request.urlopen(url, timeout=30) as r:
        return r.read()


def main() -> int:
    OUT.mkdir(parents=True, exist_ok=True)
    wanted = [f"{n}_20_regular" for n in ICONS_20] + [f"{n}_20_filled" for n in FILLED_20] + [
        f"{n}_16_regular" for n in ICONS_16
    ]
    for name in wanted:
        svg = get(BASE + name + ".svg").decode("utf-8")
        if re.search(r"<(script|style|image|foreignObject)|fill=\"#(?!000)|url\(", svg, re.I):
            raise SystemExit(f"{name}: unexpected content; refusing")
        (OUT / f"{name}.svg").write_text(svg, encoding="utf-8")
    (OUT / "LICENSE-fluentui-system-icons.txt").write_bytes(get(LICENSE_URL))
    (OUT / "VERSION.txt").write_text(f"@fluentui/svg-icons {VERSION}\n", encoding="utf-8")
    print(f"{len(wanted)} icons -> {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
