//! Minimal check that the LiteSVM harness starts, before the protocol tests.

#[test]
fn litesvm_starts_and_funds_an_account() {
    use litesvm::LiteSVM;
    use solana_address::Address;
    // A fixed address, not a key: nothing in this crate creates or holds
    // key material.
    let account = Address::new_from_array([7; 32]);
    let mut svm = LiteSVM::new();
    svm.airdrop(&account, 1_000_000_000).expect("airdrop");
    assert_eq!(svm.get_balance(&account), Some(1_000_000_000));
}
