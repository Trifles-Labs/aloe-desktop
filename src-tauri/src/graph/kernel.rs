//! The processes graph cells run in: one Python and one Node process per open graph, started when
//! first needed and kept, so cells share state the way notebook cells do.
//!
//! Each runs a small worker (worker.py, worker.cjs) that answers one JSON message per line. The
//! interpreter is whatever this computer has; Aloe ships none.

use serde_json::{json, Value};
use std::{path::{Path, PathBuf}, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::mpsc,
};

use super::doc::Language;
use crate::shell::{hide_command_window, shell_cwd};

const PYTHON_WORKER: &str = include_str!("worker.py");
const NODE_WORKER: &str = include_str!("worker.cjs");
/// Messages waiting to be read. Past this a cell printing in a tight loop waits, instead of
/// filling memory.
const QUEUE: usize = 1_024;

pub struct Kernel {
    child: Child,
    stdin: ChildStdin,
    pub events: mpsc::Receiver<Value>,
}

/// The project's own virtualenv, nearest folder first.
fn virtualenv(folders: &[PathBuf]) -> Option<PathBuf> {
    let python = if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" };
    folders.iter().flat_map(|dir| [".venv", "venv"].map(|name| dir.join(name).join(python))).find(|path| path.is_file())
}

/// Runs the first of `names` this computer has. Elsewhere than Windows that goes through a login
/// shell, like Aloe's other commands: an app opened from the desktop doesn't get the user's PATH.
fn first_installed(names: &[&str], args: &[&str], install: &str) -> Result<Command, String> {
    #[cfg(windows)]
    {
        let name = names.iter().find(|name| crate::skills::find_program(name).is_some()).ok_or_else(|| format!("{install} isn't installed or on PATH."))?;
        let mut command = Command::new(name);
        command.args(args);
        Ok(command)
    }
    #[cfg(not(windows))]
    {
        let script = format!(
            "for p in {}; do if command -v \"$p\" >/dev/null 2>&1; then exec \"$p\" \"$@\"; fi; done; echo '{install} is not installed or not on PATH.' >&2; exit 127",
            names.join(" ")
        );
        let mut command = Command::new("sh");
        command.args(["-lc", &script, "sh"]).args(args);
        Ok(command)
    }
}

impl Kernel {
    /// `folders`: the graph's own folder first, then the granted folders above it.
    pub fn start(language: Language, folders: &[PathBuf]) -> Result<Self, String> {
        let mut command = match language {
            Language::Python => {
                let args = ["-u", "-c", PYTHON_WORKER];
                match virtualenv(folders) {
                    Some(python) => {
                        let mut command = Command::new(shell_cwd(&python));
                        command.args(args);
                        command
                    }
                    None => first_installed(if cfg!(windows) { &["python", "python3", "py"] } else { &["python3", "python"] }, &args, "Python 3")?,
                }
            }
            Language::JavaScript => first_installed(&["node"], &["-e", NODE_WORKER], "Node.js")?,
            _ => return Err("This kind of cell has no kernel.".to_string()),
        };
        let cwd = folders.first().ok_or("The graph has no folder.")?;
        command.current_dir(shell_cwd(cwd)).env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        own_group(&mut command);
        hide_command_window(&mut command);

        let mut child = command.spawn().map_err(|e| format!("Could not start {}: {e}", language.id()))?;
        let stdin = child.stdin.take().ok_or("The kernel has no input.")?;
        let (sender, events) = mpsc::channel(QUEUE);
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(read_messages(stdout, sender.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(read_text(stderr, sender, "stdout"));
        }
        Ok(Self { child, stdin, events })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn send(&mut self, message: &Value) -> Result<(), String> {
        let line = format!("{message}\n");
        let gone = |_| "The kernel stopped.".to_string();
        self.stdin.write_all(line.as_bytes()).await.map_err(gone)?;
        self.stdin.flush().await.map_err(gone)
    }

    /// A cell's value as JSON, to hand to a cell in another language.
    pub async fn export(&mut self, cell: &str) -> Result<Value, String> {
        self.send(&json!({ "op": "export", "cell": cell })).await?;
        while let Some(event) = self.events.recv().await {
            if event["type"] == "exported" {
                return match event["json"].as_str() {
                    Some(text) => serde_json::from_str(text).map_err(|e| e.to_string()),
                    None => Err(event["error"].as_str().unwrap_or("unknown error").to_string()),
                };
            }
        }
        Err("the kernel stopped".to_string())
    }
}

/// Its own process group, so stopping it also stops what it started.
pub fn own_group(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(not(unix))]
    let _ = command;
}

/// Ends a process and everything under it. Blocking, so it also works while the app is exiting.
pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new("taskkill");
        command.args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(0x0800_0000);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = std::process::Command::new("kill");
        command.args(["-KILL", "--", &format!("-{pid}")]);
        command
    };
    let _ = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

async fn read_messages(stdout: impl AsyncRead + Unpin, sender: mpsc::Sender<Value>) {
    let mut lines = BufReader::new(stdout).split(b'\n');
    while let Ok(Some(line)) = lines.next_segment().await {
        // A line that isn't ours came from a program the cell started with this stdout.
        let event = serde_json::from_slice::<Value>(&line)
            .ok()
            .filter(|value| value["type"].is_string())
            .unwrap_or_else(|| json!({ "type": "stream", "name": "stdout", "text": format!("{}\n", String::from_utf8_lossy(&line)) }));
        if sender.send(event).await.is_err() {
            break;
        }
    }
}

/// Plain output as stream events.
pub async fn read_text(mut pipe: impl AsyncRead + Unpin, sender: mpsc::Sender<Value>, name: &'static str) {
    let mut chunk = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    while let Ok(count) = pipe.read(&mut chunk).await {
        if count == 0 {
            break;
        }
        pending.extend_from_slice(&chunk[..count]);
        // Hold back a character split across two reads.
        let end = match std::str::from_utf8(&pending) {
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            _ => pending.len(),
        };
        let text = String::from_utf8_lossy(&pending[..end]).into_owned();
        pending.drain(..end);
        if !text.is_empty() && sender.send(json!({ "type": "stream", "name": name, "text": text })).await.is_err() {
            return;
        }
    }
    if !pending.is_empty() {
        let _ = sender.send(json!({ "type": "stream", "name": name, "text": String::from_utf8_lossy(&pending) })).await;
    }
}

/// The folder the graph is in and those above it, as far as the user granted.
pub fn granted_folders(path: &Path, is_granted: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    path.ancestors().skip(1).take_while(|dir| is_granted(dir)).map(Path::to_path_buf).collect()
}
