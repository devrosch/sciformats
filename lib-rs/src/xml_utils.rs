// Copyright (c) 2025 Robert Schiwon
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of
// this software and associated documentation files (the "Software"), to deal in
// the Software without restriction, including without limitation the rights to
// use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
// FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
// COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
// IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
// CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use crate::{api::SeekBufRead, common::SfError};
use encoding_rs::{Decoder, DecoderResult, Encoding, UTF_8, UTF_16BE, UTF_16LE};
use quick_xml::{
    Reader,
    escape::{resolve_predefined_entity, unescape},
    events::{BytesStart, Event},
    name::QName,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    error::Error,
    io::{self, BufRead, Read, Seek, SeekFrom},
    rc::Rc,
    str, vec,
};

const XML_INPUT_CHUNK_SIZE: usize = 8 * 1024;

pub(super) type XmlReader = Reader<Box<dyn XmlInput>>;

pub(super) trait XmlInput: BufRead {
    fn decoded_position(&self) -> u64;
    fn raw_offset(&self, lazy_node: &str, decoded_offset: u64) -> io::Result<u64>;
    fn unconsume(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn read_raw_range(&mut self, start: u64, end: u64) -> io::Result<Vec<u8>>;
}

fn skip_lazy_content(input: &mut dyn XmlInput, lazy_node: &str) -> io::Result<u64> {
    // Lazy-loaded nodes must be leaves; this scanner handles text, comments, and CDATA only.
    loop {
        let (less_than, chunk_len) = {
            let chunk = input.fill_buf()?;
            if chunk.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("Unexpected end of XML inside {lazy_node:?}"),
                ));
            }
            (chunk.iter().position(|byte| *byte == b'<'), chunk.len())
        };

        let Some(less_than) = less_than else {
            input.consume(chunk_len);
            continue;
        };
        input.consume(less_than);

        let candidate_end_raw = input.raw_offset(lazy_node, input.decoded_position())?;
        if read_decoded_byte(input)? != b'<' {
            unreachable!();
        }
        match read_decoded_byte(input)? {
            b'/' => {
                let mut closing_tag = vec![b'<', b'/'];
                for expected in lazy_node.as_bytes() {
                    let byte = read_decoded_byte(input)?;
                    closing_tag.push(byte);
                    if byte != *expected {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("Unexpected end tag inside {lazy_node:?}"),
                        ));
                    }
                }
                loop {
                    let byte = read_decoded_byte(input)?;
                    closing_tag.push(byte);
                    match byte {
                        b'>' => {
                            input.unconsume(&closing_tag)?;
                            return Ok(candidate_end_raw);
                        }
                        byte if byte.is_ascii_whitespace() => (),
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("Malformed end tag for {lazy_node:?}"),
                            ));
                        }
                    }
                }
            }
            b'!' => match read_decoded_byte(input)? {
                b'-' => {
                    if read_decoded_byte(input)? != b'-' {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Malformed XML comment in lazy element",
                        ));
                    }
                    consume_until(input, b"-->")?;
                }
                b'[' => {
                    for expected in b"CDATA[" {
                        if read_decoded_byte(input)? != *expected {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Malformed CDATA section in lazy element",
                            ));
                        }
                    }
                    consume_until(input, b"]]>")?;
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Unsupported markup inside lazy XML element",
                    ));
                }
            },
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Unexpected markup inside lazy XML element",
                ));
            }
        }
    }
}

fn read_decoded_byte(input: &mut dyn XmlInput) -> io::Result<u8> {
    let byte = input.fill_buf()?.first().copied().ok_or_else(|| {
        io::Error::new(io::ErrorKind::UnexpectedEof, "Unexpected end of XML markup")
    })?;
    input.consume(1);
    Ok(byte)
}

fn consume_until(input: &mut dyn XmlInput, terminator: &[u8]) -> io::Result<()> {
    let mut prefix = vec![0; terminator.len()];
    // Build KMP prefix lengths to retain partial matches after a mismatch.
    for i in 1..terminator.len() {
        let mut matched = prefix[i - 1];
        while matched > 0 && terminator[i] != terminator[matched] {
            matched = prefix[matched - 1];
        }
        if terminator[i] == terminator[matched] {
            matched += 1;
        }
        prefix[i] = matched;
    }

    let mut matched = 0;
    loop {
        let (consumed, found, next_match) = {
            let chunk = input.fill_buf()?;
            if chunk.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Unexpected end of XML markup",
                ));
            }
            let mut next_match = matched;
            let mut found = None;
            for (index, byte) in chunk.iter().enumerate() {
                while next_match > 0 && *byte != terminator[next_match] {
                    next_match = prefix[next_match - 1];
                }
                if *byte == terminator[next_match] {
                    next_match += 1;
                }
                if next_match == terminator.len() {
                    found = Some(index + 1);
                    break;
                }
            }
            (found.unwrap_or(chunk.len()), found.is_some(), next_match)
        };
        input.consume(consumed);
        if found {
            return Ok(());
        }
        matched = next_match;
    }
}

pub(super) fn create_reader(
    mut input: Box<dyn SeekBufRead>,
    lazy_nodes: &[&str],
) -> Result<XmlReader, SfError> {
    let source_start = input.stream_position()?;
    let encoding = declared_encoding(input.as_mut())?;
    input.seek(SeekFrom::Start(source_start))?;
    let lazy_nodes = lazy_nodes.iter().map(|name| (*name).to_owned()).collect();

    let xml_input: Box<dyn XmlInput> = match encoding {
        Some((encoding, bom_len)) => Box::new(MappedXmlInput::new(
            input,
            source_start,
            encoding,
            bom_len,
            lazy_nodes,
        )?),
        None => Box::new(Utf8XmlInput {
            input,
            source_start,
            decoded_position: 0,
            pushback: Vec::new(),
            pushback_position: 0,
            lazy_nodes,
        }),
    };
    Ok(Reader::from_reader(xml_input))
}

