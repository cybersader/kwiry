# Kwiry roadmap

This roadmap describes product sequencing and owner-review gates. It does not replace [`CONTRACT.md`](CONTRACT.md), and it does not treat every planned capability as already committed or implemented.

Kwiry has two related tracks:

- **Desktop/local delivery** establishes useful retrieval for a single local user and clients such as Obsidian.
- **Identity-governed delivery (`IG-N`)** proves that the same capabilities can operate safely for multiple enterprise subjects and agents through OpenClast.

An IG label is a security sequencing gate, not a product exclusion. Semantic search, hybrid ranking, MCP, connectors, and agent access remain part of the intended system even when an earlier governed checkpoint exposes only lexical search.

## Status vocabulary

- **Contractual** — explicitly owner-approved and binding in `CONTRACT.md`; later implementation review does not reopen the invariant.
- **Delivered** — implemented, verified, and available as part of the current product baseline; separately named field-quality or daily-use acceptance may still remain open.
- **Implemented, review pending** — built and verified, but awaiting the named owner checkpoint.
- **Planned** — intended sequencing with no claim that the feature exists.
- **Research** — direction is being evaluated and is not yet a product commitment.
- **Deferred** — intentionally outside the current gate.

## Desktop and local retrieval

### D1 — deterministic lexical core — Delivered

- Register Markdown and text trees.
- Deterministic discovery, parsing, heading-aware chunks, and chunk IDs.
- Tantivy lexical indexing and direct CLI search.
- Disposable rebuildable index state.

See [`docs/vertical-1.md`](docs/vertical-1.md).

### D2 — daemon and live reconciliation — Delivered

- Authenticated loopback HTTP.
- File watching, incremental updates, rename/delete correctness, and boot reconciliation.
- Stable health, status, and search behavior.

See [`docs/vertical-2.md`](docs/vertical-2.md).

### D3 — local semantic and hybrid retrieval — Delivered; field acceptance remains iterative

- Local bge-small-en-v1.5 embeddings through fastembed.
- sqlite-vec exact nearest-neighbor retrieval.
- Reciprocal-rank fusion for hybrid search.
- Explicit mode availability and lexical failure isolation.

See [`docs/vertical-3.md`](docs/vertical-3.md).

### D4 — guided setup and native per-user lifecycle — Delivered

- Guided setup and automation-safe dry runs.
- Windows Task Scheduler and Linux `systemd --user` lifecycle support.
- Readiness checks, recovery, and uninstall behavior.

Native installers and packages are still planned. See [`docs/setup.md`](docs/setup.md).

### D5A — daemon-backed Obsidian client — Delivered beta

- BRAT-installable desktop client for a running local daemon.
- Query modal, result rendering, status indication, and explicit lexical, semantic, and hybrid selection.
- The token is read on demand and never persisted by the plugin.

### D5B — no-daemon in-plugin lexical host — Published; owner field acceptance pending

