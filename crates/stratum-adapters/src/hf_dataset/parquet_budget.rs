//! Size the JSON representation before the record reader copies dictionary
//! entries into Strings. The file's declared size is a separate lower bound.
use super::{
    limit, open_dataset, Dataset, Import, ImportLimit, JSON_STRUCTURE_UNITS, MAX_DECODED_BYTES,
    MAX_RECORDS, MAX_RECORD_BYTES,
};
use anyhow::{bail, ensure, Context, Result};
use parquet::basic::{CompressionCodec, ConvertedType, Type};
use parquet::column::reader::{ColumnReader, ColumnReaderImpl};
use parquet::file::metadata::ColumnChunkMetaData;
use parquet::file::reader::{ChunkReader, FileReader, RowGroupReader, SerializedFileReader};
use parquet::record::reader::{Reader, TreeBuilder};
use parquet::record::Field;
use parquet_format_safe::{thrift::protocol::TCompactInputProtocol, Encoding, PageHeader};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

const MAX_COLUMN_VALUES: i64 = 2_000_000;

pub(super) fn read(path: &Path, dataset: &Dataset, import: &mut Import) -> Result<()> {
    let input = open_dataset(path).context("opening Parquet dataset")?;
    limit(
        input.metadata()?.len() <= MAX_DECODED_BYTES as u64,
        "Parquet file size",
    )?;
    // All passes must see the same bytes even if the source is rewritten
    // in place. Keep only a bounded, anonymous copy of the compressed input.
    let mut file = tempfile::tempfile().context("staging Parquet dataset")?;
    let bytes = io::copy(&mut input.take(MAX_DECODED_BYTES as u64 + 1), &mut file)?;
    limit(bytes <= MAX_DECODED_BYTES as u64, "Parquet file size")?;
    let reader =
        SerializedFileReader::new(file.try_clone()?).context("reading Parquet metadata")?;
    let declared = preflight(&file, &reader, import).map_err(|error| {
        if error.is::<ImportLimit>() {
            error
        } else {
            error.context("invalid Parquet data")
        }
    })?;
    let decimals = reader
        .metadata()
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .any(|column| column.converted_type() == ConvertedType::DECIMAL);
    for (index, row) in reader.get_row_iter(None)?.with_batch_size(1).enumerate() {
        import.record()?;
        match row {
            Ok(row) => {
                let value = if decimals {
                    row_json(&row)
                } else {
                    row.to_json_value()
                };
                let mut size = JsonBytes::default();
                serde_json::to_writer(&mut size, &value)?;
                limit(size.0 <= MAX_RECORD_BYTES, "record byte")?;
                import.charge(size.0)?;
                import.row(value, index + 1, path, dataset)?;
            }
            Err(_) => import.error(path, Some(index + 1), "invalid Parquet row"),
        }
    }
    import.decoded = import.decoded.max(declared);
    Ok(())
}

fn preflight(file: &File, reader: &impl FileReader, import: &Import) -> Result<usize> {
    let mut declared = import.decoded;
    let mut records = import.records;
    for group in reader.metadata().row_groups() {
        records = records.saturating_add(usize::try_from(group.num_rows()).unwrap_or(usize::MAX));
        limit(records <= MAX_RECORDS, "record count")?;
        for column in group.columns() {
            let bytes = column
                .uncompressed_size()
                .max(column.unencoded_byte_array_data_bytes().unwrap_or(0));
            declared = declared.saturating_add(usize::try_from(bytes).unwrap_or(usize::MAX));
            limit(declared <= MAX_DECODED_BYTES, "decoded byte")?;
            limit(
                (0..=MAX_COLUMN_VALUES).contains(&column.num_values()),
                "Parquet column values",
            )?;
        }
    }
    let mut decoded = import.decoded;
    for index in 0..reader.num_row_groups() {
        let group = reader.get_row_group(index)?;
        for (index, column) in group.metadata().columns().iter().enumerate() {
            if check_pages(file, column)? {
                delta::check(&*group, index, MAX_DECODED_BYTES - decoded)?;
            }
        }
        sizes(&*group, &mut decoded)?;
    }
    Ok(declared)
}

fn sizes(group: &dyn RowGroupReader, decoded: &mut usize) -> Result<Vec<Size>> {
    let tree = TreeBuilder::new()
        .with_batch_size(1)
        .build(group.metadata().schema_descr_ptr(), group)?;
    let mut scan = Scan {
        group,
        column: 0,
        rows: vec![Size::default(); group.metadata().num_rows() as usize],
        decoded,
    };
    scan.visit(tree, &mut Vec::new(), 0, 0, false)?;
    Ok(scan.rows)
}

#[derive(Default)]
struct JsonBytes(usize);

impl Write for JsonBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn quoted(text: &str) -> Result<usize> {
    let mut size = JsonBytes::default();
    serde_json::to_writer(&mut size, text)?;
    Ok(size.0)
}

// SerializedPageReader allocates the entire decompression buffer even for
// a single value. Check the actual page headers first. A large column or
// page may legitimately hold many smaller records.
fn check_pages(file: &File, column: &ColumnChunkMetaData) -> Result<bool> {
    let mut delta = false;
    let offset = column
        .dictionary_page_offset()
        .unwrap_or(column.data_page_offset());
    let mut input = file
        .get_read(offset.try_into()?)?
        .take(column.compressed_size().try_into()?);
    let mut remaining = usize::try_from(column.uncompressed_size())?;
    let mut values = column.num_values();
    while input.limit() != 0 {
        let max_header = input.limit().min(MAX_DECODED_BYTES as u64) as usize;
        let page = PageHeader::read_from_in_protocol(&mut TCompactInputProtocol::new(
            &mut input, max_header,
        ))?;
        let compressed = u64::try_from(page.compressed_page_size)?;
        let bytes = usize::try_from(page.uncompressed_page_size)?;
        remaining = remaining
            .checked_sub(bytes)
            .ok_or(ImportLimit("decoded byte"))?;
        ensure!(compressed <= input.limit(), "invalid Parquet page size");
        let mut data = input.by_ref().take(compressed);
        let (count, encoding) = if let Some(dict) = &page.dictionary_page_header {
            limit(
                (0..=MAX_COLUMN_VALUES).contains(&i64::from(dict.num_values)),
                "Parquet column values",
            )?;
            (dict.num_values, Encoding::PLAIN)
        } else if let Some(v1) = &page.data_page_header {
            values -= i64::from(v1.num_values);
            (v1.num_values, v1.encoding)
        } else if let Some(v2) = &page.data_page_header_v2 {
            values -= i64::from(v2.num_values);
            (v2.num_values, v2.encoding)
        } else {
            (0, Encoding::RLE)
        };
        limit(count >= 0 && values >= 0, "Parquet column values")?;
        delta |= matches!(
            encoding,
            Encoding::DELTA_BYTE_ARRAY | Encoding::DELTA_LENGTH_BYTE_ARRAY
        );
        if bytes > MAX_RECORD_BYTES
            && matches!(
                column.column_type(),
                Type::BYTE_ARRAY | Type::FIXED_LEN_BYTE_ARRAY
            )
        {
            // Data-page counts include nulls. A fixed-width non-null
            // value still occupies its full width in plain/split pages,
            // even when the other levels describe missing groups or fields.
            if column.column_type() == Type::FIXED_LEN_BYTE_ARRAY
                && matches!(encoding, Encoding::PLAIN | Encoding::BYTE_STREAM_SPLIT)
                && count > 0
                && bytes >= column.column_descr().type_length() as usize
            {
                limit(
                    column.column_descr().type_length() as usize <= MAX_RECORD_BYTES,
                    "record byte",
                )?;
            }
            // A single value may have two level runs and two delta
            // headers. Leave room for these even at the exact boundary.
            if count == 1 && bytes > MAX_RECORD_BYTES + 128 {
                return Err(ImportLimit("record byte").into());
            }
            if encoding == Encoding::PLAIN && column.column_type() == Type::BYTE_ARRAY {
                check_plain_lengths(&mut data, column, &page)?;
            }
        }
        let left = data.limit();
        ensure!(
            io::copy(&mut data, &mut io::sink())? == left,
            "short Parquet page"
        );
    }
    ensure!(values == 0, "invalid Parquet value count");
    Ok(delta)
}