fn declared_encoding(
    input: &mut dyn SeekBufRead,
) -> Result<Option<(&'static Encoding, u64)>, SfError> {
    let position = input.stream_position()?;
    let mut prefix = [0; 4];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        let read = input.read(&mut prefix[prefix_len..])?;
        if read == 0 {
            break;
        }
        prefix_len += read;
    }
    input.seek(SeekFrom::Start(position))?;

    let prefix = &prefix[..prefix_len];
    let detected = if prefix.starts_with(&[0xFE, 0xFF]) {
        Some((UTF_16BE, 2))
    } else if prefix.starts_with(&[0xFF, 0xFE]) {
        Some((UTF_16LE, 2))
    } else if prefix.starts_with(&[0x00, b'<', 0x00, b'?']) {
        Some((UTF_16BE, 0))
    } else if prefix.starts_with(&[b'<', 0x00, b'?', 0x00]) {
        Some((UTF_16LE, 0))
    } else {
        None
    };
    if detected.is_some() {
        return Ok(detected);
    }
    if prefix.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok(Some((UTF_8, 3)));
    }

    let label = {
        let mut reader = Reader::from_reader(&mut *input);
        let mut buf = Vec::new();
        match reader.read_event_into(&mut buf)? {
            Event::Decl(decl) => decl
                .encoding()
                .transpose()
                .map_err(|e| SfError::from_source(e, "Error reading XML encoding declaration."))?
                .map(|encoding| encoding.into_owned()),
            _ => None,
        }
    };

    Ok(label
        .as_deref()
        .and_then(|label| Encoding::for_label(label.as_bytes()))
        .filter(|encoding| *encoding != UTF_8)
        .map(|encoding| (encoding, 0)))
}

struct Utf8XmlInput {
    input: Box<dyn SeekBufRead>,
    source_start: u64,
    decoded_position: u64,
    pushback: Vec<u8>,
    pushback_position: usize,
    lazy_nodes: HashSet<String>,
}

impl Read for Utf8XmlInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let len = available.len().min(buf.len());
        buf[..len].copy_from_slice(&available[..len]);
        self.consume(len);
        Ok(len)
    }
}

impl BufRead for Utf8XmlInput {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pushback_position < self.pushback.len() {
            Ok(&self.pushback[self.pushback_position..])
        } else {
            self.input.fill_buf()
        }
    }

    fn consume(&mut self, amount: usize) {
        let pushback_remaining = self.pushback.len().saturating_sub(self.pushback_position);
        let pushback_consumed = amount.min(pushback_remaining);
        self.pushback_position += pushback_consumed;
        self.decoded_position = self
            .decoded_position
            .saturating_add(pushback_consumed as u64);
        if amount > pushback_consumed {
            let input_consumed = amount - pushback_consumed;
            self.input.consume(input_consumed);
            self.decoded_position = self.decoded_position.saturating_add(input_consumed as u64);
        }
    }
}

impl XmlInput for Utf8XmlInput {
    fn decoded_position(&self) -> u64 {
        self.decoded_position
    }

    fn raw_offset(&self, lazy_node: &str, decoded_offset: u64) -> io::Result<u64> {
        if !self.lazy_nodes.contains(lazy_node) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("XML element {lazy_node:?} was not registered for lazy loading"),
            ));
        }
        Ok(decoded_offset)
    }

    fn unconsume(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.decoded_position = self.decoded_position.saturating_sub(bytes.len() as u64);
        self.pushback.clear();
        self.pushback.extend_from_slice(bytes);
        self.pushback_position = 0;
        Ok(())
    }

    fn read_raw_range(&mut self, start: u64, end: u64) -> io::Result<Vec<u8>> {
        read_raw_range(&mut self.input, self.source_start, start, end, UTF_8)
    }
}

#[derive(Clone, Copy)]
struct OffsetSegment {
    decoded_start: u64,
    decoded_end: u64,
    raw_start: u64,
    raw_end: u64,
    linear: bool,
}

#[derive(Clone, Copy)]
enum Utf16Endianness {
    Little,
    Big,
}

struct MappedXmlInput {
    input: Box<dyn SeekBufRead>,
    source_start: u64,
    encoding: &'static Encoding,
    decoder: Decoder,
    utf16_endianness: Option<Utf16Endianness>,
    raw_position: u64,
    decoded_produced_position: u64,
    consumed_position: u64,
    sequence_raw_start: u64,
    out: Vec<u8>,
    out_position: usize,
    pushback: Vec<u8>,
    pushback_position: usize,
    segments: Vec<OffsetSegment>,
    eof: bool,
    lazy_nodes: HashSet<String>,
}

impl MappedXmlInput {
    fn new(
        mut input: Box<dyn SeekBufRead>,
        source_start: u64,
        encoding: &'static Encoding,
        bom_len: u64,
        lazy_nodes: HashSet<String>,
    ) -> io::Result<Self> {
        if bom_len > 0 {
            input.seek(SeekFrom::Start(source_start + bom_len))?;
        }
        Ok(Self {
            input,
            source_start,
            encoding,
            decoder: encoding.new_decoder_without_bom_handling(),
            utf16_endianness: if encoding == UTF_16LE {
                Some(Utf16Endianness::Little)
            } else if encoding == UTF_16BE {
                Some(Utf16Endianness::Big)
            } else {
                None
            },
            raw_position: bom_len,
            decoded_produced_position: 0,
            consumed_position: 0,
            sequence_raw_start: bom_len,
            out: Vec::with_capacity(32 * 1024),
            out_position: 0,
            pushback: Vec::new(),
            pushback_position: 0,
            segments: vec![OffsetSegment {
                decoded_start: 0,
                decoded_end: 0,
                raw_start: bom_len,
                raw_end: bom_len,
                linear: false,
            }],
            eof: false,
            lazy_nodes,
        })
    }

