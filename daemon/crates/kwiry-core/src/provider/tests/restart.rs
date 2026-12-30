//! What a host finds after a restart, a crash or damage to the files.
//!
//! Socket-level kills of a feed are in `crates/kwiry/tests/provider_helper.rs`.
//! The ones here need the fake embedder, so they run this test binary again as
//! a child process and SIGKILL it.

use super::*;

const COMMITTED: ProviderAsOf = ProviderAsOf { epoch: 1, n: 2 };

/// Commits `p` at {1, 2}: two searchable notes, one of them partly, and one
/// excluded; a third was deleted by the second commit.
fn commit_p(store: &ProviderStore) {
    feed(
        store,
        "p",
        &[
            ("a", "a.md", "quokka before"),
            ("gone", "gone.md", "quokka deleted"),
            ("part", "part.md", "---\n: : [\n---\nquokka partial\n"),
            ("blob", "blob.bin", "quokka"),
        ],
    );
    store.begin("p", 1, ProviderFeedMode::Delta).unwrap();
    put(store, "p", "a", "a.md", "quokka after");
    store.delete("p", "gone").unwrap();
    store.checkpoint("p", 2).unwrap();
    assert_eq!(store.commit("p").unwrap(), COMMITTED);
}

/// `p` is served exactly as `commit_p` left it.
fn assert_p(store: &ProviderStore) {
    let answer = ask(store, &["p"], "quokka", ProviderMode::Lexical, None, 200);
    assert_eq!(answer.coverage[0].state, ProviderState::Ready);
    assert_eq!(answer.coverage[0].as_of, Some(COMMITTED));
    let mut refs: Vec<_> = answer.refs.into_iter().map(|r| (r.id, r.version)).collect();
    refs.sort();
    assert_eq!(
        refs,
        [
            ("a".to_owned(), hex_sha256(b"quokka after")),
            (
                "part".to_owned(),
                hex_sha256(b"---\n: : [\n---\nquokka partial\n")
            ),
        ]
    );
    let status = store.status("p").unwrap();
    assert_eq!((status.as_of, status.notes), (Some(COMMITTED), 2));
    assert_eq!(
        status.excluded,
        [("unsupported_format".to_owned(), 1)].into()
    );
    assert_eq!(
        status.partial,
        [("frontmatter_not_extracted".to_owned(), 1)].into()
    );
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// The files a restart needs: the record and the ones it names. Tantivy's own
/// bookkeeping is rewritten from it, and files of an earlier commit may still
/// lie around.
fn essential_files(partition: &Path) -> Vec<PathBuf> {
    let record = PartitionRecord::load(partition).unwrap().unwrap();
    let commit = record.commit.unwrap();
    let ranking = partition.join(&commit.generation);
    let words = ranking.join("words");
    let mut files = vec![partition.join("partition.json")];
    files.extend(commit.ranking.files.iter().map(|f| ranking.join(f)));
    files.extend(commit.words.files.iter().map(|f| words.join(f)));
    files
}

#[test]
fn restart_serves_exactly_the_last_commit_and_continues_from_it() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = ProviderStore::open(dir.path()).unwrap();
        commit_p(&store);
        // An open delta, checkpointed but never committed.
        store.begin("p", 1, ProviderFeedMode::Delta).unwrap();
        put(&store, "p", "ghost", "ghost.md", "quokka ghost");
        put(&store, "p", "a", "a.md", "quokka uncommitted");
        store.delete("p", "part").unwrap();
        store.checkpoint("p", 3).unwrap();
        put(&store, "p", "ghost2", "ghost2.md", "quokka ghost");
    }
    for _ in 0..2 {
        let store = ProviderStore::open(dir.path()).unwrap();
        assert_p(&store);
    }
    // Uncommitted text is gone from the disk too, not only from the answers.
    let partition = dir.path().join("partitions").join(owner_tag("p"));
    let essentials = essential_files(&partition);
    let mut files = Vec::new();
    files_under(&partition, &mut files);
    files.retain(|file| {
        let name = file.file_name().unwrap().to_str().unwrap();
        !essentials.contains(file) && !name.starts_with('.') && name != "meta.json"
    });
    assert!(files.is_empty(), "left behind: {files:?}");
    // The host resends from {1, 2}: the lost checkpoint number is free again,
    // and the lost notes are not on disk under anyone's name.
    let store = ProviderStore::open(dir.path()).unwrap();
    store.begin("p", 1, ProviderFeedMode::Delta).unwrap();
    put(&store, "p", "next", "next.md", "quokka next");
    store.delete("p", "part").unwrap();
    store.checkpoint("p", 3).unwrap();
    store.commit("p").unwrap();
    assert_eq!(ids(&store, &["p"], "quokka"), ["p/a", "p/next"]);
    drop(store);
    let store = ProviderStore::open(dir.path()).unwrap();
    assert_eq!(ids(&store, &["p"], "quokka"), ["p/a", "p/next"]);
    assert_eq!(state(&store, "p").1, Some(ProviderAsOf { epoch: 1, n: 3 }));
}

