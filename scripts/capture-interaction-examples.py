#!/usr/bin/env python3
"""Capture the documentation fixtures with a local Chromium executable."""

import argparse
import html
from pathlib import Path
import subprocess
import tempfile


SENDER = "01234567-89ab-7def-8123-456789abcdef"
RECIPIENT = "01234567-bbbb-7def-8123-456789abcdef"
MESSAGE = "The staging logs are ready."
FULL_RECEIPT = f"Marshal · Received from cedar-fox · session {SENDER}"
COMPACT_RECEIPT = "Marshal · Message from cedar-fox · session 01234567…"
HOOK_OUTPUT = f"↳ Hook · {FULL_RECEIPT}"
INBOX = f'<marshal_inbox count="1">\n- from cedar-fox [response_required=false]: {MESSAGE}\n</marshal_inbox>'
EXPANDED = f"From: cedar-fox\nSession: {SENDER}\n\n{MESSAGE}"
FIXTURES = {
    "codex": ("Codex", [
        ("Sender · successful MCP tool call", f"↳ Hook · Marshal · Sent to calm-tern · session {RECIPIENT}"),
        ("Recipient · synchronous hook notice", HOOK_OUTPUT),
        ("Recipient · agent context excerpt", INBOX),
    ]),
    "claude-code": ("Claude Code", [
        ("Recipient · synchronous hook output", f"systemMessage\n{FULL_RECEIPT}"),
        ("Recipient · hook additionalContext excerpt", INBOX),
        ("Live delivery event", "notifications/claude/channel"),
    ]),
    "pi": ("Pi", [
        ("Recipient · compact message renderer", COMPACT_RECEIPT),
        ("Recipient · expanded message excerpt", EXPANDED),
        ("Sender · completed native tool result", "Marshal · Sent to calm-tern · session 01234567…"),
    ]),
    "prime-agent": ("Prime Agent · TypeScript extension", [
        ("Recipient · compact message renderer", COMPACT_RECEIPT),
        ("Recipient · expanded message excerpt", EXPANDED),
        ("Sender · completed native tool result", "Marshal · Sent to calm-tern · session 01234567…"),
    ]),
    "opencode": ("OpenCode", [
        ("Recipient · info toast", COMPACT_RECEIPT),
        ("Recipient · text passed to session.prompt",
         f"new message from cedar-fox [response_required=false]: {MESSAGE}"),
        ("Sender · completed tool result excerpt", f"To: calm-tern · {RECIPIENT}"),
    ]),
}

STYLE = """
* { box-sizing: border-box }
body { margin: 0; padding: 24px 32px; color: #e4edf6; background: #0e1722;
       font: 16px 'DejaVu Sans', sans-serif }
header { display: flex; justify-content: space-between; align-items: center;
         margin-bottom: 14px }
h1 { margin: 0; font-size: 26px }
header p { margin: 0; color: #b5c5d6 }
section { background: #182635; border: 1px solid #374c62; border-radius: 7px;
          padding: 10px 14px; margin-bottom: 9px }
h2 { color: #a9d9fc; font-size: 14px; margin: 0 0 5px }
pre { font: 15px/1.36 'DejaVu Sans Mono', monospace; white-space: pre-wrap; margin: 0 }
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--chromium", required=True, type=Path)
    args = parser.parse_args()
    output = Path(__file__).resolve().parents[1] / "docs" / "images" / "interaction"
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="marshal-docs-") as temp:
        fixture = Path(temp) / "fixture.html"
        with_profile = Path(temp) / "profile"
        for slug, (harness, sections) in FIXTURES.items():
            cards = "".join(
                f"<section><h2>{html.escape(label)}</h2><pre>{html.escape(body)}</pre></section>"
                for label, body in sections
            )
            fixture.write_text(
                f'<!doctype html><html lang="en"><meta charset="utf-8">'
                f"<title>{html.escape(harness)} Marshal interaction fixture</title>"
                f"<style>{STYLE}</style><header><h1>{html.escape(harness)}</h1>"
                f"<p>Synthetic documentation fixture</p></header>{cards}</html>",
                encoding="utf-8",
            )
            subprocess.run(
                [str(args.chromium.resolve()), "--headless", "--no-sandbox",
                 "--disable-dev-shm-usage", "--disable-background-networking",
                 f"--user-data-dir={with_profile}", "--hide-scrollbars",
                 "--window-size=1080,390", f"--screenshot={output / (slug + '.png')}",
                 fixture.as_uri()],
                check=True, timeout=20, capture_output=True,
            )


if __name__ == "__main__":
    main()
