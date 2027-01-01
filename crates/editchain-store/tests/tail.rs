//! Incremental reads are checked against canonical full replay.

use blake3 as _;
use crc as _;
use editchain_index_pages as _;
use postcard as _;
use proptest as _;
use serde as _;
use serde_json as _;

use std::io::{self, Write as _};

use editchain_core::{
    ActorId, Clock, MessageOp, NodeId, Op, OpId, OpKind, ParentSet, Payload, ScopeRef, Tags,
};
use editchain_store::format::{encode_op, Page};
use editchain_store::{CanonicalChain, CanonicalTail, IndexedTail, SegmentStore};

fn check(condition: bool, message: &str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::other(message))
    }
}

fn equal<T: std::fmt::Debug + PartialEq + Copy>(
    actual: T,
    expected: T,
    message: &str,
) -> io::Result<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{message}: expected {expected:?}, got {actual:?}"
        )))
    }
}

fn message(seq: u64, text: &str) -> Op {
    Op {
        source: Some(editchain_core::SourceId::new(NodeId(1), 0, seq)),
        id: OpId::new(NodeId(1), 0, seq),
        parents: ParentSet::None,
        actor: ActorId(1),
        clock: Clock::UnixMs(seq),
        scope: ScopeRef::None,
        tags: Tags::MESSAGE,
        kind: OpKind::Message(MessageOp {
            content: Payload::Inline(text.as_bytes().to_vec()),
            content_type: Payload::Empty,
        }),
    }
}

fn page(ops: &[Op]) -> io::Result<Page> {
    let mut page = Page::new(0);
    for op in ops {
        page.add_record(0, encode_op(op).map_err(io::Error::other)?);
    }
    Ok(page)
}

#[test]
fn an_in_progress_append_timestamp_waits_for_length_publication() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = SegmentStore::open(dir.path())?;
    store.append_page(&page(&[message(1, "first")])?)?;
    let mut tail = CanonicalTail::open(dir.path())?;
    let mut indexed = IndexedTail::open(dir.path())?;
    let path = dir
        .path()
        .join(format!("{:06}.eclog", store.segment_sequence()));
    // SetFileTime needs write access. Close the handle before sampling the timestamp.
    let advance_timestamp = || -> io::Result<()> {
        let file = std::fs::OpenOptions::new().write(true).open(&path)?;
        file.set_modified(file.metadata()?.modified()? + std::time::Duration::from_secs(1))
    };
    // Model the interval inside an append syscall after mtime changes but
    // before the new file length becomes visible to a concurrent reader.
    advance_timestamp()?;
    equal(
        tail.poll()?.work.bytes_read,
        0,
        "pending append is deferred",
    )?;
    equal(
        indexed.poll()?.work.bytes_read,
        0,
        "indexed append is deferred",
    )?;
    equal(
        tail.resume(dir.path()).err().map(|error| error.kind()),
        Some(io::ErrorKind::WouldBlock),
        "a checkpoint cannot resume against an unsettled writer",
    )?;
    store.append_page(&page(&[message(2, "next")])?)?;
    equal(tail.poll()?.added.len(), 1, "published append is read once")?;
    equal(
        indexed.poll()?.added.len(),
        1,
        "indexed append is read once",
    )?;
    drop(store);
    advance_timestamp()?;
    check(tail.poll().is_err(), "a settled same-size edit is rejected")?;
    check(
        indexed.poll().is_err(),
        "indexed same-size edit is rejected",
    )?;
    Ok(())
}

#[test]
fn one_append_reads_only_one_record_at_different_history_sizes() -> io::Result<()> {
    let mut work = Vec::new();
    for size in [1, 10_000] {
        let dir = tempfile::tempdir()?;
        let mut store = SegmentStore::open(dir.path())?;
        store.append_page(&page(
            &(0..size).map(|seq| message(seq, "old")).collect::<Vec<_>>(),
        )?)?;
        let mut tail = IndexedTail::open(dir.path())?;
        let op = message(20_000, "one new operation");
        store.append_page(&page(std::slice::from_ref(&op))?)?;
        let delta = tail.poll()?;
        equal(delta.added.len(), 1, "exactly one operation is added")?;
        equal(
            delta.added.get(&op.id).map(|(op, _)| op.as_ref()),
            Some(&op),
            "the appended value is retained",
        )?;
        equal(
            delta.work.records_decoded,
            1,
            "sealed history is never decoded again",
        )?;
        work.push(delta.work.bytes_read);
        equal(
            tail.poll()?.work.bytes_read,
            0,
            "idle polls read no payload bytes",
        )?;
    }
    equal(
        work.first(),
        work.last(),
        "per-append IO is independent of retained history size",
    )?;
    Ok(())
}

