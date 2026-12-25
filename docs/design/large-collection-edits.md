# Making one edit searchable quickly in a large collection

Status: implemented on `perf/large-collection-edits`, awaiting independent review. No change to `CONTRACT.md`, to the index format or to any configuration.

## Which searches this affects

Edits show up faster in the standalone `kwiry serve` daemon, in both its desktop and its governed profile, and so in Obsidian on a computer that is connected to that daemon.

Nothing else gets faster:

- OpenClast workspaces that are searched by OpenClast's own index do not run this code.
- The experimental provider helper (`provider.rs`), which could later connect to OpenClast, does not run it either.
- Obsidian's in-plugin lexical mode uses SQLite in a worker and does not run it.

The provider helper was read for the same four causes described below. It has none of them as a cost of each edit:

| Cause in the daemon | Provider helper |
|---|---|
| Parses every unchanged note again | No. The host sends only the notes that changed, and only those are prepared. |
| Parses whole manifests again | No. A commit replaces one small record that lists the index files. It does recount the note outcomes held in memory, which grows with the collection but reads no files. |
| Clones the index for every change | No. A `delta` feed changes the committed index in place. Only a `full` feed builds a new one. |
| Rewrites the segment that held the old chunks before publishing | No. It uses Tantivy's default merge policy and leaves deleted chunks in place until a background merge. Its ranking after many edits can therefore differ slightly from a rebuild, as `docs/provider-helper-trial.md` already says. |

This comes from reading the code. The helper's own edit delay at 62,000 notes was not measured here.

## What was slow

In a first run on a fairly quiet machine, one edited note in a synthetic 62,000-note collection (233 MB) took a median of 8.3 seconds to become searchable in the desktop profile and 11.4 seconds in the governed profile. The table shows the median time each step took over ten edits, in milliseconds, on btrfs with a warm page cache.

| Step | Desktop 2,000 | Desktop 10,000 | Desktop 62,000 | Governed 62,000 |
|---|---|---|---|---|
| Waiting for the edit to settle (debounce) | 358 | 345 | 343 | 361 |
| Listing the collection | 7 | 35 | 221 | 221 |
| Reading, hashing, parsing and chunking every note | 150 | 720 | 4,459 | 4,876 |
| Working out the change | 9 | 58 | 455 | 667 |
| Cloning the previous generation | 4 | 22 | 146 | 197 |
| Committing the new chunks | 137 | 180 | 163 | 59 |
| Rewriting the segment that held the old chunks | 277 | 837 | 1,010 | 3,490 |
| Writing the manifest | 15 | 34 | 118 | 158 |
| Parsing the new manifest again to check it | 5 | 27 | 144 | 193 |
| Flushing to disk and moving the pointer | 57 | 101 | 56 | 29 |
| Choosing which old generations to delete | 15 | 87 | 571 | 730 |
| Opening the new index | 1 | 1 | 1 | 304 |

Four causes grow with the collection rather than with the edit:

1. `strict_hash` must read and hash every note on every pass. That is an owner ruling and it is cheap. The pass also extracted and chunked every note again, then threw the result away when the hash showed that nothing had changed.
2. Each publication parsed about six complete manifests: the active one before cloning it, the candidate, and every retained generation while pruning. The governed profile parsed one more to open its reader.
3. Cloning copies every index file. On btrfs and APFS the copy shares blocks and is cheap. On ext4 and similar file systems it writes the whole index again and then flushes it.
4. Results must rank as a full rebuild would, so the segment holding a deleted chunk is rewritten before publication. Tantivy's default policy keeps merging, so that segment could hold most of the collection (120,615 chunks in one measured governed room). Rounding can still swap results whose scores are almost equal. An independent review compared edited indexes with rebuilds and found a different order in 9 of 240 result lists, against 3 of 240 before this change, with scores differing by at most 0.000004. When two results tie exactly at the cut-off, even two rebuilds of the same notes can return a different one last.

Both profiles share all four causes.

## Decision

