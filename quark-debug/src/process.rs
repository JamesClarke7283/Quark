// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Child processes of a debug session: forwarding what they print and making
//! sure none of them outlives the session.

use std::{sync::Arc, time::Duration};

use quark_protocol::debug::OutputCategory;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Child,
    task::JoinHandle,
};

use crate::{session::SessionCore, util::Utf8Chunker};

/// Rewrites a stream of text on its way to the debug console.
pub(crate) trait TextFilter: Send {
    /// Process the next piece of text; returns what may be shown now.
    fn push(&mut self, text: &str) -> String;
    /// The stream ended: returns whatever was held back.
    fn finish(&mut self) -> String;
}

/// Forward everything `reader` produces to the debug console as `category`,
/// until it reports end of file. The returned task ends with the stream.
pub(crate) fn pump_output<R>(
    reader: R,
    core: Arc<SessionCore>,
    category: OutputCategory,
    mut filter: Option<Box<dyn TextFilter>>,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut reader = reader;
        let mut buffer = vec![0u8; 16 * 1024];
        let mut chunker = Utf8Chunker::default();
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let text = chunker.push(&buffer[..read]);
                    let text = match filter.as_mut() {
                        Some(filter) => filter.push(&text),
                        None => text,
                    };
                    core.output(category, text);
                }
            }
        }
        let mut rest = chunker.finish();
        if let Some(filter) = filter.as_mut() {
            rest = filter.push(&rest);
            rest.push_str(&filter.finish());
        }
        core.output(category, rest);
    })
}

/// Wait for output pumps to reach the end of their streams, but no longer
/// than `limit`: a grandchild that inherited a pipe can keep it open forever.
/// Pumps that are still running after that are stopped.
pub(crate) async fn drain_pumps(pumps: Vec<JoinHandle<()>>, limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    for mut pump in pumps {
        if tokio::time::timeout_at(deadline, &mut pump).await.is_err() {
            pump.abort();
        }
    }
}

/// The descendants of `pid`, children before their parents.
///
/// Blocking: runs `pgrep`. Processes that detached themselves from the tree
/// (by exiting in between, as daemons do) are not found.
#[cfg(unix)]
fn descendants(pid: u32) -> Vec<u32> {
    fn collect(pid: u32, depth: u32, found: &mut Vec<u32>) {
        if depth > 32 {
            return;
        }
        let Ok(output) = quark_proc::command("pgrep")
            .args(["-P", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return;
        };
        for child in String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
        {
            if child != pid && !found.contains(&child) {
                collect(child, depth + 1, found);
                found.push(child);
            }
        }
    }
    let mut found = Vec::new();
    collect(pid, 0, &mut found);
    found
}

#[cfg(unix)]
fn signal(pid: u32, signal: rustix::process::Signal) {
    if let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        // Fails when the process is gone already, which is the goal.
        let _ = rustix::process::kill_process(pid, signal);
    }
}

#[cfg(unix)]
fn is_alive(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

/// Make sure `child` and everything it started are gone, and reap it.
///
/// A child that is still running is asked to terminate together with its
/// descendants. Whatever is still there after `grace` — a process may
/// ignore the request, and so may the children that inherit its signal
/// settings — is killed outright. Returns the child's exit code when there
/// is one.
#[cfg(unix)]
pub(crate) async fn stop_child(child: &mut Child, grace: Duration) -> Option<i32> {
    use rustix::process::Signal;

    if let Ok(Some(status)) = child.try_wait() {
        return status.code();
    }
    let Some(pid) = child.id() else {
        return child.wait().await.ok().and_then(|status| status.code());
    };
    let list = |pid| async move {
        tokio::task::spawn_blocking(move || descendants(pid))
            .await
            .unwrap_or_default()
    };
    // The tree is listed before anything is signalled: once a parent is
    // gone its children cannot be found through it any more.
    let mut tree = list(pid).await;
    // Parents before their children: a shell that outlives the command it
    // was running would go on to the next one.
    for process in std::iter::once(&pid).chain(tree.iter().rev()) {
        signal(*process, Signal::TERM);
    }
    let deadline = tokio::time::Instant::now() + grace;
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait().ok().flatten();
        }
        if status.is_some() && !tree.iter().any(|process| is_alive(*process)) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    if status.is_none() {
        // Still running: it may have started more processes since.
        for process in list(pid).await {
            if !tree.contains(&process) {
                tree.push(process);
            }
        }
        let _ = child.start_kill();
    }
    for process in &tree {
        if is_alive(*process) {
            signal(*process, Signal::KILL);
        }
    }
    match status {
        Some(status) => status.code(),
        None => match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
            Ok(Ok(status)) => status.code(),
            _ => None,
        },
    }
}

