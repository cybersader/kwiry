//! Long runs of edits, renames and deletions must leave exactly what a rebuild
//! would, without growing the index or altering generations already published.
use super::*;

struct Rng(u64);
impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % bound
    }
}

fn note(rng: &mut Rng, id: usize) -> String {
    let length = 5 + rng.below(300);
    let seed = rng.below(1 << 30) as u64;
    format!("# Note {id}\nunique{id}\n\n{}", drift_note(seed, length))
}

fn rounds() -> usize {
    std::env::var("KWIRY_CHURN_ROUNDS")
        .ok()
        .map_or(30, |value| value.parse().unwrap())
}

fn index_dirs(config: &Config, active: &crate::GenerationPaths) -> Vec<PathBuf> {
    match config.server.profile {
        HostProfile::Desktop => vec![active.index_dir.clone()],
        HostProfile::OpenClast => config
            .vaults
            .iter()
            .map(|vault| {
                partition_index_dir(&active.partitions_dir, &config.resource_key(vault).unwrap())
            })
            .collect(),
    }
}

fn hits(config: &Config, runtime: &SearchRuntime, query: &str) -> Vec<(String, f32)> {
    let mut probe = request(query);
    probe.limit = 100;
    let found = match config.server.profile {
        HostProfile::Desktop => runtime.search(&probe).unwrap(),
        HostProfile::OpenClast => {
            let resources: Vec<_> = config
                .vaults
                .iter()
                .map(|vault| config.resource_key(vault).unwrap())
                .collect();
            runtime
                .search_authorized(query, 100, &SearchFilters::default(), &resources)
                .unwrap()
        }
    };
    found
        .into_iter()
        .map(|hit| (hit.chunk_id, hit.score))
        .collect()
}

/// Scores are `f32` sums whose rounding depends on how passages are spread over
/// segments, which differs between any two builds. Results may trade places, or
/// replace each other at the cut-off, only when their scores agree this closely.
/// Two rebuilds of the same notes already differ this way when scores tie.
const TIE: f32 = 1e-5;

fn assert_same_ranking(query: &str, live: &[(String, f32)], clean: &[(String, f32)]) {
    assert_eq!(live.len(), clean.len(), "{query}: result count");
    for (rank, (left, right)) in live.iter().zip(clean).enumerate() {
        let context = format!("{query} at rank {rank}: {left:?} against {right:?}");
        assert!((left.1 - right.1).abs() <= TIE, "{context}");
        if left.0 != right.0 {
            println!("near tie, {context}");
        }
    }
    for (one, other) in [(live, clean), (clean, live)] {
        let scores: BTreeMap<_, _> = other.iter().map(|(id, score)| (id, *score)).collect();
        let cut_off = other.last().map_or(0.0, |hit| hit.1);
        for (id, score) in one {
            let expected = scores.get(id).copied().unwrap_or(cut_off);
            assert!(
                (score - expected).abs() <= TIE,
                "{query}: {id} scored {score}, expected {expected}"
            );
        }
    }
}

/// The rows a rebuild must reproduce. Everything a row records is a function of
/// the source, so complete equality is the claim.
fn assert_matches_rebuild(config: &Config, runtime: &SearchRuntime, manager: &IndexManager) {
    let rebuilt = tempdir().unwrap();
    build_index(config, rebuilt.path()).unwrap();
    let fresh_runtime = SearchRuntime::new();
    let mut fresh =
        IndexManager::open(config.clone(), rebuilt.path(), fresh_runtime.clone()).unwrap();
    // A governed index answers nothing until a pass has checked its rooms.
    assert_eq!(fresh.reconcile(config.clone()).unwrap().changed_sources, 0);
    assert_eq!(manager.manifest().files, fresh.manifest().files);
    for query in [
        "alpha",
        "beta gamma",
        "sigma tau upsilon",
        "note",
        "unique7",
        "omeg",
    ] {
        let live = hits(config, runtime, query);
        let clean = hits(config, &fresh_runtime, query);
        assert_same_ranking(query, &live, &clean);
    }
    fresh.shutdown().unwrap();
}

