use std::io::{self, Write};

use dmc_core::{CoreError, Result};

/// Seam for prompting before bootstrapping a missing package manager (`paru`/`yay`, `scoop`, `choco`).
pub trait BootstrapPrompter: Send + Sync {
    fn confirm_bootstrap(&self, tool: &str, command_preview: &str) -> Result<bool>;
}

#[derive(Debug, Default)]
pub struct DefaultBootstrapPrompter;

impl BootstrapPrompter for DefaultBootstrapPrompter {
    fn confirm_bootstrap(&self, tool: &str, command_preview: &str) -> Result<bool> {
        let mut stderr = io::stderr().lock();
        writeln!(
            stderr,
            "\nPackage manager '{tool}' is not installed, but is declared by this Machine."
        )
        .map_err(|e| CoreError::io("stderr", e))?;
        write!(
            stderr,
            "Bootstrap '{tool}' now by running `{command_preview}`? [y/N]: "
        )
        .map_err(|e| CoreError::io("stderr", e))?;
        stderr.flush().map_err(|e| CoreError::io("stderr", e))?;

        let mut line = String::new();
        if io::stdin()
            .read_line(&mut line)
            .map_err(|e| CoreError::io("stdin", e))?
            == 0
        {
            return Ok(false);
        }
        let answer = line.trim().to_ascii_lowercase();
        Ok(answer == "y" || answer == "yes")
    }
}

pub fn declined_bootstrap_error(tool: &str, command_preview: &str) -> CoreError {
    CoreError::Provider {
        provider: tool.to_string(),
        resource_id: tool.to_string(),
        message: format!(
            "bootstrap of '{tool}' was declined; install it manually or re-run `{command_preview}` when ready"
        ),
    }
}
