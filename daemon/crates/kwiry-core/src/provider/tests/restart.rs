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
        store.retire("q").unwrap();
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
fn an_index_of_another_version_or_partition_is_discarded() {
    let changes: [fn(&mut PartitionRecord); 4] = [
        |record| record.format.push('x'),
        |record| record.partition = "q".to_owned(),
        |record| record.commit.as_mut().unwrap().notes += 1,
        // Two indexes at different commits.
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
    let store = semantic_store(&dir);
    store.begin("p", 1, ProviderFeedMode::Full).unwrap();
    put(&store, "p", "a", "a.md", "quokka");
    store.checkpoint("p", 3).unwrap();
    store.commit("p").unwrap();
    caught_up(&store, "p");
}

/// Stopping on purpose in the middle of an embedding is not a crash.
#[test]
fn closing_while_embedding_is_not_counted_as_a_death() {
    let dir = tempfile::tempdir().unwrap();
    let (store, entered, _resume) = paused_indexer(dir.path());
    commit_p(&store);
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let attempts = store.known("p").unwrap().unwrap().dir.join(EMBED_ATTEMPTS);
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "1");
    store.close();
    assert!(!attempts.exists());
}
