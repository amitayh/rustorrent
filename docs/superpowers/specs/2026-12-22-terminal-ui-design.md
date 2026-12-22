# Terminal UI: progress table

## Intent

Running the client today prints a new line on every `Stats` notification, so
progress scrolls past as an ever-growing log. Replace that with a small table
that is redrawn in place, showing the torrent's progress at a glance.

The UI code is separate from, and independent of, the core: the core does not
know a UI exists, and the UI sees only what the core publishes.

## Goals

- One table, redrawn in place on each `Stats` notification.
- Torrent-wide information only, from data that exists today
  (`TorrentStats`, plus the name and size from `Metainfo`).
- UI code lives outside the core and depends only on its public API.
- Easy to extend later with more rows or columns (per-peer, per-file), which
  will mean the core publishing more data; that is future work.

## Non-goals

- Per-peer, per-file or per-piece rows (and any core changes to publish them).
- Keyboard input or interaction, beyond ctrl-c to stop as today.
- Full-screen layout, panes, scrolling, or showing logs inside the UI.
- Derived figures the core does not report, such as ETA.

## Anti-goals

- The core gaining any dependency on, or knowledge of, the UI.
- Log lines interleaving with the table and corrupting the redraw.
- A heavy framework for what is one small table.

## Approaches

- **A. crossterm only, table formatted by hand.** Smallest dependency, but we
  own column widths, borders and alignment, which gets tedious as rows grow.
- **B. comfy-table for layout, crossterm for the in-place redraw.** Two small
  crates; real tables with borders and fitted columns; rows are cheap to add.
  Formatting only: anything beyond tables we would build ourselves.
- **C. ratatui on crossterm.** Full TUI framework (alternate screen, widgets,
  panes). Most headroom, but more machinery than "nothing fancy" calls for.

**Picked: B** (comfy-table + crossterm). It is light, gives a proper table now,
and absorbs extra rows later. If panes or scrolling are ever wanted, the UI is
in one place, so moving to ratatui is contained.

## Design

### Separation (lib + bin split)

Split the crate into a library and a binary:

- `src/lib.rs`: the core (client, protocol, storage, announcer, ...). Exposes
  what an application needs: `Client`, `Config`, `TorrentContext`,
  `Notification`, `TorrentStats`, `Metainfo`, the TCP transport adapters, and
  loading a `.torrent` file. Everything else stays private to the library.
- `src/main.rs` + `src/ui/`: the binary. Parses arguments, sets up logging,
  starts the client and drives the UI. It can only use the library's public
  API, so the separation is enforced by the compiler.
- `comfy-table` and `crossterm` are used only by the binary.

### The table

One header row and one row for the torrent (header-and-rows rather than
key/value pairs, so per-peer or multi-torrent rows slot in later):

```
┌──────────────────────────┬──────────────────┬───────────┬───────────┬───────┬─────────────┐
│ Name                     │ Progress         │ Down      │ Up        │ Peers │ Status      │
╞══════════════════════════╪══════════════════╪═══════════╪═══════════╪═══════╪═════════════╡
│ ubuntu-24.04.5-live-...  │ 812/1234 (65.8%) │ 4.2 MiB/s │ 120 KiB/s │ 14    │ Downloading │
└──────────────────────────┴──────────────────┴───────────┴───────────┴───────┴─────────────┘
```

- Name and total size come from `Metainfo`; the rest from `TorrentStats`.
- Status: `Downloading`, `Seeding` once all pieces are complete, `Shutting
  down` after ctrl-c or `ShuttingDown`.
- Before the first `Stats` arrives, the table shows zeros so the screen is not
  blank.

### Rendering

- Rendering is a pure function from the UI's state to a string, so it can be
  unit-tested without a terminal.
- Redraw is inline (no alternate screen): move the cursor up over the previous
  table, clear to the end of the screen, print the new one. The final table is
  left on screen when the program exits. The cursor is hidden while running and
  restored on exit, including on ctrl-c.
- If stdout is not a terminal (piped or redirected), print a plain line per
  update instead, as today.

### Logs

While the table is shown, `env_logger` writes to a file (`rustorrent.log` in
the working directory) instead of stderr, so `RUST_LOG` output never breaks
the redraw. When stdout is not a terminal, logging stays on stderr as today.

## Left to the builder

- Exactly which items the library exposes, and any visibility changes inside
  modules needed to make the split compile cleanly (including test helpers).
- Column wording and formatting details, and truncation of long names.
- How the UI state is structured internally.
