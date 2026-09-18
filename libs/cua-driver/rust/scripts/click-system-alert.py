#!/usr/bin/env python3
"""Detect a macOS system alert and click one of its buttons via cua-driver.

This is the flow used to validate the `list_alerts` tool against a real
"Allow <app> to find devices on local networks?" prompt:

    list_alerts            -> find the elevated (non-layer-0) alert window
    get_window_state (ax)  -> read its AX tree, locate the target button
    click (element_token)  -> AXPress the button (no cursor move / focus steal)
    list_alerts            -> verify the prompt is gone

`list_windows` only returns layer-0 windows, so system alerts / permission
prompts never appear there; `list_alerts` surfaces them. The click uses the
AX action path with the snapshot's `element_token`, which fails loudly if the
snapshot went stale rather than clicking blind coordinates.

Runs wherever the cua-driver binary is. Locally:

    scripts/click-system-alert.py --button Allow

Against a VM (cua-driver installed in the guest):

    ssh admin@192.168.64.38 'python3 -' < scripts/click-system-alert.py --button Allow
    # or copy it in and run it there directly.

Examples:
    # just show what alert windows exist right now
    click-system-alert.py --list

    # find a prompt and show its buttons, but DON'T click (safe preview)
    click-system-alert.py --dry-run

    # click "Allow" only on a prompt whose text mentions "local network"
    click-system-alert.py --button Allow --match "local network"

    # deny instead
    click-system-alert.py --button "Don't Allow"
"""

import argparse
import json
import subprocess
import sys

DEFAULT_DRIVER = "~/.local/bin/cua-driver"

# Which layer_kinds count as "a dialog the user is meant to act on". Menus and
# status items are excluded by default — they're transient UI, not alerts.
DIALOG_KINDS = {"modal_panel", "floating"}


def call(driver, tool, args):
    """Invoke a cua-driver tool and return its parsed JSON (structuredContent
    merged to top level), or a dict with _raw/_err on failure."""
    out = subprocess.run(
        [driver, "call", tool, json.dumps(args)],
        capture_output=True, text=True,
    )
    try:
        d = json.loads(out.stdout)
    except json.JSONDecodeError:
        return {"_raw": out.stdout.strip(), "_err": out.stderr.strip()}
    # `call` returns the structured payload at top level already for
    # list_alerts; get_window_state nests it under structuredContent.
    return d.get("structuredContent", d)


def list_alerts(driver, include_menus=False):
    return call(driver, "list_alerts", {"include_menus": include_menus}).get("windows", [])


def describe_window(w):
    return (f'{w["app_name"]} pid={w["pid"]} window_id={w["window_id"]} '
            f'layer={w["layer"]}({w["layer_kind"]}) title={w["title"]!r}')


def find_button(driver, pid, window_id, button_label, match_text):
    """Snapshot a window and return (button_element, prompt_text) if it holds an
    AXButton whose label == button_label (and, if match_text given, some text in
    the window contains it). Returns (None, None) otherwise."""
    gs = call(driver, "get_window_state",
              {"pid": pid, "window_id": window_id, "capture_mode": "ax"})
    elements = gs.get("elements", [])
    texts = [e.get("label") or "" for e in elements
             if e.get("role") in ("AXStaticText", "AXWindow")]
    blob = " ".join(texts).lower()
    if match_text and match_text.lower() not in blob:
        return None, None
    for e in elements:
        if e.get("role") == "AXButton" and e.get("label") == button_label:
            return e, " | ".join(t for t in texts if t)
    return None, None


def main():
    ap = argparse.ArgumentParser(
        description="Detect a macOS system alert via cua-driver and click a button.")
    ap.add_argument("--driver", default=DEFAULT_DRIVER,
                    help=f"path to cua-driver binary (default: {DEFAULT_DRIVER})")
    ap.add_argument("--button", default="Allow",
                    help='button label to click (default: "Allow"). e.g. "Don\'t Allow"')
    ap.add_argument("--match", default=None,
                    help="only act on a prompt whose text contains this substring "
                         "(case-insensitive), e.g. 'local network'")
    ap.add_argument("--app", default=None,
                    help="only consider alert windows owned by this app_name "
                         "(e.g. UserNotificationCenter)")
    ap.add_argument("--include-menus", action="store_true",
                    help="also consider menu/menubar windows (noisy; off by default)")
    ap.add_argument("--list", action="store_true",
                    help="just list current alert windows and exit")
    ap.add_argument("--dry-run", action="store_true",
                    help="find the prompt and show its buttons, but do not click")
    args = ap.parse_args()

    import os
    driver = os.path.expanduser(args.driver)

    alerts = list_alerts(driver, include_menus=args.include_menus)

    if args.list:
        print(f"{len(alerts)} alert/elevated window(s):")
        for w in alerts:
            print("  -", describe_window(w))
        return 0

    # Candidate alert windows: dialog-ish layers (or the requested app).
    candidates = []
    for w in alerts:
        if args.app and w["app_name"] != args.app:
            continue
        if w["layer_kind"] in DIALOG_KINDS or w["app_name"] == "UserNotificationCenter":
            candidates.append(w)

    if not candidates:
        print("No dialog-like alert windows found.", file=sys.stderr)
        if alerts:
            print("(elevated windows seen, but none looked like a dialog:)", file=sys.stderr)
            for w in alerts:
                print("  -", describe_window(w), file=sys.stderr)
        return 2

    # Find the first candidate that holds the target button (+ optional text match).
    for w in candidates:
        button, prompt_text = find_button(
            driver, w["pid"], w["window_id"], args.button, args.match)
        if button:
            target = w
            break
    else:
        print(f'No alert with a "{args.button}" button'
              + (f' matching {args.match!r}' if args.match else "")
              + " found.", file=sys.stderr)
        print("Candidates inspected:", file=sys.stderr)
        for w in candidates:
            print("  -", describe_window(w), file=sys.stderr)
        return 2

    print("Found alert:", describe_window(target))
    print("  prompt:", prompt_text)
    print(f'  target button: "{args.button}" '
          f'element_index={button["element_index"]} '
          f'token={button.get("element_token")} frame={button.get("frame")}')

    if args.dry_run:
        print("--dry-run: not clicking.")
        return 0

    # Re-snapshot immediately before the click so the element map is fresh, then
    # click by element_token (errors if the snapshot was superseded).
    button, _ = find_button(
        driver, target["pid"], target["window_id"], args.button, args.match)
    if not button:
        print("Button vanished between preview and click; aborting.", file=sys.stderr)
        return 3
    click_args = {
        "pid": target["pid"],
        "window_id": target["window_id"],
        "element_index": button["element_index"],
    }
    if button.get("element_token"):
        click_args["element_token"] = button["element_token"]
    res = call(driver, "click", click_args)
    raw = res.get("_raw") if isinstance(res, dict) else None
    print("click result:", raw if raw else json.dumps(res)[:400])

    # Verify the prompt is gone.
    remaining = [w for w in list_alerts(driver, include_menus=args.include_menus)
                 if w["app_name"] == target["app_name"]
                 and w["layer_kind"] == target["layer_kind"]]
    print(f"verify: {len(remaining)} matching alert window(s) still up "
          + ("(dismissed)" if not remaining else "(STILL PRESENT)"))
    return 0 if not remaining else 4


if __name__ == "__main__":
    sys.exit(main())
