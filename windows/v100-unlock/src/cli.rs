//! The command line.

use crate::card::{Bdf, V100_MODELS};
use crate::regs::{REF_MHZ, STOCK_MDIV, STOCK_PLDIV};
use crate::run::{Goal, MAX_NDIV};

pub const USAGE: &str = "\
usage: v100-unlock <command> [options]

commands:
  status            show each Tesla V100's memory clock (read-only)
  status --detail   also each HBM PLL's measured clock and each memory
                    partition's PLL lock bit (a `banks` line per card)
  apply             raise the memory clock to 1053 MHz (+20%)
  apply --sprint    raise it to 1080 MHz (+23%), for short runs
  apply --ndiv N    set it to 27 MHz × N / 2, from the card's stock to
                    N = 82 (1107 MHz); only 1053 MHz (N = 78) is validated
  restore           put the stock memory clock back

options:
  --card BDF        only this card, e.g. 0000:08:00.0 (repeatable)
  --events          machine-readable progress; closing stdin cancels
  --simulate N      N simulated cards: no hardware, no root
  --demo            a 4-card simulated run: no hardware, no root
  --dry-run         survey and report, but write nothing
  -h, --help        this help

Every selected card changes, or none does. The change is live and volatile:
a reboot puts stock clocks back. --dry-run changes nothing.

exit status: 0 at target, 2 nothing changed, 3 put back,
             4 a card is in an unknown state (power-cycle the host)
";

/// Most simulated cards `--simulate` accepts.
pub const MAX_SIMULATED: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Status,
    Run(Goal),
    Help,
}

#[derive(Debug, PartialEq)]
pub struct Cli {
    pub command: Command,
    /// Cards to use; empty means every Tesla V100.
    pub cards: Vec<Bdf>,
    pub events: bool,
    pub simulate: Option<usize>,
    /// Survey and report, but write nothing.
    pub dry_run: bool,
    /// `status --detail`: per-PLL clocks and per-partition locks.
    pub detail: bool,
}

pub fn parse(args: &[String]) -> Result<Cli, String> {
    let mut rest = args.iter();
    let command = match rest.next().map(String::as_str) {
        Some("status") => Command::Status,
        Some("apply") => Command::Run(Goal::Daily),
        Some("restore") => Command::Run(Goal::Stock),
        Some("-h" | "--help" | "help") => Command::Help,
        Some(other) => return Err(format!("unknown command {other:?}")),
        None => return Err("missing command".into()),
    };
    let mut cli = Cli {
        command,
        cards: Vec::new(),
        events: false,
        simulate: None,
        dry_run: false,
        detail: false,
    };
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--sprint" => cli.command = clock(cli.command, Goal::Sprint, "--sprint")?,
            "--ndiv" => {
                let ndiv = parse_ndiv(value(rest.next(), "--ndiv")?)?;
                cli.command = clock(cli.command, Goal::Custom(ndiv), "--ndiv")?;
            }
            "--card" => cli.cards.push(value(rest.next(), "--card")?.parse()?),
            "--events" => cli.events = true,
            "--simulate" => cli.simulate = Some(simulated(value(rest.next(), "--simulate")?)?),
            // `--demo` is `--simulate 4`: the shape of the machine the hack
            // was qualified on.
            "--demo" => cli.simulate = Some(4),
            "--dry-run" => cli.dry_run = true,
            "--detail" if command == Command::Status => cli.detail = true,
            "--detail" => return Err("--detail goes with status".into()),
            "-h" | "--help" => cli.command = Command::Help,
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    if cli.events && cli.command == Command::Status {
        return Err("--events goes with apply or restore".into());
    }
    cli.cards.sort();
    cli.cards.dedup();
    Ok(cli)
}

/// `apply` with a clock option: the option's goal, unless another clock
/// option already set one.
fn clock(command: Command, goal: Goal, option: &str) -> Result<Command, String> {
    match command {
        Command::Run(Goal::Daily) => Ok(Command::Run(goal)),
        Command::Run(Goal::Sprint | Goal::Custom(_)) => {
            Err("--sprint and --ndiv both set the clock: give one".into())
        }
        _ => Err(format!("{option} goes with apply")),
    }
}

/// An `--ndiv` value: from the lowest stock NDIV of any Tesla V100 up to
/// [`MAX_NDIV`]. Whether it is at or above a given card's stock is checked
/// against that card.
pub fn parse_ndiv(text: &str) -> Result<u8, String> {
    let min = V100_MODELS.iter().map(|m| m.stock_ndiv).min().unwrap_or(MAX_NDIV);
    match text.parse() {
        Ok(n) if (min..=MAX_NDIV).contains(&n) => Ok(n),
        _ => {
            let mhz = |n: u8| REF_MHZ * f64::from(n) / f64::from(STOCK_MDIV * STOCK_PLDIV);
            Err(format!(
                "--ndiv takes {min} to {MAX_NDIV} ({:.1}–{:.1} MHz, 13.5 MHz steps), not {text:?}",
                mhz(min),
                mhz(MAX_NDIV)
            ))
        }
    }
}

fn value<'a>(arg: Option<&'a String>, option: &str) -> Result<&'a str, String> {
    arg.map(String::as_str)
        .ok_or_else(|| format!("{option} needs a value"))
}

fn simulated(count: &str) -> Result<usize, String> {
    match count.parse() {
        Ok(n) if (1..=MAX_SIMULATED).contains(&n) => Ok(n),
        _ => Err(format!(
            "--simulate takes 1 to {MAX_SIMULATED} cards, not {count:?}"
        )),
    }
}
