use crate::held::Held;
use crate::native::TERMINATION;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileTypeExt;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub(crate) struct WorkerOutput<R> {
    pipe: R,
    exited: Arc<io::PipeReader>,
    remaining: Option<usize>,
}

impl<R> WorkerOutput<R> {
    pub fn new(pipe: R, exited: Arc<io::PipeReader>) -> Self {
        Self { pipe, exited, remaining: None }
    }
}

impl<R: Read + AsRawFd> Read for WorkerOutput<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let left = if let Some(left) = self.remaining {
            left
        } else {
            let fd = self.pipe.as_raw_fd();
            let watch = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let mut fds = [watch(fd), watch(self.exited.as_raw_fd())];
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if fds[1].revents == 0 {
                return self.pipe.read(buffer);
            }
            let mut available: libc::c_int = 0;
            if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) } < 0 {
                return Err(io::Error::last_os_error());
            }
            available.max(0) as usize
        };
        self.remaining = Some(left);
        if left == 0 {
            return Ok(0);
        }
        let limit = buffer.len().min(left);
        let count = self.pipe.read(&mut buffer[..limit])?;
        self.remaining = Some(left - count);
        Ok(count)
    }
}

enum Request {
    Write,
    Drain(Sender<()>),
}

#[derive(Clone)]
pub(crate) struct Pipe {
    pending: Arc<Mutex<Option<Held>>>,
    requests: Sender<Request>,
}

#[derive(Clone)]
pub(crate) enum Output {
    Stdout,
    Stderr,
    Pipe(Pipe),
}

impl Output {
    pub fn stdout() -> Self {
        Self::pipe(io::stdout()).unwrap_or(Self::Stdout)
    }

    pub fn stderr() -> Self {
        Self::pipe(io::stderr()).unwrap_or(Self::Stderr)
    }

    fn pipe(stream: impl AsFd) -> Option<Self> {
        let mut file = File::from(stream.as_fd().try_clone_to_owned().ok()?);
        let kind = file.metadata().ok()?.file_type();
        if !kind.is_fifo() && !kind.is_socket() {
            return None;
        }
        let pending = Arc::new(Mutex::new(None::<Held>));
        let buffer = pending.clone();
        let (requests, receiver) = channel();
        let mut previous = unsafe { std::mem::zeroed() };
        unsafe {
            let mut mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            for signal in TERMINATION.into_iter().chain([libc::SIGTSTP, libc::SIGCHLD]) {
                libc::sigaddset(&mut mask, signal);
            }
            if libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut previous) != 0 {
                return None;
            }
        }
        let worker = std::thread::Builder::new().spawn(move || {
            while let Ok(request) = receiver.recv() {
                match request {
                    Request::Write => {
                        let batch = buffer.lock().unwrap().take();
                        if let Some(mut data) = batch
                            && data.write_to(&mut file).is_err()
                        {
                            drop(receiver);
                            buffer.lock().unwrap().take();
                            return;
                        }
                    }
                    Request::Drain(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut()) };
        worker.ok()?;
        Some(Self::Pipe(Pipe { pending, requests }))
    }

    pub fn drain(&self, deadline: Option<Instant>) {
        let Self::Pipe(pipe) = self else { return };
        let (done, drained) = channel();
        if pipe.requests.send(Request::Drain(done)).is_ok() {
            if let Some(deadline) = deadline {
                let _ = drained.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            } else {
                let _ = drained.recv();
            }
        }
    }
}

impl Write for &Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Output::Stdout => {
                let mut stdout = io::stdout().lock();
                stdout.write_all(bytes)?;
                stdout.flush()?;
            }
            Output::Stderr => io::stderr().lock().write_all(bytes)?,
            Output::Pipe(pipe) => {
                let mut pending = pipe.pending.lock().unwrap();
                if pending.is_none() {
                    pipe.requests.send(Request::Write).map_err(|_| io::ErrorKind::BrokenPipe)?;
                }
                pending.get_or_insert_default().push(bytes);
            }
        };
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drain(None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_exit_limits_later_reads_to_the_buffered_bytes() {
        let (pipe, mut writer) = io::pipe().unwrap();
        let (exited, until_exit) = io::pipe().unwrap();
        let mut reader = WorkerOutput::new(pipe, Arc::new(exited));
        writer.write_all(b"early").unwrap();
        drop(until_exit);
        let mut first = [0; 2];
        reader.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"ea");
        writer.write_all(b"late").unwrap();
        drop(writer);
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"rly");
    }
}
