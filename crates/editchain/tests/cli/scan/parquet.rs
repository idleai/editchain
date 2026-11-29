//! Read the binary artifact back with a Parquet reader, not the CLI's JSON renderer.

use super::{message, note, operation, run, Engine, Kind, OpKind, Original, Path, Payload};
use arrow_schema::DataType;
use editchain_engine::{
    activity::{Entity, Link, Location},
    ChainStart, Clock, GitOid, RepositoryId, Tags,
};
use editchain_store::{AppendLog, SegmentStore};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::Deserialize;
use serde_bytes::ByteBuf;
use std::{
    fs::{self, File},
    io::Write as _,
};

#[derive(Debug, Deserialize)]
struct Target {
    kind: String,
    id: String,
    repository: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Field {
    byte_length: u64,
    preview: Option<ByteBuf>,
}

#[derive(Debug, Deserialize)]
struct Row {
    op_id: String,
    record_hash: String,
    kind: String,
    time_ms: Option<u64>,
    source_line: Option<u64>,
    link_to: Option<Vec<Target>>,
    payloads: Vec<Field>,
}

fn read(path: &Path) -> Vec<Row> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(path).unwrap()).unwrap();
    assert_eq!(
        builder
            .schema()
            .field_with_name("time_ms")
            .unwrap()
            .data_type(),
        &DataType::UInt64
    );
    assert!(
        builder
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .unwrap()
            .iter()
            .any(|entry| {
                entry.key == "editchain.scan.schema" && entry.value.as_deref() == Some("1")
            }),
        "a reader can identify the schema without sampling data"
    );
    builder
        .build()
        .unwrap()
        .flat_map(|batch| serde_arrow::from_record_batch::<Vec<Row>>(&batch.unwrap()).unwrap())
        .collect()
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
            to: vec![Entity::Git {
                repository: RepositoryId(u64::MAX),
                oid: GitOid::from_sha1([0xab; 20]),
            }],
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
    let [first, second, third]: [Row; 3] = read(&file)
        .try_into()
        .expect("expected one row per distinct operation");
    assert_eq!(first.kind, "ChainStart");
    assert_eq!(first.time_ms, None);
    assert_eq!(
        first
            .payloads
            .first()
            .unwrap()
            .preview
            .as_deref()
            .unwrap()
            .as_slice(),
        b"a\xc3"
    );
    assert_eq!(second.op_id, original.id.to_string());
    assert_eq!(
        second.record_hash,
        blake3::hash(&editchain_engine::encode_op(&original).unwrap())
            .to_hex()
            .as_str()
    );
    assert_eq!(second.time_ms, None);
    assert_eq!(second.source_line, Some(u64::MAX));
    let payload = second.payloads.first().unwrap();
    assert_eq!(payload.byte_length, 3);
    assert_eq!(payload.preview.as_deref().unwrap().as_slice(), &[255, 0]);
    let target = third.link_to.as_ref().unwrap().first().unwrap();
    assert_eq!(target.kind, "Git");
    assert_eq!(target.id, "ab".repeat(20));
    assert_eq!(target.repository.as_ref().unwrap(), &u64::MAX.to_string());
    assert!(
        !chain.join("index-v3").exists(),
        "Parquet scan does not require the index"
    );
    fs::write(
        &file,
        run(&chain, &["--output", "parquet", "scan"], b"", 0).stdout,
    )
    .unwrap();
    assert!(
        read(&file)
            .iter()
            .flat_map(|row| &row.payloads)
            .all(|field| field.preview.is_none()),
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
    assert_eq!(read(&file).len(), 1);
    let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&file).unwrap()).unwrap();
    let footer = reader
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .unwrap();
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
    assert!(
        read(&file).is_empty(),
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
