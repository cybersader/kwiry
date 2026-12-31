<p align="center">
  <img src="docs/logo/kwiry-graphite.svg" width="120" alt="Kwiry rounded-pixel search logo with graphite K">
</p>

<h1 align="center">kwiry</h1>

<p align="center">
  <strong>K</strong>nowledge <strong>W</strong>orkspace <strong>I</strong>nformation <strong>R</strong>etrieval <strong>Y</strong>oke — pronounced <em>“query”</em><br>
</p>

<p align="center">
  <a href="https://github.com/cybersader/kwiry/actions/workflows/ci.yml"><img src="https://github.com/cybersader/kwiry/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="MIT or Apache-2.0 license">
  <img src="https://img.shields.io/badge/Obsidian%20plugin-GPL--3.0--only-7c3aed.svg" alt="Obsidian plugin: GPL-3.0-only">
  <img src="https://img.shields.io/badge/Rust-000000.svg?logo=rust&logoColor=white" alt="Rust">
</p>

<p align="center">
  <strong>Local-first search for the knowledge you already own.</strong><br>
  In the desktop sidecar profile, kwiry combines Tantivy BM25, fully offline ONNX embeddings, and RRF hybrid ranking in one Rust binary — nothing leaves your machine, and no cloud API is required. Point it at a supported source tree, not just an Obsidian vault, then search through its watching daemon, authenticated HTTP API, or BRAT-installable Obsidian client. The explicit **In-plugin · Lexical** profile uses portable Rust plus official SQLite FTS5-WASM for desktops that cannot run a daemon. It supports Markdown, plain text, Base, Canvas, DOCX, Excalidraw, PDF, Excel, and standalone UTF-8 HTML (`.html`/`.htm`); PDF and Excel are off by default, while HTML is on by default. It also provides a disposable machine-local warm start. Property projection and grouped UX are published, while ranking, daily-drive, and distribution acceptance remain pending. Enterprise deployments use the separate OpenClast profile and its governed server-to-server boundary.
</p>

---

A single Rust binary provides:

- **Lexical search** (Tantivy BM25) over heading-split section chunks
- **Semantic search** (local ONNX embeddings, bge-small-en-v1.5, fully offline) — opt-in via `serve --semantic`
- **Unfinished words**: from three letters on, word search also tries words from your own notes that start with what you typed. It tries up to 16 for each word, and prefers those that appear in a file name, title, or alias
- **Hybrid ranking** (reciprocal rank fusion over both legs)
- A **watching daemon** with authenticated HTTP API, incremental hash-based updates, rename/delete correctness, and boot reconciliation for offline changes
- A **disposable index**: files are the sole source of truth; all derived state rebuilds from nothing, deterministically
- A published **In-plugin · Lexical** Obsidian profile using portable Rust and official SQLite FTS5-WASM, with HTML supported and on by default and only PDF and Excel off by default

## Quick start

Native installers are not published yet. Build the binary from source, then use the guided setup on native Windows or Linux:

```bash
cd daemon
cargo build --release -p kwiry
./target/release/kwiry setup
```

On Windows, run `target\release\kwiry.exe setup`. The wizard asks for a tree, a stable ID, whether to enable semantic search, and final confirmation. It prepares the index, installs a least-privilege per-user background service, starts it, and verifies authenticated readiness. WSL lifecycle setup is intentionally rejected; manual development commands remain available there.

Preview an automation-safe plan without changing anything:

```bash
./target/release/kwiry setup /absolute/path/to/notes --id notes --no-semantic --dry-run --json
```

See [the setup guide](docs/setup.md) for Windows Task Scheduler behavior, Linux `systemd --user`, semantic first-run costs, JSON automation, service lifecycle commands, readiness checks, and recovery.

For development or unsupported lifecycle environments, the original explicit flow remains available:

```bash
cargo run -p kwiry -- vault add --id notes --path /absolute/path/to/notes
cargo run -p kwiry -- index
cargo run -p kwiry -- search "your query"
cargo run -p kwiry -- serve --semantic
```

This covers the daemon only. By default, the standalone daemon indexes all nine supported formats (Markdown, plain text, Base, Canvas, DOCX, Excalidraw, PDF, Excel, and standalone UTF-8 HTML), whereas in-plugin search keeps PDF and Excel off by default. During desktop indexing, Kwiry skips files matched by `.ignore` files in the vault or its parent folders, and inside a Git repository it also follows `.gitignore` files up to the repository root, `.git/info/exclude`, and the global Git ignore file (outside a Git repository, `.gitignore` does not apply, while `.ignore` always applies). In-plugin search does not apply `.ignore` or `.gitignore` rules and indexes whatever files Obsidian exposes in the vault. Both `/v0/status` (`ignore_rules`) and `kwiry index` report when ignore rules are active; to have a skipped note searched anyway, add a `!path` negation rule, remove the matching ignore rule, or keep the vault outside a Git repository. For prerequisites and the full local test set (daemon plus the Obsidian client), see [`CONTRIBUTING.md`](CONTRIBUTING.md).

## Documentation

Start with the orientation layer, then follow links to the canonical contract and delivered behavior:

