# Todo

Improvement ideas for Red Text Editor, roughly in order of value per effort.
Last updated 2026-11-19.

## High priority (daily use)

- [x] **Command Palette** (`Ctrl+Shift+P`) and **Quick Open** (`Ctrl+P`) —
  done 2026-11-04 (`src/palette.rs`), hand-checked. Spec: `docs/superpowers/specs/2026-11-03-command-palette-design.md`,
  plan: `docs/superpowers/plans/2026-11-03-command-palette.md`.
- [x] **File operations in the Explorer** — done 2026-11-04
  (`src/file_ops.rs`): right-click New File, New Folder, Rename, Delete
  (to the Trash), Reveal in Folder; names typed inline; New File / New
  Folder buttons in the header and nested `a/b.rs` names added. Later:
  F2 / Delete keys (needs a selected row).
- [x] **Restore session** — done 2026-11-03 (`src/session.rs`): folder,
  saved tabs and the active tab.
- [x] **Caret and scroll position per tab in the session** — done 2026-11-06
  (`src/session.rs`): each restored tab reopens at its caret and vertical
  scroll offset; the frame records both, the session saves them per file.
  A tab of an older session, saved without positions, opens at the top.
- [x] **Reload when a file changes on disk** — already there:
  `check_files_on_disk` polls on focus and every few seconds, reloads clean
  tabs and flags dirty ones with a conflict prompt.
- [x] **Font zoom** — done 2026-11-06 (`src/zoom.rs`): `Ctrl +` / `Ctrl -` /
  `Ctrl+0`, `Ctrl` + scroll, and View → Zoom. One editor font size, kept in
  storage; it feeds `FontId::monospace` and the layout cache. The status bar
  shows the size as a percentage when it is not the default one.
- [x] **Drag and drop** — done 2026-11-06 (`src/drop.rs`): files dropped on
  the window open in tabs and a folder opens as the workspace; folders are
  handled first, so the files dropped beside one land in it. A hint is
  painted over the window while files hover it.

## Editing experience

- [x] **Auto-indent and auto-close** — done 2026-11-04 (`src/auto_edit.rs`):
  Enter keeps the indentation (one level deeper after `{ ( [`, `{|}` splits
  into three lines); brackets and quotes pair, wrap a selection, step over
  a typed closer; Backspace removes an empty pair. Later: step over only
  auto-inserted closers, as VS Code does.
