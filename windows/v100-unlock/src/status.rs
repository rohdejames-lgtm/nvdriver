//! `v100-unlock status`: each card's memory clock, read-only.

use crate::bar0::{Bar0, Regs};
use crate::clock::Clock;
use crate::error::Error;
use crate::meter::{mean, measure, on_target, Rates};
use crate::pll::survey;
use crate::regs::{fbpa_cfg, Coeff, CFG_PLL_LOCK, FBPA_COUNT};
use crate::run::Unit;

/// One line per card, and whether every card answered.
pub fn status<B: Bar0>(units: &[Unit<B>], clock: &dyn Clock) -> (Vec<String>, bool) {
    status_with(units, clock, false)
}

/// As [`status`], with a `banks` line after each card that answered:
/// `banks <bdf> pll=<MHz>,... lock=<0|1 per partition>`, the measured clock
/// of every HBM PLL and the PLL lock bit of every memory partition (FBPA).
pub fn status_detail<B: Bar0>(units: &[Unit<B>], clock: &dyn Clock) -> (Vec<String>, bool) {
    status_with(units, clock, true)
}

/// The lock bit of every memory partition's PLL, as '1'/'0' ('?' unreadable).
pub fn partition_locks<B: Bar0>(regs: &Regs<B>) -> String {
    (0..FBPA_COUNT)
        .map(|i| match regs.read(fbpa_cfg(i)) {
            Ok(cfg) if cfg != u32::MAX => if cfg & CFG_PLL_LOCK != 0 { '1' } else { '0' },
            _ => '?',
        })
        .collect()
}

fn status_with<B: Bar0>(units: &[Unit<B>], clock: &dyn Clock, detail: bool) -> (Vec<String>, bool) {
    let surveys: Vec<Result<Coeff, Error>> = units.iter().map(|u| survey(&u.regs)).collect();
    let healthy: Vec<&Regs<B>> = units
        .iter()
        .zip(&surveys)
        .filter(|(_, survey)| survey.is_ok())
        .map(|(unit, _)| &unit.regs)
        .collect();
    let mut metered = measure(&healthy, clock).into_iter();
    let mut all_ok = true;
    let mut lines = Vec::new();
    for (unit, survey) in units.iter().zip(&surveys) {
        let (line, ok, rates) = row(unit, survey, &mut metered);
        all_ok &= ok;
        lines.push(line);
        if detail {
            let pll = match rates {
                Some(r) => r.iter().map(|m| format!("{m:.1}")).collect::<Vec<_>>().join(","),
                None => "-".into(),
            };
            lines.push(format!("banks {} pll={pll} lock={}", unit.card.bdf.short(), partition_locks(&unit.regs)));
        }
    }
    (lines, all_ok)
}

/// Healthy cards take the next measurement, in order.
fn row<B>(
    unit: &Unit<B>,
    survey: &Result<Coeff, Error>,
    metered: &mut impl Iterator<Item = Result<Rates, Error>>,
) -> (String, bool, Option<Rates>) {
    let who = format!("{} · {}", unit.card.bdf.short(), unit.card.model.name);
    let coeff = match survey {
        Ok(coeff) => *coeff,
        Err(e) => return (format!("{who} · {e}"), false, None),
    };
    match metered.next() {
        Some(Ok(rates)) => {
            let line = format!(
                "{who} · {:.1} MHz (NDIV {}) · metered {:.1}",
                coeff.mhz(),
                coeff.ndiv(),
                mean(&rates)
            );
            if on_target(&rates, coeff.mhz()) {
                (line, true, Some(rates))
            } else {
                (format!("{line}, expected {:.1}", coeff.mhz()), false, Some(rates))
            }
        }
        Some(Err(e)) => (format!("{who} · {e}"), false, None),
        None => (format!("{who} · not measured"), false, None),
    }
}