/// Later checkpoints and merges replace almost every file of the committed
/// state. They must not take those files away before the next commit.
#[test]
fn an_open_feed_never_removes_the_committed_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProviderStore::open(dir.path()).unwrap();
    commit_p(&store);
    store.begin("p", 1, ProviderFeedMode::Delta).unwrap();
    for n in 3..40 {
        put(&store, "p", "a", "a.md", &format!("quokka uncommitted {n}"));
        put(&store, "p", "part", "part.md", &format!("quokka also {n}"));
        store.checkpoint("p", n).unwrap();
    }
    drop(store);
    assert_p(&ProviderStore::open(dir.path()).unwrap());
}

#[test]
fn a_partition_without_a_commit_is_building_and_keeps_its_epoch() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = ProviderStore::open(dir.path()).unwrap();
        store.begin("new", 4, ProviderFeedMode::Full).unwrap();
        put(&store, "new", "a", "a.md", "quokka");
        store.checkpoint("new", 1).unwrap();
        commit_p(&store);
        store.begin("p", 3, ProviderFeedMode::Full).unwrap();
    }
    let store = ProviderStore::open(dir.path()).unwrap();
    assert_eq!(state(&store, "new"), (ProviderState::Building, None));
    assert!(ids(&store, &["new"], "quokka").is_empty());
    let code = |result: ProviderResult<()>| result.unwrap_err().code;
    // The feed is gone, and every way of continuing it says so.
    assert_eq!(
        code(store.checkpoint("new", 2)),
        ProviderErrorCode::NoOpenFeed
    );
    assert_eq!(
        code(store.begin("new", 4, ProviderFeedMode::Delta)),
        ProviderErrorCode::EpochMismatch
    );
    assert_eq!(
        code(store.begin("new", 3, ProviderFeedMode::Full)),
        ProviderErrorCode::EpochRegressed
    );
    store.begin("new", 4, ProviderFeedMode::Full).unwrap();
    // The abandoned epoch 3 is remembered beside the committed epoch 1.
    assert_p(&store);
    assert_eq!(
        code(store.begin("p", 2, ProviderFeedMode::Full)),
        ProviderErrorCode::EpochRegressed
    );
}

/// A refused delta starts nothing, so it must not turn "unavailable" into a
/// "building" that nobody is working on.
#[test]
fn a_refused_delta_leaves_an_unknown_partition_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProviderStore::open(dir.path()).unwrap();
    let refused = store.begin("p", 1, ProviderFeedMode::Delta).unwrap_err();
    assert_eq!(refused.code, ProviderErrorCode::EpochMismatch);
    assert_eq!(state(&store, "p"), (ProviderState::Unavailable, None));
}

#[test]
fn a_retired_partition_stays_retired() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = ProviderStore::open(dir.path()).unwrap();
        commit_p(&store);
        feed(&store, "q", &[("a", "a.md", "quokka")]);
        feed(&store, "half", &[("a", "a.md", "quokka")]);
        retire(&store, "q");
        store.retire("q").unwrap();
    }
    // A retire cut short after its first durable step.
    let half = dir.path().join("partitions").join(owner_tag("half"));
    fs::remove_file(half.join("partition.json")).unwrap();
    let store = ProviderStore::open(dir.path()).unwrap();
    assert_p(&store);
    for name in ["q", "half"] {
        assert_eq!(state(&store, name), (ProviderState::Unavailable, None));
        assert!(!dir.path().join("partitions").join(owner_tag(name)).exists());
    }
}

