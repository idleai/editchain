use super::{
    complete, disputed, frozen, id, operation, BASE, FINAL, INITIAL, LATE, LEFT, NEW, RIGHT,
};
use editchain_engine::{
    decode_op, encode_op,
    queries::{ContentState, PageRequest},
    Admission, Engine,
};

#[test]
fn frozen_records_preserve_exact_encodings_and_hashes() {
    let inputs = frozen().unwrap();
    let expected = INITIAL
        .into_iter()
        .chain([10, 120, 130])
        .map(|n| operation(n).unwrap())
        .chain([disputed().unwrap()])
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), expected.len());
    for (bytes, op) in inputs.iter().zip(expected) {
        assert_eq!(decode_op(bytes).unwrap(), op);
        assert_eq!(&encode_op(&op).unwrap(), bytes);
    }
    let (_dir, engine) = complete().unwrap();
    let q = engine.queries().unwrap();
    for bytes in inputs {
        let op = decode_op(bytes).unwrap();
        let variants = q.record_variants(op.id).unwrap();
        assert!(
            variants.iter().any(|v| v.encoded == bytes
                && v.reference.record_hash == *blake3::hash(bytes).as_bytes()),
            "record hash and exact bytes for {}",
            op.id
        );
    }
}

#[test]
fn replay_twice_into_a_different_directory_then_rebuild() {
    let (_dir, source) = complete().unwrap();
    let mut archive = vec![];
    let _stats = editchain_store::visit_records(source.chain_dir(), &mut |_, bytes| {
        archive.push(bytes.to_vec());
        Ok(())
    })
    .unwrap();
    assert_eq!(archive, frozen().unwrap());
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::open(root.path()).unwrap();
    let inputs = archive.iter().map(Vec::as_slice).collect::<Vec<_>>();
    for replay in [false, true] {
        for bytes in [BASE, LEFT, RIGHT, NEW, LATE] {
            assert_eq!(
                engine.store_blob(bytes).unwrap(),
                crate::reference(bytes).unwrap()
            );
        }
        let result = engine
            .writer()
            .unwrap()
            .append_encoded_batch(&inputs)
            .unwrap();
        if replay {
            assert_eq!(result, vec![Admission::Duplicate; inputs.len()]);
        } else {
            let (conflict, accepted) = result.split_last().unwrap();
            assert_eq!(accepted, [Admission::Accepted; 13]);
            assert_eq!(*conflict, Admission::Conflict);
        }
    }
    let stats = engine.snapshot().unwrap().stats();
    assert_eq!(
        (
            stats.records,
            stats.accepted,
            stats.quarantined,
            stats.duplicates
        ),
        (14, 12, 2, 0)
    );
    let mut q = engine.queries().unwrap();
    let _stats = q.rebuild().unwrap();
    let original = source.queries().unwrap();
    let mut after = None;
    for ids in FINAL.chunks(5) {
        let req = PageRequest { after, limit: 5 };
        let page = q.history(None, req).unwrap();
        assert_eq!(page, original.history(None, req).unwrap());
        assert_eq!(
            page.items
                .iter()
                .map(|e| e.operation.id)
                .collect::<Vec<_>>(),
            ids.iter().copied().map(id).collect::<Vec<_>>()
        );
        after = page.next_after;
    }
    assert_eq!(after, None);
    for reader in [&q, &original] {
        let mut variants = reader
            .record_variants(id(70))
            .unwrap()
            .into_iter()
            .map(|v| v.encoded)
            .collect::<Vec<_>>();
        variants.sort();
        let mut expected = [operation(70).unwrap(), disputed().unwrap()]
            .each_ref()
            .map(|op| encode_op(op).unwrap());
        expected.sort();
        assert_eq!(variants, expected);
    }
    let missing = q
        .history(None, PageRequest::default())
        .unwrap()
        .items
        .into_iter()
        .filter(|e| e.content.iter().any(|c| c.state == ContentState::Missing))
        .map(|e| e.operation.id)
        .collect::<Vec<_>>();
    assert_eq!(missing, [id(110)]);
    assert_eq!(
        q.relationships(None, PageRequest::default()).unwrap(),
        original
            .relationships(None, PageRequest::default())
            .unwrap()
    );
}
