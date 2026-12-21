use crate::byte_source::BufferByteSource;
use crate::common::{
    AU_FORMAT_VERSION, MAX_METADATA_SIZE, Marker, SMALL_INT_NEGATIVE, SMALL_INT_POSITIVE,
};
use crate::error::ParseError;
use crate::handler::{RecordHandler, ValueHandler};

#[cfg(feature = "serde")]
mod de;
#[cfg(feature = "serde")]
pub(crate) use de::deserialize;
mod frame;
pub(crate) use frame::FrameState;

const MAX_DEPTH: usize = 2048;

fn expect(source: &mut BufferByteSource, expected: u8) -> Result<(), ParseError> {
    let c = source
        .next_byte()
        .ok_or_else(|| missing_expected(expected))?;
    if c != expected {
        return Err(bad_expected(c, expected, source));
    }
    Ok(())
}

fn read_backref(source: &mut BufferByteSource) -> Result<u32, ParseError> {
    let bytes = source.read_bytes(4)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn read_le_u64(source: &mut BufferByteSource) -> Result<u64, ParseError> {
    let bytes = source.read_bytes(8)?;
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

fn read_double(source: &mut BufferByteSource) -> Result<f64, ParseError> {
    let bytes = source.read_bytes(8)?;
    Ok(f64::from_le_bytes(bytes.try_into().unwrap()))
}

#[inline]
fn read_varint(source: &mut BufferByteSource) -> Result<u64, ParseError> {
    varint_prefix(source)?.ok_or_else(eof)
}

#[inline]
fn varint_prefix(source: &mut BufferByteSource) -> Result<Option<u64>, ParseError> {
    let mut shift = 0u32;
    let mut result: u64 = 0;
    loop {
        if shift >= 64 {
            return Err(bad_varint(source));
        }
        let Some(i) = source.next_byte() else {
            return Ok(None);
        };
        result |= ((i & 0x7f) as u64) << shift;
        shift += 7;
        if (i & 0x80) == 0 {
            break;
        }
    }
    Ok(Some(result))
}

fn parse_format_version(source: &mut BufferByteSource) -> Result<u64, ParseError> {
    let c = source.next_byte().ok_or_else(missing_version)?;
    version_prefix(source, c)?.ok_or_else(eof)
}

fn version_prefix(source: &mut BufferByteSource, c: u8) -> Result<Option<u64>, ParseError> {
    let version = if (c & !0x1f) == SMALL_INT_POSITIVE {
        (c & 0x1f) as u64
    } else if c == Marker::Varint as u8 {
        let Some(version) = varint_prefix(source)? else {
            return Ok(None);
        };
        version
    } else {
        return Err(expected_version(source));
    };

    if version != AU_FORMAT_VERSION as u64 {
        return Err(bad_version(version, source));
    }
    Ok(Some(version))
}

fn parse_string_data<H: ValueHandler>(
    source: &mut BufferByteSource,
    pos: usize,
    len: usize,
    handler: &mut H,
) -> Result<(), ParseError> {
    handler.on_string_start(pos, len);
    let data = source.read_bytes(len)?;
    handler.on_string_fragment(data);
    handler.on_string_end();
    Ok(())
}

fn small_dict_ref(tag: u8) -> Option<usize> {
    (tag & 0x80 != 0).then_some((tag & 0x7f) as usize)
}

fn inline_string_len(tag: u8) -> Option<usize> {
    (tag & !0x1f == 0x20).then_some((tag & 0x1f) as usize)
}

// Long strings and dictionary references both carry a varint operand.
fn read_string_operand(source: &mut BufferByteSource) -> Result<usize, ParseError> {
    Ok(read_varint(source)? as usize)
}

/// Parse the length of a full string from the tag byte already read.
fn parse_string_length(source: &mut BufferByteSource, tag: u8) -> Result<usize, ParseError> {
    string_prefix(source, tag)?.ok_or_else(eof)
}

fn string_prefix(source: &mut BufferByteSource, tag: u8) -> Result<Option<usize>, ParseError> {
    if let Some(len) = inline_string_len(tag) {
        Ok(Some(len))
    } else if tag == Marker::String as u8 {
        Ok(varint_prefix(source)?.map(|len| len as usize))
    } else {
        Err(bad_string(tag, source))
    }
}

fn parse_full_string_record(
    source: &mut BufferByteSource,
    handler: &mut impl RecordHandler,
) -> Result<(), ParseError> {
    let sov = source.pos();
    let c = source.next_byte().ok_or_else(missing_string)?;
    let len = parse_string_length(source, c)?;
    handler.on_string_start(sov, len);
    let data = source.read_bytes(len)?;
    handler.on_string_fragment(data);
    handler.on_string_end();
    Ok(())
}

/// Parse a single value from the source and dispatch to the handler
pub fn parse_value<H: ValueHandler>(
    source: &mut BufferByteSource,
    handler: &mut H,
    depth: usize,
) -> Result<(), ParseError> {
    if depth > MAX_DEPTH {
        return Err(too_deep(source));
    }

    let sov = source.pos();
    let c = source.next_byte().ok_or_else(missing_value)?;

    if let Some(idx) = small_dict_ref(c) {
        return handler.on_dict_ref(sov, idx);
    }

    let val = c & !0xe0;
    if c & SMALL_INT_NEGATIVE != 0 {
        if c & 0x20 != 0 {
            // Positive small int
            handler.on_uint(sov, val as u64);
        } else {
            // Negative small int
            handler.on_int(sov, -(val as i64));
        }
        return Ok(());
    }
    if let Some(len) = inline_string_len(c) {
        return parse_string_data(source, sov, len, handler);
    }

    match Marker::try_from(c) {
        Ok(Marker::True) => handler.on_bool(sov, true),
        Ok(Marker::False) => handler.on_bool(sov, false),
        Ok(Marker::Null) => handler.on_null(sov),
        Ok(Marker::Varint) => {
            let v = read_varint(source)?;
            handler.on_uint(sov, v);
        }
        Ok(Marker::NegVarint) => {
            let v = read_varint(source)?;
            let neg_int_limit: u64 = (i64::MAX as u64) + 1;
            if v > neg_int_limit {
                return Err(bad_signed(v));
            }
            handler.on_int(sov, -(v as i64));
        }
        Ok(Marker::PosInt64) => {
            let val = read_le_u64(source)?;
            handler.on_uint(sov, val);
        }
        Ok(Marker::NegInt64) => {
            let val = read_le_u64(source)?;
            let neg_int_limit: u64 = (i64::MAX as u64) + 1;
            if val > neg_int_limit {
                return Err(bad_signed(val));
            }
            // 0 should be encoded as PosInt64, so val >= 1 for NegInt64
            // Use wrapping arithmetic to handle i64::MIN correctly
            handler.on_int(sov, (val as i64).wrapping_neg());
        }
        Ok(Marker::Double) => {
            let v = read_double(source)?;
            handler.on_double(sov, v);
        }
        Ok(Marker::Timestamp) => {
            let v = read_le_u64(source)?;
            handler.on_time(sov, v);
        }
        Ok(Marker::DictRef) => handler.on_dict_ref(sov, read_string_operand(source)?)?,
        Ok(Marker::String) => {
            let len = read_string_operand(source)?;
            parse_string_data(source, sov, len, handler)?;
        }
        Ok(Marker::ArrayStart) => {
            handler.on_array_start();
            loop {
                match source.peek() {
                    Some(b) if b == Marker::ArrayEnd as u8 => break,
                    None => return Err(missing_array()),
                    _ => {}
                }
                parse_value(source, handler, depth + 1)?;
            }
            expect(source, Marker::ArrayEnd as u8)?;
            handler.on_array_end();
        }
        Ok(Marker::ObjectStart) => {
            handler.on_object_start();
            loop {
                match source.peek() {
                    Some(b) if b == Marker::ObjectEnd as u8 => break,
                    None => return Err(missing_object()),
                    _ => {}
                }
                parse_key(source, handler)?;
                parse_value(source, handler, depth + 1)?;
            }
            expect(source, Marker::ObjectEnd as u8)?;
            handler.on_object_end();
        }
        _ => return Err(bad_value(c)),
    }
    Ok(())
}

fn parse_key<H: ValueHandler>(
    source: &mut BufferByteSource,
    handler: &mut H,
) -> Result<(), ParseError> {
    let sov = source.pos();
    let c = source.next_byte().ok_or_else(missing_key)?;
    if let Some(idx) = small_dict_ref(c) {
        return handler.on_dict_ref(sov, idx);
    }
    if let Some(len) = inline_string_len(c) {
        return parse_string_data(source, sov, len, handler);
    }
    match Marker::try_from(c) {
        Ok(Marker::DictRef) => handler.on_dict_ref(sov, read_string_operand(source)?)?,
        Ok(Marker::String) => {
            let len = read_string_operand(source)?;
            parse_string_data(source, sov, len, handler)?;
        }
        _ => return Err(bad_key(c)),
    }
    Ok(())
}

fn term(source: &mut BufferByteSource) -> Result<(), ParseError> {
    expect(source, Marker::RecordEnd as u8)?;
    expect(source, b'\n')
}

/// Parse a full string from the source (used for header metadata and dict entries)
fn parse_full_string_to_string(
    source: &mut BufferByteSource,
    max_len: usize,
) -> Result<String, ParseError> {
    let c = source.next_byte().ok_or_else(missing_string)?;
    let len = parse_string_length(source, c)?;
    if len > max_len {
        return Err(long_string());
    }
    let data = source.read_bytes(len)?;
    Ok(String::from_utf8_lossy(data).into_owned())
}

fn value_payload_len(len: usize) -> Result<usize, ParseError> {
    len.checked_sub(2).ok_or_else(|| short_value(len))
}

/// Parse the body after the V tag. Callback handlers historically see the
/// terminator too; only bounded consumers should slice out the payload.
pub(crate) fn parse_value_record(
    source: &mut BufferByteSource,
    on_value: impl FnOnce(usize, usize, &mut BufferByteSource) -> Result<(), ParseError>,
) -> Result<bool, ParseError> {
    let backref = read_backref(source)?;
    let len = read_varint(source)? as usize;
    // `len` covers the value plus its 2-byte terminator (RecordEnd + '\n').
    let value_len = value_payload_len(len)?;
    let start_of_value = source.pos();
    on_value(backref as usize, value_len, source)?;
    term(source)?;
    if source.pos() - start_of_value != len {
        return Err(bad_handler());
    }
    Ok(true)
}

/// Parse a record from the source
pub fn parse_record<H: RecordHandler>(
    source: &mut BufferByteSource,
    handler: &mut H,
) -> Result<bool, ParseError> {
    let c = source.next_byte().ok_or_else(missing_record)?;
    handler.on_record_start(source.pos() - 1);

    match c {
        b'H' => {
            expect(source, b'A')?;
            expect(source, b'U')?;
            let version = parse_format_version(source)?;
            let metadata = parse_full_string_to_string(source, MAX_METADATA_SIZE)?;
            handler.on_header(version, &metadata);
            term(source)?;
            Ok(false)
        }
        b'C' => {
            parse_format_version(source)?;
            term(source)?;
            handler.on_dict_clear();
            Ok(false)
        }
        b'A' => {
            let backref = read_backref(source)?;
            handler
                .on_dict_add_start(backref as usize)
                .map_err(|e| bad_ref(e, source))?;
            loop {
                match source.peek() {
                    Some(b) if b == Marker::RecordEnd as u8 => break,
                    None => return Err(missing_add()),
                    _ => {}
                }
                parse_full_string_record(source, handler)?;
            }
            term(source)?;
            Ok(false)
        }
        b'V' => parse_value_record(source, |backref, len, source| {
            handler.on_value(backref, len, source)
        }),
        other => Err(bad_record(other)),
    }
}

/// Parse the full stream
pub fn parse_stream<H: RecordHandler>(
    source: &mut BufferByteSource,
    handler: &mut H,
    expect_header: bool,
) -> Result<(), ParseError> {
    if expect_header {
        check_header(source)?;
    }
    while source.peek().is_some() {
        parse_record(source, handler)?;
    }
    Ok(())
}

fn check_header(source: &mut BufferByteSource) -> Result<(), ParseError> {
    let not_au = || ParseError::new("This file doesn't appear to start with an au header record");

    // Empty input is not an error: there are simply no records to parse.
    if source.peek().is_none() {
        return Ok(());
    }

    // Verify the `HAU` magic explicitly. Whether the input is au at all and
    // whether we can decode its version are separate questions: a wrong magic
    // means "not au", but a correct magic with an unsupported version should be
    // reported as a version error, not misdiagnosed as non-au input. This
    // consumes the header record, so `parse_stream` continues from the first
    // dictionary/value record.
    if source.next_byte() != Some(b'H')
        || source.next_byte() != Some(b'A')
        || source.next_byte() != Some(b'U')
    {
        return Err(not_au());
    }

    // Magic matched: it's an au file. Surface version/metadata errors verbatim.
    parse_format_version(source)?;
    parse_full_string_to_string(source, MAX_METADATA_SIZE)?;
    term(source)?;
    Ok(())
}

#[cold]
fn bad_ref(e: ParseError, source: &BufferByteSource) -> ParseError {
    e.at(source.pos() - 4)
}

#[cold]
fn missing_expected(expected: u8) -> ParseError {
    ParseError::incomplete(format!("Unexpected EOF, expected 0x{expected:02x}"))
}

#[cold]
fn bad_expected(c: u8, expected: u8, source: &BufferByteSource) -> ParseError {
    ParseError::new(format!(
        "Unexpected character: 0x{c:02x}, expected 0x{expected:02x}"
    ))
    .at(source.pos() - 1)
}

#[cold]
fn eof() -> ParseError {
    ParseError::incomplete("Unexpected end of file")
}

#[cold]
fn bad_varint(source: &BufferByteSource) -> ParseError {
    ParseError::new("Bad varint encoding").at(source.pos() - 1)
}

#[cold]
fn missing_version() -> ParseError {
    ParseError::incomplete("Expected version number, got EOF")
}

#[cold]
fn expected_version(source: &BufferByteSource) -> ParseError {
    ParseError::new("Expected version number").at(source.pos() - 1)
}

#[cold]
fn bad_version(version: u64, source: &BufferByteSource) -> ParseError {
    ParseError::new(format!(
        "Bad format version: expected {AU_FORMAT_VERSION}, got {version}"
    ))
    .at(source.pos() - 1)
}

#[cold]
fn bad_string(tag: u8, source: &BufferByteSource) -> ParseError {
    ParseError::new(format!("Expected a string, got 0x{tag:02x}")).at(source.pos() - 1)
}

#[cold]
fn missing_string() -> ParseError {
    ParseError::incomplete("Expected a string, got EOF")
}

#[cold]
fn too_deep(source: &BufferByteSource) -> ParseError {
    ParseError::limit("File too deeply nested", source.pos())
}

#[cold]
fn missing_value() -> ParseError {
    ParseError::incomplete("Unexpected EOF at start of value")
}

#[cold]
fn bad_signed(v: u64) -> ParseError {
    ParseError::new(format!("Signed int overflows i64: (-){v} 0x{v:016x}"))
}

#[cold]
fn missing_array() -> ParseError {
    ParseError::incomplete("Unexpected EOF in array")
}

#[cold]
fn missing_object() -> ParseError {
    ParseError::incomplete("Unexpected EOF in object")
}

#[cold]
fn bad_value(c: u8) -> ParseError {
    ParseError::new(format!("Unexpected character at start of value: 0x{c:02x}"))
}

#[cold]
fn missing_key() -> ParseError {
    ParseError::incomplete("Unexpected EOF at start of key")
}

#[cold]
fn bad_key(c: u8) -> ParseError {
    ParseError::new(format!("Unexpected character at start of key: 0x{c:02x}"))
}

#[cold]
fn long_string() -> ParseError {
    ParseError::new("String too long")
}

#[cold]
fn short_value(len: usize) -> ParseError {
    ParseError::new(format!("Value record length too small: {len}"))
}

#[cold]
fn bad_handler() -> ParseError {
    ParseError::new("could be a parse error, or internal error: value handler didn't skip value!")
}

#[cold]
fn missing_record() -> ParseError {
    ParseError::incomplete("Unexpected EOF at start of record")
}

#[cold]
fn missing_add() -> ParseError {
    ParseError::incomplete("Unexpected EOF in dict add")
}

#[cold]
fn bad_record(other: u8) -> ParseError {
    ParseError::new(format!(
        "Unexpected character at start of record: 0x{other:02x}"
    ))
}
