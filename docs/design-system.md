# Dashboard design system

How the dashboard looks and which tokens to use. The values live in the `:root` block of
[`app.css`](../crates/web/assets/app.css), which is the source of truth: this guide names tokens
and rules, not values that would go stale. A browsable copy with live component previews is the
[twitch-1337 dashboard design system](https://claude.ai/artifact/VuQpsaoNdRZeAa74kc5ijx) (private;
ask the maintainer). When you change a token or a component's look, ask for a refresh there.

For wording, see [writing.md](writing.md). For settings rows, the contract is the header of
`crates/web/templates/settings/_macros.html`.

## Principles

- **Quiet until something changes.** Greys carry the page. Violet marks the page you are on, the
  one main action, toggle switches that are on, links, focus and unsaved work. Never use it for
  decoration, metadata or a card's title.
- **The colon is the signature.** The two dots of the Ɛ:3 mark, and of 13:37, mark the active page in
  the sidebar and sit in the countdown. Use them nowhere else.
- **Mono for data, sans for language.** Names, ids, numbers, times, setting keys and chat
  templates use `--mono`. Titles, labels, descriptions and buttons use `--sans`.
- **One main action.** At most one `.primary` button per page. While a form is open, its Save is the
  main action and the page's own button is plain.
- **Say it in words too.** Colour never carries a state alone; pair it with a label or position.
- **Reuse before adding.** Look for an existing class first. A new value needs a token only once
  it repeats.

## Tokens

| Use | Tokens |
| --- | --- |
| Page, card, hover or floating bar, input | `--bg-0`, `--bg-1`, `--bg-2`, `--bg-3` |
| Content, secondary, hint, label or count | `--fg`, `--fg-2`, `--fg-3`, `--fg-4` |
| Hairline, control border, hovered or focused field border | `--line`, `--line-2`, `--line-strong` |
| Accent fill and the text on it | `--accent`, `--accent-ink` |
| Success or unsaved fill, its border | `--accent-fade`, `--accent-soft` |
| Caution or restriction and its fill, destructive or failed | `--warn`, `--warn-soft`, `--danger` |
| Controls and filter chips, containers, list pills and switches, badges and key caps | `--r-sm`, `--r`, `--r-pill`, `--r-tag` |
| Toast, save bar, palette | `--shadow-toast`, `--shadow-bar`, `--shadow-dialog` |
| Table row, sidebar, content width | `--row-h`, `--rail-w`, `--page-w` |

There is one theme, dark. The four text colours reach 4.5:1 on all four grounds; keep that when
changing either. There is no success colour: a success banner uses the accent, a success toast stays grey.

**Spacing.** Use `--space-<px>` for gaps, paddings and margins, in steps of 4: 8 inside a component,
12 between cards, 16 between stacked blocks and inside cards, 24 under the page head and inside
large cards, 28 for the page gutter. 2, 6 and 10 are only for the inside of small controls.

**Shape.** Containers are flat: a `--line` border on a lighter ground. Only things that float cast
a shadow. No gradients, glows or coloured side bars; the login scene is the one exception.

**Selection.** The selected filter, section or option gets a lighter ground and `--fg` text, not
violet, plus `aria-current`, `aria-selected` or a checked input.

**Type.** The sizes are 12, 13, 14, 16, 18, 22, 24 and 28px. 14 is body, navigation and table text,
13 is controls and hints, 12 is labels, counts and metadata, 28 is the page title (22 on phones).
Column heads, field labels and stat labels are 12px `--sans` in `--fg-4`. Everything is in sentence
case, never in capitals or tracked. Titles and names are weight 500; 600 is for section headings.
Use tabular figures where numbers line up or tick, and align a column of counts, such as Members, right.

**Icons.** The set is [`_icons.html`](../crates/web/templates/_icons.html): 16px, 1.5 stroke, in the
colour of the text beside them. Use one only where it replaces a word on a control, and name the
control with `title` or `aria-label`. In `app.js`, call `icon(name)`. No emoji and no Unicode
characters as icons.

## Components

| Need | Class | Example |
| --- | --- | --- |
| Page title, count, main action | `.page-head` | `pings/list.html` |
| Action | `.btn` with `.primary` (one per page), `.ghost`, `.danger` | `settings/index.html` |
| Small text action | `.link` | `memory/users_list.html` |
| Icon action in a row | `.row-act`, always with a `title` | `pings/list.html` |
| Search, filters and sort above a list | `.bar` with `.row-filter` and `.filters` | `pings/list.html` |
| Filter or sort option | `.chip` | `pings/list.html` |
| Metadata, as plain text with dots between the parts | `.meta-line` | `schedules/_card.html` |
| Rows to compare | `.table`, with `data-label` on each cell for phones | `flights/_rows.html` |
| One object to manage | `.schedule-card` | `ai_profiles/_card.html` |
| Counts of a list, under its title | `.stats` | `schedules/_stats.html` |
| Numbers that are the page's content | `.stat-strip` | `aurora/_live.html` |
| Result of an action | `.flash`, `.error`, or `showToast` without a reload | `settings/index.html` |
| Nothing to show | `.empty` | `flights/_rows.html` |
| Emote picture beside its name | `emote_image` macro (`.emote-img`) | `emotes/catalog.html` |
| Setting | `.settings-card` and the row macros | `settings/cards/` |
| Form | `.field` in `.form-card` | `pings/form.html` |
| Rejected field | `.field-error` below the control, `aria-invalid` on it | `schedules/_form.html` |

Examples are under `crates/web/templates/`.

## States and motion

- Hover raises the ground one step. Focus is a 2px `--accent` ring; on a framed control the frame
  gets it.
- Hover and focus changes take 0.12s; bars and drawers slide in 0.22s. Reduced motion stops
  both, and nothing loops outside the login scene.
- Inactive content (a paused card, the rows of a switched-off settings card) turns `--fg-4`, never
  translucent, so it stays readable.
- On phones a table row becomes a card: the first cell is its title without a label, the actions sit
  beside it, and empty cells disappear. A cell may only be hidden (`.phone-hide`) if the reader can
  open the same information elsewhere.
- The phone layout starts at 860px, in `app.css` and the drawer in `app.js`. Settings rows stack
  already below 1280px.