- [x] **Bracket matching** — done 2026-11-04 (`src/brackets.rs`): the pair
  at the caret gets a thin box; `Ctrl+Shift+\` (Edit → Go to Bracket) jumps
  to it. Plain scan: brackets in strings and comments are not told apart.
- [x] **Code folding** — done 2026-11-04, released in v0.8.0
  (`src/folding.rs`): fold blocks by indentation; gutter chevrons, a `⋯`
  marker, Fold / Unfold (`Ctrl+Shift+[` / `]`), Fold All, Unfold All.
- [x] **Indent guides** — done 2026-11-06 (`src/indent_guides.rs`): a thin
  line per indent level, read off the laid-out rows, so wrapped and folded
  rows are skipped. View → Indent Guides, on by default.
- [x] **Render whitespace** — done 2026-11-06 (`src/whitespace.rs`): faint
  dots for spaces and arrows for tabs, over the visible rows only.
  View → Render Whitespace, off by default.
- [x] **Split editor** — done 2026-11-06 (`Ctrl+\`, View → Split Editor):
  the same document in two views side by side, each with its own caret,
  scroll and layout cache; typing goes to the view with the keyboard.
  Still to do: two *different* tabs side by side, and dragging the seam.
- [ ] **Multi-cursor / column select** — `Ctrl+D` exists, but egui's
  `TextEdit` has no multi-cursor; needs a custom text widget. Later.
- [x] **Snippets** — done (`src/snippets.rs`, `src/auto_edit.rs`): a short
  prefix + `Tab` expands boilerplate (`fn` in Rust, `html:5` in HTML, etc.)
  with `$0` caret placement and preserved indentation.

## Git

- [x] **Diff view** — done 2026-11-06 (`src/diff_view.rs`): side by side in
  place of the editor, the document (unsaved edits too) vs HEAD
  (`Ctrl+Shift+D`) or vs a picked file; step between changes, double-click
  to jump. Later: word-level highlights inside changed lines, editing on
  the right side, folding unchanged runs.
- [x] **Gutter diff popup** — done 2026-11-06: click a change marker for the
  old/new lines with Revert Change (editor only) and Stage Change (index
  only, via `hash-object` + `update-index`), plus next/prev change buttons
  and Command Palette entries (`git.next_change` / `git.prev_change`). Hunks
  are taken against HEAD; staging re-diffs against the index. Later: Unstage.
- [x] **Overview ruler** — done (`src/editor_view.rs`): marks on the
  scrollbar for find matches, bookmarks and git changes.

## Languages and tooling

- [ ] **Agent panel (ACP)** — stage 1 merged 2026-11-18 (`src/acp/`,
  `src/agent_panel.rs`): any Agent Client Protocol agent from Settings →
  Agent, chat with streaming, Stop, New Session, sign-in, Restart;
  `Ctrl+Shift+A`. Spec: `docs/superpowers/specs/2026-11-18-acp-agent-panel-design.md`,
  plan: `docs/superpowers/plans/2026-11-18-acp-agent-panel-stage1.md`.
  - [ ] **Hand check** (all stages 2-6 are done; this is what is left) with a real agent (`npx @zed-industries/claude-code-acp`
    or `gemini --experimental-acp`): the checklist in Task 10 of the plan.
  - [x] **Stage 2** — done 2026-11-19 (`src/agent_cards.rs`,
    `src/acp/model.rs`): tool-call cards merged by id with diffs and
    location links, permission cards answering with the chosen option
    (Stop / new session answer `cancelled`), plan checklist; new strings
    are English in all five language files until stage 6.
  - [x] **Stage 3** — done 2026-11-19 (`src/acp/fs.rs`,
    `src/agent_edits.rs`): `fs/read_text_file` / `fs/write_text_file`
    through the open buffers (workspace-bounded, answered on the UI
    thread), writes leave the tab unsaved, unsaved badge with Diff / Save
    on the card and Save All Agent Edits in the header.
  - [x] **Stage 4** — done 2026-11-19 (`src/acp/terminals.rs`): the agent
    runs commands in pipe-based terminals Red owns (create / output /
    wait_for_exit answered later by a watcher thread / kill / release,
    bounded UTF-8-safe buffer), live output in tool cards (12 rows,
    follows the end), all killed on New Session, Restart, exit and drop.
  - [x] **Stage 5** — done 2026-11-19 (`src/acp/context.rs`): `@` (typed
    or button) opens a Quick Open-style file picker that adds removable
    chips; Add Selection to Agent (Ctrl+Shift+L, palette, editor menu)
    attaches path and line range; file chips send as `ResourceLink`,
    selections as `Resource` (text when embedded context is off).
  - [x] **Stage 6** — done 2026-11-19: the stage 2-5 strings translated
    in id, es, de and zh; Agent panel section in README (en, id); draft
    release notes in `docs/releases/v0.10.0.md` (version not bumped).
  - [x] **Spec drift** — done 2026-11-19: the spec now describes `Phase`,
    the pending map in `Client` and the in-thread fake agent.
  - Known gaps from review:
    - Windows: `npx` is `npx.cmd`; resolve PATHEXT before spawning (type
      `npx.cmd …` meanwhile). The process tree is only killed while the
      direct child runs (a Job Object would fix it).
    - Editor shortcuts (Alt+Up, Ctrl+/, Ctrl+D…) still act on the document
      while the agent prompt has focus.
- [x] **Minimal LSP client** — done (`src/lsp.rs`, `src/problems_panel.rs`):
  diagnostics (squiggles + Problems panel), Go to Definition (`F12`),
  Hover, Rename Symbol (`F2`), and Quick Fix / Code Actions (`Ctrl+.`).
- [x] **Outline for more languages** — done 2026-11-06 (`src/symbols.rs`):
  JavaScript / TypeScript (classes, members, functions, arrow functions,
  interfaces, types, enums, namespaces), C / C++ (functions, methods,
  structs, classes, enums, namespaces, typedefs, `using`, `#define`) and
  Markdown headings (Go to Symbol only; Go to Definition stays code-only).
- [x] **Several Console terminals** — done 2026-11-18 (`src/console_panel.rs`):
  New terminal (`Ctrl+Shift+\``) opens another shell tab, labelled
  Terminal N, each killed on its own, plus shell selector (`bash`, `zsh`,
  `fish`).

## Settings

- [x] **Auto-save** — done 2026-11-06: File → Auto Save (off by default),
  kept in storage. Every dirty file with a path is written after a one
  second pause in the typing, and when the window loses focus; a file
  another program changed waits for the conflict dialog.
- [x] **Settings** — done 2026-11-06 (`src/settings.rs`,
  `src/settings_window.rs`): `Ctrl+,` / File → Settings… opens a window with
  tab size, insert spaces, trim trailing whitespace and format on save
  (explicit saves only, not auto-save), plus font size, theme, indent
  guides, render whitespace, auto save and interface language. The
  document's own indentation still wins; the setting is the fallback. Tab
  / Shift+Tab indent and outdent the selected lines. egui draws a `\t`
  four columns wide whatever the tab size.

## Tech debt

- [x] **Clippy on tests** — fixed: `cargo clippy --all-targets -- -D warnings`
  is clean and gated in `.github/workflows/ci.yml`. Most files are not yet
  `cargo fmt`-enforced.
- [ ] **Flaky test** — `app::tests::test_spawn_window_starts_a_process_or_reports_why_not`
  failed once in a full run and passed alone; it runs `current_exe()`, so
  a shared or busy target dir may be the cause.
- [x] **Split `src/app.rs`** — done 2026-11-03: 7,092 → 4,812 lines;
  `shortcuts.rs`, `menus.rs`, `status_bar.rs`, `console_panel.rs`,
  `editor_view.rs`. Then 2026-11-19: 7,049 → 6,102 lines; `disk.rs` (poll
  and reload on disk change, the conflict choice) and `git_actions.rs` (poll
  git, gutter marks, SCM and Git Graph actions, the confirm dialog, the hunk
  popup and the diff view), each with its tests. Left for later: `update`
  itself (the `ui` frame, ~770 lines).

## Suggested order

Splitting `src/app.rs`, then the minimal LSP client.
