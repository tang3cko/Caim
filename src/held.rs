//! Output held back until a quiet requirement's status is known. Up to a limit it is kept in
//! memory; past it, in a temporary file that has no name, so a requirement that prints without end
//! does not grow caim's memory with it, and nothing is left behind when caim ends.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

/// How much held output stays in memory before it moves to a file.
pub const IN_MEMORY: usize = 1 << 20;

pub struct Held {
    memory: Vec<u8>,
    file: Option<File>,
    limit: usize,
}

impl Default for Held {
    fn default() -> Self {
        Held::with_limit(IN_MEMORY)
    }
}

impl Held {
    pub fn with_limit(limit: usize) -> Self {
        Held { memory: Vec::new(), file: None, limit }
    }

    /// Adds output. When the file cannot be made or written, the output stays in memory rather
    /// than being lost.
    pub fn push(&mut self, bytes: &[u8]) {
        if let Some(file) = &mut self.file
            && file.write_all(bytes).is_ok()
        {
            return;
        }
        self.memory.extend_from_slice(bytes);
        if self.file.is_none() && self.memory.len() > self.limit {
            let Ok(mut file) = unnamed_file() else { return };
            if file.write_all(&self.memory).is_ok() {
                self.memory = Vec::new();
                self.file = Some(file);
            }
        }
    }

    /// The bytes held in memory now.
    pub fn in_memory(&self) -> usize {
        self.memory.len()
    }

    /// Writes everything held, in order.
    pub fn write_to(&mut self, out: &mut dyn Write) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            file.seek(SeekFrom::Start(0))?;
            io::copy(file, out)?;
            file.seek(SeekFrom::End(0))?;
        }
        out.write_all(&self.memory)
    }

    /// The last line held, with its newline.
    pub fn last_line(&mut self) -> io::Result<Vec<u8>> {
        let mut tail = Vec::new();
        if let Some(file) = &mut self.file {
            // A line longer than this tail is cut to its end, which a "[task] exit=N" line never is.
            let length = file.seek(SeekFrom::End(0))?;
            let from = length.saturating_sub(64 * 1024);
            file.seek(SeekFrom::Start(from))?;
            file.read_to_end(&mut tail)?;
        }
        tail.extend_from_slice(&self.memory);
        let body = tail.strip_suffix(b"\n").unwrap_or(&tail);
        let start = body.iter().rposition(|&byte| byte == b'\n').map_or(0, |at| at + 1);
        Ok(tail[start..].to_vec())
    }
}

/// A file in the temporary directory whose name is removed at once: only this descriptor reaches
/// it, and the system frees it when the descriptor closes, however caim ends.
fn unnamed_file() -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let template = std::env::temp_dir().join("caim-held.XXXXXX");
    let template = CString::new(template.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mut bytes = template.into_bytes_with_nul();
    let fd = unsafe { libc::mkstemp(bytes.as_mut_ptr() as *mut libc::c_char) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if unsafe { libc::unlink(bytes.as_ptr() as *const libc::c_char) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(held: &mut Held) -> Vec<u8> {
        let mut out = Vec::new();
        held.write_to(&mut out).unwrap();
        out
    }

    #[test]
    fn output_under_the_limit_stays_in_memory() {
        let mut held = Held::with_limit(16);
        held.push(b"one\n");
        held.push(b"two\n");
        assert_eq!(held.in_memory(), 8);
        assert_eq!(written(&mut held), b"one\ntwo\n");
    }

    #[test]
    fn output_past_the_limit_moves_to_a_file_and_keeps_its_order() {
        let mut held = Held::with_limit(16);
        held.push(b"0123456789\n");
        held.push(b"abcdefghij\n");
        assert_eq!(held.in_memory(), 0, "past the limit nothing stays in memory");
        held.push(b"after\n");
        assert_eq!(held.in_memory(), 0);
        assert_eq!(written(&mut held), b"0123456789\nabcdefghij\nafter\n");
    }

    #[test]
    fn megabytes_of_output_keep_memory_at_the_limit() {
        let mut held = Held::default();
        let mut line = vec![b'x'; 1023];
        line.push(b'\n');
        for _ in 0..3 * 1024 {
            held.push(&line);
            assert!(held.in_memory() <= IN_MEMORY, "{} bytes in memory", held.in_memory());
        }
        let out = written(&mut held);
        assert_eq!(out.len(), 3 * 1024 * 1024);
        assert!(out.chunks(1024).all(|chunk| chunk == line.as_slice()));
    }

    #[test]
    fn the_last_line_comes_from_memory_or_from_the_file() {
        let mut small = Held::with_limit(1024);
        small.push(b"working\n[import] exit=0\n");
        assert_eq!(small.last_line().unwrap(), b"[import] exit=0\n");
        let mut spilled = Held::with_limit(8);
        spilled.push(b"working on a long line\n");
        spilled.push(b"[import] exit=0\n");
        assert_eq!(spilled.in_memory(), 0);
        assert_eq!(spilled.last_line().unwrap(), b"[import] exit=0\n");
        assert_eq!(
            written(&mut spilled),
            b"working on a long line\n[import] exit=0\n",
            "reading the end moves nothing"
        );
    }

    #[test]
    fn nothing_held_writes_nothing() {
        let mut held = Held::default();
        assert_eq!(written(&mut held), b"");
        assert_eq!(held.last_line().unwrap(), b"");
    }
}
