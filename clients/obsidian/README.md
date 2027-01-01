# Kwiry Search (Obsidian plugin)

Kwiry Search has three backend profiles. **Daemon** provides lexical (BM25), semantic (local embeddings), and hybrid (RRF) retrieval over registered trees. **In-plugin · Lexical** performs active-vault lexical retrieval inside desktop Obsidian through portable Kwiry Rust plus official SQLite FTS5-WASM, without a daemon or token file. The profiles never silently fall back into one another.

The presentation plugin does not own parsing, chunking, ranking, authorization, or index behavior. Project-owned Rust and engine adapters retain those responsibilities in the desktop profiles. **Workspace search** (called host search in this document) is provisional and delegates them to the host.

## Current requirements

- **Daemon** profile: a running kwiry daemon (`kwiry serve` provides lexical search only; add `--semantic` for semantic and hybrid modes).
- **Obsidian mobile app:** a sync plugin in the app that offers host search. No such plugin is available yet, so Kwiry loads there but cannot search. See [Obsidian mobile app](#obsidian-mobile-app).
- **In-plugin · Lexical:** desktop Obsidian; no daemon or token file; supported multi-format extraction, with HTML on by default and PDF and Excel off by default.

## Host search (provisional)

The plugin follows the host services contract (the slot and event names are frozen as of 2026-11-24 and kept in one module). At every start it looks once for a host slot on the window, and it listens for the host's "provider arrived" event for as long as it runs, looking again each time the event fires. There is no polling and no startup wait.

Until someone picks a backend in the settings tab, the backend is chosen automatically at every start and never saved: **Workspace search** when the host offers search version 1, otherwise **Daemon** where supported and **In-plugin · Lexical** elsewhere. If a host offering search appears later in the session, an automatic choice switches to host search for that session. A backend picked in the settings tab is saved and kept; a saved host choice without host search shows that host search is unavailable and never switches backends. Earlier builds that saved only an automatic host selection are treated as automatic.

Use **Kwiry Search: Search notes**, type one or more words, and press Enter or choose **Search**; nothing is searched while you type. If the first page has no results and no next page, **Try again without:** offers up to eight different words from your search, in order. Choose a word to remove it wherever it appears and search once with the remaining words. You can edit the shorter search in the field. The buttons appear only when at least two different words remain. The up and down arrow keys move between the field, the word buttons or results, and **Next page**. Enter activates the selected button or result, and Escape closes the dialog.

The modal shows one host-supplied group (a folder, named above its results) at a time, as plain text and in the host's order, with the host's constant notice. A host may search only some folders, so an empty result says only that nothing was found in the folder it names. It marks the words you typed where they appear in an excerpt, ignoring capitals and accents. The host does not say which words it matched, so the marks are only a reading aid. Opening a result asks the host to open it; the plugin does not resolve paths itself. A denial clears only the search that received it; when the host reports that access, the workspace or the page changed, or that it stopped offering search, every open host search modal clears its results. The plugin neither builds nor restores an index for this profile and does not keep a query or result history. Host search is modal-only: the cross-plugin API's `ready()` and valid `search()` calls reject with `backend_unavailable` while this profile is selected.

When a host slot exists, **In-plugin · Lexical** follows the host's local indexing policy: it builds in memory only (Workers allowed) with its persistent cache switched off, and it does not start at all when the policy refuses local indexing, showing which level decided. A slot without a policy service means memory only. Without a host slot nothing changes.

## Obsidian mobile app

In the Obsidian mobile app, Kwiry is only a client of host search. A sync plugin in the app sends the search to its server, and Kwiry shows the results. **No sync plugin offers this yet, so mobile search does not work today.** Until one does, Kwiry stays idle, and both the search dialog and the settings tab say that no sync plugin is offering search. If a provider appears later, Kwiry starts using it, even in a dialog that is already open.

- **No local index.** Kwiry never reads the vault to build an index on a phone and never starts an index Worker. In-plugin · Lexical is not offered there because its cache needs desktop file access, so the whole vault would be indexed again at every start. It also misses its added-memory target on desktop and has not been tested in a mobile webview.
- **No daemon.** The daemon needs a local connection and a token file, which the mobile app does not have.
- **Synced settings are safe.** A backend chosen on a desktop has no effect on the phone, and saving other settings on the phone does not change it.
- **Touch.** The dialog stays above the on-screen keyboard, the search field stays in view while you scroll, and you can tap anywhere on a result to open it.

These rules apply to the mobile app, not to narrow screens. A browser tab that runs Obsidian behaves like the desktop app, even in its phone layout.

The automated test runs the production bundle without Node, Electron, `process` or `Buffer`. It has not been tried on a real phone.

## In-plugin profile status

**In-plugin · Lexical** provides active-vault indexing, atomic publication, live create/modify/delete/rename reconciliation, progress, manual rebuild, bounded Worker recovery, and a validated disposable machine-local warm-start cache. Generated evidence meets the provisional build, warm-search, update-visibility, and event-loop targets but misses the provisional added-memory target; declared-reference-hardware measurement, private aggregate-only evidence, installed long-running quality, and explicit owner field acceptance remain pending. Passing automation and the narrow real-Obsidian WebDriver result-click proof are not owner acceptance.

Published scope:

- current open vault using Markdown, plain text, Base, Canvas, DOCX, Excalidraw, PDF, Excel, and standalone UTF-8 HTML (`.html`/`.htm`); HTML is on by default, while PDF and Excel are off by default. Unlike the standalone daemon, in-plugin search does not apply `.gitignore` or `.ignore` rules and indexes whatever supported files Obsidian exposes in the vault;
- HTML canonical titles use the normal title/display lane without becoming authored properties or body text; latent descriptions, chrome, and hidden text remain searchable, with no URL dereference, embedded-resource read, locator, or section-link navigation;
- one active FTS5 generation, optionally accelerated by a validated disposable cache outside the vault on machine-local storage;
- lexical mode only, with no semantic/hybrid fallback;
- one shared-Rust-owned bounded exploratory partial pass for fully supported ordinary queries with at least two useful optional terms, activated only when prior authorized standard lanes reach fewer than 20 distinct sources; required identifier anchors remain mandatory, optional terms use the same bounded prefix expansions as standard lanes when available (otherwise their analyzed exact form), at least one optional alternative must match, and partial or mixed result quality is disclosed in the search status;
- a 100 ms trailing-edge typeahead scheduler with at most one active backend request and one replaceable latest pending request, preventing obsolete synchronous Worker searches from accumulating;
- retrieval stops after the fixed 512-unique-candidate window fills, and when the fixed 100-section source-discovery response window comes back full, the query-free search status discloses that additional sources may be unobserved beyond that window, independent of both the source-row limit's exact omission count and candidate-window completeness;
- explicit backend selection rather than automatic daemon failover;
- active-vault create/modify/delete/rename reconciliation;
- explicit `strict_hash` or metadata-audit freshness behavior with stale/reconciling disclosure;
- published recursive typed property projection as disposable derived state, not used for lexical eligibility, scoring, or ranking;
- separately reviewed future relevance phases for recency, property ranking, folder hierarchy, and named profiles.

See [`../../docs/design/obsidian-lite.md`](../../docs/design/obsidian-lite.md), [`../../docs/roadmap/desktop-obsidian.md`](../../docs/roadmap/desktop-obsidian.md), the Gate 1 [`../../bench/fts5-wasm/README.md`](../../bench/fts5-wasm/README.md) evidence, and the Gate 2 [`../../bench/fts5-wasm-obsidian-probe/README.md`](../../bench/fts5-wasm-obsidian-probe/README.md) automation and field record.

## Network and privacy disclosure

- In **Daemon** mode, the plugin communicates only with a configured literal loopback HTTP origin, using Obsidian's `requestUrl` for `POST /v0/search`, `GET /v0/status`, and `GET /v0/health`.
- In **In-plugin · Lexical** mode, the embedded Worker has no network, filesystem/OPFS persistence, helper-Worker, daemon URL, or daemon-token capability.
- A main-thread machine-local cache port outside the vault owns the published disposable warm-start cache; the Worker receives/returns only bounded validated generation bytes.
- Daemon search queries are sent only to the selected local daemon. In-plugin queries remain inside the Worker and are never written to the cache. Host search queries go only to the host capability; the plugin does not record or export them, result content, or continuation tokens.
- The daemon bearer token is read from a bounded regular non-symlink file immediately before each authenticated request and is never stored in plugin data, sent to the Worker, logged, or displayed.
- No telemetry of any kind.

## Install via BRAT

1. Install [BRAT](https://github.com/TfTHacker/obsidian42-brat) from Community plugins.
2. Run **BRAT: Plugins: Add a beta plugin for testing (with or without version)** and enter `cybersader/kwiry`.
3. Select the intended released version; no GitHub token is required for this public repository.

BRAT installs `main.js`, `manifest.json`, and `styles.css` from each versioned GitHub release. Beta.15 contains both explicit Daemon and In-plugin · Lexical profiles in the production plugin. The earlier isolated `cybersader/kwiry-fts5-wasm-probe` remains historical compatibility evidence; it is not the production host and was not itself owner acceptance of the published profile.

## Setup

1. In **Settings → Kwiry Search**, choose **In-plugin · Lexical**, **Daemon**, or **Workspace search** (when offered).
2. For In-plugin · Lexical, configure any desired supported extractors. HTML is enabled by default; PDF and Excel are disabled by default. No daemon or token is required.
3. For Daemon, start `kwiry serve` (lexical search only) or `kwiry serve --semantic` (lexical, semantic, and hybrid), configure the literal-loopback URL and token path, and map the current vault for local open actions. Without `--semantic`, the search dialog automatically uses Lexical mode, while cross-plugin API calls use the configured default search mode (`hybrid` by default) and fail with `mode_unavailable` until you either enable `--semantic` or change the default search mode to `lexical`.
4. Run **Kwiry Search: Search notes**. In the Daemon and In-plugin profiles, `Tab` cycles only modes supported by the selected profile. `Enter` opens a grouped source generally; `Ctrl+L` toggles between Sources and that source's already returned sections, where `Enter` opens the exact selected heading, view, or PDF page. `Ctrl+H` remains a compatibility return to Sources, and `Ctrl+Enter` opens the selected target in a new tab.

File previews use Obsidian's core **Page preview** plugin. Enable it, then hold `Ctrl` (Windows/Linux) or `Cmd` (macOS) while hovering a source or section row; native Page preview preferences can override the modifier requirement for Kwiry Search. Both row types request the whole file, not a heading, PDF page, or sheet; supported preview formats depend on Obsidian.

In-plugin · Lexical builds, restores, and reconciles the current vault locally. Daemon results may include registered trees outside the current vault; those results remain searchable but show a factual notice instead of opening locally.

## Public search API for other plugins

Any Obsidian plugin can use `app.plugins.plugins["kwiry-search"]?.api`. Check
`api?.version === 1` before calling it, and catch rejected promises. The exported
TypeScript contract and `KwiryApiError` live in [`src/public-api.ts`](src/public-api.ts):

```ts
interface KwirySearchApiV1 {
  readonly version: 1;
  ready(): Promise<void>;
  search(query: string, opts?: { limit?: number }): Promise<
    Array<{ path: string; score: number; heading?: string }>
  >;
}

const api = app.plugins.plugins["kwiry-search"]?.api;
if (api?.version === 1) {
  try {
    await api.ready();
    const hits = await api.search("pear blossoms", { limit: 30 });
    // Consume hits in backend order; paths are relative to the current vault.
  } catch (error) {
    // Cross-plugin bundles should inspect error.name === "KwiryApiError"
    // and error.code rather than rely on instanceof across bundle boundaries.
  }
}
```

- **Versioning:** additive changes retain `version: 1`; breaking changes require a
  new API version. The API version is independent of the plugin release version.
- **Backend and mode:** uses the same backend manager as the search modal, without
  starting another backend or index. In-plugin uses lexical; Daemon uses the
  configured default search mode. Unsupported modes reject, never fall back.
- **Current-vault scope:** Daemon requires the existing current-vault mapping
  (`daemonCurrentVaultId`) and sends that vault ID as a search filter. The modal's
  optional registered-tree filter is not used: this API has no cross-vault result
  identity. Invalid or foreign-vault hits reject rather than masquerade as local
  paths. In-plugin already searches only the active vault.
- **Readiness:** `ready()` checks current availability, including mode and mapping.
  Before backend activation or while no searchable generation exists, it rejects;
  it does not poll or wait indefinitely for an index build. Retry after the backend
  becomes ready. A rebuild with an existing searchable generation is allowed.
  Readiness is a snapshot, so `search()` checks again and can still reject.
- **Inputs and limits:** queries must be non-empty strings (whitespace-only is
  invalid). Limit defaults to 20; finite numeric values are floored and clamped to
  **1–100**. Non-finite or non-numeric limits and malformed options reject.
- **Results:** section hits in engine order, without grouping, deduplication, or
  reranking; a file may appear more than once. Scores are backend-owned and are not
  comparable across modes/backends. `heading` is the final Markdown section
  heading when present. Each hit is frozen and the array is a fresh defensive copy.
  An empty array means a successful search with no matches, never a hidden error.
- **Read-only lifecycle:** no vault writes, settings changes, or credentials are
  exposed. Calls through retained API references reject after plugin unload;
  in-flight results are also refused if the plugin unloads or the backend changes.

Every rejection is a named `KwiryApiError` with a stable `code` and a safe message:

| Code | Meaning |
|---|---|
| `invalid_query` | Non-string/empty input, or the backend rejects query syntax. |
| `invalid_options` | Malformed options or non-finite/non-numeric limit. |
| `backend_unavailable` | No selected backend, unreachable daemon, or disposed/unavailable backend. |
| `index_not_ready` | No searchable index exists yet. |
| `mode_unavailable` | Configured mode is unsupported or could not be honored. |
| `vault_mapping_required` | Current vault is not mapped to the daemon. |
| `invalid_result` | Unsafe path, foreign/stale hit, or invalid score. |
| `backend_changed` | Backend changed during the call; retry against the new backend. |
| `plugin_unloaded` | Plugin unloaded; reacquire the API after enabling it again. |
| `search_failed` | Other backend failure; raw internal error details are not exposed. |

## Development

Prerequisites include Rust 1.95.0, `wasm32-unknown-unknown`, `wasm-bindgen-cli` 0.2.126, and Node 22 or 24.

```bash
npm install
npm run dev        # development two-WASM build
npm test           # ordinary tests in parallel; WASM-heavy files in bounded groups
npm run build      # typecheck + deterministic production main.js
npm run evidence          # strict aggregate Gate 5 automation evidence
npm run corpus:smoke       # deterministic moderate generated-corpus smoke
npm run performance:gate5  # full 10k/~50 MiB generated Node-Worker capture
npm run test-vault -- /absolute/path/to/empty-vault [--profile functional|performance]
npm run test-vault:smoke    # functional package install/refusal/hash smoke
npm run verify              # complete non-field plugin verification sequence
```

`npm test` keeps ordinary test files at Vitest's normal parallelism, runs lexical conformance alone, and limits the six tests that build Rust adapters to two workers. This prevents independent test forks from launching enough concurrent `wasm-bindgen` processes to monopolize a development workstation while preserving fast execution for lightweight tests. `npm run test:d5c` uses the same two-worker ceiling for its build-heavy path.

Copy or symlink `main.js`, `manifest.json`, and `styles.css` into `<vault>/.obsidian/plugins/kwiry-search/`, then enable the plugin. The [Hot-Reload plugin](https://github.com/pjeby/hot-reload) makes iteration painless.

## License

GPL-3.0-only — see [LICENSE](LICENSE). Bundled Rust, wasm-bindgen, SQLite wrapper/core, and Omnisearch provenance are recorded in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md), with the Apache 2.0 text under [`licenses/`](licenses/). The kwiry daemon remains a separate program reached only over HTTP and carries its own license.
