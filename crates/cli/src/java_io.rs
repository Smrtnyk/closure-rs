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
/// `encode` of code units.
fn encode_units(units: &[u16], charset: Charset, emit_bom: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    if charset == Charset::UTF_16 && emit_bom && !units.is_empty() {
        out.extend([0xfe, 0xff]);
    }
    if charset == Charset::UTF_8 {
        encode_utf8(units, &mut out);
        return out;
    }
    for c in char::decode_utf16(units.iter().copied()) {
        match charset {
            Charset::UTF_8 => unreachable!("encoded above"),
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
/// The number of ASCII characters at the start of `text`, UTF-16 or Latin-1. Rust-only (performance
/// divergence): the code to write is nearly all ASCII, so it is searched many characters at a time.
fn ascii_prefix_len<T: Copy + Into<u16>>(text: &[T]) -> usize {
    let blocks = text
        .as_chunks::<32>()
        .0
        .iter()
        .take_while(|block| block.iter().fold(0, |all, &c| all | c.into()) < 0x80)
        .count();
    let rest = &text[blocks * 32..];
    let more = rest.iter().position(|&c| c.into() >= 0x80);
    blocks * 32 + more.unwrap_or(rest.len())
}
/// `encode` in UTF-8, the runs of ASCII characters apart from the others. An ASCII character is no
/// part of a surrogate pair.
fn encode_utf8(mut units: &[u16], out: &mut Vec<u8>) {
    while !units.is_empty() {
        let (ascii, rest) = units.split_at(ascii_prefix_len(units));
        out.extend(ascii.iter().map(|&u| u as u8));
        let others = rest.iter().position(|&u| u < 0x80).unwrap_or(rest.len());
        for c in char::decode_utf16(rest[..others].iter().copied()) {
            match c {
                Ok(c) => {
                    let mut bytes = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut bytes).as_bytes());
                }
                Err(_) => out.push(b'?'),
            }
        }
        units = &rest[others..];
    }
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
                let ascii = ascii_prefix_len(bytes);
                if ascii > 0 {
                    self.stream.write_all(&bytes[..ascii])?;
                }
                if ascii < bytes.len() {
                    let mut buf = Vec::with_capacity(65_536);
                    for chunk in bytes[ascii..].chunks(32_768) {
                        buf.clear();
                        let mut rest = chunk;
                        while let Some(&b) = rest.first() {
                            if b < 0x80 {
                                let (ascii, others) = rest.split_at(ascii_prefix_len(rest));
                                buf.extend_from_slice(ascii);
                                rest = others;
                            } else {
                                buf.extend([0xc0 | (b >> 6), 0x80 | (b & 0x3f)]);
                                rest = &rest[1..];
                            }
                        }
                        self.stream.write_all(&buf)?;
                    }
                }
            }
            Charset::US_ASCII => {
                let ascii = ascii_prefix_len(bytes);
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

/// The `FileNotFoundException` of a name map that cannot be opened for writing, up to
/// `VariableMap.save`.
pub fn variable_map_open_error(
    error: io::Error,
    path: &str,
) -> crate::abstract_command_line_runner::RunnerException {
    file_not_found(error, path, true, false)
        .at("com.google.common.io.Files$FileByteSink.openStream(Files.java:194)")
        .at("com.google.common.io.Files$FileByteSink.openStream(Files.java:182)")
        .at("com.google.common.io.ByteSink.write(ByteSink.java:101)")
        .at("com.google.common.io.Files.write(Files.java:269)")
        .at(crate::java_frames::VARIABLE_MAP_SAVE_WRITE)
}

/// The `RuntimeException` of `Compiler#addFilesToSourceMap` for a source that cannot be read, up to
/// `Compiler.init`.
pub fn source_map_read_error(
    source: &closure_jscomp::source_file::SourceFile,
    error: &closure_rhino::java_lang::io_exception::IOException,
) -> crate::abstract_command_line_runner::RunnerException {
    use crate::{abstract_command_line_runner::RunnerException, java_frames::*};
    let cause = if source.is_zip_entry() {
        zip_read_error(source, error)
    } else {
        file_read_error(source, error)
    };
    RunnerException::java_exception(
        "java.lang.RuntimeException",
        "Cannot read code of a source map's source file.".into(),
        vec![COMPILER_ADD_FILES_ERROR.into()],
    )
    .caused_by(
        cause
            .at(SOURCE_FILE_GET_CODE)
            .at(COMPILER_ADD_FILES_GET_CODE),
    )
    .at(COMPILER_INIT_ADD_FILES)
}

/// The exception that `java.nio.file` throws for an error of the system, up to `frames`.
fn nio_exception(
    kind: io::ErrorKind,
    message: String,
    frames: &[&str],
) -> crate::abstract_command_line_runner::RunnerException {
    let (class, line) = match kind {
        io::ErrorKind::NotFound => ("NoSuchFileException", 92),
        io::ErrorKind::PermissionDenied => ("AccessDeniedException", 90),
        _ => ("FileSystemException", 100),
    };
    let translate = format!(
        "java.base/sun.nio.fs.UnixException.translateToIOException(UnixException.java:{line})"
    );
    let exception = [
        &*translate,
        "java.base/sun.nio.fs.UnixException.rethrowAsIOException(UnixException.java:106)",
        "java.base/sun.nio.fs.UnixException.rethrowAsIOException(UnixException.java:111)",
    ];
    crate::abstract_command_line_runner::RunnerException::java_exception(
        &format!("java.nio.file.{class}"),
        message,
        exception.iter().chain(frames).map(|&f| f.into()).collect(),
    )
}

/// The exception of `Files.readString`, up to `SourceFile.CodeLoader.OnDisk.loadUncachedCode`.
fn file_read_error(
    source: &closure_jscomp::source_file::SourceFile,
    error: &closure_rhino::java_lang::io_exception::IOException,
) -> crate::abstract_command_line_runner::RunnerException {
    use crate::{abstract_command_line_runner::RunnerException, java_frames::*};
    let path = source.file_read().unwrap();
    if let Err(open_error) = std::fs::File::open(path) {
        return nio_exception(
            open_error.kind(),
            error.get_message().into(),
            &[
                "java.base/sun.nio.fs.UnixFileSystemProvider.newByteChannel(UnixFileSystemProvider.java:261)",
                "java.base/java.nio.file.Files.newByteChannel(Files.java:380)",
                "java.base/java.nio.file.Files.newByteChannel(Files.java:432)",
                "java.base/java.nio.file.Files.readAllBytes(Files.java:3281)",
                "java.base/java.nio.file.Files.readString(Files.java:3359)",
            ],
        )
        .at(SOURCE_FILE_READ_STRING);
    }
    let exception =
        RunnerException::java_exception("java.io.IOException", error.get_message().into(), vec![])
            .at(SOURCE_FILE_DECODE_ERROR);
    let charset = source.charset();
    let malformed = std::fs::read(path)
        .ok()
        .and_then(|bytes| closure_rhino::java_lang::charset::malformed_input(charset, &bytes));
    let Some((line, length)) = malformed else {
        return exception;
    };
    let mut frames = vec!["java.base/java.lang.String.throwMalformed(String.java:1268)".to_owned()];
    if charset == closure_rhino::java_lang::charset::Charset::US_ASCII {
        frames.push("java.base/java.lang.String.throwMalformed(String.java:1273)".into());
        frames.push(format!(
            "java.base/java.lang.String.newStringNoRepl1(String.java:{line})"
        ));
    } else {
        frames.push(format!(
            "java.base/java.lang.String.decodeUTF8_UTF16(String.java:{line})"
        ));
        frames.push("java.base/java.lang.String.newStringUTF8NoRepl(String.java:749)".into());
        frames.push("java.base/java.lang.String.newStringNoRepl1(String.java:780)".into());
    }
    exception.caused_by(
        RunnerException::java_exception(
            "java.nio.charset.MalformedInputException",
            format!("Input length = {length}"),
            frames,
        )
        .at("java.base/java.lang.String.newStringNoRepl(String.java:762)")
        .at("java.base/java.lang.System$2.newStringNoRepl(System.java:2481)")
        .at("java.base/java.nio.file.Files.readString(Files.java:3362)")
        .at(SOURCE_FILE_READ_STRING),
    )
}

/// The exception of `JSCompZipFileCache.CachedZipFile.refreshIfNeeded`, up to
/// `SourceFile.CodeLoader.AtZip.loadUncachedCode`.
fn zip_read_error(
    source: &closure_jscomp::source_file::SourceFile,
    error: &closure_rhino::java_lang::io_exception::IOException,
) -> crate::abstract_command_line_runner::RunnerException {
    use crate::{abstract_command_line_runner::RunnerException, java_frames::*};
    let path = source.file_read().unwrap();
    let message = error.get_message().to_owned();
    let exception = if let Err(stat_error) = std::fs::metadata(path) {
        nio_exception(
            stat_error.kind(),
            message,
            &[
                "java.base/sun.nio.fs.UnixFileAttributeViews$Basic.readAttributes(UnixFileAttributeViews.java:55)",
                "java.base/sun.nio.fs.UnixFileSystemProvider.readAttributes(UnixFileSystemProvider.java:171)",
                "java.base/sun.nio.fs.LinuxFileSystemProvider.readAttributes(LinuxFileSystemProvider.java:99)",
                "java.base/java.nio.file.Files.readAttributes(Files.java:1854)",
                "java.base/java.nio.file.Files.getLastModifiedTime(Files.java:2397)",
            ],
        )
        .at(CACHED_ZIP_FILE_LAST_MODIFIED)
    } else {
        let (class, frames): (_, &[&str]) = if std::fs::File::open(path).is_err() {
            (
                "java.io.FileNotFoundException",
                &[
                    "java.base/java.io.RandomAccessFile.open0(Native Method)",
                    "java.base/java.io.RandomAccessFile.open(RandomAccessFile.java:356)",
                    "java.base/java.io.RandomAccessFile.<init>(RandomAccessFile.java:273)",
                    "java.base/java.io.RandomAccessFile.<init>(RandomAccessFile.java:223)",
                    "java.base/java.util.zip.ZipFile$Source.<init>(ZipFile.java:1492)",
                ],
            )
        } else if message == closure_jscomp::js_comp_zip_file_cache::NO_END_HEADER {
            (
                "java.util.zip.ZipException",
                &[
                    "java.base/java.util.zip.ZipFile$Source.findEND(ZipFile.java:1649)",
                    "java.base/java.util.zip.ZipFile$Source.initCEN(ZipFile.java:1657)",
                    "java.base/java.util.zip.ZipFile$Source.<init>(ZipFile.java:1495)",
                ],
            )
        } else {
            ("java.util.zip.ZipException", &[])
        };
        let frames = frames.iter().map(|&frame| frame.into()).collect();
        RunnerException::java_exception(class, message, frames)
            .at("java.base/java.util.zip.ZipFile$Source.get(ZipFile.java:1458)")
            .at("java.base/java.util.zip.ZipFile$CleanableResource.<init>(ZipFile.java:724)")
            .at("java.base/java.util.zip.ZipFile.<init>(ZipFile.java:251)")
            .at("java.base/java.util.zip.ZipFile.<init>(ZipFile.java:180)")
            .at("java.base/java.util.zip.ZipFile.<init>(ZipFile.java:194)")
            .at(CACHED_ZIP_FILE_OPEN)
    };
    exception
        .at(CACHED_ZIP_FILE_GET_ENTRY_STREAM)
        .at(ZIP_FILE_CACHE_GET_ENTRY_STREAM)
        .at(SOURCE_FILE_ZIP_OPEN)
        .at(SOURCE_FILE_ZIP_READ)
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
    pub fn is_closed(&self) -> bool {
        self.0.borrow().closed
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Java's encoder, a character at a time.
    fn utf8_by_character(units: &[u16]) -> Vec<u8> {
        char::decode_utf16(units.iter().copied())
            .flat_map(|c| c.map_or("?".to_owned(), String::from).into_bytes())
            .collect()
    }

    #[test]
    fn utf8_of_runs_is_that_of_the_characters() {
        let pieces: [&[u16]; 7] = [
            &[b'a' as u16; 70],
            &[b'b' as u16],
            &[0xe9],
            &[0x7f, 0x80],
            &[0xd83d, 0xde00],
            &[0xd83d],
            &[0xde00, 0x4e2d],
        ];
        for a in 0..pieces.len() {
            for b in 0..pieces.len() {
                for c in 0..pieces.len() {
                    for d in 0..pieces.len() {
                        let units = [pieces[a], pieces[b], pieces[c], pieces[d]].concat();
                        assert_eq!(
                            encode_units(&units, Charset::UTF_8, false),
                            utf8_by_character(&units),
                            "{units:x?}"
                        );
                    }
                }
            }
        }
        for length in 0..100 {
            assert_eq!(ascii_prefix_len(&vec![b'x'; length]), length);
            let mut text = vec![b'x'; 100];
            text[length] = 0x80;
            assert_eq!(ascii_prefix_len(&text), length);
        }
    }

    #[test]
    fn latin1_is_written_like_utf16() {
        for charset in [Charset::UTF_8, Charset::US_ASCII, Charset::ISO_8859_1] {
            for other in [0, 1, 31, 32, 33, 64, 32_767, 32_768, 70_000] {
                let mut bytes = vec![b'x'; 70_100];
                bytes[other] = 0xe9;
                bytes[70_050] = 0xff;
                let mut written = Vec::new();
                let mut writer = EncodedWriter::new(Box::new(&mut written), charset);
                writer.append_latin1(&bytes).unwrap();
                writer.flush().unwrap();
                drop(writer);
                let units: Vec<u16> = bytes.iter().map(|&b| b.into()).collect();
                assert!(written == encode_units(&units, charset, false), "{other}");
            }
        }
    }
}