- **Read and hash every note, but prepare only the ones that changed.** A recorded row stands when the bytes read in this pass hash to its recorded hash and its path, size, modification time, registration, room, format identity and semantic state are also unchanged. The record must also be one that this running process prepared itself, so a record inherited from disk is never trusted and each start prepares every note once, as before. Everything else is prepared as before. When a governed room is being certified for a snapshot label, the partition is still scanned. If it does not hold exactly the recorded chunks, the walk is repeated with every note prepared.
- **Check each published manifest once per process.** A generation is immutable, so its manifest is parsed again only if its length or modification time changed. Its index metadata is still opened every time. The new candidate is always parsed in full before it is published, and a restart checks everything from scratch.
- **Hard-link segment files into the next generation.** Tantivy creates each segment file exclusively and never writes to it again. Metadata and lock files are replaced or locked in place, so they are always copied. If a link fails for any reason, that file is copied, which is the previous behaviour. Windows always copies.
- **Stop merging segments that already hold more than 5,000 chunks.** Merges take about eight segments at a time, so a merged segment stays near 40,000 chunks at most. The largest one measured held 30,646.
- **Rewrite each segment that lost chunks on its own.** Rewriting them together would join them into one segment that is never split again. An edit to one note then rewrites the one bounded segment that held it, and a pass that changes many notes rewrites each segment it touches without making later edits slower.

An index written by an older version opens unchanged and gets the first three gains immediately. A segment it already joined stays large until its notes are indexed again. Running `kwiry index` does that, and so does a version that raises a format's identity, for the notes of that format. An older version can open an index written by this one.

## Result

### Single edits, and why sharing files matters

These runs used synthetic notes with a narrow vocabulary and an earlier merge limit of 1,000 chunks. The next section measures the final limit. Each row ran the old and new daemon at the same time on separate copies of one collection and edited them in turn, twelve edits each, so other work on the shared machine slowed both alike. Times are seconds from saving the note until a search over HTTP returns the new text.

| Notes | Profile | Median before | Median after | Worst before | Worst after |
|---|---|---|---|---|---|
| 2,000 | Desktop | 1.13 | 0.94 | 2.14 | 1.39 |
| 2,000 | Governed | 1.25 | 1.12 | 1.54 | 1.87 |
| 10,000 | Desktop | 2.60 | 1.33 | 3.20 | 2.94 |
| 10,000 | Governed | 2.49 | 1.71 | 3.21 | 2.91 |
| 62,000 | Desktop | 11.55 | 3.42 | 39.91 | 6.60 |
| 62,000 | Governed | 8.26 | 2.32 | 12.81 | 3.17 |
| 62,000, block sharing disabled | Desktop | 7.44 | 1.99 | 8.55 | 2.57 |
| 62,000, block sharing and hard links disabled | Desktop | 7.44 | 2.64 | 8.55 | 3.01 |

The last two rows imitate a file system such as ext4, and one without hard links. The first 62,000-note row was measured while other jobs kept the disk busy.

At 62,000 notes the retained index uses about half the disk space it did (about 500 MiB, down from about 1,100 MiB).

### Many notes in one pass, search speed and the merge limit

Vocabulary decides how many chunks a build thread writes before it starts a new segment, so the limit was chosen on two collections:

- **Synthetic:** 62,000 notes (329 MB, 233,670 chunks) with words drawn by a Zipf distribution from 300,000 invented ones. Segments start at about 7,500 chunks.
- **Public Markdown:** 33,980 files (177 MB, 516,210 chunks), which is ten copies of the 3,398 Markdown files shipped in downloaded Rust crates. Segments start at up to about 5,000 chunks.

Each run compared one version with `origin/main` at the same time, in the desktop profile unless the row says otherwise: eight single edits, one pass changing 100 notes, then eight more single edits. Edit times are median seconds. Search times are the 95th percentile in milliseconds on the fresh index, over 60 queries of one, two, three and seven words, with `origin/main` in the same run in brackets.