#[test]
fn partial_records_replays_conflicts_and_new_segments_match_full_replay() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let one = message(1, "first");
    let mut frame = editchain_store::format::Ec03Frame::new(0);
    frame.add_record(0, encode_op(&one).map_err(io::Error::other)?);
    let bytes = editchain_store::format::encode_ec03(&frame).map_err(io::Error::other)?;
    let boundary = bytes.len().saturating_sub(1);
    let path = dir.path().join("000000.eclog");
    std::fs::write(
        &path,
        bytes
            .get(..boundary)
            .ok_or_else(|| io::Error::other("prefix"))?,
    )?;
    let mut tail = CanonicalTail::open(dir.path())?;
    let mut indexed = IndexedTail::open(dir.path())?;
    equal(
        indexed.chain().stats().incomplete_tails,
        1,
        "indexed incomplete tail",
    )?;
    check(
        tail.chain().get(one.id).is_none(),
        "an incomplete record is not admitted",
    )?;
    equal(
        tail.chain().stats().incomplete_tails,
        1,
        "pending tail is diagnosed once",
    )?;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(
            bytes
                .get(boundary..)
                .ok_or_else(|| io::Error::other("suffix"))?,
        )?;
    equal(
        tail.poll()?.added.len(),
        1,
        "completion admits the record once",
    )?;
    equal(
        tail.chain().stats().incomplete_tails,
        0,
        "completion clears the pending diagnostic",
    )?;
    let admitted = indexed.poll()?;
    equal(admitted.added.len(), 1, "indexed completion")?;
    equal(
        indexed.chain().stats().incomplete_tails,
        0,
        "indexed tail completed",
    )?;
    let shared = indexed
        .chain()
        .shared_ops()
        .next()
        .ok_or_else(|| io::Error::other("no shared operation"))?;
    let delta_op = &admitted
        .added
        .get(&one.id)
        .ok_or_else(|| io::Error::other("no admitted operation"))?
        .0;
    check(
        std::sync::Arc::ptr_eq(&shared, delta_op),
        "tail deltas share the admitted allocation",
    )?;
    let mut store = SegmentStore::open(dir.path())?;
    let conflicting = message(1, "conflict");
    store.append_page(&page(&[
        one.clone(),
        conflicting.clone(),
        conflicting,
        message(2, "stable"),
    ])?)?;
    let delta = tail.poll()?;
    check(
        delta.removed.contains(&one.id),
        "conflict retracts the earlier identity",
    )?;
    equal(
        delta.added.len(),
        1,
        "only the unconflicted identity is added",
    )?;
    let indexed_delta = indexed.poll()?;
    equal(
        &indexed_delta.added,
        &delta.added,
        "indexed admissions match byte evidence",
    )?;
    equal(
        &indexed_delta.removed,
        &delta.removed,
        "indexed retractions match byte evidence",
    )?;
    let full = CanonicalChain::read(dir.path())?;
    equal(
        indexed.chain().stats().accepted,
        full.stats().accepted,
        "indexed accepted count",
    )?;
    equal(
        indexed.chain().stats().quarantined,
        full.stats().quarantined,
        "indexed quarantined count",
    )?;
    equal(
        indexed.chain().stats().duplicates,
        full.stats().duplicates,
        "indexed duplicate count",
    )?;
    for (id, bytes) in full.evidence().evidence() {
        equal(
            indexed.chain().classify(*id, bytes)?,
            editchain_core::Admission::Duplicate,
            "all quarantined variants remain known",
        )?;
    }
    // Replaying an older variant can never revive a quarantined operation.
    store.append_page(&page(std::slice::from_ref(&one))?)?;
    let replay = indexed.poll()?;
    check(
        replay.added.is_empty() && replay.removed.is_empty(),
        "quarantined replay is inert",
    )?;
    check(
        indexed.chain().get(one.id).is_none(),
        "quarantine survives old replay",
    )?;
    equal(
        tail.chain().evidence(),
        full.evidence(),
        "retained evidence matches complete replay",
    )?;
    equal(
        tail.chain().stats().quarantined,
        full.stats().quarantined,
        "quarantine counts match replay",
    )?;
    equal(
        tail.chain().stats().duplicates,
        full.stats().duplicates,
        "duplicates remain idempotent",
    )?;
    drop(tail.poll()?);
    // Damage the observed frontier, regardless of how many writer lifetimes
    // have shared its segment. A newly created incomplete successor is legal.
    std::fs::write(
        dir.path()
            .join(format!("{:06}.eclog", store.segment_sequence())),
        b"EC02",
    )?;
    check(
        indexed.poll().is_err(),
        "indexed truncated frontier is rejected",
    )?;
    check(
        tail.poll().is_err(),
        "truncation requires explicit recovery",
    )?;
    Ok(())
}