    fn decode_more(&mut self) -> io::Result<()> {
        self.out.clear();
        self.out_position = 0;
        self.segments.clear();
        self.segments.push(OffsetSegment {
            decoded_start: self.decoded_produced_position,
            decoded_end: self.decoded_produced_position,
            raw_start: self.raw_position,
            raw_end: self.raw_position,
            linear: false,
        });

        while self.out.is_empty() && !self.eof {
            let (raw, is_eof) = {
                let available = self.input.fill_buf()?;
                let len = available.len().min(XML_INPUT_CHUNK_SIZE);
                (available[..len].to_vec(), len == 0)
            };
            if is_eof {
                self.finish_decode()?;
                self.eof = true;
                break;
            }

            let raw_start = self.raw_position;
            self.decode_chunk(&raw)?;
            self.input.consume(raw.len());
            self.raw_position += raw.len() as u64;
            if self.out.is_empty() {
                self.replace_boundary(self.decoded_produced_position, self.raw_position);
            } else if raw_start + raw.len() as u64 != self.raw_position {
                unreachable!();
            }
        }
        Ok(())
    }

    fn decode_chunk(&mut self, raw: &[u8]) -> io::Result<()> {
        let mut index = 0;
        let mut pending_raw_start = self.sequence_raw_start;
        while index < raw.len() {
            if let Some(endianness) = self.utf16_endianness {
                if self.raw_position + index as u64 > pending_raw_start
                    && (self.raw_position + index as u64 - pending_raw_start) % 2 != 0
                {
                    self.decode_one_byte(
                        &raw[index..index + 1],
                        pending_raw_start,
                        self.raw_position + index as u64 + 1,
                    )?;
                    index += 1;
                    continue;
                }

                let run_start = index;
                while pending_raw_start == self.raw_position + index as u64
                    && index + 1 < raw.len()
                    && is_ascii_utf16_unit(&raw[index..index + 2], endianness)
                {
                    index += 2;
                }
                if index > run_start {
                    let raw_len = index - run_start;
                    let output_start = self.out.len();
                    for unit in raw[run_start..index].chunks_exact(2) {
                        self.out.push(match endianness {
                            Utf16Endianness::Little => unit[0],
                            Utf16Endianness::Big => unit[1],
                        });
                    }
                    self.push_segment(
                        self.out.len() - output_start,
                        raw_len,
                        pending_raw_start,
                        true,
                    );
                    pending_raw_start = self.raw_position + index as u64;
                    continue;
                }

                let unit_end = (index + 2).min(raw.len());
                let output_start = self.out.len();
                self.decode_one_byte(
                    &raw[index..unit_end],
                    pending_raw_start,
                    self.raw_position + unit_end as u64,
                )?;
                index = unit_end;
                if self.out.len() > output_start {
                    pending_raw_start = self.raw_position + index as u64;
                }
                continue;
            }

            if self.encoding.is_ascii_compatible()
                && self.encoding != encoding_rs::ISO_2022_JP
                && raw[index] < 0x80
                && pending_raw_start == self.raw_position + index as u64
            {
                let run_start = index;
                while index < raw.len() && raw[index] < 0x80 {
                    index += 1;
                }
                let len = index - run_start;
                self.out.extend_from_slice(&raw[run_start..index]);
                self.push_segment(len, len, self.raw_position + run_start as u64, true);
                pending_raw_start = self.raw_position + index as u64;
                continue;
            }

            let output_start = self.out.len();
            self.decode_one_byte(
                &raw[index..index + 1],
                pending_raw_start,
                self.raw_position + index as u64 + 1,
            )?;
            index += 1;
            if self.out.len() > output_start {
                pending_raw_start = self.raw_position + index as u64;
            }
        }
        self.sequence_raw_start = pending_raw_start;
        Ok(())
    }

    fn decode_one_byte(&mut self, raw: &[u8], raw_start: u64, raw_end: u64) -> io::Result<()> {
        let output_start = self.out.len();
        self.decode_bytes(raw)?;
        let decoded_len = self.out.len() - output_start;
        if decoded_len > 0 {
            self.push_segment(
                decoded_len,
                (raw_end - raw_start) as usize,
                raw_start,
                false,
            );
        } else {
            self.replace_boundary(self.decoded_produced_position, raw_end);
        }
        Ok(())
    }

