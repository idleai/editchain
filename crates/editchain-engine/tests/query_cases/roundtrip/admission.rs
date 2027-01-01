use super::{complete, disputed, frozen, id, operation, LATE};
use crate::found;
use editchain_engine::{
    activity::{Field, ItemId, Operation},
    encode_op,
    queries::{ContentField, ContentQuery, EntityRef, Lookup, PageRequest, RelationshipKind},
    Admission, BlobResolution, Engine,
};
use std::{
    env, fs,
    io::{self, BufRead as _, BufReader, Write as _},
    process::{Command, Stdio},
};

#[test]
fn exact_batch_replay_is_physically_inert() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = frozen().unwrap();
    let initial = inputs.get(..10).unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mut batch = initial.to_vec();
    batch.extend_from_slice(initial);
    let results = engine
        .writer()
        .unwrap()
        .append_encoded_batch(&batch)
        .unwrap();
    assert_eq!(
        results,
        [
            vec![Admission::Accepted; 10],
            vec![Admission::Duplicate; 10]
        ]
        .concat()
    );
    let revision = engine.queries().unwrap().index().revision();
    let reopened = Engine::open(dir.path()).unwrap();
    assert_eq!(
        reopened
            .writer()
            .unwrap()
            .append_encoded_batch(initial)
            .unwrap(),
        vec![Admission::Duplicate; 10]
    );
    assert_eq!(reopened.queries().unwrap().index().revision(), revision);
    let stats = reopened.snapshot().unwrap().stats();
    assert_eq!((stats.records, stats.duplicates), (10, 0));
}

#[test]
fn partial_frame_then_full_batch_preserves_both_checks() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    // Write through the failed check, then lose the last byte of the retry frame.
    // Both batches use the original bytes, including the separate approval link.
    let scenario = [10, 20, 30, 40, 50, 60];
    let records = scenario.map(|n| encode_op(&operation(n).unwrap()).unwrap());
    let inputs = records.each_ref().map(Vec::as_slice);
    let (second, prefix) = inputs.split_last().unwrap();
    let output = engine.store_blob(LATE).unwrap();
    assert_eq!(
        engine
            .writer()
            .unwrap()
            .append_encoded_batch(prefix)
            .unwrap(),
        [Admission::Accepted; 5]
    );
    let log = dir.path().join("000000.eclog");
    let boundary = fs::metadata(&log).unwrap().len();
    assert_eq!(engine.append_encoded(second).unwrap(), Admission::Accepted);
    let len = fs::metadata(&log).unwrap().len();
    assert!(len > boundary, "retry must extend the first segment");
    fs::OpenOptions::new()
        .write(true)
        .open(&log)
        .unwrap()
        .set_len(len.checked_sub(1).unwrap())
        .unwrap();
    let partial = engine.snapshot().unwrap();
    assert_eq!(partial.get(id(50)), Some(&operation(50).unwrap()));
    assert_eq!(partial.get(id(60)), None);
    assert_eq!(partial.stats().incomplete_tails, 1);
    for expected in [Admission::Accepted, Admission::Duplicate] {
        let reopened = Engine::open(dir.path()).unwrap();
        let result = reopened
            .writer()
            .unwrap()
            .append_encoded_batch(&inputs)
            .unwrap();
        let (last, prior) = result.split_last().unwrap();
        assert_eq!(prior, [Admission::Duplicate; 5]);
        assert_eq!(*last, expected);
    }
    let reopened = Engine::open(dir.path()).unwrap();
    let stats = reopened.snapshot().unwrap().stats();
    assert_eq!((stats.records, stats.accepted, stats.duplicates), (6, 6, 0));
    let q = reopened.queries().unwrap();
    for (n, encoded) in scenario.into_iter().zip(inputs) {
        let row = found(q.operation(id(n)).unwrap()).unwrap();
        assert_eq!(row.operation, operation(n).unwrap());
        assert_eq!(
            row.record_ref.record_hash,
            *blake3::hash(encoded).as_bytes()
        );
    }
    for (n, bytes, reference) in [
        (50, LATE, Some(output.into())),
        (60, b"passed".as_slice(), None),
    ] {
        let result = found(
            q.content(ContentQuery {
                operation: id(n),
                field: ContentField::Record(Field::Output),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(result.value.bytes(), Some(bytes));
        assert_eq!(result.reference, reference);
    }
}

#[test]
fn process_dies_after_durable_append_before_ack() {
    const CHILD: &str = "EDITCHAIN_ROUNDTRIP_WRITER";
    if let Some(root) = env::var_os(CHILD) {
        let engine = Engine::open(root).unwrap();
        let mut writer = engine.writer().unwrap();
        assert_eq!(
            writer.store_blob(LATE).unwrap(),
            crate::reference(LATE).unwrap()
        );
        assert_eq!(
            writer.append(&operation(50).unwrap()).unwrap(),
            Admission::Accepted
        );
        // Signal only after both writes return. A separate line keeps the marker
        // independent of the test harness output on the same pipe.
        writeln!(io::stdout().lock(), "\nwriter ready").unwrap();
        // Parent terminates this process while the writer still holds its lock.
        let mut line = String::new();
        let _read = io::stdin().read_line(&mut line).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "query_cases::roundtrip::admission::process_dies_after_durable_append_before_ack",
            "--nocapture",
        ])
        .env(CHILD, dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let (signal, barrier) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let ready = output
            .lines()
            .map_while(Result::ok)
            .any(|line| line == "writer ready");
        let _sent = signal.send(ready);
    });
    let ready = barrier.recv_timeout(std::time::Duration::from_secs(30));
    let held = engine.writer().err().map(|err| err.kind());
    child.kill().unwrap();
    let status = child.wait().unwrap();
    reader.join().unwrap();
    assert_eq!(
        ready,
        Ok(true),
        "child did not reach the durability barrier: {status}"
    );
    assert_eq!(
        held,
        Some(io::ErrorKind::WouldBlock),
        "writer lock must still be held before termination"
    );
    assert!(!status.success(), "child must stop before acknowledging");
    assert_eq!(
        engine.append(&operation(50).unwrap()).unwrap(),
        Admission::Duplicate
    );
    assert_eq!(engine.snapshot().unwrap().stats().records, 1);
    assert_eq!(
        engine
            .resolve_blob(&crate::reference(LATE).unwrap())
            .unwrap(),
        BlobResolution::Found(LATE.to_vec())
    );
}

