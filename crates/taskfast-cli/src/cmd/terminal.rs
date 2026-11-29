// SPDX-License-Identifier: MIT
use std::io::{self, IsTerminal};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Terminal {
    pub(crate) stdin: bool,
    pub(crate) stdout: bool,
    pub(crate) stderr: bool,
}

impl Terminal {
    pub(crate) fn detect() -> Self {
        Self {
            stdin: io::stdin().is_terminal(),
            stdout: io::stdout().is_terminal(),
            stderr: io::stderr().is_terminal(),
        }
    }

    pub(crate) fn interactive(self) -> bool {
        interactive_with(self.stdin, self.stdout, self.stderr)
    }

    pub(crate) fn prompt_blocked(self) -> bool {
        prompt_blocked_with(self.stdin, self.stdout, self.stderr)
    }
}

pub(crate) fn interactive_with(stdin: bool, stdout: bool, stderr: bool) -> bool {
    stdin && stdout && stderr
}

pub(crate) fn prompt_blocked_with(stdin: bool, stdout: bool, stderr: bool) -> bool {
    stdin && stdout && !stderr
}

pub(crate) fn is_interactive() -> bool {
    Terminal::detect().interactive()
}

pub(crate) fn dialoguer_err(e: dialoguer::Error) -> io::Error {
    match e {
        dialoguer::Error::IO(io) => io,
    }
}

#[cfg(test)]
mod tests {
    use super::{interactive_with, prompt_blocked_with};

    #[test]
    fn only_a_redirected_stderr_blocks_a_prompt_that_would_otherwise_show() {
        for bits in 0u8..8 {
            let (stdin, stdout, stderr) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
            assert_eq!(
                prompt_blocked_with(stdin, stdout, stderr),
                stdin && stdout && !stderr,
                "stdin={stdin} stdout={stdout} stderr={stderr}"
            );
            assert!(
                !(interactive_with(stdin, stdout, stderr)
                    && prompt_blocked_with(stdin, stdout, stderr))
            );
        }
    }

    #[test]
    fn interactive_needs_every_prompt_surface() {
        for bits in 0u8..8 {
            let (stdin, stdout, stderr) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
            assert_eq!(
                interactive_with(stdin, stdout, stderr),
                bits == 7,
                "stdin={stdin} stdout={stdout} stderr={stderr}"
            );
        }
    }
}