/// Every file of a partition, damaged in every way: the partition is either
/// served exactly as committed or discarded. Its neighbour is untouched, and
/// a full feed brings it back.
#[test]
fn a_damaged_partition_is_discarded_and_never_served() {
    let origin = tempfile::tempdir().unwrap();
    {
        let store = ProviderStore::open(origin.path()).unwrap();
        commit_p(&store);
        feed(&store, "q", &[("other", "other.md", "quokka other")]);
    }
    let tag = owner_tag("p");
    let partition = origin.path().join("partitions").join(&tag);
    let essentials = essential_files(&partition);
    let mut files = Vec::new();
    files_under(&partition, &mut files);

    let mut discarded = 0;
    let mut needed = 0;
    for file in &files {
        let relative = file.strip_prefix(origin.path()).unwrap();
        let name = file.file_name().unwrap().to_str().unwrap();
        let essential = essentials.contains(file);
        let bytes = fs::read(file).unwrap();
        let mut flipped = bytes.clone();
        if let Some(byte) = flipped.get_mut(bytes.len() / 3) {
            *byte ^= 0x40;
        }
        let damage = [
            ("deleted", None),
            ("truncated", Some(bytes[..bytes.len() / 2].to_vec())),
            ("emptied", Some(Vec::new())),
            ("flipped", Some(flipped)),
        ];
        for (how, damaged) in damage {
            let copy = tempfile::tempdir().unwrap();
            copy_dir(origin.path(), copy.path());
            let target = copy.path().join(relative);
            match damaged {
                Some(damaged) => fs::write(&target, damaged).unwrap(),
                None => fs::remove_file(&target).unwrap(),
            }
            let store = ProviderStore::open(copy.path()).unwrap();
            assert_eq!(ids(&store, &["q"], "quokka"), ["q/other"]);
            needed += usize::from(essential);
            if state(&store, "p") == (ProviderState::Unavailable, None) {
                assert!(essential, "{name} {how}: discarded without need");
                discarded += 1;
                assert!(!copy.path().join("partitions").join(&tag).exists());
                assert!(ids(&store, &["p"], "quokka").is_empty());
                if discarded == 1 {
                    commit_p(&store);
                    assert_p(&store);
                }
            } else {
                assert!(!essential, "{name} {how}: served from a damaged file");
                assert_p(&store);
            }
        }
    }
    assert_eq!(discarded, needed);
    assert!(discarded > 40, "only {discarded} cases were exercised");
}

#[test]
fn a_record_that_disagrees_with_its_partition_or_this_build_is_discarded() {
    let changes: [fn(&mut PartitionRecord); 4] = [
        |record| record.format.push('x'),
        |record| record.partition = "q".to_owned(),
        |record| record.commit.as_mut().unwrap().notes += 1,
        |record| record.commit.as_mut().unwrap().chunks += 1,
    ];
    for change in changes {
        let dir = tempfile::tempdir().unwrap();
        commit_p(&ProviderStore::open(dir.path()).unwrap());
        let partition = dir.path().join("partitions").join(owner_tag("p"));
        let mut record = PartitionRecord::load(&partition).unwrap().unwrap();
        change(&mut record);
        record.save(&partition).unwrap();
        let store = ProviderStore::open(dir.path()).unwrap();
        for name in ["p", "q"] {
            assert_eq!(state(&store, name), (ProviderState::Unavailable, None));
        }
    }
}

/// The restarted store embeds the commit by itself: `building` is true, the
/// count says how much is left, and the host has nothing to resend.
#[test]
fn restart_embeds_the_commit_again_without_a_feed() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = semantic_store(dir.path());
        commit_p(&store);
        caught_up(&store, "p");
    }
    let (store, entered, resume) = paused_indexer(dir.path());
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_p(&store);
    let semantic = store.status("p").unwrap().semantic.unwrap();
    assert_eq!(
        (semantic.state, semantic.as_of, semantic.pending_notes),
        (ProviderState::Building, None, 2)
    );
    resume.send(true).unwrap();
    assert_eq!(caught_up(&store, "p").as_of, Some(COMMITTED));
    let mut found = ordered(&store, &["p"], "quokka", ProviderMode::Semantic, 10);
    found.sort();
    assert_eq!(found, ["p/a", "p/part"]);
}

const CHILD_DIR: &str = "KWIRY_PROVIDER_RESTART_CHILD_DIR";

/// Not a test of its own: the process the tests below kill. Commits `p` if it
/// is not there yet and then stays inside the embedding call for ever.
#[test]
#[ignore = "child process of the tests below"]
fn embedding_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let (store, entered, _resume) = paused_indexer(Path::new(&dir));
    if state(&store, "p").1.is_none() {
        commit_p(&store);
    }
    entered.recv_timeout(Duration::from_secs(20)).unwrap();
    fs::write(Path::new(&dir).with_extension("embedding"), b"").unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// Runs the child until it is embedding, then kills it.