fn length(r: &mut dyn Read) -> Result<u64> {
    let mut bytes = [0; 4];
    r.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes).into())
}

fn skip_level(r: &mut impl Read, level: i16, rle: bool, count: usize) -> Result<()> {
    if level > 0 {
        let bytes = if rle {
            length(r)?
        } else {
            (u64::from(level.ilog2() + 1) * count as u64).div_ceil(8)
        };
        ensure!(
            io::copy(&mut r.take(bytes), &mut io::sink())? == bytes,
            "short Parquet level"
        );
    }
    Ok(())
}

fn check_plain_lengths(
    data: &mut impl Read,
    column: &ColumnChunkMetaData,
    page: &PageHeader,
) -> Result<()> {
    let mut compressed = true;
    if let Some(v2) = &page.data_page_header_v2 {
        let levels = u64::try_from(v2.definition_levels_byte_length)?
            + u64::try_from(v2.repetition_levels_byte_length)?;
        io::copy(&mut data.take(levels), &mut io::sink())?;
        compressed = v2.is_compressed.unwrap_or(true);
    }
    let mut stream: Box<dyn Read + '_> = match (compressed, column.compression_codec()) {
        (false, _) | (_, CompressionCodec::UNCOMPRESSED) => Box::new(data),
        (_, CompressionCodec::ZSTD) => {
            let mut decoder = zstd::stream::read::Decoder::new(data)?;
            decoder.window_log_max(MAX_DECODED_BYTES.ilog2())?;
            Box::new(decoder)
        }
        // Raw Snappy pages are indivisible. Their page allocation is limited
        // by the decoded budget and their values are checked as shared slices.
        _ => return Ok(()),
    };
    let mut reader = BufReader::new(stream.by_ref().take(page.uncompressed_page_size as u64));
    if let Some(v1) = &page.data_page_header {
        let descr = column.column_descr();
        for (level, encoding) in [
            (descr.max_rep_level(), v1.repetition_level_encoding),
            (descr.max_def_level(), v1.definition_level_encoding),
        ] {
            skip_level(
                &mut reader,
                level,
                encoding == Encoding::RLE,
                v1.num_values as usize,
            )?;
        }
    }
    while !reader.fill_buf()?.is_empty() {
        let bytes = length(&mut reader)?;
        limit(bytes <= MAX_RECORD_BYTES as u64, "record byte")?;
        ensure!(
            io::copy(&mut reader.by_ref().take(bytes), &mut io::sink())? == bytes,
            "short Parquet value"
        );
    }
    Ok(())
}

// Decimal storage is a signed big-endian integer. Ignore redundant sign
// extension, keeping one sign bit for both sizing and final conversion.
fn significant(mut bytes: &[u8]) -> &[u8] {
    while let [first, second, ..] = bytes {
        if !((*first == 0 && *second < 128) || (*first == 255 && *second >= 128)) {
            break;
        }
        bytes = &bytes[1..];
    }
    bytes
}

// Never ask parquet to render a decimal during preflight: it constructs
// a BigInt and the entire, potentially scale-padded, decimal string.
fn decimal_json_bytes(unscaled: &[u8], scale: i32) -> Result<usize> {
    limit(unscaled.len() <= MAX_RECORD_BYTES, "record byte")?;
    let bytes = significant(unscaled);
    let negative = bytes.first().is_some_and(|&byte| byte >= 128);
    let pad = if negative { 0xff } else { 0 };
    let digits = if bytes.len() <= 16 {
        let mut buf = [pad; 16];
        buf[16 - bytes.len()..].copy_from_slice(bytes);
        let magnitude = i128::from_be_bytes(buf).unsigned_abs();
        magnitude.checked_ilog10().unwrap_or(0) as usize + 1
    } else {
        wide_decimal_digits(bytes, negative)?
    };
    // JSON quotes, optional sign and the decimal point (even at scale 0).
    // Values below 1 also have a zero before the decimal point.
    let places = usize::try_from(scale)?
        .checked_add(1)
        .ok_or(ImportLimit("record byte"))?;
    Ok(digits
        .max(places)
        .checked_add(3 + usize::from(negative))
        .ok_or(ImportLimit("record byte"))?)
}

