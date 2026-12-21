/*
 * Copyright 2009 The Closure Compiler Authors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/AbstractCommandLineRunner.java.

use closure_rhino::{java_lang::charset::Charset, js_string::JsString};
use std::io::{self, Write};
// port: StreamEncoder#implWrite / CharsetEncoder#encode (the six shared Charset variants)
pub fn encode(value: &JsString, charset: Charset, emit_bom: bool) -> Vec<u8> {
    encode_units(value.as_units(), charset, emit_bom)
}
/// Rust-only: `encode` of code units, with a fast path for ASCII in UTF-8 (performance divergence).
fn encode_units(units: &[u16], charset: Charset, emit_bom: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    if charset == Charset::UTF_16 && emit_bom && !units.is_empty() {
        out.extend([0xfe, 0xff]);
    }
    let mut units = units;
    if charset == Charset::UTF_8 {
        let ascii = units.iter().position(|u| *u >= 0x80).unwrap_or(units.len());
        out.extend(units[..ascii].iter().map(|u| *u as u8));
        units = &units[ascii..];
    }
    for c in char::decode_utf16(units.iter().copied()) {
        match charset {
            Charset::UTF_8 => match c {
                Ok(c) => {
                    let mut bytes = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut bytes).as_bytes());
                }
                Err(_) => out.push(b'?'),
            },
            Charset::US_ASCII | Charset::ISO_8859_1 => {
                let max = if charset == Charset::US_ASCII {
                    127
                } else {
                    255
                };
                out.push(
                    c.ok()
                        .filter(|c| *c as u32 <= max)
                        .map_or(b'?', |c| c as u8),
                );
            }
            Charset::UTF_16 | Charset::UTF_16BE | Charset::UTF_16LE => {
                let mut chars = [0u16; 2];
                for &unit in c.unwrap_or('\u{fffd}').encode_utf16(&mut chars).iter() {
                    out.extend(if charset == Charset::UTF_16LE {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    });
                }
            }
        }
    }
    out
}
pub struct EncodedWriter<'a> {
    stream: Box<dyn Write + 'a>,
    charset: Charset,
    pending: Vec<u8>,
    pending_chars: Vec<u16>,
    emit_bom: bool,
    print_stream: Option<PrintStream>,
    closed: bool,
}
/// Java Appendable accepts UTF-16 text before a Writer applies its charset.
pub trait JavaAppendable: Write {
    fn append(&mut self, value: &JsString) -> io::Result<()>;
    /// Rust-only (performance divergence): writes valid UTF-8 text without buffering the entire
    /// output into an intermediate string or re-validating UTF-8 on flush.
    fn write_utf8_str(&mut self, value: &str) -> io::Result<()> {
        self.write_all(value.as_bytes())
    }
    /// Rust-only (performance divergence): writes code units already known to fit in Latin-1
    /// (`0x00..=0xFF`, e.g. `HeldCode::Narrow`) without expanding them to a UTF-16 `JsString`.
    fn append_latin1(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.append(&JsString::from_latin1(bytes))
    }
}
impl<T: JavaAppendable + ?Sized> JavaAppendable for Box<T> {
    fn append(&mut self, value: &JsString) -> io::Result<()> {
        (**self).append(value)
    }
    fn write_utf8_str(&mut self, value: &str) -> io::Result<()> {
        (**self).write_utf8_str(value)
    }
    fn append_latin1(&mut self, bytes: &[u8]) -> io::Result<()> {
        (**self).append_latin1(bytes)
    }
}
impl JavaAppendable for Vec<u8> {
    fn append(&mut self, value: &JsString) -> io::Result<()> {
        self.write_all(&encode(value, Charset::UTF_8, false))
    }
}
impl JavaAppendable for io::Cursor<Vec<u8>> {
    fn append(&mut self, value: &JsString) -> io::Result<()> {
        self.write_all(&encode(value, Charset::UTF_8, false))
    }
}
#[derive(Default)]
pub struct StringBuilder {
    units: Vec<u16>,
}
impl StringBuilder {
    pub fn into_js_string(self) -> JsString {
        JsString::from_units(self.units)
    }
}
impl JavaAppendable for StringBuilder {
    // port: StringBuilder#append
    fn append(&mut self, value: &JsString) -> io::Result<()> {
        self.units.extend_from_slice(value.as_units());
        Ok(())
    }
}
impl Write for StringBuilder {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.units
            .extend(String::from_utf8_lossy(bytes).encode_utf16());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub trait OutputWriter: JavaAppendable {
    fn close(&mut self) -> io::Result<()>;
}
impl OutputWriter for io::Cursor<Vec<u8>> {
    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl<'a> EncodedWriter<'a> {
    // port: AbstractCommandLineRunner#createWriter
    pub fn new(stream: Box<dyn Write + 'a>, charset: Charset) -> Self {
        Self {
            stream,
            charset,
            pending: Vec::new(),
            pending_chars: Vec::new(),
            emit_bom: true,
            print_stream: None,
            closed: false,
        }
    }
    pub fn for_print_stream(stream: PrintStream, charset: Charset) -> Self {
        let mut writer = Self::new(Box::new(stream.clone()), charset);
        writer.print_stream = Some(stream);
        writer
    }
}
impl JavaAppendable for EncodedWriter<'_> {
    // port: BufferedWriter#append
    fn append(&mut self, value: &JsString) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::other("Stream closed"));
        }
        if !self.pending.is_empty() {
            self.pending_chars
                .extend(String::from_utf8_lossy(&self.pending).encode_utf16());
            self.pending.clear();
        }
        let units = value.as_units();
        // Rust-only (performance divergence): flush large UTF-16 outputs in bounded chunks so
        // multi-megabyte JS outputs do not double-buffer the full file in `pending_chars`.
        if self.pending_chars.is_empty() && units.len() >= 65_536 {
            let mut offset = 0;
            while offset < units.len() {
                let mut end = (offset + 65_536).min(units.len());
                if end < units.len() && (0xd800..=0xdbff).contains(&units[end - 1]) {
                    end += 1;
                }
                self.stream.write_all(&encode_units(
                    &units[offset..end],
                    self.charset,
                    self.emit_bom,
                ))?;
                self.emit_bom = false;
                offset = end;
            }
            return Ok(());
        }
        self.pending_chars.extend_from_slice(units);
        if self.pending_chars.len() >= 65_536
            && self
                .pending_chars
                .last()
                .copied()
                .is_none_or(|u| !(0xd800..=0xdbff).contains(&u))
        {
            self.stream.write_all(&encode_units(
                &self.pending_chars,
                self.charset,
                self.emit_bom,
            ))?;
            self.pending_chars.clear();
            self.emit_bom = false;
        }
        Ok(())
    }

    fn write_utf8_str(&mut self, value: &str) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::other("Stream closed"));
        }
        if self.charset == Charset::UTF_8 && self.pending_chars.is_empty() {
            if !self.pending.is_empty() {
                let text = String::from_utf8_lossy(&self.pending);
                self.stream.write_all(text.as_bytes())?;
                self.pending.clear();
            }
            if !value.is_empty() {
                self.stream.write_all(value.as_bytes())?;
                self.emit_bom = false;
            }
            return Ok(());
        }
        self.write_all(value.as_bytes())
    }

    fn append_latin1(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::other("Stream closed"));
        }
        if !self.pending.is_empty() {
            self.pending_chars
                .extend(String::from_utf8_lossy(&self.pending).encode_utf16());
            self.pending.clear();
        }
        if !self.pending_chars.is_empty() {
            // A Latin-1 code unit (0x00..=0xFF) is never a low surrogate, so flushing any prior
            // buffered UTF-16 units produces identical bytes to concatenating them first.
            self.stream.write_all(&encode_units(
                &self.pending_chars,
                self.charset,
                self.emit_bom,
            ))?;
            self.pending_chars.clear();
            self.emit_bom = false;
        }
        if bytes.is_empty() {
            return Ok(());
        }
        match self.charset {
            Charset::ISO_8859_1 => {
                self.stream.write_all(bytes)?;
            }
            Charset::UTF_8 => {
                let ascii = bytes.iter().position(|&b| b >= 0x80).unwrap_or(bytes.len());
                if ascii > 0 {
                    self.stream.write_all(&bytes[..ascii])?;
                }
                if ascii < bytes.len() {
                    let mut buf = Vec::with_capacity(65_536);
                    for chunk in bytes[ascii..].chunks(32_768) {
                        buf.clear();
                        for &b in chunk {
                            if b < 0x80 {
                                buf.push(b);
                            } else {
                                buf.push(0xc0 | (b >> 6));
                                buf.push(0x80 | (b & 0x3f));
                            }
                        }
                        self.stream.write_all(&buf)?;
                    }
                }
            }
            Charset::US_ASCII => {
                let ascii = bytes.iter().position(|&b| b >= 0x80).unwrap_or(bytes.len());
                if ascii > 0 {
                    self.stream.write_all(&bytes[..ascii])?;
                }
                if ascii < bytes.len() {
                    let mut buf = Vec::with_capacity(65_536);
                    for chunk in bytes[ascii..].chunks(65_536) {
                        buf.clear();
                        buf.extend(chunk.iter().map(|&b| if b < 0x80 { b } else { b'?' }));
                        self.stream.write_all(&buf)?;
                    }
                }
            }
            Charset::UTF_16 | Charset::UTF_16BE | Charset::UTF_16LE => {
                let mut buf = Vec::with_capacity(65_536);
                let mut emit_bom = self.charset == Charset::UTF_16 && self.emit_bom;
                for chunk in bytes.chunks(32_768) {
                    buf.clear();
                    if emit_bom {
                        buf.extend([0xfe, 0xff]);
                        emit_bom = false;
                    }
                    if self.charset == Charset::UTF_16LE {
                        for &b in chunk {
                            buf.extend([b, 0]);
                        }
                    } else {
                        for &b in chunk {
                            buf.extend([0, b]);
                        }
                    }
                    self.stream.write_all(&buf)?;
                }
            }
        }
        self.emit_bom = false;
        Ok(())
    }
}

/// Rust-only (performance divergence): streams `fmt::Write` output (such as V3 source maps) into an
/// `OutputWriter` in 64 KiB chunks instead of materializing an entire multi-megabyte `String`.
pub struct StreamingFmtWriter<'a, W: JavaAppendable + ?Sized> {
    out: &'a mut W,
    buf: String,
    io_err: Option<io::Error>,
}

impl<'a, W: JavaAppendable + ?Sized> StreamingFmtWriter<'a, W> {
    const CHUNK_BYTES: usize = 256 * 1024;

    pub fn new(out: &'a mut W) -> Self {
        Self {
            out,
            buf: String::with_capacity(Self::CHUNK_BYTES),
            io_err: None,
        }
    }

    fn flush_buf(&mut self) -> std::fmt::Result {
        if self.buf.is_empty() {
            return Ok(());
        }
        match self.out.write_utf8_str(&self.buf) {
            Ok(()) => {
                self.buf.clear();
                Ok(())
            }
            Err(err) => {
                self.io_err = Some(err);
                Err(std::fmt::Error)
            }
        }
    }

    pub fn finish(mut self) -> io::Result<()> {
        if let Some(err) = self.io_err.take() {
            return Err(err);
        }
        if !self.buf.is_empty() {
            self.out.write_utf8_str(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

impl<W: JavaAppendable + ?Sized> std::fmt::Write for StreamingFmtWriter<'_, W> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if s.len() >= Self::CHUNK_BYTES {
            self.flush_buf()?;
            match self.out.write_utf8_str(s) {
                Ok(()) => Ok(()),
                Err(err) => {
                    self.io_err = Some(err);
                    Err(std::fmt::Error)
                }
            }
        } else {
            if self.buf.len() + s.len() > Self::CHUNK_BYTES {
                self.flush_buf()?;
            }
            self.buf.push_str(s);
            Ok(())
        }
    }
}
impl OutputWriter for EncodedWriter<'_> {
    // port: BufferedWriter#close / OutputStreamWriter#close
    fn close(&mut self) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        let result = self.flush();
        self.closed = true;
        if let Some(stream) = &mut self.print_stream {
            stream.close();
        }
        result
    }
}
impl Write for EncodedWriter<'_> {
    // port: BufferedWriter#write
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.closed {
            return Err(io::Error::other("Stream closed"));
        }
        self.pending.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    // port: BufferedWriter#flush / OutputStreamWriter#flush
    fn flush(&mut self) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::other("Stream closed"));
        }
        // Rust-only fast path (performance divergence): bytes written as UTF-8 reach a UTF-8 stream
        // unchanged (after the replacement of malformed input that the UTF-16 round trip makes).
        if self.charset == Charset::UTF_8 && self.pending_chars.is_empty() {
            if !self.pending.is_empty() {
                let text = String::from_utf8_lossy(&self.pending);
                self.stream.write_all(text.as_bytes())?;
                self.pending.clear();
                self.emit_bom = false;
            }
            return self.stream.flush();
        }
        self.pending_chars
            .extend(String::from_utf8_lossy(&self.pending).encode_utf16());
        self.pending.clear();
        if !self.pending_chars.is_empty() {
            self.stream.write_all(&encode_units(
                &self.pending_chars,
                self.charset,
                self.emit_bom,
            ))?;
            self.pending_chars.clear();
            self.emit_bom = false;
        }
        self.stream.flush()
    }
}

/// Connects the compiler's Send writer to the runner's injectable stream.
/// The runner drains these ordered bytes after reports and when doRun returns or unwinds.
pub struct StreamProxy(pub std::sync::mpsc::Sender<Vec<u8>>);
impl std::io::Write for StreamProxy {
    // port: PrintStream#write(byte[], int, int)
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(bytes.to_vec());
        Ok(bytes.len())
    }
    // port: PrintStream#flush
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// The OS reason is Java's strerror text; Rust adds an os-error suffix.
pub fn error_message(error: &std::io::Error) -> String {
    let text = error.to_string();
    text.split(" (os error ").next().unwrap().to_owned()
}
pub fn file_not_found(
    error: std::io::Error,
    path: &str,
    output: bool,
    string_constructor: bool,
) -> crate::abstract_command_line_runner::RunnerException {
    use crate::abstract_command_line_runner::RunnerException;
    let mut frames = if output {
        vec![
            "java.base/java.io.FileOutputStream.open0(Native Method)",
            "java.base/java.io.FileOutputStream.open(FileOutputStream.java:289)",
            "java.base/java.io.FileOutputStream.<init>(FileOutputStream.java:230)",
        ]
    } else {
        vec![
            "java.base/java.io.FileInputStream.open0(Native Method)",
            "java.base/java.io.FileInputStream.open(FileInputStream.java:213)",
            "java.base/java.io.FileInputStream.<init>(FileInputStream.java:152)",
        ]
    };
    if string_constructor {
        frames.push(if output {
            "java.base/java.io.FileOutputStream.<init>(FileOutputStream.java:118)"
        } else {
            "java.base/java.io.FileInputStream.<init>(FileInputStream.java:106)"
        });
    }
    RunnerException::java_exception(
        "java.io.FileNotFoundException",
        format!("{path} ({})", error_message(&error)),
        frames.into_iter().map(str::to_owned).collect(),
    )
}

/// Preserve the exception types erased by VariableMap::load's io::Result adapter.
pub fn variable_map_load_error(
    error: io::Error,
    path: &str,
) -> crate::abstract_command_line_runner::RunnerException {
    use crate::abstract_command_line_runner::RunnerException;
    if let Some(parse) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<closure_rhino::java_lang::parse_exception::ParseException>())
    {
        let cause = RunnerException::java_exception(
            "java.text.ParseException",
            parse.get_message().into(),
            vec![],
        )
        .at(crate::java_frames::VARIABLE_MAP_FROM_LINES_PARSE_ERROR)
        .at(crate::java_frames::VARIABLE_MAP_FROM_BYTES_FROM_LINES)
        .at(crate::java_frames::VARIABLE_MAP_LOAD_FROM_BYTES);
        return RunnerException::java_exception("java.io.IOException", parse.to_string(), vec![])
            .at(crate::java_frames::VARIABLE_MAP_LOAD_ERROR)
            .caused_by(cause);
    }
    file_not_found(error, path, false, false)
        .at("com.google.common.io.Files$FileByteSource.openStream(Files.java:131)")
        .at("com.google.common.io.Files$FileByteSource.read(Files.java:155)")
        .at("com.google.common.io.Files.toByteArray(Files.java:237)")
        .at(crate::java_frames::VARIABLE_MAP_LOAD_READ)
}

/// Java PrintStream suppresses write/flush IOException and remembers the trouble bit.
/// FileOutputStreams opened for output writers retain their ordinary throwing behavior.
struct PrintStreamState {
    stream: Box<dyn Write>,
    trouble: bool,
    closed: bool,
}
#[derive(Clone)]
pub struct PrintStream(std::rc::Rc<std::cell::RefCell<PrintStreamState>>);
impl PrintStream {
    // port: PrintStream#PrintStream(OutputStream)
    pub fn new(stream: Box<dyn Write>) -> Self {
        Self(std::rc::Rc::new(std::cell::RefCell::new(
            PrintStreamState {
                stream,
                trouble: false,
                closed: false,
            },
        )))
    }
    // port: PrintStream#close
    pub fn close(&mut self) {
        let mut state = self.0.borrow_mut();
        if !state.closed {
            if state.stream.flush().is_err() {
                state.trouble = true;
            }
            state.stream = Box::new(io::sink());
            state.closed = true;
        }
    }
    // port: PrintStream#checkError
    pub fn check_error(&mut self) -> bool {
        if !self.0.borrow().closed {
            let _ = self.flush();
        }
        self.0.borrow().trouble
    }
}
impl Write for PrintStream {
    // port: PrintStream#write(byte[], int, int)
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut state = self.0.borrow_mut();
        if state.closed || state.stream.write_all(bytes).is_err() {
            state.trouble = true;
        }
        Ok(bytes.len())
    }
    // port: PrintStream#flush
    fn flush(&mut self) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        if state.closed || state.stream.flush().is_err() {
            state.trouble = true;
        }
        Ok(())
    }
}