#[cfg(unix)]
fn die_while_embedding(dir: &Path) {
    let ready = dir.with_extension("embedding");
    let _ = fs::remove_file(&ready);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact"])
        .arg("provider::tests::restart::embedding_child")
        .env(CHILD_DIR, dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        assert!(child.try_wait().unwrap().is_none(), "the child gave up");
        assert!(Instant::now() < deadline, "the child never embedded");
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
}

/// A crash in the native model runtime ends the process, and each restart
/// starts embedding again. After three in a row the helper stops trying, says
/// so, and keeps answering keyword searches.
#[cfg(unix)]
#[test]
fn repeated_process_deaths_while_embedding_do_not_loop() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("data");
    die_while_embedding(&dir);
    {
        // One death recovers, and finishing clears the count.
        let store = semantic_store(&dir);
        assert_p(&store);
        assert_eq!(caught_up(&store, "p").as_of, Some(COMMITTED));
    }
    for _ in 0..3 {
        die_while_embedding(&dir);
    }
    for _ in 0..2 {
        let store = semantic_store(&dir);
        assert_p(&store);
        let semantic = store.status("p").unwrap().semantic.unwrap();
        assert_eq!(
            (semantic.state, semantic.as_of, semantic.pending_notes),
            (ProviderState::Unavailable, None, 0)
        );
        store.close();
    }
    // The count belongs to that generation: a full feed starts afresh, even
    // one taken while the helper ran without a model.
    {
        let store = ProviderStore::open(&dir).unwrap();
        store.begin("p", 1, ProviderFeedMode::Full).unwrap();
        put(&store, "p", "a", "a.md", "quokka");
        store.checkpoint("p", 3).unwrap();
        store.commit("p").unwrap();
    }
    caught_up(&semantic_store(&dir), "p");
}

/// A start that is refused after the store was opened (an occupied socket)
/// has not begun to embed, so it cannot count as a death.
#[test]
fn opening_the_store_does_not_start_embedding() {
    let dir = tempfile::tempdir().unwrap();
    commit_p(&ProviderStore::open(dir.path()).unwrap());
    let (entered, running) = mpsc::channel();
    let (_resume, paused) = mpsc::channel();
    let _store = ProviderStore::open_with_semantic(
        dir.path(),
        Box::new(HashEmbedder::new()),
        loads(PausedPassages {
            inner: HashEmbedder::new(),
            gate: Some((entered, paused)),
        }),
    )
    .unwrap();
    assert!(running.recv_timeout(Duration::from_millis(500)).is_err());
    let mut files = Vec::new();
    files_under(dir.path(), &mut files);
    assert!(!files.iter().any(|file| file.ends_with(EMBED_ATTEMPTS)));
}

/// A directory outside the store, and a check that nothing touched it.
#[cfg(unix)]
struct Outside(tempfile::TempDir);

#[cfg(unix)]
impl Outside {
    const NAMES: [&'static str; 4] = ["keep.txt", "meta.json", "partition.json", "words/keep.txt"];

    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("words")).unwrap();
        for name in Self::NAMES {
            fs::write(dir.path().join(name), b"sentinel").unwrap();
        }
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        Self(dir)
    }

    fn assert_untouched(&self, case: &str) {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(self.0.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "{case}");
        let mut files = Vec::new();
        files_under(self.0.path(), &mut files);
        assert_eq!(files.len(), Self::NAMES.len(), "{case}: {files:?}");
        for name in Self::NAMES {
            let kept = fs::read(self.0.path().join(name));
            assert_eq!(
                kept.ok().as_deref(),
                Some(&b"sentinel"[..]),
                "{case}: {name}"
            );
        }
    }
}

