use super::{complete, file, id, operation, start, BASE, LEFT, RIGHT, WITHHELD};
use crate::{found, message};
use editchain_engine::{
    queries::{
        ByteComparison, ContentField, ContentQuery, ContentValue, IndexKey, Lookup, PageRequest,
    },
    Admission, BlobRef, ByteRange, ContentId, PathId, Payload, ScopeRef, SessionId,
};

fn after(n: u64) -> ContentQuery {
    ContentQuery {
        operation: id(n),
        field: ContentField::FileAfter,
    }
}

#[test]
fn same_path_same_time_preserves_both_branches() {
    let (_dir, engine) = start().unwrap();
    let before = engine.queries().unwrap();
    let original = [90, 100].map(|n| found(before.diff(id(n)).unwrap()).unwrap());
    let [left, right] = &original;
    assert_eq!(left.record.operation.clock, right.record.operation.clock);
    assert_ne!(left.record.record_ref, right.record.record_ref);
    drop(before);
    assert_eq!(
        engine.append(&operation(130).unwrap()).unwrap(),
        Admission::Accepted
    );
    let q = engine.queries().unwrap();
    for ((n, session, bytes), old) in [(90, 1, LEFT), (100, 2, RIGHT)].into_iter().zip(original) {
        let diff = found(q.diff(id(n)).unwrap()).unwrap();
        assert_eq!(diff, old);
        assert_eq!(
            diff.record.operation.scope,
            ScopeRef::Session(SessionId(session))
        );
        assert_eq!(
            diff.record
                .operation
                .parent_ids()
                .copied()
                .collect::<Vec<_>>(),
            [id(80)]
        );
        assert_eq!(diff.before.value.bytes(), Some(BASE));
        assert_eq!(diff.after.value.bytes(), Some(bytes));
    }
}

#[test]
fn search_resolves_exact_utf8_bytes_in_each_field() {
    let (_dir, engine) = complete().unwrap();
    let q = engine.queries().unwrap();
    let path = IndexKey::File(PathId(42));
    let page = q
        .search("needle", Some(path), PageRequest::default())
        .unwrap();
    assert_eq!(page.scanned, 5);
    let mut matches = vec![];
    for hit in page.hits {
        for field in hit.fields {
            let op = hit.record_ref.operation;
            let value = found(
                q.content(ContentQuery {
                    operation: op,
                    field: field.field,
                })
                .unwrap(),
            )
            .unwrap();
            assert_eq!(value.record_ref, hit.record_ref);
            assert_eq!(field.range, ByteRange { start: 6, end: 12 });
            assert_eq!(
                value.value.bytes().unwrap().get(6..12),
                Some(b"needle".as_slice())
            );
            matches.push((op, field.field));
        }
    }
    assert_eq!(
        matches,
        [
            (id(90), ContentField::FileAfter),
            (id(100), ContentField::FileAfter),
            (id(110), ContentField::FileBase),
            (id(130), ContentField::FileBase)
        ]
    );
    assert!(
        page.unavailable
            .iter()
            .any(|gap| gap.record_ref.operation == id(110)
                && gap.field == ContentField::FileAfter
                && gap.value == ContentValue::Missing),
        "withheld blob must accompany matches"
    );
    assert_eq!(
        q.search("Needle", None, PageRequest::default())
            .unwrap()
            .hits
            .len(),
        0
    );
}

#[test]
fn empty_search_pages_do_not_hide_binary_tail() {
    let (_dir, engine) = complete().unwrap();
    let mut bytes = vec![0xff; 65_536];
    bytes.extend_from_slice(b"tail\0tail");
    let blob = engine.store_blob(&bytes).unwrap();
    assert_eq!(
        engine.append(&message(200, Payload::Blob(blob))).unwrap(),
        Admission::Accepted
    );
    let q = engine.queries().unwrap();
    let mut page = PageRequest {
        after: None,
        limit: 1,
    };
    for expected in super::FINAL {
        let result = q.search("tail", None, page).unwrap();
        assert_eq!(result.scanned, 1);
        assert_eq!(result.hits.len(), 0);
        assert_eq!(
            result.next_after,
            Some(id(expected)),
            "advance even on a miss"
        );
        page.after = result.next_after;
    }
    let result = q.search("tail", None, page).unwrap();
    assert_eq!(result.next_after, None);
    assert_eq!(result.hits.len(), 1);
    let hit = result.hits.first().unwrap();
    assert_eq!(hit.record_ref.operation, id(200));
    assert_eq!(hit.fields.len(), 1);
    assert_eq!(
        hit.fields.first().unwrap().range,
        ByteRange {
            start: 65_536,
            end: 65_540
        }
    );
}

