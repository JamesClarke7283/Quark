// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A pseudo-terminal for the debuggee's standard streams.
//!
//! Native debuggers either capture the program's output themselves and give
//! it no input at all (GDB connects standard input to `/dev/null`), or expect
//! to be handed a terminal. Quark hands them one: the debuggee is started on
//! the slave side, and Quark holds the master, reads the program's output
//! from it and writes the user's input to it. A terminal also means the
//! program's C library flushes after every line rather than every few
//! kilobytes, so output appears while stepping.
//!
//! Unix only. On Windows the debugger's own capture is used and the program
//! cannot be given input.

use std::{
    io,
    os::fd::{AsFd, OwnedFd},
    sync::Arc,
    time::Duration,
};

use quark_protocol::debug::OutputCategory;
use rustix::{
    fs::{Mode, OFlags},
    io::{Errno, FdFlags},
    pty::OpenptFlags,
    termios::{LocalModes, OptionalActions, OutputModes},
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    sync::watch,
    task::JoinHandle,
};

use crate::{session::SessionCore, util::Utf8Chunker};

/// How long the terminal must stay silent before its output counts as fully
/// read once the program is known to have exited.
const QUIET_PERIOD: Duration = Duration::from_millis(60);

/// The master side of a pseudo-terminal whose slave side a debuggee runs on.
pub(crate) struct Pty {
    master: Arc<AsyncFd<OwnedFd>>,
    /// Kept open so that the master never reports a hang-up between runs of
    /// the program, and so that the device name stays ours.
    _slave: OwnedFd,
    name: String,
    /// Set when the reader should stop as soon as the terminal falls silent.
    settle: watch::Sender<bool>,
}

impl Pty {
    /// Open a pseudo-terminal. Must be called inside a Tokio runtime.
    pub(crate) fn open() -> io::Result<Pty> {
        let master = rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
        // Neither side may leak into the debugger: a stray copy of the master
        // would keep the terminal alive after Quark closed it.
        rustix::io::fcntl_setfd(&master, FdFlags::CLOEXEC)?;
        rustix::pty::grantpt(&master)?;
        rustix::pty::unlockpt(&master)?;
        let name = rustix::pty::ptsname(&master, Vec::new())?;
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;

        // The debug console is not a terminal emulator: what the user types
        // must not be echoed back as if the program had printed it, and line
        // feeds must stay line feeds.
        let mut settings = rustix::termios::tcgetattr(&slave)?;
        settings
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ECHOE | LocalModes::ECHOK | LocalModes::ECHONL);
        settings.output_modes.remove(OutputModes::ONLCR);
        rustix::termios::tcsetattr(&slave, OptionalActions::Now, &settings)?;

        let flags = rustix::fs::fcntl_getfl(&master)?;
        rustix::fs::fcntl_setfl(&master, flags | OFlags::NONBLOCK)?;
        // SAFETY: `master` is an `OwnedFd`: a valid, open descriptor that is
        // closed only when it is dropped, which happens when the `AsyncFd`
        // taking ownership of it here is dropped. `as_raw_fd` returns that
        // same descriptor for as long as it lives.
        let master = unsafe {
            AsyncFd::register_with_interest(master, Interest::READABLE | Interest::WRITABLE)
        }?;
        Ok(Pty {
            master: Arc::new(master),
            _slave: slave,
            name: name.to_string_lossy().into_owned(),
            settle: watch::channel(false).0,
        })
    }

    /// The device path of the slave side, to give to the debugger.
    pub(crate) fn slave_name(&self) -> &str {
        &self.name
    }

    /// Forward what the debuggee prints to the debug console as standard
    /// output (a terminal does not distinguish standard error).
    ///
    /// The returned task runs until [`Pty::settle`] is called and the
    /// terminal has fallen silent.
    pub(crate) fn spawn_reader(&self, core: Arc<SessionCore>) -> JoinHandle<()> {
        let master = self.master.clone();
        let mut settle = self.settle.subscribe();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 16 * 1024];
            let mut chunker = Utf8Chunker::default();
            loop {
                let settling = *settle.borrow_and_update();
                let read = if settling {
                    match tokio::time::timeout(QUIET_PERIOD, read(&master, &mut buffer)).await {
                        Ok(read) => read,
                        Err(_) => break,
                    }
                } else {
                    tokio::select! {
                        read = read(&master, &mut buffer) => read,
                        _ = settle.changed() => continue,
                    }
                };
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        core.output(OutputCategory::Stdout, chunker.push(&buffer[..count]))
                    }
                }
            }
            core.output(OutputCategory::Stdout, chunker.finish());
        })
    }

    /// The program has exited: let the reader finish once everything it
    /// printed has been read.
    pub(crate) fn settle(&self) {
        self.settle.send_replace(true);
    }

    /// Send `bytes` to the debuggee's standard input.
    pub(crate) async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut guard = self.master.writable().await?;
            match guard.try_io(|fd| rustix::io::write(fd.get_ref(), bytes).map_err(io::Error::from))
            {
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Ok(written)) => bytes = &bytes[written..],
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(error)) => return Err(error),
                Err(_would_block) => {}
            }
        }
        Ok(())
    }
}