/// Symlinks and names on disk never lead a start outside the data directory.
#[cfg(unix)]
#[test]
fn a_start_never_reaches_outside_the_data_directory() {
    use std::os::unix::fs::symlink;
    let origin = tempfile::tempdir().unwrap();
    commit_p(&ProviderStore::open(origin.path()).unwrap());
    let tag = owner_tag("p");
    let relative = Path::new("partitions").join(&tag);
    let load = |root: &Path| {
        PartitionRecord::load(&root.join(&relative))
            .unwrap()
            .unwrap()
    };
    let generation = load(origin.path()).commit.unwrap().generation;
    let generation = relative.join(generation);
    let links = [
        PathBuf::from("partitions"),
        relative.clone(),
        generation.clone(),
        generation.join("words"),
    ];
    for link in links {
        let case = link.display().to_string();
        let (copy, outside) = (tempfile::tempdir().unwrap(), Outside::new());
        copy_dir(origin.path(), copy.path());
        let link = copy.path().join(link);
        fs::remove_dir_all(&link).unwrap();
        symlink(outside.0.path(), &link).unwrap();
        if let Ok(store) = ProviderStore::open(copy.path()) {
            assert_eq!(state(&store, "p"), (ProviderState::Unavailable, None));
        }
        outside.assert_untouched(&case);
    }
    // A recorded name that leads elsewhere.
    let outside = Outside::new();
    for name in [outside.0.path().to_str().unwrap(), "..", "../.."] {
        let copy = tempfile::tempdir().unwrap();
        copy_dir(origin.path(), copy.path());
        let mut record = load(copy.path());
        record.commit.as_mut().unwrap().generation = name.to_owned();
        record.save(&copy.path().join(&relative)).unwrap();
        let store = ProviderStore::open(copy.path()).unwrap();
        assert_eq!(state(&store, "p"), (ProviderState::Unavailable, None));
        outside.assert_untouched(name);
    }
    // Files that are written by name.
    let store = ProviderStore::open(origin.path()).unwrap();
    let target = outside.0.path().join("keep.txt");
    symlink(
        &target,
        origin.path().join(&relative).join("partition.json.new"),
    )
    .unwrap();
    store.begin("p", 1, ProviderFeedMode::Delta).unwrap();
    store.checkpoint("p", 3).unwrap();
    store.commit("p").unwrap();
    outside.assert_untouched("temporary record");
}

/// One partition that can be neither read nor deleted: the others are served,
/// and its name is refused until it can be cleaned up.
#[cfg(unix)]
#[test]
fn a_partition_that_cannot_be_deleted_does_not_stop_the_others() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    {
        let store = ProviderStore::open(dir.path()).unwrap();
        commit_p(&store);
        for name in ["locked", "odd"] {
            feed(&store, name, &[("a", "a.md", "quokka")]);
        }
    }
    let path = |name: &str| dir.path().join("partitions").join(owner_tag(name));
    let allow = |mode| {
        fs::set_permissions(path("locked"), fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o000);
    fs::remove_file(path("odd").join("partition.json")).unwrap();
    fs::create_dir(path("odd").join("partition.json")).unwrap();
    let opened = ProviderStore::open(dir.path());
    let refused = opened
        .as_ref()
        .ok()
        .map(|store| store.begin("locked", 1, ProviderFeedMode::Full));
    allow(0o700);
    let store = opened.unwrap();
    assert_p(&store);
    assert_eq!(
        refused.unwrap().unwrap_err().code,
        ProviderErrorCode::Internal
    );
    for name in ["locked", "odd"] {
        assert_eq!(state(&store, name), (ProviderState::Unavailable, None));
        feed(&store, name, &[("a", "a.md", "quokka")]);
    }
    assert_eq!(ids(&store, &["locked", "odd"], "quokka").len(), 2);
}

/// A retire that cannot see the partition's files says so instead of
/// reporting them gone.
#[cfg(unix)]
#[test]
fn a_retire_that_could_not_delete_is_not_acknowledged() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let store = ProviderStore::open(dir.path()).unwrap();
    commit_p(&store);
    let allow = |mode| {
        let partitions = dir.path().join("partitions");
        fs::set_permissions(partitions, fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o000);
    let refused = store.retire("p");
    allow(0o700);
    assert_eq!(refused.unwrap_err().code, ProviderErrorCode::Internal);
    store.retire("p").unwrap();
    drop(store);
    let store = ProviderStore::open(dir.path()).unwrap();
    assert_eq!(state(&store, "p"), (ProviderState::Unavailable, None));
}

