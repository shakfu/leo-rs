//! vim's `:!cmd` and `:[range]!cmd`.
//!
//! The command runs beside the editor, not in place of it: a front end in
//! raw mode has no Ctrl-c signal, so a blocking run of a command that hangs
//! could only be ended by killing the editor, unsaved work and all.
//!
//! Only a typed `:` line reaches this. Nothing an outline or an MCP client
//! holds may start a command.

use super::*;
use crate::substitute::Addr;
use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::Duration;

/// Bytes kept of each of a command's streams. A filter with more is refused.
const OUTPUT_CAP: usize = 1 << 20;
/// How often a front end looks at a running command.
const POLL: Duration = Duration::from_millis(50);

/// A running command.
pub(super) struct Job {
    child: Child,
    cmd: String,
    stdout: Stream,
    stderr: Stream,
    filter: Option<Filter>,
}

/// The lines a filter replaces, and the body they were taken from.
struct Filter {
    v: leolib::VnodeId,
    body: String,
    first: usize,
    last: usize,
}

/// One of the command's streams, read whole on a thread.
struct Stream {
    receive: Receiver<Vec<u8>>,
    bytes: Option<Vec<u8>>,
}

impl Stream {
    fn read(pipe: impl Read + Send + 'static) -> Stream {
        let (send, receive) = channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            // One byte past the cap says the output was longer. Dropping the
            // pipe there ends a command that would write forever.
            let _ = pipe.take(OUTPUT_CAP as u64 + 1).read_to_end(&mut bytes);
            let _ = send.send(bytes);
        });
        Stream {
            receive,
            bytes: None,
        }
    }

    /// True once the stream has ended.
    fn done(&mut self) -> bool {
        if self.bytes.is_none() {
            self.bytes = match self.receive.try_recv() {
                Ok(bytes) => Some(bytes),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Vec::new()),
            };
        }
        self.bytes.is_some()
    }

    /// The bytes kept, and whether there were more.
    fn take(&mut self) -> (Vec<u8>, bool) {
        let mut bytes = self.bytes.take().unwrap_or_default();
        let over = bytes.len() > OUTPUT_CAP;
        bytes.truncate(OUTPUT_CAP);
        (bytes, over)
    }
}

impl Drop for Job {
    /// A command still running is stopped, with whatever it started.
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return;
        }
        // `kill` the program, as the workspace has no `unsafe` for `killpg`.
        #[cfg(unix)]
        let _ = Command::new("kill")
            .args(["-TERM", "--", &format!("-{}", self.child.id())])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn shell(cmd: &str) -> Command {
    #[cfg(windows)]
    let (program, flag) = ("cmd", "/C");
    #[cfg(not(windows))]
    let (program, flag) = ("sh", "-c");
    let mut command = Command::new(program);
    command.arg(flag).arg(cmd);
    // A group of its own, so stopping the command stops what it started.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command
}

/// `path` as one word of a shell command.
fn quote(path: &str) -> String {
    match cfg!(windows) {
        true => format!("\"{path}\""),
        false => format!("'{}'", path.replace('\'', "'\\''")),
    }
}

/// vim's `%`: each becomes `file`, quoted. `\%` is a `%`.
fn expand(cmd: &str, file: Option<&str>) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'%') => {
                chars.next();
                out.push('%');
            }
            '%' => match file {
                Some(file) => out.push_str(&quote(file)),
                None => {
                    return Err("% needs a node in an external file; \\% is a plain %".to_string())
                }
            },
            c => out.push(c),
        }
    }
    Ok(out)
}

fn lines_of(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines().map(str::to_string).collect()
}

fn outcome(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("returned {code}"),
        None => "was stopped by a signal".to_string(),
    }
}