fn churn(mut config: Config, vault: &Path, data: &Path) {
    let mut rng = Rng(41);
    let mut notes = BTreeMap::new();
    for id in 0..150 {
        let path = vault.join(format!("n{id}.md"));
        fs::write(&path, note(&mut rng, id)).unwrap();
        notes.insert(id, path);
    }
    build_index(&config, data).unwrap();
    let runtime = SearchRuntime::new();
    let mut manager = IndexManager::open(config.clone(), data, runtime.clone()).unwrap();
    manager.reconcile(config.clone()).unwrap();
    let mut next = 150;
    for round in 1..=rounds() {
        for _ in 0..5 {
            let ids: Vec<_> = notes.keys().copied().collect();
            let id = ids[rng.below(ids.len())];
            match rng.below(10) {
                0 | 1 => {
                    let moved = vault.join(format!("moved{round}-{next}.md"));
                    fs::rename(&notes[&id], &moved).unwrap();
                    notes.insert(id, moved);
                }
                2 => {
                    fs::remove_file(notes.remove(&id).unwrap()).unwrap();
                }
                3 => {
                    let path = vault.join(format!("n{next}.md"));
                    fs::write(&path, note(&mut rng, next)).unwrap();
                    notes.insert(next, path);
                }
                _ => fs::write(&notes[&id], note(&mut rng, id)).unwrap(),
            }
            next += 1;
        }
        if config.vaults[0].snapshot_id.is_some() && round % 7 == 0 {
            config.vaults[0].snapshot_id = Some(format!("snapshot:{round}").parse().unwrap());
        }
        let report = manager.reconcile(config.clone()).unwrap();
        // Every other registered room holds exactly one note.
        assert_eq!(report.documents, notes.len() + config.vaults.len() - 1);

        let active = DataRoot::new(data).active().unwrap().unwrap();
        for dir in index_dirs(&config, &active) {
            assert_eq!(resident_deleted_docs(&dir), 0);
            let (index, _) = open_index_dir(&dir).unwrap();
            let segments = index.searchable_segment_metas().unwrap();
            assert!(
                segments.len() < 60,
                "round {round}: {} segments",
                segments.len()
            );
            // Nothing but live segments, metadata and locks may accumulate.
            let live: BTreeSet<_> = segments.iter().map(|s| s.id().uuid_string()).collect();
            for entry in fs::read_dir(&dir).unwrap() {
                let name = entry.unwrap().file_name().into_string().unwrap();
                let stem = name.split('.').next().unwrap();
                assert!(stem.len() != 32 || live.contains(stem), "stray {name}");
            }
        }
        let generations = fs::read_dir(data.join("generations")).unwrap().count();
        assert!(generations <= 3, "round {round}: {generations} generations");
        if round % 15 == 0 || round == rounds() {
            assert_matches_rebuild(&config, &runtime, &manager);
        }
    }
    manager.shutdown().unwrap();
    // A restart trusts nothing it inherited and must still agree.
    let runtime = SearchRuntime::new();
    let mut manager = IndexManager::open(config.clone(), data, runtime.clone()).unwrap();
    assert_eq!(
        manager.reconcile(config.clone()).unwrap().changed_sources,
        0
    );
    assert_matches_rebuild(&config, &runtime, &manager);
    manager.shutdown().unwrap();
}

#[test]
fn random_desktop_changes_end_exactly_where_a_rebuild_does() {
    let temporary = tempdir().unwrap();
    let vault = temporary.path().join("vault");
    fs::create_dir(&vault).unwrap();
    let config = Config {
        vaults: vec![VaultRegistration {
            snapshot_id: None,
            id: "fixture".into(),
            path: vault.clone(),
            room: None,
        }],
        ..Config::default()
    };
    churn(config, &vault, &temporary.path().join("data"));
}

#[cfg(target_os = "linux")]
#[test]
fn random_governed_changes_end_exactly_where_a_rebuild_does() {
    let temporary = tempdir().unwrap();
    let vault = temporary.path().join("first");
    let other = temporary.path().join("second");
    fs::create_dir(&vault).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(other.join("still.md"), "alpha beta gamma unique7").unwrap();
    let room = |path: &Path, room: &str, label: Option<&str>| VaultRegistration {
        snapshot_id: label.map(|label| label.parse().unwrap()),
        id: "fixture".into(),
        path: path.to_path_buf(),
        room: Some(room.into()),
    };
    let config = openclast_config(vec![
        room(&vault, "garden", Some("snapshot:0")),
        room(&other, "orchard", None),
    ]);
    churn(config, &vault, &temporary.path().join("data"));
}