/// The record was replaced but flushing it failed: whichever record a crash
/// leaves, its files are there, and nothing is published before it is certain.
#[test]
fn an_unflushed_record_keeps_both_commits_until_it_is_settled() {
    for mode in [ProviderFeedMode::Full, ProviderFeedMode::Delta] {
        let dir = tempfile::tempdir().unwrap();
        let store = ProviderStore::open(dir.path()).unwrap();
        commit_p(&store);
        store.begin("p", 1, mode).unwrap();
        put(&store, "p", "a", "a.md", "quokka newer");
        store.checkpoint("p", 3).unwrap();
        let before = tempfile::tempdir().unwrap();
        let record = Path::new("partitions").join(owner_tag("p"));
        let record = record.join("partition.json");
        fs::copy(dir.path().join(&record), before.path().join("record")).unwrap();

        durable::FAIL_AFTER_RENAME.set(true);
        assert!(store.commit("p").is_err());
        assert_p(&store);
        assert!(store.begin("p", 1, ProviderFeedMode::Full).is_err());
        durable::FAIL_AFTER_RENAME.set(false);
        assert_p(&store);

        // A crash now, with the rename on disk or lost.
        let crash = |restored: Option<&Path>| {
            let copy = tempfile::tempdir().unwrap();
            copy_dir(dir.path(), copy.path());
            if let Some(old) = restored {
                fs::copy(old, copy.path().join(&record)).unwrap();
            }
            copy
        };
        let lost = crash(Some(&before.path().join("record")));
        assert_p(&ProviderStore::open(lost.path()).unwrap());

        store.begin("p", 1, ProviderFeedMode::Full).unwrap();
        assert_p(&ProviderStore::open(crash(None).path()).unwrap());
        put(&store, "p", "a", "a.md", "quokka newest");
        store.checkpoint("p", 3).unwrap();
        store.commit("p").unwrap();
        drop(store);
        let store = ProviderStore::open(dir.path()).unwrap();
        assert_eq!(ids(&store, &["p"], "quokka"), ["p/a"]);
        assert_eq!(state(&store, "p").1, Some(ProviderAsOf { epoch: 1, n: 3 }));
    }
}

/// As above, with the crash straight after the failed commit: the record on
/// disk names the refused commit, so that is what a restart serves.
#[test]
fn a_crash_after_an_unflushed_record_serves_the_commit_it_names() {
    for mode in [ProviderFeedMode::Full, ProviderFeedMode::Delta] {
        let dir = tempfile::tempdir().unwrap();
        let store = ProviderStore::open(dir.path()).unwrap();
        commit_p(&store);
        store.begin("p", 1, mode).unwrap();
        put(&store, "p", "new", "new.md", "otter");
        store.checkpoint("p", 3).unwrap();
        durable::FAIL_AFTER_RENAME.set(true);
        assert!(store.commit("p").is_err());
        durable::FAIL_AFTER_RENAME.set(false);
        let copy = tempfile::tempdir().unwrap();
        copy_dir(dir.path(), copy.path());
        let restarted = ProviderStore::open(copy.path()).unwrap();
        let expected = Some(ProviderAsOf { epoch: 1, n: 3 });
        assert_eq!(state(&restarted, "p"), (ProviderState::Ready, expected));
        assert_eq!(ids(&restarted, &["p"], "otter"), ["p/new"]);
    }
}

/// A full begin that found the partition just before it was retired must not
/// write into the directory of the one created since.
#[test]
fn a_begin_overtaken_by_a_retire_leaves_the_successor_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProviderStore::open(dir.path()).unwrap();
    commit_p(&store);
    let (entered, waiting) = mpsc::sync_channel(0);
    let (resume, paused) = mpsc::channel();
    let old = store.known("p").unwrap().unwrap();
    *lock(&old.before_begin) = Some((entered, paused));
    let overtaken = std::thread::scope(|scope| {
        let begin = scope.spawn(|| store.begin("p", 7, ProviderFeedMode::Full));
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        retire(&store, "p");
        commit_p(&store);
        resume.send(()).unwrap();
        begin.join().unwrap()
    });
    assert_p(&store);
    drop((old, store));
    assert_p(&ProviderStore::open(dir.path()).unwrap());
    assert_eq!(overtaken.unwrap_err().code, ProviderErrorCode::Unavailable);
}

/// Everything that versions note preparation is part of the identity.
#[test]
fn the_format_identity_covers_chunking_and_every_format() {
    let identity = durable::format_identity().unwrap();
    let chunking = format!("; chunking {};", crate::model::CHUNKING_VERSION);
    assert!(identity.contains(&chunking), "{identity}");
    for (format, id) in crate::policy::active_format_identities() {
        assert!(identity.contains(id), "{format:?} is missing: {identity}");
    }
}

/// Stopping on purpose in the middle of an embedding is not a crash.
#[test]
fn closing_while_embedding_is_not_counted_as_a_death() {
    let dir = tempfile::tempdir().unwrap();
    let (store, entered, _resume) = paused_indexer(dir.path());
    commit_p(&store);
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let served = store.known("p").unwrap().unwrap().served().unwrap();
    let attempts = served.dir.join(EMBED_ATTEMPTS);
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "1");
    store.close();
    assert!(!attempts.exists());
}