- The explicit **In-plugin · Lexical** profile is published alongside **Daemon** for desktops where policy or device constraints prohibit a native daemon. It searches the active vault across Markdown, plain text, Base, Canvas, DOCX, Excalidraw, PDF, Excel, and standalone UTF-8 HTML (`.html`/`.htm`). HTML is enabled by default; PDF and Excel are the only default-off formats.
- The first path proved thread-free fresh Tantivy indexes can run in WASM, but Tantivy 0.26.1's normal `IndexWriter` failed while spawning its segment-updater thread. The hard gate stopped before a fork or production integration.
- The isolated official SQLite FTS5-WASM Gate 1 passed: the pinned runtime, FTS5 behavior, external-content synchronization, weighted BM25, query/excerpt behavior, transactional source replacement, rollback, integrity, and repeated close lifecycle were verified.
- The separate one-file compatibility probe now passes automated packaging, protocol, real-Worker, privacy, corruption, deterministic-build, and 25-cycle lifecycle checks. CI enforces the Gate 1 baseline plus Gate 2 checks on Node 22 and 24. See [`bench/fts5-wasm-obsidian-probe/README.md`](bench/fts5-wasm-obsidian-probe/README.md).
- Automation reported `READY_FOR_FIELD_TEST`; the owner then accepted Gate 2 after frozen BRAT `0.0.1` installation and ten runs, update to `0.0.2`, full restart/rerun, rollback to `0.0.1`, and final rerun all passed under desktop Obsidian. BRAT's add-plugin modal remained open after successful installation and was accepted as a non-blocking upstream UI defect. A separate filesystem hash of the installed copies was not recorded; exact release hashes, versions, public delivery, and execution were verified.
- Portable Rust Gate 3 and backend-neutral production integration Gate 4 are owner-accepted GO.
- Beta.15 publishes bounded active-vault build/reconciliation, deterministic functional/performance corpora, exact-Worker evidence, disposable-vault packaging, and separated candidate/publication workflows.
- Generated runtime evidence meets the provisional build, warm-search, update-visibility, and event-loop targets but misses the 300 MiB added-memory target; installed startup/progress, declared-reference-hardware measurement, and owner field acceptance remain pending.
- The owner-authorized machine-local disposable cache is published with explicit stale/reconciling warm start, implemented `strict_hash` and `metadata_audit` bases, and preservation of the complete active generation when a replacement rebuild is incomplete. `producer_manifest` remains unimplemented architecture. Publication and the narrow real-Obsidian WebDriver result-click proof are regression evidence, not owner field or daily-drive acceptance.

See the historical Tantivy evidence in [`bench/tantivy-wasm/README.md`](bench/tantivy-wasm/README.md) and the selected sequence in [`docs/design/obsidian-lite.md`](docs/design/obsidian-lite.md).

### D5C — relevance signals and configuration — Lexical-v2 field policy accepted for beta.27

- Beta.15 publishes open recursive typed Obsidian properties/frontmatter as disposable derived state in native Tantivy and in-plugin SQLite. The property bag remains excluded from ordinary lexical eligibility and scoring.
- The owner-approved 2026-08-24 amendment admits `lexical-v2` as the default desktop, in-plugin, and OpenClast lexical profile, with shared-Rust field-coherent text proofs, bounded cross-lane collection, and judged source-identity-over-body ordering. `lexical-v1` remains an explicit compatibility identity.
- Beta.27 admits one strict leading `in:<field>` scope and one fixed leading `><field>` emphasis over the closed fields `name`, `filename`, `title`, `alias`, `heading`, `tag`, and `body`. The versioned profile owns the internal fixed values; arbitrary numeric boosts and sliders remain excluded.
- Lexical accepts scope and emphasis. Hybrid accepts emphasis on its lexical leg and embeds stripped query text, but rejects strict scope. Semantic-only rejects lexical controls. Unsupported combinations fail explicitly without fallback.
- Open-default property projection does not authorize unrestricted search or ranking exposure of private metadata. Recency, properties, hierarchy, path, format, source-specific mappings, broader profile configuration, explanation envelopes, and any ability for metadata to cross lexical-v2 text-evidence bands remain unresolved and separately owner-reviewed.
- Query-assistance status remains split: zero-result copy and the beta.27 field controls are accepted; typo assistance remains prototype-only pending performance and limitation evidence.

### D5D — daily-drive acceptance and distribution — Grouped UX published; acceptance pending

- Beta.15 publishes grouped source rows, exact drill-down, format chips, no-match copy, intentional current/tab/split/background open, note/section insertion, exact selected-text aliases, and physical <kbd>Ctrl</kbd>+<kbd>J</kbd>/<kbd>K</kbd> navigation.
- Real-vault daily-drive quality, transparent mode/evidence UX, owner field acceptance, release/distribution hardening, installer/upgrade behavior, and community distribution remain open.

See [`docs/roadmap/desktop-obsidian.md`](docs/roadmap/desktop-obsidian.md), [`docs/design/obsidian-lite.md`](docs/design/obsidian-lite.md), and [`clients/obsidian/README.md`](clients/obsidian/README.md).

D5B is independent of IG-1 acceptance. Gates 1–4 are owner-accepted GO, and beta.15 publishes the Gate 5 lifecycle plus the owner-authorized durable warm start. Publication does not close owner field, performance, daily-drive, ranking, or distribution acceptance. IG-2 remains the next governed capability lane after IG-1 acceptance; shared durability/indexing work may proceed first because it does not widen enterprise authorization or modes.

