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
    /// Select this todo on start (set by the TUI when it restarts itself).
    #[arg(long, hide = true)]
    pub select: Option<String>,
    /// This process is a self-restart: say so once in the footer.
    #[arg(long, hide = true)]
    pub restarted: bool,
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
        /// Id of an existing todo that will wait on this new one.
        #[arg(long)]
        blocks: Option<String>,
        /// Tracker link (issue or ticket), http(s).
        #[arg(long)]
        url: Option<String>,
        /// Long-form detail.
        #[arg(long)]
        description: Option<String>,
    },
    /// Make a todo wait on another.
    Block { id: String, blocker: String },
    /// Stop a todo waiting on another.
    Unblock { id: String, blocker: String },
    /// Print everything about one todo.
    Show { id: String },
    /// Set a todo's description: from TEXT, from stdin when piped, or in $EDITOR.
    Describe { id: String, text: Option<String> },
    /// Full-text search: open todos in this list unless --all / --done.
    Search {
        #[arg(required = true, num_args = 1..)]
        words: Vec<String>,
        /// Search every list on this machine.
        #[arg(long)]
        all: bool,
        /// Include done todos.
        #[arg(long)]
        done: bool,
    },
    /// Print the list as a tree.
    Ls,
    /// Mark a todo done.
    Done { id: String },
    /// Delete a todo and its children.
    Rm { id: String },
    /// Move a list from one branch name to another in this repository.
    MoveList { from: String, to: String },
    /// List the agents working on this list.
    Agents {
        /// Include agents that are gone.
        #[arg(long)]
        all: bool,
    },
    /// Release an agent's claim on a todo.
    Unclaim { id: String },
    /// Print this branch's ideas draft (and any brainstorm in progress);
    /// `edit`, `send`, `cancel` and `history` act on it. Also spelled `notes`.
    #[command(alias = "notes")]
    Ideas {
        #[command(subcommand)]
        action: Option<IdeasCommand>,
    },
    /// Shared resources (global): list them, or define, acquire, release, rm, log.
    Resources {
        #[command(subcommand)]
        action: Option<ResourcesCommand>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ResourcesCommand {
    /// Create a resource, or change its slots or description.
    Define {
        name: String,
        /// How many can hold it at once (1 to 64).
        #[arg(long)]
        slots: Option<u32>,
        /// What it is; an empty string clears it.
        #[arg(long)]
        description: Option<String>,
    },
    /// Take a slot as yourself, or queue for one.
    Acquire {
        name: String,
        /// What you need it for, shown to others waiting.
        #[arg(long)]
        purpose: Option<String>,
    },
    /// Give back your hold (or leave the queue); --holder force-releases another's.
    Release {
        name: String,
        /// The holder to release: an agent label or id.
        #[arg(long)]
        holder: Option<String>,
    },
    /// Delete a resource (refused while held).
    Rm { name: String },
    /// Recent resource activity, newest first.
    Log,
}

#[derive(Debug, Subcommand)]
pub enum IdeasCommand {
    /// Edit the draft in $EDITOR.
    Edit,
    /// Send the draft to a new brainstorming agent started in the current
    /// directory (needs hc).
    Send,
    /// Abandon the brainstorm in progress; the draft is unlocked unchanged.
    Cancel,
    /// Past brainstorms, newest first.
    History {
        /// How many to show.
        #[arg(short = 'n', long, default_value_t = 10)]
        n: u32,
    },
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
            matches!(c.command, Some(Command::Add { title, parent: Some(p), .. }) if title == "x" && p == "p1")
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

    #[test]
    fn parses_new_commands() {
        let c = Cli::try_parse_from([
            "tuido",
            "add",
            "x",
            "--blocks",
            "a",
            "--url",
            "https://e.x",
            "--description",
            "d",
        ])
        .unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Add { blocks: Some(b), url: Some(_), description: Some(_), .. }) if b == "a"
        ));
        let c = Cli::try_parse_from(["tuido", "block", "a", "b"]).unwrap();
        assert!(
            matches!(c.command, Some(Command::Block { id, blocker }) if id == "a" && blocker == "b")
        );
        assert!(matches!(
            Cli::try_parse_from(["tuido", "unblock", "a", "b"])
                .unwrap()
                .command,
            Some(Command::Unblock { .. })
        ));
        assert!(matches!(
            Cli::try_parse_from(["tuido", "show", "a"]).unwrap().command,
            Some(Command::Show { .. })
        ));
        assert!(matches!(
            Cli::try_parse_from(["tuido", "describe", "a"])
                .unwrap()
                .command,
            Some(Command::Describe { text: None, .. })
        ));
        assert!(matches!(
            Cli::try_parse_from(["tuido", "describe", "a", "text"])
                .unwrap()
                .command,
            Some(Command::Describe { text: Some(_), .. })
        ));
        let c =
            Cli::try_parse_from(["tuido", "search", "oauth", "secret", "--all", "--done"]).unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Search { words, all: true, done: true }) if words == ["oauth", "secret"]
        ));
        assert!(Cli::try_parse_from(["tuido", "search"]).is_err());
    }

    #[test]
    fn parses_agents_and_unclaim() {
        let c = Cli::try_parse_from(["tuido", "agents", "--all"]).unwrap();
        assert!(matches!(c.command, Some(Command::Agents { all: true })));
        let c = Cli::try_parse_from(["tuido", "unclaim", "abc"]).unwrap();
        assert!(matches!(c.command, Some(Command::Unclaim { id }) if id == "abc"));
    }

    #[test]
    fn parses_resources() {
        let c = Cli::try_parse_from(["tuido", "resources"]).unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Resources { action: None })
        ));
        let c = Cli::try_parse_from([
            "tuido",
            "resources",
            "define",
            "pi",
            "--slots",
            "2",
            "--description",
            "the Pi",
        ])
        .unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Resources {
                action: Some(ResourcesCommand::Define { name, slots: Some(2), description: Some(_) })
            }) if name == "pi"
        ));
        let c =
            Cli::try_parse_from(["tuido", "resources", "acquire", "pi", "--purpose", "x"]).unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Resources {
                action: Some(ResourcesCommand::Acquire {
                    purpose: Some(_),
                    ..
                })
            })
        ));
        let c =
            Cli::try_parse_from(["tuido", "resources", "release", "pi", "--holder", "t1"]).unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Resources {
                action: Some(ResourcesCommand::Release { holder: Some(h), .. })
            }) if h == "t1"
        ));
        for sub in ["rm", "log"] {
            let mut args = vec!["tuido", "resources", sub];
            if sub == "rm" {
                args.push("pi");
            }
            assert!(Cli::try_parse_from(args).is_ok(), "{sub}");
        }
    }

    #[test]
    fn parses_ideas_and_the_notes_alias() {
        for name in ["ideas", "notes"] {
            let c = Cli::try_parse_from(["tuido", name]).unwrap();
            assert!(matches!(c.command, Some(Command::Ideas { action: None })));
        }
        let c = Cli::try_parse_from(["tuido", "notes", "edit"]).unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Ideas {
                action: Some(IdeasCommand::Edit)
            })
        ));
        let c = Cli::try_parse_from(["tuido", "ideas", "history", "-n", "3"]).unwrap();
        assert!(matches!(
            c.command,
            Some(Command::Ideas {
                action: Some(IdeasCommand::History { n: 3 })
            })
        ));
        for sub in ["send", "cancel"] {
            assert!(Cli::try_parse_from(["tuido", "ideas", sub]).is_ok());
        }
    }

    #[test]
    fn parses_hidden_restart_flags() {
        let c = Cli::try_parse_from(["tuido", "--select", "abc", "--restarted"]).unwrap();
        assert!(c.command.is_none());
        assert_eq!(c.select.as_deref(), Some("abc"));
        assert!(c.restarted);
    }
}