| Collection | Version | Edits before the 100-note pass | Edits after it | Slowest searches | Segments, fresh | Largest segment after the pass |
|---|---|---|---|---|---|---|
| Synthetic | Limit 1,000, segments joined | 2.80 (8.04) | 8.00 (13.00) | 247 (216) | 36 | 215,720 |
| Synthetic | Limit 2,000 | 2.11 (10.21) | 2.08 (11.04) | 225 (208) | 36 | 7,540 |
| Synthetic | **Limit 5,000** | 1.96 (9.71) | 2.40 (11.59) | 223 (199) | 35 | 7,533 |
| Synthetic, governed profile | **Limit 5,000** | 6.86 (14.48) | 4.84 (15.63) | 427 (393) | 35 | 7,562 |
| Public Markdown | Limit 2,000 | 6.26 (8.80) | 1.77 (11.79) | 1,048 (711) | 164 | 5,048 |
| Public Markdown | **Limit 5,000** | 3.70 (9.11) | 2.73 (14.12) | 629 (618) | 24 | 30,624 |

A limit of 2,000 is below what a build thread writes for public Markdown, so those segments never merged and the slowest searches took 47 percent longer. A limit of 5,000 let them merge. Edits after the 100-note pass were still about five times faster than on `origin/main`, although some segments were now much larger.

The governed run came later, while the machine was busier, so its times are higher for both versions.

The machine was shared, and medians of identical builds differed by up to about 60 percent between daemons in one overloaded run, so small differences here mean little.

Costs:

- With the chosen limit, the slowest searches (95th percentile) took 2 to 12 percent longer than `origin/main` on a fresh index and 6 to 9 percent longer after the edits. The median search took 6 to 18 percent longer, for example 64 ms instead of 55 ms.
- The pass that changes 100 notes is not faster. It rewrites most segments and took 11.9 and 16.7 seconds, against 11.3 and 16.5. In the governed run it took 19.5 seconds, against 16.9.
- Flushing takes longer than before on btrfs when segments are linked, because every linked file is still flushed although its contents are already on disk. Skipping those flushes would save time, but its effect on a power cut was not tested, so it was not done.
- The first pass after each start still prepares every note, so starting is no faster and peak memory is unchanged. If the index was built in the same process, the first later pass pays this cost.

## What this does to the rules

| Rule | Effect |
|---|---|
| A crash leaves the old or the new complete generation | Unchanged. The candidate is still built aside, checked, flushed, renamed and then selected by one atomic pointer replacement. Every file, linked or not, is still flushed before the rename. |
| Rollback to a retained predecessor | Unchanged for incomplete generations. Generations now share unchanged segment files, so damage to one shared file affects each generation that uses it. Startup never checked segment contents, and the remedy is still to rebuild the disposable index. |
| Open readers stay valid | A reader keeps its own mapping. Tantivy and pruning only unlink names, which never alters a file that is linked elsewhere or mapped. |
| Deletions and renames | Unchanged: the same complete enumeration, the same deletion by source key, and the same rewrite that leaves no deleted chunk resident. |
| Governed rooms | Partitions remain separate directories. A retired room's partition is removed from the candidate, and its files are freed when the last generation naming them is pruned, as before. |
| Freshness | `strict_hash` still reads and hashes every byte before the pass reports `current`. |
| Disk use | At most three generations, as before. Where blocks were not shared, three full copies become one copy plus the changed segments. |
| Full disk | A failed link, copy or write abandons the candidate. The active generation is untouched and the pass is retried. |

## Rejected

- **Reflink explicitly.** The standard library already does this where the file system supports it. It does nothing for ext4 or NTFS.
- **Commit in place and move a pointer inside one index directory.** This saves only the cloning, and it gives up the immutable generation that crash recovery, rollback and open readers rely on.
- **A smaller or incremental manifest.** A journal or database would add a second recovery protocol. Once redundant parsing is gone, writing and checking the manifest takes about 0.16 seconds at 62,000 notes.
- **Publish first and remove deleted chunks later.** Search would briefly rank differently from a rebuild and could still match vocabulary from deleted notes.
- **Read only the note the watcher named.** The owner ruled that `strict_hash` ignores watcher hints. `metadata_audit` already exists for people who want that trade.
- **Hard links on Windows.** Windows can refuse to delete a file that is mapped through any of its names. A segment shared with the serving generation could therefore keep every retired generation on disk.
