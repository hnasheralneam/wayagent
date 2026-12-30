#!/usr/bin/env python3
"""Drive a real browser through everyday page elements and check what the page received.

Runs inside the container built from this directory; see README.md.
usage: suite.py BROWSER [SCENARIO...]
"""

import http.server
import datetime
import json
import os
import re
import subprocess
import sys
import threading
import time
import urllib.parse
from pathlib import Path

HERE = Path(__file__).parent
RUNTIME = "/tmp/wayagent-browser-suite"
URL = "http://127.0.0.1:8000/?t="
BROWSERS = {
    "chromium": ["chromium", "--no-sandbox", "--no-first-run"],
    "firefox": ["firefox-esr"],
    "epiphany": ["epiphany-browser", "--private-instance"],
}
# Epiphany keeps Ctrl+K for its own search.
NOT_APPLICABLE = {("epiphany", "keys")}
FIELD = r"(entry|text|combo_box|spin_button|password_text) .*"
received = []


class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        url = urllib.parse.urlparse(self.path)
        body = b""
        if url.path == "/log":
            query = urllib.parse.parse_qs(url.query, keep_blank_values=True)
            received.append((query["k"][0], query["v"][0]))
        elif url.path == "/inner":
            body = b"<label>Card number <input id=a></label><button onclick=\"fetch('/log?k=card&v='+a.value)\">Pay</button>"
        elif url.path == "/two":
            received.append(("two", url.query))
            body = b"<title>Second</title><h1>Second page</h1><p>Reference R-88</p>"
        else:
            body = (HERE / "page.html").read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def ctl(*args):
    done = subprocess.run(["wayagent", "ctl", *args], capture_output=True, text=True, timeout=40)
    try:
        return json.loads(done.stdout)
    except ValueError:
        return {"error": (done.stdout + done.stderr)[-300:]}


def trees(*options):
    return {t["window_id"]: t["compact_text"] for t in ctl("state", *options).get("trees", [])}


def lines(pattern, *options):
    """Lines of the trees that match, newest window first."""
    found = [(w, line) for w, text in reversed(trees(*options).items()) for line in text.splitlines()]
    return [(w, line) for w, line in found if re.search(pattern, line)]


def act(window, *actions):
    result = ctl("act", window, str(ctl("state")["state_rev"]), json.dumps(actions))
    print("  ", json.dumps(actions)[:150], "->", json.dumps(result.get("error", "ok"))[:300])
    return result


def do(pattern, op="click_ref", **fields):
    for _ in range(2):
        found = lines(pattern)
        if not found:
            print("   NOT FOUND", pattern)
            return
        window, line = found[0]
        ref = re.search(r"\[(r\d+)\]", line)[1]
        # Like any agent, look again when the view was out of date.
        if "ERR_STALE_STATE" not in json.dumps(act(window, {"op": op, "ref_id": ref, **fields})):
            return
        time.sleep(0.5)


def fill(name, text, submit=False):
    pattern = FIELD + name if lines(FIELD + name) else f"(paragraph|section).*{name}"
    do(pattern, "type_text", text=text, replace=True, submit=submit)


def newest(*actions):
    return act(ctl("state")["windows"][-1]["window_id"], *actions)


def key(name):
    return {"op": "press_key", "keysym": name}


def typed(text):
    return {"op": "type_text", "text": text}


def box(name):
    match = re.search(r"bbox=([-\d]+),([-\d]+),(\d+),(\d+)", lines(name, "--bboxes")[0][1])
    x, y, width, height = map(int, match.groups())
    return x + width // 2, y + height // 2


def pause(seconds=0.7):
    time.sleep(seconds)


def scroll_to(pattern, pages=16):
    for _ in range(pages):
        if lines(pattern):
            return
        newest({"op": "scroll", "x": 640, "y": 450, "dx": 0, "dy": 600})
        pause(0.4)


# Each scenario acts and returns what the page must have received.


def form():
    fill("Full name", "Ada Li")
    fill("Email", "ada.li.longaddress@example.com")
    do("combo.*(Size|Small)")
    pause()
    do('(item|option) "Large"')
    pause()
    do('check_box "Gift')
    do('radio_button "Express')
    do('button "Place order')
    return "order", '["Ada Li","ada.li.longaddress@example.com","L",true,"exp"]'


