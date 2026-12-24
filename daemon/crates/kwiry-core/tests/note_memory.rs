// SPDX-License-Identifier: MIT OR Apache-2.0

//! One note's memory and index size must grow with the note, not with the note
//! times its number of sections.
#![cfg(feature = "native")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use kwiry_core::{
    Config, ExtractionCoverage, LexicalSearchRequest, SourceDescriptor, SourceFormat,
    VaultRegistration, build_index, prepare_source_buffer, search_index,
};

const MIB: usize = 1024 * 1024;

struct CountingAllocator;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(live, Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The most memory `run` held at once beyond what was already in use.
fn peak_during<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let baseline = LIVE.load(Ordering::SeqCst);
    PEAK.store(baseline, Ordering::SeqCst);
    let value = run();
    (value, PEAK.load(Ordering::SeqCst).saturating_sub(baseline))
}

fn index_note(links: usize) -> String {
    let mut source = String::from("# Everything\n");
    for link in 0..links {
        if link % 10 == 0 {
            source.push_str(&format!("\n## Topic {} overview\n\n", link / 10));
        }
        source.push_str(&format!(
            "- [[Projects/Area {}/Meeting notes {link:05}|Meeting {link}]]\n",
            link % 97
        ));
    }
    source
}

fn many_names_note(aliases: usize, sections: usize) -> String {
    let mut source = String::from("---\ntitle: Everyone\naliases:\n");
    for alias in 0..aliases {
        source.push_str(&format!("  - Name{alias:04}\n"));
    }
    source.push_str("---\n");
    for section in 0..sections {
        source.push_str(&format!("\n# H{section}\n\nword{section}\n"));
    }
    source
}

fn directory_bytes(path: &Path) -> usize {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                directory_bytes(&entry.path())
            } else {
                entry.metadata().unwrap().len() as usize
            }
        })
        .sum()
}

// One test on purpose: the counting allocator sees the whole process, so these
// measurements cannot run beside each other.
#[test]
fn one_note_never_multiplies_its_metadata_by_its_sections() {
    let source = index_note(3_000);
    let (prepared, preparing) = peak_during(|| {
        prepare_source_buffer(
            &SourceDescriptor {
                vault_id: "memory".to_owned(),
                room: None,
                path: "index.md".to_owned(),
                format: SourceFormat::Markdown,
                byte_length: source.len() as u64,
                mtime: 1,
                mtime_nanos: 1,
            },
            source.as_bytes(),
        )
        .unwrap()
    });
    assert_eq!(prepared.coverage, ExtractionCoverage::IndexedComplete);
    assert!(prepared.chunks.len() >= 300);
    assert!(
        prepared
            .chunks
            .iter()
            .all(|chunk| chunk.links_out.len() == 3_000)
    );
    let encoded = serde_json::to_string(&prepared).unwrap().len();
    drop(prepared);
    println!(
        "links: source={} preparing={preparing} encoded={encoded}",
        source.len()
    );
    assert!(preparing < 8 * MIB, "preparing held {preparing} bytes");
    assert!(encoded < 6 * source.len(), "encoded {encoded} bytes");

    let links = build_and_search(&source, "Meeting 02999");
    println!("links: building={} index={}", links.peak, links.index_bytes);
    assert_eq!(links.coverage, ExtractionCoverage::IndexedComplete);
    assert!(
        links.index_bytes < 2 * MIB,
        "links index took {} bytes",
        links.index_bytes
    );

    let source = many_names_note(5_000, 4_000);
    let names = build_and_search(&source, "word3999");
    println!(
        "names: source={} building={} index={}",
        source.len(),
        names.peak,
        names.index_bytes
    );
    assert_eq!(names.headings, [["H3999"]], "text stays searchable");
    assert_eq!(names.coverage, ExtractionCoverage::IndexedPartial);
    assert!(names.peak < 256 * MIB, "building held {} bytes", names.peak);
    assert!(
        names.index_bytes < 24 * MIB,
        "names index took {} bytes",
        names.index_bytes
    );
}

struct Built {
    headings: Vec<Vec<String>>,
    coverage: ExtractionCoverage,
    peak: usize,
    index_bytes: usize,
}

fn build_and_search(source: &str, query: &str) -> Built {
    let temporary = tempfile::tempdir().unwrap();
    let vault = temporary.path().join("vault");
    let index = temporary.path().join("index");
    fs::create_dir(&vault).unwrap();
    fs::write(vault.join("note.md"), source).unwrap();
    let config = Config {
        vaults: vec![VaultRegistration {
            snapshot_id: None,
            id: "memory".into(),
            path: vault,
            room: None,
        }],
        ..Config::default()
    };
    let (stats, peak) = peak_during(|| build_index(&config, &index).unwrap());
    assert_eq!(stats.documents, 1);
    let hits = search_index(
        &index,
        &LexicalSearchRequest {
            query: query.into(),
            limit: 5,
            vault_id: None,
        },
    )
    .unwrap();
    Built {
        coverage: hits[0].coverage,
        headings: hits.into_iter().map(|hit| hit.heading_path).collect(),
        peak,
        index_bytes: directory_bytes(&index),
    }
}