fn reconstruct(before: &[u8], after: &[u8], change: &ByteComparison) -> std::io::Result<Vec<u8>> {
    let ByteComparison::Changed {
        before: old,
        after: new,
    } = change
    else {
        return Err(std::io::Error::other("expected a byte change"));
    };

    let range = |r: &ByteRange| -> std::io::Result<_> {
        Ok(usize::try_from(r.start).map_err(std::io::Error::other)?
            ..usize::try_from(r.end).map_err(std::io::Error::other)?)
    };
    let old = range(old)?;
    let replacement = after
        .get(range(new)?)
        .ok_or_else(|| std::io::Error::other("invalid after range"))?;
    if before.get(old.clone()).is_none() {
        return Err(std::io::Error::other("invalid before range"));
    }
    let mut rebuilt = before.to_vec();
    drop(rebuilt.splice(old, replacement.iter().copied()));
    Ok(rebuilt)
}

#[test]
fn byte_ranges_reconstruct_both_changes() {
    let (_dir, engine) = complete().unwrap();
    let q = engine.queries().unwrap();
    for (n, bytes) in [(90, LEFT), (100, RIGHT)] {
        let diff = found(q.diff(id(n)).unwrap()).unwrap();
        assert_eq!(reconstruct(BASE, bytes, &diff.comparison).unwrap(), bytes);
    }
    let diff = q.compare(after(90), after(100)).unwrap();
    assert_eq!(
        found(diff.before.clone()).unwrap().value.bytes(),
        Some(LEFT)
    );
    assert_eq!(
        found(diff.after.clone()).unwrap().value.bytes(),
        Some(RIGHT)
    );
    let range = ByteRange { start: 13, end: 14 };
    assert_eq!(
        diff.comparison,
        ByteComparison::Changed {
            before: range,
            after: range
        }
    );
    assert_eq!(reconstruct(LEFT, RIGHT, &diff.comparison).unwrap(), RIGHT);
    assert_eq!(
        q.compare(after(90), after(90)).unwrap().comparison,
        ByteComparison::Identical
    );
}

#[test]
fn missing_revision_is_distinct_from_empty_corrupt_and_unrecorded_fields() {
    let (_dir, engine) = complete().unwrap();
    let invalid = BlobRef {
        len: 1,
        ..crate::reference(LEFT).unwrap()
    };
    let unknown = BlobRef {
        id: ContentId::Hash128([5; 16]),
        len: 1,
    };
    crate::append(
        &engine,
        &[
            message(201, Payload::Empty),
            message(202, Payload::Blob(invalid)),
            message(203, Payload::Blob(unknown)),
        ],
    )
    .unwrap();
    let q = engine.queries().unwrap();
    let diff = found(q.diff(id(110)).unwrap()).unwrap();
    assert_eq!(diff.comparison, ByteComparison::Unavailable);
    assert_eq!(diff.after.value, ContentValue::Missing);
    assert_eq!(
        diff.after.reference.unwrap().id,
        crate::reference(WITHHELD).unwrap().id
    );
    assert_eq!(
        q.compare(after(100), after(110)).unwrap().comparison,
        ByteComparison::Unavailable
    );
    assert_eq!(diff.before.value.bytes(), Some(RIGHT));
    assert_eq!(
        found(q.diff(id(80)).unwrap()).unwrap().before.value,
        ContentValue::NotRecorded
    );
    for (n, want) in [
        (201, ContentValue::Available(vec![])),
        (202, ContentValue::Corrupt),
        (203, ContentValue::Unresolvable),
    ] {
        assert_eq!(
            found(
                q.content(ContentQuery {
                    operation: id(n),
                    field: ContentField::MessageContent
                })
                .unwrap()
            )
            .unwrap()
            .value,
            want
        );
    }
}

#[test]
fn saved_hit_survives_rebuild_and_never_redirects_on_conflict() {
    let (_dir, engine) = complete().unwrap();
    let q = engine.queries().unwrap();
    let hit = q
        .search("needle", None, PageRequest::default())
        .unwrap()
        .hits
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(hit.record_ref.operation, id(90));
    drop(q);
    assert_eq!(
        engine.store_blob(WITHHELD).unwrap(),
        crate::reference(WITHHELD).unwrap()
    );
    let mut q = engine.queries().unwrap();
    let _stats = q.rebuild().unwrap();
    let available = q.search("withheld", None, PageRequest::default()).unwrap();
    assert_eq!(
        available.hits.first().unwrap().record_ref.operation,
        id(110)
    );
    assert_eq!(
        found(q.content(after(90)).unwrap()).unwrap().record_ref,
        hit.record_ref
    );
    assert_eq!(
        found(q.content(after(110)).unwrap()).unwrap().value.bytes(),
        Some(WITHHELD)
    );
    let other = file(90, Some(80), 1, Some(BASE), RIGHT).unwrap();
    assert_eq!(engine.append(&other).unwrap(), Admission::Conflict);
    drop(q.refresh().unwrap());
    assert!(
        matches!(q.content(after(90)).unwrap(), Lookup::Conflicted(variants) if variants.contains(&hit.record_ref)),
        "disputed hit must retain its original variant"
    );
    let remaining = q.search("needle", None, PageRequest::default()).unwrap();
    assert_eq!(
        remaining
            .hits
            .iter()
            .map(|h| h.record_ref.operation)
            .collect::<Vec<_>>(),
        [id(100), id(110), id(130)],
        "only the disputed operation leaves search results"
    );
}

mod recovery;
