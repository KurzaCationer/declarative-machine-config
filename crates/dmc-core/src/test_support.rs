use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::command::{CommandOutput, CommandRunner, CommandSpec};
use crate::error::{CoreError, Result};

type Handler = Box<dyn Fn(&CommandSpec) -> CommandOutput + Send + Sync>;

/// Scriptable `CommandRunner` fake for Layer 2 unit tests across all crates.
#[derive(Default)]
pub struct FakeCommandRunner {
    available: Mutex<BTreeSet<String>>,
    recorded: Mutex<Vec<CommandSpec>>,
    exact_queues: Mutex<BTreeMap<String, VecDeque<CommandOutput>>>,
    handlers: Mutex<Vec<Handler>>,
}

impl FakeCommandRunner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_binaries<I, S>(self, binaries: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut avail = self.available.lock().unwrap();
        for b in binaries {
            avail.insert(b.into());
        }
        drop(avail);
        self
    }

    pub fn set_available(&self, binary: impl Into<String>, present: bool) {
        let mut avail = self.available.lock().unwrap();
        let name = binary.into();
        if present {
            avail.insert(name);
        } else {
            avail.remove(&name);
        }
    }

    pub fn stub_exact(&self, display_line: impl Into<String>, output: CommandOutput) {
        self.exact_queues
            .lock()
            .unwrap()
            .entry(display_line.into())
            .or_default()
            .push_back(output);
    }

    pub fn stub_handler<F>(&self, f: F)
    where
        F: Fn(&CommandSpec) -> CommandOutput + Send + Sync + 'static,
    {
        self.handlers.lock().unwrap().push(Box::new(f));
    }

    pub fn recorded(&self) -> Vec<CommandSpec> {
        self.recorded.lock().unwrap().clone()
    }

    pub fn recorded_lines(&self) -> Vec<String> {
        self.recorded()
            .into_iter()
            .map(|c| c.display_line())
            .collect()
    }
}

impl CommandRunner for FakeCommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        self.recorded.lock().unwrap().push(spec.clone());
        let line = spec.display_line();
        if let Some(queue) = self.exact_queues.lock().unwrap().get_mut(&line)
            && let Some(out) = queue.pop_front()
        {
            return Ok(out);
        }
        let handlers = self.handlers.lock().unwrap();
        if let Some(h) = handlers.last() {
            return Ok(h(spec));
        }
        Err(CoreError::Command(format!(
            "unstubbed fake command: {line}"
        )))
    }

    fn which(&self, program: &str) -> Option<PathBuf> {
        if self.available.lock().unwrap().contains(program) {
            Some(PathBuf::from(format!("/fake/bin/{program}")))
        } else {
            None
        }
    }
}