/// The rows a pass may skip preparing are only those this process prepared.
/// A strict pass still reads and hashes every byte and repeats every warning.
#[test]
fn unchanged_sources_are_read_and_reported_but_prepared_once_per_process() {
    let temporary = tempdir().unwrap();
    let vault = temporary.path().join("vault");
    let data = temporary.path().join("data");
    fs::create_dir(&vault).unwrap();
    fs::write(vault.join("good.md"), "apricot").unwrap();
    fs::write(vault.join("bad.txt"), b"nul\0byte").unwrap();
    let config = Config {
        vaults: vec![VaultRegistration {
            snapshot_id: None,
            id: "fixture".into(),
            path: vault.clone(),
            room: None,
        }],
        ..Config::default()
    };
    build_index(&config, &data).unwrap();
    let mut manager = IndexManager::open(config.clone(), &data, SearchRuntime::new()).unwrap();
    // An inherited row that misdescribes its own bytes is corrected, not trusted.
    let IndexManagerInner::Desktop(desktop) = &mut manager.inner else {
        unreachable!()
    };
    for file in desktop.manifest.files.values_mut() {
        file.chunk_count += 1;
    }
    let first = manager.reconcile(config.clone()).unwrap();
    assert_eq!(first.chunks, 1);
    let second = manager.reconcile(config.clone()).unwrap();
    assert_eq!(second.source_files_read, 2);
    assert_eq!(second.source_bytes_read, first.source_bytes_read);
    assert_eq!(second.warnings, first.warnings);
    assert_eq!(second.warnings.len(), 1);
    assert_eq!(second.generation, first.generation);
    manager.shutdown().unwrap();
}

/// One pass that changes notes in several segments must not join those segments.
/// The joined segment would never be split again, so every later edit to any of
/// its notes would rewrite most of the collection.
#[test]
fn a_change_across_large_segments_does_not_join_them() {
    let temporary = tempdir().unwrap();
    let vault = temporary.path().join("vault");
    let data = temporary.path().join("data");
    fs::create_dir(&vault).unwrap();
    let config = Config {
        vaults: vec![VaultRegistration {
            snapshot_id: None,
            id: "fixture".into(),
            path: vault.clone(),
            room: None,
        }],
        ..Config::default()
    };
    // Each note holds 100 passages, so each half holds 6,000.
    let write = |id: usize, word: &str| {
        let text: String = (0..100)
            .map(|section| format!("# Section {section}\n{word} note{id}\n"))
            .collect();
        fs::write(vault.join(format!("n{id}.md")), text).unwrap();
    };
    (0..60).for_each(|id| write(id, "first"));
    build_index(&config, &data).unwrap();
    let runtime = SearchRuntime::new();
    let mut manager = IndexManager::open(config.clone(), &data, runtime.clone()).unwrap();
    (60..120).for_each(|id| write(id, "first"));
    manager.reconcile(config.clone()).unwrap();

    let segments = || -> BTreeMap<String, u32> {
        let active = DataRoot::new(&data).active().unwrap().unwrap();
        let (index, _) = open_index_dir(&active.index_dir).unwrap();
        let metas = index.searchable_segment_metas().unwrap();
        metas
            .iter()
            .map(|meta| (meta.id().uuid_string(), meta.max_doc()))
            .collect()
    };
    let before = segments();
    (0..120).step_by(10).for_each(|id| write(id, "second"));
    let report = manager.reconcile(config).unwrap();
    assert_eq!(report.changed_sources, 12);
    let after = segments();

    let rewritten = before.keys().filter(|id| !after.contains_key(*id)).count();
    assert!(rewritten >= 2, "the change must reach several segments");
    assert!(
        after.values().max() <= before.values().max(),
        "segments were joined: {before:?} became {after:?}"
    );
    assert_eq!(after.values().sum::<u32>(), 12_000);
    assert_eq!(
        runtime.search(&request("note10 second")).unwrap()[0].path,
        "n10.md"
    );
    manager.shutdown().unwrap();
}
