# Browser suite

Drives Chromium, Firefox and Epiphany (WebKitGTK) through wayagent the way an agent would, on a page with everyday elements: forms, dropdowns, dialogs, long pages, frames, shadow DOM, uploads, drag-and-drop, right-click menus, chats and more. A scenario passes only if the page's own scripts received the expected result.

```sh
podman build -t wayagent .     # the build to test
tests/browser/run.sh           # all browsers, about two minutes
tests/browser/run.sh firefox
SCENARIOS="drag upload" tests/browser/run.sh chromium
```

`run.sh` keeps the image `wayagent-browsers`; remove it after rebuilding wayagent. The containers have no network. No model is involved: this checks wayagent, not an agent's skill.
