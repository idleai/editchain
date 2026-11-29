//! Read the binary artifact back with a Parquet reader, not the CLI's JSON renderer.

use super::{message, note, operation, run, Engine, Kind, OpKind, Original, Payload};
use editchain_engine::{
    activity::{Entity, Link, Location},
    ChainStart, Clock, GitOid, RepositoryId, Tags,
};
use editchain_store::{AppendLog, SegmentStore};
use parquetable::{Column, ColumnData, Compression, LogicalType, Reader, Table, Values};
use std::{fs, io::Write as _};

fn list(column: &Column) -> Option<(&[i64], &Column)> {
    if let Values::List { offsets, child } = &column.values {
        Some((offsets, child))
    } else {
        None
    }
}

fn member<'a>(column: &'a Column, name: &str) -> Option<&'a Column> {
    if let Values::Struct(fields) = &column.values {
        fields.iter().find(|field| field.name == name)
    } else {
        None
    }
}

fn binary(column: &Column, index: usize) -> Option<&[u8]> {
    if let Some(ColumnData::ByteArray(values)) = column.as_leaf() {
        values.get(index).map(Vec::as_slice)
    } else {
        None
    }
}

fn read(bytes: &[u8]) -> Table {
    let reader = Reader::new(bytes).unwrap();
    let table = reader.read_table().unwrap();
    for (name, bit_width) in [("time_ms", 64), ("source_line", 64), ("source_boot", 32)] {
        assert_eq!(
            table.column(name).unwrap().logical_type,
            Some(LogicalType::Integer {
                bit_width,
                is_signed: false
            })
        );
    }
    assert!(
        reader.metadata().key_value_metadata.iter().any(|entry| {
            entry.key == "editchain.scan.schema" && entry.value.as_deref() == Some("1")
        }),
        "a reader can identify the schema without sampling data"
    );
    assert!(
        reader
            .metadata()
            .row_groups
            .iter()
            .flat_map(|group| &group.columns)
            .all(|chunk| chunk.meta_data.as_ref().unwrap().codec == Compression::Snappy),
        "all chunks use Snappy"
    );
    table
}