/// A failed save of a full feed may already have renamed `partition.json` to
/// the new generation. Dropping the staging writer must not drop the
/// `IndexMeta` values protecting those segments while a finishing background
/// merge can still garbage-collect them; settling or retiring releases them.
#[test]
fn a_failed_full_save_keeps_staging_segments_from_gc_until_settled() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProviderStore::open(dir.path()).unwrap();
    commit_p(&store);

    // Build a full feed with two segments in both indexes so a merge replaces
    // the recorded segments and triggers Tantivy garbage collection.
    store.begin("p", 1, ProviderFeedMode::Full).unwrap();
    put(&store, "p", "first", "first.md", "quokka first");
    store.checkpoint("p", 3).unwrap();
    put(&store, "p", "second", "second.md", "quokka second");
    store.checkpoint("p", 4).unwrap();

    // Clone both Tantivy `Index` handles so we share their segment-meta
    // inventories with the staging generation after `commit` drops it.
    let partition = store.known("p").unwrap().unwrap();
    let (ranking_index, words_index) = {
        let writes = partition.lock();
        let staging = writes.feed.as_ref().unwrap().staging.as_ref().unwrap();
        (staging.index.clone(), staging.words.index.clone())
    };

    durable::FAIL_AFTER_RENAME.set(true);
    let failed = store.commit("p");
    durable::FAIL_AFTER_RENAME.set(false);
    assert!(failed.is_err());
    assert_p(&store);

    // Simulate a background merge finishing and running GC on both indexes
    // after `staging` was dropped in the error path.
    for (label, index) in [("ranking", &ranking_index), ("words", &words_index)] {
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();
        let segment_ids: Vec<_> = index
            .load_metas()
            .unwrap()
            .segments
            .into_iter()
            .map(|segment| segment.id())
            .collect();
        assert!(
            segment_ids.len() >= 2,
            "{label} needs at least 2 segments to merge, got {}",
            segment_ids.len()
        );
        writer.merge(&segment_ids).wait().unwrap();
        writer.garbage_collect_files().wait().unwrap();
    }

    // Because the rename succeeded, a crash now must reopen the new generation
    // intact rather than discarding the partition due to GC'd segment files.
    let copy = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), copy.path());
    let restarted = ProviderStore::open(copy.path()).unwrap();
    assert_eq!(
        state(&restarted, "p"),
        (ProviderState::Ready, Some(ProviderAsOf { epoch: 1, n: 4 }))
    );
    assert_eq!(ids(&restarted, &["p"], "quokka"), ["p/first", "p/second"]);

    // Settling via the next `begin` releases the failed generation's pinned
    // metas and deletes its directory, so failed generations cannot pile up.
    assert!(partition.lock().unsettled_recorded.is_some());
    store.begin("p", 1, ProviderFeedMode::Full).unwrap();
    assert!(partition.lock().unsettled_recorded.is_none());

    // Retiring while unsettled also releases the pinned metas.
    put(&store, "p", "third", "third.md", "quokka third");
    store.checkpoint("p", 3).unwrap();
    durable::FAIL_AFTER_RENAME.set(true);
    assert!(store.commit("p").is_err());
    durable::FAIL_AFTER_RENAME.set(false);
    assert!(partition.lock().unsettled_recorded.is_some());
    store.retire("p").unwrap();
    assert!(partition.lock().unsettled_recorded.is_none());
}