### D5E — Obsidian mobile app as a client of host search — Implemented, review pending

- The plugin loads in the Obsidian mobile app without Node or Electron and searches only through a host. It never builds an index on a phone, whatever backend was saved on a desktop.
- Mobile search needs a sync plugin in the app that offers host search. No such provider is available yet, so nobody can search from the mobile app today.
- Verified with made-up notes only. A real phone test and the provider remain open. See [issue #179](https://github.com/cybersader/kwiry/issues/179) and [`clients/obsidian/README.md`](clients/obsidian/README.md#obsidian-mobile-app).

## Identity-governed enterprise retrieval

### IG-0 — constitutional authorization boundary — Contractual

- Authorization precedes retrieval.
- OpenClast is the identity and entitlement authority.
- Kwiry is a deny-by-default retrieval enforcement point.
- Exact `{ tenant_id, vault_id, room_id }` resources replace independent vault/room sets.
- Desktop and OpenClast profiles never authenticate or fall back into one another.

The binding rules are in [`CONTRACT.md`](CONTRACT.md).

### IG-1 — governed lexical OpenClast gateway — Foundation owner-accepted (2026-11-17); production enablement not yet authorized

2026-11-21: The owner authorized a synthetic-notes pilot of governed search with platform-side verification of every result; real workspaces remain on the platform’s built-in search.

- The committed Kwiry checkpoint verifies short-lived lexical-only capabilities, opens only request-authorized resource partitions, and computes BM25 statistics only from those partitions.
- The companion OpenClast gateway must resolve live grants on every request, mint capabilities with a separate search key, and keep the internal capability and Kwiry address server-side.
- The synthetic two-user/two-room connected witness passed against OpenClast's engine-neutral search seam: live per-call scope, authorized-only partition access proved by an internal observer (absent from shipped builds), authorized-only BM25 equal to physical baselines, named provider errors with no fallback, credential privacy, and identical behavior between shipped and observer builds.
- Room lifecycle is covered: explicitly enrolled random opaque room IDs, automatic audited retirement on room removal or replacement for every enrolled provider, fresh IDs on recreation with no inherited index, and a fail-closed migration from the earlier layout that never reactivates a retired room.
- A signed resource without a searchable partition refuses the whole request (`503 resource_unavailable`), never a partial answer.
- The owner accepted the foundation on 2026-11-17, conditional on OpenClast's resource identity being an engine-neutral primitive rather than Kwiry-specific wiring; that condition was verified. This acceptance does not authorize production enablement, real-content indexing, or in-flight revocation guarantees.
- Follow-up: Kwiry's governed host profile is named `openclast`; it is a generic governed profile with OpenClast as its first issuer and should be renamed compatibly.

See [`docs/openclast-ig1.md`](docs/openclast-ig1.md).

### IG-2 — governed semantic and hybrid retrieval — Next; planning with OpenClast

- Authorized vector candidate generation through physical partitions or an equivalently strong mandatory rowset boundary.
- Authorized-only semantic ranking and hybrid fusion.
- Physical-baseline tests showing forbidden vectors cannot change authorized candidates or ordering.
- Policy-consistent hydration and explicit handling of authorization changes during a request.
- User-visible evidence explaining lexical, semantic, and fused contributions without exposing unauthorized corpus information.

The local semantic implementation is not reused in the OpenClast profile until this proof exists because its current whole-corpus candidate generation is suitable only for the desktop trust boundary. See [`docs/roadmap/governed-semantic-hybrid.md`](docs/roadmap/governed-semantic-hybrid.md).

### IG-3A — read-only governed MCP — Planned closely after IG-2

- `search`, scoped evidence/chunk retrieval, and scoped index status.
- Shared project-owned request models and enforcement handlers with HTTP.
- OpenClast-mediated identity and delegation for remote enterprise agents.
- No independent MCP policy engine and no administrative or note-writing tools.

This gate may be delivered in small owner-reviewable slices, but no slice may bypass the authorization-before-retrieval invariant. See [`docs/roadmap/governed-mcp-evidence.md`](docs/roadmap/governed-mcp-evidence.md).

### IG-3B — evidence and scoped retrieval surfaces — Planned

- Stable retrieval evidence envelope and truthful effective-mode reporting.
- Scoped chunk access and status aggregates.
- Provenance, source links, partial-failure semantics, and hydration rechecks.
- Cursor behavior only after deterministic multi-leg semantics are specified.

### IG-4 — lifecycle and operations — Planned

- Policy and subject revisions/epochs.
- Revocation behavior and race handling.
- Key rotation, cache isolation, quotas, and security status.
- Durable privacy-minimized audit and operational recovery.

### IG-5 — connector governance — Research/planned

- Deterministic file materialization and versioned provenance/ACL sidecars.
- Delta synchronization and replay-safe recovery.
- ACL normalization into exact governed resources.
- Priority permission revocation and one deep connector with real inherited-ACL behavior.

Connectors remain external materializers; Kwiry remains a retrieval engine over their files. See [`docs/roadmap/connectors.md`](docs/roadmap/connectors.md).

### IG-6 — later agent and structural expansion — Research

- Remote delegation and proof-bound workloads.
- External IGA/SCIM and access-review seams where justified.
- Authorized structural traversal derived from authored relationships.
- Broader agent interoperability without making generated graphs or memories canonical.

See [`docs/roadmap/agents-and-structural-retrieval.md`](docs/roadmap/agents-and-structural-retrieval.md).

## Cross-cutting quality tracks

These tracks continue across the numbered gates:

- **Retrieval quality:** aliases, technical identifiers, explanation, grouping/diversification, recency/authority signals, and evaluation fixtures.
- **User experience:** stupid-easy setup, transparent mode behavior, strong keyboard workflows, installability, and recovery.
- **Knowledge operations:** current-state recovery, canonical-source routing, stable question/decision records, evidence-backed checkpoints, and bounded curation workflows.
- **Privacy and security:** no credential persistence in clients, no secret-bearing logs, explicit trust profiles, and privacy scans before publication.
- **Rebuildability:** source files/materialized outputs remain authoritative and every derived projection remains disposable.
- **Durability and freshness:** complete generations may be cached on machine-local storage and served during bounded reconciliation only with explicit `current`/`reconciling`/`stale` disclosure; strong hashes remain authoritative, with metadata and producer manifests used only under declared policies.
- **Laptop/network efficiency:** path-scoped reconciliation, bounded queues/concurrency/bytes in flight, rolling audits, and producer manifests must reduce source operations without weakening deletion, rename, authorization, or rebuild guarantees.

## Current implementation and review boundaries

The D5B Tantivy-WASM checkpoint completed as a technical **NO-GO** for the normal incremental writer. The owner then selected official FTS5-WASM: Gate 1 is verified GO, the owner accepted the isolated one-file installed Obsidian/frozen-BRAT Gate 2 as GO, portable Rust Gate 3 is owner-accepted GO, and backend-neutral production integration Gate 4 is owner-accepted GO after the complete automated and installed disposable-vault witness. This remains independent of the OpenClast profile.

The **IG-1 foundation** was owner-accepted on 2026-11-17. Acceptance means the enterprise lexical authorization model is suitable as the base for governed semantic/hybrid and read-only MCP work; it does **not** mean lexical-only enterprise search is the end state.

The acceptance confirmed:

1. the OpenClast/Kwiry authority split and exact resource model remain correct;
2. request-authorized partition opening and authorized-only BM25 satisfy the intended security oracle;
3. the separate search key and server-side capability boundary are operationally understandable;
4. the next enterprise delivery lane is governed semantic/hybrid, followed closely by read-only governed MCP.

D5B has passed owner acceptance through Gate 4. Beta.15 publishes the Gate 5 active-vault lifecycle, durable warm start, D5C property projection, and D5D grouped UX. Property projection does not authorize ranking or changed result ordering. Publication, passing automation, and the narrow real-host WebDriver result-click proof do not constitute owner field, daily-drive, ranking, performance, or distribution acceptance.