def closed_option():
    do('(item|option) "Medium"')
    pause()
    if lines("combo_box.*expanded"):
        do('(item|option) "Medium"')
        pause()
    do('button "Place order')
    return "order", '["","","M",false,"std"]'


def notes():
    fill("old text", "First line é\nsecond line of the note")
    fill("Rich comment", "Rich text that is longer")
    do('button "Save notes')
    return "notes", "First line é\nsecond line of the note##Rich text that is longer"


def combo():
    fill("City", "Ber")
    pause(1)
    do('(item|option|static).*Bern"')
    return "city", "Bern"


def modal():
    do('button "Delete account')
    pause()
    fill("Confirmation", "DELETE")
    do('button "Confirm deletion')
    return "deleted", "yes"


def dialogs():
    do('button "Archive')
    pause(1.5)
    do('button "_?OK"')
    pause(1.5)
    newest(key("ctrl+a"), typed("cleanup"), key("Return"))
    return "archived", "cleanup"


def below():
    do('check_box "I accept')
    do('button "Continue')
    return "accept", "true"


def big():
    scroll_to('button "Refund 1100')
    do('button "Refund 1100')
    return "refund", "1100"


def frame():
    fill("Card number", "4111 1111 1111 1111")
    do('button "Pay')
    return "card", "4111 1111 1111 1111"


def shadow():
    fill("Voucher", "SAVE10")
    do('button "Redeem')
    return "voucher", "SAVE10"


def divs():
    do('"Add to cart"')
    return "cart", "1"


def hover():
    do('button "Products')
    pause()
    do('link "Laptops')
    return "menu", "laptops"


def date():
    do("spin.*onth" if lines("spin.*onth") else "(date|entry|section|panel).*Arrival")
    pause()
    if lines('label "25"'):  # Epiphany opens a calendar at today, and ignores a click on today
        today = datetime.date.today()
        chosen = today.replace(day=24 if today.day == 25 else 25)
        do(f'label "{chosen.day}"')
        pause()
    else:
        chosen = datetime.date(2026, 12, 25)
        newest(typed("12252026"))
    fill("Guests", "3")
    do('button "Search')
    return "trip", f"{chosen}|3"


def upload():
    Path("/tmp/up.txt").write_text("payload")
    do("button.*(Attachment|Choose|Browse|No file)")
    reply = json.dumps(ctl("wait", '{"condition": "portal_request"}', "--timeout-ms", "4000"))
    request = re.search(r'"request_id": "([^"]+)"', reply)
    print("  ", ctl("portal-respond", request[1], "/tmp/up.txt") if request else "no portal request")
    pause()
    do('button "Send')
    return "file", "up.txt:payload"


def late():
    pause(1)
    do('button "Show code')
    pause(1.8)
    fill("Code", "K7-Q2")
    do('button "Verify')
    return "code", "K7-Q2"


def keys():
    newest(key("ctrl+k"))
    pause()
    newest(typed("invoice from last december"), key("Return"))
    return "search", "invoice from last december"


def link():
    do('link "Second page')
    pause(1)
    return ("two", "") if lines("R-88") else ("page text", "R-88")


def tab():
    do('link "Open in new tab')
    pause(1.5)
    newest(key("ctrl+w"))
    return "two", "new"


def drag():
    (x1, y1), (x2, y2) = box("Task A"), box('"Done')
    newest({"op": "drag", "x1": x1, "y1": y1, "x2": x2, "y2": y2})
    return "drop", "ok"


def login():
    fill("User", "ada")
    fill("Password", "Corr3ct! horse #battery")
    do('button "Sign in')
    return "login", "ada:Corr3ct! horse #battery"


def otp():
    do(FIELD + "Digit 1")
    newest(typed("402917"))
    return "otp", "402917"


def banner():
    do('button "Reject all')
    pause()
    do('button "Subscribe')
    return "subscribed", "yes"


def menu():
    do('combo_box.*Country|"Choose"')
    pause()
    do('(item|option|static|section).*Portugal"')
    return "country", "Portugal"


