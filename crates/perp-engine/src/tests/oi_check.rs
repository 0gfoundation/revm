//! The open-interest property (freeze-round spec D3 / §7): at the end of every call, a market's
//! stored open interest (`MarketHot::open_interest`) is EXACTLY the sum of its longs, and that
//! equals the sum of its shorts — walked over the market's position registry (`preg`, every
//! non-zero position) and cross-checked against any extra accounts a suite knows of.

use primitives::Address;

use crate::{host::PerpHost, storage};

/// Asserts the property for `market` and returns the open interest. `known` are accounts the suite
/// tracks on its own; each must be in the registry exactly when its position is non-zero, so the
/// registry walk cannot hide a position the hooks missed.
pub(crate) fn assert_open_interest_exact<H: PerpHost>(
    h: &mut H,
    market: u64,
    known: &[Address],
    at: &str,
) -> u128 {
    let registry = storage::load_position_registry(h, market).unwrap();
    let (mut long, mut short) = (0u128, 0u128);
    for &u in &registry {
        let amount = storage::load_position(h, u, market).unwrap().amount;
        assert_ne!(amount, 0, "{at}: market {market}: {u} is registered with a flat position");
        if amount > 0 {
            long += u128::from(amount.unsigned_abs());
        } else {
            short += u128::from(amount.unsigned_abs());
        }
    }
    for &u in known {
        let amount = storage::load_position(h, u, market).unwrap().amount;
        assert_eq!(
            registry.contains(&u),
            amount != 0,
            "{at}: market {market}: {u} (amount {amount}) and the registry disagree"
        );
    }
    let oi = storage::load_open_interest(h, market).unwrap();
    assert_eq!(oi, long, "{at}: market {market}: open interest != Σ long");
    assert_eq!(oi, short, "{at}: market {market}: open interest != Σ short");
    oi
}
