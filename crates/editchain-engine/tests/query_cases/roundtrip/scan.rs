//! Compare a returning history consumer with a fresh read of the canonical log.

use super::{complete, disputed, id, operation, start, FINAL, LATE};
use editchain_engine::{
    queries::{ContentState, HistoryEntry, HistoryScan, IndexChangeKind, ScanPage, ScanToken},
    Admission, ChainId, Engine, OpId, Payload,
};
use std::{collections::BTreeMap, env, fs, io, process::Command};

const CHAIN: ChainId = ChainId(17);

type Rows = BTreeMap<OpId, HistoryEntry>;

fn fresh(engine: &Engine) -> io::Result<Rows> {
    let q = engine.queries()?;
    let mut rows = Rows::new();
    for op in engine.snapshot()?.operations() {
        let entry = crate::found(q.operation(op.id)?)?;
        if &entry.operation != op {
            return Err(io::Error::other("snapshot differs from index"));
        }
        if rows.insert(op.id, entry).is_some() {
            return Err(io::Error::other("duplicate row"));
        }
    }
    Ok(rows)
}

// One handle per call. Resolve the metadata against the same revision before releasing it.
fn poll(
    engine: &Engine,
    token: Option<&ScanToken>,
    limit: usize,
    rows: &mut Rows,
) -> io::Result<ScanPage> {
    let q = engine.queries()?;
    let HistoryScan::Page(page) = q.scan_history(CHAIN, token, limit)? else {
        return Err(io::Error::other("unexpected rebuild"));
    };
    if page.changes.len() > limit || page.revision != q.index().revision() {
        return Err(io::Error::other("page size or revision mismatch"));
    }
    for update in &page.changes {
        let id = update.change.operation;
        if let Some(current) = &update.current {
            let row = crate::found(q.operation(id)?)?;
            if row.record_ref != current.record_ref || row.content != current.content {
                return Err(io::Error::other("stale record or content status"));
            }
            let _previous = rows.insert(id, row);
        } else {
            let _previous = rows.remove(&id);
        }
    }
    Ok(page)
}

// Serialize each continuation to simulate a persistent consumer. A fixed bound
// makes a stalled or cycling token fail deterministically for this fixture.
fn catch_up(
    engine: &Engine,
    mut token: ScanToken,
    limit: usize,
    rows: &mut Rows,
) -> io::Result<ScanToken> {
    for _ in 0..32 {
        let bytes = serde_json::to_vec(&token)?;
        let restored = serde_json::from_slice(&bytes)?;
        let page = poll(engine, Some(&restored), limit, rows)?;
        if page.complete {
            return Ok(page.next);
        }
        if page.next == token {
            return Err(io::Error::other("stalled scan"));
        }
        token = page.next;
    }
    Err(io::Error::other("fixture scan did not converge"))
}

fn publish(engine: &Engine, op: &editchain_engine::Op, expected: Admission) -> io::Result<()> {
    if engine.append(op)? != expected {
        return Err(io::Error::other(format!(
            "unexpected admission for {}",
            op.id
        )));
    }
    drop(engine.queries()?);
    Ok(())
}

fn late(engine: &Engine) -> io::Result<()> {
    publish(engine, &operation(10)?, Admission::Accepted)?;
    let _stored = engine.store_blob(LATE)?;
    drop(engine.queries()?);
    Ok(())
}

fn correction(engine: &Engine) -> io::Result<()> {
    publish(engine, &operation(120)?, Admission::Accepted)?;
    publish(engine, &disputed()?, Admission::Conflict)
}

