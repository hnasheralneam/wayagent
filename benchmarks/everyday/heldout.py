"""Everyday tasks that nobody looked at while wayagent was being improved.

They were written after the changes they test. Do not tune wayagent on them: once a
transcript has been read, a task belongs in the everyday suite.
"""
from . import CHROMIUM, EPIPHANY, FIREFOX, HERE, prompts, web

SITE = f"nohup python3 {HERE}/server.py {{out}} heldout.html >/tmp/site.log 2>&1 </dev/null & sleep 0.5"
LINES = "".join(f"line {i}: the colour of sample {i} is colour {i % 7}\\n" for i in range(1, 31))
XLSX = (
    "python3 -c \"import re,zipfile;x=zipfile.ZipFile('/tmp/files/sales.xlsx').read('xl/worksheets/sheet1.xml').decode();"
    "c=re.search('<c r=.B6.[^>]*>(.*?)</c>',x)[1];print('SUM' in c, re.search('<v>(.*?)</v>',c)[1])\""
)

TASKS = {
    "inbox": web(
        EPIPHANY, "inbox",
        "If a window asks about the default browser, decline. Delete the two newsletters, star the message from Ingrid Moe, reply to Bjorn Aas with the text: Friday works. Then press Finish.",
        {"left": ["Ingrid Moe", "Tax office", "Bjorn Aas", "Library"], "starred": ["Ingrid Moe"], "reply": {"to": "Bjorn Aas", "text": "Friday works."}},
        SITE,
    ),
    "booking": web(
        FIREFOX, "booking",
        "Book a table for 5 guests on 18 March 2027 at 19:30 and accept the terms.",
        {"day": "18 March 2027", "time": "19:30", "guests": 5},
        SITE,
    ),
    "stock": web(
        CHROMIUM, "stock",
        "Two Pine desks were sold and three Elm benches arrived. Correct the stock and submit the count.",
        {"Oak shelf": 8, "Pine desk": 1, "Ash stool": 14, "Elm bench": 8, "Birch lamp": 21},
        SITE,
    ),
    "parcel": dict(
        setup=SITE,
        goal=f"Launch `{FIREFOX} http://127.0.0.1:8080/parcel` and find the tracking number. Then launch `mousepad {{out}}`, write only the tracking number, and save the file.",
        expected_exact="NW-58213-K",
    ),
    "sales": dict(
        setup="mkdir -p /tmp/files; printf 'Region,Units\\nNorth,120\\nSouth,75\\nEast,240\\nWest,58\\n' > /tmp/files/sales.csv",
        goal="Launch `libreoffice --calc --norestore --nologo /tmp/files/sales.csv`. In cell B6 add a formula with the sum of the units, and save the sheet as the Excel file /tmp/files/sales.xlsx.",
        collect=XLSX,
        expected_exact="True 493",
    ),
    "replace": dict(
        setup=f"printf '{LINES}' > {{out}}",
        goal="Launch `gnome-text-editor {out}`. Replace every \"colour\" in the file with \"color\" and save the file.",
        expected_exact=LINES.replace("colour", "color").replace("\\n", "\n").strip(),
    ),
    "invoices": dict(
        setup="mkdir -p /tmp/files/work; cd /tmp/files/work; for n in 101 102 103 104; do echo $n > invoice-$n.txt; done",
        goal="Launch `nautilus /tmp/files/work`. Create a folder named paid and move invoice-102.txt and invoice-104.txt into it.",
        collect="cd /tmp/files/work; find . -type f | sort | tr '\\n' ' '",
        expected_exact="./invoice-101.txt ./invoice-103.txt ./paid/invoice-102.txt ./paid/invoice-104.txt",
    ),
}


def tasks():
    return prompts(TASKS, "h", "Held out")