#[test]
fn parquet_round_trip_keeps_ids_links_nulls_and_explicit_binary_previews() {
    let home = tempfile::tempdir().unwrap();
    let chain = home.path().join("chain");
    let engine = Engine::open(&chain).unwrap();
    let mut start = message(3, Payload::Empty);
    start.clock = Clock::UnixMs(1234);
    start.tags = Tags::SOURCE_TIME_UNKNOWN;
    start.kind = OpKind::ChainStart(ChainStart {
        name: "aé".as_bytes().to_vec(),
        version: 3,
    });
    let original = operation(
        4,
        Kind::Original(Original {
            provider: "example".into(),
            format: None,
            native: Vec::new(),
            location: Some(Location {
                path: "test.jsonl".into(),
                record: Some(u64::MAX),
                offset: None,
            }),
            bytes: Payload::Inline(vec![255, 0, 17]),
            hash: None,
        }),
    );
    let link = operation(
        5,
        Kind::Link(Link {
            from: Entity::Operation(original.id),
            relation: "based_on".into(),
            to: vec![
                Entity::Git {
                    repository: RepositoryId(u64::MAX),
                    oid: GitOid::from_sha1([0xab; 20]),
                },
                Entity::Operation(start.id),
            ],
            content: Payload::Empty,
        }),
    );
    for op in [&start, &original, &link] {
        let _admission = engine.append(op).unwrap();
    }
    let file = home.path().join("events.parquet");
    let result = run(
        &chain,
        &[
            "scan",
            "--output",
            ".parquet",
            "--output-file",
            file.to_str().unwrap(),
            "--preview-bytes",
            "2",
            "--original-preview-bytes",
            "2",
        ],
        b"",
        0,
    );
    assert!(
        result.stdout.is_empty(),
        "file output never mixes diagnostics or JSON with Parquet"
    );
    let table = read(&fs::read(&file).unwrap());
    let column = |name| table.column(name).unwrap();
    assert_eq!(table.num_rows(), 3, "one row per distinct operation");
    assert_eq!(binary(column("kind"), 0).unwrap(), b"ChainStart");
    assert_eq!(
        binary(column("op_id"), 1).unwrap(),
        original.id.to_string().as_bytes()
    );
    let hash = blake3::hash(&editchain_engine::encode_op(&original).unwrap()).to_hex();
    assert_eq!(binary(column("record_hash"), 1).unwrap(), hash.as_bytes());
    assert_eq!(
        column("time_ms").validity.as_deref(),
        Some([false; 3].as_slice())
    );
    assert_eq!(
        column("source_line").validity.as_deref(),
        Some([false, true, false].as_slice())
    );
    assert_eq!(
        column("source_line").as_leaf(),
        Some(&ColumnData::Int64(vec![0, u64::MAX.cast_signed(), 0]))
    );
    let (offsets, payloads) = list(column("payloads")).unwrap();
    assert_eq!(offsets, [0, 1, 2, 3]);
    assert_eq!(
        member(payloads, "byte_length").unwrap().as_leaf(),
        Some(&ColumnData::Int64(vec![3, 3, 0]))
    );
    let previews = member(payloads, "preview").unwrap();
    assert_eq!(previews.logical_type, None, "binary, not a string or list");
    assert_eq!(
        previews.validity.as_deref(),
        Some([true, true, false].as_slice())
    );
    assert_eq!(binary(previews, 0).unwrap(), b"a\xc3");
    assert_eq!(binary(previews, 1).unwrap(), [255, 0]);
    let sessions = column("native_sessions");
    assert_eq!(
        sessions.validity.as_deref(),
        Some([false, true, false].as_slice()),
        "recorded empty list is not null"
    );
    assert_eq!(list(sessions).unwrap().0, [0; 4]);
    assert_eq!(
        column("link_from").validity.as_deref(),
        Some([false, false, true].as_slice())
    );
    assert_eq!(
        binary(member(column("link_from"), "id").unwrap(), 2).unwrap(),
        original.id.to_string().as_bytes()
    );
    let targets = column("link_to");
    assert_eq!(
        targets.validity.as_deref(),
        Some([false, false, true].as_slice())
    );
    let (offsets, targets) = list(targets).unwrap();
    assert_eq!(offsets, [0, 0, 0, 2]);
    assert_eq!(binary(member(targets, "kind").unwrap(), 0).unwrap(), b"Git");
    assert_eq!(
        binary(member(targets, "id").unwrap(), 0).unwrap(),
        "ab".repeat(20).as_bytes()
    );
    assert_eq!(
        binary(member(targets, "id").unwrap(), 1).unwrap(),
        start.id.to_string().as_bytes()
    );
    let repositories = member(targets, "repository").unwrap();
    assert_eq!(
        repositories.validity.as_deref(),
        Some([true, false].as_slice())
    );
    assert_eq!(
        binary(repositories, 0).unwrap(),
        u64::MAX.to_string().as_bytes()
    );
    assert!(
        !chain.join("index-v3").exists(),
        "Parquet scan does not require the index"
    );
    let defaults = read(&run(&chain, &["--output", "parquet", "scan"], b"", 0).stdout);
    let (_, payloads) = list(defaults.column("payloads").unwrap()).unwrap();
    assert_eq!(
        member(payloads, "preview").unwrap().validity.as_deref(),
        Some([false; 3].as_slice()),
        "previews are opt-in for both regular and Original payloads"
    );
}

#[test]
fn parquet_counts_exact_replays_in_the_footer_not_as_rows() {
    let home = tempfile::tempdir().unwrap();
    let chain = home.path().join("chain");
    let record = editchain_engine::encode_op(&note(vec![17])).unwrap();
    SegmentStore::open(&chain)
        .unwrap()
        .append_records(&[(0, &record), (0, &record)])
        .unwrap();
    let file = home.path().join("events.parquet");
    let _written = run(
        &chain,
        &[
            "scan",
            "--output",
            "parquet",
            "--output-file",
            file.to_str().unwrap(),
        ],
        b"",
        0,
    );
    let bytes = fs::read(&file).unwrap();
    assert_eq!(read(&bytes).num_rows(), 1);
    let reader = Reader::new(&bytes).unwrap();
    let footer = &reader.metadata().key_value_metadata;
    for (name, value) in [
        ("accepted", "1".to_owned()),
        ("duplicates", "1".to_owned()),
        ("binary_bytes", record.len().to_string()),
    ] {
        let key = format!("editchain.scan.{name}");
        assert_eq!(
            footer
                .iter()
                .find(|entry| entry.key == key)
                .and_then(|entry| entry.value.as_deref()),
            Some(value.as_str())
        );
    }
}

