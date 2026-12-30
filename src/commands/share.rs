//! `wtm share` — print a short install note to pass on to a teammate, and
//! copy it to the clipboard when stdout is a terminal.

use std::io::IsTerminal;

use crate::cli::GlobalArgs;
use crate::error::Result;
use crate::update;

const SITE_URL: &str = "https://codenameakshay.github.io/wtm-manager/";

/// The shareable install note printed by `wtm share` and used by the desktop app.
pub fn text() -> String {
    format!(
        "wtm manages Git worktrees: {SITE_URL}\n\
         \n\
         Install on macOS or Linux:\n  \
         {}\n\
         Then add this to ~/.zshrc (use bash instead of zsh in ~/.bashrc):\n  \
         eval \"$(command wtm init zsh)\"\n\
         \n\
         Install on Windows (PowerShell):\n  \
         {}\n\
         Then add this to $PROFILE:\n  \
         wtm init powershell | Out-String | Invoke-Expression",
        update::UNIX_INSTALLER,
        update::WINDOWS_INSTALLER,
    )
}

/// Print the share note to stdout; on a terminal also copy it to the clipboard.
pub fn run(global: &GlobalArgs) -> Result<()> {
    let note = text();
    println!("{note}");

    if std::io::stdout().is_terminal() {
        match crate::clipboard::copy(&note) {
            Ok(_) => {
                if !global.quiet {
                    eprintln!("Copied. Paste it to a teammate.");
                }
            }
            Err(err) => {
                eprintln!(
                    "Could not copy to the clipboard ({err}). Select the text above to copy it."
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_text_matches_template() {
        let expected = format!(
            "wtm manages Git worktrees: https://codenameakshay.github.io/wtm-manager/\n\
             \n\
             Install on macOS or Linux:\n  \
             {}\n\
             Then add this to ~/.zshrc (use bash instead of zsh in ~/.bashrc):\n  \
             eval \"$(command wtm init zsh)\"\n\
             \n\
             Install on Windows (PowerShell):\n  \
             {}\n\
             Then add this to $PROFILE:\n  \
             wtm init powershell | Out-String | Invoke-Expression",
            update::UNIX_INSTALLER,
            update::WINDOWS_INSTALLER,
        );
        assert_eq!(text(), expected);
    }
}
