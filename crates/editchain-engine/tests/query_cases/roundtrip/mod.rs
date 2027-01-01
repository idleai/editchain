//! Frozen operation history. Numeric aliases are full big-endian IDs.

use crate::{id, record, reference};
use editchain_engine::{
    activity::{
        Completion, ContentUpdate, Entity, ItemId, Kind, Link, Note, NoteKind, Operation,
        OutputChannel, Stage, Status, Tool, UpdateMode,
    },
    Admission, Clock, Engine, FileEdit, FileOp, FileStage, Op, OpKind, ParentSet, PathId, Payload,
    ScopeRef, SessionId, Tags,
};
use std::io;

const BASE: &[u8] = "café base\n".as_bytes();
const LEFT: &[u8] = "café needle L\n".as_bytes();
const RIGHT: &[u8] = "café needle R\n".as_bytes();
const NEW: &[u8] = "café final\n".as_bytes();
const LATE: &[u8] = b"check failed\n";
const WITHHELD: &[u8] = b"withheld bytes\n";
const INITIAL: [u64; 10] = [20, 30, 40, 50, 60, 70, 80, 90, 100, 110];
const FINAL: [u64; 12] = [10, 20, 30, 40, 50, 60, 80, 90, 100, 110, 120, 130];

fn activity(n: u64, parent: Option<u64>, kind: Kind) -> io::Result<Op> {
    let mut event = Operation::new(id(n), ItemId(id(n)), ItemId(id(900)), kind);
    event.author = Some(ItemId(id(901)));
    event.session = Some(ItemId(id(902)));
    event.time_ms = Some(100);
    event.parents = parent.into_iter().map(id).collect();
    event.into_op().map_err(io::Error::other)
}

fn note(
    n: u64,
    parent: Option<u64>,
    category: NoteKind,
    target: Option<u64>,
    text: &[u8],
) -> io::Result<Op> {
    activity(
        n,
        parent,
        Kind::Note(Note {
            category,
            targets: target.into_iter().map(id).collect(),
            items: vec![],
            version: 1,
            content: Payload::Inline(text.to_vec()),
            code: Payload::Empty,
        }),
    )
}

fn check(n: u64, parent: u64, status: Status, content: Payload) -> io::Result<Op> {
    activity(
        n,
        Some(parent),
        Kind::Tool(Tool {
            native_call: Payload::Inline(b"check".to_vec()),
            name: Payload::Inline(b"check".to_vec()),
            stage: Stage::Finished,
            attempt: ItemId(id(n)),
            parent_call: None,
            arguments: Payload::Empty,
            channel: OutputChannel::Result,
            output: Some(ContentUpdate {
                block: ItemId(id(n)),
                position: Some(0),
                mode: UpdateMode::Replace,
                previous: None,
                media_type: Payload::Empty,
                content,
            }),
            terminal: None,
            outcome: Some(Completion {
                status,
                detail: Payload::Empty,
            }),
        }),
    )
}

fn file(
    n: u64,
    parent: Option<u64>,
    session: u64,
    base: Option<&[u8]>,
    after: &[u8],
) -> io::Result<Op> {
    let revision = FileOp {
        path: PathId(42),
        stage: FileStage::Applied,
        base: base.map(reference).transpose()?.map(|r| r.id),
        after: Some(reference(after)?.id),
        edit: FileEdit::None,
    };
    Ok(Op {
        parents: parent.map_or(ParentSet::None, |p| ParentSet::One(id(p))),
        scope: ScopeRef::Session(SessionId(session)),
        clock: Clock::UnixMs(100),
        tags: Tags::NONE,
        ..record(n, OpKind::File(revision))
    })
}

fn operation(n: u64) -> io::Result<Op> {
    match n {
        10 => note(n, None, NoteKind::Error, None, b"failure"),
        20 => note(n, Some(10), NoteKind::Comment, Some(10), b"repair"),
        30 => note(n, Some(20), NoteKind::Comment, Some(20), b"review"),
        40 => activity(
            n,
            None,
            Kind::Link(Link {
                from: Entity::Operation(id(30)),
                relation: "approved".into(),
                to: vec![Entity::Operation(id(20))],
                content: Payload::Empty,
            }),
        ),
        50 => check(n, 30, Status::Failure, Payload::Blob(reference(LATE)?)),
        60 => check(n, 50, Status::Success, Payload::Inline(b"passed".to_vec())),
        70 => note(n, None, NoteKind::Comment, None, b"original"),
        80 => file(n, None, 1, None, BASE),
        90 => file(n, Some(80), 1, Some(BASE), LEFT),
        100 => file(n, Some(80), 2, Some(BASE), RIGHT),
        110 => file(n, Some(100), 2, Some(RIGHT), WITHHELD),
        120 => note(n, None, NoteKind::Correction, Some(20), b"correction"),
        130 => file(n, Some(90), 1, Some(LEFT), NEW),
        _ => Err(io::Error::other(format!("unknown fixture ID {n}"))),
    }
}

fn disputed() -> io::Result<Op> {
    note(70, None, NoteKind::Comment, None, b"different")
}

fn start() -> io::Result<(tempfile::TempDir, Engine)> {
    let dir = tempfile::tempdir()?;
    let engine = Engine::open(dir.path())?;
    for bytes in [BASE, LEFT, RIGHT, NEW] {
        let _stored = engine.store_blob(bytes)?;
    }
    for n in INITIAL {
        crate::append(&engine, &[operation(n)?])?;
    }
    Ok((dir, engine))
}

fn complete() -> io::Result<(tempfile::TempDir, Engine)> {
    let (dir, engine) = start()?;
    for n in [10, 120, 130] {
        crate::append(&engine, &[operation(n)?])?;
    }
    let _stored = engine.store_blob(LATE)?;
    if engine.append(&disputed()?)? != Admission::Conflict {
        return Err(io::Error::other("expected a conflict for record 70"));
    }
    Ok((dir, engine))
}

mod admission;
mod files;
mod portable;
mod scan;

/// Each frozen encoding has a little-endian u32 size prefix. The fixture
/// contains original records only, without machine-specific index state.
fn frozen() -> io::Result<Vec<&'static [u8]>> {
    let mut rest = include_bytes!("operations.bin").as_slice();
    let mut records = Vec::new();
    while !rest.is_empty() {
        let (len, tail) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| io::Error::other("missing record size"))?;
        let size = usize::try_from(u32::from_le_bytes(*len)).map_err(io::Error::other)?;
        let (bytes, remaining) = tail
            .split_at_checked(size)
            .ok_or_else(|| io::Error::other("truncated record"))?;
        records.push(bytes);
        rest = remaining;
    }
    if records.len() != 14 {
        return Err(io::Error::other("expected 14 frozen records"));
    }
    Ok(records)
}