// Bound the magnitude by (prefix + 1) * 2^bits * 10^exponent. For
// negatives the one's-complement prefix needs the two's-complement +1.
// Equality is possible only if every omitted low byte is zero.
fn wide_decimal_digits(bytes: &[u8], negative: bool) -> Result<usize> {
    // Decimal division preserves the exact digit count when the value
    // fits in this fixed buffer. For larger inputs, bounding the binary
    // tail can still add a digit very close to a power of ten.
    let mut scratch = [0u8; 512];
    let (head, tail) = bytes.split_at(bytes.len().min(scratch.len()));
    let mut prefix = &mut scratch[..head.len()];
    for (out, &byte) in prefix.iter_mut().zip(head) {
        *out = if negative { !byte } else { byte };
    }
    let mut strict = !negative || tail.iter().any(|&byte| byte != 0);
    let mut exponent = 0usize;
    while prefix.len() > 15 {
        // Long division by 10^16 leaves room for one more byte in u64.
        const BASE: u64 = 10u64.pow(16);
        let mut rem = 0;
        for byte in &mut *prefix {
            let part = (rem << 8) | u64::from(*byte);
            *byte = (part / BASE) as u8;
            rem = part % BASE;
        }
        // (quotient + 1) * BASE == old_prefix + 1 only at BASE - 1.
        strict |= rem != BASE - 1;
        exponent += 16;
        let zeros = prefix.iter().take_while(|&&b| b == 0).count();
        prefix = &mut prefix[zeros..];
    }
    let mut upper = prefix.iter().fold(0u128, |n, &b| (n << 8) | u128::from(b)) + 1;
    let mut bits = tail.len() * 8;
    while bits > 0 {
        let shift = bits.min(upper.leading_zeros() as usize);
        upper <<= shift;
        bits -= shift;
        if bits > 0 {
            const BASE: u128 = 10u128.pow(19);
            strict |= !upper.is_multiple_of(BASE);
            upper = upper.div_ceil(BASE);
            exponent = exponent.checked_add(19).ok_or(ImportLimit("record byte"))?;
        }
    }
    // A strict bound permits at most upper * 10^exponent - 1. Count
    // the digits of upper - 1 before adding the discarded decimal places.
    Ok(exponent + (upper - u128::from(strict)).ilog10() as usize + 1)
}

// Only called after the entire file has passed preflight. For large scales
// the stock formatter repeatedly inserts a zero at the front of the string.
// Render the unscaled digits once, then apply the scale in one pass.
fn row_json(row: &parquet::record::Row) -> serde_json::Value {
    use parquet::data_type::Decimal;
    use serde_json::Value;
    fn field_json(field: &Field) -> Value {
        match field {
            Field::Decimal(Decimal::Bytes {
                value,
                precision,
                scale,
            }) => {
                let len = significant(value.data()).len();
                let raw = value.slice(value.len() - len, len);
                let unscaled = Field::Decimal(Decimal::from_bytes(raw, *precision, 0));
                let Value::String(mut digits) = unscaled.to_json_value() else {
                    return field.to_json_value();
                };
                if digits.ends_with('.') {
                    digits.pop();
                }
                let sign = usize::from(digits.starts_with('-'));
                let places = *scale as usize;
                if digits.len() > places + sign {
                    digits.insert(digits.len() - places, '.');
                    Value::String(digits)
                } else {
                    let (sign, magnitude) = digits.split_at(sign);
                    let mut text = String::with_capacity(sign.len() + places + 2);
                    text.push_str(sign);
                    text.push_str("0.");
                    text.extend(std::iter::repeat_n('0', places - magnitude.len()));
                    text.push_str(magnitude);
                    Value::String(text)
                }
            }
            Field::Group(group) => row_json(group),
            Field::ListInternal(list) => {
                Value::Array(list.elements().iter().map(field_json).collect())
            }
            Field::MapInternal(map) => Value::Object(
                map.entries()
                    .iter()
                    .map(|(key, value)| {
                        let key = match field_json(key) {
                            Value::String(text) => text,
                            other => other.to_string(),
                        };
                        (key, field_json(value))
                    })
                    .collect(),
            ),
            _ => field.to_json_value(),
        }
    }
    Value::Object(
        row.get_column_iter()
            .map(|(name, field)| (name.clone(), field_json(field)))
            .collect(),
    )
}

#[derive(Default, Clone, Copy)]
struct Size {
    bytes: usize,
    units: usize,
}

// Each container contributes its punctuation and keys once, at the first
// leaf below it. Definition levels tell whether it exists, repetition levels
// tell whether this value starts a new instance or continues an inner list.
enum Cost {
    Container { def: i16, rep: i16, size: Size },
    Null(i16, i16),
    Separator(i16),
}

struct Scan<'a> {
    group: &'a dyn RowGroupReader,
    column: usize,
    rows: Vec<Size>,
    decoded: &'a mut usize,
}

fn field_name(reader: &Reader) -> Result<&str> {
    match reader {
        Reader::OptionReader(_, child) => field_name(child),
        Reader::PrimitiveReader(field, _)
        | Reader::GroupReader(Some(field), ..)
        | Reader::RepeatedReader(field, ..)
        | Reader::KeyValueReader(field, ..) => Ok(field.name()),
        _ => bail!("invalid Parquet field"),
    }
}

