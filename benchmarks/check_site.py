"""Local desktop and mobile browser checks. Run from the repo root."""

import threading
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

from playwright.sync_api import sync_playwright

with (
    ThreadingHTTPServer(
        ("127.0.0.1", 0), partial(SimpleHTTPRequestHandler, directory="site")
    ) as server,
    sync_playwright() as p,
):
    threading.Thread(target=server.serve_forever, daemon=True).start()
    browser = p.chromium.launch()
    for width in [390, 1280]:
        page = browser.new_page(viewport={"width": width, "height": 850})
        errors = []
        page.on("pageerror", lambda e: errors.append(str(e)))
        page.set_default_timeout(3500)
        page.on("pageerror", lambda e: print(e))
        page.route("https://**", lambda r: r.abort())
        page.goto(f"http://127.0.0.1:{server.server_port}/")
        page.get_by_role("link", name="testing", exact=True).click()
        page.wait_for_selector("#heat table")
        assert "192 scored attempts" in page.locator("#count").inner_text()
        page.get_by_role("combobox", name="Backend").select_option("regular")
        assert "96 scored attempts" in page.locator("#count").inner_text()
        page.locator("#tables button").first.click()
        assert (
            page.locator("#tables th").first.get_attribute("aria-sort") == "ascending"
        )
        assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
        assert not errors, errors
        page.close()
    browser.close()
    server.shutdown()