    fn decode_bytes(&mut self, raw: &[u8]) -> io::Result<()> {
        let mut output = [0u8; 32];
        let (result, read, written) =
            self.decoder
                .decode_to_utf8_without_replacement(raw, &mut output, false);
        if read != raw.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid {} XML input", self.encoding.name()),
            ));
        }
        if matches!(
            result,
            DecoderResult::Malformed(_, _) | DecoderResult::OutputFull
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid {} XML input", self.encoding.name()),
            ));
        }
        self.out.extend_from_slice(&output[..written]);
        Ok(())
    }

    fn finish_decode(&mut self) -> io::Result<()> {
        let mut output = [0u8; 32];
        let (result, _, written) =
            self.decoder
                .decode_to_utf8_without_replacement(&[], &mut output, true);
        if result != DecoderResult::InputEmpty {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid {} XML input at end of file", self.encoding.name()),
            ));
        }
        self.out.extend_from_slice(&output[..written]);
        Ok(())
    }

    fn push_segment(&mut self, decoded_len: usize, raw_len: usize, raw_start: u64, linear: bool) {
        if decoded_len == 0 {
            return;
        }
        let decoded_start = self.decoded_produced_position;
        let decoded_end = decoded_start + decoded_len as u64;
        let raw_end = raw_start + raw_len as u64;
        self.segments.push(OffsetSegment {
            decoded_start,
            decoded_end,
            raw_start,
            raw_end,
            linear,
        });
        self.decoded_produced_position = decoded_end;
    }

    fn replace_boundary(&mut self, decoded: u64, raw: u64) {
        if let Some(last) = self.segments.last_mut() {
            if last.decoded_start == decoded && last.decoded_end == decoded {
                last.raw_start = raw;
                last.raw_end = raw;
                return;
            }
        }
        self.segments.push(OffsetSegment {
            decoded_start: decoded,
            decoded_end: decoded,
            raw_start: raw,
            raw_end: raw,
            linear: false,
        });
    }
}

fn is_ascii_utf16_unit(bytes: &[u8], endianness: Utf16Endianness) -> bool {
    match endianness {
        Utf16Endianness::Little => bytes[1] == 0 && bytes[0] < 0x80,
        Utf16Endianness::Big => bytes[0] == 0 && bytes[1] < 0x80,
    }
}

impl Read for MappedXmlInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let len = available.len().min(buf.len());
        buf[..len].copy_from_slice(&available[..len]);
        self.consume(len);
        Ok(len)
    }
}

impl BufRead for MappedXmlInput {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pushback_position < self.pushback.len() {
            return Ok(&self.pushback[self.pushback_position..]);
        }
        if self.out_position >= self.out.len() && !self.eof {
            self.decode_more()?;
        }
        Ok(&self.out[self.out_position..])
    }

    fn consume(&mut self, amount: usize) {
        let pushback_remaining = self.pushback.len().saturating_sub(self.pushback_position);
        let pushback_consumed = amount.min(pushback_remaining);
        self.pushback_position += pushback_consumed;
        self.consumed_position = self
            .consumed_position
            .saturating_add(pushback_consumed as u64);
        if amount > pushback_consumed {
            let output_consumed = amount - pushback_consumed;
            self.out_position = self
                .out_position
                .saturating_add(output_consumed)
                .min(self.out.len());
            self.consumed_position = self
                .consumed_position
                .saturating_add(output_consumed as u64);
        }
    }
}

impl XmlInput for MappedXmlInput {
    fn decoded_position(&self) -> u64 {
        self.consumed_position
    }

    fn raw_offset(&self, lazy_node: &str, decoded_offset: u64) -> io::Result<u64> {
        if !self.lazy_nodes.contains(lazy_node) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("XML element {lazy_node:?} was not registered for lazy loading"),
            ));
        }
        self.segments
            .iter()
            .rev()
            .find_map(|segment| {
                if decoded_offset == segment.decoded_start {
                    Some(segment.raw_start)
                } else if decoded_offset == segment.decoded_end {
                    Some(segment.raw_end)
                } else if segment.linear
                    && decoded_offset > segment.decoded_start
                    && decoded_offset < segment.decoded_end
                {
                    let decoded_len = segment.decoded_end - segment.decoded_start;
                    let raw_len = segment.raw_end - segment.raw_start;
                    let delta = decoded_offset - segment.decoded_start;
                    let scale = if raw_len == decoded_len {
                        Some(1)
                    } else if decoded_len.checked_mul(2) == Some(raw_len) {
                        Some(2)
                    } else {
                        None
                    };
                    scale
                        .and_then(|scale| delta.checked_mul(scale))
                        .map(|raw_delta| segment.raw_start + raw_delta)
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("No raw XML offset mapping for decoded byte {decoded_offset}"),
                )
            })
    }

    fn unconsume(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.consumed_position = self.consumed_position.saturating_sub(bytes.len() as u64);
        self.pushback.clear();
        self.pushback.extend_from_slice(bytes);
        self.pushback_position = 0;
        Ok(())
    }

    fn read_raw_range(&mut self, start: u64, end: u64) -> io::Result<Vec<u8>> {
        read_raw_range(
            &mut self.input,
            self.source_start,
            start,
            end,
            self.encoding,
        )
    }
}

fn read_raw_range(
    input: &mut dyn SeekBufRead,
    source_start: u64,
    start: u64,
    end: u64,
    encoding: &'static Encoding,
) -> io::Result<Vec<u8>> {
    if end < start {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XML raw range end precedes start",
        ));
    }
    let restore_position = input.stream_position()?;
    let source_offset = source_start
        .checked_add(start)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "XML source offset overflow"))?;
    input.seek(SeekFrom::Start(source_offset))?;
    let mut raw = vec![0; usize::try_from(end - start).map_err(io::Error::other)?];
    let result = input.read_exact(&mut raw);
    let restore_result = input.seek(SeekFrom::Start(restore_position));
    result?;
    restore_result?;
    encoding
        .decode_without_bom_handling_and_without_replacement(&raw)
        .map(|decoded| decoded.into_owned().into_bytes())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid {} XML data in lazy range", encoding.name()),
            )
        })
}

impl From<quick_xml::Error> for SfError {
    fn from(value: quick_xml::Error) -> Self {
        Self::from_source(value, "Structural error parsing XML.")
    }
}