#[test]
fn limits_and_exact_multiples() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mut rows = Rows::new();
    let empty = poll(&engine, None, 1, &mut rows).unwrap();
    assert!(
        empty.complete && empty.changes.is_empty(),
        "empty initial page"
    );
    let mut writer = engine.writer().unwrap();
    let bytes = (1..=1001)
        .map(|n| editchain_engine::encode_op(&crate::message(n, Payload::Empty)).unwrap())
        .collect::<Vec<_>>();
    let admitted = writer
        .append_encoded_batch(&bytes.iter().map(Vec::as_slice).collect::<Vec<_>>())
        .unwrap();
    assert_eq!(admitted, vec![Admission::Accepted; 1001]);
    drop(writer);
    let q = engine.queries().unwrap();
    for limit in [0, 1001] {
        assert!(
            q.scan_history(CHAIN, None, limit).is_err()
                && q.scan_history(CHAIN, Some(&empty.next), limit).is_err(),
            "invalid history page size {limit}"
        );
    }
    let rev = q.index().revision();
    assert!(
        q.index().changes_since(&rev, 10001).is_err(),
        "oversized journal read"
    );
    assert!(
        q.index()
            .changes_since(&rev, 10000)
            .unwrap()
            .unwrap()
            .complete,
        "empty journal poll"
    );
    drop(q);
    let first = poll(&engine, None, 1000, &mut rows).unwrap();
    assert_eq!(rows.len(), 1000);
    assert_eq!(rows.keys().next_back(), Some(&id(1000)));
    assert!(!first.complete, "one more item");
    let last = poll(&engine, Some(&first.next), 1, &mut rows).unwrap();
    assert!(last.complete, "exact page boundary");
    assert_eq!(last.changes.len(), 1);
    assert_eq!(rows.len(), 1001);
}

#[test]
fn returning_reader_converges_after_late_parent_content_and_retraction() {
    let (_dir, engine) = start().unwrap();
    let mut rows = Rows::new();
    let first = poll(&engine, None, 7, &mut rows).unwrap();
    assert_eq!(rows.keys().next_back(), Some(&id(80)));
    late(&engine).unwrap();
    correction(&engine).unwrap();
    let reopened = Engine::open(engine.chain_dir()).unwrap();
    let _done = catch_up(&reopened, first.next, 7, &mut rows).unwrap();
    let expected = fresh(&reopened).unwrap();
    assert_eq!(
        rows.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "returning reader must include late parent 10 and retract disputed 70"
    );
    assert_eq!(rows, expected, "content availability must also converge");
}

#[test]
fn journal_matches_the_three_expected_pages() {
    use IndexChangeKind::{Added, Content, Removed};
    let (_dir, engine) = start().unwrap();
    let mut rows = Rows::new();
    let first = poll(&engine, None, 5, &mut rows).unwrap();
    assert_eq!(
        rows.keys().copied().collect::<Vec<_>>(),
        [20, 30, 40, 50, 60].map(id)
    );
    assert_eq!(
        rows.get(&id(50)).unwrap().content.first().unwrap().state,
        ContentState::Missing
    );
    late(&engine).unwrap();
    let second = poll(&engine, Some(&first.next), 5, &mut rows).unwrap();
    assert!(!second.complete, "changes arrived during bootstrap");
    assert_eq!(
        second
            .changes
            .iter()
            .map(|row| row.change.operation)
            .collect::<Vec<_>>(),
        [70, 80, 90, 100, 110].map(id)
    );
    let mut cursor = second.next;
    correction(&engine).unwrap();
    for (i, want) in [
        vec![(Added, id(10)), (Content, id(50))],
        vec![(Added, id(120)), (Removed, id(70))],
        vec![(Added, id(130))],
    ]
    .into_iter()
    .enumerate()
    {
        let page = poll(&engine, Some(&cursor), 2, &mut rows).unwrap();
        assert_eq!(
            page.changes
                .iter()
                .map(|c| (c.change.kind, c.change.operation))
                .collect::<Vec<_>>(),
            want
        );
        assert_eq!(page.complete, i == 2);
        cursor = page.next;
        if i == 0 {
            publish(&engine, &operation(130).unwrap(), Admission::Accepted).unwrap();
        }
    }
    assert_eq!(rows.keys().copied().collect::<Vec<_>>(), FINAL.map(id));
    assert_eq!(
        rows.get(&id(50)).unwrap().content.first().unwrap().state,
        ContentState::Available
    );
    let (_fresh, other) = complete().unwrap();
    assert_eq!(rows, fresh(&other).unwrap());
    assert_eq!(
        poll(&engine, Some(&cursor), 2, &mut rows).unwrap().next,
        cursor
    );
}