/// Read once from the master side. A hang-up (every slave descriptor closed)
/// is reported as end of file.
async fn read(master: &AsyncFd<OwnedFd>, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut guard = master.readable().await?;
        match guard.try_io(
            |fd| match rustix::io::read(fd.get_ref().as_fd(), &mut *buffer) {
                Ok(count) => Ok(count),
                Err(Errno::IO) => Ok(0),
                Err(errno) => Err(io::Error::from(errno)),
            },
        ) {
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            Ok(result) => return result,
            Err(_would_block) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::testing::Recorder;
    use quark_protocol::debug::DebugEvent;
    use std::io::{Read, Write};

    /// Open the slave side the way a debugger would for its inferior.
    fn open_slave(pty: &Pty) -> std::fs::File {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pty.slave_name())
            .unwrap()
    }

    fn stdout_text(recorder: &Recorder) -> String {
        recorder
            .events(1)
            .into_iter()
            .filter_map(|event| match event {
                DebugEvent::Output {
                    category: OutputCategory::Stdout,
                    text,
                } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn output_written_to_the_slave_reaches_the_console_unchanged() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let pty = Pty::open().unwrap();
        assert!(pty.slave_name().starts_with("/dev/"));
        let reader = pty.spawn_reader(core);

        let mut slave = open_slave(&pty);
        slave
            .write_all("first line\nsecond ✓\nprompt> ".as_bytes())
            .unwrap();
        slave.flush().unwrap();
        drop(slave);

        pty.settle();
        tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("the reader stops once the terminal is quiet")
            .unwrap();
        // No carriage returns were added, and nothing was lost.
        assert_eq!(stdout_text(&recorder), "first line\nsecond ✓\nprompt> ");
    }

    #[tokio::test]
    async fn input_reaches_the_program_and_is_not_echoed() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let pty = Pty::open().unwrap();
        let reader = pty.spawn_reader(core);

        let mut slave = open_slave(&pty);
        pty.write_all(b"hello from the user\n").await.unwrap();
        let line = tokio::task::spawn_blocking(move || {
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            while slave.read(&mut byte).unwrap() == 1 {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            String::from_utf8(line).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(line, "hello from the user\n");

        pty.settle();
        tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stdout_text(&recorder), "", "typed input must not be echoed");
    }

    #[tokio::test]
    async fn the_descriptors_are_not_inherited_by_child_processes() {
        let pty = Pty::open().unwrap();
        for fd in [pty.master.get_ref().as_fd(), pty._slave.as_fd()] {
            let flags = rustix::io::fcntl_getfd(fd).unwrap();
            assert!(flags.contains(FdFlags::CLOEXEC), "{fd:?} lacks CLOEXEC");
        }
    }

    #[tokio::test]
    async fn the_reader_keeps_running_until_asked_to_settle() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let pty = Pty::open().unwrap();
        let mut reader = pty.spawn_reader(core);
        // Nothing has opened the slave yet and nothing was written: the
        // reader must simply wait.
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut reader)
                .await
                .is_err()
        );
        let mut slave = open_slave(&pty);
        slave.write_all(b"late\n").unwrap();
        drop(slave);
        pty.settle();
        tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stdout_text(&recorder), "late\n");
    }
}
