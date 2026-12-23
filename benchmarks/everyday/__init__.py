"""Everyday tasks in real browsers and applications.

`setup` runs in the container before the
agent starts; `collect` afterwards prints what is graded.
"""

import hashlib
from pathlib import Path

HERE = "/home/sysadmin/wayagent/benchmarks/everyday"
SITE = f"nohup python3 {HERE}/server.py {{out}} >/tmp/site.log 2>&1 </dev/null & sleep 0.5"
CHROMIUM = "chromium --no-sandbox --no-first-run"
FIREFOX = "firefox-esr"
EPIPHANY = "epiphany-browser --private-instance"


def web(browser, page, goal, expected, setup=SITE):
    return dict(
        setup=setup,
        url=f"http://127.0.0.1:8080/{page}",
        browser=browser,
        goal=f"{goal} The page says \"All done\" when it received your request.",
        expected_json=expected,
    )


XLSX = (
    "python3 -c \"import re,zipfile;x=zipfile.ZipFile('/tmp/files/sales.xlsx').read('xl/worksheets/sheet1.xml').decode();"
    "c=re.search('<c r=.B6.[^>]*>(.*?)</c>',x)[1];print('SUM' in c, re.search('<v>(.*?)</v>',c)[1])\""
)

TASKS = {
    "shop": web(
        CHROMIUM, "shop",
        "Order two of the cheapest blue mug (mugs only, not bowls or plates) with express delivery for Ada Li.",
        {"items": {"Night mug": 2}, "name": "Ada Li", "delivery": "express"},
    ),
    "article": web(
        FIREFOX, "article",
        "Find the answer to the reader question at the end of the article in its text, and submit it.",
        {"year": "1996"},
    ),
    "orders": web(
        CHROMIUM, "orders",
        "Find the unpaid order with the highest total on all four pages. Send a reminder for it with the note: Due Friday",
        {"order": None, "action": "reminder", "note": "Due Friday"},
    ),
    "expenses": web(
        FIREFOX, "expenses",
        "Submit an expense in the category Travel with the receipt /tmp/files/train.txt. The amount is 48.50.",
        {"file": "train.txt", "text": "Train 48.50 EUR", "category": "Travel", "amount": "48.50"},
    ),
    "board": web(
        CHROMIUM, "board",
        "Drag the card \"Book venue\" to the Doing column and \"Fix printer\" to Done, then save the board.",
        {"To do": ["Call supplier", "Write report"], "Doing": ["Book venue"], "Done": ["Fix printer", "Order badges"]},
    ),
    "settings": web(
        EPIPHANY, "settings",
        "If a window asks about the default browser, decline. Set the language to Norsk, turn off the weekly summary, change the display name to Ada Li and save.",
        {"language": "Norsk", "summary": False, "name": "Ada Li"},
    ),
    "terminal": dict(
        setup="mkdir -p /tmp/files; for i in $(seq 200); do [ $((i % 9)) = 0 ] && echo \"$i ERROR disk\" || echo \"$i ok\"; done > /tmp/files/app.log",
        goal="Launch `xfce4-terminal`. Use it to count the lines containing ERROR in /tmp/files/app.log and write only that number to {out}.",
        expected_exact="22",
    ),
    "editor": dict(
        setup="printf 'host = old.example.com\\nport = 80\\ndebug = true\\n' > {out}",
        goal="Launch `gnome-text-editor {out}`. Change the host to new.example.com and the port to 8443, keep the rest, and save the file.",
        expected_exact="host = new.example.com\nport = 8443\ndebug = true",
    ),
    "todo": dict(
        setup="printf 'milk\\nbread\\napples\\n' > {out}",
        goal="Launch `kwrite {out}`. Delete the line bread, add the line cheese at the end, and save the file.",
        expected_exact="milk\napples\ncheese",
    ),
    "files": dict(
        setup="mkdir -p /tmp/files/work/archive; cd /tmp/files/work; echo a > notes.txt; echo b > draft.txt; echo c > photo.jpg",
        goal="Launch `nautilus /tmp/files/work`. Rename draft.txt to final.txt and delete notes.txt (moving it to the trash is fine).",
        collect="ls -1 /tmp/files/work | tr '\\n' ' '",
        expected_exact="archive final.txt photo.jpg",
    ),
    "letter": dict(
        setup="mkdir -p /tmp/files",
        goal="Launch `libreoffice --writer --norestore --nologo`. Write a document with two paragraphs, \"Dear Ms Berg,\" and \"The meeting moves to 14:30 on Thursday.\", and save it as /tmp/files/letter.odt.",
        collect="python3 -c \"import re,zipfile;x=zipfile.ZipFile('/tmp/files/letter.odt').read('content.xml').decode();print(re.sub('<[^>]*>','',x.split('<office:text',1)[1].split('>',1)[1].replace('</text:p>','|')))\"",
        expected_exact="Dear Ms Berg,|The meeting moves to 14:30 on Thursday.|",
    ),
    "invoice": dict(
        setup="mkdir -p /tmp/files; cp " + HERE + "/invoice.pdf /tmp/files/",
        goal="Launch `evince /tmp/files/invoice.pdf` and read the invoice. Then launch `mousepad {out}`, write only the total amount to pay, as a number with two decimals and without the currency, and save the file.",
        expected_exact="1284.60",
    ),
    "sales": dict(
        setup="mkdir -p /tmp/files; printf 'Region,Units\\nNorth,120\\nSouth,75\\nEast,240\\nWest,58\\n' > /tmp/files/sales.csv",
        goal="Launch `libreoffice --calc --norestore --nologo /tmp/files/sales.csv`. In cell B6 add a formula with the sum of the units, and save the sheet as the Excel file /tmp/files/sales.xlsx.",
        collect=XLSX,
        expected_exact="True 493",
    ),
}
# The highest unpaid total, computed the same way as on the page.
TASKS["orders"]["expected_json"]["order"] = max(
    (i for i in range(48) if i % 4 == 1), key=lambda i: (i * 37) % 211
) + 7001
TASKS["expenses"]["setup"] = "mkdir -p /tmp/files; echo 'Train 48.50 EUR' > /tmp/files/train.txt; " + SITE

TIPS = {
    "wayagent": "",
    "regular": "Use screenshots and mouse or keyboard. Use Ctrl+L in file dialogs.",
}


def tasks():
    return prompts(TASKS, "e", "Everyday")


def prompts(suite, letter, category):
    for number, (name, task) in enumerate(suite.items(), 1):
        item = dict(task, id=f"{letter}{number}_{name}", category=category, difficulty="Everyday", output_file="result.txt", shm="1g")
        goal, url, browser = item.pop("goal"), item.pop("url", None), item.pop("browser", None)
        if url:
            item["prompt_playwright"] = (
                f"Use only the browser MCP tools. Open {url}. {goal} "
                "Do not run commands or scripts in the page. Reply DONE."
            )
            goal = f"Launch `{browser} {url}`. {goal}"
        for backend, tip in TIPS.items():
            item["prompt_" + backend] = (
                f"Use only {backend} desktop MCP tools. {goal} {tip + ' ' if tip else ''}"
                "Do not run commands other than launching the requested apps. Reply DONE."
            )
        yield item


def fingerprint():
    files = sorted(p for p in Path(__file__).parent.iterdir() if p.is_file())
    return b"".join(hashlib.sha256(p.read_bytes()).digest() for p in files)
