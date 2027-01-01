use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;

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

    pub fn push(&mut self, bytes: &[u8]) {
        self.push_with(bytes, unnamed_file);
    }

    fn push_with(&mut self, bytes: &[u8], create: impl FnOnce() -> io::Result<File>) {
        if self.file.is_none() && self.memory.len().saturating_add(bytes.len()) > self.limit {
            self.file = create().ok();
        }
        match &mut self.file {
            Some(file) => append(file, &mut self.memory, bytes),
            None => self.memory.extend_from_slice(bytes),
        }
    }

    pub fn in_memory(&self) -> usize {
        self.memory.len()
    }

    pub fn write_to(&mut self, out: &mut dyn Write) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            file.seek(SeekFrom::Start(0))?;
            let copied = io::copy(file, out);
            file.seek(SeekFrom::End(0))?;
            copied?;
        }
        out.write_all(&self.memory)
    }

    pub fn last_line(&mut self) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        let mut collect = |bytes: &[u8]| {
            for &byte in bytes.iter().rev() {
                if byte == b'\n' && !line.is_empty() {
                    return true;
                }
                line.push(byte);
            }
            false
        };
        if !collect(&self.memory)
            && let Some(file) = &self.file
        {
            let mut end = file.metadata()?.len();
            let mut block = [0u8; 8192];
            while end > 0 {
                let start = end.saturating_sub(block.len() as u64);
                let bytes = &mut block[..(end - start) as usize];
                file.read_exact_at(bytes, start)?;
                if collect(bytes) {
                    break;
                }
                end = start;
            }
        }
        line.reverse();
        Ok(line)
    }
}

fn append(file: &mut impl Write, memory: &mut Vec<u8>, bytes: &[u8]) {
    if !memory.is_empty() {
        let count = store(file, memory);
        if count < memory.len() {
            memory.drain(..count);
            memory.extend_from_slice(bytes);
            return;
        }
        *memory = Vec::new();
    }
    let count = store(file, bytes);
    memory.extend_from_slice(&bytes[count..]);
}

fn store(file: &mut impl Write, bytes: &[u8]) -> usize {
    let mut stored = 0;
    while stored < bytes.len() {
        match file.write(&bytes[stored..]) {
            Ok(0) => break,
            Ok(count) => stored += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    stored
}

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

    struct Limited<'a> {
        file: &'a mut File,
        left: usize,
        interrupt: bool,
    }

    impl Write for Limited<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.interrupt) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.left == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let count = self.file.write(&bytes[..bytes.len().min(self.left).min(3)])?;
            self.left -= count;
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    fn limited_push(held: &mut Held, bytes: &[u8], left: usize) {
        let mut file = Limited { file: held.file.as_mut().unwrap(), left, interrupt: true };
        append(&mut file, &mut held.memory, bytes);
    }

    #[test]
    fn a_failed_spill_keeps_all_bytes_until_a_file_can_be_created() {
        let mut held = Held::with_limit(4);
        held.push(b"old\n");
        let unavailable = || Err(io::Error::from_raw_os_error(libc::EMFILE));
        held.push_with(b"\xff[step]", unavailable);
        held.push_with(b" exit=0\n", unavailable);
        assert_eq!(held.last_line().unwrap(), b"\xff[step] exit=0\n");
        assert_eq!(written(&mut held), b"old\n\xff[step] exit=0\n");
        held.push(b"after");
        assert_eq!(held.in_memory(), 0);
        assert_eq!(written(&mut held), b"old\n\xff[step] exit=0\nafter");
    }

    #[test]
    fn a_partial_spill_keeps_only_the_unwritten_suffix_in_memory() {
        let line = b"[step] exit=0\n";
        for split in 0..=line.len() {
            let mut held = Held::with_limit(0);
            held.push(b"\xff\n");
            limited_push(&mut held, line, split);
            assert_eq!(held.last_line().unwrap(), line, "split at {split}");
            assert_eq!(written(&mut held), b"\xff\n[step] exit=0\n", "split at {split}");
            assert_eq!(held.in_memory(), line.len() - split);
        }
    }

    #[test]
    fn a_zero_write_keeps_the_unwritten_bytes_for_the_next_spill() {
        let mut file = [0; 2];
        let mut memory = Vec::new();
        append(&mut file.as_mut_slice(), &mut memory, b"abcd");
        assert_eq!(&file, b"ab");
        assert_eq!(memory, b"cd");
        append(&mut file.as_mut_slice(), &mut memory, b"ef");
        assert_eq!(&file, b"cd");
        assert_eq!(memory, b"ef");
    }

    #[test]
    fn a_failed_replay_does_not_let_later_pushes_overwrite_the_file() {
        let mut held = Held::with_limit(0);
        let prefix = vec![b'x'; 256 * 1024];
        held.push(&prefix);
        let mut short = [0; 1];
        assert_eq!(held.write_to(&mut short.as_mut_slice()).unwrap_err().kind(), io::ErrorKind::WriteZero);
        held.push(b"after");
        let bytes = written(&mut held);
        assert_eq!(bytes.len(), prefix.len() + 5);
        assert!(bytes.starts_with(&prefix) && bytes.ends_with(b"after"));
    }

    #[test]
    fn partial_recovery_drains_earlier_bytes_before_new_bytes() {
        let mut held = Held::with_limit(0);
        held.push(b"start\n");
        limited_push(&mut held, b"first\n", 1);
        limited_push(&mut held, b"second\n", 2);
        assert_eq!(held.in_memory(), 10);
        assert_eq!(written(&mut held), b"start\nfirst\nsecond\n");
        limited_push(&mut held, b"third\n", 12);
        assert_eq!(held.in_memory(), 4);
        assert_eq!(held.last_line().unwrap(), b"third\n");
        held.push(b"end\n");
        assert_eq!(held.in_memory(), 0);
        assert_eq!(written(&mut held), b"start\nfirst\nsecond\nthird\nend\n");
    }

    #[test]
    fn later_output_cannot_overtake_a_failed_write() {
        let mut held = Held::with_limit(0);
        held.push(b"start\n");
        limited_push(&mut held, b"first\n", 0);
        limited_push(&mut held, b"second\n", 0);
        held.push(b"[step] exit=0\n");
        assert_eq!(written(&mut held), b"start\nfirst\nsecond\n[step] exit=0\n");
        assert_eq!(held.last_line().unwrap(), b"[step] exit=0\n");
        assert_eq!(held.in_memory(), 0);
    }

    #[test]
    fn the_last_line_can_span_many_file_blocks_and_the_memory_tail() {
        let mut held = Held::with_limit(0);
        held.push(b"earlier\n");
        let mut line = vec![b'x'; 128 * 1024 + 1];
        held.push(&line);
        limited_push(&mut held, b"end", 0);
        line.extend_from_slice(b"end");
        assert_eq!(held.last_line().unwrap().len(), line.len());
        assert_eq!(held.last_line().unwrap(), line);
        held.push(b"\n\n");
        assert_eq!(held.last_line().unwrap(), b"\n");
        held.push(b"after");
        assert_eq!(held.last_line().unwrap(), b"after");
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
