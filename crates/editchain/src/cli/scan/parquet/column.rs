//! Mapping of the scan's scalar, optional and list fields to Parquet leaf pages.

use parquet2::{
    encoding::{hybrid_rle::encode_u32, Encoding},
    error::Result,
    metadata::Descriptor,
    page::{DataPage, DataPageHeader, DataPageHeaderV1, Page},
    read::levels::get_bit_width,
    schema::{
        types::{
            GroupConvertedType, GroupLogicalType, IntegerType, ParquetType, PhysicalType,
            PrimitiveConvertedType, PrimitiveLogicalType,
        },
        Repetition,
    },
};

#[derive(Clone, Copy, Default)]
pub(super) struct Levels {
    definition: u8,
    repetition: u8,
    list_depth: u8,
}

impl Levels {
    fn present(self) -> Self {
        Self {
            definition: self.definition.saturating_add(1),
            ..self
        }
    }

    fn element(self, first: bool) -> Self {
        let list_depth = self.list_depth.saturating_add(1);
        Self {
            list_depth,
            repetition: if first { self.repetition } else { list_depth },
            ..self.present()
        }
    }
}

#[derive(Default)]
pub(super) struct Column {
    definitions: Vec<u8>,
    repetitions: Vec<u8>,
    values: Vec<u8>,
}

impl Column {
    pub(super) fn page(self, descriptor: &Descriptor, rows: usize) -> Result<Page> {
        let num_values = i32::try_from(self.definitions.len())?;
        let mut body = Vec::new();
        write_levels(&mut body, self.repetitions, descriptor.max_rep_level)?;
        write_levels(&mut body, self.definitions, descriptor.max_def_level)?;
        body.extend(self.values);
        let header = DataPageHeaderV1 {
            num_values,
            encoding: Encoding::Plain.into(),
            definition_level_encoding: Encoding::Rle.into(),
            repetition_level_encoding: Encoding::Rle.into(),
            statistics: None,
        };
        Ok(Page::Data(DataPage::new(
            DataPageHeader::V1(header),
            body,
            descriptor.clone(),
            Some(rows),
        )))
    }
}

fn write_levels(body: &mut Vec<u8>, mut levels: Vec<u8>, max: i16) -> Result<()> {
    if max != 0 {
        levels.resize(levels.len().next_multiple_of(8), 0);
        let mut packed = Vec::new();
        encode_u32(
            &mut packed,
            levels.into_iter().map(u32::from),
            get_bit_width(max),
        )?;
        body.extend_from_slice(&u32::try_from(packed.len())?.to_le_bytes());
        body.extend(packed);
    }
    Ok(())
}

/// A field defines both its schema and how to append one position to its leaf columns.
pub(super) trait Field: Sized {
    type Columns: Default;
    fn schema(name: &str, repetition: Repetition) -> Result<ParquetType>;
    fn push(columns: &mut Self::Columns, value: Option<&Self>, levels: Levels) -> Result<()>;
    fn leaves(columns: Self::Columns, output: &mut Vec<Column>);
}

trait Plain {
    const PHYSICAL: PhysicalType;
    const CONVERTED: Option<PrimitiveConvertedType>;
    const LOGICAL: Option<PrimitiveLogicalType>;
    fn write(&self, bytes: &mut Vec<u8>) -> Result<()>;
}

impl<T: Plain> Field for T {
    type Columns = Column;

    fn schema(name: &str, repetition: Repetition) -> Result<ParquetType> {
        ParquetType::try_from_primitive(
            name.into(),
            Self::PHYSICAL,
            repetition,
            Self::CONVERTED,
            Self::LOGICAL,
            None,
        )
    }

    fn push(column: &mut Column, value: Option<&Self>, levels: Levels) -> Result<()> {
        column.definitions.push(levels.definition);
        column.repetitions.push(levels.repetition);
        if let Some(value) = value {
            value.write(&mut column.values)?;
        }
        Ok(())
    }

    fn leaves(column: Column, output: &mut Vec<Column>) {
        output.push(column);
    }
}

fn write_bytes(bytes: &mut Vec<u8>, value: &[u8]) -> Result<()> {
    bytes.extend_from_slice(&i32::try_from(value.len())?.to_le_bytes());
    bytes.extend_from_slice(value);
    Ok(())
}

impl Plain for String {
    const PHYSICAL: PhysicalType = PhysicalType::ByteArray;
    const CONVERTED: Option<PrimitiveConvertedType> = Some(PrimitiveConvertedType::Utf8);
    const LOGICAL: Option<PrimitiveLogicalType> = Some(PrimitiveLogicalType::String);

    fn write(&self, bytes: &mut Vec<u8>) -> Result<()> {
        write_bytes(bytes, self.as_bytes())
    }
}

impl Plain for Box<[u8]> {
    const PHYSICAL: PhysicalType = PhysicalType::ByteArray;
    const CONVERTED: Option<PrimitiveConvertedType> = None;
    const LOGICAL: Option<PrimitiveLogicalType> = None;

    fn write(&self, bytes: &mut Vec<u8>) -> Result<()> {
        write_bytes(bytes, self)
    }
}

macro_rules! unsigned {
    ($rust:ty, $physical:ident, $converted:ident, $logical:ident) => {
        impl Plain for $rust {
            const PHYSICAL: PhysicalType = PhysicalType::$physical;
            const CONVERTED: Option<PrimitiveConvertedType> =
                Some(PrimitiveConvertedType::$converted);
            const LOGICAL: Option<PrimitiveLogicalType> =
                Some(PrimitiveLogicalType::Integer(IntegerType::$logical));

            fn write(&self, bytes: &mut Vec<u8>) -> Result<()> {
                bytes.extend_from_slice(&self.to_le_bytes());
                Ok(())
            }
        }
    };
}

unsigned!(u32, Int32, Uint32, UInt32);
unsigned!(u64, Int64, Uint64, UInt64);

impl<T: Field> Field for Option<T> {
    type Columns = T::Columns;

    fn schema(name: &str, _: Repetition) -> Result<ParquetType> {
        T::schema(name, Repetition::Optional)
    }

    fn push(columns: &mut Self::Columns, value: Option<&Self>, levels: Levels) -> Result<()> {
        match value.and_then(Option::as_ref) {
            Some(present) => T::push(columns, Some(present), levels.present()),
            None => T::push(columns, None, levels),
        }
    }

    fn leaves(columns: Self::Columns, output: &mut Vec<Column>) {
        T::leaves(columns, output);
    }
}

impl<T: Field> Field for Vec<T> {
    type Columns = T::Columns;

    fn schema(name: &str, repetition: Repetition) -> Result<ParquetType> {
        let list = ParquetType::from_group(
            "list".into(),
            Repetition::Repeated,
            None,
            None,
            vec![T::schema("element", Repetition::Required)?],
            None,
        );
        Ok(ParquetType::from_group(
            name.into(),
            repetition,
            Some(GroupConvertedType::List),
            Some(GroupLogicalType::List),
            vec![list],
            None,
        ))
    }

    fn push(columns: &mut Self::Columns, value: Option<&Self>, levels: Levels) -> Result<()> {
        if let Some(items) = value.filter(|items| !items.is_empty()) {
            for (index, item) in items.iter().enumerate() {
                T::push(columns, Some(item), levels.element(index == 0))?;
            }
            Ok(())
        } else {
            T::push(columns, None, levels)
        }
    }

    fn leaves(columns: Self::Columns, output: &mut Vec<Column>) {
        T::leaves(columns, output);
    }
}