/// Make sure `child` and everything it started are gone, and reap it.
///
/// Returns the child's exit code only when it had ended by itself. What
/// Windows reports for a process that was killed is the number its killer
/// chose (1 for `taskkill`), which says nothing about the program: a
/// debugging session that was stopped must not end with "exited with code
/// 1".
#[cfg(not(unix))]
pub(crate) async fn stop_child(child: &mut Child, grace: Duration) -> Option<i32> {
    if let Ok(Some(status)) = child.try_wait() {
        return status.code();
    }
    if let Some(pid) = child.id() {
        // `quark_proc::kill_tree` runs `taskkill /T /F` and waits for it.
        let _ = tokio::task::spawn_blocking(move || quark_proc::kill_tree(pid)).await;
    }
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }
    None
}

/// Kill every descendant of `pid`, without asking first. Blocking.
fn kill_descendants_now(pid: u32) {
    #[cfg(unix)]
    for process in descendants(pid) {
        signal(process, rustix::process::Signal::KILL);
    }
    #[cfg(not(unix))]
    quark_proc::kill_tree(pid);
}

/// A child process that takes everything it started with it when its handle
/// is dropped while it is still running.
///
/// A session normally stops its processes itself, patiently (see
/// [`stop_child`]). This is for when it does not get the chance: its task
/// panicked, or the runtime went away with the application. The child
/// itself is killed by Tokio when its handle is dropped; without this its
/// own children — a debuggee started by a launcher, the compilers of a
/// build — would be left running with nobody to stop them.
pub(crate) struct ProcessTree(Child);

impl ProcessTree {
    /// Take charge of `child` and whatever it starts.
    pub(crate) fn new(child: Child) -> Self {
        Self(child)
    }
}

impl std::ops::Deref for ProcessTree {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for ProcessTree {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        // `id` is `None` once the child has been reaped.
        if matches!(self.0.try_wait(), Ok(None))
            && let Some(pid) = self.0.id()
        {
            kill_descendants_now(pid);
        }
    }
}

/// Wait up to `limit` for `child` to exit by itself; returns its exit status
/// if it did.
pub(crate) async fn wait_child(
    child: &mut Child,
    limit: Duration,
) -> Option<std::process::ExitStatus> {
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(Ok(status)) => Some(status),
        _ => None,
    }
}

/// Drops whole lines that start with one of a set of prefixes.
///
/// Used for the notices a JavaScript runtime writes about its inspector
/// (`Debugger listening on ws://…`): they are about the debugger, not output
/// of the program. Text is passed on as soon as it cannot be such a notice
/// any more, so prompts without a trailing newline are not delayed.
pub(crate) struct LinePrefixFilter {
    prefixes: &'static [&'static str],
    /// The beginning of a line that may still turn out to be a notice.
    held: String,
    /// The current line has been ruled out (or in) already.
    decided: Option<bool>,
}

impl LinePrefixFilter {
    /// A filter dropping lines that start with any of `prefixes`.
    pub(crate) fn new(prefixes: &'static [&'static str]) -> Self {
        Self {
            prefixes,
            held: String::new(),
            decided: None,
        }
    }

    /// `Some(true)` when a line starting with `start` is to be dropped,
    /// `Some(false)` when it is not, `None` when more text is needed.
    fn judge(&self, start: &str) -> Option<bool> {
        if self.prefixes.iter().any(|prefix| start.starts_with(prefix)) {
            return Some(true);
        }
        if self.prefixes.iter().any(|prefix| prefix.starts_with(start)) {
            return None;
        }
        Some(false)
    }
}

