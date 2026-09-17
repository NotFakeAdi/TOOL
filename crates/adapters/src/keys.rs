//! Well-known addresses, as bytes so they can be `const`.
//!
//! Each constant carries its base58 form in the doc comment, and a test
//! decodes every one of those strings and compares, so a typo in either form
//! fails the build.

use tool_types::Pubkey;

/// System program. `11111111111111111111111111111111`
pub const SYSTEM_PROGRAM: Pubkey = Pubkey::new([
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
]);

/// SPL Token program. `TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA`
pub const TOKEN_PROGRAM: Pubkey = Pubkey::new([
    6, 221, 246, 225, 215, 101, 161, 147, 217, 203, 225, 70, 206, 235, 121, 172, 28, 180, 133, 237,
    95, 91, 55, 145, 58, 140, 245, 133, 126, 255, 0, 169,
]);

/// SPL Token-2022 program. `TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb`
pub const TOKEN_2022_PROGRAM: Pubkey = Pubkey::new([
    6, 221, 246, 225, 238, 117, 143, 222, 24, 66, 93, 188, 228, 108, 205, 218, 182, 26, 252, 77,
    131, 185, 13, 39, 254, 189, 249, 40, 216, 161, 139, 252,
]);

/// Associated Token Account program. `ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL`
pub const ASSOCIATED_TOKEN_PROGRAM: Pubkey = Pubkey::new([
    140, 151, 37, 143, 78, 36, 137, 241, 187, 61, 16, 41, 20, 142, 13, 131, 11, 90, 19, 153, 218,
    255, 16, 132, 4, 142, 123, 216, 219, 233, 248, 89,
]);

/// Wrapped SOL mint (SPL Token). `So11111111111111111111111111111111111111112`
pub const WSOL_MINT: Pubkey = Pubkey::new([
    6, 155, 136, 87, 254, 171, 129, 132, 251, 104, 127, 99, 70, 24, 192, 53, 218, 196, 57, 220, 26,
    235, 59, 85, 152, 160, 240, 0, 0, 0, 0, 1,
]);

/// Token-2022 native mint. `9pan9bMn5HatX4EJdBwg9VgCa7Uz5HL8N1m5D3NdXejP`
pub const TOKEN_2022_NATIVE_MINT: Pubkey = Pubkey::new([
    131, 13, 252, 159, 222, 95, 230, 184, 170, 124, 4, 164, 118, 233, 30, 138, 198, 187, 38, 74,
    173, 144, 250, 25, 201, 223, 73, 216, 92, 62, 91, 94,
]);

/// USDC mint. `EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v`
pub const USDC_MINT: Pubkey = Pubkey::new([
    198, 250, 122, 243, 190, 219, 173, 58, 61, 101, 243, 106, 171, 201, 116, 49, 177, 187, 228,
    194, 210, 246, 224, 228, 124, 166, 2, 3, 69, 47, 93, 97,
]);

/// pump.fun bonding-curve program. `6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P`
pub const PUMP_PROGRAM: Pubkey = Pubkey::new([
    1, 86, 224, 246, 147, 102, 90, 207, 68, 219, 21, 104, 191, 23, 91, 170, 81, 137, 203, 151, 245,
    210, 255, 59, 101, 93, 43, 182, 253, 109, 24, 176,
]);

/// PumpSwap AMM program. `pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`
pub const PUMP_AMM_PROGRAM: Pubkey = Pubkey::new([
    12, 20, 222, 252, 130, 94, 198, 118, 148, 37, 8, 24, 187, 101, 64, 101, 244, 41, 141, 49, 86,
    213, 113, 180, 212, 248, 9, 12, 24, 233, 168, 99,
]);

/// Pump fees program. `pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ`
pub const PUMP_FEES_PROGRAM: Pubkey = Pubkey::new([
    12, 53, 255, 169, 5, 90, 142, 86, 141, 168, 247, 188, 7, 86, 21, 39, 76, 241, 201, 44, 164, 31,
    64, 0, 156, 81, 106, 164, 20, 194, 124, 112,
]);