- [`docs/product-map.md`](docs/product-map.md) — product vision, component relationships, trust profiles, search modes, and intended end state
- [`ROADMAP.md`](ROADMAP.md) — desktop and identity-governed delivery tracks, current review boundary, and planned sequencing
- [`CONTRACT.md`](CONTRACT.md) — binding product invariants, interfaces, and authorization commitments
- [`docs/setup.md`](docs/setup.md) — guided setup, automation, per-user service lifecycle, and recovery
- [`docs/vertical-1.md`](docs/vertical-1.md) — deterministic lexical index and query core
- [`docs/vertical-2.md`](docs/vertical-2.md) — daemon, watcher, authentication, and incremental correctness
- [`docs/vertical-3.md`](docs/vertical-3.md) — local semantic and hybrid search
- [`docs/openclast-ig1.md`](docs/openclast-ig1.md) — identity-governed OpenClast lexical gateway and operator configuration
- [`docs/checkroom.md`](docs/checkroom.md) — `kwiry checkroom`, the offline preflight that reports whether a room would receive its publication label, its reason classes, and the section and heading-path definitions
- [`clients/obsidian/README.md`](clients/obsidian/README.md) — published Daemon and In-plugin · Lexical behavior, installation, formats, and privacy boundaries
- [`docs/design/obsidian-lite.md`](docs/design/obsidian-lite.md) — in-plugin architecture, historical feasibility gates, published beta.15 baseline, and remaining acceptance gates
- [`bench/fts5-wasm/README.md`](bench/fts5-wasm/README.md) — verified standalone official SQLite FTS5-WASM Gate 1 evidence and limitations
- [`bench/fts5-wasm-obsidian-probe/README.md`](bench/fts5-wasm-obsidian-probe/README.md) — one-file Gate 2 automation, public frozen releases, field evidence, and accepted verdict
- [`docs/roadmap/desktop-obsidian.md`](docs/roadmap/desktop-obsidian.md) — D5 status, including published property projection and grouped UX plus pending ranking/daily-drive/distribution acceptance

Optional, maintainer-only: serve the repository documentation and logo previews without GitHub. Contributors don't need this; the tailnet modes require Tailscale.

```bash
./scripts/serve-docs.sh local      # localhost only
./scripts/serve-docs.sh tailnet    # direct tailnet HTTP on port 32190
./scripts/serve-docs.sh tailscale  # tailnet HTTPS mounted at /kwiry
./scripts/serve-docs.sh unmount    # remove only the /kwiry HTTPS mount
```

All modes serve a temporary export of the last commit's root Markdown files, `docs/`, and tracked files linked or embedded by those pages. Relative paths stay intact. Untracked and ignored files, symlinks, and unrelated source files are excluded; uncommitted edits are not shared. The export is removed when the server exits. The script requires Git, Python 3, and miniserve.

Local mode binds to `127.0.0.1` only. Direct tailnet HTTP binds only to the machine's Tailscale IPv4 and IPv6 addresses where present, and refuses to start without a valid Tailscale address. HTTPS mode uses a loopback server behind Tailscale Serve, preserves any existing root proxy, and removes its `/kwiry` mount when the session exits. Tailnet access follows your Tailscale access rules; these modes do not open a listener on Wi-Fi or Ethernet addresses. Set `KWIRY_DOCS_PORT` to override port `32190`.

## Repository layout

| Path | Contents | License |
|---|---|---|
| `daemon/` | Rust workspace: `kwiry-core` library + `kwiry` binary | [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE) |
| `clients/obsidian/` | Obsidian client with published Daemon and In-plugin · Lexical profiles; D5C ranking and D5D daily-drive/distribution acceptance remain pending | [GPL-3.0-only](clients/obsidian/LICENSE) |
| `fixtures/vault/` | CI fixture vault for determinism tests | MIT OR Apache-2.0 |
| `bench/` | Standalone runtime, storage, WASM feasibility, and compatibility probes | Per-package license; see each benchmark or probe |

Unless a path contains its own license notice, repository content outside `clients/obsidian/` is dual-licensed under MIT or Apache-2.0 at your option (the Rust convention; Apache-2.0 adds an express patent grant). Compatibility probes that bundle GPL-covered plugin code carry their own license. Unless you state otherwise, any contribution you submit follows the license of its target path, per Apache-2.0 §5 where applicable.

The accepted responsive logo system and preserved design archive live in [`docs/logo/`](docs/logo/README.md): the untouched mark is used at 64px and below, while the graphite-K mark is used at 96px and above.

The Obsidian plugin is GPL-3.0-only and may port code from [Omnisearch](https://github.com/scambier/obsidian-omnisearch) by Simon Cambier. The plugin has explicit Daemon and In-plugin · Lexical profiles; the latter packages portable dual-licensed Rust preparation code plus official SQLite FTS5-WASM behind the GPL plugin. No GPL plugin code moves into the daemon or core.

## Design invariants

1. Authorization precedes retrieval — candidate generation, scoring statistics, hydration, and future fusion/traversal are constrained before results exist.
2. Files are the sole source of truth — every byte of index state is derivable from the vault.
3. Explicit host profiles never fall back into one another: the desktop sidecar uses its loopback token, in-plugin lite uses a direct project-owned worker interface, and OpenClast uses short-lived signed search capabilities.
4. Presentation clients are dumb — project-owned hosts own retrieval. Native hosts use Rust adapters; constrained in-plugin mode uses portable Rust preparation/query planning plus an application-owned Worker binding fixed operations to official SQLite FTS5-WASM.
5. The engine is an implementation detail — Tantivy, official SQLite FTS5-WASM, sqlite-vec, and fastembed live behind project-owned adapters and models.
6. No algorithm authorship — scoring, ANN, tokenization, and embeddings are imported; RRF fusion is the one permitted formula.