impl From<quick_xml::encoding::EncodingError> for SfError {
    fn from(value: quick_xml::encoding::EncodingError) -> Self {
        Self::from_source(value, "Encoding error parsing XML.")
    }
}

pub(super) struct BufEvent<'buf> {
    pub event: Event<'buf>,
    pub buf: &'buf mut Vec<u8>,
}

impl<'buf> BufEvent<'buf> {
    pub fn new(event: Event<'buf>, buf: &'buf mut Vec<u8>) -> BufEvent<'buf> {
        Self { event, buf }
    }
}

type ElemConstructor<'f, 'buf, R, T, E> =
    &'f dyn Fn(BufEvent<'buf>, &mut Reader<R>) -> Result<(T, BufEvent<'buf>), E>;

type ElemConstructorRc<'f, 'buf, T, E> =
    &'f dyn Fn(BufEvent<'buf>, Rc<RefCell<XmlReader>>) -> Result<(T, BufEvent<'buf>), E>;

type ElemConstructorCore<'f, 'buf, Reader, T, E> =
    &'f mut dyn Fn(BufEvent<'buf>, &mut Reader) -> Result<(T, BufEvent<'buf>), E>;

pub(super) enum XmlTagStart<'buf> {
    Start(HashMap<QName<'buf>, std::borrow::Cow<'buf, str>>),
    Empty(HashMap<QName<'buf>, std::borrow::Cow<'buf, str>>),
}

impl XmlTagStart<'_> {
    pub fn get_req_attr(&self, name: &str) -> Result<String, SfError> {
        match self {
            Self::Start(attributes) | Self::Empty(attributes) => Ok(attributes
                .get(&QName(name))
                .ok_or(SfError::new(&format!("Missing attribute: {:?}", name)))?
                .clone()
                .into_owned()),
        }
    }

    pub fn parse_req_attr<T, E: Error + 'static>(
        &self,
        name: &str,
        parse_fn: &dyn Fn(&str) -> Result<T, E>,
        context: &str,
    ) -> Result<T, SfError> {
        let value = self.get_req_attr(name)?;
        Self::parse_attr_and_map_err(&value, name, parse_fn, context)
    }

    pub fn get_opt_attr(&self, name: &str) -> Option<String> {
        match self {
            Self::Start(attributes) | Self::Empty(attributes) => attributes
                .get(&QName(name))
                .map(|value| value.clone().into_owned()),
        }
    }
    pub fn parse_opt_attr<T, E: Error + 'static>(
        &self,
        name: &str,
        parse_fn: &dyn Fn(&str) -> Result<T, E>,
        context: &str,
    ) -> Result<Option<T>, SfError> {
        self.get_opt_attr(name)
            .map(|value| Self::parse_attr_and_map_err(&value, name, parse_fn, context))
            .transpose()
    }

    fn parse_attr_and_map_err<T, E: Error + 'static>(
        value: &str,
        name: &str,
        parse_fn: &dyn Fn(&str) -> Result<T, E>,
        context: &str,
    ) -> Result<T, SfError> {
        parse_fn(value).map_err(|e| {
            SfError::from_source(
                e,
                format!(
                    "Error parsing {}. Unexpected {} attribute: {}",
                    context, name, &value
                ),
            )
        })
    }
}

pub(super) fn skip_xml_decl<'buf, R: BufRead>(
    reader: &mut Reader<R>,
    buf: &'buf mut Vec<u8>,
) -> Result<BufEvent<'buf>, SfError> {
    let buf_event = skip_whitespace(reader, buf)?;
    match &buf_event.event {
        Event::Decl(_) => skip_whitespace(reader, buf_event.buf),
        _ => Ok(buf_event),
    }
}

pub(super) fn read_start_or_empty<'buf, R>(
    tag: &[u8],
    _reader: &Reader<R>,
    buf_event: &'buf BufEvent<'buf>,
) -> Result<XmlTagStart<'buf>, SfError> {
    match &buf_event.event {
        Event::Start(bytes) => {
            check_matches_tag_name(tag, bytes)?;
            Ok(XmlTagStart::Start(read_attributes(bytes)?))
        }
        Event::Empty(bytes) => {
            check_matches_tag_name(tag, bytes)?;
            Ok(XmlTagStart::Empty(read_attributes(bytes)?))
        }
        _ => Err(SfError::new(&format!(
            "Unexpected event instead of start of {}: {:?}",
            str::from_utf8(tag).unwrap_or_default(),
            buf_event.event
        )))?,
    }
}

pub(super) fn read_start<'buf, R>(
    tag: &[u8],
    reader: &Reader<R>,
    buf_event: &'buf BufEvent<'buf>,
) -> Result<XmlTagStart<'buf>, SfError> {
    match read_start_or_empty(tag, reader, buf_event) {
        Ok(XmlTagStart::Start(attr)) => Ok(XmlTagStart::Start(attr)),
        Ok(XmlTagStart::Empty(_)) => Err(SfError::new(&format!(
            "Empty XML tag instead of start tag found for: {}",
            str::from_utf8(tag).unwrap_or_default()
        ))),
        Err(e) => Err(e),
    }
}

pub(super) fn read_empty<'buf, R>(
    tag: &[u8],
    reader: &Reader<R>,
    buf_event: &'buf BufEvent<'buf>,
) -> Result<XmlTagStart<'buf>, SfError> {
    match read_start_or_empty(tag, reader, buf_event) {
        Ok(XmlTagStart::Start(_)) => Err(SfError::new(&format!(
            "Start XML tag instead of empty tag found for: {}",
            str::from_utf8(tag).unwrap_or_default()
        )))?,
        Ok(XmlTagStart::Empty(attr)) => Ok(XmlTagStart::Empty(attr)),
        Err(e) => Err(e),
    }
}

