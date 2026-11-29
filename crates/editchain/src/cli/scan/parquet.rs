//! A single typed analytics table. Only a complete native scan gets a footer.

mod column;
mod row;

use std::{
    io::{self, IsTerminal, Write},
    path::Path,
};

use parquet2::{
    compression::CompressionOptions,
    metadata::{KeyValue, SchemaDescriptor},
    write::{Compressor, DynIter, DynStreamingIterator, FileWriter, Version, WriteOptions},
};
use tempfile::NamedTempFile;

use super::{require_chain, visit, Args, Cancellation, Failure, Result};
use column::{Field, Levels};
use row::{Row, RowColumns};

pub(in crate::cli) fn run(chain: &Path, args: &Args, cancellation: &Cancellation) -> Result<()> {
    require_chain(chain)?;
    if let Some(path) = &args.output_file {
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if parent.canonicalize()?.starts_with(chain.canonicalize()?) || path.try_exists()? {
            return Err(Failure::input(
                "Parquet destination must be a new file outside the chain",
            ));
        }
        let mut stage = NamedTempFile::new_in(parent)?;
        write(chain, args, cancellation, stage.as_file_mut())?;
        stage.as_file().sync_all()?;
        cancellation.check(chain)?;
        let _published = stage.persist_noclobber(path).map_err(|error| error.error)?;
        Ok(())
    } else if io::stdout().is_terminal() {
        Err(Failure::input(
            "Parquet is binary; redirect stdout or specify --output-file PATH",
        ))
    } else {
        write(chain, args, cancellation, io::stdout())
    }
}

fn failure(error: impl std::fmt::Display) -> Failure {
    Failure::new(1, format!("Parquet: {error}"))
}

fn write(
    chain: &Path,
    args: &Args,
    cancellation: &Cancellation,
    sink: impl Write + Send,
) -> Result<()> {
    let schema = SchemaDescriptor::new("arrow_schema".into(), Row::fields().map_err(failure)?);
    let options = WriteOptions {
        version: Version::V1,
        write_statistics: false,
    };
    let mut writer = FileWriter::new(sink, schema.clone(), options, Some("editchain".into()));
    let mut batch = RowColumns::default();
    let mut rows = 0_usize;
    let mut bytes = 0_u64;
    let scan = visit(chain, cancellation, |operation, hash, length| {
        let row = Row::new(&operation, hash, length, args)?;
        Row::push(&mut batch, Some(&row), Levels::default()).map_err(failure)?;
        rows = rows.saturating_add(1);
        bytes = bytes.saturating_add(length);
        if rows >= 8192 || bytes >= 16 * 1024 * 1024 {
            flush(&mut writer, &schema, &mut batch, rows)?;
            rows = 0;
            bytes = 0;
        }
        Ok(())
    })?;
    if rows != 0 {
        flush(&mut writer, &schema, &mut batch, rows)?;
    }
    cancellation.check(chain)?;
    let metadata = [
        ("editchain.scan.schema", "1".to_owned()),
        ("editchain.scan.accepted", scan.identities.len().to_string()),
        ("editchain.scan.duplicates", scan.duplicates.to_string()),
        ("editchain.scan.binary_bytes", scan.binary_bytes.to_string()),
    ]
    .into_iter()
    .map(|(name, value)| KeyValue::new(name.into(), value))
    .collect();
    let _size = writer.end(Some(metadata)).map_err(failure)?;
    Ok(())
}

fn flush(
    writer: &mut FileWriter<impl Write>,
    schema: &SchemaDescriptor,
    batch: &mut RowColumns,
    rows: usize,
) -> Result<()> {
    let mut columns = Vec::with_capacity(schema.columns().len());
    Row::leaves(std::mem::take(batch), &mut columns);
    let chunks = columns
        .into_iter()
        .zip(schema.columns())
        .map(|(column, descriptor)| {
            let page = column.page(&descriptor.descriptor, rows);
            Ok(DynStreamingIterator::new(Compressor::new(
                std::iter::once(page),
                CompressionOptions::Snappy,
                Vec::new(),
            )))
        });
    writer.write(DynIter::new(chunks)).map_err(failure)
}
