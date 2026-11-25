//! [`InMemoryHost`]'s rollback: its checkpoints, `commit_tx` and `discard_tx` behave like the
//! journal's on every tier (byte overlay with sticky writes, typed store, external balances, logs).

use primitives::{address, Address, Log, B256, U256};

use crate::{
    host::{InMemoryHost, PerpHost},
    USDC_ADDRESS,
};

const ALICE: Address = address!("2000000000000000000000000000000000000001");
const BOB: Address = address!("2000000000000000000000000000000000000002");

fn k(n: u8) -> B256 {
    B256::repeat_byte(n)
}

// ── InMemoryHost's own checkpoint semantics ─────────────────────────────────────────────────────

#[test]
fn in_memory_host_checkpoints_roll_back_every_tier() {
    use context_interface::journaled_state::PerpStore;

    let mut h = InMemoryHost::new(1);
    h.perp_store(k(1), vec![1]);
    h.set_external_balance(USDC_ADDRESS, ALICE, U256::from(10)).unwrap();
    h.live().note_account_to_settle(ALICE, 1);
    h.commit_tx();
    let delta_before = h.clone().end_block();
    let balances_before = h.balances.clone();

    let outer = h.checkpoint();
    h.perp_store(k(1), vec![2]);
    h.perp_store(k(2), vec![2]);
    h.set_external_balance(USDC_ADDRESS, ALICE, U256::from(20)).unwrap();
    h.set_external_balance(USDC_ADDRESS, BOB, U256::from(5)).unwrap();
    h.log(Log::default());
    let inner = h.checkpoint();
    h.perp_store_sticky(k(3), vec![3]);
    h.perp_store(k(4), vec![4]);
    h.live().note_account_to_settle(BOB, 2);
    h.log(Log::default());
    h.checkpoint_revert(inner);
    assert_eq!(h.overlay.get(&k(3)), Some(&[3u8][..]), "the sticky write survives");
    assert_eq!(h.overlay.get(&k(4)), None);
    assert_eq!(h.logs.len(), 1);
    h.checkpoint_revert(outer);
    assert_eq!(h.overlay.get(&k(1)), Some(&[1u8][..]));
    assert_eq!(h.overlay.get(&k(2)), None, "a key new since the checkpoint falls through again");
    assert_eq!(h.overlay.get(&k(3)), Some(&[3u8][..]), "… and across the outer revert too");
    assert_eq!(h.balances, balances_before);
    assert_eq!(h.external_balance(USDC_ADDRESS, BOB).unwrap(), U256::ZERO);
    assert!(!h.balances.contains_key(&(USDC_ADDRESS, BOB)), "an absent balance is absent again");
    assert!(h.logs.is_empty());
    let writes = h.perp_write_count();

    // discard_tx drops the sticky write too, and is idempotent.
    h.discard_tx();
    h.discard_tx();
    assert_eq!(h.overlay.get(&k(3)), None);
    let mut c = h.clone();
    assert_eq!(c.end_block(), delta_before, "nothing of the discarded tx is left");
    assert_eq!(h.balances, balances_before);
    assert_eq!(h.perp_undo_len(), 0);
    assert_eq!(h.perp_write_count(), writes, "rollbacks never decrement the write count");

    // commit_tx keeps a tx's writes out of reach of a later discard.
    h.perp_store_sticky(k(5), vec![5]);
    h.live().note_account_to_settle(BOB, 3);
    h.commit_tx();
    h.discard_tx();
    assert_eq!(h.overlay.get(&k(5)), Some(&[5u8][..]));
    assert_eq!(PerpStore::undo_len(&h.live), 0);
}