pub(super) fn read_next_event<'buf, R: BufRead>(
    reader: &mut Reader<R>,
    buf: &'buf mut Vec<u8>,
) -> Result<BufEvent<'buf>, SfError> {
    let raw_next = reader.read_event_into(buf)?;
    Ok(BufEvent::new(raw_next.into_owned(), buf))
}

pub(super) fn skip_whitespace<'buf, R: BufRead>(
    reader: &mut Reader<R>,
    buf: &'buf mut Vec<u8>,
) -> Result<BufEvent<'buf>, SfError> {
    let event = loop {
        match reader.read_event_into(buf)? {
            Event::Text(bytes) => {
                if !bytes.as_ref().trim().is_empty() {
                    break Event::Text(bytes);
                }
            }
            Event::Comment(_) => (),
            other_event => break other_event,
        }
    };
    Ok(BufEvent::new(event.into_owned(), buf))
}

pub(super) fn next_non_whitespace<'buf, R: BufRead>(
    next: BufEvent<'buf>,
    reader: &mut Reader<R>,
) -> Result<BufEvent<'buf>, SfError> {
    let is_ws = match &next.event {
        Event::Text(bytes) => bytes.as_ref().trim().is_empty(),
        Event::Comment(_) => true,
        _ => false,
    };

    match is_ws {
        true => skip_whitespace(reader, next.buf),
        false => Ok(next),
    }
}

pub(super) fn next_non_whitespace_rc(
    next: BufEvent<'_>,
    reader_ref: Rc<RefCell<XmlReader>>,
) -> Result<BufEvent<'_>, SfError> {
    let mut reader = reader_ref.borrow_mut();
    next_non_whitespace(next, &mut reader)
}

pub(super) fn read_value<'buf, R: BufRead>(
    reader: &mut Reader<R>,
    buf: &'buf mut Vec<u8>,
) -> Result<(String, BufEvent<'buf>), SfError> {
    let mut value = String::new();
    let next = loop {
        let event = match reader.read_event_into(buf)? {
            Event::Text(bytes) => {
                value.push_str(bytes.as_ref());
                None
            }
            Event::GeneralRef(bytes) => match bytes.resolve_char_ref()? {
                Some(ch) => {
                    value.push(ch);
                    None
                }
                None => {
                    let entity_name = bytes.as_ref();
                    let entity = resolve_predefined_entity(entity_name);
                    match entity {
                        Some(s) => {
                            value += s;
                            None
                        }
                        None => {
                            return Err(SfError::new(&format!(
                                "Could not resolve entity as char reference: {}",
                                entity_name
                            )));
                        }
                    }
                }
            },
            Event::CData(bytes) => {
                value.push_str(bytes.as_ref());
                None
            }
            Event::Comment(_) => None,
            any_other => Some(any_other),
        };

        if let Some(e) = event {
            break e;
        }
    };

    Ok((value, BufEvent::new(next.into_owned(), buf)))
}

pub(super) fn read_value_pos<'buf>(
    lazy_node: &str,
    reader: &mut XmlReader,
    buf: &'buf mut Vec<u8>,
) -> Result<(u64, u64, BufEvent<'buf>), SfError> {
    let decoded_start = reader.get_mut().decoded_position();
    let start_pos = reader
        .get_mut()
        .raw_offset(lazy_node, decoded_start)
        .map_err(|e| SfError::from_source(e, "Error mapping lazy XML element source range."))?;
    let end_pos = skip_lazy_content(reader.get_mut().as_mut(), lazy_node)
        .map_err(|e| SfError::from_source(e, "Error skipping lazy XML element content."))?;
    let next = reader.read_event_into(buf)?.into_owned();

    Ok((start_pos, end_pos, BufEvent::new(next, buf)))
}

pub(super) fn read_lazy_range(
    reader: &mut XmlReader,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, SfError> {
    reader
        .get_mut()
        .read_raw_range(start, end)
        .map_err(|e| SfError::from_source(e, "Error reading lazy XML source range."))
}

pub(super) fn consume_end<'buf, R: BufRead>(
    tag_name: &[u8],
    reader: &mut Reader<R>,
    next: BufEvent<'buf>,
) -> Result<BufEvent<'buf>, SfError> {
    let next = next_non_whitespace(next, reader)?;
    match &next.event {
        Event::End(bytes) => {
            if bytes.name().as_ref().as_bytes() == tag_name {
                let next_raw = reader.read_event_into(next.buf)?.into_owned();
                Ok(BufEvent::new(next_raw, next.buf))
            } else {
                Err(SfError::new(&format!(
                    "Unexpected end tag for \"{}\": {}",
                    str::from_utf8(tag_name).unwrap_or_default(),
                    bytes.name().as_ref(),
                )))?
            }
        }
        e => Err(SfError::new(&format!(
            "Unexpected event instead of end tag for \"{}\": {:?}",
            str::from_utf8(tag_name).unwrap_or_default(),
            e
        )))?,
    }
}

pub(super) fn consume_end_rc<'buf>(
    tag_name: &[u8],
    reader_ref: Rc<RefCell<XmlReader>>,
    next: BufEvent<'buf>,
) -> Result<BufEvent<'buf>, SfError> {
    let mut reader = reader_ref.borrow_mut();
    consume_end(tag_name, &mut reader, next)
}