impl Scan<'_> {
    fn visit(
        &mut self,
        tree: Reader,
        costs: &mut Vec<Cost>,
        def: i16,
        rep: i16,
        map_key: bool,
    ) -> Result<()> {
        match tree {
            Reader::OptionReader(level, child) => {
                costs.push(Cost::Null(level, rep));
                self.visit(*child, costs, level + 1, rep, map_key)?;
            }
            Reader::GroupReader(_, _, fields) => {
                let commas = fields.len().saturating_sub(1);
                let mut bytes = 2 + commas;
                for field in &fields {
                    bytes += quoted(field_name(field)?)? + 1;
                }
                costs.push(Cost::Container {
                    def,
                    rep,
                    size: Size {
                        bytes,
                        units: 12 + commas,
                    },
                });
                for field in fields {
                    self.visit(field, costs, def, rep, false)?;
                }
            }
            Reader::RepeatedReader(_, level, depth, child) => {
                costs.push(Cost::Container {
                    def,
                    rep,
                    size: Size { bytes: 2, units: 1 },
                });
                costs.push(Cost::Separator(depth + 1));
                self.visit(*child, costs, level + 1, depth + 1, false)?;
            }
            Reader::KeyValueReader(_, level, depth, key, value) => {
                costs.push(Cost::Container {
                    def,
                    rep,
                    size: Size {
                        bytes: 2,
                        units: 12,
                    },
                });
                costs.push(Cost::Separator(depth + 1));
                costs.push(Cost::Container {
                    def: level + 1,
                    rep: depth + 1,
                    size: Size { bytes: 1, units: 0 },
                });
                self.visit(*key, costs, level + 1, depth + 1, true)?;
                self.visit(*value, costs, level + 1, depth + 1, false)?;
            }
            Reader::PrimitiveReader(_, mut values) => {
                let index = self.column;
                self.column += 1;
                let column = self
                    .group
                    .metadata()
                    .columns()
                    .get(index)
                    .context("invalid Parquet column")?;
                if column.column_type() == Type::BYTE_ARRAY {
                    let ColumnReader::ByteArrayColumnReader(reader) =
                        self.group.get_column_reader(index)?
                    else {
                        bail!("invalid Parquet column")
                    };
                    self.byte_column(column, reader, costs)?;
                } else {
                    let mut rows = 0;
                    while values.read_next()? {
                        let rep = values.current_rep_level();
                        rows += usize::from(rep == 0);
                        let size = match values.current_value()? {
                            Field::Null => 0,
                            Field::Bytes(b) => b.len().div_ceil(3) * 4 + 2,
                            Field::Decimal(value) => {
                                decimal_json_bytes(value.data(), value.scale())?
                            }
                            field => {
                                let scalar = field.to_json_value();
                                scalar.to_string().len()
                                    + if map_key && !scalar.is_string() { 2 } else { 0 }
                            }
                        };
                        self.add(rows, values.current_def_level(), rep, costs, size)?;
                    }
                    ensure!(rows == self.rows.len(), "invalid Parquet row count");
                }
                costs.clear();
            }
        }
        Ok(())
    }

    fn add(
        &mut self,
        row: usize,
        def: i16,
        rep: i16,
        costs: &[Cost],
        mut bytes: usize,
    ) -> Result<()> {
        let row = self
            .rows
            .get_mut(row.wrapping_sub(1))
            .context("invalid Parquet repetition level")?;
        for cost in costs {
            match *cost {
                Cost::Container {
                    def: d,
                    rep: r,
                    size,
                } if def >= d && rep <= r => {
                    bytes += size.bytes;
                    row.units += size.units;
                }
                Cost::Null(d, r) if def == d && rep <= r => bytes += 4,
                Cost::Separator(r) if rep == r => {
                    bytes += 1;
                    row.units += 1;
                }
                _ => {}
            }
        }
        row.bytes += bytes;
        limit(row.bytes <= MAX_RECORD_BYTES, "record byte")?;
        limit(row.units <= JSON_STRUCTURE_UNITS, "JSON structure")?;
        *self.decoded += bytes;
        limit(*self.decoded <= MAX_DECODED_BYTES, "decoded byte")
    }

    fn byte_column(
        &mut self,
        column: &ColumnChunkMetaData,
        mut reader: ColumnReaderImpl<parquet::data_type::ByteArrayType>,
        costs: &[Cost],
    ) -> Result<()> {
        let desc = column.column_descr_ptr();
        // Repeated dictionary entries share a Bytes slice. Retain one handle
        // so its address cannot be reused while the length is cached.
        let mut last: Option<(parquet::data_type::ByteArray, usize)> = None;
        let (mut defs, mut reps, mut values) = (Vec::new(), Vec::new(), Vec::new());
        for row in 1..=self.rows.len() {
            defs.clear();
            reps.clear();
            values.clear();
            let (records, _, levels) =
                reader.read_records(1, Some(&mut defs), Some(&mut reps), &mut values)?;
            ensure!(records == 1, "short Parquet column");
            let mut bytes = values.drain(..);
            for i in 0..levels {
                let def = defs.get(i).copied().unwrap_or(0);
                let rep = reps.get(i).copied().unwrap_or(0);
                let size = if def < desc.max_def_level() {
                    0
                } else {
                    let value = bytes.next().context("short Parquet column")?;
                    limit(value.len() <= MAX_RECORD_BYTES, "record byte")?;
                    match desc.converted_type() {
                        ConvertedType::UTF8 | ConvertedType::JSON | ConvertedType::ENUM => {
                            if let Some((_, len)) = last
                                .as_ref()
                                .filter(|(v, _)| std::ptr::eq(v.data(), value.data()))
                            {
                                *len
                            } else {
                                let len = quoted(value.as_utf8()?)?;
                                last = Some((value, len));
                                len
                            }
                        }
                        ConvertedType::DECIMAL => {
                            decimal_json_bytes(value.data(), desc.type_scale())?
                        }
                        _ => value.len().div_ceil(3) * 4 + 2,
                    }
                };
                self.add(row, def, rep, costs, size)?;
            }
        }
        Ok(())
    }
}

// A DELTA_BYTE_ARRAY column is different from PLAIN or dictionary data:
// even the low-level reader copies each prefix while reading *one whole
// record*. Read the two integer streams with parquet's own decoder first.
mod delta {
    use super::*;
    use parquet::basic::Encoding;
    use parquet::column::page::{Page, PageMetadata, PageReader};
    use parquet::data_type::Int32Type;
    use parquet::errors::Result as ParquetResult;
    use parquet::schema::types::ColumnDescriptor;
    use parquet_format_safe::thrift::varint::VarIntReader;
    use std::sync::Arc;

    struct SinglePage(Option<Page>);
    impl Iterator for SinglePage {
        type Item = ParquetResult<Page>;
        fn next(&mut self) -> Option<Self::Item> {
            self.0.take().map(Ok)
        }
    }
    impl PageReader for SinglePage {
        fn get_next_page(&mut self) -> ParquetResult<Option<Page>> {
            Ok(self.0.take())
        }
        fn peek_next_page(&mut self) -> ParquetResult<Option<PageMetadata>> {
            Ok(self.0.as_ref().map(|p| PageMetadata {
                num_rows: None,
                num_levels: Some(p.num_values() as usize),
                is_dict: false,
            }))
        }
        fn skip_next_page(&mut self) -> ParquetResult<()> {
            self.0 = None;
            Ok(())
        }
    }

    // DELTA_BINARY_PACKED stores a header, then a minimum delta, width
    // table and padded mini-blocks per block. Locate the following stream
    // without interpreting any packed values or allocating from its counts.
    fn skip_lengths(mut data: &[u8], levels: usize) -> Result<(usize, usize)> {
        let start = data.len();
        let block = data.read_varint::<u32>()? as usize;
        let minis = data.read_varint::<u32>()? as usize;
        let count = data.read_varint::<u32>()? as usize;
        let _first = data.read_varint::<i64>()?;
        ensure!(
            count <= levels
                && minis != 0
                && block != 0
                && block.is_multiple_of(128)
                && block.is_multiple_of(minis),
            "invalid Parquet length stream"
        );
        let per_mini = block / minis;
        ensure!(per_mini.is_multiple_of(32), "invalid Parquet mini-block");
        let mut left = count.saturating_sub(1);
        while left != 0 {
            let _min_delta = data.read_varint::<i64>()?;
            let (widths, rest) = data
                .split_at_checked(minis)
                .context("short Parquet width table")?;
            data = rest;
            for &width in &widths[..left.min(block).div_ceil(per_mini)] {
                ensure!(width <= 32, "invalid Parquet width");
                let len = (per_mini / 8)
                    .checked_mul(width.into())
                    .context("invalid Parquet width")?;
                data = data.get(len..).context("short Parquet mini-block")?;
            }
            left = left.saturating_sub(block);
        }
        Ok((count, start - data.len()))
    }

