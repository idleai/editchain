//! File queries after more writes, index recovery, and out-of-band blob damage.

use super::super::{file, id, operation, start, BASE, LEFT, RIGHT, WITHHELD};
use super::{after, reconstruct};
use crate::{append, found, reference};
use editchain_engine::{
    queries::{
        ByteComparison, ContentField, ContentQuery, ContentValue, FieldMatch, IndexKey,
        PageRequest, SearchHit,
    },
    ByteRange, Engine, PathId,
};
use editchain_store::BlobStore;
use std::fs;

const PATH: Option<IndexKey> = Some(IndexKey::File(PathId(42)));

#[test]
fn saved_hit_and_comparison_survive_later_edit_and_interrupted_rebuild() {
    let (dir, engine) = start().unwrap();
    let mut q = engine.queries().unwrap();
    let page = q.search("needle", PATH, PageRequest::default()).unwrap();
    let hit = page.hits.first().unwrap();
    assert_eq!(hit.record_ref.operation, id(90));
    let saved = serde_json::to_vec(hit).unwrap();
    let original = q.compare(after(90), after(100)).unwrap();
    append(&engine, &[operation(130).unwrap()]).unwrap();
    drop(q.refresh().unwrap());

    // Block publication after the replacement index has been built.
    let staging = dir.path().join("index-v3/root.next");
    fs::create_dir(&staging).unwrap();
    assert!(q.rebuild().is_err(), "failed publication must be reported");
    assert_eq!(q.compare(after(90), after(100)).unwrap(), original);
    drop(q);
    fs::remove_dir(staging).unwrap();

    let reopened = Engine::open(dir.path()).unwrap();
    let mut q = reopened.queries().unwrap();
    let _stats = q.rebuild().unwrap();
    let restored: SearchHit = serde_json::from_slice(&saved).unwrap();
    let field = restored.fields.first().unwrap();
    let result = found(
        q.content(ContentQuery {
            operation: restored.record_ref.operation,
            field: field.field,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(result.record_ref, restored.record_ref);
    assert_eq!(result.value.bytes(), Some(LEFT));
    assert_eq!(field.range, ByteRange { start: 6, end: 12 });
    assert_eq!(q.compare(after(90), after(100)).unwrap(), original);
    let hits = q
        .search("needle", PATH, PageRequest::default())
        .unwrap()
        .hits;
    assert_eq!(hits.first(), Some(&restored));
    assert!(
        hits.iter().any(|h| h.record_ref.operation == id(130)),
        "later edit is indexed"
    );
}

#[test]
fn missing_snapshot_is_reported_on_the_requested_side_in_both_directions() {
    let (_dir, engine) = start().unwrap();
    append(
        &engine,
        &[file(140, Some(110), 2, Some(WITHHELD), LEFT).unwrap()],
    )
    .unwrap();
    let q = engine.queries().unwrap();
    let revision = found(q.diff(id(140)).unwrap()).unwrap();
    assert_eq!(revision.before.field, ContentField::FileBase);
    assert_eq!(revision.before.value, ContentValue::Missing);
    assert_eq!(
        revision.before.reference.unwrap().id,
        reference(WITHHELD).unwrap().id
    );
    assert_eq!(revision.after.value.bytes(), Some(LEFT));
    assert_eq!(revision.comparison, ByteComparison::Unavailable);

    let missing = after(110);
    let known = after(100);
    for (first, second) in [(missing, known), (known, missing), (missing, missing)] {
        let diff = q.compare(first, second).unwrap();
        assert_eq!((diff.before_query, diff.after_query), (first, second));
        assert_eq!(diff.comparison, ByteComparison::Unavailable);
        for (query, side) in [(first, diff.before), (second, diff.after)] {
            let result = found(side).unwrap();
            assert_eq!(result.record_ref.operation, query.operation);
            assert_eq!(result.field, query.field);
            if query == missing {
                assert_eq!(result.value, ContentValue::Missing);
            } else {
                assert_eq!(result.value.bytes(), Some(RIGHT));
            }
        }
    }
}

#[test]
fn warm_file_queries_recheck_deleted_and_same_length_corrupt_blobs() {
    let (dir, engine) = start().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let path = blobs.path_for(blake3::hash(LEFT).as_bytes());
    let q = engine.queries().unwrap();
    let original = found(q.content(after(90)).unwrap()).unwrap();
    assert_eq!(original.value.bytes(), Some(LEFT));
    assert_eq!(LEFT.len(), RIGHT.len());
    for gap in [ContentValue::Corrupt, ContentValue::Missing] {
        if gap == ContentValue::Corrupt {
            fs::write(&path, RIGHT).unwrap();
        } else {
            fs::rename(&path, dir.path().join("damaged")).unwrap();
        }
        let mut expected = original.clone();
        expected.value = gap;
        assert_eq!(found(q.content(after(90)).unwrap()).unwrap(), expected);
        let diff = found(q.diff(id(90)).unwrap()).unwrap();
        assert_eq!(diff.before.value.bytes(), Some(BASE));
        assert_eq!(diff.after, expected);
        assert_eq!(diff.comparison, ByteComparison::Unavailable);
        let pair = q.compare(after(90), after(100)).unwrap();
        assert_eq!(pair.comparison, ByteComparison::Unavailable);
        assert_eq!(found(pair.before).unwrap(), expected);
        assert_eq!(found(pair.after).unwrap().value.bytes(), Some(RIGHT));
        let page = q.search("needle", PATH, PageRequest::default()).unwrap();
        assert!(
            page.unavailable.contains(&expected),
            "gap retains the original record"
        );
        assert!(!page
            .hits
            .iter()
            .any(|h| h.record_ref == original.record_ref));
        assert!(!q.index().verify_integrity().unwrap().index_matches);
    }
    assert_eq!(engine.store_blob(LEFT).unwrap(), reference(LEFT).unwrap());
    assert_eq!(found(q.content(after(90)).unwrap()).unwrap(), original);
}

#[test]
fn combining_marks_emoji_and_crlf_use_literal_byte_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let before = "e\u{301}\r\n🧪🔎".as_bytes();
    let after_bytes = "e\u{301}\r\n🧪🔍".as_bytes();
    for bytes in [before, after_bytes] {
        let _blob = engine.store_blob(bytes).unwrap();
    }
    append(
        &engine,
        &[file(200, None, 1, Some(before), after_bytes).unwrap()],
    )
    .unwrap();
    let q = engine.queries().unwrap();
    let page = q.search("\r\n🧪🔍", PATH, PageRequest::default()).unwrap();
    assert_eq!(page.hits.len(), 1);
    let hit = page.hits.first().unwrap();
    assert_eq!(hit.record_ref.operation, id(200));
    assert_eq!(
        hit.fields,
        [FieldMatch {
            field: ContentField::FileAfter,
            range: ByteRange { start: 3, end: 13 },
        }]
    );
    let normalized = q.search("é", PATH, PageRequest::default()).unwrap();
    assert!(normalized.hits.is_empty(), "decomposed text stays distinct");
    let diff = found(q.diff(id(200)).unwrap()).unwrap();
    // The magnifiers share three UTF-8 bytes. Only their last byte differs.
    let range = ByteRange { start: 12, end: 13 };
    assert_eq!(
        diff.comparison,
        ByteComparison::Changed {
            before: range,
            after: range
        }
    );
    assert_eq!(
        reconstruct(before, after_bytes, &diff.comparison).unwrap(),
        after_bytes
    );
}

#[test]
fn paged_large_file_search_keeps_first_match_per_field_across_rebuild() {
    let (_dir, engine) = start().unwrap();
    let mut bytes = vec![b'x'; 1_048_573];
    bytes.extend_from_slice(b"target\0target");
    let _blob = engine.store_blob(&bytes).unwrap();
    append(
        &engine,
        &[file(200, Some(100), 2, Some(&bytes), &bytes).unwrap()],
    )
    .unwrap();
    let mut q = engine.queries().unwrap();
    let first = q
        .search(
            "target",
            PATH,
            PageRequest {
                after: None,
                limit: 4,
            },
        )
        .unwrap();
    assert_eq!(first.scanned, 4);
    assert!(first.hits.is_empty());
    assert_eq!(first.next_after, Some(id(110)));
    let _stats = q.rebuild().unwrap();
    let last = q
        .search(
            "target",
            PATH,
            PageRequest {
                after: first.next_after,
                limit: 4,
            },
        )
        .unwrap();
    assert_eq!(last.scanned, 1);
    assert_eq!(last.next_after, None);
    assert_eq!(last.hits.len(), 1);
    let hit = last.hits.first().unwrap();
    assert_eq!(hit.record_ref.operation, id(200));
    let range = ByteRange {
        start: 1_048_573,
        end: 1_048_579,
    };
    assert_eq!(
        hit.fields,
        [ContentField::FileBase, ContentField::FileAfter].map(|field| FieldMatch { field, range })
    );
}
