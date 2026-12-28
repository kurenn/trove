### 2026-12-25 — An overflowing scroller can take its own Tab stop

**Context:** A rendered check in headless Chrome 159 on 2026-12-25 UTC passed
with three Quick Find rows, but failed with an overflowing list until the
container also got `tabIndex={-1}`. WebKit was not measured.
**Tags:** chromium, keyboard, focus, tab, overflow, quick find
**Affected paths:** src/Launcher.tsx
**Learning:** In Chromium an overflowing scroll container with nothing inside it
reachable by Tab can take a Tab stop itself. Quick Find's rows had
`tabIndex={-1}` (focusable, but skipped by Tab); once the list overflowed, Tab
went to the list instead of the Open button.
**How to apply:** When rows leave the tab order, test Tab with an overflowing
list and decide the container's own `tabIndex`.