/// pump.fun Mayhem program. `MAyhSmzXzV1pTf7LsNkrNwkWKTo4ougAJ1PPg47MD4e`
pub const PUMP_MAYHEM_PROGRAM: Pubkey = Pubkey::new([
    5, 42, 229, 215, 167, 218, 167, 36, 166, 234, 176, 167, 41, 84, 145, 133, 90, 212, 160, 103,
    22, 96, 103, 76, 78, 3, 69, 89, 128, 61, 101, 163,
]);

/// Raydium CPMM program. `CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C`
pub const RAYDIUM_CPMM_PROGRAM: Pubkey = Pubkey::new([
    169, 42, 90, 139, 79, 41, 89, 82, 132, 37, 80, 170, 147, 253, 91, 149, 181, 172, 230, 168, 235,
    146, 12, 147, 148, 46, 67, 105, 12, 32, 236, 115,
]);

/// Raydium AMM v4 program. `675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8`
pub const RAYDIUM_AMM_V4_PROGRAM: Pubkey = Pubkey::new([
    75, 217, 73, 196, 54, 2, 195, 63, 32, 119, 144, 237, 22, 163, 82, 76, 161, 185, 151, 92, 241,
    33, 162, 169, 12, 255, 236, 125, 248, 182, 138, 205,
]);

#[cfg(test)]
const BASE58: &[(&str, &str, Pubkey)] = &[
    (
        "SYSTEM_PROGRAM",
        "11111111111111111111111111111111",
        SYSTEM_PROGRAM,
    ),
    (
        "TOKEN_PROGRAM",
        "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
        TOKEN_PROGRAM,
    ),
    (
        "TOKEN_2022_PROGRAM",
        "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
        TOKEN_2022_PROGRAM,
    ),
    (
        "ASSOCIATED_TOKEN_PROGRAM",
        "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL",
        ASSOCIATED_TOKEN_PROGRAM,
    ),
    (
        "WSOL_MINT",
        "So11111111111111111111111111111111111111112",
        WSOL_MINT,
    ),
    (
        "TOKEN_2022_NATIVE_MINT",
        "9pan9bMn5HatX4EJdBwg9VgCa7Uz5HL8N1m5D3NdXejP",
        TOKEN_2022_NATIVE_MINT,
    ),
    (
        "USDC_MINT",
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        USDC_MINT,
    ),
    (
        "PUMP_PROGRAM",
        "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P",
        PUMP_PROGRAM,
    ),
    (
        "PUMP_AMM_PROGRAM",
        "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA",
        PUMP_AMM_PROGRAM,
    ),
    (
        "PUMP_FEES_PROGRAM",
        "pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ",
        PUMP_FEES_PROGRAM,
    ),
    (
        "PUMP_MAYHEM_PROGRAM",
        "MAyhSmzXzV1pTf7LsNkrNwkWKTo4ougAJ1PPg47MD4e",
        PUMP_MAYHEM_PROGRAM,
    ),
    (
        "RAYDIUM_CPMM_PROGRAM",
        "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C",
        RAYDIUM_CPMM_PROGRAM,
    ),
    (
        "RAYDIUM_AMM_V4_PROGRAM",
        "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8",
        RAYDIUM_AMM_V4_PROGRAM,
    ),
];

/// Parse a base58 address that is known to be valid (tests and constants).
///
/// # Panics
/// On an invalid string. Only for literals written in this crate's tests.
#[cfg(test)]
pub(crate) fn key(text: &str) -> Pubkey {
    tool_chain_tx::pubkey_from_base58(text).expect("test literal must be a valid address")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_constants_match_their_base58_forms() {
        for (name, text, constant) in BASE58 {
            assert_eq!(key(text), *constant, "{name}");
        }
    }
}
