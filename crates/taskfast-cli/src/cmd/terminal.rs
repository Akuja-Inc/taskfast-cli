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
        self.stdin && self.stdout && self.stderr
    }

    pub(crate) fn prompt_blocked(self) -> bool {
        self.stdin && self.stdout && !self.stderr
    }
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
    use super::Terminal;

    #[test]
    fn the_two_predicates_over_every_stream_combination() {
        for bits in 0u8..8 {
            let terminal = Terminal {
                stdin: bits & 1 != 0,
                stdout: bits & 2 != 0,
                stderr: bits & 4 != 0,
            };
            let all = bits == 7;
            let only_stderr_redirected = bits == 3;
            assert_eq!(terminal.interactive(), all, "{terminal:?}");
            assert_eq!(
                terminal.prompt_blocked(),
                only_stderr_redirected,
                "{terminal:?}"
            );
            assert!(
                !(terminal.interactive() && terminal.prompt_blocked()),
                "{terminal:?}"
            );
        }
    }
}
