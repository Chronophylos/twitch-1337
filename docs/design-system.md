# Dashboard design system

How the dashboard looks and which tokens to use. The values live in the `:root` block of
[`app.css`](../crates/web/assets/app.css), which is the source of truth: this guide names tokens
and rules, not values that would go stale. A browsable copy with live component previews is the
[twitch-1337 dashboard design system](https://claude.ai/artifact/VuQpsaoNdRZeAa74kc5ijx) (private;
ask the maintainer). When you change a token or a component's look, ask for a refresh there.

For wording, see [writing.md](writing.md). For settings rows, the contract is the header of
`crates/web/templates/settings/_macros.html`.

## Principles

- **Quiet until something changes.** Greys carry the page. Violet marks the active item, the one
  main action, links, focus and unsaved work.
- **Mono for data, sans for language.** Names, ids, numbers, times, setting keys and chat
  templates use `--mono`. Titles, descriptions and buttons use `--sans`.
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
| Selected fill, selected border | `--accent-fade`, `--accent-soft` |
| Caution or restriction, destructive or failed | `--warn`, `--danger` |
| Controls, containers, chips and switches, badges and key caps | `--r-sm`, `--r`, `--r-pill`, `--r-tag` |
| Toast, save bar, palette | `--shadow-toast`, `--shadow-bar`, `--shadow-dialog` |
| Table row, sidebar, content width | `--row-h`, `--rail-w`, `--page-w` |

There is one theme, dark. The four text colours reach 4.5:1 on all four grounds; keep that when
changing either. There is no success colour: success uses the accent.

**Spacing.** Use `--space-<px>` for gaps, paddings and margins: 8 inside a component, 14 between
cards, 18 between stacked blocks, 22 under the page head and inside large cards, 28 for the page
gutter. One-off optical values such as `7px` stay literal.

**Shape.** Containers are flat: a `--line` border on a lighter ground. Only things that float cast
a shadow.

**Type.** Body is 14px. Column heads, field labels and stat labels are 10.5px mono, uppercase,
tracked 0.1em, in `--fg-4`. Use tabular figures where numbers line up or tick.

## Components

| Need | Class | Example |
| --- | --- | --- |
| Page title, count, main action | `.page-head` | `pings/list.html` |
| Action | `.btn` with `.primary` (one per page or form), `.ghost`, `.danger` | `settings/index.html` |
| Small text action | `.link` | `memory/users_list.html` |
| Icon action in a row | `.row-act`, always with a `title` | `pings/list.html` |
| Filter or metadata | `.chip` | `pings/list.html`, `schedules/_card.html` |
| Rows to compare | `.table`, with `data-label` on each cell for phones | `flights/_rows.html` |
| One object to manage | `.schedule-card` | `ai_profiles/_card.html` |
| Headline numbers | `.stat-strip` | `schedules/_stats.html` |
| Result of an action | `.flash`, `.error`, or `showToast` without a reload | `settings/index.html` |
| Nothing to show | `.empty` | `flights/_rows.html` |
| Emote picture beside its name | `emote_image` macro (`.emote-img`) | `emotes/catalog.html` |
| Setting | `.settings-card` and the row macros | `settings/cards/` |
| Form | `.field` in `.form-card` | `pings/form.html` |

Examples are under `crates/web/templates/`.

## States and motion

- Hover raises the ground one step. Focus is a 2px `--accent` ring; on a framed control the frame
  gets it.
- Hover and focus changes take 0.12s; bars and drawers slide in 0.22s. Reduced motion stops
  animations.
- Inactive content (a paused card, the rows of a switched-off settings card) turns `--fg-4`, never
  translucent, so it stays readable.
- The phone layout starts at 860px, in `app.css` and the drawer in `app.js`. Settings rows stack
  already below 1280px.