#[allow(dead_code)]
pub(super) fn read_req_elem<'buf, R: BufRead, T, E: Error + From<SfError>>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    reader: &mut Reader<R>,
    constructor: ElemConstructor<'_, 'buf, R, T, E>,
) -> Result<(T, BufEvent<'buf>), E> {
    let next = next_non_whitespace(next, reader)?;
    read_req_elem_core(tag_name, next, &mut |e| constructor(e, reader))
}

pub(super) fn read_req_elem_rc<'buf, T, E: Error + From<SfError>>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    reader_ref: Rc<RefCell<XmlReader>>,
    constructor: ElemConstructorRc<'_, 'buf, T, E>,
) -> Result<(T, BufEvent<'buf>), E> {
    let next = next_non_whitespace_rc(next, Rc::clone(&reader_ref))?;
    read_req_elem_core(tag_name, next, &mut |e| {
        constructor(e, Rc::clone(&reader_ref))
    })
}

pub(super) fn read_opt_elem<'buf, R: BufRead, T, E: Error + From<SfError>>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    mut reader: &mut Reader<R>,
    constructor: ElemConstructor<'_, 'buf, R, T, E>,
) -> Result<(Option<T>, BufEvent<'buf>), E> {
    read_opt_elem_core(
        tag_name,
        next,
        &mut reader,
        &mut |e, r| next_non_whitespace(e, r).map_err(|e| e.into()),
        &mut |e, r| constructor(e, r),
    )
}

pub(super) fn read_opt_elem_rc<'buf, T, E: Error + From<SfError>>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    mut reader_ref: Rc<RefCell<XmlReader>>,
    constructor: ElemConstructorRc<'_, 'buf, T, E>,
) -> Result<(Option<T>, BufEvent<'buf>), E> {
    read_opt_elem_core(
        tag_name,
        next,
        &mut reader_ref,
        &mut |e, r| next_non_whitespace_rc(e, Rc::clone(r)).map_err(|e| e.into()),
        &mut |e, r| constructor(e, Rc::clone(r)),
    )
}

pub(super) fn read_sequence<'buf, R: BufRead, T, E: Error + From<SfError>>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    mut reader: &mut Reader<R>,
    constructor: ElemConstructor<'_, 'buf, R, T, E>,
) -> Result<(Vec<T>, BufEvent<'buf>), E> {
    read_sequence_core(
        tag_name,
        next,
        &mut reader,
        &mut |e, r| next_non_whitespace(e, r).map_err(|e| e.into()),
        &mut |e, r| constructor(e, r),
    )
}

pub(super) fn read_sequence_rc<'buf, T, E: Error + From<SfError>>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    mut reader_ref: Rc<RefCell<XmlReader>>,
    constructor: ElemConstructorRc<'_, 'buf, T, E>,
) -> Result<(Vec<T>, BufEvent<'buf>), E> {
    read_sequence_core(
        tag_name,
        next,
        &mut reader_ref,
        &mut |e, r| next_non_whitespace_rc(e, Rc::clone(r)).map_err(|e| e.into()),
        &mut |e, r| constructor(e, Rc::clone(r)),
    )
}

pub(super) fn read_req_elem_value<'buf, R: BufRead>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    reader: &mut Reader<R>,
) -> Result<(String, BufEvent<'buf>), SfError> {
    let next = next_non_whitespace(next, reader)?;
    read_start(tag_name, reader, &next)?;
    let (value, next) = read_value(reader, next.buf)?;
    let next = consume_end(tag_name, reader, next)?;

    Ok((value, next))
}

pub(super) fn read_req_elem_value_f64<'buf, R: BufRead>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    reader: &mut Reader<R>,
) -> Result<(f64, BufEvent<'buf>), SfError> {
    let (value, next) = read_req_elem_value(tag_name, next, reader)?;
    let value_f64 = value.parse::<f64>().map_err(|e| {
        let tag = String::from_utf8_lossy(tag_name);
        SfError::from_source(e, format!("Illegal value for {}: {}", tag, value))
    })?;

    Ok((value_f64, next))
}

// -------------------------------------------------------------
// private
// -------------------------------------------------------------

fn check_matches_tag_name(tag: &[u8], bytes_start: &BytesStart<'_>) -> Result<(), SfError> {
    if bytes_start.name().as_ref().as_bytes() != tag {
        Err(SfError::new(&format!(
            "Unexpected tag instead of \"{}\": {:?}",
            str::from_utf8(tag).unwrap_or_default(),
            bytes_start.name().as_ref()
        )))
    } else {
        Ok(())
    }
}

fn read_attributes<'buf>(
    bytes_start: &'buf BytesStart<'buf>,
) -> Result<HashMap<QName<'buf>, std::borrow::Cow<'buf, str>>, SfError> {
    bytes_start
        .attributes()
        .map(|attribute| {
            let attr =
                attribute.map_err(|e| SfError::from_source(e, "Error parsing XML attribute."))?;
            let value = unescape(attr.value.as_ref())
                .map_err(|e| SfError::from_source(e, "Error decoding XML attribute value."))?
                .into_owned();
            Ok((attr.key, std::borrow::Cow::Owned(value)))
        })
        .collect()
}

fn read_req_elem_core<'buf, T, E: Error + From<SfError>>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    wrapped_constructor: &mut dyn FnMut(BufEvent<'buf>) -> Result<(T, BufEvent<'buf>), E>,
) -> Result<(T, BufEvent<'buf>), E> {
    match &next.event {
        Event::Start(bytes) => {
            if bytes.name().as_ref().as_bytes() == tag_name {
                wrapped_constructor(next)
            } else {
                Err(SfError::new(&format!(
                    "Unexpected start tag: {:?}",
                    bytes.name().as_ref()
                )))?
            }
        }
        e => Err(SfError::new(&format!(
            "Unexpected event instead of start tag: {:?}",
            &e
        )))?,
    }
}