def batch():
    """Each action moves what the next one needs: the list closes, then a dialog takes the focus."""
    do("combo_box.*Language")
    time.sleep(0.6)
    refs = [re.search(r"\[(r\d+)\]", lines(p)[0][1])[1] for p in
            ("list_item.*Norsk", "check_box.*Weekly summary", FIELD + "Nickname", "button.*Save changes")]
    option, summary, name, save = refs
    newest(
        {"op": "click_ref", "ref_id": option},
        {"op": "click_ref", "ref_id": summary},
        {"op": "type_text", "ref_id": name, "text": "Ada Li", "replace": True},
        {"op": "click_ref", "ref_id": save},
    )
    return "batch", "Norsk,false,Ada Li"


def context():
    do('button "report.pdf', button="right")
    pause()
    do('button "Rename')
    return "context", "rename"


def slider():
    do('slider.*Volume')
    newest(key("Home"), *[key("Right")] * 8)
    do('button "Apply')
    return "volume", "8"


def endless():
    scroll_to('button "Like 70"')
    do('button "Like 70"')
    return "liked", "70"


def chat():
    fill("Message", "Grüße! Ready at 5? 👍", submit=True)
    return "said", "Grüße! Ready at 5? 👍"


def grid():
    x, y = box("Pears")
    boxes = [line for _, line in lines('table_cell "4"|static "4"', "--bboxes")]
    if boxes:
        cell = re.search(r"bbox=([-\d]+),([-\d]+),(\d+),(\d+)", boxes[-1])
        if cell:
            x = int(cell[1]) + int(cell[3]) // 2
    click = {"op": "click_pos", "x": x, "y": y}
    newest(click, click)
    pause()
    newest(key("ctrl+a"), typed("12"), key("Return"))
    return "cell", "1:12"


def updates():
    text = "Please add a column with realistic numbers, update the totals, and raise the price of every book. " * 2
    fill("Comment", text.strip(), submit=True)
    return "comment", text.strip()


def covered():
    do('button "Hidden deep')
    return "deep", "ok"


SCENARIOS = {
    f.__name__: f
    for f in (
        form, closed_option, notes, combo, modal, dialogs, below, big, frame, shadow, divs, hover,
        date, upload, late, keys, link, tab, drag, login, otp, banner, menu, batch, context, slider,
        endless, chat, grid, updates, covered,
    )
}
PAGES = {"closed_option": "form", "link": "form", "tab": "form"}


def main():
    browser, *names = sys.argv[1:]
    os.environ["WAYAGENT_SOCKET"] = RUNTIME + "/wayagent.sock"
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 8000), Page)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    log = open("/tmp/wayagentd.log", "w")
    daemon = subprocess.Popen(["wayagentd", "--runtime-dir", RUNTIME], stderr=log, stdout=log)
    pause(2)
    ctl("launch", "--", *BROWSERS[browser], URL + "divs")
    for _ in range(40):
        pause(0.5)
        if lines("Add to cart"):
            break
    pause(1)
    if browser == "epiphany" and lines('button "No"'):  # "Set as default browser?"
        do('button "No"')
    failed = 0
    for name in names or SCENARIOS:
        if (browser, name) in NOT_APPLICABLE:
            continue
        print("@@", name)
        started = time.time()
        try:
            newest(key("Escape"))  # an offer to save a password, for example
            pause(0.3)
            newest(key("ctrl+l"), typed(URL + PAGES.get(name, name)), key("Return"))
            pause(1.8)
            received.clear()
            want = SCENARIOS[name]()
            for _ in range(50):
                if want in received:
                    break
                pause(0.1)
            passed, detail = want in received, f"got {received}"
        except Exception as error:  # noqa: BLE001 - one scenario must not stop the others
            passed, detail = False, repr(error)
        failed += not passed
        print(f"RES {browser} {name} {'PASS' if passed else 'FAIL'} {time.time() - started:.0f}s {'' if passed else detail}")
        if not passed:
            print("\n".join(trees().values())[:6000])
            if os.path.isdir("/out"):
                ctl("snapshot", ctl("state")["windows"][-1]["window_id"], "--out", f"/out/{browser}-{name}.png")
    daemon.terminate()
    daemon.wait(10)
    return failed


if __name__ == "__main__":
    sys.exit(1 if main() else 0)
