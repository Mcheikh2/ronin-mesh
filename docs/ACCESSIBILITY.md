# Accessibility

What the web UI does for keyboard, screen-reader and low-vision users, what is checked automatically,
and what has not been checked.

## Checked by `tests/ui/ui_e2e.mjs` (Chrome, 1440 × 900)

| Check | How | Last result (see `tests/last-run.txt`) |
|---|---|---|
| Keyboard order | After a reload, `Tab` is pressed 40 times; the first stops must be the skip link, the five section links and the "Invite a device" and "Join a device" buttons | passed |
| Visible focus | For each of those 40 stops, the focused element's computed outline must be at least 2 px | passed: no focused control without an outline |
| Names | Every visible button, link, input and select must have a name (label, wrapping label, `aria-label` or text) | passed |
| Text contrast | Colour against the nearest opaque background for 12 text styles (`.sub`, `.hint`, `.dev-meta`, `.folder-path`, `.t-time`, `.t-detail`, `.conflict-folder`, `.signal`, `nav a`, `.me .mono`, `.axis`, `button.primary`) must reach 4.5:1 | passed: lowest 5.33:1 (`.hint`) |
| Dialog focus | When the six digits appear, the "Same digits: pair" button has focus | passed |
| Forms explain errors | A bad rate and a bad folder id show a reason in a live region and send nothing | passed |

## Built in

* `lang="en"`; an `h2` per section, and each section labelled by its heading. There is no `h1`: the
  brand in the header is not a heading.
* A "Skip to the content" link as the first focus stop.
* Focus outline: 3 px solid with an offset, on every control (`:focus-visible`).
* The pairing dialog is a native `<dialog>` opened as a modal (focus stays inside, `Esc` closes it),
  labelled by its title.
* Status messages (`#notice`, the form messages) are `role="status"` live regions.
* The network map is an `svg` with `role="img"` whose text alternative is the sentence under it
  ("alpha with 2 paired devices, 2 online; 1 open conflict."); the device list next to it carries the same
  information as text. Charts are `role="img"` with a label naming the device and the time span; the
  numbers they show are also printed above each chart.
* Progress bars are `role="progressbar"` with `aria-valuenow` and the file name as label.
* Conflicts are marked by colour **and** by the word "Conflict", a red rule and, on the map, a diamond
  with the count.
* With `prefers-reduced-motion: reduce`, transfer markers stand still in the middle of their line and
  smooth scrolling is off.
* Text is real text in Public Sans, never an image of text. Body text is 13 to 16 px; small labels and
  chart axes go down to 11 px.

## Not checked

* No screen reader (NVDA, JAWS, VoiceOver, Narrator) has been used with the UI.
* Zoom to 200 % and narrow windows were not tested; the layout has one breakpoint at 1100 px.
* Folder lines on the map are told apart by colour; the legend names each colour and the device list
  names the folders, but people who cannot tell the six line colours apart get less from the map itself.
* The day headings of the history timeline are hidden from screen readers (`aria-hidden`); each entry
  reads its time but not its date.
* Contrast of the coloured lines against white was not measured (they are not text).
* There is no `h1` heading and no landmark beyond the header, navigation and main content.
