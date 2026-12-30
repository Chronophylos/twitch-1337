//! `aurora-replay`: judge old chat the way proactive Aurora would (#864).
//! A developer tool. It is never part of the image.
//!
//! ```text
//! cargo run -p aurora-replay -- estimate --data-dir D --from 2026-12-01 --profile judge
//! cargo run -p aurora-replay -- classify --data-dir D --from 2026-12-01 --profile judge \
//!     --out run.jsonl --send-to-provider
//! cargo run -p aurora-replay -- simulate --data-dir D run.jsonl --min-speak 90
//! cargo run -p aurora-replay -- review --data-dir D run.jsonl
//! cargo run -p aurora-replay -- report --data-dir D run.jsonl --target 80
//! ```
//!
//! `D` is a copy of the bot's data dir. Everything in it is only read:
//! `config.toml` for logins and keys, `settings.ron` for profiles, dated
//! Transcripts, SOUL and the Watchlist. The only file written is the run file
//! ([`run_file`]), which holds hashes and positions instead of text. Only
//! `review` shows chat, and only on a terminal.
//!
//! Batches come from the same `Batcher` and prompt as in live operation. What a
//! Transcript does not record is guessed or missing; [`LIMITS_OF_REPLAY`] is
//! printed with every estimate and simulation.

mod batches;
mod classify;
mod inputs;
mod limits;
mod metrics;
mod report;
mod review;
mod run_file;
mod simulate;
#[cfg(test)]
mod test_data;

use std::io::{IsTerminal as _, Write};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, value_parser};
use eyre::{Result, ensure};
use jiff::civil::Date;

use crate::limits::LimitArgs;

/// What the numbers cannot show.
const LIMITS_OF_REPLAY: &str = "\
What a Transcript does not tell:
- Deleted messages are included.
- Replies are not marked. A line that starts with @Aurora or @Grok counts as a
  Follow-up, one that starts with another mention as a reply.
- Times are whole seconds, and logins stand in for display names.
- It does not say when requests, explicit Turns or suspensions ran, so no
  interval waits for one.
- Live intervals start with the bot, here they end at full multiples of their
  length. Single batches therefore differ from live ones; only totals compare.
SOUL, Watchlist, bot list and accounts are today's, not those of that day.
";

/// Judge old chat the way proactive Aurora would.
#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Count the requests a classification needs. Sends nothing.
    Estimate {
        #[command(flatten)]
        input: InputArgs,
        #[command(flatten)]
        selection: Selection,
    },
    /// Ask the Decision model about every batch that has no answer yet.
    ///
    /// Answers are saved as they arrive. Requests still open when a run is
    /// stopped are sent, and maybe paid, again when it is continued.
    Classify {
        #[command(flatten)]
        input: InputArgs,
        #[command(flatten)]
        selection: Selection,
        #[command(flatten)]
        target: Target,
    },
    /// Apply limits to the stored answers. Sends nothing.
    ///
    /// Covers the dates and profiles of the last classification in the file,
    /// also if earlier ones had others, and starts from its limits. Limits that
    /// change the batches need a new classification first.
    Simulate {
        #[command(flatten)]
        input: InputArgs,
        run: PathBuf,
        #[command(flatten)]
        limits: LimitArgs,
    },
    /// Rate batches of the last classification yourself. Sends nothing.
    ///
    /// Shows old chat on the terminal, but not what any model said. Verdicts go
    /// into the run file, without chat, and count for every profile.
    Review {
        #[command(flatten)]
        input: InputArgs,
        run: PathBuf,
        /// Batches to rate now. Half of them are ones every model ignored.
        #[arg(long, default_value_t = 40)]
        count: usize,
    },
    /// Compare the stored answers with the verdicts. Sends and changes nothing.
    ///
    /// Without the data dir, or when a source has changed, only the simulated
    /// messages are missing.
    Report {
        /// Copy of the bot's data dir, for the simulated messages. Only read.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Default: config.toml in the data dir.
        #[arg(long, requires = "data_dir")]
        config: Option<PathBuf>,
        run: PathBuf,
        /// Also recommend a threshold for this precision, in percent. Repeat it
        /// for several.
        #[arg(long = "target", value_parser = value_parser!(u8).range(1..=100))]
        targets: Vec<u8>,
        #[command(flatten)]
        limits: LimitArgs,
    },
}

#[derive(Args)]
pub struct InputArgs {
    /// Copy of the bot's data dir. Only read.
    #[arg(long)]
    data_dir: PathBuf,
    /// Default: config.toml in the data dir.
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(Args)]
pub struct Selection {
    /// First Transcript, by the date in its file name.
    #[arg(long)]
    from: Date,
    /// Last Transcript. Default: the first one only.
    #[arg(long)]
    to: Option<Date>,
    /// Decision profile from settings.ron. Repeat it to compare several.
    #[arg(long = "profile", required = true)]
    profiles: Vec<String>,
    /// Not the dashboard's values: unset ones are the built-in defaults.
    #[command(flatten)]
    limits: LimitArgs,
}

#[derive(Args)]
pub struct Target {
    /// Run file to create or continue. Must be outside the data dir.
    #[arg(long)]
    out: PathBuf,
    /// Really send old chat, SOUL and Watchlist to the provider. This costs
    /// money. Without it, only the estimate is printed.
    #[arg(long)]
    send_to_provider: bool,
    /// Send nothing if more requests than this are needed.
    #[arg(long, default_value_t = 1000)]
    max_requests: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Warnings of the shared code, for example about damaged memory files. Not
    // the settings store's: they quote settings, and those can hold a password.
    tracing_subscriber::fmt()
        .with_env_filter("warn,twitch_1337_core::settings::store=off")
        .with_writer(std::io::stderr)
        .init();
    let mut out = std::io::stdout();
    match Cli::parse().command {
        Command::Estimate { input, selection } => {
            classify::run(&input, &selection, None, &mut out).await?;
        }
        Command::Classify {
            input,
            selection,
            target,
        } => classify::run(&input, &selection, Some(&target), &mut out).await?,
        Command::Simulate { input, run, limits } => {
            simulate::run(&input, &run, &limits, &mut out)?;
        }
        Command::Review { input, run, count } => {
            // Chat must not end up in a file or a pipe.
            ensure!(
                out.is_terminal() && std::io::stdin().is_terminal(),
                "review shows old chat, so it only runs on a terminal"
            );
            let mut answers = std::io::stdin().lock();
            review::run(&input, &run, count, &mut answers, &mut out)?;
        }
        Command::Report {
            data_dir,
            config,
            run,
            targets,
            limits,
        } => {
            let input = data_dir.map(|data_dir| InputArgs { data_dir, config });
            report::run(input.as_ref(), &run, &limits, &targets, &mut out)?;
        }
    }
    out.flush()?;
    Ok(())
}