    pub(super) fn check(group: &dyn RowGroupReader, index: usize, available: usize) -> Result<()> {
        let desc = group.metadata().column(index).column_descr();
        let int = Arc::new(
            parquet::schema::types::Type::primitive_type_builder("length", Type::INT32).build()?,
        );
        let mut row = 0;
        let mut total = 0;
        for page in group.get_column_page_reader(index)? {
            let mut page = page?;
            if !matches!(
                page.encoding(),
                Encoding::DELTA_BYTE_ARRAY | Encoding::DELTA_LENGTH_BYTE_ARRAY
            ) {
                row = 0;
                continue;
            }
            let levels = page.num_values() as usize;
            let prefix = page.encoding() == Encoding::DELTA_BYTE_ARRAY;
            let offset = match &mut page {
                Page::DataPageV2 {
                    def_levels_byte_len,
                    rep_levels_byte_len,
                    encoding,
                    ..
                } => {
                    *encoding = Encoding::DELTA_BINARY_PACKED;
                    *def_levels_byte_len as usize + *rep_levels_byte_len as usize
                }
                Page::DataPage {
                    buf,
                    encoding,
                    def_level_encoding,
                    rep_level_encoding,
                    ..
                } => {
                    *encoding = Encoding::DELTA_BINARY_PACKED;
                    let mut data = buf.as_ref();
                    for (level, enc) in [
                        (desc.max_rep_level(), *rep_level_encoding),
                        (desc.max_def_level(), *def_level_encoding),
                    ] {
                        skip_level(&mut data, level, enc == Encoding::RLE, levels)?;
                    }
                    buf.len() - data.len()
                }
                Page::DictionaryPage { .. } => bail!("invalid Parquet dictionary"),
            };
            let data = page.buffer().get(offset..).context("short Parquet page")?;
            let (count, first) = skip_lengths(data, levels)?;
            let mut suffixes = Vec::new();
            if prefix {
                let (n, second) = skip_lengths(&data[first..], levels)?;
                ensure!(n == count, "inconsistent Parquet length counts");
                let page = Page::DataPage {
                    buf: page.buffer().slice(offset + first..offset + first + second),
                    num_values: n as u32,
                    encoding: Encoding::DELTA_BINARY_PACKED,
                    def_level_encoding: Encoding::RLE,
                    rep_level_encoding: Encoding::RLE,
                    statistics: None,
                };
                let flat = ColumnDescriptor::new(int.clone(), 0, 0, desc.path().clone());
                ColumnReaderImpl::<Int32Type>::new(flat.into(), Box::new(SinglePage(Some(page))))
                    .read_records(n, None, None, &mut suffixes)?;
            }
            let column = ColumnDescriptor::new(
                int.clone(),
                desc.max_def_level(),
                desc.max_rep_level(),
                desc.path().clone(),
            );
            let (mut defs, mut reps, mut lengths) = (Vec::new(), Vec::new(), Vec::new());
            ColumnReaderImpl::<Int32Type>::new(column.into(), Box::new(SinglePage(Some(page))))
                .read_records(levels, Some(&mut defs), Some(&mut reps), &mut lengths)?;
            ensure!(lengths.len() == count, "invalid Parquet length count");
            let mut pos = 0;
            for i in 0..levels {
                if reps.get(i).copied().unwrap_or(0) == 0 {
                    row = 0;
                }
                if defs.get(i).copied().unwrap_or(0) == desc.max_def_level() {
                    let length =
                        usize::try_from(*lengths.get(pos).context("short Parquet lengths")?)?
                            + usize::try_from(suffixes.get(pos).copied().unwrap_or(0))?;
                    row += length;
                    total += length;
                    limit(row <= MAX_RECORD_BYTES, "record byte")?;
                    limit(total <= available, "decoded byte")?;
                    pos += 1;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{import_dataset, import_file};
    use super::*;
    use parquet::basic::{Compression, Encoding as ParquetEncoding};
    use parquet::data_type::{ByteArray, ByteArrayType};
    use parquet::file::properties::{EnabledStatistics, WriterProperties, WriterVersion};
    use parquet::file::writer::SerializedFileWriter;
    use parquet::schema::parser::parse_message_type;
    use tempfile::{Builder, NamedTempFile};

    const MIB: usize = 1 << 20;

    const MESSAGES: &str = r#"[{"content":"ok"}]"#;

    // Definition levels 0, 1 and 2 mean a missing group, a missing decimal
    // and a non-null decimal. The first two occupy no physical value bytes.
    fn decimals(
        fixed: bool,
        width: usize,
        scale: usize,
        levels: &[i16],
        version: WriterVersion,
        codec: Compression,
    ) -> Result<NamedTempFile> {
        decimal_file(
            fixed,
            vec![1; width],
            scale,
            levels,
            version,
            codec,
            MESSAGES,
        )
    }

    fn decimal_file(
        fixed: bool,
        value: Vec<u8>,
        scale: usize,
        levels: &[i16],
        version: WriterVersion,
        codec: Compression,
        messages: &str,
    ) -> Result<NamedTempFile> {
        let width = value.len();
        let file = Builder::new().suffix(".parquet").tempfile()?;
        let physical = if fixed {
            format!("FIXED_LEN_BYTE_ARRAY({width})")
        } else {
            "BINARY".into()
        };
        let precision = (((8 * width - 1) as f64 * std::f64::consts::LOG10_2) as usize).max(scale);
        let schema = parse_message_type(&format!(
            "message s {{
                REQUIRED BINARY messages (UTF8);
                OPTIONAL GROUP info {{
                    OPTIONAL {physical} amount (DECIMAL({precision}, {scale}));
                }}
            }}"
        ))?;
        let props = WriterProperties::builder()
            .set_writer_version(version)
            .set_statistics_enabled(EnabledStatistics::None)
            .set_dictionary_enabled(false)
            .set_encoding(ParquetEncoding::PLAIN)
            .set_data_page_size_limit(110 * MIB)
            .set_compression(codec)
            .build();
        let mut writer = SerializedFileWriter::new(file.as_file(), schema.into(), props.into())?;
        let mut group = writer.next_row_group()?;
        let mut col = group.next_column()?.unwrap();
        col.typed::<ByteArrayType>().write_batch(
            &vec![ByteArray::from(messages); levels.len()],
            None,
            None,
        )?;
        col.close()?;
        let mut col = group.next_column()?.unwrap();
        let count = levels.iter().filter(|&&level| level == 2).count();
        let value = ByteArray::from(value);
        if fixed {
            col.typed::<parquet::data_type::FixedLenByteArrayType>()
                .write_batch(
                    &vec![parquet::data_type::FixedLenByteArray::from(value); count],
                    Some(levels),
                    None,
                )?;
        } else {
            col.typed::<ByteArrayType>()
                .write_batch(&vec![value; count], Some(levels), None)?;
        }
        col.close()?;
        group.close()?;
        writer.close()?;
        Ok(file)
    }

    #[test]
    fn decimal_preflight_counts_sign_point_scale_and_json_quotes() -> Result<()> {
        use parquet::data_type::Decimal;
        use parquet::record::Row;
        for unscaled in [
            i128::MIN,
            -1000,
            -129,
            -128,
            -10,
            -1,
            0,
            1,
            9,
            10,
            127,
            128,
            1000,
            i128::MAX,
        ] {
            for scale in [0, 1, 3, 7, 39] {
                let bytes = unscaled.to_be_bytes();
                let field = Field::Decimal(Decimal::from_bytes(
                    ByteArray::from(bytes.to_vec()),
                    39,
                    scale,
                ));
                let expected = field.to_json_value();
                assert_eq!(
                    decimal_json_bytes(&bytes, scale)?,
                    serde_json::to_vec(&expected)?.len()
                );
                let row = Row::new(vec![("v".into(), field)]);
                assert_eq!(row_json(&row)["v"], expected);
            }
        }
        for width in [17, 18, 31, 64, 257] {
            for byte in [0x01, 0x30, 0x7f, 0x80, 0xc0, 0xfe] {
                let bytes = vec![byte; width];
                let field =
                    Field::Decimal(Decimal::from_bytes(ByteArray::from(bytes.clone()), 1000, 1));
                let actual = serde_json::to_vec(&field.to_json_value())?.len();
                assert_eq!(actual, decimal_json_bytes(&bytes, 1)?);
            }
        }
        Ok(())
    }

    // Compute sign * (10^power + offset) independently in base 256.
    fn near_power(power: usize, offset: i16, negative: bool) -> Vec<u8> {
        let mut bytes = vec![0; power / 2 + 2];
        *bytes.last_mut().unwrap() = 1;
        for step in 0..=power {
            let (multiplier, mut carry) = if step < power {
                (10, 0)
            } else if negative {
                (-1, -offset)
            } else {
                (1, offset)
            };
            for byte in bytes.iter_mut().rev() {
                carry += multiplier * i16::from(*byte);
                *byte = carry as u8;
                carry >>= 8;
            }
        }
        significant(&bytes).to_vec()
    }

    #[test]
    fn decimal_sizing_handles_both_sides_of_signed_powers_of_ten() -> Result<()> {
        for power in (37..=80).chain([100, 127, 128, 255, 256, 512, 1024]) {
            for negative in [false, true] {
                for offset in -2..=2 {
                    let bytes = near_power(power, offset, negative);
                    let digits = power + usize::from(offset >= 0);
                    for scale in [0, power - 1, power, power + 1] {
                        let expected = digits.max(scale + 1) + 3 + usize::from(negative);
                        assert_eq!(
                            decimal_json_bytes(&bytes, scale as i32)?,
                            expected,
                            "power {power}, negative {negative}, offset {offset}, scale {scale}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn decimal_bound_never_undercounts_discarded_suffixes() -> Result<()> {
        use parquet::data_type::Decimal;
        let mut state = 1u64;
        for width in [17, 32, 64, 511, 512, 513, 520, 640, 1024] {
            for _ in 0..8 {
                let mut bytes = vec![0; width];
                for byte in &mut bytes {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *byte = state as u8;
                }
                let high = (bytes[0] & 0x7f).max(1);
                for negative in [false, true] {
                    bytes[0] = if negative { !high } else { high };
                    for low in [0, 1, 0xff] {
                        bytes[(width - 8).min(512)..].fill(low);
                        let field = Field::Decimal(Decimal::from_bytes(
                            ByteArray::from(bytes.clone()),
                            3000,
                            1,
                        ));
                        let actual = serde_json::to_vec(&field.to_json_value())?.len();
                        let upper = decimal_json_bytes(&bytes, 1)?;
                        assert!((actual..=actual + 1).contains(&upper));
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn parquet_wide_decimal_at_exact_record_boundary_imports() -> Result<()> {
        for (fixed, negative) in [(false, false), (true, true)] {
            let amount = format!("{}{}8.", if negative { "-" } else { "" }, "9".repeat(38));
            let overhead = serde_json::to_vec(
                &serde_json::json!({"messages": MESSAGES, "info": {"amount": amount}}),
            )?
            .len();
            // Whitespace keeps the messages JSON valid at the exact byte limit.
            let messages = format!("{MESSAGES}{}", " ".repeat(MAX_RECORD_BYTES - overhead));
            let file = |offset| {
                decimal_file(
                    fixed,
                    near_power(39, offset, negative),
                    0,
                    &[2],
                    WriterVersion::PARQUET_1_0,
                    Compression::ZSTD(Default::default()),
                    &messages,
                )
            };
            let valid = file(-2)?;
            let reader = SerializedFileReader::new(valid.reopen()?)?;
            let mut decoded = 0;
            sizes(&*reader.get_row_group(0)?, &mut decoded)?;
            assert_eq!(decoded, MAX_RECORD_BYTES);
            let mut import = Import::default();
            import_file(valid.path(), &Dataset::new("boundary"), &mut import)?;
            assert_eq!(import.sessions.len(), 1);
            reject(file(0)?, "record byte")?;
        }
        Ok(())
    }

    #[test]
    fn parquet_decimal_expansion_is_rejected_before_rendering_any_row() -> Result<()> {
        let zstd = Compression::ZSTD(Default::default());
        for fixed in [false, true] {
            let file = decimals(
                fixed,
                8 * MIB,
                0,
                &[0, 1, 2],
                WriterVersion::PARQUET_1_0,
                zstd,
            )?;
            let reader = SerializedFileReader::new(file.reopen()?)?;
            let col = reader.metadata().row_group(0).column(1);
            assert!(col.uncompressed_size() < MAX_RECORD_BYTES as i64);
            assert_eq!(col.num_values(), 3);
            assert_eq!(col.column_descr().max_def_level(), 2);
            reject(file, "record byte")?;
        }
        // Size the decimal text across rows, even when the unscaled
        // integers use only one byte apiece.
        reject(
            decimals(
                false,
                1,
                MIB,
                &[2; 128],
                WriterVersion::PARQUET_2_0,
                Compression::SNAPPY,
            )?,
            "decoded byte",
        )?;
        Ok(())
    }

    #[test]
    fn parquet_decimal_exact_record_boundary_includes_scale_and_ignores_nulls() -> Result<()> {
        let overhead = serde_json::to_vec(
            &serde_json::json!({"messages": MESSAGES, "info": {"amount": "0."}}),
        )?
        .len();
        let max_scale = MAX_RECORD_BYTES - overhead;
        let file = |scale, levels: &[i16]| {
            decimals(
                false,
                1,
                scale,
                levels,
                WriterVersion::PARQUET_2_0,
                Compression::SNAPPY,
            )
        };
        reject(file(max_scale + 1, &[0, 1, 2])?, "record byte")?;
        let valid = file(max_scale, &[2])?;
        let mut import = Import::default();
        import_file(valid.path(), &Dataset::new("decimal"), &mut import)?;
        assert_eq!(import.sessions.len(), 1);
        assert_eq!(import.decoded, MAX_RECORD_BYTES);
        let nulls = file(MAX_RECORD_BYTES + 1, &[0, 1])?;
        let (report, sessions) = import_dataset(&[nulls.path().display().to_string()], None)?;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(sessions.len(), 2);
        Ok(())
    }

    // Keep the fixture writer and the rest of the test suite out of the
    // measurement. ru_maxrss is in bytes on macOS and KiB on Linux.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn parquet_rejection_peak_rss() -> Result<()> {
        use std::{env, mem::MaybeUninit, process::Command};
        fn peak() -> io::Result<usize> {
            let mut usage = MaybeUninit::uninit();
            // SAFETY: getrusage initializes the output on success.
            let usage = unsafe {
                if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                usage.assume_init()
            };
            Ok(usage.ru_maxrss as usize * if cfg!(target_os = "linux") { 1024 } else { 1 })
        }
        const INPUT: &str = "STRATUM_PARQUET_RSS_INPUT";
        if let Ok(path) = env::var(INPUT) {
            let start = peak()?;
            let error = import_dataset(&[path], Some("rss")).unwrap_err();
            assert!(error.is::<ImportLimit>());
            let growth = peak()?.saturating_sub(start);
            eprintln!("Parquet rejection peak RSS growth {growth} bytes");
            assert!(growth < 24 * MIB, "peak RSS grew by {growth} bytes");
            return Ok(());
        }
        let measure = |file: NamedTempFile, label: &str| -> Result<()> {
            let output = Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(INPUT, file.path())
                .output()?;
            let stderr = String::from_utf8_lossy(&output.stderr);
            eprintln!(
                "{label}, {} bytes on disk, {stderr}",
                file.as_file().metadata()?.len()
            );
            assert!(output.status.success() && stderr.contains("peak RSS growth"));
            Ok(())
        };
        for (size, per_row, rows) in [(34 * MIB, 1, 1), (MIB, 34, 1), (MIB, 1, 129)] {
            let file = messages(&[(size, per_row, rows)], ParquetEncoding::RLE_DICTIONARY)?;
            measure(file, &format!("{size} × {per_row} × {rows}"))?;
        }
        let v1 = WriterVersion::PARQUET_1_0;
        let v2 = WriterVersion::PARQUET_2_0;
        let zstd = Compression::ZSTD(Default::default());
        let nullable = decimals(true, 34 * MIB, 0, &[0, 1, 2], v1, zstd)?;
        let reader = SerializedFileReader::new(nullable.reopen()?)?;
        let group = reader.get_row_group(0)?;
        let page = group.get_column_page_reader(1)?.peek_next_page()?.unwrap();
        assert_eq!(page.num_levels, Some(3));
        let err = check_pages(nullable.as_file(), group.metadata().column(1)).unwrap_err();
        assert!(err.is::<ImportLimit>());
        measure(nullable, "nullable fixed decimal")?;
        measure(
            decimals(false, 8 * MIB, 0, &[0, 1, 2], v1, zstd)?,
            "variable decimal",
        )?;
        measure(
            decimals(true, 8 * MIB, 0, &[0, 1, 2], v2, Compression::SNAPPY)?,
            "V2 Snappy fixed decimal",
        )?;
        measure(
            decimals(
                false,
                1,
                MAX_RECORD_BYTES,
                &[0, 1, 2],
                v2,
                Compression::SNAPPY,
            )?,
            "V2 Snappy decimal scale",
        )?;
        Ok(())
    }

    // Disable optional statistics just as a writer that doesn't record the
    // expanded byte count would. The resulting files need no metadata edits.
    fn messages(
        groups: &[(usize, usize, usize)],
        encoding: ParquetEncoding,
    ) -> Result<NamedTempFile> {
        let file = Builder::new().suffix(".parquet").tempfile()?;
        let schema = parse_message_type(
            "message s {
            REQUIRED GROUP messages (LIST) {
                REPEATED GROUP list {
                    REQUIRED GROUP element {
                        REQUIRED BINARY content (UTF8);
                    }
                }
            }
        }",
        )?;
        let mut properties = WriterProperties::builder()
            .set_statistics_enabled(EnabledStatistics::None)
            .set_offset_index_disabled(true)
            .set_dictionary_page_size_limit(48 * MIB)
            .set_data_page_row_count_limit(32)
            .set_data_page_size_limit(48 * MIB)
            .set_compression(Compression::ZSTD(Default::default()));
        if encoding != ParquetEncoding::RLE_DICTIONARY {
            properties = properties
                .set_writer_version(WriterVersion::PARQUET_2_0)
                .set_dictionary_enabled(false)
                .set_encoding(encoding);
        }
        let mut writer =
            SerializedFileWriter::new(file.as_file(), schema.into(), properties.build().into())?;
        for &(size, per_row, rows) in groups {
            let mut group = writer.next_row_group()?;
            let mut column = group.next_column()?.unwrap();
            let count = per_row * rows;
            let reps: Vec<_> = (0..count).map(|i| i16::from(i % per_row != 0)).collect();
            column.typed::<ByteArrayType>().write_batch(
                &vec![ByteArray::from(vec![b'x'; size]); count],
                Some(&vec![1; count]),
                Some(&reps),
            )?;
            column.close()?;
            group.close()?;
        }
        writer.close()?;
        Ok(file)
    }

    fn reject(file: NamedTempFile, resource: &str) -> Result<()> {
        let len = file.as_file().metadata()?.len();
        assert!(len < 5 * 1024, "{len} bytes");
        let reader = SerializedFileReader::new(file.reopen()?)?;
        for group in reader.metadata().row_groups() {
            for col in group.columns() {
                assert!(col.unencoded_byte_array_data_bytes().is_none());
                assert!(col.uncompressed_size() < MAX_DECODED_BYTES as i64);
            }
        }
        let mut import = Import::default();
        let error = import_file(file.path(), &Dataset::new("budget"), &mut import).unwrap_err();
        assert!(error.is::<ImportLimit>());
        assert_eq!(
            error.to_string(),
            format!("dataset {resource} limit exceeded")
        );
        assert_eq!(import.records, 0);
        assert!(import.sessions.is_empty());
        assert_eq!(import.decoded, 0);
        eprintln!(
            "Parquet {len} bytes, {error}, {} materialized rows",
            import.records
        );
        Ok(())
    }

    #[test]
    fn parquet_dictionary_references_are_charged_before_assembling_any_row() -> Result<()> {
        let dict = ParquetEncoding::RLE_DICTIONARY;
        for n in [17, 34] {
            reject(messages(&[(MIB, n, 1)], dict)?, "record byte")?;
        }
        reject(messages(&[(MIB, 1, 129)], dict)?, "decoded byte")?;
        // Both groups fit on their own. JSON punctuation tips the total
        // over the limit even though the unescaped strings would fit.
        reject(
            messages(&[(MIB, 1, 64), (MIB, 1, 64)], dict)?,
            "decoded byte",
        )
    }

    #[test]
    fn parquet_delta_lengths_checked_before_repeated_values_are_copied() -> Result<()> {
        let delta = ParquetEncoding::DELTA_BYTE_ARRAY;
        let file = messages(&[(MIB, 34, 1)], delta)?;
        let reader = SerializedFileReader::new(file.reopen()?)?;
        let err =
            super::delta::check(&*reader.get_row_group(0)?, 0, MAX_DECODED_BYTES).unwrap_err();
        assert!(err.is::<ImportLimit>());
        reject(file, "record byte")?;
        for encoding in [delta, ParquetEncoding::DELTA_LENGTH_BYTE_ARRAY] {
            let file = messages(&[(1024, 130, 2)], encoding)?;
            let (report, sessions) = import_dataset(&[file.path().display().to_string()], None)?;
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(sessions.len(), 2);
        }
        Ok(())
    }

    #[test]
    fn parquet_giant_single_values_stop_before_page_decompression() -> Result<()> {
        for encoding in [ParquetEncoding::PLAIN, ParquetEncoding::RLE_DICTIONARY] {
            let file = messages(&[(34 * MIB, 1, 1)], encoding)?;
            let reader = SerializedFileReader::new(file.reopen()?)?;
            let column = reader.metadata().row_group(0).column(0);
            let err = check_pages(file.as_file(), column).unwrap_err();
            assert!(err.is::<ImportLimit>());
            reject(file, "record byte")?;
        }
        Ok(())
    }

    #[test]
    fn parquet_exact_record_boundary_and_multiple_dictionaries_import() -> Result<()> {
        let overhead = br#"{"messages":[{"content":""}]}"#.len();
        let size = MAX_RECORD_BYTES - overhead;
        let dict = ParquetEncoding::RLE_DICTIONARY;
        reject(messages(&[(size + 1, 1, 1)], dict)?, "record byte")?;
        let file = messages(&[(size, 1, 1), (32, 2, 2)], dict)?;
        let (report, sessions) =
            import_dataset(&[file.path().display().to_string()], Some("boundary"))?;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(sessions.len(), 3);
        assert_eq!(
            sessions[0].payloads[0].raw.as_ref().unwrap()["content"]
                .as_str()
                .unwrap()
                .len(),
            size
        );
        assert_eq!(sessions[2].events.len(), 2);
        Ok(())
    }

    #[test]
    fn parquet_sizing_matches_nested_json_with_escapes_nulls_and_binary() -> Result<()> {
        let file = Builder::new().suffix(".parquet").tempfile()?;
        let schema = parse_message_type(
            "message s {
            REQUIRED BINARY messages (UTF8);
            OPTIONAL GROUP attributes (MAP) {
                REPEATED GROUP key_value {
                    REQUIRED BINARY key (UTF8);
                    OPTIONAL BINARY value;
                }
            }
            OPTIONAL INT32 score;
        }",
        )?;
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_statistics_enabled(EnabledStatistics::None)
            .build();
        let mut writer = SerializedFileWriter::new(file.as_file(), schema.into(), props.into())?;
        let mut group = writer.next_row_group()?;
        let mut col = group.next_column()?.unwrap();
        let messages = ByteArray::from(r#"[{"content":"a\n\"b"}]"#);
        col.typed::<ByteArrayType>()
            .write_batch(&vec![messages; 3], None, None)?;
        col.close()?;
        let mut col = group.next_column()?.unwrap();
        col.typed::<ByteArrayType>().write_batch(
            &["abc", "\n\u{1f}"].map(ByteArray::from),
            Some(&[0, 1, 2, 2]),
            Some(&[0, 0, 0, 1]),
        )?;
        col.close()?;
        let mut col = group.next_column()?.unwrap();
        col.typed::<ByteArrayType>().write_batch(
            &[ByteArray::from(vec![0xff; 4])],
            Some(&[0, 1, 2, 3]),
            Some(&[0, 0, 0, 1]),
        )?;
        col.close()?;
        let mut col = group.next_column()?.unwrap();
        col.typed::<parquet::data_type::Int32Type>().write_batch(
            &[-1, 42],
            Some(&[1, 0, 1]),
            None,
        )?;
        col.close()?;
        group.close()?;
        writer.close()?;

        let reader = SerializedFileReader::new(file.reopen()?)?;
        let group = reader.get_row_group(0)?;
        let mut decoded = 0;
        let sizes = sizes(&*group, &mut decoded)?;
        let mut rows = reader.get_row_iter(None)?;
        for size in sizes {
            let expected = rows.next().unwrap()?.to_json_value();
            assert_eq!(
                size.bytes,
                serde_json::to_vec(&expected)?.len(),
                "{expected}"
            );
        }
        let (report, sessions) = import_dataset(&[file.path().display().to_string()], None)?;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(sessions.len(), 3);
        Ok(())
    }

    #[test]
    fn parquet_large_multi_record_page_and_cross_file_budget() -> Result<()> {
        let file = messages(&[(9 * MIB, 1, 2)], ParquetEncoding::PLAIN)?;
        let mut import = Import::default();
        let dataset = Dataset::new("multi");
        import_file(file.path(), &dataset, &mut import)?;
        assert_eq!(import.sessions.len(), 2);
        let file = messages(&[(1024, 1, 10)], ParquetEncoding::RLE_DICTIONARY)?;
        let total = (1024 + br#"{"messages":[{"content":""}]}"#.len()) * 10;
        let mut import = Import {
            decoded: MAX_DECODED_BYTES - total,
            ..Default::default()
        };
        import_file(file.path(), &dataset, &mut import)?;
        assert_eq!(import.decoded, MAX_DECODED_BYTES);
        let mut import = Import {
            decoded: MAX_DECODED_BYTES - total + 1,
            ..Default::default()
        };
        let error = import_file(file.path(), &dataset, &mut import).unwrap_err();
        assert!(error.is::<ImportLimit>());
        assert_eq!(import.records, 0);
        Ok(())
    }
}