/// A partition that could be neither read nor deleted at start is unavailable
/// during that run, without storing separate discard state. If access returns
/// before the next start without a full feed replacing it, the next start
/// checks it in full again: an intact, verified commit is served again, while
/// a damaged one is still rejected and now deleted.
#[cfg(unix)]
#[test]
fn an_unreadable_undeletable_partition_is_rechecked_on_the_next_start() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    {
        let store = ProviderStore::open(dir.path()).unwrap();
        commit_p(&store);
        feed(&store, "damaged", &[("a", "a.md", "quokka damaged")]);
    }
    let path = |name: &str| dir.path().join("partitions").join(owner_tag(name));
    // Corrupt one segment file in `damaged` while leaving `p` intact.
    let damaged_record = PartitionRecord::load(&path("damaged")).unwrap().unwrap();
    let damaged_commit = damaged_record.commit.unwrap();
    let damaged_file = path("damaged")
        .join(&damaged_commit.generation)
        .join(&damaged_commit.ranking.files[0]);
    let mut bytes = fs::read(&damaged_file).unwrap();
    bytes[0] ^= 0x40;
    fs::write(&damaged_file, bytes).unwrap();

    // Make both directories unreadable and undeletable for the first restart.
    for name in ["p", "damaged"] {
        fs::set_permissions(path(name), fs::Permissions::from_mode(0o000)).unwrap();
    }
    let first = ProviderStore::open(dir.path()).unwrap();
    for name in ["p", "damaged"] {
        assert_eq!(state(&first, name), (ProviderState::Unavailable, None));
        assert_eq!(
            first
                .begin(name, 1, ProviderFeedMode::Full)
                .unwrap_err()
                .code,
            ProviderErrorCode::Internal
        );
    }
    drop(first);

    // Restore permissions before the next start without sending a full feed.
    for name in ["p", "damaged"] {
        fs::set_permissions(path(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let second = ProviderStore::open(dir.path()).unwrap();
    // `p` passes full verification and serves its exact committed state again.
    assert_p(&second);
    // `damaged` still fails verification and is now deleted.
    assert_eq!(
        state(&second, "damaged"),
        (ProviderState::Unavailable, None)
    );
    assert!(!path("damaged").exists());
}

/// `IndexRecord::of` enumerates built-in segment components explicitly instead
/// of calling `IndexMeta::list_segment_files()`. Verify that the recorded file
/// list equals the exact set of segment files Tantivy writes on disk, both
/// before and after a deletion, for both schemas the provider persists.
#[test]
fn index_record_lists_exact_segment_files_on_disk_with_and_without_deletes() {
    use std::collections::BTreeSet;
    use tantivy::indexer::NoMergePolicy;

    fn segment_files_on_disk(dir: &Path) -> BTreeSet<String> {
        const INDEX_LEVEL_FILES: [&str; 4] = [
            "meta.json",
            ".managed.json",
            ".tantivy-meta.lock",
            ".tantivy-writer.lock",
        ];
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if INDEX_LEVEL_FILES.contains(&name.as_str()) {
                    return None;
                }
                assert!(
                    entry.file_type().unwrap().is_file(),
                    "unexpected non-file entry in index dir: {name}"
                );
                Some(name)
            })
            .collect()
    }

    fn assert_exact_files(index: &Index, dir: &Path, expect_delete: bool) {
        let (record, _keep_metas) = IndexRecord::of(index).unwrap();
        let listed: BTreeSet<String> = record.files.iter().cloned().collect();
        assert_eq!(
            listed.len(),
            record.files.len(),
            "IndexRecord::of returned duplicate segment files"
        );
        let on_disk = segment_files_on_disk(dir);
        assert_eq!(
            listed, on_disk,
            "IndexRecord::of must match segment files on disk exactly (expect_delete={expect_delete})"
        );
        assert_eq!(
            listed.iter().any(|name| name.ends_with(".del")),
            expect_delete,
            "unexpected .del presence in {listed:?}"
        );
        assert!(
            !listed.iter().any(|name| name.ends_with(".store.temp")),
            "TempStore must not be listed: {listed:?}"
        );
    }

    // 1. Ranking index schema (`build_schema()`).
    {
        let dir = tempfile::tempdir().unwrap();
        let schema = build_schema();
        let fields = Fields::from_schema(&schema).unwrap();
        let source_key = fields.source_key.unwrap();
        let index = Index::create_in_dir(dir.path(), schema).unwrap();
        register_lexical_analyzer(&index);
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();
        writer.set_merge_policy(Box::new(NoMergePolicy));

        for (id, text) in [("note-a", "alpha content"), ("note-b", "beta content")] {
            let mut doc = TantivyDocument::default();
            doc.add_text(source_key, id);
            doc.add_text(fields.content, text);
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
        assert_exact_files(&index, dir.path(), false);

        writer.delete_term(Term::from_field_text(source_key, "note-a"));
        writer.commit().unwrap();
        assert_exact_files(&index, dir.path(), true);
    }

    // 2. Body-words index schema (`WordsIndex::schema()`).
    {
        let dir = tempfile::tempdir().unwrap();
        let (schema, slot, words, note) = WordsIndex::schema();
        let index = Index::create_in_dir(dir.path(), schema).unwrap();
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();
        writer.set_merge_policy(Box::new(NoMergePolicy));

        for (slot_id, word) in [(1_u64, "alpha"), (2_u64, "beta")] {
            let mut doc = TantivyDocument::default();
            doc.add_u64(slot, slot_id);
            doc.add_text(words, word);
            doc.add_text(note, "{}");
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
        assert_exact_files(&index, dir.path(), false);

        writer.delete_term(Term::from_field_u64(slot, 1));
        writer.commit().unwrap();
        assert_exact_files(&index, dir.path(), true);
    }
}