fn read_opt_elem_core<'buf, T, Reader, E: Error>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    reader: &mut Reader,
    next_non_ws: &mut dyn Fn(BufEvent<'buf>, &mut Reader) -> Result<BufEvent<'buf>, E>,
    wrapped_constructor: ElemConstructorCore<'_, 'buf, Reader, T, E>,
) -> Result<(Option<T>, BufEvent<'buf>), E> {
    let next = next_non_ws(next, reader)?;
    match &next.event {
        Event::Start(bytes) => {
            if bytes.name().as_ref().as_bytes() == tag_name {
                let (elem, next) = wrapped_constructor(next, reader)?;
                Ok((Some(elem), next))
            } else {
                Ok((None, next))
            }
        }
        _ => Ok((None, next)),
    }
}

fn read_sequence_core<'buf, T, Reader, E: Error>(
    tag_name: &[u8],
    next: BufEvent<'buf>,
    reader: &mut Reader,
    next_non_ws: &mut dyn Fn(BufEvent<'buf>, &mut Reader) -> Result<BufEvent<'buf>, E>,
    wrapped_constructor: ElemConstructorCore<'_, 'buf, Reader, T, E>,
) -> Result<(Vec<T>, BufEvent<'buf>), E> {
    let mut next = next_non_ws(next, reader)?;
    let mut ret = vec![];
    loop {
        match &next.event {
            Event::Start(bytes) | Event::Empty(bytes) => {
                if bytes.name().as_ref().as_bytes() == tag_name {
                    let res = wrapped_constructor(next, reader)?;
                    ret.push(res.0);
                    next = next_non_ws(res.1, reader)?;
                } else {
                    return Ok((ret, next));
                }
            }
            _ => return Ok((ret, next)),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::api::SeekBufRead;
    use quick_xml::Reader;
    use std::io::{BufReader, Cursor};

    use crate::xml_utils::{
        XML_INPUT_CHUNK_SIZE, consume_end, create_reader, read_next_event, read_value,
        read_value_pos,
    };

    #[test]
    fn read_value_with_comment() {
        let input = "<sometag>some<!--comment-->text</sometag>";
        let mut reader = Reader::from_str(input);
        let mut buf = Vec::new();

        let _event = read_next_event(&mut reader, &mut buf).unwrap();
        let (value, _next) = read_value(&mut reader, &mut buf).unwrap();

        assert_eq!("sometext", value);
    }

    #[test]
    fn read_value_with_char_entities() {
        let input = "<sometag>some&lt;&amp;text&#x30;&gt;</sometag>";
        let mut reader = Reader::from_str(input);
        let mut buf = Vec::new();

        let _event = read_next_event(&mut reader, &mut buf).unwrap();
        let (value, _next) = read_value(&mut reader, &mut buf).unwrap();

        assert_eq!("some<&text0>", value);
    }

    #[test]
    fn read_value_with_cdata() {
        let input = "<sometag>some<![CDATA[<&text;&amp;text&#x30;>]]></sometag>";
        let mut reader = Reader::from_str(input);
        let mut buf = Vec::new();

        let _event = read_next_event(&mut reader, &mut buf).unwrap();
        let (value, _next) = read_value(&mut reader, &mut buf).unwrap();

        assert_eq!("some<&text;&amp;text&#x30;>", value);
    }

    #[test]
    fn skips_large_lazy_text_without_buffering_the_event() {
        let text = "A".repeat(4 * 1024 * 1024);
        let xml = format!("<values>{text}</values>");
        let input: Box<dyn SeekBufRead> = Box::new(Cursor::new(xml.into_bytes()));
        let mut reader = create_reader(input, &["values"]).unwrap();
        let mut buf = Vec::new();
        let start = read_next_event(&mut reader, &mut buf).unwrap();

        let (start_pos, end_pos, next) = read_value_pos("values", &mut reader, start.buf).unwrap();
        assert_eq!(text.len() as u64, end_pos - start_pos);
        assert!(next.buf.capacity() < 64 * 1024);

        let next = consume_end(b"values", &mut reader, next).unwrap();
        assert!(matches!(next.event, quick_xml::events::Event::Eof));
    }

    #[test]
    fn maps_lazy_end_range_when_closing_tag_crosses_decoder_chunks() {
        let declaration = "<?xml version=\"1.0\" encoding=\"windows-1252\"?>";
        let start_tag = "<values>";
        let closing_start = XML_INPUT_CHUNK_SIZE - 4;
        let text_len = closing_start - declaration.len() - start_tag.len();
        let xml = format!(
            "{declaration}{start_tag}{}{closing_tag}",
            "A".repeat(text_len),
            closing_tag = "</values>"
        );
        let input: Box<dyn SeekBufRead> = Box::new(BufReader::with_capacity(
            XML_INPUT_CHUNK_SIZE,
            Cursor::new(xml.into_bytes()),
        ));
        let mut reader = create_reader(input, &["values"]).unwrap();
        let mut buf = Vec::new();
        let _declaration = read_next_event(&mut reader, &mut buf).unwrap();
        let start = read_next_event(&mut reader, &mut buf).unwrap();

        let (start_pos, end_pos, next) = read_value_pos("values", &mut reader, start.buf).unwrap();
        assert_eq!(closing_start as u64, end_pos);
        assert_eq!(text_len as u64, end_pos - start_pos);
        let next = consume_end(b"values", &mut reader, next).unwrap();
        assert!(matches!(next.event, quick_xml::events::Event::Eof));
    }
}
