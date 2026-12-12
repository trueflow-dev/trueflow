use clap::{ArgGroup, Parser, Subcommand};

use crate::block::BlockKind;
use crate::build_info;
use crate::commands::feedback::FeedbackFormat;
use crate::commands::review::ReviewTarget;
use crate::feedback_since::FeedbackSinceExpr;
use crate::focus::ReviewDuration;
use crate::github::PullRequestRef;
use crate::logging::LoggingMode;
use crate::repo_path::RepoPath;
use crate::review_pass::ReviewPass;
use crate::store::{ReviewCheck, StoreBackendKind, Verdict};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TuiReviewMode {
    Blocks,
    Declarations,
}

#[derive(Parser)]
#[command(name = "trueflow")]
#[command(version = build_info::VERSION, long_version = build_info::LONG_VERSION)]
#[command(about = "Semantic review for the agent era", long_about = None)]
#[command(after_help = build_info::HELP_FOOTER)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,

    /// Storage backend (`turso` or `jsonl`); defaults to [store].backend, else
    /// `turso`
    #[arg(long, value_enum, env = "TRUEFLOW_STORE_BACKEND", global = true)]
    pub store_backend: Option<StoreBackendKind>,

    /// Review store file path; overrides [store].path and the backend's default
    /// path
    #[arg(long, value_name = "PATH", env = "TRUEFLOW_STORE_PATH", global = true)]
    pub store_path: Option<PathBuf>,

    /// Enable verbose debug logging
    #[arg(long)]
    pub debug: bool,

    #[arg(
        long,
        value_enum,
        default_value_t = LoggingMode::File,
        hide = true
    )]
    pub logging_mode: LoggingMode,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Mark a review target with a verdict
    Mark {
        /// Hash of the block, file, or directory to mark (`hash` in
        /// `scan --json`; directory hashes come from `scan --json --tree`)
        #[arg(long)]
        fingerprint: String,

        /// Verdict: approved, rejected, comment
        #[arg(long, default_value_t = Verdict::Approved)]
        verdict: Verdict,

        /// Check type: review, security, style, etc.
        #[arg(long, default_value_t = ReviewCheck::review())]
        check: ReviewCheck,

        /// Free-text note stored with the verdict
        #[arg(long)]
        note: Option<String>,

        /// File or directory the hash belongs to; the mark covers that path
        /// only
        #[arg(long)]
        path: Option<RepoPath>,

        /// With `--path`, the block's 0-indexed `start_line` (as in
        /// `review --json`); picks one of several identical blocks in the file
        #[arg(long)]
        line: Option<u32>,

        /// Internal scoped comment line span start (0-indexed, inclusive)
        #[arg(long, hide = true, requires = "comment_scope_end")]
        comment_scope_start: Option<u32>,

        /// Internal scoped comment line span end (0-indexed, exclusive)
        #[arg(long, hide = true, requires = "comment_scope_start")]
        comment_scope_end: Option<u32>,

        /// Internal scoped comment context
        #[arg(long, hide = true)]
        comment_context: Option<String>,

        /// Internal serialized comment anchor JSON
        #[arg(long, hide = true)]
        comment_anchor_json: Option<String>,

        /// Mark the block's deletion, not its content. REVISION is the head of
        /// the comparison that removed the block (`HEAD` for `--target main`
        /// and worktree reviews). `review --json` marks such blocks
        /// `"change": "deleted"`.
        #[arg(long, value_name = "REVISION")]
        deleted_in: Option<String>,

        /// Suppress output for UI usage
        #[arg(long)]
        quiet: bool,
    },
    /// Fail if any block changed against main is unreviewed (for CI); lists
    /// them on stderr
    Check,
    /// Scan the current directory and print each file's blocks and hashes
    Scan {
        /// Output JSON
        #[arg(long)]
        json: bool,

        /// Output the full Merkle tree
        #[arg(long, requires = "json")]
        tree: bool,
    },
    /// List unreviewed blocks (use `tui` to review them interactively)
    Review {
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,

        /// Review every block under the current directory, ignoring git status
        #[arg(long)]
        all: bool,

        /// Review targets such as `dirty` (default), `main`, `file:src/lib.rs`,
        /// `dir:src`, or `rev:abc1234..def5678`; pull requests (`pr:11`) need
        /// `tui`
        #[arg(long, value_name = "TARGET", conflicts_with = "all")]
        target: Vec<ReviewTarget>,

        /// Review committed changes since this commit (equivalent to
        /// `rev:COMMIT..HEAD`)
        #[arg(long, value_name = "COMMIT", conflicts_with = "all")]
        since: Option<String>,

        /// Only include block types (e.g. "function", "struct")
        #[arg(long)]
        only: Vec<BlockKind>,

        /// Exclude block types (e.g. "gap", "comment", "whitespace")
        #[arg(long)]
        exclude: Vec<BlockKind>,

        /// List every pending block (`full`) or a heuristically chosen subset
        /// that fits `--budget`, each with why it was picked (`focused`)
        #[arg(long, value_enum, default_value_t = ReviewPass::Full)]
        pass: ReviewPass,

        /// Reading budget for `--pass focused`, e.g. 5m or 90s; defaults to
        /// [tui].pass_budget
        #[arg(long, value_name = "DURATION")]
        budget: Option<ReviewDuration>,
    },
    /// Export review feedback as XML or JSON for an LLM agent, or post it to a
    /// GitHub pull request (`--pr`)
    Feedback {
        /// Output format (xml or json)
        #[arg(
            long,
            value_enum,
            default_value_t = FeedbackFormat::Xml,
            conflicts_with = "pr"
        )]
        format: FeedbackFormat,

        /// Only include records since this point: `all`, `last` (since the
        /// previous `--since last` export), a duration like `1h`, a Unix
        /// timestamp, or an RFC 3339 time; defaults to [feedback].default_since
        #[arg(long)]
        since: Option<FeedbackSinceExpr>,

        /// Post feedback to a pull request such as `pr:11` or
        /// `https://github.com/owner/repo/pull/11`, as a pending review only
        /// you see until `--submit`
        #[arg(long, value_name = "PR", conflicts_with = "target")]
        pr: Option<PullRequestRef>,

        /// Print the pull request review plan without posting it. Requires
        /// `--pr`.
        #[arg(long, requires = "pr")]
        dry_run: bool,

        /// Open the posted or submitted review in a browser. Requires `--pr`
        /// and conflicts with `--dry-run`.
        #[arg(long, requires = "pr", conflicts_with = "dry_run")]
        open: bool,

        /// Submit the pending review that an earlier `feedback --pr` created,
        /// as a COMMENT review. Requires `--pr`.
        #[arg(
            long,
            requires = "pr",
            conflicts_with_all = ["since", "include_approved", "only", "exclude"]
        )]
        submit: bool,

        /// Feedback export targets such as `dirty`, `main`, `file:src/lib.rs`,
        /// `dir:src`, or `rev:abc1234..def5678`; to post to a pull request, use
        /// `--pr` instead
        #[arg(long, value_name = "TARGET")]
        target: Vec<ReviewTarget>,

        /// Include approved blocks (for few-shot examples)
        #[arg(long)]
        include_approved: bool,

        /// Only include block types
        #[arg(long)]
        only: Vec<BlockKind>,

        /// Exclude block types
        #[arg(long)]
        exclude: Vec<BlockKind>,
    },
    /// Inspect a block review target (and optionally split it)
    Inspect {
        /// Block hash, or a unique prefix of it (`hash` in `scan --json` or
        /// `review --json`)
        #[arg(long)]
        fingerprint: String,

        /// Split into sub-blocks
        #[arg(long)]
        split: bool,

        /// Include review coverage details
        #[arg(long)]
        coverage: bool,

        /// Only match blocks in this file, as listed by `scan --json`; selects
        /// one of several blocks with identical content
        #[arg(long)]
        path: Option<RepoPath>,

        /// Only match blocks whose 0-indexed `start_line` (as in JSON output)
        /// is this value; selects among identical blocks in one file
        #[arg(long)]
        line: Option<u32>,
    },
    /// Check the GPG signatures on review records
    #[command(group(
        ArgGroup::new("verify_selection")
            .required(true)
            .multiple(false)
            .args(["all", "id"])
    ))]
    Verify {
        /// Verify all records
        #[arg(long)]
        all: bool,

        /// Verify one record, by its `id` from `log --json`
        #[arg(long)]
        id: Option<String>,
    },
    /// List review records in reverse-chronological order
    Log(crate::commands::log::LogArgs),
    /// Delete the current user's review records made at the current HEAD
    /// revision
    Reset(crate::commands::reset::ResetArgs),
    /// Have an LLM pick unreviewed code that fits a reading budget, then review
    /// it in the TUI
    Focus(crate::commands::focus::FocusArgs),
    /// Have an LLM agent pick the repository's core code for a first-pass
    /// review, then open it in the TUI
    Onboard(crate::commands::onboard::OnboardArgs),
    /// Launch the TUI
    Tui {
        /// Review surface to launch (defaults to [tui].mode)
        #[arg(long, value_enum)]
        mode: Option<TuiReviewMode>,

        /// Let declaration review start language servers in this workspace;
        /// without it no language server runs
        #[arg(long)]
        trust_lsp_workspace: bool,

        /// Review every block under the current directory, ignoring git status
        #[arg(long)]
        all: bool,

        /// Review targets such as `dirty`, `main`, `file:src/lib.rs`,
        /// `dir:src`, `rev:abc1234..def5678`, or `pr:11`
        #[arg(long, value_name = "TARGET", conflicts_with = "all")]
        target: Vec<ReviewTarget>,

        /// Review committed changes since this commit (equivalent to
        /// `rev:COMMIT..HEAD`)
        #[arg(long, value_name = "COMMIT", conflicts_with = "all")]
        since: Option<String>,

        /// Only include block types (e.g. "function", "struct")
        #[arg(long)]
        only: Vec<BlockKind>,

        /// Exclude block types (e.g. "gap", "comment", "whitespace")
        #[arg(long)]
        exclude: Vec<BlockKind>,

        /// Block review only: walk every pending block (`full`) or a
        /// reading-budgeted subset (`focused`); defaults to [tui].pass
        #[arg(long, value_enum)]
        pass: Option<ReviewPass>,

        /// Reading budget for focused passes, e.g. 5m or 90s; defaults to
        /// [tui].pass_budget
        #[arg(long, value_name = "DURATION")]
        budget: Option<ReviewDuration>,
    },
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands};
    use crate::block::BlockKind;
    use crate::build_info;
    use crate::commands::feedback::FeedbackFormat;
    use crate::commands::review::{ReviewTarget, RevisionExpr};
    use crate::feedback_since::FeedbackSinceExpr;
    use crate::github::PullRequestRef;
    use crate::repo_path::RepoPath;
    use crate::store::CommentAnchor;
    use crate::store::{ReviewCheck, Verdict};
    use clap::{CommandFactory, Parser};

    #[test]
    fn long_help_omits_removed_diff_and_sync_commands() {
        let mut command = Cli::command();
        let mut help = Vec::new();
        command
            .write_long_help(&mut help)
            .unwrap_or_else(|error| panic!("failed to render help output: {error}"));
        let help = String::from_utf8(help)
            .unwrap_or_else(|error| panic!("help output was not utf8: {error}"));
        assert!(!help.contains("\n  diff"));
        assert!(!help.contains("\n  sync"));
    }

    #[test]
    fn long_help_includes_version_only_footer() {
        let mut command = Cli::command();
        let mut help = Vec::new();
        command
            .write_long_help(&mut help)
            .unwrap_or_else(|error| panic!("failed to render help output: {error}"));
        let help = String::from_utf8(help)
            .unwrap_or_else(|error| panic!("help output was not utf8: {error}"));

        assert!(help.contains(build_info::HELP_FOOTER));
        assert!(!help.contains("Commit:"));
        assert!(!help.contains("Built:"));
    }

    #[test]
    fn version_flag_reports_only_the_package_version() {
        let version = Cli::command().render_version();
        assert_eq!(version, format!("trueflow {}\n", build_info::VERSION));
    }

    #[test]
    fn help_documents_pull_request_review_and_feedback_targets() {
        let mut command = Cli::command();

        let review_help = subcommand_long_help(&mut command, "review");
        let tui_help = subcommand_long_help(&mut command, "tui");
        let feedback_help = subcommand_long_help(&mut command, "feedback");

        assert!(
            review_help.contains("pull requests (`pr:11`) need `tui`"),
            "review target help should point PR targets to tui:\n{review_help}"
        );
        assert!(
            tui_help.contains("rev:abc1234..def5678`, or `pr:11"),
            "TUI target help should document PR targets:\n{tui_help}"
        );
        assert!(
            feedback_help.contains("to post to a pull request, use `--pr` instead"),
            "feedback target help should point PR posting to --pr:\n{feedback_help}"
        );
        assert!(
            feedback_help.contains("Post feedback to a pull request such as `pr:11`"),
            "feedback --pr help should document pull request posting:\n{feedback_help}"
        );
    }

    fn subcommand_long_help(command: &mut clap::Command, name: &str) -> String {
        let subcommand = command
            .find_subcommand_mut(name)
            .unwrap_or_else(|| panic!("expected {name} subcommand"));
        let mut help = Vec::new();
        subcommand
            .write_long_help(&mut help)
            .unwrap_or_else(|error| panic!("failed to render {name} help output: {error}"));

        String::from_utf8(help)
            .unwrap_or_else(|error| panic!("{name} help output was not utf8: {error}"))
    }

    #[test]
    fn diff_command_is_rejected() {
        let err = match Cli::try_parse_from(["trueflow", "diff", "--json"]) {
            Ok(_) => panic!("expected clap to reject removed diff command"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("unrecognized subcommand") && rendered.contains("diff"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn sync_command_is_rejected() {
        let err = match Cli::try_parse_from(["trueflow", "sync"]) {
            Ok(_) => panic!("expected clap to reject removed sync command"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("unrecognized subcommand") && rendered.contains("sync"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn tui_command_parses_targets_and_filters() {
        let cli = Cli::parse_from([
            "trueflow",
            "tui",
            "--target",
            "file:src/lib.rs",
            "--target",
            "rev:abc1234",
            "--only",
            "function",
            "--exclude",
            "comment",
        ]);

        match cli.command {
            Commands::Tui {
                all,
                target,
                since,
                only,
                exclude,
                mode,
                trust_lsp_workspace,
                ..
            } => {
                assert!(!all);
                assert_eq!(
                    target,
                    vec![
                        ReviewTarget::File(RepoPath::new("src/lib.rs").unwrap()),
                        ReviewTarget::Revision(RevisionExpr::new("abc1234").unwrap()),
                    ]
                );
                assert!(since.is_none());
                assert_eq!(only, vec![BlockKind::Function]);
                assert_eq!(exclude, vec![BlockKind::Comment]);
                assert_eq!(mode, None);
                assert!(!trust_lsp_workspace);
            }
            _ => panic!("expected tui command"),
        }
    }

    #[test]
    fn tui_command_defaults_to_empty_overrides() {
        let cli = Cli::parse_from(["trueflow", "tui"]);

        match cli.command {
            Commands::Tui {
                all,
                target,
                since,
                only,
                exclude,
                mode,
                trust_lsp_workspace,
                pass,
                budget,
            } => {
                assert!(pass.is_none());
                assert!(budget.is_none());
                assert!(!all);
                assert!(target.is_empty());
                assert!(since.is_none());
                assert!(only.is_empty());
                assert!(exclude.is_empty());
                assert_eq!(mode, None);
                assert!(!trust_lsp_workspace);
            }
            _ => panic!("expected tui command"),
        }
    }

    #[test]
    fn tui_command_parses_focused_pass_and_budget() {
        use crate::focus::ReviewDuration;
        use crate::review_pass::ReviewPass;

        let cli = Cli::parse_from(["trueflow", "tui", "--pass", "focused", "--budget", "90s"]);

        match cli.command {
            Commands::Tui { pass, budget, .. } => {
                assert_eq!(pass, Some(ReviewPass::Focused));
                assert_eq!(budget.map(ReviewDuration::seconds), Some(90));
            }
            _ => panic!("expected tui command"),
        }

        for invalid in [
            ["trueflow", "tui", "--pass", "skim"],
            ["trueflow", "tui", "--budget", "61m"],
            ["trueflow", "tui", "--budget", "5"],
        ] {
            assert!(
                Cli::try_parse_from(invalid).is_err(),
                "{invalid:?} should fail"
            );
        }
    }

    #[test]
    fn feedback_command_parses_since_override() {
        let cli = Cli::parse_from([
            "trueflow", "feedback", "--format", "json", "--since", "last",
        ]);

        match cli.command {
            Commands::Feedback {
                format,
                since,
                pr,
                dry_run,
                open,
                submit,
                target,
                include_approved,
                only,
                exclude,
            } => {
                assert_eq!(format, FeedbackFormat::Json);
                assert_eq!(since, Some(FeedbackSinceExpr::new("last").unwrap()));
                assert!(pr.is_none());
                assert!(!dry_run);
                assert!(!open);
                assert!(!submit);
                assert!(target.is_empty());
                assert!(!include_approved);
                assert!(only.is_empty());
                assert!(exclude.is_empty());
            }
            _ => panic!("expected feedback command"),
        }
    }

    #[test]
    fn feedback_command_parses_explicit_targets() {
        let cli = Cli::parse_from([
            "trueflow",
            "feedback",
            "--target",
            "file:src/lib.rs",
            "--target",
            "dir:src",
            "--target",
            "rev:abc1234",
        ]);

        match cli.command {
            Commands::Feedback {
                pr,
                dry_run,
                open,
                target,
                ..
            } => {
                assert!(pr.is_none());
                assert!(!dry_run);
                assert!(!open);
                assert_eq!(
                    target,
                    vec![
                        ReviewTarget::File(RepoPath::new("src/lib.rs").unwrap()),
                        ReviewTarget::Dir(RepoPath::new("src").unwrap()),
                        ReviewTarget::Revision(RevisionExpr::new("abc1234").unwrap()),
                    ]
                );
            }
            _ => panic!("expected feedback command"),
        }
    }

    #[test]
    fn feedback_command_parses_pull_request_mode() {
        let cli = Cli::parse_from(["trueflow", "feedback", "--pr", "pr:11", "--dry-run"]);

        match cli.command {
            Commands::Feedback {
                format,
                since,
                pr,
                dry_run,
                open,
                submit,
                target,
                include_approved,
                only,
                exclude,
            } => {
                assert_eq!(format, FeedbackFormat::Xml);
                assert!(since.is_none());
                assert_eq!(pr, Some(PullRequestRef::Number { number: 11 }));
                assert!(dry_run);
                assert!(!open);
                assert!(!submit);
                assert!(target.is_empty());
                assert!(!include_approved);
                assert!(only.is_empty());
                assert!(exclude.is_empty());
            }
            _ => panic!("expected feedback command"),
        }
    }

    #[test]
    fn feedback_command_parses_submit_pull_request_mode() {
        let cli = Cli::parse_from(["trueflow", "feedback", "--pr", "pr:11", "--submit"]);

        match cli.command {
            Commands::Feedback {
                pr,
                dry_run,
                open,
                submit,
                ..
            } => {
                assert_eq!(pr, Some(PullRequestRef::Number { number: 11 }));
                assert!(!dry_run);
                assert!(!open);
                assert!(submit);
            }
            _ => panic!("expected feedback command"),
        }
    }

    #[test]
    fn feedback_command_rejects_record_filters_when_submitting() {
        for filter in [
            &["--since", "1h"][..],
            &["--include-approved"][..],
            &["--only", "function"][..],
            &["--exclude", "gap"][..],
        ] {
            let mut args = vec!["trueflow", "feedback", "--pr", "pr:11", "--submit"];
            args.extend_from_slice(filter);

            assert!(
                Cli::try_parse_from(args).is_err(),
                "expected clap to reject --submit with {filter:?}"
            );
        }
    }

    #[test]
    fn feedback_command_rejects_target_when_pr_is_present() {
        let err = match Cli::try_parse_from([
            "trueflow", "feedback", "--pr", "pr:11", "--target", "dir:src",
        ]) {
            Ok(_) => panic!("expected clap to reject mixed feedback target modes"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(rendered.contains("cannot be used with '--target <TARGET>'"));
    }

    #[test]
    fn feedback_command_rejects_format_when_pr_is_present() {
        let err = match Cli::try_parse_from([
            "trueflow", "feedback", "--pr", "pr:11", "--format", "json",
        ]) {
            Ok(_) => panic!("expected clap to reject --format in pull request mode"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(rendered.contains("--format <FORMAT>"));
        assert!(rendered.contains("--pr <PR>"));
    }

    #[test]
    fn feedback_command_parses_open_pull_request_mode() {
        let cli = Cli::parse_from(["trueflow", "feedback", "--pr", "pr:11", "--open"]);

        match cli.command {
            Commands::Feedback {
                pr,
                dry_run,
                open,
                submit,
                ..
            } => {
                assert_eq!(pr, Some(PullRequestRef::Number { number: 11 }));
                assert!(!dry_run);
                assert!(open);
                assert!(!submit);
            }
            _ => panic!("expected feedback command"),
        }
    }

    #[test]
    fn tui_command_parses_pull_request_target() {
        let cli = Cli::parse_from(["trueflow", "tui", "--target", "pr:11"]);

        match cli.command {
            Commands::Tui {
                all,
                target,
                since,
                only,
                exclude,
                mode,
                trust_lsp_workspace,
                ..
            } => {
                assert!(!all);
                assert_eq!(
                    target,
                    vec![ReviewTarget::PullRequest(PullRequestRef::Number {
                        number: 11
                    })]
                );
                assert!(since.is_none());
                assert!(only.is_empty());
                assert!(exclude.is_empty());
                assert_eq!(mode, None);
                assert!(!trust_lsp_workspace);
            }
            _ => panic!("expected tui command"),
        }
    }

    #[test]
    fn review_command_parses_explicit_dirty_and_main_targets() {
        let cli = Cli::parse_from([
            "trueflow", "review", "--target", "dirty", "--target", "main",
        ]);

        match cli.command {
            Commands::Review {
                target,
                since,
                only,
                exclude,
                ..
            } => {
                assert_eq!(
                    target,
                    vec![ReviewTarget::DirtyWorktree, ReviewTarget::MainDiff]
                );
                assert!(since.is_none());
                assert!(only.is_empty());
                assert!(exclude.is_empty());
            }
            _ => panic!("expected review command"),
        }
    }

    #[test]
    fn review_commands_reject_all_with_explicit_targets() {
        for command in ["review", "tui"] {
            assert!(
                Cli::try_parse_from(["trueflow", command, "--all", "--target", "dirty"]).is_err(),
                "expected clap to reject {command} --all with --target"
            );
        }
    }

    #[test]
    fn review_command_parses_since_commit() {
        let cli = Cli::parse_from(["trueflow", "review", "--since", "abc1234"]);

        match cli.command {
            Commands::Review {
                all,
                target,
                since,
                only,
                exclude,
                ..
            } => {
                assert!(!all);
                assert!(target.is_empty());
                assert_eq!(since.as_deref(), Some("abc1234"));
                assert!(only.is_empty());
                assert!(exclude.is_empty());
            }
            _ => panic!("expected review command"),
        }
    }

    #[test]
    fn tui_command_parses_since_commit() {
        let cli = Cli::parse_from(["trueflow", "tui", "--since", "abc1234"]);

        match cli.command {
            Commands::Tui {
                all,
                target,
                since,
                only,
                exclude,
                mode,
                trust_lsp_workspace,
                ..
            } => {
                assert!(!all);
                assert!(target.is_empty());
                assert_eq!(since.as_deref(), Some("abc1234"));
                assert!(only.is_empty());
                assert!(exclude.is_empty());
                assert_eq!(mode, None);
                assert!(!trust_lsp_workspace);
            }
            _ => panic!("expected tui command"),
        }
    }

    #[test]
    fn review_command_accepts_whitespace_exclude_alias() {
        let cli = Cli::parse_from(["trueflow", "review", "--exclude", "whitespace"]);

        match cli.command {
            Commands::Review { exclude, .. } => {
                assert_eq!(exclude, vec![BlockKind::Gap]);
            }
            _ => panic!("expected review command"),
        }
    }

    #[test]
    fn review_command_rejects_unknown_block_kind() {
        let err = match Cli::try_parse_from(["trueflow", "review", "--only", "not-a-kind"]) {
            Ok(_) => panic!("expected clap to reject unknown block kind"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("Unknown block kind: not-a-kind"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn inspect_command_parses_coverage_flag() {
        let cli = Cli::parse_from([
            "trueflow",
            "inspect",
            "--fingerprint",
            "abc1234",
            "--coverage",
            "--path",
            "src/lib.rs",
            "--line",
            "3",
        ]);

        match cli.command {
            Commands::Inspect {
                fingerprint,
                split,
                coverage,
                path,
                line,
            } => {
                assert_eq!(fingerprint, "abc1234");
                assert!(!split);
                assert!(coverage);
                assert_eq!(path, Some(RepoPath::new("src/lib.rs").unwrap()));
                assert_eq!(line, Some(3));
            }
            _ => panic!("expected inspect command"),
        }
    }

    #[test]
    fn mark_command_parses_typed_fields() {
        let cli = Cli::parse_from([
            "trueflow",
            "mark",
            "--fingerprint",
            "abc1234",
            "--verdict",
            "comment",
            "--check",
            "security",
            "--path",
            "src/lib.rs",
            "--line",
            "42",
        ]);

        match cli.command {
            Commands::Mark {
                fingerprint,
                verdict,
                check,
                path,
                line,
                ..
            } => {
                assert_eq!(fingerprint, "abc1234");
                assert_eq!(verdict, Verdict::Comment);
                assert_eq!(check, ReviewCheck::new("security").unwrap());
                assert_eq!(path, Some(RepoPath::new("src/lib.rs").unwrap()));
                assert_eq!(line, Some(42));
            }
            _ => panic!("expected mark command"),
        }
    }

    #[test]
    fn mark_command_rejects_invalid_repo_path() {
        let err = match Cli::try_parse_from([
            "trueflow",
            "mark",
            "--fingerprint",
            "abc1234",
            "--path",
            "../src/lib.rs",
        ]) {
            Ok(_) => panic!("expected clap to reject invalid repo path"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("repo path contains invalid segment")
        );
    }

    #[test]
    fn mark_command_rejects_unpaired_comment_scope_endpoints() {
        for (provided, required) in [
            ("--comment-scope-start", "--comment-scope-end"),
            ("--comment-scope-end", "--comment-scope-start"),
        ] {
            let err = match Cli::try_parse_from([
                "trueflow",
                "mark",
                "--fingerprint",
                "abc1234",
                provided,
                "1",
            ]) {
                Ok(_) => panic!("expected clap to reject {provided} without {required}"),
                Err(err) => err,
            };

            assert!(err.to_string().contains(required));
        }
    }

    #[test]
    fn mark_command_parses_hidden_comment_anchor_json() {
        let comment_anchor =
            serde_json::to_string(&CommentAnchor::Source(crate::store::SourceCommentAnchor {
                revision: crate::store::CommitId::new("1111111111111111111111111111111111111111")
                    .unwrap(),
                path: RepoPath::new("src/lib.rs").unwrap(),
                start_line: 1,
                end_line: 3,
            }))
            .unwrap();
        let cli = Cli::parse_from([
            "trueflow",
            "mark",
            "--fingerprint",
            "abc1234",
            "--comment-anchor-json",
            &comment_anchor,
        ]);

        match cli.command {
            Commands::Mark {
                comment_anchor_json,
                ..
            } => {
                assert_eq!(comment_anchor_json, Some(comment_anchor));
            }
            _ => panic!("expected mark command"),
        }
    }

    #[test]
    fn feedback_command_rejects_unknown_format() {
        let err = match Cli::try_parse_from(["trueflow", "feedback", "--format", "yaml"]) {
            Ok(_) => panic!("expected clap to reject unknown feedback format"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("possible values"));
    }

    #[test]
    fn feedback_command_rejects_invalid_since_expression() {
        let err = match Cli::try_parse_from(["trueflow", "feedback", "--since", "someday"]) {
            Ok(_) => panic!("expected clap to reject invalid feedback since value"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("Invalid feedback since value 'someday'")
        );
    }

    #[test]
    fn scan_command_rejects_tree_without_json() {
        let err = match Cli::try_parse_from(["trueflow", "scan", "--tree"]) {
            Ok(_) => panic!("expected clap to reject --tree without --json"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("--json") && rendered.contains("--tree"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn verify_command_requires_selection() {
        let err = match Cli::try_parse_from(["trueflow", "verify"]) {
            Ok(_) => panic!("expected clap to require a verify selection"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("--all") && rendered.contains("--id"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn verify_command_rejects_all_and_id_together() {
        let err = match Cli::try_parse_from(["trueflow", "verify", "--all", "--id", "abc"]) {
            Ok(_) => panic!("expected clap to reject --all with --id"),
            Err(err) => err,
        };
        let rendered = err.to_string();
        assert!(
            rendered.contains("--all") && rendered.contains("--id"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn cli_parses_global_store_backend_and_path_before_and_after_subcommand() {
        let before = Cli::parse_from([
            "trueflow",
            "--store-backend",
            "jsonl",
            "--store-path",
            "custom/reviews.jsonl",
            "log",
        ]);
        assert_eq!(
            before.store_backend,
            Some(crate::store::StoreBackendKind::Jsonl)
        );
        assert_eq!(
            before.store_path,
            Some(std::path::PathBuf::from("custom/reviews.jsonl"))
        );

        let after = Cli::parse_from([
            "trueflow",
            "log",
            "--store-backend",
            "turso",
            "--store-path",
            "/tmp/custom.db",
        ]);
        assert_eq!(
            after.store_backend,
            Some(crate::store::StoreBackendKind::Turso)
        );
        assert_eq!(
            after.store_path,
            Some(std::path::PathBuf::from("/tmp/custom.db"))
        );
    }
}