#[test]
fn resume_in_another_process_after_lower_id_arrives() {
    const CHILD: &str = "EDITCHAIN_SCAN_READER";
    if let Some(root) = env::var_os(CHILD) {
        let engine = Engine::open(root).unwrap();
        let mut rows = Rows::new();
        let next = poll(&engine, None, 1, &mut rows).unwrap().next;
        fs::write(
            engine.chain_dir().join("page.json"),
            serde_json::to_vec(&(next, rows.into_values().collect::<Vec<_>>())).unwrap(),
        )
        .unwrap();
        return;
    }
    let (dir, engine) = start().unwrap();
    let result = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "query_cases::roundtrip::scan::resume_in_another_process_after_lower_id_arrives",
        ])
        .env(CHILD, dir.path())
        .status()
        .unwrap();
    assert!(result.success(), "first reader must publish its page");
    publish(&engine, &operation(10).unwrap(), Admission::Accepted).unwrap();
    let (next, seen): (ScanToken, Vec<HistoryEntry>) =
        serde_json::from_slice(&fs::read(dir.path().join("page.json")).unwrap()).unwrap();
    let mut rows = seen
        .into_iter()
        .map(|e| (e.operation.id, e))
        .collect::<Rows>();
    let _done = catch_up(&engine, next, 1, &mut rows).unwrap();
    assert!(
        rows.contains_key(&id(10)),
        "restarted scan skipped the recorded parent before the saved cursor"
    );
    assert_eq!(rows, fresh(&engine).unwrap());
}

#[test]
fn redelivery_across_checkpoint_boundary_is_inert() {
    type Checkpoint = (ScanToken, Rows);
    let (_dir, engine) = start().unwrap();
    let mut rows = Rows::new();
    let start = poll(&engine, None, 10, &mut rows).unwrap().next;
    let consumer = tempfile::tempdir().unwrap();
    let store = editchain_index::Storage::open(consumer.path()).unwrap();
    let saved: Checkpoint = store.commit(&(&start, &rows)).unwrap();
    assert_eq!(saved.0, start);
    correction(&engine).unwrap();
    let first = poll(&engine, Some(&start), 2, &mut rows).unwrap();
    let once = rows.clone();
    // Fail publication after writing pages but before replacing the checkpoint root.
    let blocked = consumer.path().join("root.next");
    fs::create_dir(&blocked).unwrap();
    let failed: io::Result<Checkpoint> = store.commit(&(&first.next, &once));
    assert!(
        failed.is_err(),
        "partial publication must not acknowledge the page"
    );
    drop(store);
    fs::remove_dir(blocked).unwrap();
    let reopened = editchain_index::Storage::open(consumer.path()).unwrap();
    let restored: Checkpoint = reopened.load().unwrap();
    assert_eq!(restored, saved);
    rows = restored.1;
    let replay = poll(&engine, Some(&restored.0), 2, &mut rows).unwrap();
    assert_eq!(replay, first);
    assert_eq!(rows, once);
    let repeated = poll(&engine, Some(&restored.0), 2, &mut rows).unwrap();
    assert_eq!(repeated, first);
    assert_eq!(rows, once);
    let committed: Checkpoint = reopened.commit(&(&first.next, &rows)).unwrap();
    drop(reopened);
    let durable: Checkpoint = editchain_index::Storage::open(consumer.path())
        .unwrap()
        .load()
        .unwrap();
    assert_eq!(durable, committed);
    assert_eq!(durable.0, first.next);
    assert_eq!(durable.1, once);
    let idle = poll(&engine, Some(&replay.next), 2, &mut rows).unwrap();
    assert_eq!(idle.next, replay.next);
    assert_eq!(idle.changes.len(), 0);
    assert_eq!(rows, fresh(&engine).unwrap());
}

#[test]
fn foreign_generation_and_rebuild_require_new_snapshot() {
    let (_dir, engine) = start().unwrap();
    let mut rows = Rows::new();
    let partial = poll(&engine, None, 1, &mut rows).unwrap().next;
    let done = catch_up(&engine, partial.clone(), 3, &mut rows).unwrap();
    let mut q = engine.queries().unwrap();
    let (_dir2, second) = complete().unwrap();
    let foreign = second.queries().unwrap();
    assert!(
        serde_json::from_slice::<ScanToken>(b"{}").is_err(),
        "malformed token"
    );
    for token in [&partial, &done] {
        assert_eq!(
            q.scan_history(ChainId(42), Some(token), 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            foreign.scan_history(CHAIN, Some(token), 1).unwrap(),
            HistoryScan::RebuildRequired
        );
        let mut legacy = serde_json::to_value(token).unwrap();
        *legacy.get_mut("version").unwrap() = serde_json::json!(1);
        let _removed = legacy.as_object_mut().unwrap().remove("observed");
        let unsupported = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            q.scan_history(CHAIN, Some(&unsupported), 1).unwrap(),
            HistoryScan::RebuildRequired
        );
        let mut invalid_position = serde_json::to_value(token).unwrap();
        *invalid_position.pointer_mut("/revision/position").unwrap() = serde_json::json!(u64::MAX);
        let invalid = serde_json::from_value(invalid_position).unwrap();
        assert_eq!(
            q.scan_history(CHAIN, Some(&invalid), 1).unwrap(),
            HistoryScan::RebuildRequired
        );
        let mut json = serde_json::to_value(token).unwrap();
        *json.get_mut("version").unwrap() = serde_json::json!(u8::MAX);
        let future = serde_json::from_value(json).unwrap();
        assert_eq!(
            q.scan_history(CHAIN, Some(&future), 1).unwrap(),
            HistoryScan::RebuildRequired
        );
    }
    let _stats = q.rebuild().unwrap();
    for token in [&partial, &done] {
        assert_eq!(
            q.scan_history(CHAIN, Some(token), 1).unwrap(),
            HistoryScan::RebuildRequired
        );
    }
    drop(q);
    let mut rebuilt = Rows::new();
    let replacement = poll(&engine, None, 10, &mut rebuilt).unwrap();
    assert!(replacement.complete, "rebuild can finish at position zero");
    assert_eq!(rebuilt, rows);
}

