use crate::held::Held;
use crate::native::TERMINATION;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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
