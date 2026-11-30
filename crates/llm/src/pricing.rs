// SPDX-License-Identifier: MPL-2.0
//! Token cost: a model's price and what one call cost. The ledger itself is `mintworks-spend`.

use mintworks_core::{App, ClResult};

use crate::{
	config::{Price, Target, parse_price},
	wire::Usage,
};

/// Integer micro-EUR, rounded up: a call is never recorded as cheaper than it was.
pub fn cost_micro_eur(price: Price, usage: Usage) -> i64 {
	let cached = usage.cached.min(usage.input);
	let total = i128::from(usage.input - cached) * i128::from(price.input)
		+ i128::from(cached) * i128::from(price.cached.unwrap_or(price.input))
		+ i128::from(usage.output) * i128::from(price.output);
	mintworks_spend::round_up_mtok(total)
}

/// `llm.price.<provider>:<model>`, or `None` when unset.
///
/// # Errors
/// A settings read failure or a malformed price.
pub async fn price(app: &App, target: &Target) -> ClResult<Option<Price>> {
	let raw = app
		.settings
		.text(&format!("llm.price.{}:{}", target.provider, target.model))
		.await?;
	if raw.trim().is_empty() {
		return Ok(None);
	}
	parse_price(&raw).map(Some)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cost_rounds_up() {
		let price = Price { input: 150_000, output: 600_000, cached: None };
		let u = |input, output, cached| Usage { input, output, cached };
		assert_eq!(cost_micro_eur(price, u(0, 0, 0)), 0);
		assert_eq!(cost_micro_eur(price, u(1, 0, 0)), 1);
		assert_eq!(cost_micro_eur(price, u(1_000_000, 1_000_000, 0)), 750_000);
		assert_eq!(cost_micro_eur(price, u(10, 10, 0)), 8);
		// No cached price: a cache hit costs the full input rate.
		assert_eq!(cost_micro_eur(price, u(1_000_000, 0, 900_000)), 150_000);
		let deepseek = Price { input: 300_000, output: 1_200_000, cached: Some(6_000) };
		assert_eq!(cost_micro_eur(deepseek, u(1_000_000, 0, 900_000)), 30_000 + 5_400);
	}
}

// vim: ts=4