#[test]
fn lock_and_publication_failure_leave_progress_retryable() {
    let (dir, engine) = start().unwrap();
    let mut rows = Rows::new();
    let saved = poll(&engine, None, 10, &mut rows).unwrap().next;
    let q = engine.queries().unwrap();
    assert_eq!(
        engine.queries().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(q);
    assert_eq!(
        engine.append(&operation(10).unwrap()).unwrap(),
        Admission::Accepted
    );
    let path = dir.path().join("index-v3/root.next");
    fs::create_dir(&path).unwrap();
    assert!(engine.queries().is_err(), "blocked checkpoint publication");
    fs::remove_dir(path).unwrap();
    let page = poll(&engine, Some(&saved), 1, &mut rows).unwrap();
    assert_eq!(
        page.changes
            .iter()
            .map(|c| c.change.operation)
            .collect::<Vec<_>>(),
        [id(10)]
    );
    assert_eq!(rows, fresh(&engine).unwrap());
}

#[test]
fn late_blob_refreshes_every_dependent_after_resume() {
    let (_dir, engine) = start().unwrap();
    let op = crate::message(140, Payload::Blob(crate::reference(LATE).unwrap()));
    publish(&engine, &op, Admission::Accepted).unwrap();
    let mut rows = Rows::new();
    let first = poll(&engine, None, 5, &mut rows).unwrap();
    assert_eq!(
        engine.store_blob(LATE).unwrap(),
        crate::reference(LATE).unwrap()
    );
    let _done = catch_up(&engine, first.next, 10, &mut rows).unwrap();
    for n in [50, 140] {
        assert_eq!(
            rows.get(&id(n)).unwrap().content.first().unwrap().state,
            ContentState::Available,
            "returning reader must update earlier reference {n}"
        );
    }
    assert_eq!(rows, fresh(&engine).unwrap());
}

#[test]
fn quiescent_journal_converges_across_interleavings() {
    for order in [[10, 120, 70, 130], [70, 130, 120, 10], [120, 10, 130, 70]] {
        let (_dir, engine) = start().unwrap();
        let mut rows = Rows::new();
        let mut rev = poll(&engine, None, 10, &mut rows).unwrap().next;
        for n in order {
            let op = if n == 70 {
                disputed().unwrap()
            } else {
                operation(n).unwrap()
            };
            publish(
                &engine,
                &op,
                if n == 70 {
                    Admission::Conflict
                } else {
                    Admission::Accepted
                },
            )
            .unwrap();
            publish(&engine, &op, Admission::Duplicate).unwrap();
            if n == 120 {
                assert_eq!(
                    engine.store_blob(LATE).unwrap(),
                    crate::reference(LATE).unwrap()
                );
            }
            rev = poll(&engine, Some(&rev), 1, &mut rows).unwrap().next;
        }
        let final_token = catch_up(&engine, rev, 1, &mut rows).unwrap();
        let idle = poll(&engine, Some(&final_token), 1, &mut rows).unwrap();
        assert!(
            idle.complete && idle.changes.is_empty(),
            "stable after {order:?}"
        );
        assert_eq!(rows, fresh(&engine).unwrap(), "order {order:?}");
    }
}

#[test]
fn retracted_addition_is_already_absent_on_the_first_change_page() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mut rows = Rows::new();
    let empty = poll(&engine, None, 1, &mut rows).unwrap();
    publish(&engine, &operation(70).unwrap(), Admission::Accepted).unwrap();
    publish(&engine, &disputed().unwrap(), Admission::Conflict).unwrap();
    let added = poll(&engine, Some(&empty.next), 1, &mut rows).unwrap();
    let first = added.changes.first().unwrap();
    assert_eq!(first.change.kind, IndexChangeKind::Added);
    assert_eq!(first.current, None);
    assert!(
        !added.complete && rows.is_empty(),
        "do not restore a disputed record"
    );
    let removed = poll(&engine, Some(&added.next), 1, &mut rows).unwrap();
    let last = removed.changes.first().unwrap();
    assert_eq!(last.change.kind, IndexChangeKind::Removed);
    assert_eq!(last.current, None);
    assert!(
        removed.complete && rows.is_empty(),
        "retraction is idempotent"
    );
}