#[test]
fn parquet_flushes_complete_row_groups_and_keeps_the_final_partial_group() {
    let home = tempfile::tempdir().unwrap();
    let chain = home.path().join("chain");
    let start = |sequence| {
        let mut op = message(sequence, Payload::Empty);
        op.kind = OpKind::ChainStart(ChainStart {
            name: b"test".to_vec(),
            version: 3,
        });
        op
    };
    let records: Vec<_> = (0..=8192)
        .map(|id| editchain_engine::encode_op(&start(id)).unwrap())
        .collect();
    let frames: Vec<_> = records
        .iter()
        .map(|record| (0, record.as_slice()))
        .collect();
    SegmentStore::open(&chain)
        .unwrap()
        .append_records(&frames)
        .unwrap();
    let bytes = run(&chain, &["scan", "--output", "parquet"], b"", 0).stdout;
    let metadata = parquet2::read::read_metadata(&mut std::io::Cursor::new(&bytes)).unwrap();
    let sizes: Vec<_> = metadata
        .row_groups
        .iter()
        .map(parquet2::metadata::RowGroupMetaData::num_rows)
        .collect();
    assert_eq!(sizes, [8192, 1]);
    let table = read(&bytes);
    assert_eq!(table.num_rows(), 8193);
    for index in [0, 8191, 8192] {
        assert_eq!(
            binary(table.column("op_id").unwrap(), index).unwrap(),
            start(u64::try_from(index).unwrap())
                .id
                .to_string()
                .as_bytes()
        );
    }
}

#[test]
fn parquet_publishes_empty_schema_but_never_overwrites_or_publishes_a_failed_scan() {
    let home = tempfile::tempdir().unwrap();
    let chain = home.path().join("chain");
    let file = home.path().join("events.parquet");
    let args = [
        "scan",
        "--output",
        "parquet",
        "--output-file",
        file.to_str().unwrap(),
    ];
    let _invalid = run(&chain, &["init", "--output", "parquet"], b"", 2);
    assert!(
        !chain.exists(),
        "invalid formats must be rejected before mutations"
    );
    let engine = Engine::open(&chain).unwrap();
    let inside = chain.join("invalid.parquet");
    let _invalid = run(
        &chain,
        &[
            "scan",
            "--output",
            "parquet",
            "--output-file",
            inside.to_str().unwrap(),
        ],
        b"",
        2,
    );
    assert!(
        !inside.exists(),
        "scan output is never written inside the chain"
    );
    let _empty = run(&chain, &args, b"", 0);
    assert_eq!(
        read(&fs::read(&file).unwrap()).num_rows(),
        0,
        "an empty chain still has a readable typed footer"
    );
    let existing = fs::read(&file).unwrap();
    let _refused = run(&chain, &args, b"", 2);
    assert_eq!(fs::read(&file).unwrap(), existing);
    fs::remove_file(&file).unwrap();
    let _invalid = run(
        &chain,
        &["scan", "--output-file", file.to_str().unwrap()],
        b"",
        2,
    );
    let _accepted = engine.append(&note(vec![1])).unwrap();
    let _conflict = engine.append(&note(vec![2])).unwrap();
    let _failed = run(&chain, &args, b"", 4);
    assert!(
        !file.exists(),
        "conflicts do not publish partial Parquet files"
    );
    let incomplete = home.path().join("incomplete");
    let _accepted = Engine::open(&incomplete)
        .unwrap()
        .append(&note(vec![3]))
        .unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(incomplete.join("000000.eclog"))
        .unwrap()
        .write_all(b"E")
        .unwrap();
    let _failed = run(&incomplete, &args, b"", 4);
    assert!(
        !file.exists(),
        "incomplete tails do not publish partial Parquet files"
    );
}