#[test]
fn conflicts_survive_in_both_orders() {
    let original = operation(70).unwrap();
    let conflict = disputed().unwrap();
    for pair in [[&original, &conflict], [&conflict, &original]] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path()).unwrap();
        let [a, b] = pair.map(|op| encode_op(op).unwrap());
        assert_eq!(engine.append_encoded(&a).unwrap(), Admission::Accepted);
        let revision = engine.queries().unwrap().index().revision();
        assert_eq!(engine.append_encoded(&b).unwrap(), Admission::Conflict);
        for bytes in [&a, &b] {
            assert_eq!(engine.append_encoded(bytes).unwrap(), Admission::Duplicate);
        }
        let q = engine.queries().unwrap();
        assert!(
            matches!(q.operation(id(70)).unwrap(), Lookup::Conflicted(v) if v.len() == 2),
            "both variants must be quarantined"
        );
        let changes = q.index().changes_since(&revision, 1).unwrap().unwrap();
        assert_eq!(
            changes
                .changes
                .iter()
                .map(|c| (c.operation, c.kind))
                .collect::<Vec<_>>(),
            [(id(70), editchain_engine::queries::IndexChangeKind::Removed)]
        );
        let mut actual = q
            .record_variants(id(70))
            .unwrap()
            .into_iter()
            .map(|v| v.encoded)
            .collect::<Vec<_>>();
        let mut expected = [a, b];
        expected.sort();
        actual.sort();
        assert_eq!(actual, expected);
    }
}

#[test]
fn retry_precedes_failure_and_preserves_attribution() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    crate::append(&engine, &[60, 50, 30, 20].map(|n| operation(n).unwrap())).unwrap();
    let before = engine.queries().unwrap();
    let meta = found(before.operation_meta(id(20)).unwrap()).unwrap();
    assert!(
        matches!(meta.parents.as_slice(), [p] if p.operation == id(10) && p.record == Lookup::Missing),
        "pending parent must retain its ID"
    );
    drop(before);
    assert_eq!(
        engine.append(&operation(10).unwrap()).unwrap(),
        Admission::Accepted
    );
    let q = engine.queries().unwrap();
    for (n, parent) in [(60, 50), (50, 30), (30, 20), (20, 10)] {
        let meta = found(q.operation_meta(id(n)).unwrap()).unwrap();
        assert!(
            matches!(meta.parents.as_slice(), [p] if p.operation == id(parent) && matches!(p.record, Lookup::Found(_))),
            "direct recorded parent must resolve"
        );
        assert_eq!(meta.record.operation, operation(n).unwrap());
        let event = Operation::view(&meta.record.operation).unwrap();
        assert_eq!(
            (event.recorder, event.author, event.session),
            (
                ItemId(id(900)),
                Some(ItemId(id(901))),
                Some(ItemId(id(902)))
            )
        );
    }
}

#[test]
fn link_is_bidirectional_to_find_but_directional_to_read() {
    let (_dir, engine) = complete().unwrap();
    let q = engine.queries().unwrap();
    for endpoint in [20, 30] {
        let edges = q
            .relationships(
                Some(EntityRef::Operation(id(endpoint))),
                PageRequest::default(),
            )
            .unwrap();
        let links = edges
            .items
            .iter()
            .filter(|edge| edge.kind == RelationshipKind::Recorded("approved".into()))
            .collect::<Vec<_>>();
        assert_eq!(links.len(), 1);
        let link = links.first().unwrap();
        assert_eq!(
            (link.source, link.target, link.record_ref.operation),
            (
                EntityRef::Operation(id(30)),
                EntityRef::Operation(id(20)),
                id(40)
            )
        );
    }
    let correction = q
        .relationships(Some(EntityRef::Operation(id(120))), PageRequest::default())
        .unwrap();
    assert!(
        correction
            .items
            .iter()
            .any(|edge| edge.record_ref.operation == id(120)
                && edge.source == EntityRef::Operation(id(120))
                && edge.target == EntityRef::Operation(id(20))
                && edge.kind == RelationshipKind::Recorded("annotates".into())),
        "the correction must still cite the original proposal"
    );
    for n in [40, 120] {
        assert_eq!(
            found(q.operation_meta(id(n)).unwrap())
                .unwrap()
                .parents
                .len(),
            0
        );
    }
    assert_eq!(
        found(q.operation(id(20)).unwrap()).unwrap().operation,
        operation(20).unwrap()
    );
}