impl App {
    /// `:!cmd` runs `cmd` and shows what it wrote. With a range, or from
    /// VISUAL, the lines are its input and its output replaces them.
    pub(super) fn shell_command(&mut self, range: Option<(Addr, Addr)>, cmd: &str) {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            self.message = "usage: :[range]!command".to_string();
            return;
        }
        if let Some(job) = &self.shell {
            self.message = format!("`{}` is running: Ctrl-c stops it", job.cmd);
            return;
        }
        let o = self.outline();
        let file = match cmd.contains('%') {
            true => leolib::goto::find_root(o, &self.current).map(|root| o.full_path(&root)),
            false => None,
        };
        let cmd = match expand(cmd, file.as_deref()) {
            Ok(cmd) => cmd,
            Err(e) => {
                self.message = e;
                return;
            }
        };
        let row = self.editor.cursor.0;
        let rows = match (range, self.editor.visual) {
            (Some(_), _) => {
                match crate::substitute::resolve_range(range, row, self.body_line_count()) {
                    Ok(rows) => Some(rows),
                    Err(e) => {
                        self.message = e;
                        return;
                    }
                }
            }
            (None, Some((anchor, _))) => Some((anchor.0.min(row), anchor.0.max(row))),
            (None, None) => None,
        };
        if rows.is_some() && self.refuse_read_only() {
            return;
        }
        let mut command = shell(&cmd);
        // Where the outline's relative paths start, as a language server's
        // workspace is.
        let file_name = &self.outline().file_name;
        if let Some(dir) = std::path::absolute(file_name)
            .ok()
            .filter(|_| !file_name.is_empty())
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        {
            command.current_dir(dir);
        }
        command
            .stdin(match rows {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                self.message = format!("!{cmd}: {e}");
                return;
            }
        };
        let filter = rows.map(|(first, last)| {
            let lines = self.body_buffer();
            let mut input = lines[first..=last].join("\n");
            input.push('\n');
            // On a thread: a command that writes before it has read all of
            // its input would otherwise fill both pipes and stop.
            let mut stdin = child.stdin.take().expect("piped");
            std::thread::spawn(move || {
                let _ = stdin.write_all(input.as_bytes());
            });
            Filter {
                v: self.current.v,
                body: self.current.b(self.outline()).to_string(),
                first,
                last,
            }
        });
        self.message = format!("running: {cmd}");
        self.shell = Some(Job {
            stdout: Stream::read(child.stdout.take().expect("piped")),
            stderr: Stream::read(child.stderr.take().expect("piped")),
            child,
            cmd,
            filter,
        });
    }

    /// Ctrl-c: stop the running command. False if none is running.
    pub(super) fn stop_shell(&mut self) -> bool {
        let Some(job) = self.shell.take() else {
            return false;
        };
        self.message = format!("stopped: {}", job.cmd);
        self.log_message();
        true
    }

    pub(super) fn shell_poll_after(&self) -> Option<Duration> {
        self.shell.as_ref().map(|_| POLL)
    }

    /// True while a `:!` command runs.
    pub fn shell_running(&self) -> bool {
        self.shell.is_some()
    }

    /// Act on the command's end, if it has ended. True if it had.
    pub(super) fn poll_shell(&mut self) -> bool {
        let Some(job) = self.shell.as_mut() else {
            return false;
        };
        // Both streams first: a command can end with output still unread.
        if !(job.stdout.done() & job.stderr.done()) {
            return false;
        }
        let status = match job.child.try_wait() {
            Ok(Some(status)) => status,
            Ok(None) => return false,
            Err(e) => {
                let job = self.shell.take().expect("checked");
                self.message = format!("!{}: {e}", job.cmd);
                self.log_message();
                return true;
            }
        };
        let mut job = self.shell.take().expect("checked");
        let (stdout, over) = job.stdout.take();
        let (stderr, _) = job.stderr.take();
        match job.filter.take() {
            Some(filter) => self.finish_filter(&job.cmd, filter, status, stdout, over, &stderr),
            None => {
                let mut lines = lines_of(&stdout);
                lines.extend(lines_of(&stderr));
                if over {
                    lines.push(format!("output cut at {OUTPUT_CAP} bytes"));
                }
                if !status.success() {
                    lines.push(format!("`{}` {}", job.cmd, outcome(status)));
                }
                self.show_output(&job.cmd, lines);
            }
        }
        true
    }

    /// Replace the filter's lines with `stdout`, unless the command failed
    /// or the body changed while it ran.
    fn finish_filter(
        &mut self,
        cmd: &str,
        filter: Filter,
        status: ExitStatus,
        stdout: Vec<u8>,
        over: bool,
        stderr: &[u8],
    ) {
        let mut said = lines_of(stderr);
        let unchanged = self.current.v == filter.v
            && self.buffer.is_none()
            && self.current.b(self.outline()) == filter.body;
        let refused = if !status.success() {
            Some(outcome(status))
        } else if over {
            Some(format!("wrote more than {OUTPUT_CAP} bytes"))
        } else if !unchanged {
            Some("ended after the body changed".to_string())
        } else {
            None
        };
        let text = match (refused, String::from_utf8(stdout)) {
            (None, Ok(text)) => text,
            (why, _) => {
                let why = why.unwrap_or_else(|| "wrote text that is not UTF-8".to_string());
                said.push(format!("`{cmd}` {why}: the body is unchanged"));
                return self.show_output(cmd, said);
            }
        };
        let mut lines = self.body_buffer();
        // No output deletes the lines, as in vim.
        let new: Vec<String> = text.lines().map(str::to_string).collect();
        let count = filter.last - filter.first + 1;
        lines.splice(filter.first..=filter.last, new);
        if lines.is_empty() {
            lines.push(String::new());
        }
        self.commit_body(&lines);
        self.editor.cursor = (filter.first, 0);
        self.editor.clamp(&lines);
        self.scroll_to_cursor();
        for line in said {
            self.log(line);
        }
        self.message = format!("{} filtered through {cmd}", plural(count, "line"));
        self.log_message();
    }

    /// One line goes to the status line; more open as `:messages` does,
    /// unless something is being typed. Every line is in `:messages`.
    fn show_output(&mut self, cmd: &str, lines: Vec<String>) {
        for line in &lines {
            self.log(line.clone());
        }
        match lines.len() {
            0 => {
                self.message = format!("`{cmd}` wrote nothing");
                self.log_message();
            }
            1 => self.message = lines[0].clone(),
            n if self.mode != Mode::Normal => {
                self.message = format!("`{cmd}` wrote {n} lines: :messages shows them")
            }
            _ => {
                self.overlay = Some((format!("!{cmd}"), lines));
                self.help_scroll = 0;
                self.mode = Mode::Help;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    fn app(body: &str) -> App {
        let mut doc = Document::new_empty("");
        let root = doc.outline().root_position().unwrap();
        doc.set_body(&root, body);
        doc.clear_undo();
        App::new(doc)
    }

    /// Poll until the command ends, as a front end's ticks would.
    fn wait(app: &mut App) {
        let start = Instant::now();
        while app.shell_running() {
            assert!(start.elapsed() < Duration::from_secs(20), "still running");
            app.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn run(app: &mut App, line: &str) {
        app.run_command_line(line);
        wait(app);
    }

    fn body(app: &App) -> String {
        app.current.b(app.outline()).to_string()
    }

    #[test]
    fn one_line_of_output_goes_to_the_status_line() {
        let mut app = app("");
        run(&mut app, "!echo hello");
        assert_eq!(app.message, "hello");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.messages, ["hello"]);
    }

    #[test]
    fn several_lines_open_as_messages_does() {
        let mut app = app("");
        run(&mut app, "!echo one; echo two >&2");
        assert_eq!(app.mode, Mode::Help);
        let (title, lines) = app.overlay.clone().unwrap();
        assert_eq!(title, "!echo one; echo two >&2");
        assert_eq!(lines, ["one", "two"]);
    }

    #[test]
    fn output_arriving_while_a_line_is_typed_does_not_take_the_mode() {
        let mut app = app("");
        app.run_command_line("!echo one; echo two");
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        wait(&mut app);
        assert_eq!(app.mode, Mode::Command);
        assert!(app.message.contains(":messages"), "{}", app.message);
        assert_eq!(app.messages, ["one", "two"]);
    }

    #[test]
    fn a_failure_is_named_with_its_status() {
        let mut app = app("");
        run(&mut app, "!exit 3");
        assert_eq!(app.message, "`exit 3` returned 3");
        run(&mut app, "!true");
        assert_eq!(app.message, "`true` wrote nothing");
        run(&mut app, "!");
        assert!(app.message.starts_with("usage:"), "{}", app.message);
    }

    #[test]
    fn a_range_is_filtered_as_one_undo_step() {
        let mut app = app("c\nb\na\n");
        run(&mut app, "%!sort");
        assert_eq!(body(&app), "a\nb\nc\n");
        assert_eq!(app.message, "3 lines filtered through sort");
        app.run_command_line("undo");
        assert_eq!(body(&app), "c\nb\na\n");
        run(&mut app, "2,3!tr a-z A-Z");
        assert_eq!(body(&app), "c\nB\nA\n");
        assert_eq!(app.editor.cursor, (1, 0));
        // More lines out than in, and none at all.
        run(&mut app, "1!printf 'x\\ny\\n'");
        assert_eq!(body(&app), "x\ny\nB\nA\n");
        run(&mut app, "1,2!true");
        assert_eq!(body(&app), "B\nA\n");
        run(&mut app, "9!cat");
        assert_eq!(app.message, "no line 9; the body has 2");
    }

    #[test]
    fn the_visual_lines_are_filtered() {
        let mut app = app("b\na\nz\n");
        app.focus = Focus::Body;
        for c in ['V', 'j', ':'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        for c in "!sort".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        wait(&mut app);
        assert_eq!(body(&app), "a\nb\nz\n");
    }

    #[test]
    fn a_failed_filter_leaves_the_body() {
        let mut app = app("keep\n");
        run(&mut app, "%!echo lost; echo why >&2; exit 1");
        assert_eq!(body(&app), "keep\n");
        let (_, lines) = app.overlay.clone().unwrap();
        assert_eq!(
            lines,
            [
                "why",
                "`echo lost; echo why >&2; exit 1` returned 1: the body is unchanged"
            ]
        );
    }

    #[test]
    fn a_filter_that_ends_after_an_edit_leaves_the_body() {
        let mut app = app("b\na\n");
        app.run_command_line("%!sleep 0.2; sort");
        let p = app.current.clone();
        app.doc.set_body(&p, "edited\n");
        wait(&mut app);
        assert_eq!(body(&app), "edited\n");
        assert!(
            app.message.contains("after the body changed"),
            "{}",
            app.message
        );
    }

    #[test]
    fn output_past_the_cap_ends_the_command_and_is_not_a_body() {
        let mut app = app("keep\n");
        run(&mut app, "%!yes");
        assert_eq!(body(&app), "keep\n");
        assert!(
            app.message.contains("the body is unchanged"),
            "{}",
            app.message
        );
    }

    #[test]
    fn ctrl_c_stops_the_command_and_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("mark");
        let mut app = app("");
        // A pipeline, so the shell cannot replace itself with `sleep`.
        app.run_command_line(&format!("!sleep 1 && touch {} | cat", mark.display()));
        app.run_command_line("!echo second");
        assert!(app.message.contains("is running"), "{}", app.message);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.shell_running());
        assert!(app.message.starts_with("stopped: sleep"), "{}", app.message);
        // The key stopped the command and did not go on to ask about quitting.
        assert_eq!(app.mode, Mode::Normal);
        assert!(!app.quit);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!mark.exists(), "the sleep outlived its shell");
    }

    #[test]
    fn percent_is_the_nodes_external_file() {
        let dir = tempfile::tempdir().unwrap();
        let leo = dir.path().join("it's.leo");
        let mut doc = Document::new_empty(&leo.to_string_lossy());
        let root = doc.outline().root_position().unwrap();
        doc.set_headline(&root, "@clean x y.py");
        let mut app = App::new(doc);
        run(&mut app, "!echo %");
        let file = dir.path().join("x y.py");
        assert_eq!(app.message, file.to_string_lossy());
        // The command runs in the outline's directory.
        run(&mut app, "!pwd -P");
        let here = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(app.message, here.to_string_lossy());
    }

    #[test]
    fn percent_without_a_file_is_refused_and_an_escaped_one_is_kept() {
        let mut app = app("");
        run(&mut app, "!echo %");
        assert!(app.message.starts_with("% needs"), "{}", app.message);
        run(&mut app, "!date +\\%Y | wc -c");
        assert_eq!(app.message.trim(), "5");
        assert_eq!(
            expand("a \\% b % c", Some("it's")).unwrap(),
            "a % b 'it'\\''s' c"
        );
    }
}
