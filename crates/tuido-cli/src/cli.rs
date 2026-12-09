//! Command-line arguments.

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Shared todo list for agents and humans, per repository and branch"
)]
pub struct Cli {
    /// Use this branch's list instead of the current branch's.
    #[arg(short, long, global = true)]
    pub branch: Option<String>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create ~/.tuido (or $TUIDO_HOME) and print where things live.
    Init,
    /// Add a todo.
    Add {
        title: String,
        /// Id (or unique id suffix) of the parent todo.
        #[arg(long)]
        parent: Option<String>,
    },
    /// Print the list as a tree.
    Ls,
    /// Mark a todo done.
    Done { id: String },
    /// Delete a todo and its children.
    Rm { id: String },
    /// Move a list from one branch name to another in this repository.
    MoveList { from: String, to: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_all_commands() {
        assert!(Cli::try_parse_from(["tuido"]).unwrap().command.is_none());
        let c = Cli::try_parse_from(["tuido", "add", "x", "--parent", "p1"]).unwrap();
        assert!(
            matches!(c.command, Some(Command::Add { title, parent: Some(p) }) if title == "x" && p == "p1")
        );
        let c = Cli::try_parse_from(["tuido", "move-list", "old", "new"]).unwrap();
        assert!(
            matches!(c.command, Some(Command::MoveList { from, to }) if from == "old" && to == "new")
        );
        for cmd in [
            vec!["tuido", "init"],
            vec!["tuido", "ls"],
            vec!["tuido", "done", "a"],
            vec!["tuido", "rm", "a"],
        ] {
            assert!(Cli::try_parse_from(cmd).unwrap().command.is_some());
        }
    }

    #[test]
    fn branch_is_global() {
        let c = Cli::try_parse_from(["tuido", "ls", "--branch", "feat/x"]).unwrap();
        assert_eq!(c.branch.as_deref(), Some("feat/x"));
        let c = Cli::try_parse_from(["tuido", "-b", "main"]).unwrap();
        assert_eq!(c.branch.as_deref(), Some("main"));
    }
}