impl TextFilter for LinePrefixFilter {
    fn push(&mut self, text: &str) -> String {
        let mut out = String::new();
        for piece in text.split_inclusive('\n') {
            let complete = piece.ends_with('\n');
            match self.decided {
                Some(true) => {}
                Some(false) => out.push_str(piece),
                None => {
                    self.held.push_str(piece);
                    match self.judge(self.held.trim_end_matches(['\n', '\r'])) {
                        Some(true) => {
                            self.held.clear();
                            self.decided = Some(true);
                        }
                        Some(false) => {
                            out.push_str(&self.held);
                            self.held.clear();
                            self.decided = Some(false);
                        }
                        // A complete line that is only the beginning of a
                        // notice is not a notice.
                        None if complete => {
                            out.push_str(&self.held);
                            self.held.clear();
                        }
                        None => {}
                    }
                }
            }
            if complete {
                self.decided = None;
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        self.decided = None;
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::testing::Recorder;
    use quark_protocol::debug::DebugEvent;
    use tokio::io::AsyncWriteExt;

    const NOTICES: &[&str] = &[
        "Debugger listening on ",
        "For help, see: ",
        "Debugger attached.",
    ];

    fn filter() -> LinePrefixFilter {
        LinePrefixFilter::new(NOTICES)
    }

    #[test]
    fn notices_are_dropped_and_everything_else_is_kept() {
        let mut f = filter();
        assert_eq!(
            f.push("Debugger listening on ws://127.0.0.1:1/x\nFor help, see: https://nodejs.org\nhello\n"),
            "hello\n"
        );
        assert_eq!(f.push("Debugger attached.\nDebug me\n"), "Debug me\n");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn notices_split_across_chunks_are_still_dropped() {
        let mut f = filter();
        assert_eq!(f.push("Debug"), "");
        assert_eq!(f.push("ger listening on ws://x"), "");
        assert_eq!(f.push("/y\nnext"), "next");
        assert_eq!(f.push(" line\n"), " line\n");
        // The tail of a dropped line arriving late is dropped too.
        assert_eq!(f.push("For help, see: a"), "");
        assert_eq!(f.push("bc\n"), "");
        assert_eq!(f.push("ok\n"), "ok\n");
    }

    #[test]
    fn text_that_cannot_be_a_notice_is_not_delayed() {
        let mut f = filter();
        // A prompt without a newline shows up at once.
        assert_eq!(f.push("Name: "), "Name: ");
        assert_eq!(f.push("x\n"), "x\n");
        // Something that starts like a notice is released as soon as it
        // stops looking like one.
        assert_eq!(f.push("Deb"), "");
        assert_eq!(f.push("ian rocks"), "Debian rocks");
        assert_eq!(f.push("\n"), "\n");
        // A short line that is only the beginning of a notice is real output.
        assert_eq!(f.push("For\n"), "For\n");
        // What is still undecided when the stream ends is output as well.
        assert_eq!(f.push("Debugger"), "");
        assert_eq!(f.finish(), "Debugger");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn windows_line_endings_do_not_hide_notices() {
        let mut f = filter();
        assert_eq!(f.push("Debugger attached.\r\nreal\r\n"), "real\r\n");
    }

    #[tokio::test]
    async fn output_is_forwarded_until_the_stream_ends() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "node", recorder.clone(), None);
        let (mut writer, reader) = tokio::io::duplex(64);
        let pump = pump_output(
            reader,
            core.clone(),
            OutputCategory::Stderr,
            Some(Box::new(filter())),
        );
        writer.write_all(b"Debugger attached.\nna").await.unwrap();
        writer.write_all("ïve\r\n".as_bytes()).await.unwrap();
        writer.write_all(b"Debugger").await.unwrap();
        drop(writer);
        drain_pumps(vec![pump], Duration::from_secs(5)).await;
        let text: String = recorder
            .events(1)
            .into_iter()
            .map(|event| match event {
                DebugEvent::Output { category, text } => {
                    assert_eq!(category, OutputCategory::Stderr);
                    text
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(text, "naïve\nDebugger");
    }

    #[tokio::test]
    async fn pumps_that_never_end_are_stopped() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "node", recorder.clone(), None);
        let (writer, reader) = tokio::io::duplex(64);
        let pump = pump_output(reader, core, OutputCategory::Stdout, None);
        let started = std::time::Instant::now();
        drain_pumps(vec![pump], Duration::from_millis(50)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(writer);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_and_its_descendants_are_stopped_and_reaped() {
        // A shell that starts a grandchild and then waits for it.
        let mut command = quark_proc::tokio_command("sh");
        command
            .args(["-c", "sleep 300 & echo $!; wait"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut line = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            if stdout.read(&mut byte).await.unwrap() == 0 || byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let grandchild: u32 = String::from_utf8(line).unwrap().trim().parse().unwrap();
        let pid = child.id().unwrap();
        assert!(
            std::path::Path::new(&format!("/proc/{grandchild}")).exists()
                || !cfg!(target_os = "linux")
        );

        stop_child(&mut child, Duration::from_secs(3)).await;
        assert!(child.try_wait().unwrap().is_some(), "the child was reaped");
        // Stopping twice is harmless.
        stop_child(&mut child, Duration::from_millis(10)).await;
        if cfg!(target_os = "linux") {
            for _ in 0..200 {
                if !std::path::Path::new(&format!("/proc/{grandchild}")).exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
            assert!(
                !std::path::Path::new(&format!("/proc/{grandchild}")).exists(),
                "the grandchild survived"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_a_running_child_takes_its_descendants_with_it() {
        let mut command = quark_proc::tokio_command("sh");
        command
            .args(["-c", "trap '' TERM; sleep 300 & echo $!; wait"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = ProcessTree::new(command.spawn().unwrap());
        let mut stdout = child.stdout.take().unwrap();
        let mut line = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            if stdout.read(&mut byte).await.unwrap() == 0 || byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let grandchild: u32 = String::from_utf8(line).unwrap().trim().parse().unwrap();
        assert!(is_alive(grandchild));
        // No orderly stop: the handle just goes away, as it does when a
        // session's task is torn down with the runtime.
        drop(child);
        for _ in 0..300 {
            if !is_alive(grandchild) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!is_alive(grandchild), "the grandchild survived");

        // A child that was stopped properly is left in peace when dropped.
        let mut command = quark_proc::tokio_command("sh");
        command.args(["-c", "exit 0"]);
        let mut child = ProcessTree::new(command.spawn().unwrap());
        assert_eq!(
            stop_child(&mut child, Duration::from_secs(2)).await,
            Some(0)
        );
        drop(child);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn processes_that_ignore_the_request_to_terminate_are_killed() {
        // The shell ignores SIGTERM, and so does everything it starts.
        let mut command = quark_proc::tokio_command("sh");
        command
            .args([
                "-c",
                "trap '' TERM; sleep 300 & echo $!; while :; do sleep 1; done",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut line = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            if stdout.read(&mut byte).await.unwrap() == 0 || byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let grandchild: u32 = String::from_utf8(line).unwrap().trim().parse().unwrap();
        let pid = child.id().unwrap();
        assert!(is_alive(pid) && is_alive(grandchild));

        let started = std::time::Instant::now();
        assert_eq!(
            stop_child(&mut child, Duration::from_millis(200)).await,
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(child.try_wait().unwrap().is_some(), "the child was reaped");
        for _ in 0..200 {
            if !is_alive(grandchild) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!is_alive(pid));
        assert!(!is_alive(grandchild), "the grandchild survived");
    }

    #[cfg(unix)]
    #[test]
    fn descendants_are_listed_children_first() {
        let mut child = quark_proc::command("sh")
            .args(["-c", "sh -c 'sleep 300' & wait"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Give the shells a moment to start their children.
        let mut tree = Vec::new();
        for _ in 0..200 {
            tree = descendants(child.id());
            if tree.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tree.is_empty(), "no descendants found");
        assert!(!tree.contains(&child.id()));
        // Whoever is listed later is not a descendant of who came before.
        for (index, process) in tree.iter().enumerate() {
            assert!(
                !descendants(*process)
                    .iter()
                    .any(|d| tree[index..].contains(d))
            );
        }
        for process in &tree {
            signal(*process, rustix::process::Signal::KILL);
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(descendants(child.id()).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_exits_by_itself_reports_its_code() {
        let mut command = quark_proc::tokio_command("sh");
        command.args(["-c", "exit 7"]);
        let mut child = command.spawn().unwrap();
        let status = wait_child(&mut child, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(status.code(), Some(7));
        assert_eq!(
            stop_child(&mut child, Duration::from_millis(10)).await,
            Some(7)
        );

        let mut command = quark_proc::tokio_command("sh");
        command.args(["-c", "sleep 300"]);
        let mut child = command.spawn().unwrap();
        assert!(
            wait_child(&mut child, Duration::from_millis(30))
                .await
                .is_none()
        );
        stop_child(&mut child, Duration::from_secs(3)).await;
    }
}