#[test]
fn rolled_back_checkpoint_cannot_hide_a_late_lower_id() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mut rows = Rows::new();
    let initial = poll(&engine, None, 10, &mut rows).unwrap();
    let root = dir.path().join("index-v3/root");
    let previous = fs::read(&root).unwrap();
    publish(
        &engine,
        &crate::message(200, Payload::Empty),
        Admission::Accepted,
    )
    .unwrap();
    let saved = poll(&engine, Some(&initial.next), 10, &mut rows).unwrap();
    assert!(saved.complete);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        engine.append(&crate::message(100, Payload::Empty)).unwrap(),
        Admission::Accepted
    );

    // Only the derived root rolls back. Replay now groups both IDs in one refresh.
    fs::write(&root, previous).unwrap();
    let q = engine.queries().unwrap();
    assert_eq!(
        q.scan_history(CHAIN, Some(&saved.next), 10).unwrap(),
        HistoryScan::RebuildRequired
    );
    drop(q);
    let mut replacement = Rows::new();
    assert!(poll(&engine, None, 10, &mut replacement).unwrap().complete);
    assert_eq!(replacement.len(), 2);
    assert_eq!(replacement, fresh(&engine).unwrap());
}

#[test]
fn earlier_snapshot_and_partial_change_pages_detect_replayed_publications() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mut rows = Rows::new();
    let initial = poll(&engine, None, 1, &mut rows).unwrap();
    let root = dir.path().join("index-v3/root");
    let previous = fs::read(&root).unwrap();
    for n in [100, 200, 300] {
        publish(
            &engine,
            &crate::message(n, Payload::Empty),
            Admission::Accepted,
        )
        .unwrap();
    }
    let snapshot = poll(&engine, None, 1, &mut Rows::new()).unwrap();
    let partial = poll(&engine, Some(&initial.next), 1, &mut rows).unwrap();
    assert!(!snapshot.complete && !partial.complete);
    fs::write(&root, previous).unwrap();
    let q = engine.queries().unwrap();
    for token in [snapshot.next, partial.next] {
        assert_eq!(
            q.scan_history(CHAIN, Some(&token), 1).unwrap(),
            HistoryScan::RebuildRequired
        );
    }
}

#[test]
fn sustained_writes_during_snapshot_and_catch_up_converge_once_idle() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path()).unwrap();
    let mut rows = Rows::new();
    for n in 100..110 {
        assert_eq!(
            engine.append(&crate::message(n, Payload::Empty)).unwrap(),
            Admission::Accepted
        );
    }
    let mut page = poll(&engine, None, 1, &mut rows).unwrap();
    // Every new ID sorts before the current cursor. Keep writing after the
    // snapshot ends so the reader remains behind even in the change journal.
    for n in (1..=24).rev() {
        assert_eq!(
            engine.append(&crate::message(n, Payload::Empty)).unwrap(),
            Admission::Accepted
        );
        let next = poll(&engine, Some(&page.next), 1, &mut rows).unwrap();
        assert_ne!(next.next, page.next);
        assert!(!next.complete);
        page = next;
    }
    let done = catch_up(&engine, page.next, 1, &mut rows).unwrap();
    assert_eq!(rows.len(), 34);
    assert_eq!(rows, fresh(&engine).unwrap());
    let idle = poll(&engine, Some(&done), 1, &mut rows).unwrap();
    assert!(idle.complete && idle.changes.is_empty());
    assert_eq!(idle.next, done);
}
